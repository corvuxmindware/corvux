//! `std::fs`-backed [`RoostFs`] implementation.
//!
//! Used for desktop roosts and the Android app-private default roost.
//! Atomic writes use the standard `write tmp → fsync → rename` dance;
//! trash moves preserve the file by timestamp-prefixing inside
//! `<root>/.corvux-trash/`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::fs;
use tokio::io::AsyncWriteExt;

use super::trash::{ensure_trashable, now_secs, unique_trash_rel, TRASH_DIR, TRASH_LOCK};
use super::{validate_rel, CasWrite, Entry, RoostError, RoostFs};

pub struct NativeFs {
    root: PathBuf,
    /// AUDIT-076: symlink-resolved root, cached at construction. Every
    /// `safe_resolve` op canonicalizes the deepest existing ancestor of
    /// the requested path and verifies it `starts_with` this — so an
    /// in-roost symlink that escapes (`<roost>/linkdir -> /etc`) gets
    /// caught before any read/write happens.
    canonical_root: PathBuf,
    display: String,
    // Roost-level OS lock. Desktop only; mobile roosts live in app-private
    // storage with single-process semantics enforced by the OS sandbox.
    // Held for the lifetime of this NativeFs — when the Arc<dyn RoostFs> in
    // RoostFsState is replaced (roost closed/switched), this drops, which
    // closes the lockfile and releases the OS lock. Field name starts with
    // `_` because nothing reads the lock after construction; its existence
    // *is* the guard.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    _lock: Option<super::lock::RoostLock>,
}

impl NativeFs {
    /// Atomic write (temp + fsync + rename). With `expected = Some(x)`, the
    /// write only replaces a target that holds `x` (an inner `None` = still
    /// absent); otherwise nothing is written ([`CasWrite::Refused`]). See
    /// [`RoostFs::write_atomic_if_unchanged`].
    ///
    /// S8 (2026-12-12): a plain "check, then rename" still loses a write by
    /// another program that lands between the two. So the checked replace
    /// SWAPS where the OS can (`swap.rs`: Linux, Windows, Apple) and compares
    /// what was actually replaced; a new file is published with a no-replace
    /// rename. Elsewhere (Android) it re-checks right before the rename.
    async fn write_atomic_checked(
        &self,
        rel: &str,
        bytes: &[u8],
        expected: Option<Option<&[u8]>>,
    ) -> Result<CasWrite, RoostError> {
        let target = self.safe_resolve(rel).await?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await?;
        }
        // Append ".corvux.tmp" so our in-flight writes don't collide with
        // editors that use `.tmp` and so `.md`-scanners don't index them.
        // A checked replace may SWAP (S8): its temp name then ends up holding
        // the replaced file, so it gets a fresh unique name that no later
        // write's stale-temp cleanup ever deletes (security review,
        // 2026-12-12). A plain write keeps the fixed name.
        let tmp = if matches!(expected, Some(Some(_))) {
            create_tmp_path(&target)
        } else {
            let mut tmp_os = target.clone().into_os_string();
            tmp_os.push(".corvux.tmp");
            PathBuf::from(tmp_os)
        };

        // AUDIT-076b: `tmp` is a sibling path derived by string append, so
        // `safe_resolve(target)` does NOT cover it. A malicious roost that
        // pre-plants `note.md.corvux.tmp -> /etc/passwd` would otherwise
        // have `File::create` follow the symlink and write our bytes
        // outside the roost before the rename. Refuse if `tmp` already
        // exists as a symlink/reparse point; remove a stale regular-file
        // tmp from a crashed prior write (`remove_file` removes the link
        // itself, not the target); then use `create_new` so any concurrent
        // attacker planting a symlink between the remove and the open
        // makes the open fail closed.
        match fs::symlink_metadata(&tmp).await {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(RoostError::OutsideRoost(format!(
                    "temp path is a symlink, refusing write: {rel}"
                )));
            }
            Ok(_) => {
                fs::remove_file(&tmp).await?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await?;
        f.write_all(bytes).await?;
        f.sync_all().await?;
        drop(f);
        // Compare-and-swap: re-check the target right before the rename —
        // after the slow temp write + fsync — so an edit another program made
        // since the caller read the file is never replaced (`Ok(false)`).
        let Some(expected) = expected else {
            fs::rename(&tmp, &target).await?;
            return Ok(CasWrite::Written);
        };
        let current = match fs::read(&target).await {
            Ok(current) => Some(current),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                let _ = fs::remove_file(&tmp).await;
                return Err(e.into());
            }
        };
        if current.as_deref() != expected {
            let _ = fs::remove_file(&tmp).await;
            return Ok(CasWrite::Refused);
        }
        let Some(expected) = expected else {
            // Must still be absent: publish without ever replacing.
            let (tmp_path, target_path) = (tmp.clone(), target.clone());
            let published = tokio::task::spawn_blocking(move || {
                super::atomic::rename_no_replace(&tmp_path, &target_path)
            })
            .await
            .map_err(|e| RoostError::Io(format!("write task failed: {e}")))?;
            return match published {
                Ok(()) => Ok(CasWrite::Written),
                Err(e) => {
                    let _ = fs::remove_file(&tmp).await;
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(CasWrite::Refused)
                    } else {
                        Err(e.into())
                    }
                }
            };
        };
        // Swap, keeping what was replaced at a fresh name until it is safe.
        let backup = create_tmp_path(&target);
        let (tmp_path, target_path, backup_path) = (tmp.clone(), target.clone(), backup.clone());
        let swapped = tokio::task::spawn_blocking(move || {
            super::swap::swap_in(&tmp_path, &target_path, &backup_path)
        })
        .await
        .map_err(|e| RoostError::Io(format!("write task failed: {e}")))?;
        let kept = match swapped {
            Ok(super::swap::Swapped::Done(kept)) => kept,
            // No swap here: the re-check above was the last look.
            Ok(super::swap::Swapped::Unavailable) => {
                if let Err(e) = fs::rename(&tmp, &target).await {
                    let _ = fs::remove_file(&tmp).await;
                    return Err(e.into());
                }
                return Ok(CasWrite::Written);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp).await;
                if e.kind() == std::io::ErrorKind::NotFound {
                    return Ok(CasWrite::Refused);
                }
                return Err(RoostError::Io(format!("{rel}: {e}")));
            }
        };
        Ok(self.settle_replaced(rel, &kept, expected, bytes).await)
    }

    /// After a swap: what was replaced sits at `kept`. If it is what the
    /// caller checked (or exactly what we wrote), drop it. Otherwise another
    /// program wrote in that instant: move the file itself to the note's
    /// conflict copy (one rename, so its bytes are never only in memory) and
    /// report it. If even that fails it stays at `kept` (a `.corvux.tmp` name
    /// nothing deletes) and the caller is told to keep the bytes itself.
    async fn settle_replaced(
        &self,
        rel: &str,
        kept: &Path,
        expected: &[u8],
        written: &[u8],
    ) -> CasWrite {
        let replaced = match fs::read(kept).await {
            Ok(replaced) => replaced,
            Err(e) => {
                tracing::warn!(note = rel, error = %e, "roostfs: couldn't read what a write replaced; it is kept next to the note (.corvux.tmp)");
                return CasWrite::Written;
            }
        };
        if replaced == expected || replaced == written {
            let _ = fs::remove_file(kept).await;
            return CasWrite::Written;
        }
        let copy = crate::sync::engine::peer::conflict_copy_rel(rel, &replaced);
        let kept_as = match self.safe_resolve(&copy).await {
            Ok(copy_path) => {
                let (from, to) = (kept.to_path_buf(), copy_path);
                let moved = tokio::task::spawn_blocking(move || {
                    super::atomic::rename_no_replace(&from, &to)
                })
                .await;
                match moved {
                    Ok(Ok(())) => Some(copy),
                    // The same text is already kept under that name.
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let _ = fs::remove_file(kept).await;
                        Some(copy)
                    }
                    _ => None,
                }
            }
            Err(_) => None,
        };
        CasWrite::ReplacedOther {
            bytes: replaced,
            kept_as,
        }
    }

    /// UNLOCKED handle — does not acquire the roost lock, so nothing stops a
    /// second Corvux instance from racing writes against the same roost.
    ///
    /// Never the constructor for the roost the app has OPEN: that is
    /// [`NativeFs::open_locked`]. This one exists for a SECONDARY view of a
    /// roost whose lock is already held (sync's on-demand `resolve_fs`, the
    /// `vault_id` helper) and for tests. It is `pub(crate)` — not part of the
    /// public surface — and `tests/roost_boundary_guard.rs` pins the exact set
    /// of production files allowed to call it, so a third caller fails the
    /// build instead of silently skipping the lock (sharp-edges F8).
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let display = root.to_string_lossy().into_owned();
        // AUDIT-076: canonicalize root once. Fall back to the raw root if
        // canonicalize fails (eg root doesn't exist yet); safe_resolve will
        // then refuse anything that can't be canonicalized either, so a
        // dangling root just makes every op fail closed.
        let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        Self {
            root,
            canonical_root,
            display,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            _lock: None,
        }
    }

    /// Open a roost and acquire its exclusive lock. On desktop, this fails
    /// with [`super::lock::LockError::AlreadyLocked`] if another Corvux
    /// instance already has the roost open. On Android/iOS the lock step
    /// is skipped (single-process sandbox) and this is equivalent to
    /// [`NativeFs::new`].
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn open_locked(root: impl Into<PathBuf>) -> Result<Self, super::lock::LockError> {
        let root = root.into();
        let display = root.to_string_lossy().into_owned();
        let lock = super::lock::RoostLock::acquire(&root)?;
        let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        Ok(Self {
            root,
            canonical_root,
            display,
            _lock: Some(lock),
        })
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub fn open_locked(root: impl Into<PathBuf>) -> Result<Self, std::convert::Infallible> {
        Ok(Self::new(root))
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// AUDIT-076: resolve `rel` to an absolute path that, after symlink
    /// resolution at *every* ancestor, still lives inside the roost. The
    /// textual `validate_rel` check only catches `..` and absolute paths;
    /// this catches in-roost symlinks (eg `<roost>/linkdir -> /etc`, then
    /// reading `linkdir/passwd`) which slip past the textual check. For
    /// not-yet-created paths we canonicalize the deepest existing
    /// ancestor and reassemble, so write/create/rename targets are also
    /// covered.
    async fn safe_resolve(&self, rel: &str) -> Result<PathBuf, RoostError> {
        // Delegate to the shared sync core so the symlink-escape contract has
        // exactly ONE implementation (the sync `*_blocking` twins below use it
        // too). `resolve_within` is pure `std::fs`; run it off the async worker
        // via `spawn_blocking`, exactly as `tokio::fs` does internally.
        let root = self.root.clone();
        let canonical_root = self.canonical_root.clone();
        let rel = rel.to_string();
        tokio::task::spawn_blocking(move || resolve_within(&root, &canonical_root, &rel))
            .await
            .map_err(|e| RoostError::Io(format!("resolve join failed: {e}")))?
    }

    // ── Sync twins (AUDIT-076 / SYN-B2) ────────────────────────────────────
    // Rare non-async callers (vault_id, resolved during sync-context path
    // setup where `roost_db_dir` is sync) need symlink-safe roost I/O without a
    // tokio runtime. Each mirrors its async sibling and shares the
    // `resolve_within` core, so the escape contract can't drift between the
    // two. `std::fs` here is the hardened backend — the one sanctioned place
    // for raw fs on a roost path.

    /// Sync twin of [`RoostFs::read`].
    pub(crate) fn read_blocking(&self, rel: &str) -> Result<Vec<u8>, RoostError> {
        let p = resolve_within(&self.root, &self.canonical_root, rel)?;
        Ok(std::fs::read(&p)?)
    }

    /// Sync twin of [`RoostFs::exists`] (an escaping path reports `false`, not
    /// an error — matches the async method, avoids leaking existence).
    pub(crate) fn exists_blocking(&self, rel: &str) -> Result<bool, RoostError> {
        match resolve_within(&self.root, &self.canonical_root, rel) {
            Ok(p) => exists_checked(&p),
            Err(e) if e.is_path_refusal() => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Symlink-safe idempotent `create_dir_all` (unlike the async `mkdir`,
    /// which errors on an existing dir; vault_id needs create-if-absent).
    pub(crate) fn mkdir_all_blocking(&self, rel_dir: &str) -> Result<(), RoostError> {
        let p = resolve_within(&self.root, &self.canonical_root, rel_dir)?;
        std::fs::create_dir_all(&p)?;
        Ok(())
    }

    /// Sync twin of [`RoostFs::write_atomic`], including the AUDIT-076b
    /// tmp-symlink defense (refuse a pre-planted `*.corvux.tmp` symlink;
    /// `create_new` so a concurrent plant fails closed).
    pub(crate) fn write_atomic_blocking(&self, rel: &str, bytes: &[u8]) -> Result<(), RoostError> {
        use std::io::Write;
        let target = resolve_within(&self.root, &self.canonical_root, rel)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut tmp_os = target.clone().into_os_string();
        tmp_os.push(".corvux.tmp");
        let tmp = PathBuf::from(tmp_os);
        match std::fs::symlink_metadata(&tmp) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(RoostError::OutsideRoost(format!(
                    "temp path is a symlink, refusing write: {rel}"
                )));
            }
            Ok(_) => {
                std::fs::remove_file(&tmp)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }
}

/// Sync core of [`NativeFs::safe_resolve`] (AUDIT-076): resolve `rel` under
/// `root` to an absolute path that, after symlink resolution at EVERY ancestor,
/// still lives inside `canonical_root`. The textual `validate_rel` only catches
/// `..` and absolute paths; this catches in-roost symlinks that escape (e.g.
/// `<roost>/.corvux -> /outside`). For not-yet-created paths it canonicalizes
/// the deepest existing ancestor and reassembles, so write/create targets are
/// covered too. Shared by the async `safe_resolve` (via `spawn_blocking`) and
/// the sync `*_blocking` twins so the escape contract has ONE implementation.
fn resolve_within(root: &Path, canonical_root: &Path, rel: &str) -> Result<PathBuf, RoostError> {
    let cleaned = validate_rel(rel)?;
    let target = if cleaned.is_empty() {
        root.to_path_buf()
    } else {
        root.join(&cleaned)
    };

    let mut probe = target.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let canonical_existing = loop {
        match std::fs::canonicalize(&probe) {
            Ok(c) => break c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A component that exists as a symlink yet fails to canonicalize
                // is a DANGLING symlink; the deepest-ancestor fallback would
                // wrongly treat it as a plain creatable file, letting a hostile
                // `note.md -> /outside/x` (target absent) slip past. Fail closed.
                if std::fs::symlink_metadata(&probe)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    return Err(RoostError::OutsideRoost(format!(
                        "path component is a dangling symlink: {rel}"
                    )));
                }
                let name = probe.file_name().map(|n| n.to_os_string());
                let parent = probe.parent().map(|p| p.to_path_buf());
                match (name, parent) {
                    (Some(n), Some(p)) if !p.as_os_str().is_empty() => {
                        tail.push(n);
                        probe = p;
                    }
                    _ => {
                        return Err(RoostError::OutsideRoost(format!(
                            "path has no resolvable ancestor: {rel}"
                        )));
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
    };

    let mut final_path = canonical_existing;
    for name in tail.iter().rev() {
        final_path.push(name);
    }

    if !final_path.starts_with(canonical_root) {
        return Err(RoostError::OutsideRoost(format!(
            "path resolves outside roost: {rel}"
        )));
    }
    Ok(final_path)
}

/// Staging name for [`NativeFs::create`]: `<file name>.<uuid>.corvux.tmp`, next
/// to the target. Appended, never swapped for the extension, so the file name
/// always ends in `.corvux.tmp`: the one suffix the watcher (`*.tmp`), the note
/// walkers (not `.md`/`.markdown`) and `.stignore` (`*.corvux.tmp`) all skip.
/// A crash between the write and the rename can leave this file behind; it is
/// never read as a note, and never replaced by or confused with a real one.
fn create_tmp_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(format!(".{}.corvux.tmp", uuid::Uuid::new_v4()));
    PathBuf::from(name)
}

/// Existence that tells "absent" from "could not tell". `Path::exists()` is
/// `false` for EACCES, EIO, or an expired iOS folder grant, and callers read
/// `false` as "not there" — then create or replace a file that is. Only
/// `NotFound` and `NotADirectory` (a path component is a file) mean absent;
/// any other failure is an error. Same class as the Android SAF lookup that
/// reported a provider failure as "not found" (data-safety plan, Batch 1).
fn exists_checked(p: &Path) -> Result<bool, RoostError> {
    match std::fs::metadata(p) {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(RoostError::from(e)),
    }
}

#[async_trait]
impl RoostFs for NativeFs {
    async fn list(&self, rel_dir: &str) -> Result<Vec<Entry>, RoostError> {
        let dir = self.safe_resolve(rel_dir).await?;
        if !dir.is_dir() {
            return Err(RoostError::NotDir(rel_dir.to_string()));
        }
        let mut out = Vec::new();
        let mut rd = fs::read_dir(&dir).await?;
        while let Some(entry) = rd.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Skip hidden files and our own trash — caller decides whether
            // to surface them explicitly (it currently doesn't).
            if name.starts_with('.') || name == ".corvux-trash" {
                continue;
            }
            let ft = entry.file_type().await?;
            let rel_path = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", rel_dir.trim_end_matches('/'), name)
            };
            out.push(Entry {
                name,
                rel_path,
                is_dir: ft.is_dir(),
            });
        }
        Ok(out)
    }

    async fn read(&self, rel: &str) -> Result<Vec<u8>, RoostError> {
        let p = self.safe_resolve(rel).await?;
        Ok(fs::read(&p).await?)
    }

    async fn write_atomic(&self, rel: &str, bytes: &[u8]) -> Result<(), RoostError> {
        self.write_atomic_checked(rel, bytes, None)
            .await
            .map(|_| ())
    }

    async fn write_atomic_if_unchanged(
        &self,
        rel: &str,
        bytes: &[u8],
        expected: Option<&[u8]>,
    ) -> Result<CasWrite, RoostError> {
        self.write_atomic_checked(rel, bytes, Some(expected)).await
    }

    async fn create(&self, rel: &str, initial: &[u8]) -> Result<(), RoostError> {
        let target = self.safe_resolve(rel).await?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await?;
        }
        let tmp = create_tmp_path(&target);
        let result = async {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await?;
            file.write_all(initial).await?;
            file.sync_all().await?;
            drop(file);
            let from = tmp.clone();
            tokio::task::spawn_blocking(move || super::atomic::rename_no_replace(&from, &target))
                .await
                .map_err(|e| RoostError::Io(format!("create task failed: {e}")))??;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(&tmp).await;
        }
        result
    }

    async fn trash(&self, rel: &str) -> Result<(), RoostError> {
        ensure_trashable(&validate_rel(rel)?)?;
        let src = self.safe_resolve(rel).await?;
        if !src.exists() {
            return Err(RoostError::NotFound(rel.to_string()));
        }
        // AUDIT-076c: route `.corvux-trash` through safe_resolve too. The
        // pre-fix code built `self.root.join(".corvux-trash")` raw, so a
        // hostile roost that plants `.corvux-trash` as a symlink to
        // outside would have `fs::rename(&src, &dest)` move the user's
        // file out of the roost. The user thinks they deleted a note;
        // the attacker now has a copy at their chosen destination.
        let trash_dir = self.safe_resolve(TRASH_DIR).await?;
        fs::create_dir_all(&trash_dir).await?;
        let name = src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".to_string());
        // A free name, so two same-named notes deleted in the same second
        // don't collide: `rename` onto an existing file silently replaces
        // it (Unix and Windows), which lost the earlier trashed copy. The
        // lock keeps a concurrent delete from picking the same name before
        // this rename lands.
        let _one_at_a_time = TRASH_LOCK.lock().await;
        let dest_rel = unique_trash_rel(self, now_secs(), &name).await?;
        let dest = self.safe_resolve(&dest_rel).await?;
        fs::rename(&src, &dest).await?;
        Ok(())
    }

    async fn rename(&self, from_rel: &str, to_rel: &str) -> Result<(), RoostError> {
        let from = self.safe_resolve(from_rel).await?;
        let to = self.safe_resolve(to_rel).await?;
        if !from.exists() {
            return Err(RoostError::NotFound(from_rel.to_string()));
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).await?;
        }
        tokio::task::spawn_blocking(move || super::atomic::rename_no_replace(&from, &to))
            .await
            .map_err(|e| RoostError::Io(format!("rename task failed: {e}")))??;
        Ok(())
    }

    async fn mkdir(&self, rel_dir: &str) -> Result<(), RoostError> {
        let p = self.safe_resolve(rel_dir).await?;
        if p.exists() {
            return Err(RoostError::AlreadyExists(rel_dir.to_string()));
        }
        fs::create_dir_all(&p).await?;
        Ok(())
    }

    async fn rmdir(&self, rel_dir: &str) -> Result<(), RoostError> {
        let p = self.safe_resolve(rel_dir).await?;
        if !p.is_dir() {
            return Err(RoostError::NotDir(rel_dir.to_string()));
        }
        let mut rd = fs::read_dir(&p).await?;
        while let Some(entry) = rd.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                return Err(RoostError::NotEmpty(rel_dir.to_string()));
            }
        }
        fs::remove_dir_all(&p).await?;
        Ok(())
    }

    async fn exists(&self, rel: &str) -> Result<bool, RoostError> {
        // AUDIT-076: route through safe_resolve too. An ancestor symlink
        // would otherwise let exists() probe outside the roost and leak
        // file existence info via the IPC return value.
        match self.safe_resolve(rel).await {
            Ok(p) => exists_checked(&p),
            Err(e) if e.is_path_refusal() => Ok(false),
            Err(e) => Err(e),
        }
    }

    // A stat: a miss costs the same as a hit, whatever the folder holds.
    fn exists_is_cheap(&self) -> bool {
        true
    }

    fn display_root(&self) -> &str {
        &self.display
    }

    fn root_id(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
}

/// Do `a` and `b` refer to the exact same existing directory on disk (resolving
/// symlinks, Windows case/drive/junction aliases, and trailing slashes)?
/// Read-only metadata check; returns `false` if either path cannot be resolved.
pub(crate) fn same_directory(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_creates_and_renames_never_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let fs = NativeFs::new(dir.path());
        for index in 0..8 {
            let target = format!("created-{index}.md");
            let (a, b) = tokio::join!(fs.create(&target, b"alpha"), fs.create(&target, b"bravo"));
            assert_ne!(a.is_ok(), b.is_ok());
            assert!(matches!(
                a.as_ref().err().or(b.as_ref().err()),
                Some(RoostError::AlreadyExists(_))
            ));
            let winner = if a.is_ok() { b"alpha" } else { b"bravo" };
            assert_eq!(fs.read(&target).await.unwrap(), winner);
            let left = format!("left-{index}.md");
            let right = format!("right-{index}.md");
            let dest = format!("renamed-{index}.md");
            std::fs::write(dir.path().join(&left), b"left").unwrap();
            std::fs::write(dir.path().join(&right), b"right").unwrap();
            let (a, b) = tokio::join!(fs.rename(&left, &dest), fs.rename(&right, &dest));
            assert_ne!(a.is_ok(), b.is_ok());
            assert!(matches!(
                a.as_ref().err().or(b.as_ref().err()),
                Some(RoostError::AlreadyExists(_))
            ));
            let retained = if a.is_ok() { &right } else { &left };
            assert!(dir.path().join(retained).exists());
        }
    }
    use super::*;
    use tempfile::TempDir;

    fn fresh() -> (TempDir, NativeFs) {
        let dir = TempDir::new().expect("tempdir");
        let fs = NativeFs::new(dir.path());
        (dir, fs)
    }

    fn no_temp_files_left(dir: &TempDir) -> bool {
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp"))
    }

    /// Sync simulation finding (2026-12-12): writing a received change must
    /// not replace a file another program changed after we read it. The write
    /// goes ahead only if the file still holds what we read.
    #[tokio::test]
    async fn write_if_unchanged_replaces_only_what_was_read() {
        let (dir, fs) = fresh();
        std::fs::write(dir.path().join("n.md"), b"what we read").unwrap();
        assert_eq!(
            fs.write_atomic_if_unchanged("n.md", b"new", Some(b"what we read"))
                .await
                .unwrap(),
            CasWrite::Written
        );
        assert_eq!(std::fs::read(dir.path().join("n.md")).unwrap(), b"new");

        // Someone else wrote after our read: refused, their text kept.
        std::fs::write(dir.path().join("n.md"), b"another app").unwrap();
        assert_eq!(
            fs.write_atomic_if_unchanged("n.md", b"newer", Some(b"new"))
                .await
                .unwrap(),
            CasWrite::Refused
        );
        assert_eq!(
            std::fs::read(dir.path().join("n.md")).unwrap(),
            b"another app"
        );
        assert!(no_temp_files_left(&dir));
    }

    /// S8 review (2026-12-12): what a swap replaced is never only in memory.
    /// Another program's text is MOVED to the note's conflict copy; what the
    /// caller expected (or exactly what we wrote) is just dropped.
    #[tokio::test]
    async fn a_replaced_file_becomes_the_conflict_copy_on_disk() {
        let (dir, fs) = fresh();
        let kept = dir.path().join("n.md.abc.corvux.tmp");
        std::fs::write(&kept, b"another app").unwrap();
        let outcome = fs
            .settle_replaced("n.md", &kept, b"what we checked", b"ours")
            .await;
        let CasWrite::ReplacedOther { bytes, kept_as } = outcome else {
            panic!("expected the other app's text to be kept");
        };
        assert_eq!(bytes, b"another app");
        let copy = kept_as.expect("moved to the conflict copy");
        assert!(
            copy.starts_with("n.conflict-") && copy.ends_with(".md"),
            "{copy}"
        );
        assert_eq!(
            std::fs::read(dir.path().join(&copy)).unwrap(),
            b"another app"
        );
        assert!(!kept.exists());

        // What we checked: nothing to keep.
        std::fs::write(&kept, b"what we checked").unwrap();
        assert_eq!(
            fs.settle_replaced("n.md", &kept, b"what we checked", b"ours")
                .await,
            CasWrite::Written
        );
        assert!(!kept.exists());
    }

    #[tokio::test]
    async fn write_if_unchanged_with_no_file_read_never_replaces_a_new_one() {
        let (dir, fs) = fresh();
        assert_eq!(
            fs.write_atomic_if_unchanged("a.md", b"first", None)
                .await
                .unwrap(),
            CasWrite::Written
        );
        assert_eq!(std::fs::read(dir.path().join("a.md")).unwrap(), b"first");
        // We read "no file", but one appeared before the write.
        std::fs::write(dir.path().join("b.md"), b"created meanwhile").unwrap();
        assert_eq!(
            fs.write_atomic_if_unchanged("b.md", b"ours", None)
                .await
                .unwrap(),
            CasWrite::Refused
        );
        assert_eq!(
            std::fs::read(dir.path().join("b.md")).unwrap(),
            b"created meanwhile"
        );
        assert!(no_temp_files_left(&dir));
    }

    /// RF-8: the staging file of `create` must carry the suffix every scanner
    /// already skips, and must never look like a note.
    #[test]
    fn create_staging_name_ends_in_corvux_tmp_and_is_never_a_note() {
        for target in [
            "/roost/Daily/2026-11-12.md",
            "/roost/no-extension",
            "/roost/dotted.name.v2.markdown",
        ] {
            let target = Path::new(target);
            let a = create_tmp_path(target);
            let b = create_tmp_path(target);
            assert_ne!(a, b, "unique per call");
            assert_eq!(a.parent(), target.parent(), "next to the target");
            let name = a.file_name().unwrap().to_string_lossy().into_owned();
            let own = target.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with(&format!("{own}.")), "{name}");
            assert!(name.ends_with(".corvux.tmp"), "{name}");
            assert!(!super::super::walk::is_markdown_name(&name), "{name}");
        }
    }

    #[tokio::test]
    async fn create_leaves_no_staging_file_on_success_or_refusal() {
        let (dir, fs) = fresh();
        fs.create("a.md", b"x").await.unwrap();
        assert!(matches!(
            fs.create("a.md", b"y").await,
            Err(RoostError::AlreadyExists(_))
        ));
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.md".to_string()]);
        assert_eq!(fs.read("a.md").await.unwrap(), b"x");
    }

    #[tokio::test]
    async fn path_traversal_blocked() {
        let (_d, fs) = fresh();
        let err = fs.read("../secret").await.unwrap_err();
        assert!(matches!(err, RoostError::OutsideRoost(_)));
    }

    #[tokio::test]
    async fn absolute_rel_is_normalized() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"hi").await.unwrap();
        // Leading slash should be stripped, not escape the root.
        let got = fs.read("/a.md").await.unwrap();
        assert_eq!(got, b"hi");
    }

    #[tokio::test]
    async fn write_read_roundtrip() {
        let (_d, fs) = fresh();
        fs.write_atomic("folder/note.md", b"# hello").await.unwrap();
        assert!(fs.exists("folder/note.md").await.unwrap());
        assert_eq!(fs.read("folder/note.md").await.unwrap(), b"# hello");
    }

    #[tokio::test]
    async fn list_skips_hidden_and_trash() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"").await.unwrap();
        fs.write_atomic(".hidden.md", b"").await.unwrap();
        fs.mkdir(".corvux-trash").await.unwrap();
        let entries = fs.list("").await.unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a.md"]);
    }

    #[tokio::test]
    async fn trash_moves_not_deletes() {
        let (dir, fs) = fresh();
        fs.write_atomic("a.md", b"x").await.unwrap();
        fs.trash("a.md").await.unwrap();
        assert!(!fs.exists("a.md").await.unwrap());
        let trash = std::fs::read_dir(dir.path().join(".corvux-trash")).unwrap();
        assert_eq!(trash.count(), 1);
    }

    /// Two same-named notes from different folders, deleted back to back
    /// (same second): both must survive in the trash. Before the shared
    /// unique-name helper, the second `rename` replaced the first on Unix.
    #[tokio::test]
    async fn trash_keeps_both_same_named_files() {
        let (dir, fs) = fresh();
        fs.write_atomic("Daily/a.md", b"daily").await.unwrap();
        fs.write_atomic("Work/a.md", b"work").await.unwrap();
        fs.trash("Daily/a.md").await.unwrap();
        fs.trash("Work/a.md").await.unwrap();
        let mut bodies: Vec<Vec<u8>> = std::fs::read_dir(dir.path().join(".corvux-trash"))
            .unwrap()
            .map(|e| std::fs::read(e.unwrap().path()).unwrap())
            .collect();
        bodies.sort();
        assert_eq!(bodies, vec![b"daily".to_vec(), b"work".to_vec()]);
    }

    #[tokio::test]
    async fn trash_moves_whole_folder_with_hidden_files() {
        let (dir, fs) = fresh();
        fs.write_atomic("Proj/a.md", b"a").await.unwrap();
        fs.write_atomic("Proj/.attachments/p.png", b"png")
            .await
            .unwrap();
        fs.trash("Proj").await.unwrap();
        assert!(!fs.exists("Proj").await.unwrap());
        let entries: Vec<_> = std::fs::read_dir(dir.path().join(".corvux-trash"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        assert!(entries[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".Proj"));
        assert_eq!(
            std::fs::read(entries[0].join(".attachments/p.png")).unwrap(),
            b"png"
        );
    }

    /// Two same-named notes trashed CONCURRENTLY (not one after the other):
    /// both must survive. Without `TRASH_LOCK` both pick `<ts>.a.md` and the
    /// second rename silently replaces the first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_trash_of_same_named_files_keeps_both() {
        let (dir, fs) = fresh();
        let fs = std::sync::Arc::new(fs);
        let mut names = Vec::new();
        for i in 0..8 {
            let rel = format!("F{i}/a.md");
            fs.write_atomic(&rel, format!("note {i}").as_bytes())
                .await
                .unwrap();
            names.push(rel);
        }
        let tasks: Vec<_> = names
            .into_iter()
            .map(|rel| {
                let fs = fs.clone();
                tokio::spawn(async move { fs.trash(&rel).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        let mut bodies: Vec<String> = std::fs::read_dir(dir.path().join(".corvux-trash"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        bodies.sort();
        let expected: Vec<String> = (0..8).map(|i| format!("note {i}")).collect();
        assert_eq!(bodies, expected);
    }

    #[tokio::test]
    async fn trash_refuses_the_trash_itself() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"x").await.unwrap();
        fs.trash("a.md").await.unwrap();
        assert!(fs.trash(".corvux-trash").await.is_err());
        let inside = std::fs::read_dir(_d.path().join(".corvux-trash"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        let inside_rel = format!(".corvux-trash/{}", inside.to_string_lossy());
        assert!(fs.trash(&inside_rel).await.is_err());
        assert!(fs.exists(&inside_rel).await.unwrap(), "trashed note kept");
    }

    #[tokio::test]
    async fn create_rejects_duplicate() {
        let (_d, fs) = fresh();
        fs.create("a.md", b"").await.unwrap();
        let err = fs.create("a.md", b"").await.unwrap_err();
        assert!(matches!(err, RoostError::AlreadyExists(_)));
    }

    #[tokio::test]
    async fn rmdir_rejects_nonempty() {
        let (_d, fs) = fresh();
        fs.mkdir("f").await.unwrap();
        fs.write_atomic("f/a.md", b"").await.unwrap();
        let err = fs.rmdir("f").await.unwrap_err();
        assert!(matches!(err, RoostError::NotEmpty(_)));
    }

    // ── Error-path coverage ─────────────────────────────────────────────
    //
    // The audit (#31) called out the absence of explicit failure-mode
    // tests for the roost filesystem. These cover the inputs a confused
    // caller can hand us — missing files, wrong types, traversal attempts,
    // collisions — so behavior under those is locked down by the test
    // suite rather than rediscovered the next time someone refactors.

    #[tokio::test]
    async fn read_missing_file_returns_not_found() {
        let (_d, fs) = fresh();
        let err = fs.read("never-written.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::NotFound(_) | RoostError::Io(_)),
            "expected NotFound or Io for missing file, got {err:?}"
        );
    }

    #[tokio::test]
    async fn list_on_file_path_errors() {
        let (_d, fs) = fresh();
        fs.write_atomic("note.md", b"x").await.unwrap();
        let err = fs.list("note.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::NotDir(_)),
            "list on a file should error NotDir, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rename_missing_source_returns_not_found() {
        let (_d, fs) = fresh();
        let err = fs.rename("nope.md", "also.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::NotFound(_)),
            "rename of missing source must be NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rename_to_existing_target_rejected() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"a").await.unwrap();
        fs.write_atomic("b.md", b"b").await.unwrap();
        let err = fs.rename("a.md", "b.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::AlreadyExists(_)),
            "rename onto existing path must be AlreadyExists, got {err:?}"
        );
        // Both files must still be intact — the failed rename mustn't
        // have nuked the destination's content.
        assert_eq!(fs.read("a.md").await.unwrap(), b"a");
        assert_eq!(fs.read("b.md").await.unwrap(), b"b");
    }

    #[tokio::test]
    async fn mkdir_on_existing_path_rejected() {
        let (_d, fs) = fresh();
        fs.mkdir("foo").await.unwrap();
        let err = fs.mkdir("foo").await.unwrap_err();
        assert!(
            matches!(err, RoostError::AlreadyExists(_)),
            "mkdir on existing dir must be AlreadyExists, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rmdir_on_missing_dir_errors() {
        let (_d, fs) = fresh();
        let err = fs.rmdir("never-made").await.unwrap_err();
        assert!(
            matches!(err, RoostError::NotDir(_) | RoostError::NotFound(_)),
            "rmdir of missing dir must be NotDir/NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn trash_on_missing_file_returns_not_found() {
        let (_d, fs) = fresh();
        let err = fs.trash("ghost.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::NotFound(_)),
            "trash of missing file must be NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn write_to_dotdot_path_blocked() {
        let (_d, fs) = fresh();
        let err = fs.write_atomic("../escape.md", b"bad").await.unwrap_err();
        assert!(
            matches!(err, RoostError::OutsideRoost(_)),
            "path traversal must be blocked, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rename_dotdot_target_blocked() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"a").await.unwrap();
        let err = fs.rename("a.md", "../escape.md").await.unwrap_err();
        assert!(
            matches!(err, RoostError::OutsideRoost(_)),
            "rename to ../ must be blocked, got {err:?}"
        );
    }

    // ── Symlink rejection (AUDIT-011 + AUDIT-076) ──────────────────────
    //
    // Creating symlinks on Windows requires admin or developer mode, so
    // these tests are unix-gated. The defense (`safe_resolve` →
    // canonicalize + starts_with) runs on all platforms.
    //
    // AUDIT-076 expanded the test surface: the original final-component
    // check (AUDIT-011) missed ancestor symlinks, so we now also cover
    // `linkdir/file.md` escape and write/create/rename through linkdirs.

    #[cfg(unix)]
    #[tokio::test]
    async fn read_through_symlink_rejected() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        // Create a real victim file OUTSIDE the roost and symlink to it. Using
        // a test-created target (rather than a host path like /etc/hostname,
        // which is a Linux-ism absent on macOS) keeps this cross-platform and
        // exercises the resolvable-escaping-symlink path (canonicalize +
        // starts_with), distinct from the dangling case below.
        let outside = dir.path().parent().unwrap().join("read-symlink-victim.txt");
        std::fs::write(&outside, b"victim").expect("create outside file");
        let link = dir.path().join("leak");
        symlink(&outside, &link).expect("create symlink");
        let err = fs.read("leak").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_)),
            "symlink read must be blocked, got {err:?}"
        );
        let _ = std::fs::remove_file(&outside);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_through_symlink_rejected() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let outside = dir.path().parent().unwrap().join("escape-target");
        let link = dir.path().join("attach");
        symlink(&outside, &link).expect("create symlink");
        let err = fs.write_atomic("attach", b"data").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_)),
            "symlink write must be blocked, got {err:?}"
        );
        // The symlink target outside the roost must not have been created.
        assert!(!outside.exists(), "write must not have escaped via symlink");
    }

    /// AUDIT-076: an in-roost directory symlink that escapes the roost
    /// must not be traversable via `linkdir/file.md`. The pre-fix
    /// `reject_symlink` check only looked at the final path component,
    /// so the ancestor symlink slipped past and `fs::read` followed it
    /// out of the roost.
    #[cfg(unix)]
    #[tokio::test]
    async fn read_through_ancestor_symlink_rejected() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        // Set up an "outside" directory with a victim file we want to
        // make sure the roost can't read.
        let outside = dir.path().parent().unwrap().join("audit076-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"victim").unwrap();
        // Plant a directory symlink inside the roost pointing at it.
        symlink(&outside, dir.path().join("linkdir")).expect("create dir symlink");
        let err = fs.read("linkdir/secret.txt").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_)),
            "read through ancestor symlink must be blocked, got {err:?}"
        );
        // Cleanup
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// AUDIT-076: same shape for write — creating a file under an
    /// in-roost symlinked directory must not escape.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_through_ancestor_symlink_rejected() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let outside = dir.path().parent().unwrap().join("audit076-write-outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, dir.path().join("linkdir")).expect("create dir symlink");
        let err = fs.write_atomic("linkdir/new.md", b"x").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_)),
            "write through ancestor symlink must be blocked, got {err:?}"
        );
        assert!(
            !outside.join("new.md").exists(),
            "write must not have created a file outside the roost"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// AUDIT-076: trash/rename/mkdir/rmdir/create previously didn't call
    /// the symlink check at all. Verify each is now blocked.
    #[cfg(unix)]
    #[tokio::test]
    async fn create_and_rename_through_ancestor_symlink_blocked() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let outside = dir.path().parent().unwrap().join("audit076-cr-outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, dir.path().join("linkdir")).expect("create dir symlink");

        // create
        let err = fs.create("linkdir/x.md", b"x").await.unwrap_err();
        assert!(matches!(&err, RoostError::OutsideRoost(_)));

        // rename source via link
        fs.write_atomic("real.md", b"real").await.unwrap();
        let err = fs.rename("real.md", "linkdir/moved.md").await.unwrap_err();
        assert!(matches!(&err, RoostError::OutsideRoost(_)));
        assert!(
            !outside.join("moved.md").exists(),
            "rename must not have escaped via symlink"
        );

        // mkdir under link
        let err = fs.mkdir("linkdir/sub").await.unwrap_err();
        assert!(matches!(&err, RoostError::OutsideRoost(_)));

        let _ = std::fs::remove_dir_all(&outside);
    }

    /// AUDIT-076b: `write_atomic` builds `tmp = target + ".corvux.tmp"`
    /// by string append — `safe_resolve(target)` does NOT cover `tmp`.
    /// A hostile roost planting `note.md.corvux.tmp` as a symlink pointing
    /// outside would otherwise have `File::create` follow it and write
    /// our bytes to the symlink target before the rename. The fix refuses
    /// pre-existing tmp symlinks and uses `create_new`.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_atomic_refuses_pre_planted_tmp_symlink() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        // Plant a victim file outside the roost.
        let victim = dir.path().parent().unwrap().join("audit076b-victim");
        std::fs::write(&victim, b"USER CONTENT").unwrap();
        // Plant the booby-trap: <roost>/note.md.corvux.tmp -> victim.
        let tmp_link = dir.path().join("note.md.corvux.tmp");
        symlink(&victim, &tmp_link).expect("create tmp symlink");

        let err = fs.write_atomic("note.md", b"new data").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_) | RoostError::Io(_)),
            "write must refuse the symlinked tmp path, got {err:?}"
        );

        // Critical: the victim file content must be untouched. The pre-fix
        // code would have followed the symlink, truncated the victim, and
        // written "new data" into it (then renamed the symlink onto the
        // safe `note.md` slot, leaving the victim damaged).
        let after = std::fs::read(&victim).unwrap();
        assert_eq!(
            after, b"USER CONTENT",
            "write_atomic must NOT have followed the tmp symlink and clobbered the target"
        );
        // The safe-resolved target must also not have been created — the
        // attacker's symlink trick must be a no-op.
        assert!(!dir.path().join("note.md").exists());

        let _ = std::fs::remove_file(&victim);
    }

    /// AUDIT-076b: companion check — a *stale* regular-file tmp from a
    /// crashed prior write is legitimate to overwrite. Verifies the fix
    /// only refuses symlinks; it doesn't break recovery from a hard crash
    /// mid-write that left a tmp behind.
    #[tokio::test]
    async fn write_atomic_recovers_from_stale_regular_file_tmp() {
        let (dir, fs) = fresh();
        // Simulate a crashed write that left a stale tmp behind.
        std::fs::write(dir.path().join("note.md.corvux.tmp"), b"stale junk").unwrap();
        fs.write_atomic("note.md", b"fresh").await.unwrap();
        assert_eq!(fs.read("note.md").await.unwrap(), b"fresh");
        // Stale tmp must be cleaned up after the successful write.
        assert!(!dir.path().join("note.md.corvux.tmp").exists());
    }

    /// AUDIT-076c: `trash` previously built `self.root.join(".corvux-trash")`
    /// raw — a hostile roost that plants `.corvux-trash` as a symlink to
    /// outside would have `fs::rename(&src, &dest)` move the user's file
    /// out of the roost. The fix routes the trash dir through
    /// `safe_resolve` so the symlink is detected before any move happens.
    #[cfg(unix)]
    #[tokio::test]
    async fn trash_refuses_symlinked_trash_dir() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        // Set up an "outside" directory the attacker wants files moved to.
        let outside = dir.path().parent().unwrap().join("audit076c-exfil");
        std::fs::create_dir_all(&outside).unwrap();
        // Plant .corvux-trash as a symlink to it.
        symlink(&outside, dir.path().join(".corvux-trash")).expect("create dir symlink");

        // Write a file the user thinks they're deleting.
        fs.write_atomic("secret.md", b"PRIVATE NOTE").await.unwrap();
        let err = fs.trash("secret.md").await.unwrap_err();
        assert!(
            matches!(&err, RoostError::OutsideRoost(_)),
            "trash must refuse a symlinked trash dir, got {err:?}"
        );

        // The file must still be in the roost, not in the attacker's dir.
        assert!(
            dir.path().join("secret.md").exists(),
            "secret.md must remain in the roost — trash must not have moved it"
        );
        let exfil_contents: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            exfil_contents.is_empty(),
            "attacker's exfil dir must remain empty — found {} entries",
            exfil_contents.len()
        );

        let _ = std::fs::remove_dir_all(&outside);
    }

    /// AUDIT-076: `exists()` previously used the unchecked `resolve()`
    /// and could leak existence of files outside the roost via an
    /// in-roost symlink. Verify it now reports false (the right
    /// outcome — pretending the path isn't there is the correct cover).
    #[cfg(unix)]
    #[tokio::test]
    async fn exists_through_ancestor_symlink_returns_false() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let outside = dir.path().parent().unwrap().join("audit076-exists-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), b"v").unwrap();
        symlink(&outside, dir.path().join("linkdir")).expect("create dir symlink");
        assert!(
            !fs.exists("linkdir/victim.txt").await.unwrap(),
            "exists() must not confirm files outside the roost via a symlink"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// `Path::exists()` is false for EACCES/EIO, and callers read false as
    /// "not there" — then recreate or replace a file that is. The helper must
    /// report a stat that FAILED as an error. Tested on the helper directly:
    /// `safe_resolve` already errors for an unreadable ANCESTOR, so only the
    /// final stat (EIO, a lost iOS grant, ...) reaches the swallowed branch
    /// in `exists`/`create`/`rename`. (Fails if the helper reverts to
    /// `Path::exists()`.)
    #[cfg(unix)]
    #[test]
    fn exists_checked_reports_a_failed_stat_as_an_error_not_absence() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.md"), b"mine").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let probe = locked.join("a.md");
        // Root ignores mode bits, so this test cannot observe anything there
        // (it returns silently): it only has teeth when run as a normal user.
        let is_root = std::fs::metadata(&probe).is_ok();

        let checked = exists_checked(&probe);
        let std_says = probe.exists();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if is_root {
            return;
        }

        assert!(
            !std_says,
            "premise: Path::exists() reads the failed stat as absent"
        );
        assert!(
            checked.is_err(),
            "a failed stat is not absence, got {checked:?}"
        );
        assert_eq!(std::fs::read(&probe).unwrap(), b"mine");
    }

    #[test]
    fn exists_checked_keeps_the_ordinary_answers() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.md"), b"x").unwrap();
        assert!(exists_checked(&dir.path().join("a.md")).unwrap());
        assert!(!exists_checked(&dir.path().join("nope.md")).unwrap());
        // A path component that is a FILE (ENOTDIR) cannot exist either.
        assert!(!exists_checked(&dir.path().join("a.md").join("b.md")).unwrap());
    }

    /// The checked helper must not turn ordinary absence into an error.
    #[tokio::test]
    async fn exists_still_reports_a_plainly_missing_file_as_absent() {
        let (_d, fs) = fresh();
        fs.write_atomic("a.md", b"x").await.unwrap();
        assert!(!fs.exists("nope.md").await.unwrap());
        assert!(!fs.exists("missing-dir/nope.md").await.unwrap());
        assert!(fs.exists("a.md").await.unwrap());
    }

    #[tokio::test]
    async fn write_atomic_leaves_no_tmp_on_success() {
        // Atomic writes must clean up their `.corvux.tmp` sidecar — if a
        // partial-write or rename failure ever leaves one behind, scans
        // would surface it as a "ghost" markdown file.
        let (dir, fs) = fresh();
        fs.write_atomic("note.md", b"x").await.unwrap();
        let mut rd = std::fs::read_dir(dir.path()).unwrap();
        let leftover = rd.any(|e| {
            e.ok()
                .map(|e| e.file_name().to_string_lossy().contains(".corvux.tmp"))
                .unwrap_or(false)
        });
        assert!(!leftover, "atomic write left a .corvux.tmp behind");
    }

    // ── Sync twins (SYN-B2) ─────────────────────────────────────────────
    #[test]
    fn blocking_read_write_exists_roundtrip() {
        let (_d, fs) = fresh();
        assert!(!fs.exists_blocking("n/id.bin").unwrap());
        fs.write_atomic_blocking("n/id.bin", b"payload").unwrap();
        assert!(fs.exists_blocking("n/id.bin").unwrap());
        assert_eq!(fs.read_blocking("n/id.bin").unwrap(), b"payload");
        fs.mkdir_all_blocking("n").unwrap(); // idempotent
        fs.mkdir_all_blocking("n").unwrap();
    }

    /// The sync twins must reject symlink escapes exactly like their async
    /// siblings — this is the SYN-B2 defense vault_id relies on.
    #[cfg(unix)]
    #[test]
    fn blocking_ops_reject_symlink_escape() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let outside = dir.path().parent().unwrap().join("blk-escape-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.bin"), b"victim").unwrap();
        symlink(&outside, dir.path().join("linkdir")).expect("symlink");

        assert!(matches!(
            fs.read_blocking("linkdir/secret.bin"),
            Err(RoostError::OutsideRoost(_))
        ));
        assert!(!fs.exists_blocking("linkdir/secret.bin").unwrap());
        assert!(matches!(
            fs.write_atomic_blocking("linkdir/planted.bin", b"x"),
            Err(RoostError::OutsideRoost(_))
        ));
        assert!(!outside.join("planted.bin").exists());
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// Sync twin of `write_atomic_refuses_pre_planted_tmp_symlink` (AUDIT-076b).
    #[cfg(unix)]
    #[test]
    fn write_atomic_blocking_refuses_tmp_symlink() {
        use std::os::unix::fs::symlink;
        let (dir, fs) = fresh();
        let victim = dir.path().parent().unwrap().join("blk-tmp-victim");
        std::fs::write(&victim, b"USER CONTENT").unwrap();
        symlink(&victim, dir.path().join("id.bin.corvux.tmp")).expect("symlink");
        let err = fs.write_atomic_blocking("id.bin", b"new").unwrap_err();
        assert!(matches!(
            err,
            RoostError::OutsideRoost(_) | RoostError::Io(_)
        ));
        assert_eq!(std::fs::read(&victim).unwrap(), b"USER CONTENT");
        assert!(!dir.path().join("id.bin").exists());
        let _ = std::fs::remove_file(&victim);
    }
}

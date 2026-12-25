//! App-owned path resolution.
//!
//! Corvux writes two kinds of data: **roost content** (markdown, attachments
//! — user-owned, inside the roost folder, safe to sync) and **derived
//! indices** (graph.db, search.db — device-local, must NOT sync and must
//! not live inside a SAF content:// tree). This module is the single
//! source of truth for the latter.
//!
//! ## AUDIT-043 / 043b / 043c — Unified app-data root
//!
//! Three sites used to resolve "app-private data dir" independently:
//! - `ai/models.rs` via `ProjectDirs::from("com","Corvux","Corvux")` →
//!   137 MB ONNX model file leaked on every uninstall.
//! - `lib.rs` panic hook via `BaseDirs::data_dir().join("corvux")` →
//!   `crash.log` leaked on every uninstall (PII risk: panic messages
//!   can include file paths and tracing context).
//! - `secret_store.rs` mobile branch via
//!   `ProjectDirs::from("com","corvuxmindware","corvux")` → mobile
//!   encrypted secrets at a path the `directories` crate doesn't
//!   officially support on iOS/Android.
//!
//! The OS only cleans up `app.path().app_data_dir()` on uninstall —
//! everything else lingers. After this audit, every consumer routes
//! through the helpers here, which all sit under one canonical root.
//!
//! The root is captured via `initialize()` at app startup (called from
//! the tauri `setup` callback, which is when an `AppHandle` becomes
//! available) and stashed in a process-wide `OnceLock`. The panic hook
//! and the mobile secret store need to read the path WITHOUT an
//! AppHandle in scope, so the static cell is how they reach it.
//!
//! `run_legacy_migrations()` moves files from the three legacy paths
//! into the new layout on first launch after upgrade. Idempotent: a
//! second call is a no-op because the legacy paths are empty after
//! the first call succeeds.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use tauri::{AppHandle, Manager};

/// Marker written only inside app-created derived-index directories. Directory
/// name shape is never sufficient proof that a directory is safe to delete:
/// user-created roost names may legitimately look like legacy hashes.
const INDEX_DIR_MARKER: &str = ".corvux-derived-index";

pub(crate) fn is_marked_index_dir(path: &Path) -> bool {
    path.join(INDEX_DIR_MARKER).is_file()
}

/// How long an index dir must sit unused before the startup GC may reclaim it.
///
/// [`roost_db_dir`] re-stamps the marker every time a roost is opened or
/// synced, so the marker's modified time is the last time any roost used the
/// dir. An index in active use can therefore never be reclaimed, whatever the
/// manifest or the roost folder look like on one launch. This is the second,
/// independent layer behind the attribution rules in
/// [`live_index_dir_names`]: on 2026-12-13 a wrong attribution deleted the
/// open iPhone roost's index — and with it the sync state (pairing, CRDT
/// history, outbox) — on every cold launch.
const ORPHAN_MIN_IDLE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Write (or re-stamp) the derived-index marker. Rewriting it on every open
/// refreshes its modified time, which [`idle_long_enough`] reads.
///
/// The marker names the roost key that owns the dir — both as its path hash
/// (`roost=`, read by [`index_dirs_marked_for`] and older builds) and as its
/// path (`owner=`, read by [`copied_roost_owner_in`] to tell a moved folder
/// apart from a copied folder that shares `vault-id.bin` with a live original).
fn stamp_index_marker(dir: &Path, roost_key: &str) -> std::io::Result<()> {
    use std::io::Write;
    // A crash during a refresh must not truncate the only proof of ownership.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let hash = legacy_dir_name(roost_key);
    writeln!(tmp, "corvux-derived-index-v1\n{MARKER_ROOST_PREFIX}{hash}")?;
    // Keep the line format unambiguous even for Unix filenames with newlines.
    if !roost_key.contains(['\n', '\r']) && roost_key.len() <= 4000 {
        writeln!(tmp, "{MARKER_OWNER_PREFIX}{roost_key}")?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(INDEX_DIR_MARKER))
        .map_err(|e| e.error)?;
    Ok(())
}

/// Marker line naming the roost key hash that last opened an index dir.
const MARKER_ROOST_PREFIX: &str = "roost=";
/// Marker line naming the owning roost path of an index dir (migration-safe
/// append-only line; older builds ignore it).
const MARKER_OWNER_PREFIX: &str = "owner=";

/// The whole marker as 0.2.3 to 0.2.9 wrote it, before a build recorded which
/// folder owns the index. Exact on purpose: a cut-off or damaged marker is not
/// an old one.
const MARKER_BEFORE_OWNERS: &str = "corvux-derived-index-v1\n";

/// Read a small plain-file derived-index marker without following symlinks.
fn read_marker_body(dir: &Path) -> Option<String> {
    let marker = dir.join(INDEX_DIR_MARKER);
    let small_plain_file = std::fs::symlink_metadata(&marker)
        .is_ok_and(|m| m.file_type().is_file() && m.len() <= 4096);
    if !small_plain_file {
        return None;
    }
    std::fs::read_to_string(&marker).ok()
}

/// Extract `(roost_hash, owner_path)` from a derived-index marker, if present.
fn read_marker_roost_and_owner(dir: &Path) -> (Option<String>, Option<String>) {
    let Some(body) = read_marker_body(dir) else {
        return (None, None);
    };
    let mut roost_hash = None;
    let mut owner_path = None;
    for line in body.lines() {
        if let Some(h) = line.strip_prefix(MARKER_ROOST_PREFIX) {
            roost_hash = Some(h.to_string());
        } else if let Some(p) = line.strip_prefix(MARKER_OWNER_PREFIX) {
            if !p.is_empty() {
                owner_path = Some(p.to_string());
            }
        }
    }
    (roost_hash, owner_path)
}

/// Index dirs under `vaults` whose marker says `roost_key` last opened them.
/// READ-ONLY. Finds a roost's id-keyed index without reading the roost
/// folder: on iOS a folder picked from Files can't be read until its bookmark
/// is resumed, and an unplugged drive can't be read at all, yet deleting that
/// roost must still remove its index and its sync credentials. Only real
/// directories with a plain-file marker count; nothing is followed through a
/// symlink.
fn index_dirs_marked_for(vaults: &Path, roost_key: &str) -> Vec<PathBuf> {
    let want = format!("{MARKER_ROOST_PREFIX}{}", legacy_dir_name(roost_key));
    let Ok(entries) = std::fs::read_dir(vaults) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|dir| read_marker_body(dir).is_some_and(|body| body.lines().any(|l| l == want)))
        .collect()
}

/// Has no roost used the index dir at `dir` for [`ORPHAN_MIN_IDLE`]? Anything
/// unknown (no marker, a marker that is not a plain file, unreadable time, a
/// time in the future) answers `false`, i.e. "keep it". The marker is never
/// followed through a symlink: only a file this module wrote can age a dir
/// into deletion.
fn idle_long_enough(dir: &Path, now: SystemTime) -> bool {
    let stamped = std::fs::symlink_metadata(dir.join(INDEX_DIR_MARKER))
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|m| m.modified().ok());
    match stamped {
        Some(stamped) => now
            .duration_since(stamped)
            .map(|idle| idle >= ORPHAN_MIN_IDLE)
            .unwrap_or(false),
        None => false,
    }
}

/// Is this roost key a filesystem path (as opposed to an Android SAF
/// `content://` tree URI)? Only a folder path can be "out of reach" on one
/// launch; a SAF key's index name is always derived from the key itself.
/// Anything that is not a SAF URI counts as a path: a path that won't stat
/// reads as "out of reach", which keeps its index — the safe answer.
fn is_filesystem_key(key: &str) -> bool {
    !key.starts_with("content://")
}

// ── Static state ────────────────────────────────────────────────────

/// Tauri's `app.path().app_data_dir()` captured at startup. Populated
/// by [`initialize`] from inside the tauri `setup` callback. Code that
/// has no `AppHandle` (the panic hook, the mobile secret store) reads
/// this directly via [`app_data_dir`].
static APP_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Capture the canonical app-data root and ensure the directory exists.
/// Call this exactly once at startup, from inside the tauri `setup`
/// callback where an `AppHandle` is available. Returns `Err` only on
/// the rare case where Tauri itself can't resolve the dir (a bad OS
/// permission state); callers should treat that as fatal.
///
/// A second call returns `Ok(())` silently — useful for the test
/// harness where multiple `tauri::Builder::default()` may run.
pub fn initialize(app: &AppHandle) -> Result<(), String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app_data_dir: {e}"))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    // OnceLock::set returns Err if already set — ignore for test reentry.
    let _ = APP_DATA_DIR.set(dir);
    Ok(())
}

/// The captured app-data root, or `None` if `initialize` hasn't run
/// yet. Code paths that may execute before tauri setup (panic hook,
/// startup-error toasts) must handle the `None` case.
pub fn app_data_dir() -> Option<&'static Path> {
    APP_DATA_DIR.get().map(|p| p.as_path())
}

/// AUDIT-043: where AI model files (ONNX, GGUF, tokenizer JSON) live.
/// Replaces the prior `ProjectDirs("com","Corvux","Corvux")/data_dir/
/// models/` location, which sat outside the OS-managed app-data folder
/// and leaked on uninstall.
pub fn ai_models_dir() -> Result<PathBuf, String> {
    let root = app_data_dir().ok_or_else(|| {
        "paths::initialize has not been called; ai_models_dir requested too early".to_string()
    })?;
    let dir = root.join("models");
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    Ok(dir)
}

/// AUDIT-043b: where crash.log + rotated copies live. Used by the
/// panic hook in `lib.rs` and by `diagnostics.rs` when reading the
/// previous-session crash excerpt. Returns `None` if `initialize`
/// hasn't run yet — the panic hook falls back to the legacy BaseDirs
/// path in that window (panics during init, before tauri setup
/// completes, are exceedingly rare and the legacy path is what we
/// had before, so it's not a regression).
pub fn crash_log_dir() -> Option<PathBuf> {
    app_data_dir().map(|p| p.to_path_buf())
}

/// AUDIT-043c: where the mobile encrypted secret store lives. Routes
/// secrets into the OS-managed app-private sandbox on iOS / Android
/// instead of the `directories` crate's (unofficial) mobile fallback,
/// which isn't guaranteed to be writable on either platform.
#[allow(dead_code)] // referenced only from the mobile `#[cfg]` branch of secret_store.rs
pub fn mobile_secret_store_dir() -> Result<PathBuf, String> {
    let root = app_data_dir().ok_or_else(|| {
        "paths::initialize has not been called; mobile_secret_store_dir requested too early"
            .to_string()
    })?;
    let dir = root.join("secrets");
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    Ok(dir)
}

// ── Roost DB ────────────────────────────────────────────────────────

/// Deterministic per-roost directory under the app's data dir for local
/// indices (CozoDB graph, SQLite FTS, file-tree cache).
///
/// MR-B2: keyed off the roost's STABLE id (`<roost>/.corvux/vault-id.bin`,
/// which travels with the folder) rather than the roost PATH. Path-keying
/// meant moving or renaming the roost folder produced a fresh empty DB and
/// orphaned the old one; an id-keyed dir survives a relocation. The legacy
/// path-hash dir is migrated (renamed) into the id-keyed location on first
/// resolve, so existing users keep their index instead of re-indexing on
/// upgrade. If the id can't be resolved (read-only / offline / disconnected
/// roost, or a SAF root we can't stat), we fall back to the legacy path hash —
/// no worse than before.
///
/// **This CREATES state**: it writes `<roost>/.corvux/vault-id.bin` into the
/// folder when it has no id yet, plus the index dir and its marker. Call it
/// only for the roost the app has OPEN or is about to sync — i.e. behind the
/// first-open gate or the installed-backend check (`init_graph`, `init_search`,
/// `rebuild_database`, the tree cache of the open roost, `sync_init`). A caller
/// that only needs to FIND an existing index (startup GC, deleting a roost's
/// index) must use [`existing_index_dirs`] / [`live_index_dir_names`], which
/// never write into a roost folder (RF-6).
pub fn roost_db_dir(app: &AppHandle, roost_key: &str) -> Result<PathBuf, String> {
    let data = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app_data_dir: {e}"))?;
    roost_db_dir_in(&data, roost_key)
}

/// Do two roost keys refer to the same roost (either by normalized path key or
/// by resolving to the exact same physical directory on disk)?
fn same_roost_key_or_dir(a: &str, b: &str) -> bool {
    if normalize_key(a) == normalize_key(b) {
        return true;
    }
    if is_filesystem_key(a) && is_filesystem_key(b) {
        return crate::sync::vault_id::same_roost_folder(Path::new(a), Path::new(b));
    }
    false
}

fn read_manifest_json_in(data: &Path) -> Option<String> {
    std::fs::read_to_string(data.join("roosts.json")).ok()
}

/// Read the registered roost paths from `<data>/roosts.json` (read-only).
fn read_manifest_paths_in(data: &Path) -> Vec<String> {
    read_manifest_json_in(data)
        .and_then(|json| manifest_paths(&json))
        .unwrap_or_default()
}

/// An id directory belongs to its last confirmed owner even when that
/// owner's drive is offline. A path disappearing is not proof of a move.
/// The snapshot is also the precondition for a native confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoostConflict {
    id_dir: String,
    owner: Option<String>,
    hash: Option<String>,
    pub(crate) can_restore: bool,
}

impl RoostConflict {
    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }
}

static OWNERSHIP: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Is `key` the only registered folder that can own `id_dir`? Answers for a
/// marker that names no owner ([`MARKER_BEFORE_OWNERS`]), so it must be proven,
/// not assumed: this folder is in `roosts.json`, and every other folder there
/// can be seen right now and has a different id. A folder that is out of reach,
/// or whose id is missing, damaged or unreadable, could be the real owner:
/// `false`. So is a list that is missing or has an entry without a usable path.
/// A SAF roost is never keyed by a folder's id.
fn is_only_possible_owner(data: &Path, key: &str, id_dir: &str) -> bool {
    let Some(listed) = read_manifest_json_in(data)
        .and_then(|json| crate::commands::roost::manifest_paths_checked(&json).ok())
    else {
        return false;
    };
    let (this, others): (Vec<String>, Vec<String>) = listed
        .into_iter()
        .filter(|path| is_filesystem_key(path))
        .partition(|path| same_roost_key_or_dir(path, key));
    !this.is_empty()
        && others.iter().all(|path| {
            // Checked before AND after the lookup: for a folder it cannot see,
            // the lookup answers with an id made from the path.
            let reachable = || crate::sync::vault_id::roost_folder_reachable(Path::new(path));
            reachable()
                && existing_roost_dir_name(path).is_ok_and(|id| id.is_some_and(|id| id != id_dir))
                && reachable()
        })
}

fn ownership_conflict(data: &Path, key: &str, id_dir: &str) -> Option<RoostConflict> {
    if !is_filesystem_key(key) {
        return None;
    }
    let dir = data.join("vaults").join(id_dir);
    let (hash, owner) = read_marker_roost_and_owner(&dir);
    if let Some(path) = &owner {
        if same_roost_key_or_dir(path, key) {
            return None;
        }
    } else if hash.as_deref() == Some(legacy_dir_name(key).as_str()) {
        return None;
    } else if read_marker_body(&dir).as_deref() == Some(MARKER_BEFORE_OWNERS)
        && is_only_possible_owner(data, key, id_dir)
    {
        // An update from 0.2.9 or older, not a copy (2026-12-22: every such
        // update paused sync). The caller stamps the owner from here on.
        return None;
    }

    // Older markers only have the hash. Keep that evidence even when
    // roosts.json or the old folder is unavailable. A broken/missing marker
    // beside existing sync state also needs a human decision.
    let mut conflict = owner.is_some()
        || hash.is_some()
        || dir.join(INDEX_DIR_MARKER).try_exists().unwrap_or(true)
        || dir.join("sync").try_exists().unwrap_or(true);
    let mut can_restore = true;
    let mut previous = owner.clone();
    for path in owner.iter().cloned().chain(read_manifest_paths_in(data)) {
        if !is_filesystem_key(&path) || same_roost_key_or_dir(&path, key) {
            continue;
        }
        if previous.is_none() && hash.as_deref() == Some(legacy_dir_name(&path).as_str()) {
            previous = Some(path.clone());
        }
        if !crate::sync::vault_id::roost_folder_reachable(Path::new(&path)) {
            continue;
        }
        match existing_roost_dir_name(&path) {
            Ok(Some(other)) if other == id_dir => {
                conflict = true;
                can_restore = false;
                if previous.is_none() {
                    previous = Some(path);
                }
                break;
            }
            Err(_) if previous.as_ref() == Some(&path) => can_restore = false,
            _ => {}
        }
    }
    conflict.then(|| RoostConflict {
        id_dir: id_dir.to_owned(),
        owner: previous,
        hash,
        can_restore,
    })
}

fn check_identity(data: &Path, key: &str) -> Result<Option<RoostConflict>, String> {
    if !is_filesystem_key(key) {
        return Ok(None);
    }
    if !crate::sync::vault_id::roost_folder_reachable(Path::new(key)) {
        return Err("The open folder is unavailable. Reconnect it and try again.".into());
    }
    let id = existing_roost_dir_name(key)
        .map_err(|_| "Could not read the open folder's sync identity.")?;
    Ok(id.and_then(|name| ownership_conflict(data, key, &name)))
}

pub(crate) fn inspect_roost_identity(
    data: &Path,
    key: &str,
) -> Result<Option<RoostConflict>, String> {
    let _guard = OWNERSHIP
        .lock()
        .map_err(|_| "Could not check sync ownership.")?;
    check_identity(data, key)
}

#[cfg(test)]
fn copied_roost_owner_in(data: &Path, key: &str) -> Option<RoostConflict> {
    inspect_roost_identity(data, key).unwrap()
}

/// Called only after the user confirms the specific action and the backend
/// has rechecked the open folder. No filesystem lock spans the dialog.
pub(crate) fn resolve_roost_identity(
    data: &Path,
    key: &str,
    approved: &RoostConflict,
    restore: bool,
) -> Result<(), String> {
    let _guard = OWNERSHIP
        .lock()
        .map_err(|_| "Could not update sync ownership.")?;
    if check_identity(data, key)?.as_ref() != Some(approved) {
        return Err("Folder ownership changed. Check the folders and try again.".into());
    }
    if restore {
        if !approved.can_restore {
            return Err("The original folder is still present. Keep it separate.".into());
        }
        let dir = data.join("vaults").join(&approved.id_dir);
        stamp_index_marker(&dir, key)
            .map_err(|e| format!("Could not restore sync ownership: {e}"))?;
    } else {
        // Start in an empty id directory. Do not migrate a path-hash
        // database (possibly open, or holding older sync state) into it.
        crate::sync::vault_id::assign_fresh_vault_id_sync(Path::new(key), |previous, fresh| {
            if approved.id_dir != format!("id-{}", hex32(previous)) {
                return Err(std::io::Error::other("the copied identity changed"));
            }
            let dir = data.join("vaults").join(format!("id-{}", hex32(fresh)));
            std::fs::create_dir(&dir)?;
            stamp_index_marker(&dir, key)
        })
        .map_err(|e| format!("Could not give this copy a new sync identity: {e}"))?;
    }
    Ok(())
}

pub(crate) fn sync_roost_db_dir(app: &AppHandle, key: &str) -> Result<PathBuf, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    select_roost_dir(&data, key, true)
}

pub(crate) fn roost_db_dir_in(data: &Path, roost_key: &str) -> Result<PathBuf, String> {
    select_roost_dir(data, roost_key, false)
}

/// Check the exact id we will use, under the same lock as marker creation
/// and explicit transfers. Graph/search may open a local-only index; sync
/// and autostart must never use that fallback.
fn select_roost_dir(data: &Path, roost_key: &str, for_sync: bool) -> Result<PathBuf, String> {
    let _guard = OWNERSHIP
        .lock()
        .map_err(|_| "Could not check sync ownership.")?;
    let vaults = data.join("vaults");
    let legacy_dir = vaults.join(legacy_dir_name(roost_key));
    if for_sync
        && is_filesystem_key(roost_key)
        && !crate::sync::vault_id::roost_folder_reachable(Path::new(roost_key))
    {
        return Err("Reconnect this folder before starting sync.".into());
    }
    let name = stable_roost_dir_name(roost_key);
    let conflict = name
        .as_ref()
        .and_then(|id| ownership_conflict(data, roost_key, id));
    let dir = if let Some(conflict) = &conflict {
        if for_sync {
            // Without this a paused roost leaves no trace in a bug report.
            tracing::warn!(
                owner_recorded = conflict.owner.is_some(),
                hash_recorded = conflict.hash.is_some(),
                can_restore = conflict.can_restore,
                "sync paused: this folder's sync identity may belong to another folder"
            );
            return Err("Sync paused. This folder shares a sync identity with another location. Open Settings → Sync to choose how to use it.".into());
        }
        legacy_dir
    } else {
        match name {
            Some(name) => {
                let id_dir = vaults.join(name);
                // One-time migration: if the id-keyed dir doesn't exist yet but the
                // legacy path-hash dir does, move it over so the existing index
                // carries forward. Best-effort — a failed rename just means the
                // id dir starts fresh (a one-off re-index), never data loss.
                if !id_dir.exists() && legacy_dir.exists() {
                    match std::fs::rename(&legacy_dir, &id_dir) {
                        Ok(()) => tracing::info!(
                            to = %id_dir.display(),
                            "roost_db_dir: migrated legacy path-hash index to stable-id dir"
                        ),
                        Err(e) => tracing::warn!(
                            from = %legacy_dir.display(),
                            to = %id_dir.display(),
                            error = %e,
                            "roost_db_dir: legacy index migration failed; id dir starts fresh"
                        ),
                    }
                }
                id_dir
            }
            None if for_sync => {
                return Err(
                    "Cannot read or create the sync identity. Check folder access before retrying."
                        .into(),
                )
            }
            None => legacy_dir,
        }
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    // Re-stamped on every call: the marker's modified time is what keeps an
    // index in use out of the startup GC's reach (`ORPHAN_MIN_IDLE`).
    stamp_index_marker(&dir, roost_key)
        .map_err(|e| format!("write index marker in {}: {e}", dir.display()))?;
    Ok(dir)
}

/// The stable, relocation-proof directory name for a roost's local index, or
/// `None` if the roost's id can't be resolved (fall back to the path hash).
///
/// Prefixed `id-` so it's visually distinct from a legacy bare-hex path-hash
/// dir. Deletion additionally requires the derived-index marker; names alone
/// are never treated as proof.
fn stable_roost_dir_name(roost_key: &str) -> Option<String> {
    let id = crate::sync::vault_id::ensure_vault_id_sync(Path::new(roost_key)).ok()?;
    Some(format!("id-{}", hex32(&id)))
}

/// READ-ONLY twin of [`stable_roost_dir_name`] (RF-6): the same name for a roost
/// that already has an id, but it never creates, repairs or writes anything.
/// `Ok(None)` = the folder has no usable id yet (so no id-keyed index dir can
/// belong to it); `Err` = it could not be checked.
fn existing_roost_dir_name(roost_key: &str) -> std::io::Result<Option<String>> {
    Ok(
        crate::sync::vault_id::lookup_vault_id_sync(Path::new(roost_key))?
            .map(|id| format!("id-{}", hex32(&id))),
    )
}

/// Legacy bare path-hash name of a roost's index dir (computable from the path
/// alone, no id needed).
fn legacy_dir_name(roost_key: &str) -> String {
    format!("{:016x}", stable_hash(&normalize_key(roost_key)))
}

/// The index dir the sync ENGINE reads and writes for `roost_key` — the one
/// [`roost_db_dir`] hands `sync_init` — as it stands now, or `None` if this
/// install has none. READ-ONLY (RF-6): unlike [`roost_db_dir`] it creates,
/// migrates and writes nothing, so a command may use it to find where the engine
/// keeps its sync state without starting one.
///
/// It answers with the dir the engine will use at its next start, not "any dir
/// that mentions this roost" ([`existing_index_dirs`] may list a second one the
/// engine never reads: files written there would never be seen):
/// - the roost has an id: its id dir, once that exists; until then the legacy
///   dir, which `roost_db_dir` renames into the id dir on first use;
/// - no id yet: the legacy path-hash dir that will be migrated;
/// - unreadable id or unresolved ownership: no sync directory is eligible.
///
/// The pairing with `roost_db_dir_in` is pinned by
/// `resolved_index_dir_is_the_dir_the_engine_will_use`.
pub(crate) fn resolved_index_dir(data: &Path, roost_key: &str) -> Option<PathBuf> {
    let vaults = data.join("vaults");
    let _guard = OWNERSHIP.lock().ok()?;
    if let Some(id_name) = existing_roost_dir_name(roost_key).ok()? {
        // The path-hash fallback for a copy is only for local indices. It
        // must never receive delete intents, even if it has an old DocStore.
        if ownership_conflict(data, roost_key, &id_name).is_some() {
            return None;
        }
        let id_dir = vaults.join(&id_name);
        if id_dir.is_dir() {
            return Some(id_dir);
        }
    }
    let legacy_dir = vaults.join(legacy_dir_name(roost_key));
    legacy_dir.is_dir().then_some(legacy_dir)
}

/// Every index dir this install currently holds for `roost_key` — the id-keyed
/// one and the legacy path-hash one — under `<data>/vaults`. READ-ONLY (RF-6):
/// unlike [`roost_db_dir`] it writes no `vault-id.bin` into the roost folder,
/// creates nothing and migrates nothing, so it is the right call for "find this
/// roost's index so it can be deleted". A dir that does not exist is simply
/// absent from the result.
///
/// The id-keyed dir is found two ways: from the folder's `vault-id.bin`, and
/// from the dirs whose marker names this roost key — the second still works
/// when the folder is out of reach (security review L3, 2026-12-13: the GC no
/// longer reclaims such a dir soon after, so a delete that missed it would
/// leave the index and the sync credentials behind indefinitely).
pub(crate) fn existing_index_dirs(data: &Path, roost_key: &str) -> Vec<PathBuf> {
    let vaults = data.join("vaults");
    let mut names = Vec::with_capacity(2);
    // A copied roost never owns the original's `id-<V>` dir, so removing the
    // copy must never target the original's index or sync credentials.
    let Ok(_guard) = OWNERSHIP.lock() else {
        return Vec::new();
    };
    if let Ok(Some(id_name)) = existing_roost_dir_name(roost_key) {
        if ownership_conflict(data, roost_key, &id_name).is_none() {
            names.push(id_name);
        }
    }
    names.push(legacy_dir_name(roost_key));
    let mut dirs: Vec<PathBuf> = names
        .into_iter()
        .map(|name| vaults.join(name))
        .filter(|dir| dir.is_dir())
        .collect();
    for dir in index_dirs_marked_for(&vaults, roost_key) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The index dirs to delete when the user removes `roost_key`:
/// [`existing_index_dirs`] minus any dir ANOTHER registered roost (in
/// `<data>/roosts.json`) still resolves to — by its `vault-id.bin` or by its
/// marker. Two registered keys can name one folder (a moved folder re-added
/// before it was opened, a remapped drive letter); removing one of them must
/// not take the other's index and sync pairing with it. READ-ONLY (RF-6). An
/// unreadable manifest protects nothing extra (the previous behaviour).
pub(crate) fn index_dirs_to_delete(data: &Path, roost_key: &str) -> Vec<PathBuf> {
    let dirs = existing_index_dirs(data, roost_key);
    let removing = normalize_key(roost_key);
    let others: Vec<String> = read_manifest_paths_in(data)
        .into_iter()
        .filter(|k| normalize_key(k) != removing)
        .collect();
    if others.is_empty() {
        return dirs;
    }
    let (in_use, _) = live_index_dir_names(&others);
    let vaults = data.join("vaults");
    let marked_by_others: Vec<PathBuf> = others
        .iter()
        .flat_map(|k| index_dirs_marked_for(&vaults, k))
        .collect();
    dirs.into_iter()
        .filter(|dir| {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            !in_use.contains(&name) && !marked_by_others.contains(dir)
        })
        .collect()
}

/// Index-dir names GC must KEEP for the registered roost paths, and whether
/// every roost's id could be checked (`id-` dirs are deletable only then).
/// READ-ONLY (RF-6): the registered paths come from a manifest the webview can
/// write, so GC must never write into them — it used to call
/// `ensure_vault_id_sync` here and so planted `.corvux/vault-id.bin` in every
/// folder the manifest named.
///
/// A folder roost that is not a reachable directory right now counts as
/// UNRESOLVED, never as resolved-to-the-path-derived-id. The derived id is what
/// `roost_db_dir` would use for a folder it cannot see, but the folder's REAL
/// index dir is named after its `vault-id.bin`, which cannot be read while the
/// folder is out of reach. Trusting the derived id here deleted the open
/// roost's index and sync state (pairing, CRDT history, outbox, render
/// journal) on every iPhone cold launch (2026-12-13): the GC runs before iOS
/// resumes the security-scoped bookmark, and until then `stat` on a folder
/// picked from Files fails. Same for an unplugged drive, an offline network
/// share or a signed-out cloud folder on desktop.
fn live_index_dir_names(registered: &[String]) -> (HashSet<String>, bool) {
    let mut live: HashSet<String> = HashSet::new();
    let mut all_ids_resolved = true;
    for path in registered {
        live.insert(legacy_dir_name(path));
        // Checked before AND after the lookup, so a folder that goes away in
        // between still counts as out of reach.
        let reachable = |p: &str| {
            !is_filesystem_key(p) || crate::sync::vault_id::roost_folder_reachable(Path::new(p))
        };
        let reachable_before = reachable(path);
        match existing_roost_dir_name(path) {
            Ok(Some(name)) => {
                live.insert(name);
            }
            // No id yet: no id-keyed dir can have been named after this folder,
            // so there is nothing of its to keep and nothing is unattributable.
            Ok(None) => {}
            // Could not check (permission, expired grant, I/O error): id-dirs
            // cannot be attributed this run, so none may be removed.
            Err(_) => all_ids_resolved = false,
        }
        if !(reachable_before && reachable(path)) {
            all_ids_resolved = false;
        }
    }
    (live, all_ids_resolved)
}

/// Lowercase-hex encoding of a 16-byte roost id (32 chars).
fn hex32(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn normalize_key(key: &str) -> String {
    // NEW-M1: case-folding is gated on the host filesystem's semantics —
    // mirrors `commands::roost::same_roost_root` (AUDIT-045). Windows/macOS
    // default to case-insensitive filesystems (NTFS, consumer APFS), so
    // `C:/Foo` and `c:\foo` must resolve to one index dir. Linux is
    // case-sensitive: `/home/me/Foo` and `/home/me/foo` are DISTINCT roosts,
    // and folding them here collides their legacy path-hash — which lets the
    // legacy→id migration below `rename` one roost's `graph.db` into the
    // other's id-dir (a real cross-roost data steal). Only the legacy
    // fallback dir is derived from this; the primary id-dir is keyed by the
    // per-roost UUID and is unaffected.
    let slashed = key.replace('\\', "/");
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        slashed.to_lowercase()
    } else {
        slashed
    }
}

/// FNV-1a 64-bit. Deterministic across runs, unlike `DefaultHasher`.
/// Sufficient entropy for filesystem directory names — collisions only
/// matter if two different roost paths hash to the same 16 hex chars,
/// and FNV at 2^64 keyspace makes that overwhelmingly unlikely for the
/// handful of roosts any one user will open.
fn stable_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ── MR-B3: orphaned index-dir GC ─────────────────────────────────────

/// Summary of a startup index-dir GC sweep. Surfaced via `tracing` so a
/// diagnostic export shows what (if anything) was reclaimed.
#[derive(Debug, Default)]
pub struct IndexGcReport {
    /// Directory names removed from `vaults/`.
    pub removed: Vec<String>,
    /// Set when the sweep was skipped wholesale (no manifest / no registered
    /// roosts), carrying the reason. When set, `removed` is empty.
    pub skipped: Option<String>,
    pub errors: Vec<String>,
}

/// Is `name` an `id-`-keyed index dir (`id-` + 32 lowercase-hex, MR-B2)?
fn is_id_dir_name(name: &str) -> bool {
    match name.strip_prefix("id-") {
        Some(hex) => hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => false,
    }
}

/// Is `name` a legacy bare path-hash index dir (`{:016x}` of the FNV hash)?
fn is_legacy_hash_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Does `name` have the shape of a directory [`roost_db_dir`] itself creates
/// (`id-` + 32 hex, or the legacy 16-hex path hash)? Callers that TRUST the
/// contents of a `vaults/` child must require this AND the marker: the marker
/// is a plain file the webview can plant in any roost folder it can write
/// (`write_file`), so the marker alone is not proof the backend wrote it.
pub(crate) fn is_backend_index_dir_name(name: &str) -> bool {
    is_id_dir_name(name) || is_legacy_hash_name(name)
}

/// Decide whether a `vaults/` child dir is an orphaned Corvux index dir safe to
/// delete. Conservative by construction:
///   - Only `id-`-keyed and legacy path-hash dirs carrying the
///     `.corvux-derived-index` marker are candidates. Names alone never prove a
///     directory is derived state; a user roost may legitimately be hex-shaped.
///   - A dir whose name is in `live` (a registered roost's current index) is
///     kept.
///   - Only dirs no roost has opened for [`ORPHAN_MIN_IDLE`] are candidates
///     (marker age). An index in use is never reclaimed, even if the
///     attribution below is wrong on some launch.
///   - `id-` dirs are only deletable when `all_ids_resolved` — i.e. every
///     registered roost's stable id was resolvable this run, so `live` holds the
///     complete set of live id-dir names. If ANY roost's id couldn't be resolved
///     (offline/unmounted/not yet unlocked on iOS), we can't attribute id-dirs,
///     so none are removed.
///   - Legacy dirs are always safe: `live` always includes every registered
///     roost's path-hash (computed from its path, no id needed), so a legacy dir
///     not in `live` matches no registered roost.
fn is_orphaned_index_dir(
    path: &Path,
    name: &str,
    live: &HashSet<String>,
    all_ids_resolved: bool,
    now: SystemTime,
) -> bool {
    // MR-B3: fail closed. Only `roost_db_dir` creates this marker, so a user
    // content directory can never be deleted merely because its name happens
    // to match an index naming convention. Pre-marker indexes are retained and
    // become eligible after the next normal open stamps them.
    if !is_marked_index_dir(path) {
        return false;
    }
    if !idle_long_enough(path, now) {
        return false;
    }
    if live.contains(name) {
        return false;
    }
    if is_id_dir_name(name) {
        return all_ids_resolved;
    }
    if is_legacy_hash_name(name) {
        return true;
    }
    false
}

/// Extract the roost `path` strings from the on-disk manifest JSON
/// (`roosts.json`, a `RoostEntry[]` blob written by the frontend). Returns
/// `None` if the JSON isn't the expected array shape (so the caller can skip the
/// sweep rather than treat "unparseable" as "no roosts").
pub(crate) fn manifest_paths(json: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let arr = v.as_array()?;
    Some(
        arr.iter()
            .filter_map(|e| e.get("path").and_then(|p| p.as_str()).map(str::to_string))
            .collect(),
    )
}

/// MR-B3: at startup, remove orphaned per-roost index dirs under
/// `app_data_dir/vaults/` — dirs whose roost is no longer registered in the
/// manifest. Removing a roost from the registry without the explicit "delete
/// index" action used to orphan its multi-MB `id-…`/legacy index dir forever.
///
/// Safety: the registered set comes from `roosts.json` (the durable manifest
/// mirror). If the manifest is missing/unparseable OR lists zero roosts, the
/// sweep is SKIPPED entirely — we never treat "we don't know the registered
/// set" as "everything is orphaned". Only positively-identified index dirs are
/// removed (see `is_orphaned_index_dir`); user content dirs and unknown dirs are
/// left untouched. Best-effort: per-dir errors are logged, never fatal.
pub fn gc_orphaned_index_dirs(app: &AppHandle) -> IndexGcReport {
    match app.path().app_data_dir() {
        Ok(data) => gc_orphaned_index_dirs_in(&data),
        Err(e) => IndexGcReport {
            skipped: Some(format!("app_data_dir unavailable: {e}")),
            ..IndexGcReport::default()
        },
    }
}

/// [`gc_orphaned_index_dirs`] for an explicit app-data dir, so the whole sweep
/// is testable on a tempdir. The manifest's paths are only READ (RF-6): nothing
/// is ever written into a registered roost folder.
fn gc_orphaned_index_dirs_in(data: &Path) -> IndexGcReport {
    let mut report = IndexGcReport::default();

    // Registered set from the manifest. Missing / unparseable / empty → skip.
    let manifest = data.join("roosts.json");
    let registered: Vec<String> = match std::fs::read_to_string(&manifest) {
        Ok(s) => match manifest_paths(&s) {
            Some(paths) if !paths.is_empty() => paths,
            Some(_) => {
                report.skipped = Some("manifest lists zero roosts".to_string());
                return report;
            }
            None => {
                report.skipped = Some("manifest not in expected array shape".to_string());
                return report;
            }
        },
        Err(_) => {
            report.skipped = Some("no roosts.json manifest".to_string());
            return report;
        }
    };

    // Build the live set: every registered roost's legacy path-hash name
    // (always computable) plus its stable id-dir name (read-only lookup).
    let (live, all_ids_resolved) = live_index_dir_names(&registered);
    let now = SystemTime::now();

    let vaults = data.join("vaults");
    let read_dir = match std::fs::read_dir(&vaults) {
        Ok(r) => r,
        // No vaults/ dir yet (fresh install) → nothing to GC.
        Err(_) => return report,
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !entry.path().is_dir() {
            continue;
        }
        if !is_orphaned_index_dir(&entry.path(), &name, &live, all_ids_resolved, now) {
            continue;
        }
        // SYN-I11: drop the orphan's scoped sync credentials with it.
        crate::sync::store::peer_store::purge_registry_secrets(&entry.path().join("sync"));
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => {
                tracing::info!(dir = %name, "paths::gc: removed orphaned index dir");
                report.removed.push(name);
            }
            Err(e) => report
                .errors
                .push(format!("remove {}: {e}", entry.path().display())),
        }
    }
    report
}

// ── Legacy migrations ───────────────────────────────────────────────

/// Summary of what `run_legacy_migrations` did. Surfaced through
/// `tracing::info!` so users' diagnostic exports show whether a
/// migration ran on their machine (useful for bug reports).
#[derive(Debug, Default)]
pub struct MigrationReport {
    pub models_moved: usize,
    pub crash_logs_moved: usize,
    pub secrets_moved: usize,
    pub errors: Vec<String>,
}

/// AUDIT-043 / 043b / 043c: move files from the three legacy "rogue"
/// data dirs into the canonical `app_data_dir`. Eager-at-boot —
/// called from the tauri `setup` callback after `initialize`. Safe
/// to call multiple times: legacy files are gone after the first
/// successful move, so subsequent calls find nothing to migrate.
///
/// Per-file `rename` is atomic on the same volume. Across volumes
/// we fall back to copy-then-delete; the delete only runs after the
/// copy verifies size, so a power-loss in the middle leaves the
/// source intact and the next launch retries.
///
/// If the destination already has a file with the same name (rare —
/// would mean the user downloaded a fresh model into the new path
/// then a downgrade/upgrade dance left both copies on disk), we
/// LEAVE the source alone and log a warning rather than risk
/// destroying user data.
pub fn run_legacy_migrations() -> MigrationReport {
    let mut report = MigrationReport::default();
    let Some(new_root) = app_data_dir() else {
        report
            .errors
            .push("paths::initialize must run before migrations — skipping".to_string());
        return report;
    };

    // 1. AI models: ProjectDirs("com","Corvux","Corvux")/data_dir/models/
    //    → app_data_dir/models/
    if let Some(legacy_models) = legacy_ai_models_dir() {
        if legacy_models.exists() {
            let new_models = new_root.join("models");
            if let Err(e) = std::fs::create_dir_all(&new_models) {
                report
                    .errors
                    .push(format!("mkdir {}: {e}", new_models.display()));
            } else {
                report.models_moved += move_dir_contents(&legacy_models, &new_models, &mut report);
                // Best-effort: remove the legacy dir if empty after the
                // move. If it still has files we don't recognize, leave
                // them — better a stale dir than data loss.
                let _ = std::fs::remove_dir(&legacy_models);
            }
        }
    }

    // 2. crash.log + rotated copies: BaseDirs::data_dir().join("corvux")/
    //    → app_data_dir/
    if let Some(legacy_crash_dir) = legacy_crash_log_dir() {
        if legacy_crash_dir.exists() {
            for name in CRASH_LOG_FILES {
                let from = legacy_crash_dir.join(name);
                if !from.exists() {
                    continue;
                }
                let to = new_root.join(name);
                match move_file_safely(&from, &to) {
                    Ok(true) => report.crash_logs_moved += 1,
                    Ok(false) => {} // destination already populated, source preserved
                    Err(e) => report.errors.push(e),
                }
            }
            // Don't remove the legacy crash dir blindly — it may still
            // hold session markers or other state we haven't migrated
            // yet. Leave it; the absence of crash.log there is enough
            // to prevent re-migration.
        }
    }

    // 3. Mobile secret store: ProjectDirs("com","corvuxmindware","corvux")/
    //    data_dir/.corvux/ → app_data_dir/secrets/
    //    (Mobile-only paths; on desktop the legacy path is unrelated to
    //    secret storage and we leave it alone.)
    #[cfg(any(target_os = "android", target_os = "ios"))]
    if let Some(legacy_secrets) = legacy_mobile_secret_dir() {
        let from_dir = legacy_secrets.join(".corvux");
        if from_dir.exists() {
            let to_dir = new_root.join("secrets").join(".corvux");
            if let Err(e) = std::fs::create_dir_all(&to_dir) {
                report
                    .errors
                    .push(format!("mkdir {}: {e}", to_dir.display()));
            } else {
                for name in MOBILE_SECRET_FILES {
                    let from = from_dir.join(name);
                    if !from.exists() {
                        continue;
                    }
                    let to = to_dir.join(name);
                    match move_file_safely(&from, &to) {
                        Ok(true) => report.secrets_moved += 1,
                        Ok(false) => {}
                        Err(e) => report.errors.push(e),
                    }
                }
            }
        }
    }

    report
}

/// Files we know about in the legacy crash-log dir. Anything else gets
/// left alone — we don't want to move unrelated files (e.g. a future
/// `corvux/` install puts state there for some other reason).
const CRASH_LOG_FILES: &[&str] = &["crash.log", "crash.log.1", "crash.log.2", "crash.log.3"];

#[allow(dead_code)] // referenced only inside #[cfg(mobile)] block above
const MOBILE_SECRET_FILES: &[&str] = &[".enc-seed", "encrypted-secrets.json"];

fn legacy_ai_models_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "Corvux", "Corvux").map(|p| p.data_dir().join("models"))
}

fn legacy_crash_log_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.data_dir().join("corvux"))
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn legacy_mobile_secret_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("com", "corvuxmindware", "corvux")
        .map(|p| p.data_dir().to_path_buf())
}

/// Move every direct child of `from` into `to`. Returns the count
/// moved. Errors per-file get pushed into the report but don't abort
/// the whole migration — a partial migration is still progress.
fn move_dir_contents(from: &Path, to: &Path, report: &mut MigrationReport) -> usize {
    let entries = match std::fs::read_dir(from) {
        Ok(e) => e,
        Err(e) => {
            report
                .errors
                .push(format!("read_dir {}: {e}", from.display()));
            return 0;
        }
    };
    let mut moved = 0_usize;
    for entry in entries.flatten() {
        let src = entry.path();
        let name = entry.file_name();
        let dst = to.join(&name);
        if src.is_dir() {
            // Recurse for per-model subdirectories (e.g. `nomic-...`).
            if let Err(e) = std::fs::create_dir_all(&dst) {
                report.errors.push(format!("mkdir {}: {e}", dst.display()));
                continue;
            }
            moved += move_dir_contents(&src, &dst, report);
            let _ = std::fs::remove_dir(&src); // best-effort cleanup of now-empty source
        } else {
            match move_file_safely(&src, &dst) {
                Ok(true) => moved += 1,
                Ok(false) => {} // skipped — destination already populated
                Err(e) => report.errors.push(e),
            }
        }
    }
    moved
}

/// Move one file from `from` to `to`. Returns `Ok(true)` on a real
/// move, `Ok(false)` if the destination already exists (we don't
/// overwrite), and `Err` for I/O failure.
///
/// Uses `rename` for the same-volume fast path (atomic). Falls back
/// to copy-then-delete when `rename` fails with `EXDEV` (cross-device
/// link) — the delete only runs after the copy succeeds AND the
/// destination size matches the source, so a partial copy never
/// loses the source.
fn move_file_safely(from: &Path, to: &Path) -> Result<bool, String> {
    if to.exists() {
        tracing::warn!(
            from = %from.display(),
            to = %to.display(),
            "paths::migrate: destination already exists — leaving source intact"
        );
        return Ok(false);
    }
    if let Err(e) = std::fs::rename(from, to) {
        // Any rename failure falls through to copy+verify+delete. The
        // most common cause is cross-volume (EXDEV on Unix; a different
        // error code on Windows) — `rename` can't span volumes on most
        // filesystems. Logging at debug level so a typical migration
        // doesn't spam warn-level logs.
        tracing::debug!(
            from = %from.display(),
            to = %to.display(),
            error = %e,
            "paths::migrate: rename failed, falling back to copy+verify+delete"
        );
        let src_size = std::fs::metadata(from)
            .map(|m| m.len())
            .map_err(|e| format!("stat {}: {e}", from.display()))?;
        std::fs::copy(from, to)
            .map_err(|e| format!("copy {} → {}: {e}", from.display(), to.display()))?;
        let dst_size = std::fs::metadata(to)
            .map(|m| m.len())
            .map_err(|e| format!("stat {}: {e}", to.display()))?;
        if src_size != dst_size {
            // Don't delete source — destination is corrupt.
            let _ = std::fs::remove_file(to);
            return Err(format!(
                "size mismatch after copy of {}: src={} dst={}",
                from.display(),
                src_size,
                dst_size
            ));
        }
        std::fs::remove_file(from).map_err(|e| format!("remove source {}: {e}", from.display()))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_is_slash_insensitive_everywhere() {
        // Backslash/forward-slash always fold, on every platform.
        assert_eq!(normalize_key("a\\b\\c"), normalize_key("a/b/c"));
    }

    #[test]
    fn normalize_case_folding_is_platform_gated() {
        // NEW-M1: case-folding only on case-insensitive filesystems.
        let foo = normalize_key("/home/me/Foo");
        let lower = normalize_key("/home/me/foo");
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            assert_eq!(foo, lower, "Windows/macOS must case-fold");
        } else {
            assert_ne!(
                foo, lower,
                "Linux is case-sensitive — distinct-case roosts must NOT collide \
                 (else the legacy→id migration steals one roost's index)"
            );
        }
    }

    #[test]
    fn stable_hash_is_deterministic() {
        assert_eq!(stable_hash("hello"), stable_hash("hello"));
        assert_ne!(stable_hash("a"), stable_hash("b"));
    }

    // ── MR-B2: stable, relocation-proof roost dir keying ──────────

    #[test]
    fn hex32_encodes_16_bytes_lowercase() {
        assert_eq!(hex32(&[0u8; 16]), "0".repeat(32));
        let mut b = [0u8; 16];
        b[0] = 0xab;
        b[15] = 0x0f;
        let s = hex32(&b);
        assert_eq!(s.len(), 32);
        assert!(s.starts_with("ab") && s.ends_with("0f"), "got {s}");
    }

    #[test]
    fn stable_roost_dir_name_is_prefixed_and_stable() {
        // A real roost dir yields a stable, `id-`-prefixed name derived from
        // its vault-id.bin — so the index dir survives a folder move.
        let dir = tempfile::TempDir::new().unwrap();
        let key = dir.path().display().to_string();
        let a = stable_roost_dir_name(&key).expect("real dir yields an id");
        let b = stable_roost_dir_name(&key).expect("id is stable across calls");
        assert_eq!(a, b);
        assert!(a.starts_with("id-"), "prefixed: {a}");
        assert_eq!(a.len(), "id-".len() + 32, "id- + 32 hex chars");
    }

    #[test]
    fn stable_roost_dir_name_differs_per_roost() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        assert_ne!(
            stable_roost_dir_name(&a.path().display().to_string()),
            stable_roost_dir_name(&b.path().display().to_string()),
        );
    }

    // ── MR-B3: orphaned index-dir GC classification ───────────────

    #[test]
    fn gc_recognizes_id_and_legacy_dir_shapes() {
        assert!(is_id_dir_name(&format!("id-{}", "a".repeat(32))));
        assert!(!is_id_dir_name(&format!("id-{}", "a".repeat(31)))); // wrong len
        assert!(!is_id_dir_name(&format!("id-{}", "g".repeat(32)))); // non-hex
        assert!(!is_id_dir_name("id-short"));
        assert!(!is_id_dir_name("My Notes"));

        assert!(is_legacy_hash_name(&"0".repeat(16)));
        assert!(is_legacy_hash_name("0123456789abcdef"));
        assert!(!is_legacy_hash_name("0123456789abcde")); // 15 chars
        assert!(!is_legacy_hash_name("My Notes")); // slug, not hex
    }

    #[test]
    fn gc_keeps_live_and_content_dirs_removes_orphans() {
        let root = tempfile::tempdir().unwrap();
        let marked = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(INDEX_DIR_MARKER), b"marker").unwrap();
            // Idle long enough that only the attribution rules decide here
            // (the idle gate has its own tests).
            age_marker(&path, LONG_AGO);
            path
        };
        let now = std::time::SystemTime::now();
        let id_live = format!("id-{}", "a".repeat(32));
        let id_orphan = format!("id-{}", "b".repeat(32));
        let legacy_live = "0".repeat(16);
        let legacy_orphan = "1".repeat(16);
        let mut live = HashSet::new();
        live.insert(id_live.clone());
        live.insert(legacy_live.clone());

        // Live index dirs are kept regardless of resolution state.
        assert!(!is_orphaned_index_dir(
            &marked(&id_live),
            &id_live,
            &live,
            true,
            now
        ));
        assert!(!is_orphaned_index_dir(
            &marked(&legacy_live),
            &legacy_live,
            &live,
            true,
            now
        ));

        // Content is NEVER a candidate, including the exact shape of both
        // index naming schemes. Directory names alone cannot authorize delete.
        let human = root.path().join("My Notes");
        let hex_content = root.path().join(&legacy_orphan);
        let id_content = root.path().join(&id_orphan);
        std::fs::create_dir_all(&human).unwrap();
        std::fs::create_dir_all(&hex_content).unwrap();
        std::fs::create_dir_all(&id_content).unwrap();
        assert!(!is_orphaned_index_dir(&human, "My Notes", &live, true, now));
        assert!(!is_orphaned_index_dir(
            &hex_content,
            &legacy_orphan,
            &live,
            true,
            now
        ));
        assert!(!is_orphaned_index_dir(
            &id_content,
            &id_orphan,
            &live,
            true,
            now
        ));

        // Orphan id-dir: removable only when all ids resolved.
        let marked_id_orphan = marked(&id_orphan);
        assert!(is_orphaned_index_dir(
            &marked_id_orphan,
            &id_orphan,
            &live,
            true,
            now
        ));
        assert!(!is_orphaned_index_dir(
            &marked_id_orphan,
            &id_orphan,
            &live,
            false,
            now
        ));

        // Orphan legacy dir: always removable (path-hash is in `live` for every
        // registered roost, so a miss means it matches none of them).
        let marked_legacy_orphan = marked(&legacy_orphan);
        assert!(is_orphaned_index_dir(
            &marked_legacy_orphan,
            &legacy_orphan,
            &live,
            true,
            now
        ));
        assert!(is_orphaned_index_dir(
            &marked_legacy_orphan,
            &legacy_orphan,
            &live,
            false,
            now
        ));
    }

    #[test]
    fn gc_manifest_paths_parses_entries_and_rejects_non_arrays() {
        let json =
            r#"[{"id":"v1","path":"/a/roost","displayName":"A"},{"id":"v2","path":"/b/roost"}]"#;
        assert_eq!(
            manifest_paths(json),
            Some(vec!["/a/roost".to_string(), "/b/roost".to_string()])
        );
        // Empty array parses to an empty vec (caller treats as "skip").
        assert_eq!(manifest_paths("[]"), Some(vec![]));
        // Non-array shapes → None (caller skips rather than assuming zero roosts).
        assert_eq!(manifest_paths("{}"), None);
        assert_eq!(manifest_paths("not json"), None);
    }

    // ── RF-6: GC and "find the index" never write into a roost folder ─────

    fn marked_index_dir(vaults: &Path, name: &str) -> PathBuf {
        let path = vaults.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(INDEX_DIR_MARKER), b"marker").unwrap();
        path
    }

    /// Everything inside `dir`, recursively, as relative paths — to prove a
    /// folder was not touched at all.
    fn tree_of(dir: &Path) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                out.push(p.strip_prefix(base).unwrap().display().to_string());
                if p.is_dir() {
                    walk(base, &p, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    /// The startup GC used to call the creating id resolver on every path the
    /// (webview-writable) manifest lists. Prove it now leaves every listed
    /// folder exactly as it found it, and still reclaims the real orphans.
    #[test]
    fn gc_never_writes_into_a_registered_roost_folder() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");

        // Roost A was opened before: it already has an id (and an index dir).
        let a = tempfile::tempdir().unwrap();
        let a_key = a.path().display().to_string();
        let a_id_dir = stable_roost_dir_name(&a_key).expect("a has an id");
        let a_id_file = a.path().join(".corvux").join("vault-id.bin");
        let a_id_before = std::fs::read(&a_id_file).unwrap();
        // Roost B is a plain folder the manifest names; Corvux never opened it.
        let b = tempfile::tempdir().unwrap();
        std::fs::write(b.path().join("note.md"), "# mine").unwrap();
        let b_before = tree_of(b.path());
        // Roost C is a listed path that is not there (an unplugged drive).
        let c_key = data.path().join("not-there").display().to_string();

        let manifest: Vec<_> = [&a_key, &b.path().display().to_string(), &c_key]
            .iter()
            .map(|p| serde_json::json!({ "path": p }))
            .collect();
        std::fs::write(
            data.path().join("roosts.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let live_dir = marked_index_dir(&vaults, &a_id_dir);
        let unattributable_id = marked_index_dir(&vaults, &format!("id-{}", "b".repeat(32)));
        let orphan_legacy = marked_index_dir(&vaults, &"1".repeat(16));
        for dir in [&live_dir, &unattributable_id, &orphan_legacy] {
            age_marker(dir, LONG_AGO);
        }

        let report = gc_orphaned_index_dirs_in(data.path());

        assert!(report.skipped.is_none(), "{:?}", report.skipped);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(live_dir.is_dir(), "A's live index is kept");
        // C can't be reached, so its id (and so its index dir's name) is
        // unknown: this id dir may be C's own index. It must be kept. (Until
        // 2026-12-13 this asserted the opposite — the bug that wiped the
        // iPhone's pairing on every cold launch.)
        assert!(
            unattributable_id.is_dir(),
            "an id dir is kept while a listed roost can't be checked"
        );
        assert!(!orphan_legacy.exists(), "an orphan legacy dir is reclaimed");
        // The point of RF-6:
        assert_eq!(
            tree_of(b.path()),
            b_before,
            "B was not touched (no .corvux)"
        );
        assert!(!b.path().join(".corvux").exists());
        assert_eq!(std::fs::read(&a_id_file).unwrap(), a_id_before);
        assert!(!data.path().join("not-there").exists());
    }

    #[test]
    fn live_names_come_from_a_read_only_lookup_and_match_the_creating_name() {
        // A roost with an id: the read-only name equals what the creating
        // resolver (used when the roost is opened) produces.
        let opened = tempfile::tempdir().unwrap();
        let opened_key = opened.path().display().to_string();
        let created = stable_roost_dir_name(&opened_key).unwrap();
        let (live, resolved) = live_index_dir_names(std::slice::from_ref(&opened_key));
        assert!(resolved);
        assert!(live.contains(&created), "{live:?}");
        assert!(live.contains(&legacy_dir_name(&opened_key)));

        // A roost with no id yet: only the legacy name is live and NOTHING is
        // written — whereas the creating resolver, given the same folder,
        // does write `.corvux/vault-id.bin` (the behaviour GC must not have).
        let fresh = tempfile::tempdir().unwrap();
        let fresh_key = fresh.path().display().to_string();
        let (live, resolved) = live_index_dir_names(std::slice::from_ref(&fresh_key));
        assert!(resolved);
        assert_eq!(live.len(), 1);
        assert!(!fresh.path().join(".corvux").exists(), "read-only");
        let _ = stable_roost_dir_name(&fresh_key);
        assert!(
            fresh.path().join(".corvux").join("vault-id.bin").exists(),
            "contrast: the creating resolver writes the id"
        );
    }

    #[test]
    fn existing_index_dirs_finds_both_names_and_creates_nothing() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let roost = tempfile::tempdir().unwrap();
        let key = roost.path().display().to_string();
        let id_name = stable_roost_dir_name(&key).unwrap();
        let id_dir = marked_index_dir(&vaults, &id_name);
        stamp_index_marker(&id_dir, &key).unwrap();
        let legacy_dir = marked_index_dir(&vaults, &legacy_dir_name(&key));
        // A neighbour's index must not be returned.
        let other = marked_index_dir(&vaults, &"2".repeat(16));

        let found = existing_index_dirs(data.path(), &key);
        assert_eq!(found, vec![id_dir.clone(), legacy_dir.clone()]);
        assert!(!found.contains(&other));

        // Nothing there yet → empty, and no folder or id is created.
        let fresh = tempfile::tempdir().unwrap();
        let none = existing_index_dirs(data.path(), &fresh.path().display().to_string());
        assert!(none.is_empty(), "{none:?}");
        assert!(!fresh.path().join(".corvux").exists());
        assert!(!data.path().join("vaults").join("id-").exists());
    }

    /// Audit round A, finding 4: the delete flow writes its intents (sync off)
    /// into the dir `resolved_index_dir` names, and the engine reads the dir
    /// `roost_db_dir` names. They must be the SAME dir in every state an install
    /// can be in, or an intent is never seen.
    #[test]
    fn ga_resolved_index_dir_is_the_dir_the_engine_will_use() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let roost = tempfile::tempdir().unwrap();
        let key = roost.path().display().to_string();

        // (1) Never opened: nothing resolves, and asking creates nothing.
        assert_eq!(resolved_index_dir(data.path(), &key), None);
        assert!(!vaults.exists());
        assert!(!roost.path().join(".corvux").exists(), "read-only (RF-6)");

        // (2) A legacy path-hash dir with sync state and no id yet: it IS where
        // the engine will find the state (its first open renames it into the id
        // dir, state and all).
        let legacy = marked_index_dir(&vaults, &legacy_dir_name(&key));
        std::fs::create_dir_all(legacy.join("sync").join("docs")).unwrap();
        assert_eq!(
            resolved_index_dir(data.path(), &key),
            Some(legacy.clone()),
            "no id yet: the legacy dir"
        );
        let engine_dir = roost_db_dir_in(data.path(), &key).unwrap();
        assert_ne!(engine_dir, legacy, "the engine migrates it into the id dir");
        assert!(
            engine_dir.join("sync").join("docs").is_dir(),
            "the state the flow looked at is the state the engine reads"
        );

        // (3) After the migration the id dir is the answer, and it matches.
        assert_eq!(
            resolved_index_dir(data.path(), &key),
            Some(engine_dir.clone())
        );
        assert_eq!(roost_db_dir_in(data.path(), &key).unwrap(), engine_dir);
    }

    /// Audit round A, finding 4 (the two-dirs case): an id dir WITHOUT sync
    /// state next to a legacy dir WITH sync state (graph init made the id dir
    /// before the first sync). The engine reads the id dir, so the flow must NOT
    /// answer with the legacy one (`existing_index_dirs` + "first with a
    /// DocStore" did, and an intent written there was never seen).
    #[test]
    fn ga_resolved_index_dir_never_prefers_a_dir_the_engine_does_not_read() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let roost = tempfile::tempdir().unwrap();
        let key = roost.path().display().to_string();
        let id_dir = marked_index_dir(&vaults, &stable_roost_dir_name(&key).unwrap());
        stamp_index_marker(&id_dir, &key).unwrap();
        let legacy = marked_index_dir(&vaults, &legacy_dir_name(&key));
        std::fs::create_dir_all(legacy.join("sync").join("docs")).unwrap();

        // The old rule found the legacy dir (the only one with a DocStore).
        let old_rule = existing_index_dirs(data.path(), &key)
            .into_iter()
            .map(|d| d.join("sync"))
            .find(|d| d.join("docs").is_dir());
        assert_eq!(old_rule, Some(legacy.join("sync")), "the bug being pinned");

        // What the engine reads:
        let engine_dir = roost_db_dir_in(data.path(), &key).unwrap();
        assert_eq!(engine_dir, id_dir);
        assert_eq!(resolved_index_dir(data.path(), &key), Some(engine_dir));
    }

    // ── 2026-12-13: GC must never delete the index of a roost still in use ──

    /// Older than `ORPHAN_MIN_IDLE`, so only the attribution rules decide.
    const LONG_AGO: std::time::Duration = std::time::Duration::from_secs(60 * 24 * 60 * 60);

    /// Backdate an index dir's marker, as if no roost had opened it for `age`.
    fn age_marker(dir: &Path, age: std::time::Duration) {
        let marker = std::fs::File::options()
            .write(true)
            .open(dir.join(INDEX_DIR_MARKER))
            .unwrap();
        marker
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    fn write_manifest(data: &Path, paths: &[&str]) {
        let manifest: Vec<_> = paths
            .iter()
            .map(|p| serde_json::json!({ "path": p }))
            .collect();
        std::fs::write(
            data.join("roosts.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
    }

    /// The iPhone field bug (2026-12-13): the startup GC runs before iOS lets
    /// the app into a folder picked from Files, so the roost cannot be seen
    /// yet. Its index dir — which also holds the sync state: pairing, CRDT
    /// history, outbox — must be kept, not deleted as an orphan. Same for an
    /// unplugged drive, an offline share or a signed-out cloud folder.
    #[test]
    fn gc_keeps_the_index_of_a_roost_it_cannot_reach() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let parent = tempfile::tempdir().unwrap();
        let roost = parent.path().join("Brain-Dump");
        std::fs::create_dir_all(&roost).unwrap();
        let key = roost.display().to_string();
        let id_name = stable_roost_dir_name(&key).expect("an opened roost has an id");
        let live_dir = marked_index_dir(&vaults, &id_name);
        std::fs::create_dir_all(live_dir.join("sync")).unwrap();
        std::fs::write(live_dir.join("sync").join("peers.bin"), b"paired").unwrap();
        // Even an index idle for months stays while its roost can't be checked.
        age_marker(&live_dir, LONG_AGO);
        write_manifest(data.path(), &[&key]);

        // The folder is out of reach this launch.
        std::fs::rename(&roost, parent.path().join("elsewhere")).unwrap();

        let report = gc_orphaned_index_dirs_in(data.path());
        assert!(report.removed.is_empty(), "removed {:?}", report.removed);
        assert!(
            live_dir.join("sync").join("peers.bin").is_file(),
            "the roost's pairing must survive a launch where its folder is out of reach"
        );
    }

    /// The exact iOS shape: the folder exists but `stat` is refused (EPERM on
    /// iOS before the security-scoped bookmark is resumed; EACCES here).
    #[cfg(unix)]
    #[test]
    fn gc_keeps_the_index_of_a_roost_it_may_not_look_into() {
        use std::os::unix::fs::PermissionsExt;

        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let parent = tempfile::tempdir().unwrap();
        let locked = parent.path().join("locked");
        let roost = locked.join("Brain-Dump");
        std::fs::create_dir_all(&roost).unwrap();
        let key = roost.display().to_string();
        let id_name = stable_roost_dir_name(&key).unwrap();
        let live_dir = marked_index_dir(&vaults, &id_name);
        age_marker(&live_dir, LONG_AGO);
        write_manifest(data.path(), &[&key]);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused = std::fs::metadata(&roost).is_err();
        let report = if refused {
            Some(gc_orphaned_index_dirs_in(data.path()))
        } else {
            None // running as root: the refusal can't be simulated here
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        if let Some(report) = report {
            assert!(report.removed.is_empty(), "removed {:?}", report.removed);
            assert!(
                live_dir.is_dir(),
                "a roost we may not look into keeps its index"
            );
        }
    }

    /// Second, independent layer: whatever the attribution says, an index dir
    /// that a roost opened recently is never reclaimed. `roost_db_dir`
    /// rewrites the marker on every open, so an index in use stays fresh.
    #[test]
    fn gc_never_removes_an_index_used_recently() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let roost = tempfile::tempdir().unwrap();
        write_manifest(data.path(), &[&roost.path().display().to_string()]);

        let id_dir = marked_index_dir(&vaults, &format!("id-{}", "c".repeat(32)));
        let legacy_dir = marked_index_dir(&vaults, &"3".repeat(16));

        let report = gc_orphaned_index_dirs_in(data.path());
        assert!(report.removed.is_empty(), "removed {:?}", report.removed);
        assert!(
            id_dir.is_dir() && legacy_dir.is_dir(),
            "fresh markers are kept"
        );

        age_marker(&id_dir, LONG_AGO);
        age_marker(&legacy_dir, LONG_AGO);
        let report = gc_orphaned_index_dirs_in(data.path());
        assert_eq!(report.removed.len(), 2, "{:?}", report.removed);
        assert!(
            !id_dir.exists() && !legacy_dir.exists(),
            "idle orphans are reclaimed"
        );
    }

    /// `roost_db_dir` re-stamps the marker, which is what keeps an index in use
    /// out of the GC's reach.
    #[test]
    fn opening_a_roost_refreshes_its_marker() {
        let dir = tempfile::tempdir().unwrap();
        let index = marked_index_dir(dir.path(), "x");
        age_marker(&index, LONG_AGO);
        // One day after that last use: not idle long enough yet.
        let a_day_later =
            std::time::SystemTime::now() - LONG_AGO + std::time::Duration::from_secs(86_400);
        assert!(!idle_long_enough(&index, a_day_later));
        assert!(idle_long_enough(&index, std::time::SystemTime::now()));
        stamp_index_marker(&index, "/notes").unwrap();
        assert!(!idle_long_enough(&index, std::time::SystemTime::now()));
    }

    /// Security review L3: deleting a roost whose folder can't be read right
    /// now (iOS before the bookmark resumes, an unplugged drive) must still
    /// find its id-keyed index — by the roost key its marker records.
    #[test]
    fn deleting_finds_the_index_of_a_roost_it_cannot_reach() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let gone = data.path().join("unplugged-drive").join("Notes");
        let gone_key = gone.to_string_lossy().to_string();
        let mine = vaults.join(format!("id-{}", "a".repeat(32)));
        let other = vaults.join(format!("id-{}", "b".repeat(32)));
        let unmarked = vaults.join(format!("id-{}", "c".repeat(32)));
        for dir in [&mine, &other, &unmarked] {
            std::fs::create_dir_all(dir).unwrap();
        }
        stamp_index_marker(&mine, &gone_key).unwrap();
        stamp_index_marker(&other, "/some/other/roost").unwrap();
        std::fs::write(
            unmarked.join(INDEX_DIR_MARKER),
            b"corvux-derived-index-v1\n",
        )
        .unwrap();
        assert!(!gone.exists(), "the roost folder is out of reach");

        let found = existing_index_dirs(data.path(), &gone_key);
        assert_eq!(
            found,
            vec![mine.clone()],
            "only its own dir, found by marker"
        );
        assert!(existing_index_dirs(data.path(), "/never/opened").is_empty());
    }

    /// Security re-review (2026-12-13): removing one roost must not delete an
    /// index another registered roost still uses — here a folder that moved:
    /// the old key (out of reach) still marks the dir, the new key's folder
    /// resolves to it by its id.
    #[test]
    fn removing_a_roost_keeps_an_index_another_registered_roost_uses() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let moved_to = tempfile::tempdir().unwrap();
        let new_key = moved_to.path().display().to_string();
        let old_key = data
            .path()
            .join("old-place")
            .join("Notes")
            .display()
            .to_string();
        let shared = marked_index_dir(&vaults, &stable_roost_dir_name(&new_key).unwrap());
        stamp_index_marker(&shared, &old_key).unwrap(); // last opened as old_key
        write_manifest(data.path(), &[&old_key, &new_key]);

        assert!(existing_index_dirs(data.path(), &old_key).contains(&shared));
        assert!(
            index_dirs_to_delete(data.path(), &old_key).is_empty(),
            "the other roost's index stays"
        );
        // Once the new key is gone from the list too, it is the old key's alone.
        write_manifest(data.path(), &[&old_key]);
        assert_eq!(index_dirs_to_delete(data.path(), &old_key), vec![shared]);
    }

    /// An Android SAF roost is a provider URI, not a folder path: it is never
    /// "out of reach", its index is named from the URI, and it must not stop
    /// the GC from reclaiming genuine orphans.
    #[test]
    fn gc_treats_a_provider_uri_roost_as_resolvable() {
        let data = tempfile::tempdir().unwrap();
        let vaults = data.path().join("vaults");
        let uri = "content://com.android.externalstorage.documents/tree/primary%3ANotes";
        write_manifest(data.path(), &[uri]);
        let saf_name = existing_roost_dir_name(uri).unwrap().unwrap();
        let saf_dir = marked_index_dir(&vaults, &saf_name);
        let orphan = marked_index_dir(&vaults, &format!("id-{}", "d".repeat(32)));
        age_marker(&saf_dir, LONG_AGO);
        age_marker(&orphan, LONG_AGO);

        let report = gc_orphaned_index_dirs_in(data.path());
        assert!(saf_dir.is_dir(), "the SAF roost's own index is kept");
        assert!(
            !orphan.exists(),
            "a real orphan is still reclaimed: {report:?}"
        );
    }

    #[test]
    fn only_a_saf_uri_is_a_non_path_key() {
        assert!(!is_filesystem_key(
            "content://com.android.externalstorage.documents/tree/x"
        ));
        assert!(is_filesystem_key("/var/mobile/Notes"));
        assert!(is_filesystem_key("C:\\Users\\a\\Notes"));
        // An unexpected scheme is treated as a path: it won't stat, so it
        // reads as out of reach and its index is KEPT (the safe answer).
        assert!(is_filesystem_key("file:///var/mobile/Notes"));
    }

    /// A marker that is a symlink (to an old file) never ages a dir into
    /// deletion: only a plain file this module wrote counts.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_marker_never_ages_a_dir() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("id-x");
        std::fs::create_dir_all(&dir).unwrap();
        let old = data.path().join("old-file");
        std::fs::write(&old, b"x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - LONG_AGO)
            .unwrap();
        std::os::unix::fs::symlink(&old, dir.join(INDEX_DIR_MARKER)).unwrap();
        assert!(!idle_long_enough(&dir, std::time::SystemTime::now()));
    }

    // ── AUDIT-043 migration tests ─────────────────────────────────
    //
    // These exercise `move_file_safely` and `move_dir_contents`
    // directly so we don't need a Tauri AppHandle. The legacy-path
    // lookups (`legacy_ai_models_dir` etc.) are not unit-tested
    // because their return values depend on the host OS's data-dir
    // layout, which is exactly what we're decoupling from.

    use tempfile::TempDir;

    #[test]
    fn move_file_safely_renames_when_destination_is_empty() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, b"payload").unwrap();
        let moved = move_file_safely(&src, &dst).unwrap();
        assert!(moved);
        assert!(!src.exists(), "source should be gone");
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload");
    }

    #[test]
    fn move_file_safely_preserves_source_when_destination_exists() {
        // AUDIT-043: explicit invariant — the migration must never
        // overwrite a pre-existing destination file. The user could
        // have downloaded a fresh copy at the new path; we'd destroy
        // it if we blindly renamed over.
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, b"old").unwrap();
        std::fs::write(&dst, b"new").unwrap();
        let moved = move_file_safely(&src, &dst).unwrap();
        assert!(!moved, "should report skipped");
        assert_eq!(std::fs::read(&src).unwrap(), b"old", "source preserved");
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"new",
            "destination preserved"
        );
    }

    #[test]
    fn move_dir_contents_recurses_into_subdirs() {
        // The model layout is `models/<model-name>/{model.onnx,
        // tokenizer.json}` — the migration must recurse one level
        // into the per-model subdir, not just the top-level files.
        let root = TempDir::new().unwrap();
        let from = root.path().join("legacy");
        let to = root.path().join("new");
        std::fs::create_dir_all(from.join("nomic-embed-text-v1.5")).unwrap();
        std::fs::write(
            from.join("nomic-embed-text-v1.5").join("model.onnx"),
            b"onnx-bytes",
        )
        .unwrap();
        std::fs::write(
            from.join("nomic-embed-text-v1.5").join("tokenizer.json"),
            b"tokenizer-bytes",
        )
        .unwrap();
        std::fs::create_dir_all(&to).unwrap();

        let mut report = MigrationReport::default();
        let moved = move_dir_contents(&from, &to, &mut report);
        assert_eq!(moved, 2, "model.onnx + tokenizer.json");
        assert!(report.errors.is_empty(), "no errors: {:?}", report.errors);
        assert!(to.join("nomic-embed-text-v1.5").join("model.onnx").exists());
        assert!(to
            .join("nomic-embed-text-v1.5")
            .join("tokenizer.json")
            .exists());
        // Source files are gone; the per-model subdir is gone (best-effort
        // cleanup); the legacy `models/` parent stays — the migration
        // caller (`run_legacy_migrations`) handles top-level cleanup.
        assert!(!from.join("nomic-embed-text-v1.5").exists());
    }

    #[test]
    fn move_dir_contents_idempotent_on_second_call() {
        // First call moves everything. Second call finds the source
        // empty and is a no-op — what makes the migration safe to
        // run on every boot without a marker file.
        let root = TempDir::new().unwrap();
        let from = root.path().join("legacy");
        let to = root.path().join("new");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("file.bin"), b"x").unwrap();
        std::fs::create_dir_all(&to).unwrap();

        let mut r1 = MigrationReport::default();
        assert_eq!(move_dir_contents(&from, &to, &mut r1), 1);
        let mut r2 = MigrationReport::default();
        assert_eq!(move_dir_contents(&from, &to, &mut r2), 0, "no-op");
        assert!(r2.errors.is_empty());
    }

    #[test]
    fn move_dir_contents_partial_with_existing_destination() {
        // Realistic upgrade scenario: user had the model at the old
        // path AND somehow ended up with a stale copy at the new path
        // (downgrade/upgrade dance). Migration must move only what
        // isn't already there.
        let root = TempDir::new().unwrap();
        let from = root.path().join("legacy");
        let to = root.path().join("new");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a.bin"), b"a-from").unwrap();
        std::fs::write(from.join("b.bin"), b"b-from").unwrap();
        std::fs::write(to.join("a.bin"), b"a-to-pre-existing").unwrap();

        let mut report = MigrationReport::default();
        let moved = move_dir_contents(&from, &to, &mut report);
        assert_eq!(moved, 1, "only b.bin moves; a.bin preserved at both ends");
        assert_eq!(std::fs::read(from.join("a.bin")).unwrap(), b"a-from");
        assert_eq!(
            std::fs::read(to.join("a.bin")).unwrap(),
            b"a-to-pre-existing"
        );
        assert!(!from.join("b.bin").exists());
        assert_eq!(std::fs::read(to.join("b.bin")).unwrap(), b"b-from");
    }

    // ── SYN-I11 / Area B: copied roost folders sharing vault-id.bin ──

    fn copy_vault_id(from: &Path, to: &Path) {
        std::fs::create_dir_all(to.join(".corvux")).unwrap();
        let bytes = std::fs::read(from.join(".corvux/vault-id.bin")).unwrap();
        std::fs::write(to.join(".corvux/vault-id.bin"), bytes).unwrap();
    }

    /// Task 1: a copied roost folder shares `vault-id.bin` with a live original.
    /// The copy is detected, isolated into its own path-hash dir (leaving the
    /// original's `id-<V>` index, marker and pairings untouched), and its
    /// `vault-id.bin` is NEVER silently modified. The original stays unlocked.
    #[test]
    fn offline_owner_does_not_transfer_to_its_backup() {
        let data = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let original = root.path().join("Original");
        let backup = root.path().join("Backup");
        let offline = root.path().join("Temporary mount outage");
        std::fs::create_dir_all(&original).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let a = original.to_str().unwrap();
        let b = backup.to_str().unwrap();
        let state = roost_db_dir_in(data.path(), a).unwrap();
        let marker = state.join(INDEX_DIR_MARKER);
        let before = std::fs::read(&marker).unwrap();
        std::fs::create_dir_all(state.join("sync")).unwrap();
        for artifact in ["peers.bin", "outbox.bin", "docs"] {
            std::fs::write(state.join("sync").join(artifact), b"owner").unwrap();
        }
        copy_vault_id(&original, &backup);
        let local = roost_db_dir_in(data.path(), b).unwrap();
        assert_ne!(local, state);
        std::fs::rename(&original, &offline).unwrap();
        // No manifest is required. Repeated opens after restart use only disk evidence.
        assert!(copied_roost_owner_in(data.path(), b).is_some());
        assert_eq!(roost_db_dir_in(data.path(), b).unwrap(), local);
        std::fs::create_dir_all(local.join("sync/docs")).unwrap();
        assert_eq!(resolved_index_dir(data.path(), b), None);
        assert!(!existing_index_dirs(data.path(), b).contains(&state));
        assert!(!index_dirs_to_delete(data.path(), b).contains(&state));
        assert_eq!(std::fs::read(&marker).unwrap(), before);
        assert!(select_roost_dir(data.path(), b, true).is_err());
        let snapshot = inspect_roost_identity(data.path(), b).unwrap().unwrap();
        assert!(snapshot.can_restore);
        std::fs::rename(&offline, &original).unwrap();
        assert!(resolve_roost_identity(data.path(), b, &snapshot, true).is_err());
        assert!(resolve_roost_identity(data.path(), b, &snapshot, false).is_err());
        assert_eq!(std::fs::read(&marker).unwrap(), before);
        assert!(copied_roost_owner_in(data.path(), a).is_none());
        assert_eq!(roost_db_dir_in(data.path(), a).unwrap(), state);
        for artifact in ["peers.bin", "outbox.bin", "docs"] {
            assert_eq!(
                std::fs::read(state.join("sync").join(artifact)).unwrap(),
                b"owner"
            );
        }
    }

    #[test]
    fn unreadable_owner_id_is_not_consent_to_transfer() {
        let data = TempDir::new().unwrap();
        let original = TempDir::new().unwrap();
        let backup = TempDir::new().unwrap();
        let a = original.path().to_str().unwrap();
        let b = backup.path().to_str().unwrap();
        let state = roost_db_dir_in(data.path(), a).unwrap();
        copy_vault_id(original.path(), backup.path());
        // Make the id unreadable as a file even for an elevated test runner.
        let id = original.path().join(".corvux/vault-id.bin");
        std::fs::rename(&id, id.with_extension("saved")).unwrap();
        std::fs::create_dir(&id).unwrap();
        assert!(copied_roost_owner_in(data.path(), b).is_some());
        assert_ne!(roost_db_dir_in(data.path(), b).unwrap(), state);
        assert_eq!(read_marker_roost_and_owner(&state).1.as_deref(), Some(a));
    }

    #[test]
    fn copied_roost_is_detected_isolated_and_original_stays_intact() {
        let data = TempDir::new().unwrap();
        let orig = TempDir::new().unwrap();
        let copy = TempDir::new().unwrap();
        let orig_key = orig.path().display().to_string();
        let copy_key = copy.path().display().to_string();

        let orig_dir = roost_db_dir_in(data.path(), &orig_key).unwrap();
        std::fs::create_dir_all(orig_dir.join("sync")).unwrap();
        std::fs::write(orig_dir.join("sync/peers.bin"), b"original-pairings").unwrap();
        let orig_id_bytes = std::fs::read(orig.path().join(".corvux/vault-id.bin")).unwrap();

        // Simulate user copying the roost folder while the original stays live.
        copy_vault_id(orig.path(), copy.path());

        assert_eq!(
            copied_roost_owner_in(data.path(), &orig_key),
            None,
            "the original owner must never be flagged as a copy"
        );
        assert!(
            copied_roost_owner_in(data.path(), &copy_key).is_some(),
            "the copied folder must be detected while the original is live"
        );

        // Local index resolution isolates the copy to its own path-hash dir
        // without touching `orig_dir` or mutating `copy`'s `vault-id.bin`.
        let copy_dir = roost_db_dir_in(data.path(), &copy_key).unwrap();
        assert_ne!(
            copy_dir, orig_dir,
            "copy must never share original's id dir"
        );
        assert_eq!(resolved_index_dir(data.path(), &copy_key), None);
        assert!(existing_index_dirs(data.path(), &copy_key).contains(&copy_dir));
        assert_eq!(
            std::fs::read(copy.path().join(".corvux/vault-id.bin")).unwrap(),
            orig_id_bytes,
            "vault-id.bin must never be silently changed"
        );
        assert_eq!(
            std::fs::read(orig_dir.join("sync/peers.bin")).unwrap(),
            b"original-pairings"
        );
        // Removing the copy's index must NEVER include the original's `id-<V>` dir.
        let copy_existing = existing_index_dirs(data.path(), &copy_key);
        assert!(
            !copy_existing.contains(&orig_dir),
            "copy's index cleanup must not target original's id dir: {copy_existing:?}"
        );
    }

    /// Task 1: a legitimate folder MOVE or RENAME (old path gone) preserves
    /// `vault-id.bin`, the `id-<V>` state dir, and all existing pairings.
    #[test]
    fn legitimate_roost_move_preserves_identity_and_index() {
        let data = TempDir::new().unwrap();
        let parent = TempDir::new().unwrap();
        let before = parent.path().join("Work");
        let after = parent.path().join("Work-Moved");
        std::fs::create_dir_all(&before).unwrap();
        let before_key = before.display().to_string();
        let after_key = after.display().to_string();

        let id_dir = roost_db_dir_in(data.path(), &before_key).unwrap();
        std::fs::create_dir_all(id_dir.join("sync")).unwrap();
        std::fs::write(id_dir.join("sync/peers.bin"), b"keep-pairings").unwrap();

        std::fs::rename(&before, &after).unwrap();
        // A move and a backup of an offline folder look identical until confirmed.
        let moved = inspect_roost_identity(data.path(), &after_key)
            .unwrap()
            .unwrap();
        assert!(moved.can_restore);
        assert!(select_roost_dir(data.path(), &after_key, true).is_err());
        resolve_roost_identity(data.path(), &after_key, &moved, true).unwrap();
        assert_eq!(copied_roost_owner_in(data.path(), &after_key), None);
        let resolved = roost_db_dir_in(data.path(), &after_key).unwrap();
        assert_eq!(resolved, id_dir, "moved roost keeps its id-<V> dir");
        assert_eq!(
            std::fs::read(resolved.join("sync/peers.bin")).unwrap(),
            b"keep-pairings"
        );
    }

    /// Task 1: restoring a backup after the original folder is removed keeps
    /// the original identity and pairings cleanly.
    #[test]
    fn restored_backup_after_original_deleted_keeps_identity() {
        let data = TempDir::new().unwrap();
        let parent = TempDir::new().unwrap();
        let orig = parent.path().join("Notes");
        let backup = parent.path().join("Notes-Backup");
        std::fs::create_dir_all(&orig).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        let orig_key = orig.display().to_string();
        let backup_key = backup.display().to_string();

        let id_dir = roost_db_dir_in(data.path(), &orig_key).unwrap();
        copy_vault_id(&orig, &backup);
        assert!(copied_roost_owner_in(data.path(), &backup_key).is_some());

        // Original is gone (e.g. disk wipe / user replaced it with the backup).
        std::fs::remove_dir_all(&orig).unwrap();
        let restore = inspect_roost_identity(data.path(), &backup_key)
            .unwrap()
            .unwrap();
        assert!(restore.can_restore);
        assert!(select_roost_dir(data.path(), &backup_key, true).is_err());
        resolve_roost_identity(data.path(), &backup_key, &restore, true).unwrap();
        assert_eq!(copied_roost_owner_in(data.path(), &backup_key), None);
        assert_eq!(roost_db_dir_in(data.path(), &backup_key).unwrap(), id_dir);
    }

    #[test]
    fn hash_only_marker_without_manifest_or_reachable_owner_requires_consent() {
        let data = TempDir::new().unwrap();
        let orig = TempDir::new().unwrap();
        let copy = TempDir::new().unwrap();
        let old = orig.path().display().to_string();
        let key = copy.path().display().to_string();
        let owned = roost_db_dir_in(data.path(), &old).unwrap();
        copy_vault_id(orig.path(), copy.path());
        drop(orig);
        let marker = owned.join(INDEX_DIR_MARKER);
        let bytes = format!("corvux-derived-index-v1\nroost={}\n", legacy_dir_name(&old));
        std::fs::write(&marker, &bytes).unwrap();
        assert!(select_roost_dir(data.path(), &key, true).is_err());
        assert_ne!(roost_db_dir_in(data.path(), &key).unwrap(), owned);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), bytes);
        std::fs::write(&marker, b"partial").unwrap();
        assert!(select_roost_dir(data.path(), &key, true).is_err());
        assert_ne!(roost_db_dir_in(data.path(), &key).unwrap(), owned);
    }

    /// Task 1 (migration safety): a pre-upgrade `id-<V>` marker that has only
    /// `roost=<hash>` (no `owner=` line yet) still protects the original and
    /// catches a copy via `roosts.json` before the original is even reopened.
    #[test]
    fn pre_upgrade_marker_without_owner_line_still_catches_copy_and_migrates() {
        let data = TempDir::new().unwrap();
        let orig = TempDir::new().unwrap();
        let copy = TempDir::new().unwrap();
        let orig_key = orig.path().display().to_string();
        let copy_key = copy.path().display().to_string();

        let id_dir = roost_db_dir_in(data.path(), &orig_key).unwrap();
        // Rewrite marker in pre-upgrade v1 format (no `owner=` line).
        std::fs::write(
            id_dir.join(INDEX_DIR_MARKER),
            format!(
                "corvux-derived-index-v1\nroost={}\n",
                legacy_dir_name(&orig_key)
            ),
        )
        .unwrap();
        write_manifest(data.path(), &[&orig_key]);
        copy_vault_id(orig.path(), copy.path());

        assert_eq!(
            copied_roost_owner_in(data.path(), &orig_key),
            None,
            "pre-upgrade original matches by roost=<hash>"
        );
        assert!(
            copied_roost_owner_in(data.path(), &copy_key).is_some(),
            "copy is caught via roosts.json even before original reopens"
        );
    }

    /// What 0.2.3 to 0.2.9 wrote: the format line and nothing about the owner.
    const OWNERLESS_V1: &[u8] = b"corvux-derived-index-v1\n";

    /// A roost that synced under 0.2.9 or older: pairings on disk, and a marker
    /// from before builds recorded which folder owns the index.
    fn roost_synced_before_owners_were_recorded(data: &Path, key: &str) -> PathBuf {
        let id_dir = roost_db_dir_in(data, key).unwrap();
        std::fs::create_dir_all(id_dir.join("sync")).unwrap();
        std::fs::write(id_dir.join("sync/peers.bin"), b"keep-pairings").unwrap();
        std::fs::write(id_dir.join(INDEX_DIR_MARKER), OWNERLESS_V1).unwrap();
        id_dir
    }

    /// 2026-12-22, seen on a real phone: updating 0.2.9 straight to 0.2.11
    /// paused sync with "shares a sync identity with another location", although
    /// the roost had only ever been one folder. The old marker names no owner,
    /// and that was read as a conflict.
    #[test]
    fn updating_from_a_build_without_owner_records_keeps_syncing() {
        let data = TempDir::new().unwrap();
        let roost = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let key = roost.path().display().to_string();
        let other_key = other.path().display().to_string();
        let id_dir = roost_synced_before_owners_were_recorded(data.path(), &key);
        roost_db_dir_in(data.path(), &other_key).unwrap();
        // A second roost with its own id, and an Android document-tree roost
        // (never keyed by a folder's id), cannot be the unnamed owner.
        write_manifest(
            data.path(),
            &[&key, &other_key, "content://provider/tree/primary%3ANotes"],
        );

        assert_eq!(resolved_index_dir(data.path(), &key), Some(id_dir.clone()));
        assert_eq!(select_roost_dir(data.path(), &key, true).unwrap(), id_dir);
        assert_eq!(roost_db_dir_in(data.path(), &key).unwrap(), id_dir);
        assert_eq!(
            std::fs::read(id_dir.join("sync/peers.bin")).unwrap(),
            b"keep-pairings"
        );
        // From here on the owner is on record, so a later copy is still caught.
        assert_eq!(
            read_marker_roost_and_owner(&id_dir).1.as_deref(),
            Some(key.as_str())
        );
        let copy = TempDir::new().unwrap();
        let copy_key = copy.path().display().to_string();
        copy_vault_id(roost.path(), copy.path());
        assert!(select_roost_dir(data.path(), &copy_key, true).is_err());
    }

    /// The same old marker while something could still be the real owner: sync
    /// stays paused and the marker is left as it was.
    #[test]
    fn ownerless_marker_still_pauses_while_another_folder_could_own_it() {
        let data = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let original = root.path().join("Original");
        let copy = root.path().join("Copy");
        let away = root.path().join("Unplugged");
        std::fs::create_dir_all(&original).unwrap();
        std::fs::create_dir_all(&copy).unwrap();
        let a = original.display().to_string();
        let b = copy.display().to_string();
        let id_dir = roost_synced_before_owners_were_recorded(data.path(), &a);
        copy_vault_id(&original, &copy);
        let paused = |key: &str, why: &str| {
            assert!(select_roost_dir(data.path(), key, true).is_err(), "{why}");
            assert_eq!(resolved_index_dir(data.path(), key), None, "{why}");
            assert_ne!(roost_db_dir_in(data.path(), key).unwrap(), id_dir, "{why}");
            assert_eq!(
                std::fs::read(id_dir.join(INDEX_DIR_MARKER)).unwrap(),
                OWNERLESS_V1,
                "{why}"
            );
        };

        write_manifest(data.path(), &[&a, &b]);
        paused(&a, "a registered copy is present");
        paused(&b, "the copy itself");

        std::fs::rename(&original, &away).unwrap();
        paused(&b, "the other registered folder is out of reach");
        std::fs::rename(&away, &original).unwrap();

        // The other folder is there, but its id cannot be read.
        let id = original.join(".corvux/vault-id.bin");
        std::fs::rename(&id, id.with_extension("saved")).unwrap();
        std::fs::create_dir(&id).unwrap();
        paused(&b, "the other registered folder's id is unreadable");
        std::fs::remove_dir(&id).unwrap();
        paused(&b, "the other registered folder has lost its id");
        std::fs::write(&id, b"short").unwrap();
        paused(&b, "the other registered folder's id is damaged");
        std::fs::remove_file(&id).unwrap();

        // What an unplugged drive can leave behind: an empty folder.
        std::fs::rename(&original, &away).unwrap();
        std::fs::create_dir(&original).unwrap();
        paused(&b, "an empty folder stands where the other one was");

        std::fs::write(
            data.path().join("roosts.json"),
            serde_json::json!([{ "path": b }, { "name": "Original" }]).to_string(),
        )
        .unwrap();
        paused(&b, "an entry in the folder list has no path");

        write_manifest(data.path(), &[&a]);
        paused(&b, "this folder was never registered");
        std::fs::write(data.path().join("roosts.json"), b"not json").unwrap();
        paused(&b, "the folder list is unreadable");
        std::fs::remove_file(data.path().join("roosts.json")).unwrap();
        paused(&b, "there is no folder list");
    }

    /// Only the exact old format counts as "written before owners were
    /// recorded". A damaged or missing marker beside sync state is still a
    /// question for the user.
    #[test]
    fn a_damaged_or_missing_marker_is_not_an_old_marker() {
        let data = TempDir::new().unwrap();
        let roost = TempDir::new().unwrap();
        let key = roost.path().display().to_string();
        let id_dir = roost_synced_before_owners_were_recorded(data.path(), &key);
        write_manifest(data.path(), &[&key]);
        let marker = id_dir.join(INDEX_DIR_MARKER);
        for damaged in [
            &b""[..],
            b"partial",
            b"corvux-derived-index-v1",
            b"corvux-derived-index-v1\nroost",
            b"corvux-derived-index-v1\nowner=\n",
            b"corvux-derived-index-v2\n",
        ] {
            std::fs::write(&marker, damaged).unwrap();
            assert!(
                select_roost_dir(data.path(), &key, true).is_err(),
                "{:?}",
                String::from_utf8_lossy(damaged)
            );
        }
        std::fs::remove_file(&marker).unwrap();
        assert!(select_roost_dir(data.path(), &key, true).is_err());
    }

    /// Task 1: explicitly assigning a fresh `vault-id.bin` detaches a copied
    /// roost so it gets its own independent `id-<V2>` state dir.
    #[test]
    fn explicit_fresh_vault_id_detaches_copied_roost() {
        let data = TempDir::new().unwrap();
        let orig = TempDir::new().unwrap();
        let copy = TempDir::new().unwrap();
        let orig_key = orig.path().display().to_string();
        let copy_key = copy.path().display().to_string();

        let orig_dir = roost_db_dir_in(data.path(), &orig_key).unwrap();
        copy_vault_id(orig.path(), copy.path());
        assert!(copied_roost_owner_in(data.path(), &copy_key).is_some());

        let before = crate::sync::vault_id::lookup_vault_id_sync(copy.path()).unwrap();
        assert!(
            crate::sync::vault_id::assign_fresh_vault_id_sync(copy.path(), |_, _| {
                Err(std::io::Error::other("storage unavailable"))
            })
            .is_err()
        );
        assert_eq!(
            crate::sync::vault_id::lookup_vault_id_sync(copy.path()).unwrap(),
            before
        );
        let local = roost_db_dir_in(data.path(), &copy_key).unwrap();
        std::fs::create_dir_all(local.join("sync")).unwrap();
        std::fs::write(local.join("sync/peers.bin"), b"stale").unwrap();
        let conflict = inspect_roost_identity(data.path(), &copy_key)
            .unwrap()
            .unwrap();
        resolve_roost_identity(data.path(), &copy_key, &conflict, false).unwrap();
        let fresh = crate::sync::vault_id::lookup_vault_id_sync(copy.path())
            .unwrap()
            .unwrap();
        let orig_id = crate::sync::vault_id::lookup_vault_id_sync(orig.path())
            .unwrap()
            .unwrap();
        assert_ne!(fresh, orig_id);
        assert_eq!(copied_roost_owner_in(data.path(), &copy_key), None);
        let detached_dir = roost_db_dir_in(data.path(), &copy_key).unwrap();
        assert_ne!(detached_dir, orig_dir);
        assert!(!detached_dir.join("sync").exists());
        assert_eq!(
            std::fs::read(local.join("sync/peers.bin")).unwrap(),
            b"stale"
        );
        assert!(detached_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("id-"));
    }

    /// Task 1: opening the same physical folder with a different path spelling
    /// (e.g. trailing slash or mixed separators) is never flagged as a copy.
    #[test]
    fn same_physical_folder_different_spelling_is_not_a_copy() {
        let data = TempDir::new().unwrap();
        let orig = TempDir::new().unwrap();
        let orig_key = orig.path().display().to_string();
        let alt_spelling = format!("{}/", orig_key.replace('\\', "/"));

        let id_dir = roost_db_dir_in(data.path(), &orig_key).unwrap();
        assert_eq!(copied_roost_owner_in(data.path(), &alt_spelling), None);
        assert_eq!(roost_db_dir_in(data.path(), &alt_spelling).unwrap(), id_dir);
    }
}

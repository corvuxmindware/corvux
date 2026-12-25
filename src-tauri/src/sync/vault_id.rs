//! Per-roost identifier (AUDIT-015).
//!
//! Each roost carries a 16-byte random id at `<roost>/.corvux/vault-id.bin`,
//! generated on first open. Combined with the `roost_name` already exchanged
//! in the sync handshake, this gives every roost a globally distinct identity
//! that travels with the roost folder.
//!
//! What it does and does NOT guard (be precise — this was over-claimed once):
//! the id is PINNED at first pair and checked on every reconnect, so once two
//! devices are paired, neither can later swap in a different roost that happens
//! to share the folder name (`PairingFailure::RoostIdMismatch`). It is NOT
//! checked at first pair: two unrelated roosts that share a folder name ("Notes")
//! DO pair and union-merge on their first sync. The only first-pair guards are
//! the folder-name match and the pairing UI's merge confirmation.
//!
//! The file is copied along with the roost folder, so two folders can hold the
//! same `vault-id.bin` (a copied roost). `paths::roost_db_dir` keys the
//! per-roost state dir by this id, and that dir's marker records which folder
//! owns it: `paths::ownership_conflict` keeps a copy on its own local index and
//! pauses its sync until the user chooses (SYN-I11). Per-peer
//! keychain secrets are scoped by `peers.bin`'s own `scope`, not by this id
//! (see `peer_store`).
//!
//! ## Storage
//!
//! On native (desktop / Android app-private) backends the id is written
//! directly into the roost root. On SAF-backed roosts — where the engine
//! can't always reach the roost root with `std::fs` — we fall back to a
//! per-installation derived id keyed by the roost path string. Honesty: in
//! that case the id stops moving with the roost, but the handshake-time
//! mismatch check still works, which is the load-bearing property the
//! audit asked for.

use std::io;
use std::path::Path;

use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// Filename inside `<roost>/.corvux/` that holds the 16 random bytes.
pub const VAULT_ID_FILE: &str = "vault-id.bin";

/// Read the roost id from `<roost>/.corvux/vault-id.bin`, creating it with
/// 16 random bytes if missing. For non-native roost roots (e.g. SAF URIs)
/// where the path is not a real filesystem directory, derive a stable id
/// from the path string instead.
pub fn ensure_vault_id_sync(roost_root: &Path) -> io::Result<[u8; 16]> {
    if roost_root.is_dir() {
        ensure_native_vault_id(roost_root)
    } else {
        Ok(derive_id_from_string(&roost_root.to_string_lossy()))
    }
}

/// RF-6: the READ-ONLY twin of [`ensure_vault_id_sync`] — it never creates,
/// repairs or writes anything, so it is safe to call on a path nobody has
/// confirmed as a roost (the startup index GC walks every path the webview-
/// writable manifest lists). `Ok(None)` means "this folder has no usable id
/// yet" (no file, or a wrong-sized one that `ensure` would regenerate); a
/// non-directory path (SAF URI, unplugged drive) gets the same derived id
/// `ensure` gives it, so both resolve to the same index-dir name. `Err` means
/// the folder could not be checked (the caller must not treat that as absent).
pub fn lookup_vault_id_sync(roost_root: &Path) -> io::Result<Option<[u8; 16]>> {
    if !roost_root.is_dir() {
        return Ok(Some(derive_id_from_string(&roost_root.to_string_lossy())));
    }
    match read_native_vault_id(&native_view(roost_root))? {
        StoredId::Valid(id) => Ok(Some(id)),
        StoredId::Absent | StoredId::WrongSize(_) => Ok(None),
    }
}

/// Whether the folder at `roost_root` can be seen right now. The startup GC
/// asks before trusting [`lookup_vault_id_sync`]: for a folder it can't see,
/// that lookup answers with the PATH-DERIVED id, while the folder's real
/// index dir is named after its `vault-id.bin` (2026-12-13: an iOS
/// Files/iCloud folder is unreadable until `open_roost` resumes its
/// bookmark). Read-only (a `stat`), like the lookup; kept here so a roost
/// folder is touched only through this module (RF-6).
pub fn roost_folder_reachable(roost_root: &Path) -> bool {
    roost_root.is_dir()
}

/// Read-only: do two native roost paths resolve to the exact same physical
/// directory on disk (symlinks, drive/case variants, trailing slashes)?
/// Used by duplicate-`vault-id.bin` detection so two spellings of ONE folder
/// never falsely look like a copied roost.
pub fn same_roost_folder(a: &Path, b: &Path) -> bool {
    crate::roostfs::native::same_directory(a, b)
}

/// Explicitly assign a brand-new random 16-byte `vault-id.bin` to `roost_root`
/// (atomic, symlink-safe write through `NativeFs`). NEVER called automatically:
/// only for an explicit user-confirmed detachment of a copied roost so it stops
/// sharing `vault-id.bin` with its original.
pub(crate) fn assign_fresh_vault_id_sync(
    roost_root: &Path,
    prepare: impl FnOnce(&[u8; 16], &[u8; 16]) -> io::Result<()>,
) -> io::Result<()> {
    if !roost_root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "cannot assign a fresh sync identity to an unreachable or non-folder roost",
        ));
    }
    let fs = native_view(roost_root);
    let rel = vault_id_rel();
    let StoredId::Valid(previous) = read_native_vault_id(&fs)? else {
        return Err(io::Error::other(
            "the copied identity is no longer available",
        ));
    };
    let mut id = [0u8; 16];
    loop {
        OsRng.fill_bytes(&mut id);
        if id != [0u8; 16] && id != previous {
            break;
        }
    }
    // Prepare a clean, marked index before publishing the new identity. A
    // failure here must leave the original file and pairings intact.
    prepare(&previous, &id)?;
    if !matches!(read_native_vault_id(&fs)?, StoredId::Valid(current) if current == previous) {
        return Err(io::Error::other("the copied identity changed during setup"));
    }
    fs.write_atomic_blocking(&rel, &id).map_err(to_io)
}

/// What `<roost>/.corvux/vault-id.bin` holds right now.
enum StoredId {
    Absent,
    WrongSize(usize),
    Valid([u8; 16]),
}

/// The one construction of the unlocked view both the reader and the writer
/// use (the open roost already holds the lock elsewhere; only the symlink-safe
/// path rules are needed here).
fn native_view(roost_root: &Path) -> crate::roostfs::native::NativeFs {
    crate::roostfs::native::NativeFs::new(roost_root)
}

fn vault_id_rel() -> String {
    format!(".corvux/{VAULT_ID_FILE}")
}

fn to_io(e: crate::roostfs::RoostError) -> io::Error {
    io::Error::other(e.to_string())
}

/// Read-only: classify the stored id. Every op goes through the symlink-safe
/// resolve, so a planted escaping `.corvux` reads as `Absent`.
fn read_native_vault_id(fs: &crate::roostfs::native::NativeFs) -> io::Result<StoredId> {
    let rel = vault_id_rel();
    if !fs.exists_blocking(&rel).map_err(to_io)? {
        return Ok(StoredId::Absent);
    }
    let bytes = fs.read_blocking(&rel).map_err(to_io)?;
    if bytes.len() == 16 {
        let mut out = [0u8; 16];
        out.copy_from_slice(&bytes);
        return Ok(StoredId::Valid(out));
    }
    Ok(StoredId::WrongSize(bytes.len()))
}

fn ensure_native_vault_id(roost_root: &Path) -> io::Result<[u8; 16]> {
    // SYN-B2: every op goes through NativeFs's symlink-safe resolve, so a
    // hostile roost that plants `.corvux` (or `vault-id.bin`) as a symlink
    // escaping the roost is rejected — no read of a planted id, no write out of
    // the roost. On rejection we return Err and the caller falls back to a
    // path-derived id (same graceful degradation as the SAF branch).
    //
    // `NativeFs::new` does NOT take the roost lock (the open roost already
    // holds it elsewhere); we only need the path-safety guarantees here.
    let fs = native_view(roost_root);
    let rel = vault_id_rel();

    match read_native_vault_id(&fs)? {
        StoredId::Valid(id) => return Ok(id),
        StoredId::Absent => {}
        // Wrong size — treat as corrupt and rewrite. Replacing the id means
        // existing peer records won't match any more and the user has to
        // re-pair; that's the correct outcome when the integrity signal
        // we're using has been tampered with.
        StoredId::WrongSize(len) => {
            tracing::warn!("vault-id.bin had unexpected size {len}; regenerating");
        }
    }
    fs.mkdir_all_blocking(".corvux").map_err(to_io)?;
    let mut id = [0u8; 16];
    OsRng.fill_bytes(&mut id);
    // Atomic (tmp + rename, symlink-safe) write via the hardened backend:
    // roost-id loss would force re-pairing, so a power-cut mid-write must
    // leave either the old value or nothing.
    fs.write_atomic_blocking(&rel, &id).map_err(to_io)?;
    Ok(id)
}

fn derive_id_from_string(s: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"corvux-vault-id-fallback-v1");
    hasher.update(s.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn ensure_vault_id_creates_on_first_call() {
        let dir = TempDir::new().unwrap();
        let id = ensure_vault_id_sync(dir.path()).unwrap();
        assert_ne!(id, [0u8; 16], "id must be random, not zero");
        let path = dir.path().join(".corvux").join(VAULT_ID_FILE);
        assert!(path.exists(), "vault-id.bin must be written");
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(bytes.as_slice(), id.as_slice());
    }

    #[test]
    fn ensure_vault_id_is_stable_across_calls() {
        let dir = TempDir::new().unwrap();
        let a = ensure_vault_id_sync(dir.path()).unwrap();
        let b = ensure_vault_id_sync(dir.path()).unwrap();
        assert_eq!(a, b, "id must be stable across reads");
    }

    #[test]
    fn ensure_vault_id_regenerates_on_wrong_size() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".corvux")).unwrap();
        std::fs::write(dir.path().join(".corvux").join(VAULT_ID_FILE), b"too short").unwrap();
        let id = ensure_vault_id_sync(dir.path()).unwrap();
        assert_eq!(id.len(), 16);
        let bytes = std::fs::read(dir.path().join(".corvux").join(VAULT_ID_FILE)).unwrap();
        assert_eq!(bytes.len(), 16);
    }

    #[test]
    fn two_distinct_roosts_get_distinct_ids() {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        let id_a = ensure_vault_id_sync(a.path()).unwrap();
        let id_b = ensure_vault_id_sync(b.path()).unwrap();
        assert_ne!(id_a, id_b, "fresh roosts must get distinct random ids");
    }

    /// SYN-B2 regression: a hostile roost that plants `.corvux` as a symlink
    /// escaping the roost must NOT get vault-id.bin written through the link
    /// (write escape) nor read a planted id from it (identity spoof). Before
    /// the fix, `ensure_native_vault_id` used raw `std::fs` and followed the
    /// symlink; the fix routes every op through `NativeFs`'s symlink-safe
    /// resolve, so the escaping path is rejected and the caller falls back to
    /// a derived id.
    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_dotcorvux_escape() {
        use std::os::unix::fs::symlink;
        let roost = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        // Plant .corvux as a symlink pointing outside the roost.
        symlink(outside.path(), roost.path().join(".corvux")).unwrap();

        // Must not panic; must not write the id through the escaping link.
        let _ = ensure_vault_id_sync(roost.path());

        assert!(
            !outside.path().join(VAULT_ID_FILE).exists(),
            "vault-id.bin must NOT be written through an escaping .corvux symlink"
        );
        assert!(
            !outside.path().join("vault-id.bin.tmp").exists(),
            "no tmp file may leak outside the roost either"
        );
    }

    /// Companion: a planted id file reachable only through the escaping
    /// symlink must not be adopted as this roost's identity.
    #[cfg(unix)]
    #[test]
    fn does_not_adopt_id_planted_behind_symlink() {
        use std::os::unix::fs::symlink;
        let roost = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        // Attacker pre-plants a known id behind the symlinked .corvux.
        let planted = [0xABu8; 16];
        std::fs::write(outside.path().join(VAULT_ID_FILE), planted).unwrap();
        symlink(outside.path(), roost.path().join(".corvux")).unwrap();

        // If it returns Ok, it must be a path-derived id, never the planted one.
        if let Ok(id) = ensure_vault_id_sync(roost.path()) {
            assert_ne!(
                id, planted,
                "must not adopt an id read through an escaping symlink"
            );
        }
    }

    #[test]
    fn non_directory_path_derives_stable_id() {
        let s = std::path::Path::new("content://com.example/tree/MyBrain");
        let a = ensure_vault_id_sync(s).unwrap();
        let b = ensure_vault_id_sync(s).unwrap();
        assert_eq!(a, b, "derived id must be stable for the same input");
        let other = std::path::Path::new("content://com.example/tree/Work");
        let c = ensure_vault_id_sync(other).unwrap();
        assert_ne!(a, c, "different paths must derive different ids");
    }

    // ── RF-6: the read-only lookup never writes ───────────────────────────

    #[test]
    fn lookup_on_a_fresh_folder_creates_nothing() {
        let dir = TempDir::new().unwrap();
        assert_eq!(lookup_vault_id_sync(dir.path()).unwrap(), None);
        assert!(
            !dir.path().join(".corvux").exists(),
            "a read-only lookup must not even create .corvux"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "the folder is untouched"
        );
    }

    #[test]
    fn lookup_returns_the_id_ensure_wrote_and_agrees_with_it() {
        let dir = TempDir::new().unwrap();
        let written = ensure_vault_id_sync(dir.path()).unwrap();
        assert_eq!(lookup_vault_id_sync(dir.path()).unwrap(), Some(written));
        // Repeated lookups never change the file.
        let before = std::fs::read(dir.path().join(".corvux").join(VAULT_ID_FILE)).unwrap();
        lookup_vault_id_sync(dir.path()).unwrap();
        let after = std::fs::read(dir.path().join(".corvux").join(VAULT_ID_FILE)).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn lookup_does_not_repair_a_wrong_sized_id() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".corvux")).unwrap();
        let file = dir.path().join(".corvux").join(VAULT_ID_FILE);
        std::fs::write(&file, b"too short").unwrap();
        assert_eq!(lookup_vault_id_sync(dir.path()).unwrap(), None);
        assert_eq!(std::fs::read(&file).unwrap(), b"too short", "left as found");
    }

    #[test]
    fn lookup_of_a_non_directory_derives_the_same_id_as_ensure() {
        let s = std::path::Path::new("content://com.example/tree/MyBrain");
        assert_eq!(
            lookup_vault_id_sync(s).unwrap(),
            Some(ensure_vault_id_sync(s).unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn lookup_does_not_adopt_an_id_planted_behind_a_symlink() {
        use std::os::unix::fs::symlink;
        let roost = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join(VAULT_ID_FILE), [0xABu8; 16]).unwrap();
        symlink(outside.path(), roost.path().join(".corvux")).unwrap();
        assert_eq!(lookup_vault_id_sync(roost.path()).unwrap(), None);
    }
}

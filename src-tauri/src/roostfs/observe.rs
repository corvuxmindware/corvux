//! Observe-only roost access for pollers.
//!
//! On iOS the file watchers poll instead of using kqueue (see `fs_watch`,
//! FW-1). Polling needs two primitives, and only these two: list a directory,
//! and `lstat` an entry. This module is the one place they touch the roost,
//! under a narrower contract than the rest of `roostfs`:
//!
//! - **Never reads file content, never writes, never deletes.** A poller only
//!   learns names and stamps. Content is read later through the `RoostFs`
//!   backend (`safe_resolve`), by whoever acts on a reported change.
//! - **Doesn't follow a symlink at an entry.** Entries are `lstat`ed and a
//!   symlinked directory is reported as a symlink (callers don't descend it).
//!   [`list_dir`] does resolve the directory path it is handed — so a folder
//!   swapped for a symlink between two listings can be listed once (names
//!   only, never content).
//! - **One descriptor at a time.** [`list_dir`] collects a listing and closes
//!   it before returning, so a recursive walk holds at most one directory
//!   descriptor whatever the roost size (kqueue held one per file).
//!
//! `tests/fs_watch_guard.rs` pins the contract textually (no content read,
//! write, follow or canonicalize in this file).

use std::ffi::OsString;
use std::path::Path;

/// Entry kind as reported by a listing (re-exported so pollers name no
/// `std::fs` item themselves).
pub(crate) use std::fs::FileType;

/// Read one directory listing completely and close it before returning.
/// File types come from the directory entry itself (no symlink follow).
pub(crate) fn list_dir(dir: &Path) -> std::io::Result<Vec<(OsString, FileType)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        entries.push((entry.file_name(), entry.file_type()?));
    }
    Ok(entries)
}

/// `lstat` an entry (never follows a final symlink).
pub(crate) fn lstat(path: &Path) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
}

/// What an entry looked like when last `lstat`ed. Any field changing means
/// it changed or was replaced (git's stat-cache approach): an atomic replace,
/// a same-second edit and a restored older mtime are all caught.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Stamp {
    mtime_ns: i128,
    ctime_ns: i128,
    len: u64,
    ino: u64,
}

impl Stamp {
    pub(crate) fn of(md: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                mtime_ns: i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec()),
                ctime_ns: i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
                len: md.len(),
                ino: md.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
            Self {
                mtime_ns,
                ctime_ns: 0,
                len: md.len(),
                ino: 0,
            }
        }
    }
}

/// Stamp of a file-like entry: a regular file, or a symlink (stamped as the
/// link itself — `NativeFs::list` reports a symlink as a non-directory entry,
/// so a symlinked note is still a note). A directory or special file answers
/// `NotFound`, as does an absent entry.
pub(crate) fn entry_stamp(path: &Path) -> std::io::Result<Stamp> {
    let md = lstat(path)?;
    let file_type = md.file_type();
    if file_type.is_file() || file_type.is_symlink() {
        Ok(Stamp::of(&md))
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not a file entry",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_dir_reports_names_and_types_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("a.md"), "a").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("sub"), root.join("link")).unwrap();
        let mut listing = list_dir(root).unwrap();
        listing.sort_by(|a, b| a.0.cmp(&b.0));
        let names: Vec<_> = listing
            .iter()
            .map(|(n, t)| (n.to_string_lossy().into_owned(), t.is_dir(), t.is_symlink()))
            .collect();
        let mut expected = vec![
            ("a.md".to_string(), false, false),
            ("sub".to_string(), true, false),
        ];
        if cfg!(unix) {
            expected.insert(1, ("link".to_string(), false, true));
        }
        assert_eq!(names, expected);
    }

    #[test]
    fn entry_stamp_changes_on_same_size_replace_and_rejects_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.md"), "aaaa").unwrap();
        let before = entry_stamp(&root.join("a.md")).unwrap();
        std::fs::write(root.join("a.md.tmp"), "bbbb").unwrap();
        std::fs::rename(root.join("a.md.tmp"), root.join("a.md")).unwrap();
        assert_ne!(before, entry_stamp(&root.join("a.md")).unwrap());
        assert_eq!(
            entry_stamp(root).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(
            entry_stamp(&root.join("missing.md")).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_stamped_as_the_link_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("n.md");
        std::os::unix::fs::symlink("/definitely/not/here.md", &link).unwrap();
        assert!(entry_stamp(&link).is_ok(), "lstat, never follow");
    }
}

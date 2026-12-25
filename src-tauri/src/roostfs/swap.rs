//! Replace a file and learn exactly what it held at that instant.
//!
//! Sync simulation finding S8 (2026-12-12). A "check the file, then rename
//! over it" write loses another program's write that lands between the check
//! and the rename: nothing can tell afterwards what was replaced. Swapping
//! closes that gap for programs that save by replacing the file (most
//! editors and sync clients): the operating system exchanges the two names in
//! one step, and the file that held the target's content is left at a name
//! the caller chose, so the caller can compare it with what it checked and
//! keep anything else as a conflict copy. (A program writing INTO the old
//! file through a handle it opened before the swap still writes to the old
//! file; that is unchanged.)
//!
//! - Linux: `renameat2(RENAME_EXCHANGE)` (kernel 3.15+; ext4, btrfs, xfs,
//!   tmpfs...).
//! - Windows: `ReplaceFileW` with a backup name, which keeps the replaced file
//!   under that name.
//! - Apple (macOS, iOS): `renamex_np(RENAME_SWAP)` (APFS, HFS+).
//! - Android: never — the raw syscall can kill the app with SIGSYS on API
//!   26–29 (the same rule as `atomic::kernel_primitive_allowed`), and SAF
//!   storage has no rename at all.
//!
//! A failed swap NEVER fails the write (security review, 2026-12-12): every
//! failure that leaves the names as they were answers [`Swapped::Unavailable`]
//! and the caller does its old check-then-rename. Only "the target is gone"
//! and one documented Windows partial failure are errors.
//!
//! Self-contained on purpose (std, `libc`, `windows` only): a scratch crate
//! can include it with `#[path]` and run its tests on Windows, where the
//! library's own test binary can't start.

use std::io;
use std::path::{Path, PathBuf};

/// What [`swap_in`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Swapped {
    /// `new`'s file now has `target`'s name. The file that held `target`'s
    /// content is at the returned path (`new`'s old name on Linux/Apple, the
    /// backup name on Windows). The caller reads it and removes it only once
    /// its content is safe.
    Done(PathBuf),
    /// No swap on this platform or storage, or it failed without changing
    /// anything. Nothing changed; use a plain rename.
    Unavailable,
}

/// Put `new`'s file at `target`'s name, atomically, keeping the replaced file
/// (see [`Swapped::Done`]). `backup` is a fresh, unused sibling name the
/// caller picked (Windows keeps the replaced file there; unused elsewhere).
///
/// - `Err(NotFound)`: `target` doesn't exist; nothing changed.
/// - Other `Err`: only Windows `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` when even
///   putting the original back failed: the original is then at `backup`
///   (never deleted) and `target`'s name is free.
pub(crate) fn swap_in(new: &Path, target: &Path, backup: &Path) -> io::Result<Swapped> {
    #[cfg(windows)]
    {
        return windows_swap_in(new, target, backup);
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        let _ = backup;
        return unix_swap_in(new, target);
    }
    #[allow(unreachable_code)]
    {
        let _ = (new, target, backup);
        Ok(Swapped::Unavailable)
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn unix_swap_in(new: &Path, target: &Path) -> io::Result<Swapped> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(c_new), Ok(c_target)) = (
        CString::new(new.as_os_str().as_bytes()),
        CString::new(target.as_os_str().as_bytes()),
    ) else {
        return Ok(Swapped::Unavailable);
    };
    #[cfg(target_os = "linux")]
    // SAFETY: both paths are live NUL-terminated buffers; the arguments match
    // renameat2(olddirfd, oldpath, newdirfd, newpath, flags). 2 = RENAME_EXCHANGE.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            c_new.as_ptr(),
            libc::AT_FDCWD,
            c_target.as_ptr(),
            2u32,
        )
    };
    #[cfg(target_vendor = "apple")]
    // SAFETY: both C strings are live for the call. RENAME_SWAP exchanges the
    // two names in one filesystem operation (APFS, HFS+).
    let result = i64::from(unsafe {
        libc::renamex_np(c_new.as_ptr(), c_target.as_ptr(), libc::RENAME_SWAP)
    });
    if result == 0 {
        // `new`'s name now holds what `target` held.
        return Ok(Swapped::Done(new.to_path_buf()));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENOENT) && !target.exists() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    // Any other failure (no support on this storage, a sandbox's EPERM, a
    // provider folder's own errno...) changed nothing: fall back.
    Ok(Swapped::Unavailable)
}

#[cfg(windows)]
fn windows_swap_in(new: &Path, target: &Path, backup: &Path) -> io::Result<Swapped> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, ReplaceFileW, MOVEFILE_WRITE_THROUGH, REPLACEFILE_IGNORE_MERGE_ERRORS,
    };
    // Win32 error codes ReplaceFileW documents or commonly returns.
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_UNABLE_TO_REMOVE_REPLACED: i32 = 1175;
    const ERROR_UNABLE_TO_MOVE_REPLACEMENT: i32 = 1176;
    const ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: i32 = 1177;

    match std::fs::symlink_metadata(target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::from(io::ErrorKind::NotFound))
        }
        // A link or reparse point at the target: ReplaceFileW's behaviour
        // there isn't documented. Let the plain rename handle it, as before.
        Ok(meta) if meta.file_type().is_symlink() => return Ok(Swapped::Unavailable),
        _ => {}
    }
    let h_target = HSTRING::from(target.as_os_str());
    let h_new = HSTRING::from(new.as_os_str());
    let h_backup = HSTRING::from(backup.as_os_str());
    // A virus scanner or indexer can hold one of the files for a moment.
    for attempt in 0..3 {
        // SAFETY: the HSTRINGs keep three NUL-terminated paths alive for the
        // call; the two reserved pointers are null as documented.
        let replaced = unsafe {
            ReplaceFileW(
                &h_target,
                &h_new,
                &h_backup,
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                None,
                None,
            )
        };
        let code = match replaced {
            Ok(()) => return Ok(Swapped::Done(backup.to_path_buf())),
            Err(error) => error.code().0 & 0xffff,
        };
        match code {
            ERROR_FILE_NOT_FOUND if !target.exists() => {
                return Err(io::Error::from(io::ErrorKind::NotFound))
            }
            ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 => {
                // Documented partial failure: the original now sits at the
                // backup name and the target name is free. Put it back.
                // SAFETY: as above, the HSTRINGs outlive the call.
                return match unsafe { MoveFileExW(&h_backup, &h_target, MOVEFILE_WRITE_THROUGH) }
                {
                    Ok(()) => Ok(Swapped::Unavailable),
                    Err(_) => Err(io::Error::other(
                        "the note's previous version could not be put back after a failed replace; it is kept next to the note (.corvux.tmp)",
                    )),
                };
            }
            ERROR_SHARING_VIOLATION
            | ERROR_ACCESS_DENIED
            | ERROR_UNABLE_TO_REMOVE_REPLACED
            | ERROR_UNABLE_TO_MOVE_REPLACEMENT
                if attempt < 2 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            // Everything else left the names as they were: fall back.
            _ => return Ok(Swapped::Unavailable),
        }
    }
    Ok(Swapped::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// Run one swap in `d`; returns (outcome, target path, new path).
    fn swap(d: &Path, old: &[u8], new_bytes: &[u8]) -> (io::Result<Swapped>, PathBuf, PathBuf) {
        let target = d.join("n.md");
        let new = d.join("n.md.1.corvux.tmp");
        let backup = d.join("n.md.2.corvux.tmp");
        std::fs::write(&target, old).unwrap();
        std::fs::write(&new, new_bytes).unwrap();
        (swap_in(&new, &target, &backup), target, new)
    }

    #[test]
    fn a_swap_keeps_what_the_target_held() {
        let d = dir();
        let (outcome, target, new) = swap(d.path(), b"old text", b"new text");
        match outcome.unwrap() {
            Swapped::Done(kept) => {
                assert_eq!(std::fs::read(&kept).unwrap(), b"old text");
                assert_eq!(std::fs::read(&target).unwrap(), b"new text");
                if kept != new {
                    assert!(!new.exists(), "the temp name is gone");
                }
            }
            // Storage without the primitive: nothing may have changed.
            Swapped::Unavailable => {
                assert_eq!(std::fs::read(&target).unwrap(), b"old text");
                assert_eq!(std::fs::read(&new).unwrap(), b"new text");
            }
        }
    }

    #[test]
    fn a_missing_target_is_not_found_and_changes_nothing() {
        let d = dir();
        let target = d.path().join("gone.md");
        let new = d.path().join("gone.md.1.corvux.tmp");
        let backup = d.path().join("gone.md.2.corvux.tmp");
        std::fs::write(&new, b"new text").unwrap();
        match swap_in(&new, &target, &backup) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            Ok(Swapped::Unavailable) => {}
            Ok(Swapped::Done(_)) => panic!("swapped with a file that doesn't exist"),
        }
        assert!(!target.exists());
        assert_eq!(std::fs::read(&new).unwrap(), b"new text");
    }

    /// The platforms this ships on must really swap (not silently fall back).
    /// On a Mac this is the first check of the Apple branch (APFS).
    #[test]
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn this_platform_really_swaps() {
        let d = dir();
        let (outcome, target, _) = swap(d.path(), b"a", b"b");
        let Swapped::Done(kept) = outcome.unwrap() else {
            panic!("this platform must swap");
        };
        assert_eq!(std::fs::read(kept).unwrap(), b"a");
        assert_eq!(std::fs::read(target).unwrap(), b"b");
    }

    /// Another program saving the note over and over while we swap: every
    /// swap either completes with a whole previous version kept, falls back,
    /// or (Windows, while that program's own replace is mid-way) reports the
    /// note as momentarily missing — always with nothing changed, never torn
    /// data and never another error.
    #[test]
    fn swaps_under_a_busy_writer_never_fail_or_tear() {
        let d = dir();
        let target = d.path().join("busy.md");
        std::fs::write(&target, b"other-0").unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (target, stop) = (target.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    let tmp = target.with_extension(format!("w{n}.tmp"));
                    if std::fs::write(&tmp, format!("other-{n}")).is_ok() {
                        let _ = std::fs::rename(&tmp, &target);
                    }
                    let _ = std::fs::remove_file(&tmp);
                }
            })
        };
        for i in 0..200 {
            let new = d.path().join(format!("busy.md.{i}.corvux.tmp"));
            let backup = d.path().join(format!("busy.md.{i}.bak.corvux.tmp"));
            std::fs::write(&new, format!("ours-{i}")).unwrap();
            match swap_in(&new, &target, &backup) {
                Ok(Swapped::Done(kept)) => {
                    let old = String::from_utf8(std::fs::read(&kept).unwrap()).unwrap();
                    assert!(
                        old.starts_with("other-") || old.starts_with("ours-"),
                        "{old}"
                    );
                    let _ = std::fs::remove_file(kept);
                }
                Ok(Swapped::Unavailable) => {
                    let _ = std::fs::remove_file(&new);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    assert_eq!(std::fs::read(&new).unwrap(), format!("ours-{i}").as_bytes());
                    let _ = std::fs::remove_file(&new);
                }
                Err(e) => panic!("a swap under a busy writer failed: {e}"),
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
    }
}

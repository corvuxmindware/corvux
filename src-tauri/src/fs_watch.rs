//! File-watch backend policy, shared by every watcher in the app.
//!
//! `notify`'s `RecommendedWatcher` is its kqueue backend on iOS and the BSDs.
//! kqueue needs one open descriptor per watched file AND directory, and the
//! kqueue 1.1.1 crate (via notify 8.2) also leaks descriptors when a watched
//! file is deleted or replaced by an atomic rename. That is how a 1,777-note
//! roost on iOS exhausted the process's descriptor table on 2026-11-30
//! (EMFILE everywhere: sync, secret store, sockets, unpair). So on those
//! targets ([`PER_FILE_FD_WATCHER`]) no watcher uses notify; each polls with a
//! walk that holds at most one directory descriptor at a time:
//!
//! - the roost watcher → `sync::engine::poll_watcher` (per-note changes, one
//!   poller per root shared by the index and sync watchers);
//! - the skill and subagent hot-reload watchers → [`DirPoller`] (any change →
//!   refresh, which is all their native callbacks do).
//!
//! `tests/fs_watch_guard.rs` fails if a notify watcher is constructed in a
//! file that doesn't consult [`PER_FILE_FD_WATCHER`], or if notify's
//! `macos_kqueue` feature is turned on (that would make macOS kqueue too).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::roostfs::observe::{entry_stamp, list_dir};

/// True on targets where notify's recommended watcher costs one descriptor
/// per watched path (kqueue). Every watcher must poll there instead.
pub(crate) const PER_FILE_FD_WATCHER: bool = cfg!(any(
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
));

/// Shortest pause between two polls.
pub(crate) const MIN_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Longest pause, reached only by very slow walks (≥ ~1.2 s).
pub(crate) const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// Interval = walk time × this, so polling costs at most 1/50 of one core.
const DUTY_FACTOR: u32 = 50;

/// The pause before the next poll, given how long the last walk took.
pub(crate) fn next_poll_interval(last_walk: Duration, min_interval: Duration) -> Duration {
    last_walk
        .saturating_mul(DUTY_FACTOR)
        .clamp(min_interval, MAX_POLL_INTERVAL.max(min_interval))
}

/// Fingerprint of everything under `dirs`: names, kinds and entry stamps,
/// through the observe-only primitives (`roostfs::observe`: one descriptor at
/// a time, never follows a symlink, never reads content). Listings are sorted
/// so an unchanged tree always hashes the same. A missing or unreadable
/// directory hashes as a marker, so it appearing, vanishing or becoming
/// readable also counts as a change.
fn fingerprint(dirs: &[PathBuf]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for dir in dirs {
        dir.hash(&mut hasher);
        let mut stack = vec![dir.clone()];
        while let Some(current) = stack.pop() {
            current.hash(&mut hasher);
            let mut listing = match list_dir(&current) {
                Ok(listing) => listing,
                Err(e) => {
                    ("unreadable", e.kind() as u32).hash(&mut hasher);
                    continue;
                }
            };
            listing.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, file_type) in listing {
                let path = current.join(&name);
                name.hash(&mut hasher);
                if file_type.is_dir() {
                    0u8.hash(&mut hasher);
                    stack.push(path);
                } else {
                    1u8.hash(&mut hasher);
                    entry_stamp(&path).ok().hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

/// A background poller over a few small directories. Drop to stop: the
/// thread notices on its next wake-up and exits.
pub(crate) struct DirPoller {
    /// `None` when there was nothing to watch (no thread was started).
    _stop: Option<mpsc::Sender<()>>,
}

/// Call `on_change` (on the poller thread) whenever anything under `dirs`
/// changes. The starting state is taken now and is not reported.
pub(crate) fn spawn_dir_poller(
    name: &str,
    dirs: Vec<PathBuf>,
    on_change: impl FnMut() + Send + 'static,
) -> std::io::Result<DirPoller> {
    spawn_dir_poller_every(name, dirs, MIN_POLL_INTERVAL, on_change)
}

fn spawn_dir_poller_every(
    name: &str,
    dirs: Vec<PathBuf>,
    min_interval: Duration,
    mut on_change: impl FnMut() + Send + 'static,
) -> std::io::Result<DirPoller> {
    if dirs.is_empty() {
        return Ok(DirPoller { _stop: None });
    }
    let started = Instant::now();
    let mut last = fingerprint(&dirs);
    let mut walk = started.elapsed();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name(format!("corvux-poll-{name}"))
        .spawn(move || loop {
            match stop_rx.recv_timeout(next_poll_interval(walk, min_interval)) {
                Err(RecvTimeoutError::Disconnected) => return,
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            }
            let started = Instant::now();
            let now = fingerprint(&dirs);
            walk = started.elapsed();
            if now != last {
                last = now;
                on_change();
            }
        })?;
    Ok(DirPoller {
        _stop: Some(stop_tx),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn interval_adapts_to_walk_cost_within_bounds() {
        let min = MIN_POLL_INTERVAL;
        assert_eq!(next_poll_interval(Duration::from_millis(3), min), min);
        assert_eq!(
            next_poll_interval(Duration::from_millis(500), min),
            Duration::from_secs(25)
        );
        assert_eq!(
            next_poll_interval(Duration::from_secs(10), min),
            MAX_POLL_INTERVAL
        );
        let tiny = Duration::from_millis(20);
        assert_eq!(next_poll_interval(Duration::ZERO, tiny), tiny);
    }

    // The policy itself (iOS ∈ PER_FILE_FD_WATCHER, every notify watcher
    // consults it) is locked textually by tests/fs_watch_guard.rs — a
    // `cfg!` constant can't be meaningfully asserted from the host.

    #[test]
    fn fingerprint_tracks_edits_adds_removes_and_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("s")).unwrap();
        std::fs::write(root.join("s/SKILL.md"), "a").unwrap();
        let dirs = vec![root.clone(), root.join("missing")];
        let base = fingerprint(&dirs);
        assert_eq!(base, fingerprint(&dirs), "unchanged tree is stable");

        // Same size, same inode: only the mtime shows this edit. A rewrite in
        // the same coarse clock tick (a few ms on Linux) keeps the old mtime,
        // which made this test fail on most Linux runs, so set a distinct one
        // the way a real later edit would.
        std::fs::write(root.join("s/SKILL.md"), "b").unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join("s/SKILL.md"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        let edited = fingerprint(&dirs);
        assert_ne!(base, edited, "edit");

        std::fs::create_dir_all(root.join("t")).unwrap();
        let added = fingerprint(&dirs);
        assert_ne!(edited, added, "new folder");

        std::fs::remove_dir_all(root.join("s")).unwrap();
        assert_ne!(added, fingerprint(&dirs), "removal");
    }

    #[test]
    fn nothing_to_watch_starts_no_thread() {
        let poller = spawn_dir_poller("empty", Vec::new(), || {}).unwrap();
        assert!(poller._stop.is_none());
    }

    #[test]
    fn dir_poller_calls_back_on_change_and_stops_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let poller = spawn_dir_poller_every(
            "test",
            vec![root.clone()],
            Duration::from_millis(20),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "baseline is not a change");

        std::fs::write(root.join("SKILL.md"), "x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        drop(poller);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(root.join("SKILL.md"), "changed after stop").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no callbacks after drop");
    }
}

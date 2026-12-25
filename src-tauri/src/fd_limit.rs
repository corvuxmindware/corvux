//! Process file-descriptor budget.
//!
//! iOS apps (and macOS apps launched from Finder) start with a soft
//! `RLIMIT_NOFILE` of 256. Corvux's steady state is far below that once no
//! watcher holds per-file descriptors (`fs_watch`, the structural fix for the
//! 2026-11-30 iOS EMFILE), but bursts are not: iroh/mDNS sockets, SQLite +
//! WAL/SHM for the graph and search databases, and up to 512 concurrent file
//! operations on tokio's blocking pool while a large sync lands. So at startup
//! the soft limit is raised toward the hard limit — never lowered, never above
//! 10,240 (`OPEN_MAX` on Apple platforms, where `setrlimit` refuses more).
//!
//! [`diagnostic_line`] reports usage vs. limit in the diagnostic report, so an
//! exhaustion is visible from a report instead of inferred from EMFILE spam.

/// The process's `RLIMIT_NOFILE`. `u64::MAX` = unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NofileLimit {
    pub(crate) soft: u64,
    pub(crate) hard: u64,
}

/// Candidate soft limits, best first. 10,240 is Apple's `OPEN_MAX`.
#[cfg(any(unix, test))]
const TARGETS: [u64; 5] = [10_240, 8_192, 4_096, 2_048, 1_024];

/// Soft limits worth trying, best first: every target (and the hard limit
/// itself when it is below the best target) that would RAISE the current soft
/// limit without exceeding the hard limit.
#[cfg(any(unix, test))]
fn candidates(current: NofileLimit) -> Vec<u64> {
    let mut out: Vec<u64> = TARGETS
        .iter()
        .copied()
        .chain((current.hard < TARGETS[0]).then_some(current.hard))
        .filter(|t| *t > current.soft && *t <= current.hard)
        .collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out.dedup();
    out
}

// `rlim_t` is u64 on the 64-bit targets but narrower on some 32-bit ones, so
// these casts are identities on one and real on the other. Values handled are
// limits (fit in u64) and targets ≤ 10,240 (fit in any rlim_t).
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn from_rlim(value: libc::rlim_t) -> u64 {
    if value == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        value as u64
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn to_rlim(value: u64) -> libc::rlim_t {
    value as libc::rlim_t
}

/// The current limit, or `None` if it can't be read.
#[cfg(unix)]
pub(crate) fn current() -> Option<NofileLimit> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes exactly one `rlimit` through a pointer to a
    // local we own; it touches nothing else.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return None;
    }
    Some(NofileLimit {
        soft: from_rlim(lim.rlim_cur),
        hard: from_rlim(lim.rlim_max),
    })
}

#[cfg(not(unix))]
pub(crate) fn current() -> Option<NofileLimit> {
    None
}

/// Raise the soft limit as far as allowed. Returns `(before, after)` when it
/// changed, `None` when it was already high enough or the OS refused every
/// candidate (the old limit then stays in force).
#[cfg(unix)]
pub(crate) fn raise_soft_limit() -> Option<(NofileLimit, NofileLimit)> {
    let before = current()?;
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: as in `current`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return None;
    }
    for target in candidates(before) {
        // The hard limit is passed back unchanged; only the soft one moves.
        let wanted = libc::rlimit {
            rlim_cur: to_rlim(target),
            rlim_max: lim.rlim_max,
        };
        // SAFETY: setrlimit reads exactly one `rlimit` from a pointer to a
        // local we own. Raising the soft limit within the hard limit is always
        // permitted; a refusal returns -1 and leaves the old limit in force.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) } == 0 {
            let after = current().unwrap_or(NofileLimit {
                soft: target,
                hard: before.hard,
            });
            return Some((before, after));
        }
    }
    None
}

#[cfg(not(unix))]
pub(crate) fn raise_soft_limit() -> Option<(NofileLimit, NofileLimit)> {
    None
}

/// Highest descriptor slot [`probe_fd_count`] asks about. Bounds the probe
/// when the soft limit is unlimited (a few ms of `fcntl` calls at most).
#[cfg(unix)]
const PROBE_CAP: u64 = 65_536;

/// Descriptors this process has open right now.
///
/// A directory listing is exact and cheap, but it is unavailable inside the
/// iOS app sandbox (`/dev/fd` is absent: ENOENT, seen on device 2026-11-30)
/// and when the table is already full (opening the listing fails with
/// EMFILE). Either way, fall back to [`probe_fd_count`], which needs no
/// descriptor of its own.
#[cfg(unix)]
pub(crate) fn open_fd_count() -> std::io::Result<usize> {
    let dir = if cfg!(any(target_os = "linux", target_os = "android")) {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    count_open_fds(std::path::Path::new(dir))
}

/// [`open_fd_count`] with the listing directory injectable, so the fallback
/// is testable on hosts where the real listing works.
#[cfg(unix)]
fn count_open_fds(dir: &std::path::Path) -> std::io::Result<usize> {
    match std::fs::read_dir(dir) {
        // The listing holds one descriptor of its own while it runs.
        Ok(entries) => Ok(entries.count().saturating_sub(1)),
        Err(listing_err) => match current() {
            Some(limit) => Ok(probe_fd_count(limit.soft)),
            None => Err(listing_err),
        },
    }
}

/// Count open descriptors by asking the kernel about every slot below
/// `limit` (capped at [`PROBE_CAP`]). A process can't hold a descriptor at or
/// above its soft limit unless the limit was lowered after it was opened,
/// which Corvux never does.
#[cfg(unix)]
fn probe_fd_count(limit: u64) -> usize {
    let top = libc::c_int::try_from(limit.min(PROBE_CAP)).unwrap_or(libc::c_int::MAX);
    (0..top)
        // SAFETY: F_GETFD only reads the descriptor's flags. On a closed slot
        // it returns -1 (EBADF); it never creates, closes or alters anything.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .count()
}

#[cfg(not(unix))]
pub(crate) fn open_fd_count() -> std::io::Result<usize> {
    Err(std::io::Error::other("not available on this platform"))
}

fn limit_text(value: u64) -> String {
    if value == u64::MAX {
        "unlimited".to_string()
    } else {
        value.to_string()
    }
}

/// One line for the diagnostic report, e.g.
/// `Open files: 87 of 10240 (hard: unlimited)`. When the table is full the
/// count itself fails with EMFILE — which is reported, since that is the
/// diagnosis.
pub(crate) fn diagnostic_line() -> String {
    let count = match open_fd_count() {
        Ok(n) => n.to_string(),
        Err(e) => format!("unavailable ({e})"),
    };
    match current() {
        Some(limit) => format!(
            "Open files: {count} of {} (hard: {})",
            limit_text(limit.soft),
            limit_text(limit.hard)
        ),
        None => format!("Open files: {count} (limit unknown)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(soft: u64, hard: u64) -> NofileLimit {
        NofileLimit { soft, hard }
    }

    #[test]
    fn candidates_only_raise_and_stay_within_the_hard_limit() {
        // iOS / Finder-launched macOS default.
        assert_eq!(
            candidates(limit(256, u64::MAX)),
            vec![10_240, 8_192, 4_096, 2_048, 1_024]
        );
        // A hard limit between targets is itself the best candidate.
        assert_eq!(candidates(limit(256, 3_000)), vec![3_000, 2_048, 1_024]);
        // Already high: nothing to do, and never lowered.
        assert!(candidates(limit(10_240, u64::MAX)).is_empty());
        assert!(candidates(limit(65_536, 1_048_576)).is_empty());
        // Hard limit at the soft limit: nothing possible.
        assert!(candidates(limit(256, 256)).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn raising_never_lowers_and_is_idempotent() {
        let before = current().expect("getrlimit works on unix");
        let _ = raise_soft_limit();
        let after = current().unwrap();
        assert!(after.soft >= before.soft);
        assert_eq!(after.hard, before.hard, "the hard limit is never touched");
        // A second raise has nothing left to do or lands on the same value.
        let _ = raise_soft_limit();
        assert_eq!(current().unwrap().soft, after.soft);
    }

    #[cfg(unix)]
    #[test]
    fn probe_counts_every_descriptor_we_hold() {
        // Other tests open and close files concurrently, so assert only on
        // descriptors this test owns: each is counted, and slots at or above
        // the probe's limit are not.
        let dir = tempfile::tempdir().unwrap();
        let held: Vec<std::fs::File> = (0..32)
            .map(|i| std::fs::File::create(dir.path().join(format!("f{i}"))).unwrap())
            .collect();
        let soft = current().unwrap().soft;
        assert!(probe_fd_count(soft) >= held.len(), "every held fd counted");
        assert_eq!(probe_fd_count(0), 0, "nothing below slot 0");
        // stdin/stdout/stderr occupy slots 0..3 in a test process.
        assert!(probe_fd_count(3) <= 3);
    }

    /// Regression (device, 2026-11-30): the iOS sandbox has no `/dev/fd`, so
    /// the report said "Open files: unavailable (No such file or directory)".
    /// A missing listing must fall back to the probe, not fail.
    #[cfg(unix)]
    #[test]
    fn missing_listing_dir_falls_back_to_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let held: Vec<std::fs::File> = (0..8)
            .map(|i| std::fs::File::create(dir.path().join(format!("f{i}"))).unwrap())
            .collect();
        let missing = dir.path().join("no-such-fd-dir");
        let n = count_open_fds(&missing).expect("falls back instead of failing");
        assert!(n >= held.len(), "counted {n}, holding {}", held.len());
    }

    #[cfg(unix)]
    #[test]
    fn diagnostic_line_reports_usage_and_limit() {
        assert!(open_fd_count().unwrap() > 0);
        let line = diagnostic_line();
        assert!(line.starts_with("Open files: "), "{line}");
        assert!(line.contains(" of "), "{line}");
    }
}

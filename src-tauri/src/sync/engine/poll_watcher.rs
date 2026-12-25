//! Descriptor-bounded polling backend for
//! [`RoostWatcher`](super::watcher::RoostWatcher).
//!
//! # Why this exists
//!
//! On iOS (and the BSDs) `notify`'s `RecommendedWatcher` is its kqueue
//! backend. kqueue can only watch a vnode through an open descriptor, so a
//! recursive watch holds ONE fd PER FILE AND DIRECTORY in the roost. On top of
//! that, notify 8.2 + kqueue 1.1.1 leak descriptors whenever a watched file is
//! deleted or replaced by an atomic rename (the fd stays orphaned in kqueue's
//! list, or a re-added name's fd is never closed — it survives even dropping
//! the watcher). Corvux runs two roost watchers (index + sync engine) and saves
//! by tmp-then-rename, so on 2026-11-30 a 1,777-note roost on iOS ran the
//! whole process out of descriptors: sync sessions, the secret-store seed
//! read, iroh's sockets and unpair all failed with EMFILE. iOS has no
//! recursive change-notification API that avoids per-vnode descriptors
//! (FSEvents is macOS-only; `DispatchSource` is kqueue), so on those targets
//! the watcher polls instead.
//!
//! # How it works
//!
//! - **O(1) descriptors, observe-only.** Each tick walks the roost
//!   depth-first, reading one directory listing completely and closing it
//!   before `lstat`ing its entries by path. At most one descriptor is open at
//!   any instant, whatever the roost size. The walk itself goes through
//!   `roostfs::observe` only (list + `lstat`: no content read, no write); a
//!   folder listed as a symlink is never descended, and re-checks read the
//!   parent's listing rather than following a path. Two residual follows are
//!   by design and read no content: `read_dir` on a folder swapped for a
//!   symlink between two listings (names only), and the shared [`classify`],
//!   which canonicalizes a candidate precisely to reject paths that escape the
//!   roost. Ignored trees (`.git`, `.corvux` internals, `.obsidian`, …) are
//!   pruned, not walked.
//! - **One walk per root.** Every `RoostWatcher` on the same root path shares
//!   one poller thread and one snapshot (the index watcher and the sync
//!   watcher would otherwise each walk and each hold a copy). The key is the
//!   path exactly as given, NOT canonicalized: reported `abs` paths are built
//!   from the poller's root, and the index watcher forwards them to a frontend
//!   that matches its own spelling — two spellings of one roost get two
//!   pollers (twice the cost, never a wrong path). The thread lives while any
//!   subscriber does: `SyncEngine::stop()` drops only the engine's
//!   subscription (synchronously, so nothing reaches the engine afterwards),
//!   and the poller carries on for the index watcher.
//! - **Change detection** compares (mtime ns, ctime ns, size, inode), like
//!   git's stat cache: an atomic replace, a same-second edit and a restored
//!   older mtime are all caught (notify's own `PollWatcher` keys on whole-second
//!   mtime increases only, which misses all three).
//! - **Unknown is not deleted.** A directory that can't be listed, or a note
//!   that can't be stat'd, keeps its previous entries and emits nothing. A root
//!   that can't be listed skips the tick. A failed or partial walk never turns
//!   into removals (same rule as the overflow reconciles).
//! - **Settle.** Candidates are re-checked after [`SETTLE`]: a file still being
//!   written is deferred one tick (and delivered on the next even if it is
//!   still changing, so a continuously-written file can't starve); a "removed"
//!   path that is back is a modification, not a delete.
//! - **Same semantics as the native backend.** Every change goes through the
//!   shared [`classify`] filter and the same [`ChangeSender`] overflow rules, so
//!   consumers can't tell the backends apart. A vanished folder becomes ONE
//!   `RemovedPrefix` (its notes are not also reported one by one), which keeps
//!   the engine's "refuse a mass removal as a whole" guard intact.
//! - **Cost.** The interval adapts to the walk time: `walk × 50`, clamped to
//!   [5 s, 60 s] (≤ 2 % of one core). Measured on an M-series Mac: 2,000 notes
//!   ≈ 3 ms per walk, 100,000 notes ≈ 210 ms, peak 4 descriptors process-wide.
//!   iOS freezes the thread while the app is suspended; the first tick after a
//!   resume is already overdue, so edits made in other apps are picked up
//!   right away.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use notify::event::{DataChange, EventKind, ModifyKind, RemoveKind};
use tracing::{debug, info, warn};

use super::watcher::{
    classify, is_ignored_location, is_watchable, make_removed_prefix, ChangeSender, LocalChange,
    SYNCABLE_CORVUX_PREFIXES,
};
use crate::fs_watch::{next_poll_interval, MIN_POLL_INTERVAL};
use crate::roostfs::observe::{entry_stamp, list_dir, lstat, FileType, Stamp};
use crate::sync::error::StoreError;

/// Re-check delay for detected changes (same window as the native debounce).
const SETTLE: Duration = Duration::from_millis(250);

/// Poll timing. Production uses [`Tuning::default`]; tests shrink it.
///
/// The floor is [`MIN_POLL_INTERVAL`] (5 s): external edits on iOS come from
/// other apps (usually while Corvux is in the background) or iCloud, where a
/// few seconds of latency is invisible. In-app saves never wait for the
/// poller — they reach the engine through the `notify_local_write` funnel.
#[derive(Debug, Clone, Copy)]
pub(super) struct Tuning {
    pub(super) min_interval: Duration,
    pub(super) settle: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            min_interval: MIN_POLL_INTERVAL,
            settle: SETTLE,
        }
    }
}

/// Stamp a note the way the walk does: `lstat`, never following a symlink
/// (a symlinked note is stamped as the link — `roostfs::observe`).
fn stat_note(abs: &Path) -> std::io::Result<Stamp> {
    entry_stamp(abs)
}

/// Roost-relative view of the watchable tree.
#[derive(Debug, Default, Clone)]
struct Snapshot {
    /// Watchable notes (`is_watchable`) and their stamps.
    files: HashMap<PathBuf, Stamp>,
    /// Non-ignored directories, so a vanished folder can be reported once.
    dirs: HashSet<PathBuf>,
}

/// Paths whose state could not be read this walk. Their absence proves
/// nothing: they are carried forward, never reported as removed.
#[derive(Debug, Default)]
struct Unknown {
    dirs: HashSet<PathBuf>,
    files: HashSet<PathBuf>,
}

impl Unknown {
    fn covers(&self, rel: &Path) -> bool {
        self.files.contains(rel) || rel.ancestors().any(|a| self.dirs.contains(a))
    }
}

#[derive(Debug, Default)]
struct Scan {
    snap: Snapshot,
    unknown: Unknown,
}

/// Walk into `dir`? Everything not ignored, plus the ancestors of the
/// syncable `.corvux/skills/` and `.corvux/agents/` carve-outs (`.corvux`
/// itself is ignored, but those two subtrees are user content).
fn should_descend(root: &Path, dir: &Path) -> bool {
    if !is_ignored_location(root, dir) {
        return true;
    }
    let Ok(rel) = dir.strip_prefix(root) else {
        return false;
    };
    let rel = rel.to_string_lossy().replace('\\', "/");
    SYNCABLE_CORVUX_PREFIXES.iter().any(|prefix| {
        let prefix = prefix.trim_end_matches('/');
        prefix == rel || prefix.starts_with(&format!("{rel}/"))
    })
}

/// Walk the roost. `Err` only when the root itself can't be listed (the
/// whole tick is then unknown); anything deeper that fails is recorded in
/// [`Unknown`].
fn scan(root: &Path) -> std::io::Result<Scan> {
    let mut out = Scan::default();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let listing = match list_dir(&root.join(&rel)) {
            Ok(listing) => listing,
            Err(e) if rel.as_os_str().is_empty() => return Err(e),
            Err(_) => {
                out.unknown.dirs.insert(rel);
                continue;
            }
        };
        for (name, file_type) in listing {
            let child = rel.join(&name);
            let abs = root.join(&child);
            if file_type.is_dir() {
                if should_descend(root, &abs) {
                    if !is_ignored_location(root, &abs) {
                        out.snap.dirs.insert(child.clone());
                    }
                    stack.push(child);
                }
            } else if is_watchable(root, &abs) {
                match stat_note(&abs) {
                    Ok(stamp) => {
                        out.snap.files.insert(child, stamp);
                    }
                    // Vanished between listing and stat, or unreadable:
                    // undecided this tick, the next walk settles it.
                    Err(_) => {
                        out.unknown.files.insert(child);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// What changed between two walks, before the settle re-check.
#[derive(Debug, Default, PartialEq, Eq)]
struct Diff {
    /// New or modified notes.
    changed: Vec<PathBuf>,
    /// Notes that are gone and whose folder is not itself gone.
    removed_files: Vec<PathBuf>,
    /// Topmost vanished folders (a nested vanished folder is covered by its
    /// parent's prefix).
    removed_dirs: Vec<PathBuf>,
}

impl Diff {
    fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed_files.is_empty() && self.removed_dirs.is_empty()
    }
}

fn diff(old: &Snapshot, scan: &Scan) -> Diff {
    let gone_dirs: HashSet<&Path> = old
        .dirs
        .iter()
        .filter(|d| !scan.snap.dirs.contains(*d) && !scan.unknown.covers(d))
        .map(PathBuf::as_path)
        .collect();
    let inside_gone_dir = |rel: &Path| rel.ancestors().skip(1).any(|a| gone_dirs.contains(a));

    let mut changed: Vec<PathBuf> = scan
        .snap
        .files
        .iter()
        .filter(|(rel, stamp)| old.files.get(*rel) != Some(*stamp))
        .map(|(rel, _)| rel.clone())
        .collect();
    let mut removed_files: Vec<PathBuf> = old
        .files
        .keys()
        .filter(|rel| {
            !scan.snap.files.contains_key(*rel)
                && !scan.unknown.covers(rel)
                && !inside_gone_dir(rel)
        })
        .cloned()
        .collect();
    let mut removed_dirs: Vec<PathBuf> = gone_dirs
        .iter()
        .filter(|d| !inside_gone_dir(d))
        .map(|d| d.to_path_buf())
        .collect();
    changed.sort();
    removed_files.sort();
    removed_dirs.sort();
    Diff {
        changed,
        removed_files,
        removed_dirs,
    }
}

/// Copy every old entry the walk could not see (under an unknown dir, or an
/// unreadable file) into the new snapshot, unchanged.
fn carry_forward(old: &Snapshot, unknown: &Unknown, next: &mut Snapshot) {
    for (rel, stamp) in &old.files {
        if !next.files.contains_key(rel) && unknown.covers(rel) {
            next.files.insert(rel.clone(), *stamp);
        }
    }
    for dir in &old.dirs {
        if !next.dirs.contains(dir) && unknown.covers(dir) {
            next.dirs.insert(dir.clone());
        }
    }
}

/// Settle re-check: does an entry exist under EXACTLY this name? Answered
/// from its parent's listing (cached per parent for one tick), never a path
/// lookup: on a case- or normalization-insensitive volume (APFS) `lstat` of
/// `Note.md` also finds `note.md`, which would keep a renamed entry — or a
/// renamed folder's whole subtree — alive in the snapshot forever. Listing the
/// parent also never follows a symlink at the entry itself.
#[derive(Default)]
struct ExactListings {
    parents: HashMap<PathBuf, Option<HashMap<std::ffi::OsString, FileType>>>,
}

impl ExactListings {
    /// `Ok(Some(type))` = present under this exact name, `Ok(None)` = absent,
    /// `Err` = the parent couldn't be listed (unknown — never a removal).
    fn lookup(&mut self, abs: &Path) -> std::io::Result<Option<FileType>> {
        let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
            return Err(std::io::Error::other("no parent"));
        };
        let listing = self
            .parents
            .entry(parent.to_path_buf())
            .or_insert_with(|| list_dir(parent).ok().map(|l| l.into_iter().collect()));
        match listing {
            Some(entries) => Ok(entries.get(name).copied()),
            None => Err(std::io::Error::other("parent unreadable")),
        }
    }
}

/// Put the old view of `dir` and everything under it back into `next` — used
/// when a folder that looked gone is still there at the settle re-check (its
/// contents were not walked this tick).
fn restore_subtree(old: &Snapshot, dir: &Path, next: &mut Snapshot) {
    for (rel, stamp) in &old.files {
        if rel.starts_with(dir) {
            next.files.entry(rel.clone()).or_insert(*stamp);
        }
    }
    for d in &old.dirs {
        if d.starts_with(dir) {
            next.dirs.insert(d.clone());
        }
    }
}

const MODIFIED: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Any));
const FILE_REMOVED: EventKind = EventKind::Remove(RemoveKind::File);

/// One root's poll state. Owned by the poller thread; pure enough to drive
/// directly from tests.
struct PollState {
    root: PathBuf,
    snap: Snapshot,
    /// Notes seen changing at one walk and still changing at its settle
    /// re-check. Delivered at the next walk whatever their state.
    deferred: HashSet<PathBuf>,
    last_walk: Duration,
    root_failing: bool,
}

impl PollState {
    /// Take the starting snapshot. Nothing is reported for what is already
    /// there — like a native watch, only later changes count.
    fn baseline(root: PathBuf) -> std::io::Result<Self> {
        let started = Instant::now();
        let scan = scan(&root)?;
        let last_walk = started.elapsed();
        info!(
            notes = scan.snap.files.len(),
            folders = scan.snap.dirs.len(),
            walk_ms = last_walk.as_millis() as u64,
            "roost poller: baseline taken"
        );
        Ok(Self {
            root,
            snap: scan.snap,
            deferred: HashSet::new(),
            last_walk,
            root_failing: false,
        })
    }

    /// One poll: walk, diff, settle, classify. Returns the changes to deliver.
    fn tick(&mut self, settle: Duration) -> Vec<LocalChange> {
        let started = Instant::now();
        let scan = match scan(&self.root) {
            Ok(scan) => scan,
            Err(error) => {
                if !self.root_failing {
                    warn!(%error, "roost poller: the roost root can't be listed — reporting nothing until it can");
                    self.root_failing = true;
                }
                return Vec::new();
            }
        };
        if self.root_failing {
            info!("roost poller: the roost root is readable again");
            self.root_failing = false;
        }
        self.last_walk = started.elapsed();
        if !scan.unknown.dirs.is_empty() || !scan.unknown.files.is_empty() {
            debug!(
                folders = scan.unknown.dirs.len(),
                notes = scan.unknown.files.len(),
                "roost poller: some paths were unreadable this walk — kept as they were"
            );
        }

        let diff = diff(&self.snap, &scan);
        let Scan {
            snap: mut next,
            unknown,
        } = scan;
        carry_forward(&self.snap, &unknown, &mut next);
        if diff.is_empty() {
            self.finish(next);
            return Vec::new();
        }
        if !settle.is_zero() {
            std::thread::sleep(settle);
        }

        let mut changes = Vec::new();
        let mut listings = ExactListings::default();
        for dir in &diff.removed_dirs {
            let abs = self.root.join(dir);
            match listings.lookup(&abs) {
                // Gone, or no longer a folder under this exact name.
                Ok(None) => self.push_removed_prefix(&abs, &mut changes),
                Ok(Some(file_type)) if !file_type.is_dir() => {
                    self.push_removed_prefix(&abs, &mut changes)
                }
                // Back, or its parent is unreadable: its contents were not
                // walked this tick, so keep the old view; the next walk decides.
                Ok(Some(_)) | Err(_) => restore_subtree(&self.snap, dir, &mut next),
            }
        }
        for rel in &diff.removed_files {
            let abs = self.root.join(rel);
            // `removed_files` are keys of the old snapshot; no panic sites in
            // the poller (release builds abort on panic).
            let Some(&old) = self.snap.files.get(rel) else {
                continue;
            };
            match listings.lookup(&abs) {
                // Gone — or the name now belongs to a folder (the note is gone
                // either way; native reports the delete too, and the walk
                // picks the folder up next tick).
                Ok(None) => {
                    self.deferred.remove(rel);
                    if let Some(change) = classify(&self.root, &abs, &FILE_REMOVED) {
                        changes.push(change);
                    }
                }
                Ok(Some(file_type)) if file_type.is_dir() => {
                    self.deferred.remove(rel);
                    if let Some(change) = classify(&self.root, &abs, &FILE_REMOVED) {
                        changes.push(change);
                    }
                }
                // It came back under the same name (unlink-then-create save):
                // a modification at most, never a delete.
                Ok(Some(_)) => match stat_note(&abs) {
                    Ok(now) => {
                        next.files.insert(rel.clone(), now);
                        if now != old {
                            if let Some(change) = classify(&self.root, &abs, &MODIFIED) {
                                changes.push(change);
                            }
                        }
                    }
                    Err(_) => {
                        next.files.insert(rel.clone(), old);
                    }
                },
                Err(_) => {
                    next.files.insert(rel.clone(), old);
                }
            }
        }
        for rel in &diff.changed {
            let abs = self.root.join(rel);
            let Some(&seen) = next.files.get(rel) else {
                continue; // `changed` are keys of this walk's snapshot
            };
            match stat_note(&abs) {
                Ok(now) if now == seen => {
                    self.deferred.remove(rel);
                    if let Some(change) = classify(&self.root, &abs, &MODIFIED) {
                        changes.push(change);
                    }
                }
                // Still being written a whole interval later: deliver anyway.
                Ok(now) if self.deferred.remove(rel) => {
                    next.files.insert(rel.clone(), now);
                    if let Some(change) = classify(&self.root, &abs, &MODIFIED) {
                        changes.push(change);
                    }
                }
                // Mid-write: keep the old stamp so the next walk sees it again.
                Ok(_) => {
                    self.deferred.insert(rel.clone());
                    self.restore_old_stamp(rel, &mut next);
                }
                // Gone (or unreadable) during settle: the next walk decides.
                Err(_) => {
                    self.deferred.remove(rel);
                    self.restore_old_stamp(rel, &mut next);
                }
            }
        }
        self.finish(next);
        changes
    }

    fn push_removed_prefix(&self, abs: &Path, changes: &mut Vec<LocalChange>) {
        if !is_ignored_location(&self.root, abs) {
            if let Some(change) = make_removed_prefix(&self.root, abs) {
                changes.push(change);
            }
        }
    }

    fn restore_old_stamp(&self, rel: &Path, next: &mut Snapshot) {
        match self.snap.files.get(rel) {
            Some(old) => {
                next.files.insert(rel.to_path_buf(), *old);
            }
            None => {
                next.files.remove(rel);
            }
        }
    }

    fn finish(&mut self, next: Snapshot) {
        self.snap = next;
        // A deferred brand-new note is not in the snapshot (so the next walk
        // sees it as new again); drop only entries for notes that are gone.
        let root = &self.root;
        self.deferred.retain(|rel| lstat(&root.join(rel)).is_ok());
    }
}

/// One poller, shared by every watcher on the same root.
struct Shared {
    subscribers: Mutex<Vec<(u64, ChangeSender)>>,
    /// Never sent on: dropping `Shared` drops it, and the poller thread's
    /// `recv_timeout` returns `Disconnected` and the thread exits.
    _stop: Mutex<mpsc::Sender<()>>,
    #[cfg(test)]
    exited: Arc<std::sync::atomic::AtomicBool>,
}

impl Shared {
    fn deliver(&self, changes: &[LocalChange]) {
        let mut subscribers = self.subscribers.lock().unwrap_or_else(|p| p.into_inner());
        // `deliver` fails only when that receiver has shut down.
        subscribers.retain(|(_, out)| out.deliver(changes.iter().cloned()).is_ok());
    }
}

/// A subscription to a root's poller. Drop to unsubscribe; the poller stops
/// when its last subscription is gone.
pub(super) struct PollWatch {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for PollWatch {
    fn drop(&mut self) {
        let mut subscribers = self
            .shared
            .subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        subscribers.retain(|(id, _)| *id != self.id);
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Weak<Shared>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<Shared>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

static NEXT_SUBSCRIBER: AtomicU64 = AtomicU64::new(1);

/// Subscribe `out` to the poller for `root`, starting one (with a
/// synchronous baseline walk, like a native watch arming) if none runs.
pub(super) fn subscribe(root: PathBuf, out: ChangeSender) -> Result<PollWatch, StoreError> {
    subscribe_with(root, out, Tuning::default())
}

/// [`subscribe`] with explicit timing (tests). Timing applies only when this
/// call starts the poller.
pub(super) fn subscribe_with(
    root: PathBuf,
    out: ChangeSender,
    tuning: Tuning,
) -> Result<PollWatch, StoreError> {
    let live = |registry: &mut HashMap<PathBuf, Weak<Shared>>| {
        registry.retain(|_, poller| poller.strong_count() > 0);
        registry.get(&root).and_then(Weak::upgrade)
    };
    if let Some(shared) = live(&mut registry().lock().unwrap_or_else(|p| p.into_inner())) {
        return Ok(attach(shared, out));
    }
    // The baseline walks the whole roost: take it OUTSIDE the process-wide
    // registry lock so subscribers for other roots never wait on it.
    let state = PollState::baseline(root.clone()).map_err(StoreError::Io)?;
    let mut registry = registry().lock().unwrap_or_else(|p| p.into_inner());
    let shared = match live(&mut registry) {
        // Another subscriber started this root's poller meanwhile: join it
        // and drop our baseline.
        Some(shared) => shared,
        None => {
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            #[cfg(test)]
            let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let shared = Arc::new(Shared {
                subscribers: Mutex::new(Vec::new()),
                _stop: Mutex::new(stop_tx),
                #[cfg(test)]
                exited: exited.clone(),
            });
            let poller = Arc::downgrade(&shared);
            std::thread::Builder::new()
                .name("corvux-roost-poll".into())
                .spawn(move || {
                    run(poller, stop_rx, state, tuning);
                    #[cfg(test)]
                    exited.store(true, Ordering::Release);
                })
                .map_err(StoreError::Io)?;
            registry.insert(root, Arc::downgrade(&shared));
            shared
        }
    };
    drop(registry);
    Ok(attach(shared, out))
}

fn attach(shared: Arc<Shared>, out: ChangeSender) -> PollWatch {
    let id = NEXT_SUBSCRIBER.fetch_add(1, Ordering::Relaxed);
    shared
        .subscribers
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((id, out));
    PollWatch { shared, id }
}

fn run(poller: Weak<Shared>, stop: mpsc::Receiver<()>, mut state: PollState, tuning: Tuning) {
    loop {
        match stop.recv_timeout(next_poll_interval(state.last_walk, tuning.min_interval)) {
            Err(RecvTimeoutError::Disconnected) => return,
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
        }
        let changes = state.tick(tuning.settle);
        if changes.is_empty() {
            continue;
        }
        let Some(shared) = poller.upgrade() else {
            return;
        };
        shared.deliver(&changes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::engine::watcher::{change_channel, WatcherEvent};
    use std::collections::BTreeSet;

    /// Descriptors this process holds on paths under `root` (test probe for the
    /// "no per-file descriptors" contract). macOS: `F_GETPATH`; Linux/Android:
    /// `/proc/self/fd` links.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    fn open_fds_under(root: &Path) -> usize {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let fd_dir = if cfg!(target_os = "macos") {
            "/dev/fd"
        } else {
            "/proc/self/fd"
        };
        let fds: Vec<i32> = std::fs::read_dir(fd_dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        fds.into_iter()
            .filter_map(fd_path)
            .filter(|path| path.starts_with(&root))
            .count()
    }

    #[cfg(target_os = "macos")]
    fn fd_path(fd: i32) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let mut buf = vec![0u8; libc::MAXPATHLEN as usize];
        // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes (NUL-terminated) into
        // `buf`, which is exactly that long. An fd closed meanwhile just fails.
        let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc == -1 {
            return None;
        }
        let len = buf.iter().position(|b| *b == 0)?;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len])))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn fd_path(fd: i32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// The app's own save shape: `<name>.corvux.tmp`, then rename over.
    fn atomic_write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        let tmp = path.with_file_name(format!(
            "{}.corvux.tmp",
            path.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&tmp, body).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }

    /// Render changes as stable strings for assertions.
    fn names(changes: &[LocalChange]) -> BTreeSet<String> {
        changes
            .iter()
            .map(|c| match c {
                LocalChange::Modified { path, .. } => format!("M {}", path.0),
                LocalChange::ModifiedWithContent { path, .. } => format!("C {}", path.0),
                LocalChange::Removed { path } => format!("D {}", path.0),
                LocalChange::RemovedPrefix { prefix } => format!("P {}", prefix.0),
            })
            .collect()
    }

    fn state(root: &Path) -> PollState {
        PollState::baseline(root.to_path_buf()).unwrap()
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn baseline_reports_nothing_and_edits_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.md", "one");
        write(root, "sub/b.md", "two");
        let mut poll = state(root);
        assert!(poll.tick(Duration::ZERO).is_empty(), "no change yet");

        atomic_write(root, "a.md", "one, edited");
        write(root, "sub/c.md", "new");
        assert_eq!(
            names(&poll.tick(Duration::ZERO)),
            set(&["M a.md", "M sub/c.md"])
        );
        assert!(poll.tick(Duration::ZERO).is_empty(), "reported once");
    }

    #[test]
    fn same_size_same_second_replace_is_still_detected() {
        // notify's PollWatcher misses this (whole-second mtime, `>` only).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "a.md", "aaaa");
        let mut poll = state(root);
        atomic_write(root, "a.md", "bbbb");
        assert_eq!(names(&poll.tick(Duration::ZERO)), set(&["M a.md"]));
    }

    #[test]
    fn ignored_locations_and_temp_files_are_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let mut poll = state(root);
        write(root, ".git/x.md", "x");
        write(root, ".obsidian/y.md", "y");
        write(root, ".corvux/sync/z.md", "z");
        write(root, ".corvux/skills/s/SKILL.md", "skill");
        write(root, ".corvux/agents/a/AGENT.md", "agent");
        write(root, "note.md.corvux.tmp", "tmp");
        write(root, "image.png", "png");
        write(root, "notes/.draft/hidden.md", "h");
        assert_eq!(
            names(&poll.tick(Duration::ZERO)),
            set(&["M .corvux/agents/a/AGENT.md", "M .corvux/skills/s/SKILL.md"])
        );
    }

    #[test]
    fn deleted_note_is_a_single_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "keep.md", "k");
        write(root, "gone.md", "g");
        let mut poll = state(root);
        std::fs::remove_file(root.join("gone.md")).unwrap();
        assert_eq!(names(&poll.tick(Duration::ZERO)), set(&["D gone.md"]));
        assert!(poll.tick(Duration::ZERO).is_empty());
    }

    #[test]
    fn deleted_folder_is_one_prefix_removal_not_one_per_note() {
        // Keeps the engine's "refuse a mass removal as a whole" guard intact.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..30 {
            write(root, &format!("projects/old/deep/n{i}.md"), "x");
        }
        write(root, "projects/live.md", "l");
        let mut poll = state(root);
        std::fs::remove_dir_all(root.join("projects/old")).unwrap();
        assert_eq!(names(&poll.tick(Duration::ZERO)), set(&["P projects/old"]));
    }

    #[test]
    fn renamed_note_is_a_removal_plus_a_new_note() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "before.md", "body");
        let mut poll = state(root);
        std::fs::rename(root.join("before.md"), root.join("after.md")).unwrap();
        assert_eq!(
            names(&poll.tick(Duration::ZERO)),
            set(&["D before.md", "M after.md"])
        );
    }

    /// On a case-insensitive volume (APFS default; this host) `lstat` of the
    /// old name still succeeds after a case-only rename. The settle re-check
    /// must use the parent's exact listing, or the old entry (or a renamed
    /// folder's whole subtree) lingers in the snapshot forever.
    #[test]
    fn case_only_renames_leave_no_phantom_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "Note.md", "body");
        write(root, "Projects/a.md", "a");
        let mut poll = state(root);
        std::fs::rename(root.join("Note.md"), root.join("note.md")).unwrap();
        std::fs::rename(root.join("Projects"), root.join("projects")).unwrap();
        assert_eq!(
            names(&poll.tick(Duration::ZERO)),
            set(&["D Note.md", "M note.md", "P Projects", "M projects/a.md"])
        );
        assert!(poll.tick(Duration::ZERO).is_empty(), "nothing lingers");
        assert!(!poll.snap.files.contains_key(Path::new("Note.md")));
        assert!(!poll.snap.files.contains_key(Path::new("Projects/a.md")));
        assert!(!poll.snap.dirs.contains(Path::new("Projects")));
    }

    /// A folder replaced by a same-named file is a folder removal (native
    /// reports the delete too), not a "came back".
    #[test]
    fn folder_replaced_by_a_file_is_a_prefix_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "f/n.md", "x");
        let mut poll = state(root);
        std::fs::remove_dir_all(root.join("f")).unwrap();
        std::fs::write(root.join("f"), "now a file").unwrap();
        assert_eq!(names(&poll.tick(Duration::ZERO)), set(&["P f"]));
        assert!(poll.tick(Duration::ZERO).is_empty());
    }

    /// The twin: a note replaced by a same-named folder is a note removal
    /// (and the folder's contents are new), with no phantom left behind.
    #[test]
    fn note_replaced_by_a_same_named_folder_is_a_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "x.md", "note");
        let mut poll = state(root);
        std::fs::remove_file(root.join("x.md")).unwrap();
        write(root, "x.md/inner.md", "inside");
        assert_eq!(
            names(&poll.tick(Duration::ZERO)),
            set(&["D x.md", "M x.md/inner.md"])
        );
        assert!(poll.tick(Duration::ZERO).is_empty(), "nothing lingers");
        assert!(!poll.snap.files.contains_key(Path::new("x.md")));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_folder_is_never_reported_as_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..5 {
            write(root, &format!("locked/n{i}.md"), "x");
        }
        let mut poll = state(root);
        let locked = root.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            // Running as root: permissions don't bind, nothing to test.
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let while_locked = poll.tick(Duration::ZERO);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            while_locked.is_empty(),
            "an unreadable folder must not look deleted: {:?}",
            names(&while_locked)
        );
        assert!(
            poll.tick(Duration::ZERO).is_empty(),
            "readable again and unchanged: nothing to report"
        );
    }

    #[test]
    fn unreadable_root_reports_nothing_and_keeps_the_snapshot() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("roost");
        write(&root, "a.md", "a");
        write(&root, "sub/b.md", "b");
        let mut poll = state(&root);
        let aside = parent.path().join("aside");
        std::fs::rename(&root, &aside).unwrap(); // unmounted / evicted
        assert!(
            poll.tick(Duration::ZERO).is_empty(),
            "root missing ≠ notes deleted"
        );
        std::fs::rename(&aside, &root).unwrap();
        assert!(poll.tick(Duration::ZERO).is_empty(), "back and unchanged");
    }

    #[test]
    fn folder_that_reappears_by_the_settle_check_is_not_removed() {
        // The settle re-check sees the folder again: nothing is reported and
        // its notes stay tracked.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "f/n.md", "x");
        let mut poll = state(root);
        let mut scan_now = scan(root).unwrap();
        scan_now.snap.dirs.remove(Path::new("f"));
        scan_now.snap.files.remove(Path::new("f/n.md"));
        let d = diff(&poll.snap, &scan_now);
        assert_eq!(d.removed_dirs, vec![PathBuf::from("f")]);
        // Through `tick`: the real disk still has the folder, so nothing.
        assert!(poll.tick(Duration::ZERO).is_empty());
        assert!(poll.snap.files.contains_key(Path::new("f/n.md")));
    }

    /// The probe the regression test relies on really sees descriptors held
    /// under the root — so a per-file-descriptor backend WOULD fail it.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    #[test]
    fn fd_probe_sees_descriptors_held_under_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..10 {
            write(root, &format!("sub/n{i}.md"), "x");
        }
        assert_eq!(open_fds_under(root), 0);
        let held: Vec<_> = (0..10)
            .map(|i| std::fs::File::open(root.join(format!("sub/n{i}.md"))).unwrap())
            .collect();
        assert_eq!(open_fds_under(root), 10);
        drop(held);
        assert_eq!(open_fds_under(root), 0);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn holds_no_per_file_descriptors_at_2000_notes_across_saves() {
        // Regression for the 2026-11-30 iOS EMFILE: the kqueue backend held
        // ~1 fd per note and leaked more on every atomic save. The poll
        // backend must hold none at rest, whatever the roost size.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for i in 0..2000 {
            write(&root, &format!("d{}/s{}/note {i}.md", i / 200, i % 10), "x");
        }
        let (tx, mut rx) = change_channel();
        let tuning = Tuning {
            min_interval: Duration::from_millis(40),
            settle: Duration::from_millis(5),
        };
        let watch = subscribe_with(root.clone(), tx, tuning).unwrap();
        assert_eq!(open_fds_under(&root), 0, "baseline must close everything");

        let mut expected = BTreeSet::new();
        for round in 0..3 {
            for i in (round * 50)..(round * 50 + 50) {
                let rel = format!("d{}/s{}/note {i}.md", i / 200, i % 10);
                atomic_write(&root, &rel, &format!("round {round}"));
                expected.insert(format!("M {rel}"));
            }
        }
        let mut seen = BTreeSet::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !expected.is_subset(&seen) && Instant::now() < deadline {
            if let Ok(Some(WatcherEvent::Change(change))) =
                tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                seen.extend(names(&[change]));
            }
        }
        assert!(
            expected.is_subset(&seen),
            "missed saves: {:?}",
            expected.difference(&seen).take(5).collect::<Vec<_>>()
        );
        // At most the one directory the walk may have open right now.
        let held = (0..5).map(|_| open_fds_under(&root)).min().unwrap();
        assert!(held <= 1, "poller holds {held} descriptors under the roost");

        let exited = watch.shared.exited.clone();
        drop(watch);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !exited.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(exited.load(Ordering::Acquire), "poller thread must stop");
        assert_eq!(open_fds_under(&root), 0, "nothing left open after stop");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchers_on_one_root_share_one_poller_and_each_get_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        write(&root, "a.md", "a");
        let tuning = Tuning {
            min_interval: Duration::from_millis(30),
            settle: Duration::ZERO,
        };
        let (tx1, mut rx1) = change_channel();
        let (tx2, mut rx2) = change_channel();
        let w1 = subscribe_with(root.clone(), tx1, tuning).unwrap();
        let w2 = subscribe_with(root.clone(), tx2, tuning).unwrap();
        assert!(Arc::ptr_eq(&w1.shared, &w2.shared), "one poller per root");

        write(&root, "b.md", "b");
        for rx in [&mut rx1, &mut rx2] {
            let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("change delivered")
                .unwrap();
            match got {
                WatcherEvent::Change(LocalChange::Modified { path, .. }) => {
                    assert_eq!(path.0, "b.md")
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        // Dropping one subscriber keeps the other fed.
        drop(w1);
        write(&root, "c.md", "c");
        let got = tokio::time::timeout(Duration::from_secs(10), rx2.recv())
            .await
            .expect("change delivered")
            .unwrap();
        assert!(matches!(
            got,
            WatcherEvent::Change(LocalChange::Modified { ref path, .. }) if path.0 == "c.md"
        ));
        let exited = w2.shared.exited.clone();
        drop(w2);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !exited.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            exited.load(Ordering::Acquire),
            "poller thread must stop when the last subscriber drops"
        );
    }

    #[test]
    fn unreadable_root_fails_subscribe() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = change_channel();
        assert!(subscribe(dir.path().join("missing"), tx).is_err());
    }
}

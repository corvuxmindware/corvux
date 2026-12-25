//! Roost file watcher.
//!
//! Emits [`LocalChange`] events for markdown files inside the roost. Two
//! backends, chosen per target by [`WatchBackend::for_target`]:
//!
//! - **Native** (macOS FSEvents, Linux/Android inotify, Windows
//!   ReadDirectoryChangesW): wraps `notify-debouncer-full`. The watcher runs
//!   on notify's own thread.
//! - **Poll** (iOS and the BSDs, where notify would be kqueue — one open
//!   descriptor per file, plus leaks; the 2026-11-30 iOS EMFILE): see
//!   [`super::poll_watcher`]. O(1) descriptors at any roost size.
//!
//! Both feed the same [`classify`] filter and the same bounded Tokio channel;
//! overflow requests a rescan without blocking the producer.
//!
//! # Filtering
//!
//! Not every filesystem event is interesting:
//!
//! - `.corvux/**` is our own CRDT + peer storage — ignoring it prevents an
//!   infinite self-trigger loop (we write the CRDT, watcher fires, we try
//!   to re-sync…).
//! - Dotfiles at the roost root (`.git/`, `.obsidian/`, `.trash/`, etc.)
//!   are never user content. Skip them wholesale.
//! - Non-markdown files (images, PDFs, attachments) aren't synced in the
//!   MVP. Hand-wave them for now; phase 2 lifts this.
//! - Temp / editor-swap files (`*.tmp`, `~*`, `.#*`) are transient and
//!   firing on them wastes cycles.
//!
//! # Debounce
//!
//! Editors often write a file as "create temp → rename" which fires two
//! events in milliseconds. The debouncer collapses consecutive events for
//! the same path inside a 250 ms window. For a saving user that's fast
//! enough to feel live; for a scripted bulk-edit it prevents a flood.
//!
//! # Self-writes
//!
//! The engine also writes `.md` files (when applying a remote change). The
//! watcher *will* fire on those writes. Deduplication happens one layer up
//! in `NoteDoc::apply_markdown`, which compares the new text to the CRDT's
//! rendered text and no-ops if identical. So the wasted work is bounded
//! and the CRDT stays authoritative.

use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::RecursiveMode;
use notify_debouncer_full::{new_debouncer, DebounceEventResult, Debouncer, RecommendedCache};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::sync::error::StoreError;
use crate::sync::protocol::NotePath;
use crate::sync::store::to_note_path;

/// One actionable change the watcher observed. `content` is read lazily by
/// the engine, not the watcher — keeps the watcher thread cheap and avoids
/// races where the file gets rewritten between notify-event and engine-pull.
#[derive(Debug, Clone)]
pub enum LocalChange {
    /// A markdown file was created or modified. Engine should re-read it
    /// and apply to the CRDT. Used on desktop where the `notify` watcher
    /// only has the path — the engine pulls content via `std::fs` after
    /// the fact.
    Modified { path: NotePath, abs: PathBuf },
    /// Same as `Modified` but carries content inline — used on Android
    /// where the sync engine is driven by IPC writes (no inotify watcher
    /// on SAF), and read-by-path via `std::fs` would fail anyway.
    ModifiedWithContent { path: NotePath, content: String },
    /// A markdown file was deleted. Engine should tombstone the CRDT.
    ///
    /// `path` is the name exactly as the OS spelled it, NOT folded to the note
    /// identity (see [`LocalChange::into_identity`]); every other variant carries
    /// the canonical path.
    Removed { path: NotePath },
    /// A directory (or other non-markdown path) under the roost was removed.
    /// For a recursive folder delete the OS sometimes reports only this single
    /// event and never the per-file `Removed` events the note-tombstone path
    /// relies on (notably macOS FSEvents; also the case when `is_watchable`
    /// would have dropped the children). The engine resolves it against its
    /// docstore: every tracked note at, or nested under, `prefix` is
    /// tombstoned. `prefix` is roost-relative, `/`-separated, no trailing slash,
    /// and (like `Removed::path`) the exact on-disk spelling.
    RemovedPrefix { prefix: NotePath },
}

impl LocalChange {
    /// The same change with every name folded to the note identity (the
    /// canonical path). The watcher reports a removal under the exact name the
    /// OS used; whoever keys a lock, document, journal or tombstone by it calls
    /// this first, because the stores refuse a non-canonical path.
    pub(super) fn into_identity(self) -> LocalChange {
        match self {
            LocalChange::Removed { path } => LocalChange::Removed {
                path: path.into_canonical(),
            },
            LocalChange::RemovedPrefix { prefix } => LocalChange::RemovedPrefix {
                prefix: prefix.into_canonical(),
            },
            other => other,
        }
    }
}

/// Debounce window for filesystem events. 250 ms is long enough to coalesce
/// editor save-patterns (write → rename → chmod) into one event per file,
/// short enough that a quick typing-save-typing-save cycle still feels
/// responsive to collaborators.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Bound pending filesystem work without dropping saves or removals.
pub(crate) const LOCAL_CHANGE_CAPACITY: usize = 1024;

/// Overflow is coalesced into a rescan request, never an unbounded path list.
#[derive(Default)]
struct Overflow {
    pending: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
    /// Consecutive failed rescan passes. Spaces retries out exponentially
    /// (see [`rescan_spacing`]) so a persistent failure (EMFILE, an
    /// unreadable roost) is retried about once a minute, not once a second.
    failures: std::sync::atomic::AtomicU32,
}

/// Minimum gap between two rescans: 1 s, doubling per consecutive failed
/// pass, capped at 60 s.
fn rescan_spacing(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.min(6)).min(Duration::from_secs(60))
}

impl Overflow {
    fn request(&self) {
        self.pending
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_one();
    }

    fn failed(&self) {
        // Saturating: the spacing is capped long before this could wrap.
        let _ = self.failures.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |n| Some(n.saturating_add(1)),
        );
        self.request();
    }

    fn succeeded(&self) {
        self.failures.store(0, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone)]
pub struct ChangeSender {
    sender: mpsc::Sender<LocalChange>,
    overflow: std::sync::Arc<Overflow>,
}

pub(crate) struct ChangeReceiver {
    receiver: mpsc::Receiver<LocalChange>,
    overflow: std::sync::Arc<Overflow>,
    last_rescan: Option<tokio::time::Instant>,
}

#[derive(Debug)]
pub(crate) enum WatcherEvent {
    Change(LocalChange),
    Rescan,
}

pub(crate) fn change_channel() -> (ChangeSender, ChangeReceiver) {
    let (sender, receiver) = mpsc::channel(LOCAL_CHANGE_CAPACITY);
    let overflow = std::sync::Arc::new(Overflow::default());
    (
        ChangeSender {
            sender,
            overflow: overflow.clone(),
        },
        ChangeReceiver {
            receiver,
            overflow,
            last_rescan: None,
        },
    )
}

impl ChangeSender {
    fn request_rescan(&self) {
        self.overflow.request();
    }

    fn send(&self, change: LocalChange) -> Result<(), ()> {
        match self.sender.try_send(change) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.request_rescan();
                Ok(())
            }
        }
    }

    /// Deliver already-classified changes, stopping early once a rescan is
    /// pending (the rescan covers the rest — same rule as the native
    /// handler). `Err` only when the receiver has shut down.
    pub(super) fn deliver(&self, changes: impl IntoIterator<Item = LocalChange>) -> Result<(), ()> {
        for change in changes {
            if self
                .overflow
                .pending
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Ok(());
            }
            self.send(change)?;
        }
        Ok(())
    }
}

/// Owned, cloneable handle that lets a task OTHER than the intake loop report
/// the outcome of a rescan pass (the engine runs the overflow reconcile off
/// the loop). A failure asks for another pass, spaced by [`rescan_spacing`].
#[derive(Clone)]
pub(crate) struct RescanRequester(std::sync::Arc<Overflow>);

impl RescanRequester {
    /// The pass failed: retry, backing off.
    pub(crate) fn failed(&self) {
        self.0.failed();
    }

    /// The pass completed: reset the backoff.
    pub(crate) fn succeeded(&self) {
        self.0.succeeded();
    }
}

impl ChangeReceiver {
    /// Ask for a rescan as if the channel had overflowed. Production paths
    /// report pass outcomes via [`Self::rescan_failed`] / [`Self::rescan_succeeded`].
    #[cfg(test)]
    pub(crate) fn request_rescan(&self) {
        self.overflow.request();
    }

    /// The rescan pass this loop ran failed: retry, backing off.
    pub(crate) fn rescan_failed(&self) {
        self.overflow.failed();
    }

    /// The rescan pass this loop ran completed (or was not needed): reset the
    /// backoff.
    pub(crate) fn rescan_succeeded(&self) {
        self.overflow.succeeded();
    }

    /// A handle for requesting a rescan from another task. See [`RescanRequester`].
    pub(crate) fn rescan_requester(&self) -> RescanRequester {
        RescanRequester(self.overflow.clone())
    }

    pub(crate) async fn recv(&mut self) -> Option<WatcherEvent> {
        loop {
            if self
                .overflow
                .pending
                .load(std::sync::atomic::Ordering::Acquire)
            {
                if let Some(last) = self.last_rescan {
                    let failures = self
                        .overflow
                        .failures
                        .load(std::sync::atomic::Ordering::Acquire);
                    tokio::time::sleep_until(last + rescan_spacing(failures)).await;
                }
                self.overflow
                    .pending
                    .store(false, std::sync::atomic::Ordering::Release);
                self.last_rescan = Some(tokio::time::Instant::now());
                return Some(WatcherEvent::Rescan);
            }
            tokio::select! {
                _ = self.overflow.notify.notified() => {},
                change = self.receiver.recv() => return change.map(WatcherEvent::Change),
            }
        }
    }
}

/// Enumerate exactly the markdown families accepted by the watcher, including
/// user-authored AI definitions while excluding device-private .corvux state.
pub(crate) async fn list_watchable_paths(
    fs: &dyn crate::roostfs::RoostFs,
) -> Result<Vec<(String, String)>, String> {
    let mut paths: std::collections::BTreeMap<String, String> =
        crate::roostfs::walk::list_markdown_path_pairs(fs)
            .await?
            .into_iter()
            .map(|(full, rel)| (rel, full))
            .collect();
    for prefix in SYNCABLE_CORVUX_PREFIXES {
        let prefix = prefix.trim_end_matches('/');
        if !fs.exists(prefix).await.map_err(|e| e.to_string())? {
            continue;
        }
        for entry in fs.list_recursive(prefix).await.map_err(|e| e.to_string())? {
            if !entry.is_dir && crate::roostfs::walk::is_markdown_name(&entry.name) {
                let full = format!(
                    "{}/{}",
                    fs.display_root().trim_end_matches(['/', '\\']),
                    entry.rel_path
                );
                paths.insert(entry.rel_path, full);
            }
        }
    }
    Ok(paths.into_iter().map(|(rel, full)| (full, rel)).collect())
}

/// Which mechanism a [`RoostWatcher`] uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchBackend {
    /// `notify` (FSEvents / inotify / ReadDirectoryChangesW).
    Native,
    /// [`super::poll_watcher`]: O(1) descriptors at any roost size.
    Poll,
}

impl WatchBackend {
    /// The backend for this build target. Where notify would be kqueue (one
    /// descriptor per watched path, plus leaks — `fs_watch::PER_FILE_FD_WATCHER`)
    /// this MUST be `Poll`.
    pub(crate) const fn for_target() -> Self {
        if crate::fs_watch::PER_FILE_FD_WATCHER {
            Self::Poll
        } else {
            Self::Native
        }
    }
}

/// Handle on a running watcher. Drop to stop.
pub struct RoostWatcher {
    _backend: Backend,
}

enum Backend {
    Native {
        _debouncer: Debouncer<notify::RecommendedWatcher, RecommendedCache>,
    },
    Poll {
        _poller: super::poll_watcher::PollWatch,
    },
}

impl RoostWatcher {
    /// Start watching `roost` recursively with this target's backend
    /// ([`WatchBackend::for_target`]). Change events are pushed onto `out`.
    /// Returns a handle that must be kept alive for the watcher to run —
    /// dropping it stops the watcher.
    pub fn start(roost: PathBuf, out: ChangeSender) -> Result<Self, StoreError> {
        Self::start_with(WatchBackend::for_target(), roost, out)
    }

    /// [`Self::start`] with an explicit backend (tests drive `Poll` on
    /// desktop hosts). Production code calls [`Self::start`].
    pub(crate) fn start_with(
        backend: WatchBackend,
        roost: PathBuf,
        out: ChangeSender,
    ) -> Result<Self, StoreError> {
        let backend = match backend {
            WatchBackend::Native => Backend::Native {
                _debouncer: Self::start_native(roost, out)?,
            },
            WatchBackend::Poll => Backend::Poll {
                _poller: super::poll_watcher::subscribe(roost, out)?,
            },
        };
        debug!("watcher started");
        Ok(Self { _backend: backend })
    }

    fn start_native(
        roost: PathBuf,
        out: ChangeSender,
    ) -> Result<Debouncer<notify::RecommendedWatcher, RecommendedCache>, StoreError> {
        // Never on a per-file-descriptor (kqueue) target: see `for_target`.
        if crate::fs_watch::PER_FILE_FD_WATCHER {
            return Err(StoreError::Io(std::io::Error::other(
                "the native watcher is kqueue on this target; use the poll backend",
            )));
        }
        let roost_for_handler = roost.clone();
        let mut debouncer =
            new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| match res {
                Ok(events) => {
                    // A pending rescan already covers this whole batch. Avoid
                    // expensive per-path canonicalization while overloaded.
                    if out
                        .overflow
                        .pending
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return;
                    }
                    for ev in events {
                        for path in &ev.paths {
                            if let Some(change) = classify(&roost_for_handler, path, &ev.kind) {
                                if out.send(change).is_err() {
                                    // Receiver gone; engine has shut down.
                                    return;
                                }
                                if out
                                    .overflow
                                    .pending
                                    .load(std::sync::atomic::Ordering::Acquire)
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
                Err(errors) => {
                    out.request_rescan();
                    for e in errors {
                        warn!(error = %e, "notify error");
                    }
                }
            })
            .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;

        debouncer
            .watch(&roost, RecursiveMode::Recursive)
            .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;
        Ok(debouncer)
    }
}

/// Decide whether a notify event should produce a `LocalChange`.
///
/// Called on every raw event; fast-path must be cheap. Path filtering runs
/// first (pure string work); only surviving events touch the `NotePath`
/// normalizer which does a `canonicalize` syscall.
pub(super) fn classify(roost: &Path, path: &Path, kind: &notify::EventKind) -> Option<LocalChange> {
    use notify::EventKind::*;
    match kind {
        Create(_) | Modify(_) => {
            // Creates/modifies only matter for markdown we'd actually sync.
            if !is_watchable(roost, path) {
                return None;
            }
            if !path.exists() {
                // Rename-temp artifact: event says Modify but the path is
                // gone already. Treat as removal (still a markdown file).
                return make_removed(roost, path);
            }
            let note = to_note_path(roost, path).ok()?;
            Some(LocalChange::Modified {
                path: note,
                abs: path.to_path_buf(),
            })
        }
        Remove(_) => {
            // A removed path can't be stat'd (it's gone) and notify's
            // `RemoveKind` is unreliable across platforms, so we can't ask
            // "was this a directory?". Instead: skip ignored locations; a
            // removed markdown file becomes a note tombstone; anything else
            // (a folder, or a non-md sibling) becomes a prefix removal the
            // engine resolves against its docstore. The non-md-sibling case
            // resolves to zero notes downstream, so it's a harmless no-op.
            if is_ignored_location(roost, path) {
                return None;
            }
            if has_markdown_ext(path) {
                make_removed(roost, path)
            } else {
                make_removed_prefix(roost, path)
            }
        }
        _ => None,
    }
}

/// Derive a roost-relative, `/`-separated path for a removed entry. A removed
/// path can't be canonicalized, so we fall back to manual prefix-stripping
/// (trying the canonical roost first, then the raw roost). Trailing slashes
/// are trimmed so directory and file forms normalize identically. Returns
/// `None` for the roost root or paths outside it.
fn removed_rel(roost: &Path, path: &Path) -> Option<String> {
    let roost_canon = roost.canonicalize().ok()?;
    let rel = path
        .strip_prefix(&roost_canon)
        .or_else(|_| path.strip_prefix(roost))
        .ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if s.is_empty() {
        return None;
    }
    Some(s)
}

/// A removal carries the name EXACTLY as the OS reported it (audit GB-2): a
/// removed file has no `abs` left to ask, and the index watcher keys its graph /
/// search purge and the UI's tab and tree lookups by the on-disk name. The note
/// IDENTITY is the canonical form; the sync engine folds it where it consumes
/// the event (`engine.rs`, the watcher loop — [`LocalChange::into_identity`]).
fn make_removed(roost: &Path, path: &Path) -> Option<LocalChange> {
    Some(LocalChange::Removed {
        path: NotePath(removed_rel(roost, path)?),
    })
}

/// See [`make_removed`]: the exact name, folded by the engine.
pub(super) fn make_removed_prefix(roost: &Path, path: &Path) -> Option<LocalChange> {
    Some(LocalChange::RemovedPrefix {
        prefix: NotePath(removed_rel(roost, path)?),
    })
}

/// `.corvux/` subpaths that are user-authored AI artifacts (skills,
/// subagent definitions). These ARE meant to sync across devices like
/// notes — the user wrote them, they're per-roost, and they're the
/// kind of content that's painful to keep manually in lock-step across
/// a phone + laptop. Everything else under `.corvux/` (CRDT docstore,
/// sync metadata, traces, indexes) stays device-local and the watcher
/// must continue to reject those paths.
///
/// Order matters here only as a list of prefixes to test — the
/// matcher uses `starts_with` per entry.
pub(crate) const SYNCABLE_CORVUX_PREFIXES: &[&str] = &[".corvux/skills/", ".corvux/agents/"];

/// True when `rel_str` is inside one of the explicit `.corvux/`
/// carve-outs. `rel_str` must use `/` separators (the caller normalizes
/// Windows backslashes before this point).
pub(crate) fn is_corvux_carveout(rel_str: &str) -> bool {
    SYNCABLE_CORVUX_PREFIXES
        .iter()
        .any(|p| rel_str.starts_with(p))
}

/// True when a path lives somewhere the watcher must never surface,
/// regardless of file type: outside the roost, the roost root itself,
/// device-local `.corvux/` internals (minus the skills/agents carve-out),
/// other tool dot-dirs (`.obsidian`, `.git`, `.trash`, …), or editor temp
/// files. Split out from [`is_watchable`] so removal handling can reuse the
/// location filter *without* the markdown-extension gate — a deleted folder
/// has no `.md` extension but its removal still matters for sync.
pub(super) fn is_ignored_location(roost: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(roost) else {
        return true; // outside the roost
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        return true; // the roost root itself
    }
    // Skills + agents carve-out: `.corvux/skills/<name>/SKILL.md` and
    // `.corvux/agents/<name>/AGENT.md` are user-authored content that
    // belongs across devices. Everything else under `.corvux/` stays
    // device-local.
    let in_carveout = is_corvux_carveout(&rel_str);
    if !in_carveout && (rel_str.starts_with(".corvux/") || rel_str == ".corvux") {
        return true;
    }
    // Other tool roots: .obsidian, .git, .trash, .DS_Store, etc.
    if !in_carveout && rel_str.starts_with('.') {
        return true;
    }
    // Components: reject if any path segment starts with `.` UNLESS
    // it's the `.corvux` root of an explicit carve-out (segment 0).
    // Mid-path hidden dirs like `.corvux/skills/.draft/SKILL.md` stay
    // rejected — that catches editor swap dirs the user didn't intend
    // to ship.
    for (i, comp) in rel.components().enumerate() {
        if let std::path::Component::Normal(os) = comp {
            let s = os.to_string_lossy();
            let is_root_corvux = in_carveout && i == 0;
            if s.starts_with('.') && !is_root_corvux {
                return true;
            }
            // Editor temp files.
            if s.ends_with(".tmp") || s.ends_with('~') || s.starts_with(".#") {
                return true;
            }
        }
    }
    false
}

/// MVP sync scope: only markdown files.
fn has_markdown_ext(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("md" | "markdown")
    )
}

/// Cheap pre-filter for create/modify events: a syncable markdown file in a
/// non-ignored location. Removals use [`is_ignored_location`] +
/// [`has_markdown_ext`] directly so directory deletes still get through.
pub(super) fn is_watchable(roost: &Path, path: &Path) -> bool {
    !is_ignored_location(roost, path) && has_markdown_ext(path)
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn rescan_includes_syncable_ai_definitions_but_no_private_state() {
        let root = tempfile::tempdir().unwrap();
        for rel in [
            "note.md",
            ".corvux/skills/example/SKILL.md",
            ".corvux/agents/example/AGENT.md",
            ".corvux/memory.md",
        ] {
            let path = root.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"content").unwrap();
        }
        let backend = crate::roostfs::native::NativeFs::new(root.path());
        let paths: std::collections::BTreeSet<_> = list_watchable_paths(&backend)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, rel)| rel)
            .collect();
        assert_eq!(
            paths,
            std::collections::BTreeSet::from([
                "note.md".to_string(),
                ".corvux/skills/example/SKILL.md".to_string(),
                ".corvux/agents/example/AGENT.md".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn flood_is_bounded_and_coalesces_into_a_rescan() {
        let (tx, mut rx) = change_channel();
        for index in 0..LOCAL_CHANGE_CAPACITY + 10_000 {
            tx.send(LocalChange::Removed {
                path: NotePath(format!("note-{index}.md")),
            })
            .unwrap();
        }
        assert_eq!(tx.sender.capacity(), 0);
        assert!(matches!(rx.recv().await, Some(WatcherEvent::Rescan)));
        for _ in 0..LOCAL_CHANGE_CAPACITY {
            assert!(matches!(rx.recv().await, Some(WatcherEvent::Change(_))));
        }
        drop(tx);
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn rescan_wakeup_is_not_lost_when_the_data_queue_is_empty() {
        let (_tx, mut rx) = change_channel();
        rx.request_rescan();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap(),
            Some(WatcherEvent::Rescan)
        ));
    }
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn is_watchable_accepts_md() {
        let roost = Path::new("/v");
        assert!(is_watchable(roost, Path::new("/v/note.md")));
        assert!(is_watchable(roost, Path::new("/v/sub/note.md")));
    }

    #[test]
    fn is_watchable_rejects_corvux_dir() {
        let roost = Path::new("/v");
        assert!(!is_watchable(
            roost,
            Path::new("/v/.corvux/sync/docs/x.automerge")
        ));
    }

    #[test]
    fn is_watchable_accepts_corvux_skills_carveout() {
        // User-authored SKILL.md inside the roost's .corvux/skills/
        // tree MUST sync. The leading `.corvux` segment that normally
        // disqualifies the path is explicitly carved out for this
        // subdir (and for `.corvux/agents/`).
        let roost = Path::new("/v");
        assert!(is_watchable(
            roost,
            Path::new("/v/.corvux/skills/fitness-summary/SKILL.md")
        ));
        assert!(is_watchable(
            roost,
            Path::new("/v/.corvux/agents/research-deep/AGENT.md")
        ));
    }

    #[test]
    fn is_watchable_keeps_rejecting_other_corvux_subtrees() {
        // Carve-out applies ONLY to the explicit prefixes; everything
        // else under `.corvux/` (sync metadata, traces, indexes, the
        // legacy `memory.md`) stays device-local.
        let roost = Path::new("/v");
        assert!(!is_watchable(
            roost,
            Path::new("/v/.corvux/sync/docs/note.automerge")
        ));
        assert!(!is_watchable(
            roost,
            Path::new("/v/.corvux/traces/abc.jsonl")
        ));
        assert!(!is_watchable(roost, Path::new("/v/.corvux/memory.md")));
    }

    #[test]
    fn is_watchable_rejects_hidden_dirs_inside_skills_carveout() {
        // The carve-out only re-allows the leading `.corvux` segment.
        // Editor scratch dirs nested inside (`.draft/`, `.swp/`) must
        // STILL be rejected so user accidents don't leak across
        // devices.
        let roost = Path::new("/v");
        assert!(!is_watchable(
            roost,
            Path::new("/v/.corvux/skills/.draft/SKILL.md")
        ));
        assert!(!is_watchable(
            roost,
            Path::new("/v/.corvux/skills/foo/.swp/SKILL.md")
        ));
    }

    #[test]
    fn is_watchable_rejects_hidden_dirs() {
        let roost = Path::new("/v");
        assert!(!is_watchable(roost, Path::new("/v/.obsidian/config.json")));
        assert!(!is_watchable(roost, Path::new("/v/.git/HEAD")));
        assert!(!is_watchable(roost, Path::new("/v/notes/.archive/old.md")));
    }

    #[test]
    fn is_watchable_rejects_temp_files() {
        let roost = Path::new("/v");
        assert!(!is_watchable(roost, Path::new("/v/note.md.tmp")));
        assert!(!is_watchable(roost, Path::new("/v/note.md~")));
        assert!(!is_watchable(roost, Path::new("/v/.#note.md")));
    }

    #[test]
    fn is_watchable_rejects_non_markdown() {
        let roost = Path::new("/v");
        assert!(!is_watchable(roost, Path::new("/v/image.png")));
        assert!(!is_watchable(roost, Path::new("/v/doc.pdf")));
    }

    #[test]
    fn folder_path_is_a_valid_location_but_not_watchable() {
        // A plain subfolder is a valid (non-ignored) location, so its removal
        // can become a prefix tombstone — even though it isn't *watchable*
        // (no `.md` extension, nothing to sync on create/modify).
        let roost = Path::new("/v");
        assert!(!is_ignored_location(roost, Path::new("/v/projects")));
        assert!(!is_watchable(roost, Path::new("/v/projects")));
        // Ignored locations stay ignored regardless of extension.
        assert!(is_ignored_location(roost, Path::new("/v/.obsidian/x.json")));
        assert!(is_ignored_location(roost, Path::new("/v/.corvux/sync/db")));
        assert!(is_ignored_location(roost, Path::new("/v/note.md.tmp")));
    }

    #[test]
    fn classify_remove_distinguishes_files_folders_and_ignored() {
        // External folder delete regression: a removed directory must become a
        // `RemovedPrefix` (so the engine tombstones nested notes), a removed
        // `.md` a `Removed`, and an ignored location nothing — even though all
        // three arrive as the same notify `Remove` kind.
        let tmp = tempdir().unwrap();
        let roost = tmp.path().canonicalize().unwrap();
        let kind = notify::EventKind::Remove(notify::event::RemoveKind::Any);

        let folder = classify(&roost, &roost.join("projects"), &kind);
        assert!(
            matches!(&folder, Some(LocalChange::RemovedPrefix { prefix }) if prefix.0 == "projects"),
            "removed folder must yield RemovedPrefix, got {folder:?}"
        );

        let file = classify(&roost, &roost.join("projects").join("a.md"), &kind);
        assert!(
            matches!(&file, Some(LocalChange::Removed { path }) if path.0 == "projects/a.md"),
            "removed markdown must yield Removed, got {file:?}"
        );

        let ignored = classify(
            &roost,
            &roost.join(".obsidian").join("workspace.json"),
            &kind,
        );
        assert!(
            ignored.is_none(),
            "ignored location must yield None, got {ignored:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_emits_on_markdown_create() {
        let tmp = tempdir().unwrap();
        // macOS tempdir is /var/folders/... symlinked to /private/var/folders/...
        // FSEvents fires from the canonical path; if we watch the symlinked one
        // events never match. Canonicalize before arming the watcher.
        let roost = tmp.path().canonicalize().unwrap();
        let (tx, mut rx) = change_channel();
        let _w = RoostWatcher::start(roost.clone(), tx).unwrap();

        // Give the watcher a moment to arm.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let note = roost.join("hello.md");
        std::fs::write(&note, "hi").unwrap();

        let got = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("watcher should emit within 3s")
            .expect("channel should deliver an event");
        match got {
            WatcherEvent::Change(LocalChange::Modified { path, .. }) => {
                assert_eq!(path.0, "hello.md");
            }
            other => panic!("expected Modified, got {other:?}"),
        }
    }

    #[test]
    fn rescan_spacing_backs_off_and_caps_at_a_minute() {
        assert_eq!(rescan_spacing(0), Duration::from_secs(1));
        assert_eq!(rescan_spacing(1), Duration::from_secs(2));
        assert_eq!(rescan_spacing(5), Duration::from_secs(32));
        assert_eq!(rescan_spacing(6), Duration::from_secs(60));
        assert_eq!(rescan_spacing(u32::MAX), Duration::from_secs(60));
    }

    /// The 2026-11-30 report showed a failing reconcile retried every second
    /// for minutes (EMFILE). Failures now back off; a success resets.
    #[tokio::test(start_paused = true)]
    async fn failed_rescans_back_off_and_success_resets() {
        let (_tx, mut rx) = change_channel();
        rx.request_rescan();
        assert!(matches!(rx.recv().await, Some(WatcherEvent::Rescan)));

        let mut last = tokio::time::Instant::now();
        for expected in [2, 4, 8] {
            rx.rescan_failed();
            assert!(matches!(rx.recv().await, Some(WatcherEvent::Rescan)));
            let now = tokio::time::Instant::now();
            assert_eq!(now - last, Duration::from_secs(expected));
            last = now;
        }
        // The engine's off-loop requester shares the same counter.
        let requester = rx.rescan_requester();
        requester.succeeded();
        rx.request_rescan();
        assert!(matches!(rx.recv().await, Some(WatcherEvent::Rescan)));
        assert_eq!(tokio::time::Instant::now() - last, Duration::from_secs(1));
        last = tokio::time::Instant::now();
        requester.failed();
        assert!(matches!(rx.recv().await, Some(WatcherEvent::Rescan)));
        assert_eq!(tokio::time::Instant::now() - last, Duration::from_secs(2));
    }

    #[test]
    fn backend_follows_the_per_descriptor_policy() {
        let expected = if crate::fs_watch::PER_FILE_FD_WATCHER {
            WatchBackend::Poll
        } else {
            WatchBackend::Native
        };
        assert_eq!(WatchBackend::for_target(), expected);
    }

    /// The poll backend behind the public `RoostWatcher` handle: same
    /// classification as native (`.corvux/` internals ignored), and dropping
    /// the handle stops it. Uses production timing (first poll ≈ 5 s).
    #[tokio::test(flavor = "multi_thread")]
    async fn poll_backend_via_roost_watcher_reports_notes_and_ignores_internals() {
        let tmp = tempdir().unwrap();
        let roost = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(roost.join(".corvux/sync/docs")).unwrap();
        let (tx, mut rx) = change_channel();
        let watcher = RoostWatcher::start_with(WatchBackend::Poll, roost.clone(), tx).unwrap();
        std::fs::write(roost.join(".corvux/sync/docs/a.automerge"), b"x").unwrap();
        std::fs::write(roost.join("real.md"), "body").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("poll backend should report within one interval")
            .expect("channel open");
        match got {
            WatcherEvent::Change(LocalChange::Modified { path, .. }) => {
                assert_eq!(path.0, "real.md")
            }
            other => panic!("expected Modified(real.md), got {other:?}"),
        }
        drop(watcher);
        // Sender side dropped with the last subscription: the channel closes.
        let closed = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("receiver resolves once the poller is gone");
        assert!(closed.is_none(), "no events after drop: {closed:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watcher_ignores_corvux_dir() {
        let tmp = tempdir().unwrap();
        let roost = tmp.path().canonicalize().unwrap();
        let corvux = roost.join(".corvux").join("sync").join("docs");
        std::fs::create_dir_all(&corvux).unwrap();

        let (tx, mut rx) = change_channel();
        let _w = RoostWatcher::start(roost.clone(), tx).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        std::fs::write(corvux.join("a.automerge"), b"x").unwrap();
        // Touch a real file too so we know the watcher itself is alive.
        std::fs::write(roost.join("real.md"), "body").unwrap();

        // Drain everything that lands within a ~1s window. Windows can fire
        // multiple Create/Modify events for a single std::fs::write that
        // outrun the 250ms debounce, so we don't pin the count of real.md
        // events — just that at least one fires AND nothing under .corvux/
        // ever does.
        let mut saw_real = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(800), rx.recv()).await {
            match match ev {
                WatcherEvent::Change(change) => change,
                WatcherEvent::Rescan => panic!("unexpected test rescan"),
            } {
                LocalChange::Modified { path, .. }
                | LocalChange::ModifiedWithContent { path, .. }
                | LocalChange::Removed { path }
                | LocalChange::RemovedPrefix { prefix: path } => {
                    assert!(
                        !path.0.starts_with(".corvux"),
                        ".corvux/ event leaked: {}",
                        path.0
                    );
                    if path.0 == "real.md" {
                        saw_real = true;
                    }
                }
            }
        }
        assert!(saw_real, "watcher never observed the real.md write");
    }

    /// F3: a watcher event for the DECOMPOSED spelling of a name maps to the
    /// canonical note key (the one lock, journal and document key), while the
    /// event still carries the exact path the file has. Runs on any filesystem:
    /// the file is created under the decomposed spelling, whatever the volume
    /// then makes of it.
    #[test]
    fn f3_watcher_event_for_the_decomposed_spelling_maps_to_the_canonical_key() {
        let root = tempdir().unwrap();
        let roost = root.path().canonicalize().unwrap();
        let nfd = roost.join("cafe\u{301}.md");
        std::fs::write(&nfd, "x").unwrap();
        let created = notify::EventKind::Create(notify::event::CreateKind::File);
        match classify(&roost, &nfd, &created) {
            Some(LocalChange::Modified { path, abs }) => {
                assert_eq!(path, NotePath("caf\u{e9}.md".into()));
                assert!(path.is_canonical());
                assert_eq!(abs, nfd, "the event keeps the exact path");
            }
            other => panic!("expected a Modified for the canonical key, got {other:?}"),
        }

        // A removal under either spelling is the same note too, once the engine
        // folds it (`into_identity`). The event itself keeps the exact name the
        // OS used (audit GB-2: the index watcher needs it; see
        // `gb_a_removal_keeps_the_exact_name_the_os_used`).
        let removed = notify::EventKind::Remove(notify::event::RemoveKind::File);
        for spelling in ["cafe\u{301}.md", "caf\u{e9}.md"] {
            match classify(&roost, &roost.join(spelling), &removed).map(LocalChange::into_identity)
            {
                Some(LocalChange::Removed { path }) => {
                    assert_eq!(path, NotePath("caf\u{e9}.md".into()));
                }
                other => panic!("expected a Removed for the canonical key, got {other:?}"),
            }
        }
        // ...and so is the removal of a FOLDER spelled the other way.
        match make_removed_prefix(&roost, &roost.join("cafe\u{301}"))
            .map(LocalChange::into_identity)
        {
            Some(LocalChange::RemovedPrefix { prefix }) => {
                assert_eq!(prefix, NotePath("caf\u{e9}".into()));
            }
            other => panic!("expected a RemovedPrefix for the canonical folder, got {other:?}"),
        }
    }

    /// GB-2: a removal carries the name EXACTLY as the OS reported it, in every
    /// shape that makes one (a `Remove` of a file or a folder, a `Modify` of a
    /// path that is already gone), because the index watcher purges the graph
    /// and the search index by the on-disk name. A removal of the canonical
    /// spelling is unchanged. `into_identity` is what folds, and it touches
    /// nothing but removals.
    #[test]
    fn gb_a_removal_keeps_the_exact_name_the_os_used() {
        let root = tempdir().unwrap();
        let roost = root.path().canonicalize().unwrap();
        let nfd_file = "cafe\u{301}.md";
        let nfd_dir = "cafe\u{301}";
        let remove_file = notify::EventKind::Remove(notify::event::RemoveKind::File);
        let remove_any = notify::EventKind::Remove(notify::event::RemoveKind::Any);
        let modify = notify::EventKind::Modify(notify::event::ModifyKind::Any);

        for kind in [&remove_file, &modify] {
            match classify(&roost, &roost.join(nfd_file), kind) {
                Some(LocalChange::Removed { path }) => assert_eq!(path.0, nfd_file),
                other => panic!("expected the exact-name Removed, got {other:?}"),
            }
        }
        match classify(&roost, &roost.join("sub").join(nfd_file), &remove_file) {
            Some(LocalChange::Removed { path }) => {
                assert_eq!(path.0, format!("sub/{nfd_file}"));
            }
            other => panic!("expected the exact-name Removed, got {other:?}"),
        }
        match classify(&roost, &roost.join(nfd_dir), &remove_any) {
            Some(LocalChange::RemovedPrefix { prefix }) => assert_eq!(prefix.0, nfd_dir),
            other => panic!("expected the exact-name RemovedPrefix, got {other:?}"),
        }
        match make_removed_prefix(&roost, &roost.join(nfd_dir).join("inner")) {
            Some(LocalChange::RemovedPrefix { prefix }) => {
                assert_eq!(prefix.0, format!("{nfd_dir}/inner"));
            }
            other => panic!("expected the exact-name RemovedPrefix, got {other:?}"),
        }
        // The canonical spelling is reported as it is.
        match classify(&roost, &roost.join("caf\u{e9}.md"), &remove_file) {
            Some(LocalChange::Removed { path }) => assert_eq!(path.0, "caf\u{e9}.md"),
            other => panic!("expected Removed, got {other:?}"),
        }

        // Folding: removals only, and it is idempotent.
        let folded = classify(&roost, &roost.join(nfd_file), &remove_file)
            .unwrap()
            .into_identity();
        assert!(matches!(&folded, LocalChange::Removed { path } if path.is_canonical()));
        assert!(matches!(
            folded.clone().into_identity(),
            LocalChange::Removed { path } if path.0 == "caf\u{e9}.md"
        ));
        let modified = LocalChange::Modified {
            path: NotePath("caf\u{e9}.md".into()),
            abs: roost.join(nfd_file),
        };
        assert!(
            matches!(modified.into_identity(), LocalChange::Modified { abs, .. } if abs == roost.join(nfd_file)),
            "a modification keeps its exact absolute path"
        );
    }
}

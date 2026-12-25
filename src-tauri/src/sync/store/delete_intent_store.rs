//! Durable "the user deleted this note" intents (review finding 2, 2026-12-13).
//!
//! A delete is two writes that cannot be made atomic: the note's file leaves
//! the roost (trash / rename), and the CRDT tombstone is committed to the
//! DocStore. If the second write fails or the process dies between them, the
//! DocStore still holds a LIVE doc whose file is missing, and the startup
//! recovery pass (`recover_missing_files`) renders the deleted note back.
//!
//! The fix is to write the intent FIRST, in app-private state, before any file
//! is touched:
//!
//! 1. `begin` saves the intent. If that fails the caller stops, the file is
//!    untouched, and the user sees an error.
//! 2. The caller trashes / renames the file.
//! 3. The engine commits the tombstone under the note lock and settles the
//!    intent. If the commit fails, the intent stays and is retried on every
//!    supervisor tick and at the next start.
//!
//! While an intent is open, recovery never re-renders that note.
//!
//! # Resolving an open intent (always safe, never destructive)
//!
//! - file ABSENT -> commit the tombstone, then drop the intent;
//! - file PRESENT -> drop the intent (the delete never happened, or the user
//!   recreated the note: a newer file always wins). Nothing is ever trashed.
//!
//! # One handle per state dir
//!
//! The command layer writes intents even while no engine runs (sync off): the
//! engine later starts and loads the same file. [`DeleteIntents::for_state_dir`]
//! hands every holder in this process the SAME live instance, so an engine that
//! starts while a delete command is mid-flight shares its in-memory state and
//! can never overwrite the file with a copy that lacks the new intent.
//!
//! # Identity
//!
//! Entries are keyed by [`intent_key`] (the canonical NFC note identity, built
//! by `protocol::canonical_note_str`, the ONE normalizer) so equivalent
//! Unicode spellings of one note are one intent. The stored path is the
//! canonical key too: the file is opened through the alias-aware roost handle,
//! which finds the exact on-disk spelling (F3). A file written by a build that
//! kept the raw spelling is folded on load; two entries for one note merge into
//! the OLDEST.
//!
//! # Storage
//!
//! `delete_intents.bin` (postcard, versioned envelope), rewritten atomically
//! (temp + fsync + rename + directory fsync on Unix) on every mutation, like
//! `pending_trash.bin`. Bounded to [`MAX_OPEN_INTENTS`]; a batch (folder
//! delete) is ONE write, not one per note.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::sync::error::StoreError;
use crate::sync::protocol::NotePath;

const FILE_NAME: &str = "delete_intents.bin";
const FILE_VERSION: u16 = 1;

/// Upper bound on open intents. A folder delete records one per nested note, so
/// this bounds the biggest delete the app will accept in one step (the sync
/// protocol itself caps a NoteList at 150K paths). Past it `begin` fails and the
/// delete is refused with nothing touched.
pub const MAX_OPEN_INTENTS: usize = 100_000;

/// The identity an intent is stored under: the NFC-normalized note path.
/// Every lookup, insert and removal goes through here.
pub fn intent_key(path: &str) -> String {
    crate::sync::protocol::canonical_note_str(path).into_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// The note's canonical path (same as its key). Older files may hold the
    /// caller's raw spelling; `load` folds it.
    path: String,
    created_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u16,
    entries: Vec<Entry>,
}

#[derive(Debug, Default)]
struct State {
    open: BTreeMap<String, Entry>,
    /// Keys a command is executing RIGHT NOW (intent saved, file not yet
    /// settled). The supervisor and the startup pass skip them so they cannot
    /// "resolve" an intent whose file operation has not happened yet. In
    /// memory only: after a crash nothing is in flight, so everything open is
    /// resolved at the next start.
    in_flight: HashMap<String, usize>,
    /// Memory differs from the last file written (a removal's write failed).
    dirty: bool,
}

/// The shared intent set. See the module docs.
#[derive(Debug)]
pub struct DeleteIntents {
    /// `None` = test-only in-memory instance.
    path: Option<PathBuf>,
    state: Mutex<State>,
}

/// Held by a command from "intent saved" until it has finished (or given up on)
/// the file operation. While it lives the intent is "in flight".
#[derive(Debug)]
pub struct IntentGuard {
    intents: Arc<DeleteIntents>,
    keys: Vec<String>,
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Weak<DeleteIntents>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<DeleteIntents>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Does `state_dir` hold a sync DocStore? A roost that never synced has none,
/// so there is nothing a delete could be resurrected from and no intent is
/// needed (sync later seeds from whatever is on disk then). An unreadable probe
/// fails closed (`true`) so a transient I/O error never lets a sync-off delete
/// skip recording its intent (round D, F6 class).
pub fn state_dir_has_docstore(state_dir: &Path) -> bool {
    super::docs_root(state_dir).try_exists().unwrap_or(true)
}

impl DeleteIntents {
    /// The live instance for `state_dir`, loading `delete_intents.bin` if no
    /// holder in this process has it yet. Never fails: an unreadable file is
    /// moved aside and the set starts empty (a lost intent can at worst bring
    /// one deleted note back from the recovery pass; it must never stop sync
    /// from starting or a delete from working).
    pub fn for_state_dir(state_dir: &Path) -> Arc<Self> {
        let mut reg = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reg.retain(|_, weak| weak.strong_count() > 0);
        if let Some(live) = reg.get(state_dir).and_then(Weak::upgrade) {
            return live;
        }
        let fresh = Arc::new(Self::load(state_dir));
        reg.insert(state_dir.to_path_buf(), Arc::downgrade(&fresh));
        fresh
    }

    fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE_NAME);
        let mut open: BTreeMap<String, Entry> = BTreeMap::new();
        let mut respelled = false;
        match fs::read(&path) {
            Ok(bytes) => match postcard::from_bytes::<Envelope>(&bytes) {
                Ok(env) if env.version == FILE_VERSION => {
                    for mut entry in env.entries {
                        let key = intent_key(&entry.path);
                        respelled |= key != entry.path;
                        entry.path = key.clone();
                        match open.entry(key) {
                            std::collections::btree_map::Entry::Vacant(slot) => {
                                slot.insert(entry);
                            }
                            // Two intents for one note: keep the OLDEST (the
                            // earliest record of the user's delete).
                            std::collections::btree_map::Entry::Occupied(mut slot) => {
                                respelled = true;
                                if entry.created_ms < slot.get().created_ms {
                                    slot.insert(entry);
                                }
                            }
                        }
                    }
                }
                Ok(env) => {
                    warn!(
                        version = env.version,
                        "delete intents: unsupported file version — set aside, starting empty"
                    );
                    set_aside(&path);
                }
                Err(e) => {
                    warn!(error = %e, "delete intents: unreadable file — set aside, starting empty");
                    set_aside(&path);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(error = %e, "delete intents: could not read the file — starting empty");
            }
        }
        Self {
            path: Some(path),
            state: Mutex::new(State {
                open,
                // A file folded from other spellings is rewritten by the next
                // flush (any mutation, or the supervisor's `flush_pending`).
                dirty: respelled,
                ..State::default()
            }),
        }
    }

    /// Test-only: an ephemeral set with no backing file.
    #[cfg(test)]
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: None,
            state: Mutex::new(State::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Is an intent open for `note`? (In flight or not.)
    pub fn contains(&self, note: &NotePath) -> bool {
        self.lock().open.contains_key(&intent_key(&note.0))
    }

    /// Is an intent open for `note` that NO command is executing right now?
    /// (An in-flight intent belongs to its command, which holds the note's
    /// mutation lane; only an idle one can be a stale intent.)
    pub fn contains_idle(&self, note: &NotePath) -> bool {
        let st = self.lock();
        let key = intent_key(&note.0);
        st.open.contains_key(&key) && !st.in_flight.contains_key(&key)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lock().open.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().open.len()
    }

    /// Save the intent for every note in `notes` BEFORE any of their files is
    /// touched, in ONE atomic write. On `Err` nothing was recorded (the caller
    /// must stop and leave the files alone). On success the returned guard keeps
    /// the intents "in flight" until it is dropped.
    pub fn begin(self: &Arc<Self>, notes: &[NotePath]) -> Result<IntentGuard, StoreError> {
        let mut st = self.lock();
        let now = now_ms();
        let mut keys: Vec<String> = Vec::with_capacity(notes.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(notes.len());
        let mut added: Vec<String> = Vec::new();
        for note in notes {
            let key = intent_key(&note.0);
            if !seen.insert(key.clone()) {
                continue;
            }
            if !st.open.contains_key(&key) {
                if st.open.len() >= MAX_OPEN_INTENTS {
                    for k in &added {
                        st.open.remove(k);
                    }
                    return Err(StoreError::Io(std::io::Error::other(
                        "too many deletions are still waiting to be recorded for sync",
                    )));
                }
                st.open.insert(
                    key.clone(),
                    Entry {
                        path: key.clone(),
                        created_ms: now,
                    },
                );
                added.push(key.clone());
            }
            keys.push(key);
        }
        if !added.is_empty() || st.dirty {
            if let Err(e) = self.flush_locked(&mut st) {
                for k in &added {
                    st.open.remove(k);
                }
                return Err(e);
            }
        }
        for key in &keys {
            *st.in_flight.entry(key.clone()).or_insert(0) += 1;
        }
        drop(st);
        Ok(IntentGuard {
            intents: Arc::clone(self),
            keys,
        })
    }

    /// The engine's own entry: a tombstone commit just failed for `note`, so
    /// leave an open intent behind (no-op if one is open). The failure is the
    /// caller's to surface; an `Err` here means even the intent could not be
    /// saved.
    pub fn record(&self, note: &NotePath) -> Result<(), StoreError> {
        let mut st = self.lock();
        let key = intent_key(&note.0);
        if st.open.contains_key(&key) {
            return Ok(());
        }
        if st.open.len() >= MAX_OPEN_INTENTS {
            return Err(StoreError::Io(std::io::Error::other(
                "too many deletions are still waiting to be recorded for sync",
            )));
        }
        st.open.insert(
            key.clone(),
            Entry {
                path: key.clone(),
                created_ms: now_ms(),
            },
        );
        if let Err(e) = self.flush_locked(&mut st) {
            // Keep it in memory: recovery in THIS run still honors it, and the
            // next supervisor tick retries the write.
            st.dirty = true;
            return Err(e);
        }
        Ok(())
    }

    /// Open intents no command is executing right now: what the startup pass and
    /// the supervisor resolve. The canonical note path is returned (the engine
    /// locks, commits and probes the disk by it).
    pub fn idle(&self) -> Vec<NotePath> {
        let st = self.lock();
        st.open
            .iter()
            .filter(|(key, _)| !st.in_flight.contains_key(*key))
            .map(|(key, _)| NotePath(key.clone()))
            .collect()
    }

    /// Drop the intents of `notes` that are resolved and not in flight, in ONE
    /// write. A failed write keeps the removal in memory and marks the set
    /// dirty (the supervisor retries via [`Self::flush_pending`]); resolving an
    /// intent twice is harmless.
    pub fn settle_idle(&self, notes: &[NotePath]) -> Result<(), StoreError> {
        let mut st = self.lock();
        let mut changed = false;
        for note in notes {
            let key = intent_key(&note.0);
            if st.in_flight.contains_key(&key) {
                continue;
            }
            changed |= st.open.remove(&key).is_some();
        }
        if changed {
            st.dirty = true;
        }
        self.flush_dirty_locked(&mut st)
    }

    /// Retry a write that failed earlier (supervisor tick).
    pub fn flush_pending(&self) -> Result<(), StoreError> {
        let mut st = self.lock();
        self.flush_dirty_locked(&mut st)
    }

    fn flush_dirty_locked(&self, st: &mut State) -> Result<(), StoreError> {
        if !st.dirty {
            return Ok(());
        }
        self.flush_locked(st)
    }

    /// Write the set; clears `dirty` only on success.
    fn flush_locked(&self, st: &mut State) -> Result<(), StoreError> {
        self.write_file(&st.open)?;
        st.dirty = false;
        Ok(())
    }

    fn write_file(&self, open: &BTreeMap<String, Entry>) -> Result<(), StoreError> {
        let Some(path) = &self.path else {
            return Ok(()); // in-memory test instance
        };
        // An unknown answer keeps the write going (a failed probe must not skip
        // dropping settled intents from the file, F6 class).
        if open.is_empty() && !path.try_exists().unwrap_or(true) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let env = Envelope {
            version: FILE_VERSION,
            entries: open.values().cloned().collect(),
        };
        let bytes = postcard::to_allocvec(&env).map_err(|e| StoreError::Encode(e.to_string()))?;
        let tmp = path.with_extension("bin.tmp");
        {
            use std::io::Write;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        // Make the rename itself durable: the whole point is surviving a crash
        // between "intent saved" and "file moved".
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }
}

/// Move an unreadable file out of the way so the next write does not destroy
/// evidence. Best effort.
fn set_aside(path: &Path) {
    let aside = path.with_extension("bin.corrupt");
    let _ = fs::rename(path, aside);
}

impl IntentGuard {
    /// Does this guard belong to `intents`? A command that outlives a roost
    /// switch must only hand its notes to the engine of the SAME roost.
    pub fn is_of(&self, intents: &Arc<DeleteIntents>) -> bool {
        Arc::ptr_eq(&self.intents, intents)
    }

    /// The commit for these notes is done (tombstoned, already deleted, or a
    /// newer file won): drop their intents in ONE write. Notes another command
    /// still has in flight are left to that command.
    pub fn settle(&self, notes: &[NotePath]) -> Result<(), StoreError> {
        let mut st = self.intents.lock();
        let mut changed = false;
        for note in notes {
            let key = intent_key(&note.0);
            if st.in_flight.get(&key).copied().unwrap_or(0) > 1 {
                continue;
            }
            changed |= st.open.remove(&key).is_some();
        }
        if changed {
            st.dirty = true;
        }
        self.intents.flush_dirty_locked(&mut st)
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        let mut st = self.intents.lock();
        for key in &self.keys {
            if let Some(count) = st.in_flight.get_mut(key) {
                if *count <= 1 {
                    st.in_flight.remove(key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn note(p: &str) -> NotePath {
        NotePath(p.into())
    }

    #[test]
    fn begin_persists_and_a_fresh_load_sees_it() {
        let dir = tempdir().unwrap();
        {
            let intents = DeleteIntents::for_state_dir(dir.path());
            let guard = intents.begin(&[note("a.md"), note("d/b.md")]).unwrap();
            assert!(intents.contains(&note("a.md")));
            drop(guard);
        }
        // Every holder is gone: this is a real reload from disk.
        let reloaded = DeleteIntents::for_state_dir(dir.path());
        assert!(reloaded.contains(&note("a.md")));
        assert!(reloaded.contains(&note("d/b.md")));
        assert_eq!(reloaded.len(), 2);
    }

    #[test]
    fn one_instance_per_state_dir_while_held() {
        let dir = tempdir().unwrap();
        let a = DeleteIntents::for_state_dir(dir.path());
        let b = DeleteIntents::for_state_dir(dir.path());
        assert!(
            Arc::ptr_eq(&a, &b),
            "an engine starting mid-delete must share the command's state"
        );
        let _guard = a.begin(&[note("x.md")]).unwrap();
        assert!(b.contains(&note("x.md")));
    }

    #[test]
    fn keys_are_nfc_so_equivalent_spellings_are_one_intent() {
        let intents = DeleteIntents::in_memory();
        let nfc = note("caf\u{e9}.md");
        let nfd = note("cafe\u{301}.md");
        let _g = intents.begin(std::slice::from_ref(&nfc)).unwrap();
        assert!(intents.contains(&nfd));
        let _g2 = intents.begin(&[nfd]).unwrap();
        assert_eq!(intents.len(), 1);
    }

    #[test]
    fn in_flight_intents_are_not_idle_until_the_guard_drops() {
        let intents = DeleteIntents::in_memory();
        let guard = intents.begin(&[note("a.md")]).unwrap();
        assert!(intents.idle().is_empty());
        // The supervisor settling "idle" intents must not touch an in-flight one.
        intents.settle_idle(&[note("a.md")]).unwrap();
        assert!(intents.contains(&note("a.md")));
        drop(guard);
        assert_eq!(intents.idle(), vec![note("a.md")]);
        intents.settle_idle(&[note("a.md")]).unwrap();
        assert!(intents.is_empty());
    }

    #[test]
    fn guard_settle_removes_in_one_write_and_persists() {
        let dir = tempdir().unwrap();
        {
            let intents = DeleteIntents::for_state_dir(dir.path());
            let guard = intents.begin(&[note("a.md"), note("b.md")]).unwrap();
            guard.settle(&[note("a.md")]).unwrap();
            assert!(!intents.contains(&note("a.md")));
            assert!(intents.contains(&note("b.md")));
        }
        let reloaded = DeleteIntents::for_state_dir(dir.path());
        assert!(!reloaded.contains(&note("a.md")));
        assert!(reloaded.contains(&note("b.md")));
    }

    #[test]
    fn a_failed_save_records_nothing() {
        let dir = tempdir().unwrap();
        // A regular file where the state dir should be: every write fails.
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, b"not a directory").unwrap();
        let intents = DeleteIntents::for_state_dir(&blocked);
        assert!(intents.begin(&[note("a.md")]).is_err());
        assert!(
            !intents.contains(&note("a.md")),
            "the caller was told to stop: nothing may stay recorded"
        );
        assert!(intents.is_empty());
    }

    #[test]
    fn an_unreadable_file_is_set_aside_and_loading_never_fails() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), b"\xff\xff garbage").unwrap();
        let intents = DeleteIntents::for_state_dir(dir.path());
        assert!(intents.is_empty());
        assert!(dir.path().join("delete_intents.bin.corrupt").exists());
        // And it is usable.
        let _g = intents.begin(&[note("a.md")]).unwrap();
        assert!(intents.contains(&note("a.md")));
    }

    #[test]
    fn a_future_file_version_is_not_misread() {
        let dir = tempdir().unwrap();
        let env = Envelope {
            version: FILE_VERSION + 1,
            entries: vec![Entry {
                path: "x.md".into(),
                created_ms: 1,
            }],
        };
        fs::write(
            dir.path().join(FILE_NAME),
            postcard::to_allocvec(&env).unwrap(),
        )
        .unwrap();
        let intents = DeleteIntents::for_state_dir(dir.path());
        assert!(intents.is_empty());
    }

    #[test]
    fn the_set_is_bounded() {
        let intents = DeleteIntents::in_memory();
        // Fill to the cap directly (in memory: no file writes for 100k notes).
        {
            let mut st = intents.lock();
            for i in 0..MAX_OPEN_INTENTS {
                st.open.insert(
                    format!("n{i}.md"),
                    Entry {
                        path: format!("n{i}.md"),
                        created_ms: 0,
                    },
                );
            }
        }
        assert!(intents.begin(&[note("one-too-many.md")]).is_err());
        assert!(!intents.contains(&note("one-too-many.md")));
        assert_eq!(intents.len(), MAX_OPEN_INTENTS);
        // A note that already has an intent is still accepted (no growth).
        assert!(intents.begin(&[note("n5.md")]).is_ok());
    }

    #[test]
    fn a_removal_whose_write_failed_is_retried_by_flush_pending() {
        let dir = tempdir().unwrap();
        let intents = DeleteIntents::for_state_dir(dir.path());
        let guard = intents.begin(&[note("a.md")]).unwrap();
        // Break the state dir, then settle: the write fails, memory still drops it.
        fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        fs::create_dir(dir.path().join(FILE_NAME)).unwrap();
        assert!(guard.settle(&[note("a.md")]).is_err());
        assert!(!intents.contains(&note("a.md")));
        // Storage recovers: the supervisor's flush converges the file.
        fs::remove_dir(dir.path().join(FILE_NAME)).unwrap();
        intents.flush_pending().unwrap();
        drop(guard);
        drop(intents);
        let reloaded = DeleteIntents::for_state_dir(dir.path());
        assert!(reloaded.is_empty());
    }

    #[test]
    fn the_store_dir_check_looks_for_the_docstore() {
        let dir = tempdir().unwrap();
        assert!(!state_dir_has_docstore(dir.path()));
        fs::create_dir_all(super::super::docs_root(dir.path())).unwrap();
        assert!(state_dir_has_docstore(dir.path()));
    }

    /// F3: the engine locks, commits and probes by the CANONICAL path, so
    /// that is what `idle()` hands back whichever spelling recorded the intent.
    #[test]
    fn f3_idle_returns_the_canonical_path() {
        let intents = DeleteIntents::in_memory();
        let guard = intents.begin(&[note("cafe\u{301}.md")]).unwrap();
        drop(guard);
        assert_eq!(intents.idle(), vec![note("caf\u{e9}.md")]);
    }

    /// F3 migration: a file written with the raw spelling holds one note under
    /// two spellings. It loads as ONE canonical intent, keeping the OLDEST record
    /// of the user's delete, and the file is rewritten by the next flush.
    #[test]
    fn f3_a_file_with_mixed_spellings_loads_canonical_and_keeps_the_oldest() {
        let dir = tempdir().unwrap();
        let env = Envelope {
            version: FILE_VERSION,
            entries: vec![
                Entry {
                    path: "cafe\u{301}.md".into(),
                    created_ms: 500,
                },
                Entry {
                    path: "caf\u{e9}.md".into(),
                    created_ms: 300,
                },
                Entry {
                    path: "plain.md".into(),
                    created_ms: 900,
                },
            ],
        };
        fs::write(
            dir.path().join(FILE_NAME),
            postcard::to_allocvec(&env).unwrap(),
        )
        .unwrap();
        let intents = DeleteIntents::for_state_dir(dir.path());
        assert_eq!(intents.len(), 2);
        assert!(intents.contains(&note("cafe\u{301}.md")));
        {
            let st = intents.lock();
            assert_eq!(st.open["caf\u{e9}.md"].created_ms, 300, "the oldest wins");
            assert_eq!(st.open["caf\u{e9}.md"].path, "caf\u{e9}.md");
        }
        intents.flush_pending().unwrap();
        drop(intents);
        let on_disk: Envelope =
            postcard::from_bytes(&fs::read(dir.path().join(FILE_NAME)).unwrap()).unwrap();
        assert_eq!(on_disk.entries.len(), 2);
        assert!(on_disk.entries.iter().all(|e| e.path != "cafe\u{301}.md"));
    }
}

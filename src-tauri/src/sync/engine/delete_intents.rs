//! The engine's half of the durable delete intents (review finding 2).
//!
//! The command layer saves an intent BEFORE it trashes or renames a note away
//! (`store/delete_intent_store.rs`), then asks the engine to commit the
//! tombstones here. Whatever is left open — the commit failed, the process died
//! between the file move and the commit, sync was off at the time — is resolved
//! by [`SyncEngine::resolve_delete_intents`]: at startup (before the scan and
//! before `recover_missing_files`) and on every supervisor tick.
//!
//! Resolving an intent never trashes or restores anything: the file is absent
//! (commit the tombstone) or present (a newer file wins; drop the intent). The
//! decision is made under the per-note lock inside `commit_tombstone_raw`.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use tracing::{info, warn};

use crate::sync::error::SyncError;
use crate::sync::protocol::NotePath;
use crate::sync::store::delete_intent_store::{DeleteIntents, IntentGuard};

use super::engine::SyncEngine;
use super::fanout::TombstoneOrigin;
use super::state::SyncEvent;

/// A failing batch (a whole folder on broken storage) names this many notes to
/// the UI, then ONE summary: the broadcast buffer is small and a toast per note
/// helps nobody.
const MAX_FAILURE_EVENTS: usize = 20;

/// Intents resolved per pass step: settles are written once per chunk, so a huge
/// backlog costs a bounded number of file rewrites, and the pass yields between
/// chunks.
const RESOLVE_CHUNK: usize = 1000;

impl SyncEngine {
    /// The shared intent set, for the command layer: it saves the intent before
    /// it touches a file, whether or not this engine is running.
    pub fn delete_intents(&self) -> Arc<DeleteIntents> {
        self.inner.delete_intents.clone()
    }

    /// A LOCAL write just found (or put) a file at `note`, under the note's
    /// lock: any delete intent still open and idle for it is stale. The user
    /// recreated the note (or the delete never happened), and a newer file
    /// always wins, so the intent is dropped explicitly instead of waiting for
    /// the next resolve pass. This is how a user's recreate is told apart from
    /// a renderer: a renderer only ever acts on a MISSING file (and refuses
    /// while the intent is open); only a local write proves a file is there.
    /// An intent a command still has in flight is left to that command (the
    /// command holds the note's mutation lane, so a recreate cannot interleave).
    ///
    /// `known_file`: the bytes the caller just read from the file under the
    /// lock; `None` = this looks for itself, and does nothing if no file is
    /// there (an intent with no file is the pending delete, not a recreate).
    ///
    /// Audit round D, F1: a change received while the delete was open stays
    /// journalled, and the journal expects the file to hold the DELETED note's
    /// text. The recreated file holds something else, so the N4 settle that
    /// runs right after would keep the user's text as a conflict copy and write
    /// the deleted note plus the peer's edit onto the path. Closing the entry
    /// here (see [`Self::release_journal_for_users_file`]) makes the user's file
    /// what it is: the note.
    pub(super) async fn drop_intent_of_recreated_note(
        &self,
        note: &NotePath,
        known_file: Option<&[u8]>,
    ) {
        if !self.inner.delete_intents.contains_idle(note) {
            return;
        }
        let probed;
        let file = match known_file {
            Some(bytes) => bytes,
            None => match super::peer::read_note_on_disk(
                &self.inner.roost,
                self.inner.roost_fs.as_deref(),
                note,
            )
            .await
            {
                Ok(Some(bytes)) => {
                    probed = bytes;
                    probed.as_slice()
                }
                // No file (the delete is pending) or can't tell: not a recreate.
                Ok(None) | Err(_) => return,
            },
        };
        if let Err(e) = self
            .inner
            .delete_intents
            .settle_idle(std::slice::from_ref(note))
        {
            warn!(note = %note, error = %e, "could not drop the delete intent of a note the user recreated (it resolves harmlessly at the next pass)");
        }
        self.release_journal_for_users_file(note, Some(file)).await;
    }

    /// A user's delete ended with a FILE PRESENT at `note`, decided under the
    /// note's lock (a recreate by the local-write arms, or `NewerFileKept` in
    /// the tombstone commit and so at startup). If a received change is still
    /// journalled for the note and the file holds anything other than the text
    /// the journal expects, the file is the user's own newer text: close the
    /// entry so the file is ingested as a local edit, not settled over.
    ///
    /// A file that still holds EXACTLY the expected text is the stale one (the
    /// delete never happened, or the user put the same text back): the entry
    /// stays and N4 renders the received change onto it, losing nothing.
    /// `file` = the bytes already read, or `None` to read them here. Can't tell
    /// (journal or file unreadable): the entry stays (N4 fails closed).
    pub(super) async fn release_journal_for_users_file(
        &self,
        note: &NotePath,
        file: Option<&[u8]>,
    ) {
        let (expected, doc_is_deleted) = {
            let store = self.inner.doc_store.lock().await;
            let expected = match store.render_expected(note) {
                Ok(Some(expected)) => expected,
                Ok(None) => return,
                Err(e) => {
                    warn!(note = %note, error = %e, "delete intent: render journal unreadable — leaving it to the pending-render settle");
                    return;
                }
            };
            let deleted = matches!(store.try_exists(note), Ok(true))
                && store
                    .load_or_create(note)
                    .ok()
                    .and_then(|d| d.is_deleted().ok())
                    .unwrap_or(false);
            (expected, deleted)
        };
        if !doc_is_deleted {
            let hash = match file {
                Some(bytes) => crate::sync::store::render_journal::bytes_hash_hex(bytes),
                None => match super::peer::read_note_on_disk(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                    note,
                )
                .await
                {
                    Ok(Some(bytes)) => crate::sync::store::render_journal::bytes_hash_hex(&bytes),
                    Ok(None) | Err(_) => return,
                },
            };
            if hash == expected {
                return;
            }
        }
        match self.inner.doc_store.lock().await.render_done(note) {
            Ok(()) => {
                self.inner.render_backoff.settled(note);
                info!(note = %note, "delete intent: the user's own file replaces a change that was waiting to be written — it is ingested as the note, not kept as a conflict copy")
            }
            Err(e) => {
                warn!(note = %note, error = %e, "delete intent: couldn't close the note's render-journal entry")
            }
        }
    }

    /// Step (c)/(d) of a user delete: the files of `notes` are already gone.
    /// Commit each tombstone (under its note lock, only if the file is still
    /// absent, never touching the disk), then drop the settled intents in ONE
    /// write. A failure keeps its intent, is shown to the user and is retried by
    /// the supervisor. Folder delete of N notes: N commits, 2 intent writes.
    pub async fn commit_user_deletes(&self, guard: &IntentGuard, notes: &[NotePath]) {
        // GE-3 (SAF twin of the watcher removal): deleting or renaming a file
        // may have just resolved a collision or path error blocking a render.
        for note in notes {
            self.inner.render_backoff.reset_under(&note.0);
        }
        let (settled, _failed) = self.commit_user_delete_batch(notes, false).await;
        if let Err(e) = guard.settle(&settled) {
            warn!(error = %e, "could not drop the settled delete intents (they resolve harmlessly at the next pass)");
        }
    }

    /// Commit the user-delete tombstone of every note in `notes`. Returns the
    /// notes whose intent may be dropped and how many failed. With `quiet` the
    /// failures are logged but not announced (a retry of something already
    /// announced).
    async fn commit_user_delete_batch(
        &self,
        notes: &[NotePath],
        quiet: bool,
    ) -> (Vec<NotePath>, usize) {
        let mut settled = Vec::with_capacity(notes.len());
        let mut failed = 0usize;
        for note in notes {
            if self.is_stopped() {
                break;
            }
            match self
                .commit_tombstone_raw(note, TombstoneOrigin::UserIntent, Instant::now())
                .await
            {
                Ok(outcome) if outcome.settles_intent() => settled.push(note.clone()),
                // Stopping: the intent stays open for the next engine.
                Ok(_) => {}
                Err(e) => {
                    failed += 1;
                    warn!(note = %note, error = %e, "delete intent: tombstone commit failed — the intent stays open and is retried");
                    if !quiet {
                        self.announce_batch_failure(note, &e, failed);
                    }
                }
            }
        }
        (settled, failed)
    }

    fn announce_batch_failure(&self, note: &NotePath, error: &SyncError, failed_so_far: usize) {
        if failed_so_far <= MAX_FAILURE_EVENTS {
            self.announce_tombstone_failure(note, error);
        } else if failed_so_far == MAX_FAILURE_EVENTS + 1 {
            self.send_event(SyncEvent::NoteSyncFailed {
                path: String::new(),
                reason: format!(
                    "more deleted notes could not be recorded for sync yet; Corvux keeps retrying: {error}"
                ),
            });
        }
    }

    /// Resolve every delete intent no command is executing right now. Runs at
    /// startup BEFORE the scan and `recover_missing_files`, and on every
    /// supervisor tick (the retry of a failed commit).
    ///
    /// - file ABSENT: commit the tombstone, drop the intent;
    /// - file PRESENT: drop the intent (the delete never happened, or the user
    ///   recreated the note — a newer file always wins);
    /// - the commit FAILS: the intent stays, the user is told once (not on every
    ///   tick), and the next tick tries again.
    pub(crate) async fn resolve_delete_intents(&self) {
        // A removal's file write that failed earlier is retried first.
        if let Err(e) = self.inner.delete_intents.flush_pending() {
            warn!(error = %e, "delete intents: pending file write still failing");
        }
        let idle = self.inner.delete_intents.idle();
        if idle.is_empty() {
            return;
        }
        let quiet = self.inner.intent_failures_announced.load(Ordering::Relaxed);
        let mut any_failed = false;
        for chunk in idle.chunks(RESOLVE_CHUNK) {
            if self.is_stopped() {
                return;
            }
            let (settled, failed) = self.commit_user_delete_batch(chunk, quiet).await;
            any_failed |= failed > 0;
            if let Err(e) = self.inner.delete_intents.settle_idle(&settled) {
                warn!(error = %e, "could not drop the resolved delete intents (they resolve harmlessly at the next pass)");
            }
        }
        // Say it once per outage; a clean pass re-arms the announcement.
        self.inner
            .intent_failures_announced
            .store(any_failed, Ordering::Relaxed);
    }
}

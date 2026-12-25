//! Local-change fan-out + docstore reset on `SyncEngine`.
//!
//! Routes a single local write/remove to every live peer connection
//! plus, when a queue client is installed, to every *offline* known
//! peer via the store-and-forward path. Also owns the destructive
//! `reset_docstore` — wipes Automerge state so a fresh adoption cycle
//! converges both sides on a single history per note.
//!
//! Split off `engine.rs` to keep the orchestrator focused on lifecycle.

use std::time::Instant;

use tracing::{debug, info, warn};

use crate::sync::crdt::NoteDoc;
use crate::sync::error::SyncResult;
use crate::sync::identity::DeviceId;
use crate::sync::protocol::NotePath;

use super::engine::SyncEngine;
use super::peer::PeerHandle;
use super::removal_guard::RemovalVerdict;
use super::state::SyncEvent;
use super::util::clone_handle;
use super::watcher::LocalChange;

/// How long a note's delete tombstone is retained locally before
/// `reap_old_tombstones` GCs it. This is the guaranteed window for correct
/// delete propagation to a device that's been offline: as long as the
/// tombstone survives, a returning peer converges to deleted via normal
/// Automerge merge. 180 days ≈ a phone untouched for ~6 months. Must stay
/// **>= the queue TTL** (`DEFAULT_MESSAGE_TTL_SECS`) — see the
/// `tombstone_retention_outlasts_queue_ttl` guard test. Decoupling these
/// (the reap used to use the 30-day queue TTL) is what fixed the
/// "offline 45 days → deletes resurrect" surprise.
pub(super) const TOMBSTONE_RETENTION_SECS: u64 = 180 * 24 * 60 * 60;

/// Where a tombstone request came from. Decides what [`SyncEngine::commit_tombstone`]
/// must re-verify under the note lock before it commits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TombstoneOrigin {
    /// The user deleted (or moved away) the note and a durable delete intent
    /// is open for it (see `store/delete_intent_store.rs`). The caller already
    /// trashed the file. The intent is authoritative, so the mass-missing
    /// breaker (`removal_guard`) does not apply, but the file's absence is
    /// still decided UNDER the note lock: a file present there is a NEWER file
    /// (the user recreated the note) and wins, so nothing is tombstoned. Never
    /// touches the disk: nothing is trashed or restored here.
    UserIntent,
    /// Inferred from a watcher event or a rescan diff ("the file looked gone").
    /// Only a guess: committed only if the doc is not already deleted AND the
    /// file is still absent, both checked under the note lock. Never touches
    /// the disk.
    InferredFromDisk,
}

/// What [`SyncEngine::commit_tombstone`] did. A storage failure is an `Err`,
/// never one of these.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TombstoneOutcome {
    /// The tombstone was committed and handed to peers / the queue.
    Committed,
    /// The doc was already deleted: nothing to commit.
    AlreadyDeleted,
    /// This device never held the note (no doc in the store): there is nothing
    /// to delete and nothing a peer could have received from us. A tombstone
    /// here would be a delete for a note we never owned — pushed to peers, it
    /// trashes their independent note of the same name (last-writer-wins).
    NothingToDelete,
    /// A file is at the path under the lock: a newer file always wins, so the
    /// note stays alive and nothing was deleted (a user intent only).
    NewerFileKept,
    /// Nothing was decided: the engine is stopping, or an inferred removal the
    /// breaker refused / could not confirm. A user intent stays open.
    Skipped,
}

impl TombstoneOutcome {
    /// May the user's intent for this note be dropped? Everything except
    /// `Skipped` is a final answer (tombstoned, already tombstoned, or the
    /// note is back).
    pub(super) fn settles_intent(self) -> bool {
        !matches!(self, TombstoneOutcome::Skipped)
    }
}

// Compile-time guard: tombstone retention must outlast the queue TTL. If it
// were shorter, a tombstone could be reaped while an offline peer still had a
// queued (pre-delete or delete) copy in flight. Re-coupling these — the
// original "reap at the queue TTL" bug that resurrected deletes — fails the
// build here instead of shipping.
const _: () =
    assert!(TOMBSTONE_RETENTION_SECS >= crate::sync::queue::protocol::DEFAULT_MESSAGE_TTL_SECS);

/// Clear a note's tombstone if it carries one, returning `true` if it did.
/// Called on the LOCAL write path when the file is present on disk again:
/// the user recreating a note at a previously-deleted path is explicit intent
/// to keep it, so we un-delete before applying their text. Distinct from a
/// remote edit racing a delete (that keeps "delete wins"); this only fires for
/// a local create/modify we can see on disk.
fn restore_if_tombstoned(doc: &mut NoteDoc) -> SyncResult<bool> {
    if doc.is_deleted()? {
        doc.restore()?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Outcome of [`SyncEngine::save_from_editor`].
#[derive(Debug, PartialEq, Eq)]
pub enum EditorSave {
    /// Written and committed.
    Saved,
    /// The note changed (on another device) since the editor loaded it.
    /// Nothing was written; the editor should reload and merge.
    Conflict,
    /// This engine is stopping (e.g. a roost switch), or two files share the
    /// note's name written two ways (or its folder can't be listed to check):
    /// nothing was written; write the file the way it would be written without
    /// sync, on the exact path the editor holds.
    NotSyncing,
    /// The file was written, but the engine stopped before it could commit
    /// the change: hand the write to whichever engine runs now, as a save
    /// without sync would (security review, 2026-12-12).
    WrittenNotSynced,
}

/// What settling one journalled note did.
#[derive(Debug, PartialEq, Eq)]
enum PendingRender {
    /// The received text was written to the file.
    Wrote,
    /// Nothing (more) to do: already in step, or a surfaced decision.
    Settled,
    /// Couldn't settle now; the entry stays open for a retry.
    Kept,
}

/// Load a note's doc for a LOCAL write, or — for a note the store has never
/// held — seed it with the deterministic path-derived actor, exactly as the
/// startup scan does (scan ⇄ watcher twin, N3b, 2026-12-12). Returns the doc
/// and whether it was just created.
///
/// Why: when a new file appears on two devices at once — the roost folder is
/// also synced by iCloud Drive / Dropbox / git, or a template creates the same
/// daily note on both — each device used to build the doc under its OWN
/// actor: two independent text objects under one key, and on merge the actor
/// tiebreak silently hid one side's text. Seeds of identical content are
/// byte-identical and merge to ONE text object; different content forks the
/// seed actor's sequence and surfaces as a detectable conflict (recovery with
/// a conflict-artifact backup) instead of a silent loss. The DocStore reloads
/// the seed under this device's actor, so later edits are authored normally.
fn load_or_seed(
    store: &crate::sync::store::doc_store::DocStore,
    path: &NotePath,
    text: &str,
) -> SyncResult<(NoteDoc, bool)> {
    // A probe that fails is not "never held": seeding then would write a second
    // doc over the stored one (F6).
    if store.try_exists(path)? {
        return Ok((store.load_or_create(path)?, false));
    }
    tracing::debug!(path = %path, "sync: first copy of this note, made from its file");
    Ok((NoteDoc::seed_from_markdown(&path.0, text)?, true))
}

impl SyncEngine {
    /// Route a local write-through-IPC change to every connected peer.
    /// On desktop the notify-based watcher covers this already; on Android
    /// the notify crate silently no-ops on SAF `content://` URIs, so the
    /// IPC layer (commands::files::write_file) has to hand us the change
    /// directly or nothing local ever reaches the peers.
    ///
    /// Safe to call on all platforms: on desktop the watcher also fires,
    /// which lands in `handle_local` but is deduplicated at the Automerge
    /// layer (`apply_markdown` short-circuits when content is unchanged).
    ///
    /// After the live fan-out, also pushes an encrypted snapshot to the
    /// store-and-forward queue for every *known* peer that is currently
    /// disconnected (and only when a `QueueClient` is installed). The
    /// queue server de-dupes by `(sender, recipient, dedup_key=note path)`
    /// so a flurry of edits collapses into a single pending entry per
    /// recipient.
    pub async fn notify_local_write(&self, note_path: NotePath, content: String) {
        // F3: the note identity is the canonical (NFC) path, whichever spelling
        // the caller (IPC, a test) used. See `NotePath::canonical`.
        let note_path = note_path.into_canonical();
        let change = LocalChange::ModifiedWithContent {
            path: note_path.clone(),
            content,
        };
        // Single-writer: persist to the docstore HERE, before fan-out, so
        // the queue push below reads current content and connected peers can
        // flush from an already-current doc. (See `apply_local_change`.)
        let applied = self.apply_local_change(&change).await;
        self.fan_out_local_write(note_path, change, applied).await;
    }

    /// What the editor's save does, made atomic with respect to received
    /// changes (sync simulation finding, 2026-12-12).
    ///
    /// The editor saves its whole buffer, and the commit diffs that buffer
    /// against the CURRENT note. If a change from another device was
    /// committed after the editor loaded the note — even one not yet written
    /// to the file — that diff silently erased it. EDT-1 already refused a
    /// save when the FILE had changed since the editor loaded it; this
    /// extends the same rule to the synced note, and holds this note's sync
    /// lock from that check through the file write and the commit, so a
    /// received change can't slip in between.
    ///
    /// `base_hash` is the lowercase hex SHA-256 of the text the editor
    /// loaded (`None` = a blind write, as before). `write` writes the file
    /// through the caller's backend, ONLY if the file still holds the bytes
    /// it is given (what this check read, `None` = no file), and returns what
    /// it did ([`crate::roostfs::CasWrite`]): another program writing in
    /// between is a conflict, not an overwrite. Returns [`EditorSave::NotSyncing`] — without
    /// writing — if this engine is stopping, so the caller writes as it
    /// would without sync.
    pub async fn save_from_editor<F, Fut>(
        &self,
        note_path: NotePath,
        content: String,
        base_hash: Option<&str>,
        write: F,
    ) -> Result<EditorSave, String>
    where
        F: FnOnce(Option<Vec<u8>>) -> Fut,
        Fut: std::future::Future<Output = Result<crate::roostfs::CasWrite, String>>,
    {
        let note_path = note_path.into_canonical();
        if self.is_stopped() {
            return Ok(EditorSave::NotSyncing);
        }
        let guard = std::sync::Arc::new(self.inner.note_locks.lock(&note_path).await);
        // F3 (audit GB-1): two files with this name written two ways (or a
        // folder that cannot be listed to tell) are not this engine's to save:
        // the read below finds the EXACT-name file first, which for the
        // canonical key can be the OTHER spelling's, so the base-hash check would
        // refuse every save of the decomposed spelling while its twin exists and
        // the user could never save. Hand the write to the caller, which
        // compare-and-swaps the exact path the editor holds. The sync step after
        // it is already blocked by the same check (`clear_to_ingest`), and
        // reports it if the name cannot be checked.
        // GE-1: that look at the name also yields the file's exact path; the read
        // below uses it (no second resolution).
        let super::note_name::NameCheck::Clear(exact) = self.check_note_name(&note_path).await
        else {
            return Ok(EditorSave::NotSyncing);
        };
        // What the file holds now (the write below replaces only this).
        let on_disk = match super::peer::read_note_at(
            &self.inner.roost,
            self.inner.roost_fs.as_deref(),
            &exact,
        )
        .await
        {
            Ok(on_disk) => on_disk,
            Err(e) => return Err(format!("couldn't read the note before saving: {e}")),
        };
        if let Some(base) = base_hash {
            // (1) EDT-1 again, now under the lock: a received change may have
            // been written to the file while we waited for it.
            if let Some(on_disk) = &on_disk {
                if on_disk.as_slice() != content.as_bytes()
                    && crate::sync::store::render_journal::bytes_hash_hex(on_disk) != base
                {
                    return Ok(EditorSave::Conflict);
                }
            }
            // (2) A received change committed but not written to the file
            // yet: the editor can't have seen it. (A doc that is merely BEHIND
            // the file — another app's edit not read in yet — is fine: the
            // save carries that text in.)
            let expected = self
                .inner
                .doc_store
                .lock()
                .await
                .render_expected(&note_path);
            // F1: a write over a note the user DELETED (an intent is still open
            // and either its file is gone or the file already holds the user's
            // own recreated text — not the stale text the journal expects) is
            // the user's own act, not a stale editor: the change waiting for
            // that file was meant for the deleted note. The commit below drops
            // the intent, closes the entry and ingests the user's text.
            let (pending, recreating) = match expected {
                Ok(None) => (false, false),
                Ok(Some(expected_hex)) => {
                    let recreating = self.inner.delete_intents.contains_idle(&note_path)
                        && on_disk.as_deref().is_none_or(|bytes| {
                            crate::sync::store::render_journal::bytes_hash_hex(bytes)
                                != expected_hex
                        });
                    (true, recreating)
                }
                Err(_) => (true, false),
            };
            if pending && !recreating {
                return Ok(EditorSave::Conflict);
            }
        }
        match write(on_disk).await? {
            crate::roostfs::CasWrite::Written => {}
            // Another program wrote the file after our check.
            crate::roostfs::CasWrite::Refused => return Ok(EditorSave::Conflict),
            // ...in the instant before the replace: ours is in place, theirs
            // is kept as a conflict copy (S8).
            crate::roostfs::CasWrite::ReplacedOther { bytes, kept_as } => {
                super::peer::keep_replaced_bytes(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                    &note_path,
                    &bytes,
                    kept_as.as_deref(),
                    Some(&self.inner.events),
                )
                .await;
            }
        }
        let change = LocalChange::ModifiedWithContent {
            path: note_path.clone(),
            content,
        };
        let applied = self
            .apply_local_change_guarded(&change, Some(guard.clone()))
            .await;
        // The commit is done; fan-out (which may push to the queue over the
        // network) must not hold this note's lock.
        drop(guard);
        // (A stopped engine's local-change path returns Ok(false) or an
        // error without committing.)
        if self.is_stopped() && !matches!(applied, Ok(true)) {
            // Stopped between the check and the commit: the file is written
            // but this engine won't sync it. The caller hands it on.
            return Ok(EditorSave::WrittenNotSynced);
        }
        self.fan_out_local_write(note_path, change, applied).await;
        Ok(EditorSave::Saved)
    }

    /// If a received change to `note` is still waiting to be written to its
    /// file, write it now. A command that is about to edit the note needs the
    /// file current (a save is refused while the change waits).
    pub async fn settle_pending_render(&self, note: &NotePath) {
        if self.is_stopped() {
            return;
        }
        let note = &note.clone().into_canonical();
        let _guard = self.inner.note_locks.lock(note).await;
        let pending = self.inner.doc_store.lock().await.render_pending(note);
        if matches!(pending, Ok(true)) {
            self.settle_pending_render_locked(note).await;
        }
    }

    /// The second half of a local write: tell connected peers, record
    /// durable intents for the rest, push to the queue.
    async fn fan_out_local_write(
        &self,
        note_path: NotePath,
        change: LocalChange,
        applied: SyncResult<bool>,
    ) {
        match applied {
            Ok(true) => {}
            // Unchanged content (e.g. the desktop watcher double-fires the
            // same write): nothing to propagate.
            Ok(false) => return,
            Err(e) => {
                warn!(note = %note_path, error = %e, "notify_local_write: docstore apply failed");
                // SYN-I5/M1: a swallowed local-persist failure is invisible on
                // Android (no watcher — this funnel is the only sync signal), so
                // the edit sits on disk, never enters the CRDT, and never syncs
                // while the UI shows it saved. Surface it. Same silent-failure
                // class as B8's receive-side gaps, on the local-write leg.
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note_path.0.clone(),
                    reason: format!("could not record edit for sync: {e}"),
                });
                return;
            }
        }
        let peers: Vec<PeerHandle> = self
            .inner
            .peers
            .read()
            .await
            .values()
            .map(clone_handle)
            .collect();
        for handle in peers {
            if let Err(e) = handle.send_local(change.clone()) {
                debug!(
                    peer = %handle.device_id,
                    error = %e,
                    "notify_local_write: peer channel closed/full, queueing for retry"
                );
                // Live-drop coverage: the peer task is gone OR its channel is
                // full (wedged/slow peer). Either way this change didn't reach
                // it — record durable intents instead of dropping it (or
                // blocking the caller, which holds the engine lock). The outbox
                // covers the offline/queue path; live_pending covers the
                // still-connected wedged-channel case with no queue installed.
                self.enqueue_outbox_for_peer(handle.device_id, note_path.clone())
                    .await;
                self.record_live_pending(handle.device_id, note_path.clone())
                    .await;
            }
        }
        self.queue_push_to_offline_peers(note_path).await;
    }

    /// Single-writer entry point: apply one local *modification* to the
    /// shared DocStore and report whether the doc actually changed.
    ///
    /// This is the fix underpinning the durable outbox. Previously the
    /// docstore was only written as a side effect of a *connected* peer's
    /// `handle_local`, so an edit made with zero peers connected never
    /// reached the docstore — and the queue push (which reads
    /// `doc.save()`) would have shipped stale content. Centralizing the
    /// write here makes the DocStore authoritative on every edit, which is
    /// exactly what the outbox regenerates payloads from at retry time.
    ///
    /// Only handles the modification variants — deletions go through
    /// `mark_note_deleted`, which writes the tombstone centrally already.
    pub(super) async fn apply_local_change(&self, change: &LocalChange) -> SyncResult<bool> {
        self.apply_local_change_guarded(change, None).await
    }

    /// [`Self::apply_local_change`] for a caller that already holds this
    /// note's lock (`held`), so the check, the file write and the commit
    /// form one critical section.
    async fn apply_local_change_guarded(
        &self,
        change: &LocalChange,
        held: Option<std::sync::Arc<super::note_locks::NoteGuard>>,
    ) -> SyncResult<bool> {
        // A roost switch latches `stopped` and aborts the watcher, but a change
        // already dequeued can still be mid-flight here. Without this guard the
        // write completes against the OLD roost's DocStore after the new roost's
        // engine is up — cross-roost contamination. Match the guard on the other
        // write paths (dial.rs / engine.rs). See L-6.
        if self.is_stopped() {
            return Ok(false);
        }
        match change {
            LocalChange::Modified { path, abs: _ } => {
                // Serialize this note's read+commit against a concurrent remote
                // adopt's commit+render (live/queue). Without it, an adopt's
                // stale disk render could land between our disk read and our
                // commit — we'd then ingest and fan out the stale text. Held
                // outermost, before the DocStore lock. See `note_locks`.
                let _note_guard = match held.clone() {
                    Some(guard) => guard,
                    None => std::sync::Arc::new(self.inner.note_locks.lock(path).await),
                };
                // F3: two files whose names differ only in Unicode form are one
                // note identity: ingest neither (the user was told). Checked
                // under the note lock, before any read. A name that cannot be
                // checked fails closed (`clear_to_ingest`).
                let Some(exact) = self.clear_to_ingest_exact(path).await? else {
                    return Ok(false);
                };
                // Content lives on disk; read it through the guarded backend
                // (resolve_fs → backend or on-demand NativeFs) by ROOST-RELATIVE
                // path rather than the watcher's raw absolute path — so a
                // symlinked component can't make us ingest an out-of-roost file
                // into the CRDT (and then sync it to peers). A failed read (file
                // removed between watcher fire and now, or a rejected escape) is
                // a no-op. GE-1: at the exact path the name check just found (one
                // resolution, not a second listing on a miss).
                let bytes = match super::peer::resolve_fs(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                )
                .raw()
                .read(&exact)
                .await
                {
                    Ok(bytes) => bytes,
                    // Gone between the watcher event and now: nothing to ingest.
                    Err(crate::roostfs::RoostError::NotFound(_)) => return Ok(false),
                    // W9-e (2026-12-12): any other failure used to drop the
                    // edit silently — it never synced until the next edit.
                    // Surface it so the note isn't shown as synced.
                    Err(e) => {
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: format!("could not read the changed note: {e}"),
                        });
                        return Err(std::io::Error::other(e.to_string()).into());
                    }
                };
                // The read just succeeded under the note lock: the file exists.
                // That is the evidence a later overflow reconcile needs before
                // it may turn this note's disappearance into a tombstone.
                self.inner.disk_seen.mark(path);
                // A file is here under the note lock: a delete intent still open
                // for it is stale (the user recreated the note), and so is a
                // pending render that expects the deleted text (F1: dropped
                // BEFORE the N4 settle below, which would otherwise write the
                // deleted note over the user's new text).
                self.drop_intent_of_recreated_note(path, Some(bytes.as_slice()))
                    .await;
                // N4 (watcher twin of the scan's skip): a received change to
                // this note hasn't reached the file yet, so the file is STALE.
                // Ingesting it would undo that change on every device (an
                // iCloud/OneDrive metadata touch is enough to fire this).
                if self.settle_instead_of_ingest(path).await {
                    return Ok(false);
                }
                let text = match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => {
                        let reason = "note is not valid UTF-8; original file left unchanged";
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: reason.into(),
                        });
                        return Err(
                            std::io::Error::new(std::io::ErrorKind::InvalidData, reason).into()
                        );
                    }
                };
                let path = path.clone();
                super::util::store_task(
                    self.inner.doc_store.clone(),
                    _note_guard.clone(),
                    move |store| {
                        let (mut doc, created) = load_or_seed(store, &path, &text)?;
                        // A local write to a path we hold as tombstoned means the user
                        // recreated the file (same name again, folder rename round-trip,
                        // git checkout, restore-from-backup). Local file reappearance is
                        // explicit intent to have this note, so clear the tombstone
                        // BEFORE applying text — otherwise every device re-trashes it on
                        // the next merge (`reconcile_doc_to_roost` trashes any doc whose
                        // `deleted` flag is set). This is local-only; the remote
                        // edit-vs-delete "delete wins" policy is untouched.
                        let restored = restore_if_tombstoned(&mut doc)?;
                        let changed = doc.apply_markdown(&text)? || created;
                        if changed || restored {
                            store.save_authored(&path, &mut doc)?;
                        }
                        Ok(changed || restored)
                    },
                )
                .await
            }
            LocalChange::ModifiedWithContent { path, content } => {
                // Content is already in memory (Android IPC / editor save passed
                // it), so the COMMIT skips a disk read. The authoritative disk
                // write is the locked render below (B3).
                let _note_guard = match held.clone() {
                    Some(guard) => guard,
                    None => std::sync::Arc::new(self.inner.note_locks.lock(path).await),
                };
                // F3: two files whose names differ only in Unicode form are one
                // note identity: ingest neither (the user was told). Checked
                // under the note lock, before any read. A name that cannot be
                // checked fails closed (`clear_to_ingest`).
                if !self.clear_to_ingest(path).await? {
                    return Ok(false);
                }
                // The user's save put a file here: a delete intent still open
                // for the name is stale, and so is a pending render that expects
                // the deleted text (F1: BEFORE the N4 settle, as in the
                // `Modified` arm; probes the file only when an intent is open).
                self.drop_intent_of_recreated_note(path, None).await;
                // N4 twin: see the Modified arm. The settle keeps any newer
                // text in the file as a conflict copy before writing the doc.
                if self.settle_instead_of_ingest(path).await {
                    return Ok(false);
                }
                let candidate = {
                    let path = path.clone();
                    let content = content.clone();
                    super::util::store_task(
                        self.inner.doc_store.clone(),
                        _note_guard.clone(),
                        move |store| {
                            let (mut doc, created) = load_or_seed(store, &path, &content)?;
                            let restored = restore_if_tombstoned(&mut doc)?; // see Modified arm
                            let changed = doc.apply_markdown(&content)? || created;
                            if !(changed || restored) {
                                return Ok(None);
                            }
                            store.save_authored(&path, &mut doc)?;
                            Ok(Some(doc))
                        },
                    )
                    .await?
                };
                let Some(mut doc) = candidate else {
                    return Ok(false);
                }; // DocStore lock released before disk I/O; note lock still held
                   // B3 (SYN-I3): the authoritative disk write for a local save is
                   // this render, done UNDER the same per-note lock as the commit,
                   // so a remote adopt can't interleave between commit and disk and
                   // leave disk != DocStore. The command layer's own write_atomic is
                   // a fast path; this locked render reconciles it and short-circuits
                   // when disk already matches (`render_to_roost` re-reads first) —
                   // so no double-write in the common no-race case, on desktop OR
                   // SAF (SafFs::read works; the old "would EIO" note was wrong).
                   // Cost: one extra read per save (a JNI round-trip on Android);
                   // a "content already written" hint could skip it — follow-up.
                   // The file should hold what was just saved; anything else is
                   // another program's write since, kept as a conflict copy
                   // before the doc's text replaces it (security review,
                   // 2026-12-12).
                use super::peer::RenderOutcome;
                let saved = crate::sync::store::render_journal::text_hash_hex(content);
                match super::peer::render_received(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                    path,
                    &mut doc,
                    Some(&saved),
                    Some(&self.inner.events),
                    Some(self.inner.delete_intents.as_ref()),
                )
                .await
                {
                    Ok(RenderOutcome::Wrote | RenderOutcome::Unchanged) => {
                        // Disk now holds this note (see the `Modified` arm).
                        self.inner.disk_seen.mark(path);
                        // ... and the user's save put it there: a delete intent
                        // still open for the name is stale (recreated note).
                        self.drop_intent_of_recreated_note(path, None).await;
                    }
                    // The file was deleted between the caller's write and this
                    // render, and that delete is still open: it wins (nothing is
                    // recreated; the pending delete tombstones the note).
                    Ok(RenderOutcome::DeletePending) => {}
                    // SYN-I5 (mirrors reconcile_doc_to_roost, H-6): a hard write
                    // failure OR the data-loss-guard skip means disk doesn't hold
                    // what the DocStore — and the peers we're about to fan out to
                    // — say it should. Surface it rather than report the save as
                    // clean. render_to_roost returns these as Ok(Failed/Skipped),
                    // NOT Err, so an `if let Err` here would silently swallow the
                    // exact failure it targets. This is the note the user is
                    // editing, so surfacing matters more, not less.
                    Ok(RenderOutcome::Skipped { reason } | RenderOutcome::Failed { reason }) => {
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason,
                        });
                    }
                    Err(e) => {
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: format!("render error: {e}"),
                        });
                    }
                }
                Ok(true)
            }
            // Deletions are written centrally by `mark_note_deleted`.
            LocalChange::Removed { .. } | LocalChange::RemovedPrefix { .. } => Ok(false),
        }
    }

    /// Fan a note out to every *offline* known peer via the
    /// store-and-forward queue. No-op when no queue is configured or
    /// when every known peer is currently connected (the live transport
    /// already delivers).
    pub async fn queue_push_to_offline_peers(&self, note: NotePath) {
        let note = note.into_canonical();
        if self.inner.queue_client.read().await.is_none() {
            return;
        }
        let connected: std::collections::HashSet<DeviceId> =
            self.inner.peers.read().await.keys().copied().collect();
        let candidates: Vec<DeviceId> = self
            .inner
            .peer_store
            .lock()
            .await
            .list()
            .into_iter()
            .filter(|r| !connected.contains(&r.device()))
            // Same predicate `try_queue_push` uses (incl. the pinned roost id
            // the envelope AAD needs, SYN-I11) — an intent we could never push
            // must not sit in the outbox.
            .filter(|r| r.queue_route().is_some())
            .map(|r| r.device())
            .collect();
        if candidates.is_empty() {
            return;
        }
        // Write-ahead: record every delivery intent in the durable outbox
        // BEFORE attempting any push. A crash mid-push then still leaves a
        // record the drainer retries — the change can't be silently lost.
        // `enqueue` returns whether this intent is due to attempt now: a new
        // intent, or an existing one past its backoff. We only spawn pushes
        // for those, so a burst of saves to an offline peer doesn't bypass
        // the backoff and hammer a dead queue.
        let mut to_attempt: Vec<DeviceId> = Vec::new();
        {
            let now = super::util::now_millis();
            let mut outbox = self.inner.outbox.lock().await;
            for peer in &candidates {
                match outbox.enqueue(*peer, &note, now) {
                    Ok(true) => to_attempt.push(*peer),
                    Ok(false) => {} // throttled — drainer retries when due
                    Err(e) => {
                        warn!(error = %e, "queue_push_to_offline_peers: outbox enqueue failed")
                    }
                }
            }
        }
        self.emit_outbox_status().await;
        for peer in to_attempt {
            // `attempt_outbox_delivery` clears the intent on success or
            // advances its backoff on failure. Spawned so one slow recipient
            // doesn't stall the others.
            let engine = self.clone();
            let note = note.clone();
            // SYN-I4/B7: tracked + cancel-aware. A queue push in flight at
            // `stop()` is dropped; the outbox intent persists and is retried on
            // next start (idempotent), so nothing is lost.
            self.spawn_tracked(move |token| async move {
                tokio::select! {
                    _ = token.cancelled() => {}
                    _ = engine.attempt_outbox_delivery(peer, note) => {}
                }
            });
        }
    }

    /// Nuke every locally-persisted Automerge doc for this roost.
    /// Paths on disk are left untouched — this only wipes the CRDT
    /// store. User-facing recovery path for the "two independent docs
    /// merged into one broken doc" bug: after reset, next peer connect
    /// triggers NoteList → RequestFullDoc → adoption, so both sides end
    /// up with a single, shared Automerge history per note.
    ///
    /// Disconnects every connected peer first so the sync state (heads,
    /// dirty set, sync.rs::PeerSyncState) doesn't get written back with
    /// stale info against the freshly-empty store.
    pub async fn reset_docstore(&self) -> SyncResult<()> {
        // Take the live peers out of the map and send each a Shutdown.
        let peers = {
            let mut guard = self.inner.peers.write().await;
            guard.drain().map(|(_, h)| h).collect::<Vec<_>>()
        };
        for peer in peers {
            peer.shutdown().await;
        }
        // SYN-B5: take the global mutation barrier so no in-flight per-note
        // mutation (local save, live/queue adopt, scan/recover) can interleave
        // with the wipe. Every mutator holds a READ of this barrier across its
        // commit+disk critical section (see `NoteLocks`); this WRITE waits for
        // them to drain and blocks new ones for the whole wipe + outbox clear.
        // Held OUTERMOST — before `doc_store` — matching the mutators' lock
        // order (barrier → note guard → doc_store), so there is no inversion.
        //
        // NOTE: `peer.shutdown()` above only *signals* each peer task (sends
        // `PeerControl::Shutdown`); it does NOT join the task. So a signalled
        // peer can still be mid-adopt (holding a NoteGuard) when we get here.
        // That's exactly what this barrier handles: the WRITE drains any such
        // in-flight adopt before the wipe. (Draining those tasks synchronously
        // is B7/W4's job; the barrier makes reset correct regardless.)
        let _barrier = self.inner.note_locks.block_all().await;
        let mut store = self.inner.doc_store.lock().await;
        store.wipe_all()?;
        drop(store);
        // The canonical docs the outbox regenerates payloads from are gone,
        // so every queued intent is now stale — clear them.
        if let Err(e) = self.inner.outbox.lock().await.clear() {
            warn!(error = %e, "reset_docstore: outbox clear failed");
        }
        // SYN-B8: pending tombstone-trash retries reference now-wiped docs;
        // clear them proactively (a stale entry would self-abandon on the next
        // tick anyway — `load_or_create` yields a fresh non-deleted doc — but
        // don't leave known-stale work sitting in the set).
        if let Err(e) = self.inner.pending_trash.lock().await.clear() {
            warn!(error = %e, "reset_docstore: pending_trash clear failed");
        }
        self.inner
            .render_backoff
            .retain_only(&std::collections::HashSet::new());
        self.emit_outbox_status().await;
        info!(roost = %self.inner.roost.display(), "reset_docstore: wiped");
        Ok(())
    }

    /// N4 (audit 2026-12-12): bring every note whose remote change was
    /// committed but never reached its file (quit / crash / kill between
    /// commit and render, or a failed write) up to date on disk. Runs at
    /// start BEFORE the roost scan — so the scan never takes a stale file as
    /// the newer side and undoes a received edit on every device — and on
    /// each supervisor tick to retry failed writes. Lossless: if the file no
    /// longer holds the text it held before the change (someone edited it
    /// after the interruption), it is saved as a conflict copy first.
    ///
    /// GE-3: notes whose write keeps failing wait longer between supervisor
    /// ticks (`RenderBackoff`: 10 s → 10 min), so a lasting collision or
    /// read-only folder doesn't cost a listing and warning every 15 s. Startup
    /// has a fresh backoff map, so every pending note is tried immediately.
    /// Returns how many notes were written; `Err` if the journal can't be
    /// read (nothing is decided then — the next call retries).
    pub(super) async fn replay_pending_renders(
        &self,
    ) -> Result<usize, crate::sync::error::StoreError> {
        let pending = self.inner.doc_store.lock().await.render_pending_all()?;
        let still: std::collections::HashSet<NotePath> =
            pending.iter().map(|(note, _)| note.clone()).collect();
        self.inner.render_backoff.retain_only(&still);
        let now = Instant::now();
        let mut written = 0;
        for (note, _) in pending {
            if self.is_stopped() {
                break;
            }
            if !self.inner.render_backoff.is_due(&note, now) {
                continue;
            }
            // Same lock as every other writer of this note (SYN-I3).
            let _guard = self.inner.note_locks.lock(&note).await;
            match self.settle_pending_render_locked(&note).await {
                PendingRender::Wrote => written += 1,
                PendingRender::Settled => {}
                PendingRender::Kept => self.inner.render_backoff.failed(&note, now),
            }
        }
        if written > 0 {
            info!(
                written,
                "replay_pending_renders: wrote received changes that hadn't reached disk"
            );
        }
        Ok(written)
    }

    /// Bring ONE journalled note's file up to date with its doc. The caller
    /// holds the note's lock. Shared by the startup/tick replay and by the
    /// local-change path (a watcher or editor event on a note whose received
    /// change hasn't reached disk must not re-ingest the stale file).
    async fn settle_pending_render_locked(&self, note: &NotePath) -> PendingRender {
        // F1 backstop for every door into this settle (replay at start and on
        // each tick, a command's `settle_pending_render`, the local-change
        // arms): if the user's delete is still open for the note and a file is
        // there now, that file is the user's recreated note. Drop the intent
        // and, if the file isn't the stale text the journal expects, the entry —
        // the received change must not be written over the user's text.
        self.drop_intent_of_recreated_note(note, None).await;
        let (doc, expected_hex) = {
            let store = self.inner.doc_store.lock().await;
            // Re-check under the lock: a live adopt may have just finished it.
            let expected_hex = match store.render_expected(note) {
                Ok(Some(expected)) => expected,
                Ok(None) => return PendingRender::Settled,
                Err(e) => {
                    warn!(note = %note, error = %e, "pending render: journal unreadable — will retry");
                    return PendingRender::Kept;
                }
            };
            match store.try_exists(note) {
                Ok(true) => {}
                Ok(false) => {
                    let _ = store.render_done(note);
                    return PendingRender::Settled;
                }
                // Unknown: closing the entry would forget a received change.
                Err(e) => {
                    warn!(note = %note, error = %e, "pending render: can't tell whether the note has a doc — will retry");
                    return PendingRender::Kept;
                }
            }
            match store.load_or_create(note) {
                Ok(doc) => (doc, expected_hex),
                Err(e) => {
                    warn!(note = %note, error = %e, "pending render: can't load doc — will retry");
                    return PendingRender::Kept;
                }
            }
        };
        let mut doc = doc;
        let roost_fs = self.inner.roost_fs.as_deref();
        if doc.is_deleted().unwrap_or(false) {
            match super::peer::trash_in_roost(&self.inner.roost, roost_fs, note).await {
                Ok(removed) => {
                    if removed {
                        let _ = self.inner.events.send(SyncEvent::NoteDeleted {
                            path: note.0.clone(),
                        });
                    }
                }
                Err(e) => {
                    warn!(note = %note, error = %e, "pending render: trash failed — handing to the pending-trash retry");
                    if let Err(e) = self.inner.pending_trash.lock().await.insert(note) {
                        warn!(note = %note, error = %e, "pending render: pending_trash insert failed — will retry");
                        return PendingRender::Kept;
                    }
                }
            }
            super::peer::mark_rendered(&self.inner.doc_store, note).await;
            self.inner.render_backoff.settled(note);
            return PendingRender::Settled;
        }
        // One read decides: in step → done; holds the expected pre-change
        // text → write; holds anything else (edited after the interruption)
        // → conflict copy first, then write. See `render_received`.
        match super::peer::render_received(
            &self.inner.roost,
            roost_fs,
            note,
            &mut doc,
            Some(&expected_hex),
            Some(&self.inner.events),
            Some(self.inner.delete_intents.as_ref()),
        )
        .await
        {
            // The user deleted this note and the tombstone is not committed
            // yet: the entry stays open (its change is committed in the doc);
            // the pending delete tombstones the note, or — if the user
            // recreated the file — a later pass renders onto it.
            Ok(super::peer::RenderOutcome::DeletePending) => PendingRender::Kept,
            Ok(super::peer::RenderOutcome::Wrote) => {
                let _ = self.inner.events.send(SyncEvent::NoteWritten {
                    path: note.0.clone(),
                });
                super::peer::mark_rendered(&self.inner.doc_store, note).await;
                self.inner.render_backoff.settled(note);
                PendingRender::Wrote
            }
            Ok(super::peer::RenderOutcome::Unchanged) => {
                super::peer::mark_rendered(&self.inner.doc_store, note).await;
                self.inner.render_backoff.settled(note);
                PendingRender::Settled
            }
            Ok(super::peer::RenderOutcome::Skipped { reason }) => {
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason,
                });
                super::peer::mark_rendered(&self.inner.doc_store, note).await;
                self.inner.render_backoff.settled(note);
                PendingRender::Settled
            }
            // Still open; next tick / next start tries again.
            Ok(super::peer::RenderOutcome::Failed { .. }) | Err(_) => PendingRender::Kept,
        }
    }

    /// If a received change to `note` is still waiting for its render, settle
    /// it instead of ingesting the (stale) file, and return `true`. Caller
    /// holds the note lock. An unreadable journal also returns `true`: we
    /// can't tell whether the file is stale, so we don't ingest it now.
    async fn settle_instead_of_ingest(&self, note: &NotePath) -> bool {
        let pending = self.inner.doc_store.lock().await.render_pending(note);
        match pending {
            Ok(false) => false,
            Ok(true) => {
                debug!(note = %note, "local change on a note whose received change hasn't reached disk — writing it out instead of ingesting the stale file");
                self.settle_pending_render_locked(note).await;
                true
            }
            Err(e) => {
                warn!(note = %note, error = %e, "render journal unreadable — not ingesting this change now");
                true
            }
        }
    }

    /// SYN-B8 durable retry: re-attempt every failed tombstone-trash enrolled
    /// in `pending_trash` (by the live receive path or `mark_note_deleted`).
    /// Called on the reconnect-supervisor tick — the live-path analogue of the
    /// queue's retain-message → re-pull → re-attempt-trash. Only trashes notes
    /// STILL tombstoned in the DocStore: an explicit Restore drops the tombstone,
    /// and we then abandon the retry so a legitimately-restored file survives.
    /// Each trash runs under the note lock (SYN-I3).
    pub(super) async fn retry_pending_trashes(&self) {
        // SYN-I5: enrollment persistence can fail transiently (disk full,
        // app-private state temporarily unavailable). The store retains a
        // dirty in-memory snapshot in that case; retry it on every supervisor
        // tick so a later process exit cannot forget work after storage has
        // recovered.
        if let Err(e) = self.inner.pending_trash.lock().await.flush_pending() {
            warn!(error = %e, "retry_pending_trashes: pending intent persistence still failing");
        }
        let pending: Vec<NotePath> = {
            let set = self.inner.pending_trash.lock().await;
            if set.is_empty() {
                return;
            }
            set.snapshot()
        };
        for note in pending {
            // Hold the note lock across the tombstone check + disk trash so a
            // concurrent local save / adopt of the same note can't interleave.
            let _guard = self.inner.note_locks.lock(&note).await;
            // Three outcomes, deliberately distinguished (SYN-I5 — never drop
            // durable retry work on a *transient* error):
            //   Deleted   → still tombstoned, trash it below.
            //   Restored  → an explicit Restore dropped the tombstone (or the
            //               doc was recreated) → abandon; the file may stay.
            //   Transient → a docstore read/decode error → KEEP enrolled and
            //               retry next tick, don't abandon the delete.
            enum Check {
                Deleted,
                Restored,
                Transient,
            }
            let check = {
                let store = self.inner.doc_store.lock().await;
                match store.load_or_create(&note) {
                    // `load_or_create` yields a fresh non-deleted doc for an
                    // absent note → Restored (nothing to trash), which is right.
                    Ok(doc) => match doc.is_deleted() {
                        Ok(true) => Check::Deleted,
                        Ok(false) => Check::Restored,
                        Err(_) => Check::Transient,
                    },
                    Err(_) => Check::Transient,
                }
            };
            match check {
                Check::Restored => {
                    if let Err(e) = self.inner.pending_trash.lock().await.remove(&note) {
                        warn!(note = %note, error = %e, "retry_pending_trashes: remove (restored) failed");
                    }
                    continue;
                }
                // Keep the enrollment; a later tick re-checks once the docstore
                // read recovers.
                Check::Transient => continue,
                Check::Deleted => {}
            }
            match super::peer::trash_in_roost(
                &self.inner.roost,
                self.inner.roost_fs.as_deref(),
                &note,
            )
            .await
            {
                Ok(true) => {
                    let _ = self.inner.events.send(SyncEvent::NoteDeleted {
                        path: note.0.clone(),
                    });
                    if let Err(e) = self.inner.pending_trash.lock().await.remove(&note) {
                        warn!(note = %note, error = %e, "retry_pending_trashes: remove (trashed) failed");
                    }
                }
                // File already gone — the delete is effectively done.
                Ok(false) => {
                    if let Err(e) = self.inner.pending_trash.lock().await.remove(&note) {
                        warn!(note = %note, error = %e, "retry_pending_trashes: remove (already gone) failed");
                    }
                }
                // Still failing (roost still read-only) — keep it for next tick.
                Err(_) => {}
            }
        }
    }

    /// Same as `notify_local_write` but for a deletion. Delegates to
    /// `mark_note_deleted`, the single chokepoint that records the CRDT
    /// tombstone, fans out to live peers, and pushes to offline peers.
    ///
    /// A failed commit is not lost: it leaves an open delete intent (so
    /// recovery never restores the note) and emits `NoteSyncFailed`; the
    /// supervisor retries it. The delete commands do not use this entry: they
    /// write the intent before touching the file and call
    /// [`Self::commit_user_deletes`].
    // Public engine entry for "a delete whose file is already gone"; the
    // commands use the guarded batch entry instead, so only tests call this.
    #[allow(dead_code)]
    pub async fn notify_local_remove(&self, note_path: NotePath) {
        self.mark_note_deleted(note_path).await;
    }

    /// Record a delete as a CRDT tombstone and propagate it everywhere.
    ///
    /// Ordering matters: we write `deleted=true` into the docstore
    /// **synchronously first**, so the queue push below reads a `doc.save()`
    /// that already carries the tombstone. (The live-peer fan-out goes through
    /// each peer task's `handle_local`, but the queue path reads the docstore
    /// directly — if we queued before writing, an offline peer could receive a
    /// stale pre-delete snapshot.)
    ///
    /// The on-disk markdown is trashed by the caller FIRST (the delete command,
    /// after it saved a delete intent). This commits the tombstone only if the
    /// file is still absent under the note lock and NEVER touches the disk (see
    /// [`TombstoneOrigin::UserIntent`]). A failure is not returned from here: it
    /// leaves an open intent + a `NoteSyncFailed` event (see
    /// [`Self::commit_tombstone`], which does return it).
    #[allow(dead_code)] // reached through `notify_local_remove` (tests only)
    pub async fn mark_note_deleted(&self, note_path: NotePath) {
        let note_path = note_path.into_canonical();
        match self
            .commit_tombstone(
                note_path.clone(),
                TombstoneOrigin::UserIntent,
                Instant::now(),
            )
            .await
        {
            Ok(outcome) if outcome.settles_intent() => {
                if let Err(e) = self.inner.delete_intents.settle_idle(&[note_path]) {
                    warn!(error = %e, "mark_note_deleted: could not drop the settled delete intent");
                }
            }
            // `Skipped`: the intent (if any) stays open. `Err`: already surfaced
            // and recorded by `commit_tombstone`.
            Ok(_) | Err(_) => {}
        }
    }

    /// The ONE tombstone writer. Both entry points funnel here:
    /// [`Self::mark_note_deleted`] / the delete commands (`UserIntent`: the file
    /// was already trashed) and the watcher-inferred path (`InferredFromDisk`,
    /// via `verify_then_tombstone`).
    ///
    /// Returns what it did, or the storage error. A failure is NEVER silent:
    /// it is logged and surfaced as `NoteSyncFailed`, and for a user delete it
    /// also leaves an open delete intent so the note is not restored by
    /// `recover_missing_files` and the commit is retried (finding 2).
    ///
    /// Both origins decide "the file is absent" UNDER the per-note lock, in the
    /// same critical section as the CRDT commit (SYN-I3). A file recreated
    /// between the caller's trash / the watcher's look and this lock (editor
    /// atomic save, git checkout, the user re-creating the note) is a newer file:
    /// it is never tombstoned and never trashed. Neither origin touches the disk.
    ///
    /// An inferred tombstone is only a GUESS from "the file looked gone a moment
    /// ago", so it is also judged by the mass-missing breaker and only commits a
    /// doc that is not already deleted. A user intent is the user's own act: the
    /// breaker does not apply.
    ///
    /// `scheduled_at` is when an inferred removal was scheduled (ignored for
    /// `UserIntent`). The roost look it relies on must have started AFTER it: an
    /// older cached "allow" cannot vouch for a removal it never saw.
    pub(super) async fn commit_tombstone(
        &self,
        note_path: NotePath,
        origin: TombstoneOrigin,
        scheduled_at: Instant,
    ) -> SyncResult<TombstoneOutcome> {
        let result = self
            .commit_tombstone_raw(&note_path, origin, scheduled_at)
            .await;
        if let Err(e) = &result {
            self.leave_intent_after_failed_commit(&note_path, origin, e);
            self.announce_tombstone_failure(&note_path, e);
        }
        result
    }

    /// What a failed tombstone commit leaves behind besides the `Err`: for a
    /// user delete, an open intent (a no-op if the command already saved one).
    fn leave_intent_after_failed_commit(
        &self,
        note_path: &NotePath,
        origin: TombstoneOrigin,
        error: &crate::sync::error::SyncError,
    ) {
        warn!(note = %note_path, error = %error, ?origin, "tombstone commit failed");
        if origin == TombstoneOrigin::UserIntent {
            if let Err(e) = self.inner.delete_intents.record(note_path) {
                warn!(note = %note_path, error = %e, "could not save a delete intent after a failed tombstone commit — a restart before the retry may restore this note");
            }
        }
    }

    /// Tell the UI one deleted note could not be recorded for sync (yet).
    pub(super) fn announce_tombstone_failure(
        &self,
        note_path: &NotePath,
        error: &crate::sync::error::SyncError,
    ) {
        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
            path: note_path.0.clone(),
            reason: format!(
                "this deleted note could not be recorded for sync yet; Corvux keeps retrying: {error}"
            ),
        });
    }

    /// The tombstone commit itself. No side effects on failure: the callers
    /// ([`Self::commit_tombstone`] and the batch entries) decide what a failure
    /// leaves behind.
    pub(super) async fn commit_tombstone_raw(
        &self,
        note_path: &NotePath,
        origin: TombstoneOrigin,
        scheduled_at: Instant,
    ) -> SyncResult<TombstoneOutcome> {
        // F3: decided, locked and committed by the canonical note identity.
        let canonical = note_path.clone().into_canonical();
        let note_path = &canonical;
        // Same roost-switch guard as `apply_local_change` (L-6): a delete
        // dequeued just before a roost switch could otherwise write a tombstone
        // into the OLD roost's DocStore after the new engine is up. Bail if the
        // engine has been stopped.
        if self.is_stopped() {
            return Ok(TombstoneOutcome::Skipped);
        }
        // An INFERRED delete is judged against the whole roost first (BEFORE the
        // note lock: the look walks the roost): a missing/empty/unreadable root or
        // a mass vanish is an unmounted drive or a cloud eviction, never a user
        // deleting hundreds of notes at once. See `removal_guard`.
        if origin == TombstoneOrigin::InferredFromDisk {
            let verdict = self.removal_verdict(scheduled_at).await;
            if !verdict.is_allow() {
                warn!(
                    note = %note_path,
                    ?verdict,
                    "inferred removal suppressed: the roost looks unavailable or mass-emptied — no tombstone written"
                );
                return Ok(TombstoneOutcome::Skipped);
            }
        }
        // Decide, commit and (never) touch the disk as ONE guarded unit
        // (commit+disk atomicity — see `note_locks`). Only a NEWLY committed
        // tombstone reaches the fan-out below: on the desktop double-fire (IPC +
        // watcher both reach here) the second pass returns `AlreadyDeleted`.
        {
            let _note_guard = self.inner.note_locks.lock(note_path).await;
            // Existence is decided UNDER the lock — never on a pre-lock check
            // (that is the recreate race). An unreadable probe means "don't know",
            // and we never delete on doubt.
            match self.note_exists_on_disk(note_path).await {
                Ok(false) => {}
                Ok(true) if origin == TombstoneOrigin::UserIntent => {
                    info!(
                        note = %note_path,
                        "delete intent: a file exists at this path now (recreated, or the delete never happened) — keeping the newer file, no tombstone"
                    );
                    // F1: the newer file is the user's; a received change still
                    // journalled for the deleted text must not be written over it
                    // (at startup this runs before the render replay).
                    self.release_journal_for_users_file(note_path, None).await;
                    return Ok(TombstoneOutcome::NewerFileKept);
                }
                Ok(true) => {
                    info!(
                        note = %note_path,
                        "inferred removal not confirmed — file present under the note lock; skipping tombstone (transient FS event, not a real delete)"
                    );
                    return Ok(TombstoneOutcome::Skipped);
                }
                // A user delete that cannot tell stays open and is retried; an
                // inferred one just skips (fail-safe).
                Err(e) if origin == TombstoneOrigin::UserIntent => return Err(e),
                Err(e) => {
                    warn!(
                        note = %note_path,
                        error = %e,
                        "inferred removal: existence check failed — skipping tombstone (fail-safe: never delete on uncertainty)"
                    );
                    return Ok(TombstoneOutcome::Skipped);
                }
            }
            // 1. Persist the tombstone.
            {
                let store = self.inner.doc_store.lock().await;
                // A note this device never held has nothing to delete.
                // `load_or_create` would make a fresh doc for the path, and the
                // tombstone written into it would be pushed to every peer as a
                // delete of THEIR note with that name (a note created and removed
                // before the first ingest, a folder delete on Android where
                // notes were never seeded, an inferred removal of an unseeded
                // file). Decided under the note lock, with the store lock held.
                // An unknown answer is an `Err` (F6): never "nothing to delete",
                // which would settle the user's intent with no tombstone.
                if !store.try_exists(note_path)? {
                    if origin == TombstoneOrigin::InferredFromDisk {
                        self.inner.disk_seen.forget(note_path);
                    }
                    debug!(
                        note = %note_path,
                        ?origin,
                        "tombstone: this device never held the note — nothing to delete, no tombstone written"
                    );
                    return Ok(TombstoneOutcome::NothingToDelete);
                }
                let mut doc = store.load_or_create(note_path)?;
                if doc.is_deleted()? {
                    // Inferred removal of an already-deleted note: nothing to do
                    // (the file is absent, verified above).
                    if origin == TombstoneOrigin::InferredFromDisk {
                        self.inner.disk_seen.forget(note_path);
                    }
                    // The file is absent under the note lock and the doc is
                    // already tombstoned: close any lingering render-journal
                    // entry (e.g. a remote tombstone committed before a crash)
                    // so a later replay cannot trash a newly recreated file.
                    if let Err(e) = store.render_done(note_path) {
                        warn!(note = %note_path, error = %e, "tombstone: couldn't close the note's render-journal entry");
                    }
                    self.inner.render_backoff.settled(note_path);
                    // Already tombstoned (double-fire). Skip the redundant CRDT
                    // op — writing a second tombstone would clobber `deleted_at`.
                    return Ok(TombstoneOutcome::AlreadyDeleted);
                }
                // Rule 3 of the breaker, enforced ATOMICALLY at the commit: the
                // roost look is a snapshot and may be stale by now, so the
                // rolling count of inferred tombstones has the last word.
                // Reserved only here, once the file is confirmed absent under
                // the lock, so every reservation is a real commit.
                let reserved = origin == TombstoneOrigin::InferredFromDisk;
                if reserved {
                    if let Err(recent) = self.inner.removal_guard.reserve(Instant::now()) {
                        self.announce_removal_suppressed(RemovalVerdict::RateLimited { recent });
                        return Ok(TombstoneOutcome::Skipped);
                    }
                    if let Err(verdict) = self
                        .inner
                        .removal_guard
                        .reserve_daily(&self.inner.state_dir, super::util::now_millis())
                    {
                        self.inner.removal_guard.release();
                        self.announce_removal_suppressed(verdict);
                        return Ok(TombstoneOutcome::Skipped);
                    }
                }
                let committed = doc
                    .mark_deleted(super::util::now_millis())
                    .and_then(|()| Ok(store.save_authored(note_path, &mut doc)?));
                if let Err(e) = committed {
                    if reserved {
                        self.inner.removal_guard.release();
                    }
                    return Err(e);
                }
                // The file is gone and the doc now says so: nothing is waiting
                // to be rendered. A journal entry left by a change received
                // between the trash and this commit (its renderer refused to
                // recreate the file) would otherwise be "settled" later, on a
                // tombstoned doc, by trashing whatever the user wrote here.
                if let Err(e) = store.render_done(note_path) {
                    warn!(note = %note_path, error = %e, "tombstone: couldn't close the note's render-journal entry");
                }
                self.inner.render_backoff.settled(note_path);
            }
            // The note now has a tombstone; it needs no "was on disk" evidence
            // any more (a later recreation is re-marked by the scan/watcher).
            self.inner.disk_seen.forget(note_path);
            // 2. The disk is NOT touched. Absence was verified a few lines up,
            //    under this same guard, so there is nothing to reconcile — and
            //    nothing the user could have written since may be trashed.
            if origin == TombstoneOrigin::InferredFromDisk {
                // IP-12: an INFERRED delete (external removal while sync is on)
                // is the one delete no other component announces: the index
                // watcher goes inert while sync runs, so nothing else would tell
                // the graph / search / edit history the note is gone. Emit
                // `NoteDeleted` once, here, under the same lock as the commit
                // (a second inference returns `AlreadyDeleted` earlier still).
                // The frontend re-probes the file before it purges.
                let _ = self.inner.events.send(SyncEvent::NoteDeleted {
                    path: note_path.0.clone(),
                });
            }
        }

        // 3. Fan out to live peers. A peer task never writes: its `handle_local`
        //    only marks the note dirty (the tombstone is already committed
        //    above), so the tombstone propagates via the normal Automerge sync
        //    path.
        let change = LocalChange::Removed {
            path: note_path.clone(),
        };
        let peers: Vec<PeerHandle> = self
            .inner
            .peers
            .read()
            .await
            .values()
            .map(clone_handle)
            .collect();
        for handle in peers {
            if let Err(e) = handle.send_local(change.clone()) {
                debug!(
                    peer = %handle.device_id,
                    error = %e,
                    "mark_note_deleted: peer channel closed/full, queueing for retry"
                );
                // Live-drop coverage for deletes — mirror the write path.
                // The docstore tombstone is already written (step 1), so the
                // regenerated FullDoc carries `deleted=true`.
                self.enqueue_outbox_for_peer(handle.device_id, note_path.clone())
                    .await;
                self.record_live_pending(handle.device_id, note_path.clone())
                    .await;
            }
        }

        // 3. Push to offline peers via the queue. The FullDoc snapshot now
        //    carries `deleted=true`, so an offline peer learns of the delete
        //    on its next pull — no separate delete protocol needed.
        self.queue_push_to_offline_peers(note_path.clone()).await;
        Ok(TombstoneOutcome::Committed)
    }

    /// Clear a note's tombstone (the inverse of `mark_note_deleted`). This is
    /// the sync-side of "undo a delete": `revert_edit` writes the content back
    /// to disk, but unless we also clear `deleted=true` here, the next
    /// `reconcile_doc_to_roost` would re-trash the file and the restore would
    /// never reach peers.
    ///
    /// Returns immediately if the note isn't actually tombstoned, so callers
    /// can invoke it unconditionally after any revert. Live-peer propagation
    /// rides the watcher's subsequent `Modified` event (the same path a normal
    /// edit-revert uses) — by then the docstore flag is already cleared, so
    /// `handle_local` propagates `deleted=false`. We still push to offline
    /// peers here so the cleared flag reaches them via the queue's FullDoc.
    pub async fn restore_note(&self, note_path: NotePath) {
        let note_path = note_path.into_canonical();
        {
            let _note_guard = self.inner.note_locks.lock(&note_path).await;
            let store = self.inner.doc_store.lock().await;
            let mut doc = match store.load_or_create(&note_path) {
                Ok(d) => d,
                Err(e) => {
                    warn!(note = %note_path, error = %e, "restore_note: load_or_create failed");
                    return;
                }
            };
            match doc.is_deleted() {
                Ok(true) => {}
                // Not deleted (or unreadable flag) → nothing to restore.
                Ok(false) => return,
                Err(e) => {
                    warn!(note = %note_path, error = %e, "restore_note: is_deleted check failed");
                    return;
                }
            }
            if let Err(e) = doc.restore() {
                warn!(note = %note_path, error = %e, "restore_note: restore failed");
                return;
            }
            if let Err(e) = store.save_authored(&note_path, &mut doc) {
                warn!(note = %note_path, error = %e, "restore_note: docstore save failed");
                return;
            }
            // Capture the restored text before dropping the store lock, so the
            // disk reconcile below runs under the note guard but off the store
            // lock. A tombstone preserves the doc's text, so this equals the
            // pre-delete content the IPC's `write_atomic` already wrote.
            let restored_text = match doc.render() {
                Ok(t) => t,
                Err(e) => {
                    // Committed the restore; a later scan/recover renders disk.
                    warn!(note = %note_path, error = %e, "restore_note: render failed (restore committed; disk left for recover)");
                    return;
                }
            };
            drop(store);
            // Reconcile disk under the SAME guard: write the restored content
            // back so a concurrent adopt that trashed the file (between the
            // IPC's `write_atomic` and here) can't leave disk empty while the
            // doc says restored. Idempotent with the IPC write (same bytes).
            if let Err(e) = self.write_recovered_note(&note_path, &restored_text).await {
                warn!(note = %note_path, error = %e, "restore_note: disk reconcile-write failed (restore committed; a later scan re-renders)");
            }
        }
        // The cleared flag reaches offline peers via the queue FullDoc.
        self.queue_push_to_offline_peers(note_path).await;
    }

    /// Reap tombstones older than [`TOMBSTONE_RETENTION_SECS`]. Run once per
    /// startup — slow accumulation doesn't warrant a perpetual timer.
    ///
    /// Retention is deliberately **decoupled from the queue's 30-day TTL**.
    /// The queue TTL bounds *server storage*; tombstone retention bounds *how
    /// long a device can be offline and still learn of a delete on reconnect*.
    /// While a tombstone is retained, a returning peer converges correctly:
    /// we still advertise the note in our `NoteList`, and the shared Automerge
    /// history carries the delete op, so the peer's live copy merges to
    /// deleted. Resurrection only becomes possible once we reap and forget the
    /// note entirely (the peer then re-introduces its stale live copy via
    /// FullDoc adoption). 180 days covers a phone left in a drawer for ~6
    /// months; a device offline longer than that should be re-paired.
    /// See `docs/decisions/tombstone-retention.md`.
    pub async fn reap_old_tombstones(&self) {
        let retention_ms = TOMBSTONE_RETENTION_SECS * 1000;
        let now = super::util::now_millis();
        let cutoff = now.saturating_sub(retention_ms);
        let store = self.inner.doc_store.lock().await;
        match store.gc_tombstones(now, cutoff) {
            Ok(0) => {}
            Ok(n) => info!(
                reaped = n,
                "reap_old_tombstones: GC'd expired note tombstones"
            ),
            Err(e) => warn!(error = %e, "reap_old_tombstones: GC sweep failed"),
        }
    }
}

#[cfg(test)]
mod first_ingest_tests {
    use super::*;
    use crate::sync::store::doc_store::DocStore;

    fn store(dir: &std::path::Path, n: u8) -> DocStore {
        let s = DocStore::new(dir.to_path_buf(), DeviceId([n; 16]));
        s.init().unwrap();
        s
    }

    /// N3b: the same new file ingested on two devices (iCloud also syncing
    /// the roost) must merge to ONE text object — both devices keep the text,
    /// and a later edit on either side shows up on both.
    #[test]
    fn same_new_file_on_two_devices_merges_to_one_text_object() {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (store(da.path(), 1), store(db.path(), 2));
        let path = NotePath("Daily/2026-12-12.md".into());
        let body = "# 12 Dec\n\n- [ ] call the bank";
        for s in [&a, &b] {
            let (mut doc, created) = load_or_seed(s, &path, body).unwrap();
            assert!(created);
            assert!(
                !doc.apply_markdown(body).unwrap(),
                "seed already holds the text"
            );
            s.save(&path, &mut doc).unwrap();
        }
        let mut doc_a = a.load_or_create(&path).unwrap();
        let mut doc_b = b.load_or_create(&path).unwrap();
        assert!(
            !doc_a.merge(&mut doc_b).unwrap(),
            "identical seeds: merge is a no-op"
        );
        // Control — the old first ingest: per-device actors build two
        // independent histories (two text objects) for the very same text.
        let mut x = NoteDoc::new(DeviceId([1; 16])).unwrap();
        let mut y = NoteDoc::new(DeviceId([2; 16])).unwrap();
        x.apply_markdown(body).unwrap();
        y.apply_markdown(body).unwrap();
        assert!(
            x.merge(&mut y).unwrap(),
            "per-device first ingest diverges even for identical text"
        );
        // An edit on B must be what A renders after merging — not hidden
        // behind a second text object.
        doc_b
            .apply_markdown("# 12 Dec\n\n- [x] call the bank")
            .unwrap();
        doc_a.merge(&mut doc_b).unwrap();
        assert_eq!(doc_a.render().unwrap(), "# 12 Dec\n\n- [x] call the bank");
    }

    #[test]
    fn an_existing_note_is_loaded_not_reseeded() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path(), 1);
        let path = NotePath("n.md".into());
        let (mut doc, _) = load_or_seed(&s, &path, "v1").unwrap();
        s.save(&path, &mut doc).unwrap();
        let (doc, created) = load_or_seed(&s, &path, "v2").unwrap();
        assert!(!created);
        assert_eq!(doc.render().unwrap(), "v1");
    }
}

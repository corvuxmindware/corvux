//! Queue (store-and-forward) operations on `SyncEngine`.
//!
//! Owns the lifecycle of the optional `QueueClient` plus the push/pull
//! plumbing that mirrors a `FullDoc` payload through the queue server
//! when a peer is currently offline. Split off `engine.rs` to keep the
//! orchestrator file focused on lifecycle and direct peer wiring.
//!
//! The queue is **opt-in** — `set_queue_client(None)` is the strict
//! P2P-only mode and every method here no-ops in that state.

use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, info, warn};

use crate::sync::crdt::NoteDoc;
use crate::sync::crypto::envelope::EnvelopeCipher;
use crate::sync::error::{SyncError, SyncResult};
use crate::sync::identity::{DeviceId, Identity};
use crate::sync::protocol::NotePath;
use crate::sync::queue::client::{QueueClient, QueueClientError};
use crate::sync::queue::protocol::{
    MailboxFilter, MessageIdBytes, PushExt, QueueErrorCode, QueuePayload,
};
use crate::sync::store::peer_store::{OtherRoostPeers, QueueRoute};

use super::engine::SyncEngine;
use super::peer::ConflictBackup;
use super::state::SyncEvent;

/// How often the periodic queue puller runs while a `QueueClient` is
/// installed. 5 minutes balances "user notices new messages soon enough"
/// against "we're not hammering a beta-tier service".
const QUEUE_PULL_INTERVAL: Duration = Duration::from_secs(300);

/// Domain tag prefixing the store-and-forward queue envelope AAD (M-2).
/// Distinct from the live-transport AAD so the two contexts can't be confused.
const QUEUE_ENV_AAD_TAG: &[u8] = b"corvux-queue-env-v3";

/// What one upload attempt came to (see `SyncEngine::try_queue_push`).
enum PushAttempt {
    /// The queue accepted it (or there was nothing to deliver).
    Delivered,
    /// Failed or not deliverable now; the outbox backs off and retries.
    NotDelivered,
    /// The queue refused it: it already holds a newer revision of ours for
    /// this note (`held`).
    Stale { held: u64 },
}

/// One end of a queue envelope: the device (iroh NodeId) and the roost it
/// was syncing (its `vault-id.bin`). Bundled so a call site can't pair one
/// side's NodeId with the other side's roost id.
#[derive(Clone, Copy)]
struct QueueEnd<'a> {
    node: &'a [u8; 32],
    vault: &'a [u8; 16],
}

/// Build the AAD for a queue envelope: domain tag ‖ sender NodeId ‖ recipient
/// NodeId ‖ sender roost id ‖ recipient roost id ‖ protocol version.
///
/// - SYN-M7 (direction): the per-pair queue key is the SAME in both directions,
///   so a constant AAD (`-v1`) let a hostile relay REFLECT a frame A queued for
///   B back into A's inbox as if from B. Binding sender→recipient makes an A→B
///   frame fail to open as B→A.
/// - SYN-I11 (roost): the queue addresses a DEVICE, but a device can sync
///   several roosts. Without the roost ids, a frame A's Work roost queued for B
///   could be opened by B's Personal roost (same device pair; the per-pair keys
///   can coincide for pairings migrated from the old device-scoped keychain)
///   and written into the wrong roost. With them, a wrong-roost pull fails the
///   AEAD tag and is never applied.
///
/// Each tag bump (`-v2` M7, `-v3` SYN-I11) is a deliberate clean break: an
/// in-flight pre-upgrade frame no longer decrypts and is reaped as unrecoverable
/// (M-8) — harmless, since the live path re-exchanges that change on reconnect.
fn queue_env_aad(sender: QueueEnd, recipient: QueueEnd) -> Vec<u8> {
    let mut aad = Vec::with_capacity(QUEUE_ENV_AAD_TAG.len() + 32 + 32 + 16 + 16 + 2);
    aad.extend_from_slice(QUEUE_ENV_AAD_TAG);
    aad.extend_from_slice(sender.node);
    aad.extend_from_slice(recipient.node);
    aad.extend_from_slice(sender.vault);
    aad.extend_from_slice(recipient.vault);
    aad.extend_from_slice(&crate::sync::queue::protocol::QUEUE_PROTOCOL_VERSION.to_le_bytes());
    aad
}

/// F6: how long a frame this roost cannot open is kept in case ANOTHER roost on
/// this device can (by the queue's own `queued_at`). A frame that is still
/// unclaimed after this is not going to be: the other roost has not opened in a
/// week, and its sender still holds the change (the live path re-exchanges it).
/// Measured against the client clock, so a clock far ahead of the server's
/// shortens it (bounded loss of an offline delivery, never of data).
const FOREIGN_FRAME_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// F6: the most such frames one roost keeps at once. Beyond this the OLDEST are
/// deleted, so frames meant for another roost can never fill the manifest (it
/// lists at most `MAX_MANIFEST_ENTRIES` oldest-first) and starve the messages
/// behind them, and a pull never grows without limit.
///
/// ACCEPTED LIMIT (audit F6-2, throughput only, nothing is lost): the kept
/// frames stay on the server, so they keep occupying manifest slots on every
/// pass (up to 256 of the 512 the manifest lists, oldest first). Garbage that is
/// KEPT instead of deleted at once — an unopenable frame from a PAIRED sender
/// (`CannotOpen`), or any stranger's frame while a sibling roost's peer registry
/// is unreadable (`SenderOfAnotherRoost`) — is only trimmed back to this bound
/// each pass. So such a flood is cleared at about 256 frames per pass, where
/// garbage that is deleted at once (a stranger with every registry readable,
/// `NotAFrame`, `Malformed`) goes at about 512. A real message behind the flood
/// is delivered by a later pull (the next drain pass, the 5-minute puller or
/// "Sync now"), never lost.
const FOREIGN_FRAMES_KEPT_MAX: usize = 256;

/// Why this roost could not apply a queued frame. Only the two kinds that
/// might be another roost's (`SenderOfAnotherRoost`, `CannotOpen`) are ever
/// kept; see [`should_delete_unprocessable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unprocessable {
    /// Shorter than nonce + tag: nobody's frame. Garbage.
    NotAFrame,
    /// No queue route for the sender in this roost, and the sender is paired
    /// in no other roost on this install either. Garbage (M-8).
    StrangerSender,
    /// No queue route for the sender here, but the sender is (or, because
    /// another roost's peer registry was unreadable, may be) paired in another
    /// roost on this install: that roost's frame, not ours.
    SenderOfAnotherRoost,
    /// A known sender's frame did not open under this roost's key and AAD:
    /// sealed for another roost (a different key or roost id), tampered, or
    /// sealed under an older AAD tag. The AEAD cannot say which, so it is kept
    /// like a frame of another roost (bounded).
    CannotOpen,
    /// It opened (so it IS this roost's) but is malformed or fails the write
    /// policy. Garbage; never another roost's.
    Malformed,
}

impl Unprocessable {
    /// Could this frame be deliverable by another roost on this device?
    fn may_belong_to_another_roost(self) -> bool {
        matches!(self, Self::SenderOfAnotherRoost | Self::CannotOpen)
    }
}

/// One frame a pull pass could not apply, waiting for the one decision.
#[derive(Debug, Clone, Copy)]
struct Unprocessed {
    id: MessageIdBytes,
    queued_at: u64,
    why: Unprocessable,
}

/// The frames this roost found it cannot apply and KEPT (they may be another
/// roost's), so a pull does not download them again. In memory only: a restart
/// downloads each once more. Bounded by one manifest (`begin_held_pass` prunes
/// it to the ids the server still lists).
#[derive(Debug, Default)]
pub(super) struct HeldFrames {
    /// The mailbox filter (`MailboxFilter::header_value`) the verdicts were made
    /// under; a different one empties the memo.
    scope: Option<String>,
    frames: std::collections::HashMap<MessageIdBytes, Unprocessable>,
}

/// F6: THE rule for a queued frame this roost could not apply. Every deletion
/// of such a frame goes through here (`settle_unprocessed`), so the rule cannot
/// be bypassed from one more call site.
///
/// The queue addresses a DEVICE, and a device can sync several roosts with the
/// same peer, so a frame this roost cannot open may be another roost's offline
/// delivery. Deleting it (the old behaviour) lost that delivery for good.
///
/// - Garbage (nobody's frame, or a frame that opened and is malformed) is
///   deleted at once, as before, so it can't clog the FIFO head (M-8).
/// - A frame another roost might open is KEPT, except when it is older than
///   [`FOREIGN_FRAME_MAX_AGE_SECS`], or this roost already holds more than
///   [`FOREIGN_FRAMES_KEPT_MAX`] of them and this is one of the oldest
///   surplus (`rank` counts oldest-first among the `held` such frames).
fn should_delete_unprocessable(
    why: Unprocessable,
    queued_at: u64,
    now: u64,
    rank: usize,
    held: usize,
) -> bool {
    if !why.may_belong_to_another_roost() {
        return true;
    }
    if now.saturating_sub(queued_at) > FOREIGN_FRAME_MAX_AGE_SECS {
        return true;
    }
    held > FOREIGN_FRAMES_KEPT_MAX && rank < held - FOREIGN_FRAMES_KEPT_MAX
}

/// Settle every frame a pull pass could not apply: delete what
/// [`should_delete_unprocessable`] says, remember (in `held`) the rest so the
/// next pull does not download them again. The ONLY place such a frame is
/// deleted. A failed delete is not an error: the frame is simply listed again.
async fn settle_unprocessed(
    client: &QueueClient,
    filter: &MailboxFilter,
    held: &std::sync::Mutex<HeldFrames>,
    items: &[Unprocessed],
    now: u64,
) {
    // Rank the keepable frames oldest-first. `items` is in manifest order,
    // which is the server's FIFO order, and the sort is stable, so frames
    // queued in the same second keep that order.
    let mut keepable: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].why.may_belong_to_another_roost())
        .collect();
    keepable.sort_by_key(|&i| items[i].queued_at);
    let total = keepable.len();
    let mut rank = vec![0usize; items.len()];
    for (r, &i) in keepable.iter().enumerate() {
        rank[i] = r;
    }
    for (i, item) in items.iter().enumerate() {
        if should_delete_unprocessable(item.why, item.queued_at, now, rank[i], total) {
            if let Err(e) = client.delete_in(item.id, filter).await {
                debug!(error = %e, "queue: deleting an unprocessable frame failed (it is listed again next pull)");
            }
            held.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .frames
                .remove(&item.id);
        } else {
            held.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .frames
                .insert(item.id, item.why);
        }
    }
}

impl SyncEngine {
    /// Install (or remove) the store-and-forward queue client. When
    /// `Some`, spins up a background puller that runs every
    /// `QUEUE_PULL_INTERVAL`; when `None`, aborts the puller (if any) and
    /// drops the client. Calling with the same value back-to-back is
    /// safe — the prior puller is always aborted first.
    ///
    /// The puller task is detached (no JoinHandle exposed outside the
    /// engine) and self-exits as soon as the client is set back to
    /// `None`, so callers don't need to thread cancellation through.
    pub async fn set_queue_client(&self, client: Option<Arc<QueueClient>>) {
        // SYN-B6: serialize against stop(). A stopped engine must not install a
        // puller/drainer; `set_queue_client(None)` on a stopped engine is a
        // harmless no-op (stop() already cleared the client + tasks).
        let _life = self.inner.lifecycle.lock().await;
        if self.is_stopped() {
            return;
        }
        // Abort any prior puller/drainer before swapping the client,
        // otherwise an old task could fire one last call against a stale
        // client.
        if let Some(task) = self.inner.queue_pull_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.inner.outbox_drain_task.lock().await.take() {
            task.abort();
        }
        *self.inner.queue_client.write().await = client.clone();
        if client.is_some() {
            let engine = self.clone();
            // SYN-I4: tracked + cancel-aware. Periodic queue puller — breaks on
            // cancel so `stop()` drains it; stored handle backs it up.
            let task = self.spawn_tracked(move |token| async move {
                if let Err(e) = engine.try_queue_pull_all().await {
                    tracing::warn!(error = %e, "queue startup pull failed");
                }
                let mut interval = tokio::time::interval(QUEUE_PULL_INTERVAL);
                interval.tick().await; // drop the immediate first tick
                loop {
                    tokio::select! {
                        _ = token.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    // If the client was removed between ticks, exit.
                    if engine.inner.queue_client.read().await.is_none() {
                        return;
                    }
                    if let Err(e) = engine.try_queue_pull_all().await {
                        tracing::warn!(error = %e, "queue periodic pull failed");
                    }
                }
            });
            *self.inner.queue_pull_task.lock().await = Some(task);

            // Outbox drainer: flush anything left from a previous run first
            // (startup drain), then re-attempt due entries on a tighter
            // cadence than the puller.
            let engine = self.clone();
            // SYN-I4: tracked + cancel-aware (twin of the queue puller).
            let drain_task = self.spawn_tracked(move |token| async move {
                engine.drain_outbox().await;
                let mut interval = tokio::time::interval(super::outbox::OUTBOX_DRAIN_INTERVAL);
                interval.tick().await; // drop the immediate first tick
                loop {
                    tokio::select! {
                        _ = token.cancelled() => return,
                        _ = interval.tick() => {}
                    }
                    if engine.inner.queue_client.read().await.is_none() {
                        return;
                    }
                    engine.drain_outbox().await;
                }
            });
            *self.inner.outbox_drain_task.lock().await = Some(drain_task);
        }
    }

    /// True iff a `QueueClient` is currently installed.
    pub async fn queue_client_active(&self) -> bool {
        self.inner.queue_client.read().await.is_some()
    }

    /// Shared `Arc<Identity>` — needed by `QueueClient::new`. Cheap
    /// clone (already an Arc internally).
    pub fn identity_arc(&self) -> Arc<Identity> {
        self.inner.identity.clone()
    }

    /// Encrypt the local Automerge save for `note` with the per-pair
    /// queue key for `peer_device` and push it to the configured queue.
    /// Skips silently if no queue client is installed, the peer has no
    /// persisted queue key, or the peer has no NodeId (TLS-only pair).
    ///
    /// Intended call site: anywhere a local change has been written to
    /// the docstore for a peer that's currently *disconnected*. The
    /// queue server de-dupes by `(sender, recipient, dedup_key)` so
    /// rapid edits to one note collapse to a single pending entry per
    /// recipient.
    ///
    /// F5: uploads are ordered. Each carries a persisted, strictly increasing
    /// revision (`OutboxStore::next_revision`) in the `x-corvux-rev` header, so
    /// a queue server that understands it refuses an older upload that lands
    /// after a newer one (a timed-out request can still reach the server late).
    /// Callers must go through `attempt_outbox_delivery`, which also allows only
    /// one upload per `(peer, note)` at a time.
    pub async fn try_queue_push(&self, peer_device: DeviceId, note: NotePath) -> SyncResult<bool> {
        match self
            .queue_push_attempt(peer_device, note.clone(), 0)
            .await?
        {
            PushAttempt::Delivered => Ok(true),
            PushAttempt::NotDelivered => Ok(false),
            // The server holds a NEWER revision of ours for this key. We are
            // the only uploader for it (one claim per key), so every revision
            // we handed out this run is older than what we send now: the held
            // row can only come from a previous run whose revisions we lost
            // (reinstall, or a clock that ran ahead and a lost high-water
            // mark). Raise our counter above it and send ONE more time; the
            // retry re-reads the doc, so it carries at least what this
            // attempt did. A second refusal is a failure like any other
            // (backoff and retry).
            //
            // F5-1: `held` is the queue server's word, and the server is not
            // ours. A value no clock could have produced (a hostile or buggy
            // server answering `u64::MAX`) is NOT believed: raising our counter
            // to it would be persisted in `outbox.bin`, and every later
            // revision of this roost would then sit at or above it (equal at
            // the very top, which the server reads as "replace"), surviving
            // restarts and a server switch. So it is treated as a failed push:
            // nothing is raised or persisted, the outbox backs off and tries
            // again later (one request per attempt, so no loop). A real
            // `held` stays within a year of the clock, see
            // `outbox_store::revision_is_plausible`.
            PushAttempt::Stale { held }
                if !crate::sync::store::outbox_store::revision_is_plausible(
                    super::util::now_millis(),
                    held,
                ) =>
            {
                warn!(
                    "try_queue_push: queue answered StaleRevision with an implausible revision — ignoring it (backing off)"
                );
                Ok(false)
            }
            PushAttempt::Stale { held } => {
                warn!(
                    held,
                    "try_queue_push: queue holds a newer revision than ours — raising ours and retrying once"
                );
                Ok(matches!(
                    self.queue_push_attempt(peer_device, note, held).await?,
                    PushAttempt::Delivered
                ))
            }
        }
    }

    /// One upload attempt. `revision_floor` is a revision the server already
    /// holds for this key (0 = none known): ours is made strictly larger.
    async fn queue_push_attempt(
        &self,
        peer_device: DeviceId,
        note: NotePath,
        revision_floor: u64,
    ) -> SyncResult<PushAttempt> {
        let client = match self.inner.queue_client.read().await.clone() {
            Some(c) => c,
            None => return Ok(PushAttempt::NotDelivered),
        };

        // Pick up the persisted recipient address, per-pair key, and the
        // recipient's pinned roost id. No pinned roost id (a pairing that hasn't
        // reconnected since AUDIT-015) → not queue-addressable; the outbox keeps
        // the intent and the live path syncs it on the next connect.
        let route = {
            let store = self.inner.peer_store.lock().await;
            match store.get(peer_device).and_then(|r| r.queue_route()) {
                Some(route) => route,
                None => return Ok(PushAttempt::NotDelivered),
            }
        };
        let (recipient_node_id, pair_key) = (route.node_id, route.pair_key);

        // Compute the FullDoc save for this note.
        let doc_save = {
            let store = self.inner.doc_store.lock().await;
            // Never push a fabricated doc (N3's queue twin): a note that left
            // the store (conflict/corruption recovery) has nothing to deliver;
            // `load_or_create` would mint an empty doc with its own text
            // object and ship that. Report it delivered so the intent clears.
            // F6: an unknown answer is an error (the push is retried), never
            // "delivered": that clears the intent for a copy that was not sent.
            if !store.try_exists(&note)? {
                return Ok(PushAttempt::Delivered);
            }
            let mut doc = store.load_or_create(&note)?;
            doc.save()
        };

        // F5: this upload's revision, persisted before it is used (if that fails
        // nothing is sent and the caller backs off). Taken AFTER the doc is read
        // on purpose: a note that has left the store costs no revision and no
        // disk write. Same-key uploads never overlap (one `PushClaim` per key,
        // see `outbox.rs`), so a later upload always has a later read AND a
        // larger revision; the revision only has to order a late-arriving older
        // request against a newer one.
        let revision = self
            .inner
            .outbox
            .lock()
            .await
            .next_revision(super::util::now_millis(), revision_floor)?;

        let plaintext = crate::sync::queue::protocol::encode(&QueuePayload {
            path: note.0.clone(),
            doc_save,
        })
        .map_err(|e| SyncError::Io(std::io::Error::other(e)))?;

        // Encrypt with the per-pair queue key. Wire shape: nonce(24) || ciphertext.
        // AUDIT-048: `pair_key` is bytes persisted from the original
        // `derive_subkey(session, b"corvux-queue-pair-v1")` call at
        // handshake time (peer.rs:169). Re-wrap via the audited escape
        // hatch so the type system still enforces domain separation at
        // the cipher boundary.
        let cipher = EnvelopeCipher::from_raw_key(
            crate::sync::crypto::pairing::DomainSeparatedKey::from_derived_bytes(*pair_key),
        );
        // M-2 + SYN-M7 + SYN-I11: directional, roost-bound AAD (sender = us +
        // our roost, recipient = peer + the roost we pinned for it) so a queue
        // frame can't be opened as a live-transport frame, reflected back to us,
        // or opened by a different roost on the recipient device.
        let sender_node_id = self.inner.identity.verifying_key().to_bytes();
        let aad = queue_env_aad(
            QueueEnd {
                node: &sender_node_id,
                vault: &self.inner.vault_id,
            },
            QueueEnd {
                node: &recipient_node_id,
                vault: &route.peer_vault_id,
            },
        );
        let sealed = cipher.seal(&plaintext, &aad)?;
        let mut combined = Vec::with_capacity(24 + sealed.ciphertext.len());
        combined.extend_from_slice(&sealed.nonce);
        combined.extend_from_slice(&sealed.ciphertext);

        // AUDIT-001: dedup-key is HMAC(pair_key, "queue-dedup-v1" || path).
        // The server still dedups (same sender + recipient + path → same
        // tag → collapse), but it never sees the cleartext path. Locked
        // Decision #6 floor: vendor never sees plaintext, even in metadata.
        // 16-byte truncation is plenty: collision space dwarfs any
        // realistic per-peer queue depth.
        let dedup_key = crate::sync::queue::dedup_tag(&pair_key, &note.0);

        let ext = PushExt {
            revision: Some(revision),
            // F6: the mailbox of THIS roost pairing (our roost -> the roost we
            // pinned for the peer). The recipient roost asks for exactly this
            // tag, so another roost on the same device never even lists it.
            // Routing metadata only: the AAD above is what binds the roosts.
            mailbox: Some(crate::sync::queue::mailbox_tag(
                &pair_key,
                &sender_node_id,
                &self.inner.vault_id,
                &recipient_node_id,
                &route.peer_vault_id,
            )),
        };
        match client
            .push_with(recipient_node_id, dedup_key, combined, ext)
            .await
        {
            Ok(_) => Ok(PushAttempt::Delivered),
            Err(QueueClientError::Server(QueueErrorCode::StaleRevision(held), _)) => {
                Ok(PushAttempt::Stale { held })
            }
            Err(QueueClientError::Http(e)) if !e.is_connect() => {
                // Ambiguous transport failure (e.g. timeout or drop after send):
                // the server may still receive this upload late. Persist the
                // marker in `outbox.bin` so even across a restart an older
                // server without `rev` enforcement triggers a confirmation
                // re-push instead of silently reporting success.
                self.record_ambiguous_push(peer_device, &note).await;
                warn!(error = %e, "try_queue_push: ambiguous transport failure (will retry)");
                Ok(PushAttempt::NotDelivered)
            }
            Err(e) => {
                warn!(error = %e, "try_queue_push: push failed (will retry on next local change)");
                Ok(PushAttempt::NotDelivered)
            }
        }
    }

    /// F6: this roost's view of the queue — the mailbox tag of every paired
    /// device's pairing into THIS roost (that peer's roost -> ours). A server
    /// that understands mailboxes lists, pulls and acks only these frames plus
    /// untagged legacy ones; an old server ignores it and the skip rule in
    /// `try_queue_pull_all` protects the other roosts' frames instead.
    fn mailbox_filter(&self, routes: &[QueueRoute]) -> MailboxFilter {
        let me = self.inner.identity.verifying_key().to_bytes();
        MailboxFilter::only(routes.iter().map(|route| {
            crate::sync::queue::mailbox_tag(
                &route.pair_key,
                &route.node_id,
                &route.peer_vault_id,
                &me,
                &self.inner.vault_id,
            )
        }))
    }

    /// F6: the devices the OTHER roosts on this install are paired with
    /// (read-only, off the async workers). See `peer_store::other_roost_peers`.
    async fn other_roost_peers(&self) -> OtherRoostPeers {
        let state_dir = self.inner.state_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::sync::store::peer_store::other_roost_peers(&state_dir)
        })
        .await
        .unwrap_or_else(|_| OtherRoostPeers::unknown())
    }

    /// F6: open a pull pass on the held-frame memo: forget it if this roost's
    /// mailboxes changed since it was filled (a pairing was added, removed or
    /// re-keyed, so an earlier verdict may no longer hold), then drop the ids the
    /// server no longer lists (acked, replaced, expired) so it stays bounded by
    /// one manifest.
    fn begin_held_pass(
        &self,
        filter: &MailboxFilter,
        listed: &[crate::sync::queue::protocol::ManifestEntry],
    ) {
        let mut held = self
            .inner
            .queue_held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let scope = filter.header_value();
        if held.scope != scope {
            held.scope = scope;
            held.frames.clear();
        }
        held.frames
            .retain(|id, _| listed.iter().any(|e| &e.message_id == id));
    }

    /// F6: a frame this roost already found it cannot apply (and kept), if any.
    fn held_frame(&self, id: &MessageIdBytes) -> Option<Unprocessable> {
        self.inner
            .queue_held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frames
            .get(id)
            .copied()
    }

    /// H-3: before the caller drops the peer record (and its NodeId), tell the
    /// queue server to purge any ciphertext we've pushed for this peer. Without
    /// this, messages we queued sit on the server for up to the 30-day TTL and
    /// the unpaired device — which still holds the symmetric queue key — could
    /// pull and decrypt them. Best-effort: a removed device can still read
    /// anything it already pulled, and a queue-less (strict-P2P) setup has
    /// nothing to purge, so a failure here never blocks the unpair.
    ///
    /// F6: the queue addresses a DEVICE, so when the same device is also paired
    /// in another roost on this install, an unscoped revoke would purge that
    /// roost's pending frames too. Then the revoke is scoped to the mailbox of
    /// THIS pairing (a server that understands mailboxes purges only rows
    /// tagged with it); when no mailbox can be derived (no queue route here, so
    /// this pairing never pushed anything) there is nothing of ours to purge
    /// and the revoke is skipped. A device paired in this roost only keeps the
    /// full purge, which also takes any untagged pre-F6 rows.
    ///
    /// ACCEPTED LIMIT (audit F6-1, not a bug to fix here): a SCOPED revoke
    /// (`MailboxFilter::purges(None) == false`) does not purge an UNTAGGED row,
    /// because an untagged row cannot be attributed to one roost. So when the
    /// device is also paired in another roost, a frame this roost pushed to it
    /// BEFORE the mailbox tag existed (a pre-F6 build) stays on the queue
    /// server until its 30-day TTL, and the unpaired device — which still holds
    /// this pairing's queue key — could pull and decrypt it. Narrow on purpose:
    /// it needs a device paired in two roosts, a frame pushed by a pre-F6 build,
    /// and an unpair before that frame is pulled; every push from this build
    /// carries the tag and IS purged. The alternative (purge untagged rows too)
    /// would delete the other roost's pre-F6 frames, which is the data loss F6
    /// exists to stop.
    pub(super) async fn revoke_queued_for_peer(&self, device: DeviceId) {
        let Some(client) = self.inner.queue_client.read().await.clone() else {
            return;
        };
        let (recipient, mailbox) = {
            let store = self.inner.peer_store.lock().await;
            let Some(rec) = store.get(device) else {
                return;
            };
            let Some(recipient) = rec.peer_node_id else {
                return;
            };
            let me = self.inner.identity.verifying_key().to_bytes();
            let mailbox = rec.queue_route().map(|route| {
                crate::sync::queue::mailbox_tag(
                    &route.pair_key,
                    &me,
                    &self.inner.vault_id,
                    &route.node_id,
                    &route.peer_vault_id,
                )
            });
            (recipient, mailbox)
        };
        let scope = if self.other_roost_peers().await.may_include(&recipient) {
            match mailbox {
                // Scoped: purges ONLY rows tagged with this pairing's mailbox —
                // but ONLY when the server actually advertises `mailbox`
                // capability (`x-corvux-caps`). An older server ignores
                // `x-corvux-mailboxes` and would wipe the sibling roost's
                // pending frames too, so skip the revoke and notify clearly.
                Some(tag) => {
                    let supports_mailboxes = client
                        .ensure_server_caps()
                        .await
                        .map(|c| c.mailboxes)
                        .unwrap_or(false);
                    if !supports_mailboxes {
                        warn!(
                            "unpair: queue server does not advertise mailbox scoping — skipping revoke to avoid deleting another roost's queued updates"
                        );
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: String::new(),
                            reason: "This queue server is an older version that cannot clear queued updates for one roost without removing another roost's pending updates. Other roosts' updates were kept; already-queued updates for this unpaired device expire automatically.".into(),
                        });
                        return;
                    }
                    MailboxFilter::only([tag])
                }
                None => {
                    debug!("unpair: peer is also paired in another roost and this pairing never pushed — nothing to revoke");
                    return;
                }
            }
        } else {
            MailboxFilter::all()
        };
        match client.revoke_in(recipient, &scope).await {
            Ok(purged) => {
                if purged > 0 {
                    info!(purged, "unpair: purged queued messages for revoked peer");
                }
            }
            Err(e) => warn!(error = %e, "unpair: queue revoke failed (best-effort)"),
        }
    }

    /// Pull every pending queue message addressed to this device's
    /// NodeId, decrypt with the matching per-pair key, apply as a
    /// FullDoc into the local docstore, render to disk, and ACK-delete.
    ///
    /// Returns the number of messages successfully applied. Per-message
    /// failures are logged and skipped — one bad payload mustn't block
    /// the rest of the queue draining.
    ///
    /// F6: the queue addresses this DEVICE, which may sync several roosts with
    /// the same peer, so a frame this roost cannot apply may be another roost's
    /// offline delivery. Listing, pulling and acking carry this roost's mailbox
    /// tags (a new server then never lists another roost's frames), and a frame
    /// that still can't be applied is settled by `should_delete_unprocessable`
    /// (garbage is deleted; a possibly-foreign frame is kept, bounded by age and
    /// count) — never deleted inline.
    ///
    /// Intended call site: app startup, after a peer reconnects, or on
    /// explicit user action ("Sync queue now"). Safe to call repeatedly
    /// — the server's ACK-and-delete semantics ensure no duplicate
    /// application.
    ///
    /// A concurrent local edit can dedup-**replace** a queued message between
    /// our `manifest()` snapshot and our `pull(id)` — the store evicts the old
    /// row and appends a fresh one with a NEW id (see `InMemoryMessageStore::
    /// store`). Our `pull(id)` then 404s while a valid message for the same
    /// slot sits in the queue under an id we never saw. A single pass would
    /// skip it and defer delivery to the next scheduled drain (racy for the
    /// on-demand "Sync now" path). So we re-fetch the manifest and re-drain
    /// within this call whenever we observe such a stale (404) entry, bounded
    /// by `MAX_DRAIN_PASSES` so a continuous push storm can't spin the drain.
    pub async fn try_queue_pull_all(&self) -> SyncResult<usize> {
        self.queue_pull_all_at(super::util::now_millis() / 1000)
            .await
    }

    /// One queue pull run as a TRACKED engine task and awaited — the pull twin of
    /// [`Self::drain_outbox_now`]. `try_queue_pull_all` itself is a plain call
    /// (network round-trips, then adopts into the roost), so a caller had to hold
    /// `state.engine` across it to keep `stop()` / a roost switch from tearing
    /// the engine down underneath it — and that stalled every save and sync IPC
    /// for as long as a slow queue server took (10 s per request, up to 8
    /// passes). As a tracked task, `stop()` cancels and drains it, so callers
    /// clone the engine, release the mutex and call this. Returns the number of
    /// messages applied (0 when cancelled by `stop()`).
    ///
    /// Cancellation can land between "frame applied" and "frame ACKed": the ACK
    /// delete only runs after a successful apply, so the frame is simply
    /// delivered again and the adopt is idempotent. (The periodic puller is NOT
    /// cancelled mid-pull — its loop only checks the token between ticks and
    /// `stop()` waits for an in-flight pull — so mid-pull cancellation is a new
    /// point on the queue path, traced safe in the 2026-12-14 audit; no test
    /// cancels in the middle of applying a frame yet.)
    pub async fn queue_pull_tracked(&self) -> SyncResult<usize> {
        let (done, result) = tokio::sync::oneshot::channel();
        let engine = self.clone();
        let pass = self.spawn_tracked(move |token| async move {
            let pulled = tokio::select! {
                biased;
                () = token.cancelled() => Ok(0),
                pulled = engine.try_queue_pull_all() => pulled,
            };
            let _ = done.send(pulled);
        });
        // A panicked pull must not read as "0 messages, all quiet": the frame is
        // not ACKed so it is retried, but the failure has to be visible (SYN-I5).
        if let Err(e) = pass.await {
            warn!(error = %e, "queue_pull_tracked: the pull task panicked");
            return Err(SyncError::Io(std::io::Error::other(
                "queue pull task failed",
            )));
        }
        result.await.map_err(|_| {
            SyncError::Io(std::io::Error::other("queue pull ended without a result"))
        })?
    }

    /// [`Self::queue_pull_tracked`] for callers that only want the side effect
    /// (a failure is logged, never fatal).
    pub async fn queue_pull_now(&self) {
        if let Err(e) = self.queue_pull_tracked().await {
            debug!(error = %e, "queue_pull_now: queue pull failed (non-fatal)");
        }
    }

    /// [`Self::try_queue_pull_all`] with the clock passed in: the age rule for
    /// frames meant for another roost (F6) reads it, and a test has to be able
    /// to move it a week ahead. `now_secs` is unix seconds.
    async fn queue_pull_all_at(&self, now_secs: u64) -> SyncResult<usize> {
        /// Liveness bound on the stale-id re-drain. A replacement lands under a
        /// new id within one round-trip, so 2 passes covers the common race;
        /// the extra headroom absorbs a short burst. Beyond it, the periodic
        /// drain picks up whatever's left — we never loop unboundedly.
        const MAX_DRAIN_PASSES: usize = 8;

        let client = match self.inner.queue_client.read().await.clone() {
            Some(c) => c,
            None => return Ok(0),
        };

        let mut applied = 0usize;
        // F6: the other roosts' peers, read at most once per call, and only if a
        // frame from a sender this roost does not know turns up.
        let mut other_roosts: Option<OtherRoostPeers> = None;
        for _ in 0..MAX_DRAIN_PASSES {
            // F6: this roost's mailboxes. A server that understands them lists
            // only these frames plus untagged legacy ones (another roost's
            // tagged frames are never even listed); an old one lists everything
            // and the rule below keeps what this roost cannot open.
            let filter = {
                let store = self.inner.peer_store.lock().await;
                let routes: Vec<QueueRoute> = store
                    .list()
                    .into_iter()
                    .filter_map(|rec| rec.queue_route())
                    .collect();
                self.mailbox_filter(&routes)
            };
            let entries = match client.manifest_in(&filter).await {
                Ok(e) => e,
                Err(e) => {
                    warn!(error = %e, "try_queue_pull_all: manifest fetch failed");
                    break;
                }
            };
            self.begin_held_pass(&filter, &entries);
            if entries.is_empty() {
                break;
            }

            // Set when a manifest id 404s on pull — a newer message for that
            // slot may be queued under an id we haven't seen, so re-fetch.
            let mut saw_stale = false;
            // F6: frames this pass could not apply; settled below by the one
            // decision (`should_delete_unprocessable`), never deleted inline.
            let mut unprocessed: Vec<Unprocessed> = Vec::new();

            for entry in entries {
                // F6: a frame an earlier pull already found it cannot open and
                // kept: don't download it again, just let the rule re-decide
                // (it may have aged out, or the kept set may be over its bound).
                if let Some(why) = self.held_frame(&entry.message_id) {
                    unprocessed.push(Unprocessed {
                        id: entry.message_id,
                        queued_at: entry.queued_at_unix_secs,
                        why,
                    });
                    continue;
                }
                // Resolve sender NodeId → peer record → its queue route (key +
                // the roost id we pinned for it, both needed to open the frame).
                let resolved = {
                    let store = self.inner.peer_store.lock().await;
                    store.list().into_iter().find_map(|rec| {
                        rec.queue_route()
                            .filter(|route| route.node_id == entry.sender)
                            .map(|route| (rec.device(), route))
                    })
                };
                let (peer_device, route) = match resolved {
                    Some(t) => t,
                    None => {
                        // M-8 head-of-line fix: THIS roost holds no route for the
                        // sender, so it can never open this ciphertext. A sender
                        // paired in no roost on this install is garbage and is
                        // deleted (a kept entry sits at the FIFO head and blocks
                        // every newer message behind it; an attacker who pushes
                        // garbage to our NodeId weaponizes exactly that).
                        //
                        // F6 (was the SYN-I11 known limitation): the queue
                        // addresses a DEVICE, so a frame the sender queued for
                        // ANOTHER roost on this device lands here too. When the
                        // sender is paired in another roost here (or that can't
                        // be ruled out) it is that roost's offline delivery:
                        // it is kept, bounded, instead of deleted. Either way the
                        // decision is `should_delete_unprocessable`.
                        if other_roosts.is_none() {
                            other_roosts = Some(self.other_roost_peers().await);
                        }
                        let others = other_roosts.as_ref().expect("read just above");
                        let why = if others.may_include(&entry.sender) {
                            Unprocessable::SenderOfAnotherRoost
                        } else {
                            Unprocessable::StrangerSender
                        };
                        debug!(
                            sender = %hex::encode(entry.sender),
                            ?why,
                            "try_queue_pull_all: no key for sender in this roost"
                        );
                        unprocessed.push(Unprocessed {
                            id: entry.message_id,
                            queued_at: entry.queued_at_unix_secs,
                            why,
                        });
                        continue;
                    }
                };

                let combined = match client.pull_in(entry.message_id, &filter).await {
                    Ok(b) => b,
                    Err(QueueClientError::Server(QueueErrorCode::NotFound, _)) => {
                        // Dedup-replaced (new id) or already ACK-deleted between
                        // our manifest snapshot and this pull. A replacement may
                        // be queued under a fresh id — re-drain to pick it up.
                        saw_stale = true;
                        continue;
                    }
                    Err(e) => {
                        // Transient (network / server) — keep it and retry next
                        // cycle; do NOT delete.
                        warn!(error = %e, "try_queue_pull_all: pull failed — skipping (will retry)");
                        continue;
                    }
                };
                // The remaining failures below are all UNRECOVERABLE for THIS
                // roost (malformed frame, undecryptable under our current key,
                // undecodable plaintext). Each is classified and handed to the
                // one rule (F6): garbage is deleted, keeping the FIFO head moving
                // (M-8); a frame another roost on this device might open is kept,
                // bounded.
                if combined.len() < 24 + 16 {
                    warn!("try_queue_pull_all: payload shorter than nonce+tag — unprocessable");
                    unprocessed.push(Unprocessed {
                        id: entry.message_id,
                        queued_at: entry.queued_at_unix_secs,
                        why: Unprocessable::NotAFrame,
                    });
                    continue;
                }
                let mut nonce = [0u8; 24];
                nonce.copy_from_slice(&combined[..24]);
                // AUDIT-048: re-wrap persisted derived bytes (see push path).
                let cipher = EnvelopeCipher::from_raw_key(
                    crate::sync::crypto::pairing::DomainSeparatedKey::from_derived_bytes(
                        *route.pair_key,
                    ),
                );
                // SYN-M7 + SYN-I11: open with the directional, roost-bound AAD
                // (sender = the queued sender + the roost we pinned for it,
                // recipient = us + our open roost). A frame reflected back to us,
                // or sealed for a different roost on this device, fails here
                // instead of decrypting — it can never be applied to this roost.
                let recipient_node_id = self.inner.identity.verifying_key().to_bytes();
                let aad = queue_env_aad(
                    QueueEnd {
                        node: &entry.sender,
                        vault: &route.peer_vault_id,
                    },
                    QueueEnd {
                        node: &recipient_node_id,
                        vault: &self.inner.vault_id,
                    },
                );
                let plaintext = match cipher.open(&nonce, &combined[24..], &aad) {
                    Ok(p) => p,
                    Err(e) => {
                        // Undecryptable for THIS roost: sealed for a different
                        // roost on this device (another key or roost id), tampered,
                        // reflected, or sealed under a pre-upgrade AAD tag. The
                        // AEAD cannot say which, so it is `CannotOpen`: kept,
                        // bounded, like another roost's frame — never applied.
                        warn!(error = %e, "try_queue_pull_all: decrypt failed — not applied (kept for another roost, bounded)");
                        unprocessed.push(Unprocessed {
                            id: entry.message_id,
                            queued_at: entry.queued_at_unix_secs,
                            why: Unprocessable::CannotOpen,
                        });
                        continue;
                    }
                };
                let payload: QueuePayload = match crate::sync::queue::protocol::decode(&plaintext) {
                    Ok(p) => p,
                    Err(e) => {
                        // It opened, so it IS this roost's: malformed = garbage.
                        warn!(error = %e, "try_queue_pull_all: payload decode failed — unprocessable (malformed)");
                        unprocessed.push(Unprocessed {
                            id: entry.message_id,
                            queued_at: entry.queued_at_unix_secs,
                            why: Unprocessable::Malformed,
                        });
                        continue;
                    }
                };

                // Apply: merge the FullDoc into local. Mirrors the in-engine
                // FullDoc-adoption path in `peer.rs`, simplified — no
                // circuit breaker / poison set, since the queue server
                // already de-duped and the message is single-shot.
                // F3: queue payloads (including ones queued by older builds) name
                // the note in whatever Unicode form the sender used; the identity
                // is the canonical form, like every frame the live path decodes.
                let note = NotePath::canonical(&payload.path);
                // Validate the peer-supplied path BEFORE it reaches the store,
                // through the SAME `vet_remote_rel` policy the live frame handlers
                // use (SYN-B1): traversal/absolute/NUL/drive, hidden/reserved dirs
                // (`.git`, `.corvux`), and markdown-only. A malicious/buggy *paired*
                // peer could otherwise ship `.git/config` or a non-note file. A
                // policy-rejected path is permanently unprocessable (`Malformed`,
                // settled by the one rule, which deletes it) to keep the FIFO head
                // moving — never return Err here (that retries the message
                // forever). Twin of the live gate in peer.rs.
                if super::policy::vet_remote_rel(&note).is_err() {
                    warn!(path = %note, "try_queue_pull_all: note path rejected by write policy — unprocessable");
                    unprocessed.push(Unprocessed {
                        id: entry.message_id,
                        queued_at: entry.queued_at_unix_secs,
                        why: Unprocessable::Malformed,
                    });
                    continue;
                }
                if let Err(e) = self
                    .apply_queue_full_doc(peer_device, note.clone(), &payload.doc_save)
                    .await
                {
                    warn!(error = %e, path = %note, "try_queue_pull_all: apply failed — skipping");
                    continue;
                }

                // ACK-and-delete. A NotFound here means the id we just pulled was
                // dedup-replaced (a newer message for this slot is queued under a
                // fresh id) or already ACK-deleted between our pull and now —
                // either way a replacement may be waiting, so mark the pass stale
                // to re-drain and pick it up. This mirrors the pull-404 handling
                // above; without it a replacement pushed *after* a successful pull
                // but *before* this delete is missed, and "Sync now" leaves stale
                // state on disk until the next periodic pull. Other delete
                // failures are transient: the message resurfaces next pull and
                // application is idempotent, so just warn.
                match client.delete_in(entry.message_id, &filter).await {
                    Ok(()) => {}
                    Err(QueueClientError::Server(QueueErrorCode::NotFound, _)) => {
                        saw_stale = true;
                    }
                    Err(e) => {
                        warn!(error = %e, "try_queue_pull_all: delete failed — message will be re-applied next pull (idempotent)");
                    }
                }
                applied += 1;
            }

            // F6: decide, once per pass, what to do with every frame this roost
            // could not apply (garbage is deleted; another roost's is kept,
            // bounded). The only place such a frame is deleted.
            settle_unprocessed(
                &client,
                &filter,
                &self.inner.queue_held,
                &unprocessed,
                now_secs,
            )
            .await;

            // Only re-drain when a manifest id went stale mid-pass (dedup
            // replacement may be waiting under a new id). Transient-skipped and
            // fully-drained passes fall through to the next scheduled drain.
            if !saw_stale {
                break;
            }
        }
        Ok(applied)
    }

    /// Internal: apply a queued FullDoc to local state. Same shape as
    /// the FullDoc adoption branch in `peer::handle_inbound`, narrowed
    /// to the queue's needs. Adopts under OUR actor — see the
    /// `our_actor_id` rationale on the peer-side path.
    async fn apply_queue_full_doc(
        &self,
        peer_device: DeviceId,
        note: NotePath,
        bytes: &[u8],
    ) -> SyncResult<()> {
        // B1 recommit race (CAS): the adopt computes `doc`, then RELEASES the
        // doc-store lock to do the fail-closed backup I/O, then re-locks to
        // commit. A concurrent local save (the editor's own save path takes the
        // same lock) can land in that window — and blindly committing `doc`
        // would silently overwrite it. So we snapshot the stored doc's heads
        // (a content version token) under the first lock and, at commit, only
        // save if they're UNCHANGED. If a concurrent write bumped them, we
        // re-run the whole adoption against the fresh state (the reloaded local
        // now includes the concurrent edit, so the merge/quarantine logic does
        // the right thing) — bounded, then bail to "retry on next pull" so we
        // never spin or clobber. Backups re-run harmlessly: they're
        // content-addressed (idempotent).
        // Serialize the WHOLE queue adopt (CAS loop commit → post-loop disk
        // render/trash) against local saves and the live-peer adopt of this
        // note. The inner heads-CAS is now belt-and-suspenders under this
        // guard but kept for defence in depth. Held outermost, before the
        // DocStore lock. See `note_locks`.
        let _note_guard = Arc::new(self.inner.note_locks.lock(&note).await);
        let bytes = Arc::<[u8]>::from(bytes);
        const MAX_ADOPT_ATTEMPTS: usize = 4;
        let mut doc = None;
        for attempt in 1..=MAX_ADOPT_ATTEMPTS {
            // ── Snapshot + compute under the lock ──
            let (
                mut candidate,
                mut conflict_backup,
                adopted_fresh,
                snapshot_heads,
                keep_ours,
                replaced,
            ) = {
                let note = note.clone();
                let bytes = bytes.clone();
                super::util::store_task(
                    self.inner.doc_store.clone(),
                    _note_guard.clone(),
                    move |store| {
                        let our_actor = store.our_actor_id();
                        // F6: an unknown answer fails the adopt (retried at the
                        // next pull), never "adopt wholesale over a stored doc".
                        let adopted_fresh = !store.try_exists(&note)?;
                        let mut conflict_backup = None;
                        let mut snapshot_heads = None;
                        let mut keep_ours = false;
                        let mut replaced = false;
                        let candidate = if !adopted_fresh {
                            let mut local = store.load_or_create(&note)?;
                            snapshot_heads = Some(local.heads());
                            let mut remote = NoteDoc::load_with_actor(&bytes, our_actor.clone())?;
                            match local.merge(&mut remote) {
                                Ok(_) => local,
                                // N3c, queue twin of the live FullDoc path: the
                                // tie-break winner keeps its copy (and sends it
                                // below) instead of adopting.
                                Err(e)
                                    if e.to_string().contains("duplicate seq")
                                        && super::peer::keeps_its_copy(
                                            &local,
                                            &remote,
                                            store.device_id(),
                                            peer_device,
                                        ) =>
                                {
                                    keep_ours = true;
                                    local
                                }
                                Err(_) => {
                                    replaced = true;
                                    conflict_backup =
                                        local.render().ok().filter(|text| !text.trim().is_empty());
                                    // We are about to forget the changes we
                                    // wrote on our copy: write on under a
                                    // fresh actor (live twin: peer.rs FullDoc).
                                    store.retire_actor_unless_kept(&local, &remote)?;
                                    NoteDoc::load_with_actor(&bytes, store.our_actor_id())?
                                }
                            }
                        } else {
                            NoteDoc::load_with_actor(&bytes, our_actor)?
                        };
                        Ok((
                            candidate,
                            conflict_backup,
                            adopted_fresh,
                            snapshot_heads,
                            keep_ours,
                            replaced,
                        ))
                    },
                )
                .await?
            };
            if keep_ours {
                // Our copy wins: nothing to apply. Queue it for the peer so it
                // adopts ours (the drainer pushes it when the peer is due).
                info!(path = %note, "apply_queue_full_doc: queued copy conflicts with ours — keeping ours (tie-break) and queueing it for the peer");
                if let Err(e) = self.inner.outbox.lock().await.enqueue(
                    peer_device,
                    &note,
                    super::util::now_millis(),
                ) {
                    warn!(path = %note, error = %e, "apply_queue_full_doc: couldn't queue our copy for the peer — the next live session settles it");
                }
                return Ok(());
            }

            // ── FAIL-CLOSED backups, lock released ──
            // (a) Merge-divergence: local CRDT edits captured just before the
            //     adopt discarded them. Skipped when the queued copy holds the
            //     same text (F2; live twin: peer.rs FullDoc (a)), and for a note
            //     the user deleted (round D, F2: the copy would be a NEW synced
            //     note on every device and re-make a deleted folder).
            let deleted_by_user = conflict_backup.is_some()
                && super::peer::deleted_by_user_pending(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                    &note,
                    Some(self.inner.delete_intents.as_ref()),
                )
                .await;
            if let Some(local_text) = conflict_backup.take().filter(|text| {
                super::peer::adopt_discards_text(text, &candidate) && !deleted_by_user
            }) {
                match super::peer::write_conflict_artifact(
                    &self.inner.roost,
                    self.inner.roost_fs.as_deref(),
                    &note,
                    &local_text,
                )
                .await
                {
                    // Saved, or nothing worth saving — safe to adopt.
                    ConflictBackup::Saved(_) | ConflictBackup::NothingToSave => {}
                    // Couldn't save the local edits anywhere — refuse to adopt so
                    // the primary file (still the only copy) isn't overwritten.
                    ConflictBackup::Failed => {
                        warn!(
                            path = %note,
                            "apply_queue_full_doc: conflict backup FAILED — NOT adopting queued remote over divergent local edits; keeping local copy, will retry"
                        );
                        let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                            path: note.0.clone(),
                            reason: "couldn't back up local edits before adopting queued remote — kept local copy, will retry".into(),
                        });
                        return Err(SyncError::Io(std::io::Error::other(
                            "queue conflict backup failed — adopt aborted",
                        )));
                    }
                }
            }

            // (b) Hole A: a FRESH adoption (we had no DocStore record) is about
            // to render the queued copy over whatever untracked file sits on
            // disk at this path. That on-disk content was never in any CRDT, so
            // the merge-divergence backup above can't fire. Snapshot it FIRST; a
            // failed snapshot must likewise block the adopt (same fail-closed
            // rule) so a first-drain overwrite (the SAF bootstrap case
            // especially) can't silently erase notes this device wrote before
            // the queue drained. Skipped for tombstone adoptions (trash is
            // already recoverable) and when the on-disk bytes match.
            if adopted_fresh && !candidate.is_deleted().unwrap_or(false) {
                if let Ok(incoming) = candidate.render() {
                    let on_disk = match super::peer::read_note_on_disk(
                        &self.inner.roost,
                        self.inner.roost_fs.as_deref(),
                        &note,
                    )
                    .await
                    {
                        Ok(on_disk) => on_disk,
                        Err(e) => {
                            // W9: can't see the local file, so can't back it
                            // up — fail closed like a failed backup (retry).
                            warn!(path = %note, error = %e, "apply_queue_full_doc: can't read the local note before a first adopt — not adopting; will retry");
                            let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                                path: note.0.clone(),
                                reason: "couldn't read the existing local note before adopting queued remote — kept local copy, will retry".into(),
                            });
                            return Err(SyncError::Io(std::io::Error::other(
                                "queue Hole-A read failed — adopt aborted",
                            )));
                        }
                    };
                    if let Some(existing) = on_disk {
                        if existing != incoming.as_bytes() {
                            match super::peer::write_conflict_bytes(
                                &self.inner.roost,
                                self.inner.roost_fs.as_deref(),
                                &note,
                                &existing,
                            )
                            .await
                            {
                                ConflictBackup::Saved(conflict) => {
                                    // Surface the recovery copy so the file tree
                                    // refreshes (SAF has no live watcher).
                                    let _ = self
                                        .inner
                                        .events
                                        .send(SyncEvent::NoteWritten { path: conflict.0 });
                                }
                                ConflictBackup::NothingToSave => {}
                                ConflictBackup::Failed => {
                                    warn!(
                                        path = %note,
                                        "apply_queue_full_doc: Hole-A backup FAILED — NOT adopting over untracked on-disk note; keeping local file, will retry"
                                    );
                                    let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                                        path: note.0.clone(),
                                        reason: "couldn't back up an existing local note before adopting queued remote — kept local copy, will retry".into(),
                                    });
                                    return Err(SyncError::Io(std::io::Error::other(
                                        "queue Hole-A backup failed — adopt aborted",
                                    )));
                                }
                            }
                        }
                    }
                }
            }

            // ── Commit under the lock, guarded by the CAS token ──
            let committed = {
                let note = note.clone();
                super::util::store_task(
                    self.inner.doc_store.clone(),
                    _note_guard.clone(),
                    move |store| {
                        let local = if store.try_exists(&note)? {
                            Some(store.load_or_create(&note)?)
                        } else {
                            None
                        };
                        let current_heads = local.as_ref().map(NoteDoc::heads);
                        if current_heads != snapshot_heads {
                            return Ok(None);
                        }
                        // Nothing new in the queued copy: no commit and no
                        // disk write (which could wipe an unread outside edit).
                        if current_heads.as_ref() == Some(&candidate.heads()) {
                            return Ok(Some((candidate, false)));
                        }
                        // N4: journal the pending render before committing
                        // (twin of the live FullDoc path).
                        let text_before = local
                            .as_ref()
                            .and_then(|d| d.render().ok())
                            .unwrap_or_default();
                        let opened = store.render_begin(&note, &text_before)?;
                        if let Err(e) = store.save(&note, &mut candidate) {
                            // Close only an entry THIS change opened.
                            if opened {
                                let _ = store.render_done(&note);
                            }
                            return Err(e.into());
                        }
                        Ok(Some((candidate, true)))
                    },
                )
                .await?
            };
            if let Some((candidate, changed)) = committed {
                if !changed {
                    // Already up to date: nothing to write, safe to ACK.
                    return Ok(());
                }
                // Live twin (`relay.rs`): offer the change to every connected
                // peer; a replaced copy makes them start the note over.
                let news = if replaced {
                    super::relay::NoteNews::Replaced
                } else {
                    super::relay::NoteNews::Changed
                };
                super::relay::Relay::new(&self.inner)
                    .tell_others(peer_device, &note, news)
                    .await;
                doc = Some(candidate);
                break;
            }
            if attempt == MAX_ADOPT_ATTEMPTS {
                warn!(
                    path = %note,
                    "apply_queue_full_doc: lost the recommit CAS race {MAX_ADOPT_ATTEMPTS}× (heavy concurrent local edits) — leaving the queued message for the next pull"
                );
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason: "note was being edited during sync — will retry".into(),
                });
                return Err(SyncError::Io(std::io::Error::other(
                    "queue adopt lost CAS race repeatedly — will retry",
                )));
            }
        }
        // `doc` is Some once we break out of the loop with a committed adoption;
        // every other path above returns early.
        let doc = doc.expect("adopt loop commits or returns before here");

        // Honor the tombstone: a queued FullDoc can carry `deleted=true` (the
        // sender deleted the note while we were offline). Trash the file
        // instead of writing it — same convergence rule as the live sync path
        // in `peer::reconcile_doc_to_roost`. Without this, the queue path
        // would resurrect every note the peer deleted offline.
        if doc.is_deleted()? {
            // ACK-after-disk (H-6) for deletions, mirroring the write path
            // below. `trash_note` now distinguishes the three cases:
            //   Ok(true)  — file removed → fire NoteDeleted, then ACK.
            //   Ok(false) — nothing on disk (NotFound) → disk already agrees
            //               with the tombstone, safe to ACK, no event.
            //   Err(e)    — the delete genuinely failed → do NOT ACK. The CRDT
            //               is tombstoned but the note still exists on disk, so
            //               a later scan would resurrect it. Emit NoteSyncFailed
            //               and return Err so the caller keeps the message for
            //               retry (apply is idempotent — the tombstone is already
            //               saved, a retry only re-attempts the disk delete).
            match self.trash_note(&note).await {
                Ok(removed) => {
                    super::peer::mark_rendered(&self.inner.doc_store, &note).await;
                    if removed {
                        let _ = self
                            .inner
                            .events
                            .send(SyncEvent::NoteDeleted { path: note.0 });
                    }
                    return Ok(());
                }
                Err(e) => {
                    warn!(error = %e, path = %note, "apply_queue_full_doc: trash to disk failed — not ACKing (will retry)");
                    let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                        path: note.0.clone(),
                        reason: "trash on disk failed".into(),
                    });
                    return Err(e);
                }
            }
        }

        // Render to disk so the user sees the update. ACK-after-disk (H-6): a
        // failed write must NOT be reported as success. On failure, emit
        // NoteSyncFailed and return Err so the caller keeps the queue message
        // for retry (apply is idempotent — the CRDT is already saved, so a retry
        // only re-attempts the disk render). Previously this only `warn!`ed and
        // still emitted NoteWritten + deleted the message, leaving disk and
        // DocStore divergent; on desktop a later scan then re-applied the stale
        // disk copy back into the CRDT. Mirrors `peer::reconcile_doc_to_roost`.
        //
        // W9-b (2026-12-12): the queue twin now renders through the SAME
        // guarded `render_to_roost` as the live path, so it gets the
        // read-before-write check and the empty-over-non-empty guard it used
        // to lack (an empty divergent render could blank the note).
        let mut doc = doc;
        // Twin of the live path: an outside-app edit we haven't read in yet is
        // kept as a conflict copy before being overwritten (the queue is how a
        // phone — Android has no file watcher — catches up).
        let expected = self
            .inner
            .doc_store
            .lock()
            .await
            .render_expected(&note)
            .map_err(|e| SyncError::Io(std::io::Error::other(e.to_string())))?;
        match super::peer::render_received(
            &self.inner.roost,
            self.inner.roost_fs.as_deref(),
            &note,
            &mut doc,
            expected.as_deref(),
            Some(&self.inner.events),
            Some(self.inner.delete_intents.as_ref()),
        )
        .await?
        {
            // The user deleted this note and the tombstone is not committed
            // yet (twin of the live path): the change is safe in the doc and
            // the journal, so ACK it; the pending delete decides the file.
            super::peer::RenderOutcome::DeletePending => Ok(()),
            super::peer::RenderOutcome::Wrote | super::peer::RenderOutcome::Unchanged => {
                super::peer::mark_rendered(&self.inner.doc_store, &note).await;
                self.inner.render_backoff.settled(&note);
                let _ = self
                    .inner
                    .events
                    .send(SyncEvent::NoteWritten { path: note.0 });
                Ok(())
            }
            // A deliberate guard refusal won't change on retry: surface it and
            // ACK (same as the live path).
            super::peer::RenderOutcome::Skipped { reason } => {
                super::peer::mark_rendered(&self.inner.doc_store, &note).await;
                self.inner.render_backoff.settled(&note);
                warn!(path = %note, %reason, "apply_queue_full_doc: render refused by a data-loss guard");
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason,
                });
                Ok(())
            }
            super::peer::RenderOutcome::Failed { reason } => {
                warn!(path = %note, %reason, "apply_queue_full_doc: render to disk failed — not ACKing (will retry)");
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason,
                });
                Err(SyncError::Io(std::io::Error::other(
                    "queue render to disk failed",
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn queue_adopt_preserves_non_utf8_original_bytes() {
        let (engine, roost, _app) = setup_engine();
        let bytes = b"LOCAL\xffCONTENT";
        std::fs::write(roost.path().join("note.md"), bytes).unwrap();
        let mut remote = NoteDoc::new(dev(9)).unwrap();
        remote
            .apply_markdown(&String::from_utf8_lossy(bytes))
            .unwrap();
        engine
            .apply_queue_full_doc(dev(2), NotePath("note.md".into()), &remote.save())
            .await
            .unwrap();
        let saved: Vec<_> = std::fs::read_dir(roost.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("note.conflict-")
            })
            .collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(std::fs::read(saved[0].path()).unwrap(), bytes);
    }

    use super::*;
    use crate::sync::identity::Identity;
    use crate::sync::transport::tcp_tls::TlsIdentity;
    use tempfile::tempdir;

    fn dev(n: u8) -> DeviceId {
        DeviceId([n; 16])
    }

    /// SYN-M7: the queue envelope's directional AAD must block a reflection —
    /// a frame sealed A→B, replayed by a hostile relay back to A as if from B,
    /// must FAIL to open even though the per-pair key is identical in both
    /// directions. Correct-direction open still succeeds.
    #[test]
    fn queue_aad_blocks_direction_reflection() {
        use crate::sync::crypto::pairing::DomainSeparatedKey;
        let a = [1u8; 32];
        let b = [2u8; 32];
        // Same roost id on both ends isolates the DIRECTION binding.
        let v = [9u8; 16];
        let end = |node| QueueEnd { node, vault: &v };
        let cipher =
            EnvelopeCipher::from_raw_key(DomainSeparatedKey::from_derived_bytes([0x7u8; 32]));
        let sealed = cipher
            .seal(b"queued note", &queue_env_aad(end(&a), end(&b)))
            .unwrap();

        // Correct direction (A→B) opens.
        assert!(
            cipher
                .open(
                    &sealed.nonce,
                    &sealed.ciphertext,
                    &queue_env_aad(end(&a), end(&b))
                )
                .is_ok(),
            "the intended recipient must be able to open the frame"
        );
        // Reflected (B→A) must fail despite the shared bidirectional key.
        assert!(
            cipher
                .open(
                    &sealed.nonce,
                    &sealed.ciphertext,
                    &queue_env_aad(end(&b), end(&a))
                )
                .is_err(),
            "a reflected A→B frame must not open as B→A (SYN-M7)"
        );
    }

    /// SYN-I11: a frame sealed for one roost on the recipient device must NOT
    /// open in a different roost on that device, nor be accepted as coming from
    /// a different roost on the sender — even under the same per-pair key (keys
    /// migrated from the old device-scoped keychain can coincide across roosts).
    #[test]
    fn queue_aad_binds_both_roost_ids() {
        use crate::sync::crypto::pairing::DomainSeparatedKey;
        let (laptop, phone) = ([1u8; 32], [2u8; 32]);
        let (laptop_work, laptop_personal) = ([0xA1u8; 16], [0xA2u8; 16]);
        let (phone_work, phone_personal) = ([0xB1u8; 16], [0xB2u8; 16]);
        let cipher =
            EnvelopeCipher::from_raw_key(DomainSeparatedKey::from_derived_bytes([0x7u8; 32]));
        let aad = |sv: &[u8; 16], rv: &[u8; 16]| {
            queue_env_aad(
                QueueEnd {
                    node: &laptop,
                    vault: sv,
                },
                QueueEnd {
                    node: &phone,
                    vault: rv,
                },
            )
        };
        // Laptop's Work roost queues a change for the phone's Work roost.
        let sealed = cipher
            .seal(b"work note", &aad(&laptop_work, &phone_work))
            .unwrap();
        let opens = |sv, rv| {
            cipher
                .open(&sealed.nonce, &sealed.ciphertext, &aad(sv, rv))
                .is_ok()
        };

        assert!(
            opens(&laptop_work, &phone_work),
            "the Work roost on the phone opens it"
        );
        assert!(
            !opens(&laptop_work, &phone_personal),
            "the phone's Personal roost must NOT open a Work frame"
        );
        assert!(
            !opens(&laptop_personal, &phone_work),
            "must not open as if from the laptop's Personal roost"
        );
    }

    /// Mirrors `engine::tests::setup_engine` (that helper is private to its
    /// own test module, so it can't be reused across files) — a single,
    /// unpaired `SyncEngine` with a real roost + app-data temp dir and no
    /// `RoostFs` backend (desktop `std::fs` fallback).
    fn setup_engine() -> (SyncEngine, tempfile::TempDir, tempfile::TempDir) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roost = tempdir().unwrap();
        let app_data = tempdir().unwrap();
        let identity = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let state_dir = app_data.path().join("sync-state");
        let engine = SyncEngine::new(
            roost.path().to_path_buf(),
            state_dir,
            None, // no RoostFs backend — tests use the std::fs fallback
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap();
        (engine, roost, app_data)
    }

    /// H-6 / #5a (ACK-after-disk): a queued FullDoc whose render-to-disk
    /// fails must be reported as a *failure*, not silently ACKed. Forces the
    /// failure the same way `render_write_failure_emits_note_sync_failed`
    /// (peer.rs) does — occupy the note's parent folder with a plain file so
    /// `create_dir_all` can't create it — but drives it through the QUEUE
    /// path (`apply_queue_full_doc`) instead of the live-peer path. Before
    /// the fix this method only `warn!`ed, emitted `NoteWritten`, and
    /// returned `Ok(())`, so the caller ACK-deleted the queue message even
    /// though the note never reached disk — a silent, unrecoverable loss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_queue_full_doc_render_failure_is_err_and_not_note_written() {
        let (engine, roost, _app) = setup_engine();
        // Occupy "dir" with a regular file so create_dir_all(roost/dir) fails
        // when we try to write "dir/note.md".
        std::fs::write(roost.path().join("dir"), b"i am a file, not a folder").unwrap();

        let note = NotePath("dir/note.md".into());
        let save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("content that must reach disk").unwrap();
            d.save()
        };

        let mut rx = engine.inner.events.subscribe();

        let result = engine
            .apply_queue_full_doc(dev(2), note.clone(), &save)
            .await;
        assert!(
            result.is_err(),
            "a render-to-disk failure must surface as Err so the caller keeps \
             the queue message for retry, not Ok(()) which gets ACK-deleted"
        );

        let mut failed = false;
        let mut wrongly_written = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SyncEvent::NoteSyncFailed { path, .. } if path == "dir/note.md" => failed = true,
                SyncEvent::NoteWritten { path } if path == "dir/note.md" => wrongly_written = true,
                _ => {}
            }
        }
        assert!(
            failed,
            "a queue render-to-disk failure must emit NoteSyncFailed"
        );
        assert!(
            !wrongly_written,
            "a failed queue render must never also emit NoteWritten"
        );
    }

    /// Queue twin of the live guard (security review 2026-12-12): catching up
    /// from the offline queue must not overwrite a file another app changed
    /// that we haven't read in yet — Android has no file watcher, and the
    /// queue is how a phone catches up. The newer file text is kept as a
    /// conflict copy first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_catch_up_keeps_an_unread_external_edit_as_a_conflict_copy() {
        use crate::sync::crdt::NoteDoc;
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("n.md".into());
        std::fs::write(roost.path().join("n.md"), "old").unwrap();
        engine.scan_roost().await.unwrap();
        // Another app edits the file; we haven't ingested that yet.
        std::fs::write(roost.path().join("n.md"), "old + edited in another app").unwrap();
        // The queued copy from a peer: our doc plus its edit.
        let base = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&note)
            .unwrap()
            .save();
        let mut remote = NoteDoc::load(&base, dev(2)).unwrap();
        remote.apply_markdown("new from the peer").unwrap();
        engine
            .apply_queue_full_doc(dev(2), note.clone(), &remote.save())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            "new from the peer"
        );
        let copies: Vec<String> = std::fs::read_dir(roost.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("n.conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["old + edited in another app".to_string()]);
    }

    /// B1 (fail-closed queue backup): the QUEUE apply path must mirror the
    /// live-peer path — when a queued `FullDoc` fails to merge into a divergent
    /// local doc AND the conflict backup can't be written, it must NOT adopt the
    /// remote (which would overwrite the local edits with no recoverable copy),
    /// must keep the local doc, must emit `NoteSyncFailed`, and must return
    /// `Err` so `try_queue_pull_all` keeps the message for retry. Before the fix
    /// the queue path committed `store.save(remote)` BEFORE the backup and
    /// discarded the backup's result, so a backup failure permanently discarded
    /// the local edits — exactly the release-blocker durability bug. Forced the
    /// same way as the live-path test `full_doc_merge_failure_does_not_adopt_
    /// when_backup_fails`: same-actor divergent history makes the merge fail;
    /// occupying the artifact's parent dir with a file makes the backup fail.
    /// N3c queue twin (sync simulation finding, 2026-12-12): the device whose
    /// copy wins the tie-break keeps it when a conflicting copy arrives by the
    /// queue, and queues its own copy for the sender instead of adopting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_copy_that_loses_the_tie_break_is_not_adopted() {
        use crate::sync::crdt::NoteDoc;

        let (engine, roost, _app) = setup_engine();
        let note = NotePath("n.md".into());
        let one = NoteDoc::seed_from_markdown("n.md", "copy one")
            .unwrap()
            .save();
        let two = NoteDoc::seed_from_markdown("n.md", "copy two")
            .unwrap()
            .save();
        // Which copy wins doesn't depend on who holds it: find it.
        let (winner, loser) = {
            let a = NoteDoc::load(&one, dev(8)).unwrap();
            let b = NoteDoc::load(&two, dev(9)).unwrap();
            let (a_hash, b_hash) = crate::sync::crdt::canonical_fork(&a, &b).unwrap();
            if a_hash.as_ref() < b_hash.as_ref() {
                ((one.clone(), "copy one"), two.clone())
            } else {
                ((two.clone(), "copy two"), one.clone())
            }
        };
        {
            let store = engine.inner.doc_store.lock().await;
            let mut ours = NoteDoc::load_with_actor(&winner.0, store.our_actor_id()).unwrap();
            store.save(&note, &mut ours).unwrap();
        }
        std::fs::write(roost.path().join("n.md"), winner.1).unwrap();

        engine
            // A high peer id: the old device-id rule would have adopted.
            .apply_queue_full_doc(DeviceId([0xff; 16]), note.clone(), &loser)
            .await
            .unwrap();

        let kept = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&note)
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(kept, winner.1, "the winning copy is kept");
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            winner.1
        );
        assert!(
            engine
                .inner
                .outbox
                .lock()
                .await
                .generation(DeviceId([0xff; 16]), &note)
                .is_some(),
            "our copy is queued for the sender"
        );
    }

    /// Sync simulation finding (2026-12-12), queue twin of the live FullDoc
    /// adopt: taking another device's copy after a failed merge forgets the
    /// changes we wrote on ours, so our next changes must come from a fresh
    /// actor — or a device that already holds one of the forgotten changes
    /// refuses all of them ("duplicate seq").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_adopt_after_a_failed_merge_retires_our_actor() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("note.md".into());
        // Our copy holds changes by OUR actor; the remote reused that actor
        // for a different history (the S4 fork) and wins the tie-break.
        let actor = engine.inner.doc_store.lock().await.our_actor_id();
        let (mut local, remote_bytes, remote_text) = crate::sync::crdt::test_support::forked_pair(
            crate::sync::crdt::test_support::under(actor),
            "LOCAL\n",
            "remote\n",
            true,
        );
        engine
            .inner
            .doc_store
            .lock()
            .await
            .save(&note, &mut local)
            .unwrap();
        std::fs::write(roost.path().join("note.md"), "LOCAL\n").unwrap();
        let before = engine.inner.doc_store.lock().await.our_actor_id();
        engine
            .apply_queue_full_doc(dev(2), note.clone(), &remote_bytes)
            .await
            .unwrap();
        let store = engine.inner.doc_store.lock().await;
        assert_eq!(
            store.load_or_create(&note).unwrap().render().unwrap(),
            remote_text
        );
        assert_ne!(
            store.our_actor_id(),
            before,
            "the adopt must retire our actor"
        );
    }

    /// F2 (2026-12-13), queue twin of the live FullDoc test: a queued copy
    /// that holds the same text as ours loses nothing when adopted, so no
    /// `.conflict-` copy (it would be byte-identical to the note).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_adopt_of_the_same_text_writes_no_conflict_copy() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("note.md".into());
        let text = "same on both devices\n";
        let actor = engine.inner.doc_store.lock().await.our_actor_id();
        let (mut local, remote_bytes) =
            crate::sync::crdt::test_support::forked_pair_same_text(actor, text);
        engine
            .inner
            .doc_store
            .lock()
            .await
            .save(&note, &mut local)
            .unwrap();
        std::fs::write(roost.path().join("note.md"), text).unwrap();
        engine
            .apply_queue_full_doc(dev(2), note.clone(), &remote_bytes)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(roost.path().join("note.md")).unwrap(),
            text
        );
        let copies: Vec<String> = std::fs::read_dir(roost.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".conflict-"))
            .collect();
        assert!(
            copies.is_empty(),
            "same text → no conflict copy, got {copies:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_queue_full_doc_merge_failure_does_not_adopt_when_backup_fails() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("sub/note.md".into());

        // Local doc with unsynced edits; the remote copy forked from it and
        // wins the tie-break, so the adopt (and its backup) runs.
        let (mut local, remote_bytes, _) = crate::sync::crdt::test_support::forked_pair(
            crate::sync::crdt::test_support::under(dev(7).as_actor_id()),
            "IMPORTANT LOCAL EDITS\n",
            "remote replacement\n",
            true,
        );
        engine
            .inner
            .doc_store
            .lock()
            .await
            .save(&note, &mut local)
            .unwrap();

        // Occupy "<roost>/sub" with a FILE so the conflict artifact's
        // create_dir_all("<roost>/sub") fails → backup write fails.
        std::fs::write(roost.path().join("sub"), b"not a dir").unwrap();

        let mut rx = engine.inner.events.subscribe();

        let result = engine
            .apply_queue_full_doc(dev(2), note.clone(), &remote_bytes)
            .await;
        assert!(
            result.is_err(),
            "a queue backup failure must abort the adopt with Err so the caller \
             keeps the message for retry — not Ok(()) which gets ACK-deleted"
        );

        // The local edits MUST survive in the store — the adopt was refused.
        let kept = {
            let store = engine.inner.doc_store.lock().await;
            store.load_or_create(&note).unwrap().render().unwrap()
        };
        assert_eq!(
            kept, "IMPORTANT LOCAL EDITS\n",
            "the local doc must NOT be overwritten when the backup can't be written"
        );

        let mut failed = false;
        let mut wrongly_written = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SyncEvent::NoteSyncFailed { path, .. } if path == "sub/note.md" => failed = true,
                SyncEvent::NoteWritten { path } if path == "sub/note.md" => wrongly_written = true,
                _ => {}
            }
        }
        assert!(failed, "a refused adopt must emit NoteSyncFailed");
        assert!(
            !wrongly_written,
            "a refused adopt must never emit NoteWritten for the primary path"
        );
    }

    /// #trash_note-3-state: a queued tombstone whose disk delete genuinely
    /// fails (not "file already gone") must return `Err` from
    /// `apply_queue_full_doc` so `try_queue_pull_all` does NOT ACK-delete the
    /// queue message, and must emit `NoteSyncFailed`, never `NoteDeleted`.
    /// Forced by occupying the note's on-disk path with a directory so
    /// `trash_note`'s `std::fs::remove_file` fails for a reason other than
    /// `NotFound`. Before the `trash_note` three-state fix, this genuine
    /// failure collapsed to `false`/`Ok(())`, which this method treated as
    /// success — ACKing the queue message while the CRDT stayed tombstoned
    /// and the file survived on disk, so a later desktop scan would
    /// resurrect it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_queue_full_doc_tombstone_disk_delete_failure_is_err_and_not_note_deleted() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("occupied.md".into());
        // The note exists on disk (so trash isn't NotFound)...
        std::fs::write(roost.path().join("occupied.md"), b"content").unwrap();
        // ...but the trash dir can't be created (a file occupies its path), so
        // the backend's `trash` fails with a genuine, non-NotFound I/O error.
        std::fs::write(roost.path().join(".corvux-trash"), b"not a dir").unwrap();

        let save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("content that will never reach disk")
                .unwrap();
            d.mark_deleted(0).unwrap();
            d.save()
        };

        let mut rx = engine.inner.events.subscribe();

        let result = engine
            .apply_queue_full_doc(dev(2), note.clone(), &save)
            .await;
        assert!(
            result.is_err(),
            "a genuine disk-delete failure must surface as Err so the caller \
             keeps the queue message for retry, not Ok(()) which gets ACK-deleted"
        );

        let mut failed = false;
        let mut wrongly_deleted = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SyncEvent::NoteSyncFailed { path, .. } if path == "occupied.md" => failed = true,
                SyncEvent::NoteDeleted { path } if path == "occupied.md" => wrongly_deleted = true,
                _ => {}
            }
        }
        assert!(
            failed,
            "a tombstone disk-delete failure must emit NoteSyncFailed"
        );
        assert!(
            !wrongly_deleted,
            "a failed disk delete must never also emit NoteDeleted (that would \
             tell the caller it's safe to ACK a genuine failure)"
        );
    }

    /// Audit 2026-12-14 (N1): callers of `force_reconnect_all` clone the engine
    /// out of `state.engine` and release the mutex, so it can run on an engine
    /// `stop()` already tore down. A stopped engine must stay silent: its event
    /// bridge outlives the stop and its "re-pair needed" peer statuses could
    /// overwrite the new roost's status dot for the same device.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn force_reconnect_all_is_silent_on_a_stopped_engine() {
        fn peer_statuses(rx: &mut tokio::sync::broadcast::Receiver<SyncEvent>) -> usize {
            let mut n = 0;
            while let Ok(event) = rx.try_recv() {
                if matches!(event, SyncEvent::PeerStatusChanged { .. }) {
                    n += 1;
                }
            }
            n
        }
        let (engine, _roost, _app) = setup_engine();
        let dev = DeviceId([0x51; 16]);
        engine
            .inner
            .peer_store
            .lock()
            .await
            .ensure_peer(dev, [0u8; 32], "Peer".into())
            .unwrap();

        // Control: a RUNNING engine reports why this record cannot be dialed.
        let mut rx = engine.events();
        engine.force_reconnect_all().await;
        assert!(
            peer_statuses(&mut rx) >= 1,
            "precondition: a live engine emits a peer status for an undialable record"
        );

        engine.stop().await.unwrap();
        let mut rx = engine.events();
        engine.force_reconnect_all().await;
        assert_eq!(
            peer_statuses(&mut rx),
            0,
            "a stopped engine must not emit peer statuses"
        );
    }

    /// Audit 2026-12-14 (F4): the wake / foreground reconnect pulled the queue
    /// with the plain call while holding `state.engine`, so a slow queue server
    /// stalled every save and sync IPC for as long as its timeouts, and `stop()`
    /// could not cancel it. `queue_pull_now` is a TRACKED task: `stop()` cancels
    /// it, so callers release the mutex. A server that never answers proves it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_pull_now_is_cancelled_by_stop_and_never_outlives_it() {
        let (b, _roost, _app) = setup_engine();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Accepts and then says nothing: every request just waits.
        let _silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let client = Arc::new(QueueClient::new(&url, b.identity_arc()).unwrap());
        *b.inner.queue_client.write().await = Some(client);

        let pulling = {
            let b = b.clone();
            tokio::spawn(async move { b.queue_pull_now().await })
        };
        // Let the pull get into its first request.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            !pulling.is_finished(),
            "the pull must be waiting on the silent server"
        );

        let stopped = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            b.stop().await.unwrap();
            pulling.await.unwrap();
        })
        .await;
        assert!(
            stopped.is_ok(),
            "stop() must cancel a queue pull in flight, not wait out the client's timeouts"
        );
    }

    /// R3-3 (per-note serialization). A queue adopt and a stream of local saves
    /// for the SAME note run concurrently. The per-note guard must:
    ///  (a) never deadlock — the whole race finishes well within the timeout
    ///      (a reentrant/mis-wired guard would hang here); and
    ///  (b) leave disk and DocStore CONSISTENT afterwards. Before the guard, a
    ///      queue adopt's commit→render span could interleave with a local
    ///      save's read→commit: the adopt commits, the local save commits +
    ///      lands on disk, then the adopt's stale render clobbers the disk — so
    ///      disk holds the remote text while the DocStore holds the local text.
    ///      The watcher would then re-ingest that stale render as a phantom
    ///      local edit and fan it to peers (silent CRDT data loss). With every
    ///      commit+disk op serialized per note, whichever op completes last
    ///      leaves the two in agreement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_local_save_and_queue_adopt_stay_consistent() {
        use crate::sync::engine::watcher::LocalChange;

        let (engine, roost, _app) = setup_engine();
        let note = NotePath("concurrent.md".into());
        let abs = roost.path().join("concurrent.md");

        // Seed a real on-disk file + DocStore doc so both paths mutate a
        // genuinely-existing note.
        std::fs::write(&abs, "seed\n").unwrap();
        engine
            .apply_local_change(&LocalChange::Modified {
                path: note.clone(),
                abs: abs.clone(),
            })
            .await
            .unwrap();

        // Contender 1: local saves — rewrite disk, then ingest, mirroring the
        // watcher path (editor writes the file → apply_local_change reads it).
        let e1 = engine.clone();
        let n1 = note.clone();
        let abs1 = abs.clone();
        let saver = tokio::spawn(async move {
            for i in 0..40 {
                std::fs::write(&abs1, format!("local edit {i}\n")).unwrap();
                e1.apply_local_change(&LocalChange::Modified {
                    path: n1.clone(),
                    abs: abs1.clone(),
                })
                .await
                .unwrap();
            }
        });

        // Contender 2: queue adopts of independent remote copies.
        let e2 = engine.clone();
        let n2 = note.clone();
        let adopter = tokio::spawn(async move {
            for i in 0..40 {
                let bytes = {
                    let mut d = NoteDoc::new(dev(9)).unwrap();
                    d.apply_markdown(&format!("remote adopt {i}\n")).unwrap();
                    d.save()
                };
                // Per-round Err is fine (merge/CAS outcomes vary under the
                // race); we assert on liveness + the final invariant only.
                let _ = e2.apply_queue_full_doc(dev(2), n2.clone(), &bytes).await;
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            saver.await.unwrap();
            adopter.await.unwrap();
        })
        .await
        .expect("per-note lock deadlocked: concurrent save + queue adopt never finished");

        // No watcher / no peers on this engine, so nothing writes the note after
        // the tasks join. The last completed op left disk and DocStore in
        // agreement — assert they didn't diverge.
        let on_disk = std::fs::read_to_string(&abs).unwrap();
        let in_store = {
            let store = engine.inner.doc_store.lock().await;
            store.load_or_create(&note).unwrap().render().unwrap()
        };
        assert_eq!(
            on_disk.trim_end(),
            in_store.trim_end(),
            "after concurrent local-save + queue-adopt, disk and DocStore diverged \
             — the per-note commit+disk serialization did not hold"
        );
    }

    /// R3-3 Finding-1 regression (delete commit+disk atomicity). A local delete
    /// races a queue adopt of a NON-deleted remote copy whose render would
    /// recreate the file. The delete command has already trashed the file;
    /// `mark_note_deleted` decides under the per-note guard whether the file is
    /// still absent. Afterwards disk must AGREE with the doc's deleted flag: a
    /// tombstoned note is never left present on disk (the resurrection bug the
    /// watcher would otherwise turn into an un-delete + fan-out). Either the
    /// delete wins (tombstone, the adopt then follows the tombstone) or the
    /// adopt's file is a newer file and wins (no tombstone, doc live, file
    /// present) — never a mix. (Finding 2: the commit no longer re-trashes a
    /// file it finds; it keeps it.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn delete_reconciles_disk_and_never_resurrects_under_race() {
        use crate::sync::engine::watcher::LocalChange;

        let (engine, roost, _app) = setup_engine();
        let note = NotePath("doomed.md".into());
        let abs = roost.path().join("doomed.md");

        std::fs::write(&abs, "content\n").unwrap();
        engine
            .apply_local_change(&LocalChange::Modified {
                path: note.clone(),
                abs: abs.clone(),
            })
            .await
            .unwrap();
        // The delete command trashed the file before it reaches the engine.
        std::fs::remove_file(&abs).unwrap();

        // Contender 1: delete — commits the tombstone if the file is still absent.
        let e1 = engine.clone();
        let n1 = note.clone();
        let deleter = tokio::spawn(async move {
            e1.mark_note_deleted(n1).await;
        });
        // Contender 2: queue adopt of a non-deleted remote copy — its render
        // would recreate the file on disk if it wins the interleave.
        let e2 = engine.clone();
        let n2 = note.clone();
        let adopter = tokio::spawn(async move {
            let bytes = {
                let mut d = NoteDoc::new(dev(9)).unwrap();
                d.apply_markdown("resurrected\n").unwrap();
                d.save()
            };
            let _ = e2.apply_queue_full_doc(dev(2), n2, &bytes).await;
        });

        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            deleter.await.unwrap();
            adopter.await.unwrap();
        })
        .await
        .expect("delete-vs-adopt deadlocked");

        // Invariant: disk presence matches the doc's deleted flag. Whichever op
        // ran last reconciled disk to the doc UNDER the guard, so they cannot
        // disagree.
        let deleted = {
            let store = engine.inner.doc_store.lock().await;
            store.load_or_create(&note).unwrap().is_deleted().unwrap()
        };
        let on_disk = abs.exists();
        assert_eq!(
            on_disk, !deleted,
            "disk presence must match the doc's deleted flag (deleted={deleted}, \
             on_disk={on_disk}) — a tombstoned note left on disk is the resurrection bug"
        );
    }

    // ── F5: out-of-order uploads ─────────────────────────────────────────

    // ── F6: per-roost mailbox ────────────────────────────────────────────
    //
    // One DEVICE can sync several roosts with the same peer device, and the
    // queue addresses a device. These tests build that world: device A and
    // device B each with a Work and a Personal roost (one shared NodeId per
    // device, one engine per roost, state dirs laid out like production so a
    // roost can read its siblings' peer registries).

    /// The one rule, in isolation: garbage goes at once; a frame another roost
    /// might open stays until it is older than a week, or is one of the oldest
    /// surplus beyond 256.
    #[test]
    fn f6_should_delete_unprocessable_keeps_foreign_frames_within_their_bounds() {
        use Unprocessable::*;
        let now = 10_000_000u64;
        let day = 24 * 60 * 60;
        // Garbage is deleted whatever its age or the kept count.
        for why in [NotAFrame, StrangerSender, Malformed] {
            assert!(should_delete_unprocessable(why, now, now, 0, 1), "{why:?}");
        }
        // Foreign: kept while fresh and under the bound.
        for why in [SenderOfAnotherRoost, CannotOpen] {
            assert!(!should_delete_unprocessable(why, now, now, 0, 1), "{why:?}");
            assert!(
                !should_delete_unprocessable(why, now - 7 * day, now, 0, 1),
                "{why:?}: exactly a week old is still kept"
            );
            assert!(
                should_delete_unprocessable(why, now - 7 * day - 1, now, 0, 1),
                "{why:?}: past a week goes"
            );
            // A queued_at in the future (clock skew) is never "old".
            assert!(!should_delete_unprocessable(why, now + day, now, 0, 1));
            // At the bound nothing is surplus; 4 over it, the 4 oldest are.
            let held = FOREIGN_FRAMES_KEPT_MAX;
            assert!((0..held).all(|r| !should_delete_unprocessable(why, now, now, r, held)));
            let held = FOREIGN_FRAMES_KEPT_MAX + 4;
            let deleted: Vec<usize> = (0..held)
                .filter(|&r| should_delete_unprocessable(why, now, now, r, held))
                .collect();
            assert_eq!(deleted, vec![0, 1, 2, 3], "{why:?}");
        }
    }

    /// F3 (queue twin of the live adopt): a queued FullDoc for the canonical
    /// key lands in the note's own file even when the roost holds it under the
    /// DECOMPOSED spelling (no second file under the other spelling), and the
    /// text another app wrote there since is kept as a conflict copy first.
    /// Any volume: where the spellings are one file the assertions still hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_queue_adopt_over_a_decomposed_file_keeps_its_name_and_its_old_text() {
        use crate::sync::crdt::NoteDoc;
        let (engine, roost, _app) = setup_engine();
        let key = NotePath("caf\u{e9}.md".into());
        let file = roost.path().join("cafe\u{301}.md");
        std::fs::write(&file, "old").unwrap();
        assert_eq!(engine.scan_roost().await.unwrap(), 1);
        // Another app edits the file; we haven't ingested that yet.
        std::fs::write(&file, "old + edited in another app").unwrap();
        let base = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&key)
            .unwrap()
            .save();
        let mut remote = NoteDoc::load(&base, dev(2)).unwrap();
        remote.apply_markdown("new from the peer").unwrap();
        engine
            .apply_queue_full_doc(dev(2), key.clone(), &remote.save())
            .await
            .unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new from the peer");
        let md_files: Vec<_> = std::fs::read_dir(roost.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
            .collect();
        assert_eq!(md_files.len(), 2, "the note + one conflict copy, no twin");
        let copies: Vec<String> = md_files
            .iter()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("caf\u{e9}.conflict-")
            })
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["old + edited in another app".to_string()]);
    }

    // ── G-C (audit F5-1): the `held` revision a queue server reports is ──────
    // ── untrusted input ───────────────────────────────────────────────────────

    /// Audit round A, finding 2, queue twin: a queued FullDoc for a note the
    /// user deleted arrives between the trash and the tombstone commit. The
    /// adopt must not render the missing file back; the commit then tombstones
    /// the note, the file stays gone, and no event announces a write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ga_a_queue_adopt_between_the_trash_and_the_commit_does_not_undo_the_delete() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("n.md".into());
        let file = roost.path().join("n.md");
        std::fs::write(&file, "base\n").unwrap();
        engine
            .notify_local_write(note.clone(), "base\n".into())
            .await;
        // A peer's edit of the same note, built from our copy.
        let remote = {
            let mut ours = engine
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(&note)
                .unwrap();
            let mut theirs = NoteDoc::load(&ours.save(), dev(9)).unwrap();
            theirs.apply_markdown("base\nfrom the peer\n").unwrap();
            theirs.save()
        };
        let mut events = engine.events();
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(&file).unwrap();

        // The adopt lands in the gap.
        engine
            .apply_queue_full_doc(dev(2), note.clone(), &remote)
            .await
            .unwrap();
        assert!(!file.exists(), "the queue adopt recreated the deleted note");

        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;

        assert!(!file.exists());
        assert!(engine.note_is_tombstoned(&note).await.unwrap());
        assert!(!engine.delete_intents().contains(&note));
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert!(!file.exists());
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, SyncEvent::NoteWritten { ref path } if path == "n.md"),
                "a write was announced for the deleted note"
            );
        }

        // Control: the SAME adopt with no delete pending does recreate a file
        // that is missing (so the check above is what held it back).
        let other = NotePath("m.md".into());
        std::fs::write(roost.path().join("m.md"), "base\n").unwrap();
        engine
            .notify_local_write(other.clone(), "base\n".into())
            .await;
        let remote = {
            let mut ours = engine
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(&other)
                .unwrap();
            let mut theirs = NoteDoc::load(&ours.save(), dev(9)).unwrap();
            theirs.apply_markdown("base\nfrom the peer\n").unwrap();
            theirs.save()
        };
        std::fs::remove_file(roost.path().join("m.md")).unwrap();
        engine
            .apply_queue_full_doc(dev(2), other, &remote)
            .await
            .unwrap();
        assert!(
            roost.path().join("m.md").exists(),
            "control: no intent, so it renders"
        );
    }

    /// Audit round D, F2 (queue twin of live FullDoc adopt): a divergent queued
    /// FullDoc arrives for a note inside a folder the user deleted while its
    /// delete intent is open. No `.conflict-` file may be written and the
    /// deleted folder must not be re-created.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f2_queue_divergent_adopt_on_deleted_note_writes_no_conflict_copy() {
        let (engine, roost, _app) = setup_engine();
        let note = NotePath("gone_q/a.md".into());
        std::fs::create_dir_all(roost.path().join("gone_q")).unwrap();
        std::fs::write(roost.path().join("gone_q/a.md"), "local fork\n").unwrap();
        let local_doc = {
            let mut seeded = NoteDoc::seed_from_markdown(&note.0, "local fork\n").unwrap();
            engine
                .inner
                .doc_store
                .lock()
                .await
                .save(&note, &mut seeded)
                .unwrap();
            seeded
        };
        let our_dev = engine.inner.doc_store.lock().await.device_id();
        let mut peer_doc = NoteDoc::seed_from_markdown(&note.0, "remote\n").unwrap();
        for suffix in 0..64 {
            let candidate =
                NoteDoc::seed_from_markdown(&note.0, &format!("remote fork {suffix}\n")).unwrap();
            if !crate::sync::engine::peer::keeps_its_copy(&local_doc, &candidate, our_dev, dev(2)) {
                peer_doc = candidate;
                break;
            }
        }
        assert!(!crate::sync::engine::peer::keeps_its_copy(
            &local_doc,
            &peer_doc,
            our_dev,
            dev(2)
        ));

        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_dir_all(roost.path().join("gone_q")).unwrap();

        engine
            .apply_queue_full_doc(dev(2), note.clone(), &peer_doc.save())
            .await
            .unwrap();
        assert!(
            !roost.path().join("gone_q").exists(),
            "queue divergent adopt on a deleted note must not re-make the folder or write a conflict copy"
        );

        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;
        assert!(engine.note_is_tombstoned(&note).await.unwrap());
        assert!(!roost.path().join("gone_q").exists());
    }
}

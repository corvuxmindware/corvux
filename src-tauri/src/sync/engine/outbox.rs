//! Durable-outbox operations on `SyncEngine`.
//!
//! The outbox makes store-and-forward delivery survive failure. The old
//! path was best-effort: a queue push that failed (network down, server
//! unreachable) was logged and dropped, so the change waited for the next
//! local edit to that same note to get another shot. Now every offline
//! delivery is recorded as a durable intent *before* it's attempted
//! (write-ahead), retried on a timer with exponential backoff, and only
//! cleared once the queue server accepts it.
//!
//! Intents store no payload — see [`OutboxStore`](crate::sync::store::outbox_store)
//! for why. Delivery regenerates the ciphertext from the canonical DocStore
//! via [`try_queue_push`](super::engine::SyncEngine::try_queue_push).

use std::collections::HashMap;
use std::time::Duration;

use tracing::{debug, info, warn};

use crate::sync::identity::DeviceId;
use crate::sync::protocol::NotePath;
use crate::sync::store::outbox_store::SettleOutcome;

use super::engine::SyncEngine;
use super::peer::PeerHandle;
use super::state::SyncEvent;
use super::util::{clone_handle, now_millis};

/// Queue pushes in flight at once (see `attempt_outbox_delivery`). Small on
/// purpose: each may hold a socket, and the queue is one host.
pub(super) const QUEUE_PUSH_CONCURRENCY: usize = 4;

/// F5: at most ONE upload per `(peer, note)` is in flight at a time.
///
/// The queue server replaces the pending row for a `(sender, dedup key)` in
/// ARRIVAL order. Two uploads for the same note racing each other can land
/// the wrong way round: the newer one finishes first and clears the outbox
/// intent, then the older one lands last and replaces it, so the recipient
/// gets the OLD text while the sender shows nothing pending. Different notes
/// stay concurrent (the [`QUEUE_PUSH_CONCURRENCY`] slots are untouched).
///
/// A request for a key that is already in flight does not start an upload; it
/// marks the key "asked again" and the owner, after its upload settles, goes
/// round once more and pushes the latest copy (see
/// [`SyncEngine::attempt_outbox_delivery`]). The claim is an RAII guard, so a
/// future dropped by `stop()` or the `select!` that cancels it, or a panic,
/// can never leave a key stuck.
#[derive(Default)]
pub(super) struct PushClaims {
    /// Claimed keys; the value is "someone asked again while it was held".
    keys: std::sync::Mutex<HashMap<(DeviceId, NotePath), bool>>,
}

/// One held claim. Dropping it frees the key (unless [`Self::next_round`]
/// already did).
pub(super) struct PushClaim<'a> {
    claims: &'a PushClaims,
    key: (DeviceId, NotePath),
    released: bool,
}

impl PushClaims {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(DeviceId, NotePath), bool>> {
        // The map is only ever mutated in small, panic-free steps; a poisoned
        // lock still holds a consistent map.
        self.keys.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Claim `(device, note)`. `None` = another upload already owns it; that
    /// owner is told to go round again.
    pub(super) fn claim(&self, device: DeviceId, note: &NotePath) -> Option<PushClaim<'_>> {
        use std::collections::hash_map::Entry;
        // F3: claimed by the canonical note identity, so two spellings of one
        // name cannot run two uploads of one note at once.
        let key = (device, note.clone().into_canonical());
        match self.lock().entry(key.clone()) {
            Entry::Occupied(mut held) => {
                *held.get_mut() = true;
                None
            }
            Entry::Vacant(free) => {
                free.insert(false);
                Some(PushClaim {
                    claims: self,
                    key,
                    released: false,
                })
            }
        }
    }

    /// Number of keys currently claimed (tests, diagnostics).
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.lock().len()
    }
}

impl PushClaim<'_> {
    /// End of one round. Returns `true` (staying the owner, flag cleared) if a
    /// newer request arrived meanwhile or `force` is set; otherwise frees the
    /// key — in the same critical section that read the flag, so a request
    /// can't slip in between "nobody asked" and "released" and be left with
    /// no owner — and returns `false`.
    pub(super) fn next_round(&mut self, force: bool) -> bool {
        let mut keys = self.claims.lock();
        match keys.get_mut(&self.key) {
            Some(again) if *again || force => {
                *again = false;
                true
            }
            _ => {
                keys.remove(&self.key);
                self.released = true;
                false
            }
        }
    }
}

impl Drop for PushClaim<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.claims.lock().remove(&self.key);
        }
    }
}

/// After a failed push to a peer, its other pushes are skipped for this long
/// (they stay durable in the outbox; the 60 s drainer retries when due).
pub(super) const QUEUE_PEER_HOLDOFF: Duration = Duration::from_secs(30);

/// How often the periodic drainer re-attempts due outbox entries. Shorter
/// than the queue *pull* interval (5m): a push that failed on a transient
/// blip should recover within a minute, while per-entry backoff (30s → 1h)
/// keeps a genuinely-offline peer from being hammered.
pub(super) const OUTBOX_DRAIN_INTERVAL: Duration = Duration::from_secs(60);

impl SyncEngine {
    /// Enqueue a single (peer, note) delivery intent and kick an immediate
    /// attempt. Used by the live fan-out paths when a connected peer's
    /// channel closes mid-send — that change would otherwise be dropped
    /// (the old "peer channel closed, dropping change" hole). No-op when no
    /// queue client is installed or the peer can't receive queue messages
    /// (no NodeId / per-pair key / pinned roost id — `PeerRecord::queue_route`).
    pub(super) async fn enqueue_outbox_for_peer(&self, device: DeviceId, note: NotePath) {
        if self.inner.queue_client.read().await.is_none() {
            return;
        }
        let deliverable = {
            let store = self.inner.peer_store.lock().await;
            store.get(device).is_some_and(|r| r.queue_route().is_some())
        };
        if !deliverable {
            return;
        }
        let attempt_now = {
            let mut outbox = self.inner.outbox.lock().await;
            match outbox.enqueue(device, &note, now_millis()) {
                Ok(due) => due,
                Err(e) => {
                    warn!(error = %e, "enqueue_outbox_for_peer: persist failed");
                    return;
                }
            }
        };
        self.emit_outbox_status().await;
        // Only attempt immediately when the intent is new or its backoff has
        // elapsed; otherwise the periodic drainer picks it up when due.
        if attempt_now {
            let engine = self.clone();
            // SYN-I4/B7: tracked + cancel-aware (twin of the fanout outbox push).
            self.spawn_tracked(move |token| async move {
                tokio::select! {
                    _ = token.cancelled() => {}
                    _ = engine.attempt_outbox_delivery(device, note) => {}
                }
            });
        }
    }

    /// Attempt to deliver one outbox entry through the queue. On success
    /// (`try_queue_push` returns `Ok(true)`) the entry is cleared; on any
    /// failure the attempt counter is bumped and the backoff advances.
    ///
    /// At most [`QUEUE_PUSH_CONCURRENCY`] run at once, whoever calls (the two
    /// spawning fan-outs and the drainer): each push can hold its own socket.
    /// Waiting callers are cancel-safe — the spawners `select!` on the engine
    /// token, and the intent stays durable in the outbox either way.
    ///
    /// After the wait, the attempt is re-validated: skipped if the engine
    /// stopped, if this peer's last push failed within
    /// [`QUEUE_PEER_HOLDOFF`], or if the intent is no longer due (delivered,
    /// or backed off by another attempt). Skipped intents stay in the outbox
    /// and the drainer retries them when due.
    ///
    /// F5 — one upload per `(peer, note)` ([`PushClaims`]): this is the ONLY
    /// path that uploads (the drainer, both fan-outs and the intent enqueue
    /// all end here; `try_queue_push` has no other production caller, which
    /// `sync_invariants::f5_*` pins). If the key is already in flight this
    /// returns at once after marking it "asked again"; the owner then pushes
    /// the latest copy when its upload settles. The claim is taken BEFORE the
    /// slot wait, so duplicate requests never queue for slots, and each round
    /// takes a slot of its own so other notes' uploads interleave.
    pub(super) async fn attempt_outbox_delivery(&self, device: DeviceId, note: NotePath) {
        self.deliver_claimed(device, note, true).await;
    }

    /// Claim the key, then upload rounds until nothing newer is waiting.
    async fn deliver_claimed(&self, device: DeviceId, note: NotePath, revalidate: bool) {
        let Some(mut claim) = self.inner.queue_push_claims.claim(device, &note) else {
            debug!(
                "queue push already in flight for this note; it re-reads the latest copy when done"
            );
            return;
        };
        loop {
            let Ok(slot) = self.inner.queue_push_slots.acquire().await else {
                return; // never closed; nothing to do if it were
            };
            if revalidate && !self.push_still_wanted(device, &note).await {
                drop(slot);
                // This round is skipped, but a request that arrived while we
                // waited (a fresh edit's intent, enqueued AFTER the check above
                // read "not due", whose own attempt found the key claimed and
                // could only mark it "asked again") must not be thrown away
                // with the claim: `next_round(false)` frees the key in the same
                // critical section that reads the mark and says whether one is
                // set. Then go round once more, which re-checks with fresh
                // state. Bounded: the mark is cleared, so a round that is
                // skipped again with nobody new asking frees the key.
                if claim.next_round(false) {
                    continue;
                }
                return;
            }
            let newer_arrived = self.push_outbox_entry(device, note.clone()).await;
            drop(slot);
            // Another round if a request came in while we pushed, or the push
            // itself settled as superseded (an enqueue that made no attempt).
            if !claim.next_round(newer_arrived) {
                return;
            }
        }
    }

    /// The re-check after a slot wait: engine still running, peer not held
    /// off, intent still pending and due.
    async fn push_still_wanted(&self, device: DeviceId, note: &NotePath) -> bool {
        if self.is_stopped() || self.queue_peer_held_off(device) {
            return false;
        }
        self.inner
            .outbox
            .lock()
            .await
            .is_due(device, note, now_millis())
    }

    /// The push itself. Callers hold a `queue_push_slots` permit and the
    /// key's [`PushClaim`]. Returns `true` when the intent was settled as
    /// superseded: a newer edit was enqueued while this push was in flight
    /// and is still waiting, so the caller should go round again.
    async fn push_outbox_entry(&self, device: DeviceId, note: NotePath) -> bool {
        // Read the intent's generation BEFORE `try_queue_push` snapshots the
        // doc. A local edit commits to the DocStore before it enqueues, so an
        // enqueue seen here is covered by the snapshot; one that lands after
        // this read bumps the generation, and settling below then keeps the
        // intent instead of clearing an edit this push didn't carry.
        let Some(generation) = self.inner.outbox.lock().await.generation(device, &note) else {
            return false; // delivered or cleared meanwhile
        };
        match self.try_queue_push(device, note.clone()).await {
            Ok(true) => {
                self.set_queue_peer_failed(device, false);
                // Against an older server that cannot enforce `x-corvux-rev`,
                // if an earlier push for this note timed out ambiguously within
                // `AMBIGUOUS_UPLOAD_WINDOW`, that stale request could still
                // land late and overwrite what we just pushed. Keep the outbox
                // intent for one confirmation re-push after the window and tell
                // the user — never silently report 0 pending while uncertain.
                if let Some(delay) = self.old_server_confirmation_delay(device, &note).await {
                    let next_at = now_millis().saturating_add(delay.as_millis() as u64);
                    {
                        let mut outbox = self.inner.outbox.lock().await;
                        let _ = outbox.defer_confirmation(device, &note, next_at);
                    }
                    let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                        path: note.0.clone(),
                        reason: "This queue server is an older version that cannot guarantee upload order after a timeout. Corvux will re-send this note shortly to confirm the latest version wins.".into(),
                    });
                    self.emit_outbox_status().await;
                    return false;
                }
                self.clear_ambiguous_push(device, &note).await;
                matches!(
                    self.settle_successful_push(device, &note, generation).await,
                    SettleOutcome::Superseded
                )
            }
            // `Ok(false)` = push failed / peer not deliverable; `Err` =
            // encode/crypto failure. Either way back off and retry later;
            // a permanently-stuck entry is eventually TTL-reaped in drain.
            Ok(false) | Err(_) => {
                self.set_queue_peer_failed(device, true);
                let mut outbox = self.inner.outbox.lock().await;
                let _ = outbox.record_failure(device, &note, now_millis());
                false
            }
        }
    }

    /// Clear the intent a successful push covered, unless a newer edit was
    /// enqueued after the push read `generation` (then it stays, due now).
    pub(super) async fn settle_successful_push(
        &self,
        device: DeviceId,
        note: &NotePath,
        generation: u64,
    ) -> SettleOutcome {
        let outcome = {
            let mut outbox = self.inner.outbox.lock().await;
            outbox
                .remove_if_generation(device, note, generation, now_millis())
                .unwrap_or(SettleOutcome::Absent)
        };
        match outcome {
            SettleOutcome::Removed => self.emit_outbox_status().await,
            SettleOutcome::Superseded => {
                debug!("queue push superseded by a newer edit; intent kept for re-push");
            }
            SettleOutcome::Absent => {}
        }
        outcome
    }

    /// Did a push to `device` fail within [`QUEUE_PEER_HOLDOFF`]?
    pub(super) fn queue_peer_held_off(&self, device: DeviceId) -> bool {
        let failed_at = self
            .inner
            .queue_peer_failed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        failed_at
            .get(&device)
            .is_some_and(|at| at.elapsed() < QUEUE_PEER_HOLDOFF)
    }

    pub(super) fn set_queue_peer_failed(&self, device: DeviceId, failed: bool) {
        let mut failed_at = self
            .inner
            .queue_peer_failed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if failed {
            failed_at.insert(device, std::time::Instant::now());
        } else {
            failed_at.remove(&device);
        }
    }

    /// Durably remember (in `outbox.bin`) that a queue upload for `(device, note)`
    /// ended in an ambiguous transport error (e.g. request timeout — the request
    /// may still reach an older server late, even across an app restart).
    pub(super) async fn record_ambiguous_push(&self, device: DeviceId, note: &NotePath) {
        let mut outbox = self.inner.outbox.lock().await;
        if let Err(e) = outbox.record_ambiguous(device, note, now_millis()) {
            warn!(error = %e, "outbox: could not persist ambiguous-push marker");
        }
    }

    async fn clear_ambiguous_push(&self, device: DeviceId, note: &NotePath) {
        let mut outbox = self.inner.outbox.lock().await;
        if let Err(e) = outbox.clear_ambiguous(device, note) {
            warn!(error = %e, "outbox: could not clear ambiguous-push marker");
        }
    }

    /// If the queue server does NOT advertise `rev` capability AND an earlier
    /// push for `(device, note)` timed out ambiguously within
    /// `OutboxStore::AMBIGUOUS_UPLOAD_WINDOW_MS` (persisted across restarts),
    /// return the remaining wait before a confirmation push can safely settle
    /// the intent.
    async fn old_server_confirmation_delay(
        &self,
        device: DeviceId,
        note: &NotePath,
    ) -> Option<Duration> {
        let supports_rev = self
            .inner
            .queue_client
            .read()
            .await
            .as_ref()
            .is_some_and(|c| c.observed_caps().revisions);
        if supports_rev {
            return None;
        }
        let rem_ms =
            self.inner
                .outbox
                .lock()
                .await
                .ambiguous_remaining_ms(device, note, now_millis())?;
        Some(Duration::from_millis(rem_ms))
    }

    /// The user's "Retry pending now": one [`Self::drain_outbox`] pass run as a
    /// TRACKED engine task and awaited. Called without holding `state.engine`
    /// (pushes queue behind the push slots, which would block sync_stop /
    /// unpair), so it must be one of the tasks `stop()` cancels and waits for:
    /// otherwise an in-flight push could finish after a stop and flush the old
    /// engine's outbox over a restarted engine's file.
    pub async fn drain_outbox_now(&self) {
        let engine = self.clone();
        let pass = self.spawn_tracked(move |token| async move {
            // `biased`: on an engine that was stopped before this task got to
            // run the token is already cancelled, and an unbiased select could
            // still pick `drain_outbox` and flush the OLD engine's outbox over
            // a restarted engine's file.
            tokio::select! {
                biased;
                _ = token.cancelled() => {}
                _ = engine.drain_outbox() => {}
            }
        });
        if let Err(e) = pass.await {
            // A panicked drain is a failure, not "nothing pending" (SYN-I5).
            warn!(error = %e, "drain_outbox_now: the drain task panicked");
        }
    }

    /// iOS suspension grace (`lifecycle::begin_suspend_grace`): while the
    /// process still runs, redeliver live changes a full control channel dropped
    /// and make one outbox pass.
    ///
    /// Deliberately does NOT take the note-lock barrier (`block_all`): that is
    /// an exclusive wait whose documented precondition is "peer tasks already
    /// stopped" (`reset_docstore`), and on a live engine a queued writer makes
    /// every new `lock()` — including the user's own last save — wait behind the
    /// slowest in-flight commit+render (audit 2026-12-14, F2). Nothing here is
    /// needed for durability: the outbox, render journal and DocStore are on
    /// disk at every step and the next foreground retries. It only gets
    /// delivery done early. With the default strict-P2P setup there is no queue,
    /// so `drain_outbox` is a no-op and this is little more than a nudge —
    /// the grace's real value there is the settle delay that lets the webview's
    /// last `saveAllTabs` reach the Rust save path.
    ///
    /// Returns at once on a stopped engine, and is safe to cancel at any
    /// `.await` (the caller's budget does exactly that).
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))] // called by the iOS suspension grace
    pub async fn settle_before_suspend(&self) {
        if self.is_stopped() {
            return;
        }
        self.drain_live_pending().await;
        self.drain_outbox_now().await;
    }

    /// Reap expired entries, then re-attempt every entry whose backoff has
    /// elapsed. Called on a timer, at queue-client install (startup), and is
    /// safe to invoke manually. No-op in strict-P2P mode (no queue client).
    pub async fn drain_outbox(&self) {
        if self.is_stopped() || self.inner.queue_client.read().await.is_none() {
            return;
        }
        let now = now_millis();
        let ttl_ms = crate::sync::queue::protocol::DEFAULT_MESSAGE_TTL_SECS * 1000;
        let cutoff = now.saturating_sub(ttl_ms);
        let (due, reaped) = {
            let mut outbox = self.inner.outbox.lock().await;
            let reaped = outbox.reap(cutoff);
            if reaped > 0 {
                info!(reaped, "drain_outbox: reaped expired outbox entries");
            }
            (outbox.due(now), reaped)
        };
        if due.is_empty() {
            // Even with nothing due, a reap changed the pending count — keep
            // the UI indicator honest.
            if reaped > 0 {
                self.emit_outbox_status().await;
            }
            return;
        }
        debug!(count = due.len(), "drain_outbox: attempting delivery");
        for (device, note) in due {
            // Belt and braces: every drain runs as a tracked task and is
            // cancelled by stop(); don't even start another push once stopped.
            if self.is_stopped() {
                break;
            }
            self.attempt_outbox_delivery(device, note).await;
        }
        self.emit_outbox_status().await;
    }

    /// Record a `(peer, note)` whose *live* fan-out send was dropped (control
    /// channel full or peer task gone), so the reconnect supervisor can
    /// redeliver it over the control channel. Coalesced by construction —
    /// repeated edits to one note collapse to a single entry per peer. Unlike
    /// [`enqueue_outbox_for_peer`](Self::enqueue_outbox_for_peer) this is NOT
    /// queue-gated, so it also covers the default strict-P2P / no-queue config
    /// where the outbox is inert. See [`live_pending`](super::engine::SyncEngineInner::live_pending).
    pub(super) async fn record_live_pending(&self, device: DeviceId, note: NotePath) {
        self.inner
            .live_pending
            .lock()
            .await
            .entry(device)
            .or_default()
            .insert(note.into_canonical());
    }

    /// Redeliver changes whose live send was dropped by a momentarily-full peer
    /// control channel. NOT queue-gated — this is the strict-P2P counterpart to
    /// [`drain_outbox`](Self::drain_outbox). For every currently-connected peer
    /// with pending paths, re-poke its control channel with
    /// `PeerControl::MarkDirty`; a path that sends cleanly is cleared, while a
    /// still-full channel keeps it for the next tick. Disconnected peers are
    /// skipped — they converge via `NoteList` on reconnect, and `register_peer`
    /// clears their entries then. Called every reconnect-supervisor tick.
    pub(super) async fn drain_live_pending(&self) {
        // Snapshot the pending map so we never hold its lock across a send.
        let snapshot: Vec<(DeviceId, Vec<NotePath>)> = {
            let map = self.inner.live_pending.lock().await;
            if map.is_empty() {
                return;
            }
            map.iter()
                .map(|(device, paths)| (*device, paths.iter().cloned().collect()))
                .collect()
        };
        // Connected peers only. Snapshot handles (cheap Arc/sender clones) so we
        // don't hold the peers lock across the control-channel sends either.
        let connected: HashMap<DeviceId, PeerHandle> = self
            .inner
            .peers
            .read()
            .await
            .iter()
            .map(|(device, handle)| (*device, clone_handle(handle)))
            .collect();

        for (device, paths) in snapshot {
            let Some(handle) = connected.get(&device) else {
                continue;
            };
            for path in paths {
                if handle.send_mark_dirty(path.clone()).is_ok() {
                    // Delivered to the peer task — clear the intent. On failure
                    // (channel still full / peer just dropped) leave it for the
                    // next tick.
                    let mut map = self.inner.live_pending.lock().await;
                    if let Some(set) = map.get_mut(&device) {
                        set.remove(&path);
                        if set.is_empty() {
                            map.remove(&device);
                        }
                    }
                }
            }
        }
    }

    /// Pending-delivery counts per peer, for the sync status surface.
    pub async fn outbox_pending_by_peer(&self) -> Vec<(DeviceId, u32)> {
        self.inner
            .outbox
            .lock()
            .await
            .pending_by_peer()
            .into_iter()
            .map(|(id, count)| (DeviceId(id), count))
            .collect()
    }

    /// Total pending outbox entries across all peers.
    pub async fn outbox_pending_total(&self) -> u32 {
        self.inner.outbox.lock().await.len() as u32
    }

    /// Broadcast the current pending total so the UI can show a "syncing /
    /// N waiting" indicator without polling.
    pub(super) async fn emit_outbox_status(&self) {
        let total = self.inner.outbox.lock().await.len() as u32;
        let _ = self.inner.events.send(SyncEvent::OutboxChanged {
            total_pending: total,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(n: u8) -> DeviceId {
        DeviceId([n; 16])
    }
    fn note(p: &str) -> NotePath {
        NotePath(p.into())
    }

    /// F5: one claim per key; a second request for it does not get one, it
    /// tells the owner to go round again (once), and the key frees only when
    /// a round ends with nobody having asked.
    #[test]
    fn f5_a_key_has_one_owner_and_a_second_request_asks_it_to_go_round_again() {
        let claims = PushClaims::default();
        let mut owner = claims.claim(dev(1), &note("a.md")).expect("first claim");
        assert!(
            claims.claim(dev(1), &note("a.md")).is_none(),
            "already held"
        );
        assert!(claims.claim(dev(1), &note("a.md")).is_none(), "still held");
        // Asked (twice) meanwhile: one more round, flag cleared.
        assert!(owner.next_round(false));
        // Nobody asked during that round: released.
        assert!(!owner.next_round(false));
        assert_eq!(claims.held(), 0);
        // The key is free again, and a fresh claim is an owner of its own.
        let _next = claims
            .claim(dev(1), &note("a.md"))
            .expect("claim after release");
        assert_eq!(claims.held(), 1);
    }

    /// A push that settles as superseded forces another round although no
    /// request arrived (an enqueue that made no attempt of its own).
    #[test]
    fn f5_a_superseded_push_forces_another_round() {
        let claims = PushClaims::default();
        let mut owner = claims.claim(dev(1), &note("a.md")).unwrap();
        assert!(owner.next_round(true), "forced");
        assert!(!owner.next_round(false), "then nothing more to do");
    }

    /// Different notes, and the same note for different peers, never share a
    /// claim: unrelated uploads stay concurrent.
    #[test]
    fn f5_other_keys_are_independent() {
        let claims = PushClaims::default();
        let _a = claims.claim(dev(1), &note("a.md")).unwrap();
        let _b = claims.claim(dev(1), &note("b.md")).expect("other note");
        let _c = claims.claim(dev(2), &note("a.md")).expect("other peer");
        assert_eq!(claims.held(), 3);
    }

    /// A claim dropped without finishing (the future was cancelled by `stop()`
    /// or a `select!`) frees the key.
    #[test]
    fn f5_dropping_a_claim_frees_the_key() {
        let claims = PushClaims::default();
        let claim = claims.claim(dev(1), &note("a.md")).unwrap();
        assert_eq!(claims.held(), 1);
        drop(claim);
        assert_eq!(claims.held(), 0);
        assert!(claims.claim(dev(1), &note("a.md")).is_some());
    }

    /// A panic while the claim is held (unwinding) frees the key too, and does
    /// not poison the claim map for everyone else.
    #[test]
    fn f5_a_panic_while_claimed_frees_the_key() {
        let claims = PushClaims::default();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _claim = claims.claim(dev(1), &note("a.md")).unwrap();
            panic!("the upload blew up");
        }));
        assert!(outcome.is_err());
        assert_eq!(claims.held(), 0, "the key must not stay stuck");
        assert!(claims.claim(dev(1), &note("a.md")).is_some());
        assert!(claims.claim(dev(1), &note("b.md")).is_some());
    }

    /// A claim finished normally must not free a claim that someone else took
    /// in the meantime when it is dropped afterwards.
    #[test]
    fn f5_a_finished_claim_does_not_free_a_newer_owners_key() {
        let claims = PushClaims::default();
        let mut first = claims.claim(dev(1), &note("a.md")).unwrap();
        assert!(!first.next_round(false), "released");
        let _second = claims.claim(dev(1), &note("a.md")).expect("new owner");
        drop(first); // runs Drop after next_round released the key
        assert_eq!(claims.held(), 1, "the new owner's claim is untouched");
    }
}

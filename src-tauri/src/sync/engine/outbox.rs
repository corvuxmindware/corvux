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
    pub(super) async fn attempt_outbox_delivery(&self, device: DeviceId, note: NotePath) {
        let Ok(_slot) = self.inner.queue_push_slots.acquire().await else {
            return; // never closed; nothing to do if it were
        };
        if self.is_stopped() || self.queue_peer_held_off(device) {
            return;
        }
        if !self
            .inner
            .outbox
            .lock()
            .await
            .is_due(device, &note, now_millis())
        {
            return;
        }
        self.push_outbox_entry(device, note).await;
    }

    /// The push itself. Callers hold a `queue_push_slots` permit.
    async fn push_outbox_entry(&self, device: DeviceId, note: NotePath) {
        // Read the intent's generation BEFORE `try_queue_push` snapshots the
        // doc. A local edit commits to the DocStore before it enqueues, so an
        // enqueue seen here is covered by the snapshot; one that lands after
        // this read bumps the generation, and settling below then keeps the
        // intent instead of clearing an edit this push didn't carry.
        let Some(generation) = self.inner.outbox.lock().await.generation(device, &note) else {
            return; // delivered or cleared meanwhile
        };
        match self.try_queue_push(device, note.clone()).await {
            Ok(true) => {
                self.set_queue_peer_failed(device, false);
                self.settle_successful_push(device, &note, generation).await;
            }
            // `Ok(false)` = push failed / peer not deliverable; `Err` =
            // encode/crypto failure. Either way back off and retry later;
            // a permanently-stuck entry is eventually TTL-reaped in drain.
            Ok(false) | Err(_) => {
                self.set_queue_peer_failed(device, true);
                let mut outbox = self.inner.outbox.lock().await;
                let _ = outbox.record_failure(device, &note, now_millis());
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
    ) {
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

    /// The user's "Retry pending now": one [`Self::drain_outbox`] pass run as a
    /// TRACKED engine task and awaited. Called without holding `state.engine`
    /// (pushes queue behind the push slots, which would block sync_stop /
    /// unpair), so it must be one of the tasks `stop()` cancels and waits for:
    /// otherwise an in-flight push could finish after a stop and flush the old
    /// engine's outbox over a restarted engine's file.
    pub async fn drain_outbox_now(&self) {
        let engine = self.clone();
        let pass = self.spawn_tracked(move |token| async move {
            tokio::select! {
                _ = token.cancelled() => {}
                _ = engine.drain_outbox() => {}
            }
        });
        let _ = pass.await;
    }

    /// Reap expired entries, then re-attempt every entry whose backoff has
    /// elapsed. Called on a timer, at queue-client install (startup), and is
    /// safe to invoke manually. No-op in strict-P2P mode (no queue client).
    pub async fn drain_outbox(&self) {
        if self.inner.queue_client.read().await.is_none() {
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
            .insert(note);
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

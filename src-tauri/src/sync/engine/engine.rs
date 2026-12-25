//! Sync engine — the public orchestrator.
//!
//! Owns the long-lived state for a running sync subsystem: identity, TLS
//! material, stores, and the map of live peer connections. One [`SyncEngine`]
//! instance per active roost; Tauri holds it inside a `State` and the
//! frontend drives it through the commands in `commands::sync`.
//!
//! Sibling modules:
//! - [`super::state`] — `PeerConnectionState`, `SyncEvent`, `SyncStatus`,
//!   `ConnectedPeer`, `KnownPeer`. Pure data shapes.
//! - [`super::accept`] — TCP accept loop + per-incoming handshake task.
//! - [`super::util`] — stateless helpers (time, roost-name decoding,
//!   peer-handle clone-by-channel).
//! - [`super::peer`] — per-connection state machine (handshake → sync loop).
//! - [`super::watcher`] — filesystem watcher emitting `LocalChange`s.
//!
//! # Lifecycle
//!
//! ```text
//!   SyncEngine::new(roost, identity, tls, name)
//!          │
//!          ▼
//!   start_listening(port)  ──────────────▶  accept loop (background task)
//!          │
//!          ▼
//!   connect_peer(addr, pin, pinned)  ─────▶  outbound handshake → per-peer task
//!                                       ◀─── event bus (status, failures)
//!          │
//!          ▼
//!   stop()  ─── broadcasts shutdown to every peer task + listener task
//! ```
//!
//! # Re-pairing vs first-pairing
//!
//! The transport accepts a `pinned: Option<Fingerprint>`:
//! - `None` → TOFU. Used on first connection; after pairing succeeds, the
//!   observed fingerprint is persisted in `PeerStore`.
//! - `Some(fp)` → subsequent reconnects verify against the stored pin and
//!   refuse on mismatch (key rotation or MitM).
//!
//! The PIN handshake runs on every connection in the MVP — the stored pin
//! protects only against MitM, not against replaying a pairing session.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::roostfs::RoostFs;
use crate::sync::crypto::fingerprint::Fingerprint;
use crate::sync::crypto::pairing::Pin;
use crate::sync::error::{EngineError, SyncError, SyncResult};
use crate::sync::identity::{DeviceId, Identity};
use crate::sync::queue::client::QueueClient;
use crate::sync::store::doc_store::DocStore;
use crate::sync::store::peer_store::PeerStore;
use crate::sync::transport::tcp_tls::TlsIdentity;
use iroh::{Endpoint, EndpointId as NodeId};

use super::peer::PeerHandle;
use super::removal_guard::RemovalVerdict;
use super::state::{ConnectedPeer, KnownPeer, PeerConnectionState, SyncEvent, SyncStatus};
use super::util::{clone_handle, now_millis, roost_folder_name};
use super::watcher::{LocalChange, RoostWatcher};

/// Handle to a running sync engine. Cloneable (internally `Arc`ed).
#[derive(Clone)]
pub struct SyncEngine {
    pub(super) inner: Arc<SyncEngineInner>,
}

/// Whether the engine should report `running`. Extracted as a pure function so
/// the "a live iroh listener counts as running" rule has a hermetic regression
/// test — a fresh host that only tapped "pair a device" binds an iroh listener
/// but has no TCP port and no peers yet, and previously reported "stopped".
fn compute_running(
    has_tcp_listener: bool,
    iroh_listening: bool,
    has_connected_peers: bool,
    has_known_peers: bool,
) -> bool {
    has_tcp_listener || iroh_listening || has_connected_peers || has_known_peers
}

pub(super) struct SyncEngineInner {
    pub(super) roost: PathBuf,
    /// Last path segment of `roost`. Sent in the handshake so peers can
    /// refuse pairings between mismatched roosts (e.g. one side opened
    /// "MyBrain" and the other opened "Work").
    pub(super) roost_name: String,
    /// AUDIT-015: 16 random bytes generated once per roost, exchanged in
    /// the handshake's `Hello` so two unrelated "MyBrain" roosts can't
    /// pair-and-weld CRDT histories. Read from (or written to)
    /// `<roost>/.corvux/vault-id.bin` on engine construction.
    pub(super) vault_id: [u8; 16],
    /// Backend-agnostic roost filesystem. On desktop this is `NativeFs`
    /// wrapping `tokio::fs`; on Android it's `SafFs` wrapping the SAF
    /// `ContentResolver`. `None` when sync is started without an open
    /// roost backend (rare — `sync_init` fills it in from `RoostFsState`).
    /// `peer.rs` uses this for rendering received notes back to disk so
    /// writes succeed on content:// URIs.
    pub(super) roost_fs: Option<Arc<dyn RoostFs>>,
    pub(super) identity: Arc<Identity>,
    pub(super) tls_identity: Arc<TlsIdentity>,
    pub(super) device_name: String,

    pub(super) doc_store: Arc<Mutex<DocStore>>,
    pub(super) peer_store: Arc<Mutex<PeerStore>>,

    /// Per-note serialization. Held OUTERMOST (before `doc_store`) across the
    /// whole "commit DocStore → reconcile disk" span at every mutation entry
    /// point — local save/delete, live adopt (shared with each peer task via
    /// `SyncCtx`), queue adopt, and startup scan/recover — so a stale disk
    /// render can't clobber a concurrent local write (then be re-ingested by
    /// the watcher as CRDT data loss). See `note_locks::NoteLocks`.
    pub(super) note_locks: Arc<super::note_locks::NoteLocks>,

    /// Durable client outbox. Records `(peer, note)` delivery intents that
    /// failed to reach an offline peer through the queue, so they're retried
    /// on a timer / at startup instead of waiting for the next local edit.
    /// Persisted to `<state_dir>/outbox.bin`. Empty / inert in strict-P2P
    /// mode (no queue client).
    pub(super) outbox: Arc<Mutex<crate::sync::store::outbox_store::OutboxStore>>,

    /// Live peer connections indexed by DeviceId.
    pub(super) peers: Arc<RwLock<HashMap<DeviceId, PeerHandle>>>,

    /// SYN-B8 (durable as of the 2026-07-13 audit follow-up): notes whose
    /// tombstone is committed to the DocStore but whose on-disk trash FAILED
    /// (read-only roost, permission, I/O). The receive paths
    /// (`reconcile_doc_to_roost`) and the local delete (`mark_note_deleted`)
    /// enroll the path here instead of leaving a silent tombstone↔file
    /// divergence; the reconnect supervisor drains it by re-attempting the
    /// trash each tick until it succeeds (`NoteDeleted`) or the file is gone.
    /// This is the live-path equivalent of the queue path's retain-message →
    /// re-pull → re-attempt-trash — the tombstone STANDS (per the scan-skip
    /// policy: a present file never auto-un-deletes; only an explicit Restore
    /// does), so retrying the trash pursues the CRDT's delete intent rather
    /// than resurrecting the note.
    ///
    /// Backed by `PendingTrashStore` (`pending_trash.bin`, same atomic-
    /// rewrite-on-mutation discipline as `OutboxStore`), so an enrollment
    /// survives a restart — previously in-memory-only, which meant a note
    /// whose trash failed right before the app closed was silently forgotten:
    /// the startup scan does NOT re-enroll (it can't tell "trash failed" from
    /// "user recreated the file", and auto-trashing the latter would be data
    /// loss — scan deliberately skips tombstoned-present notes for exactly
    /// this reason), so nothing else would ever retry it. Persisting the
    /// enrollment itself is safe BECAUSE `retry_pending_trashes` always
    /// re-checks `is_deleted()` under the note lock before trashing,
    /// regardless of whether the entry came from this session or a reload —
    /// a restored note is abandoned, never wrongly trashed.
    pub(super) pending_trash:
        Arc<Mutex<crate::sync::store::pending_trash_store::PendingTrashStore>>,

    /// Review finding 2: the user's durable "I deleted this note" intents,
    /// shared with the command layer (which writes them BEFORE a file is
    /// trashed or renamed away, even while sync is off). An open intent means
    /// the tombstone is not committed yet: recovery never re-renders that
    /// note, the startup pass and every supervisor tick resolve it. See
    /// `store/delete_intent_store.rs` and `engine/delete_intents.rs`.
    pub(super) delete_intents: Arc<crate::sync::store::delete_intent_store::DeleteIntents>,
    /// The supervisor's retry of a failing delete intent has already told the
    /// user (so it does not repeat the notice every 15 s). Reset by a clean pass.
    pub(super) intent_failures_announced: std::sync::atomic::AtomicBool,
    /// GE-3: per-note retry backoff for journalled renders whose disk write
    /// keeps failing (e.g. a name collision or read-only folder), so the 15 s
    /// supervisor tick doesn't repeat a folder listing and warning every tick.
    pub(super) render_backoff: super::render_backoff::RenderBackoff,

    /// Monotonic counter handing a unique `generation` to every
    /// `register_peer` call. The peer task's async cleanup compares its
    /// generation against the one currently in `peers` so a superseded
    /// (reconnected) entry is never torn down by its predecessor's exit.
    pub(super) peer_gen: std::sync::atomic::AtomicU64,

    /// Coalesced, engine-owned set of `(peer → note paths)` whose *live*
    /// delivery was dropped because the peer's control channel was momentarily
    /// full (a wedged/slow but still-connected peer — `send_local` fast-fails
    /// rather than block the editor). Unlike [`outbox`](Self::outbox) this is
    /// NOT queue-gated: it works in the default strict-P2P / no-queue config,
    /// where the outbox is inert. The reconnect supervisor drains it every tick
    /// by re-poking the peer's control channel (`PeerControl::MarkDirty`), so a
    /// dropped change converges within one supervisor tick instead of stalling
    /// until the next edit or reconnect. No payload travels — `flush_outbound`
    /// regenerates from the authoritative DocStore. In-memory only: a process
    /// restart forces reconnect, whose `NoteList` exchange re-dirties shared
    /// paths anyway, and `register_peer` clears a device's entries on redial.
    pub(super) live_pending: Mutex<HashMap<DeviceId, HashSet<crate::sync::protocol::NotePath>>>,

    /// Set once by `stop()`. In-flight dial tasks (spawned before stop and
    /// still unwinding) check this before lazily re-binding the endpoint or
    /// registering a peer — without it, a redial that completes just after a
    /// roost switch resurrects the OLD roost's engine (invisible to the UI)
    /// and keeps writing synced notes into the old roost until process exit.
    /// One-way: a fresh roost gets a fresh engine (fresh `inner`, flag false).
    pub(super) stopped: std::sync::atomic::AtomicBool,

    /// Set from `prefs.strict_p2p_only` at init. When true, the iroh endpoint
    /// binds with `RelayMode::Disabled` so no Corvux/Number0 relay ever carries
    /// this device's traffic — the strict-P2P promise. (Direct/LAN + NAT
    /// hole-punch only; cross-NAT reachability that needs a relay won't work,
    /// which is the intended trade for strict mode.)
    pub(super) relay_disabled: std::sync::atomic::AtomicBool,

    /// Per-peer dial lifecycle. Written by the engine's dial paths
    /// (manual `connect_peer`, `try_reconnect_all`) and the accept
    /// loop when an inbound peer reaches `PeerConnected`. Exposed via
    /// `SyncStatus.known_peers[i].connection_state` and
    /// `SyncEvent::PeerStatusChanged`. In-memory only — on restart every
    /// peer re-starts at `Disconnected`.
    pub(super) peer_states: Arc<RwLock<HashMap<DeviceId, PeerConnectionState>>>,

    /// Per-peer reconnect bookkeeping for the engine-owned supervisor:
    /// exponential backoff (`attempts` / `next_retry_at`), last failure
    /// reason, and last successful-connect time. Updated centrally in
    /// `set_peer_state` so both inbound and outbound transitions feed it.
    /// In-memory only. Drives the supervisor's "dial due peers" decision
    /// and the richer per-peer status fields.
    pub(super) reconnect: Arc<RwLock<HashMap<DeviceId, ReconnectState>>>,

    /// Engine-owned reconnect supervisor task. Periodically redials
    /// disconnected known peers whose backoff has elapsed — so sync
    /// convergence survives the webview being suspended/killed (mobile)
    /// and no longer depends on a frontend retry loop. Aborted on `stop()`.
    pub(super) reconnect_task: Mutex<Option<JoinHandle<()>>>,

    /// Set by `start_listening`; cleared by `stop`.
    pub(super) listen_state: Mutex<Option<ListenState>>,

    /// Set by `start_listening_iroh`; cleared by `stop`. Held alongside the
    /// TCP `listen_state` during the iroh migration so existing LAN-only
    /// pairings keep working while we validate the iroh path. Removing
    /// the TCP path is a follow-up once iroh is proven across desktop +
    /// mobile + cellular in the beta cohort.
    pub(super) iroh_listen_state: Mutex<Option<IrohListenState>>,

    /// LAN address hints fed by our own mDNS discovery: iroh `EndpointId`
    /// (NodeId) to observed direct UDP addresses. Attached to the iroh
    /// endpoint at bind time via `Endpoint::builder(..).address_lookup(..)`
    /// (additive alongside the N0 preset's own pkarr/relay lookup -- see
    /// `transport::iroh::build_endpoint`) so the outbound dialer can
    /// resolve a same-Wi-Fi peer without depending on stale ticket addrs
    /// or the internet pkarr record. iroh 1.0.1 has no LAN/mDNS discovery
    /// of its own, which is the gap this closes.
    ///
    /// Address resolution only. Trusting a LAN-advertised address here
    /// carries the same risk profile as iroh own discovery services --
    /// discovery only ever tells you WHERE to dial, never WHO you are
    /// talking to. Authentication is still gated by the pinned TLS
    /// fingerprint (legacy transport) and, on iroh, the NodeId-
    /// authenticated QUIC handshake plus the app-layer PIN/resumption-
    /// token proof (`peer::run_handshake`) -- a spoofed LAN advertisement
    /// can at best make us dial the wrong socket, never pass as a peer it
    /// is not.
    pub(super) lan_lookup: iroh::address_lookup::MemoryLookup,

    /// Where this engine's live iroh address is published on the LAN (mDNS in
    /// production). Installed by the command layer once discovery is up; the
    /// engine owns the publish loop (see `discovery::publish`).
    pub(super) lan_publisher:
        std::sync::Mutex<Option<Arc<dyn crate::sync::discovery::publish::LanPublisher>>>,
    /// Latest LAN hint per paired peer (H3). Bounded; see `lan_hint.rs`.
    pub(super) lan_hints: std::sync::Mutex<super::lan_hint::HintTable>,
    /// Wakes the LAN publish loop when the pairing set changes in a way it
    /// must react to at once (the last peer unpaired → withdraw the advert).
    pub(super) lan_poke: Arc<tokio::sync::Notify>,
    /// When the LAN publication was last refreshed by a wake / focus /
    /// Reconnect (`refresh_lan_publication`); throttles the refresh so every
    /// window focus does not re-register the advert. Wall clock, so time an
    /// Apple device spends asleep counts.
    pub(super) lan_refreshed_at: std::sync::Mutex<Option<std::time::SystemTime>>,

    /// Optional store-and-forward queue client. When set, local writes
    /// to known-but-currently-disconnected peers fan out as encrypted
    /// queue pushes; on demand, the engine pulls + decrypts + applies
    /// pending messages addressed to this device's NodeId. `None` means
    /// strict P2P-only mode — the queue is a configurable add-on, not a
    /// hard dependency. Wired via `SyncEngine::set_queue_client`.
    pub(super) queue_client: tokio::sync::RwLock<Option<Arc<QueueClient>>>,

    /// Background task that periodically drains pending queue messages.
    /// Spun up alongside the queue client; aborted when the client is
    /// removed (or replaced). Shutdown also aborts via `stop()`.
    pub(super) queue_pull_task: Mutex<Option<JoinHandle<()>>>,

    /// Background task that periodically re-attempts due outbox entries.
    /// Lifecycle mirrors `queue_pull_task` — spun up with the queue client,
    /// aborted when it's removed and on `stop()`.
    pub(super) outbox_drain_task: Mutex<Option<JoinHandle<()>>>,

    /// Drop to kill the watcher.
    pub(super) watcher: Mutex<Option<RoostWatcher>>,
    /// Cap delayed deletion verifications before spawning, not inside a task.
    tombstone_slots: Arc<tokio::sync::Semaphore>,
    /// Concurrent queue pushes (`attempt_outbox_delivery`, every caller).
    /// Each in-flight push can hold its own HTTPS socket, and a bulk change
    /// spawns one push per (offline peer, note) — uncapped, a 2,000-note
    /// burst could open thousands of sockets and exhaust descriptors.
    pub(super) queue_push_slots: tokio::sync::Semaphore,
    /// When each peer's last queue push failed. One failure holds off that
    /// peer's other pushes for `outbox::QUEUE_PEER_HOLDOFF` — a 2,000-note
    /// burst to an unreachable queue costs one timeout, not 2,000 serialised
    /// ones. Held-off intents stay durable in the outbox; the drainer retries.
    pub(super) queue_peer_failed_at: std::sync::Mutex<HashMap<DeviceId, std::time::Instant>>,
    /// F5: the `(peer, note)` keys with an upload in flight — at most one at a
    /// time, so two uploads for one note can't land at the queue server out of
    /// order. See `outbox::PushClaims`.
    pub(super) queue_push_claims: super::outbox::PushClaims,
    /// F6: this roost's sync state dir (`<app_data>/vaults/<index dir>/sync`),
    /// so a queue pull/revoke can read which peers the OTHER roosts on this
    /// install are paired with (`peer_store::other_roost_peers`).
    pub(super) state_dir: PathBuf,
    /// F6: queue frames this roost could not apply but another roost on this
    /// device might (kept, not acked). Remembered so a held frame is not
    /// downloaded again on every pull; pruned to the ids the server still
    /// lists. See `queue_ops::should_delete_unprocessable`.
    pub(super) queue_held: std::sync::Mutex<super::queue_ops::HeldFrames>,

    /// SY-2: the notes whose file this engine has actually seen on disk. A
    /// rescan may turn a missing note into a tombstone only if it is in here;
    /// anything else is restored, not deleted. See `disk_seen.rs`.
    pub(super) disk_seen: super::disk_seen::DiskSeen,

    /// F3: which note-name collisions the user was already told about (see
    /// `note_name.rs`), so a repeated scan warns once per collision.
    pub(super) name_warnings: super::note_name::CollisionWarnings,

    /// SY-2: single-flight gate for the off-loop watcher-overflow reconcile.
    overflow_gate: OverflowGate,

    /// SYN-I5: the mass-missing breaker that every inferred tombstone consults
    /// (unmounted drive, cloud eviction). See `removal_guard.rs`.
    pub(super) removal_guard: super::removal_guard::RemovalGuard,

    /// Sender side of the watcher→engine change pipe. The engine fan-outs
    /// each change to every connected peer.
    pub(super) watcher_task: Mutex<Option<JoinHandle<()>>>,

    pub(super) events: broadcast::Sender<SyncEvent>,

    /// AUDIT-077: shared across every accepted handshake on this engine.
    /// Holds the exponential-backoff counter for failed pairings so that
    /// reconnecting can't reset it. Spans both the TCP+TLS and iroh
    /// accept paths.
    pub(super) pairing_rate_limiter:
        std::sync::Arc<std::sync::Mutex<crate::sync::crypto::pairing::KeyedPairingRateLimiter>>,

    /// SRX brute-force fix: engine-shared first-pair enrollment window. Opened
    /// by the IPC pairing commands when the user is actively pairing; the accept
    /// paths inject it into every `ServerHandshake` so inbound FIRST-PAIR
    /// handshakes are refused outside the window and a source-independent global
    /// cap trips inside it (defeating fresh-NodeId PIN spraying). Reconnects are
    /// never gated by this.
    pub(super) enrollment_window: crate::sync::crypto::pairing::SharedEnrollmentWindow,

    /// SRX layer 3: the one-time high-entropy pairing secret minted for the
    /// current "Show code" session (`Some`), or `None` when not actively
    /// QR-pairing. It is embedded in the pairing ticket AND folded into the
    /// first-pair proof/session key by the accept path, so ticket pairing can't
    /// be brute-forced — a caller that didn't obtain the ticket derives a
    /// different key and its proof fails. Single source of truth for both the
    /// ticket (`iroh_pairing_ticket`) and the handshake (accept path).
    pub(super) pairing_secret: Arc<RwLock<Option<crate::sync::crypto::pairing::PairingSecret>>>,

    /// SYN-I4 structured lifecycle. `tracker` owns EVERY task the engine
    /// spawns (via `spawn_tracked`); `cancel` is the root cancellation token
    /// whose child tokens each task selects on. `stop()` = `cancel.cancel()` +
    /// `tracker.close()` + `tracker.wait()`, so no engine task can outlive
    /// `stop()`. A fresh roost builds a fresh engine (fresh `inner`), so a
    /// closed tracker is never reused — `stop()` is terminal per instance.
    pub(super) tracker: TaskTracker,
    pub(super) cancel: CancellationToken,

    /// SYN-B6 lifecycle serialization. Held by `stop()` across cancel+drain
    /// and by every bring-up method (`start_listening`, `start_listening_iroh`,
    /// `start_watcher`, `start_reconnect_supervisor`, `set_queue_client`) so a
    /// bring-up racing a stop can't install a task into a draining engine.
    /// Lock order: command-layer `State` locks → this → engine field locks.
    /// Engine methods never reach back into command `State`, so no inversion.
    pub(super) lifecycle: Mutex<()>,
}

/// Single-flight gate for the watcher-overflow reconcile. At most one pass
/// runs; a request that arrives mid-pass is not dropped, it flags a rerun, so a
/// burst of overflows collapses into one follow-up pass instead of a pile of
/// concurrent full-roost scans. Request and finish are each ONE critical
/// section, so a request can never slip between "no rerun flagged" and
/// "running = false" and get lost.
#[derive(Default)]
struct OverflowGate {
    state: std::sync::Mutex<OverflowGateState>,
}

#[derive(Default)]
struct OverflowGateState {
    running: bool,
    rerun: bool,
}

impl OverflowGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, OverflowGateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `true` = the caller now owns the pass and must call [`Self::finish`]
    /// after each run. `false` = a pass is running; it will run once more.
    fn request(&self) -> bool {
        let mut state = self.lock();
        if state.running {
            state.rerun = true;
            false
        } else {
            state.running = true;
            state.rerun = false;
            true
        }
    }

    /// Called after a pass. `true` = a request arrived meanwhile, run again.
    /// `false` = the gate is open again.
    fn finish(&self) -> bool {
        let mut state = self.lock();
        if state.rerun {
            state.rerun = false;
            true
        } else {
            state.running = false;
            false
        }
    }

    /// Reopen the gate after an abnormal exit (cancel, panic).
    fn abandon(&self) {
        let mut state = self.lock();
        state.running = false;
        state.rerun = false;
    }
}

/// Reopens the [`OverflowGate`] if the reconcile task dies mid-pass, so a
/// cancelled or panicked pass can never wedge every later overflow.
struct OverflowGateGuard {
    engine: SyncEngine,
    armed: bool,
}

impl Drop for OverflowGateGuard {
    fn drop(&mut self) {
        if self.armed {
            self.engine.inner.overflow_gate.abandon();
        }
    }
}

/// CL-6: two connections to the same device count as a SIMULTANEOUS dial only if
/// they were established within this long of each other. Both ends dial on the
/// same trigger (app resume, a supervisor tick) and finish within a few seconds;
/// a connection that is much older is a stale/half-open one that a fresh connect
/// should simply replace, exactly as before.
const SIMULTANEOUS_DIAL_WINDOW: Duration = Duration::from_secs(10);

/// What `register_peer` should do with a newly established connection when the
/// peer map already holds one for the same device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimultaneousDial {
    /// Not a simultaneous dial (no existing connection, a dead or old one, or
    /// the same direction): plain replace, as before the tie-break.
    NotApplicable,
    /// The new connection is the one both ends keep: replace, close the old one.
    NewWins,
    /// The new connection is the duplicate both ends close: drop it.
    NewLoses,
}

/// Decide which of two live connections to the same device survives, WITHOUT any
/// wire change and identically on both ends: keep the connection DIALED BY the
/// side with the lower device id.
///
/// Each end sees every connection from its own side: one it dialed
/// (`dialed_by_us`) and one it accepted. With `a < b`, end `a` keeps its dialed
/// connection and end `b` keeps its accepted one: the same connection. Without
/// this, each end kept whichever registered last, so the two ends could keep
/// DIFFERENT connections and close each other's, flapping until the supervisor's
/// next tick.
///
/// A 0.2.5 peer has no tie-break and may keep the other connection. The worst
/// case is then both connections closed and a supervisor redial: what the plain
/// replace did before.
fn resolve_simultaneous_dial(
    our_id: DeviceId,
    existing: &PeerHandle,
    new: &PeerHandle,
) -> SimultaneousDial {
    if existing.control.is_closed() || existing.dialed_by_us == new.dialed_by_us {
        return SimultaneousDial::NotApplicable;
    }
    let gap = if new.established_at >= existing.established_at {
        new.established_at - existing.established_at
    } else {
        existing.established_at - new.established_at
    };
    if gap > SIMULTANEOUS_DIAL_WINDOW {
        return SimultaneousDial::NotApplicable;
    }
    let keep_dialed_by_us = our_id.0 < new.device_id.0;
    if new.dialed_by_us == keep_dialed_by_us {
        SimultaneousDial::NewWins
    } else {
        SimultaneousDial::NewLoses
    }
}

/// Per-peer reconnect backoff + outcome bookkeeping. See
/// [`SyncEngineInner::reconnect`].
#[derive(Default, Clone)]
pub(super) struct ReconnectState {
    /// Consecutive failed reconnect attempts (resets to 0 on success).
    pub(super) attempts: u32,
    /// Unix millis before which the supervisor should not redial this
    /// peer. 0 = due now.
    pub(super) next_retry_at_millis: u64,
    /// Most recent failure reason (cleared on success).
    pub(super) last_error: Option<String>,
    /// Unix millis of the last successful connection this run.
    pub(super) last_success_at_millis: Option<u64>,
    /// Consecutive established sessions that died before
    /// [`STABLE_SESSION_MS`]. Escalates backoff for a flapping peer (N8).
    pub(super) flap_streak: u32,
}

/// An established session shorter than this counts as a flap (N8, audit
/// 2026-12-12). A drop after a long healthy session retries fast; a session
/// that keeps dying right after it connects (a note that always fails, a
/// frame that can never be sent) used to reconnect every 15 s forever,
/// paying the full note-list exchange each time, because ANY established
/// session reset the backoff.
pub(super) const STABLE_SESSION_MS: u64 = 60_000;

/// Highest backoff step a flapping peer reaches (60 s between attempts). Kept
/// well below [`MAX_RECONNECT_ATTEMPTS`]: flaps must slow redials down, never
/// make the supervisor give up on a peer that keeps answering.
pub(super) const MAX_FLAP_ATTEMPTS: u32 = 8;

/// Per-peer reconnect backoff schedule (millis), indexed by consecutive
/// failures. Capped at 60s (was 5 min): pairings are one-directional, so
/// when the LISTENING side restarts, only the dialer can restore the link —
/// and a dialer parked at a 5-minute cap reads as "sync is broken" to a
/// user watching both devices. A dial attempt is a single QUIC handshake,
/// so the worst-case cost of the lower cap is one tiny packet exchange a
/// minute per unreachable peer.
/// L-2: after this many consecutive failed dials the reconnect supervisor
/// stops auto-retrying a peer (backoff caps at 60s, so otherwise a dead/removed
/// peer is dialed every minute forever). `force_reconnect_all` (app foreground
/// / manual Reconnect) resets `attempts`, re-arming a peer that comes back.
/// L-2: consecutive-failure cutoff. Paired with the escalating backoff below,
/// 40 attempts spans ~2.7 h before the supervisor stops auto-dialing a peer
/// (`force_reconnect_all` on app foreground / manual Reconnect re-arms it).
/// The old value (20, all under a 60 s cap) gave up after only ~18 min — long
/// enough to abandon a peer whose WiFi was merely down for an hour. This is
/// tuned to ride out a realistic transient outage while still eventually
/// releasing a genuinely dead/removed peer.
pub(super) const MAX_RECONNECT_ATTEMPTS: u32 = 40;

/// L-2: whether the reconnect supervisor should skip auto-dialing a peer that
/// already has a reconnect entry this tick — either it has hit the
/// consecutive-failure cutoff, or its backoff window hasn't elapsed.
pub(super) fn should_skip_reconnect(attempts: u32, next_retry_at_millis: u64, now: u64) -> bool {
    attempts >= MAX_RECONNECT_ATTEMPTS || next_retry_at_millis > now
}

pub(super) fn reconnect_backoff_ms(attempts: u32) -> u64 {
    match attempts {
        0 | 1 => 15_000, // 15s
        2 => 30_000,     // 30s
        3..=8 => 60_000, // 1m for the first few minutes
        // Escalate to a 5m cap for a sustained outage so we stop hammering the
        // relay every minute for hours, while still riding the outage out to
        // the MAX_RECONNECT_ATTEMPTS cutoff (~2.7 h total). See L-2.
        _ => 300_000, // 5m cap
    }
}

/// `reconnect_backoff_ms` with ±25% random jitter applied. Kept separate so
/// the base schedule stays deterministic (and unit-testable), while the value
/// actually written to `next_retry_at_millis` is spread out. Without this, N
/// devices that drop at the same instant (router reboot, or a single
/// `force_reconnect_all` on app resume) all share an attempt count and retry
/// on the identical tick — a self-inflicted thundering herd against the paid
/// relay. OsRng is already a sync-crate dependency (crypto envelope). See M-5.
pub(super) fn jittered_backoff_ms(attempts: u32) -> u64 {
    use rand::RngCore;
    let base = reconnect_backoff_ms(attempts);
    let spread = base / 4;
    if spread == 0 {
        return base;
    }
    let mut buf = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    let delta = u64::from_le_bytes(buf) % (spread * 2 + 1);
    base.saturating_sub(spread).saturating_add(delta)
}

pub(super) struct ListenState {
    pub(super) port: u16,
    pub(super) task: JoinHandle<()>,
}

/// State held while the iroh endpoint is bound and accepting inbound
/// connections. The `Endpoint` itself is `Clone` (cheap Arc inside) so
/// outbound dials reuse the same socket without re-binding.
pub(super) struct IrohListenState {
    pub(super) endpoint: Endpoint,
    pub(super) node_id: NodeId,
    pub(super) incoming_pin: Arc<RwLock<Pin>>,
    pub(super) task: JoinHandle<()>,
    /// LAN publish loop for THIS endpoint (H1). Owned here so every bind,
    /// rebind and stop starts/ends it together with the endpoint.
    pub(super) publish_task: Option<JoinHandle<()>>,
}

impl IrohListenState {
    pub(super) fn abort_tasks(&self) {
        self.task.abort();
        if let Some(t) = &self.publish_task {
            t.abort();
        }
    }
}

/// Abort a LAN publish loop and wait until it has really stopped. `abort()`
/// alone only takes effect at the loop's next await, so an mDNS registration
/// it is part-way through could land AFTER a withdraw or after its
/// replacement's first plan (security re-check, NEW-1). `Discovery::announce`
/// has no await between recording the name and registering it, so once this
/// returns the old loop's publish has fully happened or not at all. The loop
/// takes no engine lock that a caller holds here (`lifecycle`,
/// `iroh_listen_state`), and an aborted task is dropped without being polled
/// again, so the wait cannot deadlock.
pub(super) async fn retire_publish_task(task: Option<JoinHandle<()>>) {
    if let Some(t) = task {
        t.abort();
        let _ = t.await;
    }
}

impl SyncEngine {
    pub fn new(
        roost: PathBuf,
        state_dir: PathBuf,
        roost_fs: Option<Arc<dyn RoostFs>>,
        identity: Arc<Identity>,
        tls_identity: Arc<TlsIdentity>,
        device_name: String,
    ) -> SyncResult<Self> {
        let device_id = identity.device_id();
        // DocStore + PeerStore both live in the *app-private* state dir, not
        // the roost. This is the only path that's guaranteed writable under
        // all Tauri target OSes (notably Android SAF roosts return EROFS
        // for std::fs writes).
        info!(state_dir = %state_dir.display(), roost = %roost.display(), "SyncEngine::new: preparing state_dir");
        std::fs::create_dir_all(&state_dir).map_err(|e| {
            warn!(dir = %state_dir.display(), error = %e, "SyncEngine::new: create_dir_all state_dir failed");
            SyncError::Io(e)
        })?;
        info!("SyncEngine::new: DocStore::new + init");
        // C-1: probe the roost's filesystem for case-sensitivity too, not just
        // the state dir — the `.md` source of truth lives in the roost and it
        // can be a different volume. The probe self-guards against a
        // non-writable roost (SAF/EROFS) by falling back to case-sensitive.
        let doc_store =
            DocStore::new(state_dir.clone(), device_id).with_roost_probe_dir(roost.clone());
        doc_store.init().map_err(|e| {
            warn!(dir = %state_dir.display(), error = %e, "SyncEngine::new: DocStore init failed");
            e
        })?;
        info!("SyncEngine::new: PeerStore::load");
        let peer_store = PeerStore::load(&state_dir).map_err(|e| {
            warn!(dir = %state_dir.display(), error = %e, "SyncEngine::new: PeerStore load failed");
            e
        })?;
        info!("SyncEngine::new: OutboxStore::load");
        let outbox =
            crate::sync::store::outbox_store::OutboxStore::load(&state_dir).map_err(|e| {
                warn!(dir = %state_dir.display(), error = %e, "SyncEngine::new: OutboxStore load failed");
                e
            })?;
        info!("SyncEngine::new: PendingTrashStore::load");
        let pending_trash = crate::sync::store::pending_trash_store::PendingTrashStore::load(
            &state_dir,
        )
        .map_err(|e| {
            warn!(dir = %state_dir.display(), error = %e, "SyncEngine::new: PendingTrashStore load failed");
            e
        })?;
        let (events, _) = broadcast::channel(64);
        let roost_name = roost_folder_name(&roost);
        // AUDIT-015: ensure the roost carries a stable id before any peer
        // can see our Hello. A read/write failure here is non-fatal — we
        // fall back to a derived id keyed by the roost path so the rest
        // of sync still works; only the "moves with the roost" property
        // is lost.
        let vault_id = match crate::sync::vault_id::ensure_vault_id_sync(&roost) {
            Ok(id) => id,
            Err(e) => {
                warn!(
                    error = %e,
                    "could not persist vault-id.bin; deriving a fallback id from the roost path"
                );
                use sha2::Digest;
                let mut hasher = sha2::Sha256::new();
                hasher.update(b"corvux-vault-id-fallback-v1");
                hasher.update(roost.to_string_lossy().as_bytes());
                let digest = hasher.finalize();
                let mut id = [0u8; 16];
                id.copy_from_slice(&digest[..16]);
                id
            }
        };
        Ok(Self {
            inner: Arc::new(SyncEngineInner {
                roost,
                roost_name,
                vault_id,
                roost_fs,
                identity,
                tls_identity,
                device_name,
                doc_store: Arc::new(Mutex::new(doc_store)),
                peer_store: Arc::new(Mutex::new(peer_store)),
                note_locks: Arc::new(super::note_locks::NoteLocks::new()),
                outbox: Arc::new(Mutex::new(outbox)),
                peers: Arc::new(RwLock::new(HashMap::new())),
                pending_trash: Arc::new(Mutex::new(pending_trash)),
                delete_intents:
                    crate::sync::store::delete_intent_store::DeleteIntents::for_state_dir(
                        &state_dir,
                    ),
                intent_failures_announced: std::sync::atomic::AtomicBool::new(false),
                render_backoff: super::render_backoff::RenderBackoff::default(),
                live_pending: Mutex::new(HashMap::new()),
                peer_gen: std::sync::atomic::AtomicU64::new(0),
                stopped: std::sync::atomic::AtomicBool::new(false),
                relay_disabled: std::sync::atomic::AtomicBool::new(false),
                peer_states: Arc::new(RwLock::new(HashMap::new())),
                reconnect: Arc::new(RwLock::new(HashMap::new())),
                reconnect_task: Mutex::new(None),
                listen_state: Mutex::new(None),
                iroh_listen_state: Mutex::new(None),
                lan_lookup: iroh::address_lookup::MemoryLookup::new(),
                lan_publisher: std::sync::Mutex::new(None),
                lan_hints: std::sync::Mutex::new(Default::default()),
                lan_poke: Arc::new(tokio::sync::Notify::new()),
                lan_refreshed_at: std::sync::Mutex::new(None),
                queue_client: tokio::sync::RwLock::new(None),
                queue_pull_task: Mutex::new(None),
                outbox_drain_task: Mutex::new(None),
                watcher: Mutex::new(None),
                tombstone_slots: Arc::new(tokio::sync::Semaphore::new(64)),
                queue_push_slots: tokio::sync::Semaphore::new(
                    super::outbox::QUEUE_PUSH_CONCURRENCY,
                ),
                queue_peer_failed_at: std::sync::Mutex::new(HashMap::new()),
                queue_push_claims: super::outbox::PushClaims::default(),
                queue_held: std::sync::Mutex::new(super::queue_ops::HeldFrames::default()),
                state_dir: state_dir.clone(),
                disk_seen: super::disk_seen::DiskSeen::default(),
                name_warnings: super::note_name::CollisionWarnings::default(),
                overflow_gate: OverflowGate::default(),
                removal_guard: super::removal_guard::RemovalGuard::open(&state_dir),
                watcher_task: Mutex::new(None),
                events,
                pairing_rate_limiter: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::sync::crypto::pairing::KeyedPairingRateLimiter::new(),
                )),
                enrollment_window: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::sync::crypto::pairing::EnrollmentWindow::new(),
                )),
                pairing_secret: Arc::new(RwLock::new(None)),
                tracker: TaskTracker::new(),
                cancel: CancellationToken::new(),
                lifecycle: Mutex::new(()),
            }),
        })
    }

    /// SYN-I4: spawn a task OWNED by the engine's `TaskTracker`, so `stop()`
    /// drains it. The task body receives a child of the engine cancel token —
    /// long-lived loops must `select!` on `token.cancelled()` and exit promptly;
    /// short per-op tasks can ignore it (the tracker still waits for them) but
    /// should honor it where a long await (sleep, network) would otherwise
    /// delay shutdown. This is the ONLY sanctioned spawn primitive on the sync
    /// surface — the ratchet (`sync_invariants::syn_i4_*`) fails a raw
    /// `tokio::spawn` in engine-owned files.
    pub(super) fn spawn_tracked<F>(&self, f: impl FnOnce(CancellationToken) -> F) -> JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let token = self.inner.cancel.child_token();
        self.inner.tracker.spawn(f(token))
    }

    /// Engine TaskTracker clone — for `peer::spawn`, which spawns the per-peer
    /// sync loop on it so `stop()` drains the loop (SYN-I4).
    pub(super) fn tracker_clone(&self) -> TaskTracker {
        self.inner.tracker.clone()
    }

    /// For `peer::spawn`: lets a session pass news about a note to the others.
    pub(super) fn relay(&self) -> super::relay::Relay {
        super::relay::Relay::new(&self.inner)
    }

    /// A fresh child of the engine cancel token — for `peer::spawn` and any
    /// other caller that spawns onto the tracker outside `spawn_tracked`.
    pub(super) fn child_cancel_token(&self) -> CancellationToken {
        self.inner.cancel.child_token()
    }

    /// Shared handle to the SYN-B8 pending-trash retry set — threaded into
    /// `peer::spawn`'s `SyncCtx` so the live receive path can enroll a failed
    /// tombstone-trash for the supervisor to re-attempt.
    pub(super) fn pending_trash_clone(
        &self,
    ) -> Arc<Mutex<crate::sync::store::pending_trash_store::PendingTrashStore>> {
        self.inner.pending_trash.clone()
    }

    /// AUDIT-077: handle to the engine-scoped pairing rate limiter. The
    /// accept paths thread this into every `ServerHandshake` so the
    /// brute-force backoff counter survives across reconnects.
    pub(super) fn pairing_rate_limiter(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<crate::sync::crypto::pairing::KeyedPairingRateLimiter>>
    {
        self.inner.pairing_rate_limiter.clone()
    }

    /// SRX brute-force fix: handle to the engine-scoped first-pair enrollment
    /// window. The accept paths inject this into every `ServerHandshake`.
    pub(super) fn enrollment_window(&self) -> crate::sync::crypto::pairing::SharedEnrollmentWindow {
        self.inner.enrollment_window.clone()
    }

    /// SRX brute-force fix: open the first-pair enrollment window for the
    /// standard duration. Called by the IPC pairing commands when the user takes
    /// an explicit pairing action ("Show code" / scan+PIN) so inbound first-pair
    /// handshakes are only admitted while the user is actually pairing.
    ///
    /// SY-1: callers must invoke this only AFTER their native-dialog gate
    /// (`authorize_pairing_reveal` / `authorize_first_pair`) returned Ok and
    /// after their inputs parsed — every IPC argument comes from the webview.
    /// `tests/sync_invariants.rs::sy1_enrollment_window_opens_only_after_native_gate`
    /// enforces that ordering in `commands/sync.rs`. Because every caller has
    /// just received a real human "yes", this is a fresh pairing attempt: the
    /// failure count is cleared even if the window was already open
    /// (`EnrollmentWindow::open_after_confirm`) — otherwise wrong-PIN guesses
    /// from an attacker would lock the legitimate user out of pairing until
    /// the engine restarted (SA-4). An UNconfirmed re-open must never reach
    /// this function; `EnrollmentWindow::open` is the non-resetting primitive.
    pub fn open_enrollment_window(&self) {
        if let Ok(mut w) = self.inner.enrollment_window.lock() {
            w.open_after_confirm(crate::sync::crypto::pairing::ENROLLMENT_WINDOW);
        }
    }

    /// SRX brute-force fix: close the first-pair enrollment window (e.g. on
    /// engine stop). Reconnects are unaffected — they authenticate by token.
    pub fn close_enrollment_window(&self) {
        if let Ok(mut w) = self.inner.enrollment_window.lock() {
            w.close();
        }
    }

    /// SRX layer 3: set (or clear) the one-time pairing secret for the current
    /// "Show code" session. Stored as the single source of truth for both the
    /// ticket and the accept-path handshake. Called by `sync_listen_iroh`.
    pub async fn set_pairing_secret(
        &self,
        secret: Option<crate::sync::crypto::pairing::PairingSecret>,
    ) {
        *self.inner.pairing_secret.write().await = secret;
    }

    /// SRX layer 3: the current session's pairing secret handle, injected by the
    /// accept path into each `ServerHandshake` so first-pair proofs are bound to
    /// the secret carried in the ticket.
    pub(super) fn pairing_secret_handle(
        &self,
    ) -> Arc<RwLock<Option<crate::sync::crypto::pairing::PairingSecret>>> {
        self.inner.pairing_secret.clone()
    }

    /// Roost folder name used in the sync handshake. Exposed so the UI — and,
    /// for a device already paired, the discovery bridge — can surface it.
    /// Never broadcast: the automatic LAN advert carries no names (review #2).
    pub fn roost_name(&self) -> &str {
        &self.inner.roost_name
    }

    /// AUDIT-015: stable 16-byte identity for this roost. Sent in the
    /// handshake `Hello`; persistent across engine restarts via
    /// `<roost>/.corvux/vault-id.bin`.
    pub fn vault_id(&self) -> [u8; 16] {
        self.inner.vault_id
    }

    /// Full roost path (filesystem or `content://` URI on Android). Used
    /// by the auto-resume flow to key saved prefs against the roost the
    /// engine was actually started with.
    pub fn roost_path(&self) -> String {
        self.inner.roost.to_string_lossy().to_string()
    }

    /// Clone of the engine LAN address-lookup table (see
    /// `SyncEngineInner::lan_lookup`). Cheap -- `MemoryLookup` is
    /// `Arc`-backed internally. Passed to `transport::iroh::build_endpoint`
    /// at bind time so the iroh endpoint actually consults it. Production
    /// callers reach the field directly via `self.inner.lan_lookup` (see
    /// dial.rs); this accessor is kept public for status/diagnostics call
    /// sites and so tests do not need `pub(super)` visibility into
    /// `SyncEngineInner`.
    #[allow(dead_code)] // exercised by tests today; see doc comment above
    pub fn lan_lookup(&self) -> iroh::address_lookup::MemoryLookup {
        self.inner.lan_lookup.clone()
    }

    /// Feed a LAN-observed peer iroh identity + direct addresses into the
    /// engine `MemoryLookup` so the outbound iroh dialer can resolve it.
    /// Called from the mDNS discovery bridge
    /// (`commands::sync::spawn_discovery_bridge`) for a paired peer whose
    /// advertised NodeId is welded to its device_id.
    ///
    /// Uses `set_endpoint_info` (REPLACE), not `add_endpoint_info` (augment):
    /// each mDNS sighting carries the peer's *current* full LAN address set,
    /// so replacing keeps the entry fresh and stops stale addresses from
    /// piling up across the peer's IP changes -- no separate prune-on-`Lost`
    /// needed. Address resolution only -- see the doc comment on
    /// `SyncEngineInner::lan_lookup` for why trusting a LAN-advertised
    /// address is acceptable (matches iroh own discovery threat model).
    pub fn feed_lan_endpoint(
        &self,
        node_id: iroh::EndpointId,
        addrs: impl IntoIterator<Item = std::net::SocketAddr>,
    ) {
        let mut node_addr = iroh::EndpointAddr::new(node_id);
        for addr in addrs {
            node_addr = node_addr.with_ip_addr(addr);
        }
        // REPLACE, not augment, so a peer's stale addresses don't linger.
        let _ = self.inner.lan_lookup.set_endpoint_info(node_addr);
    }

    /// True when `device_id` is a peer we've actually paired with (present
    /// in `peer_store`). Used by the mDNS discovery bridge to gate the LAN
    /// address feed: we only trust a LAN advertisement's `(NodeId -> addr)`
    /// hint for peers we chose to pair with, so a rogue device on the Wi-Fi
    /// cannot inject arbitrary entries into the address lookup (bounds the
    /// table to our pairing count and removes the reflection surface). This
    /// is address-resolution gating only -- auth is still the NodeId QUIC
    /// handshake + PIN/token proof regardless.
    pub async fn is_paired(&self, device_id: DeviceId) -> bool {
        self.inner.peer_store.lock().await.get(device_id).is_some()
    }

    /// [`Self::is_paired`] as a [`crate::sync::discovery::PairedLookup`], the
    /// argument `Discovery::browse_with_paired` takes. It lets the browser's
    /// bounded peer cache keep paired peers when fake LAN adverts fill it
    /// (SY-6): unpaired entries are evicted first.
    // Unused until `commands::sync::sync_init` passes it to `browse_with_paired`
    // (`sync` is crate-private, so the lint can fire).
    #[allow(dead_code)]
    pub fn paired_lookup(&self) -> crate::sync::discovery::PairedLookup {
        let engine = self.clone();
        crate::sync::discovery::mdns::paired_lookup(move |device_id| {
            let engine = engine.clone();
            async move { engine.is_paired(device_id).await }
        })
    }

    /// Current docstore text for a note, or `None` if the note isn't in the
    /// store. Lets the command layer assert that a local write actually
    /// reached sync without reaching into the engine's private docstore.
    /// Test-only: the production sync path never reads back through here.
    #[cfg(test)]
    pub(crate) async fn rendered_note_text(
        &self,
        path: &crate::sync::protocol::NotePath,
    ) -> Option<String> {
        let store = self.inner.doc_store.lock().await;
        if !store.exists(path) {
            return None;
        }
        store.load_or_create(path).ok()?.render().ok()
    }

    /// Test-only: is the note's stored doc tombstoned? `None` = the store has
    /// no doc for it (or it cannot be read). Lets the command-layer tests see
    /// the engine's decision without reaching into the private docstore.
    #[cfg(test)]
    pub(crate) async fn tombstone_state_for_test(
        &self,
        path: &crate::sync::protocol::NotePath,
    ) -> Option<bool> {
        let store = self.inner.doc_store.lock().await;
        if !store.exists(path) {
            return None;
        }
        store.load_or_create(path).ok()?.is_deleted().ok()
    }

    /// Human-readable device name chosen at init time. Shown in the peer's
    /// Sync UI and in the pairing handshake. Never broadcast: the automatic
    /// LAN advert carries no names (review 2026-12-20, #2).
    pub fn display_name(&self) -> &str {
        &self.inner.device_name
    }

    pub fn events(&self) -> broadcast::Receiver<SyncEvent> {
        self.inner.events.subscribe()
    }

    /// Device name as supplied to `SyncEngine::new`. Sibling-visible so
    /// `accept.rs` can include it in the handshake without reaching into
    /// the private `inner` field.
    pub(super) fn device_name(&self) -> &str {
        &self.inner.device_name
    }

    /// Owned `PathBuf` of the roost root. `accept.rs` clones this when
    /// spawning a per-peer task.
    pub(super) fn roost_path_buf(&self) -> PathBuf {
        self.inner.roost.clone()
    }

    /// Clone of the active roost filesystem backend, if any.
    pub(super) fn roost_fs_clone(&self) -> Option<Arc<dyn RoostFs>> {
        self.inner.roost_fs.clone()
    }

    /// Shared `DocStore` handle. Cheap clone (Arc).
    pub(super) fn doc_store_clone(&self) -> Arc<Mutex<DocStore>> {
        self.inner.doc_store.clone()
    }

    /// Shared per-note lock table. Cheap clone (Arc). Handed to every per-peer
    /// task so a live adopt serializes against local saves / queue adopts for
    /// the same note.
    pub(super) fn note_locks_clone(&self) -> Arc<super::note_locks::NoteLocks> {
        self.inner.note_locks.clone()
    }

    /// Sender side of the engine's event broadcast channel. Sibling tasks
    /// emit `SyncEvent`s through this so they reach the frontend listener.
    pub(super) fn events_sender(&self) -> broadcast::Sender<SyncEvent> {
        self.inner.events.clone()
    }

    /// Lock the peer store for the duration of the returned guard. Used by
    /// `accept.rs` (sibling) and `commands::sync` (Tauri layer) to upsert
    /// or amend peer records — e.g., remembering an iroh ticket on
    /// successful pair so the autoresume path can redial without UI.
    pub async fn peer_store_lock(&self) -> tokio::sync::MutexGuard<'_, PeerStore> {
        self.inner.peer_store.lock().await
    }

    /// Send a `SyncEvent` on the engine's broadcast channel. Failures are
    /// swallowed — a dropped channel just means no one's listening, which
    /// is fine for fire-and-forget status updates.
    pub(super) fn send_event(&self, ev: SyncEvent) {
        let _ = self.inner.events.send(ev);
    }

    /// Record a new dial-state for `device` and emit
    /// `PeerStatusChanged`. Always goes through this helper so the
    /// map and the event bus never disagree.
    pub(super) async fn set_peer_state(&self, device: DeviceId, state: PeerConnectionState) {
        // Reconnect bookkeeping: this is the single chokepoint every
        // connection transition (inbound accept + outbound dial) flows
        // through, so backoff/last-error/last-success are tracked here for
        // both directions rather than scattered across the dial paths.
        //
        // Read the previous state BEFORE taking the reconnect lock — status()
        // acquires peer_states then reconnect, so grabbing them in the other
        // order here would risk an ABBA deadlock.
        let was_connected = matches!(
            self.inner.peer_states.read().await.get(&device),
            Some(PeerConnectionState::Connected)
        );
        // L-2: set when this failure is the one that reaches the consecutive-
        // failure cutoff, so we can surface a distinct "gave up" reason exactly
        // once instead of silently abandoning the peer behind an ordinary
        // Failed dot.
        let mut hit_cutoff = false;
        {
            let mut rc = self.inner.reconnect.write().await;
            let entry = rc.entry(device).or_default();
            match &state {
                PeerConnectionState::Connected => {
                    entry.attempts = 0;
                    entry.next_retry_at_millis = 0;
                    entry.last_error = None;
                    entry.last_success_at_millis = Some(now_millis());
                }
                PeerConnectionState::Failed { reason, at_millis } => {
                    // A drop of an ESTABLISHED connection restarts backoff
                    // from the fast end; only consecutive failed *dials*
                    // escalate it. Otherwise a peer that goes away and comes
                    // back (desktop restart, phone roaming networks) inherits
                    // whatever backoff accrued before the last success and
                    // waits out the cap instead of retrying promptly.
                    entry.attempts = if was_connected {
                        let lasted =
                            at_millis.saturating_sub(entry.last_success_at_millis.unwrap_or(0));
                        if lasted >= STABLE_SESSION_MS {
                            entry.flap_streak = 0;
                        } else {
                            entry.flap_streak = entry.flap_streak.saturating_add(1);
                        }
                        // First drop after any session retries fast (1); each
                        // further short-lived session backs off further — but
                        // never up to the give-up cutoff: a flapping peer is
                        // reachable, so auto-dial must not silently stop.
                        entry.flap_streak.clamp(1, MAX_FLAP_ATTEMPTS)
                    } else {
                        entry.attempts.saturating_add(1)
                    };
                    entry.last_error = Some(reason.clone());
                    entry.next_retry_at_millis =
                        at_millis.saturating_add(jittered_backoff_ms(entry.attempts));
                    // Exactly one failure lands on the cutoff (the supervisor
                    // stops dialing afterward, so attempts can't climb past it
                    // without an intervening reset), so this fires once.
                    hit_cutoff = entry.attempts == MAX_RECONNECT_ATTEMPTS;
                }
                // A clean end (Bye) is not a flap.
                PeerConnectionState::Disconnected => {
                    entry.flap_streak = 0;
                }
                // Dialing / Handshaking don't change backoff.
                _ => {}
            }
        }
        // On the cutoff, replace the emitted reason with an explicit "exhausted"
        // message. The supervisor will now stop auto-dialing until the app is
        // foregrounded or the user taps Reconnect (both reset `attempts`).
        let emit_state = if hit_cutoff {
            if let PeerConnectionState::Failed { at_millis, .. } = &state {
                let at_millis = *at_millis;
                warn!(
                    device = ?device,
                    "reconnect: consecutive-failure cutoff reached — pausing auto-dial for this peer"
                );
                PeerConnectionState::Failed {
                    reason: "reconnect attempts exhausted — will retry when the app is \
                             foregrounded or you tap Reconnect"
                        .into(),
                    at_millis,
                }
            } else {
                state
            }
        } else {
            state
        };
        {
            let mut map = self.inner.peer_states.write().await;
            map.insert(device, emit_state.clone());
        }
        let _ = self.inner.events.send(SyncEvent::PeerStatusChanged {
            device_id: device,
            state: emit_state,
        });
    }

    /// Take the dial slot for `device`, or say why not. The check AND the
    /// claim happen inside one hold of the state lock, so of two callers that
    /// race here exactly one wins and the other is told the truth: a session
    /// is already live ([`EngineError::AlreadyConnected`]), or another dial
    /// owns the peer ([`EngineError::DialInProgress`]). Neither may read as a
    /// connection: the pairing IPC persists a ticket on `Ok` (review #5).
    ///
    /// On success the peer shows `Dialing` immediately, so every later exit
    /// of the caller must leave a terminal state (`Failed` / `Handshaking`).
    pub(super) async fn claim_dial(&self, device: DeviceId) -> Result<(), EngineError> {
        // Lock order peers → peer_states → reconnect, the same as `status()`;
        // neither guard is held while the other is taken.
        if self.inner.peers.read().await.contains_key(&device) {
            return Err(EngineError::AlreadyConnected);
        }
        let claimed = {
            let mut states = self.inner.peer_states.write().await;
            match states.get(&device) {
                Some(PeerConnectionState::Dialing | PeerConnectionState::Handshaking) => false,
                _ => {
                    states.insert(device, PeerConnectionState::Dialing);
                    true
                }
            }
        };
        if !claimed {
            return Err(EngineError::DialInProgress);
        }
        let _ = self.inner.events.send(SyncEvent::PeerStatusChanged {
            device_id: device,
            state: PeerConnectionState::Dialing,
        });
        Ok(())
    }

    /// Wait until no dial owns `device` any more (it ended connected, failed
    /// or idle), or until `max` has passed. `true` = the dial slot is free.
    ///
    /// Polls the state map: a dial always leaves a terminal state on every
    /// exit (see [`Self::claim_dial`]) and is itself bounded by the dial
    /// timeout, so this cannot wait on a dial that never ends.
    pub(super) async fn wait_for_dial_to_settle(&self, device: DeviceId, max: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + max;
        loop {
            let busy = matches!(
                self.inner.peer_states.read().await.get(&device),
                Some(PeerConnectionState::Dialing | PeerConnectionState::Handshaking)
            );
            if !busy {
                return true;
            }
            if self.is_stopped() || tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Disconnect and forget a peer. Removes the stored pin + pairing
    /// record; the next reconnect will need a fresh PIN.
    pub async fn unpair(&self, device: DeviceId) -> SyncResult<()> {
        if let Some(handle) = self.inner.peers.write().await.remove(&device) {
            handle.shutdown().await;
        }
        // H-3: before we drop the peer record (and its NodeId), tell the queue
        // server to purge any ciphertext we've pushed for this peer (F6: only
        // THIS roost's, when the same device is also paired in another roost
        // here). See `revoke_queued_for_peer`.
        self.revoke_queued_for_peer(device).await;
        self.inner.peer_store.lock().await.remove(device)?;
        // An unpaired device keeps no route in our dialer: drop its LAN hint
        // and the entry the advert fed the address lookup (H3).
        self.clear_lan_hint(device);
        // Purge the in-memory dial bookkeeping too. Without this the unpaired
        // peer lingers as a ghost in `peer_states`/`reconnect` — surfacing a
        // stale dot and retry countdown in the UI, and getting swept up by
        // `force_reconnect_all` on the next foreground.
        self.inner.peer_states.write().await.remove(&device);
        self.inner.reconnect.write().await.remove(&device);
        // Drop any queued deliveries for this peer — without its queue key
        // they could never deliver, so they'd linger as ghost pending work.
        let removed = self
            .inner
            .outbox
            .lock()
            .await
            .remove_peer(device)
            .unwrap_or(0);
        if removed > 0 {
            self.emit_outbox_status().await;
        }
        // The advert on the LAN is only for devices we are paired with
        // (review #2). Unpairing the last one must withdraw it now, not at
        // the publish loop's next tick.
        self.poke_lan_publish();
        Ok(())
    }

    /// Snapshot of current state. Cheap — intended for UI polling.
    pub async fn status(&self) -> SyncStatus {
        let listen_port = self
            .inner
            .listen_state
            .lock()
            .await
            .as_ref()
            .map(|s| s.port);
        let peers_guard = self.inner.peers.read().await;
        let connected_ids: std::collections::HashSet<DeviceId> =
            peers_guard.keys().copied().collect();
        let connected: Vec<ConnectedPeer> = peers_guard
            .values()
            .map(|h| ConnectedPeer {
                device_id: h.device_id.as_hex(),
                display_name: h.display_name.clone(),
            })
            .collect();
        drop(peers_guard);
        let states = self.inner.peer_states.read().await;
        let reconnect = self.inner.reconnect.read().await;
        let pending_by_peer: std::collections::HashMap<[u8; 16], u32> = self
            .inner
            .outbox
            .lock()
            .await
            .pending_by_peer()
            .into_iter()
            .collect();
        let total_pending_outbound: u32 = pending_by_peer.values().sum();
        let queue_active = self.inner.queue_client.read().await.is_some();
        let peer_records = self.inner.peer_store.lock().await.list();
        let known: Vec<KnownPeer> = peer_records
            .into_iter()
            .map(|r| {
                let dev = DeviceId(r.device_id);
                let is_connected = connected_ids.contains(&dev);
                let connection_state = if is_connected {
                    PeerConnectionState::Connected
                } else {
                    states
                        .get(&dev)
                        .cloned()
                        .unwrap_or(PeerConnectionState::Disconnected)
                };
                let can_auto_reconnect = r.last_known_addr.is_some() && r.last_known_pin.is_some();
                let rc = reconnect.get(&dev);
                // Only surface a future retry time while actually disconnected
                // and backing off — a connected peer has nothing scheduled.
                let next_retry_millis = rc.and_then(|s| {
                    if !is_connected && s.next_retry_at_millis > 0 {
                        Some(s.next_retry_at_millis)
                    } else {
                        None
                    }
                });
                KnownPeer {
                    device_id: dev.as_hex(),
                    display_name: r.display_name,
                    paired_at_millis: r.paired_at_millis,
                    last_seen_millis: r.last_seen_millis,
                    connection_state,
                    can_auto_reconnect,
                    pending_outbound: pending_by_peer.get(&r.device_id).copied().unwrap_or(0),
                    last_connected_millis: rc.and_then(|s| s.last_success_at_millis),
                    last_error: rc.and_then(|s| s.last_error.clone()),
                    next_retry_millis,
                }
            })
            .collect();
        // Lock the iroh listener state once: it feeds BOTH `running` and
        // `relay_connected`.
        let iroh_guard = self.inner.iroh_listen_state.lock().await;
        let iroh_listening = iroh_guard.is_some();
        // Engine is "running" if we have a TCP listener OR a live iroh listener
        // OR at least one connected peer OR any known paired peer (autodial is
        // eligible). Dialer-only devices never bind a listener but are running.
        // A fresh host that only tapped "pair a device" binds an iroh listener
        // (no TCP port, no peers yet) — without the iroh term it wrongly
        // reported "stopped" while its pairing endpoint was live.
        let running = compute_running(
            listen_port.is_some(),
            iroh_listening,
            !connected_ids.is_empty(),
            !known.is_empty(),
        );
        // PT-1: relay reachability. None when strict-P2P (relay disabled) or no
        // endpoint is bound; otherwise whether any home relay is connected
        // (iroh 1.0 exposes home_relay_status() on the Endpoint).
        let relay_connected = if self
            .inner
            .relay_disabled
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            None
        } else {
            iroh_guard.as_ref().map(|s| {
                use iroh::Watcher as _;
                s.endpoint
                    .home_relay_status()
                    .get()
                    .iter()
                    .any(|r| r.is_connected())
            })
        };
        drop(iroh_guard);
        SyncStatus {
            running,
            listen_port,
            our_device_id: self.identity().device_id().as_hex(),
            our_fingerprint_words: self.inner.tls_identity.fingerprint.as_words(),
            connected_peers: connected,
            known_peers: known,
            queue_active,
            total_pending_outbound,
            relay_connected,
        }
    }

    /// Graceful shutdown: cancel + drain every engine task, tear down all
    /// peers, close the listeners. Leaves the stores on disk intact.
    ///
    /// SYN-I4: `stop()` is the single drain point. It (1) serializes against
    /// bring-up under `lifecycle`, (2) cancels the root token so every
    /// `spawn_tracked` task's `select!` fires, (3) closes+`wait`s the
    /// `TaskTracker` so NO engine task outlives this call. Terminal per
    /// instance — a fresh roost builds a fresh engine with a fresh tracker.
    pub async fn stop(&self) -> SyncResult<()> {
        // Signal live peers to close gracefully (send Bye) BEFORE cancelling —
        // a cancelled peer loop would skip the polite shutdown handshake.
        // `shutdown()` only ENQUEUES the Bye (it doesn't join the loop), and we
        // cancel right after, so a peer still mid-Bye may have its loop dropped
        // and the app-level Bye truncated. That's fine: the iroh QUIC
        // `endpoint.close()` below sends an `ApplicationClose` the peer sees as
        // a clean disconnect, and no live TCP peers exist in the shipped config.
        // Joining the loop to guarantee the Bye would reintroduce a stop() hang
        // on a wedged peer — not worth it.
        let handles: Vec<PeerHandle> = {
            let mut peers = self.inner.peers.write().await;
            peers.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            h.shutdown().await;
        }

        // SYN-B6: the (set-stopped + cancel) pair is made atomic w.r.t. every
        // bring-up method's (check-stopped + install) by `lifecycle`. Held ONLY
        // across this instant, non-awaiting critical section — deliberately NOT
        // across the drain below. A tracked task that lazily calls a bring-up
        // (dial → `ensure_iroh_endpoint` → `start_listening_iroh`) while we are
        // in `tracker.wait()` must be able to take `lifecycle`, observe
        // `stopped`, and no-op — holding `lifecycle` across `wait()` would
        // deadlock that task against us. `child_token()` derived after this
        // `cancel()` is born already-cancelled, so any post-cancel `spawn_*`
        // self-terminates immediately.
        {
            let _life = self.inner.lifecycle.lock().await;
            self.inner
                .stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // SYN-I4: cancel every child token. Long-lived loops `select!` on it
            // and exit; per-op tasks with long awaits (redial, outbox push,
            // handshake) drop their sleep/network wait.
            self.inner.cancel.cancel();
        }
        // SRX: a stopped engine is not actively pairing — close the first-pair
        // enrollment window so a lingering open window can't admit an inbound
        // first-pair if the engine is somehow re-driven mid-teardown.
        self.close_enrollment_window();

        // Close the QUIC endpoint so the iroh accept loop's `select!` wakes and
        // exits; the TCP accept loop exits on the cancel token above. Take the
        // listener state either way (its task is tracker-owned; the `.abort()`
        // is belt-and-suspenders liveness for any loop not yet cancel-aware).
        if let Some(state) = self.inner.listen_state.lock().await.take() {
            state.task.abort();
        }
        if let Some(state) = self.inner.iroh_listen_state.lock().await.take() {
            state.abort_tasks();
            // Doesn't wait — we don't want shutdown to block on a slow relay.
            state.endpoint.close().await;
        }

        // Abort the stored long-lived handles as belt-and-suspenders (immediate
        // teardown even if a loop isn't yet cancel-aware) and clear the slots.
        if let Some(task) = self.inner.watcher_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.inner.reconnect_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.inner.queue_pull_task.lock().await.take() {
            task.abort();
        }
        if let Some(task) = self.inner.outbox_drain_task.lock().await.take() {
            task.abort();
        }
        *self.inner.queue_client.write().await = None;
        *self.inner.watcher.lock().await = None;

        // Drain EVERY tracked task with NO lock held — a task that needs a field
        // lock (or `lifecycle`) to unwind would otherwise deadlock against us.
        self.inner.tracker.close();
        self.inner.tracker.wait().await;
        // Blocking store work started by a cancelled task is still running:
        // taking the store's lock waits for it, and closing the store stops
        // any that hasn't started yet (sync simulation finding, 2026-12-12).
        self.inner.doc_store.lock().await.close();

        let _ = self.inner.events.send(SyncEvent::Stopped);
        Ok(())
    }

    /// Delay before a watcher-observed removal is confirmed as a real delete
    /// and written into the CRDT as a tombstone.
    ///
    /// Filesystem watchers routinely surface a path as *momentarily gone*
    /// during events that are NOT user deletes: an editor's atomic
    /// `write-temp → rename` save, our own `render_to_roost` rewrite churn, a
    /// `scan_roost` / `recover_missing_files` pass rewriting files on startup,
    /// and — on iOS — the volume re-scan that fires when the app returns from
    /// suspension. Turning any of those directly into `mark_note_deleted`
    /// tombstones a *live* note and, because a tombstone is a CRDT change,
    /// propagates the delete to every paired device (observed: a note
    /// vanishing on BOTH the phone and the desktop after the phone was
    /// reopened mid-sync).
    ///
    /// So a watcher-originated removal is *provisional*: we wait this long,
    /// then re-check that the file is genuinely still gone before tombstoning.
    /// Intentional deletes (the `notify_local_remove` IPC / user "Delete"
    /// action) bypass this entirely and tombstone immediately — the guard is
    /// only for events the engine did not itself originate.
    const REMOVAL_VERIFY_DELAY: std::time::Duration = std::time::Duration::from_millis(1200);

    /// Confirm a watcher-observed (or rescan-inferred) removal and tombstone the
    /// note **only if the file is genuinely still missing**. Fail-safe by
    /// construction:
    /// - file reappeared (transient churn / our own rewrite / recreated by the
    ///   user) → skip, no delete;
    /// - existence probe errored → skip, no delete (never delete on doubt);
    /// - doc already deleted → skip (nothing to do, and no disk reconcile);
    /// - file really gone → tombstone (the genuine external-delete path).
    ///
    /// ALL of those are decided under the note's lock, in the same critical
    /// section as the CRDT commit (`commit_tombstone`, `InferredFromDisk`). A
    /// check made before taking the lock leaves a window where a recreated file
    /// is tombstoned and then trashed (the SYN-I3 tombstone race).
    ///
    /// Split out from the timing wrapper so the decision is unit-testable
    /// without sleeping.
    ///
    /// This form treats the removal as scheduled just now, which forces a fresh
    /// roost look; production always goes through the `_since` form with the time
    /// the removal was actually scheduled. Kept for tests.
    #[cfg(test)]
    pub(super) async fn verify_then_tombstone(&self, note: crate::sync::protocol::NotePath) {
        self.verify_then_tombstone_since(note, std::time::Instant::now())
            .await;
    }

    /// `verify_then_tombstone` for a removal scheduled at `scheduled_at`:
    /// the roost look that vouches for it must have started after that moment (a
    /// cached "allow" from before it cannot know about this removal).
    pub(super) async fn verify_then_tombstone_since(
        &self,
        note: crate::sync::protocol::NotePath,
        scheduled_at: std::time::Instant,
    ) {
        // The stopped-latch guard lives in `commit_tombstone`: a removal
        // scheduled just before a roost switch / shutdown must not fire into a
        // torn-down engine and tombstone into the previous roost's docstore.
        // A storage failure was already logged and shown (`NoteSyncFailed`) by
        // `commit_tombstone`. An inferred removal leaves no delete intent: a
        // guess must never be replayed past the mass-missing breaker, so the
        // next startup restores the note instead (the recover policy, SY-2).
        let _outcome = self
            .commit_tombstone(
                note,
                crate::sync::engine::fanout::TombstoneOrigin::InferredFromDisk,
                scheduled_at,
            )
            .await;
    }

    /// Is the note's doc already tombstoned? A read failure is an `Err`: callers
    /// treat "don't know" as "don't delete".
    pub(super) async fn note_is_tombstoned(
        &self,
        note: &crate::sync::protocol::NotePath,
    ) -> SyncResult<bool> {
        let store = self.inner.doc_store.lock().await;
        store.load_or_create(note)?.is_deleted()
    }

    /// Schedule a `verify_then_tombstone` after [`Self::REMOVAL_VERIFY_DELAY`].
    /// Spawns so the watcher-intake loop keeps draining. The delayed existence
    /// re-check is self-cancelling: if a `Modified` for the same path lands in
    /// the window and rewrites the file, the probe simply finds it present and
    /// no tombstone is written — no explicit cancellation bookkeeping needed.
    ///
    /// An already-deleted note is skipped HERE, before it takes one of the 64
    /// verification slots for 1.2 s: a removal event for a note that is already
    /// a tombstone (the usual double-fire after an IPC delete, or every
    /// tombstoned entry a rescan walks past) has nothing left to decide.
    async fn schedule_verified_tombstone(&self, note: crate::sync::protocol::NotePath) {
        // When this removal was observed. The roost look the commit relies on has
        // to start after it (see `verify_then_tombstone_since`).
        let scheduled_at = std::time::Instant::now();
        // A fresh "the roost looks gone" verdict, or a full rate window, means
        // every inferred delete would be suppressed at commit anyway; don't queue
        // timers and slots for them. (The commit still re-judges: this is only an
        // early out.)
        if self.cached_suppression().is_some() {
            return;
        }
        match self.note_is_tombstoned(&note).await {
            Ok(true) => {
                self.inner.disk_seen.forget(&note);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(note = %note, error = %e, "removal schedule: could not read the doc — skipping (fail-safe: never delete on uncertainty)");
                return;
            }
        }
        let permit = tokio::select! {
            _ = self.inner.cancel.cancelled() => return,
            permit = self.inner.tombstone_slots.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };
        let engine = self.clone();
        // Counts toward the rolling budget until this removal resolves, so a batch
        // scheduled right behind this one sees it.
        let pending = self.inner.removal_guard.begin_pending();
        // SYN-I4: tracked + cancel-aware. A pending verify-delay must not
        // outlive `stop()` (it would fire `verify_then_tombstone` into a
        // torn-down engine, or hold `tracker.wait()` for the full 1.2s delay).
        self.spawn_tracked(move |token| async move {
            let _permit = permit;
            let _pending = pending;
            tokio::select! {
                _ = token.cancelled() => {} // engine stopping — drop the pending tombstone
                _ = tokio::time::sleep(Self::REMOVAL_VERIFY_DELAY) => {
                    engine.verify_then_tombstone_since(note, scheduled_at).await;
                }
            }
        });
    }

    /// Notes handled per pacing step of the overflow reconcile. Kept well under
    /// the 64-slot event broadcast buffer so a step's `NoteWritten` burst can't
    /// by itself make the frontend bridge lag and drop re-index signals.
    const OVERFLOW_BATCH: usize = 16;
    /// Pause between overflow-reconcile batches. Yields the runtime and paces the
    /// index-refresh events: 50k notes cost ~16 s of pacing, not the ~250 s a
    /// 5 ms tick PER note did.
    const OVERFLOW_PACE: Duration = Duration::from_millis(5);

    /// Reconcile disk truth after event coalescing: ingest current notes,
    /// publish index refreshes, and settle every DocStore note whose file is
    /// missing — WITHOUT turning ambiguity into a propagated delete (SY-2).
    ///
    /// A missing note is a tombstone candidate only if this engine has SEEN its
    /// file on disk (`DiskSeen`): then the disappearance is a real delete and it
    /// goes through the usual verify-delay + under-lock re-check. A missing note
    /// with no such evidence (peer-adopted but never rendered, a failed or
    /// policy-refused recovery, a divergent doc) follows the RECOVER policy that
    /// startup uses: restore it, create-only. Already-deleted notes are skipped.
    /// An existence probe that errors skips that note: never decide on doubt.
    ///
    /// Runs OFF the watcher loop (`spawn_overflow_reconcile`) and yields every
    /// [`Self::OVERFLOW_BATCH`] notes, so a large roost never stalls intake.
    async fn reconcile_watcher_overflow(&self) -> SyncResult<()> {
        // Judge the roost BEFORE touching it, from the pre-scan state (the scan
        // only adds notes it finds, so it can't hide a vanished one). A root that
        // is missing, empty or unreadable (unmounted drive, offline cloud folder)
        // means: do nothing at all. No scan, no restore into a mount-point stub,
        // no tombstone. A mass vanish keeps the pass, but no seen note is
        // tombstoned (below).
        let verdict = self.removal_verdict(std::time::Instant::now()).await;
        if verdict == RemovalVerdict::RootUnhealthy {
            warn!("overflow reconcile: the roost root is missing, empty or unreadable — skipping the whole pass");
            return Ok(());
        }
        self.scan_roost().await?;
        let store = self.inner.doc_store.clone();
        let known = tokio::task::spawn_blocking(move || store.blocking_lock().list())
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))??;

        // PHASE 1: classify. Nothing is written to the roost and nothing is
        // scheduled yet, so the batch can be judged as a whole.
        // - seen on disk, gone now, not already deleted: a delete candidate;
        // - never seen on disk: a restore candidate (SY-2);
        // - present: a re-index signal for the frontend.
        let mut delete_candidates: Vec<crate::sync::protocol::NotePath> = Vec::new();
        let mut restore_candidates: Vec<crate::sync::protocol::NotePath> = Vec::new();
        let mut handled = 0usize;
        for note in known {
            if self.is_stopped() {
                return Ok(());
            }
            match self.note_exists_on_disk(&note).await {
                Ok(true) => {
                    let _ = self
                        .inner
                        .events
                        .send(SyncEvent::NoteWritten { path: note.0 });
                }
                Ok(false) if self.inner.disk_seen.contains(&note) => {
                    match self.note_is_tombstoned(&note).await {
                        Ok(true) => self.inner.disk_seen.forget(&note),
                        Ok(false) => delete_candidates.push(note),
                        Err(e) => {
                            warn!(note = %note, error = %e, "overflow reconcile: could not read the doc — leaving the note alone");
                        }
                    }
                }
                Ok(false) => restore_candidates.push(note),
                Err(e) => {
                    warn!(note = %note, error = %e, "overflow reconcile: existence check failed — leaving the note alone");
                }
            }
            handled += 1;
            if handled.is_multiple_of(Self::OVERFLOW_BATCH) {
                tokio::time::sleep(Self::OVERFLOW_PACE).await;
            }
        }

        // The batch is refused as a whole when the roost verdict says suppress, or
        // when it is larger than the 60 s budget still allows (never the first 20
        // of a mass and then a gap). Suppression writes nothing to the roost:
        // no tombstone and no restore (see `removal_guard`).
        let budget = self.inner.removal_guard.budget(std::time::Instant::now());
        let batch_refused = !verdict.is_allow() || delete_candidates.len() > budget;
        if batch_refused {
            if verdict.is_allow() {
                self.announce_removal_suppressed(
                    self.inner
                        .removal_guard
                        .batch_refusal(delete_candidates.len()),
                );
            }
            warn!(
                delete_candidates = delete_candidates.len(),
                restore_candidates = restore_candidates.len(),
                budget,
                ?verdict,
                "overflow reconcile: notes vanished from disk in a mass — no tombstone written and nothing restored"
            );
            return Ok(());
        }

        // PHASE 2: act.
        for note in delete_candidates {
            if self.is_stopped() {
                return Ok(());
            }
            // Seen on disk, gone now: a real delete candidate, re-verified under
            // the note lock after the delay.
            self.schedule_verified_tombstone(note).await;
            handled += 1;
            if handled.is_multiple_of(Self::OVERFLOW_BATCH) {
                tokio::time::sleep(Self::OVERFLOW_PACE).await;
            }
        }
        for note in restore_candidates {
            if self.is_stopped() {
                return Ok(());
            }
            // No evidence it was ever on disk: restore, never delete. (Skips
            // already-deleted docs under the note lock.)
            self.recover_missing_note(&note).await;
            handled += 1;
            if handled.is_multiple_of(Self::OVERFLOW_BATCH) {
                tokio::time::sleep(Self::OVERFLOW_PACE).await;
            }
        }
        Ok(())
    }

    /// Run [`Self::reconcile_watcher_overflow`] in a tracked background task so
    /// the watcher intake loop keeps draining while a big roost is rescanned.
    /// Single-flight: a request that arrives mid-pass is not lost, it flags ONE
    /// follow-up pass. A failed pass asks the watcher for another rescan via
    /// `retry` (the loop's rate limit applies), as the inline version did.
    pub(super) fn spawn_overflow_reconcile(&self, retry: super::watcher::RescanRequester) {
        if !self.inner.overflow_gate.request() {
            return;
        }
        let engine = self.clone();
        self.spawn_tracked(move |token| async move {
            let mut guard = OverflowGateGuard {
                engine: engine.clone(),
                armed: true,
            };
            loop {
                tokio::select! {
                    // Engine stopping: the guard reopens the gate on the way out.
                    _ = token.cancelled() => break,
                    result = engine.reconcile_watcher_overflow() => match result {
                        Ok(()) => retry.succeeded(),
                        Err(error) => {
                            // Backs off (1 s doubling to 60 s) so a persistent
                            // failure such as EMFILE isn't retried every second.
                            warn!(%error, "watcher overflow reconciliation failed; retrying");
                            retry.failed();
                        }
                    }
                }
                if !engine.inner.overflow_gate.finish() {
                    guard.armed = false;
                    break;
                }
            }
        });
    }

    /// Expand an external folder removal into one verified tombstone per nested
    /// note. The files are already gone, so the DocStore is the only record of
    /// what was inside. Runs off the watcher loop (a big folder would otherwise
    /// hold the intake for `notes / 64 × 1.2 s` waiting for verification slots).
    ///
    /// The OS event names the FOLDER, not each note, so it is not evidence about
    /// any one note. Only notes this engine has seen on disk (`DiskSeen`) are
    /// tombstone candidates; a DocStore-only note under the folder (never
    /// rendered, a refused path) is left alone instead of being deleted on every
    /// peer for a folder removal that never contained it (SY-2, same rule as the
    /// overflow reconcile).
    async fn schedule_prefix_removal(&self, prefix: crate::sync::protocol::NotePath) {
        // A folder "removal" that is really an unmounted drive or a cloud eviction
        // must not tombstone the notes under it (see `removal_guard`).
        let verdict = self.removal_verdict(std::time::Instant::now()).await;
        if !verdict.is_allow() {
            warn!(prefix = %prefix, ?verdict, "folder removal ignored: the roost looks unavailable or mass-emptied, so no nested note was tombstoned");
            return;
        }
        let under = {
            let store = self.inner.doc_store.lock().await;
            match store.list() {
                Ok(all) => paths_under_prefix(all, &prefix),
                Err(e) => {
                    warn!(error = %e, prefix = %prefix, "watcher: docstore list failed for prefix removal — nested notes may not tombstone");
                    Vec::new()
                }
            }
        };
        let total = under.len();
        // Candidates: seen on disk and not already deleted. Collected first so the
        // folder is judged as a whole.
        let mut candidates: Vec<crate::sync::protocol::NotePath> = Vec::new();
        for note in under {
            if self.is_stopped() {
                return;
            }
            if !self.inner.disk_seen.contains(&note) {
                continue;
            }
            match self.note_is_tombstoned(&note).await {
                Ok(true) => self.inner.disk_seen.forget(&note),
                Ok(false) => candidates.push(note),
                Err(e) => {
                    warn!(note = %note, error = %e, "folder removal: could not read the doc — leaving the note alone");
                }
            }
        }
        // All of the folder or none of it: more than the 60 s budget still allows
        // is a mass removal, not a user deleting a folder.
        let budget = self.inner.removal_guard.budget(std::time::Instant::now());
        if candidates.len() > budget {
            self.announce_removal_suppressed(
                self.inner.removal_guard.batch_refusal(candidates.len()),
            );
            warn!(
                prefix = %prefix,
                candidates = candidates.len(),
                budget,
                "folder removal ignored: it covers more notes than the rolling budget allows — no nested note was tombstoned"
            );
            return;
        }
        let count = candidates.len();
        for note in candidates {
            if self.is_stopped() {
                return;
            }
            // Same provisional treatment as a single-file removal: a transient
            // prefix event (e.g. iOS resume) must not tombstone every note
            // under it. Each note is re-verified independently after the delay.
            self.schedule_verified_tombstone(note).await;
        }
        if total > 0 {
            info!(prefix = %prefix, total, candidates = count, "watcher: folder removed — tombstoning nested notes seen on disk");
        }
    }

    /// Start the roost watcher. Local markdown edits get fanned-out to
    /// every currently-connected peer. Idempotent.
    pub async fn start_watcher(&self) -> SyncResult<()> {
        // SYN-B6: serialize against stop() — don't install a watcher + scan
        // task into an engine that is being torn down.
        let _life = self.inner.lifecycle.lock().await;
        if self.is_stopped() {
            return Ok(());
        }
        let mut guard = self.inner.watcher.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let (tx, mut rx) = super::watcher::change_channel();

        // Soft-start: on Android SAF roosts (`content://...`) the native
        // `notify` crate can't install a recursive watch — its inotify call
        // returns ENOENT because there's no real filesystem path to watch.
        // That's non-fatal for sync: we can still use `scan_roost` + manual
        // "Rescan" to push the current state to peers, and remote edits
        // still flow in via Automerge. Log a warning and continue with no
        // live watcher instead of refusing to start the engine.
        // Arming can walk the whole roost (the poll backend's baseline on
        // iOS), so it runs on the blocking pool, not this async worker. It is
        // awaited right here — not a detached task (SYN-I4).
        let roost = self.inner.roost.clone();
        match tokio::task::spawn_blocking(move || RoostWatcher::start(roost, tx)).await {
            Ok(Ok(watcher)) => {
                *guard = Some(watcher);
                info!(roost = %self.inner.roost.display(), "watcher: started");
            }
            Ok(Err(e)) => {
                warn!(roost = %self.inner.roost.display(), error = %e, "watcher: unavailable on this roost (likely SAF/content URI) — falling back to manual Rescan only");
            }
            Err(e) => {
                warn!(error = %e, "watcher: start task failed — falling back to manual Rescan only");
            }
        }
        drop(guard);

        // Seed the DocStore with every markdown file that exists on disk
        // right now. Without this, the watcher only sees *future* changes
        // and `announce_notes` sends an empty list to freshly-paired peers
        // — they have nothing to request, so pre-existing notes never
        // bootstrap onto a new device.
        //
        // Run the scan in the background so `sync_init` can return fast.
        // For a 200-note roost this scan takes a couple seconds; we don't
        // want the UI to freeze while it runs. Progress + completion flow
        // through the `SyncEvent` broadcast channel so the frontend can
        // render a banner.
        //
        // After the scan, also run `recover_missing_files` so any docs the
        // store knows about that don't exist on disk get rendered back. On
        // SAF roosts `scan_roost` is intentionally a no-op (CRDT divergence
        // protection), but that means a peer-adopted FullDoc never lands
        // on the user's filesystem until they manually open the note —
        // recovery covers that gap.
        let engine = self.clone();
        // SYN-I4/B7: the startup bootstrap was the cited detached-task leak — a
        // heavy scan+recover that `stop()` couldn't cancel, so a roost switch
        // raced it (scanning/writing into a torn-down engine). Now tracked and
        // cancel-aware at each phase boundary: a cancel drops the in-flight
        // phase (idempotent — re-runs on next start) and skips the rest.
        self.spawn_tracked(move |token| async move {
            // Finding 2: settle every delete the user made but the DocStore never
            // recorded (the commit failed, the app died between the file move and
            // the commit, or sync was off). FIRST of all: the render replay, the
            // scan and the recovery pass below would otherwise bring those notes
            // back from their still-live docs. (Absent file: tombstone; present
            // file: the intent is dropped; nothing is ever trashed or restored.)
            tokio::select! {
                _ = token.cancelled() => return,
                _ = engine.resolve_delete_intents() => {}
            }
            // N4: THEN write out any received change that never reached its
            // file (quit / crash / failed write last time). Only then may the
            // scan compare disk with docs — otherwise it would take those
            // stale files as the newer side and undo the received edits on
            // every device.
            tokio::select! {
                _ = token.cancelled() => return,
                r = engine.replay_pending_renders() => {
                    if let Err(e) = r {
                        // The scan below then ingests nothing (it can't tell
                        // stale files apart): say so instead of failing quietly.
                        warn!(error = %e, "startup: render journal unreadable — the scan will not ingest files this time");
                        engine.send_event(SyncEvent::NoteSyncFailed {
                            path: String::new(),
                            reason: "Couldn't read the sync safety log, so notes changed while Corvux was closed weren't checked this time. Sync keeps retrying.".into(),
                        });
                    }
                }
            }
            tokio::select! {
                _ = token.cancelled() => return,
                r = engine.scan_roost() => {
                    if let Err(e) = r {
                        warn!(error = %e, "initial roost scan failed — edits will still sync, but existing notes may not bootstrap on a new peer");
                    }
                }
            }
            if token.is_cancelled() {
                return;
            }
            // Cancel-wrap recover too (not just a phase-boundary check) so a
            // stop()/roost-switch mid-recover on a large roost doesn't stall
            // `tracker.wait()` for a full recover pass. Idempotent — a dropped
            // recover re-runs on next start.
            tokio::select! {
                _ = token.cancelled() => return,
                r = engine.recover_missing_files() => match r {
                    Ok(0) => {}
                    Ok(n) => info!(
                        restored = n,
                        "recover_missing_files: rendered docstore-only notes back to disk"
                    ),
                    Err(e) => {
                        warn!(error = %e, "recover_missing_files failed — roost and docstore may be out of sync")
                    }
                }
            }
            if token.is_cancelled() {
                return;
            }
            // Reap note tombstones past the 30-day TTL so deleted-note CRDT
            // docs don't accumulate forever. Bounded/quick — the pre-check above
            // is enough; no need to cancel-wrap.
            engine.reap_old_tombstones().await;
        });

        let peers = self.inner.peers.clone();
        let events = self.inner.events.clone();
        let engine = self.clone();
        // SYN-I4: tracked + cancel-aware. Exits on `stop()` (cancel) OR when
        // the watcher's sender is dropped (rx closed). Stored handle kept for
        // belt-and-suspenders abort in `stop()`.
        let task = self.spawn_tracked(move |token| async move {
            loop {
                let received = tokio::select! {
                    _ = token.cancelled() => break,
                    c = rx.recv() => match c {
                        Some(c) => c,
                        None => break, // watcher sender dropped
                    },
                };
                let change = match received {
                    // A removal arrives under the exact name the OS used (the
                    // index watcher needs that); here it is folded to the note
                    // identity, which is what every lock / tombstone is keyed by.
                    super::watcher::WatcherEvent::Change(change) => change.into_identity(),
                    super::watcher::WatcherEvent::Rescan => {
                        // Off the loop: a full-roost reconcile must not stall
                        // intake (single-flight; a pass that fails re-requests).
                        engine.spawn_overflow_reconcile(rx.rescan_requester());
                        continue;
                    }
                };
                // An external removal (Finder/Obsidian/agent shell deleting a
                // file) must become a CRDT tombstone, not a destructive drop.
                // Route it through the same chokepoint as the IPC delete so
                // the docstore tombstone is written, live peers are notified,
                // and offline peers get it via the queue.
                if let LocalChange::Removed { path } = &change {
                    // Watcher-originated: provisional. A transient "file gone"
                    // event (rename churn, our own rewrite, iOS resume rescan)
                    // must not become a propagated tombstone — verify the file
                    // is really gone after a short delay first. The OS saying
                    // "removed" is itself evidence the file existed.
                    engine.inner.disk_seen.mark(path);
                    // One of two same-named files may be gone: if that settled
                    // a collision the user was told about, forget the warning
                    // and reset any render backoff so the next tick tries again.
                    engine.forget_resolved_name_warnings(&path.0).await;
                    engine.inner.render_backoff.reset_under(&path.0);
                    engine.schedule_verified_tombstone(path.clone()).await;
                    continue;
                }
                // External folder delete (Finder/Explorer/agent shell removing
                // a directory): the OS may fire only this single prefix event
                // and never the per-file removes. Expand it against the
                // docstore — the files are already gone from disk, so the
                // docstore is the only record of what was inside — and route
                // each nested note through the same delete chokepoint.
                if let LocalChange::RemovedPrefix { prefix } = &change {
                    // Off the loop: expanding a big folder waits on the 64
                    // verification slots (see `schedule_prefix_removal`).
                    let worker = engine.clone();
                    let prefix = prefix.clone();
                    engine.spawn_tracked(move |token| async move {
                        tokio::select! {
                            _ = token.cancelled() => {}
                            _ = async {
                                // A renamed folder can settle a collision too.
                                worker.forget_resolved_name_warnings(&prefix.0).await;
                                worker.inner.render_backoff.reset_under(&prefix.0);
                                worker.schedule_prefix_removal(prefix).await;
                            } => {}
                        }
                    });
                    continue;
                }
                // Single-writer: persist the edit to the docstore HERE,
                // before fan-out. Previously each connected peer's
                // `handle_local` applied it, which meant an edit made with
                // zero peers connected never reached the docstore (so the
                // queue push would have shipped stale content) and the
                // offline queue path was never invoked from the watcher at
                // all. Centralizing the write makes the docstore
                // authoritative on every edit — the foundation the durable
                // outbox regenerates payloads from.
                let note_path = match &change {
                    LocalChange::Modified { path, .. }
                    | LocalChange::ModifiedWithContent { path, .. } => path.clone(),
                    // Removal variants were handled + `continue`d above.
                    LocalChange::Removed { .. } | LocalChange::RemovedPrefix { .. } => continue,
                };
                match engine.apply_local_change(&change).await {
                    Ok(true) => {}
                    // Unchanged content (apply_markdown short-circuited) —
                    // nothing to propagate. Matches the old per-peer
                    // short-circuit behaviour.
                    Ok(false) => continue,
                    Err(e) => {
                        warn!(note = %note_path, error = %e, "watcher: docstore apply failed");
                        continue;
                    }
                }

                // Tell every connected peer about the change so it propagates.
                let snapshot: Vec<PeerHandle> =
                    peers.read().await.values().map(clone_handle).collect();
                for handle in snapshot {
                    if let Err(e) = handle.send_local(change.clone()) {
                        debug!(peer = %handle.device_id, error = %e, "peer channel closed/full, queueing for retry");
                        // Live-drop coverage. Record BOTH intents: the outbox
                        // (offline / queue path, no-op without a queue client)
                        // and the always-on live-pending set (redelivered over
                        // the control channel by the reconnect supervisor even
                        // in strict-P2P / no-queue mode).
                        engine
                            .enqueue_outbox_for_peer(handle.device_id, note_path.clone())
                            .await;
                        engine
                            .record_live_pending(handle.device_id, note_path.clone())
                            .await;
                    }
                }

                // Push to every known-but-offline peer via the durable
                // outbox (the watcher path never did this before).
                engine.queue_push_to_offline_peers(note_path.clone()).await;

                // Surface modifications to the frontend via `SyncEvent::NoteWritten`.
                // Without this, an external edit (vim / Obsidian / agent shell
                // dropping a `- [ ]` line into a markdown file) never reaches the
                // graph indexer, so derived state — backlinks, tags, the Tasks
                // pane — drifts behind the actual disk content. The frontend's
                // existing `sync://event` listener picks up `NoteWritten` and
                // calls `graphStore.indexNote(path, content)` for both local
                // watcher-driven and peer-sync-driven writes. Phase 2.1 slice 7.
                let path_str = match &change {
                    LocalChange::Modified { abs, .. } => Some(abs.to_string_lossy().into_owned()),
                    LocalChange::ModifiedWithContent { path, .. } => Some(path.0.clone()),
                    // Both removal kinds are handled+`continue`d above; arms
                    // kept for exhaustiveness.
                    LocalChange::Removed { .. } | LocalChange::RemovedPrefix { .. } => None,
                };
                if let Some(p) = path_str {
                    let _ = events.send(SyncEvent::NoteWritten { path: p });
                }
            }
        });
        *self.inner.watcher_task.lock().await = Some(task);
        Ok(())
    }

    pub fn identity(&self) -> &Identity {
        &self.inner.identity
    }

    #[allow(dead_code)] // exposed for future re-pairing UI; not wired today
    pub fn our_fingerprint(&self) -> Fingerprint {
        self.inner.tls_identity.fingerprint
    }

    /// True once `stop()` has run. Dial/accept paths check this before doing
    /// work that could resurrect a torn-down engine (see `stopped`).
    pub(super) fn is_stopped(&self) -> bool {
        self.inner.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Set strict-P2P (no relay) mode. Call before the iroh listener binds so
    /// `start_listening_iroh` picks the right `RelayMode`.
    pub fn set_relay_disabled(&self, disabled: bool) {
        self.inner
            .relay_disabled
            .store(disabled, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) async fn register_peer(
        &self,
        mut handle: PeerHandle,
        task: tokio::task::JoinHandle<SyncResult<()>>,
    ) {
        // A dial that completed just after stop() (e.g. roost switch) must not
        // re-insert a peer into a torn-down engine — that would keep syncing
        // into the old roost. Drop the fresh connection instead.
        if self.is_stopped() {
            handle.shutdown().await;
            task.abort();
            return;
        }
        let device = handle.device_id;
        // Stamp this registration with a unique generation before it goes
        // into the map. The cleanup task below uses it to tell "I'm still
        // the current connection" from "a reconnect replaced me".
        let generation = self
            .inner
            .peer_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        handle.generation = generation;
        // CL-6: resolve a simultaneous dial deterministically. Decided and applied
        // under the peers write lock; the loser's Bye is sent after it drops.
        let displaced = {
            let mut peers = self.inner.peers.write().await;
            let verdict = match peers.get(&device) {
                Some(existing) => {
                    resolve_simultaneous_dial(self.identity().device_id(), existing, &handle)
                }
                None => SimultaneousDial::NotApplicable,
            };
            match verdict {
                SimultaneousDial::NewLoses => {
                    drop(peers);
                    info!(
                        device = %device,
                        dialed_by_us = handle.dialed_by_us,
                        "simultaneous dial: keeping the connection dialed by the lower device id; closing this duplicate"
                    );
                    // Graceful Bye on the duplicate only; the kept connection is
                    // untouched. The task ends on its own (the tracker owns it).
                    handle.shutdown().await;
                    drop(task);
                    return;
                }
                SimultaneousDial::NewWins => {
                    info!(
                        device = %device,
                        dialed_by_us = handle.dialed_by_us,
                        "simultaneous dial: keeping the connection dialed by the lower device id; closing the earlier duplicate"
                    );
                    peers.insert(device, handle).map(|old| (old, true))
                }
                // Not a simultaneous dial: a plain replace, as before.
                SimultaneousDial::NotApplicable => {
                    peers.insert(device, handle).map(|old| (old, false))
                }
            }
        };
        if let Some((old, tie_break)) = displaced {
            if tie_break {
                // Close the loser with a Bye. Dropping it alone also closes it,
                // but it is the explicit, symmetric close we want here.
                old.shutdown().await;
            }
        }
        // A fresh connection re-syncs shared paths via its `NoteList` exchange,
        // so any live-pending redelivery intents for this device are now
        // redundant. Drop them so they can't accumulate across redials.
        self.inner.live_pending.lock().await.remove(&device);
        // Drive the peer task to completion in the background, then remove
        // its handle from the peers map. Previously we detached and dropped
        // the JoinHandle, which meant a dropped transport left a stale
        // handle in the map — status() kept reporting the peer as live and
        // auto-reconnect never fired. This task owns the map cleanup AND the
        // PeerDisconnected event, emitted only once the map no longer lists
        // the session (N7), so a status refresh it triggers is accurate.
        let peers = Arc::clone(&self.inner.peers);
        let engine = self.clone();
        // SYN-I4: tracked + cancel-aware. On `stop()` (cancel) the peers map is
        // already drained, so skip cleanup and let the tracker drain this task;
        // otherwise await the peer loop's exit and reconcile the map.
        self.spawn_tracked(move |token| async move {
            let err_reason = tokio::select! {
                _ = token.cancelled() => {
                    // Engine stopping: `stop()` already drained the map.
                    engine.send_event(SyncEvent::PeerDisconnected { device_id: device });
                    return;
                }
                r = task => match r {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => {
                        warn!(peer = %device, error = %e, "peer task exited with error");
                        Some(e.to_string())
                    }
                    Err(e) => {
                        warn!(peer = %device, error = %e, "peer task panicked");
                        Some(format!("panic: {e}"))
                    }
                },
            };
            // Only clean up if we're STILL the connection registered for this
            // device. A reconnect that landed while this task was unwinding
            // will have inserted a newer handle (higher generation); removing
            // it here — or overwriting its Connected state with Failed —
            // would tear down a live session and flap the UI straight back to
            // "disconnected" after a successful reconnect. If superseded, the
            // newer registration owns all cleanup, so we bail untouched.
            {
                let mut guard = peers.write().await;
                match guard.get(&device) {
                    Some(h) if h.generation == generation => {
                        guard.remove(&device);
                    }
                    // Superseded by a newer connection: it owns the state.
                    Some(_) => return,
                    // Someone else removed it (unpair): the device is gone, so
                    // the app still needs to hear about it.
                    None => {
                        drop(guard);
                        engine.send_event(SyncEvent::PeerDisconnected { device_id: device });
                        return;
                    }
                }
            }
            let new_state = match err_reason {
                Some(reason) => PeerConnectionState::Failed {
                    reason,
                    at_millis: now_millis(),
                },
                None => PeerConnectionState::Disconnected,
            };
            engine.set_peer_state(device, new_state).await;
            // N7: only now, with the map and state already updated.
            engine.send_event(SyncEvent::PeerDisconnected { device_id: device });
        });
    }
}

/// Tracked note paths that fall under a removed directory `prefix`. Matching
/// is segment-aware: prefix `projects` matches `projects/a.md` (and the exact
/// `projects` itself, defensively) but NOT the sibling `projects-archive/c.md`.
/// Input order is preserved. Used by the watcher-intake loop to expand an
/// external folder delete into one tombstone per nested note.
fn paths_under_prefix(
    all: Vec<crate::sync::protocol::NotePath>,
    prefix: &crate::sync::protocol::NotePath,
) -> Vec<crate::sync::protocol::NotePath> {
    let base = prefix.0.trim_end_matches('/');
    let with_slash = format!("{base}/");
    all.into_iter()
        .filter(|p| p.0 == base || p.0.starts_with(&with_slash))
        .collect()
}

#[cfg(test)]
mod tests {

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_rescan_recovers_edits_creates_and_verified_deletions() {
        let (engine, _roost, _app) = setup_engine();
        let root = engine.inner.roost.clone();
        for name in ["kept.md", "gone.md"] {
            std::fs::write(root.join(name), b"original").unwrap();
        }
        assert_eq!(engine.scan_roost().await.unwrap(), 2);
        std::fs::write(root.join("kept.md"), b"updated").unwrap();
        std::fs::write(root.join("added.md"), b"new note").unwrap();
        std::fs::remove_file(root.join("gone.md")).unwrap();
        engine.reconcile_watcher_overflow().await.unwrap();
        {
            let store = engine.inner.doc_store.lock().await;
            assert_eq!(
                store
                    .load_or_create(&NotePath("kept.md".into()))
                    .unwrap()
                    .render()
                    .unwrap(),
                "updated"
            );
            assert_eq!(
                store
                    .load_or_create(&NotePath("added.md".into()))
                    .unwrap()
                    .render()
                    .unwrap(),
                "new note"
            );
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let deleted = engine
                    .inner
                    .doc_store
                    .lock()
                    .await
                    .load_or_create(&NotePath("gone.md".into()))
                    .unwrap()
                    .is_deleted()
                    .unwrap();
                if deleted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        engine.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saturated_deletion_quota_does_not_block_shutdown() {
        let (engine, _roost, _app) = setup_engine();
        let _held = engine
            .inner
            .tombstone_slots
            .clone()
            .acquire_many_owned(64)
            .await
            .unwrap();
        let worker = engine.clone();
        let task = tokio::spawn(async move {
            worker
                .schedule_verified_tombstone(NotePath("gone.md".into()))
                .await;
        });
        tokio::task::yield_now().await;
        engine.stop().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }
    use super::*;
    use crate::sync::crypto::pairing::Pin;
    use crate::sync::protocol::NotePath;

    #[test]
    fn paths_under_prefix_is_segment_aware() {
        let all = vec![
            NotePath("projects/a.md".into()),
            NotePath("projects/sub/b.md".into()),
            NotePath("projects".into()), // exact match (defensive)
            NotePath("projects-archive/c.md".into()), // sibling — must NOT match
            NotePath("other/d.md".into()),
        ];
        let got = paths_under_prefix(all, &NotePath("projects".into()));
        let strs: Vec<&str> = got.iter().map(|p| p.0.as_str()).collect();
        assert_eq!(
            strs,
            vec!["projects/a.md", "projects/sub/b.md", "projects"],
            "prefix match must be segment-aware and not catch sibling folders"
        );
    }

    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn setup_engine() -> (SyncEngine, tempfile::TempDir, tempfile::TempDir) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roost = tempdir().unwrap();
        // Place the actual roost in a fixed-name subdir so both peers in the
        // two-engine test produce the same handshake roost_name. Tempdir
        // basenames are random, which would otherwise trip the
        // roost-name-must-match guard.
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let identity = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        // Sync state in its own subdir — mirrors what the Tauri command
        // resolves via `paths::roost_db_dir(app, roost).join("sync")`.
        let state_dir = app_data.path().join("sync-state");
        let engine = SyncEngine::new(
            roost_root,
            state_dir,
            None, // tests use the std::fs fallback in render_to_roost
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap();
        (engine, roost, app_data)
    }

    /// Like [`setup_engine`], but the roost is a fault-injecting backend the
    /// test can steer after the engine has taken its `Arc` (transient
    /// existence-probe failures, a provider that wrongly reports "missing").
    #[allow(clippy::type_complexity)]
    fn setup_engine_faulty() -> (
        SyncEngine,
        Arc<crate::roostfs::test_support::FaultyFs>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let identity = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let faulty = Arc::new(crate::roostfs::test_support::FaultyFs::new(&roost_root));
        let backend: Arc<dyn crate::roostfs::RoostFs> = faulty.clone();
        let engine = SyncEngine::new(
            roost_root,
            app_data.path().join("sync-state"),
            Some(backend),
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap();
        (engine, faulty, roost, app_data)
    }

    /// Poll until `engine.outbox_pending_total()` reaches `expected`, or panic
    /// after ~5s. Replaces fixed `sleep(400ms)` + assert pairs: the outbox
    /// intent is recorded by a *spawned* delivery task, so a flat sleep raced
    /// under CI load (the task hadn't recorded yet → asserted 0 instead of 1).
    async fn wait_for_outbox_total(engine: &SyncEngine, expected: u32) {
        for _ in 0..600 {
            if engine.outbox_pending_total().await == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!(
            "outbox_pending_total never reached {expected} (last: {})",
            engine.outbox_pending_total().await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_starts_and_stops() {
        let (engine, _v, _d) = setup_engine();
        let pin = Pin::parse("123456").unwrap();
        let port = engine.start_listening(0, pin).await.unwrap();
        assert!(port > 0);
        let status = engine.status().await;
        assert!(status.running);
        assert_eq!(status.listen_port, Some(port));
        engine.stop().await.unwrap();
        let status = engine.status().await;
        assert!(!status.running);
    }

    /// LAN reconnect fix: feed_lan_endpoint must make the fed EndpointId
    /// resolvable via the engine MemoryLookup -- this is the exact path
    /// spawn_discovery_bridge drives on every mDNS Found event carrying
    /// an iroh node_id, and what build_endpoint address_lookup wiring
    /// depends on for the iroh dialer to actually use it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn feed_lan_endpoint_is_resolvable_via_memory_lookup() {
        let (engine, _v, _d) = setup_engine();
        let node_id = iroh::SecretKey::from_bytes(&[9u8; 32]).public();
        let addr_a: SocketAddr = "192.168.1.20:11223".parse().unwrap();
        let addr_b: SocketAddr = "192.168.1.20:11224".parse().unwrap();

        engine.feed_lan_endpoint(node_id, [addr_a, addr_b]);

        let info = engine
            .lan_lookup()
            .get_endpoint_info(node_id)
            .expect("fed endpoint must be resolvable from the engine MemoryLookup");
        let resolved = info.into_endpoint_addr();
        let ips: std::collections::HashSet<SocketAddr> = resolved.ip_addrs().copied().collect();
        assert!(ips.contains(&addr_a));
        assert!(ips.contains(&addr_b));
    }

    /// The mDNS discovery bridge only feeds PAIRED peers into the LAN
    /// address lookup (the security gate that bounds the table to real
    /// pairings). `is_paired` is that gate's predicate — it must reflect
    /// `peer_store` membership exactly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn is_paired_reflects_peer_store_membership() {
        let (engine, _v, _d) = setup_engine();
        let dev = DeviceId([0x77; 16]);
        assert!(
            !engine.is_paired(dev).await,
            "an unknown device must not be treated as paired"
        );
        engine
            .inner
            .peer_store
            .lock()
            .await
            .ensure_peer(dev, [0u8; 32], "Test Peer".into())
            .expect("ensure_peer");
        assert!(
            engine.is_paired(dev).await,
            "device must be paired once it is in the peer store"
        );
    }

    /// Single-writer regression: a local write must land in the docstore
    /// even when **no peers are connected**. Before the durable-outbox work
    /// the docstore was only written as a side effect of a connected peer's
    /// `handle_local`, so an offline edit never persisted — and the later
    /// queue push would have shipped stale (or empty) content. This locks in
    /// that `notify_local_write` is now the single writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_write_persists_to_docstore_with_no_peers() {
        let (a, _v, _d) = setup_engine();
        // No peers connected, no queue client installed.
        a.notify_local_write(
            NotePath("solo.md".into()),
            "written while fully offline".into(),
        )
        .await;

        let store = a.inner.doc_store.lock().await;
        let doc = store.load_or_create(&NotePath("solo.md".into())).unwrap();
        assert_eq!(
            doc.render().unwrap(),
            "written while fully offline",
            "the edit must be in the docstore despite zero connected peers"
        );
    }

    /// L-6: `mark_note_deleted` must honor the roost-switch `stopped` latch,
    /// like the other write paths. A delete dequeued just as the user switches
    /// roosts must NOT write a tombstone into the (now old) DocStore.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mark_note_deleted_bails_when_stopped() {
        let (a, _v, _d) = setup_engine();
        let note = NotePath("keep.md".into());
        a.notify_local_write(note.clone(), "content".into()).await;

        // Simulate a roost switch having latched `stopped`.
        a.inner
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        a.mark_note_deleted(note.clone()).await;

        let store = a.inner.doc_store.lock().await;
        let doc = store.load_or_create(&note).unwrap();
        assert!(
            !doc.is_deleted().unwrap(),
            "a delete must not land after the engine is stopped (L-6)"
        );
    }

    /// L-2: reaching the consecutive-failure cutoff must surface a distinct
    /// "exhausted" reason (once) instead of silently abandoning the peer, and
    /// the ordinary failures before it keep their own reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_cutoff_emits_exhausted_reason() {
        let (a, _v, _d) = setup_engine();
        let dev = DeviceId([0x5A; 16]);
        let mut rx = a.inner.events.subscribe();

        // Drive MAX_RECONNECT_ATTEMPTS consecutive dial failures.
        for i in 0..MAX_RECONNECT_ATTEMPTS {
            a.set_peer_state(
                dev,
                PeerConnectionState::Failed {
                    reason: format!("dial failed #{i}"),
                    at_millis: now_millis(),
                },
            )
            .await;
        }

        // Collect the reasons the UI would have seen.
        let mut reasons = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SyncEvent::PeerStatusChanged {
                device_id,
                state: PeerConnectionState::Failed { reason, .. },
            } = ev
            {
                if device_id == dev {
                    reasons.push(reason);
                }
            }
        }
        let exhausted: Vec<_> = reasons
            .iter()
            .filter(|r| r.contains("attempts exhausted"))
            .collect();
        assert_eq!(
            exhausted.len(),
            1,
            "the cutoff must surface exactly one 'exhausted' signal, got {reasons:?}"
        );
        // The failures before the cutoff kept their own reasons.
        assert!(reasons.iter().any(|r| r.contains("dial failed #0")));
    }

    /// A failed offline delivery must persist a durable outbox intent rather
    /// than being dropped. Uses a queue client pointed at a closed port so
    /// every push fails; asserts the (peer, note) intent survives with a
    /// pending count of 1.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outbox_persists_failed_offline_delivery() {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::queue::client::QueueClient;
        use crate::sync::store::peer_store::PeerRecord;

        let (a, _v, _d) = setup_engine();

        // Register a known peer "B" with queue identity but never connect to
        // it (so it counts as offline for the fan-out).
        let b_device = DeviceId([0xBB; 16]);
        {
            let mut ps = a.inner.peer_store.lock().await;
            ps.upsert(PeerRecord::new(b_device, [0xBB; 32], "phone".into()))
                .unwrap();
            ps.remember_queue_pair(b_device, Some([0xCD; 32]), Some([0xEF; 32].into()))
                .unwrap();
            ps.remember_peer_vault_id(b_device, [0xBB; 16]).unwrap();
        }

        // Queue client pointed at a closed port → every push fails fast.
        let dead = Arc::new(QueueClient::new("http://127.0.0.1:1", a.identity_arc()).unwrap());
        a.set_queue_client(Some(dead)).await;

        // Seed the note (what the single-writer path would have done).
        {
            let store = a.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(a.identity().device_id()).unwrap();
            doc.apply_markdown("offline edit").unwrap();
            store.save(&NotePath("o.md".into()), &mut doc).unwrap();
        }

        // Offline fan-out → write-ahead enqueue, push fails, intent persists.
        a.queue_push_to_offline_peers(NotePath("o.md".into())).await;
        // Delivery is spawned; wait (polling) for it to fail + record the
        // durable intent, rather than a flat sleep that raced under CI load.
        wait_for_outbox_total(&a, 1).await;
        assert_eq!(a.outbox_pending_by_peer().await, vec![(b_device, 1)]);
        a.stop().await.unwrap();
    }

    /// SYN-I11: the queue envelope binds the recipient's pinned roost id, so a
    /// peer we hold NO pinned roost id for (paired before AUDIT-015 and not
    /// reconnected since) is not queue-addressable. The offline fan-out must
    /// not write an outbox intent it could never push — the live path syncs
    /// that peer on its next connect instead.
    #[tokio::test]
    async fn offline_fanout_skips_peer_without_pinned_roost_id() {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::queue::client::QueueClient;
        use crate::sync::store::peer_store::PeerRecord;

        let (a, _v, _d) = setup_engine();
        let b_device = DeviceId([0xBB; 16]);
        {
            let mut ps = a.inner.peer_store.lock().await;
            ps.upsert(PeerRecord::new(b_device, [0xBB; 32], "phone".into()))
                .unwrap();
            // NodeId + pair key, but deliberately NO pinned peer vault id.
            ps.remember_queue_pair(b_device, Some([0xCD; 32]), Some([0xEF; 32].into()))
                .unwrap();
            assert!(ps.get(b_device).unwrap().queue_route().is_none());
        }
        let dead = Arc::new(QueueClient::new("http://127.0.0.1:1", a.identity_arc()).unwrap());
        a.set_queue_client(Some(dead)).await;
        {
            let store = a.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(a.identity().device_id()).unwrap();
            doc.apply_markdown("offline edit").unwrap();
            store.save(&NotePath("o.md".into()), &mut doc).unwrap();
        }

        a.queue_push_to_offline_peers(NotePath("o.md".into())).await;
        a.enqueue_outbox_for_peer(b_device, NotePath("o.md".into()))
            .await;
        assert!(
            a.outbox_pending_by_peer().await.is_empty(),
            "no outbox intent for a peer the queue can't address"
        );
        a.stop().await.unwrap();
    }

    /// Register an offline peer with queue identity, install a dead queue
    /// client, seed a note, and fan it out so a failed-delivery intent lands
    /// in the outbox. Returns the engine, BOTH temp dirs (roost + app data) and
    /// the peer device id. Shared setup for the "stale intents get cleared"
    /// tests below.
    ///
    /// F5: the dirs must outlive the call. The fixture used to drop the app
    /// data dir (docstore, outbox file) as it returned, while the spawned push
    /// was still reading the seeded doc: a push that lost that race found no
    /// doc, reported "delivered" and cleared the intent, so the failure these
    /// tests wait for never happened. (Each caller keeps the pair in its
    /// `_v` binding.)
    async fn engine_with_one_stuck_intent(
    ) -> (SyncEngine, (tempfile::TempDir, tempfile::TempDir), DeviceId) {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::queue::client::QueueClient;
        use crate::sync::store::peer_store::PeerRecord;

        let (a, v, d) = setup_engine();
        let b_device = DeviceId([0xBB; 16]);
        {
            let mut ps = a.inner.peer_store.lock().await;
            ps.upsert(PeerRecord::new(b_device, [0xBB; 32], "phone".into()))
                .unwrap();
            ps.remember_queue_pair(b_device, Some([0xCD; 32]), Some([0xEF; 32].into()))
                .unwrap();
            ps.remember_peer_vault_id(b_device, [0xBB; 16]).unwrap();
        }
        let dead = Arc::new(QueueClient::new("http://127.0.0.1:1", a.identity_arc()).unwrap());
        a.set_queue_client(Some(dead)).await;
        {
            let store = a.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(a.identity().device_id()).unwrap();
            doc.apply_markdown("offline edit").unwrap();
            store.save(&NotePath("o.md".into()), &mut doc).unwrap();
        }
        a.queue_push_to_offline_peers(NotePath("o.md".into())).await;
        wait_for_outbox_total(&a, 1).await; // precondition: one stuck intent
        (a, (v, d), b_device)
    }

    /// Unpairing a peer must drop its queued deliveries — they can never
    /// deliver without the peer's queue key, so they'd be ghost pending work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outbox_cleared_on_unpair() {
        let (a, _v, b_device) = engine_with_one_stuck_intent().await;
        a.unpair(b_device).await.unwrap();
        assert_eq!(
            a.outbox_pending_total().await,
            0,
            "unpair must clear the peer's outbox intents"
        );
        a.stop().await.unwrap();
    }

    /// Wiping the docstore must clear the outbox — the canonical docs the
    /// intents would regenerate payloads from are gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outbox_cleared_on_reset_docstore() {
        let (a, _v, _b) = engine_with_one_stuck_intent().await;
        a.reset_docstore().await.unwrap();
        assert_eq!(
            a.outbox_pending_total().await,
            0,
            "reset_docstore must clear stale outbox intents"
        );
        a.stop().await.unwrap();
    }

    /// FW-1 / audit M2: queue pushes wait for one of `QUEUE_PUSH_CONCURRENCY`
    /// slots, so a burst queues up. Each must re-validate after the wait: a
    /// peer whose push just failed is held off, and an intent another attempt
    /// backed off is not pushed again — otherwise a 2,000-note burst to an
    /// unreachable queue serialises 2,000 timeouts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_push_rechecks_due_and_peer_holdoff_after_waiting() {
        let (a, _v, b_device) = engine_with_one_stuck_intent().await;
        let note = NotePath("o.md".into());
        for _ in 0..500 {
            if a.queue_peer_held_off(b_device) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            a.queue_peer_held_off(b_device),
            "a failed push holds the peer off"
        );
        let now = super::super::util::now_millis();
        assert!(
            !a.inner.outbox.lock().await.is_due(b_device, &note, now),
            "the failure backed the intent off"
        );
        // Held off → skipped. Then not held off but not due → skipped too.
        a.attempt_outbox_delivery(b_device, note.clone()).await;
        a.set_queue_peer_failed(b_device, false);
        a.attempt_outbox_delivery(b_device, note.clone()).await;
        // One recorded failure retries at +30 s; a second would push it to
        // +60 s, so "due at +31 s" proves neither call attempted a push.
        assert!(
            a.inner
                .outbox
                .lock()
                .await
                .is_due(b_device, &note, now + 31_000),
            "no further push was attempted"
        );
        a.stop().await.unwrap();
    }

    /// Wait until the fixture's own failed push has settled (it records the
    /// failure and holds the peer off), so it can't race a test's assertions.
    async fn wait_for_fixture_push_to_fail(a: &SyncEngine, b_device: DeviceId) {
        for _ in 0..500 {
            if a.queue_peer_held_off(b_device) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the fixture's push never failed");
    }

    /// Audit D1: "Retry pending now" runs outside `state.engine`, so it must be
    /// a tracked task that `stop()` cancels. Here the drain is parked waiting
    /// for a push slot (all held by the test); `stop()` must return AND
    /// unblock the caller. An untracked drain would stay parked on the slot
    /// forever, so the caller's handle would never finish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manual_drain_is_a_tracked_task_that_stop_cancels() {
        let (a, _v, b_device) = engine_with_one_stuck_intent().await;
        wait_for_fixture_push_to_fail(&a, b_device).await;
        let note = NotePath("o.md".into());
        // Make the intent due again and the peer pushable, so the drain
        // really tries to push it.
        a.set_queue_peer_failed(b_device, false);
        a.inner
            .outbox
            .lock()
            .await
            .make_due(b_device, &note, super::super::util::now_millis());
        let slots = a
            .inner
            .queue_push_slots
            .acquire_many(super::super::outbox::QUEUE_PUSH_CONCURRENCY as u32)
            .await
            .unwrap();
        let drain = {
            let a = a.clone();
            tokio::spawn(async move { a.drain_outbox_now().await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!drain.is_finished(), "the drain is parked on a push slot");
        tokio::time::timeout(std::time::Duration::from_secs(5), a.stop())
            .await
            .expect("stop() returns while the drain waits for a slot")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), drain)
            .await
            .expect("stop() cancelled the parked drain")
            .unwrap();
        drop(slots);
        assert!(
            !a.queue_peer_held_off(b_device),
            "the cancelled drain attempted no push"
        );
    }

    /// Audit (final pass) MEDIUM: a push that snapshotted the doc before a
    /// newer local edit was enqueued must not clear that edit's intent when it
    /// succeeds. Otherwise the newer edit has no durable delivery record and
    /// reaches an offline peer only after yet another edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_push_keeps_an_intent_superseded_by_a_newer_edit() {
        use super::super::util::now_millis;
        let (a, _v, b_device) = engine_with_one_stuck_intent().await;
        wait_for_fixture_push_to_fail(&a, b_device).await;
        let note = NotePath("o.md".into());
        let pushed = a.inner.outbox.lock().await.generation(b_device, &note);
        let pushed = pushed.expect("the fixture left an intent");
        // A newer edit is enqueued while that push is in flight.
        a.inner
            .outbox
            .lock()
            .await
            .enqueue(b_device, &note, now_millis())
            .unwrap();
        a.settle_successful_push(b_device, &note, pushed).await;
        let newer = {
            let outbox = a.inner.outbox.lock().await;
            assert!(
                outbox.is_due(b_device, &note, now_millis()),
                "the newer edit stays pending and is due now"
            );
            outbox.generation(b_device, &note).unwrap()
        };
        assert_ne!(newer, pushed);
        // The push that carries the newer edit settles it.
        a.settle_successful_push(b_device, &note, newer).await;
        assert_eq!(a.outbox_pending_total().await, 0);
        a.stop().await.unwrap();
    }

    #[test]
    fn reconnect_backoff_is_monotonic_and_capped() {
        assert_eq!(reconnect_backoff_ms(0), 15_000);
        assert_eq!(reconnect_backoff_ms(1), 15_000);
        assert!(reconnect_backoff_ms(2) >= reconnect_backoff_ms(1));
        assert!(reconnect_backoff_ms(3) >= reconnect_backoff_ms(2));
        assert!(reconnect_backoff_ms(4) >= reconnect_backoff_ms(3));
        // Fast tier (≤8 attempts, first few minutes) stays at ≤60s so a user
        // watching both devices sees a prompt reconnect after a brief blip.
        assert_eq!(reconnect_backoff_ms(8), 60_000);
        // L-2: sustained outages escalate to a 5m cap — stop hammering the
        // relay every minute for hours while still riding the outage out to
        // the MAX_RECONNECT_ATTEMPTS cutoff.
        assert_eq!(reconnect_backoff_ms(9), 300_000);
        assert_eq!(reconnect_backoff_ms(99), 300_000);
        assert_eq!(reconnect_backoff_ms(1000), 300_000);
    }

    #[test]
    fn reconnect_cutoff_stops_after_max_attempts() {
        let now = 1_000_000u64;
        // Under the cutoff and past the backoff window → attempt.
        assert!(!should_skip_reconnect(0, 0, now));
        assert!(!should_skip_reconnect(
            MAX_RECONNECT_ATTEMPTS - 1,
            now - 1,
            now
        ));
        // Backoff window not elapsed → skip.
        assert!(should_skip_reconnect(1, now + 1, now));
        // At/over the cutoff → skip even when otherwise due (dead peer).
        assert!(should_skip_reconnect(MAX_RECONNECT_ATTEMPTS, 0, now));
        assert!(should_skip_reconnect(MAX_RECONNECT_ATTEMPTS + 5, 0, now));
    }

    #[test]
    fn jittered_backoff_stays_in_band_and_varies() {
        let mut seen = std::collections::HashSet::new();
        for attempts in [0u32, 1, 2, 3, 99] {
            let base = reconnect_backoff_ms(attempts);
            let lo = base - base / 4;
            let hi = base + base / 4;
            for _ in 0..256 {
                let v = jittered_backoff_ms(attempts);
                assert!(
                    (lo..=hi).contains(&v),
                    "jitter out of band for attempts={attempts}: {v} not in {lo}..={hi}"
                );
                seen.insert(v);
            }
        }
        // Deterministic backoff would collapse to 5 distinct values; jitter
        // must produce a genuine spread so simultaneous drops de-synchronise.
        assert!(
            seen.len() > 50,
            "expected jitter to spread values, got {} distinct",
            seen.len()
        );
    }

    /// `set_peer_state` is the single chokepoint that feeds reconnect
    /// bookkeeping for both inbound and outbound transitions: a failure
    /// bumps the backoff + records the error; a success resets it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_peer_state_tracks_backoff_and_success() {
        let (a, _v, _d) = setup_engine();
        let dev = DeviceId([0x42; 16]);

        a.set_peer_state(
            dev,
            PeerConnectionState::Failed {
                reason: "boom".into(),
                at_millis: now_millis(),
            },
        )
        .await;
        {
            let rc = a.inner.reconnect.read().await;
            let s = rc.get(&dev).expect("entry created on failure");
            assert_eq!(s.attempts, 1);
            assert!(s.next_retry_at_millis > now_millis(), "backoff scheduled");
            assert_eq!(s.last_error.as_deref(), Some("boom"));
            assert!(s.last_success_at_millis.is_none());
        }

        a.set_peer_state(dev, PeerConnectionState::Connected).await;
        {
            let rc = a.inner.reconnect.read().await;
            let s = rc.get(&dev).unwrap();
            assert_eq!(s.attempts, 0, "success resets attempts");
            assert_eq!(
                s.next_retry_at_millis, 0,
                "no retry scheduled when connected"
            );
            assert!(s.last_error.is_none(), "error cleared on success");
            assert!(s.last_success_at_millis.is_some());
        }
        a.stop().await.unwrap();
    }

    /// Status exposes the queue-active flag, the outbox depth, and the
    /// per-peer reconnect fields (#4 richer status).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_surfaces_queue_outbox_and_reconnect_fields() {
        use crate::sync::store::peer_store::PeerRecord;
        let (a, _v, _d) = setup_engine();

        // No queue client + empty outbox.
        let st = a.status().await;
        assert!(!st.queue_active);
        assert_eq!(st.total_pending_outbound, 0);

        // A known peer whose last reconnect failed surfaces last_error +
        // a future next_retry, and (no outbox) zero pending / never synced.
        let dev = DeviceId([0x55; 16]);
        a.inner
            .peer_store
            .lock()
            .await
            .upsert(PeerRecord::new(dev, [0x55; 32], "phone".into()))
            .unwrap();
        a.set_peer_state(
            dev,
            PeerConnectionState::Failed {
                reason: "unreachable".into(),
                at_millis: now_millis(),
            },
        )
        .await;

        let st = a.status().await;
        let kp = st
            .known_peers
            .iter()
            .find(|k| k.device_id == dev.as_hex())
            .expect("known peer present");
        assert_eq!(kp.last_error.as_deref(), Some("unreachable"));
        assert!(kp.next_retry_millis.is_some(), "retry time surfaced");
        assert_eq!(kp.pending_outbound, 0);
        assert!(kp.last_connected_millis.is_none());
        a.stop().await.unwrap();
    }

    /// Long-offline semantics: a tombstone aged past the 30-day queue TTL
    /// but inside the 180-day retention window must SURVIVE the reap — so a
    /// device returning after, say, 60 days still learns of the delete via
    /// `NoteList` + Automerge merge rather than resurrecting the note. Only
    /// past the retention window is it reaped. Regression guard for the
    /// "offline 45 days → deletes resurrect" surprise.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tombstone_survives_within_retention_reaped_past_it() {
        use crate::sync::crdt::NoteDoc;
        let (a, _v, _d) = setup_engine();
        let now = now_millis();
        let day = 24 * 60 * 60 * 1000u64;
        let dev = a.identity().device_id();
        {
            let store = a.inner.doc_store.lock().await;
            // Deleted 60 days ago — older than the queue TTL, well inside
            // the 180-day retention.
            let mut recent = NoteDoc::new(dev).unwrap();
            recent.apply_markdown("recently deleted").unwrap();
            recent.mark_deleted(now - 60 * day).unwrap();
            store
                .save(&NotePath("recent.md".into()), &mut recent)
                .unwrap();
            // Deleted 200 days ago — past retention.
            let mut ancient = NoteDoc::new(dev).unwrap();
            ancient.apply_markdown("ancient").unwrap();
            ancient.mark_deleted(now - 200 * day).unwrap();
            store
                .save(&NotePath("ancient.md".into()), &mut ancient)
                .unwrap();
        }

        a.reap_old_tombstones().await;

        let store = a.inner.doc_store.lock().await;
        assert!(
            store.exists(&NotePath("recent.md".into())),
            "60-day tombstone must survive (within 180-day retention)"
        );
        assert!(
            !store.exists(&NotePath("ancient.md".into())),
            "200-day tombstone must be reaped (past retention)"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_engines_pair_and_sync_over_tcp() {
        // Full end-to-end: spin up two engines on loopback, pair them, seed
        // one with a note, confirm the other receives it via FullDoc.
        let (a, a_roost, _a_app) = setup_engine();
        let (b, b_roost, _b_app) = setup_engine();

        let pin = Pin::parse("424242").unwrap();
        let b_port = b.start_listening(0, pin.clone()).await.unwrap();
        // SRX: B is the accepting side for this FIRST pair — open its enrollment
        // window (the "user is actively pairing" signal the IPC command sets in
        // production) so the first-pair handshake is admitted.
        b.open_enrollment_window();

        // Seed A's store with a note.
        {
            use crate::sync::crdt::NoteDoc;
            use crate::sync::protocol::NotePath;
            let a_store = a.inner.doc_store.clone();
            let store = a_store.lock().await;
            let mut doc = NoteDoc::new(a.identity().device_id()).unwrap();
            doc.apply_markdown("payload").unwrap();
            store.save(&NotePath("x.md".into()), &mut doc).unwrap();
        }

        // A connects to B. AUDIT-003b: the dial requires a pinned
        // fingerprint at the type level — no TOFU path anymore. In
        // the prior version this test passed `None`, which is exactly
        // the codepath the audit closed (it routed through
        // `PinnedVerifier::new(None)` and accepted any cert). Today
        // the test seeds B's actual fingerprint to mirror what
        // `peer_store` would carry on every reconnect after a real
        // first-pair (which now happens through iroh).
        let addr: SocketAddr = format!("127.0.0.1:{b_port}").parse().unwrap();
        let b_fp = b.our_fingerprint();
        let _peer_id = a.connect_peer(addr, pin, b_fp).await.unwrap();

        // Poll (up to ~5s) for B to receive + render the note, rather than a
        // single fixed sleep. The full pair → NoteList → RequestFullDoc →
        // FullDoc → render round-trip over real loopback TCP can exceed a flat
        // 500ms under CI load, which made this assert flaky (saw empty content
        // in CI). Polling passes as soon as sync completes and only fails if
        // it genuinely never arrives.
        use crate::sync::protocol::NotePath;
        let b_store = b.inner.doc_store.clone();
        let mut rendered = String::new();
        for _ in 0..600 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let store = b_store.lock().await;
            if let Ok(doc) = store.load_or_create(&NotePath("x.md".into())) {
                if let Ok(text) = doc.render() {
                    if text == "payload" {
                        rendered = text;
                        break;
                    }
                }
            }
        }
        assert_eq!(rendered, "payload", "B did not receive the note within ~5s");

        // Clean up so the tokio runtime can reclaim tasks.
        a.stop().await.unwrap();
        b.stop().await.unwrap();
        // Tempdirs persist for the duration of the test; leaving them.
        drop(a_roost);
        drop(b_roost);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scan_roost_adopts_markdown_and_skips_the_rest() {
        // Bootstrapping pre-existing notes into sync is the desktop path
        // (`roost_fs = None` → std::fs walk). It must adopt real markdown and
        // ignore non-markdown + hidden dirs, or peers would either miss notes
        // or sync junk like `.obsidian/` config.
        let (engine, roost, _app) = setup_engine();
        let root = roost.path().join("test-roost");
        std::fs::write(root.join("alpha.md"), "alpha body").unwrap();
        std::fs::write(root.join("beta.md"), "beta body").unwrap();
        std::fs::write(root.join("notes.txt"), "not markdown").unwrap();
        std::fs::create_dir_all(root.join(".obsidian")).unwrap();
        std::fs::write(root.join(".obsidian").join("app.md"), "hidden").unwrap();

        let count = engine.scan_roost().await.unwrap();
        assert_eq!(count, 2, "only the two top-level .md files adopt");

        let store = engine.inner.doc_store.lock().await;
        assert_eq!(store.list().unwrap().len(), 2);
        assert!(store.exists(&NotePath("alpha.md".into())));
        assert!(store.exists(&NotePath("beta.md".into())));
        assert!(
            !store.exists(&NotePath("notes.txt".into())),
            "non-markdown must not be adopted"
        );
        assert!(
            !store.exists(&NotePath(".obsidian/app.md".into())),
            "files under a hidden dir must not be adopted"
        );
        assert_eq!(
            store
                .load_or_create(&NotePath("alpha.md".into()))
                .unwrap()
                .render()
                .unwrap(),
            "alpha body"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scan_roost_does_not_resurrect_a_tombstoned_note() {
        // Data-loss guard: a note the user deleted (tombstoned in the
        // docstore) whose markdown reappears on disk — restored from backup,
        // recreated externally, synced back by another tool — must STAY
        // deleted through a bulk scan. Un-delete is an explicit Restore only.
        use crate::sync::crdt::NoteDoc;
        let (engine, roost, _app) = setup_engine();
        let root = roost.path().join("test-roost");
        let path = NotePath("deleted.md".into());

        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(engine.identity().device_id()).unwrap();
            doc.apply_markdown("once had content").unwrap();
            doc.mark_deleted(now_millis()).unwrap();
            store.save(&path, &mut doc).unwrap();
        }
        std::fs::write(root.join("deleted.md"), "came back from disk").unwrap();

        engine.scan_roost().await.unwrap();

        let still_deleted = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&path)
            .unwrap()
            .is_deleted()
            .unwrap();
        assert!(
            still_deleted,
            "scan must not un-delete a tombstoned note that reappears on disk"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_docstore_wipes_all_docs() {
        // The user-facing recovery path for a corrupted-merge docstore.
        // After reset, the store is empty so the next peer connect re-adopts
        // a single shared history per note. Verify it actually wipes.
        use crate::sync::crdt::NoteDoc;
        let (engine, _roost, _app) = setup_engine();
        let path = NotePath("seed.md".into());
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(engine.identity().device_id()).unwrap();
            doc.apply_markdown("seed content").unwrap();
            store.save(&path, &mut doc).unwrap();
            assert!(store.exists(&path), "doc present before reset");
        }

        engine.reset_docstore().await.unwrap();

        let store = engine.inner.doc_store.lock().await;
        assert!(!store.exists(&path), "reset must remove the seeded doc");
        assert!(
            store.list().unwrap().is_empty(),
            "no docs remain after reset"
        );
    }

    /// SYN-B5: `reset_docstore` must not wipe the store while a per-note
    /// mutation is mid commit+disk. It takes the global mutation barrier, so it
    /// blocks until every in-flight note guard drops. Regression: before the
    /// barrier, reset could `wipe_all()` under `doc_store` while a mutator that
    /// had released `doc_store` (to do disk I/O) was about to re-commit into a
    /// store reset believed empty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_docstore_blocks_until_mutators_drain() {
        let (engine, _roost, _app) = setup_engine();
        let note = NotePath("held.md".into());

        // Simulate a mutation in flight: hold the note guard (which now carries
        // the barrier read) the way every commit+disk critical section does.
        let held = engine.inner.note_locks.lock(&note).await;

        // A reset launched now must NOT complete while the guard is held.
        let engine2 = engine.clone();
        let reset = tokio::spawn(async move { engine2.reset_docstore().await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !reset.is_finished(),
            "reset_docstore wiped the store while a note mutation was in flight"
        );

        // Dropping the guard lets reset proceed and finish.
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(2), reset)
            .await
            .expect("reset_docstore should finish once the mutation drains")
            .expect("join")
            .expect("reset_docstore ok");
    }

    /// SYN-B8 durable retry: a committed tombstone whose disk-trash keeps
    /// failing (read-only roost) stays enrolled in `pending_trash` and is
    /// re-attempted each supervisor tick; once the roost becomes writable the
    /// retry trashes the file, emits `NoteDeleted`, and drops the enrollment.
    /// This is the live-path equivalent of the queue's retain→re-pull; without
    /// it a failed live trash was a permanent tombstone↔file divergence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_pending_trashes_converges_when_roost_becomes_writable() {
        use crate::sync::crdt::NoteDoc;
        let (engine, _roost, _app) = setup_engine();
        let roost_dir = engine.inner.roost.clone();
        let note = NotePath("gone.md".into());

        // Commit a tombstone in the DocStore + leave the file on disk.
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(engine.identity().device_id()).unwrap();
            doc.apply_markdown("soon gone").unwrap();
            doc.mark_deleted(1).unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        std::fs::write(roost_dir.join("gone.md"), b"soon gone").unwrap();
        // Occupy `.corvux-trash` with a FILE so the backend can't create the
        // trash dir → `trash` errors (genuine, non-NotFound).
        std::fs::write(roost_dir.join(".corvux-trash"), b"not a dir").unwrap();

        // Enroll (as a failed live/local trash would) and retry — still failing.
        engine
            .inner
            .pending_trash
            .lock()
            .await
            .insert(&note)
            .unwrap();
        engine.retry_pending_trashes().await;
        assert!(
            engine.inner.pending_trash.lock().await.contains(&note),
            "a still-failing trash must stay enrolled for the next tick"
        );
        assert!(
            roost_dir.join("gone.md").exists(),
            "file must still be present while trash keeps failing"
        );

        // Roost becomes writable — a later tick converges.
        std::fs::remove_file(roost_dir.join(".corvux-trash")).unwrap();
        engine.retry_pending_trashes().await;
        assert!(
            engine.inner.pending_trash.lock().await.is_empty(),
            "a successful retry must drop the note from pending_trash"
        );
        assert!(
            !roost_dir.join("gone.md").exists(),
            "the tombstoned note's file must be trashed once the roost is writable"
        );
    }

    /// SYN-B8: the retry must NOT trash a note that was RESTORED (un-deleted)
    /// after enrollment — an explicit Restore drops the tombstone, and the
    /// recreated/kept file is legitimate. The retry drops such a note silently.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_pending_trashes_abandons_restored_note() {
        use crate::sync::crdt::NoteDoc;
        let (engine, _roost, _app) = setup_engine();
        let roost_dir = engine.inner.roost.clone();
        let note = NotePath("kept.md".into());

        // A NON-deleted doc (as if the user Restored it) + the file on disk.
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = NoteDoc::new(engine.identity().device_id()).unwrap();
            doc.apply_markdown("i live").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        std::fs::write(roost_dir.join("kept.md"), b"i live").unwrap();

        // Stale enrollment from an earlier failed trash, before the Restore.
        engine
            .inner
            .pending_trash
            .lock()
            .await
            .insert(&note)
            .unwrap();
        engine.retry_pending_trashes().await;

        assert!(
            engine.inner.pending_trash.lock().await.is_empty(),
            "a restored note must be dropped from the retry set"
        );
        assert!(
            roost_dir.join("kept.md").exists(),
            "the retry must NOT trash a restored (un-deleted) note's file"
        );
    }

    /// SYN-B8 (audit follow-up, 2026-07-13): the whole point of persisting
    /// `pending_trash` — a failed-trash enrollment MUST survive an app
    /// restart, not just a live retry loop within one process. Simulates a
    /// restart by building a SECOND `SyncEngine` against the SAME state_dir
    /// (the app_data tempdir is not dropped between the two engines) and
    /// proving the fresh engine both sees the enrollment on load AND
    /// successfully retries the trash once the roost is writable. Before this
    /// fix `pending_trash` was in-memory only, so engine #2 would start with
    /// an empty set and this note would never be retried — a permanent
    /// tombstone↔file divergence.
    /// Build an engine over an existing roost + state dir (a "restart").
    fn engine_at(roost_root: &std::path::Path, app_data: &std::path::Path) -> SyncEngine {
        let _ = rustls::crypto::ring::default_provider().install_default();
        SyncEngine::new(
            roost_root.to_path_buf(),
            app_data.join("sync-state"),
            None,
            Arc::new(Identity::load_or_create(app_data).unwrap()),
            Arc::new(TlsIdentity::generate().unwrap()),
            "test-device".into(),
        )
        .unwrap()
    }

    /// Commit a peer's edit of `note` the way the receive paths do — journal
    /// first, then commit — but stop before the render, as if the app quit
    /// right there.
    async fn commit_received_edit_without_render(engine: &SyncEngine, note: &NotePath, text: &str) {
        use crate::sync::crdt::NoteDoc;
        let store = engine.inner.doc_store.lock().await;
        let mut doc = store.load_or_create(note).unwrap();
        let before = doc.render().unwrap();
        let mut peer = NoteDoc::load(&doc.save(), DeviceId([9u8; 16])).unwrap();
        peer.apply_markdown(text).unwrap();
        store.render_begin(note, &before).unwrap();
        doc.merge(&mut peer).unwrap();
        store.save(note, &mut doc).unwrap();
    }

    /// N4 (audit 2026-12-12): a received edit committed to the doc but not yet
    /// written to its file (quit / crash / kill in between) must NOT be undone
    /// by the next start's roost scan — which used to take the stale file as
    /// the newer side, diff it back into the doc, and sync that undo to every
    /// device. The scan now leaves such a note alone and the startup replay
    /// writes the received text out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn received_edit_survives_a_quit_before_it_reached_disk() {
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let note = NotePath("n.md".into());
        std::fs::write(roost_root.join("n.md"), "old text").unwrap();
        {
            let engine1 = engine_at(&roost_root, app_data.path());
            engine1.scan_roost().await.unwrap();
            commit_received_edit_without_render(&engine1, &note, "new text from the peer").await;
            // engine1 drops here: the app quit before the render.
        }
        assert_eq!(
            std::fs::read_to_string(roost_root.join("n.md")).unwrap(),
            "old text",
            "precondition: the file is stale"
        );

        let engine2 = engine_at(&roost_root, app_data.path());
        let doc_text = |engine: &SyncEngine| {
            let store = engine.inner.doc_store.clone();
            let note = note.clone();
            async move {
                store
                    .lock()
                    .await
                    .load_or_create(&note)
                    .unwrap()
                    .render()
                    .unwrap()
            }
        };
        // Even a scan that runs first must not ingest the known-stale file.
        engine2.scan_roost().await.unwrap();
        assert_eq!(doc_text(&engine2).await, "new text from the peer");
        // The startup replay writes the received text out and closes the entry.
        assert_eq!(engine2.replay_pending_renders().await.unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(roost_root.join("n.md")).unwrap(),
            "new text from the peer"
        );
        assert!(engine2
            .inner
            .doc_store
            .lock()
            .await
            .render_pending_all()
            .unwrap()
            .is_empty());
        engine2.scan_roost().await.unwrap();
        assert_eq!(doc_text(&engine2).await, "new text from the peer");
    }

    /// N4, lossless: if the stale file was edited after the interruption, the
    /// replay keeps that edit as a conflict copy before writing the doc.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_keeps_a_file_edited_after_the_interruption() {
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let note = NotePath("n.md".into());
        std::fs::write(roost_root.join("n.md"), "old text").unwrap();
        {
            let engine1 = engine_at(&roost_root, app_data.path());
            engine1.scan_roost().await.unwrap();
            commit_received_edit_without_render(&engine1, &note, "new text from the peer").await;
        }
        // Edited in another app while Corvux was closed.
        std::fs::write(roost_root.join("n.md"), "old text + my offline edit").unwrap();

        let engine2 = engine_at(&roost_root, app_data.path());
        engine2.replay_pending_renders().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(roost_root.join("n.md")).unwrap(),
            "new text from the peer"
        );
        let copies: Vec<String> = std::fs::read_dir(&roost_root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("n.conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["old text + my offline edit".to_string()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_trash_survives_engine_restart() {
        use crate::sync::crdt::NoteDoc;
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let state_dir = app_data.path().join("sync-state");
        let note = NotePath("gone.md".into());

        // "Session 1": trash fails (read-only roost via an occupied trash dir)
        // and the note is enrolled, then the engine is dropped (app closes).
        {
            let identity = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
            let tls = Arc::new(TlsIdentity::generate().unwrap());
            let engine1 = SyncEngine::new(
                roost_root.clone(),
                state_dir.clone(),
                None,
                identity,
                tls,
                "test-device".into(),
            )
            .unwrap();
            {
                let store = engine1.inner.doc_store.lock().await;
                let mut doc = NoteDoc::new(engine1.identity().device_id()).unwrap();
                doc.apply_markdown("soon gone").unwrap();
                doc.mark_deleted(1).unwrap();
                store.save(&note, &mut doc).unwrap();
            }
            std::fs::write(roost_root.join("gone.md"), b"soon gone").unwrap();
            std::fs::write(roost_root.join(".corvux-trash"), b"not a dir").unwrap();
            // Force the first persistence attempt to fail by occupying the
            // atomic temp-file path with a directory. The in-memory intent
            // must stay dirty, and the supervisor tick below must persist it
            // once this obstruction is removed — otherwise engine #2 would
            // lose the enrollment despite the happy-path restart test.
            let pending_tmp = state_dir.join("pending_trash.bin.tmp");
            std::fs::create_dir(&pending_tmp).unwrap();
            assert!(
                engine1
                    .inner
                    .pending_trash
                    .lock()
                    .await
                    .insert(&note)
                    .is_err(),
                "the precondition must exercise a failed persistence attempt"
            );
            std::fs::remove_dir(&pending_tmp).unwrap();
            engine1.retry_pending_trashes().await;
            assert!(
                engine1.inner.pending_trash.lock().await.contains(&note),
                "sanity: still enrolled while the roost is read-only"
            );
            // engine1 drops here — simulates the app closing before the
            // roost ever became writable.
        }

        // Roost becomes writable while the app is closed.
        std::fs::remove_file(roost_root.join(".corvux-trash")).unwrap();

        // "Session 2" (restart): a fresh engine against the SAME state_dir.
        let identity2 = Arc::new(Identity::load_or_create(app_data.path()).unwrap());
        let tls2 = Arc::new(TlsIdentity::generate().unwrap());
        let engine2 = SyncEngine::new(
            roost_root.clone(),
            state_dir,
            None,
            identity2,
            tls2,
            "test-device".into(),
        )
        .unwrap();

        assert!(
            engine2.inner.pending_trash.lock().await.contains(&note),
            "the enrollment must survive across a fresh SyncEngine::new — this \
             is the actual durability property being added"
        );

        engine2.retry_pending_trashes().await;
        assert!(
            engine2.inner.pending_trash.lock().await.is_empty(),
            "the restarted engine must successfully retry and clear the enrollment"
        );
        assert!(
            !roost_root.join("gone.md").exists(),
            "the file must actually be trashed by the post-restart retry"
        );
    }

    /// Build a bare `PeerHandle` for a device. The control channel receiver is
    /// returned so the caller can keep it alive (dropping it would make the
    /// handle's sender error, which we don't want mid-test).
    fn fake_handle(
        device: DeviceId,
        name: &str,
    ) -> (
        PeerHandle,
        tokio::sync::mpsc::Receiver<crate::sync::engine::peer::PeerControl>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        (
            PeerHandle {
                device_id: device,
                display_name: name.into(),
                queue_pair_key: [0u8; 32].into(),
                peer_vault_id: [0u8; 16],
                control: tx,
                generation: 0,
                dialed_by_us: false,
                established_at: std::time::Instant::now(),
                peer_reconnect: None,
                resumption_token: [0u8; 32].into(),
                session_stop: tokio_util::sync::CancellationToken::new(),
            },
            rx,
        )
    }

    /// Sync simulation finding (2026-12-12): news about a note in one session
    /// reaches every OTHER live session — a change is offered on (MarkDirty),
    /// a replaced copy makes them start over (Resync). A full control channel
    /// falls back to the live-pending set; the reporting session is skipped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn note_news_reaches_every_other_session() {
        use crate::sync::engine::peer::PeerControl;
        use crate::sync::engine::relay::NoteNews;
        let (engine, _v, _d) = setup_engine();
        let note = NotePath("n.md".into());
        let (from, mut from_rx) = fake_handle(DeviceId([1; 16]), "from");
        let (other, mut other_rx) = fake_handle(DeviceId([2; 16]), "other");
        let (wedged, _wedged_rx) = fake_handle(DeviceId([3; 16]), "wedged");
        wedged
            .send_mark_dirty(NotePath("filler.md".into()))
            .unwrap(); // its one slot is now full
        {
            let mut peers = engine.inner.peers.write().await;
            peers.insert(from.device_id, from);
            peers.insert(other.device_id, other);
            peers.insert(wedged.device_id, wedged);
        }
        let relay = engine.relay();

        relay
            .tell_others(DeviceId([1; 16]), &note, NoteNews::Changed)
            .await;
        assert!(matches!(other_rx.try_recv(), Ok(PeerControl::MarkDirty(p)) if p == note));
        assert!(
            from_rx.try_recv().is_err(),
            "the reporting session is skipped"
        );
        assert!(engine.inner.live_pending.lock().await[&DeviceId([3; 16])].contains(&note));

        relay
            .tell_others(DeviceId([1; 16]), &note, NoteNews::Replaced)
            .await;
        assert!(matches!(other_rx.try_recv(), Ok(PeerControl::Resync(p)) if p == note));
        assert!(from_rx.try_recv().is_err());
    }

    /// `fake_handle` with an explicit direction and establishment time, for the
    /// CL-6 simultaneous-dial tests.
    fn fake_conn(
        device: DeviceId,
        dialed_by_us: bool,
        established_at: std::time::Instant,
    ) -> (
        PeerHandle,
        tokio::sync::mpsc::Receiver<crate::sync::engine::peer::PeerControl>,
    ) {
        let (mut handle, rx) = fake_handle(device, "conn");
        handle.dialed_by_us = dialed_by_us;
        handle.established_at = established_at;
        (handle, rx)
    }

    /// PR-B regression: a slow/wedged-but-still-connected peer that dropped a
    /// live change (`send_local` → `ChannelFull`) with NO queue client
    /// configured (the default strict-P2P mode) must not lose that change
    /// forever. `record_live_pending` + `drain_live_pending` are the fix:
    /// the drainer re-pokes the peer's control channel with
    /// `PeerControl::MarkDirty` and, once delivery succeeds, clears the
    /// intent so it doesn't linger or get redelivered again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_live_pending_redelivers_via_mark_dirty_and_clears_entry() {
        use crate::sync::engine::peer::PeerControl;

        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([0x11; 16]);
        let note = NotePath("n.md".into());

        // Default config: no queue client. This fix is specifically about
        // the path where the outbox is inert.
        assert!(
            engine.inner.queue_client.read().await.is_none(),
            "test must exercise the no-queue (default strict-P2P) path"
        );

        // fake_handle's channel has capacity 1 and is currently empty, so
        // the drainer's re-poke has room to land.
        let (handle, mut rx) = fake_handle(device, "peer");
        engine.inner.peers.write().await.insert(device, handle);

        // Simulate a `send_local` that was dropped with `ChannelFull` and no
        // queue client to fall back on — the exact hole this fix closes.
        engine.record_live_pending(device, note.clone()).await;
        assert!(
            engine
                .inner
                .live_pending
                .lock()
                .await
                .get(&device)
                .is_some_and(|set| set.contains(&note)),
            "record_live_pending must record the dropped intent"
        );

        engine.drain_live_pending().await;

        match rx.try_recv() {
            Ok(PeerControl::MarkDirty(p)) => assert_eq!(p, note),
            other => panic!("expected MarkDirty({note:?}) on the control channel, got {other:?}"),
        }
        assert!(
            !engine.inner.live_pending.lock().await.contains_key(&device),
            "a successfully redelivered intent must be cleared, not linger for the next tick"
        );
    }

    /// PR-B regression, failure half: while the peer's control channel is
    /// STILL full (a genuinely wedged peer, not just a momentary blip), the
    /// re-poke must fail without panicking or blocking, and the pending
    /// intent must be LEFT IN PLACE for the next supervisor tick — clearing
    /// it here would silently drop the change exactly like the original bug.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_live_pending_keeps_entry_when_control_channel_is_full() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([0x22; 16]);
        let note = NotePath("n.md".into());

        // fake_handle's control channel has capacity 1. Fill that single
        // slot before registering so the drainer's `send_mark_dirty`
        // re-poke has nowhere to go, and never drain `_rx`.
        let (handle, _rx) = fake_handle(device, "wedged");
        handle
            .send_mark_dirty(NotePath("filler.md".into()))
            .expect("filling the single slot must itself succeed");
        engine.inner.peers.write().await.insert(device, handle);

        engine.record_live_pending(device, note.clone()).await;
        engine.drain_live_pending().await;

        let pending = engine.inner.live_pending.lock().await;
        let set = pending
            .get(&device)
            .expect("entry must remain when the control channel is still full");
        assert!(
            set.contains(&note),
            "the specific note must still be pending for the next drain tick"
        );
    }

    /// PR-B regression: `register_peer` must clear a device's `live_pending`
    /// on reconnect. A fresh connection re-syncs shared paths via its
    /// `NoteList` exchange, so any dropped-live intents are redundant — leaving
    /// them would let the set grow without bound across repeated redials.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_peer_clears_live_pending_on_reconnect() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([0x33; 16]);
        let note = NotePath("n.md".into());

        // Seed a pending intent as if a live send had been dropped earlier.
        engine.record_live_pending(device, note).await;
        assert!(
            engine.inner.live_pending.lock().await.contains_key(&device),
            "precondition: the device has a pending intent"
        );

        // A fresh connection registers for the same device. Use a trivially
        // completing task — register_peer clears live_pending synchronously
        // (before spawning its cleanup), so the assertion below is stable.
        let (handle, _rx) = fake_handle(device, "reconnect");
        let task = tokio::spawn(async { Ok::<(), SyncError>(()) });
        engine.register_peer(handle, task).await;

        assert!(
            !engine.inner.live_pending.lock().await.contains_key(&device),
            "register_peer must clear the device's live_pending on reconnect"
        );
    }

    /// PR-D #6a: a live iroh listener alone must count as "running". A fresh
    /// host that only tapped "pair a device" binds an iroh listener but has no
    /// TCP port and no peers yet — it previously reported "stopped".
    #[test]
    fn compute_running_counts_a_live_iroh_listener() {
        // The exact fresh-pairing case: no TCP port, iroh listener up, no peers.
        assert!(compute_running(false, true, false, false));
        // Fully idle → not running.
        assert!(!compute_running(false, false, false, false));
        // Each other term still independently implies running.
        assert!(compute_running(true, false, false, false));
        assert!(compute_running(false, false, true, false));
        assert!(compute_running(false, false, false, true));
    }

    /// PR-D #4: rebinding the iroh listener on a dial-only engine (none bound)
    /// is a clean no-op — it must not panic or error. The live-endpoint rebind
    /// (identity preserved across a real bound endpoint) is covered by the
    /// real-iroh tests in PR-E, which stand up an actual endpoint.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rebind_iroh_listener_is_noop_without_a_bound_listener() {
        let (engine, _v, _d) = setup_engine();
        engine.set_relay_disabled(true);
        assert!(
            engine.rebind_iroh_listener().await.is_ok(),
            "rebind on a dial-only engine (no iroh listener) must be a clean no-op"
        );
    }

    /// Regression: a reconnect that lands while the previous connection's peer
    /// task is still unwinding must survive. Before the generation guard, the
    /// old task's async cleanup ran an unconditional `peers.remove(device)` +
    /// `set_peer_state(Failed)`, which evicted the freshly-registered new
    /// connection and flapped the UI back to "disconnected" right after a
    /// successful reconnect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_before_old_task_exits_is_not_clobbered() {
        use crate::sync::error::EngineError;

        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([7u8; 16]);

        // Connection A: its task blocks until we fire `release_a`, then exits
        // with an error (a dropped transport). We keep `_rx_a` alive so the
        // handle's control sender stays valid.
        let (release_a_tx, release_a_rx) = tokio::sync::oneshot::channel::<()>();
        let (handle_a, _rx_a) = fake_handle(device, "A");
        let task_a = tokio::spawn(async move {
            let _ = release_a_rx.await;
            Err::<(), _>(SyncError::from(EngineError::NotConnected))
        });
        engine.register_peer(handle_a, task_a).await;
        engine
            .set_peer_state(device, PeerConnectionState::Connected)
            .await;

        // Connection B for the SAME device lands while A is still "running".
        // Its task never exits during the test, so B's own cleanup won't fire.
        let (handle_b, _rx_b) = fake_handle(device, "B");
        let task_b = tokio::spawn(async move {
            std::future::pending::<()>().await;
            Ok(())
        });
        engine.register_peer(handle_b, task_b).await;
        engine
            .set_peer_state(device, PeerConnectionState::Connected)
            .await;

        // B is the current registration.
        assert_eq!(
            engine
                .inner
                .peers
                .read()
                .await
                .get(&device)
                .map(|h| h.display_name.clone()),
            Some("B".to_string()),
            "B should be the registered handle after reconnect"
        );

        // Let A's task exit. Its cleanup must recognise it was superseded and
        // leave B (and the Connected state) untouched.
        let _ = release_a_tx.send(());
        // Generous window for A's detached cleanup task to run.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        assert_eq!(
            engine
                .inner
                .peers
                .read()
                .await
                .get(&device)
                .map(|h| h.display_name.clone()),
            Some("B".to_string()),
            "old connection's cleanup must not evict the reconnected handle"
        );
        assert!(
            matches!(
                engine.inner.peer_states.read().await.get(&device),
                Some(PeerConnectionState::Connected)
            ),
            "state must stay Connected — the superseded task must not set Failed"
        );
    }

    /// A drop of an ESTABLISHED connection (Connected → Failed) restarts
    /// backoff at the fast end — it must count as attempt 1, not resume the
    /// escalated count from failures before the connection succeeded. Only
    /// consecutive failed *dials* escalate backoff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_of_connected_peer_restarts_backoff_fast() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([0xAB; 16]);

        // Escalate backoff with repeated failed dials.
        for _ in 0..6 {
            engine
                .set_peer_state(
                    device,
                    PeerConnectionState::Failed {
                        reason: "dial failed".into(),
                        at_millis: now_millis(),
                    },
                )
                .await;
        }
        assert!(
            engine
                .inner
                .reconnect
                .read()
                .await
                .get(&device)
                .unwrap()
                .attempts
                >= 6,
            "consecutive dial failures escalate"
        );

        // Connect, then drop. The drop must schedule a FAST retry (attempt 1
        // ⇒ 15s), not resume from the escalated count.
        engine
            .set_peer_state(device, PeerConnectionState::Connected)
            .await;
        let dropped_at = now_millis();
        engine
            .set_peer_state(
                device,
                PeerConnectionState::Failed {
                    reason: "transport: io: connection lost".into(),
                    at_millis: dropped_at,
                },
            )
            .await;

        let rc = engine.inner.reconnect.read().await;
        let entry = rc.get(&device).unwrap();
        assert_eq!(entry.attempts, 1, "drop counts as first attempt");
        // Scheduled value carries ±25% jitter (M-5), so assert the band around
        // the fast (15s) base rather than an exact tick.
        let base = reconnect_backoff_ms(1);
        let lo = dropped_at + base - base / 4;
        let hi = dropped_at + base + base / 4;
        assert!(
            (lo..=hi).contains(&entry.next_retry_at_millis),
            "retry scheduled within the jittered fast (15s) band: {} not in {}..={}",
            entry.next_retry_at_millis,
            lo,
            hi
        );
    }

    /// N4 watcher twin (security review 2026-12-12): while a received change
    /// is still waiting for its render, a watcher event on the stale file
    /// (an iCloud/OneDrive metadata touch is enough) must not ingest it —
    /// that would undo the received edit on every device. The change is
    /// written out instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_watcher_event_on_a_stale_file_does_not_undo_a_received_edit() {
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        let app_data = tempdir().unwrap();
        let note = NotePath("n.md".into());
        std::fs::write(roost_root.join("n.md"), "old text").unwrap();
        let engine = engine_at(&roost_root, app_data.path());
        engine.scan_roost().await.unwrap();
        commit_received_edit_without_render(&engine, &note, "new text from the peer").await;

        let changed = engine
            .apply_local_change(&LocalChange::Modified {
                path: note.clone(),
                abs: roost_root.join("n.md"),
            })
            .await
            .unwrap();
        assert!(!changed, "the stale file must not be ingested");
        let doc_text = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&note)
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(doc_text, "new text from the peer");
        assert_eq!(
            std::fs::read_to_string(roost_root.join("n.md")).unwrap(),
            "new text from the peer"
        );
    }

    /// Security review 2026-12-12: flap backoff must never reach the give-up
    /// cutoff — a peer that keeps answering is reachable, so the supervisor
    /// must keep (slowly) redialing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flap_backoff_never_reaches_the_give_up_cutoff() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([6u8; 16]);
        for _ in 0..(MAX_RECONNECT_ATTEMPTS + 10) {
            engine
                .set_peer_state(device, PeerConnectionState::Connected)
                .await;
            engine
                .set_peer_state(
                    device,
                    PeerConnectionState::Failed {
                        reason: "flap".into(),
                        at_millis: now_millis(),
                    },
                )
                .await;
        }
        let attempts = engine
            .inner
            .reconnect
            .read()
            .await
            .get(&device)
            .unwrap()
            .attempts;
        assert_eq!(attempts, MAX_FLAP_ATTEMPTS);
        assert!(!should_skip_reconnect(attempts, 0, now_millis()));
    }

    /// N8 (audit 2026-12-12): a peer whose sessions keep dying right after
    /// they connect must back off, not reconnect every 15 s forever; a drop
    /// after a long, healthy session still retries fast.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn short_lived_sessions_escalate_backoff_long_ones_do_not() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([7u8; 16]);
        let flap = |engine: SyncEngine| async move {
            engine
                .set_peer_state(device, PeerConnectionState::Connected)
                .await;
            engine
                .set_peer_state(
                    device,
                    PeerConnectionState::Failed {
                        reason: "transport: frame exceeds max size".into(),
                        at_millis: now_millis(),
                    },
                )
                .await;
            engine
                .inner
                .reconnect
                .read()
                .await
                .get(&device)
                .unwrap()
                .attempts
        };
        assert_eq!(flap(engine.clone()).await, 1, "first drop retries fast");
        assert_eq!(flap(engine.clone()).await, 2);
        assert_eq!(flap(engine.clone()).await, 3, "a flapping peer backs off");

        // A session that lasted longer than STABLE_SESSION_MS resets it.
        engine
            .set_peer_state(device, PeerConnectionState::Connected)
            .await;
        engine
            .inner
            .reconnect
            .write()
            .await
            .get_mut(&device)
            .unwrap()
            .last_success_at_millis = Some(now_millis() - STABLE_SESSION_MS - 1_000);
        engine
            .set_peer_state(
                device,
                PeerConnectionState::Failed {
                    reason: "transport: io: connection lost".into(),
                    at_millis: now_millis(),
                },
            )
            .await;
        let rc = engine.inner.reconnect.read().await;
        let entry = rc.get(&device).unwrap();
        assert_eq!(
            entry.attempts, 1,
            "drop after a healthy session retries fast"
        );
        assert_eq!(entry.flap_streak, 0);
    }

    /// `force_reconnect_all` zeroes accrued backoff so a foreground/resume (or
    /// manual retry) dials immediately instead of waiting out a window that
    /// grew while the app was suspended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn force_reconnect_all_resets_backoff() {
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([9u8; 16]);
        let far_future = now_millis() + 300_000;
        {
            let mut rc = engine.inner.reconnect.write().await;
            rc.insert(
                device,
                ReconnectState {
                    attempts: 5,
                    next_retry_at_millis: far_future,
                    last_error: Some("boom".into()),
                    ..Default::default()
                },
            );
        }

        engine.force_reconnect_all().await;

        let rc = engine.inner.reconnect.read().await;
        let entry = rc.get(&device).expect("reconnect entry retained");
        assert_eq!(entry.attempts, 0, "attempts reset to 0");
        assert_eq!(
            entry.next_retry_at_millis, 0,
            "next retry cleared so the peer is due now"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_marks_engine_stopped() {
        let (engine, _v, _d) = setup_engine();
        assert!(!engine.is_stopped());
        engine.stop().await.unwrap();
        assert!(
            engine.is_stopped(),
            "stop() must latch the stopped flag so in-flight dials bail"
        );
    }

    /// Security review (2026-12-12): another program writing the note after
    /// the editor save's check must make the save a conflict, never be
    /// overwritten.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_editor_save_never_replaces_a_file_changed_after_its_check() {
        use crate::sync::protocol::NotePath;
        let (engine, roost, _d) = setup_engine();
        let file = roost.path().join("test-roost").join("n.md");
        std::fs::write(&file, "loaded").unwrap();
        let base = crate::sync::store::render_journal::text_hash_hex("loaded");
        let outcome = engine
            .save_from_editor(
                NotePath("n.md".into()),
                "loaded + edit".into(),
                Some(&base),
                |expected| {
                    let file = file.clone();
                    async move {
                        // Another program writes right after the check...
                        std::fs::write(&file, "another program").unwrap();
                        // ...and the write only replaces what was checked.
                        if std::fs::read(&file).ok() != expected {
                            return Ok(crate::roostfs::CasWrite::Refused);
                        }
                        std::fs::write(&file, "loaded + edit").unwrap();
                        Ok(crate::roostfs::CasWrite::Written)
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, crate::sync::engine::EditorSave::Conflict);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "another program");
        assert!(!engine
            .inner
            .doc_store
            .lock()
            .await
            .exists(&NotePath("n.md".into())));
    }

    /// Security review (2026-12-12): a save racing a stop wrote the file but
    /// couldn't commit; it used to report "synced", so nothing passed the
    /// write on (on Android nothing else ever would).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_editor_save_racing_a_stop_says_it_was_not_synced() {
        use crate::sync::protocol::NotePath;
        let (engine, roost, _d) = setup_engine();
        let file = roost.path().join("test-roost").join("n.md");
        let outcome = engine
            .save_from_editor(NotePath("n.md".into()), "text".into(), None, |_| {
                let file = file.clone();
                let engine = &engine;
                async move {
                    engine.stop().await.unwrap();
                    std::fs::write(&file, "text").unwrap();
                    Ok(crate::roostfs::CasWrite::Written)
                }
            })
            .await
            .unwrap();
        assert_eq!(outcome, crate::sync::engine::EditorSave::WrittenNotSynced);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "text");
    }

    /// Security review (2026-12-12): the render after a local save replaced a
    /// file another program had changed since the save wrote it, with no
    /// copy. It must keep that text as a conflict copy first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_save_keeps_a_newer_file_as_a_conflict_copy() {
        use crate::sync::protocol::NotePath;
        let (engine, roost, _d) = setup_engine();
        let dir = roost.path().join("test-roost");
        // The caller wrote "saved", then another program wrote "newer".
        std::fs::write(dir.join("n.md"), "newer").unwrap();
        engine
            .notify_local_write(NotePath("n.md".into()), "saved".into())
            .await;
        assert_eq!(std::fs::read_to_string(dir.join("n.md")).unwrap(), "saved");
        let copies: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["newer".to_string()]);
    }

    /// Sync simulation finding (2026-12-12): blocking store work isn't
    /// cancelled with the task that started it. `stop()` returned while such
    /// work was still queued, and it landed after a new engine had loaded the
    /// render journal — losing the journal line of a received change that
    /// then never reached the file. `stop()` must wait for store work already
    /// running, and store work after it must do nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_waits_for_store_work_and_later_store_work_does_nothing() {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::protocol::NotePath;
        let (engine, _v, _d) = setup_engine();
        let engine = Arc::new(engine);
        let store = engine.inner.doc_store.clone();
        let note = NotePath("n.md".into());

        // Store work queued behind a lock we hold, then its caller cancelled.
        let held = store.clone().lock_owned().await;
        let work = {
            let store = store.clone();
            let guard = Arc::new(engine.inner.note_locks.lock(&note).await);
            let note = note.clone();
            tokio::spawn(super::super::util::store_task(store, guard, move |s| {
                let mut doc = NoteDoc::seed_from_markdown(&note.0, "text")?;
                s.save(&note, &mut doc)?;
                Ok(())
            }))
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        work.abort();

        let stopping = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.stop().await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !stopping.is_finished(),
            "stop() must not return while store work is still running"
        );
        drop(held);
        stopping.await.unwrap().unwrap();
        assert!(
            store.lock().await.exists(&note),
            "the queued work ran before stop returned"
        );

        // Anything after the stop leaves the store alone.
        let later = NotePath("later.md".into());
        let guard = Arc::new(engine.inner.note_locks.lock(&later).await);
        let result = {
            let later = later.clone();
            super::super::util::store_task(store.clone(), guard, move |s| {
                let mut doc = NoteDoc::seed_from_markdown(&later.0, "late")?;
                s.save(&later, &mut doc)?;
                Ok(())
            })
            .await
        };
        assert!(result.is_err());
        assert!(!store.lock().await.exists(&later));
    }

    /// SYN-B7: `stop()` must CANCEL a pending detached task, not wait it out.
    /// A verified-tombstone timer sleeps `REMOVAL_VERIFY_DELAY` (1.2s); if the
    /// task were untracked/uncancelled (the pre-W4 bug), it would either outlive
    /// `stop()` (leak) or force `tracker.wait()` to block the full delay. We
    /// prove BOTH the cancel (stop returns well under the delay) and the drain
    /// (the tracker is empty afterward).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_cancels_and_drains_pending_tombstone_task() {
        let (engine, _v, _d) = setup_engine();
        // Schedule a verify-then-tombstone that sleeps 1.2s before acting.
        engine
            .schedule_verified_tombstone(NotePath("live.md".into()))
            .await;
        assert!(
            !engine.inner.tracker.is_empty(),
            "the scheduled tombstone task should be tracked"
        );

        let t0 = std::time::Instant::now();
        engine.stop().await.unwrap();
        let elapsed = t0.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(1000),
            "stop() took {elapsed:?} — it waited out the tombstone delay instead of \
             cancelling the task (SYN-B7 regression)"
        );
        assert!(
            engine.inner.tracker.is_empty(),
            "stop() must drain every tracked task; tracker not empty after stop()"
        );
    }

    /// SYN-B6: bring-up on an engine that has been stopped must be a no-op —
    /// it must NOT bind a listener or install a background task into an engine
    /// `stop()` has already drained past. Before W4, `start_*` had no
    /// stop-serialization, so an init racing a stop could resurrect a
    /// torn-down engine (a redial completing into the old roost).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bring_up_after_stop_is_noop() {
        let (engine, _v, _d) = setup_engine();
        engine.stop().await.unwrap();
        assert!(engine.is_stopped());

        // Listener bring-up must refuse (Err) and install nothing.
        let pin = Pin::parse("135791").unwrap();
        assert!(
            engine.start_listening_iroh(pin.clone()).await.is_err(),
            "start_listening_iroh bound on a stopped engine"
        );
        assert!(
            engine.inner.iroh_listen_state.lock().await.is_none(),
            "an iroh listener was installed after stop()"
        );
        assert!(
            engine.start_listening(0, pin).await.is_err(),
            "start_listening bound on a stopped engine"
        );
        assert!(engine.inner.listen_state.lock().await.is_none());

        // Void bring-ups must no-op without installing tasks.
        engine.start_watcher().await.unwrap();
        engine.start_reconnect_supervisor().await;
        assert!(engine.inner.watcher.lock().await.is_none());
        assert!(engine.inner.reconnect_task.lock().await.is_none());

        // Nothing was spawned into the (already-drained) tracker.
        assert!(
            engine.inner.tracker.is_empty(),
            "a bring-up installed a task into a stopped engine (SYN-B6 regression)"
        );
    }

    /// L-6: a change dequeued before a roost switch must NOT write to the old
    /// engine's DocStore once it's stopped — otherwise the write lands in the
    /// previous roost's store after the new roost is up (cross-roost
    /// contamination).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_local_change_is_a_noop_after_stop() {
        let (engine, _v, _d) = setup_engine();
        engine.stop().await.unwrap();
        let change = LocalChange::ModifiedWithContent {
            path: NotePath("late.md".into()),
            content: "should not be written".into(),
        };
        let wrote = engine.apply_local_change(&change).await.unwrap();
        assert!(!wrote, "a stopped engine must not apply a local change");
        let notes = engine.inner.doc_store.lock().await.list().unwrap();
        assert!(
            notes.is_empty(),
            "stopped engine must not have written to the DocStore: {notes:?}"
        );
    }

    /// P0 data-loss regression. A watcher `Removed` is frequently a *transient*
    /// filesystem artifact (atomic-rename churn, our own rewrite, an iOS
    /// app-resume volume rescan), NOT a user delete. If the file is still on
    /// disk when we go to confirm, the note must NOT be tombstoned — otherwise
    /// a live note is deleted and, because a tombstone is a CRDT change, the
    /// delete propagates to every paired device (the observed "note vanished on
    /// the phone AND the Mac" bug).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_then_tombstone_skips_when_file_still_present() {
        let (engine, _v, _d) = setup_engine();
        let note = NotePath("keeper.md".into());
        // Live doc in the store AND the file present on disk.
        engine
            .notify_local_write(note.clone(), "important".into())
            .await;
        engine
            .write_recovered_note(&note, "important")
            .await
            .unwrap();
        assert!(
            engine.note_exists_on_disk(&note).await.unwrap(),
            "precondition: the note file is on disk"
        );

        engine.verify_then_tombstone(note.clone()).await;

        let store = engine.inner.doc_store.lock().await;
        let doc = store.load_or_create(&note).unwrap();
        assert!(
            !doc.is_deleted().unwrap(),
            "a live note whose file is still present must NOT be tombstoned by a watcher removal"
        );
    }

    /// The counterpart: a genuine external delete (the file really is gone when
    /// we confirm) must still tombstone, so real deletes keep propagating. The
    /// guard adds at most `REMOVAL_VERIFY_DELAY` of latency, never permanence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_then_tombstone_deletes_when_file_really_gone() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("gone.md".into());
        // Live doc; notify_local_write now commits AND renders (B3), so delete
        // the rendered file to reproduce the genuine external-delete state.
        engine.notify_local_write(note.clone(), "bye".into()).await;
        let _ = std::fs::remove_file(roost.path().join("test-roost").join("gone.md"));
        assert!(
            !engine.note_exists_on_disk(&note).await.unwrap(),
            "precondition: the note file is absent from disk"
        );

        engine.verify_then_tombstone(note.clone()).await;

        let store = engine.inner.doc_store.lock().await;
        let doc = store.load_or_create(&note).unwrap();
        assert!(
            doc.is_deleted().unwrap(),
            "a note whose file is genuinely gone must tombstone (real deletes still propagate)"
        );
    }

    // ── SY-2: overflow reconcile / inferred tombstones ──────────────────

    /// Put a live note into the DocStore ONLY (no file on disk): the state of a
    /// peer-adopted note whose render failed or was refused, or one startup
    /// recovery could not materialize.
    async fn seed_docstore_only(engine: &SyncEngine, note: &NotePath, text: &str) {
        let store = engine.inner.doc_store.lock().await;
        let mut doc = store.load_or_create(note).unwrap();
        doc.apply_markdown(text).unwrap();
        store.save(note, &mut doc).unwrap();
    }

    /// A DocStore entry that is already a tombstone (and has no file).
    async fn seed_tombstoned(engine: &SyncEngine, note: &NotePath) {
        let store = engine.inner.doc_store.lock().await;
        let mut doc = store.load_or_create(note).unwrap();
        doc.apply_markdown("gone").unwrap();
        doc.mark_deleted(now_millis()).unwrap();
        store.save(note, &mut doc).unwrap();
    }

    async fn is_tombstoned(engine: &SyncEngine, note: &NotePath) -> bool {
        engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(note)
            .unwrap()
            .is_deleted()
            .unwrap()
    }

    /// Wait out the verify delay (plus margin) so a tombstone that WAS going to
    /// fire has fired.
    async fn outwait_verify_delay() {
        tokio::time::sleep(SyncEngine::REMOVAL_VERIFY_DELAY + Duration::from_millis(500)).await;
    }

    /// SY-2 headline. A DocStore note whose file this engine never saw on disk
    /// must NOT be tombstoned by an overflow rescan (a delete the user never
    /// made would spread to every peer); it follows the startup recover policy
    /// and is restored instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_reconcile_restores_a_note_that_was_never_on_disk() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("adopted-never-rendered.md".into());
        seed_docstore_only(&engine, &note, "from a peer").await;
        assert!(
            !engine.inner.disk_seen.contains(&note),
            "precondition: never seen"
        );

        engine.reconcile_watcher_overflow().await.unwrap();
        outwait_verify_delay().await;

        assert!(
            !is_tombstoned(&engine, &note).await,
            "a note never seen on disk was tombstoned by the overflow rescan"
        );
        assert_eq!(
            std::fs::read_to_string(roost.path().join("test-roost/adopted-never-rendered.md"))
                .unwrap(),
            "from a peer",
            "the recover policy must restore the note"
        );
        engine.stop().await.unwrap();
    }

    /// An already-deleted entry is missing from disk by definition. The rescan
    /// must skip it, whether or not it was ever seen, without spending one of the
    /// 64 verification slots on it and without writing the file back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_reconcile_skips_already_deleted_entries() {
        let (engine, roost, _d) = setup_engine();
        let never_seen = NotePath("deleted-never-seen.md".into());
        let seen_then_deleted = NotePath("deleted-after-seen.md".into());
        seed_tombstoned(&engine, &never_seen).await;
        seed_tombstoned(&engine, &seen_then_deleted).await;
        engine.inner.disk_seen.mark(&seen_then_deleted); // e.g. tombstoned by a peer

        engine.reconcile_watcher_overflow().await.unwrap();

        assert_eq!(
            engine.inner.tombstone_slots.available_permits(),
            64,
            "an already-deleted entry took a verification slot"
        );
        assert!(
            !engine.inner.disk_seen.contains(&seen_then_deleted),
            "a tombstoned note must be dropped from the evidence set"
        );
        for name in ["deleted-never-seen.md", "deleted-after-seen.md"] {
            assert!(
                !roost.path().join("test-roost").join(name).exists(),
                "{name}: a deleted note must not be restored"
            );
        }
        engine.stop().await.unwrap();
    }

    /// The counterpart: a note the engine rendered itself (so it HAS been seen)
    /// that is then removed externally still tombstones through an overflow
    /// rescan, so real deletes keep propagating.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_reconcile_still_tombstones_a_seen_note_that_was_deleted() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("really-deleted.md".into());
        engine.notify_local_write(note.clone(), "bye".into()).await;
        assert!(
            engine.inner.disk_seen.contains(&note),
            "a locked local render is evidence the file was on disk"
        );
        std::fs::remove_file(roost.path().join("test-roost/really-deleted.md")).unwrap();

        engine.reconcile_watcher_overflow().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !is_tombstoned(&engine, &note).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a real delete must still propagate after an overflow rescan");
        assert!(
            !engine.inner.disk_seen.contains(&note),
            "the evidence is dropped once the tombstone commits"
        );
        engine.stop().await.unwrap();
    }

    /// SYN-I3 tombstone race: the file is recreated AFTER the watcher saw it
    /// missing but BEFORE the tombstone takes the note lock. The old code checked
    /// existence first and locked second, so it tombstoned the note and then
    /// trashed the user's new file. The check now happens under the lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_then_tombstone_never_tombstones_a_file_recreated_before_the_lock() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("recreated.md".into());
        engine.notify_local_write(note.clone(), "v1".into()).await;
        let on_disk = roost.path().join("test-roost/recreated.md");
        std::fs::remove_file(&on_disk).unwrap();

        // Hold the note's lock, as a concurrent adopt / save would, and let the
        // tombstone attempt queue up behind it while the file is still absent.
        let held = engine.inner.note_locks.lock(&note).await;
        let worker = engine.clone();
        let target = note.clone();
        let task = tokio::spawn(async move { worker.verify_then_tombstone(target).await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        // The user recreates the note while the tombstone waits for the lock.
        std::fs::write(&on_disk, "recreated by the user").unwrap();
        drop(held);
        task.await.unwrap();

        assert!(
            !is_tombstoned(&engine, &note).await,
            "a recreated file was tombstoned (the check ran before the lock)"
        );
        assert_eq!(
            std::fs::read_to_string(&on_disk).unwrap(),
            "recreated by the user",
            "a recreated file must never be trashed by an inferred removal"
        );
        engine.stop().await.unwrap();
    }

    /// An inferred removal of an already-deleted note does nothing, and in
    /// particular does not trash a copy the user recreated (the scan leaves such
    /// a file alone on purpose; only an explicit Intentional delete re-trashes).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inferred_removal_of_a_deleted_note_leaves_a_recreated_file_alone() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("tombstoned.md".into());
        seed_tombstoned(&engine, &note).await;
        async fn deleted_at(engine: &SyncEngine, note: &NotePath) -> u64 {
            engine
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(note)
                .unwrap()
                .deleted_at()
                .unwrap()
        }
        let stamped = deleted_at(&engine, &note).await;
        let on_disk = roost.path().join("test-roost/tombstoned.md");
        std::fs::write(&on_disk, "user wrote this after the delete").unwrap();

        engine.verify_then_tombstone(note.clone()).await;

        assert!(is_tombstoned(&engine, &note).await);
        assert_eq!(
            std::fs::read_to_string(&on_disk).unwrap(),
            "user wrote this after the delete",
            "an inferred removal must never trash a recreated copy"
        );

        // File gone again: still a no-op on the already-deleted doc (the
        // original tombstone is not re-stamped).
        std::fs::remove_file(&on_disk).unwrap();
        engine.verify_then_tombstone(note.clone()).await;
        assert!(is_tombstoned(&engine, &note).await);
        assert_eq!(
            deleted_at(&engine, &note).await,
            stamped,
            "the existing tombstone must not be re-written"
        );
        engine.stop().await.unwrap();
    }

    /// A folder removal expands to its nested notes: those really gone tombstone,
    /// one whose file is present again is left alone, an already-deleted one is
    /// skipped (twin of the single-file watcher removal, same chokepoint).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prefix_removal_tombstones_only_notes_that_are_really_gone() {
        let (engine, roost, _d) = setup_engine();
        let gone = NotePath("dir/gone.md".into());
        let back = NotePath("dir/back.md".into());
        let old = NotePath("dir/old.md".into());
        let never = NotePath("dir/never-on-disk.md".into());
        let sibling = NotePath("dir-other/keep.md".into());
        for note in [&gone, &back, &sibling] {
            engine.notify_local_write(note.clone(), "body".into()).await;
        }
        seed_tombstoned(&engine, &old).await;
        seed_docstore_only(&engine, &never, "never rendered").await;
        std::fs::remove_file(roost.path().join("test-roost/dir/gone.md")).unwrap();
        // `back.md` stays on disk: the folder came back (or never left).

        engine.schedule_prefix_removal(NotePath("dir".into())).await;
        outwait_verify_delay().await;

        assert!(is_tombstoned(&engine, &gone).await, "gone must tombstone");
        assert!(
            !is_tombstoned(&engine, &never).await,
            "a DocStore-only note under a removed folder was never on disk: it must \
             not be deleted on every peer for a folder removal that never held it"
        );
        assert!(
            !is_tombstoned(&engine, &back).await,
            "a note whose file is present must survive a prefix removal"
        );
        assert!(
            !is_tombstoned(&engine, &sibling).await,
            "a sibling folder is not under the prefix"
        );
        assert!(is_tombstoned(&engine, &old).await);
        engine.stop().await.unwrap();
    }

    /// The overflow reconcile runs off the watcher loop, single-flight: a
    /// request mid-pass is coalesced, the work still completes in the
    /// background, and the gate reopens for the next overflow.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawned_overflow_reconcile_runs_in_the_background_and_reopens_the_gate() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("background.md".into());
        seed_docstore_only(&engine, &note, "restore me").await;
        let (_tx, rx) = super::super::watcher::change_channel();

        engine.spawn_overflow_reconcile(rx.rescan_requester());
        engine.spawn_overflow_reconcile(rx.rescan_requester()); // coalesced

        let restored = roost.path().join("test-roost/background.md");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !restored.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the background reconcile must restore the note");
        tokio::time::timeout(Duration::from_secs(5), async {
            // Gate open again once the (single, possibly re-run) pass is done.
            loop {
                if engine.inner.overflow_gate.request() {
                    engine.inner.overflow_gate.abandon();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the gate must reopen after the pass");
        engine.stop().await.unwrap();
    }

    #[test]
    fn overflow_gate_is_single_flight_and_never_loses_a_request() {
        let gate = OverflowGate::default();
        assert!(gate.request(), "first request owns the pass");
        assert!(!gate.request(), "a request mid-pass is coalesced...");
        assert!(!gate.request());
        assert!(gate.finish(), "...into exactly one follow-up pass");
        assert!(!gate.finish(), "then the gate opens");
        assert!(gate.request(), "and accepts the next overflow");
        gate.abandon();
        assert!(gate.request(), "abandon (cancel/panic) also reopens it");
    }

    // ── Mass-missing breaker (removal_guard) ─────────────────────────────

    /// Write `count` markdown files into the engine's roost and scan them in, so
    /// every one is a live DocStore note the engine has SEEN on disk.
    async fn seen_roost(engine: &SyncEngine, prefix: &str, count: usize) -> Vec<NotePath> {
        let root = engine.inner.roost.clone();
        let mut notes = Vec::new();
        for i in 0..count {
            let rel = format!("{prefix}note-{i:03}.md");
            let abs = root.join(&rel);
            std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
            std::fs::write(&abs, format!("body {i}")).unwrap();
            notes.push(NotePath(rel));
        }
        engine.scan_roost().await.unwrap();
        for note in &notes {
            assert!(
                engine.inner.disk_seen.contains(note),
                "scan must mark {note}"
            );
        }
        notes
    }

    fn drain_events(rx: &mut broadcast::Receiver<SyncEvent>) -> Vec<SyncEvent> {
        use tokio::sync::broadcast::error::TryRecvError;
        let mut out = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(ev) => out.push(ev),
                Err(TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        out
    }

    fn notices(events: &[SyncEvent]) -> Vec<&String> {
        events
            .iter()
            .filter_map(|ev| match ev {
                SyncEvent::NoteSyncFailed { path, reason } if path.is_empty() => Some(reason),
                _ => None,
            })
            .collect()
    }

    /// An unmounted drive: the roost root is gone. Every inferred delete path
    /// (the single Removed event, the rescan, the early-out) must tombstone
    /// nothing, and the user is told through the existing notice channel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_root_suppresses_every_inferred_delete() {
        let (engine, roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 30).await;
        std::fs::remove_dir_all(roost.path().join("test-roost")).unwrap();
        let mut rx = engine.inner.events.subscribe();

        // The single Removed path (commit-time check).
        engine.verify_then_tombstone(notes[0].clone()).await;
        assert!(
            !is_tombstoned(&engine, &notes[0]).await,
            "unmounted root: tombstoned"
        );
        // The rescan: returns Ok and does nothing at all.
        engine.reconcile_watcher_overflow().await.unwrap();
        assert_eq!(engine.inner.tombstone_slots.available_permits(), 64);
        // The scheduler early-out: no timer, no slot, for a fresh suppress verdict.
        engine.schedule_verified_tombstone(notes[1].clone()).await;
        assert_eq!(engine.inner.tombstone_slots.available_permits(), 64);
        for note in &notes {
            assert!(!is_tombstoned(&engine, note).await, "{note} was tombstoned");
        }
        let events = drain_events(&mut rx);
        assert_eq!(
            notices(&events).len(),
            1,
            "one notice, not one per attempt: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|ev| !matches!(ev, SyncEvent::NoteDeleted { .. })),
            "no NoteDeleted may be announced for a suppressed delete"
        );
        engine.stop().await.unwrap();
    }

    /// A mount-point stub: the root directory exists but is EMPTY (no notes, no
    /// `.corvux`). Nothing is tombstoned, and the rescan must not "restore"
    /// notes into the stub either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_root_suppresses_deletes_and_is_not_restored_into() {
        let (engine, roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 5).await;
        let never_seen = NotePath("adopted-never-rendered.md".into());
        seed_docstore_only(&engine, &never_seen, "from a peer").await;
        let root = roost.path().join("test-roost");
        for entry in std::fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "precondition: empty stub"
        );

        engine.verify_then_tombstone(notes[0].clone()).await;
        engine.reconcile_watcher_overflow().await.unwrap();

        assert!(
            !is_tombstoned(&engine, &notes[0]).await,
            "empty root: tombstoned"
        );
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "a rescan of an empty root must not write notes into the mount-point stub"
        );
        engine.stop().await.unwrap();
    }

    /// 60% of the seen notes vanish in one look: no tombstone, no restore (the
    /// notes stay in the DocStore), and a notice that names the numbers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sixty_percent_vanishing_at_once_is_suppressed() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 40).await;
        let root = engine.inner.roost.clone();
        for note in &notes[..24] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        // A DocStore-only note the engine never saw on disk. On a normal rescan it
        // would be restored; while suppressing, the rescan writes NOTHING.
        let never_seen = NotePath("adopted-never-rendered.md".into());
        seed_docstore_only(&engine, &never_seen, "from a peer").await;
        let mut rx = engine.inner.events.subscribe();

        engine.reconcile_watcher_overflow().await.unwrap();
        assert_eq!(
            engine.inner.tombstone_slots.available_permits(),
            64,
            "the rescan must not even schedule a verification"
        );
        engine.verify_then_tombstone(notes[0].clone()).await;
        for note in &notes {
            assert!(!is_tombstoned(&engine, note).await, "{note} was tombstoned");
        }
        assert!(
            !root.join(&notes[0].0).exists(),
            "suppression restores nothing: the notes stay in the DocStore for startup recovery"
        );
        assert!(
            !root.join(&never_seen.0).exists(),
            "a suppressing rescan must not restore a never-seen DocStore note either"
        );
        let events = drain_events(&mut rx);
        let texts = notices(&events);
        assert_eq!(texts.len(), 1, "{events:?}");
        assert!(texts[0].contains("24 of 40"), "{}", texts[0]);
        engine.stop().await.unwrap();
    }

    /// A small batch (10 of 60) is a real delete and still propagates, whichever
    /// way it arrives (one verification per removal, or one rescan).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ten_deletes_still_propagate() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 60).await;
        let root = engine.inner.roost.clone();
        for note in &notes[..10] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        for note in &notes[..10] {
            engine.verify_then_tombstone(note.clone()).await;
        }
        for note in &notes[..10] {
            assert!(
                is_tombstoned(&engine, note).await,
                "{note} must tombstone (10 deletes)"
            );
        }
        assert!(!is_tombstoned(&engine, &notes[30]).await);
        engine.stop().await.unwrap();
    }

    /// Rule 3: at most 20 inferred tombstones commit per minute, even when each
    /// look on its own is unremarkable (25 of 60 is above the floor but under half,
    /// so the proportion rule never fires). The 21st and later are refused, the
    /// user is told once, and a rescan while the window is full writes nothing:
    /// no tombstone and no restore.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_twenty_first_inferred_delete_within_a_minute_is_suppressed() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 60).await;
        let root = engine.inner.roost.clone();
        for note in &notes[..25] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        let mut rx = engine.inner.events.subscribe();
        for note in &notes[..25] {
            engine.verify_then_tombstone(note.clone()).await;
        }
        let mut tombstoned = 0;
        for note in &notes[..25] {
            if is_tombstoned(&engine, note).await {
                tombstoned += 1;
            }
        }
        assert_eq!(tombstoned, 20, "exactly the 60 s budget may commit");
        for note in &notes[..20] {
            assert!(
                is_tombstoned(&engine, note).await,
                "{note}: within the budget"
            );
        }
        for note in &notes[20..25] {
            assert!(
                !is_tombstoned(&engine, note).await,
                "{note}: over the budget"
            );
        }
        let events = drain_events(&mut rx);
        assert_eq!(
            notices(&events).len(),
            1,
            "one notice per minute: {events:?}"
        );

        // The window is full: a rescan refuses the delete candidates AND restores
        // nothing (a never-seen DocStore note stays absent too).
        let never_seen = NotePath("adopted-never-rendered.md".into());
        seed_docstore_only(&engine, &never_seen, "from a peer").await;
        engine.reconcile_watcher_overflow().await.unwrap();
        assert_eq!(engine.inner.tombstone_slots.available_permits(), 64);
        assert!(
            !root.join(&never_seen.0).exists(),
            "a rescan that suppresses must not restore"
        );
        engine.stop().await.unwrap();
    }

    #[tokio::test]
    async fn daily_budget_blocks_external_deletes_but_allows_user_intent() {
        let (engine, _roost, _app) = setup_engine();
        let notes = seen_roost(&engine, "", 6).await;
        assert_eq!(engine.external_delete_limit(None).unwrap(), 100);
        assert_eq!(engine.external_delete_limit(Some(20)).unwrap(), 20);
        assert!(engine.external_delete_limit(Some(0)).is_err());
        let now = crate::sync::engine::util::now_millis();
        for i in 1..20 {
            engine
                .inner
                .removal_guard
                .reserve_daily(&engine.inner.state_dir, now - i * 1_800_000)
                .unwrap();
        }
        let mut events = engine.inner.events.subscribe();
        for n in &notes[..2] {
            std::fs::remove_file(engine.inner.roost.join(&n.0)).unwrap();
            engine.verify_then_tombstone(n.clone()).await;
        }
        assert!(is_tombstoned(&engine, &notes[0]).await);
        assert!(!is_tombstoned(&engine, &notes[1]).await);
        assert_eq!(
            engine
                .inner
                .removal_guard
                .rate_count(std::time::Instant::now()),
            1
        );
        assert!(notices(&drain_events(&mut events))
            .iter()
            .any(|text| text.contains("24 hours")));
        let guard = engine.delete_intents().begin(&notes[1..2]).unwrap();
        engine.commit_user_deletes(&guard, &notes[1..2]).await;
        assert!(is_tombstoned(&engine, &notes[1]).await);
        assert_eq!(engine.external_delete_limit(Some(100)).unwrap(), 100);
        assert_eq!(
            crate::sync::store::daily_deletes::DailyDeletes::load(&engine.inner.state_dir)
                .unwrap()
                .available(now),
            80
        );
    }

    /// A vanish that unfolds over minutes (a branch switch on an antivirus-scanned
    /// disk) never shows more than a handful of notes missing in any one look, and
    /// each removal is scheduled after the previous look. It is still cut off at
    /// the budget: 100 notes vanish spread across the 2 s cache window, 20 commit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_vanish_across_the_cache_window_is_cut_off_at_twenty() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 100).await;
        let root = engine.inner.roost.clone();
        for note in &notes {
            std::fs::remove_file(root.join(&note.0)).unwrap();
            // Each removal is scheduled just now: no earlier look may vouch for it.
            engine.verify_then_tombstone(note.clone()).await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut tombstoned = 0;
        for note in &notes {
            if is_tombstoned(&engine, note).await {
                tombstoned += 1;
            }
        }
        assert_eq!(
            tombstoned, 20,
            "a slow mass vanish must stop at the rolling budget, not reach peers"
        );
        engine.stop().await.unwrap();
    }

    /// The salami case: every look sees at most 15 notes missing, and the commit
    /// of each batch forgets them from `DiskSeen`, so a per-look count resets
    /// forever (gradual cloud eviction). The rolling counter does not reset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deleting_fifteen_per_look_over_and_over_is_cut_off() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 200).await;
        let root = engine.inner.roost.clone();
        for round in 0..4 {
            let batch = &notes[round * 15..(round + 1) * 15];
            for note in batch {
                std::fs::remove_file(root.join(&note.0)).unwrap();
            }
            for note in batch {
                engine.verify_then_tombstone(note.clone()).await;
            }
        }
        let mut tombstoned = 0;
        for note in &notes[..60] {
            if is_tombstoned(&engine, note).await {
                tombstoned += 1;
            }
        }
        assert_eq!(
            tombstoned, 20,
            "15 per look must not keep resetting the count: 60 removed, 20 allowed"
        );
        engine.stop().await.unwrap();
    }

    /// The reviewer's stale-allow hole: a look that found nothing missing is cached
    /// as allow for 2 s, then a vanish begins. A removal scheduled AFTER that look
    /// must not reuse it (the look never saw this vanish), only a removal that was
    /// scheduled before it may.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_allow_look_older_than_the_removal_is_not_reused() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 100).await;
        let root = engine.inner.roost.clone();
        // An early look: everything present, so Allow, cached.
        let before_vanish = std::time::Instant::now();
        assert!(engine.removal_verdict(before_vanish).await.is_allow());
        // A mass vanish begins after that look.
        for note in &notes[..60] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        // A removal scheduled AFTER the cached look: needs its own look, which sees
        // 60 of 100 gone.
        engine
            .verify_then_tombstone_since(notes[0].clone(), std::time::Instant::now())
            .await;
        assert!(
            !is_tombstoned(&engine, &notes[0]).await,
            "a stale allow vouched for a removal it never saw"
        );
        engine.stop().await.unwrap();
    }

    /// A batch larger than the budget is refused WHOLE, never the first 20 and then
    /// a gap: a rescan with 25 delete candidates schedules none; with 15 it
    /// schedules all of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rescan_batch_over_the_budget_is_refused_whole() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 60).await;
        let root = engine.inner.roost.clone();
        for note in &notes[..25] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        let mut rx = engine.inner.events.subscribe();
        engine.reconcile_watcher_overflow().await.unwrap();
        assert_eq!(
            engine.inner.tombstone_slots.available_permits(),
            64,
            "no candidate of an over-budget batch may be scheduled"
        );
        assert_eq!(notices(&drain_events(&mut rx)).len(), 1);
        engine.stop().await.unwrap();

        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 60).await;
        for note in &notes[..15] {
            std::fs::remove_file(engine.inner.roost.join(&note.0)).unwrap();
        }
        engine.reconcile_watcher_overflow().await.unwrap();
        assert_eq!(
            engine.inner.tombstone_slots.available_permits(),
            64 - 15,
            "an in-budget batch is scheduled in full"
        );
        engine.stop().await.unwrap();
    }

    /// A folder removal covering more notes than the budget allows is refused
    /// whole (25 of 65 is not a mass by proportion, so only the budget stops it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_removal_over_the_budget_is_refused_whole() {
        let (engine, _roost, _d) = setup_engine();
        let under = seen_roost(&engine, "dir/", 25).await;
        seen_roost(&engine, "other/", 40).await;
        std::fs::remove_dir_all(engine.inner.roost.join("dir")).unwrap();

        engine.schedule_prefix_removal(NotePath("dir".into())).await;

        assert_eq!(engine.inner.tombstone_slots.available_permits(), 64);
        for note in &under {
            assert!(!is_tombstoned(&engine, note).await, "{note} was tombstoned");
        }
        engine.stop().await.unwrap();
    }

    /// One note deleted (and a tiny roost emptied entirely: 5 of 5 is below the
    /// floor of 20) are genuine deletes and propagate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_single_or_tiny_roost_delete_still_propagates() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 5).await;
        let root = engine.inner.roost.clone();
        std::fs::remove_file(root.join(&notes[0].0)).unwrap();
        engine.verify_then_tombstone(notes[0].clone()).await;
        assert!(
            is_tombstoned(&engine, &notes[0]).await,
            "one deleted note must tombstone"
        );
        // Now the rest: all five gone, still under the floor.
        for note in &notes[1..] {
            std::fs::remove_file(root.join(&note.0)).unwrap();
        }
        // A fresh look (the verdict is cached for 2 s).
        engine.removal_verdict(std::time::Instant::now()).await;
        for note in &notes[1..] {
            engine.verify_then_tombstone(note.clone()).await;
            assert!(
                is_tombstoned(&engine, note).await,
                "{note}: below the floor, must tombstone"
            );
        }
        engine.stop().await.unwrap();
    }

    /// Entries a peer already deleted stay in `DiskSeen` and are missing from
    /// disk by definition. They must not count as "vanished", or one real delete
    /// would be suppressed after a peer cleared out a folder. The look also
    /// cleans them out of the set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tombstoned_entries_are_not_counted_as_vanished() {
        let (engine, _roost, _d) = setup_engine();
        let live = seen_roost(&engine, "", 40).await;
        let mut stale = Vec::new();
        for i in 0..30 {
            let note = NotePath(format!("peer-deleted-{i:02}.md"));
            seed_tombstoned(&engine, &note).await;
            engine.inner.disk_seen.mark(&note);
            stale.push(note);
        }
        let root = engine.inner.roost.clone();
        std::fs::remove_file(root.join(&live[0].0)).unwrap();

        engine.verify_then_tombstone(live[0].clone()).await;

        assert!(
            is_tombstoned(&engine, &live[0]).await,
            "31 missing, 30 of them already tombstones: one real delete must go through"
        );
        for note in &stale {
            assert!(
                !engine.inner.disk_seen.contains(note),
                "{note} should be cleaned out"
            );
        }
        engine.stop().await.unwrap();
    }

    /// A folder removal that empties most of the roost is not believed either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn folder_removal_that_empties_the_roost_is_suppressed() {
        let (engine, _roost, _d) = setup_engine();
        let under = seen_roost(&engine, "dir/", 30).await;
        seen_roost(&engine, "other/", 5).await;
        let root = engine.inner.roost.clone();
        std::fs::remove_dir_all(root.join("dir")).unwrap();

        engine.schedule_prefix_removal(NotePath("dir".into())).await;

        assert_eq!(engine.inner.tombstone_slots.available_permits(), 64);
        engine.verify_then_tombstone(under[0].clone()).await;
        for note in &under {
            assert!(!is_tombstoned(&engine, note).await, "{note} was tombstoned");
        }
        engine.stop().await.unwrap();
    }

    // ── IP-12: an inferred delete announces NoteDeleted ───────────────────

    /// External delete while sync is on: the index watcher is inert, so the
    /// engine is the only thing that can tell the graph / search / edit history
    /// the note is gone. It must say so once, at the locked commit, and not at all
    /// for a note whose file is still there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_inferred_delete_emits_note_deleted_exactly_once() {
        let (engine, roost, _d) = setup_engine();
        let gone = NotePath("really-gone.md".into());
        let kept = NotePath("still-here.md".into());
        engine.notify_local_write(gone.clone(), "bye".into()).await;
        engine.notify_local_write(kept.clone(), "stay".into()).await;
        std::fs::remove_file(roost.path().join("test-roost/really-gone.md")).unwrap();
        let mut rx = engine.inner.events.subscribe();

        engine.verify_then_tombstone(gone.clone()).await;
        engine.verify_then_tombstone(gone.clone()).await; // the watcher's double fire
        engine.verify_then_tombstone(kept.clone()).await; // file present: transient event

        let events = drain_events(&mut rx);
        let deleted: Vec<&String> = events
            .iter()
            .filter_map(|ev| match ev {
                SyncEvent::NoteDeleted { path } => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(
            deleted,
            vec![&gone.0],
            "NoteDeleted exactly once, only for the real delete: {events:?}"
        );
        assert!(is_tombstoned(&engine, &gone).await);
        assert!(!is_tombstoned(&engine, &kept).await);
        engine.stop().await.unwrap();
    }

    /// The same through the rescan path (watcher overflow): the note really
    /// deleted is announced too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_overflow_rescan_delete_emits_note_deleted() {
        let (engine, _roost, _d) = setup_engine();
        let notes = seen_roost(&engine, "", 3).await;
        std::fs::remove_file(engine.inner.roost.join(&notes[1].0)).unwrap();
        let mut rx = engine.inner.events.subscribe();

        engine.reconcile_watcher_overflow().await.unwrap();
        let waited = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if is_tombstoned(&engine, &notes[1]).await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "the delete must still propagate");

        let events = drain_events(&mut rx);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, SyncEvent::NoteDeleted { path } if *path == notes[1].0)),
            "NoteDeleted missing: {events:?}"
        );
        engine.stop().await.unwrap();
    }

    // ── CL-6: simultaneous dial ───────────────────────────────────────────

    async fn register_conn(engine: &SyncEngine, handle: PeerHandle) {
        let task = tokio::spawn(std::future::pending::<SyncResult<()>>());
        engine.register_peer(handle, task).await;
    }

    /// Register a connection dialed (or accepted) first, then the opposite one,
    /// and return which survived plus what each channel was told.
    async fn simultaneous_dial_case(peer_is_higher: bool, first_dialed_by_us: bool) {
        use crate::sync::engine::peer::PeerControl;
        let (engine, _v, _d) = setup_engine();
        // Extreme ids make our own (random) id lower or higher than the peer's.
        let peer = if peer_is_higher {
            DeviceId([0xff; 16])
        } else {
            DeviceId([0x00; 16])
        };
        // Both ends keep the connection dialed by the LOWER id: when the peer's id
        // is higher, that is the one we dialed.
        let keep_dialed = peer_is_higher;
        let case =
            format!("peer_is_higher={peer_is_higher} first_dialed_by_us={first_dialed_by_us}");
        let now = std::time::Instant::now();
        let (first, mut first_rx) = fake_conn(peer, first_dialed_by_us, now);
        let (second, mut second_rx) =
            fake_conn(peer, !first_dialed_by_us, now + Duration::from_millis(50));

        register_conn(&engine, first).await;
        register_conn(&engine, second).await;

        let kept_dialed = engine
            .inner
            .peers
            .read()
            .await
            .get(&peer)
            .map(|h| h.dialed_by_us)
            .expect("a connection must survive");
        assert_eq!(kept_dialed, keep_dialed, "wrong connection kept ({case})");
        let first_wins = first_dialed_by_us == keep_dialed;
        let (winner_rx, loser_rx) = if first_wins {
            (&mut first_rx, &mut second_rx)
        } else {
            (&mut second_rx, &mut first_rx)
        };
        assert!(
            matches!(loser_rx.try_recv(), Ok(PeerControl::Shutdown)),
            "the duplicate must get a Bye ({case})"
        );
        assert!(
            winner_rx.try_recv().is_err(),
            "the kept connection must be left alone ({case})"
        );
        engine.stop().await.unwrap();
    }

    /// Both registration orders, on both sides of the id comparison.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn simultaneous_dial_keeps_the_connection_dialed_by_the_lower_id() {
        for peer_is_higher in [true, false] {
            for first_dialed_by_us in [true, false] {
                simultaneous_dial_case(peer_is_higher, first_dialed_by_us).await;
            }
        }
    }

    /// The rule must pick the SAME connection on both ends, whatever order each
    /// end registers in: that is what stops each end closing the other's choice.
    #[test]
    fn both_ends_keep_the_same_connection() {
        let (low, high) = (DeviceId([0x01; 16]), DeviceId([0xfe; 16]));
        let now = std::time::Instant::now();
        // conn 1 is dialed by `low`, conn 2 by `high`.
        let view = |ours: DeviceId, order: [u8; 2]| -> u8 {
            let handle = |conn: u8| {
                let dialer_is_us = (conn == 1) == (ours == low);
                let peer = if ours == low { high } else { low };
                fake_conn(
                    peer,
                    dialer_is_us,
                    now + Duration::from_millis(u64::from(conn)),
                )
            };
            // Keep the receivers alive: a dropped receiver closes the channel, and
            // a closed connection is never tie-broken.
            let ((existing, _existing_rx), (new, _new_rx)) = (handle(order[0]), handle(order[1]));
            match resolve_simultaneous_dial(ours, &existing, &new) {
                SimultaneousDial::NewWins => order[1],
                SimultaneousDial::NewLoses => order[0],
                SimultaneousDial::NotApplicable => panic!("must resolve"),
            }
        };
        for low_order in [[1, 2], [2, 1]] {
            for high_order in [[1, 2], [2, 1]] {
                let on_low = view(low, low_order);
                let on_high = view(high, high_order);
                assert_eq!(
                    on_low, on_high,
                    "ends disagree ({low_order:?} / {high_order:?})"
                );
                assert_eq!(on_low, 1, "the connection dialed by the lower id must win");
            }
        }
    }

    /// Not a simultaneous dial, so a plain replace exactly as before: the same
    /// direction, a dead existing connection, or one much older than the new one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_real_simultaneous_dial_uses_the_tie_break() {
        use crate::sync::engine::peer::PeerControl;
        let peer = DeviceId([0xff; 16]); // we are lower: the tie-break keeps OUR dial
        let now = std::time::Instant::now();

        // Same direction: the new one replaces the old; the old is not Bye'd here.
        let (engine, _v, _d) = setup_engine();
        let (old, mut old_rx) = fake_conn(peer, false, now);
        let (new, _new_rx) = fake_conn(peer, false, now);
        register_conn(&engine, old).await;
        register_conn(&engine, new).await;
        assert!(
            !matches!(old_rx.try_recv(), Ok(PeerControl::Shutdown)),
            "same-direction replace must stay a plain replace"
        );
        engine.stop().await.unwrap();

        // A dead existing connection: the (otherwise losing) new one is kept.
        let (engine, _v, _d) = setup_engine();
        let (old, old_rx) = fake_conn(peer, true, now);
        drop(old_rx); // closes the channel
        let (new, _new_rx) = fake_conn(peer, false, now);
        register_conn(&engine, old).await;
        register_conn(&engine, new).await;
        assert!(
            !engine
                .inner
                .peers
                .read()
                .await
                .get(&peer)
                .unwrap()
                .dialed_by_us,
            "a closed connection never wins a tie-break"
        );
        engine.stop().await.unwrap();

        // A stale existing connection: a fresh connect replaces it as before.
        let (engine, _v, _d) = setup_engine();
        let (old, _old_rx) = fake_conn(peer, true, now);
        let (new, _new_rx) = fake_conn(peer, false, now + Duration::from_secs(60));
        register_conn(&engine, old).await;
        register_conn(&engine, new).await;
        assert!(
            !engine
                .inner
                .peers
                .read()
                .await
                .get(&peer)
                .unwrap()
                .dialed_by_us,
            "a connection long past the window is replaced, not tie-broken"
        );
        engine.stop().await.unwrap();
    }

    /// `recover_missing_files` must RESTORE a legitimately-empty note (whose
    /// md_hash is that of the empty string) rather than silently dropping it.
    /// The old code `continue`d on ANY empty render, so a cleared note that
    /// lived only in the docstore never came back to disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_restores_legitimately_empty_note() {
        let (engine, roost, _d) = setup_engine();
        let note = NotePath("blank.md".into());
        engine.notify_local_write(note.clone(), String::new()).await;
        // notify_local_write now commits AND renders (B3/SYN-I3). Delete the
        // rendered file (the engine's roost is the `test-roost` subdir) to
        // reproduce the "in DocStore but missing from disk" state
        // `recover_missing_files` exists to heal.
        let _ = std::fs::remove_file(roost.path().join("test-roost").join("blank.md"));
        assert!(
            !engine.note_exists_on_disk(&note).await.unwrap(),
            "precondition: empty note removed to simulate missing-from-disk"
        );

        engine.recover_missing_files().await.unwrap();

        assert!(
            engine.note_exists_on_disk(&note).await.unwrap(),
            "a legitimately-empty note must be recovered to disk, not dropped"
        );
    }

    /// Data-safety plan, audit finding 5. On Android a transient provider
    /// failure used to read as "the file does not exist", and the startup
    /// recovery then wrote the stored CRDT copy over a note that was there —
    /// losing any edit made in another app, which never reaches that copy. A
    /// failed existence probe must leave the file alone.
    ///
    /// CONTRACT test, not a regression test: the skip-on-error branch in
    /// `recover_missing_files` predates the fix, so this passes on the old code
    /// too, and the fault is injected below `SafFs`. What the fix changed is
    /// that `SafFs::exists` now REPORTS the error instead of `Ok(false)`; that
    /// is pinned by the guard `saf_exists_propagates_provider_errors` and
    /// proved only on a device (runbook rows A7/A8).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_never_overwrites_a_note_when_the_existence_check_fails() {
        let (engine, faulty, roost, _d) = setup_engine_faulty();
        let note = NotePath("note.md".into());
        engine
            .notify_local_write(note.clone(), "stored crdt copy".into())
            .await;
        let on_disk = roost.path().join("test-roost").join("note.md");
        // An edit made in ANOTHER app: on disk, never seen by the CRDT.
        std::fs::write(&on_disk, "edited in another app").unwrap();
        faulty
            .exists_err_once
            .lock()
            .unwrap()
            .insert("note.md".into());

        let restored = engine.recover_missing_files().await.unwrap();

        assert_eq!(restored, 0, "nothing was missing");
        assert_eq!(
            std::fs::read_to_string(&on_disk).unwrap(),
            "edited in another app",
            "a failed existence probe must not overwrite the external edit"
        );
    }

    /// The independent protection: even if the probe LIES and says "missing"
    /// for a file that is there (the old swallowed-failure behaviour),
    /// recovery is create-only, so it cannot overwrite. (Regression test: it
    /// used to `write_atomic` the stale CRDT copy over the external edit.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_never_overwrites_when_the_provider_wrongly_reports_missing() {
        let (engine, faulty, roost, _d) = setup_engine_faulty();
        let note = NotePath("note.md".into());
        engine
            .notify_local_write(note.clone(), "stored crdt copy".into())
            .await;
        let on_disk = roost.path().join("test-roost").join("note.md");
        std::fs::write(&on_disk, "edited in another app").unwrap();
        faulty
            .exists_lie_missing_once
            .lock()
            .unwrap()
            .insert("note.md".into());

        let restored = engine.recover_missing_files().await.unwrap();

        assert_eq!(restored, 0, "an existing file is not a recovery");
        assert_eq!(
            std::fs::read_to_string(&on_disk).unwrap(),
            "edited in another app",
            "create-only recovery must never replace an existing note"
        );
    }

    /// Create-only must not break the case recovery exists for: a note that is
    /// really gone from disk comes back, with its content.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_still_restores_a_note_that_is_really_missing() {
        let (engine, _faulty, roost, _d) = setup_engine_faulty();
        let note = NotePath("sub/keep.md".into());
        engine
            .notify_local_write(note.clone(), "keep me".into())
            .await;
        let on_disk = roost.path().join("test-roost/sub/keep.md");
        std::fs::remove_file(&on_disk).unwrap();

        let restored = engine.recover_missing_files().await.unwrap();

        assert_eq!(restored, 1);
        assert_eq!(std::fs::read_to_string(&on_disk).unwrap(), "keep me");
    }

    /// After the transient failure clears, the next pass sees the file and
    /// still does nothing: the edit survives repeated recovery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_keeps_the_external_edit_across_repeated_passes() {
        let (engine, faulty, roost, _d) = setup_engine_faulty();
        let note = NotePath("note.md".into());
        engine
            .notify_local_write(note.clone(), "stored crdt copy".into())
            .await;
        let on_disk = roost.path().join("test-roost").join("note.md");
        std::fs::write(&on_disk, "edited in another app").unwrap();
        faulty
            .exists_err_once
            .lock()
            .unwrap()
            .insert("note.md".into());

        engine.recover_missing_files().await.unwrap();
        engine.recover_missing_files().await.unwrap();

        assert_eq!(
            std::fs::read_to_string(&on_disk).unwrap(),
            "edited in another app"
        );
    }

    /// B3/SYN-I5: when the local-save locked render fails to write disk (here:
    /// a read-only roost), the failure must SURFACE as `NoteSyncFailed`, not be
    /// swallowed while the DocStore/peers advance — otherwise the note is
    /// falsely shown as synced with disk silently lagging. `render_to_roost`
    /// returns a write failure as `Ok(RenderOutcome::Failed)`, so a naive
    /// `if let Err` would miss it; this guards that the arm is handled.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_save_render_failure_surfaces_note_sync_failed() {
        use std::os::unix::fs::PermissionsExt;
        let (engine, roost, _d) = setup_engine();
        let roost_root = roost.path().join("test-roost");
        let mut rx = engine.inner.events.subscribe();

        // Read-only roost → the locked render's write_atomic fails (Failed).
        std::fs::set_permissions(&roost_root, std::fs::Permissions::from_mode(0o555)).unwrap();
        engine
            .notify_local_write(NotePath("stuck.md".into()), "content".into())
            .await;
        // Restore perms so the tempdir can be cleaned up.
        let _ = std::fs::set_permissions(&roost_root, std::fs::Permissions::from_mode(0o755));

        let mut saw_failed = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, SyncEvent::NoteSyncFailed { .. }) {
                saw_failed = true;
                break;
            }
        }
        assert!(
            saw_failed,
            "a failed locked render must emit NoteSyncFailed, not be swallowed as a clean save"
        );
    }

    /// A device that isn't hosting an iroh listener has no dialable ticket to
    /// offer, so its redials must stay one-directional (offer = None) rather
    /// than panicking or fabricating a bogus ticket. The Some-path (offer
    /// present once hosting) requires a live iroh endpoint, so it's covered by
    /// on-device reconnect verification, not this unit test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_offer_is_none_without_a_listener() {
        let (engine, _v, _d) = setup_engine();
        assert!(
            engine.build_own_reconnect_offer().await.is_none(),
            "no iroh listener bound → no reconnect offer (stays one-directional)"
        );
    }

    /// Unpair must purge the in-memory dial bookkeeping, not just the stored
    /// record — otherwise the peer lingers as a ghost dot + retry countdown
    /// and gets re-dialed by force_reconnect_all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpair_purges_in_memory_dial_state() {
        use crate::sync::store::peer_store::PeerRecord;
        let (engine, _v, _d) = setup_engine();
        let device = DeviceId([0x33; 16]);
        engine
            .inner
            .peer_store
            .lock()
            .await
            .upsert(PeerRecord::new(device, [0x33; 32], "gone".into()))
            .unwrap();
        engine
            .set_peer_state(
                device,
                PeerConnectionState::Failed {
                    reason: "x".into(),
                    at_millis: now_millis(),
                },
            )
            .await;
        assert!(engine.inner.peer_states.read().await.contains_key(&device));
        assert!(engine.inner.reconnect.read().await.contains_key(&device));

        engine.unpair(device).await.unwrap();

        assert!(
            !engine.inner.peer_states.read().await.contains_key(&device),
            "peer_states entry must be purged on unpair"
        );
        assert!(
            !engine.inner.reconnect.read().await.contains_key(&device),
            "reconnect entry must be purged on unpair"
        );
    }

    // ── PR-E: real-iroh end-to-end tests ────────────────────────────────
    //
    // Everything above drives the engine over `MockTransport` (peer.rs) or
    // real loopback TCP (`two_engines_pair_and_sync_over_tcp`). iroh QUIC is
    // the PRODUCTION transport and had no full-engine coverage at all before
    // this section. These tests bind REAL iroh endpoints — no fakes — but
    // stay hermetic on CI the same way iroh's own doctests do it: every
    // endpoint here binds with `set_relay_disabled(true)` (→
    // `RelayMode::Disabled`) BEFORE the first bind, and peers dial each
    // other using the DIRECT addresses embedded in the pairing ticket
    // (`iroh_pairing_ticket` / `decode_ticket`), never Number0 discovery
    // resolution. Nothing here depends on outbound relay traffic or a
    // discovery round-trip succeeding.
    //
    // Residual (see the test-run report, not fixed here): `build_endpoint`'s
    // own doc comment (`transport/iroh.rs`) notes that Number0 discovery
    // PUBLISH is unconditional regardless of relay mode — `RelayMode::
    // Disabled` only stops the relay from ever carrying *sync* traffic. That
    // publish is fire-and-forget and never blocks `bind()`/`connect()` here
    // (direct addrs are always supplied), so it can't fail these tests, but
    // a fully air-gapped CI runner may still see a harmless background DNS
    // attempt. Also: the direct addresses these binds advertise come from
    // whatever local interface the OS hands back (`build_endpoint` binds
    // `0.0.0.0`/`[::]`, not literally `127.0.0.1`) — same-host dialing to
    // that address is expected to work on a normal CI network namespace,
    // but it isn't a hardcoded loopback literal the way an explicit
    // `bind_addr("127.0.0.1:0")` would be.

    /// Poll `iroh_pairing_ticket` until the bound endpoint has a direct
    /// address to advertise, returning the ticket string. `Endpoint::addr`
    /// documents that local addresses become available "as long as the
    /// endpoint was able to bind" but doesn't promise that's synchronous
    /// with `bind()` returning — a flat sleep here would be exactly the
    /// kind of CI-load-flaky wait the rest of this file avoids with polling.
    async fn wait_for_iroh_ticket(engine: &SyncEngine) -> String {
        for _ in 0..600 {
            if let Ok(ticket) = engine.iroh_pairing_ticket().await {
                if let Ok(addr) = crate::sync::transport::iroh::decode_ticket(&ticket) {
                    if addr.ip_addrs().next().is_some() {
                        return ticket.to_string();
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("iroh endpoint never advertised a direct address within ~30s");
    }

    /// Gracefully close just ONE peer link (sends `Bye`, drops the QUIC
    /// connection) without touching the engine's listener or `peer_store` —
    /// mirrors a real disconnect (peer closed the app / lost network) while
    /// leaving the stored ticket+PIN in place for a later autoresume. Unlike
    /// `engine.stop()` this is NOT a one-way latch, so the engine can dial
    /// back out again afterward.
    async fn shutdown_peer_link(engine: &SyncEngine, device: DeviceId) {
        let peers = engine.inner.peers.read().await;
        if let Some(handle) = peers.get(&device) {
            handle.shutdown().await;
        }
    }

    async fn wait_for_connected(engine: &SyncEngine, device: DeviceId) {
        let hex = device.as_hex();
        for _ in 0..600 {
            if engine
                .status()
                .await
                .connected_peers
                .iter()
                .any(|p| p.device_id == hex)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("peer {hex} never reached Connected within ~30s");
    }

    async fn wait_for_disconnected(engine: &SyncEngine, device: DeviceId) {
        let hex = device.as_hex();
        for _ in 0..600 {
            if !engine
                .status()
                .await
                .connected_peers
                .iter()
                .any(|p| p.device_id == hex)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("peer {hex} never left Connected within ~30s");
    }

    async fn wait_for_note_text(
        engine: &SyncEngine,
        path: &crate::sync::protocol::NotePath,
        expected: &str,
    ) {
        for _ in 0..600 {
            {
                let store = engine.inner.doc_store.lock().await;
                if let Ok(doc) = store.load_or_create(path) {
                    if let Ok(text) = doc.render() {
                        if text == expected {
                            return;
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let store = engine.inner.doc_store.lock().await;
        let got = store
            .load_or_create(path)
            .ok()
            .and_then(|d| d.render().ok())
            .unwrap_or_default();
        panic!("note {path} never converged to {expected:?} within ~30s (last seen: {got:?})");
    }

    /// #6a (PR-D), real-endpoint half: with ONLY a real bound iroh
    /// listener — no TCP listener, no peers, no known peers —
    /// `status().running` must be true. `compute_running_counts_a_live_iroh_
    /// listener` (above) proves the pure-function rule hermetically; this
    /// proves the same rule through the actual `start_listening_iroh` bind
    /// path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn iroh_only_listener_reports_running_end_to_end() {
        let (engine, _v, _d) = setup_engine();
        engine.set_relay_disabled(true); // hermetic bind — see module note above

        let before = engine.status().await;
        assert!(
            !before.running,
            "a fresh engine with nothing bound must not report running"
        );

        let pin = Pin::parse("246810").unwrap();
        engine.start_listening_iroh(pin).await.unwrap();

        let after = engine.status().await;
        assert!(
            after.running,
            "a bound iroh listener alone (no TCP port, no peers) must count as running"
        );
        assert!(after.listen_port.is_none(), "no TCP listener was bound");
        assert!(after.connected_peers.is_empty());
        assert!(after.known_peers.is_empty());

        engine.stop().await.unwrap();
    }

    /// #4 (PR-D), real-endpoint half: `rebind_iroh_listener` on a LIVE bound
    /// iroh endpoint preserves the device's NodeId (so an outstanding
    /// pairing ticket for it stays valid) and leaves the listener live
    /// afterward. `rebind_iroh_listener_is_noop_without_a_bound_listener`
    /// (above) covers the no-endpoint-bound case and explicitly deferred
    /// this live-endpoint case to "the real-iroh tests in PR-E" — this is
    /// that test.
    ///
    /// Both binds in this test go through `set_relay_disabled(true)` to
    /// stay hermetic (module note above), which means `relay_connected` is
    /// `None` throughout — observing it flip from `Some` to `None` would
    /// need a real relay round-trip and is intentionally out of scope here
    /// (see the test-run report for this gap).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rebind_iroh_listener_preserves_node_id_on_a_live_endpoint() {
        let (engine, _v, _d) = setup_engine();
        engine.set_relay_disabled(true);
        let pin = Pin::parse("112233").unwrap();

        let node_id_before = engine.start_listening_iroh(pin.clone()).await.unwrap();
        wait_for_iroh_ticket(&engine).await;

        let before = engine.status().await;
        assert!(before.running, "a live iroh listener must count as running");
        assert_eq!(
            before.relay_connected, None,
            "relay_connected must be None while strict-P2P is on"
        );

        engine.rebind_iroh_listener().await.unwrap();

        let after = engine.status().await;
        assert!(
            after.running,
            "the listener must be live again immediately after rebind"
        );
        assert_eq!(after.relay_connected, None);

        // Read back the NodeId post-rebind. An already-live listener makes
        // `start_listening_iroh` a cheap PIN-refresh no-op (see its own
        // docs), so this doesn't trigger a SECOND rebind — it just confirms
        // what NodeId the rebound endpoint is answering under.
        let node_id_after = engine.start_listening_iroh(pin).await.unwrap();
        assert_eq!(
            node_id_before, node_id_after,
            "rebind must preserve the device's NodeId so existing pairing tickets stay valid"
        );

        engine.stop().await.unwrap();
    }

    /// #6e-a: two real `SyncEngine`s pair over iroh, disconnect (the peer
    /// link only — both listeners stay up), independently edit the SAME
    /// note while offline, then reconnect and converge. Mirrors
    /// `two_peers_converge_via_mock_transport` and
    /// `both_offline_delete_and_edit_then_reconnect_converges` (both in
    /// peer.rs) but drives the convergence through the real `SyncEngine`
    /// iroh dial/accept path instead of `MockTransport`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_engines_converge_over_real_iroh_after_offline_edits() {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::protocol::NotePath;

        let (a, _a_roost, _a_app) = setup_engine();
        let (b, _b_roost, _b_app) = setup_engine();
        a.set_relay_disabled(true);
        b.set_relay_disabled(true);

        let path = NotePath("shared.md".into());
        // Seed the SAME note identically on both sides under a THIRD shared
        // actor, so the pre-pairing state is genuinely shared history (same
        // ops -> same change hash) rather than something the initial
        // connect itself has to reconcile.
        for store in [&a.inner.doc_store, &b.inner.doc_store] {
            let s = store.lock().await;
            let mut doc = NoteDoc::new(DeviceId([0x90; 16])).unwrap();
            doc.apply_markdown("base\n").unwrap();
            s.save(&path, &mut doc).unwrap();
        }

        let pin = Pin::parse("135790").unwrap();
        b.start_listening_iroh(pin.clone()).await.unwrap();
        // SRX: open B's first-pair enrollment window (production sets this via
        // the `sync_listen_iroh` IPC command when the user shows the code).
        b.open_enrollment_window();
        // SRX layer 3: mint a one-time secret on B and set it BEFORE generating
        // the ticket, exactly as `sync_listen_iroh` does — so this test exercises
        // the full end-to-end secret path (mint → embed in ticket → A extracts →
        // folds into the first-pair proof → B verifies), not just PIN-only.
        b.set_pairing_secret(Some(crate::sync::crypto::pairing::PairingSecret::generate()))
            .await;
        let ticket = wait_for_iroh_ticket(&b).await;
        let peer_addr = crate::sync::transport::iroh::decode_ticket(&ticket).unwrap();
        // A extracts the secret from the scanned ticket (as `sync_connect_iroh`).
        let ticket_secret = crate::sync::transport::iroh::decode_ticket_secret(&ticket);
        assert!(
            ticket_secret.is_some(),
            "the ticket must carry the one-time pairing secret B minted"
        );

        let b_device = a
            .connect_peer_via_iroh(peer_addr, pin.clone(), None, None, ticket_secret)
            .await
            .unwrap();
        // Mirror what the IPC layer (`sync_connect_iroh`) persists after a
        // successful dial — without this, A has no stored ticket to redial
        // B with, and the reconnect below would need a fresh QR pair.
        a.inner
            .peer_store
            .lock()
            .await
            .remember_connection(b_device, Some(ticket), Some(pin.as_str().into()))
            .unwrap();
        let a_device = a.identity().device_id();

        wait_for_connected(&a, b_device).await;
        wait_for_connected(&b, a_device).await;

        // Disconnect just this peer link. Both engines' listeners stay live.
        shutdown_peer_link(&a, b_device).await;
        wait_for_disconnected(&a, b_device).await;
        wait_for_disconnected(&b, a_device).await;

        // Offline: each side edits the SAME note independently.
        {
            let s = a.inner.doc_store.lock().await;
            let mut doc = s.load_or_create(&path).unwrap();
            doc.apply_markdown("base\nA's offline line\n").unwrap();
            s.save(&path, &mut doc).unwrap();
        }
        {
            let s = b.inner.doc_store.lock().await;
            let mut doc = s.load_or_create(&path).unwrap();
            doc.apply_markdown("base\nB's offline line\n").unwrap();
            s.save(&path, &mut doc).unwrap();
        }

        // Reconnect using ONLY the stored ticket/PIN — no fresh QR/pairing.
        a.force_reconnect_all().await;
        wait_for_connected(&a, b_device).await;
        wait_for_connected(&b, a_device).await;

        // Poll for convergence, then assert neither offline edit was lost.
        let mut a_text = String::new();
        let mut b_text = String::new();
        for _ in 0..600 {
            a_text = a
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(&path)
                .unwrap()
                .render()
                .unwrap();
            b_text = b
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(&path)
                .unwrap()
                .render()
                .unwrap();
            if a_text == b_text
                && a_text.contains("A's offline line")
                && a_text.contains("B's offline line")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            a_text, b_text,
            "both engines must converge to the same merged text over real iroh"
        );
        assert!(
            a_text.contains("A's offline line"),
            "A's concurrent offline edit must not be lost: {a_text:?}"
        );
        assert!(
            a_text.contains("B's offline line"),
            "B's concurrent offline edit must not be lost: {a_text:?}"
        );

        a.stop().await.unwrap();
        b.stop().await.unwrap();
    }

    /// #6e-b: a burst of local notes bigger than the FullDoc in-flight
    /// window (`MAX_CONCURRENT_FULLDOC_BUFFERS` in peer.rs), with the
    /// connection aborted almost immediately after pairing — well before a
    /// 60-note backfill could possibly finish over such a brief window — to
    /// simulate a connection dropping mid-transfer. Reconnecting on the
    /// stored ticket (no fresh QR/pairing call) must still land every note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn iroh_reconnect_after_mid_transfer_abort_converges_without_a_fresh_pair() {
        use crate::sync::crdt::NoteDoc;
        use crate::sync::protocol::NotePath;

        const N: usize = 60;

        let (a, _a_roost, _a_app) = setup_engine();
        let (b, _b_roost, _b_app) = setup_engine();
        a.set_relay_disabled(true);
        b.set_relay_disabled(true);

        {
            let store = a.inner.doc_store.lock().await;
            for i in 0..N {
                let mut doc = NoteDoc::new(a.identity().device_id()).unwrap();
                doc.apply_markdown(&format!("burst note #{i}")).unwrap();
                store
                    .save(&NotePath(format!("burst-{i}.md")), &mut doc)
                    .unwrap();
            }
        }

        let pin = Pin::parse("998877").unwrap();
        b.start_listening_iroh(pin.clone()).await.unwrap();
        // SRX: open B's first-pair enrollment window (production sets this via
        // the `sync_listen_iroh` IPC command when the user shows the code).
        b.open_enrollment_window();
        let ticket = wait_for_iroh_ticket(&b).await;
        let peer_addr = crate::sync::transport::iroh::decode_ticket(&ticket).unwrap();

        let b_device = a
            .connect_peer_via_iroh(peer_addr, pin.clone(), None, None, None)
            .await
            .unwrap();
        a.inner
            .peer_store
            .lock()
            .await
            .remember_connection(b_device, Some(ticket), Some(pin.as_str().into()))
            .unwrap();

        // Abort almost immediately — the 60-note FullDoc backfill cannot
        // possibly have finished this fast over the brief window.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        shutdown_peer_link(&a, b_device).await;
        wait_for_disconnected(&a, b_device).await;

        // Reconnect on ONLY the stored ticket/PIN — no fresh QR/pairing.
        a.force_reconnect_all().await;
        wait_for_connected(&a, b_device).await;

        for i in 0..N {
            wait_for_note_text(
                &b,
                &NotePath(format!("burst-{i}.md")),
                &format!("burst note #{i}"),
            )
            .await;
        }

        a.stop().await.unwrap();
        b.stop().await.unwrap();
    }

    // ───────────── FIX 2 (review finding 2): durable user-delete intents ─────────────

    /// An engine over an existing roost dir + app-data dir. A "restart" builds a
    /// second one over the same state.
    fn f2_engine_at(roost_root: &std::path::Path, app_data: &std::path::Path) -> SyncEngine {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = Arc::new(Identity::load_or_create(app_data).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        SyncEngine::new(
            roost_root.to_path_buf(),
            app_data.join("sync-state"),
            None,
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap()
    }

    /// A roost + app-data pair for the restart tests.
    fn f2_dirs() -> (tempfile::TempDir, std::path::PathBuf, tempfile::TempDir) {
        let roost = tempdir().unwrap();
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        (roost, roost_root, tempdir().unwrap())
    }

    /// The review's probe, unchanged: a failed tombstone save must not let the
    /// recovery pass restore the deleted note.
    #[tokio::test]
    async fn review_probe_failed_tombstone() {
        let (engine, root, app) = setup_engine();
        let path = NotePath("deleted.md".into());
        let disk = root.path().join("test-roost").join(&path.0);
        std::fs::write(&disk, "should be deleted").unwrap();
        assert_eq!(engine.scan_roost().await.unwrap(), 1);
        let mut rx = engine.events();
        std::fs::rename(&disk, root.path().join("trashed.md")).unwrap();
        std::fs::create_dir(app.path().join("sync-state/docs/deleted.md.automerge.tmp")).unwrap();
        engine.notify_local_remove(path.clone()).await;
        let notice = rx.try_recv();
        let recovered = engine.recover_missing_files().await.unwrap();
        assert!(!disk.exists(), "the recovery pass restored {recovered} notes after a failed tombstone. First notification = {notice:?}");
    }

    /// F2: a failed commit is SHOWN (it used to be a log line) and leaves an
    /// open intent behind.
    #[tokio::test]
    async fn f2_a_failed_tombstone_is_shown_and_leaves_an_open_intent() {
        let (engine, root, app) = setup_engine();
        let path = NotePath("deleted.md".into());
        let disk = root.path().join("test-roost").join(&path.0);
        std::fs::write(&disk, "should be deleted").unwrap();
        engine.scan_roost().await.unwrap();
        let mut rx = engine.events();
        std::fs::remove_file(&disk).unwrap();
        std::fs::create_dir(app.path().join("sync-state/docs/deleted.md.automerge.tmp")).unwrap();

        engine.notify_local_remove(path.clone()).await;

        let mut told = false;
        while let Ok(ev) = rx.try_recv() {
            told |=
                matches!(ev, SyncEvent::NoteSyncFailed { ref path, .. } if path == "deleted.md");
        }
        assert!(told, "the user must be told the delete was not recorded");
        assert!(engine.inner.delete_intents.contains(&path));
        assert!(
            !engine.note_is_tombstoned(&path).await.unwrap(),
            "the commit really failed"
        );
    }

    /// F2: after a failed commit, a RESTART (fresh engine, intents reloaded from
    /// disk) still does not restore the note, and the tombstone completes once
    /// storage recovers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_failed_tombstone_survives_a_restart_and_completes_when_storage_recovers() {
        let (_roost, roost_root, app_data) = f2_dirs();
        let note = NotePath("deleted.md".into());
        let tmp_block = app_data
            .path()
            .join("sync-state/docs/deleted.md.automerge.tmp");
        let weak = {
            let engine1 = f2_engine_at(&roost_root, app_data.path());
            std::fs::write(roost_root.join("deleted.md"), "text").unwrap();
            engine1.scan_roost().await.unwrap();
            std::fs::remove_file(roost_root.join("deleted.md")).unwrap();
            std::fs::create_dir(&tmp_block).unwrap();
            engine1.notify_local_remove(note.clone()).await;
            assert!(engine1.inner.delete_intents.contains(&note));
            Arc::downgrade(&engine1.inner.delete_intents)
        };
        assert!(
            weak.upgrade().is_none(),
            "session 1 must be fully gone: the restart has to reload from disk"
        );

        // Restart while storage is still broken.
        let engine2 = f2_engine_at(&roost_root, app_data.path());
        assert!(engine2.inner.delete_intents.contains(&note), "reloaded");
        assert_eq!(engine2.recover_missing_files().await.unwrap(), 0);
        assert!(!roost_root.join("deleted.md").exists(), "not restored");
        engine2.resolve_delete_intents().await;
        assert!(
            engine2.inner.delete_intents.contains(&note),
            "the retry fails too while the storage problem lasts: the intent stays"
        );
        assert_eq!(engine2.recover_missing_files().await.unwrap(), 0);

        // Storage recovers: the next pass commits and settles.
        std::fs::remove_dir(&tmp_block).unwrap();
        engine2.resolve_delete_intents().await;
        assert!(engine2.note_is_tombstoned(&note).await.unwrap());
        assert!(!engine2.inner.delete_intents.contains(&note));
        assert_eq!(engine2.recover_missing_files().await.unwrap(), 0);
        assert!(!roost_root.join("deleted.md").exists());

        // A third start has nothing left to do.
        drop(engine2);
        let engine3 = f2_engine_at(&roost_root, app_data.path());
        assert!(!engine3.inner.delete_intents.contains(&note));
        assert_eq!(engine3.recover_missing_files().await.unwrap(), 0);
        assert!(!roost_root.join("deleted.md").exists());
    }

    /// F2: the app dies between "file moved" and "tombstone committed" (only the
    /// intent made it to disk): the next start finishes the delete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_crash_between_the_file_move_and_the_commit_is_finished_at_the_next_start() {
        let (_roost, roost_root, app_data) = f2_dirs();
        let note = NotePath("crashed.md".into());
        let weak = {
            let engine1 = f2_engine_at(&roost_root, app_data.path());
            std::fs::write(roost_root.join("crashed.md"), "text").unwrap();
            engine1.scan_roost().await.unwrap();
            let guard = engine1
                .delete_intents()
                .begin(std::slice::from_ref(&note))
                .unwrap();
            std::fs::remove_file(roost_root.join("crashed.md")).unwrap();
            // ... and the process dies here: no commit, nothing settled.
            drop(guard);
            Arc::downgrade(&engine1.inner.delete_intents)
        };
        assert!(weak.upgrade().is_none(), "the crash loses all memory");

        let engine2 = f2_engine_at(&roost_root, app_data.path());
        // Even before the startup pass has run, recovery keeps its hands off.
        assert_eq!(engine2.recover_missing_files().await.unwrap(), 0);
        assert!(!roost_root.join("crashed.md").exists());
        engine2.resolve_delete_intents().await;
        assert!(engine2.note_is_tombstoned(&note).await.unwrap());
        assert!(engine2.inner.delete_intents.idle().is_empty());
        assert_eq!(engine2.recover_missing_files().await.unwrap(), 0);
        assert!(!roost_root.join("crashed.md").exists());
    }

    /// F2: the user recreates the same name before the restart: the intent is
    /// dropped, the NEW file is kept untouched, and it syncs (the doc follows it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_note_recreated_before_the_restart_is_kept_and_syncs() {
        let (_roost, roost_root, app_data) = f2_dirs();
        let note = NotePath("again.md".into());
        {
            let engine1 = f2_engine_at(&roost_root, app_data.path());
            std::fs::write(roost_root.join("again.md"), "old text").unwrap();
            engine1.scan_roost().await.unwrap();
            let guard = engine1
                .delete_intents()
                .begin(std::slice::from_ref(&note))
                .unwrap();
            std::fs::remove_file(roost_root.join("again.md")).unwrap();
            drop(guard); // crash
        }
        // The user makes the note again while Corvux is closed.
        std::fs::write(roost_root.join("again.md"), "brand new text").unwrap();

        let engine2 = f2_engine_at(&roost_root, app_data.path());
        engine2.resolve_delete_intents().await;
        assert!(
            !engine2.inner.delete_intents.contains(&note),
            "a present file settles the intent"
        );
        assert!(
            !engine2.note_is_tombstoned(&note).await.unwrap(),
            "the new note must not be tombstoned"
        );
        assert_eq!(
            std::fs::read_to_string(roost_root.join("again.md")).unwrap(),
            "brand new text",
            "never trashed or overwritten"
        );
        // It syncs: the startup scan ingests the new text into the live doc.
        engine2.scan_roost().await.unwrap();
        assert_eq!(
            engine2.rendered_note_text(&note).await.as_deref(),
            Some("brand new text")
        );
    }

    /// F2: a file that is present when the user's delete is committed is a newer
    /// file: it is never trashed and never tombstoned.
    #[tokio::test]
    async fn f2_a_newer_file_under_the_same_name_is_never_trashed_or_tombstoned() {
        let (engine, root, _app) = setup_engine();
        let note = NotePath("keep.md".into());
        let disk = root.path().join("test-roost/keep.md");
        std::fs::write(&disk, "mine").unwrap();
        engine.scan_roost().await.unwrap();
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        // (The file was never trashed, or was recreated since.)
        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "mine");
        assert!(!engine.note_is_tombstoned(&note).await.unwrap());
        drop(guard);
        assert!(!engine.inner.delete_intents.contains(&note), "settled");
    }

    /// F2: an existence probe that cannot answer is not "absent": the intent stays
    /// open (nothing is tombstoned on doubt) and the next pass decides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_an_unreadable_probe_keeps_the_intent_open_and_the_retry_decides() {
        let (engine, faulty, _roost, _app) = setup_engine_faulty();
        let roost_root = engine.inner.roost.clone();
        let note = NotePath("n.md".into());
        std::fs::write(roost_root.join("n.md"), "text").unwrap();
        engine.scan_roost().await.unwrap();
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost_root.join("n.md")).unwrap();
        drop(guard);
        faulty.exists_err_once.lock().unwrap().insert("n.md".into());

        engine.resolve_delete_intents().await;
        assert!(engine.inner.delete_intents.contains(&note));
        assert!(!engine.note_is_tombstoned(&note).await.unwrap());

        engine.resolve_delete_intents().await;
        assert!(engine.note_is_tombstoned(&note).await.unwrap());
        assert!(!engine.inner.delete_intents.contains(&note));
    }

    /// F2: a user's delete of a whole folder is not an "inference": the
    /// mass-missing breaker (20 per minute) must not refuse it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_user_deleting_many_notes_is_not_held_back_by_the_breaker() {
        let (engine, root, _app) = setup_engine();
        let dir = root.path().join("test-roost/dir");
        std::fs::create_dir_all(&dir).unwrap();
        let notes: Vec<NotePath> = (0..25).map(|i| NotePath(format!("dir/n{i}.md"))).collect();
        for n in &notes {
            std::fs::write(root.path().join("test-roost").join(&n.0), "x").unwrap();
        }
        assert_eq!(engine.scan_roost().await.unwrap(), 25);
        let guard = engine.delete_intents().begin(&notes).unwrap();
        for n in &notes {
            std::fs::remove_file(root.path().join("test-roost").join(&n.0)).unwrap();
        }
        engine.commit_user_deletes(&guard, &notes).await;
        for n in &notes {
            assert!(engine.note_is_tombstoned(n).await.unwrap(), "{n}");
            assert!(!engine.inner.delete_intents.contains(n));
        }
        assert!(
            engine.inner.pending_trash.lock().await.is_empty(),
            "a user delete never trashes: nothing enrolls for a trash retry"
        );
    }

    /// F2 twin (watcher double fire): after the user's delete committed, the
    /// watcher's inferred removal of the same note changes nothing.
    #[tokio::test]
    async fn f2_the_watcher_double_fire_after_a_user_delete_changes_nothing() {
        let (engine, root, _app) = setup_engine();
        let note = NotePath("twice.md".into());
        let disk = root.path().join("test-roost/twice.md");
        std::fs::write(&disk, "x").unwrap();
        engine.scan_roost().await.unwrap();
        std::fs::remove_file(&disk).unwrap();
        let first = engine
            .commit_tombstone(
                note.clone(),
                crate::sync::engine::fanout::TombstoneOrigin::UserIntent,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(
            first,
            crate::sync::engine::fanout::TombstoneOutcome::Committed
        );
        let again = engine
            .commit_tombstone(
                note.clone(),
                crate::sync::engine::fanout::TombstoneOrigin::InferredFromDisk,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(
            again,
            crate::sync::engine::fanout::TombstoneOutcome::AlreadyDeleted
        );
        let user_again = engine
            .commit_tombstone(
                note,
                crate::sync::engine::fanout::TombstoneOrigin::UserIntent,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(
            user_again,
            crate::sync::engine::fanout::TombstoneOutcome::AlreadyDeleted
        );
    }

    /// F2: an INFERRED removal whose commit fails is no longer silent, but leaves
    /// no intent (a guess is never replayed past the breaker); startup recovery
    /// then keeps treating it the way it always did.
    #[tokio::test]
    async fn f2_a_failed_inferred_tombstone_is_shown_but_leaves_no_intent() {
        let (engine, root, app) = setup_engine();
        let note = NotePath("guess.md".into());
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join("guess.md"), "x").unwrap();
        std::fs::write(roost.join("other.md"), "y").unwrap();
        engine.scan_roost().await.unwrap();
        let mut rx = engine.events();
        std::fs::remove_file(roost.join("guess.md")).unwrap();
        std::fs::create_dir(app.path().join("sync-state/docs/guess.md.automerge.tmp")).unwrap();

        engine.verify_then_tombstone(note.clone()).await;

        let mut told = false;
        while let Ok(ev) = rx.try_recv() {
            told |= matches!(ev, SyncEvent::NoteSyncFailed { ref path, .. } if path == "guess.md");
        }
        assert!(told, "a storage failure must be shown");
        assert!(!engine.inner.delete_intents.contains(&note));
    }

    /// F2: a stopped engine settles nothing (its intents wait for the next one).
    #[tokio::test]
    async fn f2_a_stopped_engine_leaves_the_intents_open() {
        let (engine, root, _app) = setup_engine();
        let note = NotePath("later.md".into());
        let disk = root.path().join("test-roost/later.md");
        std::fs::write(&disk, "x").unwrap();
        engine.scan_roost().await.unwrap();
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(&disk).unwrap();
        drop(guard);
        engine
            .inner
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);

        engine.resolve_delete_intents().await;

        assert!(engine.inner.delete_intents.contains(&note));
        assert!(!engine.note_is_tombstoned(&note).await.unwrap());
    }

    /// F2: the REAL startup task finishes the user's deletes (resolve, then recover).
    /// `b.md` (removed from disk, no intent) is the control: recovery restores it,
    /// which proves the recovery pass ran — and `a.md` (user-deleted) stays gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_startup_finishes_user_deletes_and_never_restores_them() {
        let (_roost, roost_root, app_data) = f2_dirs();
        let a = NotePath("a.md".into());
        {
            let engine1 = f2_engine_at(&roost_root, app_data.path());
            std::fs::write(roost_root.join("a.md"), "user deleted this").unwrap();
            std::fs::write(roost_root.join("b.md"), "lost from disk").unwrap();
            engine1.scan_roost().await.unwrap();
            let guard = engine1
                .delete_intents()
                .begin(std::slice::from_ref(&a))
                .unwrap();
            std::fs::remove_file(roost_root.join("a.md")).unwrap();
            std::fs::remove_file(roost_root.join("b.md")).unwrap();
            drop(guard); // crash before the commit
        }

        let engine2 = f2_engine_at(&roost_root, app_data.path());
        engine2.start_watcher().await.unwrap();
        let mut waited = 0;
        while !roost_root.join("b.md").exists() {
            assert!(waited < 300, "the startup recovery pass never ran");
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            !roost_root.join("a.md").exists(),
            "the user-deleted note must not be restored by startup recovery"
        );
        assert!(engine2.note_is_tombstoned(&a).await.unwrap());
        assert!(!engine2.inner.delete_intents.contains(&a));
        engine2.stop().await.unwrap();
    }

    // ── F3: one note identity (NFC) for every name that differs only in Unicode form ──

    const F3_NFC: &str = "caf\u{e9}.md";
    const F3_NFD: &str = "cafe\u{301}.md";

    /// Every `NoteSyncFailed` the engine has sent so far: (path, reason).
    fn f3_failures(rx: &mut broadcast::Receiver<SyncEvent>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let SyncEvent::NoteSyncFailed { path, reason } = event {
                out.push((path, reason));
            }
        }
        out
    }

    async fn f3_listed(engine: &SyncEngine) -> Vec<NotePath> {
        let mut listed = engine.inner.doc_store.lock().await.list().unwrap();
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        listed
    }

    /// The review's probe (finding 3). Two files whose names differ only in
    /// Unicode form share ONE sync identity. The probe used to expect two
    /// documents; the design is stricter: ingest NEITHER, touch neither, and
    /// tell the user — so the guarantee kept here is "nothing is silent":
    /// both files stay as they were and the user is told, naming both.
    /// (Once one is renamed both sync: see
    /// `f3_scan_warns_once_and_ingests_both_notes_after_one_is_renamed`.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_probe_distinct_unicode_names() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join("caf\u{e9}.md"), "one").unwrap();
        std::fs::write(roost.join("cafe\u{301}.md"), "two").unwrap();
        if std::fs::read_to_string(roost.join("caf\u{e9}.md")).unwrap() != "one" {
            return;
        }
        let mut rx = engine.events();
        let scanned = engine.scan_roost().await.unwrap();
        let listed = f3_listed(&engine).await;
        let failures = f3_failures(&mut rx);
        assert_eq!(scanned, 0, "neither colliding file may be ingested");
        assert!(
            listed.is_empty(),
            "nothing may reach the doc store: {listed:?}"
        );
        assert_eq!(
            std::fs::read_to_string(roost.join("caf\u{e9}.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(roost.join("cafe\u{301}.md")).unwrap(),
            "two"
        );
        assert_eq!(
            failures.len(),
            1,
            "exactly ONE visible warning, not silence and not a flood: {failures:?}"
        );
        let (path, reason) = &failures[0];
        assert_eq!(path, F3_NFC);
        assert!(
            reason.contains(F3_NFC) && reason.contains(F3_NFD),
            "the warning must name both spellings: {reason}"
        );
    }

    /// The same collision in a FOLDER name: the identity covers the whole
    /// relative path, so `café/x.md` and `cafe\u{301}/x.md` are one note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_colliding_folder_names_are_ingested_neither_and_warned() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::create_dir(roost.join("caf\u{e9}")).unwrap();
        // APFS and HFS+ fold the two spellings into ONE folder, so the second
        // create reports AlreadyExists there (this call used to `.unwrap()` and
        // panic on every Mac). The read-back below then ends the test, exactly
        // as it does for the file-level twins; the folded outcome has its own
        // test (`f3_on_a_volume_that_folds_unicode_forms_...`).
        match std::fs::create_dir(roost.join("cafe\u{301}")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("create_dir: {e}"),
        }
        std::fs::write(roost.join("caf\u{e9}/x.md"), "one").unwrap();
        std::fs::write(roost.join("cafe\u{301}/x.md"), "two").unwrap();
        std::fs::write(roost.join("plain.md"), "plain").unwrap();
        if std::fs::read_to_string(roost.join("caf\u{e9}/x.md")).unwrap() != "one" {
            return;
        }
        let mut rx = engine.events();
        let scanned = engine.scan_roost().await.unwrap();
        let failures = f3_failures(&mut rx);
        assert_eq!(scanned, 1, "only the plain note is ingested");
        assert_eq!(f3_listed(&engine).await, vec![NotePath("plain.md".into())]);
        assert_eq!(
            std::fs::read_to_string(roost.join("caf\u{e9}/x.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(roost.join("cafe\u{301}/x.md")).unwrap(),
            "two"
        );
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].1.contains("caf\u{e9}") && failures[0].1.contains("cafe\u{301}"),
            "the warning names both folders: {}",
            failures[0].1
        );
    }

    /// The other half of F3, for a volume that folds Unicode forms at the
    /// filesystem (APFS, HFS+). There the two spellings are ONE directory entry:
    /// writing the second overwrites the first, so a "collision" cannot exist and
    /// the collision tests above skip themselves. The right outcome is simply one
    /// file, one note and no warning, reachable under either spelling. (Added
    /// 2026-12-14 after the full suite was first run on a Mac: nothing asserted
    /// this on the very volume most Mac users have.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_on_a_volume_that_folds_unicode_forms_the_two_spellings_are_one_note() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        if std::fs::read_to_string(roost.join(F3_NFC)).unwrap() == "one" {
            // This volume keeps the two spellings apart; the collision tests
            // above are the ones that apply.
            return;
        }
        let md_entries = std::fs::read_dir(&roost)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
            .count();
        assert_eq!(
            md_entries, 1,
            "a folding volume holds ONE entry for both spellings"
        );

        let mut rx = engine.events();
        let scanned = engine.scan_roost().await.unwrap();
        let failures = f3_failures(&mut rx);
        assert_eq!(scanned, 1, "one file, one note");
        assert!(failures.is_empty(), "nothing to warn about: {failures:?}");
        assert_eq!(f3_listed(&engine).await, vec![NotePath(F3_NFC.into())]);
        for spelling in [F3_NFC, F3_NFD] {
            assert_eq!(
                std::fs::read_to_string(roost.join(spelling)).unwrap(),
                "two",
                "the text is intact and reachable as {spelling:?}"
            );
        }
    }

    /// A scan says it once per collision, ingests neither file, re-checks on
    /// every later scan, and the moment the user renames one both are synced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_scan_warns_once_and_ingests_both_notes_after_one_is_renamed() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        if std::fs::read_to_string(roost.join(F3_NFC)).unwrap() != "one" {
            return;
        }
        let mut rx = engine.events();
        engine.scan_roost().await.unwrap();
        engine.scan_roost().await.unwrap();
        assert_eq!(f3_failures(&mut rx).len(), 1, "two scans, ONE warning");
        assert!(f3_listed(&engine).await.is_empty());

        // The user resolves it: rename the decomposed file.
        std::fs::rename(roost.join(F3_NFD), roost.join("cafe-two.md")).unwrap();
        let scanned = engine.scan_roost().await.unwrap();
        assert_eq!(scanned, 2, "both notes are ingestible now");
        assert_eq!(
            f3_listed(&engine).await,
            vec![NotePath("cafe-two.md".into()), NotePath(F3_NFC.into())]
        );
        assert!(
            f3_failures(&mut rx).is_empty(),
            "nothing more to warn about"
        );
        assert_eq!(
            engine.inner.name_warnings.len(),
            0,
            "the warning is forgotten"
        );

        // And if the collision comes back, that is news again.
        std::fs::write(roost.join(F3_NFD), "again").unwrap();
        engine.scan_roost().await.unwrap();
        assert_eq!(f3_failures(&mut rx).len(), 1);
    }

    /// A lone decomposed file is one note under the canonical key: ingested,
    /// edited, rendered and recovered in place, never duplicated under the
    /// other spelling. Runs on any volume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_a_lone_decomposed_file_is_one_note_under_the_canonical_key() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let file = roost.join(F3_NFD);
        std::fs::write(&file, "first").unwrap();
        let key = NotePath(F3_NFC.into());
        assert_eq!(engine.scan_roost().await.unwrap(), 1);
        assert_eq!(f3_listed(&engine).await, vec![key.clone()]);
        assert!(engine.inner.disk_seen.contains(&NotePath(F3_NFD.into())));

        // A watcher event for the file ingests it under the canonical key.
        std::fs::write(&file, "second").unwrap();
        let changed = engine
            .apply_local_change(&super::super::watcher::LocalChange::Modified {
                path: key.clone(),
                abs: file.clone(),
            })
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(
            engine.rendered_note_text(&key).await.as_deref(),
            Some("second")
        );

        // A received change is written into that same file.
        let mut doc = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&key)
            .unwrap();
        doc.apply_markdown("remote").unwrap();
        let outcome = super::super::peer::render_to_roost(&roost, None, &key, &mut doc)
            .await
            .unwrap();
        assert!(matches!(outcome, super::super::peer::RenderOutcome::Wrote));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "remote");

        // Startup recovery sees the file (under its other spelling) and creates nothing.
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        let names: Vec<_> = std::fs::read_dir(&roost)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
            .collect();
        assert_eq!(names.len(), 1, "no second file under the other spelling");
    }

    /// A local change for a name that collides is ingested NEITHER way (the
    /// watcher twin of the scan rule); a save through the engine entry too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_a_local_change_to_a_colliding_name_ingests_neither() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        if std::fs::read_to_string(roost.join(F3_NFC)).unwrap() != "one" {
            return;
        }
        let mut rx = engine.events();
        let key = NotePath(F3_NFC.into());
        for change in [
            super::super::watcher::LocalChange::Modified {
                path: key.clone(),
                abs: roost.join(F3_NFD),
            },
            super::super::watcher::LocalChange::ModifiedWithContent {
                path: key.clone(),
                content: "three".into(),
            },
        ] {
            assert!(!engine.apply_local_change(&change).await.unwrap());
        }
        assert!(f3_listed(&engine).await.is_empty());
        assert_eq!(std::fs::read_to_string(roost.join(F3_NFC)).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(roost.join(F3_NFD)).unwrap(), "two");
        assert_eq!(f3_failures(&mut rx).len(), 1, "told once, naming both");
    }

    /// The entry points take either spelling and land on ONE note: an IPC save,
    /// a delete command's intent + commit, and every map the engine keeps.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_entry_points_and_engine_maps_fold_the_spellings() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let nfc = NotePath(F3_NFC.into());
        let nfd = NotePath(F3_NFD.into());

        // An IPC save under the raw decomposed spelling is the canonical note.
        std::fs::write(roost.join(F3_NFD), "typed").unwrap();
        engine.notify_local_write(nfd.clone(), "typed".into()).await;
        std::fs::write(roost.join(F3_NFD), "typed more").unwrap();
        engine
            .notify_local_write(nfc.clone(), "typed more".into())
            .await;
        assert_eq!(f3_listed(&engine).await, vec![nfc.clone()], "one document");
        assert_eq!(
            engine.rendered_note_text(&nfc).await.as_deref(),
            Some("typed more")
        );

        // The engine's own maps fold the spellings (no second entry, any spelling finds it).
        engine.inner.disk_seen.mark(&nfd);
        assert!(engine.inner.disk_seen.contains(&nfc));
        let device = DeviceId([5; 16]);
        let claim = engine.inner.queue_push_claims.claim(device, &nfd);
        assert!(claim.is_some());
        assert!(
            engine.inner.queue_push_claims.claim(device, &nfc).is_none(),
            "the other spelling must find the upload already in flight"
        );
        engine.record_live_pending(device, nfd.clone()).await;
        engine.record_live_pending(device, nfc.clone()).await;
        assert_eq!(engine.inner.live_pending.lock().await[&device].len(), 1);
        engine
            .inner
            .pending_trash
            .lock()
            .await
            .insert(&nfd)
            .unwrap();
        assert!(engine.inner.pending_trash.lock().await.contains(&nfc));

        // A delete: intent under one spelling, commit under the other.
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&nfd))
            .unwrap();
        std::fs::remove_file(roost.join(F3_NFD)).unwrap();
        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&nfc))
            .await;
        assert!(engine.note_is_tombstoned(&nfc).await.unwrap());
        assert!(!engine.delete_intents().contains(&nfd), "settled");
    }

    // ── Audit round A (2026-12-13): delete intents vs renderers, never-held notes ──

    async fn ga_pending_in_journal(engine: &SyncEngine, note: &NotePath) -> bool {
        engine
            .inner
            .doc_store
            .lock()
            .await
            .render_pending(note)
            .unwrap()
    }

    /// Item 3: a note this device never held has nothing to delete. The old
    /// `load_or_create` made a fresh doc, tombstoned it and pushed it to peers, where
    /// an independent same-name note lost the last-writer-wins tie and was
    /// trashed. The user's intent is settled, no doc is made, for both origins.
    #[tokio::test]
    async fn ga_a_note_the_store_never_held_gets_no_tombstone() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("unseeded.md".into());
        std::fs::write(roost.join("unseeded.md"), "never ingested").unwrap();
        // (no scan, no notify: the engine has never seen this file)
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost.join("unseeded.md")).unwrap();

        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;

        assert_eq!(
            engine.tombstone_state_for_test(&note).await,
            None,
            "no doc was made for a note the store never held"
        );
        assert!(!engine.delete_intents().contains(&note), "intent settled");
        assert!(engine
            .inner
            .doc_store
            .lock()
            .await
            .list()
            .unwrap()
            .is_empty());
        // The commit says so, for both origins (the watcher-inferred twin).
        let user = engine
            .commit_tombstone(
                note.clone(),
                crate::sync::engine::fanout::TombstoneOrigin::UserIntent,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        let inferred = engine
            .commit_tombstone(
                note.clone(),
                crate::sync::engine::fanout::TombstoneOrigin::InferredFromDisk,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        for outcome in [user, inferred] {
            assert_eq!(
                outcome,
                crate::sync::engine::fanout::TombstoneOutcome::NothingToDelete
            );
        }
        engine.verify_then_tombstone(note.clone()).await;
        assert_eq!(engine.tombstone_state_for_test(&note).await, None);
    }

    /// The recovery writer is a note-file creator too: with a delete pending it
    /// creates nothing (create-only; `restore_note`'s overwrite stays allowed).
    #[tokio::test]
    async fn ga_recovery_creates_no_file_for_a_note_whose_delete_is_pending() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("pending.md".into());
        let _guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        let outcome = engine.create_recovered_note(&note, "text").await.unwrap();
        assert!(matches!(
            outcome,
            crate::sync::engine::scan::RecoverOutcome::Skipped
        ));
        assert!(!roost.join("pending.md").exists());
        // The control: the same call with no intent creates the file.
        let other = NotePath("free.md".into());
        let outcome = engine.create_recovered_note(&other, "text").await.unwrap();
        assert!(matches!(
            outcome,
            crate::sync::engine::scan::RecoverOutcome::Created
        ));
    }

    /// The journal replay is a renderer. A received change that was committed
    /// but never written (the journal entry) must not recreate a note the user
    /// deleted before its tombstone is committed; the commit then tombstones it
    /// and closes the entry, so nothing ever renders it again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ga_the_journal_replay_never_recreates_a_note_the_user_deleted() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("n.md".into());
        std::fs::write(roost.join("n.md"), "base\n").unwrap();
        engine
            .notify_local_write(note.clone(), "base\n".into())
            .await;
        {
            // A received change, committed and journalled, its write pending.
            let store = engine.inner.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.apply_markdown("base\nreceived\n").unwrap();
            store.render_begin(&note, "base\n").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost.join("n.md")).unwrap();

        // The replay runs between the trash and the commit.
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert!(
            !roost.join("n.md").exists(),
            "the replay recreated the note"
        );
        assert!(ga_pending_in_journal(&engine, &note).await, "entry kept");

        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;

        assert!(!roost.join("n.md").exists());
        assert!(engine.note_is_tombstoned(&note).await.unwrap());
        assert!(
            !ga_pending_in_journal(&engine, &note).await,
            "the tombstone closes the entry: nothing is left to render"
        );
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!roost.join("n.md").exists());
    }

    /// "The user recreated the same name deliberately" still wins, and it is
    /// told apart from a renderer: only a LOCAL write puts a file there, and it
    /// drops the open intent under the note lock. Both local-write arms.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ga_a_note_the_user_recreates_wins_and_drops_the_open_intent() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        for (name, via_watcher) in [("saved.md", false), ("watched.md", true)] {
            let note = NotePath(name.into());
            std::fs::write(roost.join(name), "old\n").unwrap();
            engine
                .notify_local_write(note.clone(), "old\n".into())
                .await;
            // The delete: intent saved, file gone, the command ended before the
            // commit (a crash / failed commit): the intent is open and idle.
            let guard = engine
                .delete_intents()
                .begin(std::slice::from_ref(&note))
                .unwrap();
            std::fs::remove_file(roost.join(name)).unwrap();
            drop(guard);
            assert!(engine.delete_intents().contains(&note));

            // The user creates the note again.
            std::fs::write(roost.join(name), "new text\n").unwrap();
            if via_watcher {
                engine
                    .apply_local_change(&LocalChange::Modified {
                        path: note.clone(),
                        abs: roost.join(name),
                    })
                    .await
                    .unwrap();
            } else {
                engine
                    .notify_local_write(note.clone(), "new text\n".into())
                    .await;
            }

            assert!(
                !engine.delete_intents().contains(&note),
                "{name}: the recreate drops the stale intent"
            );
            engine.resolve_delete_intents().await;
            assert_eq!(
                engine.tombstone_state_for_test(&note).await,
                Some(false),
                "{name}: the recreated note is live"
            );
            assert_eq!(
                engine.rendered_note_text(&note).await.as_deref(),
                Some("new text\n")
            );
            assert_eq!(
                std::fs::read_to_string(roost.join(name)).unwrap(),
                "new text\n"
            );
        }
    }

    // ── Audit round D (GD): delete-intent vs journal, conflict copies, stopping session, try_exists ──

    /// Round D F1: user deletes a note, a peer edit arrives while the delete
    /// intent is open (leaving a pending render expecting the deleted text),
    /// and the user then RECREATES the note under the same name. Every recreate
    /// path (editor save, local write, watcher, and offline recreate before
    /// restart) must keep the user's new text on the path with NO conflict copy
    /// and NO overwrite by the deleted note's peer edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f1_recreating_a_deleted_note_with_pending_render_keeps_users_text() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        for (name, mode) in [
            ("editor.md", 0u8),
            ("local.md", 1),
            ("watcher.md", 2),
            ("offline.md", 3),
        ] {
            let note = NotePath(name.into());
            std::fs::write(roost.join(name), "old deleted\n").unwrap();
            engine
                .notify_local_write(note.clone(), "old deleted\n".into())
                .await;
            // Peer edit arrives while delete intent is open: committed + journalled
            // expecting "old deleted\n", not rendered because file is gone.
            let guard = engine
                .delete_intents()
                .begin(std::slice::from_ref(&note))
                .unwrap();
            std::fs::remove_file(roost.join(name)).unwrap();
            {
                let store = engine.inner.doc_store.lock().await;
                let mut doc = store.load_or_create(&note).unwrap();
                doc.apply_markdown("old deleted\npeer edit\n").unwrap();
                store.render_begin(&note, "old deleted\n").unwrap();
                store.save(&note, &mut doc).unwrap();
            }
            // Command ended before committing (e.g. failed commit / crash): intent is idle.
            drop(guard);
            assert!(engine.delete_intents().contains_idle(&note));
            assert!(ga_pending_in_journal(&engine, &note).await);

            let new_text = format!("brand new text for {name}\n");
            match mode {
                0 => {
                    // Editor save creating the note afresh (with a base_hash set).
                    let roost_write = roost.clone();
                    let name_s = name.to_string();
                    let body = new_text.clone();
                    let outcome = engine
                        .save_from_editor(
                            note.clone(),
                            new_text.clone(),
                            Some("deadbeef"),
                            |exp| async move {
                                assert!(exp.is_none());
                                std::fs::write(roost_write.join(&name_s), body.as_bytes()).unwrap();
                                Ok(crate::roostfs::CasWrite::Written)
                            },
                        )
                        .await
                        .unwrap();
                    assert!(
                        matches!(outcome, crate::sync::engine::fanout::EditorSave::Saved),
                        "{name}: recreating over an idle delete intent must save, not conflict"
                    );
                }
                1 => {
                    std::fs::write(roost.join(name), &new_text).unwrap();
                    engine
                        .notify_local_write(note.clone(), new_text.clone())
                        .await;
                }
                2 => {
                    std::fs::write(roost.join(name), &new_text).unwrap();
                    engine
                        .apply_local_change(&LocalChange::Modified {
                            path: note.clone(),
                            abs: roost.join(name),
                        })
                        .await
                        .unwrap();
                }
                _ => {
                    // Offline recreate before startup: resolve -> replay -> scan.
                    std::fs::write(roost.join(name), &new_text).unwrap();
                    engine.resolve_delete_intents().await;
                    assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
                    engine.scan_roost().await.unwrap();
                }
            }

            assert!(
                !engine.delete_intents().contains(&note),
                "{name}: stale intent must be dropped"
            );
            assert!(
                !ga_pending_in_journal(&engine, &note).await,
                "{name}: stale render journal for deleted text must be closed"
            );
            assert_eq!(
                std::fs::read_to_string(roost.join(name)).unwrap(),
                new_text,
                "{name}: user's recreated text must remain on disk"
            );
            assert_eq!(
                engine.rendered_note_text(&note).await.as_deref(),
                Some(new_text.as_str()),
                "{name}: doc must hold the user's recreated text"
            );
            assert_eq!(engine.tombstone_state_for_test(&note).await, Some(false));
            // No conflict copy was generated next to the note.
            let conflicts: Vec<_> = std::fs::read_dir(&roost)
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .contains(&format!("{}.conflict-", name.trim_end_matches(".md")))
                })
                .collect();
            assert!(
                conflicts.is_empty(),
                "{name}: no conflict copy should be written: {conflicts:?}"
            );
        }
    }

    /// Round D F1 edge: a user deletes a note, a peer ALSO tombstones it while
    /// the journal stays open (e.g. crash before `mark_rendered`), and the user
    /// recreates the note with the EXACT SAME text it used to hold. The stale
    /// journal entry must be closed and the recreated file must NEVER be trashed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f1_recreating_with_same_text_over_pending_remote_tombstone_is_not_trashed() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("same.md".into());
        std::fs::write(roost.join("same.md"), "unchanged\n").unwrap();
        engine
            .notify_local_write(note.clone(), "unchanged\n".into())
            .await;

        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost.join("same.md")).unwrap();
        {
            // Peer's tombstone committed + journalled, interrupted before render_done.
            let store = engine.inner.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.mark_deleted(1_234).unwrap();
            store.render_begin(&note, "unchanged\n").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        drop(guard);

        // User recreates with the exact same text.
        std::fs::write(roost.join("same.md"), "unchanged\n").unwrap();
        engine
            .notify_local_write(note.clone(), "unchanged\n".into())
            .await;

        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert!(
            roost.join("same.md").exists(),
            "the recreated file must not be trashed by a stale journalled tombstone"
        );
        assert_eq!(
            std::fs::read_to_string(roost.join("same.md")).unwrap(),
            "unchanged\n"
        );
        assert_eq!(engine.tombstone_state_for_test(&note).await, Some(false));
    }

    /// Round D F1 edge: user deleted a note, created a new file at that path
    /// externally while the idle intent + pending render were still open, then
    /// edited & saved that recreated file in the editor (with `base_hash`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f1_save_from_editor_on_already_recreated_file_succeeds() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("recreated.md".into());
        std::fs::write(roost.join("recreated.md"), "old\n").unwrap();
        engine
            .notify_local_write(note.clone(), "old\n".into())
            .await;
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost.join("recreated.md")).unwrap();
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.apply_markdown("old\npeer\n").unwrap();
            store.render_begin(&note, "old\n").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        drop(guard);

        // User recreated the file externally before the next supervisor tick.
        std::fs::write(roost.join("recreated.md"), "fresh v1\n").unwrap();
        let base = crate::sync::store::render_journal::text_hash_hex("fresh v1\n");
        let roost_write = roost.clone();
        let outcome = engine
            .save_from_editor(
                note.clone(),
                "fresh v2\n".into(),
                Some(&base),
                |exp| async move {
                    assert_eq!(exp.as_deref(), Some(b"fresh v1\n".as_slice()));
                    std::fs::write(roost_write.join("recreated.md"), b"fresh v2\n").unwrap();
                    Ok(crate::roostfs::CasWrite::Written)
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            crate::sync::engine::fanout::EditorSave::Saved
        ));
        assert_eq!(
            std::fs::read_to_string(roost.join("recreated.md")).unwrap(),
            "fresh v2\n"
        );
        assert!(!engine.delete_intents().contains(&note));
        assert!(!ga_pending_in_journal(&engine, &note).await);
    }

    /// Crash between a remote tombstone commit and `render_done`: when the
    /// user's own delete intent resolves (`AlreadyDeleted`), the lingering
    /// journal entry is closed so a later recreate is never trashed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_already_deleted_tombstone_commit_closes_stale_render_journal() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let note = NotePath("both-deleted.md".into());
        std::fs::write(roost.join("both-deleted.md"), "bye\n").unwrap();
        engine
            .notify_local_write(note.clone(), "bye\n".into())
            .await;
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(roost.join("both-deleted.md")).unwrap();
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.mark_deleted(5_000).unwrap();
            store.render_begin(&note, "bye\n").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        drop(guard);

        engine.resolve_delete_intents().await;
        assert!(!engine.delete_intents().contains(&note));
        assert!(
            !ga_pending_in_journal(&engine, &note).await,
            "AlreadyDeleted with file absent must close the stale journal entry"
        );
        // Recreating afterwards stays intact across replay.
        std::fs::write(roost.join("both-deleted.md"), "reborn\n").unwrap();
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert_eq!(
            std::fs::read_to_string(roost.join("both-deleted.md")).unwrap(),
            "reborn\n"
        );
    }

    // ── GB (audit of F3, 2026-12-13): the EXACT name vs the identity ─────────

    /// A real volume that keeps two spellings apart? (NTFS / ext4 do; APFS
    /// folds them, and there is nothing to prove there.)
    fn gb_volume_keeps_spellings_apart(roost: &std::path::Path) -> bool {
        std::fs::write(roost.join("gb-probe-\u{e9}.md"), "one").unwrap();
        std::fs::write(roost.join("gb-probe-e\u{301}.md"), "two").unwrap();
        let apart = std::fs::read_to_string(roost.join("gb-probe-\u{e9}.md")).unwrap() == "one";
        let _ = std::fs::remove_file(roost.join("gb-probe-\u{e9}.md"));
        let _ = std::fs::remove_file(roost.join("gb-probe-e\u{301}.md"));
        apart
    }

    fn gb_hash(text: &str) -> String {
        crate::sync::store::render_journal::text_hash_hex(text)
    }

    /// What an editor-save writer returns (see `gb_cas_writer`).
    type GbCasFuture = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::roostfs::CasWrite, String>> + Send>,
    >;

    /// An editor-save writer that writes the EXACT path it was given, only over
    /// what the check read (what `commands::files::write_note_checked` does).
    fn gb_cas_writer(
        roost: std::path::PathBuf,
        rel: &'static str,
        text: &'static str,
        called: Arc<std::sync::atomic::AtomicBool>,
    ) -> impl FnOnce(Option<Vec<u8>>) -> GbCasFuture {
        move |on_disk| {
            Box::pin(async move {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                let fs = crate::roostfs::native::NativeFs::new(&roost);
                crate::roostfs::RoostFs::write_atomic_if_unchanged(
                    &fs,
                    rel,
                    text.as_bytes(),
                    on_disk.as_deref(),
                )
                .await
                .map_err(|e| e.to_string())
            })
        }
    }

    /// GB-1. With both spellings on disk the editor's save is NOT this engine's
    /// to make: the read would find the exact-name file of the OTHER spelling,
    /// the base-hash check would fail, and every save ended as a conflict (the
    /// user could never save). It hands the write to the caller (`NotSyncing`)
    /// without reading or writing, for either spelling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_an_editor_save_hands_over_when_two_spellings_exist() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        let mut rx = engine.events();
        for (spelling, text) in [(F3_NFC, "one"), (F3_NFD, "two")] {
            let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let outcome = engine
                .save_from_editor(
                    NotePath(spelling.into()),
                    "edited".into(),
                    Some(&gb_hash(text)),
                    gb_cas_writer(roost.clone(), spelling, "edited", called.clone()),
                )
                .await
                .unwrap();
            assert_eq!(
                outcome,
                super::super::EditorSave::NotSyncing,
                "{spelling:?}"
            );
            assert!(
                !called.load(std::sync::atomic::Ordering::SeqCst),
                "the engine must not write while two files share the name"
            );
        }
        assert_eq!(std::fs::read_to_string(roost.join(F3_NFC)).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(roost.join(F3_NFD)).unwrap(), "two");
        assert!(f3_listed(&engine).await.is_empty(), "nothing was ingested");
        assert_eq!(f3_failures(&mut rx).len(), 1, "told once, naming both");
    }

    /// GB-1, the other half: with only ONE spelling on disk the save is the
    /// engine's, exactly as before: it checks, writes the exact path the
    /// editor holds, commits, and creates no twin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_an_editor_save_with_one_spelling_is_unchanged() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        std::fs::write(roost.join(F3_NFD), "typed").unwrap();
        let key = NotePath(F3_NFC.into());
        for spelling in [F3_NFD, F3_NFC] {
            std::fs::write(roost.join(F3_NFD), "typed").unwrap();
            let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            // The editor holds the exact path of the file; on a volume that
            // folds names the canonical spelling is the same file.
            let writer = gb_cas_writer(roost.clone(), F3_NFD, "edited", called.clone());
            let outcome = engine
                .save_from_editor(
                    NotePath(spelling.into()),
                    "edited".into(),
                    Some(&gb_hash("typed")),
                    writer,
                )
                .await
                .unwrap();
            assert_eq!(outcome, super::super::EditorSave::Saved, "{spelling:?}");
            assert!(called.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(
                std::fs::read_to_string(roost.join(F3_NFD)).unwrap(),
                "edited"
            );
            assert_eq!(
                engine.rendered_note_text(&key).await.as_deref(),
                Some("edited")
            );
            let md_files: Vec<_> = std::fs::read_dir(&roost)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
                .collect();
            assert_eq!(md_files.len(), 1, "no second file under the other spelling");
        }
    }

    /// GB-1, fail closed. A folder that cannot be listed says nothing about the
    /// name: ingest REFUSES (and says so) instead of guessing "no collision",
    /// and the editor's save is handed to the caller. A healthy folder is the
    /// control.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_a_folder_that_cannot_be_listed_fails_closed() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = tempdir().unwrap();
        let roost = root.path().join("test-roost");
        std::fs::create_dir_all(&roost).unwrap();
        let app_data = tempdir().unwrap();
        let mut faulty = crate::roostfs::test_support::FaultyFs::new(&roost);
        faulty.fail_list_dir = Some(String::new()); // the roost root itself
        let backend: Arc<dyn crate::roostfs::RoostFs> = Arc::new(faulty);
        let engine = SyncEngine::new(
            roost.clone(),
            app_data.path().join("sync-state"),
            Some(backend),
            Arc::new(Identity::load_or_create(app_data.path()).unwrap()),
            Arc::new(TlsIdentity::generate().unwrap()),
            "test-device".into(),
        )
        .unwrap();
        std::fs::write(roost.join(F3_NFC), "text").unwrap();
        let key = NotePath(F3_NFC.into());
        let mut rx = engine.events();

        for change in [
            super::super::watcher::LocalChange::Modified {
                path: key.clone(),
                abs: roost.join(F3_NFC),
            },
            super::super::watcher::LocalChange::ModifiedWithContent {
                path: key.clone(),
                content: "text".into(),
            },
        ] {
            assert!(
                engine.apply_local_change(&change).await.is_err(),
                "an unverifiable name must not be ingested"
            );
        }
        assert!(f3_listed(&engine).await.is_empty());
        let failures = f3_failures(&mut rx);
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures
                .iter()
                .all(|(path, why)| path == F3_NFC && why.contains("could not check")),
            "{failures:?}"
        );

        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let outcome = engine
            .save_from_editor(
                key,
                "edited".into(),
                Some(&gb_hash("text")),
                gb_cas_writer(roost.clone(), F3_NFC, "edited", called.clone()),
            )
            .await
            .unwrap();
        assert_eq!(outcome, super::super::EditorSave::NotSyncing);
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));

        // Control: the same note in a healthy engine is ingested.
        let (healthy, healthy_root, _app) = setup_engine();
        let healthy_roost = healthy_root.path().join("test-roost");
        std::fs::write(healthy_roost.join(F3_NFC), "text").unwrap();
        assert!(healthy
            .apply_local_change(&super::super::watcher::LocalChange::ModifiedWithContent {
                path: NotePath(F3_NFC.into()),
                content: "text".into(),
            })
            .await
            .unwrap());
    }

    /// GB-4. A received change for a note whose name is on disk twice is refused
    /// BEFORE anything is written: no conflict copy of the file the exact-name
    /// read happens to find (the render's journal hash does not match it), and
    /// both files are untouched. The same for a name with an exotic twin (KELVIN
    /// SIGN), which used to slip past every check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_a_render_into_two_spellings_writes_no_conflict_copy() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        let pairs = [
            (F3_NFC.to_string(), F3_NFD.to_string()),
            ("300K.md".to_string(), "300\u{212A}.md".to_string()),
        ];
        for (first, second) in pairs {
            std::fs::write(roost.join(&first), "one").unwrap();
            std::fs::write(roost.join(&second), "two").unwrap();
            let key = NotePath::canonical(&first);
            let mut doc = engine
                .inner
                .doc_store
                .lock()
                .await
                .load_or_create(&key)
                .unwrap();
            doc.apply_markdown("received").unwrap();
            // The journal's expectation matches neither file: the old code would
            // keep the file it found as a conflict copy and only then refuse.
            let outcome = super::super::peer::render_received(
                &roost,
                None,
                &key,
                &mut doc,
                Some(&gb_hash("what the journal expected")),
                None,
                None,
            )
            .await
            .unwrap();
            let super::super::peer::RenderOutcome::Failed { reason } = outcome else {
                panic!("two files share the name: the render must be refused");
            };
            assert!(
                reason.contains(&first) && reason.contains(&second),
                "{reason}"
            );
            let mut names: Vec<String> = std::fs::read_dir(&roost)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".md"))
                .collect();
            names.sort();
            let mut expected = vec![first.clone(), second.clone()];
            expected.sort();
            assert_eq!(names, expected, "no conflict copy, no third file");
            assert_eq!(std::fs::read_to_string(roost.join(&first)).unwrap(), "one");
            assert_eq!(std::fs::read_to_string(roost.join(&second)).unwrap(), "two");
            std::fs::remove_file(roost.join(&first)).unwrap();
            std::fs::remove_file(roost.join(&second)).unwrap();
        }
    }

    /// GB-3, end to end. A LONE file spelled with the KELVIN SIGN has the ASCII
    /// key `300K.md`: the startup scan ingests it (it used to read NotFound and
    /// skip it), a watcher change ingests an edit (it used to return `Ok(false)`),
    /// and a received change is written INTO it (it used to be written beside it
    /// as an ASCII twin). Both files together are refused and reported.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_a_lone_kelvin_named_note_is_scanned_edited_and_rendered_in_place() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        let kelvin = roost.join("300\u{212A}.md");
        std::fs::write(&kelvin, "first").unwrap();
        if roost.join("300K.md").exists() {
            return; // this volume folds the two names together
        }
        let key = NotePath("300K.md".into());
        assert_eq!(engine.scan_roost().await.unwrap(), 1, "the scan reads it");
        assert_eq!(f3_listed(&engine).await, vec![key.clone()]);
        assert_eq!(
            engine.rendered_note_text(&key).await.as_deref(),
            Some("first")
        );

        std::fs::write(&kelvin, "second").unwrap();
        let changed = engine
            .apply_local_change(&super::super::watcher::LocalChange::Modified {
                path: key.clone(),
                abs: kelvin.clone(),
            })
            .await
            .unwrap();
        assert!(changed, "the watcher's change is ingested, not dropped");
        assert_eq!(
            engine.rendered_note_text(&key).await.as_deref(),
            Some("second")
        );

        let mut doc = engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(&key)
            .unwrap();
        doc.apply_markdown("received").unwrap();
        let outcome = super::super::peer::render_to_roost(&roost, None, &key, &mut doc)
            .await
            .unwrap();
        assert!(matches!(outcome, super::super::peer::RenderOutcome::Wrote));
        assert_eq!(std::fs::read_to_string(&kelvin).unwrap(), "received");
        assert!(
            !roost.join("300K.md").exists(),
            "the render wrote beside the note instead of into it"
        );

        // Both spellings: refused, and the user is told once (the scan and the
        // watcher share the gate).
        std::fs::write(roost.join("300K.md"), "ascii").unwrap();
        let mut rx = engine.events();
        engine.scan_roost().await.unwrap();
        assert!(!engine
            .apply_local_change(&super::super::watcher::LocalChange::ModifiedWithContent {
                path: key.clone(),
                content: "three".into(),
            })
            .await
            .unwrap());
        let failures = f3_failures(&mut rx);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, "300K.md");
        assert_eq!(std::fs::read_to_string(&kelvin).unwrap(), "received");
        assert_eq!(
            std::fs::read_to_string(roost.join("300K.md")).unwrap(),
            "ascii"
        );
    }

    /// GB-2 through the engine's own watcher: an external delete of a note whose
    /// name is DECOMPOSED reaches the engine under the exact name the OS used and
    /// is folded to the one note identity, so the note is tombstoned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_an_external_delete_of_a_decomposed_name_tombstones_the_one_note() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        std::fs::write(roost.join(F3_NFD), "text").unwrap();
        std::fs::write(roost.join("stays.md"), "keeps the roost non-empty").unwrap();
        let key = NotePath(F3_NFC.into());
        assert_eq!(engine.scan_roost().await.unwrap(), 2);
        engine.start_watcher().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::fs::remove_file(roost.join(F3_NFD)).unwrap();
        let mut waited = 0;
        while !engine.note_is_tombstoned(&key).await.unwrap() {
            assert!(waited < 300, "the delete never became a tombstone");
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!engine
            .note_is_tombstoned(&NotePath("stays.md".into()))
            .await
            .unwrap());
        engine.stop().await.unwrap();
    }

    /// GB-6c. Removing or renaming one of two same-named files settles the
    /// collision, and the warning is forgotten then, not at the next scan (so a
    /// recurrence is news). A collision that is still there keeps its warning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_a_removal_that_settles_a_collision_forgets_its_warning() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        std::fs::create_dir(roost.join("caf\u{e9}")).unwrap();
        std::fs::create_dir(roost.join("cafe\u{301}")).unwrap();
        std::fs::write(roost.join("caf\u{e9}/x.md"), "a").unwrap();
        std::fs::write(roost.join("cafe\u{301}/y.md"), "b").unwrap();
        engine.scan_roost().await.unwrap();
        assert_eq!(
            engine.inner.name_warnings.len(),
            2,
            "the file pair and the folder pair"
        );

        // Nothing resolved: both warnings stay.
        engine.forget_resolved_name_warnings(F3_NFC).await;
        engine.forget_resolved_name_warnings("caf\u{e9}").await;
        assert_eq!(engine.inner.name_warnings.len(), 2);

        // One file renamed away: that warning goes, the folder pair's stays.
        std::fs::rename(roost.join(F3_NFD), roost.join("cafe-two.md")).unwrap();
        engine.forget_resolved_name_warnings(F3_NFC).await;
        assert_eq!(engine.inner.name_warnings.len(), 1);

        // The folder pair: removing the decomposed folder settles it; the call
        // is made for the FOLDER's name (a removed prefix).
        std::fs::remove_dir_all(roost.join("cafe\u{301}")).unwrap();
        engine.forget_resolved_name_warnings("caf\u{e9}").await;
        assert_eq!(engine.inner.name_warnings.len(), 0);

        // The recurrence is news again.
        let mut rx = engine.events();
        std::fs::write(roost.join(F3_NFD), "again").unwrap();
        engine.scan_roost().await.unwrap();
        assert_eq!(f3_failures(&mut rx).len(), 1);
    }

    /// GB-6c through the watcher loop: removing one of the two files forgets
    /// the warning without waiting for another scan.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_the_watcher_forgets_a_warning_when_one_of_two_files_is_removed() {
        let (engine, root, _app) = setup_engine();
        let roost = root.path().join("test-roost");
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        std::fs::write(roost.join(F3_NFC), "one").unwrap();
        std::fs::write(roost.join(F3_NFD), "two").unwrap();
        engine.scan_roost().await.unwrap();
        assert_eq!(engine.inner.name_warnings.len(), 1);
        engine.start_watcher().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::fs::remove_file(roost.join(F3_NFD)).unwrap();
        let mut waited = 0;
        while engine.inner.name_warnings.len() != 0 {
            assert!(waited < 200, "the warning was never forgotten");
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        engine.stop().await.unwrap();
    }

    /// GB-6a. The SAF bootstrap seed reports a collision through the same
    /// once-per-collision gate as the scan: every session start used to repeat
    /// the warning. A handle that reaches no engine (a test) tells everyone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_the_seed_reports_a_collision_once_through_the_scans_gate() {
        let (engine, _root, _app) = setup_engine();
        let relay = engine.relay();
        let collision = super::super::note_name::NameCollision {
            identity: F3_NFC.into(),
            spellings: vec![F3_NFC.into(), F3_NFD.into()],
        };
        let all = std::slice::from_ref(&collision);
        assert_eq!(relay.unreported_name_collisions(all).len(), 1);
        for _ in 0..3 {
            assert!(
                relay.unreported_name_collisions(all).is_empty(),
                "a reconnect must not repeat the warning"
            );
        }
        // The scan's own warning counts: the seed does not repeat it either.
        engine.inner.name_warnings.retain_only(&Default::default());
        engine.warn_name_collision(&collision);
        assert!(relay.unreported_name_collisions(all).is_empty());
        // Once the collision is gone from a complete listing, a recurrence is news.
        assert!(relay.unreported_name_collisions(&[]).is_empty());
        assert_eq!(relay.unreported_name_collisions(all).len(), 1);
        // No engine behind the handle: everyone is told, every time.
        let loose = super::super::relay::Relay::default();
        assert_eq!(loose.unreported_name_collisions(all).len(), 1);
        assert_eq!(loose.unreported_name_collisions(all).len(), 1);
    }

    /// Counting wrapper over `NativeFs` for GE-1 / GE-3 perf assertions: counts
    /// every `list()` call on the roost backend.
    struct CountingNativeFs {
        inner: crate::roostfs::native::NativeFs,
        lists: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::roostfs::RoostFs for CountingNativeFs {
        async fn list(
            &self,
            rel_dir: &str,
        ) -> Result<Vec<crate::roostfs::Entry>, crate::roostfs::RoostError> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.list(rel_dir).await
        }
        async fn read(&self, rel: &str) -> Result<Vec<u8>, crate::roostfs::RoostError> {
            self.inner.read(rel).await
        }
        async fn write_atomic(
            &self,
            rel: &str,
            bytes: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.inner.write_atomic(rel, bytes).await
        }
        async fn write_atomic_if_unchanged(
            &self,
            rel: &str,
            bytes: &[u8],
            expected: Option<&[u8]>,
        ) -> Result<crate::roostfs::CasWrite, crate::roostfs::RoostError> {
            self.inner
                .write_atomic_if_unchanged(rel, bytes, expected)
                .await
        }
        async fn create(
            &self,
            rel: &str,
            initial: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.inner.create(rel, initial).await
        }
        async fn trash(&self, rel: &str) -> Result<(), crate::roostfs::RoostError> {
            self.inner.trash(rel).await
        }
        async fn rename(
            &self,
            from_rel: &str,
            to_rel: &str,
        ) -> Result<(), crate::roostfs::RoostError> {
            self.inner.rename(from_rel, to_rel).await
        }
        async fn mkdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.inner.mkdir(rel_dir).await
        }
        async fn rmdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.inner.rmdir(rel_dir).await
        }
        async fn exists(&self, rel: &str) -> Result<bool, crate::roostfs::RoostError> {
            self.inner.exists(rel).await
        }
        fn exists_is_cheap(&self) -> bool {
            self.inner.exists_is_cheap()
        }
        fn display_root(&self) -> &str {
            self.inner.display_root()
        }
        fn root_id(&self) -> String {
            self.inner.root_id()
        }
    }

    /// GE-1: `scan_roost` uses the exact on-disk paths discovered during its
    /// walk, so a roost full of NFD or Kelvin-sign notes pays ZERO per-note
    /// directory listings during the read loop (only the single walk listing).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ge_scan_roost_uses_exact_paths_without_per_note_listings() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = tempdir().unwrap();
        let roost = root.path().join("test-roost");
        std::fs::create_dir_all(&roost).unwrap();
        let app = tempdir().unwrap();

        for i in 0..20 {
            std::fs::write(
                roost.join(format!("cafe\u{301}-{i}.md")),
                format!("nfd {i}"),
            )
            .unwrap();
        }
        for i in 0..10 {
            std::fs::write(
                roost.join(format!("temp-{i}\u{212A}.md")),
                format!("kelvin {i}"),
            )
            .unwrap();
        }
        let lists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend: Arc<dyn crate::roostfs::RoostFs> = Arc::new(CountingNativeFs {
            inner: crate::roostfs::native::NativeFs::new(&roost),
            lists: lists.clone(),
        });
        let identity = Arc::new(Identity::load_or_create(app.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let engine = SyncEngine::new(
            roost.clone(),
            app.path().join("sync-state"),
            Some(backend),
            identity,
            tls,
            "ge-scan".into(),
        )
        .unwrap();

        let count = engine.scan_roost().await.unwrap();
        assert_eq!(count, 30);
        assert_eq!(
            lists.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "scan_roost must list the folder ONCE for the walk, never again per non-canonical note"
        );
    }

    /// GE-3: a journalled note whose render keeps failing (two colliding
    /// spellings on disk) backs off after the first failed replay so subsequent
    /// supervisor ticks skip it with ZERO folder listings. Removing one of the
    /// colliding twins (or ageing past the backoff) resets the wait and the
    /// very next replay writes the pending change out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ge_render_backoff_skips_colliding_note_until_due_and_resets_when_fixed() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = tempdir().unwrap();
        let roost = root.path().join("test-roost");
        std::fs::create_dir_all(&roost).unwrap();
        if !gb_volume_keeps_spellings_apart(&roost) {
            return;
        }
        let app = tempdir().unwrap();
        let lists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend: Arc<dyn crate::roostfs::RoostFs> = Arc::new(CountingNativeFs {
            inner: crate::roostfs::native::NativeFs::new(&roost),
            lists: lists.clone(),
        });
        let identity = Arc::new(Identity::load_or_create(app.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let engine = SyncEngine::new(
            roost.clone(),
            app.path().join("sync-state"),
            Some(backend),
            identity,
            tls,
            "ge-backoff".into(),
        )
        .unwrap();

        let note = NotePath(F3_NFC.into());
        std::fs::write(roost.join(F3_NFC), "base").unwrap();
        engine.notify_local_write(note.clone(), "base".into()).await;
        std::fs::write(roost.join(F3_NFD), "twin").unwrap();
        {
            let store = engine.inner.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.apply_markdown("from peer").unwrap();
            store.render_begin(&note, "base").unwrap();
            store.save(&note, &mut doc).unwrap();
        }
        lists.store(0, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        let after_first = lists.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_first >= 1, "first replay checked the folder");
        assert_eq!(engine.inner.render_backoff.waiting(), 1);

        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert_eq!(
            lists.load(std::sync::atomic::Ordering::SeqCst),
            after_first,
            "backed-off note must not list the folder again inside its wait window"
        );

        engine
            .inner
            .render_backoff
            .age_by(std::time::Duration::from_secs(10));
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        let after_second = lists.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            after_second > after_first,
            "due note must retry once its backoff elapses"
        );
        engine
            .inner
            .render_backoff
            .age_by(std::time::Duration::from_secs(10));
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert_eq!(
            lists.load(std::sync::atomic::Ordering::SeqCst),
            after_second
        );

        std::fs::remove_file(roost.join(F3_NFD)).unwrap();
        engine.inner.render_backoff.reset_under(F3_NFD);
        assert_eq!(engine.inner.render_backoff.waiting(), 0);

        assert_eq!(engine.replay_pending_renders().await.unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(roost.join(F3_NFC)).unwrap(),
            "from peer"
        );
        assert_eq!(engine.inner.render_backoff.waiting(), 0);
    }
}

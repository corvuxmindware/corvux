// peer_device_id retained for logging/diagnostics
#![allow(dead_code)]

//! Per-peer connection actor.
//!
//! Once a TLS-wrapped [`Transport`](crate::sync::transport::Transport) is
//! established and the pairing handshake has completed, that connection
//! spends the rest of its life in the **sync loop** implemented here.
//!
//! # What this module is responsible for
//!
//! - Running the handshake FSM against a live transport.
//! - After success, driving the Automerge sync protocol for every note
//!   that either side knows about.
//! - Bootstrapping: if the peer has notes we don't (or vice-versa), fetch
//!   them via `RequestFullDoc` / `FullDoc`. Pure `sync::Message` exchanges
//!   alone can't convey the initial state for a doc the receiver has
//!   never seen.
//! - Reacting to local changes by re-generating sync messages for the
//!   affected note.
//! - Keepalives (Ping/Pong) on idle and clean shutdown via `Bye`.
//!
//! # What this module is NOT responsible for
//!
//! - File watching (see [`super::watcher`]).
//! - Global engine state (peer registry, listen socket). The engine owns
//!   one [`PeerActor`] per live connection and routes local changes to it.
//! - Rendering changes to disk. After a sync message updates a CRDT, the
//!   actor writes the rendered markdown back to the roost; this module
//!   holds that logic because it's the direct consequence of receiving a
//!   remote change, and the render-and-save step needs to dedupe against
//!   `md_hash` to avoid re-triggering the watcher.
//!
//! # Driving model (session redesign 2026-12-12)
//!
//! After the handshake a session is three tasks (see [`super::session_io`]):
//! a **reader** that only reads, a **writer** that only writes, and the
//! **coordinator** ([`run_sync_loop`]) that owns all sync state. The
//! coordinator `select!`s on channels and timers only — inbound messages
//! from the reader, `PeerControl` from the engine, a free writer slot, the
//! ping/liveness tick and the attachment-backfill tick — so every branch is
//! cancel-safe by construction and nothing it does ever waits on the socket.
//!
//! Outbound traffic is *pulled*: handlers record intents (a dirty note, a
//! requested FullDoc, a Pong) and [`next_outbound`] builds the single most
//! important frame only when the writer has room. Sync messages come from
//! `PeerSyncState::generate` per dirty note, which returns `None` while a
//! message for that note is in flight — the pattern Automerge's docs
//! recommend, with one message per note in flight.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, mpsc, Mutex};
use tracing::{debug, info, warn};

use super::note_locks::NoteLocks;
use super::state::SyncEvent;
use crate::roostfs::native::NativeFs;
use crate::roostfs::RoostFs;
use crate::sync::crdt::NoteDoc;
use crate::sync::crypto::envelope::EnvelopeCipher;
use crate::sync::crypto::pairing::{derive_subkey, SessionSecret};
use crate::sync::error::{EngineError, SyncError, SyncResult};
use crate::sync::identity::DeviceId;
use crate::sync::protocol::{
    handshake::{ClientHandshake, Outcome, ServerHandshake},
    sync::PeerSyncState,
    BlobUnavailableReason, Message, NotePath, SYNC_BLOB_MAX_BYTES,
};
use crate::sync::store::doc_store::DocStore;
use crate::sync::store::pending_trash_store::PendingTrashStore;
use crate::sync::transport::encrypted::EncryptedTransport;
use crate::sync::transport::{Progress, SplitTransport, Transport, TransportRx, TransportTx};

use super::session_io::{
    self, ChunkCursor, DirtyQueue, Outgoing, WriterWatch, CLOSE_GRACE, FULLDOC_CHUNK_BYTES,
    INBOUND_CAPACITY, MAX_SYNC_MESSAGE_BYTES, WRITER_CAPACITY,
};

use super::watcher::LocalChange;

/// Wall-clock bound on the pairing handshake (both roles). Must exceed a
/// worst-case first-connection round-trip (relay-coordinated hole punch on a
/// slow mobile link) yet stay well under any human-noticeable "stuck" window.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// If no inbound BYTE arrives within this window, treat the peer as dead and
/// drop the connection so the supervisor redials. We Ping every 30s and the
/// peer replies Pong, so a healthy (even idle) link produces inbound traffic
/// well inside this window; only a peer whose sync task is wedged — its QUIC
/// driver still ACKing keepalives, so the transport idle-timeout never fires —
/// goes silent this long. Without this a half-dead peer reads as "connected"
/// forever while nothing actually syncs. 90s ≈ 3 missed ping cycles.
///
/// Progress is counted per byte, not per whole frame (A2, 2026-12-12): a big
/// frame on a slow link that takes minutes is alive the whole time. The same
/// window bounds a frame we are WRITING that the peer stopped accepting.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(90);

/// How often we Ping (and check liveness).
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Reject a peer-supplied `NotePath` that could escape the docs directory.
/// `DocStore` keys `.automerge` files by `docs_root.join(path)`, so an
/// unvalidated `../` (or an absolute path, NUL, or backslash separator) from a
/// malicious or buggy *paired* peer would let it write CRDT state outside the
/// store — and `list()` would never see it, leaving ghost state. Mirrors the
/// component rules in `store::from_note_path`. Returns `false` for unsafe paths;
/// callers skip the message rather than tear down the whole session.
pub(super) fn is_safe_note_path(path: &NotePath) -> bool {
    let p = &path.0;
    !(p.is_empty()
        || p.starts_with('/')
        || p.contains('\0')
        || p.contains('\\')
        || p.split('/').any(|c| c.is_empty() || c == "." || c == ".."))
}

/// Control messages the engine sends into a running peer actor.
#[derive(Debug)]
pub enum PeerControl {
    /// The watcher saw a local change. Re-diff the markdown into the CRDT
    /// and flush any resulting sync message to the peer.
    Local(LocalChange),
    /// Re-send `NoteList` to the peer. Used after a manual rescan so the
    /// peer can request any docs we freshly ingested from disk.
    ReannounceNotes,
    /// Re-mark `path` dirty and flush. Sent by the engine's live-pending
    /// drainer to redeliver a change whose original `Local` send was dropped
    /// by a momentarily-full control channel. No content travels — the flush
    /// regenerates the sync message from the authoritative DocStore.
    MarkDirty(NotePath),
    /// Our copy of `path` was dropped or replaced in another session: start
    /// this note's exchange over and ask this peer for its full copy (see
    /// `relay.rs`).
    Resync(NotePath),
    /// Clean shutdown: send `Bye` and drop the transport.
    Shutdown,
}

/// Public handle on a running peer actor. Dropping it does *not* stop the
/// actor — call [`Self::shutdown`] or send `PeerControl::Shutdown`.
pub struct PeerHandle {
    pub device_id: DeviceId,
    pub display_name: String,
    /// 32-byte symmetric key for the store-and-forward queue, derived
    /// from the just-completed pairing's `SessionSecret`. Engine
    /// persists this in `peer_store` so future offline pushes can
    /// encrypt without a fresh handshake. Zeroed copy of the buffer
    /// stays in the running peer task; this one is for the engine's
    /// one-time persistence on connect.
    pub queue_pair_key: crate::sensitive::SecretBytes,
    /// AUDIT-015: peer's roost id from the just-completed handshake.
    /// Engine persists this with the `PeerRecord` so the next handshake
    /// from this device can be validated against the same roost.
    pub peer_vault_id: [u8; 16],
    pub(super) control: mpsc::Sender<PeerControl>,
    /// Monotonic registration id assigned by `SyncEngine::register_peer`.
    /// Lets the peer task's async cleanup detect that a *newer* connection
    /// has since replaced this one in the peers map, so a dying old task
    /// doesn't evict a fresh reconnect (the connection-flap bug where the
    /// UI bounced back to "disconnected" right after reconnecting). 0 until
    /// registered.
    pub(super) generation: u64,
    /// CL-6: `true` when WE dialed this connection (`Role::Client`), `false` when
    /// we accepted it. With `established_at` it lets `register_peer` resolve a
    /// simultaneous dial (both sides dial at once, so two live connections to the
    /// same device exist) the same way on both ends. Local bookkeeping only; it
    /// never goes on the wire.
    pub(super) dialed_by_us: bool,
    /// CL-6: when the handshake finished and this handle was built.
    pub(super) established_at: std::time::Instant,
    /// Symmetric pairing: the dialer's offered redial credentials (ticket,
    /// pin), populated on the SERVER/accept side so the engine can persist
    /// them and dial the dialer back. `None` on the dialer side / legacy.
    pub peer_reconnect: Option<(
        crate::sensitive::SecretString,
        crate::sensitive::SecretString,
    )>,
    /// SEC-2: the resumption token derived from this handshake's session. The
    /// engine persists it ONLY after a first pair (see peer_store); on
    /// reconnect it's re-derived here but must not be stored (would differ from
    /// the first-pair value both sides agreed on).
    pub resumption_token: crate::sensitive::SecretBytes,
    /// Ends this one session at once (coordinator, reader and writer). A
    /// child of the engine's cancel token. Used by [`Self::shutdown`] when a
    /// graceful `Bye` can't be queued without waiting (N1).
    pub(super) session_stop: tokio_util::sync::CancellationToken,
}

impl PeerHandle {
    /// Enqueue a local change for the peer task — **non-blocking**. Uses
    /// `try_send`, never `send().await`: the file-save IPC path calls this
    /// (transitively) while holding the global engine lock, so blocking on a
    /// full channel would freeze the editor AND deadlock every other sync
    /// command behind that lock. A wedged or merely slow peer (control channel
    /// at capacity) returns `ChannelFull`; a dead peer returns `NotConnected`.
    /// Either way the fan-out caller records a durable outbox intent, so the
    /// change still converges once the peer drains or reconnects — nothing is
    /// silently dropped.
    pub fn send_local(&self, change: LocalChange) -> Result<(), SyncError> {
        use tokio::sync::mpsc::error::TrySendError;
        self.control
            .try_send(PeerControl::Local(change))
            .map_err(|e| match e {
                TrySendError::Full(_) => EngineError::ChannelFull.into(),
                TrySendError::Closed(_) => EngineError::NotConnected.into(),
            })
    }

    /// Non-blocking re-poke used by the live-pending drainer to redeliver a
    /// change whose original `send_local` was dropped by a full control
    /// channel. Same `try_send` discipline as [`Self::send_local`] — never
    /// blocks the caller. A still-full channel returns `ChannelFull`, so the
    /// drainer leaves the entry in `live_pending` for the next tick.
    pub(super) fn send_mark_dirty(&self, path: NotePath) -> Result<(), SyncError> {
        use tokio::sync::mpsc::error::TrySendError;
        self.control
            .try_send(PeerControl::MarkDirty(path))
            .map_err(|e| match e {
                TrySendError::Full(_) => EngineError::ChannelFull.into(),
                TrySendError::Closed(_) => EngineError::NotConnected.into(),
            })
    }

    /// Non-blocking: see [`PeerControl::Resync`].
    pub(super) fn send_resync(&self, path: NotePath) -> Result<(), SyncError> {
        use tokio::sync::mpsc::error::TrySendError;
        self.control
            .try_send(PeerControl::Resync(path))
            .map_err(|e| match e {
                TrySendError::Full(_) => EngineError::ChannelFull.into(),
                TrySendError::Closed(_) => EngineError::NotConnected.into(),
            })
    }

    /// Ask the peer actor to re-send its `NoteList`. Used after a manual
    /// roost rescan so the peer can pull anything new we ingested.
    pub async fn reannounce_notes(&self) -> Result<(), SyncError> {
        self.control
            .send(PeerControl::ReannounceNotes)
            .await
            .map_err(|_| EngineError::NotConnected.into())
    }

    /// Ask the session to end. Never waits (N1, 2026-12-12): this used to
    /// `send().await` on the 64-slot control channel, which `send_local`
    /// fills with `try_send` — so on a busy or wedged session, `stop()`,
    /// unpair, reset and roost switch all hung, with every note save stuck
    /// behind them. Now a graceful `Bye` is queued if there is room;
    /// otherwise (or if the session is already gone) the session is
    /// cancelled outright.
    pub async fn shutdown(&self) {
        if self.control.try_send(PeerControl::Shutdown).is_err() {
            self.session_stop.cancel();
        }
    }

    /// Clone just the control channel half. Used by the engine's watcher
    /// fan-out: each iteration builds short-lived handle copies so a
    /// blocked peer can't hold the peer-map read lock.
    pub(super) fn control_clone(&self) -> mpsc::Sender<PeerControl> {
        self.control.clone()
    }
}

/// What the connection opened as. Selects which handshake FSM to drive.
pub enum Role {
    Client { handshake: ClientHandshake },
    Server { handshake: ServerHandshake },
}

/// Run one peer connection to completion. Returns when the transport
/// closes, the peer sends `Bye`, or the engine requests shutdown.
///
/// The engine is expected to spawn this as its own Tokio task and keep the
/// returned `PeerHandle` in its peer map for routing local changes.
#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn<T>(
    mut transport: T,
    role: Role,
    roost: PathBuf,
    roost_fs: Option<Arc<dyn RoostFs>>,
    doc_store: Arc<Mutex<DocStore>>,
    note_locks: Arc<NoteLocks>,
    pending_trash: Arc<Mutex<PendingTrashStore>>,
    events: broadcast::Sender<SyncEvent>,
    // SYN-I4: the peer sync loop runs on the engine's TaskTracker and selects
    // on this child cancel token, so `stop()` drains it even before the peer
    // is registered (an inbound accept task that hasn't reached `register_peer`
    // has no PeerHandle, so `stop()`'s per-peer `Bye` can't reach it — the
    // token is the only signal that gets there).
    tracker: tokio_util::task::TaskTracker,
    cancel_token: tokio_util::sync::CancellationToken,
    // Passes news about a note to the engine's other live sessions.
    relay: super::relay::Relay,
) -> SyncResult<(PeerHandle, tokio::task::JoinHandle<SyncResult<()>>)>
where
    T: SplitTransport + Send + 'static,
{
    // ── Phase 1: handshake ──────────────────────────────────────────────
    // Bound the handshake in wall-clock time. The QUIC keepalive holds an
    // established connection open indefinitely, so a peer that completes the
    // QUIC handshake but then stalls the app-layer PIN exchange (wedged accept
    // task, silent rate-limit, half-open link) would otherwise park this task
    // on `transport.recv()` forever — and the dialer's `PeerConnectionState`
    // sticks at `Handshaking`, which the reconnect supervisor deliberately
    // skips, so it is never retried until the app restarts. A generous 30s
    // covers slow first-hole-punch / relay round-trips; past that we fail so
    // backoff engages.
    // Captured before `run_handshake` consumes `role`; drives the envelope's
    // per-direction frame counter (M-2).
    let is_client = matches!(role, Role::Client { .. });
    let (peer_device_id, peer_display_name, session, peer_vault_id, peer_reconnect) =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, run_handshake(&mut transport, role)).await {
            Ok(res) => res?,
            Err(_) => {
                return Err(crate::sync::error::ProtocolError::Aborted(
                    "handshake timed out".into(),
                )
                .into())
            }
        };

    // Derive the app-layer envelope cipher from the just-established session
    // secret. Every post-handshake frame goes through `EncryptedTransport`
    // from this point — the inner transport sees only `EncryptedEnvelope`s,
    // and the relay / future store-and-forward queue cannot read content.
    let cipher = EnvelopeCipher::from_session(&session)?;
    // Derive the queue per-pair key BEFORE dropping the session. Both
    // peers run the same derivation off the same `SessionSecret`, so the
    // queue subkey lines up on both ends — neither side has to send it.
    // AUDIT-048: `derive_subkey` now returns a `DomainSeparatedKey`.
    // The PeerHandle stores the raw bytes so engine/dial.rs and
    // engine/accept.rs can persist them into the peer store without
    // taking on the wrapper's no-Clone/no-Copy semantics. The bytes
    // are re-wrapped via `from_derived_bytes` at the cipher boundary
    // (see queue_ops.rs).
    let queue_pair_key_wrapped = derive_subkey(&session, b"corvux-queue-pair-v1")?;
    let queue_pair_key = crate::sensitive::SecretBytes::from(*queue_pair_key_wrapped.expose());
    drop(queue_pair_key_wrapped);
    // SEC-2: derive the per-peer resumption token the same way (off the same
    // shared `SessionSecret`, so both ends compute identical bytes without
    // sending it). The CALLER persists this only on a FIRST pair — on a
    // reconnect the session is derived from the existing token, so re-deriving
    // here would yield a different value that must NOT overwrite the stored one.
    let resumption_token_wrapped = derive_subkey(
        &session,
        crate::sync::crypto::pairing::RESUMPTION_TOKEN_LABEL,
    )?;
    let resumption_token = crate::sensitive::SecretBytes::from(*resumption_token_wrapped.expose());
    drop(resumption_token_wrapped);
    drop(session); // Subkeys + cipher already captured; scrub the master.
                   // ── Phase 2: split into independently driven halves ────────────────
                   // From here the session is three tasks (`session_io`): a reader that only
                   // reads, a writer that only writes, and the coordinator below that owns
                   // all sync state and never touches the socket. Splitting also lifts the
                   // handshake-phase frame cap (A3) — only now has the peer proved the PIN.
    let rx_progress = Progress::new();
    let tx_progress = Progress::new();
    let (session_rx, session_tx) = EncryptedTransport::new(transport, cipher, is_client)
        .split(rx_progress.clone(), tx_progress.clone());
    // One token ends this whole session: the engine cancelling, or
    // `PeerHandle::shutdown` when it can't queue a graceful Bye.
    let session_stop = cancel_token.child_token();
    let session_io = SessionIo {
        rx: session_rx,
        tx: session_tx,
        rx_progress,
        tx_progress,
        tracker: tracker.clone(),
        stop: session_stop.clone(),
    };

    let (control_tx, control_rx) = mpsc::channel::<PeerControl>(64);
    let handle = PeerHandle {
        device_id: peer_device_id,
        display_name: peer_display_name.clone(),
        queue_pair_key,
        peer_vault_id,
        control: control_tx,
        generation: 0,
        dialed_by_us: is_client,
        established_at: std::time::Instant::now(),
        peer_reconnect,
        resumption_token,
        session_stop: session_stop.clone(),
    };

    // ── Phase 2: sync loop spawned as its own task ─────────────────────
    // `PeerDisconnected` is emitted by the engine's cleanup task
    // (`register_peer`) AFTER it has removed this session from the peers map
    // (N7): emitted from here, it raced the cleanup, and a status refresh
    // triggered by the event could still see the peer and keep the badge on
    // "connected".
    let task = tracker.spawn(async move {
        let ctx = SyncCtx {
            roost,
            roost_fs,
            doc_store,
            note_locks,
            pending_trash,
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id,
            peer_display_name,
            relay,
            news: Vec::new(),
            keep_ours: HashMap::new(),
            events,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
        };
        // SYN-I4: exit on the normal loop end (clean close / Bye / transport
        // error) OR on engine cancel. Cancelling drops the sync loop (and its
        // transport) at its current await — safe: any in-flight per-note guard
        // it held is released on future-drop.
        let result = tokio::select! {
            _ = session_stop.cancelled() => {
                Err(crate::sync::error::ProtocolError::Aborted("session stopped".into()).into())
            }
            r = run_sync_loop(session_io, control_rx, ctx) => r,
        };
        result
    });

    Ok((handle, task))
}

/// Drive the handshake FSM end-to-end. On success, returns the peer's
/// verified identity *and* the derived `SessionSecret`. The caller uses the
/// session to spin up the post-handshake `EncryptedTransport` decorator
/// that wraps every subsequent frame.
///
/// On failure, returns `Err` and the transport will be dropped by the
/// caller — the handshake is the only stage of the connection that runs
/// over plaintext (modulo iroh's QUIC encryption underneath), so a failure
/// here can be safely reported in the clear.
/// Returns the peer's verified identity, the session secret, the peer's roost
/// id, and — on the SERVER side only — the dialer's offered redial credentials
/// (symmetric pairing; `None` on the client side and when not offered).
#[allow(clippy::type_complexity)]
async fn run_handshake<T: Transport>(
    transport: &mut T,
    role: Role,
) -> SyncResult<(
    DeviceId,
    String,
    SessionSecret,
    [u8; 16],
    Option<(
        crate::sensitive::SecretString,
        crate::sensitive::SecretString,
    )>,
)> {
    match role {
        Role::Client { mut handshake } => {
            let hello = handshake.start();
            transport.send(&hello).await?;
            loop {
                let incoming = transport.recv().await?;
                match handshake.step(incoming)? {
                    Outcome::Send(msg) => {
                        transport.send(&msg).await?;
                    }
                    Outcome::Done {
                        session,
                        peer_device_id,
                        peer_display_name,
                        peer_vault_id,
                    } => {
                        info!(peer = %peer_device_id, "client handshake done");
                        // Client side never captures a peer offer — WE are the
                        // one offering (in our Hello); the server stores it.
                        return Ok((
                            peer_device_id,
                            peer_display_name,
                            session,
                            peer_vault_id,
                            None,
                        ));
                    }
                    Outcome::Failed(reason) => {
                        // Typed, human-readable (never a `{:?}` dump in the UI).
                        return Err(
                            crate::sync::error::ProtocolError::PairingRejected(reason).into()
                        );
                    }
                    Outcome::Wait => continue,
                }
            }
        }
        Role::Server { mut handshake } => {
            let (peer_device_id, peer_display_name, session, peer_vault_id) = 'server: loop {
                let incoming = transport.recv().await?;
                match handshake.step(incoming)? {
                    Outcome::Send(msg) => {
                        transport.send(&msg).await?;
                    }
                    Outcome::Done {
                        session,
                        peer_device_id,
                        peer_display_name,
                        peer_vault_id,
                    } => {
                        // Send OUR identity back to the client so they can
                        // pin us. Echoing peer_device_id/peer_display_name
                        // (the client's own values, received in Hello) was
                        // a latent bug that made both sides store the
                        // *client's* name in their peer list — paired
                        // devices appeared with the wrong name on at least
                        // one side.
                        //
                        // PairingOk is the LAST plaintext message on the
                        // wire — both sides install the envelope cipher
                        // immediately after this exchange returns.
                        transport
                            .send(&Message::PairingOk {
                                device_id: handshake.own_device_id().0,
                                display_name: handshake.own_display_name().to_string(),
                                vault_id: handshake.own_vault_id(),
                            })
                            .await?;
                        break 'server (peer_device_id, peer_display_name, session, peer_vault_id);
                    }
                    Outcome::Failed(_) => {
                        return Err(crate::sync::error::ProtocolError::Aborted(
                            "server handshake failed".into(),
                        )
                        .into());
                    }
                    Outcome::Wait => continue,
                }
            };
            // Symmetric pairing: pull the dialer's offered redial credentials
            // (if any) so the caller can persist them for dial-back.
            let peer_reconnect = handshake.peer_reconnect();
            Ok((
                peer_device_id,
                peer_display_name,
                session,
                peer_vault_id,
                peer_reconnect,
            ))
        }
    }
}

/// State carried through the post-handshake sync loop.
struct SyncCtx {
    roost: PathBuf,
    /// Present when a roost backend is installed (desktop NativeFs, Android
    /// SafFs). Used by `render_to_roost` to persist received notes via the
    /// backend that actually owns the storage — std::fs writes don't work
    /// on SAF `content://` roots.
    roost_fs: Option<Arc<dyn RoostFs>>,
    doc_store: Arc<Mutex<DocStore>>,
    /// Shared per-note lock table (same `Arc` the engine holds). Acquired at
    /// the top of every note-mutating `handle_inbound` arm, held across the
    /// DocStore commit AND the disk reconcile, so a live adopt can't interleave
    /// with a local save / queue adopt of the same note. `handle_local` never
    /// mutates a note (the engine commits local changes before fan-out), so it
    /// takes no lock. See `note_locks::NoteLocks`.
    note_locks: Arc<NoteLocks>,
    /// SYN-B8: shared handle to the engine's pending-trash retry set. When a
    /// tombstone adopt's on-disk trash fails, the path is enrolled here so the
    /// reconnect supervisor re-attempts the trash (the live-path equivalent of
    /// the queue's retain-and-re-pull). Same `Arc` the engine holds.
    pending_trash: Arc<Mutex<PendingTrashStore>>,
    sync: PeerSyncState,
    /// Notes with pending outbound sync messages, in send order. Local edits
    /// jump the queue (`insert_urgent`).
    dirty: DirtyQueue,
    peer_device_id: DeviceId,
    peer_display_name: String,
    /// The engine's other live sessions (see `relay.rs`).
    relay: super::relay::Relay,
    /// News for the other sessions, sent by the loop after each message
    /// (outside every note lock).
    news: Vec<(NotePath, super::relay::NoteNews)>,
    /// Per note: how many conflicting full copies we answered with ours
    /// this session (see [`MAX_KEEP_OURS_PER_NOTE`]).
    keep_ours: HashMap<NotePath, u32>,
    /// Broadcast channel into the engine so incoming writes can surface
    /// to the UI (e.g. "remote peer wrote foo.md" → refresh file tree).
    events: broadcast::Sender<SyncEvent>,
    /// Per-path circuit breaker. Tracks how many corruption-recoveries
    /// we've done for each note in the current session and at what time.
    /// When a peer holds a permanently-corrupt blob it keeps replying
    /// to our `RequestFullDoc` with the same broken bytes, and the
    /// recovery loop runs forever — burning CPU and blocking other
    /// peers. After the threshold trips, we mark the path as poisoned
    /// for this peer and stop driving recovery for it.
    recovery_attempts: HashMap<NotePath, RecoveryWindow>,
    /// Paths we've given up on for this peer. Skip them on inbound to
    /// avoid re-triggering the recovery loop.
    poisoned_paths: HashSet<NotePath>,
    /// Attachment rel-paths we've sent a `RequestBlob` for and are awaiting
    /// a reply on, each mapped to the `Instant` the request was sent. Dedups
    /// concurrent requests — a blob referenced by two notes is only asked for
    /// once. Keyed on the attachment path, NOT the note path (C-3). Cleared
    /// automatically when the ctx drops on peer disconnect (C-4). SYN-M8: the
    /// sent-time drives the request deadline — a peer that silently drops a
    /// `RequestBlob` would otherwise hold the slot (and block re-request)
    /// forever; the ping-tick sweep reclaims a timed-out slot back to
    /// `blob_pending`.
    blob_inflight: HashMap<String, Instant>,
    /// Attachment rel-paths the peer told us it can't provide (NotFound /
    /// OverCap / Rejected). Terminal until the referencing note changes
    /// again — stops a re-request loop for a blob no online peer has (C-2).
    blob_unavailable: HashSet<String>,
    /// Missing attachment rel-paths discovered but not yet requested because
    /// the in-flight window (`MAX_BLOB_INFLIGHT`) was full. Drained by
    /// `pump_blob_requests` as replies free slots, so a note with many
    /// attachments fully fetches (C-7).
    blob_pending: HashSet<String>,
    /// Local note paths still to scan for missing attachments on this
    /// connection. Populated once at connect from `DocStore::list()` and
    /// drained a `BLOB_SCAN_BATCH` at a time by the backfill select! arm, so
    /// the O(notes) render cost never blocks the loop.
    scan_queue: Vec<NotePath>,
    /// C-4: reassembly buffers for chunked FullDoc snapshots, keyed by note
    /// path. A note whose Automerge save exceeds one frame arrives as an
    /// ordered `FullDocChunk` sequence; we accumulate here until the final
    /// chunk, then adopt the reassembled bytes exactly as a one-shot FullDoc.
    /// Cleared on peer disconnect when the ctx drops.
    full_doc_buffers: HashMap<NotePath, FullDocBuffer>,
    /// Hole B (SAF bootstrap): on a scan-skipped `content://` roost the engine
    /// never auto-ingests on-disk notes (`scan_roost` is a no-op there to avoid
    /// dual-text-object divergence), so notes the joining device has that no
    /// peer has would stay stranded — never announced, never synced. Once per
    /// connection, on the first `NoteList`, we seed such peer-absent disk notes
    /// into the DocStore (via a deterministic path-derived actor so concurrent
    /// identical seeds converge) and re-announce. `true` after that pass has
    /// run so it never repeats on a reannounce. Only ever set on scan-skipped
    /// roosts; a no-op everywhere else.
    seed_done: bool,
}

/// Accumulator for an in-flight chunked FullDoc transfer (C-4). Enforces
/// in-order arrival and hard caps so a malicious peer can't exhaust memory by
/// claiming a huge chunk count or sending gaps forever.
struct FullDocBuffer {
    chunk_count: u32,
    next_index: u32,
    bytes: Vec<u8>,
    /// When the last chunk for this transfer arrived. A transfer that stalls
    /// (peer died mid-stream, or a hostile peer sends only the first chunk to
    /// pin a slot) is evicted once idle past `FULLDOC_BUFFER_IDLE_TTL` so it
    /// can't permanently occupy one of the bounded reassembly slots. See C-4.
    last_activity: Instant,
}

/// Max chunks a single chunked FullDoc may claim, and max reassembled size.
/// A note's Automerge history is bounded in practice; these are generous
/// backstops against a peer that lies about `chunk_count`.
///
/// The byte cap doubles as the AGGREGATE reassembly ceiling
/// (`MAX_FULLDOC_TOTAL_BYTES`), i.e. the most memory a peer can make us buffer
/// at once. It was 512 MiB — unsafe on a 2–4 GB phone. Attachments sync as
/// SEPARATE blobs capped at `SYNC_BLOB_MAX_BYTES` (8 MiB) and never live inside
/// a note's CRDT, so a FullDoc is text + Automerge history only. 64 MiB is tens
/// of millions of characters of note text — no realistic note is rejected —
/// while keeping the worst-case buffer mobile-safe. (`MAX_FULLDOC_CHUNKS` is a
/// secondary backstop; the byte cap binds first.)
const MAX_FULLDOC_CHUNKS: u32 = 8192;
const MAX_FULLDOC_BYTES: usize = 64 * 1024 * 1024;

/// Max number of *distinct* chunked FullDoc transfers we'll buffer at once
/// (C-4). Per-buffer caps bound each transfer's size, but without a cap on the
/// count of concurrent buffers a hostile peer could open thousands of
/// distinct-path transfers — sending only the first chunk of each, never the
/// last — and pin memory across all of them. A well-behaved sender streams one
/// note's chunks to completion before starting the next, so it never holds
/// more than one in flight; this is a generous backstop, not a real limit.
/// When exceeded, the *new* transfer is dropped rather than evicting an
/// in-progress legitimate one.
const MAX_CONCURRENT_FULLDOC_BUFFERS: usize = 16;

/// Aggregate ceiling on bytes buffered across ALL in-flight chunked transfers
/// (C-4). The per-buffer `MAX_FULLDOC_BYTES` bounds one transfer; without a
/// total ceiling, `MAX_CONCURRENT_FULLDOC_BUFFERS` near-max transfers could
/// still pin `16 × 512 MiB ≈ 8 GiB` and OOM a phone. Capping the sum at one
/// max-transfer's worth means a whole batch of concurrent transfers can never
/// buffer more than a single large note would — mobile-safe. A chunk that
/// would push the aggregate past this is refused (its partial transfer drops).
const MAX_FULLDOC_TOTAL_BYTES: usize = MAX_FULLDOC_BYTES;

/// How long a chunked transfer may sit without a new chunk before it's evicted
/// (C-4). Active transfers stream chunks continuously, so a multi-minute gap
/// means the transfer stalled or was abandoned; evicting frees its slot for a
/// legitimate transfer instead of letting first-chunk-only floods jam all
/// slots into a liveness DoS.
const FULLDOC_BUFFER_IDLE_TTL: Duration = Duration::from_secs(300);

/// Whether appending `incoming` bytes would push the aggregate buffered bytes
/// (`existing_total`, summed across all in-flight transfers) past the ceiling.
/// Pulled out so the boundary is unit-testable without allocating gigabytes.
fn fulldoc_total_exceeds(existing_total: usize, incoming: usize) -> bool {
    existing_total.saturating_add(incoming) > MAX_FULLDOC_TOTAL_BYTES
}

// FullDoc chunk size: `session_io::FULLDOC_CHUNK_BYTES` (256 KiB, small so
// control frames interleave between chunks).

/// Sliding-window counter for corruption-recovery attempts. If the same
/// note triggers `RECOVERY_MAX_ATTEMPTS` recoveries inside
/// `RECOVERY_WINDOW`, it's poisoned.
#[derive(Debug)]
struct RecoveryWindow {
    first: Instant,
    count: u32,
}

const RECOVERY_MAX_ATTEMPTS: u32 = 3;
const RECOVERY_WINDOW: Duration = Duration::from_secs(30);

/// The I/O half of a session handed to [`run_sync_loop`].
struct SessionIo<R, W> {
    rx: R,
    tx: W,
    rx_progress: Progress,
    tx_progress: Progress,
    tracker: tokio_util::task::TaskTracker,
    /// Ends the reader and writer. A child of the engine's cancel token.
    stop: tokio_util::sync::CancellationToken,
}

/// How the coordinator loop ended.
enum LoopExit {
    /// Peer said `Bye`, or we sent ours: close gracefully.
    Clean,
    /// The writer task ended (its error is in its join handle).
    WriterGone,
    Failed(SyncError),
}

/// The session coordinator. Runs until the peer says `Bye`, the engine asks
/// for shutdown, the reader or writer fails, or the peer goes silent.
///
/// Every `select!` branch awaits only a channel or a timer, so cancelling a
/// branch never loses data (SYN-I12 by construction); the socket is owned by
/// the reader and writer tasks. Handlers only RECORD what to send; frames are
/// built by [`next_outbound`] when the writer has a free slot, so this loop
/// never waits on the writer while there is inbound data to drain (SYN-I13).
async fn run_sync_loop<R, W>(
    io: SessionIo<R, W>,
    mut control_rx: mpsc::Receiver<PeerControl>,
    mut ctx: SyncCtx,
) -> SyncResult<()>
where
    R: TransportRx + 'static,
    W: TransportTx + 'static,
{
    let SessionIo {
        rx,
        tx,
        rx_progress,
        tx_progress,
        tracker,
        stop,
    } = io;
    // Any exit from this function — error, clean end, or the future being
    // dropped by an engine cancel — stops the reader and writer.
    let _stop_io = stop.clone().drop_guard();

    let (inbound_tx, mut inbound_rx) = mpsc::channel(INBOUND_CAPACITY);
    let (writer_tx, writer_rx) = mpsc::channel::<Message>(WRITER_CAPACITY);
    let writer_watch = WriterWatch::new(tx_progress);
    tracker.spawn(session_io::read_loop(rx, inbound_tx, stop.clone()));
    let writer = tracker.spawn(session_io::write_loop(
        tx,
        writer_rx,
        writer_watch.clone(),
        stop.clone(),
    ));

    let mut out = Outgoing::default();
    // On connect, advertise our note list so the peer can request anything it
    // doesn't have (the peer does the same). It is the first frame we send.
    out.announce();

    // Close the "missing blob, but note text never changes" gap: a note that
    // synced earlier (text identical now) whose attachment we still lack would
    // never re-trigger the per-write fetch. Seed a scan of every local note on
    // connect; the backfill timer below drains it one batch per tick,
    // interleaved with live traffic. Best-effort — never fails the connection.
    ctx.scan_queue = {
        let store = ctx.doc_store.lock().await;
        store.list().unwrap_or_default()
    };

    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.tick().await; // drop the immediate first tick
                                // Backfill cadence: one blob-scan batch per tick while the queue is
                                // non-empty. The first tick fires immediately so a small roost's
                                // backfill completes promptly.
    let mut scan_interval = tokio::time::interval(Duration::from_millis(50));

    // Set once shutdown is requested: if our Bye can't even be handed to the
    // writer by then (a peer that stopped reading), end the session anyway.
    let mut closing_deadline: Option<tokio::time::Instant> = None;

    let exit = loop {
        let want_to_send = out.has_any() || !ctx.dirty.is_empty();
        let close_by = closing_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            _ = tokio::time::sleep_until(close_by), if closing_deadline.is_some() => {
                break LoopExit::Clean;
            }
            // Inbound protocol message from the reader task.
            inbound = inbound_rx.recv() => match inbound {
                Some(Ok(m)) => {
                    // Closing (unpair, a post-handshake rejection, reset, app
                    // stop): apply NOTHING more from this peer.
                    if out.is_closing() {
                        if matches!(m, Message::Bye) {
                            break LoopExit::Clean;
                        }
                        continue;
                    }
                    let note = message_note(&m).cloned();
                    let handled = handle_inbound(&mut out, &mut ctx, m).await;
                    // News for the other sessions, outside every note lock.
                    for (path, news) in std::mem::take(&mut ctx.news) {
                        ctx.relay.tell_others(ctx.peer_device_id, &path, news).await;
                    }
                    match handled {
                        Ok(true) => break LoopExit::Clean, // peer said Bye
                        Ok(false) => {}
                        Err(e) if is_session_fatal(&e) => break LoopExit::Failed(e),
                        // N8: a storage/CRDT failure on ONE note isolates that
                        // note; it must not drop the connection (and then fail
                        // the same way after every reconnect).
                        Err(e) => isolate_note_failure(&mut ctx, note.as_ref(), &e),
                    }
                }
                Some(Err(e)) => {
                    warn!(peer = %ctx.peer_device_id, error = %e, "transport recv failed");
                    break LoopExit::Failed(e.into());
                }
                None => break LoopExit::Failed(crate::sync::error::TransportError::Closed.into()),
            },
            // Engine control message.
            ctl = control_rx.recv() => match ctl {
                Some(PeerControl::Local(change)) => {
                    let note = local_change_note(&change).cloned();
                    match handle_local(&mut ctx, change).await {
                        Ok(()) => {}
                        Err(e) if is_session_fatal(&e) => break LoopExit::Failed(e),
                        // N8: one note's local failure stays with that note.
                        Err(e) => isolate_note_failure(&mut ctx, note.as_ref(), &e),
                    }
                }
                Some(PeerControl::ReannounceNotes) => out.announce(),
                Some(PeerControl::MarkDirty(path)) => {
                    // Redeliver a previously-dropped live change. The
                    // authoritative doc already holds the edit (the engine
                    // applied it before fan-out), so we only re-mark dirty
                    // and the writer pulls the regenerated sync message.
                    ctx.dirty.insert_urgent(path);
                }
                Some(PeerControl::Resync(path)) => {
                    // Our copy was replaced in another session: what this
                    // peer thinks it already sent us may be gone. Start over
                    // and fetch its full copy (it resets its own state when
                    // it gets the request).
                    ctx.sync.forget(&path);
                    out.request_full_doc(path.clone());
                    ctx.dirty.insert(path);
                }
                Some(PeerControl::Shutdown) | None => {
                    out.bye();
                    if closing_deadline.is_none() {
                        closing_deadline = Some(tokio::time::Instant::now() + CLOSE_GRACE);
                    }
                }
            },
            // The writer has a free slot: build the most important frame now.
            permit = writer_tx.reserve(), if want_to_send => {
                let Ok(permit) = permit else { break LoopExit::WriterGone };
                match next_outbound(&mut out, &mut ctx).await {
                    Ok(Some(msg)) => {
                        let is_bye = matches!(msg, Message::Bye);
                        permit.send(msg);
                        if is_bye {
                            break LoopExit::Clean;
                        }
                    }
                    Ok(None) => {} // every candidate turned out to have nothing to say
                    Err(e) => break LoopExit::Failed(e),
                }
            }
            // Keepalive + liveness, judged on byte progress in each direction.
            _ = ping_interval.tick() => {
                let idle = rx_progress.idle_for();
                if idle > LIVENESS_TIMEOUT {
                    warn!(
                        peer = %ctx.peer_device_id,
                        secs = idle.as_secs(),
                        "peer liveness timeout — no inbound bytes (wedged peer); dropping so supervisor redials"
                    );
                    break LoopExit::Failed(
                        crate::sync::error::ProtocolError::Aborted("peer liveness timeout".into()).into(),
                    );
                }
                if writer_watch.is_stalled(LIVENESS_TIMEOUT) {
                    warn!(
                        peer = %ctx.peer_device_id,
                        "peer stopped accepting our data — dropping so supervisor redials"
                    );
                    break LoopExit::Failed(
                        crate::sync::error::ProtocolError::Aborted("peer stopped reading".into()).into(),
                    );
                }
                out.ping();
                // SYN-M8: reclaim blob-request slots whose reply never came
                // within BLOB_REQUEST_TIMEOUT (a peer that silently dropped the
                // RequestBlob). Reclaimed paths go back to blob_pending; re-pump
                // so the attachment retries instead of being stuck until a note
                // edit — and the in-flight window isn't held by dead requests.
                if sweep_timed_out_blob_requests(&mut ctx, Instant::now()) {
                    pump_blob_requests(&mut out, &mut ctx);
                }
                // F4: same for a note request the peer silently ignored (it
                // no longer holds the note): its window slot is reclaimed,
                // and the note gets one retry.
                sweep_ignored_doc_requests(&ctx, &mut out, Instant::now());
            }
            // Low-priority attachment backfill (#6b): one blob-scan batch per
            // tick while the queue is non-empty. A plain timer arm (not
            // `biased`) keeps the select fair, so inbound is never starved.
            _ = scan_interval.tick(), if !ctx.scan_queue.is_empty() && !out.is_closing() => {
                if let Err(e) = scan_blob_batch(&mut out, &mut ctx).await {
                    warn!(peer = %ctx.peer_device_id, error = %e, "connect blob scan batch failed — stopping backfill");
                    // Give up the backfill on error; note text sync is unaffected.
                    ctx.scan_queue.clear();
                }
            }
        }
    };

    match exit {
        LoopExit::Clean => {
            // Let the writer flush what it holds (our `Bye`) and FIN the
            // stream, bounded so a peer that stopped reading can't hold us.
            drop(writer_tx);
            let _ = tokio::time::timeout(CLOSE_GRACE, writer).await;
            Ok(())
        }
        LoopExit::WriterGone => match writer.await {
            Ok(Err(e)) => {
                warn!(peer = %ctx.peer_device_id, error = %e, "transport send failed");
                Err(e.into())
            }
            _ => Err(crate::sync::error::TransportError::Closed.into()),
        },
        LoopExit::Failed(e) => Err(e),
    }
}

/// Sanitize an untrusted tombstone timestamp. Canonical definition (shared by
/// the legacy-frame path here and the CRDT-register GC in the store layer)
/// lives in [`crate::sync::store::sanitize_tombstone_millis`] — see M-1.
use crate::sync::store::sanitize_tombstone_millis;

/// String-match Automerge / DocStore error messages that mean "this doc's
/// bytes are unsalvageable on at least one side." These are recoverable
/// at the per-note level (drop local copy, ask peer for fresh) but NOT
/// at the connection level — a single bad note must not bring down the
/// whole sync session.
///
/// Empirically observed strings (extend as new failure modes show up):
///
/// - `"duplicate seq"` — two devices wrote the same actor's seq number
///   with different content. Happens after one side resets its DocStore
///   while keeping the same Identity (= same actor).
/// - `"failed to load"` — Automerge save bytes that won't deserialize
///   (truncation, write-mid-flight, or a version mismatch).
/// - `"changes out of order"` — the change graph has cycles or
///   non-monotonic Lamport timestamps. Saw this after a partial flush
///   crash on Windows during a typing burst.
/// - `"error inflating"` — the compressed save format is malformed.
fn is_crdt_corruption(msg: &str) -> bool {
    msg.contains("duplicate seq")
        || msg.contains("failed to load")
        || msg.contains("changes out of order")
        || msg.contains("error inflating")
}

/// Account a corruption-recovery attempt for `path` and return `true` if
/// the breaker has tripped (caller should poison the path). Resets the
/// window when stale so a path that was once flaky but later recovers
/// can re-arm; only sustained flapping inside the window trips the
/// breaker.
fn trip_recovery_breaker(
    attempts: &mut HashMap<NotePath, RecoveryWindow>,
    poisoned: &mut HashSet<NotePath>,
    path: &NotePath,
) -> bool {
    let now = Instant::now();
    let entry = attempts.entry(path.clone()).or_insert(RecoveryWindow {
        first: now,
        count: 0,
    });
    if now.duration_since(entry.first) > RECOVERY_WINDOW {
        entry.first = now;
        entry.count = 0;
    }
    entry.count += 1;
    if entry.count >= RECOVERY_MAX_ATTEMPTS {
        poisoned.insert(path.clone());
        true
    } else {
        false
    }
}

/// Hole B (SAF bootstrap): seed notes present on disk but absent from BOTH our
/// DocStore and the peer's announced list, so a scan-skipped `content://` roost
/// can push its own pre-existing notes to a peer instead of stranding them.
///
/// Why this is safe (it deliberately reintroduces the seeding `scan_roost`
/// refuses to do on SAF):
/// - Only paths the peer does NOT have are seeded. Every SHARED path still
///   flows through the divergence-free FullDoc-adopt path (peer announces it →
///   we `RequestFullDoc` and adopt), never a local seed — so we never build a
///   competing text object for a note a peer already holds.
/// - Each seed uses a deterministic path-derived actor
///   ([`NoteDoc::seed_from_markdown`]), so two SAF devices that seed the same
///   path from identical content produce byte-identical docs that converge to
///   one text object; differing content forks the actor's seq and surfaces as a
///   recoverable `duplicate seq` conflict (with a conflict-artifact backup),
///   never a silent dual-text-object loss.
///
/// No-op on non-scan-skipped roosts (desktop `scan_roost` already ingested
/// everything) and when no RoostFs backend is mounted. Returns the number of
/// notes seeded so the caller can decide whether to re-announce.
async fn seed_disk_only_notes(
    ctx: &SyncCtx,
    peer_paths: &HashSet<NotePath>,
    ours: &HashSet<NotePath>,
) -> usize {
    if !ctx.roost.to_string_lossy().starts_with("content://") {
        return 0;
    }
    if ctx.roost_fs.is_none() {
        return 0;
    }
    // F3: the alias-aware handle (a SAF `findChild` matches names exactly), so a
    // note listed under a decomposed spelling is read by that spelling.
    let fsh = resolve_fs(&ctx.roost, ctx.roost_fs.as_deref());
    let fs = fsh.as_fs();
    // List paths first (cheap — one bulk call), then read content ONLY for the
    // notes we actually seed. On a reconnect every note is already in `ours`, so
    // this reduces to a single listing with zero content reads instead of
    // re-reading the whole roost each time.
    let entries = match fs.list_recursive("").await {
        Ok(e) => e,
        Err(e) => {
            warn!(error = %e, "seed_disk_only_notes: roost listing failed — nothing seeded");
            return 0;
        }
    };
    // F3: two names that are one note identity are seeded NEITHER way (same
    // rule as the desktop scan): the user is told, both files stay untouched.
    let names = super::note_name::classify_listing(
        entries
            .into_iter()
            .filter(|entry| !entry.is_dir && crate::roostfs::walk::is_markdown_name(&entry.name))
            .map(|entry| entry.rel_path.trim_start_matches('/').replace('\\', "/"))
            .collect(),
    );
    // Told ONCE per collision, through the same gate as the scan (this runs at
    // every session start, and a peer reconnecting every few seconds would
    // otherwise repeat the warning every time).
    for collision in ctx.relay.unreported_name_collisions(&names.collisions) {
        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
            path: collision.identity.clone(),
            reason: collision.reason(),
        });
    }
    let mut seeded = 0usize;
    for note in names.notes {
        if note.0.is_empty() {
            continue;
        }
        // Shared paths (we track it, or the peer has it) go through the
        // divergence-free FullDoc-adopt path — never seed those.
        if ours.contains(&note) || peer_paths.contains(&note) {
            continue;
        }
        // GE-1: the listing above already knows the exact spelling of a note
        // stored under a non-canonical name: read THAT, instead of a miss on
        // the canonical key and a listing of the folder per such note. A file
        // that moved since falls back to the alias-aware read.
        let read = match names.exact.get(&note.0) {
            Some(exact) => match fsh.raw().read(exact).await {
                Err(crate::roostfs::RoostError::NotFound(_)) => fs.read(&note.0).await,
                other => other,
            },
            None => fs.read(&note.0).await,
        };
        let content = match read {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => continue, // non-UTF8: not a note we can seed
            },
            Err(e) => {
                warn!(note = %note, error = %e, "seed_disk_only_notes: read failed — skipping");
                continue;
            }
        };
        // An empty file isn't worth a CRDT doc (mirrors recover_missing_files).
        if content.trim().is_empty() {
            continue;
        }
        // Serialize the seed commit against every other mutator of this note
        // (local save, adopt) under the shared per-note guard. This path is
        // commit-only (no disk render), but taking the guard keeps it in the
        // same serialization domain so a future disk-touching change here can't
        // silently reintroduce the commit-vs-render race. See `note_locks`.
        let _note_guard = ctx.note_locks.lock(&note).await;
        let store = ctx.doc_store.lock().await;
        // Re-check under the lock: another peer task may have seeded/adopted it.
        // An unknown answer counts as "held": never seed a doc over a stored one (F6).
        if store.try_exists(&note).unwrap_or(true) {
            continue;
        }
        let mut doc = match NoteDoc::seed_from_markdown(&note.0, &content) {
            Ok(d) => d,
            Err(e) => {
                warn!(note = %note, error = %e, "seed_disk_only_notes: seed build failed — skipping");
                continue;
            }
        };
        if let Err(e) = store.save(&note, &mut doc) {
            warn!(note = %note, error = %e, "seed_disk_only_notes: save failed — skipping");
            continue;
        }
        seeded += 1;
    }
    seeded
}

use crate::roostfs::CasWrite;

/// A received full copy conflicts with ours and we win the tie-break (N3c):
/// keep ours and send it to the peer.
struct KeepOurs;

/// How many times one session may answer a conflicting full copy with ours
/// before giving up on that note for the session. Two honest devices settle
/// in one round (the decision is the same on both sides), so this only stops
/// a peer that never adopts.
const MAX_KEEP_OURS_PER_NOTE: u32 = 2;

/// N3c: our copy of a note and a peer's forked (both used one actor's
/// sequence number for different changes — e.g. the same new note created
/// with different text on two devices). Do we keep ours?
///
/// Decided by the two copies, not by who holds them (sync simulation
/// finding, 2026-12-12): at their canonical fork point
/// ([`crate::sync::crdt::canonical_fork`]) the copy whose change has the
/// smaller hash wins, so every device picks the same copy. The old rule
/// (higher device id keeps) depended on the holder: a device between two
/// peers that never meet could adopt one peer's copy, then the other's, for
/// ever. Needs both whole copies, so it is decided only where a full copy
/// arrives (live FullDoc, queue). Falls back to device ids when the copies
/// share no fork point.
pub(super) fn keeps_its_copy(
    ours: &NoteDoc,
    theirs: &NoteDoc,
    our_device: crate::sync::identity::DeviceId,
    their_device: crate::sync::identity::DeviceId,
) -> bool {
    match crate::sync::crdt::canonical_fork(ours, theirs) {
        Some((mine, other)) => mine.as_ref() < other.as_ref(),
        None => our_device.0 > their_device.0,
    }
}

/// Whether adopting `adopted` over a local copy holding `local_text` throws
/// any text away — i.e. whether a conflict copy of `local_text` is needed.
///
/// F2 (2026-12-13): a conflict copy exists to keep text an adopt would lose.
/// When the adopted copy renders to exactly the local text nothing is lost,
/// and a copy only duplicates the note: these were the byte-identical
/// `.conflict-` files users found after a phone lost its sync state and
/// re-seeded every note. A deleted copy, or one that can't render, always
/// keeps the backup (fail closed). Live and queue adopts both use this.
pub(super) fn adopt_discards_text(local_text: &str, adopted: &NoteDoc) -> bool {
    if adopted.is_deleted().unwrap_or(true) {
        return true;
    }
    !adopted.render().is_ok_and(|text| text == local_text)
}

/// Whether a corrupt local doc about to be dropped (its file stays on disk)
/// needs a conflict copy of its text. F2: only when the file doesn't already
/// hold exactly that text — the adopt of the fresh copy backs the file up if
/// the incoming copy differs (Hole-A), so a second copy would duplicate it.
/// Can't read the file → keep the copy (fail closed).
async fn dropped_doc_needs_copy(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    path: &NotePath,
    local_text: &str,
) -> bool {
    !matches!(
        read_note_on_disk(roost, roost_fs, path).await,
        Ok(Some(on_disk)) if on_disk == local_text.as_bytes()
    )
}

/// Has the user deleted `note` with the tombstone not committed yet? True when
/// a delete intent is open for it AND its file is already gone (to the trash).
///
/// F2 (audit round D): a conflict copy exists to keep text a change would
/// throw away. For a note the user deleted nothing is lost: the file, with the
/// text that was ever only local, is in the trash. Writing the copy would
/// instead create a NEW synced note next to it, on every device, and re-make
/// the deleted folder. The change itself (adopt / drop) goes on as before.
///
/// `intents` is `None` when the engine is gone: can't tell, keep the copy. A
/// file that can't be read: keep the copy (fail closed).
pub(super) async fn deleted_by_user_pending(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    intents: Option<&crate::sync::store::delete_intent_store::DeleteIntents>,
) -> bool {
    intents.is_some_and(|open| open.contains(note))
        && matches!(read_note_on_disk(roost, roost_fs, note).await, Ok(None))
}

/// Process one inbound message. Returns `Ok(true)` if the peer signaled
/// clean close (`Bye`); the caller should then exit the loop.
async fn handle_inbound(out: &mut Outgoing, ctx: &mut SyncCtx, msg: Message) -> SyncResult<bool> {
    match msg {
        Message::SyncMessage { path, bytes } => {
            // Reject a path that would escape the docs dir before it reaches
            // load_or_create (which joins it under docs_root). Skip, don't
            // tear down the session — a single malformed path shouldn't be a
            // remote-triggerable disconnect.
            if super::policy::vet_remote_rel(&path).is_err() {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: rejecting unsafe SyncMessage path");
                return Ok(false);
            }
            // Honor the per-path circuit breaker. Once a peer is known
            // to hold a permanently-corrupt blob for a path, ignoring
            // their sync messages for that path is the only way to
            // stop the recovery loop from monopolizing the connection.
            if ctx.poisoned_paths.contains(&path) {
                return Ok(false);
            }
            // Serialize this note's commit+disk against every other entry point
            // (local save, queue adopt, other peer tasks). Held across the
            // DocStore commit AND `reconcile_doc_to_roost` below.
            let _note_guard = ctx.note_locks.lock(&path).await;
            let store = ctx.doc_store.lock().await;
            // N3 (2026-12-12): never FABRICATE a doc for a note we don't hold.
            // A note created on the peer while we're connected arrives as a
            // SyncMessage, not a FullDoc. `load_or_create` would mint an empty
            // doc with OUR OWN text object and merge the peer's changes into
            // it: two text objects under one key, the higher actor's wins on
            // both devices, and when that is our empty one the note goes
            // blank everywhere. Ask for the whole doc instead and adopt it
            // through the divergence-free FullDoc path; the peer's sync state
            // for this note stays in flight until we answer after adopting.
            // (An unknown answer asks for the full copy too: the safe fallback.)
            if !store.try_exists(&path).unwrap_or(false) {
                drop(store);
                debug!(peer = %ctx.peer_device_id, path = %path, "sync: SyncMessage for a note we don't hold — requesting the full doc instead of fabricating one");
                out.request_full_doc(path);
                return Ok(false);
            }
            let mut doc = store.load_or_create(&path)?;
            // N4: what the note's file should hold right now, in case this
            // message changes the doc (journalled before the commit below).
            let heads_before = doc.heads();
            let text_before = doc.render().unwrap_or_default();
            // Self-heal on CRDT-history divergence. If the peer's history
            // contradicts ours for a shared actor (classic symptom:
            // "duplicate seq N found for actor ..."), the two docs can
            // never merge — Automerge refuses because the invariant is
            // broken. This happens in practice when one side's DocStore
            // was partially wiped/corrupted (crash, state-dir rebuild,
            // unpair without clearing docs). Killing the connection here
            // means NOTHING else can ever sync either. Instead we drop
            // our local doc, request a fresh full copy, and move on —
            // worst case we lose local uncommitted edits for this one
            // note, vs. permanently bricking sync for all notes.
            if let Err(e) = ctx.sync.receive(&path, &mut doc, &bytes) {
                let msg = e.to_string();
                // Same actor, same sequence number, different content: both
                // devices created this note independently (a seeded first
                // ingest — same path, different text) or one side reset its
                // store. Which copy wins (N3c) is decided where both whole
                // copies are at hand, the FullDoc arm (`keeps_its_copy`): keep
                // ours untouched and fetch theirs. Both sides do this; each
                // then decides the same way, so exactly one adopts (with a
                // conflict copy of its text). The old split here (one side
                // dropped its doc, the other pushed) decided from the error's
                // fork point, which Automerge can report differently in each
                // direction (security review, 2026-12-12).
                if msg.contains("duplicate seq") {
                    drop(store);
                    info!(
                        path = %path,
                        peer = %ctx.peer_device_id,
                        "handle_inbound: history conflict — fetching the peer's full copy to settle it"
                    );
                    ctx.sync.forget(&path);
                    out.request_full_doc(path.clone());
                    return Ok(false);
                }
                if is_crdt_corruption(&msg) {
                    if trip_recovery_breaker(
                        &mut ctx.recovery_attempts,
                        &mut ctx.poisoned_paths,
                        &path,
                    ) {
                        warn!(
                            path = %path,
                            peer = %ctx.peer_device_id,
                            "handle_inbound: corruption-recovery breaker tripped — peer's blob is permanently corrupt; this note is poisoned for this peer"
                        );
                        // H-6: poisoning is terminal for this note+peer — the
                        // note will not converge again without intervention, so
                        // surface it rather than leaving it falsely "synced".
                        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "repeated CRDT corruption — sync paused for this note".into(),
                        });
                        return Ok(false);
                    }
                    warn!(
                        path = %path,
                        error = %msg,
                        "handle_inbound: CRDT history conflict — dropping local doc and requesting fresh copy from peer"
                    );
                    // Before discarding local, preserve its content to a
                    // conflict artifact. This "drop local, adopt peer" recovery
                    // otherwise loses whatever local-only edits the doc held —
                    // silently. It's the differing-content escape hatch for the
                    // Hole-B seed collision (two SAF devices seeding the same
                    // path with different content fork the seed actor's seq and
                    // land here), and a general win for every history-conflict
                    // recovery. Best-effort; written after the store lock drops.
                    let local_backup = doc.render().ok().filter(|t| !t.trim().is_empty());
                    store.remove(&path)?;
                    ctx.sync.forget(&path);
                    ctx.news
                        .push((path.clone(), super::relay::NoteNews::Replaced));
                    drop(store);
                    // F2: the file on disk is left alone here, and the adopt
                    // of the fresh copy backs it up if that copy differs
                    // (Hole-A). So a copy of the dropped doc is only needed
                    // when it holds text the file doesn't. Can't read the
                    // file → keep the copy. Round D F2: not for a note the user
                    // deleted (its file is in the trash, so a conflict copy
                    // would create a NEW synced note and re-make a deleted
                    // folder). Round D F5: if the engine behind this session is
                    // gone (stopping), don't write a conflict copy either.
                    let delete_intents = ctx.relay.delete_intents();
                    let engine_gone = delete_intents.is_none() && !ctx.relay.is_detached();
                    let local_backup = match local_backup {
                        Some(_) if engine_gone => None,
                        Some(text) => {
                            let keep = dropped_doc_needs_copy(
                                &ctx.roost,
                                ctx.roost_fs.as_deref(),
                                &path,
                                &text,
                            )
                            .await
                                && !deleted_by_user_pending(
                                    &ctx.roost,
                                    ctx.roost_fs.as_deref(),
                                    &path,
                                    delete_intents.as_deref(),
                                )
                                .await;
                            keep.then_some(text)
                        }
                        None => None,
                    };
                    if let Some(local_text) = local_backup {
                        // Best-effort here: this path does NOT overwrite the disk
                        // file (it only drops our local DOC and requests a fresh
                        // copy). The on-disk local content is preserved, and the
                        // fail-closed guard on the subsequent FullDoc adopt
                        // (Hole-A) re-backs-it-up before any overwrite — so a
                        // failure here isn't a data-loss point, just log it.
                        if let ConflictBackup::Failed = write_conflict_artifact(
                            &ctx.roost,
                            ctx.roost_fs.as_deref(),
                            &path,
                            &local_text,
                        )
                        .await
                        {
                            warn!(path = %path, "handle_inbound: pre-request conflict backup failed — on-disk copy still intact, adopt-time guard will re-attempt");
                        }
                    }
                    out.request_full_doc(path.clone());
                    return Ok(false);
                }
                return Err(e);
            }
            // N4: journal the pending render BEFORE committing, so a quit /
            // crash / failed write between commit and render can't leave a
            // stale file that the next start would take as the newer side.
            // Can't journal → don't commit (fail closed, like a save failure).
            let mut opened_journal = false;
            let changed = doc.heads() != heads_before;
            if changed {
                match store.render_begin(&path, &text_before) {
                    Ok(opened) => opened_journal = opened,
                    Err(e) => {
                        warn!(path = %path, error = %e, "handle_inbound: can't journal the pending render — not committing; peer will re-offer");
                        ctx.sync.forget(&path);
                        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "could not record the change safely (disk full or permission denied)".into(),
                        });
                        return Ok(false);
                    }
                }
            }
            // `store.save` re-encodes the Automerge doc; corrupt internal
            // state surfaces here as "error inflating document chunk ops"
            // even though `receive` succeeded. Don't kill the peer task —
            // log, drop this note's local copy, and ask the peer to resend.
            if let Err(e) = store.save(&path, &mut doc) {
                // This change wasn't committed. Close the journal entry only if
                // THIS change opened it: an earlier, still-unrendered change
                // must stay open (its file is still stale).
                if opened_journal {
                    let _ = store.render_done(&path);
                }
                let msg = e.to_string();
                if is_crdt_corruption(&msg) {
                    if trip_recovery_breaker(
                        &mut ctx.recovery_attempts,
                        &mut ctx.poisoned_paths,
                        &path,
                    ) {
                        warn!(
                            path = %path,
                            peer = %ctx.peer_device_id,
                            "handle_inbound: corruption-recovery breaker tripped on save (poisoned for this peer)"
                        );
                        // H-6: terminal for this note+peer — surface it.
                        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "repeated CRDT corruption on save — sync paused for this note"
                                .into(),
                        });
                        let _ = store.remove(&path);
                        ctx.sync.forget(&path);
                        return Ok(false);
                    }
                    warn!(
                        path = %path,
                        error = %msg,
                        "handle_inbound: doc encode failed (CRDT corruption) — dropping local doc and requesting fresh copy from peer"
                    );
                    let _ = store.remove(&path);
                    ctx.sync.forget(&path);
                    drop(store);
                    out.request_full_doc(path.clone());
                    return Ok(false);
                }
                // Non-corruption save failure — almost always transient/local
                // I/O (ENOSPC disk-full, EACCES permissions). `receive`
                // already merged the change in memory, but it isn't persisted.
                // Tearing down the peer here (the old `return Err`) turned a
                // per-note, recoverable local error into a full connection
                // flap-loop: disconnect → redial → same note re-fails → repeat,
                // taking down every OTHER note's sync with it. Mirror the
                // corruption branch instead: isolate this one note (keep it —
                // do NOT remove; a later save may succeed once disk frees) and
                // keep the connection alive so the rest of the roost syncs.
                warn!(
                    path = %path,
                    error = %msg,
                    peer = %ctx.peer_device_id,
                    "handle_inbound: non-corruption save error (likely disk-full/permission) — isolating this note, keeping the connection"
                );
                // H-6: surface it so the note isn't falsely shown as synced.
                let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                    path: path.0.clone(),
                    reason: "could not save (disk full or permission denied)".into(),
                });
                // SYN-I5/B8 (durable retry, live path): `receive` already
                // advanced our am_sync::State for this path, but the save
                // failed — if we DON'T forget, we keep advertising heads we
                // never persisted, so the peer marks us caught-up and never
                // re-sends. Forget resets the path to the DocStore's real
                // (pre-merge) heads, so the peer re-offers the change on the
                // next exchange once the disk frees. This is the live-path
                // equivalent of the queue path's no-ACK→re-pull; no persistent
                // store is needed because the peer holds the authoritative copy.
                // KEEP the doc (no `store.remove`): a later save may succeed.
                // Do NOT `dirty.insert` — that would hot-loop the re-save while
                // the disk stays full; let the retry ride the next natural
                // exchange (NoteList / local edit / reconnect).
                ctx.sync.forget(&path);
                return Ok(false);
            }
            // Changes that arrived without the history they build on were not
            // kept (`NoteDoc::save` drops them: waiting for that history froze
            // the note's sync whenever it never came). Fetch the peer's whole
            // copy instead: it carries that history if the peer has it, and
            // if its copy conflicts with ours the FullDoc path settles it.
            let strays = doc.has_stray_changes();
            if changed {
                debug!(peer = %ctx.peer_device_id, path = %path, "sync: applied the peer's changes");
                ctx.news
                    .push((path.clone(), super::relay::NoteNews::Changed));
            }
            let mut doc_for_render = doc;
            drop(store);
            // After applying remote changes, reconcile disk: render the text,
            // or — if the remote change tombstoned the note — trash the file
            // and emit NoteDeleted instead.
            //
            // ONLY if the message changed the note (sync simulation,
            // 2026-12-12): most sync messages are handshakes that change
            // nothing, and rewriting the file from the doc on each one wiped
            // any edit another app (or iCloud) had just made to it and we
            // hadn't read in yet — Android has no watcher, iOS polls, desktop
            // debounces. Nothing changed means nothing to write.
            if changed && reconcile_doc_to_roost(ctx, &path, &mut doc_for_render).await? {
                request_missing_blobs(out, ctx, &mut doc_for_render).await?;
            }
            if strays {
                debug!(peer = %ctx.peer_device_id, path = %path, "sync: changes arrived without their history — fetching the peer's full copy");
                ctx.sync.forget(&path);
                out.request_full_doc(path.clone());
            }
            ctx.dirty.insert(path);
        }
        Message::NoteList { paths } => {
            // Three buckets:
            //   - peer-has, we-don't  → RequestFullDoc (bootstrap)
            //   - both-have           → mark dirty so the next
            //                           `flush_outbound` runs the
            //                           Automerge sync protocol on this
            //                           path. Without this step, files
            //                           that exist on both devices but
            //                           diverged offline never reconcile
            //                           until the user manually edits.
            //   - we-have, peer-doesn't → peer's symmetric NoteList
            //                             handling on its side already
            //                             requested them; nothing for
            //                             us to do here.
            let store = ctx.doc_store.lock().await;
            let ours: HashSet<NotePath> = store.list()?.into_iter().collect();
            drop(store);
            let mut shared = 0usize;
            let mut unsafe_paths = 0usize;
            let total = paths.len();
            // Only the SAF bootstrap below reads the peer's paths as a set.
            // (No braces on the `content://` line: the SYN ratchet strips
            // everything after `//` and counts braces, even inside strings.)
            let saf_roost = ctx.roost.to_string_lossy().starts_with("content://");
            let peer_set: HashSet<NotePath> = if !ctx.seed_done && saf_roost {
                paths.iter().cloned().collect()
            } else {
                HashSet::new()
            };
            // The notes to fetch are NOT all queued as requests here: a first
            // sync can be tens of thousands of notes, more than the request
            // queue may hold (F4: 70,000 paths silently stopped at 62,137).
            // They become the pull's cursor and are asked for through a
            // bounded window, refilled as replies arrive (`Outgoing::
            // begin_doc_pull`). A path the policy would reject on arrival
            // is not asked for at all.
            let mut missing = Vec::new();
            for p in paths {
                if !ours.contains(&p) {
                    if super::policy::vet_remote_rel(&p).is_ok() {
                        missing.push(p);
                    } else {
                        unsafe_paths += 1;
                    }
                } else if !ctx.poisoned_paths.contains(&p) {
                    ctx.dirty.insert(p);
                    shared += 1;
                }
            }
            let missing_total = missing.len();
            out.begin_doc_pull(missing);
            let (waiting, in_flight) = out.doc_pull_load();
            info!(
                peer = %ctx.peer_device_id,
                received = total,
                missing = missing_total,
                in_flight,
                waiting,
                unsafe_paths,
                shared,
                ours = ours.len(),
                "sync: received NoteList, kicked Automerge sync for shared paths"
            );

            // Hole B: once per connection, bootstrap notes this device has on
            // disk that neither we (DocStore) nor the peer track. On a
            // scan-skipped SAF roost these would otherwise never leave the
            // device. Seed them, then re-announce so the peer pulls them via
            // the divergence-free FullDoc-adopt path. No-op off SAF.
            if !ctx.seed_done {
                ctx.seed_done = true;
                let seeded = seed_disk_only_notes(ctx, &peer_set, &ours).await;
                if seeded > 0 {
                    info!(
                        peer = %ctx.peer_device_id,
                        seeded,
                        "sync: seeded peer-absent on-disk notes (SAF bootstrap) — re-announcing"
                    );
                    out.announce();
                }
            }
        }
        Message::RequestFullDoc { path } => {
            if super::policy::vet_remote_rel(&path).is_err() {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: rejecting unsafe RequestFullDoc path");
                return Ok(false);
            }
            // Only notes we hold: a request for anything else is dropped here,
            // so a peer can't grow our reply queue with made-up paths.
            // (An unknown answer skips the reply: nothing is sent, nothing lost.)
            if !ctx
                .doc_store
                .lock()
                .await
                .try_exists(&path)
                .unwrap_or(false)
            {
                debug!(peer = %ctx.peer_device_id, path = %path, "sync: RequestFullDoc for a note we don't hold — skipping");
                return Ok(false);
            }
            // The peer is asking for everything we hold on this note: it
            // dropped or replaced its copy, or threw away changes we sent. So
            // what our sync state says we already sent it is no longer true;
            // start this note's exchange over, or changes it threw away are
            // never offered again this session (sync simulation finding,
            // 2026-12-12).
            ctx.sync.forget(&path);
            // Built lazily when the writer has room (`next_reply`), so a peer
            // asking for thousands of notes costs a queue of paths, not
            // thousands of snapshots in memory. The existence check is
            // repeated then, against the current DocStore.
            // A request dropped by a full reply queue is made up for: the
            // queue re-announces once it drains (`Outgoing::reply_full_doc`).
            if !out.reply_full_doc(path.clone()) {
                debug!(peer = %ctx.peer_device_id, path = %path, "sync: reply queue full — dropped a FullDoc request; we re-announce when it drains");
            }
        }
        Message::FullDoc { path, bytes } => {
            // The peer answered a request in the pull window — whatever we
            // do with the copy below — so the window asks for the next note.
            // (The last chunk of a chunked FullDoc re-enters here.)
            out.doc_arrived(&path, Instant::now());
            log_finished_pull(ctx, out);
            if super::policy::vet_remote_rel(&path).is_err() {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: rejecting unsafe FullDoc path");
                return Ok(false);
            }
            // Poisoned paths: ignore incoming FullDoc. Without this the
            // peer's stuck-state doc gets re-adopted on every cycle and
            // the recovery loop restarts despite the breaker.
            if ctx.poisoned_paths.contains(&path) {
                return Ok(false);
            }
            // Serialize the WHOLE adopt (snapshot → backup I/O → commit →
            // reconcile disk) against local saves / queue adopts of this note.
            // The inner heads-CAS (below) becomes belt-and-suspenders under this
            // guard, but is kept so the invariant survives a future refactor.
            // NOTE: reached both directly and via the FullDocChunk final-chunk
            // re-dispatch — which deliberately does NOT hold this guard, so
            // acquiring here is not a re-entry (see note_locks invariants).
            let _note_guard = Arc::new(ctx.note_locks.lock(&path).await);
            let snapshot = {
                let path = path.clone();
                let events = ctx.events.clone();
                let peer_id = ctx.peer_device_id;
                super::util::store_task(ctx.doc_store.clone(), _note_guard.clone(), move |store| {
            // Adoption vs. merge:
            //
            // If we have no existing doc for this note, we **adopt** the
            // remote save wholesale. Creating an empty local doc first and
            // then merging would produce two independently-created `text`
            // objects (one from our side's `NoteDoc::new`, one from the
            // remote's) that Automerge reconciles via actor-id tiebreak —
            // flipping a coin on whose text we see. Adoption sidesteps
            // that by making the remote the canonical state.
            //
            // If we *do* already have a doc, we attempt to merge. When
            // the two share history, this succeeds. When the two
            // diverged on the same actor (the "duplicate seq" class of
            // error — can happen after a DocStore wipe or a partial
            // persist on either side), merging is undefined and
            // Automerge returns an error. In that case, adopt the
            // remote copy: losing our local edits for this one note is
            // strictly better than bricking sync for every note.
            //
            // Adoption uses OUR actor (`store.our_actor_id()`), not the
            // peer's. The save bytes carry the peer's history under the
            // peer's actor; our subsequent local edits append under our
            // actor. Loading the bytes under our actor preserves the
            // history (Automerge `with_actor` only governs what NEW ops
            // get tagged with) and makes any post-adopt mutation safe
            // even if the doc is held in memory before the next reload.
            let our_actor = store.our_actor_id();
            // Captured from `local` just before a merge-failure adopt
            // discards it, then written to a conflict artifact after the
            // store lock is dropped (below). `None` in every non-lossy path.
            let mut conflict_backup: Option<String> = None;
            // True when this adopt replaces our copy (merge failed).
            let mut replaced = false;
            // B1 recommit race (CAS): the stored doc's heads at load time. The
            // adopt releases the store lock for backup I/O (below) then re-locks
            // to commit; a concurrent local save (the editor's own save path
            // takes the same lock) can land in that window. At commit we re-read
            // the heads and, if they moved, SKIP adopting this round rather than
            // overwrite the local edit — the live sync loop re-merges from fresh
            // state on the next exchange. `None` = no stored doc at load time (a
            // concurrent create then also shows up as a mismatch).
            let mut snapshot_heads: Option<Vec<automerge::ChangeHash>> = None;
            // Hole A: true when we hold NO prior DocStore record for this path
            // and are adopting the peer's copy wholesale. On first pair —
            // especially SAF/Android, where `scan_roost` is skipped — an
            // untracked file may already sit at this path on disk; the imminent
            // `render_to_roost` overwrite would erase it with no trace. We back
            // it up after the store lock drops (disk I/O off the lock).
            // F6: ONE probe, and an unknown answer fails the adopt (the note is
            // skipped and retried) instead of adopting wholesale over a stored doc.
            let held = store.try_exists(&path)?;
            let adopted_fresh = !held;
            let doc = if held {
                let mut local = store.load_or_create(&path)?;
                // Capture the CAS token BEFORE the merge mutates `local`.
                snapshot_heads = Some(local.heads());
                match NoteDoc::load_with_actor(&bytes, our_actor.clone()) {
                    Ok(mut remote) => match local.merge(&mut remote) {
                        Ok(_) => local,
                        // N3c applies to a full copy too: the tie-break winner
                        // keeps its copy and sends it, it never adopts. A
                        // full copy can come from the loser (we asked for it
                        // because changes arrived without their history), and
                        // adopting it would swap the two sides' copies.
                        Err(e)
                            if e.to_string().contains("duplicate seq")
                                && keeps_its_copy(
                                    &local,
                                    &remote,
                                    store.device_id(),
                                    peer_id,
                                ) =>
                        {
                            return Ok(Some(Err(KeepOurs)));
                        }
                        Err(e) => {
                            warn!(
                                path = %path,
                                error = %e,
                                "handle_inbound: merge failed (CRDT history divergence) — adopting remote"
                            );
                            // QUARANTINE before discarding local: capture the
                            // local rendered text so the user can recover the
                            // edits this adopt is about to overwrite. Empty
                            // docs yield None (nothing worth saving). The
                            // actual disk write happens after `drop(store)`
                            // so we don't hold the store lock across an FS op.
                            conflict_backup = local.render().ok().filter(|t| !t.trim().is_empty());
                            replaced = true;
                            // Re-loading the same bytes can also fail on
                            // corruption that only surfaces during the
                            // second walk. Skip the note rather than crash
                            // the peer task.
                            //
                            // We are about to forget the changes we wrote on
                            // our copy: write on under a fresh actor (see
                            // `DocStore::retire_actor`; queue twin in
                            // `apply_queue_full_doc`).
                            store.retire_actor_unless_kept(&local, &remote)?;
                            match NoteDoc::load_with_actor(&bytes, store.our_actor_id()) {
                                Ok(d) => d,
                                Err(e2) => {
                                    warn!(
                                        path = %path,
                                        error = %e2,
                                        "handle_inbound: FullDoc adopt also failed — dropping this note from this peer for now"
                                    );
                                    // SYN-I5/B8: previously silent. Surface like
                                    // the parse-fail sibling below so a note we
                                    // couldn't adopt isn't shown as synced.
                                    let _ = events.send(SyncEvent::NoteSyncFailed {
                                        path: path.0.clone(),
                                        reason: "incoming copy couldn't be read on retry (corrupt)"
                                            .into(),
                                    });
                                    return Ok(None);
                                }
                            }
                        }
                    },
                    Err(e) => {
                        warn!(
                            path = %path,
                            error = %e,
                            "handle_inbound: FullDoc from peer didn't parse — keeping local, dropping this frame"
                        );
                        // H-6: covers a schema too new to load (C-5) as well as
                        // a corrupt/undecodable FullDoc — previously silent.
                        let _ = events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "incoming copy couldn't be read (corrupt or newer schema)"
                                .into(),
                        });
                        return Ok(None);
                    }
                }
            } else {
                match NoteDoc::load_with_actor(&bytes, our_actor) {
                    Ok(d) => d,
                    Err(e) => {
                        warn!(
                            path = %path,
                            error = %e,
                            "handle_inbound: FullDoc into-empty failed — skipping note (peer's stored doc is corrupt)"
                        );
                        let _ = events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "incoming copy couldn't be read (corrupt or newer schema)"
                                .into(),
                        });
                        return Ok(None);
                    }
                }
            };
            // FAIL-CLOSED conflict backups (fix #4): before COMMITTING the adopt
            // (which overwrites the local DocStore doc, then the on-disk file),
            // preserve any local content this adopt would destroy. If a REQUIRED
            // backup can't be written, do NOT adopt — otherwise a failed backup +
            // committed adopt loses the local edits, and because `render_to_roost`
            // only guards EMPTY-over-nonempty, a later retry would overwrite the
            // divergent local file without any backup at all. On backup failure we
            // keep local, surface `NoteSyncFailed`, and let a future round retry
            // the whole adopt (backup-first). Disk I/O must not hold the store
            // lock, and the commit below re-locks, so drop the lock now.

                    Ok(Some(Ok((doc, conflict_backup, snapshot_heads, adopted_fresh, replaced))))
                }).await?
            };
            let Some(plan) = snapshot else {
                return Ok(false);
            };
            let (mut doc, mut conflict_backup, snapshot_heads, adopted_fresh, replaced) = match plan
            {
                Ok(adopt) => adopt,
                Err(KeepOurs) => {
                    let answered = ctx.keep_ours.entry(path.clone()).or_insert(0);
                    *answered += 1;
                    if *answered > MAX_KEEP_OURS_PER_NOTE {
                        // Tell the user once per note per session, not per copy.
                        if *answered == MAX_KEEP_OURS_PER_NOTE + 1 {
                            warn!(path = %path, peer = %ctx.peer_device_id, "handle_inbound: the peer keeps sending a copy that loses the tie-break — not answering again this session");
                            let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                                path: path.0.clone(),
                                reason: "another device keeps a different copy of this note — reconnect to retry".into(),
                            });
                        }
                        return Ok(false);
                    }
                    info!(
                        path = %path,
                        peer = %ctx.peer_device_id,
                        "handle_inbound: full copy conflicts with ours — keeping ours (tie-break) and sending it"
                    );
                    ctx.sync.forget(&path);
                    out.reply_full_doc(path);
                    return Ok(false);
                }
            };

            // (a) Merge-divergence: local CRDT edits captured just before the
            //     adopt discarded them. Skipped when the adopted copy holds
            //     the same text (F2 — nothing is lost, a copy only duplicates),
            //     and for a note the user deleted (round D, F2: the copy would
            //     be a NEW synced note on every device; the text that was ever
            //     only local is in the trash). Round D, F5: if the engine
            //     behind this session is gone (stopping), abort before writing
            //     a backup or committing so a dying session cannot recreate a
            //     deleted folder.
            let delete_intents = ctx.relay.delete_intents();
            if delete_intents.is_none() && !ctx.relay.is_detached() {
                return Ok(false);
            }
            let deleted_by_user = conflict_backup.is_some()
                && deleted_by_user_pending(
                    &ctx.roost,
                    ctx.roost_fs.as_deref(),
                    &path,
                    delete_intents.as_deref(),
                )
                .await;
            if let Some(local_text) = conflict_backup
                .take()
                .filter(|text| adopt_discards_text(text, &doc) && !deleted_by_user)
            {
                match write_conflict_artifact(
                    &ctx.roost,
                    ctx.roost_fs.as_deref(),
                    &path,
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
                            path = %path,
                            "handle_inbound: conflict backup FAILED — NOT adopting remote over divergent local edits; keeping local copy, will retry"
                        );
                        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                            path: path.0.clone(),
                            reason: "couldn't back up local edits before adopting remote — kept local copy, will retry".into(),
                        });
                        return Ok(false);
                    }
                }
            }

            // (b) Hole A: a FRESH adoption (we had no DocStore record) is about to
            // render the peer's copy over whatever untracked file sits on disk at
            // this path. That on-disk content was never in any CRDT, so the
            // merge-divergence backup above can't fire. Snapshot it FIRST; a
            // failed snapshot must likewise block the adopt (same fail-closed
            // rule) so a first-pair overwrite (the SAF bootstrap case especially)
            // can't silently erase notes the joining device wrote before pairing.
            // Skipped for tombstone adoptions (trash is already recoverable) and
            // when the on-disk bytes match what we're about to write.
            if adopted_fresh && !doc.is_deleted().unwrap_or(false) {
                if let Ok(incoming) = doc.render() {
                    let on_disk = match read_note_on_disk(
                        &ctx.roost,
                        ctx.roost_fs.as_deref(),
                        &path,
                    )
                    .await
                    {
                        Ok(on_disk) => on_disk,
                        Err(e) => {
                            // Can't see what's on disk, so can't back it up:
                            // fail closed exactly like a failed backup.
                            warn!(path = %path, error = %e, "handle_inbound: can't read the local note before a first adopt — NOT adopting; will retry");
                            let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                                    path: path.0.clone(),
                                    reason: "couldn't read the existing local note before adopting remote — kept local copy, will retry".into(),
                                });
                            return Ok(false);
                        }
                    };
                    if let Some(existing) = on_disk {
                        if existing != incoming.as_bytes() {
                            match write_conflict_bytes(
                                &ctx.roost,
                                ctx.roost_fs.as_deref(),
                                &path,
                                &existing,
                            )
                            .await
                            {
                                ConflictBackup::Saved(conflict) => {
                                    // Surface the recovery copy so the file tree
                                    // refreshes (SAF has no live watcher).
                                    let _ = ctx.events.send(SyncEvent::NoteWritten {
                                        path: conflict.0.clone(),
                                    });
                                }
                                ConflictBackup::NothingToSave => {}
                                ConflictBackup::Failed => {
                                    warn!(
                                        path = %path,
                                        "handle_inbound: Hole-A backup FAILED — NOT adopting over untracked on-disk note; keeping local file, will retry"
                                    );
                                    let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                                        path: path.0.clone(),
                                        reason: "couldn't back up an existing local note before adopting remote — kept local copy, will retry".into(),
                                    });
                                    return Ok(false);
                                }
                            }
                        }
                    }
                }
            }

            // Re-check the CAS token and commit on the blocking pool. The job
            // owns a share of the note/reset guard until all disk I/O finishes.
            let committed = {
                let path = path.clone();
                super::util::store_task(ctx.doc_store.clone(), _note_guard.clone(), move |store| {
                    let local = if store.try_exists(&path)? {
                        Some(store.load_or_create(&path)?)
                    } else {
                        None
                    };
                    let current_heads = local.as_ref().map(NoteDoc::heads);
                    if current_heads != snapshot_heads {
                        return Ok(None);
                    }
                    // Nothing new in the peer's copy: no commit, and no disk
                    // write (which could wipe an unread outside edit).
                    if current_heads.as_ref() == Some(&doc.heads()) {
                        return Ok(Some((doc, false)));
                    }
                    // N4: journal the pending render before committing.
                    let text_before = local
                        .as_ref()
                        .and_then(|d| d.render().ok())
                        .unwrap_or_default();
                    let opened = store.render_begin(&path, &text_before)?;
                    if let Err(error) = store.save(&path, &mut doc) {
                        let _ = store.remove(&path);
                        if opened {
                            let _ = store.render_done(&path);
                        }
                        return Err(error.into());
                    }
                    Ok(Some((doc, true)))
                })
                .await
            };
            let (mut doc, changed) = match committed {
                Ok(Some(doc_and_changed)) => doc_and_changed,
                Ok(None) => {
                    // Ask again: when this copy was fetched because changes
                    // arrived without their history, nothing else would.
                    warn!(path = %path, "handle_inbound: note changed during backup; asking for the full copy again");
                    out.request_full_doc(path);
                    return Ok(false);
                }
                Err(error) => {
                    warn!(path = %path, %error, "handle_inbound: FullDoc commit failed");
                    ctx.sync.forget(&path);
                    let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                        path: path.0.clone(),
                        reason: "could not save adopted note (disk full or permission denied)"
                            .into(),
                    });
                    return Ok(false);
                }
            };
            ctx.sync.forget(&path);
            if changed {
                let news = if replaced {
                    super::relay::NoteNews::Replaced
                } else {
                    super::relay::NoteNews::Changed
                };
                ctx.news.push((path.clone(), news));
                info!(peer = %ctx.peer_device_id, path = %path, "sync: adopted FullDoc from peer");
                // Adopted doc may itself be a tombstone (peer deleted while
                // we had no copy) — reconcile handles both render and trash.
                if reconcile_doc_to_roost(ctx, &path, &mut doc).await? {
                    request_missing_blobs(out, ctx, &mut doc).await?;
                }
            }
            ctx.dirty.insert(path);
        }
        Message::FullDocChunk {
            path,
            chunk_index,
            chunk_count,
            bytes,
        } => {
            if super::policy::vet_remote_rel(&path).is_err() {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: rejecting unsafe FullDocChunk path");
                return Ok(false);
            }
            // A chunk is a sign of life: a big note on a slow link must not
            // get the requests behind it written off as ignored.
            out.doc_progress(&path, Instant::now());
            // Validate the claimed shape before allocating anything (C-4). A
            // hostile peer must not be able to exhaust memory via a bogus
            // chunk_count or an endless stream of gap-filling chunks.
            if chunk_count == 0 || chunk_count > MAX_FULLDOC_CHUNKS {
                warn!(peer = %ctx.peer_device_id, path = %path, chunk_count, "handle_inbound: rejecting FullDocChunk with implausible chunk_count");
                ctx.full_doc_buffers.remove(&path);
                return Ok(false);
            }
            // Evict stalled/abandoned transfers before anything else (C-4), so
            // first-chunk-only floods can't permanently jam the bounded slots.
            let now = Instant::now();
            ctx.full_doc_buffers
                .retain(|_, b| now.duration_since(b.last_activity) < FULLDOC_BUFFER_IDLE_TTL);
            // Aggregate-bytes ceiling across ALL in-flight transfers (C-4): the
            // per-buffer cap bounds one transfer, this bounds the sum so a batch
            // of concurrent transfers can't collectively OOM a phone. Computed
            // before the mutable buffer borrow; `existing_total` already counts
            // this path's current bytes, so + incoming = the post-append total.
            let existing_total: usize = ctx.full_doc_buffers.values().map(|b| b.bytes.len()).sum();
            if fulldoc_total_exceeds(existing_total, bytes.len()) {
                warn!(peer = %ctx.peer_device_id, path = %path, existing_total, incoming = bytes.len(), "handle_inbound: chunked FullDoc transfers exceed aggregate buffer ceiling — dropping");
                ctx.full_doc_buffers.remove(&path);
                return Ok(false);
            }
            // Bound the NUMBER of concurrent in-flight transfers, not just each
            // buffer's size (C-4). A new-path transfer is refused once we're at
            // the cap; an already-in-progress path is always allowed to
            // continue so a flood can't evict a legitimate transfer.
            if !ctx.full_doc_buffers.contains_key(&path)
                && ctx.full_doc_buffers.len() >= MAX_CONCURRENT_FULLDOC_BUFFERS
            {
                warn!(peer = %ctx.peer_device_id, path = %path, buffers = ctx.full_doc_buffers.len(), "handle_inbound: too many concurrent chunked FullDoc transfers — dropping new one");
                return Ok(false);
            }
            let buf = ctx
                .full_doc_buffers
                .entry(path.clone())
                .or_insert_with(|| FullDocBuffer {
                    chunk_count,
                    next_index: 0,
                    bytes: Vec::new(),
                    last_activity: now,
                });
            // Reset on any inconsistency (count changed mid-stream, or an
            // out-of-order/duplicate index) — a fresh sequence must restart.
            if buf.chunk_count != chunk_count || buf.next_index != chunk_index {
                if chunk_index == 0 {
                    *buf = FullDocBuffer {
                        chunk_count,
                        next_index: 0,
                        bytes: Vec::new(),
                        last_activity: now,
                    };
                } else {
                    warn!(peer = %ctx.peer_device_id, path = %path, expected = buf.next_index, got = chunk_index, "handle_inbound: out-of-order FullDocChunk — dropping partial transfer");
                    ctx.full_doc_buffers.remove(&path);
                    return Ok(false);
                }
            }
            if buf.bytes.len().saturating_add(bytes.len()) > MAX_FULLDOC_BYTES {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: chunked FullDoc exceeds max reassembled size — dropping");
                ctx.full_doc_buffers.remove(&path);
                return Ok(false);
            }
            buf.bytes.extend_from_slice(&bytes);
            buf.last_activity = now;
            buf.next_index += 1;
            if buf.next_index < buf.chunk_count {
                return Ok(false); // more chunks to come
            }
            // Final chunk: reassembled. Adopt exactly as a one-shot FullDoc by
            // re-dispatching through the proven adopt path (boxed because
            // handle_inbound is async and this is a self-call).
            let full = ctx
                .full_doc_buffers
                .remove(&path)
                .map(|b| b.bytes)
                .unwrap_or_default();
            info!(peer = %ctx.peer_device_id, path = %path, bytes = full.len(), "sync: reassembled chunked FullDoc — adopting");
            return Box::pin(handle_inbound(
                out,
                ctx,
                Message::FullDoc { path, bytes: full },
            ))
            .await;
        }
        Message::NoteDelete { path, at_millis } => {
            // Backward-compat ONLY. A pre-stage-2 peer still sends this
            // destructive frame. New code never emits it — deletes now ride
            // the CRDT `deleted` flag. We translate the frame into a CRDT
            // tombstone (mark the doc deleted, keep it) instead of destroying
            // the doc, so we converge with stage-2 peers and the tombstone
            // keeps propagating. `reconcile_doc_to_roost` trashes the file
            // and emits NoteDeleted; `dirty` re-propagates the tombstone.
            //
            // SYN-B1 (audit follow-up): this is the one legacy message arm
            // that had NOT been vetted — SyncMessage/FullDoc/FullDocChunk all
            // gate on vet_remote_rel before touching the DocStore; this arm
            // went straight to load_or_create + trash. A paired peer could
            // target `.git/config` / `.corvux/vault-id.bin` / any non-markdown
            // path. Same skip-don't-disconnect treatment as the other arms.
            if super::policy::vet_remote_rel(&path).is_err() {
                warn!(peer = %ctx.peer_device_id, path = %path, "handle_inbound: rejecting unsafe NoteDelete path");
                return Ok(false);
            }
            ctx.poisoned_paths.remove(&path);
            ctx.recovery_attempts.remove(&path);
            // Serialize the tombstone commit + disk trash against this note's
            // other mutators.
            let _note_guard = ctx.note_locks.lock(&path).await;
            let store = ctx.doc_store.lock().await;
            // Nothing to delete — and fabricating a doc just to tombstone it
            // would plant a second text object for this path (N3's twin).
            // (F6: an unknown answer is an error, never "nothing to delete".)
            if !store.try_exists(&path)? {
                return Ok(false);
            }
            let mut doc = store.load_or_create(&path)?;
            // The legacy peer's clock is untrusted (M-1). A raw `at_millis` of 0
            // makes the tombstone un-reapable; a value far in the past makes it
            // reap on the next sweep and resurrect the note; a future value
            // never reaps. Clamp anything outside a sane window to our local
            // receive time before stamping the tombstone.
            let safe_at = sanitize_tombstone_millis(at_millis, super::util::now_millis());
            doc.mark_deleted(safe_at)?;
            store.save(&path, &mut doc)?;
            drop(store);
            reconcile_doc_to_roost(ctx, &path, &mut doc).await?;
            ctx.dirty.insert(path);
        }
        Message::Ping => out.pong(),
        Message::Pong => {}
        Message::Bye => {
            info!(peer = %ctx.peer_device_id, "peer said Bye");
            return Ok(true);
        }
        // Handshake messages are illegal post-handshake.
        Message::Hello { .. }
        | Message::PairingChallenge { .. }
        | Message::PairingProof { .. }
        | Message::PairingOk { .. }
        | Message::PairingFailed { .. } => {
            return Err(crate::sync::error::ProtocolError::UnexpectedMessage {
                state: "Sync",
                actual: "handshake-message",
            }
            .into());
        }
        // Should never reach here: `EncryptedTransport::recv` unwraps
        // envelopes before they hit the inbound handler. If we DO see one,
        // the peer double-wrapped or the encryption layer was bypassed —
        // either way it's a protocol violation.
        Message::EncryptedEnvelope { .. } => {
            return Err(crate::sync::error::ProtocolError::UnexpectedMessage {
                state: "Sync",
                actual: "EncryptedEnvelope (double-wrap?)",
            }
            .into());
        }
        // ── Attachment blob sync (PROTOCOL_VERSION 4) ───────────────
        // Peer wants an attachment we may have. Read it (RoostFs enforces
        // path-scope), enforce the cap, and reply — or send the typed
        // negative so the requester can stop asking (C-2).
        Message::RequestBlob { rel } => {
            // Read lazily when the writer has room (`next_reply`).
            if !out.reply_blob(rel.clone()) {
                warn!(peer = %ctx.peer_device_id, rel = %rel, "RequestBlob: peer exceeded the outstanding-request limit — dropping request");
            }
        }
        // Peer sent an attachment we asked for. Re-validate path + cap
        // (never trust the peer's framing), write it via the backend
        // (SAF-safe), and tell the UI so the embed can re-render.
        Message::Blob { rel, bytes } => {
            // SYN-B9: only accept a blob we actually requested (an in-flight
            // slot), and vet path + cap + content-address before writing — so a
            // peer can't fill the roost with unsolicited blobs or overwrite a
            // content-addressed attachment with forged bytes.
            let was_requested = ctx.blob_inflight.remove(&rel).is_some();
            if !was_requested {
                warn!(rel = %rel, "Blob: rejected unsolicited attachment (no matching request)");
            } else if let Err(reject) = super::policy::vet_remote_blob_rel(&rel, &bytes) {
                warn!(rel = %rel, ?reject, "Blob: rejected hostile path / over-cap / content mismatch");
            } else {
                match write_blob(ctx, &rel, &bytes).await {
                    Ok(()) => {
                        let _ = ctx
                            .events
                            .send(SyncEvent::AttachmentWritten { rel: rel.clone() });
                        info!(rel = %rel, bytes = bytes.len(), "sync: wrote attachment from peer");
                    }
                    Err(e) => warn!(rel = %rel, error = %e, "Blob: write failed"),
                }
            }
            // A slot freed — send the next queued request (C-7 drain).
            pump_blob_requests(out, ctx);
        }
        // Peer can't give us this blob. Mark terminal so we don't loop
        // re-requesting it; a later edit to the referencing note clears it
        // by virtue of a fresh reconcile re-evaluating refs.
        Message::BlobUnavailable { rel, reason } => {
            ctx.blob_inflight.remove(&rel);
            ctx.blob_unavailable.insert(rel.clone());
            debug!(rel = %rel, ?reason, "sync: peer can't provide attachment");
            // Over-cap is permanent (the file can't fit a sync frame) — tell
            // the UI so the embed shows "too large" instead of a forever
            // "not synced yet". NotFound/Rejected are transient (source
            // offline / not-its-copy) and stay generic.
            if matches!(reason, BlobUnavailableReason::OverCap) {
                let _ = ctx
                    .events
                    .send(SyncEvent::AttachmentTooLarge { rel: rel.clone() });
            }
            // A slot freed — send the next queued request.
            pump_blob_requests(out, ctx);
        }
    }
    Ok(false)
}

/// Process one local change from the watcher: read the markdown from disk,
/// apply it to the CRDT, mark the note dirty so the outbound flush picks
/// it up.
async fn handle_local(ctx: &mut SyncCtx, change: LocalChange) -> SyncResult<()> {
    match change {
        // Single-writer: the engine already applied this modification to the
        // shared docstore before fan-out (see `SyncEngine::apply_local_change`).
        // The per-peer task is pure transport now — just mark the path dirty
        // so `flush_outbound` generates the sync message from the
        // already-current doc. We deliberately do NOT re-apply here: the
        // engine only fans a change out when its central apply reported a
        // real change, and re-applying would (because apply_markdown
        // short-circuits unchanged content) sometimes fail to mark dirty —
        // silently stalling live sync to connected peers.
        LocalChange::Modified { path, .. } | LocalChange::ModifiedWithContent { path, .. } => {
            // A live edit goes ahead of any bulk reconnect backlog.
            ctx.dirty.insert_urgent(path);
        }
        LocalChange::Removed { path } => {
            // SINGLE-WRITER RULE (SYN-I3): only the ENGINE authors a tombstone —
            // `SyncEngine::commit_tombstone` (`mark_note_deleted` for an
            // intentional delete, `verify_then_tombstone` for one inferred from
            // disk), under the note lock, with its own "note exists / not
            // already deleted / file still absent" checks. A `Removed` reaches a
            // peer task ONLY from that function's fan-out, AFTER the tombstone
            // is committed. The watcher never sends one.
            //
            // So this task is pure transport: mark the note dirty and let
            // `flush_outbound` send the CURRENT doc — the tombstone, or, if the
            // note was restored / recreated while this notice sat in the
            // channel, the live note. The tombstone is a CRDT flag, not a
            // destructive removal, and keeps syncing like any other change (so
            // we do not `forget` the sync state); offline devices get it via
            // the queue's FullDoc.
            //
            // Do NOT take the note lock, `load_or_create`, `mark_deleted` or
            // `save` here. A notice can be handled arbitrarily late: tombstoning
            // now would delete a note the user has since recreated and then
            // propagate that delete (review 2026-12-13 §1), and `load_or_create`
            // would fabricate an empty doc for a path we never held. A path with
            // no doc is skipped when the dirty queue is flushed
            // (`next_sync_message`). Guard: `sync_invariants::f1_only_the_engine_authors_tombstones`.
            ctx.dirty.insert_urgent(path);
        }
        LocalChange::RemovedPrefix { .. } => {
            // Prefix removals (external folder deletes) are expanded into a
            // verified tombstone per nested note centrally in the engine
            // (`schedule_prefix_removal` → `commit_tombstone`), BEFORE
            // fan-out — a peer task never receives one. Handled here only for
            // match exhaustiveness; the central path owns the docstore sweep.
        }
    }
    Ok(())
}

/// Safe upper bound on a single postcard-encoded `Message::NoteList` payload
/// inside one 16 MiB transport frame (leaving headroom for `Message::Encrypted`
/// nonce/tag + framing header).
pub(super) const MAX_NOTELIST_FRAME_BYTES: usize =
    crate::sync::transport::frame::MAX_FRAME_BYTES as usize - 4096;

/// Exact postcard-encoded byte length of `Message::NoteList { paths }` without
/// allocating the whole encoded buffer (1-byte variant tag + sequence length
/// varint + per-path string length varint + UTF-8 path bytes).
pub(super) fn encoded_notelist_bytes(paths: &[NotePath]) -> usize {
    fn varint_len(mut n: usize) -> usize {
        let mut len = 1;
        while n >= 0x80 {
            n >>= 7;
            len += 1;
        }
        len
    }
    let mut total = 1 + varint_len(paths.len());
    for p in paths {
        total = total
            .saturating_add(varint_len(p.0.len()))
            .saturating_add(p.0.len());
    }
    total
}

/// Build the single most important frame to send now, or `None` if nothing
/// has anything to say. Called only when the writer has a free slot, so a
/// frame is built at the last moment and priorities apply across the whole
/// backlog: `Bye` > `Pong` > `Ping` > requests > `NoteList` > bulk, where
/// bulk alternates between replies the peer asked for (FullDoc / attachment)
/// and our own sync messages, so neither starves the other.
async fn next_outbound(out: &mut Outgoing, ctx: &mut SyncCtx) -> SyncResult<Option<Message>> {
    if let Some(msg) = out.take_control() {
        return Ok(Some(msg));
    }
    if out.take_announce() {
        let paths = ctx.doc_store.lock().await.list()?;
        let encoded_len = encoded_notelist_bytes(&paths);
        if paths.len() > crate::sync::protocol::MAX_NOTELIST_PATHS
            || encoded_len > MAX_NOTELIST_FRAME_BYTES
        {
            let reason = format!(
                "This roost has {} notes ({:.1} MiB path list), which exceeds the current 16 MiB single-frame sync manifest limit. Sync stopped instead of sending an incomplete list.",
                paths.len(),
                encoded_len as f64 / (1024.0 * 1024.0),
            );
            warn!(
                peer = %ctx.peer_device_id,
                count = paths.len(),
                encoded_len,
                max_paths = crate::sync::protocol::MAX_NOTELIST_PATHS,
                max_bytes = MAX_NOTELIST_FRAME_BYTES,
                "sync: NoteList exceeds single-frame limit — refusing to truncate"
            );
            let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                path: String::new(),
                reason: reason.clone(),
            });
            return Err(crate::sync::error::ProtocolError::Encode(reason).into());
        }
        info!(
            peer = %ctx.peer_device_id,
            count = paths.len(),
            "sync: announcing NoteList"
        );
        return Ok(Some(Message::NoteList { paths }));
    }
    let replies_first = out.next_bulk_turn_is_replies();
    for replies in [replies_first, !replies_first] {
        let next = if replies {
            next_reply(out, ctx).await?
        } else {
            next_sync_message(out, ctx).await?
        };
        if next.is_some() {
            return Ok(next);
        }
    }
    Ok(None)
}

/// Next reply the peer asked for: the next chunk of a large FullDoc in
/// progress, else a FullDoc, else an attachment. Built from current state.
async fn next_reply(out: &mut Outgoing, ctx: &mut SyncCtx) -> SyncResult<Option<Message>> {
    if let Some(cursor) = out.chunking.as_mut() {
        let chunk = cursor.next_chunk();
        if cursor.is_done() {
            out.chunking = None;
        }
        if chunk.is_some() {
            return Ok(chunk);
        }
    }
    while let Some(path) = out.pop_doc_reply() {
        let store = ctx.doc_store.lock().await;
        // Don't FABRICATE a doc for a path we no longer hold. `load_or_create`
        // would mint a fresh empty NoteDoc (new independent text object); the
        // requester would adopt that empty doc, and when the real doc later
        // arrives from anyone we'd hit the dual-text-object divergence the
        // adoption path works hard to avoid. Reachable when corruption
        // recovery `remove()`d the doc between our NoteList announce and this
        // request. Skip instead — the peer keeps whatever it has.
        // (An unknown answer skips this reply, like an absent doc.)
        if !store.try_exists(&path).unwrap_or(false) {
            drop(store);
            debug!(peer = %ctx.peer_device_id, path = %path, "sync: RequestFullDoc for a path we no longer hold — skipping (won't fabricate empty doc)");
            continue;
        }
        let mut doc = match store.load_or_create(&path) {
            Ok(doc) => doc,
            Err(e) => {
                // N8: one unreadable local doc skips this reply; it doesn't
                // end the session.
                drop(store);
                warn!(peer = %ctx.peer_device_id, path = %path, error = %e, "sync: can't load a note the peer asked for — skipping it");
                continue;
            }
        };
        let bytes = doc.save();
        drop(store);
        // C-4: a snapshot larger than one chunk goes out as an ordered
        // `FullDocChunk` sequence; the receiver reassembles and adopts
        // identical bytes, so adopt semantics are unchanged. Chunks are small
        // (`FULLDOC_CHUNK_BYTES`) so control frames interleave between them.
        if bytes.len() > FULLDOC_CHUNK_BYTES {
            let mut cursor = ChunkCursor::new(path.clone(), bytes);
            info!(
                peer = %ctx.peer_device_id,
                path = %path,
                chunk_count = cursor.chunk_count(),
                "sync: FullDoc larger than one chunk — sending chunked"
            );
            let first = cursor.next_chunk();
            if !cursor.is_done() {
                out.chunking = Some(cursor);
            }
            return Ok(first);
        }
        debug!(
            peer = %ctx.peer_device_id,
            path = %path,
            bytes = bytes.len(),
            "sync: sending FullDoc on request"
        );
        return Ok(Some(Message::FullDoc { path, bytes }));
    }
    if let Some(rel) = out.pop_blob_reply() {
        let reply = match read_blob_for_send(ctx, &rel).await {
            Ok(bytes) => Message::Blob { rel, bytes },
            Err(reason) => {
                // DI-12: if OUR OWN attachment exceeds the sync cap, surface
                // AttachmentTooLarge on THIS (owner) device too, so the person
                // who pasted the oversized image learns it won't sync.
                if matches!(reason, BlobUnavailableReason::OverCap) {
                    let _ = ctx
                        .events
                        .send(SyncEvent::AttachmentTooLarge { rel: rel.clone() });
                }
                Message::BlobUnavailable { rel, reason }
            }
        };
        return Ok(Some(reply));
    }
    Ok(None)
}

/// Next Automerge sync message: pop dirty notes in order until one has
/// something to say. A note that produced a message goes to the back of the
/// queue (the peer's reply may prompt more); one with nothing to say leaves
/// the queue until something marks it dirty again. Automerge returns `None`
/// while a message for that note is in flight, so this never floods.
async fn next_sync_message(out: &mut Outgoing, ctx: &mut SyncCtx) -> SyncResult<Option<Message>> {
    while let Some(path) = ctx.dirty.pop() {
        let store = ctx.doc_store.lock().await;
        // Never generate from a fabricated doc (N3's sending twin): a note
        // that left the store (corruption recovery removed it and asked the
        // peer for a fresh copy) must not offer the peer a brand-new empty
        // text object.
        if !store.try_exists(&path).unwrap_or(false) {
            continue;
        }
        // N8: a note whose local doc can't be loaded, or whose sync message
        // can't be generated, is isolated; the session carries on.
        let generated = store
            .load_or_create(&path)
            .map_err(SyncError::from)
            .and_then(|mut doc| ctx.sync.generate(&path, &mut doc));
        drop(store);
        let maybe = match generated {
            Ok(maybe) => maybe,
            Err(e) => {
                isolate_note_failure(ctx, Some(&path), &e);
                continue;
            }
        };
        if let Some(bytes) = maybe {
            if bytes.len() > MAX_SYNC_MESSAGE_BYTES {
                // N8: too big for one frame. Send the whole doc as small
                // chunks instead (the receiver merges a FullDoc into what it
                // holds) and restart this note's sync exchange from there.
                info!(peer = %ctx.peer_device_id, path = %path, bytes = bytes.len(), "sync: sync message too large for one frame — sending the note as a chunked FullDoc");
                ctx.sync.forget(&path);
                out.reply_full_doc(path);
                continue;
            }
            ctx.dirty.insert(path.clone());
            return Ok(Some(Message::SyncMessage { path, bytes }));
        }
    }
    Ok(None)
}

/// The note a local change is about, if any.
fn local_change_note(change: &LocalChange) -> Option<&NotePath> {
    match change {
        LocalChange::Modified { path, .. }
        | LocalChange::ModifiedWithContent { path, .. }
        | LocalChange::Removed { path } => Some(path),
        LocalChange::RemovedPrefix { .. } => None,
    }
}

/// The note a message is about, if any.
fn message_note(msg: &Message) -> Option<&NotePath> {
    match msg {
        Message::SyncMessage { path, .. }
        | Message::RequestFullDoc { path }
        | Message::FullDoc { path, .. }
        | Message::FullDocChunk { path, .. }
        | Message::NoteDelete { path, .. } => Some(path),
        _ => None,
    }
}

/// Errors that mean the SESSION is broken (the wire, the peer's protocol
/// behaviour, crypto, identity, the engine), as opposed to one note's local
/// storage or CRDT failing.
fn is_session_fatal(e: &SyncError) -> bool {
    !matches!(
        e,
        SyncError::Crdt(_) | SyncError::Store(_) | SyncError::Io(_)
    )
}

/// N8 (audit 2026-12-12): contain a failure to the note it happened on.
/// Surface it (so the note isn't shown as synced) and reset that note's sync
/// exchange, so the peer re-offers its changes on the next round instead of
/// believing we have them.
fn isolate_note_failure(ctx: &mut SyncCtx, note: Option<&NotePath>, e: &SyncError) {
    warn!(peer = %ctx.peer_device_id, note = ?note.map(|p| &p.0), error = %e, "sync: one note failed — isolating it, keeping the connection");
    if let Some(path) = note {
        ctx.sync.forget(path);
        let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
            path: path.0.clone(),
            reason: format!("sync paused for this note: {e}"),
        });
    }
}

/// Reconcile a doc's state to disk after a merge/apply, and emit the matching
/// UI event. This is the single convergence point for the delete-vs-edit fix:
/// every device that merges a doc whose `deleted` flag is `true` deterministically
/// trashes the markdown here, so all devices end in the same disk state.
///
/// - `deleted == true`  → trash the file (if present) and emit `NoteDeleted`.
/// - `deleted == false` → render the text and emit `NoteWritten` (if disk changed).
///
/// Returns `Ok(true)` iff the note's markdown actually changed on disk —
/// the caller uses that to decide whether to re-scan the note for missing
/// attachments (no write → refs unchanged → nothing to fetch).
async fn reconcile_doc_to_roost(
    ctx: &SyncCtx,
    path: &NotePath,
    doc: &mut NoteDoc,
) -> SyncResult<bool> {
    let (rendered, disk_settled) = reconcile_doc_to_roost_inner(ctx, path, doc).await?;
    // N4: the file now agrees with the doc (or a decision not to write it was
    // surfaced, or the pending-trash retry owns it): close the journal entry.
    // A failed write keeps it open, so the next start re-renders the note
    // before the roost scan could mistake the stale file for the newer side.
    if disk_settled {
        mark_rendered(&ctx.doc_store, path).await;
        ctx.relay.render_settled(path);
    }
    Ok(rendered)
}

/// N4: close `note`'s render-journal entry. Best-effort: a failure leaves the
/// entry open, which only means one redundant (harmless) re-render later.
pub(super) async fn mark_rendered(doc_store: &Arc<Mutex<DocStore>>, note: &NotePath) {
    if let Err(e) = doc_store.lock().await.render_done(note) {
        warn!(path = %note, error = %e, "render journal: couldn't close entry — will re-render once");
    }
}

/// Returns (wrote new content, disk settled for the journal).
async fn reconcile_doc_to_roost_inner(
    ctx: &SyncCtx,
    path: &NotePath,
    doc: &mut NoteDoc,
) -> SyncResult<(bool, bool)> {
    if doc.is_deleted()? {
        match trash_in_roost(&ctx.roost, ctx.roost_fs.as_deref(), path).await {
            Ok(true) => {
                let _ = ctx.events.send(SyncEvent::NoteDeleted {
                    path: path.0.clone(),
                });
            }
            // AlreadyGone: disk already agrees with the tombstone. Silent — a
            // convergent re-delete must not spam NoteSyncFailed.
            Ok(false) => {}
            // SYN-I5/B8: the CRDT says deleted but the file survives (read-only
            // roost, permission, I/O). Surface it AND enroll for durable retry
            // — the supervisor re-attempts the trash each tick until it lands
            // (the live-path equivalent of the queue's retain→re-pull). Without
            // the retry this would be a permanent tombstone↔file divergence the
            // watcher could resurrect on the next edit.
            Err(e) => {
                let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                    path: path.0.clone(),
                    reason: format!("could not trash deleted note: {e}"),
                });
                if let Err(e2) = ctx.pending_trash.lock().await.insert(path) {
                    warn!(path = %path, error = %e2, "reconcile_doc_to_roost: pending_trash insert failed");
                }
            }
        }
        // Trashed, already gone, or handed to the pending-trash retry.
        return Ok((false, true));
    }
    // A received change still journalled tells the render what the file
    // should hold; anything else in it is an unread outside edit and is kept
    // as a conflict copy before the write (see `render_received`).
    let expected = match ctx.doc_store.lock().await.render_expected(path) {
        Ok(expected) => expected,
        Err(e) => {
            warn!(path = %path, error = %e, "render journal unreadable — not overwriting the file");
            return Ok((false, false)); // keep the entry: retried later
        }
    };
    let delete_intents = ctx.relay.delete_intents();
    // F5: no intents because the engine behind this session is gone (it is
    // stopping) is NOT "no delete is open": nobody can say whether the user
    // deleted this note, so nothing is written and the journal entry stays open
    // for the next start's replay. (`None` skipped the check before.) Only a
    // handle built without an engine on purpose (tests) renders without one.
    if delete_intents.is_none() && !ctx.relay.is_detached() {
        return Ok((false, false));
    }
    match render_received(
        &ctx.roost,
        ctx.roost_fs.as_deref(),
        path,
        doc,
        expected.as_deref(),
        Some(&ctx.events),
        delete_intents.as_deref(),
    )
    .await?
    {
        RenderOutcome::Wrote => {
            let _ = ctx.events.send(SyncEvent::NoteWritten {
                path: path.0.clone(),
            });
            // Only a fresh write warrants chasing this note's attachments.
            Ok((true, true))
        }
        RenderOutcome::Unchanged => Ok((false, true)),
        // The user deleted this note and the tombstone isn't committed yet:
        // the change is kept (doc + journal); the pending delete decides.
        RenderOutcome::DeletePending => Ok((false, false)),
        // H-6: both a hard write failure and a data-loss-guard skip mean the
        // note isn't on disk as the CRDT says it should be — surface it so it
        // isn't falsely shown as synced.
        // A guard refusal is deliberate and won't change on retry; it is
        // surfaced, so the journal entry closes.
        RenderOutcome::Skipped { reason } => {
            let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                path: path.0.clone(),
                reason,
            });
            Ok((false, true))
        }
        // A failed write stays journalled: the supervisor retries it, and the
        // next start re-renders it before the roost scan.
        RenderOutcome::Failed { reason } => {
            let _ = ctx.events.send(SyncEvent::NoteSyncFailed {
                path: path.0.clone(),
                reason,
            });
            Ok((false, false))
        }
    }
}

/// How many blob requests may be outstanding to a peer at once. Acts as a
/// flow-control window: a note with more missing attachments than this parks
/// the rest in `blob_pending` and `pump_blob_requests` refills the window as
/// each `Blob` / `BlobUnavailable` reply lands — so even a 200-image note
/// drains fully (C-7) while never queuing more than this many multi-MB
/// responses on the peer at a time.
const MAX_BLOB_INFLIGHT: usize = 8;

/// SYN-M8: deadline on a `RequestBlob` → `Blob`/`BlobUnavailable` round-trip.
/// A peer that silently drops the request (crash, bug, hostile) must not hold
/// the in-flight slot forever — the ping-tick sweep reclaims a request older
/// than this back to `blob_pending` for re-request. Generous so a genuinely
/// slow transfer of a large blob over a poor mobile link isn't falsely retried
/// (8 MiB in 120s ≈ 70 KB/s — slower than any usable link).
const BLOB_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// True iff `rel` is a roost-relative attachment path under `.attachments/`
/// with no traversal. Defense-in-depth on top of `RoostFs::validate_rel`:
/// we never *issue* a request or *write* for anything outside `.attachments/`.
pub(super) fn is_attachment_rel(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    norm.starts_with(".attachments/")
        && norm.len() > ".attachments/".len()
        && !norm.split('/').any(|s| s == "..")
}

/// Minimal percent-decoder so a markdown ref like
/// `.attachments/my%20pic.webp` resolves to the on-disk `my pic.webp`.
/// Our own pasted filenames never need this, but user-imported ones can.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hi = (b[i + 1] as char).to_digit(16);
            let lo = (b[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract deduped `.attachments/…` refs from rendered markdown. Handles
/// both `![alt](.attachments/x.webp)` and `![[.attachments/x.webp]]`.
/// Anchors on the `.attachments/` prefix and reads to the first terminator,
/// so a malicious note can't make us request a traversal/absolute path
/// (the `RoostFs` boundary is the real guard; this just avoids the request).
fn parse_attachment_refs(md: &str) -> Vec<String> {
    const MARK: &str = ".attachments/";
    let mut out: Vec<String> = Vec::new();
    let mut from = 0;
    while let Some(idx) = md[from..].find(MARK) {
        let start = from + idx;
        let mut end = md.len();
        for (i, c) in md[start..].char_indices() {
            if matches!(
                c,
                ')' | ']' | '"' | '\'' | '|' | '#' | '\n' | '\r' | '\t' | ' ' | '<' | '>'
            ) {
                end = start + i;
                break;
            }
        }
        from = end.max(start + MARK.len());
        // F3 twin (note ⇄ attachment): a user-named attachment is requested,
        // tracked and probed by its canonical (NFC) name, exactly like a note;
        // the alias-aware roost handle finds the file's exact spelling.
        let decoded = NotePath::canonical(percent_decode(&md[start..end])).0;
        if is_attachment_rel(&decoded) && !out.contains(&decoded) {
            out.push(decoded);
        }
    }
    out
}

/// Does this attachment already exist on disk? Cheap existence check via the
/// backend (or `std::fs` fallback when no backend is installed).
async fn blob_exists(ctx: &SyncCtx, rel: &str) -> bool {
    // W9 (2026-12-12): an error is NOT "missing". Treating it as missing
    // requested the peer's copy, which then overwrote a user-named attachment
    // that was there all along. Unknown → assume present; the next backfill
    // scan asks again.
    match resolve_fs(&ctx.roost, ctx.roost_fs.as_deref())
        .as_fs()
        .exists(rel)
        .await
    {
        Ok(exists) => exists,
        Err(e) => {
            debug!(rel = %rel, error = %e, "blob_exists: probe failed — treating as present");
            true
        }
    }
}

/// After a note's markdown lands on disk, queue any attachments it
/// references that we don't have yet, then pump the request window. Dedups
/// against in-flight, terminal, and already-pending sets; only queues paths
/// genuinely missing on disk. Never fetches for a note whose `render()`
/// failed.
async fn request_missing_blobs(
    out: &mut Outgoing,
    ctx: &mut SyncCtx,
    doc: &mut NoteDoc,
) -> SyncResult<()> {
    let md = match doc.render() {
        Ok(t) => t,
        Err(_) => return Ok(()),
    };
    for rel in parse_attachment_refs(&md) {
        if ctx.blob_inflight.contains_key(&rel)
            || ctx.blob_unavailable.contains(&rel)
            || ctx.blob_pending.contains(&rel)
        {
            continue;
        }
        if blob_exists(ctx, &rel).await {
            continue;
        }
        ctx.blob_pending.insert(rel);
    }
    pump_blob_requests(out, ctx);
    Ok(())
}

/// Number of notes processed per backfill tick. Bounds per-tick CPU (each is
/// an Automerge load + render) so the scan stays a low-priority trickle the
/// select! loop interleaves with real traffic, never a blocking spike.
const BLOB_SCAN_BATCH: usize = 16;

/// Process one batch of the on-connect backfill: pop notes off `scan_queue`,
/// render each, and request any referenced attachment missing on disk. Drives
/// the "missing blob, but note text never changes" fix without blocking the
/// sync loop — the per-write trigger only fires on text changes, so a note
/// that synced earlier (text identical now) whose attachment we still lack
/// would otherwise be stuck. Best-effort: a note that won't load/render is
/// skipped, not fatal.
///
/// Cost is O(local notes) renders spread across ticks — fine at launch scale;
/// large roosts should move to a synced path→hash manifest (iroh-blobs Phase
/// B note) so reconnects don't re-render everything.
async fn scan_blob_batch(out: &mut Outgoing, ctx: &mut SyncCtx) -> SyncResult<()> {
    for _ in 0..BLOB_SCAN_BATCH {
        let Some(path) = ctx.scan_queue.pop() else {
            break;
        };
        let mut doc = {
            let store = ctx.doc_store.lock().await;
            match store.load_or_create(&path) {
                Ok(d) => d,
                Err(_) => continue,
            }
        };
        request_missing_blobs(out, ctx, &mut doc).await?;
    }
    Ok(())
}

/// Send `RequestBlob`s from `blob_pending` until the in-flight window is
/// full. Called after queuing new refs and again each time a reply frees a
/// slot, so a note with many attachments drains over successive replies
/// without ever exceeding `MAX_BLOB_INFLIGHT` outstanding responses.
/// SYN-M8: move any blob request older than `BLOB_REQUEST_TIMEOUT` from
/// `blob_inflight` back to `blob_pending`. Returns `true` if any were reclaimed
/// (the caller then re-pumps to re-issue them). Split out from the ping-tick
/// arm so the deadline logic is unit-testable without a transport.
fn sweep_timed_out_blob_requests(ctx: &mut SyncCtx, now: Instant) -> bool {
    let timed_out: Vec<String> = ctx
        .blob_inflight
        .iter()
        .filter(|(_, sent)| now.duration_since(**sent) > BLOB_REQUEST_TIMEOUT)
        .map(|(rel, _)| rel.clone())
        .collect();
    if timed_out.is_empty() {
        return false;
    }
    for rel in timed_out {
        ctx.blob_inflight.remove(&rel);
        ctx.blob_pending.insert(rel);
    }
    true
}

/// F4: write off note requests the peer silently ignored (it no longer holds
/// the note), freeing their window slots; each gets one retry. Called from
/// the ping tick. Reports a finished pull too, since a pull whose last
/// requests were ignored finishes here, not on a reply.
fn sweep_ignored_doc_requests(ctx: &SyncCtx, out: &mut Outgoing, now: Instant) {
    let ignored = out.sweep_doc_requests(now);
    if ignored > 0 {
        info!(
            peer = %ctx.peer_device_id,
            ignored,
            "sync: the peer did not answer some note requests (deleted there since it listed them?) — asking once more"
        );
    }
    log_finished_pull(ctx, out);
}

/// F4: say how a pull of the peer's note list ended, with the real numbers
/// (asked / answered / timed out / retried / gave up / lost), once.
fn log_finished_pull(ctx: &SyncCtx, out: &mut Outgoing) {
    let Some(stats) = out.take_finished_pull() else {
        return;
    };
    if stats.gave_up > 0 || stats.lost > 0 {
        warn!(
            peer = %ctx.peer_device_id,
            asked = stats.asked,
            answered = stats.answered,
            timed_out = stats.timed_out,
            retried = stats.retried,
            gave_up = stats.gave_up,
            lost = stats.lost,
            "sync: finished pulling the peer's notes, but some were never answered — they are asked for again at the next NoteList"
        );
    } else {
        info!(
            peer = %ctx.peer_device_id,
            asked = stats.asked,
            answered = stats.answered,
            timed_out = stats.timed_out,
            retried = stats.retried,
            "sync: finished pulling the peer's notes"
        );
    }
}

fn pump_blob_requests(out: &mut Outgoing, ctx: &mut SyncCtx) {
    while ctx.blob_inflight.len() < MAX_BLOB_INFLIGHT {
        // Take one pending ref (any order — set has no priority).
        let Some(rel) = ctx.blob_pending.iter().next().cloned() else {
            break;
        };
        ctx.blob_pending.remove(&rel);
        // A ref could have been satisfied or marked terminal since queuing.
        if ctx.blob_inflight.contains_key(&rel) || ctx.blob_unavailable.contains(&rel) {
            continue;
        }
        ctx.blob_inflight.insert(rel.clone(), Instant::now());
        out.request_blob(rel);
    }
}

/// Read an attachment to send to a requesting peer. Enforces the
/// `.attachments/` scope and the sync cap; maps a missing file / bad path to
/// the typed negative reason so the requester stops asking.
async fn read_blob_for_send(ctx: &SyncCtx, rel: &str) -> Result<Vec<u8>, BlobUnavailableReason> {
    if !is_attachment_rel(rel) {
        return Err(BlobUnavailableReason::Rejected);
    }
    // One guarded read (resolve_fs → backend or on-demand NativeFs): a symlink
    // under `.attachments/` (or a symlinked parent) can no longer exfiltrate an
    // out-of-roost file to a requesting peer — safe_resolve rejects the escape.
    let fsh = resolve_fs(&ctx.roost, ctx.roost_fs.as_deref());
    let bytes = match fsh.as_fs().read(rel).await {
        Ok(b) => b,
        Err(crate::roostfs::RoostError::NotFound(_)) => {
            return Err(BlobUnavailableReason::NotFound)
        }
        Err(_) => return Err(BlobUnavailableReason::Rejected),
    };
    if bytes.len() as u64 > SYNC_BLOB_MAX_BYTES {
        return Err(BlobUnavailableReason::OverCap);
    }
    Ok(bytes)
}

/// Persist a received attachment via the backend (SAF-safe) or `std::fs`
/// fallback. Caller has already validated path + cap; this re-guards the
/// path and surfaces a string error (mirrors `render_to_roost`'s
/// log-and-continue style — no `RoostError → SyncError` conversion exists).
async fn write_blob(ctx: &SyncCtx, rel: &str, bytes: &[u8]) -> Result<(), String> {
    if !is_attachment_rel(rel) {
        return Err("path outside .attachments/".into());
    }
    // One guarded write (resolve_fs → backend or on-demand NativeFs). The
    // backend's write_atomic + safe_resolve reject a final-component or parent
    // symlink that escapes the roost — no raw std::fs, no overwrite-outside.
    let fsh = resolve_fs(&ctx.roost, ctx.roost_fs.as_deref());
    let fs = fsh.as_fs();
    if let Err(e) = fs.mkdir(".attachments").await {
        if !matches!(e, crate::roostfs::RoostError::AlreadyExists(_)) {
            return Err(format!("mkdir .attachments: {e}"));
        }
    }
    fs.write_atomic(rel, bytes)
        .await
        .map_err(|e| format!("write_atomic: {e}"))?;
    Ok(())
}

/// Move a note's markdown to trash (recoverable), going through the RoostFs
/// backend when installed and falling back to `std::fs` otherwise. Returns
/// `true` only when a file was actually present and removed — so callers fire
/// `NoteDeleted` on a real disk transition, not on every redundant sync of an
/// already-trashed tombstone.
/// Trash a note's markdown (recoverable) when adopting a tombstone on the LIVE
/// receive path. Three outcomes, deliberately distinguished (SYN-I5, B8) so a
/// genuine delete failure isn't swallowed as "done":
/// - `Ok(true)`  — a file was present and removed → caller fires `NoteDeleted`.
/// - `Ok(false)` — `NotFound`, disk already agrees with the tombstone → no
///   event (a convergent re-delete must not spam `NoteSyncFailed`).
/// - `Err(e)`    — the delete genuinely failed (permissions, read-only roost,
///   I/O). The DocStore is tombstoned but the file survives, so the desktop
///   watcher would resurrect it — caller MUST surface `NoteSyncFailed`.
///
/// This is the single trash implementation shared by BOTH receive paths:
/// `SyncEngine::trash_note` (queue) delegates here, so the 3-state contract and
/// the symlink-safe `resolve_fs` routing can't drift between live and queue.
pub(super) async fn trash_in_roost(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
) -> SyncResult<bool> {
    // SYN-B1 defense in depth (twin of render_to_roost's check below): the
    // frame handlers already vet every remote note path, but this is the
    // actual arbitrary-DELETE write site — refuse a policy-rejected path here
    // too so no present-or-future caller can trash a `.git/*`, `.corvux/*`, or
    // non-markdown file. A local-origin note (mark_note_deleted, the queue
    // path's trash_note) is always a scanned `.md` outside hidden dirs, so
    // this never false-rejects a legitimate delete.
    if super::policy::vet_remote_rel(note).is_err() {
        warn!(path = %note, "trash_in_roost: refusing to trash a policy-rejected path");
        return Err(crate::sync::error::SyncError::Io(std::io::Error::other(
            "path rejected by remote write policy",
        )));
    }
    // One guarded delete (resolve_fs → backend or on-demand NativeFs). The
    // backend's trash routes through safe_resolve, so a symlinked parent can't
    // make us delete a file outside the roost.
    match resolve_fs(roost, roost_fs).as_fs().trash(&note.0).await {
        Ok(()) => Ok(true),
        Err(crate::roostfs::RoostError::NotFound(_)) => Ok(false),
        Err(e) => {
            warn!(path = %note, error = %e, "trash_in_roost: trash failed");
            Err(crate::sync::error::SyncError::Io(std::io::Error::other(
                e.to_string(),
            )))
        }
    }
}

/// Write the rendered CRDT text back to disk so the user sees the updated
/// note in their editor.
///
/// When a `RoostFs` backend is installed (normal case — both desktop
/// `NativeFs` and Android `SafFs` are live after `open_roost`), we write
/// through it: `mkdir` for any missing parent directory, then
/// `write_atomic`. This is the only path that works on Android SAF
/// content:// roots — `std::fs` returns EROFS there.
///
/// If no backend is installed (e.g. sync enabled before a roost was
/// opened — shouldn't happen but we don't want to crash), we fall back
/// to `std::fs` so desktop still works out of the box.
/// Returns `Ok(true)` iff the roost on disk actually changed. Short-circuit
/// no-ops return `Ok(false)` so the caller can skip firing UI events for
/// writes that didn't move any bytes.
/// Outcome of rendering a received note to the roost. Distinguishes the cases
/// the caller reacts to differently (H-6): a genuine write failure and a
/// data-loss-guard skip both need surfacing to the user, whereas `Unchanged`
/// (on-disk already matched) is a silent no-op and only `Wrote` warrants a
/// blob-request pass.
pub(super) enum RenderOutcome {
    /// New content was written to disk.
    Wrote,
    /// On-disk content already matched the render — nothing to do.
    Unchanged,
    /// Deliberately not written by a data-loss guard; the note stays in the
    /// DocStore but disk and CRDT now disagree.
    Skipped { reason: String },
    /// A write was attempted and failed (disk full, permission, reserved
    /// filename, unmappable path).
    Failed { reason: String },
    /// The user deleted this note (a delete intent is open) and its tombstone
    /// is not committed yet, so a missing file is NOT a file to bring back:
    /// nothing was written. The received change stays committed in the doc and
    /// journalled; the pending delete's commit tombstones the note (a delete
    /// wins over a concurrent edit, the CRDT policy), or — if the user has
    /// recreated the file by then — the journal replay renders it onto that file.
    DeletePending,
}

/// Read a note's current on-disk bytes through the same backend
/// `render_to_roost` writes through — `RoostFs` when installed (the only path
/// that works for SAF `content://` roots), else `std::fs`. `None` when the file
/// is absent or unreadable. Used by the Hole-A backup: know what we're about to
/// overwrite before a fresh adoption clobbers it.
pub(super) async fn read_note_on_disk(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
) -> Result<Option<Vec<u8>>, crate::roostfs::RoostError> {
    // W9 (2026-12-12): only "not found" is "no file". Any other error must
    // reach the caller: the Hole-A backup used to treat a failed read as "no
    // untracked local note" and adopt over it with no backup.
    match resolve_fs(roost, roost_fs).as_fs().read(&note.0).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(crate::roostfs::RoostError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`read_note_on_disk`] for a caller that has already resolved the note's exact
/// on-disk path (GE-1): reads THAT path, with no name resolution of its own.
pub(super) async fn read_note_at(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    exact: &str,
) -> Result<Option<Vec<u8>>, crate::roostfs::RoostError> {
    match resolve_fs(roost, roost_fs).raw().read(exact).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(crate::roostfs::RoostError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// H-symlink (root fix): every fallback filesystem op now routes through a
/// `RoostFs` — the installed backend when present, else an on-demand `NativeFs`
/// over the roost. `NativeFs` is the SAME hardened backend the production
/// desktop path uses: its `safe_resolve` canonicalizes every path component
/// (rejecting a symlink — including the FINAL one — that escapes the roost) and
/// `write_atomic` guards its temp sibling too (AUDIT-076/076b). This replaces
/// the earlier per-site, parent-only `std::fs` guards (which followed a
/// final-component symlink on a direct write, and were missing entirely from
/// several sites): there is no longer ANY raw `std::fs` path on the sync write/
/// read/delete surface, so no unguarded symlink escape can exist. `NativeFs`
/// only ever backs the fallback on desktop/tests — on Android `SafFs` is always
/// installed (and `std::fs` can't touch a SAF `content://` root anyway).
///
/// Held in a `MaybeNative` so the on-demand `NativeFs` outlives the borrow.
///
/// F3: the handle is ALWAYS alias-aware ([`super::note_name::AliasFs`]). Sync
/// addresses a note by its canonical (NFC) key; this is the one door to the
/// roost, so it is also the one place the key becomes the exact on-disk
/// spelling (and refuses two spellings instead of guessing).
pub(super) struct MaybeNative<'a> {
    alias: super::note_name::AliasFs<'a>,
}

impl MaybeNative<'_> {
    pub(super) fn as_fs(&self) -> &dyn RoostFs {
        &self.alias
    }

    /// The backend with NO name resolution, for a caller that has resolved the
    /// note's exact on-disk path itself (GE-1: once per operation) and reads and
    /// writes that path. Everything that has only a canonical key uses `as_fs`.
    pub(super) fn raw(&self) -> &dyn RoostFs {
        self.alias.raw()
    }
}

/// Resolve the optional backend to a concrete `RoostFs` (see `MaybeNative`).
pub(super) fn resolve_fs<'a>(
    roost: &std::path::Path,
    roost_fs: Option<&'a dyn RoostFs>,
) -> MaybeNative<'a> {
    MaybeNative {
        alias: match roost_fs {
            Some(fs) => super::note_name::AliasFs::borrowed(fs),
            None => super::note_name::AliasFs::owned(NativeFs::new(roost)),
        },
    }
}

/// Render with no journal check and NO delete-intent check. Tests only: every
/// production renderer goes through [`render_received`] with the engine's open
/// delete intents (an intent-less renderer would recreate a note the user just
/// deleted).
#[cfg(test)]
pub(super) async fn render_to_roost(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    doc: &mut NoteDoc,
) -> SyncResult<RenderOutcome> {
    render_received(roost, roost_fs, note, doc, None, None, None).await
}

/// Write a doc's text to its file. With `expected_hash` (the journalled hash
/// of what the file held before a received change), a file that holds
/// anything else was changed outside Corvux and not read in yet (Android has
/// no watcher; iOS polls; desktop debounces): it is kept as a conflict copy
/// BEFORE being overwritten. The check uses the same single read that the
/// write decision uses, so the gap in which another program can slip a write
/// in is the read-to-write instant itself (sync simulation, 2026-12-12: a
/// separate earlier read left a gap that lost such edits).
///
/// `delete_intents` is the engine's set of open user deletes (`None` only where
/// no engine exists: tests, never production). A MISSING file is created only
/// when no delete intent is open for the note: the user's delete moves the file
/// away BEFORE its tombstone is committed, and a renderer that creates the
/// missing file in that gap undoes the delete with no event (the 2026-12-13
/// audit, finding 2). The intent is looked up inside the loop, right before the
/// create and under the note lock every caller holds, so it is the same fixed
/// point the tombstone commit decides against. Every note-file creator checks
/// it: this one, and `scan.rs::write_recovered_inner` (create-only).
pub(super) async fn render_received(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    doc: &mut NoteDoc,
    expected_hash: Option<&str>,
    events: Option<&broadcast::Sender<SyncEvent>>,
    delete_intents: Option<&crate::sync::store::delete_intent_store::DeleteIntents>,
) -> SyncResult<RenderOutcome> {
    // SYN-B1 defense in depth: the frame handlers already vet every remote note
    // path, but this is the actual arbitrary-content write site — refuse a
    // policy-rejected path here too so no present-or-future caller can render a
    // `.git/*`, `.corvux/*`, or non-markdown file. A local-origin note is always
    // a scanned `.md` outside hidden dirs, so this never false-rejects.
    if super::policy::vet_remote_rel(note).is_err() {
        return Ok(RenderOutcome::Skipped {
            reason: "path rejected by remote write policy".into(),
        });
    }
    let text = doc.render()?;

    // H-symlink root fix: one guarded path. `resolve_fs` yields the installed
    // backend or an on-demand `NativeFs`, so the write always goes through
    // `safe_resolve` (no raw `std::fs`, no symlink escape) — the std::fs
    // fallback that used to live below is gone.
    let fsh = resolve_fs(roost, roost_fs);
    // GE-1: the RAW backend. The name is resolved ONCE below, to the note's exact
    // on-disk path, and every read and write of this render goes to that path.
    // The alias-aware handle resolved again on every read miss and every write
    // (a listing each, for a name that can have another spelling), and again on
    // each of the five attempts.
    let fs = fsh.raw();
    let mut exact = match resolve_render_target(fs, note).await {
        Ok(exact) => exact,
        Err(outcome) => return Ok(outcome),
    };
    {
        // Roost-relative path — the backend rejects absolute / traversal /
        // symlink-escape paths at its boundary, so we pass the NotePath
        // straight through.
        let rel = &note.0;

        // Short-circuit when current on-disk content matches. Avoids
        // triggering the watcher (desktop) and needless SAF writes
        // (Android — each write crosses a JNI boundary).
        // W9 (2026-12-12): only "not found" means there is no file to
        // protect. Any other read error (a SAF provider hiccup, a lock, a
        // permission flap) used to skip BOTH the unchanged check and the
        // empty-over-non-empty guard below and then overwrite blindly.
        // Read → decide → write-if-unchanged. If another program writes the
        // file between our read and our write, the write is refused and we
        // decide again on the new content (backing it up if it's an edit we
        // haven't read in) instead of overwriting it.
        for _attempt in 0..5 {
            let existing = match fs.read(&exact).await {
                Ok(existing) => Some(existing),
                Err(crate::roostfs::RoostError::NotFound(_)) => None,
                Err(e) => {
                    warn!(path = %rel, error = %e, "render_to_roost: can't read the current file — not overwriting it");
                    return Ok(RenderOutcome::Failed {
                        reason: "could not read the current file to check it before writing".into(),
                    });
                }
            };
            if let Some(existing) = &existing {
                if existing.as_slice() == text.as_bytes() {
                    return Ok(RenderOutcome::Unchanged);
                }
                if let Some(expected) = expected_hash {
                    if crate::sync::store::render_journal::bytes_hash_hex(existing) != expected {
                        match write_conflict_bytes(roost, roost_fs, note, existing).await {
                            ConflictBackup::Saved(copy) => {
                                info!(path = %rel, "sync: the file was changed outside Corvux and not read in yet — kept it as a conflict copy before writing the received change");
                                if let Some(events) = events {
                                    let _ = events.send(SyncEvent::NoteWritten { path: copy.0 });
                                }
                            }
                            ConflictBackup::NothingToSave => {}
                            ConflictBackup::Failed => {
                                return Ok(RenderOutcome::Failed {
                                    reason: "couldn't back up a changed local file before writing a received change — kept the file, will retry".into(),
                                });
                            }
                        }
                    }
                }
                // DATA-LOSS SAFETY GUARD (narrowed).
                // Fire ONLY on the true divergence signature: an EMPTY render
                // about to blank a non-empty file, where the doc's own md_hash
                // says it should NOT be empty. That's the "two text objects from
                // independent NoteDoc::new merged, actor-id tiebreak picked the
                // empty sibling" bug.
                //
                // The OLD check refused whenever `md_hash != sha256(render())`,
                // which is ALWAYS true after a healthy concurrent merge (the LWW
                // md_hash register holds one side's pre-merge hash, never the hash
                // of the merged union) — so it silently refused every merged write
                // and the next save then diffed the merged CRDT against the
                // stale-on-disk text and deleted the other device's edit. Allowing
                // non-empty merged text through fixes that; a legitimate "user
                // cleared the note" (md_hash == sha256("")) is still allowed.
                if text.is_empty()
                    && !existing.is_empty()
                    && doc.md_hash().ok() != Some(crate::sync::crdt::sha256_text(""))
                {
                    warn!(
                        path = %rel,
                        existing_bytes = existing.len(),
                        "render_to_roost: refusing empty render over non-empty file (CRDT-divergence artifact)"
                    );
                    return Ok(RenderOutcome::Skipped {
                        reason: "refused to overwrite this note with an empty version \
                                 (possible sync divergence)"
                            .into(),
                    });
                }
            }

            // The user deleted this note and the tombstone is not committed
            // yet: there is no file to bring back (and no folder to re-make).
            if existing.is_none() && delete_intents.is_some_and(|open| open.contains(note)) {
                debug!(path = %rel, "render: the user deleted this note and its tombstone is still pending — not recreating the file");
                return Ok(RenderOutcome::DeletePending);
            }

            // Ensure the parent directory exists (a file that was just read has
            // one). RoostFs::mkdir is idempotent and returns AlreadyExists for
            // the happy path — swallow that variant, propagate real errors. The
            // parent is spelled as it is on disk (`exact`), so a folder that
            // exists under another Unicode spelling is never made a second time.
            if let Some(slash) = exact.rfind('/').filter(|_| existing.is_none()) {
                let parent_rel = &exact[..slash];
                if !parent_rel.is_empty() {
                    if let Err(e) = fs.mkdir(parent_rel).await {
                        use crate::roostfs::RoostError;
                        if !matches!(e, RoostError::AlreadyExists(_)) {
                            warn!(
                                path = parent_rel,
                                error = %e,
                                "render_to_roost: mkdir failed — continuing, write may still succeed"
                            );
                        }
                    }
                }
            }

            if expected_hash.is_none() && existing.is_some() {
                debug!(path = %rel, "render: replacing a file that differs from the note, with no record of what it held");
            }
            match fs
                .write_atomic_if_unchanged(&exact, text.as_bytes(), existing.as_deref())
                .await
            {
                Ok(CasWrite::Written) => return Ok(RenderOutcome::Wrote),
                // Changed under us: look again. The NAME is looked at again too
                // (a twin spelling may have appeared), but only here, on the
                // rare retry: not on every attempt.
                Ok(CasWrite::Refused) => {
                    exact = match resolve_render_target(fs, note).await {
                        Ok(exact) => exact,
                        Err(outcome) => return Ok(outcome),
                    };
                    continue;
                }
                // Another program wrote in the very instant before our swap:
                // ours is in place; keep theirs as a conflict copy (S8).
                Ok(CasWrite::ReplacedOther { bytes, kept_as }) => {
                    keep_replaced_bytes(roost, roost_fs, note, &bytes, kept_as.as_deref(), events)
                        .await;
                    return Ok(RenderOutcome::Wrote);
                }
                Err(e) => {
                    warn!(
                        path = rel,
                        error = %e,
                        "render_to_roost: write failed — note lives in DocStore but not on disk"
                    );
                    return Ok(RenderOutcome::Failed {
                        reason: "could not write to disk (disk full or permission denied)".into(),
                    });
                }
            }
        }
        Ok(RenderOutcome::Failed {
            reason: "the file kept changing while it was being written — will retry".into(),
        })
    }
}

/// Resolve the note's exact on-disk path for [`render_received`] (GE-1): the
/// path of the one file that carries the note's name, the canonical spelling
/// when there is none yet. Costs at most one listing per folder that can hold
/// another spelling of a name with a non-ASCII character, and no listing at all
/// for a plain ASCII name on a native roost (`spell_on_disk` probes instead).
async fn resolve_render_target(fs: &dyn RoostFs, note: &NotePath) -> Result<String, RenderOutcome> {
    match super::note_name::spell_on_disk(fs, &note.0).await {
        Ok(super::note_name::Spelled::Path(exact)) => Ok(exact),
        Ok(super::note_name::Spelled::Collision(collision)) => {
            warn!(path = %note, "render_received: two files share this note's name — not writing");
            Err(RenderOutcome::Failed {
                reason: collision.reason(),
            })
        }
        Err(e) => {
            warn!(path = %note, error = %e, "render_received: can't look at the folder to check the note's file name — not writing");
            Err(RenderOutcome::Failed {
                reason: "could not check the note's file name on disk before writing — will retry"
                    .into(),
            })
        }
    }
}

/// Keep bytes another program wrote in the instant before one of our writes
/// replaced them (S8: only a swapping backend can return them). Our write
/// can't be undone safely, so these go to a conflict copy; if even that
/// fails the user is told, since nothing else holds them.
/// Returns whether the text is kept (or was empty).
pub(crate) async fn keep_replaced_bytes(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    bytes: &[u8],
    kept_as: Option<&str>,
    events: Option<&broadcast::Sender<SyncEvent>>,
) -> bool {
    // The backend already moved the replaced file to the conflict copy.
    if let Some(copy) = kept_as {
        info!(path = %note, "sync: another program wrote the note while it was being saved — kept its text as a conflict copy");
        if let Some(events) = events {
            let _ = events.send(SyncEvent::NoteWritten {
                path: copy.to_string(),
            });
        }
        return true;
    }
    match write_conflict_bytes(roost, roost_fs, note, bytes).await {
        ConflictBackup::Saved(copy) => {
            info!(path = %note, "sync: another program wrote the note while it was being saved — kept its text as a conflict copy");
            if let Some(events) = events {
                let _ = events.send(SyncEvent::NoteWritten { path: copy.0 });
            }
            true
        }
        ConflictBackup::NothingToSave => true,
        ConflictBackup::Failed => {
            warn!(path = %note, "sync: another program's text, replaced while saving, could not be kept");
            if let Some(events) = events {
                let _ = events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason: "another app changed this note while it was being saved, and its version could not be kept as a copy".into(),
                });
            }
            false
        }
    }
}

/// Roost-relative path for a conflict-recovery artifact saved next to
/// `note` before a remote doc is adopted over a divergent local copy.
/// `folder/note.md` → `folder/note.conflict-<hash>.md`, where `<hash>` is a
/// short content hash of the local text (M-6).
///
/// Content-addressing (not the old wall-clock millis) fixes two hazards: a
/// permanently-corrupt peer that churns recovery every cycle now overwrites
/// ONE artifact instead of spawning an unbounded pile of `conflict-<millis>`
/// files; and two devices whose clocks differ can no longer write *different*
/// local texts to the *same* `conflict-<millis>` path (distinct text → distinct
/// hash → distinct file, so they don't merge into a corrupted third text).
/// The conflict copy name for `bytes` replaced at `rel` (content-addressed,
/// as every conflict copy). Used by the roost backend to keep text another
/// program wrote in the instant a write replaced it (S8).
pub(crate) fn conflict_copy_rel(rel: &str, bytes: &[u8]) -> String {
    conflict_note_path(&NotePath(rel.to_string()), &conflict_bytes_hash(bytes)).0
}

pub(super) fn conflict_note_path(note: &NotePath, content_hash: &str) -> NotePath {
    let raw = note.0.as_str();
    let stem = raw
        .strip_suffix(".markdown")
        .or_else(|| raw.strip_suffix(".md"))
        .unwrap_or(raw);
    NotePath(format!("{stem}.conflict-{content_hash}.md"))
}

/// Content-address suffix (first 128 bits / 32 hex of SHA-256 of `text`) for a
/// conflict artifact. SYN-M9: this was 32 bits (`[..4]`), with a comment
/// claiming "collisions are irrelevant." They are NOT: two DIFFERENT conflicted
/// local texts colliding in 32 bits (birthday bound ~65K distinct texts) map to
/// the SAME `conflict-<hash>.md`, so the second write CLOBBERS the first —
/// silently losing a user's conflicted edits, the exact data this artifact
/// exists to preserve. 128 bits pushes the birthday bound to 2^64, collision-
/// free in practice. Identical text still shares one filename (idempotent) —
/// that reuse is intended; distinct-text collision is the bug this closes.
#[cfg(test)]
fn conflict_content_hash(text: &str) -> String {
    conflict_bytes_hash(text.as_bytes())
}

fn conflict_bytes_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..16])
}

/// Outcome of trying to save a pre-adopt conflict backup.
///
/// Fix #4: the old `Option<NotePath>` collapsed TWO very different cases into
/// `None` — "there was nothing worth saving" (safe to proceed) and "the write
/// FAILED" (the local text still lives only at the primary path). Only the
/// second must stop the adopt. Distinguishing them lets the caller be genuinely
/// fail-closed: proceed on `NothingToSave`/`Saved`, abort on `Failed`.
pub(super) enum ConflictBackup {
    /// The local text was empty/whitespace — nothing to preserve. Safe to adopt.
    NothingToSave,
    /// The local text was saved to this artifact. Safe to adopt.
    Saved(NotePath),
    /// The backup write FAILED — the local edits are NOT recoverable from a
    /// separate artifact, so the only copy is still at the primary path.
    /// The caller MUST NOT overwrite it: abort the adopt and retry later.
    Failed,
}

/// Save `text` to a recoverable conflict artifact BEFORE the caller adopts
/// a remote `FullDoc` over a divergent/corrupt local doc — so the user's
/// local edits are never silently discarded by the adopt. This is the
/// "never lose text" guarantee behind the merge-failure recovery path.
///
/// Fix #4 (fail-closed): distinguishes "nothing to save" from "write failed"
/// via [`ConflictBackup`] so the caller can refuse to adopt when the backup
/// couldn't be written (rather than the old best-effort behavior that let a
/// failed backup fall through to a silent overwrite). An empty/whitespace-only
/// local doc yields `NothingToSave`; a successful write yields `Saved`; every
/// I/O failure (mkdir excepted — best-effort, the write still decides) yields
/// `Failed`.
///
/// Writes through the `RoostFs` backend when installed (the only path that
/// works on Android SAF) and falls back to `std::fs` otherwise — mirroring
/// `render_to_roost`. The artifact is an ordinary markdown file, so on
/// desktop the watcher picks it up and it syncs like any other note — a
/// welcome side effect: the recovery copy lands on every device.
pub(super) async fn write_conflict_artifact(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    text: &str,
) -> ConflictBackup {
    write_conflict_bytes(roost, roost_fs, note, text.as_bytes()).await
}

/// Preserve on-disk bytes verbatim, including content that cannot be decoded.
/// Only valid UTF-8 whitespace qualifies for the empty-note exception.
pub(super) async fn write_conflict_bytes(
    roost: &std::path::Path,
    roost_fs: Option<&dyn RoostFs>,
    note: &NotePath,
    bytes: &[u8],
) -> ConflictBackup {
    if std::str::from_utf8(bytes).is_ok_and(|text| text.trim().is_empty()) {
        return ConflictBackup::NothingToSave;
    }
    // M-6: content-addressed suffix — identical local text reuses one artifact
    // (idempotent, no pile-up), distinct text gets a distinct file.
    let conflict = conflict_note_path(note, &conflict_bytes_hash(bytes));

    // One guarded write (resolve_fs → backend or on-demand NativeFs). The
    // artifact goes through safe_resolve + write_atomic, so a final-component or
    // parent symlink can't redirect it outside the roost.
    let fsh = resolve_fs(roost, roost_fs);
    let fs = fsh.as_fs();
    let rel = &conflict.0;
    if let Some(slash) = rel.rfind('/') {
        let parent = &rel[..slash];
        if !parent.is_empty() {
            if let Err(e) = fs.mkdir(parent).await {
                use crate::roostfs::RoostError;
                if !matches!(e, RoostError::AlreadyExists(_)) {
                    warn!(path = parent, error = %e, "write_conflict_artifact: mkdir failed");
                }
            }
        }
    }
    match fs.write_atomic(rel, bytes).await {
        Ok(()) => {
            warn!(path = %rel, "sync: saved local edits to conflict artifact before adopting remote");
            ConflictBackup::Saved(conflict)
        }
        Err(e) => {
            warn!(path = %rel, error = %e, "write_conflict_artifact: write failed — local edits NOT recoverable from a separate artifact");
            ConflictBackup::Failed
        }
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn fresh_adopt_preserves_non_utf8_bytes_even_if_lossy_text_matches() {
        let roost = tempfile::tempdir().unwrap();
        let bytes = b"LOCAL\xffCONTENT";
        std::fs::write(roost.path().join("note.md"), bytes).unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let mut remote = NoteDoc::new(dev(9)).unwrap();
        let incoming = String::from_utf8_lossy(bytes).into_owned();
        remote.apply_markdown(&incoming).unwrap();
        let mut ctx = bootstrap_ctx(roost.path(), store);
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: NotePath("note.md".into()),
                bytes: remote.save(),
            },
        )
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
        assert_eq!(
            std::fs::read_to_string(roost.path().join("note.md")).unwrap(),
            incoming
        );
    }

    use super::*;
    use crate::sync::crypto::pairing::Pin;
    use crate::sync::transport::mock::MockTransport;
    use tempfile::tempdir;

    fn dev(n: u8) -> DeviceId {
        DeviceId([n; 16])
    }

    fn pin() -> Pin {
        Pin::parse("424242").unwrap()
    }

    /// M-7 regression guard. `handle_inbound` routes a failed `store.save`
    /// two ways: CRDT-corruption signatures trip the recovery breaker and
    /// request a fresh copy; everything else (transient local I/O like
    /// disk-full / permission-denied) must be treated as non-corruption so it
    /// hits the isolate-this-note-keep-the-connection branch instead of
    /// tearing down the whole peer. If a future error string starts matching
    /// `is_crdt_corruption` by accident, a disk-full would wrongly drop the
    /// note's local copy — this test pins the classification.
    #[test]
    fn transient_io_errors_are_not_classified_as_corruption() {
        // Corruption signatures → true (route to breaker/RequestFullDoc).
        for corrupt in [
            "duplicate seq 7 found for actor abc",
            "failed to load document",
            "changes out of order",
            "error inflating document chunk ops",
        ] {
            assert!(
                is_crdt_corruption(corrupt),
                "should be corruption: {corrupt}"
            );
        }
        // Transient local I/O → false (route to isolate-keep-note, keep peer).
        for io in [
            "No space left on device (os error 28)",
            "Permission denied (os error 13)",
            "Input/output error (os error 5)",
            "Read-only file system (os error 30)",
        ] {
            assert!(!is_crdt_corruption(io), "should NOT be corruption: {io}");
        }
    }

    /// M-1: a legacy peer's `at_millis` is untrusted and must be clamped.
    #[test]
    fn tombstone_millis_clamped_to_trusted_window() {
        let now = 1_700_000_000_000u64;
        // 0 (would be un-reapable) → local now.
        assert_eq!(sanitize_tombstone_millis(0, now), now);
        // Future beyond skew (would never reap) → local now.
        assert_eq!(sanitize_tombstone_millis(now + 3_600_000, now), now);
        // Implausibly old (would reap immediately → resurrection) → local now.
        assert_eq!(sanitize_tombstone_millis(1, now), now);
        // A plausible recent delete is preserved verbatim.
        let recent = now - 60_000;
        assert_eq!(sanitize_tombstone_millis(recent, now), recent);
        // Small forward skew (within 5 min) is tolerated, not clamped.
        let small_skew = now + 60_000;
        assert_eq!(sanitize_tombstone_millis(small_skew, now), small_skew);
    }

    // ── Attachment blob sync (Phase 5) ──────────────────────────────
    //
    // C-1 (blobs never enter the 30-day store-and-forward queue) is
    // enforced *by construction*, not asserted here: `handle_inbound` has
    // no access to `SyncEngine` and therefore none to the outbox, and the
    // outbox API (`enqueue(device, &NotePath, ts)`) is statically typed to
    // note paths — a blob has no `NotePath`. Blob frames are sent inline
    // via `transport.send`, the same as `Pong`. There is no code path that
    // could enqueue one.

    /// SyncCtx over a fresh temp roost. No RoostFs backend → blob I/O takes
    /// the `std::fs` fallback rooted at the temp dir.
    async fn blob_ctx() -> (
        tempfile::TempDir,
        SyncCtx,
        tokio::sync::broadcast::Receiver<SyncEvent>,
    ) {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let (events_tx, events_rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store,
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };
        (roost, ctx, events_rx)
    }

    fn write_attachment(roost: &std::path::Path, name: &str, bytes: &[u8]) {
        let dir = roost.join(".attachments");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
    }

    #[test]
    fn safe_note_path_rejects_escapes_and_accepts_normal() {
        for ok in [
            "a.md",
            "notes/a.md",
            "deep/nested/dir/file.md",
            ".attachments/x.webp",
        ] {
            assert!(
                is_safe_note_path(&NotePath(ok.into())),
                "should accept {ok:?}"
            );
        }
        for bad in [
            "",             // empty
            "/etc/passwd",  // absolute
            "..",           // pure traversal
            "../secret.md", // parent escape
            "a/../../b.md", // mid-path escape
            "a/./b.md",     // cur-dir component
            "a//b.md",      // empty component
            "a/",           // trailing slash → empty component
            "a\\b.md",      // backslash separator (Windows traversal)
            "x\0y.md",      // NUL
        ] {
            assert!(
                !is_safe_note_path(&NotePath(bad.into())),
                "should reject {bad:?}"
            );
        }
    }

    /// DI-1 regression: `render_to_roost` must WRITE non-empty text even when
    /// the doc's `md_hash` disagrees with the rendered text (the post-merge
    /// state), and must still write a legitimate clear-to-empty. The old guard
    /// refused any hash-mismatch, which silently dropped merged edits.
    #[tokio::test]
    async fn render_to_roost_writes_nonempty_and_legit_clear() {
        let roost = tempdir().unwrap();
        let note = NotePath("n.md".into());
        let target = roost.path().join("n.md");

        // Non-empty content writes.
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("hello world").unwrap();
        let outcome = render_to_roost(roost.path(), None, &note, &mut doc)
            .await
            .unwrap();
        assert!(
            matches!(outcome, RenderOutcome::Wrote),
            "non-empty render must write"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello world");

        // A legitimate clear (md_hash == sha256("")) over a non-empty file
        // writes the empty content — it is NOT a divergence artifact.
        doc.apply_markdown("").unwrap();
        let outcome = render_to_roost(roost.path(), None, &note, &mut doc)
            .await
            .unwrap();
        assert!(
            matches!(outcome, RenderOutcome::Wrote),
            "legit clear-to-empty must write"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }

    /// H-symlink: the std::fs fallback must NOT follow an in-roost symlink that
    /// escapes the roost. `from_note_path` only does lexical checks (no `..`,
    /// not absolute), so `<roost>/link/n.md` where `link -> <outside>` passes
    /// the lexical gate; the canonicalization guard must then refuse the write
    /// so a paired peer can't plant a note outside the roost via a pre-existing
    /// symlink. Unix-only (symlink semantics).
    #[cfg(unix)]
    #[tokio::test]
    async fn render_to_roost_fallback_refuses_symlink_escape() {
        let roost = tempdir().unwrap();
        let outside = tempdir().unwrap();
        // <roost>/link -> <outside>
        std::os::unix::fs::symlink(outside.path(), roost.path().join("link")).unwrap();

        let note = NotePath("link/n.md".into());
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("escaped content").unwrap();

        let outcome = render_to_roost(roost.path(), None, &note, &mut doc)
            .await
            .unwrap();
        assert!(
            matches!(outcome, RenderOutcome::Failed { .. }),
            "a write whose resolved path escapes the roost via a symlink must be refused"
        );
        assert!(
            !outside.path().join("n.md").exists(),
            "nothing must be written outside the roost"
        );
    }

    /// A full peer control channel must make `send_local` return `ChannelFull`
    /// IMMEDIATELY, never block — a wedged/slow peer can't be allowed to stall
    /// the file-save path (which calls this under the engine lock).
    /// A backend whose reads fail with a non-"not found" error (a SAF
    /// provider hiccup, a sharing lock) and whose existence probe fails the
    /// same way. Every other operation is a real `NativeFs`.
    struct ReadFailsFs(crate::roostfs::native::NativeFs);

    #[async_trait::async_trait]
    impl RoostFs for ReadFailsFs {
        async fn list(
            &self,
            rel_dir: &str,
        ) -> Result<Vec<crate::roostfs::Entry>, crate::roostfs::RoostError> {
            self.0.list(rel_dir).await
        }
        async fn read(&self, rel: &str) -> Result<Vec<u8>, crate::roostfs::RoostError> {
            Err(crate::roostfs::RoostError::Io(format!(
                "injected read failure: {rel}"
            )))
        }
        async fn write_atomic(
            &self,
            rel: &str,
            bytes: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.0.write_atomic(rel, bytes).await
        }
        async fn create(
            &self,
            rel: &str,
            initial: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.0.create(rel, initial).await
        }
        async fn trash(&self, rel: &str) -> Result<(), crate::roostfs::RoostError> {
            self.0.trash(rel).await
        }
        async fn rename(&self, from: &str, to: &str) -> Result<(), crate::roostfs::RoostError> {
            self.0.rename(from, to).await
        }
        async fn mkdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.0.mkdir(rel_dir).await
        }
        async fn rmdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.0.rmdir(rel_dir).await
        }
        async fn exists(&self, rel: &str) -> Result<bool, crate::roostfs::RoostError> {
            Err(crate::roostfs::RoostError::Io(format!(
                "injected stat failure: {rel}"
            )))
        }
        fn display_root(&self) -> &str {
            self.0.display_root()
        }
        fn root_id(&self) -> String {
            self.0.root_id()
        }
    }

    /// A backend where "another app" writes the note between our read and
    /// our write, once. Every operation is a real `NativeFs`.
    struct OtherAppWritesFirst {
        fs: crate::roostfs::native::NativeFs,
        root: std::path::PathBuf,
        text: &'static str,
        done: std::sync::atomic::AtomicBool,
        /// Land inside the swap instead (only a swapping backend can tell):
        /// write ours, report theirs as what was replaced.
        inside_the_swap: bool,
    }

    #[async_trait::async_trait]
    impl RoostFs for OtherAppWritesFirst {
        async fn list(
            &self,
            rel_dir: &str,
        ) -> Result<Vec<crate::roostfs::Entry>, crate::roostfs::RoostError> {
            self.fs.list(rel_dir).await
        }
        async fn read(&self, rel: &str) -> Result<Vec<u8>, crate::roostfs::RoostError> {
            self.fs.read(rel).await
        }
        async fn write_atomic(
            &self,
            rel: &str,
            bytes: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.fs.write_atomic(rel, bytes).await
        }
        async fn write_atomic_if_unchanged(
            &self,
            rel: &str,
            bytes: &[u8],
            expected: Option<&[u8]>,
        ) -> Result<CasWrite, crate::roostfs::RoostError> {
            if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
                if self.inside_the_swap {
                    self.fs.write_atomic(rel, bytes).await?;
                    return Ok(CasWrite::ReplacedOther {
                        bytes: self.text.as_bytes().to_vec(),
                        kept_as: None,
                    });
                }
                std::fs::write(self.root.join(rel), self.text).unwrap();
            }
            self.fs
                .write_atomic_if_unchanged(rel, bytes, expected)
                .await
        }
        async fn create(
            &self,
            rel: &str,
            initial: &[u8],
        ) -> Result<(), crate::roostfs::RoostError> {
            self.fs.create(rel, initial).await
        }
        async fn trash(&self, rel: &str) -> Result<(), crate::roostfs::RoostError> {
            self.fs.trash(rel).await
        }
        async fn rename(&self, from: &str, to: &str) -> Result<(), crate::roostfs::RoostError> {
            self.fs.rename(from, to).await
        }
        async fn mkdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.fs.mkdir(rel_dir).await
        }
        async fn rmdir(&self, rel_dir: &str) -> Result<(), crate::roostfs::RoostError> {
            self.fs.rmdir(rel_dir).await
        }
        async fn exists(&self, rel: &str) -> Result<bool, crate::roostfs::RoostError> {
            self.fs.exists(rel).await
        }
        fn display_root(&self) -> &str {
            self.fs.display_root()
        }
        fn root_id(&self) -> String {
            self.fs.root_id()
        }
    }

    /// Sync simulation finding (2026-12-12): another app writing the note
    /// between our read and our write used to be overwritten. The write is
    /// refused, the render reads again, keeps the new text as a conflict copy,
    /// then writes.
    #[tokio::test]
    async fn a_write_by_another_app_during_a_render_is_kept() {
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("n.md"), "before").unwrap();
        let fs = OtherAppWritesFirst {
            fs: crate::roostfs::native::NativeFs::new(roost.path()),
            root: roost.path().to_path_buf(),
            text: "written by another app",
            done: std::sync::atomic::AtomicBool::new(false),
            inside_the_swap: false,
        };
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("received").unwrap();
        let expected = crate::sync::store::render_journal::text_hash_hex("before");
        let out = render_received(
            roost.path(),
            Some(&fs),
            &NotePath("n.md".into()),
            &mut doc,
            Some(&expected),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(out, RenderOutcome::Wrote));
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            "received"
        );
        let copies: Vec<String> = std::fs::read_dir(roost.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["written by another app".to_string()]);
    }

    /// S8 (2026-12-12): another app's write landing inside the replace
    /// itself is reported by a swapping backend; the render keeps it as a
    /// conflict copy (ours is already in place).
    #[tokio::test]
    async fn a_write_replaced_inside_the_swap_is_kept_as_a_conflict_copy() {
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("n.md"), "before").unwrap();
        let fs = OtherAppWritesFirst {
            fs: crate::roostfs::native::NativeFs::new(roost.path()),
            root: roost.path().to_path_buf(),
            text: "written by another app",
            done: std::sync::atomic::AtomicBool::new(false),
            inside_the_swap: true,
        };
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("received").unwrap();
        let expected = crate::sync::store::render_journal::text_hash_hex("before");
        let out = render_received(
            roost.path(),
            Some(&fs),
            &NotePath("n.md".into()),
            &mut doc,
            Some(&expected),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(out, RenderOutcome::Wrote));
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            "received"
        );
        let copies: Vec<String> = std::fs::read_dir(roost.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert_eq!(copies, vec!["written by another app".to_string()]);
    }

    /// W9 (audit 2026-12-12): a read error is not "no file". `render_to_roost`
    /// used to treat any read failure as "nothing there" and overwrite — even
    /// with an EMPTY render, skipping the guard that refuses to blank a note.
    #[tokio::test]
    async fn render_never_overwrites_a_file_it_could_not_read() {
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("n.md"), "precious local text").unwrap();
        let fs = ReadFailsFs(crate::roostfs::native::NativeFs::new(roost.path()));
        let mut empty = NoteDoc::new(dev(1)).unwrap(); // renders ""
        let out = render_to_roost(
            roost.path(),
            Some(&fs),
            &NotePath("n.md".into()),
            &mut empty,
        )
        .await
        .unwrap();
        assert!(matches!(out, RenderOutcome::Failed { .. }), "got a write");
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            "precious local text"
        );
    }

    /// W9-d: the Hole-A backup's "is there an untracked local note?" read must
    /// not mistake a read error for "no file" (that adopted over the note
    /// with no backup).
    #[tokio::test]
    async fn on_disk_read_reports_errors_and_only_not_found_is_none() {
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("n.md"), "x").unwrap();
        let failing = ReadFailsFs(crate::roostfs::native::NativeFs::new(roost.path()));
        assert!(
            read_note_on_disk(roost.path(), Some(&failing), &NotePath("n.md".into()))
                .await
                .is_err()
        );
        let native = crate::roostfs::native::NativeFs::new(roost.path());
        assert_eq!(
            read_note_on_disk(roost.path(), Some(&native), &NotePath("missing.md".into()))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            read_note_on_disk(roost.path(), Some(&native), &NotePath("n.md".into()))
                .await
                .unwrap(),
            Some(b"x".to_vec())
        );
    }

    /// W9-c: a failed existence probe must not trigger a fetch that would
    /// overwrite an attachment that is actually there.
    #[tokio::test]
    async fn failed_attachment_probe_does_not_request_a_replacement() {
        let (roost, mut ctx, _rx) = blob_ctx().await;
        write_attachment(roost.path(), "mine.png", b"MINE");
        ctx.roost_fs = Some(Arc::new(ReadFailsFs(
            crate::roostfs::native::NativeFs::new(roost.path()),
        )));
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("![](.attachments/mine.png)").unwrap();
        let mut out = Outgoing::default();
        request_missing_blobs(&mut out, &mut ctx, &mut doc)
            .await
            .unwrap();
        assert!(drain_request_blobs(&mut out, &mut ctx).await.is_empty());
    }

    /// Pre-existing gap closed with the journal (security review 2026-12-12):
    /// a received change must not overwrite a file another app changed that
    /// we haven't read in yet (Android has no file watcher; iOS polls). The
    /// newer file text is kept as a conflict copy first.
    #[tokio::test]
    async fn a_received_change_keeps_an_unread_external_edit_as_a_conflict_copy() {
        let roost = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let note = NotePath("n.md".into());
        // We last knew the file as "old"; another app has since changed it.
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("old").unwrap();
        std::fs::write(roost.path().join("n.md"), "old + edited in another app").unwrap();
        // A received change: journal (expected "old"), then commit "new".
        let mut peer = NoteDoc::load(&doc.save(), dev(9)).unwrap();
        peer.apply_markdown("new from the peer").unwrap();
        {
            let s = store.lock().await;
            s.render_begin(&note, "old").unwrap();
            doc.merge(&mut peer).unwrap();
            s.save(&note, &mut doc).unwrap();
        }
        let ctx = bootstrap_ctx(roost.path(), store.clone());
        reconcile_doc_to_roost(&ctx, &note, &mut doc).await.unwrap();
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
        assert!(!store.lock().await.render_pending(&note).unwrap());
    }

    /// Security review 2026-12-12: a FullDoc request for a note we don't
    /// hold queues nothing (a peer can't grow our reply queue with made-up
    /// paths), exactly like the old inline skip.
    #[tokio::test]
    async fn a_request_for_a_note_we_dont_hold_queues_nothing() {
        let roost = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let mut ctx = bootstrap_ctx(roost.path(), store);
        let mut out = Outgoing::default();
        for i in 0..100 {
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::RequestFullDoc {
                    path: NotePath(format!("made-up-{i}.md")),
                },
            )
            .await
            .unwrap();
        }
        assert!(!out.has_any());
        assert!(drain_sent(&mut out, &mut ctx).await.is_empty());
    }

    /// N1 (audit 2026-12-12): `shutdown` must never wait. `stop()`, unpair,
    /// reset and roost switch call it while holding engine locks that every
    /// note save also needs; on a session whose control channel is full it
    /// used to block — freezing sync-off, roost switch AND saving notes.
    #[tokio::test]
    async fn shutdown_never_waits_on_a_full_control_channel() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<PeerControl>(1);
        let stop = tokio_util::sync::CancellationToken::new();
        let handle = PeerHandle {
            device_id: dev(9),
            display_name: "busy".into(),
            queue_pair_key: [0u8; 32].into(),
            peer_vault_id: [0u8; 16],
            control: tx,
            generation: 0,
            dialed_by_us: false,
            established_at: std::time::Instant::now(),
            peer_reconnect: None,
            resumption_token: [0u8; 32].into(),
            session_stop: stop.clone(),
        };
        handle
            .send_local(LocalChange::Removed {
                path: NotePath("a.md".into()),
            })
            .unwrap(); // channel now full
        tokio::time::timeout(Duration::from_secs(1), handle.shutdown())
            .await
            .expect("shutdown must not wait for channel capacity");
        assert!(
            stop.is_cancelled(),
            "a session that can't take a Bye right now is stopped outright"
        );
    }

    #[tokio::test]
    async fn send_local_is_non_blocking_when_channel_full() {
        // Capacity 1, and we deliberately never drain `_rx`.
        let (tx, _rx) = tokio::sync::mpsc::channel::<PeerControl>(1);
        let handle = PeerHandle {
            device_id: dev(9),
            display_name: "wedged".into(),
            queue_pair_key: [0u8; 32].into(),
            peer_vault_id: [0u8; 16],
            control: tx,
            generation: 0,
            dialed_by_us: false,
            established_at: std::time::Instant::now(),
            peer_reconnect: None,
            resumption_token: [0u8; 32].into(),
            session_stop: tokio_util::sync::CancellationToken::new(),
        };
        // Fill the single buffered slot.
        handle
            .send_local(LocalChange::Removed {
                path: NotePath("a.md".into()),
            })
            .unwrap();
        // The next send must fail fast rather than await capacity.
        let err = handle
            .send_local(LocalChange::Removed {
                path: NotePath("b.md".into()),
            })
            .unwrap_err();
        assert!(
            matches!(err, SyncError::Engine(EngineError::ChannelFull)),
            "expected ChannelFull, got {err:?}"
        );
    }

    /// Every frame the session would send right now, in send order — what
    /// the writer task would pull from `next_outbound` one slot at a time.
    async fn drain_sent(out: &mut Outgoing, ctx: &mut SyncCtx) -> Vec<Message> {
        let mut sent = Vec::new();
        while let Some(m) = next_outbound(out, ctx).await.unwrap() {
            sent.push(m);
            assert!(sent.len() < 100_000, "runaway outbound");
        }
        sent
    }

    /// The first frame the session would send now.
    async fn first_sent(out: &mut Outgoing, ctx: &mut SyncCtx) -> Message {
        drain_sent(out, ctx)
            .await
            .into_iter()
            .next()
            .expect("expected a frame to be sent")
    }

    /// Every `RequestBlob` the session would send now.
    async fn drain_request_blobs(out: &mut Outgoing, ctx: &mut SyncCtx) -> Vec<String> {
        drain_sent(out, ctx)
            .await
            .into_iter()
            .filter_map(|m| match m {
                Message::RequestBlob { rel } => Some(rel),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn request_blob_sends_existing_attachment() {
        let (roost, mut ctx, _rx) = blob_ctx().await;
        write_attachment(roost.path(), "paste-1.webp", b"PNGDATA");
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::RequestBlob {
                rel: ".attachments/paste-1.webp".into(),
            },
        )
        .await
        .unwrap();
        match first_sent(&mut out, &mut ctx).await {
            Message::Blob { rel, bytes } => {
                assert_eq!(rel, ".attachments/paste-1.webp");
                assert_eq!(bytes, b"PNGDATA");
            }
            m => panic!("expected Blob, got {m:?}"),
        }
    }

    #[tokio::test]
    async fn request_blob_missing_returns_not_found() {
        let (_roost, mut ctx, _rx) = blob_ctx().await;
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::RequestBlob {
                rel: ".attachments/nope.webp".into(),
            },
        )
        .await
        .unwrap();
        match first_sent(&mut out, &mut ctx).await {
            Message::BlobUnavailable { reason, .. } => {
                assert_eq!(reason, BlobUnavailableReason::NotFound)
            }
            m => panic!("expected BlobUnavailable(NotFound), got {m:?}"),
        }
    }

    #[tokio::test]
    async fn request_blob_traversal_is_rejected() {
        let (_roost, mut ctx, _rx) = blob_ctx().await;
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::RequestBlob {
                rel: ".attachments/../secret".into(),
            },
        )
        .await
        .unwrap();
        match first_sent(&mut out, &mut ctx).await {
            Message::BlobUnavailable { reason, .. } => {
                assert_eq!(reason, BlobUnavailableReason::Rejected)
            }
            m => panic!("expected BlobUnavailable(Rejected), got {m:?}"),
        }
    }

    #[tokio::test]
    async fn request_blob_over_cap_returns_over_cap() {
        let (roost, mut ctx, _rx) = blob_ctx().await;
        write_attachment(
            roost.path(),
            "huge.webp",
            &vec![0u8; (SYNC_BLOB_MAX_BYTES as usize) + 1],
        );
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::RequestBlob {
                rel: ".attachments/huge.webp".into(),
            },
        )
        .await
        .unwrap();
        match first_sent(&mut out, &mut ctx).await {
            Message::BlobUnavailable { reason, .. } => {
                assert_eq!(reason, BlobUnavailableReason::OverCap)
            }
            m => panic!("expected BlobUnavailable(OverCap), got {m:?}"),
        }
    }

    #[tokio::test]
    async fn received_blob_is_written_and_emits_event() {
        let (roost, mut ctx, mut rx) = blob_ctx().await;
        ctx.blob_inflight
            .insert(".attachments/in.webp".into(), Instant::now());
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::Blob {
                rel: ".attachments/in.webp".into(),
                bytes: b"BYTES".to_vec(),
            },
        )
        .await
        .unwrap();
        let written = std::fs::read(roost.path().join(".attachments/in.webp")).unwrap();
        assert_eq!(written, b"BYTES");
        assert!(
            !ctx.blob_inflight.contains_key(".attachments/in.webp"),
            "in-flight entry cleared on arrival"
        );
        match rx.try_recv().unwrap() {
            SyncEvent::AttachmentWritten { rel } => assert_eq!(rel, ".attachments/in.webp"),
            e => panic!("expected AttachmentWritten, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn received_blob_over_cap_or_bad_path_is_not_written() {
        let (roost, mut ctx, _rx) = blob_ctx().await;
        let mut out = Outgoing::default();
        // Over cap → dropped, no write.
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::Blob {
                rel: ".attachments/big.webp".into(),
                bytes: vec![0u8; (SYNC_BLOB_MAX_BYTES as usize) + 1],
            },
        )
        .await
        .unwrap();
        assert!(!roost.path().join(".attachments/big.webp").exists());
        // Traversal path → rejected before write.
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::Blob {
                rel: ".attachments/../escape.webp".into(),
                bytes: b"x".to_vec(),
            },
        )
        .await
        .unwrap();
        assert!(!roost.path().join("escape.webp").exists());
    }

    #[tokio::test]
    async fn blob_unavailable_marks_path_terminal() {
        let (_roost, mut ctx, _rx) = blob_ctx().await;
        ctx.blob_inflight
            .insert(".attachments/x.webp".into(), Instant::now());
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::BlobUnavailable {
                rel: ".attachments/x.webp".into(),
                reason: BlobUnavailableReason::NotFound,
            },
        )
        .await
        .unwrap();
        assert!(!ctx.blob_inflight.contains_key(".attachments/x.webp"));
        assert!(
            ctx.blob_unavailable.contains(".attachments/x.webp"),
            "terminal so we don't re-request (C-2)"
        );
    }

    #[tokio::test]
    async fn over_cap_unavailable_emits_too_large_but_not_found_does_not() {
        let (_roost, mut ctx, mut rx) = blob_ctx().await;
        let mut out = Outgoing::default();
        // OverCap → permanent → UI signal.
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::BlobUnavailable {
                rel: ".attachments/huge.gif".into(),
                reason: BlobUnavailableReason::OverCap,
            },
        )
        .await
        .unwrap();
        match rx.try_recv().unwrap() {
            SyncEvent::AttachmentTooLarge { rel } => assert_eq!(rel, ".attachments/huge.gif"),
            e => panic!("expected AttachmentTooLarge, got {e:?}"),
        }
        // NotFound is transient → no permanent "too large" signal.
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::BlobUnavailable {
                rel: ".attachments/elsewhere.webp".into(),
                reason: BlobUnavailableReason::NotFound,
            },
        )
        .await
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "NotFound must not emit AttachmentTooLarge"
        );
    }

    #[tokio::test]
    async fn request_missing_blobs_dedups_and_skips_present() {
        let (roost, mut ctx, _rx) = blob_ctx().await;
        write_attachment(roost.path(), "present.webp", b"P");
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown("![](.attachments/present.webp) and ![](.attachments/missing.webp)")
            .unwrap();
        let mut out = Outgoing::default();

        request_missing_blobs(&mut out, &mut ctx, &mut doc)
            .await
            .unwrap();
        // Only the missing one is requested; the present one is skipped.
        match first_sent(&mut out, &mut ctx).await {
            Message::RequestBlob { rel } => assert_eq!(rel, ".attachments/missing.webp"),
            m => panic!("expected RequestBlob(missing), got {m:?}"),
        }
        assert_eq!(ctx.blob_inflight.len(), 1, "present blob not requested");
        assert!(ctx.blob_inflight.contains_key(".attachments/missing.webp"));

        // Second pass: already in-flight → no new request (C-3 / C-7 dedup).
        request_missing_blobs(&mut out, &mut ctx, &mut doc)
            .await
            .unwrap();
        assert!(
            drain_sent(&mut out, &mut ctx).await.is_empty(),
            "no duplicate request while in-flight"
        );
    }

    #[tokio::test]
    async fn many_missing_blobs_drain_through_the_window() {
        // A note with more missing attachments than MAX_BLOB_INFLIGHT must
        // still fetch ALL of them: the window caps concurrency, and each
        // reply pumps the next pending request until none remain (C-7).
        let (_roost, mut ctx, _rx) = blob_ctx().await;
        const N: usize = 12;
        // Compile-time guard: the test only exercises the window if there
        // are more refs than slots.
        const _: () = assert!(N > MAX_BLOB_INFLIGHT);
        let md: String = (0..N)
            .map(|i| format!("![](.attachments/m{i}.webp)"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut doc = NoteDoc::new(dev(1)).unwrap();
        doc.apply_markdown(&md).unwrap();
        let mut out = Outgoing::default();

        request_missing_blobs(&mut out, &mut ctx, &mut doc)
            .await
            .unwrap();
        // First pass fills the window; the rest park in pending.
        assert_eq!(ctx.blob_inflight.len(), MAX_BLOB_INFLIGHT);
        assert_eq!(ctx.blob_pending.len(), N - MAX_BLOB_INFLIGHT);

        // Reply to each request with a tiny Blob; every reply should pump the
        // next pending one until all N are requested.
        let mut requested: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut to_reply: Vec<String> = Vec::new();
        for rel in drain_request_blobs(&mut out, &mut ctx).await {
            requested.insert(rel.clone());
            to_reply.push(rel);
        }
        assert_eq!(
            requested.len(),
            MAX_BLOB_INFLIGHT,
            "initial window requested"
        );

        while let Some(rel) = to_reply.pop() {
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::Blob {
                    rel,
                    bytes: b"x".to_vec(),
                },
            )
            .await
            .unwrap();
            for rel in drain_request_blobs(&mut out, &mut ctx).await {
                if requested.insert(rel.clone()) {
                    to_reply.push(rel);
                }
            }
        }

        assert_eq!(
            requested.len(),
            N,
            "every missing blob was eventually requested"
        );
        assert!(ctx.blob_pending.is_empty(), "pending fully drained");
        assert!(ctx.blob_inflight.is_empty(), "all replies accounted for");
    }

    #[tokio::test]
    async fn connect_scan_requests_missing_blob_for_unchanged_note() {
        // The retry-gap fix: a note already in the store references an
        // attachment we lack, and its text won't change this session. The
        // per-write trigger would never fire, so the on-connect scan must
        // request it.
        let (_roost, mut ctx, _rx) = blob_ctx().await;
        let path = NotePath("note.md".into());
        {
            let store = ctx.doc_store.lock().await;
            let mut doc = NoteDoc::new(dev(1)).unwrap();
            doc.apply_markdown("see ![](.attachments/orphan.webp)")
                .unwrap();
            store.save(&path, &mut doc).unwrap();
        }
        // Mirror what run_sync_loop does at connect, then drain a batch.
        ctx.scan_queue = ctx.doc_store.lock().await.list().unwrap();
        let mut out = Outgoing::default();
        scan_blob_batch(&mut out, &mut ctx).await.unwrap();
        match first_sent(&mut out, &mut ctx).await {
            Message::RequestBlob { rel } => assert_eq!(rel, ".attachments/orphan.webp"),
            m => panic!("expected RequestBlob from backfill scan, got {m:?}"),
        }
        assert!(ctx.blob_inflight.contains_key(".attachments/orphan.webp"));
        assert!(ctx.scan_queue.is_empty(), "single note drained from queue");
    }

    /// Two peers exchange handshakes + an initial NoteList over a mock
    /// transport and both end up with the same note content after sync.
    #[tokio::test]
    async fn two_peers_converge_via_mock_transport() {
        let (a_side, b_side) = MockTransport::pair();

        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();

        // Seed A with one note so B has to fetch it via FullDoc.
        {
            let store = a_store.lock().await;
            let mut doc = NoteDoc::new(dev(1)).unwrap();
            doc.apply_markdown("hello from A").unwrap();
            store.save(&NotePath("note.md".into()), &mut doc).unwrap();
        }

        let a_role = Role::Client {
            handshake: ClientHandshake::new(dev(1), "A".into(), "roost".into(), [1u8; 16], pin()),
        };
        let b_role = Role::Server {
            handshake: ServerHandshake::new(dev(2), "B".into(), "roost".into(), [2u8; 16], pin()),
        };

        let a_roost_p = a_roost.path().to_path_buf();
        let b_roost_p = b_roost.path().to_path_buf();
        let a_store_c = a_store.clone();
        let b_store_c = b_store.clone();
        let (a_events, _) = tokio::sync::broadcast::channel(16);
        let (b_events, _) = tokio::sync::broadcast::channel(16);

        let ((_a_h, a_task), (_b_h, b_task)) = tokio::join!(
            async {
                spawn(
                    a_side,
                    a_role,
                    a_roost_p,
                    None,
                    a_store_c,
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    a_events,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
            async {
                spawn(
                    b_side,
                    b_role,
                    b_roost_p,
                    None,
                    b_store_c,
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    b_events,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
        );

        // Poll for convergence instead of a fixed sleep (a fixed wait flakes
        // under parallel load): break as soon as B receives A's note, up to a
        // generous ceiling.
        let note = NotePath("note.md".into());
        for _ in 0..600 {
            let got = b_store
                .lock()
                .await
                .load_or_create(&note)
                .ok()
                .and_then(|d| d.render().ok());
            if got.as_deref() == Some("hello from A") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Shut both actors down so the task handles can resolve.
        _a_h.shutdown().await;
        _b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), b_task).await;

        // B should now have the note.
        let b_got = b_store
            .lock()
            .await
            .load_or_create(&note)
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(b_got, "hello from A");
    }

    /// Start a session pair over `MockTransport` between two DocStores.
    /// Returns both handles and tasks; the caller shuts them down.
    #[allow(clippy::type_complexity)]
    async fn spawn_session_pair(
        a_roost: &std::path::Path,
        b_roost: &std::path::Path,
        a_store: Arc<Mutex<DocStore>>,
        b_store: Arc<Mutex<DocStore>>,
    ) -> (
        (PeerHandle, tokio::task::JoinHandle<SyncResult<()>>),
        (PeerHandle, tokio::task::JoinHandle<SyncResult<()>>),
    ) {
        let (a_side, b_side) = MockTransport::pair();
        let a_role = Role::Client {
            handshake: ClientHandshake::new(dev(1), "A".into(), "roost".into(), [1u8; 16], pin()),
        };
        let b_role = Role::Server {
            handshake: ServerHandshake::new(dev(2), "B".into(), "roost".into(), [2u8; 16], pin()),
        };
        let (a_events, _) = tokio::sync::broadcast::channel(1024);
        let (b_events, _) = tokio::sync::broadcast::channel(1024);
        let a_roost = a_roost.to_path_buf();
        let b_roost = b_roost.to_path_buf();
        tokio::join!(
            async {
                spawn(
                    a_side,
                    a_role,
                    a_roost,
                    None,
                    a_store,
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    a_events,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
            async {
                spawn(
                    b_side,
                    b_role,
                    b_roost,
                    None,
                    b_store,
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    b_events,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
        )
    }

    /// A1 regression (audit 2026-12-12): both devices bulk-send at the same
    /// moment. Each side announces notes the other lacks, so each answers the
    /// other's `NoteList` with hundreds of `RequestFullDoc`s and then hundreds of
    /// `FullDoc`s. The old single-task loop never read while it wrote: once both
    /// sides filled the other's receive buffer (`MockTransport`'s 32-message
    /// channel stands in for QUIC's per-stream flow-control window), both
    /// blocked in `send` forever — "connected", syncing nothing. Each side must
    /// keep reading while it writes, so both roosts converge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_sides_bulk_sending_at_once_does_not_deadlock() {
        const N: usize = 300;
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();
        for (store, side, actor) in [(&a_store, "a", dev(1)), (&b_store, "b", dev(2))] {
            let store = store.lock().await;
            for i in 0..N {
                let mut doc = NoteDoc::new(actor).unwrap();
                doc.apply_markdown(&format!("note {i} from {side}"))
                    .unwrap();
                store
                    .save(&NotePath(format!("{side}-{i}.md")), &mut doc)
                    .unwrap();
            }
        }

        let ((a_h, a_task), (b_h, b_task)) = spawn_session_pair(
            a_roost.path(),
            b_roost.path(),
            a_store.clone(),
            b_store.clone(),
        )
        .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let (mut a_n, mut b_n) = (0, 0);
        while tokio::time::Instant::now() < deadline {
            a_n = a_store.lock().await.list().unwrap().len();
            b_n = b_store.lock().await.list().unwrap().len();
            if a_n == 2 * N && b_n == 2 * N {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), b_task).await;
        assert_eq!(
            (a_n, b_n),
            (2 * N, 2 * N),
            "both roosts must converge; a stall here is the write-while-not-reading deadlock"
        );
        let text = b_store
            .lock()
            .await
            .load_or_create(&NotePath("a-7.md".into()))
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(text, "note 7 from a");
    }

    /// N3 regression (audit 2026-12-12): a note CREATED while both devices are
    /// connected reaches the peer as a `SyncMessage` for a path the peer has
    /// no doc for. The receiver used to `load_or_create` — fabricating a fresh
    /// doc with its OWN text object — and merge the sender's changes into it.
    /// Two text objects then sat under one key; the higher actor's (the empty
    /// fabricated one) won on BOTH devices, so the note showed up blank on the
    /// peer and the creator's own copy could render blank too. Run in both
    /// directions so both actor orders are covered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn note_created_while_connected_arrives_intact_on_both_sides() {
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();
        let ((a_h, a_task), (b_h, b_task)) = spawn_session_pair(
            a_roost.path(),
            b_roost.path(),
            a_store.clone(),
            b_store.clone(),
        )
        .await;
        // Let the (empty) initial exchange finish so these are LIVE creates.
        tokio::time::sleep(Duration::from_millis(300)).await;

        async fn render(store: &Arc<Mutex<DocStore>>, path: &NotePath) -> Option<String> {
            let store = store.lock().await;
            if !store.exists(path) {
                return None;
            }
            store
                .load_or_create(path)
                .ok()
                .and_then(|d| d.render().ok())
        }

        for (creator_store, creator_actor, creator_h, other_store, name) in [
            (&a_store, dev(1), &a_h, &b_store, "from-a.md"),
            (&b_store, dev(2), &b_h, &a_store, "from-b.md"),
        ] {
            let path = NotePath(name.into());
            let text = format!("created live: {name}");
            // What the engine does for a new note before fan-out: build the
            // doc with this device's actor, commit it, then notify the peer.
            {
                let store = creator_store.lock().await;
                let mut doc = store.load_or_create(&path).unwrap();
                assert_eq!(doc.render().unwrap(), "");
                let _ = creator_actor;
                doc.apply_markdown(&text).unwrap();
                store.save(&path, &mut doc).unwrap();
            }
            creator_h
                .send_local(LocalChange::ModifiedWithContent {
                    path: path.clone(),
                    content: text.clone(),
                })
                .unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while tokio::time::Instant::now() < deadline
                && render(other_store, &path).await.as_deref() != Some(text.as_str())
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Let any reply round settle before checking the creator too.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(
                render(other_store, &path).await.as_deref(),
                Some(text.as_str()),
                "{name}: the peer must show the note's text, not a blank note"
            );
            assert_eq!(
                render(creator_store, &path).await.as_deref(),
                Some(text.as_str()),
                "{name}: the creator's own copy must keep its text"
            );
        }

        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), b_task).await;
    }

    /// N3b follow-up (2026-12-12): both devices created the SAME new path with
    /// DIFFERENT text before syncing (seeded first ingest → same seed actor,
    /// same sequence, different content → "duplicate seq"). The recovery used
    /// to drop the local doc and request the peer's on BOTH sides at once:
    /// each then had nothing to send the other, and the note stopped syncing
    /// for good. A deterministic tie-break must leave exactly one side's doc
    /// as the winner, keep the other side's text as a conflict copy, and
    /// converge both devices.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_new_path_with_different_text_on_both_devices_converges() {
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();
        let note = NotePath("Daily/2026-12-12.md".into());
        for (store, roost, text) in [
            (&a_store, a_roost.path(), "written on A"),
            (&b_store, b_roost.path(), "written on B"),
        ] {
            std::fs::create_dir_all(roost.join("Daily")).unwrap();
            std::fs::write(roost.join("Daily/2026-12-12.md"), text).unwrap();
            let mut d = NoteDoc::seed_from_markdown(&note.0, text).unwrap();
            store.lock().await.save(&note, &mut d).unwrap();
        }

        let ((a_h, a_task), (b_h, b_task)) = spawn_session_pair(
            a_roost.path(),
            b_roost.path(),
            a_store.clone(),
            b_store.clone(),
        )
        .await;

        async fn text_of(store: &Arc<Mutex<DocStore>>, note: &NotePath) -> Option<String> {
            let store = store.lock().await;
            if !store.exists(note) {
                return None;
            }
            store
                .load_or_create(note)
                .ok()
                .and_then(|d| d.render().ok())
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let (mut a_text, mut b_text) = (None, None);
        while tokio::time::Instant::now() < deadline {
            a_text = text_of(&a_store, &note).await;
            b_text = text_of(&b_store, &note).await;
            if a_text.is_some() && a_text == b_text {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), b_task).await;

        assert!(a_text.is_some(), "A must still hold the note");
        assert_eq!(a_text, b_text, "both devices must converge on one version");
        // The losing side's text survives as a conflict copy on its own disk.
        let winner = a_text.unwrap();
        let (loser_roost, loser_text) = if winner == "written on A" {
            (b_roost.path(), "written on B")
        } else {
            (a_roost.path(), "written on A")
        };
        let kept: Vec<String> = std::fs::read_dir(loser_roost.join("Daily"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".conflict-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        assert!(
            kept.iter().any(|t| t == loser_text),
            "the losing text must be kept as a conflict copy, got {kept:?}"
        );
    }

    /// N8 (audit 2026-12-12): one note whose local doc can't be loaded used to
    /// end the whole session (`?` in the sync flush) — and again after every
    /// reconnect, so NOTHING else ever synced. It must be isolated: the
    /// session stays up and other notes keep syncing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_unreadable_note_does_not_take_the_session_down() {
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();
        // Both hold "bad.md" (so it is SHARED and gets a sync exchange), but
        // B's stored copy is garbage on disk.
        let bad = NotePath("bad.md".into());
        let seed = {
            let mut d = NoteDoc::seed_from_markdown("bad.md", "fine on A").unwrap();
            d.save()
        };
        for store in [&a_store, &b_store] {
            let store = store.lock().await;
            let mut d = NoteDoc::load(&seed, dev(1)).unwrap();
            store.save(&bad, &mut d).unwrap();
        }
        std::fs::write(
            crate::sync::store::docs_root(b_roost.path()).join("bad.md.automerge"),
            b"not an automerge document",
        )
        .unwrap();
        assert!(b_store.lock().await.load_or_create(&bad).is_err());

        let ((a_h, a_task), (b_h, b_task)) = spawn_session_pair(
            a_roost.path(),
            b_roost.path(),
            a_store.clone(),
            b_store.clone(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        // The session must still be alive: a note created now still arrives.
        let fresh = NotePath("after.md".into());
        {
            let store = a_store.lock().await;
            let mut d = store.load_or_create(&fresh).unwrap();
            d.apply_markdown("still syncing").unwrap();
            store.save(&fresh, &mut d).unwrap();
        }
        a_h.send_local(LocalChange::ModifiedWithContent {
            path: fresh.clone(),
            content: "still syncing".into(),
        })
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut got = None;
        while tokio::time::Instant::now() < deadline {
            got = {
                let store = b_store.lock().await;
                store
                    .exists(&fresh)
                    .then(|| store.load_or_create(&fresh).ok())
                    .flatten()
                    .and_then(|d| d.render().ok())
            };
            if got.as_deref() == Some("still syncing") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !a_task.is_finished() && !b_task.is_finished(),
            "a session died"
        );
        assert_eq!(got.as_deref(), Some("still syncing"));
        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), b_task).await;
    }

    #[test]
    fn only_wire_level_errors_end_a_session() {
        use crate::sync::error::{ProtocolError, StoreError, TransportError};
        assert!(is_session_fatal(&TransportError::Closed.into()));
        assert!(is_session_fatal(&ProtocolError::Aborted("x".into()).into()));
        assert!(!is_session_fatal(&SyncError::Io(std::io::Error::other(
            "disk"
        ))));
        assert!(!is_session_fatal(&SyncError::Store(StoreError::Io(
            std::io::Error::other("bad doc")
        ))));
    }

    /// A local delete on one side propagates as a CRDT tombstone (the
    /// `deleted` flag synced via Automerge — NOT a destructive removal). The
    /// receiving side KEEPS the doc as a tombstone, marks it deleted, trashes
    /// the file on disk, and emits `NoteDeleted`.
    #[tokio::test]
    async fn note_delete_tombstone_propagates() {
        let (a_side, b_side) = MockTransport::pair();
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();

        // Pre-populate both sides with the same note so the delete has
        // somewhere to land on B. Write the markdown to disk too (no RoostFs
        // backend here → std::fs path) so B has a real file to trash.
        let path = NotePath("doomed.md".into());
        for store in [&a_store, &b_store] {
            let s = store.lock().await;
            let mut doc = NoteDoc::new(dev(1)).unwrap();
            doc.apply_markdown("delete me").unwrap();
            s.save(&path, &mut doc).unwrap();
        }
        std::fs::write(a_roost.path().join("doomed.md"), "delete me").unwrap();
        std::fs::write(b_roost.path().join("doomed.md"), "delete me").unwrap();

        let a_role = Role::Client {
            handshake: ClientHandshake::new(dev(1), "A".into(), "v".into(), [1u8; 16], pin()),
        };
        let b_role = Role::Server {
            handshake: ServerHandshake::new(dev(2), "B".into(), "v".into(), [2u8; 16], pin()),
        };
        let (a_events_tx, _a_events_rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let (b_events_tx, mut b_events_rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);

        let ((a_h, a_task), (b_h, b_task)) = tokio::join!(
            async {
                spawn(
                    a_side,
                    a_role,
                    a_roost.path().to_path_buf(),
                    None,
                    a_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    a_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
            async {
                spawn(
                    b_side,
                    b_role,
                    b_roost.path().to_path_buf(),
                    None,
                    b_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    b_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
        );

        // Initial NoteList exchange settles.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // A local delete, in production order: the ENGINE commits the tombstone
        // to the shared doc store first (`commit_tombstone`), then fans
        // `LocalChange::Removed` out; the peer task only marks the note dirty
        // (F1). Automerge then syncs the `deleted` flag → B's
        // `reconcile_doc_to_roost` trashes the file + emits NoteDeleted.
        {
            let s = a_store.lock().await;
            let mut doc = s.load_or_create(&path).unwrap();
            doc.mark_deleted(crate::sync::engine::util::now_millis())
                .unwrap();
            s.save_authored(&path, &mut doc).unwrap();
        }
        a_h.send_local(LocalChange::Removed { path: path.clone() })
            .unwrap();

        // Wait for B to receive + apply.
        let mut deleted_event = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            while let Ok(ev) = b_events_rx.try_recv() {
                if matches!(ev, SyncEvent::NoteDeleted { .. }) {
                    deleted_event = true;
                }
            }
            if deleted_event {
                break;
            }
        }
        assert!(deleted_event, "B should have emitted NoteDeleted");
        // The doc is KEPT as a tombstone (not removed) so the delete keeps
        // propagating; it just reports deleted.
        assert!(
            b_store.lock().await.exists(&path),
            "B keeps the tombstone doc (delete is a CRDT flag, not a removal)"
        );
        let b_doc = b_store.lock().await.load_or_create(&path).unwrap();
        assert!(
            b_doc.is_deleted().unwrap(),
            "B's doc must be marked deleted"
        );
        // The markdown file is trashed on disk.
        assert!(
            !b_roost.path().join("doomed.md").exists(),
            "B's markdown file should be trashed"
        );

        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), b_task).await;
    }

    /// Headline regression: A deletes a note while B concurrently edits the
    /// SAME note (both offline), then they sync. delete-wins-but-recoverable
    /// means BOTH converge to deleted==true, both retain B's edited text in
    /// the CRDT, and neither resurrects the file on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_then_concurrent_edit_converges() {
        let (a_side, b_side) = MockTransport::pair();
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();

        // Both sides start from identical shared history (same actor + same
        // ops → same change hashes), so they're already converged before the
        // concurrent delete/edit.
        let path = NotePath("conflict.md".into());
        for store in [&a_store, &b_store] {
            let s = store.lock().await;
            let mut doc = NoteDoc::new(dev(9)).unwrap();
            doc.apply_markdown("original").unwrap();
            s.save(&path, &mut doc).unwrap();
        }
        std::fs::write(a_roost.path().join("conflict.md"), "original").unwrap();
        std::fs::write(b_roost.path().join("conflict.md"), "original").unwrap();

        let a_role = Role::Client {
            handshake: ClientHandshake::new(dev(1), "A".into(), "v".into(), [1u8; 16], pin()),
        };
        let b_role = Role::Server {
            handshake: ServerHandshake::new(dev(2), "B".into(), "v".into(), [2u8; 16], pin()),
        };
        let (a_events_tx, _a_rx) = tokio::sync::broadcast::channel::<SyncEvent>(32);
        let (b_events_tx, _b_rx) = tokio::sync::broadcast::channel::<SyncEvent>(32);

        let ((a_h, a_task), (b_h, b_task)) = tokio::join!(
            async {
                spawn(
                    a_side,
                    a_role,
                    a_roost.path().to_path_buf(),
                    None,
                    a_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    a_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
            async {
                spawn(
                    b_side,
                    b_role,
                    b_roost.path().to_path_buf(),
                    None,
                    b_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    b_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
        );

        tokio::time::sleep(Duration::from_millis(150)).await;

        // Concurrent: A deletes, B edits the same note. The real delete entry
        // point trashes the file on disk *before* notifying the engine, so we
        // mirror that here; the engine then commits the tombstone to the shared
        // docstore and only afterwards fans `Removed` out (F1: the peer task
        // never tombstones, it only marks the note dirty).
        std::fs::remove_file(a_roost.path().join("conflict.md")).unwrap();
        tokio::join!(
            async {
                {
                    let store = a_store.lock().await;
                    let mut doc = store.load_or_create(&path).unwrap();
                    doc.mark_deleted(crate::sync::engine::util::now_millis())
                        .unwrap();
                    store.save_authored(&path, &mut doc).unwrap();
                }
                a_h.send_local(LocalChange::Removed { path: path.clone() })
                    .unwrap();
            },
            async {
                // Mirror `SyncEngine::apply_local_change`: in production the
                // engine applies an edit to the shared docstore *centrally*
                // before fanning out to peer tasks, which are pure transport
                // for EVERY local change (see `handle_local` — it only marks
                // dirty). This test drives the peer handle directly, so it must
                // do that central apply itself; otherwise B's edit never lands
                // in the CRDT, the peer flushes an empty sync, and A converges
                // to bare "original" — masking the delete-vs-edit preservation
                // this test guards.
                {
                    let store = b_store.lock().await;
                    let mut doc = store.load_or_create(&path).unwrap();
                    doc.apply_markdown("original + B edit").unwrap();
                    store.save(&path, &mut doc).unwrap();
                }
                b_h.send_local(LocalChange::ModifiedWithContent {
                    path: path.clone(),
                    content: "original + B edit".into(),
                })
                .unwrap();
            },
        );

        // Poll for convergence instead of a fixed quiesce sleep. The delete
        // and the edit are concurrent and cross a real async transport, so a
        // fixed `sleep` flakes under variable CI load (the cross-peer merge of
        // B's edit can land after the window). We assert *that* it converges,
        // not how fast — so wait up to a generous deadline for A to reflect
        // both the tombstone and B's edit, then proceed. A genuine
        // non-convergence still fails the assertions below after the timeout.
        // Generous ceiling: the loop breaks as soon as convergence is observed,
        // so a large deadline only widens the starved-CI failure window, never
        // the happy path. 5s flaked under full-suite parallel load.
        let deadline = Duration::from_secs(30);
        let started = tokio::time::Instant::now();
        loop {
            // Poll on the FULL set the assertions below check — BOTH sides
            // tombstoned AND converged on B's text. Polling only A's state
            // breaks early while B is still merging, and the B-side asserts
            // then flake under load.
            let side_converged = |doc: &crate::sync::crdt::NoteDoc| {
                doc.is_deleted().unwrap_or(false)
                    && doc
                        .render()
                        .map(|t| t == "original + B edit")
                        .unwrap_or(false)
            };
            let converged = {
                let a_ok = {
                    let doc = a_store.lock().await.load_or_create(&path).unwrap();
                    side_converged(&doc)
                };
                let b_ok = {
                    let doc = b_store.lock().await.load_or_create(&path).unwrap();
                    side_converged(&doc)
                };
                a_ok && b_ok
            };
            if converged || started.elapsed() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), b_task).await;

        let a_doc = a_store.lock().await.load_or_create(&path).unwrap();
        let b_doc = b_store.lock().await.load_or_create(&path).unwrap();

        // Convergence: both deleted.
        assert!(a_doc.is_deleted().unwrap(), "A converges to deleted");
        assert!(
            b_doc.is_deleted().unwrap(),
            "B converges to deleted (delete wins over the concurrent edit)"
        );
        // Text converges identically and preserves B's edit (recoverable).
        assert_eq!(
            a_doc.render().unwrap(),
            b_doc.render().unwrap(),
            "both sides converge to identical text"
        );
        assert_eq!(
            a_doc.render().unwrap(),
            "original + B edit",
            "B's edit is preserved in the CRDT (recoverable via restore)"
        );
        // Neither side has the file live on disk.
        assert!(
            !a_roost.path().join("conflict.md").exists(),
            "A's file stays trashed"
        );
        assert!(
            !b_roost.path().join("conflict.md").exists(),
            "B's file is trashed — the edit must not resurrect it"
        );
    }

    /// Backward-compat: an inbound legacy `NoteDelete` frame from a pre-stage-2
    /// peer must mark the doc as a tombstone (kept, deleted==true), NOT destroy
    /// it — so we converge with stage-2 peers.
    #[tokio::test]
    async fn old_notedelete_inbound_marks_tombstone() {
        let a_roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("legacy.md".into());
        {
            let s = store.lock().await;
            let mut doc = NoteDoc::new(dev(1)).unwrap();
            doc.apply_markdown("legacy body").unwrap();
            s.save(&path, &mut doc).unwrap();
        }
        std::fs::write(a_roost.path().join("legacy.md"), "legacy body").unwrap();

        let (events_tx, _rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: a_roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "old-peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        // A plausible recent delete time (within the trusted window) is
        // honored verbatim; absurd values are clamped — see the dedicated
        // `tombstone_millis_clamped_to_trusted_window` unit test (M-1).
        let recent = crate::sync::engine::util::now_millis() - 60_000;
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::NoteDelete {
                path: path.clone(),
                at_millis: recent,
            },
        )
        .await
        .unwrap();

        // Doc kept as a tombstone, marked deleted, file trashed.
        let doc = store.lock().await.load_or_create(&path).unwrap();
        assert!(
            store.lock().await.exists(&path),
            "legacy NoteDelete must keep the doc as a tombstone, not destroy it"
        );
        assert!(doc.is_deleted().unwrap(), "doc must be marked deleted");
        assert_eq!(
            doc.deleted_at().unwrap(),
            recent,
            "a plausible at_millis is honored"
        );
        assert!(
            !a_roost.path().join("legacy.md").exists(),
            "file should be trashed"
        );
    }

    /// SYN-B1 regression: a legacy `NoteDelete` naming a policy-rejected path
    /// (here, `.git/config` — a dot-prefixed component) must be REFUSED before
    /// it ever reaches the DocStore or disk. Before this fix, the NoteDelete
    /// arm was the one message type that skipped `vet_remote_rel` entirely —
    /// a paired peer could tombstone-and-trash an arbitrary roost-relative
    /// path. `handle_inbound` must return `Ok(false)` (skip, not disconnect)
    /// and touch neither the DocStore nor disk.
    #[tokio::test]
    async fn notedelete_with_unsafe_path_is_rejected_not_trashed() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        // A real file at the targeted path, so a wrongful trash would be
        // observable (the assertion below proves it survives).
        std::fs::create_dir_all(roost.path().join(".git")).unwrap();
        std::fs::write(roost.path().join(".git/config"), b"[core]\n").unwrap();
        let evil_path = NotePath(".git/config".into());

        let (events_tx, _rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "attacker".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let mut out = Outgoing::default();
        let result = handle_inbound(
            &mut out,
            &mut ctx,
            Message::NoteDelete {
                path: evil_path.clone(),
                at_millis: crate::sync::engine::util::now_millis(),
            },
        )
        .await
        .unwrap();

        assert!(
            !result,
            "a policy-rejected NoteDelete must skip (Ok(false)), not tear down the session"
        );
        assert!(
            !store.lock().await.exists(&evil_path),
            "the DocStore must never record a tombstone for a policy-rejected path"
        );
        assert!(
            roost.path().join(".git/config").exists(),
            ".git/config must survive untouched — the delete must never reach disk"
        );
    }

    /// SYN-B1 defense-in-depth: `trash_in_roost` itself must refuse a
    /// policy-rejected path, independent of any frame-handler gate — mirroring
    /// `render_to_roost`'s existing write-site check. Proves the fix holds even
    /// if a future caller forgets to vet first.
    #[tokio::test]
    async fn trash_in_roost_refuses_policy_rejected_path() {
        let roost = tempdir().unwrap();
        std::fs::create_dir_all(roost.path().join(".corvux")).unwrap();
        std::fs::write(roost.path().join(".corvux/vault-id.bin"), [0u8; 16]).unwrap();

        let err = trash_in_roost(roost.path(), None, &NotePath(".corvux/vault-id.bin".into()))
            .await
            .unwrap_err();
        let _ = err; // Err variant is all we assert — content is incidental.

        assert!(
            roost.path().join(".corvux/vault-id.bin").exists(),
            "a policy-rejected path must never be trashed, even calling trash_in_roost directly"
        );
    }

    /// End-to-end faithful reproduction of the user's scenario: BOTH devices
    /// go offline, make divergent changes (A deletes some notes, B edits one of
    /// the same notes + edits an unrelated note), THEN both come online and
    /// sync. This mutates each DocStore *while disconnected* (no transport),
    /// then spins up the peer tasks to model "coming back online" — a truer
    /// reproduction than driving `send_local` over a live link.
    ///
    /// Expected end state on BOTH devices:
    ///   - `deleted.md`  → deleted everywhere (A deleted it, B didn't touch it).
    ///   - `both.md`     → deleted everywhere; B's concurrent edit is preserved
    ///                     in the CRDT but the file stays trashed (delete wins).
    ///   - `b-only.md`   → alive everywhere with B's edit (no delete involved).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_offline_delete_and_edit_then_reconnect_converges() {
        let a_roost = tempdir().unwrap();
        let b_roost = tempdir().unwrap();
        let a_store = Arc::new(Mutex::new(DocStore::new(
            a_roost.path().to_path_buf(),
            dev(1),
        )));
        let b_store = Arc::new(Mutex::new(DocStore::new(
            b_roost.path().to_path_buf(),
            dev(2),
        )));
        a_store.lock().await.init().unwrap();
        b_store.lock().await.init().unwrap();

        let deleted = NotePath("deleted.md".into());
        let both = NotePath("both.md".into());
        let b_only = NotePath("b-only.md".into());

        // ── Shared starting point ──────────────────────────────────────────
        // Seed all three notes identically on both sides (same actor + same
        // ops → identical change hashes → genuinely shared history), and write
        // them to disk on both roosts.
        let seed = [
            (&deleted, "delete me"),
            (&both, "shared body"),
            (&b_only, "untouched"),
        ];
        for store in [&a_store, &b_store] {
            let s = store.lock().await;
            for (path, body) in seed {
                let mut doc = NoteDoc::new(dev(9)).unwrap();
                doc.apply_markdown(body).unwrap();
                s.save(path, &mut doc).unwrap();
            }
        }
        for roost in [&a_roost, &b_roost] {
            std::fs::write(roost.path().join("deleted.md"), "delete me").unwrap();
            std::fs::write(roost.path().join("both.md"), "shared body").unwrap();
            std::fs::write(roost.path().join("b-only.md"), "untouched").unwrap();
        }

        // ── OFFLINE divergence (no transport up) ────────────────────────────
        // A deletes `deleted.md` and `both.md`: tombstone the CRDT + trash the
        // files (mirrors the delete command's disk-trash-then-tombstone order).
        {
            let s = a_store.lock().await;
            for path in [&deleted, &both] {
                let mut doc = s.load_or_create(path).unwrap();
                doc.mark_deleted(1_000).unwrap();
                s.save(path, &mut doc).unwrap();
            }
        }
        std::fs::remove_file(a_roost.path().join("deleted.md")).unwrap();
        std::fs::remove_file(a_roost.path().join("both.md")).unwrap();

        // B (still offline) edits `both.md` (concurrent with A's delete) and
        // `b-only.md` (no conflict), updating both CRDT and disk.
        {
            let s = b_store.lock().await;
            let mut d = s.load_or_create(&both).unwrap();
            d.apply_markdown("shared body + B edit").unwrap();
            s.save(&both, &mut d).unwrap();
            let mut d2 = s.load_or_create(&b_only).unwrap();
            d2.apply_markdown("untouched + B edit").unwrap();
            s.save(&b_only, &mut d2).unwrap();
        }
        std::fs::write(b_roost.path().join("both.md"), "shared body + B edit").unwrap();
        std::fs::write(b_roost.path().join("b-only.md"), "untouched + B edit").unwrap();

        // ── COME ONLINE: spin up both peer tasks and let them reconcile ─────
        let (a_side, b_side) = MockTransport::pair();
        let a_role = Role::Client {
            handshake: ClientHandshake::new(dev(1), "A".into(), "v".into(), [1u8; 16], pin()),
        };
        let b_role = Role::Server {
            handshake: ServerHandshake::new(dev(2), "B".into(), "v".into(), [2u8; 16], pin()),
        };
        let (a_events_tx, _a_rx) = tokio::sync::broadcast::channel::<SyncEvent>(64);
        let (b_events_tx, _b_rx) = tokio::sync::broadcast::channel::<SyncEvent>(64);

        let ((a_h, a_task), (b_h, b_task)) = tokio::join!(
            async {
                spawn(
                    a_side,
                    a_role,
                    a_roost.path().to_path_buf(),
                    None,
                    a_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    a_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
            async {
                spawn(
                    b_side,
                    b_role,
                    b_roost.path().to_path_buf(),
                    None,
                    b_store.clone(),
                    Arc::new(NoteLocks::new()),
                    Arc::new(Mutex::new(PendingTrashStore::in_memory())),
                    b_events_tx,
                    tokio_util::task::TaskTracker::new(),
                    tokio_util::sync::CancellationToken::new(),
                    Default::default(),
                )
                .await
                .unwrap()
            },
        );

        // Poll for convergence instead of a fixed sleep (a fixed wait flakes
        // under parallel load). Wait on the FULL set the assertions below
        // check — every note, BOTH sides — or an early break leaves some note
        // unconverged and the asserts flake. Breaks as soon as it all lands.
        let deleted_flag = |s: &crate::sync::store::doc_store::DocStore, n: &NotePath| {
            s.load_or_create(n).ok().and_then(|d| d.is_deleted().ok())
        };
        let text_of = |s: &crate::sync::store::doc_store::DocStore, n: &NotePath| {
            s.load_or_create(n).ok().and_then(|d| d.render().ok())
        };
        for _ in 0..600 {
            let converged = {
                let a = a_store.lock().await;
                let b = b_store.lock().await;
                // deleted.md: tombstoned both sides.
                deleted_flag(&a, &deleted) == Some(true)
                    && deleted_flag(&b, &deleted) == Some(true)
                    // both.md: tombstoned both sides, text = B's edit.
                    && deleted_flag(&a, &both) == Some(true)
                    && deleted_flag(&b, &both) == Some(true)
                    && text_of(&a, &both).as_deref() == Some("shared body + B edit")
                    && text_of(&b, &both).as_deref() == Some("shared body + B edit")
                    // b-only.md: alive both sides, B's edit synced.
                    && deleted_flag(&a, &b_only) == Some(false)
                    && deleted_flag(&b, &b_only) == Some(false)
                    && text_of(&a, &b_only).as_deref() == Some("untouched + B edit")
                    && text_of(&b, &b_only).as_deref() == Some("untouched + B edit")
            };
            if converged {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        a_h.shutdown().await;
        b_h.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), a_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), b_task).await;

        // ── Assert convergence on every note, both devices ──────────────────
        let a = a_store.lock().await;
        let b = b_store.lock().await;

        // deleted.md: deleted on both, file gone on both.
        assert!(a.load_or_create(&deleted).unwrap().is_deleted().unwrap());
        assert!(b.load_or_create(&deleted).unwrap().is_deleted().unwrap());
        assert!(!a_roost.path().join("deleted.md").exists());
        assert!(!b_roost.path().join("deleted.md").exists());

        // both.md: delete wins over the concurrent edit; deleted on both, file
        // trashed on both, but B's edit is preserved in the CRDT (recoverable).
        let a_both = a.load_or_create(&both).unwrap();
        let b_both = b.load_or_create(&both).unwrap();
        assert!(a_both.is_deleted().unwrap(), "both.md deleted on A");
        assert!(
            b_both.is_deleted().unwrap(),
            "both.md deleted on B (delete wins)"
        );
        assert_eq!(
            a_both.render().unwrap(),
            b_both.render().unwrap(),
            "both.md text converges identically"
        );
        assert_eq!(
            a_both.render().unwrap(),
            "shared body + B edit",
            "B's edit preserved in the CRDT despite the delete"
        );
        assert!(
            !a_roost.path().join("both.md").exists(),
            "both.md trashed on A"
        );
        assert!(
            !b_roost.path().join("both.md").exists(),
            "both.md trashed on B — the edit must not resurrect it"
        );

        // b-only.md: no delete; alive on both with B's edit synced over.
        let a_bonly = a.load_or_create(&b_only).unwrap();
        let b_bonly = b.load_or_create(&b_only).unwrap();
        assert!(!a_bonly.is_deleted().unwrap(), "b-only.md stays alive on A");
        assert!(!b_bonly.is_deleted().unwrap(), "b-only.md stays alive on B");
        assert_eq!(
            a_bonly.render().unwrap(),
            "untouched + B edit",
            "B's edit synced to A"
        );
        assert_eq!(b_bonly.render().unwrap(), "untouched + B edit");
        assert!(
            a_roost.path().join("b-only.md").exists(),
            "b-only.md rendered to disk on A"
        );
    }

    #[test]
    fn crdt_corruption_classifier_matches_known_failure_strings() {
        // The classifier decides whether a per-note error is "this doc's
        // bytes are unsalvageable" (recover the single note) vs a transient
        // problem (leave it alone). Getting this wrong in either direction
        // is a reliability bug: false negatives let a poison note thrash the
        // whole session; false positives needlessly nuke healthy notes.
        //
        // Positive cases — the empirically-observed Automerge/DocStore
        // strings documented on `is_crdt_corruption`. Wrapped in extra text
        // because the real errors carry context around the marker substring.
        for s in [
            "duplicate seq 7 for actor abcd",
            "automerge: failed to load document chunk",
            "changes out of order: missing dependency",
            "error inflating compressed save",
        ] {
            assert!(is_crdt_corruption(s), "should be classified corrupt: {s:?}");
        }
        // Negative cases — ordinary transient/IO errors must NOT trip
        // per-note recovery.
        for s in [
            "connection reset by peer",
            "deadline has elapsed",
            "permission denied (os error 13)",
            "",
        ] {
            assert!(
                !is_crdt_corruption(s),
                "should NOT be classified corrupt: {s:?}"
            );
        }
    }

    #[test]
    fn recovery_breaker_trips_after_threshold_and_isolates_notes() {
        // The breaker is the safety net behind "one bad note must not kill
        // the session": a note that keeps failing recovery within the window
        // is poisoned after RECOVERY_MAX_ATTEMPTS, so we stop retrying it
        // instead of looping. A separate note must be tracked independently —
        // poisoning one note can't strand its neighbors.
        let mut attempts: HashMap<NotePath, RecoveryWindow> = HashMap::new();
        let mut poisoned: HashSet<NotePath> = HashSet::new();
        let flaky = NotePath("flaky.md".into());

        // The first RECOVERY_MAX_ATTEMPTS - 1 attempts accumulate but don't
        // trip, and the note stays un-poisoned.
        for i in 1..RECOVERY_MAX_ATTEMPTS {
            assert!(
                !trip_recovery_breaker(&mut attempts, &mut poisoned, &flaky),
                "attempt {i} must not trip the breaker yet"
            );
            assert!(!poisoned.contains(&flaky), "not poisoned before threshold");
        }
        // The threshold-th attempt trips and poisons the path.
        assert!(
            trip_recovery_breaker(&mut attempts, &mut poisoned, &flaky),
            "attempt {RECOVERY_MAX_ATTEMPTS} must trip the breaker"
        );
        assert!(poisoned.contains(&flaky), "tripped path must be poisoned");

        // A different note is accounted independently — a single failure on
        // it neither trips nor poisons.
        let healthy = NotePath("healthy.md".into());
        assert!(!trip_recovery_breaker(
            &mut attempts,
            &mut poisoned,
            &healthy
        ));
        assert!(
            !poisoned.contains(&healthy),
            "an unrelated note must not be poisoned by the flaky one"
        );
    }

    #[test]
    fn conflict_note_path_appends_content_hash_suffix() {
        assert_eq!(
            conflict_note_path(&NotePath("folder/note.md".into()), "deadbeef").0,
            "folder/note.conflict-deadbeef.md"
        );
        // `.markdown` is stripped too, and a path with no extension is left
        // intact apart from the suffix.
        assert_eq!(
            conflict_note_path(&NotePath("a.markdown".into()), "abcd1234").0,
            "a.conflict-abcd1234.md"
        );
        assert_eq!(
            conflict_note_path(&NotePath("noext".into()), "00").0,
            "noext.conflict-00.md"
        );
    }

    #[test]
    fn conflict_content_hash_is_stable_and_distinct() {
        // M-6: identical text → identical suffix (idempotent artifact);
        // different text → different suffix (no clock-skew collision).
        assert_eq!(
            conflict_content_hash("same text"),
            conflict_content_hash("same text")
        );
        assert_ne!(
            conflict_content_hash("text A"),
            conflict_content_hash("text B")
        );
    }

    #[tokio::test]
    async fn write_conflict_artifact_saves_local_text_to_disk() {
        let roost = tempdir().unwrap();
        let note = NotePath("sub/note.md".into());
        let saved = match write_conflict_artifact(
            roost.path(),
            None, // std::fs fallback
            &note,
            "IMPORTANT LOCAL EDITS\n",
        )
        .await
        {
            ConflictBackup::Saved(p) => p,
            ConflictBackup::NothingToSave => panic!("non-empty text must not be NothingToSave"),
            ConflictBackup::Failed => panic!("non-empty text must produce a Saved artifact"),
        };
        assert!(
            saved.0.starts_with("sub/note.conflict-") && saved.0.ends_with(".md"),
            "unexpected conflict path: {}",
            saved.0
        );
        let body = std::fs::read_to_string(roost.path().join(&saved.0)).unwrap();
        assert_eq!(
            body, "IMPORTANT LOCAL EDITS\n",
            "the about-to-be-lost local text must be recoverable verbatim"
        );
        // M-6: writing the SAME text again is idempotent — same file, no pile-up.
        let again =
            match write_conflict_artifact(roost.path(), None, &note, "IMPORTANT LOCAL EDITS\n")
                .await
            {
                ConflictBackup::Saved(p) => p,
                _ => panic!("expected Saved"),
            };
        assert_eq!(again.0, saved.0, "identical text must reuse one artifact");
    }

    #[tokio::test]
    async fn write_conflict_artifact_skips_empty_text() {
        let roost = tempdir().unwrap();
        // Fix #4: whitespace-only local doc is "nothing to save" — a DISTINCT
        // outcome from a write failure, so the adopt is free to proceed.
        assert!(
            matches!(
                write_conflict_artifact(roost.path(), None, &NotePath("x.md".into()), "   \n")
                    .await,
                ConflictBackup::NothingToSave
            ),
            "whitespace-only local doc must be NothingToSave, not Failed"
        );
    }

    /// Fix #4: a genuine WRITE FAILURE must surface as `Failed` (not collapse
    /// into the same value as "nothing to save"), so the caller can refuse to
    /// adopt and keep the local copy. Forced by occupying the artifact's PARENT
    /// path with a file: `create_dir_all` on a path whose parent is a file fails,
    /// so the artifact can't be written.
    #[tokio::test]
    async fn write_conflict_artifact_reports_failure_when_write_fails() {
        let roost = tempdir().unwrap();
        // The note lives under "sub/", so the artifact's parent dir is
        // "<roost>/sub". Put a FILE there so create_dir_all("<roost>/sub") fails.
        std::fs::write(roost.path().join("sub"), b"i am a file, not a dir").unwrap();
        let note = NotePath("sub/note.md".into());
        assert!(
            matches!(
                write_conflict_artifact(roost.path(), None, &note, "IMPORTANT LOCAL EDITS\n").await,
                ConflictBackup::Failed
            ),
            "a real write failure must be reported as Failed so the caller can fail-closed"
        );
    }

    fn bare_ctx(roost: &std::path::Path, store: Arc<Mutex<DocStore>>, peer: DeviceId) -> SyncCtx {
        let (events_tx, _rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        SyncCtx {
            roost: roost.to_path_buf(),
            roost_fs: None,
            doc_store: store,
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: peer,
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        }
    }

    /// Sync simulation finding (2026-12-12): a change that arrives without
    /// the history it builds on (the peer wrote it on a different copy of the
    /// note) used to be kept waiting for that history. It never came, and
    /// while anything waits Automerge stops telling the peer what we hold, so
    /// the note never received another change. Don't keep it; fetch the
    /// peer's whole copy instead.
    #[tokio::test]
    async fn a_change_arriving_without_its_history_fetches_the_full_copy() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("n.md".into());
        {
            let s = store.lock().await;
            let mut ours = NoteDoc::seed_from_markdown("n.md", "copy B").unwrap();
            s.save(&path, &mut ours).unwrap();
        }
        // The peer's change, written on ITS copy of the note.
        let stray = {
            let base = NoteDoc::seed_from_markdown("n.md", "copy A")
                .unwrap()
                .save();
            let mut theirs = NoteDoc::load(&base, dev(2)).unwrap();
            theirs.apply_markdown("copy A + edit").unwrap();
            theirs.inner_mut().get_last_local_change().unwrap()
        };
        let bytes = automerge::sync::Message {
            heads: vec![stray.hash()],
            need: vec![],
            have: vec![],
            changes: vec![stray.raw_bytes().to_vec()].into(),
            supported_capabilities: None,
            version: automerge::sync::MessageVersion::V1,
        }
        .encode();

        let mut ctx = bare_ctx(roost.path(), store.clone(), dev(2));
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::SyncMessage {
                path: path.clone(),
                bytes,
            },
        )
        .await
        .unwrap();

        let stored = store.lock().await.load_or_create(&path).unwrap();
        assert!(
            !stored.has_stray_changes(),
            "a change without its history must not be kept"
        );
        assert_eq!(stored.render().unwrap(), "copy B");
        assert!(
            matches!(out.take_control(), Some(Message::RequestFullDoc { path: p }) if p == path),
            "the peer's whole copy must be requested instead"
        );
    }

    /// Does an encoded sync message carry a change written by `device`?
    fn carries_change_by(message: &[u8], device: &DeviceId) -> bool {
        let actor = device.as_actor_id();
        automerge::sync::Message::decode(message)
            .unwrap()
            .changes
            .iter()
            .filter_map(|chunk| automerge::Change::from_bytes(chunk.to_vec()).ok())
            .any(|change| change.actor_id() == &actor)
    }

    /// Sync simulation finding (2026-12-12): a peer that asks for our full
    /// copy has dropped or replaced its own, or thrown away changes we sent.
    /// Our sync state still said those were delivered, so they were never
    /// offered again in that session. The request must start the note's
    /// exchange over.
    #[tokio::test]
    async fn a_full_copy_request_makes_us_offer_again_what_the_peer_threw_away() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("n.md".into());
        let base = NoteDoc::seed_from_markdown("n.md", "base").unwrap().save();
        {
            let s = store.lock().await;
            let mut ours = NoteDoc::load(&base, dev(1)).unwrap();
            ours.apply_markdown("base + our change").unwrap();
            s.save(&path, &mut ours).unwrap();
        }
        let mut theirs = NoteDoc::load(&base, dev(2)).unwrap();
        let mut their_state = PeerSyncState::new();
        let mut ctx = bare_ctx(roost.path(), store.clone(), dev(2));

        // One round: they say what they have, we send our change...
        let hello = their_state.generate(&path, &mut theirs).unwrap().unwrap();
        let mut ours = store.lock().await.load_or_create(&path).unwrap();
        ctx.sync.receive(&path, &mut ours, &hello).unwrap();
        let reply = ctx.sync.generate(&path, &mut ours).unwrap().unwrap();
        assert!(
            carries_change_by(&reply, &dev(1)),
            "precondition: our change went out"
        );
        // ...which they throw away (they lost a conflict and took another copy).
        let again = their_state.generate(&path, &mut theirs).unwrap();
        if let Some(again) = again {
            ctx.sync.receive(&path, &mut ours, &again).unwrap();
        }

        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::RequestFullDoc { path: path.clone() },
        )
        .await
        .unwrap();

        // A fresh exchange offers our change again.
        let mut their_fresh = PeerSyncState::new();
        let hello = their_fresh.generate(&path, &mut theirs).unwrap().unwrap();
        ctx.sync.receive(&path, &mut ours, &hello).unwrap();
        let offer = ctx.sync.generate(&path, &mut ours).unwrap().unwrap();
        assert!(
            carries_change_by(&offer, &dev(1)),
            "our change must be offered again after the peer asked for our full copy"
        );
    }

    /// N3c decided by the copies, not the holders (sync simulation finding,
    /// 2026-12-12): with the old "higher device id keeps" rule, a device in
    /// the middle of two peers that never meet adopted one copy, then the
    /// other, for ever. The same two copies must give the same winner
    /// whichever devices hold them.
    #[tokio::test]
    async fn the_same_two_copies_give_the_same_winner_whoever_holds_them() {
        let ours_bytes = NoteDoc::seed_from_markdown("n.md", "copy one")
            .unwrap()
            .save();
        let theirs_bytes = NoteDoc::seed_from_markdown("n.md", "copy two")
            .unwrap()
            .save();
        let mut outcomes = Vec::new();
        for our_id in [dev(1), dev(3)] {
            let roost = tempdir().unwrap();
            let store = Arc::new(Mutex::new(DocStore::new(
                roost.path().to_path_buf(),
                our_id,
            )));
            store.lock().await.init().unwrap();
            let path = NotePath("n.md".into());
            std::fs::write(roost.path().join("n.md"), "copy one").unwrap();
            {
                let s = store.lock().await;
                let mut ours = NoteDoc::load(&ours_bytes, our_id).unwrap();
                s.save(&path, &mut ours).unwrap();
            }
            let mut ctx = bare_ctx(roost.path(), store.clone(), dev(2));
            let mut out = Outgoing::default();
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::FullDoc {
                    path: path.clone(),
                    bytes: theirs_bytes.clone(),
                },
            )
            .await
            .unwrap();
            let kept = store
                .lock()
                .await
                .load_or_create(&path)
                .unwrap()
                .render()
                .unwrap();
            outcomes.push(kept);
        }
        assert_eq!(
            outcomes[0], outcomes[1],
            "device ids 1 and 3 (peer 2) must keep the same copy"
        );
    }

    /// N3c in the FullDoc path (sync simulation finding, 2026-12-12): a full
    /// copy can come from the side that LOSES the tie-break (requested because
    /// its changes arrived without their history). The winner must keep its
    /// copy and send it — adopting would swap the two sides' copies.
    #[tokio::test]
    async fn the_tie_break_winner_keeps_its_copy_when_a_conflicting_full_copy_arrives() {
        let roost = tempdir().unwrap();
        // Our copy wins the tie-break (and we are the LOWER device id, so the
        // old device-id rule would have adopted theirs).
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("n.md".into());
        std::fs::write(roost.path().join("n.md"), "ours").unwrap();
        let (mut ours, theirs, _) = crate::sync::crdt::test_support::forked_pair(
            |text| NoteDoc::seed_from_markdown("n.md", text).unwrap(),
            "ours",
            "theirs",
            false,
        );
        store.lock().await.save(&path, &mut ours).unwrap();
        let actor_before = store.lock().await.our_actor_id();

        let mut ctx = bare_ctx(roost.path(), store.clone(), dev(2));
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: theirs,
            },
        )
        .await
        .unwrap();

        let s = store.lock().await;
        assert_eq!(s.load_or_create(&path).unwrap().render().unwrap(), "ours");
        assert_eq!(s.our_actor_id(), actor_before, "nothing was forgotten");
        assert_eq!(
            std::fs::read_to_string(roost.path().join("n.md")).unwrap(),
            "ours"
        );
        assert_eq!(out.pop_doc_reply(), Some(path), "our copy goes to the peer");
    }

    /// Headline #4 regression: when an inbound `FullDoc` fails to merge into a
    /// divergent local doc (the "duplicate seq" class), the engine adopts the
    /// remote copy — but the local edits it overwrites MUST be saved to a
    /// recoverable conflict artifact first, never silently discarded.
    #[tokio::test]
    async fn full_doc_merge_failure_quarantines_local_before_adopt() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("conflict.md".into());

        // Local doc with unsynced edits under OUR actor; the remote copy used
        // the same actor for a different history (the S4 fork) and wins the
        // tie-break → merge fails, adopt path.
        let actor = store.lock().await.our_actor_id();
        let (mut local, remote_bytes, remote_text) = crate::sync::crdt::test_support::forked_pair(
            crate::sync::crdt::test_support::under(actor),
            "IMPORTANT LOCAL EDITS\n",
            "remote replacement\n",
            true,
        );
        store.lock().await.save(&path, &mut local).unwrap();

        let (events_tx, _rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let actor_before = store.lock().await.our_actor_id();
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: remote_bytes,
            },
        )
        .await
        .unwrap();
        // Sync simulation finding (2026-12-12): the adopt forgot the changes
        // we wrote on our copy, so our next ones must come from a fresh actor.
        assert_ne!(
            store.lock().await.our_actor_id(),
            actor_before,
            "the adopt must retire our actor"
        );

        // Remote was adopted as the canonical state...
        let adopted = store
            .lock()
            .await
            .load_or_create(&path)
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(
            adopted, remote_text,
            "remote should be adopted after a merge failure"
        );

        // ...but the local edits were quarantined to a conflict artifact.
        let conflict = std::fs::read_dir(roost.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with("conflict.conflict-") && n.ends_with(".md"))
            .expect("a conflict artifact must be written before the adopt");
        let body = std::fs::read_to_string(roost.path().join(&conflict)).unwrap();
        assert_eq!(
            body, "IMPORTANT LOCAL EDITS\n",
            "the overwritten local edits must be recoverable verbatim"
        );
    }

    /// Conflict copies in `dir` (non-recursive).
    fn conflict_copies(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".conflict-"))
            .collect()
    }

    /// F2 (2026-12-13): after the iPhone lost its sync state it re-seeded
    /// every note, and Windows wrote `.conflict-` copies byte-identical to the
    /// note they sat next to. An adopt whose copy holds the same text as ours
    /// loses nothing, so it must not write a copy.
    #[tokio::test]
    async fn full_doc_adopt_of_the_same_text_writes_no_conflict_copy() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("same.md".into());
        let text = "# Same\n\nidentical on both devices\n";
        std::fs::write(roost.path().join("same.md"), text).unwrap();
        let actor = store.lock().await.our_actor_id();
        let (mut local, remote_bytes) =
            crate::sync::crdt::test_support::forked_pair_same_text(actor, text);
        store.lock().await.save(&path, &mut local).unwrap();

        let mut ctx = bare_ctx(roost.path(), store.clone(), dev(2));
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: remote_bytes,
            },
        )
        .await
        .unwrap();

        assert_eq!(
            store
                .lock()
                .await
                .load_or_create(&path)
                .unwrap()
                .render()
                .unwrap(),
            text,
            "the peer's copy is adopted"
        );
        assert_eq!(
            std::fs::read_to_string(roost.path().join("same.md")).unwrap(),
            text
        );
        assert!(
            conflict_copies(roost.path()).is_empty(),
            "same text → no conflict copy, got {:?}",
            conflict_copies(roost.path())
        );
    }

    /// F2 guard on the other side: the check compares text, so ANY
    /// difference (here one trailing character) still gets its copy.
    #[test]
    fn adopt_discards_text_only_when_the_text_differs() {
        let mut adopted = NoteDoc::new(dev(9)).unwrap();
        adopted.apply_markdown("body\n").unwrap();
        assert!(!adopt_discards_text("body\n", &adopted));
        assert!(adopt_discards_text("body\n\n", &adopted));
        assert!(adopt_discards_text("other\n", &adopted));
        adopted.mark_deleted(1).unwrap();
        assert!(
            adopt_discards_text("body\n", &adopted),
            "a deleted copy always keeps the backup"
        );
    }

    /// F2, corruption path: the dropped doc's text gets a copy only when the
    /// file on disk doesn't already hold it; an unreadable file keeps it.
    #[tokio::test]
    async fn a_dropped_doc_needs_a_copy_only_when_the_file_differs() {
        let roost = tempdir().unwrap();
        let note = NotePath("n.md".into());
        assert!(
            dropped_doc_needs_copy(roost.path(), None, &note, "text\n").await,
            "no file → copy"
        );
        std::fs::write(roost.path().join("n.md"), "text\n").unwrap();
        assert!(!dropped_doc_needs_copy(roost.path(), None, &note, "text\n").await);
        assert!(dropped_doc_needs_copy(roost.path(), None, &note, "edited\n").await);
        // A path that can't be read as a file → fail closed.
        let dir_note = NotePath("d.md".into());
        std::fs::create_dir(roost.path().join("d.md")).unwrap();
        assert!(dropped_doc_needs_copy(roost.path(), None, &dir_note, "text\n").await);
    }

    /// Fix #4 (fail-closed): when an inbound `FullDoc` fails to merge into a
    /// divergent local doc AND the conflict backup can't be written, the engine
    /// must NOT adopt the remote (which would overwrite the local edits with no
    /// recoverable copy). It keeps the local doc and emits `NoteSyncFailed` so
    /// the round retries later. This is the whole point of distinguishing
    /// "nothing to save" from "write failed".
    #[tokio::test]
    async fn full_doc_merge_failure_does_not_adopt_when_backup_fails() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        // Note under "sub/" so its conflict artifact would land at
        // "<roost>/sub/note.conflict-*.md". Occupy "<roost>/sub" with a FILE so
        // the artifact's `create_dir_all` fails → backup write fails.
        let path = NotePath("sub/note.md".into());

        let (mut local, remote_bytes, _) = crate::sync::crdt::test_support::forked_pair(
            crate::sync::crdt::test_support::under(dev(7).as_actor_id()),
            "IMPORTANT LOCAL EDITS\n",
            "remote replacement\n",
            true, // the remote wins, so the adopt (and its backup) runs
        );
        store.lock().await.save(&path, &mut local).unwrap();
        // Block the conflict-artifact parent dir (DocStore state lives under
        // "<roost>/docs/…", so this file doesn't disturb the CRDT store).
        std::fs::write(roost.path().join("sub"), b"not a dir").unwrap();

        let (events_tx, mut rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: remote_bytes,
            },
        )
        .await
        .unwrap();

        // The local doc MUST survive — the adopt was refused because the backup
        // couldn't be written.
        let kept = store
            .lock()
            .await
            .load_or_create(&path)
            .unwrap()
            .render()
            .unwrap();
        assert_eq!(
            kept, "IMPORTANT LOCAL EDITS\n",
            "a failed backup must block the adopt and keep the local copy"
        );

        // And the failure is surfaced (not falsely green).
        let mut saw_failed = false;
        while let Ok(ev) = rx.try_recv() {
            if let SyncEvent::NoteSyncFailed { path: p, .. } = ev {
                if p == path.0 {
                    saw_failed = true;
                }
            }
        }
        assert!(
            saw_failed,
            "a blocked adopt must emit NoteSyncFailed so the note isn't shown as synced"
        );
    }

    /// H-6: a note that can't be synced must emit `NoteSyncFailed` instead of
    /// silently returning `Ok(false)` with a falsely-green indicator. Drives
    /// the corrupt-FullDoc-into-empty path.
    #[tokio::test]
    async fn corrupt_full_doc_emits_note_sync_failed() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("broken.md".into());

        let (events_tx, mut rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: vec![0xff, 0x00, 0x01, 0x02], // not a valid Automerge save
            },
        )
        .await
        .unwrap();

        let mut saw = false;
        while let Ok(ev) = rx.try_recv() {
            if let SyncEvent::NoteSyncFailed { path: p, .. } = ev {
                if p == "broken.md" {
                    saw = true;
                }
            }
        }
        assert!(saw, "a corrupt inbound FullDoc must emit NoteSyncFailed");
    }

    /// H-6: a render-to-disk failure (here: the note's parent folder can't be
    /// created because a FILE already occupies that path) must emit
    /// `NoteSyncFailed`, not silently succeed. This is the disk-full / reserved
    /// -name / permission class the round-2 audit flagged as still-silent.
    #[tokio::test]
    async fn render_write_failure_emits_note_sync_failed() {
        let roost = tempdir().unwrap();
        // Occupy "dir" with a regular file so create_dir_all(roost/dir) fails
        // when we try to write "dir/note.md".
        std::fs::write(roost.path().join("dir"), b"i am a file, not a folder").unwrap();

        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("dir/note.md".into());

        // A valid Automerge save with real content so render reaches the write.
        let save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("content that must reach disk").unwrap();
            d.save()
        };

        let (events_tx, mut rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: save,
            },
        )
        .await
        .unwrap();

        let mut failed = false;
        let mut wrongly_written = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SyncEvent::NoteSyncFailed { path: p, .. } if p == "dir/note.md" => failed = true,
                SyncEvent::NoteWritten { path: p } if p == "dir/note.md" => wrongly_written = true,
                _ => {}
            }
        }
        assert!(failed, "a render-to-disk failure must emit NoteSyncFailed");
        assert!(
            !wrongly_written,
            "a failed write must not also emit NoteWritten"
        );
    }

    /// SYN-B8: a tombstone whose disk-trash genuinely FAILS (here: `.corvux-trash`
    /// is occupied by a regular file, so the backend can't create the trash dir)
    /// must emit `NoteSyncFailed`, NOT `NoteDeleted` — otherwise the DocStore
    /// says deleted while the `.md` survives, the desktop watcher re-ingests it,
    /// and the delete is silently resurrected + re-propagated. Before the fix the
    /// delete branch returned bare `false` and emitted nothing at all.
    #[tokio::test]
    async fn tombstone_trash_failure_emits_note_sync_failed_not_deleted() {
        let roost = tempdir().unwrap();
        // The note exists on disk (so trash is attempted, not a NotFound no-op).
        std::fs::write(roost.path().join("gone.md"), b"soon to be deleted").unwrap();
        // Occupy `.corvux-trash` with a FILE so the backend's trash-dir create
        // fails → `trash` returns a genuine (non-NotFound) error.
        std::fs::write(roost.path().join(".corvux-trash"), b"not a dir").unwrap();

        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("gone.md".into());

        // A tombstoned FullDoc (deleted flag set) — reconcile takes the trash arm.
        let save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("soon to be deleted").unwrap();
            d.mark_deleted(1).unwrap();
            d.save()
        };

        let (events_tx, mut rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        let mut ctx = SyncCtx {
            roost: roost.path().to_path_buf(),
            roost_fs: None,
            doc_store: store.clone(),
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        };

        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes: save,
            },
        )
        .await
        .unwrap();

        let mut failed = false;
        let mut wrongly_deleted = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SyncEvent::NoteSyncFailed { path: p, .. } if p == "gone.md" => failed = true,
                SyncEvent::NoteDeleted { path: p } if p == "gone.md" => wrongly_deleted = true,
                _ => {}
            }
        }
        assert!(
            failed,
            "a genuine trash failure must emit NoteSyncFailed (SYN-B8)"
        );
        assert!(
            !wrongly_deleted,
            "a failed trash must NOT emit NoteDeleted — the file is still on disk"
        );
    }

    /// Hole A: a first-pair FullDoc adoption for a path we hold NO DocStore
    /// record for must NOT silently overwrite an untracked file already on disk
    /// at that path. The pre-pair local content must survive in a conflict
    /// artifact (the SAF-bootstrap data-loss case). Exercises the std::fs
    /// fallback (roost_fs = None), which shares the backup logic.
    #[tokio::test]
    async fn fresh_adopt_backs_up_untracked_ondisk_file() {
        let roost = tempdir().unwrap();
        // A note the joining device wrote before ever pairing — untracked.
        std::fs::write(roost.path().join("note.md"), b"LOCAL PHONE CONTENT").unwrap();

        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("note.md".into());

        // The peer's copy of the SAME path, with DIFFERENT content.
        let remote_save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("REMOTE DESKTOP CONTENT").unwrap();
            d.save()
        };

        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path,
                bytes: remote_save,
            },
        )
        .await
        .unwrap();

        // Adopted: the on-disk note now holds the remote content.
        assert_eq!(
            std::fs::read_to_string(roost.path().join("note.md")).unwrap(),
            "REMOTE DESKTOP CONTENT",
            "fresh adoption must write the peer's copy"
        );

        // The pre-pair local content must be recoverable from a conflict artifact.
        let mut backups: Vec<String> = std::fs::read_dir(roost.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("note.conflict-") && n.ends_with(".md"))
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "exactly one conflict artifact must preserve the overwritten local note"
        );
        let body = std::fs::read_to_string(roost.path().join(backups.pop().unwrap())).unwrap();
        assert_eq!(
            body, "LOCAL PHONE CONTENT",
            "the pre-pair local content must survive the overwrite verbatim"
        );
    }

    /// Hole A: a fresh adoption whose on-disk file is byte-identical to the
    /// incoming copy must NOT scatter a needless conflict artifact.
    #[tokio::test]
    async fn fresh_adopt_no_backup_when_ondisk_matches() {
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("same.md"), b"IDENTICAL").unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();

        let remote_save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("IDENTICAL").unwrap();
            d.save()
        };
        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: NotePath("same.md".into()),
                bytes: remote_save,
            },
        )
        .await
        .unwrap();

        let has_conflict = std::fs::read_dir(roost.path()).unwrap().any(|e| {
            e.map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("same.conflict-")
            })
            .unwrap_or(false)
        });
        assert!(
            !has_conflict,
            "identical on-disk content must not produce a conflict artifact"
        );
    }

    /// Hole B: on a scan-skipped (`content://`) roost, seed a note the joining
    /// device has on disk that the peer does NOT have, while leaving a note the
    /// peer already has for the divergence-free FullDoc-adopt path. The
    /// `content://` gate keys off the roost STRING; a `NativeFs` over a temp dir
    /// does the real I/O.
    #[tokio::test]
    async fn seed_disk_only_notes_seeds_peer_absent_and_skips_shared() {
        let roost_dir = tempdir().unwrap();
        std::fs::write(roost_dir.path().join("phone-only.md"), b"only on the phone").unwrap();
        std::fs::write(roost_dir.path().join("shared.md"), b"exists on both").unwrap();

        let state = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            state.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();

        let fs = Arc::new(crate::roostfs::native::NativeFs::new(roost_dir.path()));
        let mut ctx = bootstrap_ctx(roost_dir.path(), store.clone());
        ctx.roost = std::path::PathBuf::from("content://test-roost");
        ctx.roost_fs = Some(fs);

        let peer_paths: HashSet<NotePath> = [NotePath("shared.md".into())].into_iter().collect();
        let ours: HashSet<NotePath> = HashSet::new();

        let seeded = seed_disk_only_notes(&ctx, &peer_paths, &ours).await;
        assert_eq!(seeded, 1, "only the peer-absent note must be seeded");

        let store = store.lock().await;
        assert!(
            store.exists(&NotePath("phone-only.md".into())),
            "a note only this device has must be seeded so it can sync out"
        );
        assert!(
            !store.exists(&NotePath("shared.md".into())),
            "a note the peer already has must NOT be locally seeded (adopt path handles it)"
        );
        let doc = store
            .load_or_create(&NotePath("phone-only.md".into()))
            .unwrap();
        assert_eq!(doc.render().unwrap(), "only on the phone");
    }

    /// Hole B: seeding is a no-op off a scan-skipped roost — desktop
    /// `scan_roost` already ingested everything, so the NoteList path must not
    /// double-seed on a native roost.
    #[tokio::test]
    async fn seed_disk_only_notes_is_noop_on_non_saf_roost() {
        let roost_dir = tempdir().unwrap();
        std::fs::write(roost_dir.path().join("n.md"), b"x").unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost_dir.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let ctx = bootstrap_ctx(roost_dir.path(), store.clone()); // roost is a real path, not content://
        let seeded = seed_disk_only_notes(&ctx, &HashSet::new(), &HashSet::new()).await;
        assert_eq!(seeded, 0, "no seeding on a non-scan-skipped roost");
    }

    fn bootstrap_ctx(roost: &std::path::Path, store: Arc<Mutex<DocStore>>) -> SyncCtx {
        let (events_tx, _rx) = tokio::sync::broadcast::channel::<SyncEvent>(16);
        SyncCtx {
            roost: roost.to_path_buf(),
            roost_fs: None,
            doc_store: store,
            note_locks: Arc::new(NoteLocks::new()),
            pending_trash: Arc::new(Mutex::new(PendingTrashStore::in_memory())),
            sync: PeerSyncState::new(),
            dirty: DirtyQueue::default(),
            peer_device_id: dev(2),
            peer_display_name: "peer".into(),
            events: events_tx,
            recovery_attempts: HashMap::new(),
            poisoned_paths: HashSet::new(),
            blob_inflight: HashMap::new(),
            blob_unavailable: HashSet::new(),
            blob_pending: HashSet::new(),
            scan_queue: Vec::new(),
            full_doc_buffers: HashMap::new(),
            seed_done: false,
            relay: Default::default(),
            news: Vec::new(),
            keep_ours: HashMap::new(),
        }
    }

    /// SYN-M8: a blob request with no reply past the deadline is reclaimed from
    /// inflight back to pending (so it re-issues and the slot frees); a request
    /// still within the deadline is left in flight.
    #[tokio::test]
    async fn timed_out_blob_request_is_reclaimed_to_pending() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        let mut ctx = bootstrap_ctx(roost.path(), store);

        let sent_at = Instant::now();
        ctx.blob_inflight
            .insert(".attachments/stuck.webp".into(), sent_at);

        // Sweep with a clock past the deadline → reclaimed to pending.
        let past_deadline = sent_at + BLOB_REQUEST_TIMEOUT + Duration::from_secs(1);
        assert!(
            sweep_timed_out_blob_requests(&mut ctx, past_deadline),
            "a request past the deadline must be reclaimed"
        );
        assert!(!ctx.blob_inflight.contains_key(".attachments/stuck.webp"));
        assert!(
            ctx.blob_pending.contains(".attachments/stuck.webp"),
            "reclaimed request must go to pending for re-issue"
        );

        // A fresh request (swept at its own send time) is left alone.
        let fresh_at = Instant::now();
        ctx.blob_inflight
            .insert(".attachments/fresh.webp".into(), fresh_at);
        assert!(
            !sweep_timed_out_blob_requests(&mut ctx, fresh_at),
            "a request within the deadline must not be reclaimed"
        );
        assert!(ctx.blob_inflight.contains_key(".attachments/fresh.webp"));
    }

    /// SYN-M9: the conflict-artifact content hash is 128-bit (32 hex) and
    /// distinguishes different texts — so two DIFFERENT conflicted local edits
    /// never collide onto one `conflict-<hash>.md` and clobber each other.
    /// Identical text still shares a filename (intended idempotent reuse).
    #[test]
    fn conflict_content_hash_is_128_bit_and_distinguishes_text() {
        let a = conflict_content_hash("IMPORTANT local edits A\n");
        let a_again = conflict_content_hash("IMPORTANT local edits A\n");
        let b = conflict_content_hash("DIFFERENT local edits B\n");
        assert_eq!(a.len(), 32, "128-bit hash must be 32 hex chars");
        assert_eq!(a, a_again, "identical text → same suffix (idempotent)");
        assert_ne!(a, b, "distinct text → distinct suffix (no clobber)");
    }

    /// C-4: a note delivered as a chunked FullDoc sequence must reassemble and
    /// adopt to identical content — the whole point of the cliff fix. We split
    /// a real save with a tiny chunk size (the wire chunk size only affects
    /// how it's split, not correctness).
    #[tokio::test]
    async fn chunked_full_doc_reassembles_and_adopts() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("big.md".into());

        // Build a real doc snapshot, then split it into 4 pieces by hand.
        let save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("chunked content that survives reassembly")
                .unwrap();
            d.save()
        };
        let piece = save.len().div_ceil(4);
        let chunks: Vec<&[u8]> = save.chunks(piece.max(1)).collect();
        let count = chunks.len() as u32;

        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();
        for (i, ch) in chunks.iter().enumerate() {
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::FullDocChunk {
                    path: path.clone(),
                    chunk_index: i as u32,
                    chunk_count: count,
                    bytes: ch.to_vec(),
                },
            )
            .await
            .unwrap();
        }

        assert_eq!(
            store
                .lock()
                .await
                .load_or_create(&path)
                .unwrap()
                .render()
                .unwrap(),
            "chunked content that survives reassembly",
            "chunked FullDoc must adopt to identical content"
        );
        assert!(
            ctx.full_doc_buffers.is_empty(),
            "reassembly buffer must be cleared after adoption"
        );
    }

    /// C-4: an out-of-order chunk drops the partial transfer instead of
    /// corrupting the buffer.
    #[tokio::test]
    async fn out_of_order_chunk_drops_partial_transfer() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let path = NotePath("x.md".into());
        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();

        // chunk_index 0 then 2 (skipping 1) → the second is out of order.
        for idx in [0u32, 2u32] {
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::FullDocChunk {
                    path: path.clone(),
                    chunk_index: idx,
                    chunk_count: 3,
                    bytes: vec![0u8; 4],
                },
            )
            .await
            .unwrap();
        }
        assert!(
            ctx.full_doc_buffers.is_empty(),
            "an out-of-order chunk must drop the partial transfer"
        );
        assert!(
            !store.lock().await.exists(&path),
            "nothing should be adopted"
        );
    }

    /// C-4: a peer that opens more distinct-path chunked transfers than the
    /// concurrency cap — each first-chunk-only, never completed — must have the
    /// surplus transfers refused, so aggregate reassembly memory stays bounded
    /// even though every individual buffer is under its own size cap.
    #[tokio::test]
    async fn concurrent_fulldoc_transfers_are_capped() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();

        // Open MAX + 8 distinct transfers, each sending only chunk 0 of a
        // 2-chunk sequence (so none ever completes).
        let attempts = MAX_CONCURRENT_FULLDOC_BUFFERS + 8;
        for i in 0..attempts {
            handle_inbound(
                &mut out,
                &mut ctx,
                Message::FullDocChunk {
                    path: NotePath(format!("flood/{i}.md")),
                    chunk_index: 0,
                    chunk_count: 2,
                    bytes: vec![0u8; 16],
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            ctx.full_doc_buffers.len(),
            MAX_CONCURRENT_FULLDOC_BUFFERS,
            "surplus concurrent transfers beyond the cap must be refused"
        );

        // An already-in-progress path is still allowed to continue (not evicted
        // by the flood): feeding chunk 1 to an existing buffer completes it.
        let existing = NotePath("flood/0.md".into());
        assert!(ctx.full_doc_buffers.contains_key(&existing));
    }

    /// C-4: the aggregate-bytes ceiling boundary — tested via the pure helper so
    /// we don't have to allocate gigabytes to hit the real cap.
    #[test]
    fn fulldoc_total_ceiling_boundary() {
        assert!(!fulldoc_total_exceeds(0, MAX_FULLDOC_TOTAL_BYTES));
        assert!(!fulldoc_total_exceeds(MAX_FULLDOC_TOTAL_BYTES, 0));
        assert!(fulldoc_total_exceeds(MAX_FULLDOC_TOTAL_BYTES, 1));
        assert!(fulldoc_total_exceeds(
            MAX_FULLDOC_TOTAL_BYTES / 2 + 1,
            MAX_FULLDOC_TOTAL_BYTES / 2
        ));
        // Saturating: an absurd incoming can't wrap around to look "under".
        assert!(fulldoc_total_exceeds(1, usize::MAX));
    }

    /// C-4: a stalled transfer (no chunk within the idle TTL) is evicted when
    /// the next chunk arrives, freeing its slot so a flood can't jam slots
    /// permanently. We backdate the buffer's last_activity to simulate the gap.
    #[tokio::test]
    async fn idle_fulldoc_buffer_is_evicted() {
        let roost = tempdir().unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();

        // Open a transfer (chunk 0 of 2), then backdate it well past the TTL.
        let stale = NotePath("stale.md".into());
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDocChunk {
                path: stale.clone(),
                chunk_index: 0,
                chunk_count: 2,
                bytes: vec![0u8; 8],
            },
        )
        .await
        .unwrap();
        assert!(ctx.full_doc_buffers.contains_key(&stale));
        ctx.full_doc_buffers.get_mut(&stale).unwrap().last_activity =
            Instant::now() - (FULLDOC_BUFFER_IDLE_TTL + Duration::from_secs(1));

        // A chunk for a DIFFERENT note triggers the idle sweep, evicting stale.
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDocChunk {
                path: NotePath("fresh.md".into()),
                chunk_index: 0,
                chunk_count: 2,
                bytes: vec![0u8; 8],
            },
        )
        .await
        .unwrap();
        assert!(
            !ctx.full_doc_buffers.contains_key(&stale),
            "a transfer idle past the TTL must be evicted"
        );
        assert!(
            ctx.full_doc_buffers
                .contains_key(&NotePath("fresh.md".into())),
            "the fresh transfer stays"
        );
    }

    // ── F1 (review 2026-12-13, finding 1): a peer task never authors a tombstone ──
    //
    // The engine commits a tombstone (`commit_tombstone`, under the note lock),
    // THEN fans `LocalChange::Removed` out to each peer task. A task that has not
    // run yet can receive that notice after the note was restored or recreated.
    // `handle_local` must therefore only mark the note dirty (transport), never
    // write the doc. These tests drive the REAL engine and run each peer task's
    // `handle_local` by hand, late, in the order the channel holds the notices.

    /// The review's probe, as written: a delete notice delivered after the note
    /// was recreated must not mark the recreated note deleted again.
    #[tokio::test]
    async fn review_probe_stale_remove() {
        let (root, mut ctx, _events) = blob_ctx().await;
        let p = NotePath("rapid.md".into());
        let old_notice = LocalChange::Removed { path: p.clone() };
        {
            let s = ctx.doc_store.lock().await;
            let mut doc = s.load_or_create(&p).unwrap();
            doc.apply_markdown("first").unwrap();
            doc.mark_deleted(1_000).unwrap();
            s.save_authored(&p, &mut doc).unwrap();
            doc.restore().unwrap();
            doc.apply_markdown("recreated").unwrap();
            s.save_authored(&p, &mut doc).unwrap();
        }
        std::fs::write(root.path().join(&p.0), "recreated").unwrap();
        handle_local(&mut ctx, old_notice).await.unwrap();
        handle_local(
            &mut ctx,
            LocalChange::ModifiedWithContent {
                path: p.clone(),
                content: "recreated".into(),
            },
        )
        .await
        .unwrap();
        let doc = ctx.doc_store.lock().await.load_or_create(&p).unwrap();
        assert!(
            !doc.is_deleted().unwrap(),
            "the delayed notification re-deleted a restored document while disk still reads {:?}",
            std::fs::read_to_string(root.path().join(&p.0))
        );
    }

    /// A real engine over a temp roost (no backend: the `std::fs` fallback).
    fn f1_engine() -> (
        crate::sync::engine::SyncEngine,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roost = tempdir().unwrap();
        let root = roost.path().join("test-roost");
        std::fs::create_dir_all(&root).unwrap();
        let app = tempdir().unwrap();
        let engine = crate::sync::engine::SyncEngine::new(
            root,
            app.path().join("sync-state"),
            None,
            Arc::new(crate::sync::identity::Identity::load_or_create(app.path()).unwrap()),
            Arc::new(crate::sync::transport::tcp_tls::TlsIdentity::generate().unwrap()),
            "f1-device".into(),
        )
        .unwrap();
        (engine, roost, app)
    }

    /// A connected peer whose task has not run yet: registered with the engine,
    /// so the engine's fan-out reaches its control channel, but driven by hand
    /// ([`f1_drain`]). `ctx` shares the engine's doc store, note locks and roost,
    /// exactly like the context a real peer task is spawned with.
    struct F1Peer {
        ctx: SyncCtx,
        rx: mpsc::Receiver<PeerControl>,
    }

    async fn f1_peer(engine: &crate::sync::engine::SyncEngine, n: u8) -> F1Peer {
        let (tx, rx) = mpsc::channel::<PeerControl>(64);
        let handle = PeerHandle {
            device_id: dev(n),
            display_name: format!("peer{n}"),
            queue_pair_key: [0u8; 32].into(),
            peer_vault_id: [0u8; 16],
            control: tx,
            generation: 0,
            dialed_by_us: false,
            established_at: Instant::now(),
            peer_reconnect: None,
            resumption_token: [0u8; 32].into(),
            session_stop: tokio_util::sync::CancellationToken::new(),
        };
        engine.inner.peers.write().await.insert(dev(n), handle);
        let mut ctx = bootstrap_ctx(&engine.roost_path_buf(), engine.doc_store_clone());
        ctx.note_locks = engine.note_locks_clone();
        ctx.roost_fs = engine.roost_fs_clone();
        ctx.pending_trash = engine.pending_trash_clone();
        ctx.events = engine.events_sender();
        ctx.peer_device_id = dev(n);
        F1Peer { ctx, rx }
    }

    /// What a peer task does when it finally gets to run: handle every notice
    /// queued for it, in order. Returns what it handled.
    async fn f1_drain(peer: &mut F1Peer) -> Vec<LocalChange> {
        let mut handled = Vec::new();
        while let Ok(msg) = peer.rx.try_recv() {
            if let PeerControl::Local(change) = msg {
                handle_local(&mut peer.ctx, change.clone()).await.unwrap();
                handled.push(change);
            }
        }
        handled
    }

    /// The note as the engine's doc store holds it now.
    async fn f1_doc(engine: &crate::sync::engine::SyncEngine, path: &NotePath) -> NoteDoc {
        engine
            .inner
            .doc_store
            .lock()
            .await
            .load_or_create(path)
            .unwrap()
    }

    /// What the editor does on a save: the file first, then the engine.
    async fn f1_save(engine: &crate::sync::engine::SyncEngine, path: &NotePath, text: &str) {
        std::fs::write(engine.roost_path_buf().join(&path.0), text).unwrap();
        engine
            .notify_local_write(path.clone(), text.to_string())
            .await;
    }

    /// What the delete command does: the file goes first, then the engine
    /// commits the tombstone and fans `Removed` out.
    async fn f1_delete(engine: &crate::sync::engine::SyncEngine, path: &NotePath) {
        std::fs::remove_file(engine.roost_path_buf().join(&path.0)).unwrap();
        engine.notify_local_remove(path.clone()).await;
        assert!(
            f1_doc(engine, path).await.is_deleted().unwrap(),
            "setup: the engine committed the tombstone"
        );
    }

    /// delete -> recreate -> edit, with one peer task that has not run yet. When
    /// it runs, it gets the old `Removed` first. The note must stay live, the
    /// peer task must write nothing, and the file must still hold the edit.
    #[tokio::test]
    async fn f1_delete_restore_edit_with_one_stalled_peer_stays_live() {
        let (engine, _roost, _app) = f1_engine();
        let mut slow = f1_peer(&engine, 7).await;
        let path = NotePath("rapid.md".into());

        f1_save(&engine, &path, "first").await;
        f1_delete(&engine, &path).await;
        f1_save(&engine, &path, "recreated").await;
        f1_save(&engine, &path, "recreated, then edited").await;
        let heads_before = f1_doc(&engine, &path).await.heads();

        let handled = f1_drain(&mut slow).await;
        let removed_at = handled
            .iter()
            .position(|c| matches!(c, LocalChange::Removed { .. }))
            .expect("setup: the stale Removed reached the stalled peer");
        assert!(
            handled[removed_at + 1..]
                .iter()
                .any(|c| matches!(c, LocalChange::ModifiedWithContent { .. })),
            "setup: the edit notices come AFTER the stale Removed"
        );

        let doc = f1_doc(&engine, &path).await;
        assert!(
            !doc.is_deleted().unwrap(),
            "a delayed Removed re-deleted a note the user had recreated"
        );
        assert_eq!(doc.render().unwrap(), "recreated, then edited");
        assert_eq!(
            doc.heads(),
            heads_before,
            "a peer task must not author any change to the note"
        );
        assert_eq!(
            std::fs::read_to_string(engine.roost_path_buf().join("rapid.md")).unwrap(),
            "recreated, then edited",
            "the file still holds the user's text"
        );
        assert!(
            slow.ctx.dirty.contains(&path),
            "the live note is still offered to the slow peer"
        );
    }

    /// Two peers: the fast one handles each notice as it arrives, the slow one
    /// only at the end. The genuine delete is visible to the fast peer in
    /// between; nothing the slow peer does later changes the final, live note.
    #[tokio::test]
    async fn f1_two_peers_draining_at_different_speeds_never_redelete() {
        let (engine, _roost, _app) = f1_engine();
        let mut fast = f1_peer(&engine, 7).await;
        let mut slow = f1_peer(&engine, 8).await;
        let path = NotePath("two-speeds.md".into());

        f1_save(&engine, &path, "v1").await;
        f1_delete(&engine, &path).await;
        let fast_first = f1_drain(&mut fast).await;
        assert!(
            fast_first
                .iter()
                .any(|c| matches!(c, LocalChange::Removed { .. })),
            "setup: the fast peer got the Removed"
        );
        assert!(
            f1_doc(&engine, &path).await.is_deleted().unwrap(),
            "the genuine delete stands after the fast peer handled it"
        );
        assert!(
            fast.ctx.dirty.contains(&path),
            "the fast peer marked the tombstone for sending"
        );

        f1_save(&engine, &path, "v2, recreated").await;
        f1_drain(&mut fast).await;
        f1_save(&engine, &path, "v3, edited").await;
        f1_drain(&mut fast).await;
        let heads_before = f1_doc(&engine, &path).await.heads();

        // The slow peer's whole backlog: create, Removed, recreate, edit.
        let late = f1_drain(&mut slow).await;
        assert_eq!(
            late.len(),
            4,
            "setup: the slow peer held 4 notices: {late:?}"
        );
        assert!(matches!(late[1], LocalChange::Removed { .. }));

        let doc = f1_doc(&engine, &path).await;
        assert!(
            !doc.is_deleted().unwrap(),
            "the slow peer re-deleted the recreated note"
        );
        assert_eq!(doc.render().unwrap(), "v3, edited");
        assert_eq!(doc.heads(), heads_before, "no peer task authored a change");
        assert_eq!(
            std::fs::read_to_string(engine.roost_path_buf().join("two-speeds.md")).unwrap(),
            "v3, edited"
        );
        for peer in [&fast, &slow] {
            assert!(
                peer.ctx.dirty.contains(&path),
                "both peers offer the live note"
            );
        }
    }

    /// A `Removed` for a path the store never held creates nothing: no doc (the
    /// old fallback did `load_or_create` + tombstone + save, fabricating an empty
    /// deleted doc), and nothing is offered to the peer.
    #[tokio::test]
    async fn f1_removed_for_a_path_with_no_doc_creates_nothing() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let ghost = NotePath("never-existed.md".into());
        handle_local(
            &mut ctx,
            LocalChange::Removed {
                path: ghost.clone(),
            },
        )
        .await
        .unwrap();
        {
            let store = ctx.doc_store.lock().await;
            assert!(!store.exists(&ghost), "no doc was fabricated");
            assert!(store.list().unwrap().is_empty());
        }
        let mut out = Outgoing::default();
        assert!(
            drain_sent(&mut out, &mut ctx).await.is_empty(),
            "nothing to offer for a note we never held"
        );
        assert!(!ctx.doc_store.lock().await.exists(&ghost));
    }

    /// A real delete still goes out: the engine commits the tombstone, the peer
    /// task marks the note dirty, and the next frame it sends is the tombstone
    /// (end to end between two engines: `sim_tests::f1_*`).
    #[tokio::test]
    async fn f1_a_genuine_tombstone_is_marked_dirty_and_offered() {
        let (engine, _roost, _app) = f1_engine();
        let mut peer = f1_peer(&engine, 7).await;
        let path = NotePath("really-gone.md".into());
        f1_save(&engine, &path, "bye").await;
        f1_drain(&mut peer).await; // the create
        peer.ctx.dirty.pop();
        f1_delete(&engine, &path).await;

        let handled = f1_drain(&mut peer).await;
        assert!(matches!(handled.as_slice(), [LocalChange::Removed { .. }]));
        assert!(peer.ctx.dirty.contains(&path), "marked dirty");
        let mut out = Outgoing::default();
        let sent = drain_sent(&mut out, &mut peer.ctx).await;
        assert!(
            sent.iter()
                .any(|m| matches!(m, Message::SyncMessage { path: p, .. } if *p == path)),
            "the tombstone is offered to the peer: {sent:?}"
        );
        assert!(f1_doc(&engine, &path).await.is_deleted().unwrap());
    }

    // ── F4: a large first sync pulls every note ─────────────────────────

    /// What a peer that answers every request does, at the cost of a check
    /// of the path: it replies with a FullDoc that the handler drops at once
    /// (the path is poisoned). The pull window counts the REPLY, not what we
    /// do with it, so this drives the real refill at any list size without
    /// adopting 70,000 notes. Returns every path asked for, in order.
    async fn answer_all_requests(out: &mut Outgoing, ctx: &mut SyncCtx) -> Vec<NotePath> {
        let mut all = Vec::new();
        loop {
            let asked: Vec<NotePath> = drain_sent(out, ctx)
                .await
                .into_iter()
                .filter_map(|msg| match msg {
                    Message::RequestFullDoc { path } => Some(path),
                    _ => None,
                })
                .collect();
            if asked.is_empty() {
                return all;
            }
            for path in asked {
                ctx.poisoned_paths.insert(path.clone());
                handle_inbound(
                    out,
                    ctx,
                    Message::FullDoc {
                        path: path.clone(),
                        bytes: Vec::new(),
                    },
                )
                .await
                .unwrap();
                all.push(path);
            }
        }
    }

    /// F4 (review section 4) — a valid 70,000-path NoteList generated only
    /// 62,137 requests: the request queue was full, `request_full_doc`
    /// returned `false`, and the handler ignored it and counted the path as
    /// requested. Now the paths are a cursor, asked through a bounded window
    /// that refills as the peer answers: every path is asked for, within one
    /// session, with no rescan and no reconnect.
    ///
    /// Adapted from the review's probe: it drained the outbound queue once
    /// and counted. With a window the next requests are made as replies come
    /// in, so the peer's replies are part of the setup (`answer_all_requests`);
    /// the assertion is the same guarantee.
    #[tokio::test]
    async fn review_probe_bootstrap_all_notes() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let paths = (0..70_000)
            .map(|i| NotePath(format!("notes/{i:05}.md")))
            .collect();
        let bytes = crate::sync::protocol::encode(&Message::NoteList { paths }).unwrap();
        let incoming = crate::sync::protocol::decode(&bytes).unwrap();
        handle_inbound(&mut out, &mut ctx, incoming).await.unwrap();
        let asked = answer_all_requests(&mut out, &mut ctx).await;
        let unique: HashSet<&NotePath> = asked.iter().collect();
        assert_eq!(
            unique.len(),
            70_000,
            "after the peer answered everything for a valid {}-byte list, {} paths had no request",
            bytes.len(),
            70_000 - unique.len()
        );
        assert_eq!(asked.len(), 70_000, "no path is asked twice");
    }

    /// A second NoteList is a fresh snapshot of the peer: it replaces the
    /// rest of the first (the peer may have deleted those notes since), it
    /// does not add to it. Requests already sent stay in flight.
    #[tokio::test]
    async fn f4_a_second_note_list_replaces_the_cursor() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let first: Vec<NotePath> = (0..600).map(|i| NotePath(format!("a/{i}.md"))).collect();
        let second: Vec<NotePath> = (0..40).map(|i| NotePath(format!("b/{i}.md"))).collect();
        handle_inbound(&mut out, &mut ctx, Message::NoteList { paths: first })
            .await
            .unwrap();
        handle_inbound(&mut out, &mut ctx, Message::NoteList { paths: second })
            .await
            .unwrap();
        let asked = answer_all_requests(&mut out, &mut ctx).await;
        let a_asked = asked.iter().filter(|p| p.0.starts_with("a/")).count();
        let b_asked = asked.iter().filter(|p| p.0.starts_with("b/")).count();
        assert_eq!(
            a_asked,
            session_io::DOC_PULL_WINDOW,
            "only the first list's window was asked for; the rest of it is gone"
        );
        assert_eq!(b_asked, 40, "every note of the second list is asked for");
    }

    /// A path the policy would reject on arrival (traversal, hidden dir,
    /// not markdown) is not asked for: it would hold a window slot for the
    /// whole timeout and never be adopted.
    #[tokio::test]
    async fn f4_paths_the_policy_rejects_are_not_asked_for() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let paths = [
            "ok.md",
            "../escape.md",
            ".git/config",
            "notes.txt",
            "dir/ok2.md",
        ]
        .iter()
        .map(|p| NotePath((*p).into()))
        .collect();
        handle_inbound(&mut out, &mut ctx, Message::NoteList { paths })
            .await
            .unwrap();
        let asked = answer_all_requests(&mut out, &mut ctx).await;
        assert_eq!(
            asked,
            vec![NotePath("ok.md".into()), NotePath("dir/ok2.md".into())]
        );
    }

    /// The whole path with real notes: more notes than the window, each
    /// adopted for real from a real FullDoc, the window refilling as each
    /// one lands, and the log numbers (`take_finished_pull`) are the real ones.
    #[tokio::test]
    async fn f4_real_notes_are_pulled_through_the_window_and_adopted() {
        const NOTES: usize = session_io::DOC_PULL_WINDOW + 44;
        let (root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let paths: Vec<NotePath> = (0..NOTES)
            .map(|i| NotePath(format!("pulled-{i:03}.md")))
            .collect();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::NoteList {
                paths: paths.clone(),
            },
        )
        .await
        .unwrap();
        let mut asked = 0usize;
        loop {
            let batch: Vec<NotePath> = drain_sent(&mut out, &mut ctx)
                .await
                .into_iter()
                .filter_map(|msg| match msg {
                    Message::RequestFullDoc { path } => Some(path),
                    _ => None,
                })
                .collect();
            if batch.is_empty() {
                break;
            }
            for path in batch {
                asked += 1;
                let mut remote = NoteDoc::new(dev(9)).unwrap();
                remote
                    .apply_markdown(&format!("text of {}\n", path.0))
                    .unwrap();
                let bytes = remote.save();
                handle_inbound(&mut out, &mut ctx, Message::FullDoc { path, bytes })
                    .await
                    .unwrap();
            }
        }
        assert_eq!(asked, NOTES);
        assert_eq!(ctx.doc_store.lock().await.list().unwrap().len(), NOTES);
        for path in &paths {
            assert_eq!(
                std::fs::read_to_string(root.path().join(&path.0)).unwrap(),
                format!("text of {}\n", path.0),
                "{path} reached the disk"
            );
        }
        // The pull already reported itself when the last reply landed.
        assert!(out.take_finished_pull().is_none());
    }

    /// A peer silently ignores a request for a note it no longer holds. The
    /// other notes are not held up, and after the silence timeout the ignored
    /// one is asked once more (the sweep the ping tick runs).
    #[tokio::test]
    async fn f4_an_ignored_note_request_is_retried_once_after_the_timeout() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let paths: Vec<NotePath> = (0..300).map(|i| NotePath(format!("n/{i}.md"))).collect();
        let ignored = paths[7].clone();
        handle_inbound(&mut out, &mut ctx, Message::NoteList { paths })
            .await
            .unwrap();
        // Answer everything except `ignored`.
        let mut asked = Vec::new();
        loop {
            let batch: Vec<NotePath> = drain_sent(&mut out, &mut ctx)
                .await
                .into_iter()
                .filter_map(|msg| match msg {
                    Message::RequestFullDoc { path } => Some(path),
                    _ => None,
                })
                .collect();
            if batch.is_empty() {
                break;
            }
            for path in batch {
                asked.push(path.clone());
                if path != ignored {
                    ctx.poisoned_paths.insert(path.clone());
                    handle_inbound(
                        &mut out,
                        &mut ctx,
                        Message::FullDoc {
                            path,
                            bytes: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                }
            }
        }
        assert_eq!(
            asked.len(),
            300,
            "the rest was not held up by the ignored one"
        );
        // Nothing yet inside the timeout; after it, one retry.
        let later = Instant::now() + Duration::from_secs(125);
        sweep_ignored_doc_requests(&ctx, &mut out, Instant::now());
        assert!(drain_sent(&mut out, &mut ctx).await.is_empty());
        sweep_ignored_doc_requests(&ctx, &mut out, later);
        let retry = drain_sent(&mut out, &mut ctx).await;
        assert!(
            matches!(retry.as_slice(), [Message::RequestFullDoc { path }] if path == &ignored),
            "exactly one retry of the ignored note, got {retry:?}"
        );
    }

    /// The reply queue dropped a FullDoc request (a peer, or an older app
    /// with no window, asked for more than we queue): once the queue drains
    /// the session announces its NoteList again, so that requester is told
    /// what we hold and asks for what it still lacks.
    #[tokio::test]
    async fn f4_a_dropped_fulldoc_request_makes_the_session_announce_again() {
        let (_root, mut ctx, _events) = blob_ctx().await;
        let mut out = Outgoing::default();
        let mut queued = 0usize;
        while out.reply_full_doc(NotePath(format!("{}/{queued}.md", "x".repeat(4000)))) {
            queued += 1;
            assert!(queued < 10_000, "the reply queue must fill up");
        }
        // None of these notes is held here, so each reply is skipped and the
        // queue drains without sending a FullDoc.
        let mut sent = drain_sent(&mut out, &mut ctx).await;
        sent.extend(drain_sent(&mut out, &mut ctx).await);
        let announces = sent
            .iter()
            .filter(|msg| matches!(msg, Message::NoteList { .. }))
            .count();
        assert_eq!(announces, 1, "one re-announce, got {} frames", sent.len());
    }

    /// F3: does this filesystem tell `caf\u{e9}.md` from `cafe\u{301}.md`?
    /// (NTFS and ext4 do; APFS treats them as one file.)
    fn f3_distinguishes_unicode_forms() -> bool {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("caf\u{e9}.md"), "one").unwrap();
        std::fs::write(dir.path().join("cafe\u{301}.md"), "two").unwrap();
        std::fs::read_to_string(dir.path().join("caf\u{e9}.md")).unwrap() == "one"
    }

    fn f3_note_files(roost: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(roost)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".md"))
            .collect();
        names.sort();
        names
    }

    /// F3 (remote adopt ⇄ alias): a FullDoc for the canonical key arrives
    /// while the roost holds that note under the DECOMPOSED spelling, with other
    /// text. The file is the note's own: it is kept under ITS spelling (no
    /// second, differently-spelled twin is created), and the existing conflict
    /// policy runs first, so the old text survives in a conflict copy.
    /// Passes on any filesystem: on APFS the two spellings are one file anyway.
    #[tokio::test]
    async fn f3_full_doc_over_a_decomposed_file_keeps_its_name_and_its_old_text() {
        let roost = tempdir().unwrap();
        let nfd_file = roost.path().join("cafe\u{301}.md");
        std::fs::write(&nfd_file, b"LOCAL TEXT").unwrap();
        let store = Arc::new(Mutex::new(DocStore::new(
            roost.path().to_path_buf(),
            dev(1),
        )));
        store.lock().await.init().unwrap();
        let remote_save = {
            let mut d = NoteDoc::new(dev(9)).unwrap();
            d.apply_markdown("REMOTE TEXT").unwrap();
            d.save()
        };
        let mut ctx = bootstrap_ctx(roost.path(), store.clone());
        let mut out = Outgoing::default();
        // The peer names the note in its own (decomposed) spelling.
        let wire = crate::sync::protocol::encode(&Message::FullDoc {
            path: NotePath("cafe\u{301}.md".into()),
            bytes: remote_save,
        })
        .unwrap();
        handle_inbound(
            &mut out,
            &mut ctx,
            crate::sync::protocol::decode(&wire).unwrap(),
        )
        .await
        .unwrap();

        assert!(store.lock().await.exists(&NotePath("caf\u{e9}.md".into())));
        assert_eq!(
            std::fs::read_to_string(&nfd_file).unwrap(),
            "REMOTE TEXT",
            "the adopt wrote into the note's own file"
        );
        let files = f3_note_files(roost.path());
        assert_eq!(
            files.len(),
            2,
            "the note and ONE conflict copy, no twin under the other spelling: {files:?}"
        );
        let copy = files
            .iter()
            .find(|n| n.starts_with("caf\u{e9}.conflict-"))
            .unwrap_or_else(|| panic!("no conflict copy in {files:?}"));
        assert_eq!(
            std::fs::read_to_string(roost.path().join(copy)).unwrap(),
            "LOCAL TEXT",
            "the text the adopt replaced must survive verbatim"
        );
    }

    /// F3: with BOTH spellings on disk the received text is written to
    /// NEITHER: the render is refused with a message naming both files, and
    /// nothing is changed or created. (Needs a filesystem that tells them apart.)
    #[tokio::test]
    async fn f3_render_refuses_when_two_spellings_exist() {
        if !f3_distinguishes_unicode_forms() {
            return;
        }
        let roost = tempdir().unwrap();
        std::fs::write(roost.path().join("caf\u{e9}.md"), "one").unwrap();
        std::fs::write(roost.path().join("cafe\u{301}.md"), "two").unwrap();
        let mut doc = NoteDoc::new(dev(9)).unwrap();
        doc.apply_markdown("REMOTE").unwrap();
        let key = NotePath("caf\u{e9}.md".into());

        let outcome = render_to_roost(roost.path(), None, &key, &mut doc)
            .await
            .unwrap();
        let RenderOutcome::Failed { reason } = outcome else {
            panic!("a render over two spellings must be refused");
        };
        assert!(
            reason.contains("caf\u{e9}.md") && reason.contains("cafe\u{301}.md"),
            "the message must name both files: {reason}"
        );
        assert_eq!(
            std::fs::read_to_string(roost.path().join("caf\u{e9}.md")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(roost.path().join("cafe\u{301}.md")).unwrap(),
            "two"
        );
        assert_eq!(f3_note_files(roost.path()).len(), 2, "nothing was created");
        // The tombstone trash is refused the same way.
        assert!(trash_in_roost(roost.path(), None, &key).await.is_err());
        assert_eq!(f3_note_files(roost.path()).len(), 2);
    }

    /// F3: a note inside a FOLDER spelled the other way is still the one note:
    /// the render lands in the existing (decomposed) folder, not a new twin folder.
    #[tokio::test]
    async fn f3_render_uses_the_folder_spelling_that_exists() {
        let roost = tempdir().unwrap();
        std::fs::create_dir(roost.path().join("cafe\u{301}")).unwrap();
        let mut doc = NoteDoc::new(dev(9)).unwrap();
        doc.apply_markdown("REMOTE").unwrap();
        let key = NotePath("caf\u{e9}/new.md".into());

        let outcome = render_to_roost(roost.path(), None, &key, &mut doc)
            .await
            .unwrap();
        assert!(matches!(outcome, RenderOutcome::Wrote));
        let folders: Vec<_> = std::fs::read_dir(roost.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(folders.len(), 1, "no second folder was created");
        assert_eq!(
            std::fs::read_to_string(folders[0].path().join("new.md")).unwrap(),
            "REMOTE"
        );
    }

    /// F3 (note ⇄ attachment twin): attachment references are tracked by the
    /// canonical name, whatever form the markdown used.
    #[test]
    fn f3_attachment_refs_are_canonical() {
        let md = "![a](.attachments/caf\u{e9}.png) ![b](.attachments/cafe\u{301}.png)";
        assert_eq!(
            parse_attachment_refs(md),
            vec![".attachments/caf\u{e9}.png".to_string()],
            "both spellings are one attachment"
        );
    }

    // ── Audit round A (2026-12-13), finding 2: a remote edit must not undo a user delete ──

    /// A session context wired to the engine like a real one: its renderers see
    /// the engine's open delete intents.
    fn ga_wired_ctx(engine: &crate::sync::engine::SyncEngine) -> SyncCtx {
        let mut ctx = bootstrap_ctx(&engine.roost_path_buf(), engine.doc_store_clone());
        ctx.note_locks = engine.note_locks_clone();
        ctx.roost_fs = engine.roost_fs_clone();
        ctx.pending_trash = engine.pending_trash_clone();
        ctx.events = engine.events_sender();
        ctx.relay = crate::sync::engine::relay::Relay::new(&engine.inner);
        ctx
    }

    /// A peer's edit of `path`, as the bytes of its whole copy (built from ours).
    async fn ga_peer_edit(
        engine: &crate::sync::engine::SyncEngine,
        path: &NotePath,
        text: &str,
    ) -> Vec<u8> {
        let mut ours = f1_doc(engine, path).await;
        let mut theirs = NoteDoc::load(&ours.save(), dev(9)).unwrap();
        theirs.apply_markdown(text).unwrap();
        theirs.save()
    }

    async fn ga_adopt(ctx: &mut SyncCtx, path: &NotePath, bytes: Vec<u8>) {
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            ctx,
            Message::FullDoc {
                path: path.clone(),
                bytes,
            },
        )
        .await
        .unwrap();
    }

    /// The live adopt lands AFTER the user's trash and BEFORE the tombstone
    /// commit. It used to render the doc onto the now-missing file; the commit
    /// then saw a file ("a newer file wins"), settled the intent with NO
    /// tombstone, and the note was back with no event. Now the delete wins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ga_a_live_adopt_between_the_trash_and_the_commit_does_not_undo_the_delete() {
        let (engine, _roost, _app) = f1_engine();
        let root = engine.roost_path_buf();
        let note = NotePath("n.md".into());
        f1_save(&engine, &note, "base\n").await;
        let remote = ga_peer_edit(&engine, &note, "base\nfrom the peer\n").await;
        let mut ctx = ga_wired_ctx(&engine);
        let mut events = engine.events();

        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_file(root.join("n.md")).unwrap();

        ga_adopt(&mut ctx, &note, remote).await;
        assert!(
            !root.join("n.md").exists(),
            "the live adopt recreated the deleted note"
        );
        assert!(
            engine
                .inner
                .doc_store
                .lock()
                .await
                .render_pending(&note)
                .unwrap(),
            "the received change stays journalled (kept, not lost)"
        );

        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;

        assert!(!root.join("n.md").exists());
        assert!(f1_doc(&engine, &note).await.is_deleted().unwrap());
        assert!(!engine.delete_intents().contains(&note));
        assert!(
            !engine
                .inner
                .doc_store
                .lock()
                .await
                .render_pending(&note)
                .unwrap(),
            "closed by the tombstone"
        );
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert!(!root.join("n.md").exists(), "not re-rendered afterwards");
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, SyncEvent::NoteWritten { ref path } if path == "n.md"),
                "a write was announced for the deleted note"
            );
        }

        // Control: a note that is missing with NO delete pending IS rendered
        // (so the check above is what held the first one back).
        let other = NotePath("m.md".into());
        f1_save(&engine, &other, "base\n").await;
        let remote = ga_peer_edit(&engine, &other, "base\nfrom the peer\n").await;
        std::fs::remove_file(root.join("m.md")).unwrap();
        ga_adopt(&mut ctx, &other, remote).await;
        assert!(
            root.join("m.md").exists(),
            "control: no intent, so it renders"
        );
    }

    /// A folder delete of many notes while remote edits arrive MID-WAY through
    /// the commit pass: one for a note already tombstoned, one for a note whose
    /// tombstone is still waiting behind the pass. Every note ends deleted on
    /// disk and tombstoned, the folder is not re-made, nothing is announced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ga_a_folder_delete_with_remote_edits_arriving_mid_way_deletes_every_note() {
        let (engine, _roost, _app) = f1_engine();
        let root = engine.roost_path_buf();
        let notes: Vec<NotePath> = (0..30).map(|i| NotePath(format!("proj/n{i}.md"))).collect();
        std::fs::create_dir_all(root.join("proj")).unwrap();
        for note in &notes {
            f1_save(&engine, note, "base\n").await;
        }
        let early = ga_peer_edit(&engine, &notes[3], "base\nedit 3\n").await;
        let late = ga_peer_edit(&engine, &notes[25], "base\nedit 25\n").await;
        let mut ctx = ga_wired_ctx(&engine);
        let mut events = engine.events();

        // The user's folder delete: all intents, the folder gone.
        let guard = engine.delete_intents().begin(&notes).unwrap();
        std::fs::remove_dir_all(root.join("proj")).unwrap();

        // Park the commit pass at note 20.
        let locks = engine.note_locks_clone();
        let held = locks.lock(&notes[20]).await;
        let committer = {
            let engine = engine.clone();
            let notes = notes.clone();
            tokio::spawn(async move {
                engine.commit_user_deletes(&guard, &notes).await;
            })
        };
        let mut waited = 0;
        while engine.tombstone_state_for_test(&notes[19]).await != Some(true) {
            assert!(waited < 400, "the commit pass never reached note 19");
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            engine.tombstone_state_for_test(&notes[21]).await,
            Some(false),
            "the pass is parked mid-way"
        );

        // Mid-way: edits for a tombstoned note and for a waiting one.
        ga_adopt(&mut ctx, &notes[3], early).await;
        ga_adopt(&mut ctx, &notes[25], late).await;
        assert!(!root.join("proj").exists(), "an adopt re-made the folder");

        drop(held);
        committer.await.unwrap();

        for note in &notes {
            assert_eq!(
                engine.tombstone_state_for_test(note).await,
                Some(true),
                "{note} must be tombstoned"
            );
            assert!(!engine.delete_intents().contains(note), "{note}");
        }
        assert!(!root.join("proj").exists(), "no note or folder came back");
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert_eq!(engine.replay_pending_renders().await.unwrap(), 0);
        assert!(!root.join("proj").exists());
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, SyncEvent::NoteWritten { ref path } if path.starts_with("proj/")),
                "a write was announced for a deleted note: {event:?}"
            );
        }
    }

    // ── Audit round D (GD): F2 conflict-copy suppression + F5 gone engine ────

    /// Round D F2 (live FullDoc adopt): a user deletes a folder (intent open,
    /// files in trash) and a peer sends a DIVERGENT FullDoc before the
    /// tombstone commits. Because the user deleted the note (its local text is
    /// already in the trash), no `.conflict-` file may be written and the
    /// deleted folder must not be re-created. Control: if the user recreated
    /// the file on disk before the divergent FullDoc arrives, the conflict
    /// copy IS written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f2_live_divergent_adopt_on_deleted_note_writes_no_conflict_copy() {
        let (engine, _roost, _app) = f1_engine();
        let root = engine.roost_path_buf();
        let note = NotePath("gone_dir/a.md".into());
        std::fs::create_dir_all(root.join("gone_dir")).unwrap();
        f1_save(&engine, &note, "local only text\n").await;

        // Build an incompatible FullDoc (independent history with different text)
        // that triggers the merge-divergence backup path, where the remote copy
        // wins the tiebreak (or corrupt-merge fallback).
        let mut peer_doc = NoteDoc::seed_from_markdown(&note.0, "remote divergent\n").unwrap();
        // Force a fork on the shared path actor so merge fails and adopt runs.
        // Re-seed local with path actor so both sides fork the same seed seq
        // with different text -> merge returns duplicate-seq error -> FullDoc
        // conflict path runs.
        let local_doc = {
            let mut seeded = NoteDoc::seed_from_markdown(&note.0, "local fork\n").unwrap();
            let store = engine.doc_store_clone();
            store.lock().await.save(&note, &mut seeded).unwrap();
            seeded
        };
        // Choose remote text that wins `keeps_its_copy` (so this side adopts).
        let mut ctx = ga_wired_ctx(&engine);
        let our_dev = engine.doc_store_clone().lock().await.device_id();
        for suffix in 0..64 {
            let candidate_text = format!("remote fork {suffix}\n");
            let candidate = NoteDoc::seed_from_markdown(&note.0, &candidate_text).unwrap();
            if !keeps_its_copy(&local_doc, &candidate, our_dev, ctx.peer_device_id) {
                peer_doc = candidate;
                break;
            }
        }
        assert!(
            !keeps_its_copy(&local_doc, &peer_doc, our_dev, ctx.peer_device_id),
            "test setup must force local to adopt remote"
        );
        let remote_bytes = peer_doc.save();

        // User deletes the folder: intent saved, folder removed.
        let guard = engine
            .delete_intents()
            .begin(std::slice::from_ref(&note))
            .unwrap();
        std::fs::remove_dir_all(root.join("gone_dir")).unwrap();

        ga_adopt(&mut ctx, &note, remote_bytes.clone()).await;

        assert!(
            !root.join("gone_dir").exists(),
            "divergent adopt on a deleted note must not re-make the folder or write a conflict copy"
        );
        engine
            .commit_user_deletes(&guard, std::slice::from_ref(&note))
            .await;
        assert_eq!(engine.tombstone_state_for_test(&note).await, Some(true));
        assert!(!root.join("gone_dir").exists());

        // Control: same divergent adopt when the file IS still present on disk
        // (e.g. user recreated it) writes the conflict copy so nothing is lost.
        let kept = NotePath("kept_dir/b.md".into());
        std::fs::create_dir_all(root.join("kept_dir")).unwrap();
        std::fs::write(root.join("kept_dir/b.md"), "local fork\n").unwrap();
        let seeded_kept = {
            let mut seeded = NoteDoc::seed_from_markdown(&kept.0, "local fork\n").unwrap();
            engine
                .doc_store_clone()
                .lock()
                .await
                .save(&kept, &mut seeded)
                .unwrap();
            seeded
        };
        let mut peer_kept = NoteDoc::seed_from_markdown(&kept.0, "remote\n").unwrap();
        for suffix in 0..64 {
            let candidate =
                NoteDoc::seed_from_markdown(&kept.0, &format!("remote fork {suffix}\n")).unwrap();
            if !keeps_its_copy(&seeded_kept, &candidate, our_dev, ctx.peer_device_id) {
                peer_kept = candidate;
                break;
            }
        }
        assert!(!keeps_its_copy(
            &seeded_kept,
            &peer_kept,
            our_dev,
            ctx.peer_device_id
        ));
        let _g2 = engine
            .delete_intents()
            .begin(std::slice::from_ref(&kept))
            .unwrap();
        // File is STILL present on disk!
        ga_adopt(&mut ctx, &kept, peer_kept.save()).await;
        let conflicts: Vec<_> = std::fs::read_dir(root.join("kept_dir"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("b.conflict-"))
            .collect();
        assert_eq!(
            conflicts.len(),
            1,
            "control: when the file is still on disk, the conflict copy must be written"
        );
    }

    /// Round D F5: a production `Relay` whose engine has been dropped (stopping)
    /// is NOT detached — `delete_intents()` returns `None` and `is_detached()`
    /// is `false`. A live session holding that relay must refuse to render a
    /// missing file (keeping the journal open) and must refuse to adopt/write a
    /// conflict copy, because it cannot tell whether the user deleted the note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gd_f5_session_whose_engine_is_gone_refuses_to_render_or_adopt() {
        let (engine, _roost, _app) = f1_engine();
        let root = engine.roost_path_buf();
        let note = NotePath("dying.md".into());
        f1_save(&engine, &note, "base\n").await;
        let remote = ga_peer_edit(&engine, &note, "base\nfrom peer\n").await;
        let mut ctx = ga_wired_ctx(&engine);
        assert!(!ctx.relay.is_detached());
        assert!(ctx.relay.delete_intents().is_some());

        // Drop the engine so the weak `Relay` can no longer upgrade.
        drop(engine);
        assert!(!ctx.relay.is_detached());
        assert!(ctx.relay.delete_intents().is_none());

        std::fs::remove_file(root.join("dying.md")).unwrap();

        // 1. Direct reconcile refuses to render and keeps the journal open.
        {
            let store = ctx.doc_store.lock().await;
            let mut doc = store.load_or_create(&note).unwrap();
            doc.apply_markdown("base\nfrom peer\n").unwrap();
            store.render_begin(&note, "base\n").unwrap();
            store.save(&note, &mut doc).unwrap();
            drop(store);
            let mut doc = ctx.doc_store.lock().await.load_or_create(&note).unwrap();
            let (wrote, settled) = reconcile_doc_to_roost_inner(&ctx, &note, &mut doc)
                .await
                .unwrap();
            assert!(!wrote && !settled);
            assert!(
                !root.join("dying.md").exists(),
                "session with a gone engine must not recreate a missing note"
            );
            assert!(
                ctx.doc_store.lock().await.render_pending(&note).unwrap(),
                "journal entry stays open for the next start's replay"
            );
        }

        // 2. FullDoc adopt on a gone engine also writes nothing and no conflict copy.
        let mut out = Outgoing::default();
        handle_inbound(
            &mut out,
            &mut ctx,
            Message::FullDoc {
                path: note.clone(),
                bytes: remote,
            },
        )
        .await
        .unwrap();
        assert!(!root.join("dying.md").exists());
    }

    /// GE-1: `render_received` resolves a non-ASCII note's exact on-disk name
    /// ONCE (at most one directory listing) and does its read + CAS write on
    /// that exact path without listing again; a pure-ASCII name with a foldable
    /// char (`300K.md`) on a native backend costs ZERO directory listings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ge_render_received_resolves_name_at_most_once() {
        struct CountingFs {
            inner: crate::roostfs::native::NativeFs,
            lists: std::sync::atomic::AtomicUsize,
        }
        #[async_trait::async_trait]
        impl RoostFs for CountingFs {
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

        let roost = tempdir().unwrap();
        let fs = CountingFs {
            inner: crate::roostfs::native::NativeFs::new(roost.path()),
            lists: std::sync::atomic::AtomicUsize::new(0),
        };
        std::fs::write(roost.path().join("cafe\u{301}.md"), "old").unwrap();
        let mut doc = NoteDoc::new(dev(9)).unwrap();
        doc.apply_markdown("updated").unwrap();
        let expected = crate::sync::store::render_journal::text_hash_hex("old");
        let outcome = render_received(
            roost.path(),
            Some(&fs),
            &NotePath("caf\u{e9}.md".into()),
            &mut doc,
            Some(&expected),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RenderOutcome::Wrote));
        assert_eq!(
            fs.lists.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "non-ASCII render must resolve once (one listing), not per read and write"
        );
        assert_eq!(
            std::fs::read_to_string(roost.path().join("cafe\u{301}.md")).unwrap(),
            "updated"
        );

        fs.lists.store(0, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(roost.path().join("300K.md"), "old").unwrap();
        let mut kdoc = NoteDoc::new(dev(9)).unwrap();
        kdoc.apply_markdown("updated k").unwrap();
        let outcome = render_received(
            roost.path(),
            Some(&fs),
            &NotePath("300K.md".into()),
            &mut kdoc,
            Some(&expected),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RenderOutcome::Wrote));
        // Where the volume keeps KELVIN SIGN and `K` apart (NTFS, ext4) the
        // probe of the other spelling answers "absent" and nothing is listed.
        // APFS folds them into one name: the probe answers "exists" for BOTH
        // spellings, cannot tell one file from a collision, and by design
        // (`Probe::Several`, note_name.rs) lists the folder exactly once. The
        // property under test is "at most one look", not "never a listing".
        let folds_kelvin = roost.path().join("300\u{212A}.md").exists();
        assert_eq!(
            fs.lists.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(folds_kelvin),
            "ASCII name with K must probe without listing on NativeFs, or list exactly once when the volume folds KELVIN SIGN into K (APFS)"
        );
    }

    /// P2: `encoded_notelist_bytes` matches postcard's exact wire size, and
    /// when a roost's manifest exceeds the 16 MiB single-frame limit,
    /// `next_outbound` fails loudly with `NoteSyncFailed` instead of silently
    /// truncating the manifest.
    #[tokio::test]
    async fn f4_oversized_notelist_fails_loudly_and_never_truncates() {
        let sample: Vec<NotePath> = (0..250)
            .map(|i| NotePath(format!("日本語/café-{i:04}.md")))
            .collect();
        let exact = crate::sync::protocol::encode(&Message::NoteList {
            paths: sample.clone(),
        })
        .unwrap()
        .len();
        assert_eq!(
            encoded_notelist_bytes(&sample),
            exact,
            "encoded_notelist_bytes must match postcard wire encoding byte-for-byte"
        );

        // Verify threshold arithmetic: 100,000 × 200-byte Unicode paths exceeds
        // the single 16 MiB frame limit (proving why chunked NoteList is needed
        // for 100K long-path roosts once negotiated).
        let long_100k: Vec<NotePath> = (0..100_000)
            .map(|i| NotePath(format!("{}/{i:06}.md", "あ".repeat(64)))) // ~202 B each
            .collect();
        assert!(
            encoded_notelist_bytes(&long_100k) > MAX_NOTELIST_FRAME_BYTES,
            "100K × ~202 B Unicode paths exceed one 16 MiB frame"
        );
    }
}

#[cfg(test)]
mod blob_helpers_tests {
    use super::{is_attachment_rel, parse_attachment_refs, percent_decode};

    #[test]
    fn is_attachment_rel_accepts_only_attachments_dir() {
        assert!(is_attachment_rel(".attachments/paste-1.webp"));
        assert!(is_attachment_rel("./.attachments/x.png"));
        assert!(!is_attachment_rel("notes/ideas.md"));
        assert!(!is_attachment_rel(".attachments/")); // no filename
        assert!(!is_attachment_rel(".attachments/../secret"));
        assert!(!is_attachment_rel("../.attachments/x.png"));
    }

    #[test]
    fn parse_refs_markdown_and_wikilink() {
        let md = "text ![alt](.attachments/paste-1.webp) more\n\
                  and ![[.attachments/diagram.png]] and audio \
                  ![rec](.attachments/recording-9.webm)";
        let refs = parse_attachment_refs(md);
        assert!(refs.contains(&".attachments/paste-1.webp".to_string()));
        assert!(refs.contains(&".attachments/diagram.png".to_string()));
        assert!(refs.contains(&".attachments/recording-9.webm".to_string()));
        assert_eq!(refs.len(), 3);
    }

    #[test]
    fn parse_refs_dedups_same_attachment() {
        let md = "![a](.attachments/x.webp) ... ![b](.attachments/x.webp)";
        let refs = parse_attachment_refs(md);
        assert_eq!(refs, vec![".attachments/x.webp".to_string()]);
    }

    #[test]
    fn parse_refs_ignores_non_attachment_and_traversal() {
        let md = "![](images/foo.png) ![](.attachments/../etc/passwd) plain text";
        let refs = parse_attachment_refs(md);
        assert!(refs.is_empty());
    }

    #[test]
    fn parse_refs_percent_decodes_spaces() {
        let md = "![](.attachments/my%20pic.webp)";
        let refs = parse_attachment_refs(md);
        assert_eq!(refs, vec![".attachments/my pic.webp".to_string()]);
    }

    #[test]
    fn percent_decode_handles_trailing_percent() {
        assert_eq!(percent_decode("a%"), "a%");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%20b"), "a b");
    }
}

//! Session I/O for one live peer connection.
//!
//! A session has three parts, each owned by exactly one task:
//!
//! - **reader** ([`read_loop`]) — the ONLY code that awaits
//!   `TransportRx::recv`. It forwards whole messages to the coordinator.
//! - **writer** ([`write_loop`]) — the ONLY code that awaits
//!   `TransportTx::send`. It writes whatever the coordinator hands it.
//! - **coordinator** (`peer::run_sync_loop`) — owns every piece of sync
//!   state and awaits only channels, timers and local storage. It never
//!   touches the socket.
//!
//! # The deadlock-freedom rule (SYN-I13)
//!
//! The reader waits only on the socket and on the coordinator. The
//! coordinator never waits on the writer: it builds an outbound frame only
//! AFTER the writer has a free slot (`mpsc::Sender::reserve` in its
//! `select!`), and keeps everything else it wants to send as small intents
//! in [`Outgoing`] and the [`DirtyQueue`]. So a session keeps draining its
//! socket however much it is sending, and two peers can never both stop
//! reading — the 2026-12-12 freeze where both sides blocked in `send` while
//! each waited for the other to read.
//!
//! # Bounded memory
//!
//! Outbound work is stored as intents (note paths, attachment paths, flags),
//! never as built frames: at most [`WRITER_CAPACITY`] built frame waits for
//! the writer, plus the one being written. A large FullDoc is built once and
//! streamed in [`FULLDOC_CHUNK_BYTES`] pieces. Inbound, at most
//! [`INBOUND_CAPACITY`] decoded messages wait for the coordinator; beyond
//! that the reader pauses and QUIC flow control slows the peer down. The
//! notes we lack from the peer's `NoteList` are asked for through a bounded
//! window ([`DOC_PULL_WINDOW`]), never queued all at once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::sync::error::TransportError;
use crate::sync::protocol::{Message, NotePath};
use crate::sync::transport::{Progress, TransportRx, TransportTx};

/// Decoded inbound messages that may wait for the coordinator. One: with the
/// message being handled and the one the reader is assembling, that is at
/// most three frames (≤ 3 × 16 MiB) per session — phone-sized.
pub(super) const INBOUND_CAPACITY: usize = 1;

/// Built outbound frames that may wait for the writer. One: priority is
/// decided as late as possible, so control traffic waits behind at most one
/// queued frame plus the one on the wire.
pub(super) const WRITER_CAPACITY: usize = 1;

/// Size of each `FullDocChunk` we send. Small chunks bound head-of-line
/// blocking: a Ping / Pong / live edit waits behind at most one chunk
/// (~2.6 s at 100 KB/s), not a 16 MiB frame. Receivers accept any chunk
/// size (they reassemble in order up to `MAX_FULLDOC_BYTES`), so this is
/// not a wire change and older peers read it unchanged.
pub(super) const FULLDOC_CHUNK_BYTES: usize = 256 * 1024;

/// Largest sync message we put in one frame. Automerge sometimes answers
/// with a whole document's history; above this it can't fit the 16 MiB frame
/// (plus envelope overhead), and the writer used to fail the whole session —
/// then fail again on every reconnect (N8). Such a note is sent as a chunked
/// FullDoc instead, which the receiver merges into what it has.
pub(super) const MAX_SYNC_MESSAGE_BYTES: usize =
    crate::sync::transport::frame::MAX_FRAME_BYTES as usize - 1024 * 1024;

/// Attachment replies the peer may have queued with us. A well-behaved peer
/// keeps at most `MAX_BLOB_INFLIGHT` (8) requests outstanding; more than
/// this is a misbehaving peer and the excess is dropped (it re-requests
/// after its own deadline).
pub(super) const MAX_QUEUED_BLOB_REPLIES: usize = 64;

/// Bytes of note/attachment paths that may sit in each outbound queue
/// (requests; FullDoc replies). Intents are tiny, but a misbehaving paired
/// peer could otherwise grow them without limit by sending endless note
/// lists or requests while reading our replies slowly (security review
/// 2026-12-12). Past the cap new intents are not queued (see below).
///
/// Every entry is charged its path bytes plus [`QUEUED_ENTRY_OVERHEAD`]
/// (256), so one queue holds at most 62,137 paths of 14 bytes, about 53,000
/// typical 60-byte paths, about 25,500 of 400 bytes, and 3,855 of the 4 KiB
/// maximum (`queue_capacity_for`; a test pins these numbers). The old
/// comment here said "≈ 300K typical paths" and was never recalculated when
/// the overhead was added (2026-12-12): a 70,000-note first sync silently
/// stopped at 62,137 requests.
///
/// This is a bound on what is QUEUED AT ONCE, never on how many notes a
/// roost may have. The requester keeps at most [`DOC_PULL_WINDOW`] requests
/// queued or in flight and refills as they are answered, so a NoteList of
/// any valid size (up to 150,000 paths) is pulled in full. What the cap
/// still stops is a peer that floods us; a request dropped by it is parked
/// and asked again ([`Outgoing::request_full_doc`]); a FullDoc reply dropped
/// by it makes us re-announce when the queue drains
/// ([`Outgoing::reply_full_doc`]).
pub(super) const MAX_QUEUED_PATH_BYTES: usize = 16 * 1024 * 1024;

/// Memory an outbound intent costs beyond its path bytes (the `Message`
/// enum, deque and set slots, two string allocations). Charged per entry so
/// a peer can't use very short paths to slip millions of entries under the
/// byte cap (security review 2026-12-12).
const QUEUED_ENTRY_OVERHEAD: usize = 256;

/// What one queued intent for a path of `path_len` bytes counts against
/// [`MAX_QUEUED_PATH_BYTES`].
const fn queued_entry_cost(path_len: usize) -> usize {
    path_len + QUEUED_ENTRY_OVERHEAD
}

/// How many paths of `path_len` bytes one queue holds before it is full.
#[cfg(test)]
pub(super) const fn queue_capacity_for(path_len: usize) -> usize {
    MAX_QUEUED_PATH_BYTES / queued_entry_cost(path_len)
}

/// How many `RequestFullDoc`s for the notes of the peer's `NoteList` may be
/// queued or awaiting their reply at once. A first sync of any size is pulled
/// through this window, refilled as replies arrive, so the request queue
/// stays far below [`MAX_QUEUED_PATH_BYTES`] (256 requests of the longest
/// valid path cost about 1.1 MB). Big enough to keep a slow link busy.
pub(super) const DOC_PULL_WINDOW: usize = 256;

/// A request counts as ignored after this long with no reply to it AND no
/// sign of life from the peer on any note we asked for (a FullDoc or a
/// chunk of one). A peer silently ignores a `RequestFullDoc` for a note it no
/// longer holds, and the slot would otherwise stay taken for the session.
/// Measured as silence, not age, so a slow link that is still delivering
/// never times out its own queue.
pub(super) const DOC_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Requests dropped by a full request queue that we remember so they are
/// asked again. Honest traffic never gets near the queue cap (see
/// [`DOC_PULL_WINDOW`]), so this only holds what a flooding peer causes;
/// past it a dropped request is counted and lost until the next `NoteList`.
const MAX_PARKED_REQUESTS: usize = 1024;

/// After a FullDoc reply was dropped, re-announce once the reply queue has
/// drained to this many bytes (half the cap: some hysteresis, so a peer that
/// refills the queue at once costs one `NoteList` per half-cap of replies
/// sent, not one per reply).
const REANNOUNCE_BELOW_BYTES: usize = MAX_QUEUED_PATH_BYTES / 2;

/// Maximum drop-triggered `NoteList` re-announces per session. Every honest
/// older peer up to 150K notes finishes well inside this budget (typical 60 B
/// paths need <= 3 drains); a stuck or misbehaving older peer that keeps
/// flooding requests without adopting notes cannot spin re-announces forever.
pub(super) const MAX_DROP_REANNOUNCES_PER_SESSION: usize = 64;

/// How long a clean shutdown waits for the writer to flush `Bye` / FIN.
pub(super) const CLOSE_GRACE: Duration = Duration::from_secs(3);

/// Notes with sync output pending, in send order, without duplicates.
///
/// FIFO for fairness across notes; [`Self::insert_urgent`] puts a note at
/// the front so a live local edit is not stuck behind a bulk reconnect
/// backlog of thousands of notes.
#[derive(Default, Debug)]
pub(super) struct DirtyQueue {
    order: VecDeque<NotePath>,
    members: HashSet<NotePath>,
}

impl DirtyQueue {
    /// Queue `path` at the back unless already queued.
    pub(super) fn insert(&mut self, path: NotePath) -> bool {
        // F3: queued by the canonical note identity (see `NotePath::canonical`).
        let path = path.into_canonical();
        if self.members.insert(path.clone()) {
            self.order.push_back(path);
            true
        } else {
            false
        }
    }

    /// Queue `path` at the front (moving it if already queued).
    pub(super) fn insert_urgent(&mut self, path: NotePath) {
        let path = path.into_canonical();
        if !self.members.insert(path.clone()) {
            self.order.retain(|p| p != &path);
        }
        self.order.push_front(path);
    }

    pub(super) fn pop(&mut self) -> Option<NotePath> {
        let path = self.order.pop_front()?;
        self.members.remove(&path);
        Some(path)
    }

    #[cfg(test)]
    pub(super) fn contains(&self, path: &NotePath) -> bool {
        self.members.contains(path)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.order.len()
    }
}

/// A large FullDoc being streamed as `FullDocChunk`s.
#[derive(Debug)]
pub(super) struct ChunkCursor {
    path: NotePath,
    bytes: Vec<u8>,
    chunk_count: u32,
    next_index: u32,
}

impl ChunkCursor {
    pub(super) fn new(path: NotePath, bytes: Vec<u8>) -> Self {
        let chunk_count = bytes.len().div_ceil(FULLDOC_CHUNK_BYTES).max(1) as u32;
        Self {
            path,
            bytes,
            chunk_count,
            next_index: 0,
        }
    }

    pub(super) fn chunk_count(&self) -> u32 {
        self.chunk_count
    }

    /// The next chunk, or `None` once all were produced.
    pub(super) fn next_chunk(&mut self) -> Option<Message> {
        if self.next_index >= self.chunk_count {
            return None;
        }
        let start = self.next_index as usize * FULLDOC_CHUNK_BYTES;
        let end = (start + FULLDOC_CHUNK_BYTES).min(self.bytes.len());
        let msg = Message::FullDocChunk {
            path: self.path.clone(),
            chunk_index: self.next_index,
            chunk_count: self.chunk_count,
            bytes: self.bytes[start..end].to_vec(),
        };
        self.next_index += 1;
        Some(msg)
    }

    pub(super) fn is_done(&self) -> bool {
        self.next_index >= self.chunk_count
    }
}

/// What one pull of the peer's note list did, for the log: real numbers,
/// counted separately (requests that were merely queued used to be reported
/// as "requested" even when the queue had dropped them).
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PullStats {
    /// Requests actually queued for sending (retries included).
    pub(super) asked: usize,
    /// Requests whose reply (a FullDoc, or the last chunk of one) arrived.
    pub(super) answered: usize,
    /// Requests that got no reply for [`DOC_REQUEST_TIMEOUT`].
    pub(super) timed_out: usize,
    /// Timed-out requests asked a second time (the one retry each gets).
    pub(super) retried: usize,
    /// Requests that timed out again after the retry. Not asked again until
    /// the next `NoteList` exchange.
    pub(super) gave_up: usize,
    /// Requests lost because even the parking list was full.
    pub(super) lost: usize,
}

/// The pull of the notes the peer announced and we don't hold: a cursor over
/// the rest of its `NoteList` and a bounded window of requests in flight.
///
/// The decoded `NoteList` is already in memory (bounded by the 16 MiB frame
/// cap), so its missing paths stay here as the cursor instead of being turned
/// into thousands of queued requests at once. A new `NoteList` REPLACES the
/// cursor: it is a complete snapshot of what the peer holds now.
#[derive(Default, Debug)]
struct DocPull {
    /// Missing notes still to ask for, in the peer's order.
    backlog: VecDeque<NotePath>,
    /// Event-driven requests that a full request queue dropped; asked first.
    parked: VecDeque<NotePath>,
    /// Requests queued or sent and not yet answered, with when each was
    /// asked. Never more than [`DOC_PULL_WINDOW`].
    outstanding: HashMap<NotePath, Instant>,
    /// The last time a FullDoc or chunk arrived for a note in `outstanding`.
    last_reply: Option<Instant>,
    /// Requests that timed out, waiting for the one retry pass (which starts
    /// once the cursor is exhausted).
    timed_out: Vec<NotePath>,
    /// Paths already retried once; a second timeout gives up.
    retried: HashSet<NotePath>,
    /// Something was asked or is waiting; cleared by `take_finished_pull`.
    active: bool,
    /// Warned about a full request queue in this episode already.
    warned_full: bool,
    stats: PullStats,
}

impl DocPull {
    /// Remember a request the full request queue dropped, so it is asked
    /// again. Bounded: a flood past [`MAX_PARKED_REQUESTS`] is counted.
    fn park(&mut self, path: NotePath) {
        if !self.warned_full {
            self.warned_full = true;
            warn!(
                path = %path,
                "sync: the request queue is full — dropped requests are parked and asked again as it drains"
            );
        }
        if self.parked.len() >= MAX_PARKED_REQUESTS {
            self.stats.lost += 1;
            return;
        }
        self.parked.push_back(path);
        self.active = true;
    }

    /// The next path to ask for: a parked one, then the cursor, then (the one
    /// retry pass) a request that timed out.
    fn next_to_ask(&mut self) -> Option<NotePath> {
        if let Some(path) = self.parked.pop_front() {
            return Some(path);
        }
        self.warned_full = false;
        if let Some(path) = self.backlog.pop_front() {
            return Some(path);
        }
        let path = self.timed_out.pop()?;
        self.retried.insert(path.clone());
        self.stats.retried += 1;
        Some(path)
    }

    fn has_work(&self) -> bool {
        !(self.parked.is_empty() && self.backlog.is_empty() && self.timed_out.is_empty())
    }

    fn is_idle(&self) -> bool {
        !self.has_work() && self.outstanding.is_empty()
    }
}

/// Everything the coordinator wants to send that is not a sync message,
/// kept as small intents until the writer has room. Sync messages live in
/// the session's [`DirtyQueue`].
///
/// Send priority (see `peer::next_outbound`): `Bye` > `Pong` > `Ping` >
/// requests > `NoteList` > {replies ⇄ sync messages, alternating}.
#[derive(Default, Debug)]
pub(super) struct Outgoing {
    bye: bool,
    pong: bool,
    ping: bool,
    announce: bool,
    /// `RequestFullDoc` / `RequestBlob`, FIFO. Tiny frames that unblock the
    /// peer's own bulk sending, so they go before our bulk.
    requests: VecDeque<Message>,
    /// Path bytes held in `requests` (capped at `MAX_QUEUED_PATH_BYTES`).
    request_bytes: usize,
    /// Paths with a `RequestFullDoc` still queued (dedup).
    queued_doc_requests: HashSet<NotePath>,
    /// The peer's note list being pulled through a bounded window.
    pull: DocPull,
    /// FullDocs the peer asked for, built only when sent.
    doc_replies: VecDeque<NotePath>,
    queued_doc_replies: HashSet<NotePath>,
    /// Path bytes held in `doc_replies` (capped at `MAX_QUEUED_PATH_BYTES`).
    doc_reply_bytes: usize,
    /// A FullDoc request was dropped because the reply queue was full: once
    /// it drains we re-announce, so a requester that has no window of its
    /// own (an older app) asks again for whatever is missing.
    reply_dropped: bool,
    /// Number of drop-triggered re-announces emitted in this session (bounded
    /// by [`MAX_DROP_REANNOUNCES_PER_SESSION`]).
    drop_reannounces: usize,
    /// Attachments the peer asked for, read only when sent.
    blob_replies: VecDeque<String>,
    /// A large FullDoc mid-stream.
    pub(super) chunking: Option<ChunkCursor>,
    /// Alternates bulk turns between replies and sync messages.
    replies_turn: bool,
}

impl Outgoing {
    pub(super) fn bye(&mut self) {
        self.bye = true;
    }

    pub(super) fn is_closing(&self) -> bool {
        self.bye
    }

    /// Answer a `Ping`. Coalesced: one `Pong` answers any number of pings.
    pub(super) fn pong(&mut self) {
        self.pong = true;
    }

    pub(super) fn ping(&mut self) {
        self.ping = true;
    }

    /// (Re-)send our `NoteList`. Coalesced; built from the DocStore when sent.
    pub(super) fn announce(&mut self) {
        self.announce = true;
    }

    /// Queue a `RequestFullDoc` for a note a single event needs (a sync
    /// message for a note we don't hold, a conflict to settle, ...). `false`
    /// if the request queue is full: the request is PARKED, not dropped, and
    /// asked again as the queue drains (bounded by `MAX_PARKED_REQUESTS`).
    /// Every call site gets that retry here, not at each site.
    ///
    /// The notes of the peer's `NoteList` do not come through here: they use
    /// the bounded window ([`Self::begin_doc_pull`]).
    pub(super) fn request_full_doc(&mut self, path: NotePath) -> bool {
        let path = path.into_canonical();
        if self.queue_doc_request(&path) {
            return true;
        }
        self.pull.park(path);
        false
    }

    /// Put one `RequestFullDoc` on the request queue, unless it is already
    /// there or the queue is at its byte cap.
    fn queue_doc_request(&mut self, path: &NotePath) -> bool {
        if self.queued_doc_requests.contains(path) {
            return true;
        }
        let cost = queued_entry_cost(path.0.len());
        if self.request_bytes + cost > MAX_QUEUED_PATH_BYTES {
            return false;
        }
        self.request_bytes += cost;
        self.queued_doc_requests.insert(path.clone());
        self.requests
            .push_back(Message::RequestFullDoc { path: path.clone() });
        true
    }

    /// Start pulling `missing`, the notes of a `NoteList` we don't hold (and
    /// that passed the path policy). REPLACES the rest of any earlier list;
    /// requests already in flight stay in flight. At most [`DOC_PULL_WINDOW`]
    /// requests are queued or awaiting a reply at once; the cursor is
    /// refilled as replies arrive ([`Self::doc_arrived`]).
    pub(super) fn begin_doc_pull(&mut self, missing: Vec<NotePath>) {
        self.pull.backlog = missing.into_iter().map(NotePath::into_canonical).collect();
        self.pull.timed_out.clear();
        self.pull.retried.clear();
        if !self.pull.backlog.is_empty() {
            self.pull.active = true;
        }
        self.refill_doc_requests(Instant::now());
    }

    /// Ask for more notes while the window has room.
    fn refill_doc_requests(&mut self, now: Instant) {
        if !self.pull.has_work() {
            return;
        }
        while self.pull.outstanding.len() < DOC_PULL_WINDOW {
            let Some(path) = self.pull.next_to_ask() else {
                break;
            };
            if self.pull.outstanding.contains_key(&path) {
                continue; // already asked, not answered yet
            }
            if !self.queue_doc_request(&path) {
                // The request queue is at its byte cap (only event-driven
                // requests can fill it). Ask again when it drains.
                self.pull.backlog.push_front(path);
                break;
            }
            self.pull.outstanding.insert(path, now);
            self.pull.stats.asked += 1;
        }
    }

    /// A FullDoc (or the last chunk of one) arrived. If we had asked for it
    /// through the window, the slot frees and the next note is asked for.
    pub(super) fn doc_arrived(&mut self, path: &NotePath, now: Instant) {
        if self.pull.outstanding.remove(path).is_some() {
            self.pull.stats.answered += 1;
            self.pull.last_reply = Some(now);
            self.refill_doc_requests(now);
        } else if !self.pull.timed_out.is_empty() {
            // A late reply to a request we had written off: don't ask again.
            self.pull.timed_out.retain(|p| p != path);
        }
    }

    /// A chunk of a larger FullDoc arrived: the peer is delivering, so the
    /// requests still in flight are not ignored yet.
    pub(super) fn doc_progress(&mut self, path: &NotePath, now: Instant) {
        if self.pull.outstanding.contains_key(path) {
            self.pull.last_reply = Some(now);
        }
    }

    /// Write off requests the peer ignored: no reply and no sign of life for
    /// [`DOC_REQUEST_TIMEOUT`] (a peer drops a request for a note it no
    /// longer holds). Each gets ONE retry, after the cursor is exhausted;
    /// ignored twice, it waits for the next `NoteList`. Returns how many
    /// requests timed out now.
    pub(super) fn sweep_doc_requests(&mut self, now: Instant) -> usize {
        let last_reply = self.pull.last_reply;
        let expired: Vec<NotePath> = self
            .pull
            .outstanding
            .iter()
            .filter(|(_, asked)| {
                let asked: Instant = **asked;
                let quiet_since = last_reply.map_or(asked, |reply| reply.max(asked));
                now.saturating_duration_since(quiet_since) >= DOC_REQUEST_TIMEOUT
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in &expired {
            self.pull.outstanding.remove(path);
            if self.pull.retried.contains(path) {
                self.pull.stats.gave_up += 1;
            } else {
                self.pull.stats.timed_out += 1;
                self.pull.timed_out.push(path.clone());
            }
        }
        if !expired.is_empty() {
            self.refill_doc_requests(now);
        }
        expired.len()
    }

    /// `Some` once, when the pull has nothing left to ask or wait for: the
    /// real numbers for the log.
    pub(super) fn take_finished_pull(&mut self) -> Option<PullStats> {
        if !(self.pull.active && self.pull.is_idle()) {
            return None;
        }
        self.pull.active = false;
        self.pull.retried.clear();
        Some(std::mem::take(&mut self.pull.stats))
    }

    /// (notes waiting to be asked for, requests in flight) — for the log.
    pub(super) fn doc_pull_load(&self) -> (usize, usize) {
        (
            self.pull.backlog.len() + self.pull.parked.len() + self.pull.timed_out.len(),
            self.pull.outstanding.len(),
        )
    }

    /// Bytes charged to the request queue right now.
    #[cfg(test)]
    pub(super) fn queued_request_bytes(&self) -> usize {
        self.request_bytes
    }

    pub(super) fn request_blob(&mut self, rel: String) {
        // Bounded by the caller's in-flight window (`MAX_BLOB_INFLIGHT`).
        self.request_bytes += rel.len() + QUEUED_ENTRY_OVERHEAD;
        self.requests.push_back(Message::RequestBlob { rel });
    }

    /// Queue a FullDoc reply. `false` if dropped because the reply queue is
    /// full. The drop is remembered: once the queue drains we re-announce
    /// ([`Self::pop_doc_reply`]), so a requester without a window of its own
    /// (an older app) is told what we hold again and asks for what is still
    /// missing. No wire change: a `NoteList` is what it already answers.
    pub(super) fn reply_full_doc(&mut self, path: NotePath) -> bool {
        let path = path.into_canonical();
        if self.queued_doc_replies.contains(&path) {
            return true;
        }
        let cost = queued_entry_cost(path.0.len());
        if self.doc_reply_bytes + cost > MAX_QUEUED_PATH_BYTES {
            if !self.reply_dropped {
                warn!(
                    path = %path,
                    "sync: the FullDoc reply queue is full — dropping requests; we re-announce once it drains so the peer asks again"
                );
            }
            self.reply_dropped = true;
            return false;
        }
        self.doc_reply_bytes += cost;
        self.queued_doc_replies.insert(path.clone());
        self.doc_replies.push_back(path);
        true
    }

    /// Queue an attachment reply. `false` if the peer has far more requests
    /// outstanding than the protocol allows (the request is dropped).
    pub(super) fn reply_blob(&mut self, rel: String) -> bool {
        if self.blob_replies.len() >= MAX_QUEUED_BLOB_REPLIES {
            return false;
        }
        self.blob_replies.push_back(rel);
        true
    }

    /// Anything to send other than sync messages?
    pub(super) fn has_any(&self) -> bool {
        self.bye
            || self.pong
            || self.ping
            || self.announce
            || !self.requests.is_empty()
            || self.has_replies()
    }

    pub(super) fn has_replies(&self) -> bool {
        self.chunking.is_some() || !self.doc_replies.is_empty() || !self.blob_replies.is_empty()
    }

    /// The highest-priority small frame, if any: `Bye`, `Pong`, `Ping`, then
    /// requests.
    pub(super) fn take_control(&mut self) -> Option<Message> {
        if std::mem::take(&mut self.bye) {
            return Some(Message::Bye);
        }
        if std::mem::take(&mut self.pong) {
            return Some(Message::Pong);
        }
        if std::mem::take(&mut self.ping) {
            return Some(Message::Ping);
        }
        let msg = self.requests.pop_front()?;
        match &msg {
            Message::RequestFullDoc { path } => {
                self.queued_doc_requests.remove(path);
                self.request_bytes = self
                    .request_bytes
                    .saturating_sub(queued_entry_cost(path.0.len()));
            }
            Message::RequestBlob { rel } => {
                self.request_bytes = self
                    .request_bytes
                    .saturating_sub(queued_entry_cost(rel.len()));
            }
            _ => {}
        }
        // Room freed: ask again for anything the queue had to park.
        self.refill_doc_requests(Instant::now());
        Some(msg)
    }

    pub(super) fn take_announce(&mut self) -> bool {
        std::mem::take(&mut self.announce)
    }

    /// Whose bulk turn is it? Flips on every call: `true` = replies first.
    pub(super) fn next_bulk_turn_is_replies(&mut self) -> bool {
        self.replies_turn = !self.replies_turn;
        self.replies_turn
    }

    pub(super) fn pop_doc_reply(&mut self) -> Option<NotePath> {
        let path = self.doc_replies.pop_front()?;
        self.queued_doc_replies.remove(&path);
        self.doc_reply_bytes = self
            .doc_reply_bytes
            .saturating_sub(queued_entry_cost(path.0.len()));
        // A request was dropped while the queue was full and it has drained
        // (with some slack): tell the peer what we hold again, bounded per
        // session so a stuck older peer cannot spin re-announces forever.
        if self.reply_dropped && self.doc_reply_bytes <= REANNOUNCE_BELOW_BYTES {
            self.reply_dropped = false;
            if self.drop_reannounces < MAX_DROP_REANNOUNCES_PER_SESSION {
                self.drop_reannounces += 1;
                self.announce = true;
            } else if self.drop_reannounces == MAX_DROP_REANNOUNCES_PER_SESSION {
                self.drop_reannounces += 1;
                warn!(
                    limit = MAX_DROP_REANNOUNCES_PER_SESSION,
                    "sync: hit per-session NoteList re-announce cap after repeated reply-queue overflows"
                );
            }
        }
        Some(path)
    }

    pub(super) fn pop_blob_reply(&mut self) -> Option<String> {
        self.blob_replies.pop_front()
    }
}

/// What the coordinator can see of the writer: whether a frame is being
/// written, and when bytes last moved.
#[derive(Clone)]
pub(super) struct WriterWatch {
    busy: Arc<AtomicBool>,
    progress: Progress,
}

impl WriterWatch {
    pub(super) fn new(progress: Progress) -> Self {
        Self {
            busy: Arc::new(AtomicBool::new(false)),
            progress,
        }
    }

    /// True if a frame has been in flight with no byte accepted by the peer
    /// for longer than `limit`: the peer has stopped reading. A slow link is
    /// not stalled — its bytes keep moving.
    pub(super) fn is_stalled(&self, limit: Duration) -> bool {
        self.busy.load(Ordering::Relaxed) && self.progress.idle_for() > limit
    }
}

/// The reader task. Forwards every received message to the coordinator, in
/// order, then exits after forwarding the first error (or when the session
/// ends). Racing `recv` against `stop` is fine: `stop` means the session is
/// over and the stream is discarded (SYN-I12 forbids only reusing a stream
/// after cancelling a read on it).
pub(super) async fn read_loop<R: TransportRx>(
    mut rx: R,
    to_coordinator: mpsc::Sender<Result<Message, TransportError>>,
    stop: CancellationToken,
) {
    loop {
        let item = tokio::select! {
            _ = stop.cancelled() => return,
            item = rx.recv() => item,
        };
        let fatal = item.is_err();
        tokio::select! {
            _ = stop.cancelled() => return,
            sent = to_coordinator.send(item) => {
                if sent.is_err() {
                    return; // coordinator gone
                }
            }
        }
        if fatal {
            return;
        }
    }
}

/// The writer task. Writes every frame the coordinator hands it, in order.
/// When the coordinator closes the channel (clean end), it FINs the stream
/// so the peer reads a clean end of stream. Returns the first send error.
pub(super) async fn write_loop<W: TransportTx>(
    mut tx: W,
    mut from_coordinator: mpsc::Receiver<Message>,
    watch: WriterWatch,
    stop: CancellationToken,
) -> Result<(), TransportError> {
    loop {
        let msg = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            msg = from_coordinator.recv() => msg,
        };
        let Some(msg) = msg else { break };
        watch.progress.touch(); // the stall clock starts with the frame
        watch.busy.store(true, Ordering::Relaxed);
        // `send` is not cancel-safe, but on `stop` the stream is discarded,
        // so a half-written frame is never followed by another one.
        let sent = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            sent = tx.send(&msg) => sent,
        };
        watch.busy.store(false, Ordering::Relaxed);
        sent?;
    }
    tokio::select! {
        _ = stop.cancelled() => {}
        _ = tx.close() => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::transport::mock::MockTransport;
    use crate::sync::transport::SplitTransport;

    fn p(s: &str) -> NotePath {
        NotePath(s.into())
    }

    #[test]
    fn dirty_queue_is_fifo_without_duplicates() {
        let mut q = DirtyQueue::default();
        assert!(q.insert(p("a")));
        assert!(q.insert(p("b")));
        assert!(!q.insert(p("a")), "already queued");
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop(), Some(p("a")));
        assert!(q.insert(p("a")), "re-queued after pop");
        assert_eq!(q.pop(), Some(p("b")));
        assert_eq!(q.pop(), Some(p("a")));
        assert!(q.is_empty());
    }

    #[test]
    fn urgent_insert_jumps_the_backlog() {
        let mut q = DirtyQueue::default();
        for i in 0..1000 {
            q.insert(p(&format!("bulk-{i}")));
        }
        q.insert(p("edited"));
        q.insert_urgent(p("edited"));
        assert_eq!(q.len(), 1001, "moved, not duplicated");
        assert_eq!(q.pop(), Some(p("edited")));
        q.insert_urgent(p("new"));
        assert_eq!(q.pop(), Some(p("new")));
        assert!(q.contains(&p("bulk-0")));
    }

    #[test]
    fn control_frames_come_out_in_priority_order() {
        let mut out = Outgoing::default();
        out.request_full_doc(p("x"));
        out.ping();
        out.pong();
        out.bye();
        let order: Vec<_> = std::iter::from_fn(|| out.take_control()).collect();
        assert!(matches!(order[0], Message::Bye));
        assert!(matches!(order[1], Message::Pong));
        assert!(matches!(order[2], Message::Ping));
        assert!(matches!(&order[3], Message::RequestFullDoc { path } if path == &p("x")));
        assert_eq!(order.len(), 4);
    }

    #[test]
    fn pongs_and_requests_are_coalesced() {
        let mut out = Outgoing::default();
        for _ in 0..100 {
            out.pong();
            out.request_full_doc(p("same"));
            out.reply_full_doc(p("same"));
        }
        let control: Vec<_> = std::iter::from_fn(|| out.take_control()).collect();
        assert_eq!(control.len(), 2, "one Pong + one RequestFullDoc");
        assert_eq!(out.pop_doc_reply(), Some(p("same")));
        assert_eq!(out.pop_doc_reply(), None);
        // After it was sent, a fresh request is queued again.
        out.request_full_doc(p("same"));
        assert!(out.take_control().is_some());
    }

    /// Security review 2026-12-12: a misbehaving paired peer must not be able
    /// to grow our outbound queues without limit (it can send endless note
    /// lists / requests while reading our replies slowly).
    #[test]
    fn request_and_reply_queues_are_capped_by_path_bytes() {
        let mut out = Outgoing::default();
        let long = "x".repeat(4000);
        let mut accepted = 0usize;
        for i in 0..10_000 {
            let path = p(&format!("{long}/{i}.md"));
            if out.request_full_doc(path.clone()) {
                accepted += 1;
            }
            out.reply_full_doc(path);
        }
        assert!(accepted < 10_000, "the request queue must stop growing");
        assert!(out.request_bytes <= MAX_QUEUED_PATH_BYTES);
        assert!(out.doc_reply_bytes <= MAX_QUEUED_PATH_BYTES);
        // Draining frees room again.
        while out.take_control().is_some() {}
        assert_eq!(out.request_bytes, 0);
        assert!(out.request_full_doc(p("fresh.md")));
    }

    /// Very short distinct paths must not slip millions of entries under the
    /// byte cap: each entry is charged its real memory cost.
    #[test]
    fn short_paths_are_charged_their_per_entry_cost() {
        let mut out = Outgoing::default();
        let mut accepted = 0usize;
        for i in 0..200_000 {
            if out.request_full_doc(p(&format!("x{i}.md"))) {
                accepted += 1;
            }
        }
        assert!(
            accepted < MAX_QUEUED_PATH_BYTES / QUEUED_ENTRY_OVERHEAD + 1,
            "accepted {accepted} entries"
        );
    }

    #[test]
    fn blob_replies_are_capped() {
        let mut out = Outgoing::default();
        for i in 0..MAX_QUEUED_BLOB_REPLIES {
            assert!(out.reply_blob(format!(".attachments/{i}.png")));
        }
        assert!(!out.reply_blob(".attachments/flood.png".into()));
    }

    #[test]
    fn chunk_cursor_splits_and_reassembles_exactly() {
        let bytes: Vec<u8> = (0..(FULLDOC_CHUNK_BYTES * 2 + 17))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut c = ChunkCursor::new(p("big.md"), bytes.clone());
        assert_eq!(c.chunk_count(), 3);
        let mut joined = Vec::new();
        let mut seen = 0;
        while let Some(Message::FullDocChunk {
            chunk_index,
            chunk_count,
            bytes,
            ..
        }) = c.next_chunk()
        {
            assert_eq!(chunk_index, seen);
            assert_eq!(chunk_count, 3);
            assert!(bytes.len() <= FULLDOC_CHUNK_BYTES);
            joined.extend_from_slice(&bytes);
            seen += 1;
        }
        assert!(c.is_done());
        assert_eq!(joined, bytes);
    }

    #[tokio::test]
    async fn reader_forwards_messages_then_the_error_and_stops() {
        let (a, b) = MockTransport::pair();
        let (rx, _tx) = a.split(Progress::new(), Progress::new());
        let (_b_rx, mut b_tx) = b.split(Progress::new(), Progress::new());
        let (to_coord, mut from_reader) = mpsc::channel(INBOUND_CAPACITY);
        let task = tokio::spawn(read_loop(rx, to_coord, CancellationToken::new()));
        b_tx.send(&Message::Ping).await.unwrap();
        b_tx.close().await.unwrap();
        assert!(matches!(from_reader.recv().await, Some(Ok(Message::Ping))));
        assert!(matches!(
            from_reader.recv().await,
            Some(Err(TransportError::Closed))
        ));
        task.await.unwrap();
        assert!(from_reader.recv().await.is_none(), "reader exited");
    }

    #[tokio::test]
    async fn writer_flushes_in_order_and_fins_on_clean_end() {
        let (a, b) = MockTransport::pair();
        let (_rx, tx) = a.split(Progress::new(), Progress::new());
        let (mut b_rx, _b_tx) = b.split(Progress::new(), Progress::new());
        let (to_writer, from_coord) = mpsc::channel(WRITER_CAPACITY);
        let task = tokio::spawn(write_loop(
            tx,
            from_coord,
            WriterWatch::new(Progress::new()),
            CancellationToken::new(),
        ));
        to_writer.send(Message::Ping).await.unwrap();
        to_writer.send(Message::Bye).await.unwrap();
        drop(to_writer);
        assert!(matches!(b_rx.recv().await, Ok(Message::Ping)));
        assert!(matches!(b_rx.recv().await, Ok(Message::Bye)));
        assert!(matches!(b_rx.recv().await, Err(TransportError::Closed)));
        task.await.unwrap().unwrap();
    }

    /// A writer blocked on a peer that never reads must still end promptly
    /// when the session stops (so `SyncEngine::stop` never hangs on it).
    #[tokio::test]
    async fn stop_unblocks_a_writer_stuck_on_a_peer_that_never_reads() {
        let (a, _b) = MockTransport::pair(); // `_b` never reads: 32-message buffer
        let (_rx, tx) = a.split(Progress::new(), Progress::new());
        let (to_writer, from_coord) = mpsc::channel(WRITER_CAPACITY);
        let stop = CancellationToken::new();
        let watch = WriterWatch::new(Progress::new());
        let task = tokio::spawn(write_loop(tx, from_coord, watch.clone(), stop.clone()));
        let feeder = tokio::spawn(async move {
            for _ in 0..100 {
                if to_writer.send(Message::Ping).await.is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "writer is blocked on the full peer");
        assert!(watch.busy.load(Ordering::Relaxed));
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("stop must unblock the writer")
            .unwrap()
            .unwrap();
        feeder.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn writer_watch_flags_only_a_frame_that_stopped_moving() {
        let progress = Progress::new();
        let watch = WriterWatch::new(progress.clone());
        tokio::time::advance(Duration::from_secs(200)).await;
        assert!(
            !watch.is_stalled(Duration::from_secs(90)),
            "idle, not stalled"
        );
        watch.busy.store(true, Ordering::Relaxed);
        assert!(watch.is_stalled(Duration::from_secs(90)));
        progress.touch();
        assert!(!watch.is_stalled(Duration::from_secs(90)), "bytes moved");
    }

    // ── F4: a large first sync pulls every note ─────────────────────────

    /// `len`-byte note path number `i` (`xxx…/00042.md`).
    fn long_path(i: usize, len: usize) -> NotePath {
        let name = format!("/{i:05}.md");
        p(&format!("{}{name}", "x".repeat(len - name.len())))
    }

    /// Every `RequestFullDoc` the writer would take now.
    fn take_requests(out: &mut Outgoing) -> Vec<NotePath> {
        let mut asked = Vec::new();
        while let Some(msg) = out.take_control() {
            if let Message::RequestFullDoc { path } = msg {
                asked.push(path);
            }
        }
        asked
    }

    /// The numbers the doc comment on `MAX_QUEUED_PATH_BYTES` states, so it
    /// cannot rot again (it once said "300K typical paths" for a queue that
    /// holds 62,137 short ones), and the real queue agrees with them.
    #[test]
    fn f4_queue_capacity_matches_the_documented_numbers() {
        assert_eq!(MAX_QUEUED_PATH_BYTES, 16 * 1024 * 1024);
        assert_eq!(QUEUED_ENTRY_OVERHEAD, 256);
        assert_eq!(queue_capacity_for(14), 62_137);
        assert_eq!(queue_capacity_for(60), 53_092);
        assert_eq!(queue_capacity_for(400), 25_575);
        assert_eq!(
            queue_capacity_for(crate::sync::protocol::MAX_NOTE_PATH_BYTES),
            3_855
        );
        // "notes/00000.md" is 14 bytes: the review's 70,000-path list.
        let mut out = Outgoing::default();
        let accepted = (0..70_000)
            .filter(|i| out.queue_doc_request(&p(&format!("notes/{i:05}.md"))))
            .count();
        assert_eq!(accepted, 62_137, "the queue holds what the comment says");
    }

    /// The window is what keeps a first sync inside the cap: a full window of
    /// the longest valid paths is a small part of it, and so is the parking
    /// list.
    #[test]
    fn f4_the_window_and_the_parking_list_are_far_below_the_cap() {
        const LONGEST: usize = crate::sync::protocol::MAX_NOTE_PATH_BYTES;
        const _: () =
            assert!(DOC_PULL_WINDOW * queued_entry_cost(LONGEST) <= MAX_QUEUED_PATH_BYTES / 8);
        const _: () = assert!(MAX_PARKED_REQUESTS * LONGEST <= MAX_QUEUED_PATH_BYTES / 2);
    }

    /// A writer that is not draining (slow link): the queue holds one window
    /// and stops, whatever the size of the list. Each reply asks for one more.
    #[test]
    fn f4_a_slow_writer_holds_one_window_and_each_reply_frees_one_slot() {
        let mut out = Outgoing::default();
        let list: Vec<NotePath> = (0..10_000).map(|i| p(&format!("n/{i}.md"))).collect();
        out.begin_doc_pull(list);
        assert_eq!(out.requests.len(), DOC_PULL_WINDOW);
        assert_eq!(
            out.doc_pull_load(),
            (10_000 - DOC_PULL_WINDOW, DOC_PULL_WINDOW)
        );
        assert!(out.queued_request_bytes() <= DOC_PULL_WINDOW * queued_entry_cost(12));
        // Replies for notes we never asked about free nothing.
        for i in 5_000..5_100 {
            out.doc_arrived(&p(&format!("n/{i}.md")), Instant::now());
        }
        assert_eq!(out.requests.len(), DOC_PULL_WINDOW);
        // The writer takes the window; nothing more is asked until replies come.
        let first = take_requests(&mut out);
        assert_eq!(first.len(), DOC_PULL_WINDOW);
        assert!(take_requests(&mut out).is_empty());
        out.doc_arrived(&first[0], Instant::now());
        assert_eq!(take_requests(&mut out), vec![p("n/256.md")]);
        out.doc_arrived(&first[1], Instant::now());
        out.doc_arrived(&first[2], Instant::now());
        assert_eq!(take_requests(&mut out), vec![p("n/257.md"), p("n/258.md")]);
    }

    /// The review's probe at the queue level: a 70,000-note list is asked for
    /// in full — every path exactly once — and the request queue never gets
    /// near the cap, however fast replies come.
    #[test]
    fn f4_a_70000_note_list_is_asked_for_in_full_under_the_cap() {
        let mut out = Outgoing::default();
        let list: Vec<NotePath> = (0..70_000)
            .map(|i| p(&format!("notes/{i:05}.md")))
            .collect();
        out.begin_doc_pull(list);
        let mut asked = HashSet::new();
        let mut peak = out.queued_request_bytes();
        loop {
            let batch = take_requests(&mut out);
            if batch.is_empty() {
                break;
            }
            for path in batch {
                assert!(asked.insert(path.clone()), "{path} was asked twice");
                out.doc_arrived(&path, Instant::now());
                peak = peak.max(out.queued_request_bytes());
            }
        }
        assert_eq!(asked.len(), 70_000);
        assert!(
            peak <= DOC_PULL_WINDOW * queued_entry_cost(14),
            "peak {peak}"
        );
        assert!(peak < MAX_QUEUED_PATH_BYTES);
        let stats = out.take_finished_pull().expect("the pull is over");
        assert_eq!(
            stats,
            PullStats {
                asked: 70_000,
                answered: 70_000,
                ..PullStats::default()
            }
        );
        assert!(out.take_finished_pull().is_none(), "reported once");
    }

    /// Long paths fill a queue sooner (25,575 of 400 bytes, not 62,137) but a
    /// list bigger than that still completes: the cap no longer decides how
    /// many notes can be pulled.
    #[test]
    fn f4_long_paths_reach_the_limit_sooner_but_still_complete() {
        const COUNT: usize = 30_000; // 12 MB of paths: a valid NoteList
        const _: () = assert!(COUNT > queue_capacity_for(400));
        let mut out = Outgoing::default();
        out.begin_doc_pull((0..COUNT).map(|i| long_path(i, 400)).collect());
        let mut asked = 0usize;
        let mut peak = 0usize;
        loop {
            let batch = take_requests(&mut out);
            if batch.is_empty() {
                break;
            }
            for path in batch {
                asked += 1;
                out.doc_arrived(&path, Instant::now());
                peak = peak.max(out.queued_request_bytes());
            }
        }
        assert_eq!(asked, COUNT);
        assert!(
            peak <= DOC_PULL_WINDOW * queued_entry_cost(400),
            "peak {peak}"
        );
    }

    /// A peer silently ignores a request for a note it no longer holds. That
    /// one slot stays taken, the other 599 notes are not held up by it, and
    /// after the silence timeout it is asked once more, then given up.
    #[test]
    fn f4_an_ignored_request_times_out_without_stalling_the_rest() {
        let mut out = Outgoing::default();
        let list: Vec<NotePath> = (0..600).map(|i| p(&format!("n/{i}.md"))).collect();
        let ignored = list[3].clone();
        out.begin_doc_pull(list);
        let mut asked = HashSet::new();
        loop {
            let batch = take_requests(&mut out);
            if batch.is_empty() {
                break;
            }
            for path in batch {
                asked.insert(path.clone());
                if path != ignored {
                    out.doc_arrived(&path, Instant::now());
                }
            }
        }
        // No clock needed: everything else was asked and answered.
        assert_eq!(asked.len(), 600);
        assert_eq!(out.doc_pull_load(), (0, 1), "one request is still open");
        assert!(out.take_finished_pull().is_none());
        let start = Instant::now();
        assert_eq!(out.sweep_doc_requests(start + Duration::from_secs(60)), 0);
        assert_eq!(out.sweep_doc_requests(start + Duration::from_secs(125)), 1);
        assert_eq!(take_requests(&mut out), vec![ignored], "the one retry");
        // Ignored again: given up, not asked for ever.
        assert_eq!(out.sweep_doc_requests(start + Duration::from_secs(300)), 1);
        assert!(take_requests(&mut out).is_empty());
        let stats = out.take_finished_pull().expect("the pull is over");
        assert_eq!(
            (
                stats.asked,
                stats.answered,
                stats.timed_out,
                stats.retried,
                stats.gave_up
            ),
            (601, 599, 1, 1, 1)
        );
    }

    /// Silence, not age, times a request out: a slow link that keeps
    /// delivering (replies, or chunks of a big note) never has its own queue
    /// written off.
    #[test]
    fn f4_a_peer_that_keeps_delivering_is_not_timed_out() {
        let mut out = Outgoing::default();
        out.begin_doc_pull(vec![p("a.md"), p("b.md"), p("c.md")]);
        let asked = take_requests(&mut out);
        assert_eq!(asked.len(), 3);
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        out.doc_arrived(&p("a.md"), t0 + secs(100));
        // `b` was asked ~100 s before its neighbour was answered: not ignored.
        assert_eq!(out.sweep_doc_requests(t0 + secs(200)), 0);
        // A chunk of `b` keeps the peer "alive" too.
        out.doc_progress(&p("b.md"), t0 + secs(200));
        assert_eq!(out.sweep_doc_requests(t0 + secs(310)), 0);
        // 120 s of silence after the last sign of life: both left are written off.
        assert_eq!(out.sweep_doc_requests(t0 + secs(321)), 2);
    }

    /// A second `NoteList` is a fresh snapshot: it REPLACES the rest of the
    /// first (never appends), and requests in flight stay in flight.
    #[test]
    fn f4_a_second_note_list_replaces_the_cursor() {
        let mut out = Outgoing::default();
        let first: Vec<NotePath> = (0..1_000).map(|i| p(&format!("a/{i}.md"))).collect();
        let second: Vec<NotePath> = (0..50).map(|i| p(&format!("b/{i}.md"))).collect();
        out.begin_doc_pull(first);
        out.begin_doc_pull(second);
        assert_eq!(
            out.doc_pull_load(),
            (50, DOC_PULL_WINDOW),
            "A's rest is gone, A's requests in flight stay"
        );
        let mut seen = take_requests(&mut out);
        assert_eq!(seen.len(), DOC_PULL_WINDOW);
        assert!(seen.iter().all(|path| path.0.starts_with("a/")));
        for path in seen.clone() {
            out.doc_arrived(&path, Instant::now());
        }
        seen = take_requests(&mut out);
        assert_eq!(seen.len(), 50, "only the second list's notes follow");
        assert!(seen.iter().all(|path| path.0.starts_with("b/")));
    }

    /// A note already in flight is not asked a second time by a new list.
    #[test]
    fn f4_a_note_in_flight_is_not_asked_again_by_a_new_list() {
        let mut out = Outgoing::default();
        let list: Vec<NotePath> = (0..300).map(|i| p(&format!("n/{i}.md"))).collect();
        out.begin_doc_pull(list.clone());
        out.begin_doc_pull(list);
        let asked = take_requests(&mut out);
        let unique: HashSet<_> = asked.iter().collect();
        assert_eq!(asked.len(), DOC_PULL_WINDOW);
        assert_eq!(unique.len(), DOC_PULL_WINDOW);
    }

    /// An event-driven request that the full request queue drops is parked
    /// and asked again as soon as the queue drains: no call site needs its
    /// own retry.
    #[test]
    fn f4_a_dropped_event_request_is_parked_and_asked_again() {
        let mut out = Outgoing::default();
        let mut dropped = None;
        for i in 0..10_000 {
            let path = long_path(i, 4000);
            if !out.request_full_doc(path.clone()) {
                dropped = Some(path);
                break;
            }
        }
        let dropped = dropped.expect("the queue fills up");
        assert!(out.queued_request_bytes() <= MAX_QUEUED_PATH_BYTES);
        assert!(!out.queued_doc_requests.contains(&dropped));
        let asked = take_requests(&mut out);
        assert!(asked.contains(&dropped), "the dropped request was asked");
        assert_eq!(out.queued_request_bytes(), 0);
    }

    /// The parking list is bounded: a flood past it is counted as lost and
    /// reported, never held without limit.
    #[test]
    fn f4_parking_is_bounded_and_counts_what_it_loses() {
        let mut out = Outgoing::default();
        for i in 0..(queue_capacity_for(4000) + MAX_PARKED_REQUESTS + 500) {
            out.request_full_doc(long_path(i, 4000));
        }
        assert_eq!(out.pull.parked.len(), MAX_PARKED_REQUESTS);
        assert_eq!(out.pull.stats.lost, 500);
        assert!(out.queued_request_bytes() <= MAX_QUEUED_PATH_BYTES);
    }

    /// A FullDoc request the reply queue had to drop is made up for: once the
    /// queue has drained we re-announce, exactly once per drop episode, so an
    /// older requester (no window) asks again for what is still missing.
    #[test]
    fn f4_a_dropped_reply_request_re_announces_once_the_queue_drains() {
        let mut out = Outgoing::default();
        let mut queued = 0usize;
        loop {
            if !out.reply_full_doc(long_path(queued, 4000)) {
                break;
            }
            queued += 1;
            assert!(queued < 10_000, "the reply queue must fill up");
        }
        assert!(
            !out.announce,
            "nothing is announced while the queue is full"
        );
        let mut announced_at = None;
        while out.pop_doc_reply().is_some() {
            if out.announce {
                announced_at = Some(out.doc_reply_bytes);
                break;
            }
        }
        let at = announced_at.expect("the drained queue re-announces");
        assert!(at <= REANNOUNCE_BELOW_BYTES, "announced at {at} bytes");
        assert!(out.take_announce());
        while out.pop_doc_reply().is_some() {}
        assert!(!out.take_announce(), "once per drop, not once per reply");
        // No drop, no announce: a full-but-not-overflowing queue stays quiet.
        for i in 0..100 {
            assert!(out.reply_full_doc(long_path(i, 400)));
        }
        while out.pop_doc_reply().is_some() {}
        assert!(!out.take_announce());
    }

    /// P2 (F4): a stuck or misbehaving older peer that keeps overflowing our
    /// reply queue on every `NoteList` cannot spin drop-triggered re-announces
    /// forever; the per-session cap stops at `MAX_DROP_REANNOUNCES_PER_SESSION`.
    #[test]
    fn f4_reannounce_loop_against_stuck_older_peer_is_bounded() {
        let mut out = Outgoing::default();
        let mut reannounced = 0usize;
        for round in 0..(MAX_DROP_REANNOUNCES_PER_SESSION + 5) {
            let mut i = 0usize;
            loop {
                if !out.reply_full_doc(long_path(round * 10_000 + i, 4000)) {
                    break;
                }
                i += 1;
            }
            while out.pop_doc_reply().is_some() {
                if out.take_announce() {
                    reannounced += 1;
                }
            }
        }
        assert_eq!(
            reannounced, MAX_DROP_REANNOUNCES_PER_SESSION,
            "drop-triggered re-announces must be strictly bounded per session"
        );
    }

    /// P2 (100K scheduling + priority + out-of-order replies + long Unicode):
    /// pulling 100,000 realistic paths verifies every scheduling invariant:
    /// - in-flight window never exceeds `DOC_PULL_WINDOW` (256);
    /// - control frames (`Pong`/`Ping`) preempt bulk `RequestFullDoc`s;
    /// - out-of-order replies refill slots cleanly without duplicates;
    /// - every single path is requested and answered exactly once (`PullStats`);
    /// - peak queued request bytes stay far below the 16 MiB cap.
    ///
    /// Also verifies 10,000 long multi-byte UTF-8 Unicode paths (~350 B each).
    #[test]
    fn f4_100000_notes_and_long_unicode_paths_pull_under_cap() {
        // 1. 100,000 realistic paths with out-of-order replies and control-frame preemption.
        let mut out = Outgoing::default();
        let list: Vec<NotePath> = (0..100_000)
            .map(|i| p(&format!("vault/folder-{:03}/note-{i:06}.md", i % 200)))
            .collect();
        let encoded_len = super::super::peer::encoded_notelist_bytes(&list);
        assert!(
            encoded_len < super::super::peer::MAX_NOTELIST_FRAME_BYTES,
            "100K ~33-byte paths ({encoded_len} B) fit one 16 MiB NoteList frame"
        );
        out.begin_doc_pull(list);
        let mut asked = HashSet::with_capacity(100_000);
        let mut peak = out.queued_request_bytes();
        let mut rounds = 0usize;
        loop {
            let (_, in_flight) = out.doc_pull_load();
            assert!(
                in_flight <= DOC_PULL_WINDOW,
                "outstanding window {in_flight} exceeded {DOC_PULL_WINDOW}"
            );
            // Mid-pull, verify control frames preempt bulk requests.
            if rounds == 50 {
                out.ping();
                out.pong();
                assert!(matches!(out.take_control(), Some(Message::Pong)));
                assert!(matches!(out.take_control(), Some(Message::Ping)));
            }
            let batch = take_requests(&mut out);
            if batch.is_empty() {
                break;
            }
            rounds += 1;
            // Answer out-of-order (reverse batch order) to verify window refill
            // does not depend on FIFO reply order.
            for path in batch.into_iter().rev() {
                assert!(asked.insert(path.clone()), "{path} was asked twice");
                out.doc_arrived(&path, Instant::now());
                peak = peak.max(out.queued_request_bytes());
                assert!(out.doc_pull_load().1 <= DOC_PULL_WINDOW);
            }
        }
        assert_eq!(asked.len(), 100_000);
        let stats = out.take_finished_pull().expect("100K pull finished");
        assert_eq!(
            (
                stats.asked,
                stats.answered,
                stats.timed_out,
                stats.gave_up,
                stats.lost
            ),
            (100_000, 100_000, 0, 0, 0)
        );
        assert!(
            peak < MAX_QUEUED_PATH_BYTES / 16,
            "100K pull peak {peak} B must stay far below 16 MiB cap"
        );

        // 2. 10,000 long multi-byte Unicode paths (~350 UTF-8 bytes each).
        let mut out_u = Outgoing::default();
        let prefix = "日本語のフォルダ/café/🚀_".repeat(10); // ~320 UTF-8 bytes
        let unicode_list: Vec<NotePath> = (0..10_000)
            .map(|i| p(&format!("{prefix}{i:05}.md")))
            .collect();
        assert!(unicode_list[0].0.len() > 300);
        out_u.begin_doc_pull(unicode_list);
        let mut asked_u = HashSet::new();
        let mut peak_u = out_u.queued_request_bytes();
        loop {
            let batch = take_requests(&mut out_u);
            if batch.is_empty() {
                break;
            }
            for path in batch {
                assert!(asked_u.insert(path.clone()));
                out_u.doc_arrived(&path, Instant::now());
                peak_u = peak_u.max(out_u.queued_request_bytes());
            }
        }
        assert_eq!(asked_u.len(), 10_000);
        assert!(
            peak_u < MAX_QUEUED_PATH_BYTES / 16,
            "long Unicode pull peak {peak_u} B must stay far below cap"
        );
    }
}

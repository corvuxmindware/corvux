//! Transport abstraction and concrete implementations.
//!
//! A `Transport` is a *message-oriented* channel: it carries whole
//! `Message`s, not byte streams. The engine layer only ever calls
//! `send(msg)` / `recv() -> msg`, which keeps protocol logic independent of
//! transport details and makes testing trivial — `MockTransport` is an
//! in-memory pair of channels that behaves identically from the engine's
//! point of view.
//!
//! # Two phases
//!
//! 1. **Handshake** — strict request/response on the whole [`Transport`]. No
//!    `select!`, no concurrency. Byte-stream transports cap inbound frames at
//!    [`frame::HANDSHAKE_MAX_FRAME_BYTES`] here: nobody has proved a PIN yet,
//!    so nobody gets to make us allocate 16 MiB.
//! 2. **Session** — after a successful handshake the transport is
//!    [`SplitTransport::split`] into a receive half and a send half, each
//!    owned by ONE dedicated task (`engine::session_io`). The reader only
//!    reads, the writer only writes, and neither waits on the other, so a
//!    session can never stop reading because it is busy writing (the
//!    2026-12-12 both-sides-bulk-send deadlock). Splitting also lifts the
//!    handshake frame cap.

pub mod dns_fallback;
pub mod encrypted;
pub mod frame;
pub mod iroh;
pub mod mock;
#[cfg(test)]
pub mod sim;
pub mod tcp_tls;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::error::TransportError;
use super::protocol::Message;

/// One end of a bidirectional, framed, encrypted message channel, used whole
/// during the handshake.
///
/// **`recv` MUST be cancel-safe**: dropping its future must lose no bytes,
/// so the next `recv` returns the same frame intact. Byte-stream transports
/// get it by reading through one long-lived [`frame::FrameReader`]; a
/// wrapper (`EncryptedTransport`) gets it by awaiting only the inner `recv`.
///
/// **`send` is NOT cancel-safe**: a dropped send can leave half a frame on
/// the wire. Never race a `send` in `select!`/`timeout` and then keep using
/// the transport (dropping the whole session on cancel is fine).
#[async_trait]
pub trait Transport: Send + Sync {
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError>;
    async fn recv(&mut self) -> Result<Message, TransportError>;

    /// Close the underlying channel. Idempotent; subsequent ops return
    /// `TransportError::Closed`.
    async fn close(&mut self) -> Result<(), TransportError>;
}

/// Receive half of a post-handshake session. Owned by the session's reader
/// task, which is the only code that ever awaits it. Cancel-safe, like
/// [`Transport::recv`].
#[async_trait]
pub trait TransportRx: Send {
    async fn recv(&mut self) -> Result<Message, TransportError>;
}

/// Send half of a post-handshake session. Owned by the session's writer task,
/// which is the only code that ever awaits it.
#[async_trait]
pub trait TransportTx: Send {
    /// NOT cancel-safe (see [`Transport`]).
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError>;
    /// FIN the send direction so the peer reads a clean end of stream, then
    /// close the connection. Best-effort; idempotent.
    async fn close(&mut self) -> Result<(), TransportError>;
}

/// A transport that can be split into independently driven halves once the
/// handshake has succeeded.
pub trait SplitTransport: Transport + Sized {
    type Rx: TransportRx + 'static;
    type Tx: TransportTx + 'static;

    /// Split into halves for the session. Lifts the handshake-phase frame
    /// cap. `rx_progress` is touched on every byte (or message) received and
    /// `tx_progress` on every byte (or message) sent, so liveness is judged
    /// on progress, not on whole frames: a slow link moving a large frame is
    /// alive, a wedged peer is not.
    fn split(self, rx_progress: Progress, tx_progress: Progress) -> (Self::Rx, Self::Tx);
}

/// A shared "last time bytes moved" clock for one direction of a session.
///
/// Cheap to clone (one `Arc`); written by the I/O half, read by the session
/// coordinator. Uses `tokio::time::Instant`, so tests can drive it with a
/// paused clock.
#[derive(Clone, Debug)]
pub struct Progress {
    base: tokio::time::Instant,
    /// Milliseconds after `base` of the last touch.
    last_ms: Arc<AtomicU64>,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress {
    /// A clock that counts as touched "now".
    pub fn new() -> Self {
        Self {
            base: tokio::time::Instant::now(),
            last_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Record that bytes just moved.
    pub fn touch(&self) {
        let now = self.base.elapsed().as_millis() as u64;
        self.last_ms.fetch_max(now, Ordering::Relaxed);
    }

    /// How long since bytes last moved (or since creation).
    pub fn idle_for(&self) -> Duration {
        let now = self.base.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.last_ms.load(Ordering::Relaxed)))
    }
}

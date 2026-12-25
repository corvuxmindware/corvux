//! Simulated network link for sync simulation tests (test-only).
//!
//! A [`sim_link`] is a byte-stream connection between two peers that runs the
//! REAL framing (`FrameReader` / `write_frame`) and encryption above it, but
//! misbehaves the way real networks do, driven by a seeded RNG:
//!
//! - **Split frames:** every read and write moves a random 1..=`max_chunk`
//!   bytes, so frames arrive in arbitrary pieces (the 2026-12-12 desync).
//! - **Delays:** reads randomly pause for up to `max_delay`.
//! - **Back-pressure:** each direction holds at most `window` unread bytes;
//!   a writer blocks until the other side reads (QUIC flow control; the
//!   both-sides-bulk-send deadlock).
//! - **Cuts:** [`LinkCut::cut`] breaks the link at once, mid-frame if a frame
//!   is in flight; both sides' pending reads and writes fail.
//!
//! See `engine::sim_tests` for the harness that drives whole engines over it.
#![cfg(test)]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, ReadHalf, WriteHalf};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::frame::{write_frame, FrameReader, ProgressWrite, PROTOCOL_VERSION};
use super::{Progress, SplitTransport, Transport, TransportRx, TransportTx};
use crate::sync::error::TransportError;
use crate::sync::protocol::{self, Message};

/// How badly a link behaves.
#[derive(Clone, Copy, Debug)]
pub struct LinkConfig {
    /// Unread bytes each direction may hold before the writer blocks.
    pub window: usize,
    /// Largest piece a single read or write moves.
    pub max_chunk: usize,
    /// Chance (0..=1) that a read pauses first.
    pub delay_chance: f64,
    /// Longest pause.
    pub max_delay: Duration,
}

impl LinkConfig {
    /// A well-behaved link (still split into pieces, no delays).
    pub fn calm() -> Self {
        Self {
            window: 256 * 1024,
            max_chunk: 64 * 1024,
            delay_chance: 0.0,
            max_delay: Duration::ZERO,
        }
    }

    /// A slow, choppy link with a small buffer.
    pub fn rough() -> Self {
        Self {
            window: 8 * 1024,
            max_chunk: 700,
            delay_chance: 0.05,
            max_delay: Duration::from_millis(4),
        }
    }
}

/// Breaks a link from outside (both directions at once).
#[derive(Clone, Debug, Default)]
pub struct LinkCut(CancellationToken);

impl LinkCut {
    pub fn cut(&self) {
        self.0.cancel();
    }
}

/// Build a link. Returns the dialer's end, the listener's end and the cut
/// switch. `seed` makes the chaos reproducible (scheduling still varies).
pub fn sim_link(cfg: LinkConfig, seed: u64) -> (SimTransport, SimTransport, LinkCut) {
    let (a, b) = tokio::io::duplex(cfg.window);
    let cut = LinkCut::default();
    let (a_r, a_w) = tokio::io::split(a);
    let (b_r, b_w) = tokio::io::split(b);
    let end = |r, w, salt: u64| SimTransport {
        rx: ChaosRead::new(r, cfg, seed.wrapping_mul(31).wrapping_add(salt), &cut),
        tx: ChaosWrite::new(w, cfg, seed.wrapping_mul(37).wrapping_add(salt), &cut),
        frames: FrameReader::for_handshake(),
    };
    (end(a_r, a_w, 1), end(b_r, b_w, 2), cut)
}

struct ChaosRead {
    inner: ReadHalf<DuplexStream>,
    cfg: LinkConfig,
    rng: StdRng,
    cut: Pin<Box<WaitForCancellationFutureOwned>>,
    delay: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl ChaosRead {
    fn new(inner: ReadHalf<DuplexStream>, cfg: LinkConfig, seed: u64, cut: &LinkCut) -> Self {
        Self {
            inner,
            cfg,
            rng: StdRng::seed_from_u64(seed),
            cut: Box::pin(cut.0.clone().cancelled_owned()),
            delay: None,
        }
    }
}

fn link_down() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionReset, "simulated link cut")
}

impl AsyncRead for ChaosRead {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.cut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(link_down()));
        }
        if let Some(delay) = this.delay.as_mut() {
            if delay.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.delay = None;
        } else if this.cfg.delay_chance > 0.0 && this.rng.gen_bool(this.cfg.delay_chance) {
            let max = this.cfg.max_delay.as_micros().max(1) as u64;
            let pause = Duration::from_micros(this.rng.gen_range(1..=max));
            let mut sleep = Box::pin(tokio::time::sleep(pause));
            if sleep.as_mut().poll(cx).is_pending() {
                this.delay = Some(sleep);
                return Poll::Pending;
            }
        }
        let want = this
            .rng
            .gen_range(1..=this.cfg.max_chunk.max(1))
            .min(buf.remaining());
        if want == 0 {
            return Poll::Ready(Ok(()));
        }
        // Read into a bounded scratch buffer so at most `want` bytes move.
        // Nothing is consumed from the pipe unless this poll completes.
        let mut scratch = vec![0u8; want];
        let mut limited = ReadBuf::new(&mut scratch);
        match Pin::new(&mut this.inner).poll_read(cx, &mut limited) {
            Poll::Ready(Ok(())) => {
                if limited.filled().is_empty() && this.cut.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(link_down()));
                }
                buf.put_slice(limited.filled());
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

struct ChaosWrite {
    inner: WriteHalf<DuplexStream>,
    cfg: LinkConfig,
    rng: StdRng,
    cut: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl ChaosWrite {
    fn new(inner: WriteHalf<DuplexStream>, cfg: LinkConfig, seed: u64, cut: &LinkCut) -> Self {
        Self {
            inner,
            cfg,
            rng: StdRng::seed_from_u64(seed),
            cut: Box::pin(cut.0.clone().cancelled_owned()),
        }
    }
}

impl AsyncWrite for ChaosWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.cut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(link_down()));
        }
        let max = self.cfg.max_chunk.max(1);
        let n = self.rng.gen_range(1..=max).min(buf.len()).max(1);
        Pin::new(&mut self.inner).poll_write(cx, &buf[..n.min(buf.len())])
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.cut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(link_down()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// One end of a simulated link, used whole during the handshake.
pub struct SimTransport {
    rx: ChaosRead,
    tx: ChaosWrite,
    frames: FrameReader,
}

fn decode_frame(ver: u16, bytes: &[u8]) -> Result<Message, TransportError> {
    if ver != PROTOCOL_VERSION {
        return Err(TransportError::UnsupportedProtocolVersion {
            expected: PROTOCOL_VERSION,
            found: ver,
        });
    }
    protocol::decode(bytes).map_err(|e| TransportError::Iroh(format!("decode: {e}")))
}

async fn send_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<(), TransportError> {
    let bytes = protocol::encode(msg).map_err(|e| TransportError::Iroh(format!("encode: {e}")))?;
    write_frame(w, PROTOCOL_VERSION, &bytes).await
}

#[async_trait]
impl Transport for SimTransport {
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        send_frame(&mut self.tx, msg).await
    }

    async fn recv(&mut self) -> Result<Message, TransportError> {
        let (ver, bytes) = self.frames.read_frame(&mut self.rx).await?;
        decode_frame(ver, &bytes)
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        use tokio::io::AsyncWriteExt;
        self.tx.shutdown().await.ok();
        Ok(())
    }
}

pub struct SimRx {
    rx: ChaosRead,
    frames: FrameReader,
}

pub struct SimTx {
    tx: ProgressWrite<ChaosWrite>,
}

impl SplitTransport for SimTransport {
    type Rx = SimRx;
    type Tx = SimTx;

    fn split(self, rx_progress: Progress, tx_progress: Progress) -> (SimRx, SimTx) {
        let mut frames = self.frames;
        frames.lift_handshake_cap();
        frames.set_progress(rx_progress);
        (
            SimRx {
                rx: self.rx,
                frames,
            },
            SimTx {
                tx: ProgressWrite::new(self.tx, tx_progress),
            },
        )
    }
}

#[async_trait]
impl TransportRx for SimRx {
    async fn recv(&mut self) -> Result<Message, TransportError> {
        let (ver, bytes) = self.frames.read_frame(&mut self.rx).await?;
        decode_frame(ver, &bytes)
    }
}

#[async_trait]
impl TransportTx for SimTx {
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        send_frame(&mut self.tx, msg).await
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        use tokio::io::AsyncWriteExt;
        self.tx.shutdown().await.ok();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::protocol::NotePath;

    #[tokio::test]
    async fn frames_survive_a_rough_link_in_both_directions() {
        let (a, b, _cut) = sim_link(LinkConfig::rough(), 7);
        let (mut a_rx, mut a_tx) = a.split(Progress::new(), Progress::new());
        let (mut b_rx, mut b_tx) = b.split(Progress::new(), Progress::new());
        let msg = |i: usize| Message::SyncMessage {
            path: NotePath(format!("n{i}.md")),
            bytes: vec![i as u8; 3000 + i],
        };
        let send_a = tokio::spawn(async move {
            for i in 0..50 {
                a_tx.send(&msg(i)).await.unwrap();
            }
            a_tx
        });
        let send_b = tokio::spawn(async move {
            for i in 0..50 {
                b_tx.send(&msg(i)).await.unwrap();
            }
            b_tx
        });
        for i in 0..50 {
            for rx in [&mut a_rx, &mut b_rx] {
                match rx.recv().await.unwrap() {
                    Message::SyncMessage { path, bytes } => {
                        assert_eq!(path.0, format!("n{i}.md"));
                        assert_eq!(bytes.len(), 3000 + i);
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
        send_a.await.unwrap();
        send_b.await.unwrap();
    }

    #[tokio::test]
    async fn a_cut_fails_a_blocked_writer_and_a_waiting_reader() {
        let (a, _b, cut) = sim_link(LinkConfig::rough(), 3);
        let (mut a_rx, mut a_tx) = a.split(Progress::new(), Progress::new());
        // Nobody reads b: the writer fills the window and blocks.
        let writer = tokio::spawn(async move {
            loop {
                let big = Message::SyncMessage {
                    path: NotePath("x.md".into()),
                    bytes: vec![0; 4096],
                };
                if a_tx.send(&big).await.is_err() {
                    return;
                }
            }
        });
        let reader = tokio::spawn(async move { a_rx.recv().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cut.cut();
        tokio::time::timeout(Duration::from_secs(2), writer)
            .await
            .expect("the cut must unblock the writer")
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .expect("the cut must wake the reader")
            .unwrap();
        assert!(got.is_err());
    }
}

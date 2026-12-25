//! Length-prefixed framing with an explicit protocol version.
//!
//! Wire format per frame:
//!
//! ```text
//!   offset  size  field
//!   0       4     payload_length (u32, big-endian; does NOT include these 4 bytes)
//!   4       2     protocol_version (u16, big-endian)
//!   6       N     postcard-encoded `Message`
//! ```
//!
//! The `payload_length` covers `protocol_version + postcard bytes`.
//!
//! # Cancel safety (reading)
//!
//! Frames are read with [`FrameReader`], which keeps a partly read frame in
//! its own fields and only ever awaits the single, cancel-safe
//! `AsyncReadExt::read`. Dropping a `FrameReader::read_frame` future (for
//! example because another `tokio::select!` branch won) loses no bytes: the
//! next call resumes the same frame. Do NOT read frames with `read_exact` /
//! `read_u32` / `read_u16`: those keep the half-read bytes inside the future,
//! so a cancelled read desyncs the stream for good. That is the 2026-12-12
//! field bug: the peer loop raced `recv` against a 50 ms timer, and the next
//! read took ciphertext for a length (`frame exceeds max size (2799330047
//! bytes)`). `tests/sync_invariants.rs` keeps those helpers off the sync
//! surface.
//!
//! [`write_frame`] is NOT cancel-safe: a dropped send can leave half a frame
//! on the wire. No caller may race a send and then keep using the stream.
//!
//! # Why version per frame
//!
//! The cheaper alternative is "version once at handshake". But putting it on
//! every frame means a mid-stream protocol upgrade (e.g. after a resumed
//! TLS session) is an unambiguous decode decision, not a guess at what the
//! peer remembers sending. The 2-byte-per-frame overhead is negligible next
//! to Automerge change payloads.
//!
//! # Bounds
//!
//! `MAX_FRAME_BYTES = 16 MiB`. Any single frame larger than this is treated
//! as a malicious or buggy peer and tears down the connection. A 16 MiB cap
//! is generous for Automerge change batches (typical note: few hundred
//! bytes; worst case: dozens of KB); lifting it later is a protocol-version
//! bump, not a silent config change.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::Progress;
use crate::sync::error::TransportError;

/// Wire-protocol version.
///
/// - **v1 → v2**: introduced the app-layer `EncryptedEnvelope`.
/// - **v2 → v3** (AUDIT-015): `Hello` now carries a 16-byte `vault_id` and
///   the server may reject with `PairingFailure::RoostMismatch` if it had
///   previously paired with this peer under a different roost id. Two
///   roosts that happen to share a `roost_name` ("MyBrain") but otherwise
///   contain different content can no longer pair-and-weld their CRDT
///   histories together silently.
/// - **v3 → v4**: attachment blob sync — `RequestBlob` / `Blob` /
///   `BlobUnavailable`. Exact-version-match handshake (no negotiation) means
///   any peer that pairs is guaranteed to speak blobs; no per-peer gating.
///   Blobs are reactive request/response, live-P2P-only, never queued.
///
/// Existing paired devices must update both ends; the auto-reconnect path
/// will surface "unsupported version" until they do.
pub const PROTOCOL_VERSION: u16 = 6;

/// 16 MiB — hard cap on a single frame. See module docs.
pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Cap on inbound frames before the pairing handshake has succeeded (A3,
/// audit 2026-12-12). The largest legitimate handshake frame is a `Hello`
/// with four strings of at most `MAX_HANDSHAKE_STRING_BYTES` (4 KiB) each,
/// about 17 KiB, so 64 KiB leaves ample room while an unauthenticated
/// dialer can no longer make us allocate 16 MiB per connection.
pub const HANDSHAKE_MAX_FRAME_BYTES: u32 = 64 * 1024;

/// Write one frame to the stream. `payload` must already be postcard-encoded.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    mut w: W,
    version: u16,
    payload: &[u8],
) -> Result<(), TransportError> {
    // payload_length = 2 (version) + payload.len()
    let total = 2u64 + payload.len() as u64;
    if total > MAX_FRAME_BYTES as u64 {
        return Err(TransportError::FrameTooLarge(total as u32));
    }
    w.write_u32(total as u32).await?;
    w.write_u16(version).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}

/// Bytes in the length prefix.
const LEN_BYTES: usize = 4;
/// Bytes in the full header: length prefix + protocol version.
const HEADER_BYTES: usize = LEN_BYTES + 2;

/// Cancel-safe frame reader: one per stream, kept for the stream's life.
///
/// The partly read frame (header bytes, body buffer, fill counts) lives in
/// this struct, not in the `read_frame` future, so dropping that future
/// mid-frame loses nothing and the next call carries on where it stopped.
/// See the module docs for why this matters.
pub struct FrameReader {
    /// Largest frame this reader accepts: [`HANDSHAKE_MAX_FRAME_BYTES`] until
    /// the handshake succeeds, then [`MAX_FRAME_BYTES`].
    max_len: u32,
    /// Touched after every read that returned bytes (session liveness).
    progress: Option<Progress>,
    header: [u8; HEADER_BYTES],
    header_filled: usize,
    /// Allocated once per frame, at the validated length, after the bounds
    /// checks (SYN-I6). Zeroized on drop.
    payload: Option<zeroize::Zeroizing<Vec<u8>>>,
    payload_filled: usize,
    /// Set by any error. The stream position is unknown after an error, so
    /// reading on would resync at a random offset — the very bug this type
    /// exists to prevent. Every later call fails instead.
    poisoned: bool,
    /// Test-only: body buffers allocated over this reader's life.
    #[cfg(test)]
    allocations: usize,
}

impl Default for FrameReader {
    /// A reader that accepts frames up to [`MAX_FRAME_BYTES`].
    fn default() -> Self {
        Self::with_max_len(MAX_FRAME_BYTES)
    }
}

impl FrameReader {
    /// A reader for a fresh, not-yet-authenticated connection: frames above
    /// [`HANDSHAKE_MAX_FRAME_BYTES`] are rejected until
    /// [`Self::lift_handshake_cap`].
    pub fn for_handshake() -> Self {
        Self::with_max_len(HANDSHAKE_MAX_FRAME_BYTES)
    }

    fn with_max_len(max_len: u32) -> Self {
        Self {
            max_len: max_len.min(MAX_FRAME_BYTES),
            progress: None,
            header: [0; HEADER_BYTES],
            header_filled: 0,
            payload: None,
            payload_filled: 0,
            poisoned: false,
            #[cfg(test)]
            allocations: 0,
        }
    }

    /// The handshake succeeded: accept full-size session frames from now on.
    /// Never call this before the PIN proof has been verified.
    pub fn lift_handshake_cap(&mut self) {
        self.max_len = MAX_FRAME_BYTES;
    }

    /// Touch `progress` whenever bytes arrive.
    pub fn set_progress(&mut self, progress: Progress) {
        self.progress = Some(progress);
    }

    /// Read one frame from the stream. Returns `(version, payload_bytes)`.
    /// Guarantees payload.len() <= MAX_FRAME_BYTES - 2.
    ///
    /// Cancel-safe: if this future is dropped before it completes, no bytes
    /// are lost — call it again on the same stream to finish the frame.
    /// After an error the reader is poisoned: drop the stream.
    pub async fn read_frame<R: AsyncRead + Unpin>(
        &mut self,
        mut r: R,
    ) -> Result<(u16, zeroize::Zeroizing<Vec<u8>>), TransportError> {
        if self.poisoned {
            return Err(TransportError::MalformedFrame);
        }
        let result = self.read_frame_inner(&mut r).await;
        if result.is_err() {
            // The stream is unusable after an error; drop any partial frame.
            self.reset();
            self.poisoned = true;
        }
        result
    }

    /// Test-only: true while a frame is partly read.
    #[cfg(test)]
    pub(crate) fn is_mid_frame(&self) -> bool {
        self.header_filled > 0
    }

    async fn read_frame_inner<R: AsyncRead + Unpin>(
        &mut self,
        r: &mut R,
    ) -> Result<(u16, zeroize::Zeroizing<Vec<u8>>), TransportError> {
        // 1. Length prefix. Checked before anything else is read or allocated.
        while self.header_filled < LEN_BYTES {
            let n = read_some(r, &mut self.header[self.header_filled..LEN_BYTES])
                .await
                .map_err(|e| {
                    // A clean EOF surfaces as `Closed` so the engine can tell
                    // "peer left" from a real I/O failure.
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        TransportError::Closed
                    } else {
                        TransportError::Io(e)
                    }
                })?;
            if n == 0 {
                return Err(TransportError::Closed);
            }
            self.header_filled += n;
            self.touch();
        }
        let len = u32::from_be_bytes([
            self.header[0],
            self.header[1],
            self.header[2],
            self.header[3],
        ]);
        if len < 2 {
            // Below header minimum — can't even encode a version.
            return Err(TransportError::MalformedFrame);
        }
        if len > self.max_len {
            return Err(TransportError::FrameTooLarge(len));
        }

        // 2. Protocol version.
        while self.header_filled < HEADER_BYTES {
            let n = read_some(r, &mut self.header[self.header_filled..HEADER_BYTES]).await?;
            if n == 0 {
                return Err(unexpected_eof());
            }
            self.header_filled += n;
            self.touch();
        }
        let version = u16::from_be_bytes([self.header[4], self.header[5]]);

        // 3. Body, read into a buffer that outlives this future.
        let payload_len = (len - 2) as usize;
        if self.payload.is_none() {
            self.payload = Some(zeroize::Zeroizing::new(vec![0u8; payload_len]));
            #[cfg(test)]
            {
                self.allocations += 1;
            }
        }
        let payload = self
            .payload
            .as_mut()
            .ok_or(TransportError::MalformedFrame)?;
        // A resumed call must find the buffer it allocated for this header.
        debug_assert_eq!(payload.len(), payload_len);
        while self.payload_filled < payload_len {
            let n = read_some(r, &mut payload[self.payload_filled..]).await?;
            if n == 0 {
                return Err(unexpected_eof());
            }
            self.payload_filled += n;
            if let Some(p) = &self.progress {
                p.touch();
            }
        }
        let payload = self.payload.take().ok_or(TransportError::MalformedFrame)?;
        self.reset();
        Ok((version, payload))
    }

    fn touch(&self) {
        if let Some(p) = &self.progress {
            p.touch();
        }
    }

    /// Clear the per-frame state (not `poisoned`, not the test counter).
    fn reset(&mut self) {
        self.header = [0; HEADER_BYTES];
        self.header_filled = 0;
        self.payload = None;
        self.payload_filled = 0;
    }
}

/// One cancel-safe `read` (no bytes are consumed unless it completes).
/// `Ok(0)` means EOF. Retries `Interrupted`, as `read_exact` used to.
async fn read_some<R: AsyncRead + Unpin>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match r.read(buf).await {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn unexpected_eof() -> TransportError {
    TransportError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
}

/// Write adapter that touches a [`Progress`] clock whenever the inner stream
/// accepts bytes. On QUIC a write only completes when the peer has granted
/// flow-control credit, i.e. when the peer app is reading, so this measures
/// real send progress (a wedged peer stops it; a slow link only slows it).
pub struct ProgressWrite<W> {
    inner: W,
    progress: Progress,
}

impl<W> ProgressWrite<W> {
    pub fn new(inner: W, progress: Progress) -> Self {
        Self { inner, progress }
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ProgressWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 {
                self.progress.touch();
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn roundtrip_small_frame() {
        let (a, b) = duplex(1024);
        let (mut a_r, a_w) = tokio::io::split(a);
        let (_b_r, mut b_w) = tokio::io::split(b);

        tokio::spawn(async move {
            write_frame(&mut b_w, PROTOCOL_VERSION, b"hello")
                .await
                .unwrap();
        });

        let (ver, payload) = FrameReader::default().read_frame(&mut a_r).await.unwrap();
        assert_eq!(ver, PROTOCOL_VERSION);
        assert_eq!(payload.as_slice(), b"hello");
        drop(a_w);
    }

    #[tokio::test]
    async fn read_rejects_oversize_header() {
        let (a, b) = duplex(64);
        let (mut a_r, _a_w) = tokio::io::split(a);
        let (_b_r, mut b_w) = tokio::io::split(b);

        tokio::spawn(async move {
            // Claim a ridiculously large frame. Reader must bail before
            // allocating or reading the body.
            b_w.write_u32(MAX_FRAME_BYTES + 1).await.unwrap();
            b_w.write_u16(PROTOCOL_VERSION).await.unwrap();
            // Intentionally no body — reader should never get here.
        });

        let err = FrameReader::default()
            .read_frame(&mut a_r)
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::FrameTooLarge(_)));
    }

    #[tokio::test]
    async fn read_rejects_malformed_too_short() {
        let (a, b) = duplex(64);
        let (mut a_r, _a_w) = tokio::io::split(a);
        let (_b_r, mut b_w) = tokio::io::split(b);

        tokio::spawn(async move {
            b_w.write_u32(1).await.unwrap(); // can't fit a version
            b_w.write_u8(0).await.unwrap();
        });

        let err = FrameReader::default()
            .read_frame(&mut a_r)
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::MalformedFrame));
    }

    #[tokio::test]
    async fn read_detects_clean_close() {
        let (a, b) = duplex(64);
        let (mut a_r, _a_w) = tokio::io::split(a);
        drop(b); // peer closes before sending anything

        let err = FrameReader::default()
            .read_frame(&mut a_r)
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Closed));
    }

    /// Same error kinds as the old `read_exact` reader: a peer that hangs up
    /// partway through a frame body is an I/O error (truncation), not a clean
    /// `Closed`.
    #[tokio::test]
    async fn eof_mid_body_is_an_io_error() {
        let (a, b) = duplex(64);
        let (mut a_r, _a_w) = tokio::io::split(a);
        let (b_r, mut b_w) = tokio::io::split(b);
        b_w.write_u32(10).await.unwrap(); // version + 8-byte body promised
        b_w.write_u16(PROTOCOL_VERSION).await.unwrap();
        b_w.write_all(b"abc").await.unwrap(); // only 3 of 8 body bytes
        b_w.flush().await.unwrap();
        b_w.shutdown().await.unwrap(); // peer hangs up mid-body
        drop((b_r, b_w));

        let err = FrameReader::default()
            .read_frame(&mut a_r)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, TransportError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof),
            "got {err:?}"
        );
    }

    /// The size check still runs before any body allocation when the header
    /// itself arrives in pieces across cancelled reads.
    #[tokio::test(start_paused = true)]
    async fn oversize_header_rejected_when_split_across_cancelled_reads() {
        use std::time::Duration;

        let (a, b) = duplex(64);
        let (mut a_r, _a_w) = tokio::io::split(a);
        let (_b_r, mut b_w) = tokio::io::split(b);
        let header = (MAX_FRAME_BYTES + 1).to_be_bytes();
        tokio::spawn(async move {
            for byte in header {
                b_w.write_all(&[byte]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
            // No version, no body: the reader must not wait for them.
            std::future::pending::<()>().await;
        });

        let mut reader = FrameReader::default();
        let mut timer = tokio::time::interval(Duration::from_millis(1));
        let mut mid_frame_cancels = 0u32;
        // Paused clock: a reader that waits for bytes that never come fails
        // this timeout instead of hanging the test.
        let err = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    r = reader.read_frame(&mut a_r) => break r.unwrap_err(),
                    _ = timer.tick() => {
                        if reader.is_mid_frame() {
                            mid_frame_cancels += 1;
                        }
                    }
                }
            }
        })
        .await
        .expect("an oversized length must be rejected without waiting for more bytes");
        assert!(matches!(err, TransportError::FrameTooLarge(n) if n == MAX_FRAME_BYTES + 1));
        assert!(
            mid_frame_cancels > 0,
            "the header must have been cancelled mid-read"
        );
        assert_eq!(reader.allocations, 0, "no body buffer may be allocated");
        // Poisoned: a later call must not resync at a random offset.
        assert!(matches!(
            reader.read_frame(&mut a_r).await,
            Err(TransportError::MalformedFrame)
        ));
    }

    /// Regression (2026-12-12 field report, iPhone <-> Windows on 0.2.8): the
    /// peer loop races `recv` against timers in `tokio::select!`. When a timer
    /// won while a frame was half read, the half-read bytes were dropped with
    /// the future, the next read started mid-frame, and ciphertext was read as
    /// a length prefix (`frame exceeds max size (2799330047 bytes)`). Here the
    /// frames arrive in small pieces and a fast timer keeps cancelling the
    /// read between pieces; every frame must still come out intact.
    #[tokio::test(start_paused = true)]
    async fn frame_survives_cancellation_mid_frame() {
        use std::time::Duration;

        let (a, b) = duplex(64 * 1024);
        let (mut a_r, _a_w) = tokio::io::split(a);
        let (_b_r, mut b_w) = tokio::io::split(b);

        let frames: Vec<Vec<u8>> = (0..20u8)
            .map(|i| vec![i; 1000 + usize::from(i) * 37])
            .collect();
        let mut wire = Vec::new();
        for f in &frames {
            wire.extend_from_slice(&((f.len() + 2) as u32).to_be_bytes());
            wire.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
            wire.extend_from_slice(f);
        }
        // 97-byte pieces: every frame header and body is split across many
        // pieces, so the reader is mid-frame at almost every pause.
        let writer = tokio::spawn(async move {
            for piece in wire.chunks(97) {
                b_w.write_all(piece).await.unwrap();
                b_w.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
            b_w
        });

        let mut reader = FrameReader::default();
        let mut timer = tokio::time::interval(Duration::from_millis(1));
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut mid_frame_cancels = 0u32;
        // Paused clock: a reader stalled on a garbage length (one way the old
        // reader failed) trips this timeout instead of hanging the test.
        tokio::time::timeout(Duration::from_secs(60), async {
            while got.len() < frames.len() {
                tokio::select! {
                    r = reader.read_frame(&mut a_r) => {
                        let (ver, payload) = r.expect("a cancelled read must not corrupt the stream");
                        assert_eq!(ver, PROTOCOL_VERSION);
                        got.push(payload.to_vec());
                    }
                    _ = timer.tick() => {
                        if reader.is_mid_frame() {
                            mid_frame_cancels += 1;
                        }
                    }
                }
            }
        })
        .await
        .expect("every frame must arrive; a stall means the stream desynced");
        assert_eq!(got, frames);
        assert!(
            mid_frame_cancels > 100,
            "the timer must have interrupted reads mid-frame (got {mid_frame_cancels})"
        );
        assert_eq!(
            reader.allocations,
            frames.len(),
            "exactly one body buffer per frame, however often the read is resumed"
        );
        drop(writer.await.unwrap());
    }

    #[tokio::test]
    async fn write_rejects_oversize_payload() {
        let (_a, b) = duplex(64);
        let (_b_r, mut b_w) = tokio::io::split(b);

        let big = vec![0u8; MAX_FRAME_BYTES as usize]; // header adds 2 → over
        let err = write_frame(&mut b_w, PROTOCOL_VERSION, &big)
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::FrameTooLarge(_)));
    }
}

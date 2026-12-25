// peer_node_id retained for diagnostics + future routing
#![allow(dead_code)]

//! Iroh QUIC transport implementing the [`Transport`] trait.
//!
//! Replaces the TCP+TLS path for cross-network sync. Iroh handles three
//! things the legacy `tcp_tls` path could not:
//!
//! - **LAN discovery** — built-in mDNS-style discovery for same-Wi-Fi peers.
//! - **NAT hole-punching** — when peers are on different networks, Iroh
//!   probes for direct UDP paths via STUN-like negotiation.
//! - **Relay fallback** — when hole-punching fails (~20% of NATs), traffic
//!   transparently falls back to a relay. Beta uses Number0's public
//!   relays (default); production swaps to self-hosted EC2 relays via
//!   [`iroh::RelayMode::Custom`].
//!
//! # Identity reuse
//!
//! Iroh's `NodeId` is an Ed25519 public key — exactly the same primitive
//! the rest of Corvux uses for [`DeviceId`]. We seed Iroh's `SecretKey`
//! from the existing [`Identity`] keypair, so there's only one identity
//! to persist and one keypair to protect. `DeviceId` and `NodeId` are
//! mathematically derivable from each other; users see one canonical
//! identity per device.
//!
//! # Authentication
//!
//! Iroh's QUIC handshake authenticates the remote `NodeId` via the
//! Ed25519 signature embedded in the TLS 1.3 cert. Spoofing the NodeId
//! requires the private key. The TOFU-cert-pinning we did with
//! `tcp_tls.rs` becomes redundant: the user pairs against a NodeId
//! (32-byte public key) which IS the identity. We still run the
//! HMAC-PIN proof inside the connection as defence-in-depth and to
//! prove the human-on-the-other-end intent.
//!
//! # Framing
//!
//! Re-uses [`super::frame::write_frame`] / [`FrameReader`] verbatim. Iroh
//! `SendStream` / `RecvStream` implement `tokio::io::AsyncWrite` /
//! `AsyncRead`, so the existing length-prefixed framing works without
//! modification. The `FrameReader` lives in the transport, so `recv` stays
//! cancel-safe (see `super::Transport`).

use async_trait::async_trait;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr as NodeAddr, EndpointId as NodeId, RelayMode, SecretKey};
use tokio::io::AsyncWriteExt;
use zeroize::Zeroize;

use crate::sync::error::TransportError;
use crate::sync::identity::{DeviceId, Identity};
use crate::sync::protocol::{self, Message};

use super::frame::{write_frame, FrameReader, ProgressWrite, PROTOCOL_VERSION};
use super::{Progress, SplitTransport, Transport, TransportRx, TransportTx};

/// ALPN advertised on Iroh QUIC connections.
///
/// Tied to the wire-protocol generation, NOT the per-frame protocol version.
/// Bumping the ALPN forces an immediate hard cut-over (peers with the old
/// ALPN can't connect at all). Per-frame `PROTOCOL_VERSION` handles
/// finer-grained backwards-compatible upgrades inside an established
/// session — use that path unless the wire grammar itself changes.
pub const SYNC_ALPN: &[u8] = b"corvux/sync/1";

/// Incoming bidirectional streams a peer may have open at once. The sync
/// protocol uses one per connection; one spare covers a reconnect race.
const MAX_INCOMING_BIDI_STREAMS: u32 = 2;

/// Unread bytes a peer may have in flight across the whole connection.
/// Above our one stream's 1.25 MB window, so it never throttles sync.
const CONNECTION_RECEIVE_WINDOW: u32 = 4 * 1024 * 1024;

/// Build an Iroh `SecretKey` seeded from our existing Ed25519 device key.
///
/// The returned `SecretKey` and our `Identity` produce the same NodeId /
/// DeviceId pair — there's only one keypair on disk. The local `bytes`
/// buffer is zeroed before returning so secret material doesn't outlive
/// the call frame on the stack.
fn iroh_secret_from_identity(id: &Identity) -> SecretKey {
    let mut bytes = id.signing_key_bytes();
    let secret = SecretKey::from_bytes(&bytes);
    bytes.zeroize();
    secret
}

/// Convert an Iroh `NodeId` to our internal `DeviceId`.
///
/// `NodeId` is the raw Ed25519 verifying key; `DeviceId` is the first
/// 16 bytes of `SHA256(verifying_key)`. Same input, fully deterministic
/// — every device gets the same DeviceId regardless of which side of
/// the connection observes it.
pub fn device_id_from_node_id(node_id: NodeId) -> Result<DeviceId, TransportError> {
    use ed25519_dalek::VerifyingKey;
    let bytes: [u8; 32] = *node_id.as_bytes();
    let vk = VerifyingKey::from_bytes(&bytes)
        .map_err(|e| TransportError::Iroh(format!("invalid NodeId pubkey: {e}")))?;
    Ok(DeviceId::from_pubkey(&vk))
}

/// AUDIT-081: enforce that a peer's self-asserted handshake `device_id`
/// matches the DeviceId derived from the iroh `NodeId` that QUIC
/// authenticated.
///
/// The pairing handshake proves the peer knows the PIN and yields a shared
/// session secret, but the `device_id` carried in the Hello is an
/// *unauthenticated label* — nothing in the handshake binds it to a key. On
/// iroh, QUIC independently authenticates the peer's `NodeId` (its Ed25519
/// key), and `DeviceId` is a deterministic digest of that same key. So a
/// peer who knows the PIN could otherwise connect with its real NodeId yet
/// claim *someone else's* device_id, and we would persist its NodeId and
/// per-pair queue key under that spoofed identity — corrupting routing and
/// welding unrelated CRDT history together.
///
/// Returns the authenticated DeviceId on success so callers can use it
/// directly; `Err` means the peer is claiming an identity it has not proven
/// possession of.
pub fn verify_node_device_binding(
    claimed: DeviceId,
    node_id: NodeId,
) -> Result<DeviceId, TransportError> {
    let authenticated = device_id_from_node_id(node_id)?;
    if claimed != authenticated {
        return Err(TransportError::Iroh(format!(
            "device id does not match authenticated node id: handshake claimed {}, NodeId authenticates {}",
            hex::encode(claimed.0),
            hex::encode(authenticated.0),
        )));
    }
    Ok(authenticated)
}

/// One Iroh-backed message channel. Wraps a single QUIC bidirectional
/// stream over an `iroh::Endpoint` connection.
///
/// The `Connection` is held alongside the streams so the QUIC session
/// stays alive — dropping the `Connection` closes every stream on it.
pub struct IrohTransport {
    /// Held to keep the QUIC connection alive while either stream is in
    /// use. Dropped on `close()` or when the transport is dropped.
    connection: Connection,
    send: SendStream,
    recv: RecvStream,
    /// Holds a partly read frame across cancelled `recv` calls (cancel
    /// safety — see `Transport`).
    frames: FrameReader,
    peer_node_id: NodeId,
}

impl IrohTransport {
    /// NodeId of the peer on the far end of this connection. Authenticated
    /// by Iroh's QUIC handshake — the peer cannot have completed the
    /// handshake without holding the corresponding Ed25519 private key.
    pub fn peer_node_id(&self) -> NodeId {
        self.peer_node_id
    }

    /// Server-side accept: takes an inbound `Connection` and opens the
    /// single bi-stream we use as the message channel.
    ///
    /// Convention: the **dialer** opens the bi-stream; the **listener**
    /// accepts it. This mirrors the `TcpStream::accept` shape and keeps
    /// `peer::run_handshake` direction-symmetric.
    pub async fn accept(connection: Connection) -> Result<Self, TransportError> {
        // iroh 1.x: `remote_id()` returns `EndpointId` directly (no
        // Result) — guaranteed-set post-handshake. `accept_bi` below
        // would have failed on a pre-handshake connection, so by the
        // time we'd use peer_node_id the value is sound.
        let peer_node_id = connection.remote_id();
        let (send, recv) = connection
            .accept_bi()
            .await
            .map_err(|e| TransportError::Iroh(format!("accept_bi: {e}")))?;
        Ok(Self {
            connection,
            send,
            recv,
            frames: FrameReader::for_handshake(),
            peer_node_id,
        })
    }

    /// Client-side dial. Resolves the peer through Iroh's discovery /
    /// hole-punching / relay machinery and opens the bi-stream we'll
    /// use for the rest of the session.
    ///
    /// `peer` carries everything Iroh needs: the `NodeId` (identity) plus
    /// optional direct addresses + relay URL hints. For QR pairing the
    /// receiver typically only knows the NodeId; Iroh's discovery service
    /// resolves the rest.
    pub async fn connect(endpoint: &Endpoint, peer: NodeAddr) -> Result<Self, TransportError> {
        let peer_node_id = peer.id;
        let connection = endpoint
            .connect(peer, SYNC_ALPN)
            .await
            .map_err(|e| TransportError::Iroh(format!("connect: {e}")))?;
        let (send, recv) = connection
            .open_bi()
            .await
            .map_err(|e| TransportError::Iroh(format!("open_bi: {e}")))?;
        Ok(Self {
            connection,
            send,
            recv,
            frames: FrameReader::for_handshake(),
            peer_node_id,
        })
    }
}

#[async_trait]
impl Transport for IrohTransport {
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        send_frame(&mut self.send, msg).await
    }

    async fn recv(&mut self) -> Result<Message, TransportError> {
        // Cancel-safe: the only await is the FrameReader's.
        let (ver, bytes) = self.frames.read_frame(&mut self.recv).await?;
        decode_frame(ver, &bytes)
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        close_stream(&mut self.send, &self.connection).await;
        Ok(())
    }
}

/// Exact-version check, then decode. Shared by the handshake and session
/// receive paths so they can never disagree.
fn decode_frame(ver: u16, bytes: &[u8]) -> Result<Message, TransportError> {
    if ver != PROTOCOL_VERSION {
        return Err(TransportError::UnsupportedProtocolVersion {
            expected: PROTOCOL_VERSION,
            found: ver,
        });
    }
    protocol::decode(bytes).map_err(|e| TransportError::Iroh(format!("decode: {e}")))
}

async fn send_frame<W: tokio::io::AsyncWrite + Unpin>(
    w: &mut W,
    msg: &Message,
) -> Result<(), TransportError> {
    let bytes = zeroize::Zeroizing::new(
        protocol::encode(msg).map_err(|e| TransportError::Iroh(format!("encode: {e}")))?,
    );
    write_frame(w, PROTOCOL_VERSION, &bytes).await
}

/// FIN the send side cleanly so the peer's `recv()` returns EOF, not a
/// reset, then close the QUIC connection. Best-effort: if the peer already
/// hung up we're in a teardown path either way.
async fn close_stream(send: &mut SendStream, connection: &Connection) {
    send.shutdown().await.ok();
    // Give the peer a moment to acknowledge our last frames (normally the
    // `Bye`) before closing the connection — closing discards anything not
    // yet acknowledged, and the peer would then see an error, not a Bye.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), send.stopped()).await;
    // Code 0 = normal closure; reason is human-readable for packet captures.
    connection.close(0u32.into(), b"corvux: shutting down");
}

/// Receive half of a split [`IrohTransport`] (owned by the session reader).
pub struct IrohRx {
    recv: RecvStream,
    frames: FrameReader,
    /// Keeps the QUIC connection referenced for as long as we read.
    _connection: Connection,
}

/// Send half of a split [`IrohTransport`] (owned by the session writer).
pub struct IrohTx {
    send: ProgressWrite<SendStream>,
    connection: Connection,
}

impl SplitTransport for IrohTransport {
    type Rx = IrohRx;
    type Tx = IrohTx;

    fn split(self, rx_progress: Progress, tx_progress: Progress) -> (IrohRx, IrohTx) {
        let mut frames = self.frames;
        // The handshake succeeded (split is only called after it): accept
        // full-size session frames from now on.
        frames.lift_handshake_cap();
        frames.set_progress(rx_progress);
        (
            IrohRx {
                recv: self.recv,
                frames,
                _connection: self.connection.clone(),
            },
            IrohTx {
                send: ProgressWrite::new(self.send, tx_progress),
                connection: self.connection,
            },
        )
    }
}

#[async_trait]
impl TransportRx for IrohRx {
    async fn recv(&mut self) -> Result<Message, TransportError> {
        // Cancel-safe: the only await is the FrameReader's.
        let (ver, bytes) = self.frames.read_frame(&mut self.recv).await?;
        decode_frame(ver, &bytes)
    }
}

#[async_trait]
impl TransportTx for IrohTx {
    async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        send_frame(&mut self.send, msg).await
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        close_stream(self.send.get_mut(), &self.connection).await;
        Ok(())
    }
}

/// Build an Iroh [`Endpoint`] for this device.
///
/// The endpoint is the long-lived object that owns the QUIC socket and
/// the relay subscriptions; one per running `SyncEngine`. Both the
/// listener (accept loop) and outbound dials use the same endpoint.
///
/// `relay_mode` lets the engine pick between:
/// - [`RelayMode::Default`] — use Number0's public relays (beta).
/// - [`RelayMode::Custom`]  — use Corvux-operated relays (post-launch).
/// - [`RelayMode::Disabled`] — LAN-only (test fixtures, no cross-net).
///
/// `discovery_n0` is enabled unconditionally: the host publishes its
/// NodeAddr (relay URL + direct addrs) into Number0's discovery service
/// so a peer holding only a NodeId can still resolve and dial. Without
/// this, `endpoint.connect(NodeAddr::new(node_id), ...)` fails with
/// "no addressing information for NodeId" because the client has nowhere
/// to look up where the host actually lives. The pairing ticket carries
/// addrs as a fast-path; discovery is the fallback when those go stale
/// (device moved networks, IP changed, etc.).
///
/// `lan_lookup` is an additional address-lookup source fed by our own
/// mDNS browser (see `SyncEngine::feed_lan_endpoint`). Passing it to
/// `.address_lookup(..)` below is additive, not a replacement -- it
/// combines with the N0 preset's own DNS-based lookup rather than
/// overriding it, so this only adds a same-Wi-Fi fast path; internet
/// pkarr discovery via Number0 keeps working exactly as before. iroh
/// 1.0.1 has no built-in LAN/mDNS discovery of its own, which is the gap
/// this closes -- without it, a same-Wi-Fi reconnect depends entirely on
/// stale ticket addrs and the internet pkarr record, and times out when
/// either goes stale (peer IP changed, or pkarr has not republished
/// after e.g. iOS backgrounding).
pub async fn build_endpoint(
    identity: &Identity,
    relay_mode: RelayMode,
    lan_lookup: iroh::address_lookup::MemoryLookup,
) -> Result<Endpoint, TransportError> {
    let secret = iroh_secret_from_identity(identity);
    // iroh 1.x: `builder()` takes a preset that bundles discovery +
    // relay + address-lookup defaults. `N0` is the Number0 preset which
    // is the moral equivalent of the previous explicit
    // `.discovery_n0()` call — DNS-based address lookup against
    // Number0's discovery service, plus Number0's public relay map. We
    // override `relay_mode` below and add `lan_lookup` on top; the
    // preset's own discovery is preserved (address_lookup is additive).
    //
    // AUDIT-072: the discovery half publishes the device's NodeId →
    // current address (LAN + relay) into Number0's namespace. Anyone
    // with the NodeId can resolve the device's address; pairing still
    // gates whether they can actually open an authenticated session.
    // Privacy surface + tradeoffs are documented for the website
    // privacy page in `docs/iroh-and-obsidian-sync-explainer.md` §
    // "Discovery via Number0 (privacy disclosure)".
    // QUIC keepalive is DISABLED by default in iroh/quinn, and the default
    // idle timeout is 30s. With no keepalive a connection that goes briefly
    // silent (mobile radio blip, Wi-Fi→cellular handoff, NAT rebind) can
    // idle out needlessly, and a truly dead peer isn't noticed until the
    // 30s idle window elapses. A 10s keepalive holds a healthy connection
    // (and its NAT binding) open across short interruptions, while dead-peer
    // detection stays bounded to the 30s idle timeout. Keepalive must be
    // strictly less than the idle timeout of BOTH peers to be effective, so
    // 10s < 30s holds symmetrically.
    //
    // Stream limits (memory bound, audit 2026-12-12): Corvux uses exactly
    // ONE bidirectional stream per connection (the dialer opens it, the
    // listener accepts it) and no unidirectional streams. noq's defaults
    // let ANY dialer — paired or not, QUIC only proves key possession —
    // open 100 bidi + 100 uni streams with a 1.25 MB window each and an
    // unbounded connection window: ~250 MB of buffers per connection, a
    // phone-OOM. We allow 2 bidi streams (one spare), no uni streams, and
    // cap the whole connection at 4 MiB of unread data. Our one stream keeps
    // its full default 1.25 MB window, so throughput is unchanged.
    let transport_config = iroh::endpoint::QuicTransportConfig::builder()
        .keep_alive_interval(std::time::Duration::from_secs(10))
        .max_idle_timeout(Some(
            std::time::Duration::from_secs(30)
                .try_into()
                .map_err(|e| TransportError::Iroh(format!("idle timeout: {e}")))?,
        ))
        .max_concurrent_bidi_streams(iroh::endpoint::VarInt::from_u32(MAX_INCOMING_BIDI_STREAMS))
        .max_concurrent_uni_streams(iroh::endpoint::VarInt::from_u32(0))
        .receive_window(iroh::endpoint::VarInt::from_u32(CONNECTION_RECEIVE_WINDOW))
        .build();
    Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(secret)
        .alpns(vec![SYNC_ALPN.to_vec()])
        .relay_mode(relay_mode)
        .dns_resolver(super::dns_fallback::sync_dns_resolver())
        .address_lookup(lan_lookup)
        .transport_config(transport_config)
        .bind()
        .await
        .map_err(|e| TransportError::Iroh(format!("bind: {e}")))
}

// ── Pairing ticket ──────────────────────────────────────────────────
//
// What lives on the wire / inside a QR code. Wraps a NodeAddr so the
// joining device gets enough info (node_id + relay URL + LAN addrs) to
// connect immediately, without round-tripping through discovery for the
// first connect.
//
// Format: `corvux1:<base64url-no-pad>(<json>)`.
//
//   - `corvux1:` prefix gives us a clear scheme identifier so a future
//     `corvux2:` can change the inner format without a flag day.
//   - JSON payload is hand-keyed (`nid`/`a`/`r`) for compactness and to
//     decouple from `iroh::NodeAddr`'s internal serde shape, which has
//     historically broken across iroh minor versions.
//   - URL-safe base64 (no padding) keeps the result QR-friendly and
//     copy-pasteable.

/// Wire format of a pairing ticket. Decoupled from `iroh::NodeAddr`'s
/// own serde derive so we don't break tickets when iroh tweaks its
/// internal types between releases.
#[derive(serde::Serialize, serde::Deserialize)]
struct TicketWire {
    /// NodeId as 64-char lowercase hex.
    nid: String,
    /// Direct LAN/WAN addresses the host advertised, formatted as
    /// `ip:port`. Lets the joining device skip discovery on the same
    /// network. Trimmed by [`ticket_addrs`] to what another device can use,
    /// so the QR stays small enough to scan.
    #[serde(default)]
    a: Vec<String>,
    /// Relay URL (e.g. `https://...`) the host is currently homed on.
    /// `None` if the host bound with `RelayMode::Disabled`.
    #[serde(default)]
    r: Option<String>,
    /// SRX layer 3: base64url of the 32-byte one-time [`PairingSecret`] the host
    /// minted for this pairing session. Carried out of band inside the ticket
    /// (like the PIN, never on the wire); the joiner folds it into the first-pair
    /// key so ticket pairing can't be brute-forced. `None` on legacy tickets and
    /// on non-QR listeners that never minted one. `#[serde(default)]` keeps old
    /// tickets decodable and old decoders tolerant of the new field.
    #[serde(default)]
    s: Option<crate::sensitive::SecretString>,
}

/// Most IPv6 networks (/64s) a ticket carries. IPv4 is never capped: in the
/// default strict-P2P mode the ticket's address list is the ONLY way the
/// joiner finds the host on a first pair (relay off; the N0 pkarr publisher
/// only publishes relay URLs; mDNS feeds only already-paired peers), and on a
/// PC with WSL / Hyper-V / Docker / VPN adapters the real LAN address can
/// sort after a dozen virtual ones — dropping it would make pairing time out
/// with no fallback ("Copy code" carries the same list). A denser QR is
/// recoverable ("Make QR bigger", paste); a missing address is not.
const TICKET_MAX_V6_NETS: usize = 4;

/// Choose which of the host's direct addresses go into a pairing ticket.
///
/// The ticket is shown as a QR code, so its size matters: on a Windows PC on
/// an IPv6 network (e.g. Jio) the raw list held two global IPv6 addresses
/// from the same /64 (plus the relay URL when relay is on), which grew the
/// ticket from ~290 to ~450 chars and made the QR too dense for a phone to
/// scan (field report 2026-11-28). This drops only what the other device
/// cannot use or does not need, and never empties a non-empty list:
///
/// - unspecified / multicast — never dialable;
/// - loopback — only reachable from the host itself;
/// - IPv6 link-local (`fe80::/10`) — needs an interface scope that is only
///   valid on the host (`%13` means nothing on the phone);
/// - IPv4 link-local (`169.254/16`) — but ONLY when a routable IPv4 is also
///   present: on a cable or router without DHCP it is the one address that
///   works;
/// - exact duplicates;
/// - a second IPv6 address in the same /64 on the same port — on one
///   interface the stable and the temporary (privacy) address reach the same
///   socket — and IPv6 beyond [`TICKET_MAX_V6_NETS`] networks.
///
/// If filtering would leave nothing (e.g. a host with only loopback), the
/// deduplicated input is returned unchanged. A decoder accepts any list, so
/// old apps read trimmed tickets fine.
fn ticket_addrs<'a>(
    addrs: impl IntoIterator<Item = &'a std::net::SocketAddr>,
) -> Vec<std::net::SocketAddr> {
    use std::net::SocketAddr;
    let mut all: Vec<SocketAddr> = Vec::new();
    let mut v4: Vec<SocketAddr> = Vec::new();
    let mut v4_link_local: Vec<SocketAddr> = Vec::new();
    let mut v6: Vec<SocketAddr> = Vec::new();
    let mut v6_nets: Vec<(u64, u16)> = Vec::new();
    for sa in addrs {
        if all.contains(sa) {
            continue;
        }
        all.push(*sa);
        let ip = sa.ip();
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            continue;
        }
        match sa {
            SocketAddr::V4(a) if a.ip().is_link_local() => v4_link_local.push(*sa),
            SocketAddr::V4(_) => v4.push(*sa),
            SocketAddr::V6(a) => {
                if a.ip().is_unicast_link_local() {
                    continue;
                }
                // Upper 64 bits = the network prefix (/64).
                let net = ((u128::from(*a.ip()) >> 64) as u64, a.port());
                if v6_nets.contains(&net) || v6_nets.len() >= TICKET_MAX_V6_NETS {
                    continue;
                }
                v6_nets.push(net);
                v6.push(*sa);
            }
        }
    }
    if v4.is_empty() {
        v4 = v4_link_local;
    }
    let picked: Vec<SocketAddr> = v4.into_iter().chain(v6).collect();
    if !picked.is_empty() {
        return picked;
    }
    // Nothing routable (e.g. a test runner with only loopback): keep what we
    // have rather than ship a ticket with no address at all.
    all.retain(|sa| !sa.ip().is_unspecified() && !sa.ip().is_multicast());
    all
}

/// Encode a `NodeAddr` to the pairing-ticket string format, optionally carrying
/// the session's one-time [`PairingSecret`] (SRX layer 3).
pub fn encode_ticket(
    addr: &NodeAddr,
    secret: Option<&crate::sync::crypto::pairing::PairingSecret>,
) -> Result<crate::sensitive::SecretString, TransportError> {
    use base64::Engine;
    // iroh 1.x EndpointAddr fields/methods used here:
    //   .id          — EndpointId (field)
    //   .ip_addrs()  — iterator of direct SocketAddrs (trimmed by
    //     `ticket_addrs` so the QR stays scannable)
    //   .relay_urls() — iterator of relay URLs (multi-relay support).
    //     We persist only the first relay in the ticket — adequate for
    //     pairing; the receiver re-discovers others via N0 lookup.
    let wire = TicketWire {
        nid: addr.id.to_string(),
        a: ticket_addrs(addr.ip_addrs())
            .iter()
            .map(|sa| sa.to_string())
            .collect(),
        r: addr.relay_urls().next().map(|u| u.to_string()),
        s: secret.map(|sec| sec.to_b64()),
    };
    let json = zeroize::Zeroizing::new(
        serde_json::to_string(&wire)
            .map_err(|e| TransportError::Iroh(format!("ticket encode: {e}")))?,
    );
    let encoded = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes()),
    );
    Ok(format!("corvux1:{}", encoded.as_str()).into())
}

/// SRX layer 3: extract just the one-time [`PairingSecret`] from a ticket, if it
/// carries one. Kept separate from [`decode_ticket`] so the addr-decoding
/// callers stay unchanged; the joiner calls both. Returns `None` for a bare
/// NodeId, a legacy ticket without the field, or any malformed secret (which
/// then falls back to the PIN-only path).
pub fn decode_ticket_secret(s: &str) -> Option<crate::sync::crypto::pairing::PairingSecret> {
    use base64::Engine;
    let s = s.trim();
    let body = s.strip_prefix("corvux1:")?;
    let json = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body.as_bytes())
            .ok()?,
    );
    let wire: TicketWire = serde_json::from_slice(&json).ok()?;
    wire.s
        .as_deref()
        .and_then(crate::sync::crypto::pairing::PairingSecret::from_b64)
}

/// Decode a pairing-ticket string back into a `NodeAddr`. Accepts both
/// the canonical `corvux1:...` form and a bare 64-char NodeId hex (in
/// case a user pastes only the ID — we degrade gracefully and rely on
/// discovery for resolution).
pub fn decode_ticket(s: &str) -> Result<NodeAddr, TransportError> {
    use base64::Engine;
    let s = s.trim();

    // Bare NodeId fallback. Lets a user paste just the 64-char hex from
    // the host card without the ticket envelope; discovery_n0 handles
    // the lookup once they connect.
    if !s.starts_with("corvux1:") {
        if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
            let node_id: NodeId = s
                .parse()
                .map_err(|e| TransportError::Iroh(format!("bare NodeId: {e}")))?;
            return Ok(NodeAddr::new(node_id));
        }
        return Err(TransportError::Iroh(
            "invalid pairing code (expected `corvux1:...` or 64 hex NodeId)".into(),
        ));
    }

    let body = &s["corvux1:".len()..];
    let json = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body.as_bytes())
            .map_err(|e| TransportError::Iroh(format!("ticket b64: {e}")))?,
    );
    let wire: TicketWire = serde_json::from_slice(&json)
        .map_err(|e| TransportError::Iroh(format!("ticket json: {e}")))?;

    let node_id: NodeId = wire
        .nid
        .parse()
        .map_err(|e| TransportError::Iroh(format!("ticket node_id: {e}")))?;
    let mut node_addr = NodeAddr::new(node_id);

    if let Some(relay_str) = wire.r {
        let relay_url: iroh::RelayUrl = relay_str
            .parse()
            .map_err(|e| TransportError::Iroh(format!("ticket relay: {e}")))?;
        node_addr = node_addr.with_relay_url(relay_url);
    }

    // iroh 1.x: `with_ip_addr(SocketAddr)` adds one direct address at a
    // time (no bulk `with_direct_addresses` setter) -- chain it per address.
    let addrs: Vec<std::net::SocketAddr> =
        wire.a.into_iter().filter_map(|s| s.parse().ok()).collect();
    for ip in addrs {
        node_addr = node_addr.with_ip_addr(ip);
    }

    Ok(node_addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NodeId derived from a known Ed25519 keypair must yield the same
    /// DeviceId we'd derive directly via `Identity`.
    #[test]
    fn node_id_to_device_id_matches_identity_derivation() {
        use ed25519_dalek::SigningKey;
        let sk_bytes = [7u8; 32];
        let sk = SigningKey::from_bytes(&sk_bytes);
        let vk = sk.verifying_key();

        let our_device_id = DeviceId::from_pubkey(&vk);

        let iroh_secret = SecretKey::from_bytes(&sk_bytes);
        let node_id = iroh_secret.public();
        let derived = device_id_from_node_id(node_id).unwrap();

        assert_eq!(our_device_id, derived);
    }

    /// Helper: the NodeId for a fixed-seed Ed25519 key.
    fn node_id_for(seed: u8) -> NodeId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    /// SRX layer 3: a ticket carrying a pairing secret must round-trip both the
    /// NodeAddr AND the secret, so the joiner can fold the secret into the proof.
    #[test]
    fn ticket_round_trips_pairing_secret() {
        use crate::sync::crypto::pairing::PairingSecret;
        let node_id = node_id_for(5);
        let addr = NodeAddr::new(node_id);
        let secret = PairingSecret::from_bytes([0x7c; 32]);
        let ticket = encode_ticket(&addr, Some(&secret)).unwrap();

        // The addr still decodes (existing callers unaffected).
        assert_eq!(decode_ticket(&ticket).unwrap().id, node_id);
        // And the secret comes back intact.
        let got = decode_ticket_secret(&ticket).expect("secret must round-trip");
        assert_eq!(got.as_bytes(), secret.as_bytes());
    }

    /// SRX layer 3: a ticket WITHOUT a secret (legacy / non-QR listener), and a
    /// bare-NodeId paste, both yield `None` — the PIN-only fallback path.
    #[test]
    fn ticket_without_secret_yields_none() {
        let node_id = node_id_for(6);
        let ticket = encode_ticket(&NodeAddr::new(node_id), None).unwrap();
        assert!(decode_ticket_secret(&ticket).is_none());
        // A bare 64-hex NodeId paste has no envelope, so no secret.
        assert!(decode_ticket_secret(&node_id.to_string()).is_none());
    }

    fn sa(s: &str) -> std::net::SocketAddr {
        s.parse().expect("test socket addr")
    }

    /// The address set of the Windows PC from the 2026-11-28 report (Jio
    /// Wi-Fi): LAN IPv4, two global IPv6 in one /64 (stable + temporary), a
    /// link-local IPv6, and the loopback pair iroh can also see.
    fn jio_windows_addrs() -> Vec<std::net::SocketAddr> {
        vec![
            sa("192.168.29.20:52011"),
            sa("[2405:201:c027:81e9:c801:a539:dab8:b7df]:52012"),
            sa("[2405:201:c027:81e9:c7f2:4b2b:4fb5:4fa7]:52012"),
            sa("[fe80::5519:ce09:441:f800%13]:52012"),
            sa("127.0.0.1:52011"),
            sa("[::1]:52012"),
        ]
    }

    #[test]
    fn ticket_addrs_drops_unreachable_and_redundant_addresses() {
        let got = ticket_addrs(&jio_windows_addrs());
        assert_eq!(
            got,
            vec![
                sa("192.168.29.20:52011"),
                sa("[2405:201:c027:81e9:c801:a539:dab8:b7df]:52012"),
            ],
            "keep the LAN IPv4 and ONE global IPv6 per /64; drop link-local and loopback"
        );
    }

    #[test]
    fn ticket_addrs_keeps_ipv6_from_different_networks_and_ports() {
        let got = ticket_addrs(&[
            sa("[2405:201:c027:81e9::1]:5000"),
            sa("[2405:201:c027:81e9::2]:5000"), // same /64, same port → redundant
            sa("[2405:201:c027:81e9::2]:6000"), // same /64, other socket → kept
            sa("[2001:db8:aaaa:1::1]:5000"),    // other /64 → kept
        ]);
        assert_eq!(
            got,
            vec![
                sa("[2405:201:c027:81e9::1]:5000"),
                sa("[2405:201:c027:81e9::2]:6000"),
                sa("[2001:db8:aaaa:1::1]:5000"),
            ]
        );
    }

    #[test]
    fn ticket_addrs_drops_ipv4_link_local_unspecified_and_duplicates() {
        let got = ticket_addrs(&[
            sa("169.254.10.20:5000"),
            sa("0.0.0.0:5000"),
            sa("192.168.1.5:5000"),
            sa("192.168.1.5:5000"),
            sa("49.36.181.77:5000"),
        ]);
        assert_eq!(got, vec![sa("192.168.1.5:5000"), sa("49.36.181.77:5000")]);
    }

    /// Security review F1: in strict-P2P mode the ticket is the joiner's ONLY
    /// address source on a first pair. A PC with WSL / Hyper-V / Docker /
    /// VirtualBox / Tailscale / VPN adapters lists many IPv4 addresses that
    /// sort before the real 192.168.x LAN one — none may be dropped.
    #[test]
    fn ticket_addrs_never_drops_ipv4_and_caps_only_ipv6_networks() {
        let v4 = [
            "10.8.0.6:5000",        // VPN
            "100.101.102.103:5000", // Tailscale (CGNAT range)
            "172.17.0.1:5000",      // Docker
            "172.20.64.1:5000",     // WSL
            "172.24.16.1:5000",     // Hyper-V Default Switch
            "192.168.56.1:5000",    // VirtualBox host-only
            "192.168.137.1:5000",   // hotspot
            "192.168.200.1:5000",   // VMware
            "192.168.201.1:5000",   // VMware
            "192.168.29.20:5000",   // the real LAN
        ];
        let mut input: Vec<std::net::SocketAddr> = v4.iter().map(|s| sa(s)).collect();
        input.extend((1..=6).map(|n| sa(&format!("[2001:db8:{n:x}::1]:5000"))));
        let got = ticket_addrs(&input);
        for s in v4 {
            assert!(got.contains(&sa(s)), "{s} dropped from {got:?}");
        }
        let v6: Vec<_> = got.iter().filter(|a| a.is_ipv6()).collect();
        assert_eq!(
            v6.len(),
            TICKET_MAX_V6_NETS,
            "IPv6 networks capped, not dropped"
        );
        assert!(
            got.iter().position(|a| a.is_ipv6()) >= Some(v4.len()),
            "IPv4 first"
        );
    }

    /// Security review F2: on a cable / router without DHCP the IPv4
    /// link-local address is the only one that works — keep it then.
    #[test]
    fn ticket_addrs_keeps_ipv4_link_local_when_it_is_the_only_ipv4() {
        let got = ticket_addrs(&[sa("169.254.10.20:5000"), sa("[fe80::1%3]:5000")]);
        assert_eq!(got, vec![sa("169.254.10.20:5000")]);
    }

    /// A host with nothing routable (e.g. a CI runner with only loopback) must
    /// still produce a ticket with an address, not an empty list.
    #[test]
    fn ticket_addrs_never_empties_a_non_empty_list() {
        let got = ticket_addrs(&[sa("127.0.0.1:5000"), sa("[::1]:5000"), sa("0.0.0.0:5000")]);
        assert_eq!(got, vec![sa("127.0.0.1:5000"), sa("[::1]:5000")]);
        assert!(ticket_addrs(&[]).is_empty());
    }

    /// Relay on: the ticket also carries the relay URL and the public IPv4
    /// iroh learned via QAD. Trimmed, it must stay well under the untrimmed
    /// ~450 (the frontend test proves a 380-char code still decodes).
    #[test]
    fn relay_on_ticket_stays_within_the_tested_qr_size() {
        use crate::sync::crypto::pairing::PairingSecret;
        let node_id = node_id_for(10);
        let relay: iroh::RelayUrl = "https://aps1-1.relay.n0.iroh-canary.iroh.link./"
            .parse()
            .unwrap();
        let mut addr = NodeAddr::new(node_id).with_relay_url(relay);
        for a in jio_windows_addrs() {
            addr = addr.with_ip_addr(a);
        }
        addr = addr.with_ip_addr(sa("49.36.181.77:52011"));
        let ticket = encode_ticket(&addr, Some(&PairingSecret::from_bytes([0x42; 32]))).unwrap();
        assert!(
            ticket.len() <= 380,
            "relay-on ticket is {} chars",
            ticket.len()
        );
        assert_eq!(decode_ticket(&ticket).unwrap().id, node_id);
    }

    /// The field report: on that PC the ticket (strict P2P, so no relay URL)
    /// was ~400 chars → QR version 13. Trimmed, it must be back to the size
    /// the QR was designed for, and still decode to the same NodeId + addrs.
    #[test]
    fn jio_windows_ticket_stays_small_enough_for_a_phone_to_scan() {
        use crate::sync::crypto::pairing::PairingSecret;
        let node_id = node_id_for(9);
        let mut addr = NodeAddr::new(node_id);
        for a in jio_windows_addrs() {
            addr = addr.with_ip_addr(a);
        }
        let secret = PairingSecret::from_bytes([0x42; 32]);
        let ticket = encode_ticket(&addr, Some(&secret)).unwrap();
        assert!(
            ticket.len() <= 300,
            "ticket is {} chars; the pairing QR is sized for ~290",
            ticket.len()
        );
        let back = decode_ticket(&ticket).unwrap();
        assert_eq!(back.id, node_id);
        let got: Vec<std::net::SocketAddr> = back.ip_addrs().copied().collect();
        // iroh may hold the addrs in any order, so which of the two same-/64
        // IPv6 survives is not fixed — exactly one of them must.
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.contains(&sa("192.168.29.20:52011")), "{got:?}");
        let v6: Vec<_> = got.iter().filter(|a| a.is_ipv6()).collect();
        assert_eq!(v6.len(), 1, "{got:?}");
        assert!(
            v6[0].to_string().starts_with("[2405:201:c027:81e9:"),
            "{got:?}"
        );
        assert!(decode_ticket_secret(&ticket).is_some());
    }

    /// SRX layer 3: a NEW decoder must still read an OLD ticket that predates the
    /// secret field (forward/backward compatibility via `#[serde(default)]`).
    #[test]
    fn legacy_ticket_without_secret_field_still_decodes() {
        use base64::Engine;
        // Hand-craft a pre-layer-3 ticket JSON with no `s` field.
        let node_id = node_id_for(7);
        let json = format!(r#"{{"nid":"{node_id}","a":[],"r":null}}"#);
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes());
        let ticket = format!("corvux1:{body}");
        assert_eq!(decode_ticket(&ticket).unwrap().id, node_id);
        assert!(decode_ticket_secret(&ticket).is_none());
    }

    /// AUDIT-081: when the peer's claimed device_id is the one its NodeId
    /// authenticates, the binding check passes and returns that DeviceId.
    #[test]
    fn node_device_binding_accepts_matching_claim() {
        let node_id = node_id_for(11);
        let honest = device_id_from_node_id(node_id).unwrap();

        let out = verify_node_device_binding(honest, node_id).unwrap();
        assert_eq!(out, honest);
    }

    /// AUDIT-081: a peer that completes the QUIC handshake with one key but
    /// claims a *different* device_id in the Hello must be rejected — this is
    /// the spoof the weld exists to stop. Without it, the impostor's NodeId
    /// and per-pair queue key would be persisted under the victim's id.
    #[test]
    fn node_device_binding_rejects_spoofed_claim() {
        let attacker_node = node_id_for(11);
        // A victim's id derived from a *different* key — what the attacker
        // wants to impersonate.
        let victim_id = device_id_from_node_id(node_id_for(22)).unwrap();
        // Sanity: distinct keys really do yield distinct device ids, so the
        // comparison is meaningful (no truncation collision).
        assert_ne!(
            device_id_from_node_id(attacker_node).unwrap(),
            victim_id,
            "distinct NodeIds must map to distinct DeviceIds"
        );

        let result = verify_node_device_binding(victim_id, attacker_node);
        assert!(
            result.is_err(),
            "claiming a device_id not backed by the authenticated NodeId must be rejected"
        );
    }

    /// Regression (2026-12-12 field report, iPhone <-> Windows on 0.2.8): the
    /// same shape as `run_sync_loop`, over real QUIC. The receiver races
    /// `recv()` against a fast timer in `select!` while large frames arrive in
    /// many packets. Before the fix, a timer win mid-frame threw away the
    /// half-read bytes and the next read failed with `frame exceeds max size`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recv_survives_select_cancellation_over_real_quic() {
        use std::time::Duration;

        use crate::sync::protocol::NotePath;

        async fn endpoint() -> (Endpoint, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let id = Identity::load_or_create(dir.path()).unwrap();
            let ep = build_endpoint(
                &id,
                RelayMode::Disabled,
                iroh::address_lookup::MemoryLookup::new(),
            )
            .await
            .unwrap();
            (ep, dir)
        }
        let (dialer_ep, _d1) = endpoint().await;
        let (host_ep, _d2) = endpoint().await;
        let mut host_addr = host_ep.addr();
        for _ in 0..600 {
            if host_addr.ip_addrs().next().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            host_addr = host_ep.addr();
        }
        assert!(
            host_addr.ip_addrs().next().is_some(),
            "host endpoint never advertised a direct address"
        );

        // 16 frames of ~256 KiB: each one spans hundreds of QUIC packets.
        const FRAMES: usize = 16;
        let body = |i: usize| vec![(i % 251) as u8; 256 * 1024 + i * 13];

        let host = tokio::spawn({
            let host_ep = host_ep.clone();
            async move {
                let conn = host_ep.accept().await.unwrap().await.unwrap();
                IrohTransport::accept(conn).await.unwrap()
            }
        });
        let dialer = IrohTransport::connect(&dialer_ep, host_addr).await.unwrap();
        // Session phase (as after a handshake): split, which also lifts the
        // handshake frame cap so 256 KiB frames are allowed.
        let (_dialer_rx, mut dialer_tx) = dialer.split(Progress::new(), Progress::new());
        let sender = tokio::spawn(async move {
            for i in 0..FRAMES {
                let msg = Message::SyncMessage {
                    path: NotePath(format!("note-{i}.md")),
                    bytes: body(i),
                };
                dialer_tx.send(&msg).await.unwrap();
            }
            dialer_tx
        });

        let host = tokio::time::timeout(Duration::from_secs(30), host)
            .await
            .expect("host never accepted the stream")
            .unwrap();
        let rx_progress = Progress::new();
        let (mut host, mut host_tx) = host.split(rx_progress.clone(), Progress::new());
        let mut timer = tokio::time::interval(Duration::from_millis(1));
        timer.tick().await; // drop the immediate first tick: count only real interruptions
        let mut received = 0usize;
        let mut cancelled = 0u32;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while received < FRAMES {
            assert!(
                tokio::time::Instant::now() < deadline,
                "only {received} of {FRAMES} frames arrived in time"
            );
            tokio::select! {
                msg = host.recv() => {
                    match msg.expect("a cancelled recv must not corrupt the stream") {
                        Message::SyncMessage { path, bytes } => {
                            assert_eq!(path.0, format!("note-{received}.md"));
                            assert!(bytes == body(received), "frame {received} payload corrupted");
                        }
                        other => panic!("unexpected message: {other:?}"),
                    }
                    received += 1;
                }
                _ = timer.tick() => {
                    // Only a cancel that lands mid-frame tests anything: one
                    // between frames was harmless even for the old reader.
                    if host.frames.is_mid_frame() {
                        cancelled += 1;
                    }
                }
            }
        }
        eprintln!(
            "[recv cancel-safety] {FRAMES} frames intact; timer cancelled recv mid-frame {cancelled} times"
        );
        assert!(
            cancelled > 0,
            "the timer never cancelled a recv mid-frame, so this run proved nothing"
        );
        assert!(
            rx_progress.idle_for() < Duration::from_secs(5),
            "receiving must touch the progress clock"
        );
        let mut dialer_tx = sender.await.unwrap();
        dialer_tx.close().await.ok();
        host_tx.close().await.ok();
    }

    async fn loopback_pair() -> (Endpoint, Endpoint, NodeAddr, [tempfile::TempDir; 2]) {
        use std::time::Duration;
        async fn endpoint() -> (Endpoint, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let id = Identity::load_or_create(dir.path()).unwrap();
            let ep = build_endpoint(
                &id,
                RelayMode::Disabled,
                iroh::address_lookup::MemoryLookup::new(),
            )
            .await
            .unwrap();
            (ep, dir)
        }
        let (dialer_ep, d1) = endpoint().await;
        let (host_ep, d2) = endpoint().await;
        let mut host_addr = host_ep.addr();
        for _ in 0..600 {
            if host_addr.ip_addrs().next().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            host_addr = host_ep.addr();
        }
        assert!(host_addr.ip_addrs().next().is_some());
        (dialer_ep, host_ep, host_addr, [d1, d2])
    }

    /// A3 (audit 2026-12-12): before the handshake has succeeded, a dialer —
    /// who has proved nothing but key possession — cannot make us accept a
    /// frame above `HANDSHAKE_MAX_FRAME_BYTES`, so it cannot make us allocate
    /// session-sized buffers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshake_phase_rejects_session_sized_frames() {
        use std::time::Duration;

        use crate::sync::protocol::NotePath;
        use crate::sync::transport::frame::HANDSHAKE_MAX_FRAME_BYTES;

        let (dialer_ep, host_ep, host_addr, _dirs) = loopback_pair().await;
        let host = tokio::spawn({
            let host_ep = host_ep.clone();
            async move {
                let conn = host_ep.accept().await.unwrap().await.unwrap();
                let mut t = IrohTransport::accept(conn).await.unwrap();
                t.recv().await
            }
        });
        let mut dialer = IrohTransport::connect(&dialer_ep, host_addr).await.unwrap();
        dialer
            .send(&Message::SyncMessage {
                path: NotePath("big.md".into()),
                bytes: vec![7; HANDSHAKE_MAX_FRAME_BYTES as usize + 1],
            })
            .await
            .ok();
        let got = tokio::time::timeout(Duration::from_secs(30), host)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(got, Err(TransportError::FrameTooLarge(_))),
            "got {got:?}"
        );
    }

    /// Memory bound (audit 2026-12-12): a peer cannot open unidirectional
    /// streams at all (the protocol uses none), so it cannot park unread
    /// buffers on them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_cannot_open_unidirectional_streams() {
        use std::time::Duration;

        let (dialer_ep, host_ep, host_addr, _dirs) = loopback_pair().await;
        let _host = tokio::spawn({
            let host_ep = host_ep.clone();
            async move {
                let conn = host_ep.accept().await.unwrap().await.unwrap();
                // Hold the connection open; never accept anything.
                conn.closed().await;
            }
        });
        let conn = dialer_ep.connect(host_addr, SYNC_ALPN).await.unwrap();
        let opened = tokio::time::timeout(Duration::from_secs(2), conn.open_uni()).await;
        assert!(
            opened.is_err(),
            "opening a uni stream must wait for credit that never comes"
        );
        // Control: the one bidi stream the protocol needs is still allowed.
        let bi = tokio::time::timeout(Duration::from_secs(10), conn.open_bi()).await;
        assert!(matches!(bi, Ok(Ok(_))), "the sync stream must still open");
    }
}

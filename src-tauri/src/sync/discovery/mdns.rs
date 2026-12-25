//! LAN peer discovery via mDNS / DNS-SD.
//!
//! Corvux advertises this device as `_corvux-sync._tcp.local.` on the
//! local network and browses for others. The advert exists so that a device
//! we are ALREADY paired with can find our current address after a restart
//! (iroh 1.0.1 has no LAN discovery of its own); the pairing handshake, not
//! this record, decides who may sync.
//!
//! # Privacy — what a LAN observer can see
//!
//! The advert is automatic and goes to every device on every network the
//! user joins, so it is kept to the minimum and it is only published while
//! this roost has at least one paired peer (`SyncEngine::spawn_lan_publish`;
//! a device with nothing to reconnect to announces nothing). Someone watching
//! the local network can still learn:
//!
//! - that a device on this network runs Corvux (the service type);
//! - a permanent device identifier: the instance name `corvux-<first 16 hex
//!   of the device id>` and the full `device_id` in TXT — the same id that is
//!   in every pairing ticket, so the device can be recognised across networks;
//! - the iroh `node_id` (the device's public key, also public in a pairing
//!   ticket) and the QUIC/UDP port;
//! - the device's own LAN addresses (A/AAAA records and `iroh_addrs`) — an
//!   observer can already see those from any packet the device sends.
//!
//! It does NOT contain the device's display name, the roost name, a path, a
//! PIN, a token, a ticket or any pairing secret (review 2026-12-20, #2).
//!
//! # Scope
//!
//! - Desktop: works.
//! - Android: works. Requires a `WifiManager.MulticastLock` (else Android
//!   filters incoming multicast and the browser sees zero peers); that lock
//!   ships via `tauri-plugin-multicast-lock` and is acquired for the whole
//!   sync session in `commands::sync` (landed 2026-06-08). Both announce and
//!   browse run under it.
//! - iOS: the `Info.plist` declares `NSBonjourServices` (`_corvux-sync._tcp`)
//!   plus `NSLocalNetworkUsageDescription`, and no multicast lock is needed.
//!   BUT `mdns-sd` talks raw UDP multicast (224.0.0.251:5353), and per Apple
//!   TN3179 ("Understanding local network privacy", read 2026-12-14) sending or
//!   receiving multicast on iOS needs the `com.apple.developer.networking.multicast`
//!   entitlement IN ADDITION to the Local Network permission (the entitlement is
//!   not needed on macOS). The signed 0.2.9 (29) build has neither the
//!   entitlement nor a provisioning profile that carries it
//!   (`codesign -d --entitlements` + `embedded.mobileprovision`, 2026-12-14), so
//!   expect same-Wi-Fi mDNS discovery to be silently dead on iPhone until Apple
//!   grants it. Not yet confirmed on a device — do not assume it works.
//!   What does NOT depend on it: the iroh QUIC dial to a LAN address is UDP
//!   *unicast*, which needs only the Local Network permission (TN3179: outgoing
//!   unicast to a local address requires it, a multicast entitlement is not
//!   involved), and the dialer also has ticket addresses / pkarr / (opt-in) relay.
//!   If the entitlement cannot be provisioned, TN3179 says Bonjour for a type
//!   DECLARED in `NSBonjourServices` (NWBrowser / NetService) needs no multicast
//!   entitlement — that is the fallback, and `node_id` + `iroh_addrs` already
//!   ride in the TXT record so a native browser would not need to resolve.
//!   Denying the Local Network permission blocks all of it (unicast dials to LAN
//!   addresses included); the app keeps editing locally and the engine's
//!   reconnect supervisor retries, so granting it later needs no re-pairing.
//! - The browser intentionally filters out *our own* service registration
//!   by device ID. Otherwise the UI would suggest pairing with ourselves.
//! - Roost-name mismatch is enforced at the handshake layer (not here).
//!   We still surface mismatched peers in the discovered list so the UI
//!   can render them greyed-out with a clear reason.
//!
//! # TXT record shape
//!
//! We pack up to four ASCII fields; mdns-sd serializes them as `key=value`
//! segments inside a single TXT record:
//!
//!   device_id    = 32 hex chars  (16-byte DeviceId)
//!   port         = the iroh endpoint's QUIC/UDP port
//!   node_id      = iroh EndpointId (NodeId), hex -- OMITTED when the
//!                  iroh listener has not bound yet at announce time
//!   iroh_addrs   = comma-joined `ip:port` direct UDP addresses of the
//!                  iroh endpoint -- OMITTED alongside `node_id`. Only
//!                  LAN addresses (the receiver drops the rest), IPv4
//!                  first, trimmed to fit one TXT string (see
//!                  [`txt_iroh_addrs`]).
//!
//! There is deliberately no `display_name` / `roost_name` key (see
//! "Privacy" above). [`build_txt_properties`] is the allowlist;
//! `parse_peer_props` still READS both keys as optional, so an older
//! Corvux that sends them is understood — a device we paired with is shown
//! under the name we already store for it, anything else as "Unknown".
//!
//! `node_id` / `iroh_addrs` exist so a LAN peer's discovery result is
//! directly usable by iroh's dialer (`SyncEngine::feed_lan_endpoint`):
//! iroh 1.0.1 has no built-in LAN/mDNS discovery of its own, so without
//! these two fields, same-Wi-Fi reconnect falls back entirely to stale
//! ticket addresses and internet pkarr discovery. Older peers (or a peer
//! still starting up its iroh listener) simply omit both keys --
//! `parse_peer` tolerates that as "no LAN-fed iroh hint", not a parse
//! error.
//!
//! Anything we can't parse is dropped; a malformed peer can't crash us.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo, TxtProperties};
use tokio::sync::{mpsc, Mutex, Notify};
use tracing::{debug, info, warn};

use crate::sync::error::{EngineError, SyncError, SyncResult};
use crate::sync::identity::DeviceId;

/// DNS-SD service type registered on the LAN. Trailing dot is required by
/// the spec so mdns-sd treats it as fully-qualified.
pub const SERVICE_TYPE: &str = "_corvux-sync._tcp.local.";

/// A peer the browser has observed on the LAN. Emitted to the frontend so
/// users can tap-to-pair instead of typing IP addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: DeviceId,
    /// As advertised. Automatic adverts from this build carry no name, so
    /// this is "Unknown" unless the peer runs an older build; the UI should
    /// prefer the name it already stores for a paired device.
    pub display_name: String,
    /// As advertised; empty for automatic adverts from this build.
    pub roost_name: String,
    pub addr: String,
    pub port: u16,
    /// iroh EndpointId (NodeId) the peer advertised, if its iroh listener
    /// was bound at announce time. `None` for an older Corvux build or a
    /// peer whose iroh endpoint has not bound yet this session -- the LAN
    /// address feed (`SyncEngine::feed_lan_endpoint`) is just skipped for
    /// that peer; it still falls back to ticket addrs / pkarr as before.
    pub node_id: Option<String>,
    /// Direct UDP addresses the peer's iroh endpoint is reachable on.
    /// Empty when `node_id` is `None`. Fed into
    /// `SyncEngine::feed_lan_endpoint` so the iroh dialer can resolve this
    /// peer on the LAN without depending on stale ticket addrs or internet
    /// pkarr discovery.
    pub iroh_addrs: Vec<SocketAddr>,
}

/// What the browser emits. `Lost` fires when a peer stops responding to
/// queries (e.g. their Corvux quit or WiFi dropped).
#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    Found(DiscoveredPeer),
    Lost { device_id: DeviceId },
}

/// Handle on a running discovery subsystem (announce + browse). Drop to
/// stop both. The handle is cheap to clone because internal state lives
/// behind `Arc`s.
#[derive(Clone)]
pub struct Discovery {
    inner: Arc<DiscoveryInner>,
}

const MAX_SEEN_PEERS: usize = 256;
const SEEN_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// A peer whose advert did not change is still re-announced to the engine this
/// often, because the engine's LAN hint only lives `HINT_TTL` (120 s) while
/// this cache lives `SEEN_TTL` (5 min): without it a peer that comes back with
/// the same advert never refreshes its hint (review #5). MUST stay below
/// the engine's `HINT_TTL`.
pub(crate) const REEMIT_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// Async "is this device a peer we paired with?" lookup, supplied by whoever
/// owns the pairing list (the engine). The browser asks it for every resolved
/// advertisement so the bounded peer cache can protect paired peers from an
/// unpaired flood. Build one with [`paired_lookup`].
pub type PairedLookup = Arc<
    dyn Fn(DeviceId) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

/// Wrap an `async` closure as a [`PairedLookup`].
pub fn paired_lookup<F, Fut>(lookup: F) -> PairedLookup
where
    F: Fn(DeviceId) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    Arc::new(move |id| Box::pin(lookup(id)))
}

pub(crate) struct SeenPeer {
    pub(crate) peer: DiscoveredPeer,
    last_seen: std::time::Instant,
    /// Paired when last seen. Paired entries carry the LAN address hint the
    /// dialer needs, so they are never evicted to make room for an unpaired one.
    paired: bool,
    /// When `Found` was last emitted for this peer. `None` = the next sighting
    /// emits (set by [`Discovery::rebrowse`]).
    last_emit: Option<std::time::Instant>,
}

/// What [`remember_peer`] did.
pub(crate) struct Remembered {
    /// The caller should emit `Found` (new peer, or the advert changed).
    pub(crate) emit: bool,
    /// An older entry was dropped to make room. Its UI row is now orphaned (no
    /// cache entry left to expire it), so the caller must emit `Lost` for it.
    pub(crate) evicted: Option<DeviceId>,
}

/// Oldest entry satisfying `pick`, ties broken by device id so the choice is
/// deterministic.
fn oldest_entry(
    seen: &HashMap<DeviceId, SeenPeer>,
    pick: impl Fn(&SeenPeer) -> bool,
) -> Option<DeviceId> {
    seen.iter()
        .filter(|(_, entry)| pick(entry))
        .min_by(|a, b| {
            a.1.last_seen
                .cmp(&b.1.last_seen)
                .then_with(|| a.0 .0.cmp(&b.0 .0))
        })
        .map(|(id, _)| *id)
}

/// Insert or refresh `peer` in the bounded cache.
///
/// At capacity the OLDEST UNPAIRED entry is evicted to make room. Anyone on the
/// LAN can advertise `_corvux-sync._tcp` with any number of fake device ids; if a
/// full cache simply rejected newcomers (as it once did), 256 fake adverts would
/// keep every real paired peer out, and with it its LAN address hint. So an
/// unpaired newcomer can only ever displace another unpaired entry (and is
/// dropped when the cache holds nothing but paired peers), while a paired
/// newcomer may displace an unpaired entry, or, in the unreachable all-paired
/// case, the oldest paired one.
pub(crate) fn remember_peer(
    seen: &mut HashMap<DeviceId, SeenPeer>,
    peer: DiscoveredPeer,
    paired: bool,
    now: std::time::Instant,
) -> Remembered {
    if let Some(entry) = seen.get_mut(&peer.device_id) {
        let changed = entry.peer != peer;
        let stale = entry
            .last_emit
            .is_none_or(|t| now.saturating_duration_since(t) >= REEMIT_AFTER);
        entry.peer = peer;
        entry.last_seen = now;
        entry.paired = paired;
        let emit = changed || stale;
        if emit {
            entry.last_emit = Some(now);
        }
        return Remembered {
            emit,
            evicted: None,
        };
    }
    let mut evicted = None;
    if seen.len() >= MAX_SEEN_PEERS {
        let victim = oldest_entry(seen, |entry| !entry.paired)
            .or_else(|| paired.then(|| oldest_entry(seen, |_| true)).flatten());
        match victim {
            Some(id) => {
                seen.remove(&id);
                evicted = Some(id);
            }
            None => {
                return Remembered {
                    emit: false,
                    evicted: None,
                }
            }
        }
    }
    seen.insert(
        peer.device_id,
        SeenPeer {
            peer,
            last_seen: now,
            paired,
            last_emit: Some(now),
        },
    );
    Remembered {
        emit: true,
        evicted,
    }
}

/// Make the next sighting of every cached peer emit `Found` again.
pub(crate) fn reset_last_emit(seen: &mut HashMap<DeviceId, SeenPeer>) {
    for entry in seen.values_mut() {
        entry.last_emit = None;
    }
}

pub(crate) fn expire_seen(
    seen: &mut HashMap<DeviceId, SeenPeer>,
    now: std::time::Instant,
) -> Vec<DeviceId> {
    let mut expired = Vec::new();
    seen.retain(|id, entry| {
        let keep = now.saturating_duration_since(entry.last_seen) < SEEN_TTL;
        if !keep {
            expired.push(*id);
        }
        keep
    });
    expired
}

struct DiscoveryInner {
    daemon: ServiceDaemon,
    /// Our own device ID so the browser can skip our own advertisements.
    our_device_id: DeviceId,
    /// Cache of peers we've seen, keyed by device ID. Keeps `Lost` events
    /// from firing when mDNS briefly republishes the same service.
    seen: Mutex<HashMap<DeviceId, SeenPeer>>,
    /// Full service name we registered; needed to unregister cleanly on
    /// shutdown. None if we never announced.
    registered_full_name: Mutex<Option<String>>,
    /// Wakes the browse task to re-query ([`Discovery::rebrowse`]).
    rebrowse: Notify,
    /// Set by `shutdown`; the browse task exits when it sees it.
    closed: std::sync::atomic::AtomicBool,
}

impl Discovery {
    /// Start the daemon. No announcements or browse are active until you
    /// call [`Self::announce`] or [`Self::browse`] explicitly.
    pub fn start(our_device_id: DeviceId) -> SyncResult<Self> {
        let daemon = ServiceDaemon::new()
            .map_err(|e| SyncError::Engine(EngineError::Discovery(format!("mdns daemon: {e}"))))?;
        Ok(Self {
            inner: Arc::new(DiscoveryInner {
                daemon,
                our_device_id,
                seen: Mutex::new(HashMap::new()),
                registered_full_name: Mutex::new(None),
                rebrowse: Notify::new(),
                closed: std::sync::atomic::AtomicBool::new(false),
            }),
        })
    }

    /// Publish this device on the LAN — the AUTOMATIC advert, so it carries
    /// the minimum a paired peer needs to dial us and nothing that names
    /// anyone. `port` is the iroh endpoint's QUIC/UDP port, `node_id` is this
    /// device's iroh EndpointId as a string, and `iroh_addrs` its current
    /// direct UDP LAN addresses. Pass an empty `node_id` when the iroh
    /// listener has not bound yet, and both iroh TXT keys are omitted rather
    /// than sent empty (see [`build_txt_properties`]). Safe to call once per
    /// engine session; calling again replaces the prior registration.
    ///
    /// No display name and no roost name: those used to ride along for the
    /// retired tap-to-pair list, and broadcast a person's name and a notebook
    /// name to every device on every network joined (review 2026-12-20:
    /// keep device display names and roost names out of automatic
    /// broadcasts). The engine also only publishes while the roost has at
    /// least one paired peer (`SyncEngine::spawn_lan_publish`), so a device
    /// with nothing to reconnect to announces nothing at all.
    pub async fn announce(
        &self,
        port: u16,
        node_id: &str,
        iroh_addrs: &[SocketAddr],
    ) -> SyncResult<()> {
        // Hostname has to be unique on the LAN; device ID hex is plenty.
        let hex = self.inner.our_device_id.as_hex();
        let instance = format!("corvux-{}", &hex[..16]);
        let host = format!("{instance}.local.");
        let txt = build_txt_properties(self.inner.our_device_id, port, node_id, iroh_addrs);

        // We pass no explicit IPs; mdns-sd picks the device's primary
        // v4 + v6 addresses itself via `if-addrs`. That's what we want --
        // both sides of the LAN see us on every reachable interface.
        let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", port, Some(txt))
            .map_err(|e| SyncError::Engine(EngineError::Discovery(format!("mdns info: {e}"))))?
            .enable_addr_auto();

        // Stash the full name before registering so the Unregister path
        // has it even if the caller drops the handle racily.
        let full_name = info.get_fullname().to_string();
        *self.inner.registered_full_name.lock().await = Some(full_name);
        self.inner.daemon.register(info).map_err(|e| {
            SyncError::Engine(EngineError::Discovery(format!("mdns register: {e}")))
        })?;
        info!(%instance, port, "mdns: announced");
        Ok(())
    }

    /// Unregister our advertisement. Called on `stop()`. Safe to call
    /// multiple times; later calls are no-ops.
    ///
    /// A failed unregister keeps the name, so the next withdraw retries it
    /// instead of leaving an advert up that nothing can take down any more
    /// (security re-check round 3, LOW-1), and returns `Err` so the publish loop
    /// retries (review #12). `Ok` also when nothing was registered.
    pub async fn unannounce(&self) -> SyncResult<()> {
        let mut guard = self.inner.registered_full_name.lock().await;
        if let Some(full) = guard.take() {
            match self.inner.daemon.unregister(&full) {
                Ok(_) => debug!(%full, "mdns: unregistered"),
                Err(e) => {
                    warn!(error = %e, "mdns: unregister failed, will retry on the next withdraw");
                    *guard = Some(full);
                    return Err(SyncError::Engine(EngineError::Discovery(format!(
                        "mdns unregister: {e}"
                    ))));
                }
            }
        }
        Ok(())
    }

    /// Ask the browser to re-query the LAN now (wake / foreground). The browse
    /// task restarts the mdns-sd browse (which otherwise re-queries with a
    /// doubling delay up to an hour) and forgets when each cached peer was last
    /// reported, so the next sighting of every peer is emitted again. It never
    /// emits `Lost` for the cached peers.
    pub fn rebrowse(&self) {
        self.inner.rebrowse.notify_one();
    }

    /// [`Self::browse_with_paired`] with NO pairing knowledge: every peer counts
    /// as unpaired, so a flood of fake adverts can evict real paired peers from
    /// the bounded cache. Production callers must use `browse_with_paired`.
    #[allow(dead_code)] // superseded by `browse_with_paired` at the call site
    pub fn browse(&self, out: mpsc::UnboundedSender<DiscoveryEvent>) -> SyncResult<()> {
        self.browse_with_paired(out, paired_lookup(|_| async { false }))
    }

    /// Start a browser and forward `DiscoveryEvent`s on `out`. The spawned
    /// task runs until the daemon is shut down. `is_paired` tells the bounded
    /// peer cache which advertisers are paired peers (SY-6): when the cache is
    /// full it evicts the oldest UNPAIRED entry first, so fake adverts can never
    /// push a real paired peer out. An evicted entry is reported as `Lost`.
    pub fn browse_with_paired(
        &self,
        out: mpsc::UnboundedSender<DiscoveryEvent>,
        is_paired: PairedLookup,
    ) -> SyncResult<()> {
        let first =
            self.inner.daemon.browse(SERVICE_TYPE).map_err(|e| {
                SyncError::Engine(EngineError::Discovery(format!("mdns browse: {e}")))
            })?;
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let mut receiver: Option<mdns_sd::Receiver<ServiceEvent>> = Some(first);
            let mut sweep = tokio::time::interval(std::time::Duration::from_secs(30));
            sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                if inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                enum Wake {
                    Event(ServiceEvent),
                    Closed,
                    Tick,
                    Rebrowse,
                }
                let wake = tokio::select! {
                    event = async {
                        match &receiver {
                            Some(r) => r.recv_async().await.ok(),
                            None => std::future::pending().await,
                        }
                    } => match event { Some(event) => Wake::Event(event), None => Wake::Closed },
                    _ = sweep.tick() => Wake::Tick,
                    _ = inner.rebrowse.notified() => Wake::Rebrowse,
                };
                let event = match wake {
                    Wake::Event(event) => event,
                    Wake::Closed => break,
                    Wake::Tick => {
                        let expired =
                            expire_seen(&mut *inner.seen.lock().await, std::time::Instant::now());
                        for device_id in expired {
                            if out.send(DiscoveryEvent::Lost { device_id }).is_err() {
                                return;
                            }
                        }
                        if receiver.is_none() {
                            receiver = inner.daemon.browse(SERVICE_TYPE).ok();
                        }
                        continue;
                    }
                    Wake::Rebrowse => {
                        let _ = inner.daemon.stop_browse(SERVICE_TYPE);
                        receiver = match inner.daemon.browse(SERVICE_TYPE) {
                            Ok(r) => Some(r),
                            Err(e) => {
                                // Retried on the next sweep tick; the task exits
                                // at once if the daemon was shut down (`closed`).
                                warn!(error = %e, "mdns: re-browse failed, will retry");
                                None
                            }
                        };
                        reset_last_emit(&mut *inner.seen.lock().await);
                        continue;
                    }
                };
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        match parse_peer(&info, inner.our_device_id) {
                            Ok(Some(peer)) => {
                                // Ask BEFORE taking the cache lock: the lookup
                                // may await the pairing store.
                                let paired = is_paired(peer.device_id).await;
                                let mut seen = inner.seen.lock().await;
                                let remembered = remember_peer(
                                    &mut seen,
                                    peer.clone(),
                                    paired,
                                    std::time::Instant::now(),
                                );
                                drop(seen);
                                if let Some(device_id) = remembered.evicted {
                                    if out.send(DiscoveryEvent::Lost { device_id }).is_err() {
                                        return;
                                    }
                                }
                                if remembered.emit && out.send(DiscoveryEvent::Found(peer)).is_err()
                                {
                                    return;
                                }
                            }
                            Ok(None) => {
                                // Our own advertisement — skip silently.
                            }
                            Err(reason) => {
                                debug!(reason, "mdns: ignoring malformed peer");
                            }
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, full_name) => {
                        // mdns-sd gives us the full service name at removal
                        // time; recover the peer via a lookup in the seen
                        // cache. If we don't have it cached, nothing to
                        // emit.
                        let mut seen = inner.seen.lock().await;
                        let removed_id = seen
                            .iter()
                            .find(|(_, p)| full_name_matches(&p.peer, &full_name))
                            .map(|(id, _)| *id);
                        if let Some(id) = removed_id {
                            seen.remove(&id);
                            drop(seen);
                            if out.send(DiscoveryEvent::Lost { device_id: id }).is_err() {
                                return;
                            }
                        }
                    }
                    _ => {
                        // Searcher started, search ended, etc. — not interesting.
                    }
                }
            }
        });
        Ok(())
    }

    /// Shut down the daemon entirely. After this the handle is dead; make
    /// a new `Discovery` to resume.
    pub async fn shutdown(&self) {
        self.inner
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.rebrowse.notify_one();
        if let Err(e) = self.unannounce().await {
            debug!(error = %e, "mdns: unannounce on shutdown failed");
        }
        if let Err(e) = self.inner.daemon.shutdown() {
            warn!(error = %e, "mdns: shutdown signal failed");
        }
    }
}

/// Build the TXT record properties for [`Discovery::announce`]. Split out
/// (free function, no `&self`) so a unit test can drive the exact same
/// encoding `announce` uses -- via `ServiceInfo::new(..).get_properties()`
/// -- without spinning up a real mdns daemon.
///
/// The ALLOWLIST of keys is exactly `device_id`, `port`, `node_id`,
/// `iroh_addrs` — and the last two only when `node_id` is non-empty. Nothing
/// else may be added here without a privacy decision: this record goes to
/// every device on every network the user joins. In particular there is NO
/// display name and NO roost name (review 2026-12-20, #2).
///
/// `node_id` empty is the "iroh listener not bound yet" case: both
/// `node_id` and `iroh_addrs` TXT keys are omitted entirely (not sent
/// empty), so `parse_peer` on the receiving end sees exactly what an
/// older, pre-iroh-LAN-lookup peer would have sent.
pub(crate) fn build_txt_properties(
    our_device_id: DeviceId,
    port: u16,
    node_id: &str,
    iroh_addrs: &[SocketAddr],
) -> HashMap<String, String> {
    let mut txt: HashMap<String, String> = HashMap::new();
    txt.insert("device_id".into(), our_device_id.as_hex());
    txt.insert("port".into(), port.to_string());
    if !node_id.is_empty() {
        txt.insert("node_id".into(), node_id.to_string());
        txt.insert(TXT_IROH_ADDRS_KEY.into(), txt_iroh_addrs(iroh_addrs));
    }
    txt
}

const TXT_IROH_ADDRS_KEY: &str = "iroh_addrs";

/// RFC 6763 §6.1: one TXT string (`key=value`) is length-prefixed by a single
/// byte, so it can't exceed 255 bytes. mdns-sd 0.19 enforces this in
/// `ServiceInfo::new` and rejects the WHOLE service if any property is over.
const TXT_MAX_STRING_BYTES: usize = 255;

/// The `iroh_addrs` value: comma-joined LAN addresses that fit one TXT string.
///
/// Before (audit 2026-11-28): every iroh address was joined in. A phone on
/// Wi-Fi with mobile data up, or a PC on Wi-Fi + Ethernet, has 4–5 global
/// IPv6 addresses; past ~244 bytes `ServiceInfo::new` failed, the announce
/// was dropped (logged at warn/debug only), and the device vanished from LAN
/// discovery and LAN reconnect. Now:
///
/// - only addresses `is_lan_addr` accepts — `parse_peer_props` on the far end
///   drops everything else, so public addresses only burned the budget;
/// - IPv4 private — 192.168/16 (home routers) before 10/8 before 172.16/12
///   (where WSL / Hyper-V / Docker adapters usually sit), because iroh's
///   sorted set would otherwise put those virtual adapters first and a host
///   with a dozen of them could trim the real LAN address — then IPv4
///   link-local, IPv6 unique-local, IPv6 link-local (scope ids are
///   host-local, so least useful); stable within a group;
/// - duplicates dropped; an address that doesn't fit is skipped (a shorter
///   one later may still fit) and logged, so the value never exceeds the
///   budget.
fn txt_iroh_addrs(iroh_addrs: &[SocketAddr]) -> String {
    let budget = TXT_MAX_STRING_BYTES - TXT_IROH_ADDRS_KEY.len() - 1; // "key="
    let rank = |a: &SocketAddr| match a.ip() {
        std::net::IpAddr::V4(v4) if v4.octets()[0] == 192 => 0u8,
        std::net::IpAddr::V4(v4) if v4.octets()[0] == 10 => 1,
        std::net::IpAddr::V4(v4) if !v4.is_link_local() => 2,
        std::net::IpAddr::V4(_) => 3,
        std::net::IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) != 0xfe80 => 4,
        std::net::IpAddr::V6(_) => 5,
    };
    let mut candidates: Vec<&SocketAddr> =
        iroh_addrs.iter().filter(|a| is_lan_addr(&a.ip())).collect();
    candidates.sort_by_key(|a| rank(a));
    let mut out = String::new();
    let mut seen: Vec<&SocketAddr> = Vec::new();
    for a in candidates {
        if seen.contains(&a) {
            continue;
        }
        seen.push(a);
        let s = a.to_string();
        let extra = if out.is_empty() { s.len() } else { s.len() + 1 };
        if out.len() + extra > budget {
            debug!(addr = %s, "mdns: LAN address left out of the announce (TXT size limit)");
            continue;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&s);
    }
    out
}

/// Pull a [`DiscoveredPeer`] out of a resolved mDNS record, or explain
/// why it should be ignored. Returns `Ok(None)` for *our own* advertisement
/// (legitimate skip), `Err(reason)` for malformed peers.
//
// mdns-sd 0.19 splits the resolved-side type from the registration-side
// `ServiceInfo`: browse events now carry `ResolvedService`, which is a
// non-exhaustive struct with the same getter surface (`get_properties`,
// `get_port`, `get_addresses`) plus a typed `get_addresses_v4` we use
// below to avoid the prior `.is_ipv4()` check on the enum-shaped `ScopedIp`.
fn parse_peer(
    info: &ResolvedService,
    our_id: DeviceId,
) -> Result<Option<DiscoveredPeer>, &'static str> {
    // Prefer an IPv4 address for broadest compatibility. Clients can dial
    // either form, but the UI displays this string directly so IPv6's
    // `[…]:port` form is a papercut we'd rather skip in MVP.
    let addr = info
        .get_addresses_v4()
        .iter()
        .next()
        .map(|a| a.to_string())
        .or_else(|| info.get_addresses().iter().next().map(|a| a.to_string()))
        .ok_or("no addresses")?;
    parse_peer_props(info.get_properties(), our_id, addr, info.get_port())
}

/// The TXT-decoding half of [`parse_peer`], split out so it is unit
/// testable against a hand-built [`TxtProperties`] -- `ResolvedService` is
/// `#[non_exhaustive]` and can't be constructed outside `mdns-sd`, but
/// `ServiceInfo::new(..).get_properties()` (the exact encode path
/// `Discovery::announce` uses) gives us a real `TxtProperties` to decode.
fn parse_peer_props(
    props: &TxtProperties,
    our_id: DeviceId,
    addr: String,
    port: u16,
) -> Result<Option<DiscoveredPeer>, &'static str> {
    decode_txt_fields(|key| props.get_property_val_str(key), our_id, addr, port)
}

/// Most keys a native TXT map may carry. Today's advert has four; an older
/// Corvux adds two name keys. Anything far beyond that is not ours.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
const MAX_NATIVE_TXT_KEYS: usize = 16;

/// Decode a LAN advert that a NATIVE browser (iOS `NWBrowser`) delivers
/// as a plain key→value map. Same decoder and trust filters as the
/// `mdns-sd` path ([`parse_peer_props`]): own advert skipped, bad id
/// rejected, only LAN addresses kept. A native map has no wire-format
/// length limit, so it is bounded here: at most [`MAX_NATIVE_TXT_KEYS`]
/// keys and no `key=value` over one TXT string (255 bytes).
///
/// `addr` is only shown in the UI; a native browser that does not resolve
/// the service may pass the first `iroh_addrs` entry or an empty string.
#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
pub(crate) fn decode_lan_txt(
    txt: &std::collections::BTreeMap<String, String>,
    our_id: DeviceId,
    addr: String,
    port: u16,
) -> Result<Option<DiscoveredPeer>, &'static str> {
    if txt.len() > MAX_NATIVE_TXT_KEYS {
        return Err("too many TXT keys");
    }
    if txt
        .iter()
        .any(|(k, v)| k.len() + 1 + v.len() > TXT_MAX_STRING_BYTES)
    {
        return Err("TXT entry over one TXT string");
    }
    decode_txt_fields(|key| txt.get(key).map(String::as_str), our_id, addr, port)
}

/// The shared field decoder behind [`parse_peer_props`] and
/// [`decode_lan_txt`]: one implementation of the trust filters for both the
/// `mdns-sd` and the native path.
fn decode_txt_fields<'a>(
    get: impl Fn(&str) -> Option<&'a str>,
    our_id: DeviceId,
    addr: String,
    port: u16,
) -> Result<Option<DiscoveredPeer>, &'static str> {
    let device_id_hex = get("device_id").ok_or("missing device_id")?;
    let device_id = parse_device_id(device_id_hex).ok_or("bad device_id hex")?;
    if device_id == our_id {
        return Ok(None);
    }
    let display_name = get("display_name").unwrap_or("Unknown").to_string();
    let roost_name = get("roost_name").unwrap_or("").to_string();
    let port = get("port")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(port);
    // Tolerate a missing (or empty) `node_id`: an older Corvux build, or a
    // peer whose iroh listener had not bound yet at announce time, simply
    // has no LAN-fed iroh hint. That's not malformed -- the peer still
    // surfaces via mDNS for manual/ticket-based pairing, it just does not
    // get the LAN address-lookup fast path.
    let node_id = get("node_id")
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let iroh_addrs = get("iroh_addrs")
        .unwrap_or("")
        .split(',')
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        // This is a LAN discovery source: only accept private / link-local
        // addresses. A public/routable address advertised over local mDNS is
        // suspicious (a rogue advertiser trying to redirect our dial off-LAN)
        // and never useful for same-Wi-Fi resolution -- drop it.
        .filter(|sa| is_lan_addr(&sa.ip()))
        .collect();
    Ok(Some(DiscoveredPeer {
        device_id,
        display_name,
        roost_name,
        addr,
        port,
        node_id,
        iroh_addrs,
    }))
}

/// True for addresses that belong on a local network: RFC1918 private +
/// link-local IPv4, and unique-local (`fc00::/7`) + link-local (`fe80::/10`)
/// IPv6. Loopback and public/routable addresses are excluded -- an mDNS
/// discovery source should only ever surface same-LAN reachable addresses,
/// so anything else is dropped as untrustworthy noise. Uses only stable std
/// APIs (the IPv6 `is_unique_local`/`is_unicast_link_local` helpers are still
/// nightly-only), so the two IPv6 ranges are checked by hand.
pub(crate) fn is_lan_addr(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let oct0 = v6.octets()[0];
            // fe80::/10 link-local  OR  fc00::/7 unique-local
            (seg0 & 0xffc0) == 0xfe80 || (oct0 & 0xfe) == 0xfc
        }
    }
}

fn parse_device_id(hex_str: &str) -> Option<DeviceId> {
    if hex_str.len() != 32 {
        return None;
    }
    let bytes = hex::decode(hex_str).ok()?;
    let mut arr = [0u8; 16];
    if bytes.len() != 16 {
        return None;
    }
    arr.copy_from_slice(&bytes);
    Some(DeviceId(arr))
}

/// Best-effort match of a removed service's fully-qualified name against
/// a cached peer. We stored the device-id as part of the instance name at
/// announce time, so substring match is safe here.
pub(crate) fn full_name_matches(peer: &DiscoveredPeer, full_name: &str) -> bool {
    let marker = format!("corvux-{}", &peer.device_id.as_hex()[..16]);
    full_name.contains(&marker)
}

#[cfg(test)]
mod tests {

    fn fake_peer(index: u16) -> DiscoveredPeer {
        let mut id = [0u8; 16];
        id[..2].copy_from_slice(&index.to_le_bytes());
        DiscoveredPeer {
            device_id: DeviceId(id),
            display_name: format!("peer-{index}"),
            roost_name: "roost".into(),
            addr: "127.0.0.1".into(),
            port: 1234,
            node_id: None,
            iroh_addrs: Vec::new(),
        }
    }

    fn secs(n: u64) -> std::time::Duration {
        std::time::Duration::from_secs(n)
    }

    #[test]
    fn peer_cache_is_bounded_expires_and_refreshes_existing_devices() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        for index in 0..MAX_SEEN_PEERS {
            assert!(remember_peer(&mut seen, fake_peer(index as u16), false, now).emit);
        }
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
        // Refreshing a device already cached neither grows the cache nor evicts.
        let refreshed = remember_peer(&mut seen, fake_peer(0), false, now + secs(1));
        assert!(!refreshed.emit && refreshed.evicted.is_none());
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
        // At capacity a newcomer evicts an older unpaired entry; the cache stays
        // at its bound and the freshly-seen device 0 survives.
        let newcomer = remember_peer(
            &mut seen,
            fake_peer(MAX_SEEN_PEERS as u16),
            false,
            now + secs(2),
        );
        assert!(newcomer.emit);
        assert!(newcomer.evicted.is_some());
        assert_ne!(newcomer.evicted, Some(fake_peer(0).device_id));
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
        assert!(seen.contains_key(&fake_peer(0).device_id));
        // Everything last seen at `now` ages out; device 0 and the newcomer stay.
        let expired = expire_seen(&mut seen, now + SEEN_TTL);
        assert_eq!(expired.len(), MAX_SEEN_PEERS - 2);
        assert_eq!(seen.len(), 2);
    }

    /// SY-6: 256 fake LAN adverts used to fill the cache and lock real paired
    /// peers out. A flood of unpaired adverts, far past the bound, must never
    /// evict a paired peer, even one that is the oldest entry in the cache.
    #[test]
    fn unpaired_flood_never_evicts_a_paired_peer() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        let paired = fake_peer(60_000);
        remember_peer(&mut seen, paired.clone(), true, now);
        for index in 0..(MAX_SEEN_PEERS - 1) {
            remember_peer(&mut seen, fake_peer(index as u16), false, now + secs(1));
        }
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
        for index in 0..1000u16 {
            let r = remember_peer(
                &mut seen,
                fake_peer(10_000 + index),
                false,
                now + secs(2 + u64::from(index)),
            );
            assert!(r.emit, "an unpaired newcomer displaces an unpaired entry");
            assert_ne!(r.evicted, Some(paired.device_id));
            assert!(seen.len() <= MAX_SEEN_PEERS);
            assert!(
                seen.contains_key(&paired.device_id),
                "paired peer evicted after {} fake adverts",
                index + 1
            );
        }
    }

    /// The real peer must still get IN while the cache is full of fakes: it
    /// evicts the OLDEST unpaired entry, and the eviction is reported so the UI
    /// row of the dropped entry can be removed.
    #[test]
    fn paired_peer_gets_in_when_full_by_evicting_the_oldest_unpaired() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        for index in 0..MAX_SEEN_PEERS {
            remember_peer(
                &mut seen,
                fake_peer(index as u16),
                false,
                now + secs(index as u64),
            );
        }
        let real = fake_peer(60_001);
        let r = remember_peer(&mut seen, real.clone(), true, now + secs(1000));
        assert!(r.emit, "the paired peer must be remembered and announced");
        assert_eq!(
            r.evicted,
            Some(fake_peer(0).device_id),
            "the oldest unpaired entry is the victim"
        );
        assert!(seen.contains_key(&real.device_id));
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
    }

    /// An unpaired advert never displaces a paired entry; with nothing unpaired
    /// to evict it is simply dropped. (A paired newcomer may displace the oldest
    /// paired entry only in this all-paired corner case.)
    #[test]
    fn all_paired_cache_rejects_unpaired_but_admits_paired() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        for index in 0..MAX_SEEN_PEERS {
            remember_peer(
                &mut seen,
                fake_peer(index as u16),
                true,
                now + secs(index as u64),
            );
        }
        let stranger = remember_peer(&mut seen, fake_peer(60_002), false, now + secs(900));
        assert!(!stranger.emit && stranger.evicted.is_none());
        assert!(!seen.contains_key(&fake_peer(60_002).device_id));
        assert_eq!(seen.len(), MAX_SEEN_PEERS);

        let friend = remember_peer(&mut seen, fake_peer(60_003), true, now + secs(901));
        assert!(friend.emit);
        assert_eq!(friend.evicted, Some(fake_peer(0).device_id));
        assert_eq!(seen.len(), MAX_SEEN_PEERS);
    }

    /// Pairing can happen after a device was first seen: a later sighting must
    /// upgrade the cached entry to paired, protecting it from then on.
    #[test]
    fn a_later_sighting_upgrades_the_paired_flag() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        let peer = fake_peer(7);
        remember_peer(&mut seen, peer.clone(), false, now);
        assert!(!seen[&peer.device_id].paired);
        remember_peer(&mut seen, peer.clone(), true, now + secs(1));
        assert!(seen[&peer.device_id].paired);
    }

    /// Security re-check round 3, LOW-1: a failed unregister must keep the
    /// registered name so a later withdraw can retry it.
    #[tokio::test]
    async fn a_failed_unregister_keeps_the_name_for_a_retry() {
        let Ok(d) = Discovery::start(DeviceId([0x33; 16])) else {
            return skip_without_mdns(
                "a_failed_unregister_keeps_the_name_for_a_retry",
                "no mdns daemon on this host",
            );
        };
        // A shut-down daemon refuses every command, which is the failure.
        // Wait (bounded) until it really refuses, so a pass or fail is for
        // the right reason.
        let _ = d.inner.daemon.shutdown();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let probe = "probe._corvux-sync._tcp.local.";
        while d.inner.daemon.unregister(probe).is_ok() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            d.inner.daemon.unregister(probe).is_err(),
            "premise: the shut-down daemon refuses an unregister"
        );
        *d.inner.registered_full_name.lock().await = Some("x._corvux-sync._tcp.local.".into());
        assert!(
            d.unannounce().await.is_err(),
            "a failed unregister is reported so the loop retries"
        );
        assert!(
            d.inner.registered_full_name.lock().await.is_some(),
            "the name survives a failed unregister"
        );
    }

    #[tokio::test]
    async fn paired_lookup_wraps_an_async_closure() {
        let known = DeviceId([9; 16]);
        let lookup = paired_lookup(move |id| async move { id == known });
        assert!(lookup(known).await);
        assert!(!lookup(DeviceId([8; 16])).await);
    }
    use super::*;

    #[test]
    fn parse_device_id_roundtrip() {
        let id = DeviceId([0xab; 16]);
        let parsed = parse_device_id(&id.as_hex()).unwrap();
        assert_eq!(parsed, id);
    }

    #[test]
    fn parse_device_id_rejects_bad_length() {
        assert!(parse_device_id("too short").is_none());
        assert!(parse_device_id(&"a".repeat(31)).is_none());
    }

    /// LAN reconnect fix: the exact TXT encoding `announce` produces --
    /// via `build_txt_properties` + a real `ServiceInfo` -- must decode
    /// back into a `DiscoveredPeer` carrying the iroh node_id + direct
    /// addrs, so `spawn_discovery_bridge` can feed
    /// `SyncEngine::feed_lan_endpoint`.
    #[test]
    fn txt_round_trip_includes_node_id_and_iroh_addrs() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x22; 16]);
        let addrs: Vec<SocketAddr> = vec![
            "192.168.1.5:4001".parse().unwrap(),
            "10.0.0.7:5000".parse().unwrap(),
        ];
        let node_id_str = "a".repeat(64); // shape of an iroh EndpointId hex string

        let txt = build_txt_properties(peer_id, 9000, &node_id_str, &addrs);
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-roundtrip",
            "corvux-test-roundtrip.local.",
            "",
            9000,
            Some(txt),
        )
        .unwrap();

        let peer = parse_peer_props(info.get_properties(), our_id, "192.168.1.5".into(), 9000)
            .unwrap()
            .expect("distinct device id must not be treated as our own advert");

        assert_eq!(peer.device_id, peer_id);
        // Automatic adverts from this build carry no names at all (review #2).
        assert_eq!(peer.display_name, "Unknown");
        assert_eq!(peer.roost_name, "");
        assert_eq!(peer.node_id.as_deref(), Some(node_id_str.as_str()));
        assert_eq!(peer.iroh_addrs, addrs);
    }

    /// iOS (2026-12-20): a native Bonjour browser hands Rust the TXT
    /// record as a plain key→value map. It must decode to exactly what the
    /// desktop `mdns-sd` path decodes for the same advert — one decoder, one
    /// set of trust filters, no Swift-side parsing.
    #[test]
    fn native_txt_map_decodes_like_the_mdns_record() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x22; 16]);
        let addrs: Vec<SocketAddr> = vec![
            "192.168.1.5:4001".parse().unwrap(),
            "[fe80::1]:4001".parse().unwrap(),
        ];
        let node_id_str = "b".repeat(64);
        let txt = build_txt_properties(peer_id, 9000, &node_id_str, &addrs);
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-native",
            "corvux-test-native.local.",
            "",
            9000,
            Some(txt.clone()),
        )
        .unwrap();
        let from_mdns = parse_peer_props(info.get_properties(), our_id, "192.168.1.5".into(), 9000)
            .unwrap()
            .unwrap();

        let native: std::collections::BTreeMap<String, String> = txt.into_iter().collect();
        let from_native = decode_lan_txt(&native, our_id, "192.168.1.5".into(), 9000)
            .unwrap()
            .unwrap();
        assert_eq!(from_native, from_mdns);

        // The same trust filters apply: our own advert is skipped, a public
        // address is dropped, and a malformed id is an error.
        let own: std::collections::BTreeMap<String, String> =
            build_txt_properties(our_id, 9000, &node_id_str, &addrs)
                .into_iter()
                .collect();
        assert_eq!(decode_lan_txt(&own, our_id, String::new(), 9000), Ok(None));
        let mut public = native.clone();
        public.insert(
            TXT_IROH_ADDRS_KEY.into(),
            "8.8.8.8:4001,10.0.0.2:4001".into(),
        );
        let peer = decode_lan_txt(&public, our_id, String::new(), 9000)
            .unwrap()
            .unwrap();
        assert_eq!(peer.iroh_addrs, vec!["10.0.0.2:4001".parse().unwrap()]);
        let mut bad = native.clone();
        bad.insert("device_id".into(), "zz".into());
        assert!(decode_lan_txt(&bad, our_id, String::new(), 9000).is_err());
    }

    /// A native map is not length-checked by a wire format the way an mDNS
    /// TXT string is (255 bytes), so the decoder bounds it itself.
    #[test]
    fn native_txt_map_is_bounded() {
        let our_id = DeviceId([0x11; 16]);
        let base: std::collections::BTreeMap<String, String> =
            build_txt_properties(DeviceId([0x22; 16]), 9000, &"c".repeat(64), &[])
                .into_iter()
                .collect();
        assert!(decode_lan_txt(&base, our_id, String::new(), 9000).is_ok());

        let mut long_value = base.clone();
        long_value.insert(TXT_IROH_ADDRS_KEY.into(), "1".repeat(TXT_MAX_STRING_BYTES));
        assert!(decode_lan_txt(&long_value, our_id, String::new(), 9000).is_err());

        let mut many_keys = base;
        for i in 0..MAX_NATIVE_TXT_KEYS {
            many_keys.insert(format!("extra{i}"), "x".into());
        }
        assert!(decode_lan_txt(&many_keys, our_id, String::new(), 9000).is_err());
    }

    /// Review 2026-12-20 (#2): the automatic advert is an ALLOWLIST. Nothing
    /// may name the device or the roost, and no fifth key may appear without
    /// a privacy decision — this record reaches every device on every network
    /// the user joins.
    #[test]
    fn automatic_advert_is_an_allowlist_without_names() {
        let our_id = DeviceId([0x11; 16]);
        let with_iroh = build_txt_properties(
            our_id,
            9000,
            &"a".repeat(64),
            &["192.168.1.5:9000".parse().unwrap()],
        );
        let keys: std::collections::BTreeSet<&str> = with_iroh.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["device_id", "port", "node_id", "iroh_addrs"])
        );
        assert_eq!(with_iroh["device_id"], our_id.as_hex());

        let without_iroh = build_txt_properties(our_id, 9000, "", &[]);
        let keys: std::collections::BTreeSet<&str> =
            without_iroh.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["device_id", "port"])
        );
    }

    /// An OLDER peer still sends the name keys. This build must keep reading
    /// them (optional, so the record is not dropped as malformed) while never
    /// sending them itself.
    #[test]
    fn an_older_peers_name_keys_are_still_read() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x55; 16]);
        let mut txt = build_txt_properties(peer_id, 9000, "", &[]);
        txt.insert("display_name".into(), "Raj's MacBook".into());
        txt.insert("roost_name".into(), "MyBrain".into());
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-older",
            "corvux-test-older.local.",
            "",
            9000,
            Some(txt),
        )
        .unwrap();
        let peer = parse_peer_props(info.get_properties(), our_id, "10.0.0.9".into(), 9000)
            .unwrap()
            .unwrap();
        assert_eq!(peer.display_name, "Raj's MacBook");
        assert_eq!(peer.roost_name, "MyBrain");
    }

    /// Audit 2026-11-28: a device with several global IPv6 addresses (phone on
    /// Wi-Fi + mobile data, PC on Wi-Fi + Ethernet) pushed `iroh_addrs` past
    /// the 255-byte TXT limit, so `ServiceInfo::new` rejected the whole announce
    /// and the device vanished from LAN discovery. It must now announce, carry
    /// its LAN addresses, and drop the public ones the receiver ignores anyway.
    #[test]
    fn announce_survives_many_global_ipv6_addresses() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x44; 16]);
        let mut addrs: Vec<SocketAddr> = (1..=6)
            .map(|n| format!("[2405:201:c027:81e{n}:c801:a539:dab8:b7df]:52012"))
            .map(|s| s.parse().unwrap())
            .collect();
        addrs.push("49.36.181.77:52011".parse().unwrap()); // public v4
        addrs.push("[fe80::5519:ce09:441:f800%13]:52012".parse().unwrap());
        addrs.push("[fd00:1234::7]:52012".parse().unwrap()); // ULA
        addrs.push("192.168.29.20:52011".parse().unwrap());
        addrs.push("192.168.29.20:52011".parse().unwrap()); // duplicate

        let untrimmed: String = addrs
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            TXT_IROH_ADDRS_KEY.len() + 1 + untrimmed.len() > TXT_MAX_STRING_BYTES,
            "fixture must reproduce the overflow"
        );

        let txt = build_txt_properties(peer_id, 9000, &"b".repeat(64), &addrs);
        for (k, v) in &txt {
            assert!(k.len() + 1 + v.len() <= TXT_MAX_STRING_BYTES, "{k} is over");
        }
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-many-v6",
            "corvux-test-many-v6.local.",
            "",
            9000,
            Some(txt),
        )
        .expect("the announce must not be rejected");
        let peer = parse_peer_props(info.get_properties(), our_id, "192.168.29.20".into(), 9000)
            .unwrap()
            .unwrap();
        let want: Vec<SocketAddr> = vec![
            "192.168.29.20:52011".parse().unwrap(),
            "[fd00:1234::7]:52012".parse().unwrap(),
            "[fe80::5519:ce09:441:f800%13]:52012".parse().unwrap(),
        ];
        assert_eq!(peer.iroh_addrs, want, "LAN only, IPv4 first, no duplicates");
    }

    /// Even an absurd number of LAN addresses must fit: whatever doesn't fit
    /// is skipped, IPv4 first, and the announce is never rejected.
    #[test]
    fn iroh_addrs_value_never_exceeds_one_txt_string() {
        let mut addrs: Vec<SocketAddr> = (1..=40)
            .map(|n| {
                format!("[fd00:aaaa:bbbb:cccc::{n:x}]:52012")
                    .parse()
                    .unwrap()
            })
            .collect();
        addrs.push("10.0.0.2:52011".parse().unwrap());
        let value = txt_iroh_addrs(&addrs);
        assert!(TXT_IROH_ADDRS_KEY.len() + 1 + value.len() <= TXT_MAX_STRING_BYTES);
        assert!(value.starts_with("10.0.0.2:52011,"), "{value}");
        assert!(txt_iroh_addrs(&[]).is_empty());
    }

    /// Audit F3: iroh's sorted set lists 10.x / 172.x virtual adapters (VPN,
    /// WSL, Hyper-V, Docker) before the real 192.168.x LAN address. With
    /// enough of them the budget fills up — the home-LAN address must still be
    /// announced, and first.
    #[test]
    fn home_lan_address_survives_many_virtual_adapters() {
        let mut addrs: Vec<SocketAddr> = (1..=14)
            .map(|n| format!("172.{}.{n}.1:52011", 16 + n).parse().unwrap())
            .collect();
        addrs.extend((1..=4).map(|n| format!("10.{n}.0.1:52011").parse::<SocketAddr>().unwrap()));
        addrs.push("192.168.29.20:52011".parse().unwrap());
        let value = txt_iroh_addrs(&addrs);
        assert!(TXT_IROH_ADDRS_KEY.len() + 1 + value.len() <= TXT_MAX_STRING_BYTES);
        assert!(value.starts_with("192.168.29.20:52011,10."), "{value}");
    }

    /// A peer that has not bound its iroh listener yet (or predates this
    /// change) omits `node_id`/`iroh_addrs` entirely. `parse_peer_props`
    /// must tolerate that -- no error, just empty iroh hints -- rather
    /// than reject the whole record.
    #[test]
    fn txt_tolerates_missing_node_id() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x33; 16]);
        let txt = build_txt_properties(peer_id, 9000, "", &[]);
        assert!(
            !txt.contains_key("node_id"),
            "empty node_id must be omitted, not sent empty"
        );
        assert!(!txt.contains_key("iroh_addrs"));

        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-missing",
            "corvux-test-missing.local.",
            "",
            9000,
            Some(txt),
        )
        .unwrap();

        let peer = parse_peer_props(info.get_properties(), our_id, "10.0.0.9".into(), 9000)
            .unwrap()
            .expect("distinct device id must not be treated as our own advert");

        assert_eq!(peer.node_id, None);
        assert!(peer.iroh_addrs.is_empty());
    }

    #[test]
    fn is_lan_addr_accepts_lan_rejects_public_and_loopback() {
        use std::net::IpAddr;
        // LAN: RFC1918 + link-local.
        for ok in ["192.168.1.5", "10.0.0.7", "172.16.3.9", "169.254.1.1"] {
            assert!(is_lan_addr(&ok.parse::<IpAddr>().unwrap()), "{ok} is LAN");
        }
        // IPv6 ULA (fc00::/7) + link-local (fe80::/10).
        assert!(is_lan_addr(&"fd12::1".parse::<IpAddr>().unwrap()));
        assert!(is_lan_addr(&"fe80::1".parse::<IpAddr>().unwrap()));
        // Not LAN: public, loopback, IPv6 loopback, public IPv6.
        for bad in ["8.8.8.8", "1.1.1.1", "127.0.0.1", "::1", "2606:4700::1111"] {
            assert!(
                !is_lan_addr(&bad.parse::<IpAddr>().unwrap()),
                "{bad} not LAN"
            );
        }
    }

    /// A LAN discovery source must never hand the dialer a public/routable
    /// address (a rogue advertiser could use it to redirect our dial
    /// off-LAN). `parse_peer_props` drops non-LAN entries from `iroh_addrs`
    /// while keeping the genuine same-Wi-Fi ones.
    #[test]
    fn parse_drops_non_lan_iroh_addrs() {
        let our_id = DeviceId([0x11; 16]);
        let peer_id = DeviceId([0x44; 16]);
        // One legit LAN addr, one attacker-supplied public addr.
        let advertised: Vec<SocketAddr> = vec![
            "192.168.1.20:4001".parse().unwrap(),
            "8.8.8.8:4001".parse().unwrap(),
        ];
        let node_id_str = "b".repeat(64);
        // Build the TXT by hand: a rogue advertiser doesn't use our encoder
        // (which now drops public addresses before sending), so the RECEIVER
        // filter is what this test must exercise.
        let mut txt = build_txt_properties(peer_id, 9000, &node_id_str, &[]);
        txt.insert(
            TXT_IROH_ADDRS_KEY.into(),
            advertised
                .iter()
                .map(|a| a.to_string())
                .chain(std::iter::once("[2001:db8::1]:4001".to_string()))
                .collect::<Vec<_>>()
                .join(","),
        );
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "corvux-test-nonlan",
            "corvux-test-nonlan.local.",
            "",
            9000,
            Some(txt),
        )
        .unwrap();

        let peer = parse_peer_props(info.get_properties(), our_id, "192.168.1.20".into(), 9000)
            .unwrap()
            .expect("distinct device id");

        assert_eq!(
            peer.iroh_addrs,
            vec!["192.168.1.20:4001".parse::<SocketAddr>().unwrap()],
            "public addr must be filtered out, LAN addr kept"
        );
    }

    /// Review #5a: an unchanged advert is re-emitted once `REEMIT_AFTER` has
    /// passed, so the engine's shorter-lived hint gets refreshed.
    #[test]
    fn an_unchanged_peer_is_re_emitted_after_reemit_after() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        assert!(remember_peer(&mut seen, fake_peer(1), true, now).emit);
        let soon = remember_peer(&mut seen, fake_peer(1), true, now + REEMIT_AFTER - secs(1));
        assert!(!soon.emit, "no churn inside the window");
        assert!(
            remember_peer(&mut seen, fake_peer(1), true, now + REEMIT_AFTER).emit,
            "emits once the last emission is REEMIT_AFTER old"
        );
        // The window restarts from that emission.
        assert!(!remember_peer(&mut seen, fake_peer(1), true, now + REEMIT_AFTER + secs(1)).emit);
    }

    /// Review #5b: after a re-browse reset the next sighting emits at once.
    #[test]
    fn a_rebrowse_reset_makes_the_next_sighting_emit() {
        let now = std::time::Instant::now();
        let mut seen = HashMap::new();
        remember_peer(&mut seen, fake_peer(1), true, now);
        assert!(!remember_peer(&mut seen, fake_peer(1), true, now + secs(1)).emit);
        reset_last_emit(&mut seen);
        assert_eq!(seen.len(), 1, "the cache is kept: no Lost for it");
        assert!(remember_peer(&mut seen, fake_peer(1), true, now + secs(2)).emit);
    }

    /// The engine's hint lives `HINT_TTL`; the browser must re-emit sooner.
    #[test]
    fn reemit_after_is_below_the_engine_hint_ttl() {
        assert!(REEMIT_AFTER < std::time::Duration::from_secs(120));
    }

    /// A real-daemon test without a daemon (or browse) proves nothing: it
    /// skips loudly, and FAILS when the runner sets `CORVUX_REQUIRE_MDNS=1`,
    /// so a host with no mDNS is never counted as a pass there.
    fn skip_without_mdns(test: &str, why: &str) {
        assert!(
            std::env::var_os("CORVUX_REQUIRE_MDNS").is_none(),
            "real mDNS required but unavailable for {test}: {why}"
        );
        eprintln!("SKIP: {test}: {why}");
    }

    /// A re-browse emits no `Lost` for cached peers, and the browse task
    /// exits cleanly after shutdown (its output channel closes).
    ///
    /// The browse is REAL, so any Corvux device advertising on the LAN while
    /// the test runs (a paired Mac or iPhone, another test daemon) lands in
    /// the same cache, and a re-browse may resolve it again and stamp a fresh
    /// `last_emit`. Every assertion is therefore about the SEEDED entry, which
    /// no daemon advertises: it must survive the re-browse, have its emit mark
    /// reset, and never be reported `Lost`.
    #[tokio::test]
    async fn rebrowse_keeps_the_cache_and_the_task_exits_after_shutdown() {
        const TEST: &str = "rebrowse_keeps_the_cache_and_the_task_exits_after_shutdown";
        let Ok(d) = Discovery::start(DeviceId([0x44; 16])) else {
            return skip_without_mdns(TEST, "no mdns daemon on this host");
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Err(e) = d.browse(tx) {
            d.shutdown().await;
            return skip_without_mdns(TEST, &format!("mdns browse: {e}"));
        }
        let seeded = DeviceId([0x55; 16]);
        d.inner.seen.lock().await.insert(
            seeded,
            SeenPeer {
                peer: fake_peer(5),
                last_seen: std::time::Instant::now(),
                paired: true,
                last_emit: Some(std::time::Instant::now()),
            },
        );
        d.rebrowse();
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        {
            let seen = d.inner.seen.lock().await;
            let entry = seen
                .get(&seeded)
                .expect("rebrowse does not drop the cached peer");
            assert!(entry.last_emit.is_none(), "emit mark reset by rebrowse");
            let live = seen.len() - 1;
            if live > 0 {
                eprintln!("note: {live} live LAN advert(s) also cached during this test");
            }
        }
        let is_seeded_lost = |ev: &DiscoveryEvent| matches!(ev, DiscoveryEvent::Lost { device_id } if *device_id == seeded);
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !is_seeded_lost(&ev),
                "no Lost for the cached peer on rebrowse"
            );
        }
        d.shutdown().await;
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                assert!(
                    !is_seeded_lost(&ev),
                    "no Lost for the cached peer on shutdown"
                );
            }
        })
        .await;
        assert!(end.is_ok(), "the browse task exits after shutdown");
    }

    /// Review #5, the half the pure tests cannot show: a re-browse makes REAL
    /// mdns-sd report a peer it already has cached and unchanged, so the
    /// engine gets a fresh hint after a wake instead of waiting for the
    /// re-emit window. Two real daemons in this process; needs LAN multicast
    /// (skips loudly without it, unless `CORVUX_REQUIRE_MDNS=1`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebrowse_re_reports_a_cached_unchanged_peer_over_real_mdns() {
        use std::time::Duration;
        fn skip(why: &str) {
            skip_without_mdns(
                "a_rebrowse_re_reports_a_cached_unchanged_peer_over_real_mdns",
                why,
            );
        }
        async fn next_found(
            rx: &mut mpsc::UnboundedReceiver<DiscoveryEvent>,
            who: DeviceId,
            bound: Duration,
        ) -> bool {
            tokio::time::timeout(bound, async {
                while let Some(ev) = rx.recv().await {
                    if matches!(&ev, DiscoveryEvent::Found(p) if p.device_id == who) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        }
        let (a_id, b_id) = (DeviceId([0x61; 16]), DeviceId([0x62; 16]));
        let (Ok(a), Ok(b)) = (Discovery::start(a_id), Discovery::start(b_id)) else {
            return skip("no mdns daemon on this host");
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Err(e) = b.browse(tx) {
            return skip(&format!("mdns browse: {e}"));
        }
        if let Err(e) = a.announce(40_123, "", &[]).await {
            return skip(&format!("mdns announce: {e}"));
        }
        if !next_found(&mut rx, a_id, Duration::from_secs(8)).await {
            a.shutdown().await;
            b.shutdown().await;
            return skip("two daemons could not see each other within 8s (no multicast?)");
        }
        // Let the first burst settle (mdns-sd resolves the advert once per
        // interface / address family, and a changed address is reported).
        // Control: once quiet, an unchanged peer is NOT reported again on its
        // own inside the re-emit window.
        let mut burst = 0;
        while next_found(&mut rx, a_id, Duration::from_secs(3)).await {
            burst += 1;
            assert!(burst < 20, "the first sighting never settled");
        }
        b.rebrowse();
        let again = next_found(&mut rx, a_id, Duration::from_secs(8)).await;
        a.shutdown().await;
        b.shutdown().await;
        assert!(again, "a re-browse did not re-report the cached peer");
    }
}

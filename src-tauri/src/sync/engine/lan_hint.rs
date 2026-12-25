//! LAN address hints (H3) and the engine-owned LAN publisher hook (H1).
//!
//! A LAN advertisement is only an ADDRESS hint for a peer we already paired
//! with. It never enrolls a device, persists trust, changes a PIN or touches a
//! stored credential: auth is still the NodeId QUIC handshake plus PIN/token.
//!
//! An advert is also UNAUTHENTICATED: anyone on the same Wi-Fi can replay a
//! paired device's ids with other addresses (security review 2026-12-20, #3).
//! So nothing here lets an advert
//!
//! - remove a route we already trust — a dial MERGES the hint with the
//!   ticket's own addresses, it never replaces them ([`SyncEngine::apply_lan_hint`]);
//! - reset a peer's reconnect backoff, or lift its retry cutoff, in the
//!   bookkeeping — a hint adds one bounded probe, it does not edit the schedule;
//! - drive a retry storm — at most one hint-triggered dial per peer per
//!   [`MIN_HINT_DIAL_GAP`], and a redirect of an in-flight dial only when the
//!   address set materially changed, at most [`MAX_HINT_REDIRECTS`] times, all
//!   inside ONE unchanged `DIAL_TIMEOUT`.
//!
//! - push the REAL address out. A hint is a bounded UNION of what adverts
//!   said (per-address last-seen time, [`HINT_TTL`] expiry, at most
//!   [`MAX_HINT_UNION`] addresses, oldest last-seen evicted first), and the
//!   address lookup is fed that union. A newer advert therefore ADDS to the
//!   hint; it does not replace it, so an attacker replaying a paired peer's
//!   ids with fake addresses after every real advert (security review
//!   2026-12-20, #6) cannot blank the real one out.
//!
//! Remaining bound, stated honestly: a flood of more than [`MAX_HINT_UNION`]
//! DISTINCT fake addresses inside one [`HINT_TTL`] can still evict the real
//! address (the oldest goes first, and the real one is refreshed only by the
//! peer's own adverts). The cost to the attacker is bounded too: the dial
//! budget above allows at most one extra dial per peer per
//! [`MIN_HINT_DIAL_GAP`], and the ticket's own addresses are still merged in,
//! so a peer whose ticket is good is unaffected.
//!
//! Hints are per-roost (the table lives in the per-roost engine) and are
//! dropped on unpair.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use iroh::{Endpoint, EndpointAddr as NodeAddr, EndpointId, Watcher as _};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::sync::discovery::publish::{run_publish_loop, LanPublisher};
use crate::sync::identity::DeviceId;

use super::engine::{retire_publish_task, SyncEngine};
use super::state::PeerConnectionState;

/// A hint older than this is ignored (the ticket's own addresses win again).
pub(super) const HINT_TTL: Duration = Duration::from_secs(120);
/// Minimum gap between two hint-triggered dials of the same peer — a fresh
/// probe, or a redirect of the one in flight. This is the whole anti-storm
/// budget for an advertiser: a spoofed flood can cost at most one QUIC dial
/// per peer per window, however many adverts it sends.
const MIN_HINT_DIAL_GAP: Duration = Duration::from_secs(30);
/// Cap on addresses taken from one advert.
const MAX_HINT_ADDRS: usize = 8;
/// Cap on the union of addresses held for one peer across adverts.
pub(super) const MAX_HINT_UNION: usize = 24;
/// Minimum gap between two LAN-publication refreshes (wake / focus /
/// Reconnect). Address changes do not need a refresh: the publish loop reacts
/// to its own address stream.
pub(super) const LAN_REFRESH_MIN_GAP: Duration = Duration::from_secs(30);

/// Is a LAN refresh due, given the last one? Wall clock on purpose: a
/// monotonic `Instant` stops while an Apple device sleeps, so a wake right
/// after a pre-sleep focus would look throttled. A clock that stepped back
/// (`last` in the future) never blocks a refresh.
fn refresh_due(last: Option<std::time::SystemTime>, now: std::time::SystemTime) -> bool {
    match last {
        None => true,
        Some(last) => now
            .duration_since(last)
            .map_or(true, |gap| gap >= LAN_REFRESH_MIN_GAP),
    }
}
/// Cap on the merged dial target (hint + the ticket's own addresses).
const MAX_DIAL_ADDRS: usize = 32;
/// Cap on tracked peers (paired peers only, so this is a belt-and-braces bound).
const MAX_HINT_PEERS: usize = 64;
/// How many times one in-flight dial may be restarted by a newer hint.
pub(super) const MAX_HINT_REDIRECTS: u32 = 3;
/// How often the publish loop re-checks whether this roost has a paired peer
/// (see [`SyncEngine::spawn_lan_publish`]). Pairings are also poked in
/// immediately on unpair, so this only bounds the lag after a FIRST pair.
pub(super) const LAN_PAIRED_RECHECK: Duration = Duration::from_secs(15);

/// What [`SyncEngine::on_lan_advert`] did with an advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanHintOutcome {
    Stopped,
    NotPaired,
    BindingMismatch,
    NoLanAddrs,
    /// Address recorded; peer is already connected, so nothing else to do.
    Fed,
    /// A dial was in flight and the address set changed; it was restarted
    /// onto the merged target.
    Redirected,
    /// Recorded, but a hint-triggered dial just ran for this peer; nothing
    /// else until the gap has passed.
    RateLimited,
    /// Recorded, but the address set is the one already in use; nothing to do.
    Unchanged,
    /// Recorded for the next dial; a handshake is already running.
    Deferred,
    /// Recorded, but our own endpoint is not bound, so no dial was started.
    NoEndpoint,
    /// Recorded, but this peer's record has no saved ticket or PIN to dial
    /// with (it only ever connected TO us). The peer's own dial is the way
    /// back, exactly as for the reconnect supervisor, which skips the same
    /// records.
    NoRedialCreds,
    /// Recorded, and one prompt dial was started.
    Dialed,
}

struct HintEntry {
    /// Union of advertised addresses, each with the time an advert last
    /// carried it. Bounded by [`MAX_HINT_UNION`]; entries older than
    /// [`HINT_TTL`] are dropped.
    addrs: BTreeMap<SocketAddr, Instant>,
    /// When the last advert arrived. `None` for an entry that only exists to
    /// hand out a wake handle: such an entry holds no address evidence and is
    /// never a fresh hint. (It must NOT be spelled `Instant::now() - HINT_TTL`:
    /// Windows clocks `Instant` from boot, so that subtraction PANICS during
    /// the first two minutes after the PC starts — exactly when a paired
    /// desktop autostarts — and release builds abort on it. Review #1.)
    at: Option<Instant>,
    /// NodeId of the last advert, to retract what it fed the address lookup.
    node: Option<EndpointId>,
    /// Bumped whenever an advert changes the address set. A dial compares it
    /// to decide whether a wake carries anything new.
    gen: u64,
    /// When the last hint-triggered dial (probe or redirect) was allowed.
    last_dial: Option<Instant>,
    notify: Arc<Notify>,
}

impl HintEntry {
    fn is_fresh(t: Instant, now: Instant) -> bool {
        // Saturating: a clock that went backwards reads as "just now".
        now.saturating_duration_since(t) < HINT_TTL
    }

    /// The unexpired part of the union.
    fn fresh_addrs(&self, now: Instant) -> BTreeSet<SocketAddr> {
        self.addrs
            .iter()
            .filter(|(_, t)| Self::is_fresh(**t, now))
            .map(|(a, _)| *a)
            .collect()
    }

    /// Fold one advert's addresses into the union. Returns
    /// `(changed, returning)`: `changed` = the union gained an address it did
    /// not hold; `returning` = it held no fresh address before this advert.
    fn merge(&mut self, set: &BTreeSet<SocketAddr>, now: Instant) -> (bool, bool) {
        let returning = !self.addrs.values().any(|t| Self::is_fresh(*t, now));
        self.addrs.retain(|_, t| Self::is_fresh(*t, now));
        let mut changed = false;
        for a in set {
            if self.addrs.insert(*a, now).is_none() {
                changed = true;
            }
        }
        while self.addrs.len() > MAX_HINT_UNION {
            // Oldest last-seen first; among equals, one this advert did not carry.
            let victim = self
                .addrs
                .iter()
                .min_by_key(|(a, t)| (**t, set.contains(*a)))
                .map(|(a, _)| *a);
            match victim {
                Some(a) => {
                    self.addrs.remove(&a);
                }
                None => break,
            }
        }
        (changed, returning)
    }
}

#[derive(Default)]
pub(super) struct HintTable {
    peers: HashMap<DeviceId, HintEntry>,
}

impl SyncEngine {
    /// Install (or clear) the LAN publisher and (re)start the publish loop for
    /// an endpoint that is already bound.
    pub async fn set_lan_publisher(&self, publisher: Option<Arc<dyn LanPublisher>>) {
        // SYN-B6: serialize against stop() and rebinds.
        let _life = self.inner.lifecycle.lock().await;
        let incoming = publisher.clone();
        let previous = std::mem::replace(
            &mut *self
                .inner
                .lan_publisher
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            publisher,
        );
        let mut guard = self.inner.iroh_listen_state.lock().await;
        if let Some(state) = guard.as_mut() {
            retire_publish_task(state.publish_task.take()).await;
        }
        // Whatever the old publisher registered, only the old publisher can
        // take down: no later loop will (it publishes through the new one, or
        // there is none). So withdraw it here unless the same instance is
        // being put back (security re-check, NEW-2; code review round 3).
        if let Some(old) = previous {
            let same = incoming.as_ref().is_some_and(|new| Arc::ptr_eq(new, &old));
            if !same {
                if let Err(e) = old.withdraw().await {
                    warn!(error = %e, "lan: withdrawing the replaced publisher failed");
                }
            }
        }
        if self.is_stopped() {
            return;
        }
        if let Some(state) = guard.as_mut() {
            state.publish_task = self.spawn_lan_publish(&state.endpoint);
        }
    }

    /// Re-publish our LAN advert from scratch (M1). Called on wake / foreground /
    /// network change / manual Reconnect: the OS or mDNS daemon may have dropped
    /// the registration while our address set never changed, so the loop's
    /// dedupe alone would never re-register it. No-op without a bound endpoint
    /// or publisher, and on a stopped engine.
    ///
    /// Throttled to one refresh per [`LAN_REFRESH_MIN_GAP`]: every window focus
    /// calls this, and each refresh makes peers see the advert go and come back
    /// (review #8). A skipped refresh loses nothing: address changes still
    /// reach the loop through its own address stream. The gap is wall time
    /// ([`refresh_due`]), so a wake after a long sleep is never throttled by a
    /// focus from before the sleep.
    pub(crate) async fn refresh_lan_publication(&self) {
        {
            let _life = self.inner.lifecycle.lock().await;
            if self.is_stopped() {
                return;
            }
            let mut guard = self.inner.iroh_listen_state.lock().await;
            let Some(state) = guard.as_mut() else {
                return;
            };
            // Check and stamp in ONE step under `lifecycle`, so a focus and a
            // wake arriving together cannot both pass (review S3).
            {
                let mut last = self
                    .inner
                    .lan_refreshed_at
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let now = std::time::SystemTime::now();
                if !refresh_due(*last, now) {
                    return;
                }
                *last = Some(now);
            }
            // Wait for the old loop to stop before the new one plans: an
            // announce it was part-way through must not land after the new
            // loop's withdraw (security re-check, NEW-1).
            retire_publish_task(state.publish_task.take()).await;
            state.publish_task = self.spawn_lan_publish(&state.endpoint);
        }
        // Also re-query the LAN, so a peer that came back is seen at once
        // (review #5). Outside the engine locks: the publisher is foreign code.
        if let Some(p) = self.lan_publisher() {
            p.refresh().await;
        }
    }

    /// The platform took our LAN registration down while the app stayed up
    /// (iOS can). Wake the publish loop, which asks the publisher and
    /// registers again although no address changed. Deliberately not
    /// throttled like [`Self::refresh_lan_publication`], whose 30 s gap would
    /// leave the advert down: the loop bounds repeats itself.
    // Only the iOS bridge calls it outside tests.
    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    pub(crate) fn on_lan_registration_stopped(&self) {
        self.poke_lan_publish();
    }

    /// Ask the publish loop to re-evaluate right now (instead of waiting for
    /// its next tick). Used when the pairing set changes in a way the loop
    /// must react to promptly: unpairing the last peer withdraws the advert.
    pub(super) fn poke_lan_publish(&self) {
        self.inner.lan_poke.notify_one();
    }

    /// True when this roost has at least one paired device.
    ///
    /// Privacy gate for automatic publication (review 2026-12-20): a
    /// device with nothing to reconnect to has no reason to be on the LAN at
    /// all, so it announces nothing. A fresh install on café Wi-Fi stays dark.
    pub(super) async fn has_paired_peers(&self) -> bool {
        !self.inner.peer_store.lock().await.is_empty()
    }

    /// Take our LAN advert down through the installed publisher. For a
    /// listener teardown (rebind, dead listener): the old port is gone, and if
    /// the replacement bind then fails no loop is left to withdraw it
    /// (security re-check, NEW-2). Idempotent; a new loop republishes.
    pub(super) async fn withdraw_lan_advert(&self) {
        if let Some(p) = self.lan_publisher() {
            if let Err(e) = p.withdraw().await {
                // No loop is left to retry; the next bind's loop re-plans.
                warn!(error = %e, "lan: withdraw on listener teardown failed");
            }
        }
    }

    fn lan_publisher(&self) -> Option<Arc<dyn LanPublisher>> {
        self.inner
            .lan_publisher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Start the publish loop for `endpoint` if a publisher is installed. One
    /// owner for every bind and rebind: the caller stores the handle in
    /// `IrohListenState`, so it dies with the endpoint.
    ///
    /// The loop sees the endpoint's LAN addresses only while [`Self::has_paired_peers`]
    /// holds; with none it sees an EMPTY set, which withdraws an advert that
    /// was already registered. It re-evaluates when the endpoint's addresses
    /// change, when something pokes it (unpair), and every
    /// [`LAN_PAIRED_RECHECK`] — the peer registry has no single choke point
    /// (dial side, accept side and the IPC layer all write it), so a tick is
    /// what keeps the gate honest however a pairing came and went.
    pub(super) fn spawn_lan_publish(&self, endpoint: &Endpoint) -> Option<JoinHandle<()>> {
        let publisher = self.lan_publisher()?;
        let node_id = endpoint.id().to_string();
        let endpoint = endpoint.clone();
        let engine = self.clone();
        let poke = Arc::clone(&self.inner.lan_poke);
        Some(self.spawn_tracked(move |token| async move {
            let address_changes = endpoint.watch_addr().stream().map(|_: NodeAddr| ());
            let ticks = futures_util::stream::unfold(
                tokio::time::interval(LAN_PAIRED_RECHECK),
                |mut every| async move {
                    every.tick().await;
                    Some(((), every))
                },
            );
            let pokes = futures_util::stream::unfold(poke, |poke: Arc<Notify>| {
                let wait = Arc::clone(&poke);
                async move {
                    wait.notified().await;
                    Some(((), poke))
                }
            });
            let wakes = futures_util::stream::select(
                address_changes,
                futures_util::stream::select(ticks, pokes),
            );
            let stream = wakes
                .then(move |()| {
                    let (engine, endpoint) = (engine.clone(), endpoint.clone());
                    async move {
                        if engine.has_paired_peers().await {
                            endpoint
                                .addr()
                                .ip_addrs()
                                .copied()
                                .collect::<Vec<SocketAddr>>()
                        } else {
                            Vec::new()
                        }
                    }
                })
                .boxed();
            tokio::select! {
                _ = token.cancelled() => {}
                _ = run_publish_loop(node_id, stream, publisher) => {}
            }
        }))
    }

    /// A peer advertised itself on the LAN.
    pub async fn on_lan_advert(
        &self,
        device_id: DeviceId,
        node_id: EndpointId,
        addrs: Vec<SocketAddr>,
    ) -> LanHintOutcome {
        self.on_lan_advert_at(device_id, node_id, addrs, Instant::now())
            .await
    }

    /// [`Self::on_lan_advert`] with the clock injected, so a test can age a
    /// hint without sleeping for [`HINT_TTL`].
    pub(super) async fn on_lan_advert_at(
        &self,
        device_id: DeviceId,
        node_id: EndpointId,
        addrs: Vec<SocketAddr>,
        now: Instant,
    ) -> LanHintOutcome {
        if self.is_stopped() {
            return LanHintOutcome::Stopped;
        }
        if !self.is_paired(device_id).await {
            return LanHintOutcome::NotPaired;
        }
        if crate::sync::transport::iroh::verify_node_device_binding(device_id, node_id).is_err() {
            return LanHintOutcome::BindingMismatch;
        }
        let set: BTreeSet<SocketAddr> = crate::sync::discovery::publish::lan_addr_set(&addrs)
            .into_iter()
            .take(MAX_HINT_ADDRS)
            .collect();
        if set.is_empty() {
            return LanHintOutcome::NoLanAddrs;
        }

        let (notify, changed, returning) = {
            let mut table = self
                .inner
                .lan_hints
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !table.peers.contains_key(&device_id) && table.peers.len() >= MAX_HINT_PEERS {
                // Drop the stalest entry rather than growing. An entry with no
                // advert yet sorts first, so a wake-only slot is the victim.
                if let Some(oldest) = table
                    .peers
                    .iter()
                    .min_by_key(|(_, e)| e.at)
                    .map(|(d, _)| *d)
                {
                    table.peers.remove(&oldest);
                }
            }
            let e = table.peers.entry(device_id).or_insert_with(|| HintEntry {
                addrs: BTreeMap::new(),
                at: None,
                node: None,
                gen: 0,
                last_dial: None,
                notify: Arc::new(Notify::new()),
            });
            let (changed, returning) = e.merge(&set, now);
            e.at = Some(now);
            e.node = Some(node_id);
            if changed {
                e.gen += 1;
            }
            // Feed the whole unexpired union, not just this advert: a later
            // (possibly spoofed) advert must not replace the real address in
            // the lookup either (review #6).
            self.feed_lan_endpoint(node_id, e.fresh_addrs(now));
            (Arc::clone(&e.notify), changed, returning)
        };

        if self.inner.peers.read().await.contains_key(&device_id) {
            return LanHintOutcome::Fed;
        }
        let state = self.inner.peer_states.read().await.get(&device_id).cloned();
        match state {
            // A wake is useful only while the dial is still choosing where to
            // go, and only if the advert says something the dial does not
            // already know. A repeated (e.g. replayed) advert must not restart
            // it: each restart throws away the handshake progress so far.
            Some(PeerConnectionState::Dialing) => {
                if !changed {
                    return LanHintOutcome::Unchanged;
                }
                if !self.take_hint_dial_slot(device_id, now) {
                    return LanHintOutcome::RateLimited;
                }
                notify.notify_one();
                return LanHintOutcome::Redirected;
            }
            Some(PeerConnectionState::Handshaking) => return LanHintOutcome::Deferred,
            _ => {}
        }
        // An idle peer is dialled promptly only for news: the union gained an
        // address, or the peer is RETURNING (its hint had gone stale). The
        // browser re-emits an unchanged advert every REEMIT_AFTER; for a peer
        // whose hint was already fresh that only refreshes the hint, and the
        // supervisor's normal redials pick it up via `apply_lan_hint`.
        if !changed && !returning {
            return LanHintOutcome::Unchanged;
        }
        if self.inner.iroh_listen_state.lock().await.is_none() {
            // Do not lazily bind (with the peer's PIN) from an advertisement.
            return LanHintOutcome::NoEndpoint;
        }
        let Some(record) = self.inner.peer_store.lock().await.get(device_id).cloned() else {
            return LanHintOutcome::NotPaired;
        };
        // Same filter as the reconnect supervisor: an inbound-only record
        // cannot be dialled, and trying would mark the peer "re-pair needed"
        // on every advert (code review, finding 1). Checked before the slot
        // so it is not spent on a dial that cannot happen.
        if record.last_known_addr.is_none() || record.last_known_pin.is_none() {
            return LanHintOutcome::NoRedialCreds;
        }
        if !self.take_hint_dial_slot(device_id, now) {
            return LanHintOutcome::RateLimited;
        }
        // One prompt dial. This deliberately touches NO reconnect bookkeeping:
        // the supervisor's schedule, the attempt count and the anti-flap
        // streak are left exactly as they were. A peer parked at the retry
        // cutoff still gets this bounded attempt (the probe bypasses the
        // schedule, it does not edit it), and a failed probe is accounted by
        // `set_peer_state` like any other failed dial.
        self.dial_peer_record(record).await;
        LanHintOutcome::Dialed
    }

    /// Spend this peer's hint-triggered dial slot, if the gap has passed.
    fn take_hint_dial_slot(&self, device: DeviceId, now: Instant) -> bool {
        let mut table = self
            .inner
            .lan_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(e) = table.peers.get_mut(&device) else {
            return false;
        };
        if gap_open(e.last_dial, now) {
            e.last_dial = Some(now);
            true
        } else {
            false
        }
    }

    /// Current address-set generation of `device`'s hint (0 = no hint yet).
    pub(super) fn hint_generation(&self, device: DeviceId) -> u64 {
        self.inner
            .lan_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peers
            .get(&device)
            .map_or(0, |e| e.gen)
    }

    /// Fresh LAN hint for `device`, if any.
    fn fresh_hint(&self, device: DeviceId) -> Option<BTreeSet<SocketAddr>> {
        let now = Instant::now();
        let table = self
            .inner
            .lan_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let e = table.peers.get(&device)?;
        let fresh = e.fresh_addrs(now);
        (!fresh.is_empty()).then_some(fresh)
    }

    /// The address to dial: the ticket's relay URLs, then the ticket's own
    /// direct addresses MERGED with a fresh LAN hint (hint first, deduped).
    ///
    /// The hint adds candidates, it never removes any: an advert is
    /// unauthenticated, so letting it replace the ticket would let anyone on
    /// the Wi-Fi steer a dial away from a perfectly good stored address
    /// (review #3). The hint itself is a bounded union of recent adverts, so a
    /// spoofed advert cannot push the real address out either (review #6).
    /// When the ticket is the stale one — the cold-restart case —
    /// the hint's address simply wins the race.
    pub(super) fn apply_lan_hint(&self, device: DeviceId, peer: &NodeAddr) -> NodeAddr {
        let hint = self.fresh_hint(device);
        let mut out = NodeAddr::new(peer.id);
        for url in peer.relay_urls() {
            out = out.with_relay_url(url.clone());
        }
        let mut seen: BTreeSet<SocketAddr> = BTreeSet::new();
        for a in hint
            .iter()
            .flat_map(|h| h.iter())
            .copied()
            .chain(peer.ip_addrs().copied())
        {
            if seen.len() >= MAX_DIAL_ADDRS {
                break;
            }
            if seen.insert(a) {
                out = out.with_ip_addr(a);
            }
        }
        out
    }

    /// Forget everything an advert told us about `device`: the hint and the
    /// entry it fed the address lookup. Called on unpair — an unpaired device
    /// must not keep a route in our dialer.
    pub(super) fn clear_lan_hint(&self, device: DeviceId) {
        let node = self
            .inner
            .lan_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .peers
            .remove(&device)
            .and_then(|e| e.node);
        if let Some(node) = node {
            self.inner.lan_lookup.remove_endpoint_info(node);
        }
    }

    /// Wake handle for an in-flight dial to `device`.
    pub(super) fn hint_notify(&self, device: DeviceId) -> Arc<Notify> {
        let mut table = self
            .inner
            .lan_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !table.peers.contains_key(&device) && table.peers.len() >= MAX_HINT_PEERS {
            return Arc::new(Notify::new());
        }
        let e = table.peers.entry(device).or_insert_with(|| HintEntry {
            addrs: BTreeMap::new(),
            // No advert yet, so no timestamp: `None` is never a fresh hint.
            at: None,
            node: None,
            gen: 0,
            last_dial: None,
            notify: Arc::new(Notify::new()),
        });
        Arc::clone(&e.notify)
    }
}

/// Whether a hint-triggered dial may run at `now`, given when the last one
/// was allowed. `None` = never dialled from a hint.
fn gap_open(last: Option<Instant>, now: Instant) -> bool {
    // Saturating: a clock that went backwards keeps the slot taken.
    last.is_none_or(|t| now.saturating_duration_since(t) >= MIN_HINT_DIAL_GAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hint_triggered_dial_is_allowed_once_per_gap() {
        let t0 = Instant::now();
        assert!(gap_open(None, t0), "a first hint-triggered dial is allowed");
        assert!(!gap_open(
            Some(t0),
            t0 + MIN_HINT_DIAL_GAP - Duration::from_millis(1)
        ));
        assert!(gap_open(Some(t0), t0 + MIN_HINT_DIAL_GAP));
    }

    #[test]
    fn a_clock_that_went_backwards_keeps_the_slot_taken() {
        let t0 = Instant::now();
        assert!(!gap_open(
            Some(t0),
            t0.checked_sub(Duration::from_secs(5)).unwrap_or(t0)
        ));
    }

    /// Code review: the refresh throttle counts WALL time. A monotonic
    /// `Instant` stops while an Apple device sleeps, so "focus, sleep an hour,
    /// wake" looked like "two refreshes a few seconds apart" and the wake's
    /// re-publish / re-browse was skipped — the exact case M1 exists for.
    #[test]
    fn the_refresh_throttle_uses_the_wall_clock() {
        use std::time::SystemTime;
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(refresh_due(None, t), "a first refresh always runs");
        assert!(!refresh_due(Some(t), t + Duration::from_secs(29)));
        assert!(refresh_due(Some(t), t + LAN_REFRESH_MIN_GAP));
        assert!(
            refresh_due(Some(t), t - Duration::from_secs(5)),
            "a clock that stepped back never blocks a refresh"
        );
    }

    fn set_of(list: &[&str]) -> BTreeSet<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    fn empty_entry() -> HintEntry {
        HintEntry {
            addrs: BTreeMap::new(),
            at: None,
            node: None,
            gen: 0,
            last_dial: None,
            notify: Arc::new(Notify::new()),
        }
    }

    #[test]
    fn a_newer_advert_adds_to_the_hint_it_does_not_replace_it() {
        let t0 = Instant::now();
        let mut e = empty_entry();
        let (changed, returning) = e.merge(&set_of(&["192.168.1.5:1"]), t0);
        assert!(
            changed && returning,
            "first advert: new, and the peer is returning"
        );
        let spoof = t0 + Duration::from_secs(1);
        let (changed, returning) = e.merge(&set_of(&["10.9.9.9:9"]), spoof);
        assert!(changed && !returning);
        assert_eq!(
            e.fresh_addrs(spoof),
            set_of(&["192.168.1.5:1", "10.9.9.9:9"]),
            "the real address survives a later advert"
        );
        // The same advert again gains nothing.
        let (changed, returning) =
            e.merge(&set_of(&["10.9.9.9:9"]), spoof + Duration::from_secs(1));
        assert!(!changed && !returning);
    }

    #[test]
    fn hint_addresses_expire_individually_after_the_ttl() {
        let t0 = Instant::now();
        let mut e = empty_entry();
        e.merge(&set_of(&["192.168.1.5:1"]), t0);
        e.merge(&set_of(&["192.168.1.6:1"]), t0 + Duration::from_secs(100));
        let later = t0 + HINT_TTL + Duration::from_secs(1);
        assert_eq!(e.fresh_addrs(later), set_of(&["192.168.1.6:1"]));
        // Everything stale: the next advert is "returning" and re-adds.
        let much_later = later + HINT_TTL;
        let (changed, returning) = e.merge(&set_of(&["192.168.1.6:1"]), much_later);
        assert!(changed && returning);
    }

    #[test]
    fn the_union_is_capped_and_evicts_the_oldest_last_seen_first() {
        let t0 = Instant::now();
        let mut e = empty_entry();
        for i in 0..MAX_HINT_UNION {
            let one = set_of(&[&format!("10.0.0.{}:1", i + 1)]);
            e.merge(&one, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(e.addrs.len(), MAX_HINT_UNION);
        let newest = set_of(&["10.0.1.1:1"]);
        e.merge(&newest, t0 + Duration::from_secs(1));
        assert_eq!(e.addrs.len(), MAX_HINT_UNION, "still bounded");
        assert!(
            !e.addrs.contains_key(&"10.0.0.1:1".parse().unwrap()),
            "oldest evicted"
        );
        assert!(e.addrs.contains_key(&"10.0.1.1:1".parse().unwrap()));
    }
}

//! Cold-restart recovery over REAL iroh QUIC.
//!
//! Incident: after BOTH devices of a paired pair restart, each one's stored
//! ticket names the other's OLD UDP port. iroh 1.0.1 has no LAN discovery, so
//! the only way back without the internet is for each side to publish its new
//! address on the LAN and for the other side to act on it promptly. These tests
//! restart two real engines (same identities and state, new UDP ports) and
//! prove the pair reconnects in bounded time.
//!
//! The startup path is the PRODUCTION one: [`autostart`] calls
//! `SyncEngine::resume_after_init` (what `sync_try_autostart` calls), and
//! adverts reach an engine as `DiscoveryEvent::Found` through
//! `SyncEngine::on_discovery_event` (what the discovery bridge calls). The
//! real-mDNS test also goes through `SyncEngine::start_lan_discovery`.
//!
//! The double for most tests is [`SimLan`], a stand-in for mDNS. It forwards
//! to the other engine EXACTLY what the production publish loop hands its
//! `LanPublisher`, as a `DiscoveryEvent`, and — like a real mDNS browser —
//! replays the adverts that are already live to a device that joins late. With
//! `lan = None` nothing is published: the negative control.
//!
//! Raw logs and device reports stay out of Git; these tests print only counts
//! and timings.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use tempfile::{tempdir, TempDir};

    use crate::sync::crypto::pairing::Pin;
    use crate::sync::discovery::publish::{lan_addr_set, BoxFut, LanAdvert, LanPublisher};
    use crate::sync::discovery::{DiscoveredPeer, Discovery, DiscoveryEvent};
    use crate::sync::engine::SyncEngine;
    use crate::sync::error::SyncResult;
    use crate::sync::identity::{DeviceId, Identity};
    use crate::sync::transport::iroh::decode_ticket;
    use crate::sync::transport::tcp_tls::TlsIdentity;

    /// Well under `DIAL_TIMEOUT` (20 s) and the 15 s supervisor tick, so a pass
    /// cannot be explained by "the stale dial finally timed out and retried".
    const RECOVERY_BOUND: Duration = Duration::from_secs(12);

    // ── a pretend LAN (mDNS) ────────────────────────────────────────────────

    #[derive(Default)]
    struct SimLan {
        engines: Mutex<HashMap<DeviceId, SyncEngine>>,
        adverts: Mutex<HashMap<DeviceId, LanAdvert>>,
        /// Number of `publish` calls seen, for the "published at all" asserts.
        publishes: Mutex<u32>,
    }

    struct SimPublisher {
        lan: Arc<SimLan>,
        me: DeviceId,
    }

    impl LanPublisher for SimPublisher {
        fn publish<'a>(&'a self, ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                *self.lan.publishes.lock().unwrap() += 1;
                self.lan.adverts.lock().unwrap().insert(self.me, ad.clone());
                let others: Vec<SyncEngine> = self
                    .lan
                    .engines
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(d, _)| **d != self.me)
                    .map(|(_, e)| e.clone())
                    .collect();
                let ev = found_event(self.me, ad);
                for e in others {
                    e.on_discovery_event(&ev).await;
                }
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                self.lan.adverts.lock().unwrap().remove(&self.me);
                Ok(())
            })
        }
    }

    /// What the mDNS browser would hand the bridge for this advert.
    fn found_event(device: DeviceId, ad: &LanAdvert) -> DiscoveryEvent {
        DiscoveryEvent::Found(DiscoveredPeer {
            device_id: device,
            display_name: "Unknown".into(),
            roost_name: String::new(),
            addr: ad
                .addrs
                .first()
                .map(|a| a.ip().to_string())
                .unwrap_or_default(),
            port: ad.port,
            node_id: Some(ad.node_id.clone()),
            iroh_addrs: ad.addrs.clone(),
        })
    }

    impl SimLan {
        /// An engine comes up on this LAN: it starts publishing through us and
        /// "browses" — i.e. is told about every advert that is already live.
        async fn join(self: &Arc<Self>, engine: &SyncEngine) {
            let me = engine.identity().device_id();
            self.engines.lock().unwrap().insert(me, engine.clone());
            engine
                .set_lan_publisher(Some(Arc::new(SimPublisher {
                    lan: self.clone(),
                    me,
                })))
                .await;
            let live: Vec<(DeviceId, LanAdvert)> = self
                .adverts
                .lock()
                .unwrap()
                .iter()
                .map(|(d, a)| (*d, a.clone()))
                .collect();
            for (d, ad) in live {
                engine.on_discovery_event(&found_event(d, &ad)).await;
            }
        }

        /// A device that quit takes its advert and its handle off the LAN.
        fn leave(&self, device: DeviceId) {
            self.engines.lock().unwrap().remove(&device);
            self.adverts.lock().unwrap().remove(&device);
        }
    }

    // ── two devices that persist across restarts ────────────────────────────

    struct Device {
        roost_root: std::path::PathBuf,
        app_data: TempDir,
        _roost: TempDir,
        pin: Pin,
    }

    fn device(pin: &str) -> Device {
        let roost = tempdir().unwrap();
        // Same fixed roost name on both devices (the handshake checks it).
        let roost_root = roost.path().join("test-roost");
        std::fs::create_dir_all(&roost_root).unwrap();
        Device {
            roost_root,
            app_data: tempdir().unwrap(),
            _roost: roost,
            pin: Pin::parse(pin).unwrap(),
        }
    }

    /// A process start: same identity and sync state, brand-new UDP socket.
    fn boot(d: &Device) -> SyncEngine {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = Arc::new(Identity::load_or_create(d.app_data.path()).unwrap());
        let tls = Arc::new(TlsIdentity::generate().unwrap());
        let engine = SyncEngine::new(
            d.roost_root.clone(),
            d.app_data.path().join("sync-state"),
            None,
            identity,
            tls,
            "test-device".into(),
        )
        .unwrap();
        engine.set_relay_disabled(true);
        engine
    }

    /// What `sync_try_autostart` does after `sync_init`, through the same
    /// engine method: `resume_after_init` (listener with the saved PIN, then
    /// redial every known peer). `hosting = false` is a device that only ever
    /// paired by scanning and has no hosting PIN.
    async fn autostart_as(d: &Device, lan: Option<&Arc<SimLan>>, hosting: bool) -> SyncEngine {
        let engine = boot(d);
        if let Some(lan) = lan {
            lan.join(&engine).await;
        }
        engine
            .resume_after_init(hosting.then(|| d.pin.clone()))
            .await;
        engine
    }

    async fn autostart(d: &Device, lan: Option<&Arc<SimLan>>) -> SyncEngine {
        autostart_as(d, lan, true).await
    }

    async fn wait_for_ticket(engine: &SyncEngine) -> String {
        let found = Mutex::new(None::<String>);
        let ok = wait_until(Duration::from_secs(30), || async {
            if let Ok(t) = engine.iroh_pairing_ticket().await {
                if decode_ticket(&t)
                    .map(|a| a.ip_addrs().next().is_some())
                    .unwrap_or(false)
                {
                    *found.lock().unwrap() = Some(t.to_string());
                    return true;
                }
            }
            false
        })
        .await;
        assert!(ok, "iroh endpoint never advertised a direct address");
        let t = found.lock().unwrap().take();
        t.unwrap()
    }

    async fn is_connected(e: &SyncEngine, peer: DeviceId) -> bool {
        e.inner.peers.read().await.contains_key(&peer)
    }

    async fn both_connected(a: &SyncEngine, b: &SyncEngine) -> bool {
        is_connected(a, b.identity().device_id()).await
            && is_connected(b, a.identity().device_id()).await
    }

    async fn wait_both_connected(
        a: &SyncEngine,
        b: &SyncEngine,
        bound: Duration,
    ) -> Option<Duration> {
        let t0 = Instant::now();
        wait_until(bound, || async { both_connected(a, b).await })
            .await
            .then(|| t0.elapsed())
    }

    fn ports(ticket: &str) -> BTreeSet<u16> {
        decode_ticket(ticket)
            .unwrap()
            .ip_addrs()
            .map(SocketAddr::port)
            .collect()
    }

    /// First pairing, exactly as the IPC layer does it (QR dial with a
    /// reconnect offer, then the dialer persists the ticket). Returns the two
    /// tickets each side now holds for the other, then shuts both down.
    async fn first_pair(a: &Device, b: &Device) -> (String, String) {
        let (ticket_a, ticket_b) = first_pair_as(a, b, true).await;
        (ticket_a.unwrap(), ticket_b)
    }

    /// [`first_pair`], optionally with A as a pure JOINER: A scanned B's QR and
    /// never hosted, so it has no hosting PIN and binds its iroh endpoint
    /// lazily inside its first dial (`ensure_iroh_endpoint`). Returns A's old
    /// ticket only when A hosted.
    async fn first_pair_as(a: &Device, b: &Device, a_hosts: bool) -> (Option<String>, String) {
        let ea = boot(a);
        let eb = boot(b);
        if a_hosts {
            ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        }
        eb.start_listening_iroh(b.pin.clone()).await.unwrap();
        eb.open_enrollment_window();
        let ticket_b = wait_for_ticket(&eb).await;
        let ticket_a = if a_hosts {
            Some(wait_for_ticket(&ea).await)
        } else {
            None
        };
        let offer = ea.build_own_reconnect_offer().await;
        let b_dev = ea
            .connect_peer_via_iroh(
                decode_ticket(&ticket_b).unwrap(),
                b.pin.clone(),
                offer,
                None,
                None,
            )
            .await
            .unwrap();
        ea.inner
            .peer_store
            .lock()
            .await
            .remember_connection(b_dev, Some(ticket_b.clone()), Some(b.pin.as_str().into()))
            .unwrap();
        wait_both_connected(&ea, &eb, Duration::from_secs(15))
            .await
            .expect("first pair must connect");
        // B must hold a redial ticket for A (symmetric redial offer).
        if a_hosts {
            let a_dev = ea.identity().device_id();
            let held = eb
                .inner
                .peer_store
                .lock()
                .await
                .get(a_dev)
                .and_then(|r| r.last_known_addr.clone());
            assert!(
                held.is_some(),
                "B must hold A's redial ticket after pairing"
            );
        }
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        (ticket_a, ticket_b)
    }

    #[derive(Clone, Copy, Debug)]
    enum Order {
        AFirst,
        BFirst,
        Together,
    }

    async fn start_pair(
        a: &Device,
        b: &Device,
        order: Order,
        lan: Option<&Arc<SimLan>>,
    ) -> (SyncEngine, SyncEngine) {
        start_pair_as(a, b, order, lan, true).await
    }

    /// `a_hosts = false`: A has no hosting PIN (`resume_after_init(None)`).
    async fn start_pair_as(
        a: &Device,
        b: &Device,
        order: Order,
        lan: Option<&Arc<SimLan>>,
        a_hosts: bool,
    ) -> (SyncEngine, SyncEngine) {
        match order {
            Order::AFirst => {
                let ea = autostart_as(a, lan, a_hosts).await;
                // The first side is genuinely up (bound) before the second
                // starts — a condition, not a fixed pause. A joiner has no
                // endpoint until its first dial, so there is nothing to wait for.
                if a_hosts {
                    wait_for_ticket(&ea).await;
                }
                (ea, autostart(b, lan).await)
            }
            Order::BFirst => {
                let eb = autostart(b, lan).await;
                wait_for_ticket(&eb).await;
                (autostart_as(a, lan, a_hosts).await, eb)
            }
            Order::Together => {
                tokio::join!(autostart_as(a, lan, a_hosts), autostart(b, lan))
            }
        }
    }

    /// Make the OLD tickets truly dead: hold the old iroh UDP ports with plain
    /// sockets, so a dial to a stale ticket reaches a socket that never
    /// answers (and nothing else can be listening there). Keep the returned
    /// sockets alive until the test ends. A port the OS will not hand over is
    /// reported loudly and skipped.
    fn reserve_old_ports(old: &BTreeSet<u16>) -> Vec<std::net::UdpSocket> {
        let mut held = Vec::new();
        for &port in old {
            let v4 = std::net::UdpSocket::bind(("0.0.0.0", port));
            let v6 = std::net::UdpSocket::bind(("::", port));
            for (fam, r) in [("v4", v4), ("v6", v6)] {
                match r {
                    Ok(sock) => held.push(sock),
                    Err(e) => eprintln!(
                        "[cold_restart] could not reserve old UDP port {port} ({fam}): {e} \
                         -- that reservation is skipped"
                    ),
                }
            }
        }
        held
    }

    async fn stop_pair(lan: Option<&Arc<SimLan>>, ea: SyncEngine, eb: SyncEngine) {
        if let Some(lan) = lan {
            lan.leave(ea.identity().device_id());
            lan.leave(eb.identity().device_id());
        }
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
    }

    /// THE regression. Both devices restart (new UDP ports, stale tickets on
    /// both sides). In every startup order, and again on a second restart, the
    /// pair must reconnect inside [`RECOVERY_BOUND`].
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_restart_both_peers_recovers_from_stale_tickets() {
        for order in [Order::AFirst, Order::BFirst, Order::Together] {
            let (a, b) = (device("135790"), device("246801"));
            let (old_a, old_b) = first_pair(&a, &b).await;
            let old_ports: BTreeSet<u16> = ports(&old_a).union(&ports(&old_b)).copied().collect();
            let held = reserve_old_ports(&old_ports);
            let lan = Arc::new(SimLan::default());
            for restart in 1..=2 {
                let (ea, eb) = start_pair(&a, &b, order, Some(&lan)).await;
                // Prove the premise: the stored tickets really are stale.
                let new_a = wait_for_ticket(&ea).await;
                let new_b = wait_for_ticket(&eb).await;
                assert!(
                    ports(&old_a).is_disjoint(&ports(&new_a))
                        && ports(&old_b).is_disjoint(&ports(&new_b)),
                    "restart {restart} must move both UDP ports (stale tickets); \
                     {} old-port sockets held",
                    held.len()
                );
                assert!(
                    !lan_addr_set(
                        &decode_ticket(&new_a)
                            .unwrap()
                            .ip_addrs()
                            .copied()
                            .collect::<Vec<_>>()
                    )
                    .is_empty(),
                    "test host needs a private/link-local interface for a LAN advert"
                );
                let took = wait_both_connected(&ea, &eb, RECOVERY_BOUND).await;
                eprintln!(
                    "[cold_restart] order={order:?} restart={restart} recovered_in_ms={:?} publishes={}",
                    took.map(|d| d.as_millis()),
                    lan.publishes.lock().unwrap()
                );
                assert!(
                    took.is_some(),
                    "{order:?} restart {restart}: pair still disconnected after {RECOVERY_BOUND:?} \
                     ({} old-port sockets held)",
                    held.len()
                );
                stop_pair(Some(&lan), ea, eb).await;
            }
        }
    }

    /// Negative control: identical restart with discovery withheld. If this
    /// ever connects inside the bound, the positive test proves nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_restart_negative_control_without_discovery_stays_disconnected() {
        let (a, b) = (device("135790"), device("246801"));
        let (old_a, old_b) = first_pair(&a, &b).await;
        let old_ports: BTreeSet<u16> = ports(&old_a).union(&ports(&old_b)).copied().collect();
        let _held = reserve_old_ports(&old_ports);
        let (ea, eb) = start_pair(&a, &b, Order::Together, None).await;
        let took = wait_both_connected(&ea, &eb, Duration::from_secs(6)).await;
        assert!(
            took.is_none(),
            "without a published address a stale-ticket restart must not reconnect: {took:?}"
        );
        stop_pair(None, ea, eb).await;
    }

    /// Joiner-only restart (review #3). A paired by SCANNING: it has no hosting
    /// PIN, so after a restart it calls `resume_after_init(None)` and binds its
    /// endpoint lazily inside its first dial. B (the host) has no ticket for A
    /// either, so the only way back is A dialing B — using B's fresh advert
    /// (recorded even while A has no endpoint) merged with the stale ticket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_restart_joiner_only_restart_reconnects() {
        for order in [Order::AFirst, Order::BFirst, Order::Together] {
            let (a, b) = (device("135790"), device("246801"));
            let (old_a, old_b) = first_pair_as(&a, &b, false).await;
            assert!(old_a.is_none(), "premise: the joiner never hosted");
            let held = reserve_old_ports(&ports(&old_b));
            let lan = Arc::new(SimLan::default());
            let (ea, eb) = start_pair_as(&a, &b, order, Some(&lan), false).await;
            let new_b = wait_for_ticket(&eb).await;
            assert!(
                ports(&old_b).is_disjoint(&ports(&new_b)),
                "restart must move the host's UDP port; {} old-port sockets held",
                held.len()
            );
            let took = wait_both_connected(&ea, &eb, RECOVERY_BOUND).await;
            eprintln!(
                "[cold_restart] joiner-only order={order:?} recovered_in_ms={:?}",
                took.map(|d| d.as_millis())
            );
            assert!(
                took.is_some(),
                "joiner-only {order:?}: pair still disconnected after {RECOVERY_BOUND:?} \
                 ({} old-port sockets held)",
                held.len()
            );
            stop_pair(Some(&lan), ea, eb).await;
        }
    }

    // ── real mDNS, real startup methods ─────────────────────────────────────

    /// Are two real mdns-sd daemons in this process able to see each other
    /// here? (No multicast / a CI container / no LAN address ⇒ `Err(reason)`.)
    async fn mdns_premise(old_a: &str, a_dev: DeviceId, b_dev: DeviceId) -> Result<(), String> {
        let lan: Vec<SocketAddr> = lan_addr_set(
            &decode_ticket(old_a)
                .unwrap()
                .ip_addrs()
                .copied()
                .collect::<Vec<_>>(),
        )
        .into_iter()
        .collect();
        if lan.is_empty() {
            return Err("this host has no private/link-local LAN address".into());
        }
        let node = decode_ticket(old_a).unwrap().id.to_string();
        let da = Discovery::start(a_dev).map_err(|e| format!("mdns daemon A: {e}"))?;
        let db = Discovery::start(b_dev).map_err(|e| format!("mdns daemon B: {e}"))?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let res = async {
            db.browse(tx).map_err(|e| format!("mdns browse: {e}"))?;
            da.announce(lan[0].port(), &node, &lan)
                .await
                .map_err(|e| format!("mdns announce: {e}"))?;
            let seen = tokio::time::timeout(Duration::from_secs(8), async {
                while let Some(ev) = rx.recv().await {
                    if matches!(&ev, DiscoveryEvent::Found(p) if p.device_id == a_dev) {
                        return true;
                    }
                }
                false
            })
            .await;
            match seen {
                Ok(true) => Ok(()),
                _ => Err(
                    "two mdns daemons in this process could not see each other within 8s \
                          (no multicast on this host?)"
                        .to_string(),
                ),
            }
        }
        .await;
        da.shutdown().await;
        db.shutdown().await;
        res
    }

    /// Both devices restart and find each other through REAL mDNS: each engine
    /// runs `start_lan_discovery` (real daemon, real `MdnsPublisher`, real
    /// browser) and a bridge task drains the receiver into `on_discovery_event`,
    /// exactly like `spawn_discovery_bridge`. Then `resume_after_init`.
    /// Needs LAN multicast on the host; otherwise it SKIPS loudly (or fails,
    /// with `CORVUX_REQUIRE_MDNS=1`, for a runner that must prove it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_restart_real_mdns_both_restart_reconnects() {
        let (a, b) = (device("135790"), device("246801"));
        let (old_a, old_b) = first_pair(&a, &b).await;
        let a_dev = Identity::load_or_create(a.app_data.path())
            .unwrap()
            .device_id();
        let b_dev = Identity::load_or_create(b.app_data.path())
            .unwrap()
            .device_id();
        if let Err(why) = mdns_premise(&old_a, a_dev, b_dev).await {
            assert!(
                std::env::var_os("CORVUX_REQUIRE_MDNS").is_none(),
                "real mDNS required but unavailable: {why}"
            );
            eprintln!("SKIP: cold_restart_real_mdns_both_restart_reconnects: {why}");
            return;
        }
        let old_ports: BTreeSet<u16> = ports(&old_a).union(&ports(&old_b)).copied().collect();
        let held = reserve_old_ports(&old_ports);

        let mut up = Vec::new();
        for d in [&a, &b] {
            let e = boot(d);
            let (disc, rx) = e.start_lan_discovery().await.expect("real mdns starts");
            let mut rx = rx.expect("real mdns browser starts");
            let bridge_engine = e.clone();
            let bridge = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    bridge_engine.on_discovery_event(&ev).await;
                }
            });
            up.push((e, disc, bridge));
        }
        for (e, _, _) in &up {
            let pin = if e.identity().device_id() == a_dev {
                a.pin.clone()
            } else {
                b.pin.clone()
            };
            e.resume_after_init(Some(pin)).await;
        }
        let (ea, eb) = (up[0].0.clone(), up[1].0.clone());
        let new_a = wait_for_ticket(&ea).await;
        assert!(
            ports(&old_a).is_disjoint(&ports(&new_a)),
            "restart must move the UDP port; {} old-port sockets held",
            held.len()
        );
        let took = wait_both_connected(&ea, &eb, Duration::from_secs(30)).await;
        eprintln!(
            "[cold_restart] real mDNS recovered_in_ms={:?}",
            took.map(|d| d.as_millis())
        );
        for (e, disc, bridge) in up {
            bridge.abort();
            disc.shutdown().await;
            e.stop().await.unwrap();
        }
        assert!(
            took.is_some(),
            "real mDNS: pair still disconnected after 30s ({} old-port sockets held)",
            held.len()
        );
    }

    // ── H1: publishing follows the iroh endpoint, not the TCP listener ─────

    /// Records every publish; no network involved.
    #[derive(Default)]
    struct Recorder {
        adverts: Mutex<Vec<LanAdvert>>,
        withdrawn: Mutex<u32>,
        refreshes: Mutex<u32>,
    }

    impl LanPublisher for Recorder {
        fn publish<'a>(&'a self, ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                self.adverts.lock().unwrap().push(ad.clone());
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                *self.withdrawn.lock().unwrap() += 1;
                Ok(())
            })
        }
        fn refresh(&self) -> BoxFut<'_, ()> {
            Box::pin(async move {
                *self.refreshes.lock().unwrap() += 1;
            })
        }
    }

    /// The autostart shape on a device with the legacy TCP listener disabled
    /// (the default): only the iroh listener comes up, and the advert must
    /// still go out, carry the QUIC port (never 0) and LAN addresses only.
    /// (Since review #2 the advert only exists for a roost with a paired
    /// peer, so this device is paired first.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_autostart_publishes_iroh_without_tcp() {
        let d = device("135790");
        let engine = boot(&d);
        pair_by_hand(
            &engine,
            Identity::load_or_create(tempdir().unwrap().path())
                .unwrap()
                .device_id(),
            "corvux1:unused".into(),
            &d.pin,
        )
        .await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let ticket = wait_for_ticket(&engine).await;

        assert!(
            engine.inner.listen_state.lock().await.is_none(),
            "premise: no legacy TCP listener"
        );
        wait_until(Duration::from_secs(5), || async {
            !rec.adverts.lock().unwrap().is_empty()
        })
        .await;
        let ad = rec.adverts.lock().unwrap().last().cloned();
        let ad = ad.expect("iroh endpoint must be published without a TCP listener");
        assert_ne!(ad.port, 0, "never advertise port 0");
        assert_eq!(ad.node_id, decode_ticket(&ticket).unwrap().id.to_string());
        assert!(ad.addrs.iter().all(|a| a.port() != 0));
        assert!(ad.addrs.iter().all(|a| lan_addr_set(&[*a]).len() == 1));
        assert!(
            ad.addrs.iter().all(|a| a.port() == ad.port),
            "advertised port is the QUIC/UDP port"
        );

        // Installing a publisher AFTER the bind publishes the live endpoint.
        let late = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(late.clone())).await;
        assert!(
            wait_until(Duration::from_secs(5), || async {
                !late.adverts.lock().unwrap().is_empty()
            })
            .await
        );
        engine.stop().await.unwrap();
    }

    // ── H3: a LAN hint is an address hint, gated and bounded ───────────────

    use crate::sync::engine::lan_hint::LanHintOutcome;

    const LAN_PEER_ADDR: &str = "192.168.77.20:4433";

    async fn pair_by_hand(e: &SyncEngine, dev: DeviceId, ticket: String, pin: &Pin) {
        use crate::sync::store::peer_store::PeerRecord;
        let mut store = e.inner.peer_store.lock().await;
        store
            .upsert(PeerRecord::new(dev, [0xBB; 32], "peer".into()))
            .unwrap();
        store
            .remember_connection(dev, Some(ticket), Some(pin.as_str().into()))
            .unwrap();
    }

    /// A paired-with-B engine A (B stopped, so nothing can answer a dial).
    async fn paired_a_with_dead_b() -> (SyncEngine, DeviceId, iroh::EndpointId, Device) {
        let (a, b) = (device("135790"), device("246801"));
        let ea = boot(&a);
        let eb = boot(&b);
        ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        eb.start_listening_iroh(b.pin.clone()).await.unwrap();
        let ticket_b = wait_for_ticket(&eb).await;
        let b_node = decode_ticket(&ticket_b).unwrap().id;
        let b_dev = eb.identity().device_id();
        eb.stop().await.unwrap();
        pair_by_hand(&ea, b_dev, ticket_b, &b.pin).await;
        (ea, b_dev, b_node, a)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_lan_hint_is_gated() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        let lan: Vec<SocketAddr> = vec![LAN_PEER_ADDR.parse().unwrap()];

        // Unpaired device: ignored, and nothing is fed or dialed.
        let stranger = Identity::load_or_create(tempdir().unwrap().path()).unwrap();
        assert_eq!(
            ea.on_lan_advert(stranger.device_id(), b_node, lan.clone())
                .await,
            LanHintOutcome::NotPaired
        );
        // Paired device id but a NodeId that is not welded to it.
        let other = Identity::load_or_create(tempdir().unwrap().path()).unwrap();
        let other_node = iroh::EndpointId::from_bytes(other.verifying_key().as_bytes()).unwrap();
        assert_eq!(
            ea.on_lan_advert(b_dev, other_node, lan.clone()).await,
            LanHintOutcome::BindingMismatch
        );
        // Public / zero-port / empty address sets are not LAN hints.
        for bad in [
            vec!["8.8.8.8:4433".parse().unwrap()],
            vec!["192.168.1.5:0".parse().unwrap()],
            vec![],
        ] {
            assert_eq!(
                ea.on_lan_advert(b_dev, b_node, bad).await,
                LanHintOutcome::NoLanAddrs
            );
        }
        assert!(ea.inner.peer_states.read().await.get(&b_dev).is_none());

        // A valid hint dials once; an immediate repeat never dials again.
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, lan.clone()).await,
            LanHintOutcome::Dialed
        );
        for _ in 0..5 {
            let again = ea.on_lan_advert(b_dev, b_node, lan.clone()).await;
            assert_ne!(again, LanHintOutcome::Dialed, "no duplicate dials");
        }

        // After stop() nothing is accepted.
        ea.stop().await.unwrap();
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, lan).await,
            LanHintOutcome::Stopped
        );
    }

    /// A peer parked at the retry cutoff still gets ONE bounded attempt from
    /// a fresh advert — and nothing more: the advert does not edit the
    /// schedule. Before review #3 every advert zeroed this peer's attempt
    /// count, backoff and anti-flap streak, so a spoofed flood turned a
    /// parked peer into a permanent one-dial-per-2-seconds battery drain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_lan_hint_never_edits_the_backoff_schedule() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        let bystander = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let parked = super::super::engine::ReconnectState {
            attempts: 99,
            next_retry_at_millis: u64::MAX / 2,
            last_error: Some("iroh dial timed out".into()),
            flap_streak: 3,
            ..Default::default()
        };
        {
            let mut rc = ea.inner.reconnect.write().await;
            for dev in [b_dev, bystander] {
                rc.insert(dev, parked.clone());
            }
        }
        let lan: Vec<SocketAddr> = vec![LAN_PEER_ADDR.parse().unwrap()];
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, lan).await,
            LanHintOutcome::Dialed,
            "a fresh advert is worth one prompt attempt even for a parked peer"
        );
        // Condition-based, not a fixed sleep: the dial task claims the slot
        // (Dialing) asynchronously from a tracked task.
        assert!(
            wait_until(Duration::from_secs(5), || async {
                matches!(
                    ea.inner.peer_states.read().await.get(&b_dev),
                    Some(PeerConnectionState::Dialing)
                )
            })
            .await,
            "the advert's dial must start"
        );
        let rc = ea.inner.reconnect.read().await;
        assert_eq!(rc.get(&b_dev).unwrap().attempts, 99, "attempts not reset");
        assert_eq!(
            rc.get(&b_dev).unwrap().next_retry_at_millis,
            u64::MAX / 2,
            "the supervisor's schedule is not lifted"
        );
        assert_eq!(rc.get(&b_dev).unwrap().flap_streak, 3, "anti-flap kept");
        assert_eq!(rc.get(&bystander).unwrap().attempts, 99, "others untouched");
        drop(rc);
        assert!(matches!(
            ea.inner.peer_states.read().await.get(&b_dev),
            Some(PeerConnectionState::Dialing)
        ));
        ea.stop().await.unwrap();
    }

    /// With no iroh endpoint bound, an advert must NOT bind one lazily.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_lan_hint_never_binds_an_endpoint() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        ea.stop().await.unwrap();
        // Fresh engine that never bound: pair it by hand, no listener.
        let (c, b) = (device("135790"), device("246801"));
        let ec = boot(&c);
        pair_by_hand(&ec, b_dev, "corvux1:unused".into(), &b.pin).await;
        let lan: Vec<SocketAddr> = vec![LAN_PEER_ADDR.parse().unwrap()];
        assert_eq!(
            ec.on_lan_advert(b_dev, b_node, lan).await,
            LanHintOutcome::NoEndpoint
        );
        assert!(ec.inner.iroh_listen_state.lock().await.is_none());
        ec.stop().await.unwrap();
    }

    // ── M2: a skipped dial is not a success ─────────────────────────────────

    /// A background redial is already in flight when the user pairs by QR/ticket.
    /// The manual attempt is skipped; reporting `Ok` made the IPC layer show
    /// "connected" and overwrite the stored ticket with an unverified one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_skipped_dial_is_not_reported_as_connected() {
        use crate::sync::engine::state::PeerConnectionState;
        let (ea, b_dev, _b_node, a) = paired_a_with_dead_b().await;
        ea.set_peer_state(b_dev, PeerConnectionState::Dialing).await;
        let ticket = ea
            .inner
            .peer_store
            .lock()
            .await
            .get(b_dev)
            .and_then(|r| r.last_known_addr.clone())
            .unwrap();
        let res = ea
            .connect_peer_via_iroh(
                decode_ticket(&ticket).unwrap(),
                a.pin.clone(),
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(
                res,
                Err(crate::sync::error::SyncError::Engine(
                    crate::sync::error::EngineError::DialInProgress
                ))
            ),
            "a skipped (already in-flight) dial must not look like a connection: {res:?}"
        );
        ea.stop().await.unwrap();
    }

    /// M1: a wake / foreground / manual Reconnect re-registers the advert even
    /// though the address set did not change; and after stop() nothing publishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_restart_wake_republishes_the_advert() {
        let d = device("135790");
        let engine = boot(&d);
        pair_by_hand(
            &engine,
            Identity::load_or_create(tempdir().unwrap().path())
                .unwrap()
                .device_id(),
            "corvux1:unused".into(),
            &d.pin,
        )
        .await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let count = || rec.adverts.lock().unwrap().len();
        wait_until(Duration::from_secs(5), || async { count() > 0 }).await;
        let before = count();
        assert!(before > 0);
        engine.force_reconnect_all().await;
        assert!(
            wait_until(Duration::from_secs(5), || async { count() > before }).await,
            "wake must re-register the advert"
        );
        engine.stop().await.unwrap();
        let after_stop = count();
        engine.force_reconnect_all().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(), after_stop, "a stopped engine never publishes");
    }

    // ── Security review 2026-12-20: one test per finding ──────────────────
    //
    // #1 Windows boot crash, #2 names / no-peer broadcast, #3 spoofed
    // adverts, #5 false success and the dial claim, #6 stale publish loops.

    use crate::sync::engine::state::{PeerConnectionState, SyncEvent};
    use iroh::EndpointAddr as NodeAddr;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn addrs_of(a: &NodeAddr) -> Vec<SocketAddr> {
        a.ip_addrs().copied().collect()
    }

    /// A device id that is paired by hand, with its matching NodeId.
    fn some_identity() -> (DeviceId, iroh::EndpointId) {
        let id = Identity::load_or_create(tempdir().unwrap().path()).unwrap();
        let node = iroh::EndpointId::from_bytes(id.verifying_key().as_bytes()).unwrap();
        (id.device_id(), node)
    }

    /// Poll `probe` until it answers true or `bound` passes.
    async fn wait_until<F: std::future::Future<Output = bool>>(
        bound: Duration,
        mut probe: impl FnMut() -> F,
    ) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < bound {
            if probe().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Wait until the accept loop of `engine`'s bound endpoint has finished.
    async fn wait_accept_loop_dead(engine: &SyncEngine) {
        let dead = wait_until(Duration::from_secs(10), || async {
            engine
                .inner
                .iroh_listen_state
                .lock()
                .await
                .as_ref()
                .is_none_or(|s| s.task.is_finished())
        })
        .await;
        assert!(dead, "accept loop did not finish");
    }

    /// Every `PeerStatusChanged` now buffered, oldest first.
    fn drain_status(
        rx: &mut tokio::sync::broadcast::Receiver<SyncEvent>,
    ) -> Vec<PeerConnectionState> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SyncEvent::PeerStatusChanged { state, .. } = ev {
                out.push(state);
            }
        }
        out
    }

    /// #1 (High). Every dial creates a wake-handle entry before any advert
    /// exists. That entry must never act as a hint — and it used to stamp
    /// itself `Instant::now() - HINT_TTL`, which PANICS on Windows for the
    /// first two minutes after boot (release builds abort there).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review1_a_wake_only_entry_is_never_a_hint() {
        let (c, b) = (device("135790"), device("246801"));
        let ec = boot(&c);
        let (dev, node) = some_identity();
        pair_by_hand(&ec, dev, "corvux1:unused".into(), &b.pin).await;
        let _wake = ec.hint_notify(dev);
        let ticket = NodeAddr::new(node).with_ip_addr(sa("127.0.0.1:4004"));
        assert_eq!(
            addrs_of(&ec.apply_lan_hint(dev, &ticket)),
            vec![sa("127.0.0.1:4004")],
            "no advert, so nothing to add"
        );
        ec.stop().await.unwrap();
    }

    /// #2 (High). A device with nothing to reconnect to announces nothing —
    /// not on a home LAN and not on café Wi-Fi. The advert appears only once
    /// a peer is paired (at the loop's next re-evaluation).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review2_no_publish_without_a_paired_peer() {
        let d = device("135790");
        let engine = boot(&d);
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        // Several re-evaluations (the loop's own tick would be one).
        for _ in 0..5 {
            engine.poke_lan_publish();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            rec.adverts.lock().unwrap().is_empty(),
            "an unpaired device must not announce itself: {:?}",
            rec.adverts.lock().unwrap()
        );

        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        engine.poke_lan_publish();
        let published = wait_until(Duration::from_secs(3), || async {
            !rec.adverts.lock().unwrap().is_empty()
        })
        .await;
        assert!(
            published,
            "a paired roost publishes at the next re-evaluation"
        );
        engine.stop().await.unwrap();
    }

    /// #2. Unpairing the LAST peer withdraws the advert at once; unpairing
    /// one of several leaves it up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review2_unpairing_the_last_peer_withdraws_the_advert() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev_a, _) = some_identity();
        let (dev_b, _) = some_identity();
        pair_by_hand(&engine, dev_a, "corvux1:unused".into(), &d.pin).await;
        pair_by_hand(&engine, dev_b, "corvux1:unused".into(), &d.pin).await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let up = wait_until(Duration::from_secs(3), || async {
            !rec.adverts.lock().unwrap().is_empty()
        })
        .await;
        assert!(up, "premise: the advert is up while two peers are paired");
        // A fresh loop withdraws once before its first publish if it starts
        // with no LAN address (review round 2, N1), so count from here.
        let before = *rec.withdrawn.lock().unwrap();

        engine.unpair(dev_a).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *rec.withdrawn.lock().unwrap(),
            before,
            "one peer is still paired"
        );

        engine.unpair(dev_b).await.unwrap();
        let down = wait_until(Duration::from_secs(3), || async {
            *rec.withdrawn.lock().unwrap() == before + 1
        })
        .await;
        assert!(down, "unpairing the last peer withdraws the advert");
        let count = rec.adverts.lock().unwrap().len();
        engine.poke_lan_publish();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            rec.adverts.lock().unwrap().len(),
            count,
            "nothing is published once the last peer is gone"
        );
        engine.stop().await.unwrap();
    }

    /// Tracks whether an advert is currently registered (last call wins).
    #[derive(Default)]
    struct LiveAdvert {
        live: Mutex<bool>,
    }

    impl LanPublisher for LiveAdvert {
        fn publish<'a>(&'a self, _ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                *self.live.lock().unwrap() = true;
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                *self.live.lock().unwrap() = false;
                Ok(())
            })
        }
    }

    /// Review round 2, N1. Unpairing the last peer and, before the publish loop
    /// handles that, restarting the loop (wake / network change / Reconnect)
    /// must still take the advert down. The registration outlives the loop, so
    /// a fresh loop that sees "nothing paired" must withdraw, not skip.
    /// current_thread keeps the old loop from running between the two calls.
    #[tokio::test(flavor = "current_thread")]
    async fn review_n1_unpair_then_loop_restart_still_withdraws_the_advert() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        let rec = Arc::new(LiveAdvert::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let up = wait_until(Duration::from_secs(3), || async {
            *rec.live.lock().unwrap()
        })
        .await;
        assert!(up, "premise: the advert is up while a peer is paired");

        engine.unpair(dev).await.unwrap();
        engine.refresh_lan_publication().await;
        let down = wait_until(Duration::from_secs(3), || async {
            !*rec.live.lock().unwrap()
        })
        .await;
        assert!(
            down,
            "a restarted publish loop with nothing paired must withdraw the advert"
        );
        engine.stop().await.unwrap();
    }

    /// Like the real mDNS publisher, the FIRST publish does its work in a
    /// synchronous stretch that an `abort()` cannot interrupt.
    #[derive(Default)]
    struct SlowFirstPublish {
        calls: Mutex<u32>,
        entered: std::sync::atomic::AtomicBool,
        live: Mutex<bool>,
    }

    impl LanPublisher for SlowFirstPublish {
        fn publish<'a>(&'a self, _ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                let first = {
                    let mut c = self.calls.lock().unwrap();
                    *c += 1;
                    *c == 1
                };
                if first {
                    self.entered
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(600));
                }
                *self.live.lock().unwrap() = true;
                // The announce has landed; the task now yields before its
                // loop can notice the unpair. An abort that is not awaited
                // takes effect here, leaving the advert up with no loop.
                tokio::task::yield_now().await;
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                *self.live.lock().unwrap() = false;
                Ok(())
            })
        }
    }

    /// Security re-check NEW-1. An old loop part-way through a publish when
    /// the last peer is unpaired and the loop is restarted must not land its
    /// advert after the replacement loop's withdraw.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_n1_a_publish_in_flight_cannot_outlive_the_withdraw() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        let rec = Arc::new(SlowFirstPublish::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let inside = wait_until(Duration::from_secs(3), || async {
            rec.entered.load(std::sync::atomic::Ordering::SeqCst)
        })
        .await;
        assert!(inside, "premise: the first publish is in flight");

        engine.unpair(dev).await.unwrap();
        engine.refresh_lan_publication().await;
        // Well past the old loop's 600 ms stretch.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !*rec.live.lock().unwrap(),
            "the old loop's publish landed after the withdraw"
        );
        engine.stop().await.unwrap();
    }

    /// Records the order of publishes and withdraws.
    #[derive(Default)]
    struct OrderLog {
        log: Mutex<Vec<&'static str>>,
    }

    impl LanPublisher for OrderLog {
        fn publish<'a>(&'a self, _ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                self.log.lock().unwrap().push("publish");
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                self.log.lock().unwrap().push("withdraw");
                Ok(())
            })
        }
    }

    /// Security re-check NEW-2. Tearing a listener down withdraws its advert
    /// itself, so a failed rebind cannot leave an advert for a dead port that
    /// no loop will ever take down; clearing the publisher withdraws too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_n2_listener_teardown_and_clearing_the_publisher_withdraw() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        let rec = Arc::new(OrderLog::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let up = wait_until(Duration::from_secs(3), || async {
            rec.log.lock().unwrap().contains(&"publish")
        })
        .await;
        assert!(up, "premise: the advert is up while a peer is paired");
        let before = rec.log.lock().unwrap().len();

        engine.rebind_iroh_listener().await.unwrap();
        let after_rebind = rec.log.lock().unwrap()[before..].to_vec();
        // A peer is still paired, so no publish loop would withdraw here on
        // its own: a withdraw can only come from the teardown. (Checked by
        // presence, not position, since the old loop may re-publish on an
        // address change just before the rebind.)
        assert!(
            after_rebind.contains(&"withdraw"),
            "the torn-down listener's advert is withdrawn: {after_rebind:?}"
        );

        engine.set_lan_publisher(None).await;
        assert_eq!(
            rec.log.lock().unwrap().last(),
            Some(&"withdraw"),
            "clearing the publisher takes the advert down"
        );
        engine.stop().await.unwrap();
    }

    /// Code review round 3, nit 1. Swapping in a DIFFERENT publisher takes
    /// the old one's advert down through the old one: the new loop can only
    /// withdraw through the new publisher. Putting the same one back does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_n2_replacing_the_publisher_withdraws_through_the_old_one() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        let first = Arc::new(OrderLog::default());
        engine.set_lan_publisher(Some(first.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let up = wait_until(Duration::from_secs(3), || async {
            first.log.lock().unwrap().contains(&"publish")
        })
        .await;
        assert!(up, "premise: the first publisher's advert is up");

        let before = first.log.lock().unwrap().len();
        engine.set_lan_publisher(Some(first.clone())).await;
        // Give the replacement loop time to act, so a late withdraw shows too.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !first.log.lock().unwrap()[before..].contains(&"withdraw"),
            "re-installing the same publisher does not withdraw"
        );

        let second = Arc::new(OrderLog::default());
        engine.set_lan_publisher(Some(second.clone())).await;
        assert_eq!(
            first.log.lock().unwrap().last(),
            Some(&"withdraw"),
            "the replaced publisher's advert is taken down"
        );
        engine.stop().await.unwrap();
    }

    /// Code review, finding 1. A paired peer whose record has no saved ticket
    /// or PIN (it only ever dialled US) cannot be dialled; its advert must not
    /// start a doomed dial that marks it "re-pair needed" on every advert.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_cr1_an_advert_from_an_inbound_only_peer_starts_no_dial() {
        use crate::sync::store::peer_store::PeerRecord;
        let d = device("135790");
        let engine = boot(&d);
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        let (dev, node) = some_identity();
        engine
            .inner
            .peer_store
            .lock()
            .await
            .upsert(PeerRecord::new(dev, [0xBB; 32], "peer".into()))
            .unwrap();
        // The first advert is news and hits the creds check; a repeat of the
        // same address is `Unchanged` (it never reaches a dial either way).
        for i in 0..3 {
            let got = engine
                .on_lan_advert(dev, node, vec![sa("192.168.77.5:4433")])
                .await;
            let want = if i == 0 {
                LanHintOutcome::NoRedialCreds
            } else {
                LanHintOutcome::Unchanged
            };
            assert_eq!(got, want);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !matches!(
                engine.inner.peer_states.read().await.get(&dev),
                Some(PeerConnectionState::Failed { .. }) | Some(PeerConnectionState::Dialing)
            ),
            "no dial was attempted"
        );
        assert!(
            engine.inner.reconnect.read().await.get(&dev).is_none(),
            "no reconnect bookkeeping was touched"
        );
        engine.stop().await.unwrap();
    }

    /// #3 (Medium). An advert ADDS addresses to a dial; it never replaces
    /// the ticket's own. The advert here is recorded but nothing can be
    /// dialled (no endpoint bound), which isolates the merge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review3_a_hint_merges_with_the_ticket_and_never_replaces_it() {
        let (c, b) = (device("135790"), device("246801"));
        let ec = boot(&c);
        let (dev, node) = some_identity();
        pair_by_hand(&ec, dev, "corvux1:unused".into(), &b.pin).await;
        let ticket = NodeAddr::new(node)
            .with_ip_addr(sa("127.0.0.1:4004"))
            .with_relay_url("https://relay.example.net".parse().unwrap());
        assert_eq!(
            addrs_of(&ec.apply_lan_hint(dev, &ticket)),
            vec![sa("127.0.0.1:4004")]
        );

        assert_eq!(
            ec.on_lan_advert(
                dev,
                node,
                vec![sa("192.168.77.20:4433"), sa("10.1.2.3:4433")]
            )
            .await,
            LanHintOutcome::NoEndpoint
        );
        let merged = ec.apply_lan_hint(dev, &ticket);
        let mut got = addrs_of(&merged);
        got.sort();
        // iroh keeps addresses in a sorted set, so order is not the property
        // under test — presence is: the hint's AND the ticket's own.
        let mut want = vec![
            sa("10.1.2.3:4433"),
            sa("192.168.77.20:4433"),
            sa("127.0.0.1:4004"),
        ];
        want.sort();
        assert_eq!(got, want, "the ticket's own address must survive a hint");
        assert_eq!(merged.relay_urls().count(), 1, "relay hint kept");
        ec.stop().await.unwrap();
    }

    /// #3, end to end: a spoofed advert for a LIVE peer carries an address
    /// nothing answers on. The dial must still reach the peer on the address
    /// the ticket already held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review3_a_bogus_hint_does_not_stop_a_valid_ticket_from_connecting() {
        let (a, b) = (device("135790"), device("246801"));
        let ea = boot(&a);
        let eb = boot(&b);
        ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        eb.start_listening_iroh(b.pin.clone()).await.unwrap();
        eb.open_enrollment_window();
        let ticket_b = wait_for_ticket(&eb).await;
        let b_node = decode_ticket(&ticket_b).unwrap().id;
        let b_dev = eb.identity().device_id();
        pair_by_hand(&ea, b_dev, ticket_b, &b.pin).await;

        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, vec![sa(LAN_PEER_ADDR)])
                .await,
            LanHintOutcome::Dialed
        );
        let connected = wait_until(RECOVERY_BOUND, || is_connected(&ea, b_dev)).await;
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        assert!(
            connected,
            "the ticket's own address must still be dialled past a bogus hint"
        );
    }

    /// #3, the flood. Anyone on the Wi-Fi can replay a paired device's ids
    /// with other addresses, as often as it likes. It must cost the victim
    /// ONE dial per gap window — not a restart per advert, not a dial every
    /// two seconds, and not a reset of the peer's backoff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review3_a_spoofed_advert_flood_costs_one_dial_and_no_backoff_reset() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        let mut statuses = ea.events();
        {
            let mut rc = ea.inner.reconnect.write().await;
            rc.insert(
                b_dev,
                super::super::engine::ReconnectState {
                    attempts: 7,
                    next_retry_at_millis: u64::MAX / 2,
                    flap_streak: 2,
                    ..Default::default()
                },
            );
        }
        let mut dials = 0usize;
        let mut other = 0usize;
        // 300 adverts, a different address each time (so each one is
        // "new"), far past the redirect budget.
        for i in 0..300u32 {
            let set = vec![sa(&format!("192.168.77.{}:4433", 1 + i % 200))];
            match ea.on_lan_advert(b_dev, b_node, set).await {
                LanHintOutcome::Dialed | LanHintOutcome::Redirected => dials += 1,
                _ => other += 1,
            }
        }
        // Then one advert replayed over and over. The first replay differs
        // from the last flood address, so it is "new" but the dial gap is
        // shut (RateLimited); every further copy carries nothing new at all.
        let same = vec![sa(LAN_PEER_ADDR)];
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, same.clone()).await,
            LanHintOutcome::RateLimited
        );
        for _ in 0..50 {
            assert_eq!(
                ea.on_lan_advert(b_dev, b_node, same.clone()).await,
                LanHintOutcome::Unchanged
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let seen = drain_status(&mut statuses);
        assert_eq!(
            seen.iter()
                .filter(|s| matches!(s, PeerConnectionState::Dialing))
                .count(),
            1,
            "exactly one dial may start: {seen:?}"
        );
        assert_eq!(
            dials, 1,
            "hint-triggered dials: {dials}, other outcomes: {other}"
        );
        let rc = ea
            .inner
            .reconnect
            .read()
            .await
            .get(&b_dev)
            .cloned()
            .unwrap();
        assert_eq!(rc.attempts, 7, "attempts not reset by adverts");
        assert_eq!(rc.flap_streak, 2, "anti-flap streak not reset by adverts");
        assert_eq!(rc.next_retry_at_millis, u64::MAX / 2, "schedule not lifted");
        ea.stop().await.unwrap();
    }

    /// #3. Hints do not outlive the pairing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review3_unpair_forgets_the_hint_and_the_lookup_entry() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, vec![sa(LAN_PEER_ADDR)])
                .await,
            LanHintOutcome::Dialed
        );
        assert!(
            ea.inner.lan_lookup.get_endpoint_info(b_node).is_some(),
            "premise: the advert fed the lookup"
        );
        let ticket = NodeAddr::new(b_node).with_ip_addr(sa("127.0.0.1:4004"));
        assert_eq!(
            addrs_of(&ea.apply_lan_hint(b_dev, &ticket)).len(),
            2,
            "premise: hint in use"
        );
        ea.unpair(b_dev).await.unwrap();
        assert!(
            ea.inner.lan_lookup.get_endpoint_info(b_node).is_none(),
            "lookup entry retracted"
        );
        assert_eq!(
            addrs_of(&ea.apply_lan_hint(b_dev, &ticket)),
            vec![sa("127.0.0.1:4004")]
        );
        assert_eq!(
            ea.on_lan_advert(b_dev, b_node, vec![sa(LAN_PEER_ADDR)])
                .await,
            LanHintOutcome::NotPaired,
            "an unpaired device's adverts are ignored"
        );
        ea.stop().await.unwrap();
    }

    /// Both devices live; A holds B's real ticket and B accepts A's first
    /// pair. The dialer uses B's hosting PIN.
    async fn live_pair() -> (SyncEngine, SyncEngine, DeviceId, Pin, Device, Device) {
        let (a, b) = (device("135790"), device("246801"));
        let ea = boot(&a);
        let eb = boot(&b);
        ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        eb.start_listening_iroh(b.pin.clone()).await.unwrap();
        eb.open_enrollment_window();
        let ticket_b = wait_for_ticket(&eb).await;
        let b_dev = eb.identity().device_id();
        pair_by_hand(&ea, b_dev, ticket_b.clone(), &b.pin).await;
        (ea, eb, b_dev, b.pin.clone(), a, b)
    }

    /// #5 (Low). Two dials racing for the same peer: the claim is one atomic
    /// check-and-set, so exactly one gets to dial and the other is told so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review5_concurrent_dials_give_exactly_one_handshake() {
        use crate::sync::error::{EngineError, SyncError};
        let (ea, eb, b_dev, pin, _a, _b) = live_pair().await;
        let ticket = ea
            .inner
            .peer_store
            .lock()
            .await
            .get(b_dev)
            .and_then(|r| r.last_known_addr.clone())
            .unwrap();
        let addr1 = decode_ticket(&ticket).unwrap();
        let (addr2, pin1, pin2) = (addr1.clone(), pin.clone(), pin);
        // Two TASKS, so the claims really race (a `join!` on one task would
        // run the first dial to its first pending await before the second
        // even starts, and the old check-then-set code passed that by luck).
        let (e1, e2) = (ea.clone(), ea.clone());
        let (first, second) = tokio::join!(
            tokio::spawn(async move {
                e1.connect_peer_via_iroh(addr1, pin1, None, None, None)
                    .await
            }),
            tokio::spawn(async move {
                e2.connect_peer_via_iroh(addr2, pin2, None, None, None)
                    .await
            }),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        let ok = [&first, &second].iter().filter(|r| r.is_ok()).count();
        // The loser sees DialInProgress, or AlreadyConnected if the winner
        // finished the whole handshake before the loser was scheduled (a
        // loaded CI runner). Either way it did not start a second dial.
        let in_progress = [&first, &second]
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Err(SyncError::Engine(
                        EngineError::DialInProgress | EngineError::AlreadyConnected
                    ))
                )
            })
            .count();
        let connected_on_b = eb.inner.peers.read().await.len();
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        assert_eq!(ok, 1, "exactly one dial wins: {first:?} / {second:?}");
        assert_eq!(
            in_progress, 1,
            "the loser is told another dial owns (or already won) the peer"
        );
        assert_eq!(
            connected_on_b, 1,
            "one authenticated session on the far side"
        );
    }

    /// #5. "Already connected" is not a success for the CALLER: it dialled
    /// and verified nothing, so it must not read as one (the pairing IPC
    /// persists a ticket on `Ok`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review5_an_already_connected_peer_is_not_reported_as_a_dial_success() {
        use crate::sync::error::{EngineError, SyncError};
        let (ea, eb, b_dev, pin, _a, _b) = live_pair().await;
        let addr = decode_ticket(
            &ea.inner
                .peer_store
                .lock()
                .await
                .get(b_dev)
                .and_then(|r| r.last_known_addr.clone())
                .unwrap(),
        )
        .unwrap();
        ea.connect_peer_via_iroh(addr.clone(), pin.clone(), None, None, None)
            .await
            .unwrap();
        let again = ea.connect_peer_via_iroh(addr, pin, None, None, None).await;
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        assert!(
            matches!(again, Err(SyncError::Engine(EngineError::AlreadyConnected))),
            "a skipped dial on a connected peer must be a distinct error: {again:?}"
        );
    }

    /// #6 (Low). When the accept loop has died and its state is replaced,
    /// the OLD publish loop (still holding the old endpoint and advertising
    /// its dead port under the same mDNS name) must go with it, and the old
    /// endpoint must be closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review6_a_dead_listener_takes_its_publish_loop_and_endpoint_with_it() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        engine
            .set_lan_publisher(Some(Arc::new(Recorder::default())))
            .await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let (old_publish, old_endpoint, old_node) = {
            let state = engine.inner.iroh_listen_state.lock().await;
            let state = state.as_ref().unwrap();
            (
                state.publish_task.as_ref().unwrap().abort_handle(),
                state.endpoint.clone(),
                state.node_id,
            )
        };
        assert!(
            !old_publish.is_finished(),
            "premise: the publish loop is running"
        );
        // Kill the accept loop only (what a panic or a closed endpoint does).
        {
            let state = engine.inner.iroh_listen_state.lock().await;
            state.as_ref().unwrap().task.abort();
        }
        wait_accept_loop_dead(&engine).await;
        // The next bind replaces the dead state.
        let new_node = engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        assert_eq!(
            new_node, old_node,
            "identity is preserved across the rebind"
        );
        let gone = wait_until(Duration::from_secs(3), || async {
            old_publish.is_finished()
        })
        .await;
        assert!(
            gone,
            "the old publish loop must be aborted, not left advertising a dead port"
        );
        assert!(old_endpoint.is_closed(), "the old endpoint must be closed");
        let state = engine.inner.iroh_listen_state.lock().await;
        assert!(
            !state.as_ref().unwrap().endpoint.is_closed(),
            "the replacement is live"
        );
        assert!(!state
            .as_ref()
            .unwrap()
            .publish_task
            .as_ref()
            .unwrap()
            .is_finished());
        drop(state);
        engine.stop().await.unwrap();
    }

    /// #6. Toggling strict P2P rebinds the endpoint. After two toggles the
    /// only publish loop left is the current endpoint's, and the advert on
    /// the wire carries the current port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review6_two_strict_p2p_toggles_leave_one_publish_loop() {
        let d = device("135790");
        let engine = boot(&d);
        let (dev, _) = some_identity();
        pair_by_hand(&engine, dev, "corvux1:unused".into(), &d.pin).await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let mut superseded: Vec<tokio::task::AbortHandle> = Vec::new();
        for strict in [true, false] {
            engine.set_relay_disabled(strict);
            engine.rebind_iroh_listener().await.unwrap();
            if let Some(h) = superseded.last() {
                assert!(
                    h.is_finished(),
                    "the previous endpoint's publish loop is gone"
                );
            }
            let state = engine.inner.iroh_listen_state.lock().await;
            superseded.push(
                state
                    .as_ref()
                    .unwrap()
                    .publish_task
                    .as_ref()
                    .unwrap()
                    .abort_handle(),
            );
        }
        let port = engine
            .inner
            .iroh_listen_state
            .lock()
            .await
            .as_ref()
            .unwrap()
            .endpoint
            .bound_sockets()[0]
            .port();
        let current = wait_until(Duration::from_secs(3), || async {
            rec.adverts
                .lock()
                .unwrap()
                .last()
                .is_some_and(|a| a.port == port)
        })
        .await;
        let ports_seen: Vec<u16> = rec.adverts.lock().unwrap().iter().map(|a| a.port).collect();
        assert!(
            current,
            "the last advert carries the current port {port}: {ports_seen:?}"
        );
        let before = ports_seen.len();
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let adverts = rec.adverts.lock().unwrap();
            assert_eq!(adverts.len(), before, "one loop, no churn");
            assert!(adverts.iter().all(|a| a.port != 0));
        }
        engine.stop().await.unwrap();
    }

    // ── Review 2026-12-20 round 2: LAN-hint union, refresh throttle, user dial ──

    /// #6. A different (spoofed) advert arriving after the real one must not
    /// push the real address out of what the dialer uses.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review6n2_a_spoofed_advert_after_the_real_one_keeps_the_real_address() {
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        let real = sa(LAN_PEER_ADDR);
        let spoof = sa("192.168.88.9:1");
        let t0 = Instant::now();
        assert_eq!(
            ea.on_lan_advert_at(b_dev, b_node, vec![real], t0).await,
            LanHintOutcome::Dialed
        );
        let _ = ea
            .on_lan_advert_at(b_dev, b_node, vec![spoof], t0 + Duration::from_secs(1))
            .await;
        let ticket_addr = NodeAddr::new(b_node).with_ip_addr(sa("127.0.0.1:4004"));
        let used = addrs_of(&ea.apply_lan_hint(b_dev, &ticket_addr));
        assert!(used.contains(&real), "real address kept: {used:?}");
        assert!(used.contains(&spoof), "newer address added: {used:?}");
        assert!(
            used.contains(&sa("127.0.0.1:4004")),
            "ticket merged, not replaced"
        );
        let info = ea.lan_lookup().get_endpoint_info(b_node).unwrap();
        let looked: Vec<SocketAddr> = info.into_endpoint_addr().ip_addrs().copied().collect();
        assert!(
            looked.contains(&real),
            "lookup keeps the real address: {looked:?}"
        );
        ea.stop().await.unwrap();
    }

    /// #6 over real QUIC: a peer with a stale ticket reconnects through the
    /// real LAN advert even though a spoof arrived after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review6n2_stale_ticket_reconnects_despite_a_later_spoof() {
        let (a, b) = (device("135790"), device("246801"));
        let (ea, eb) = (boot(&a), boot(&b));
        ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        eb.start_listening_iroh(b.pin.clone()).await.unwrap();
        eb.open_enrollment_window();
        let ticket_b = wait_for_ticket(&eb).await;
        let b_addr = decode_ticket(&ticket_b).unwrap();
        let b_node = b_addr.id;
        let real: Vec<SocketAddr> = lan_addr_set(&addrs_of(&b_addr)).into_iter().collect();
        if real.is_empty() {
            eprintln!("no LAN address on this host; skipping");
            return;
        }
        let b_dev = eb.identity().device_id();
        let stale = crate::sync::transport::iroh::encode_ticket(
            &NodeAddr::new(b_node).with_ip_addr(sa("127.0.0.1:1")),
            None,
        )
        .unwrap();
        pair_by_hand(&ea, b_dev, stale.to_string(), &b.pin).await;
        // Handshaking defers the adverts so only the hint table is exercised.
        ea.set_peer_state(b_dev, PeerConnectionState::Handshaking)
            .await;
        let t0 = Instant::now();
        let _ = ea.on_lan_advert_at(b_dev, b_node, real, t0).await;
        let _ = ea
            .on_lan_advert_at(
                b_dev,
                b_node,
                vec![sa("192.168.88.9:1")],
                t0 + Duration::from_secs(1),
            )
            .await;
        ea.set_peer_state(
            b_dev,
            PeerConnectionState::Failed {
                reason: "test".into(),
                at_millis: 0,
            },
        )
        .await;
        ea.force_reconnect_all().await;
        assert!(
            wait_until(RECOVERY_BOUND, || is_connected(&ea, b_dev)).await,
            "the real LAN address must survive the spoof"
        );
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
    }

    /// #5(d). A returning peer (its hint expired) gets a prompt dial from an
    /// identical advert; an idle peer with a fresh hint does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review5n2_only_a_returning_peer_is_redialed_for_an_unchanged_advert() {
        use crate::sync::engine::lan_hint::HINT_TTL;
        let (ea, b_dev, b_node, _a) = paired_a_with_dead_b().await;
        let adv = vec![sa(LAN_PEER_ADDR)];
        let t0 = Instant::now() + HINT_TTL + Duration::from_secs(10);
        let free = |ea: &SyncEngine| {
            let ea = ea.clone();
            async move {
                wait_until(Duration::from_secs(5), || async {
                    matches!(
                        ea.inner.peer_states.read().await.get(&b_dev),
                        Some(PeerConnectionState::Dialing)
                    )
                })
                .await;
                ea.set_peer_state(
                    b_dev,
                    PeerConnectionState::Failed {
                        reason: "test".into(),
                        at_millis: 0,
                    },
                )
                .await;
            }
        };
        assert_eq!(
            ea.on_lan_advert_at(b_dev, b_node, adv.clone(), t0).await,
            LanHintOutcome::Dialed
        );
        free(&ea).await;
        // Hint expired: same address, but the peer is returning.
        let t1 = t0 + HINT_TTL + Duration::from_secs(10);
        assert_eq!(
            ea.on_lan_advert_at(b_dev, b_node, adv.clone(), t1).await,
            LanHintOutcome::Dialed,
            "a returning peer is dialed"
        );
        free(&ea).await;
        // Fresh hint, gap open, nothing changed: not worth a dial.
        let t2 = t1 + Duration::from_secs(40);
        assert_eq!(
            ea.on_lan_advert_at(b_dev, b_node, adv, t2).await,
            LanHintOutcome::Unchanged,
            "an unchanged advert for an idle peer with a fresh hint does not dial"
        );
        ea.stop().await.unwrap();
    }

    /// #8. Two refreshes back to back re-publish once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review8n2_refresh_is_throttled() {
        let d = device("135790");
        let engine = boot(&d);
        pair_by_hand(
            &engine,
            Identity::load_or_create(tempdir().unwrap().path())
                .unwrap()
                .device_id(),
            "corvux1:unused".into(),
            &d.pin,
        )
        .await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let count = || rec.adverts.lock().unwrap().len();
        assert!(wait_until(Duration::from_secs(5), || async { count() > 0 }).await);
        let before = count();
        engine.refresh_lan_publication().await;
        engine.refresh_lan_publication().await;
        // Wait for the re-publish, then a short settle so a (wrong) second
        // one would show: the absence half cannot be a condition.
        assert!(wait_until(Duration::from_secs(5), || async { count() > before }).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(), before + 1, "two refreshes, one re-publish");
        assert_eq!(*rec.refreshes.lock().unwrap(), 1, "one browse refresh");
        engine.stop().await.unwrap();
    }

    /// #4. A user scan while a background dial owns the peer waits for it,
    /// then connects with the scanned code. (The pair is never connected
    /// before, which stands in for the post-disconnect redial.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review4n2_user_connect_waits_for_the_background_dial() {
        use crate::sync::error::{EngineError, SyncError};
        let (ea, eb, b_dev, pin, _a, _b) = live_pair().await;
        let ticket = ea
            .inner
            .peer_store
            .lock()
            .await
            .get(b_dev)
            .and_then(|r| r.last_known_addr.clone())
            .unwrap();
        let addr = decode_ticket(&ticket).unwrap();
        ea.claim_dial(b_dev).await.unwrap();
        let premise = ea
            .connect_peer_via_iroh(addr.clone(), pin.clone(), None, None, None)
            .await;
        assert!(
            matches!(premise, Err(SyncError::Engine(EngineError::DialInProgress))),
            "premise: {premise:?}"
        );
        let e2 = ea.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            e2.set_peer_state(
                b_dev,
                PeerConnectionState::Failed {
                    reason: "background dial failed".into(),
                    at_millis: 0,
                },
            )
            .await;
        });
        let res = ea
            .connect_peer_for_user_waiting(addr, pin, None, None, Duration::from_secs(15))
            .await;
        assert!(res.is_ok(), "user connect after the slot frees: {res:?}");
        assert!(wait_both_connected(&ea, &eb, RECOVERY_BOUND)
            .await
            .is_some());
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review4n2_user_connect_reports_in_progress_if_the_slot_never_frees() {
        use crate::sync::error::{EngineError, SyncError};
        let (ea, eb, b_dev, pin, _a, _b) = live_pair().await;
        let ticket = ea
            .inner
            .peer_store
            .lock()
            .await
            .get(b_dev)
            .and_then(|r| r.last_known_addr.clone())
            .unwrap();
        let addr = decode_ticket(&ticket).unwrap();
        ea.claim_dial(b_dev).await.unwrap();
        let res = ea
            .connect_peer_for_user_waiting(addr, pin, None, None, Duration::from_millis(600))
            .await;
        assert!(
            matches!(res, Err(SyncError::Engine(EngineError::DialInProgress))),
            "{res:?}"
        );
        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
    }

    // ── Second review round on the follow-up (auditor S2/S3) ──────────────

    /// S2. Autostart no longer holds the engine mutex, so a stop or roost
    /// switch can land while `resume_after_init` runs. A stopped engine's
    /// redial must stay silent: its "re-pair needed" status would overwrite
    /// the new roost's status dot (the N1 class, 2026-12-14).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_s2_resume_after_init_is_silent_on_a_stopped_engine() {
        let d = device("135790");
        let engine = boot(&d);
        // A record with no address and no reconnect credential: dialing it
        // can only report why it cannot be dialed.
        engine
            .inner
            .peer_store
            .lock()
            .await
            .ensure_peer(DeviceId([0x51; 16]), [0u8; 32], "Peer".into())
            .unwrap();

        let mut rx = engine.events();
        engine.resume_after_init(None).await;
        assert!(
            !drain_status(&mut rx).is_empty(),
            "precondition: a live engine reports the undialable record"
        );

        engine.stop().await.unwrap();
        let mut rx = engine.events();
        engine.resume_after_init(None).await;
        engine.reconnect_all_known_peers().await;
        assert!(
            drain_status(&mut rx).is_empty(),
            "a stopped engine must not emit peer statuses"
        );

        // A dial already past its caller's stop check (stop() landed in the
        // gap) must stay silent too: the emit point re-checks.
        let record = engine.inner.peer_store.lock().await.list().remove(0);
        engine.dial_peer_record(record).await;
        assert!(
            drain_status(&mut rx).is_empty(),
            "a dial that began before stop() must not emit after it"
        );
    }

    /// S3. A focus and a wake that arrive together must not both pass the
    /// refresh throttle (the check and the stamp are one step now).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn review_s3_concurrent_refreshes_publish_once() {
        let d = device("135790");
        let engine = boot(&d);
        pair_by_hand(
            &engine,
            Identity::load_or_create(tempdir().unwrap().path())
                .unwrap()
                .device_id(),
            "corvux1:unused".into(),
            &d.pin,
        )
        .await;
        let rec = Arc::new(Recorder::default());
        engine.set_lan_publisher(Some(rec.clone())).await;
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let count = || rec.adverts.lock().unwrap().len();
        assert!(wait_until(Duration::from_secs(5), || async { count() > 0 }).await);
        let before = count();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let e = engine.clone();
                tokio::spawn(async move { e.refresh_lan_publication().await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        assert!(wait_until(Duration::from_secs(5), || async { count() > before }).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            count(),
            before + 1,
            "eight refreshes at once, one re-publish"
        );
        assert_eq!(*rec.refreshes.lock().unwrap(), 1, "one browse refresh");
        engine.stop().await.unwrap();
    }

    // ── I03: native iOS Bonjour bridge against a fake plugin ────────────────

    #[derive(Default)]
    struct FakeNativeLan {
        adverts: Mutex<HashMap<DeviceId, tauri_plugin_ios_bonjour::Service>>,
        sinks: Mutex<HashMap<DeviceId, (u64, crate::sync::discovery::native::RawBatchSink)>>,
        next_session: std::sync::atomic::AtomicU64,
    }

    struct FakeNativePlugin {
        lan: Arc<FakeNativeLan>,
        me: DeviceId,
        log: Mutex<Vec<String>>,
        fail_deregister: std::sync::atomic::AtomicU32,
        refreshes: std::sync::atomic::AtomicU32,
    }

    impl FakeNativePlugin {
        fn new(lan: Arc<FakeNativeLan>, me: DeviceId) -> Arc<Self> {
            Arc::new(Self {
                lan,
                me,
                log: Mutex::new(Vec::new()),
                fail_deregister: std::sync::atomic::AtomicU32::new(0),
                refreshes: std::sync::atomic::AtomicU32::new(0),
            })
        }

        fn emit_live_to(
            &self,
            target: DeviceId,
            session: u64,
            sink: &crate::sync::discovery::native::RawBatchSink,
        ) {
            let live: Vec<(DeviceId, tauri_plugin_ios_bonjour::Service)> = self
                .lan
                .adverts
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| **id != target)
                .map(|(id, s)| (*id, s.clone()))
                .collect();
            if live.is_empty() {
                return;
            }
            let events: Vec<tauri_plugin_ios_bonjour::BonjourEvent> = live
                .into_iter()
                .map(|(_, s)| tauri_plugin_ios_bonjour::BonjourEvent::Found {
                    instance: s.instance().to_string(),
                    txt: s.txt().clone(),
                })
                .collect();
            let batch = tauri_plugin_ios_bonjour::BonjourBatch { session, events };
            sink(serde_json::to_string(&batch).unwrap());
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl crate::sync::discovery::NativeBonjourPlugin for FakeNativePlugin {
        fn register(
            &self,
            service: tauri_plugin_ios_bonjour::Service,
        ) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("register:{}", service.port()));
                self.lan
                    .adverts
                    .lock()
                    .unwrap()
                    .insert(self.me, service.clone());
                let targets: Vec<(u64, crate::sync::discovery::native::RawBatchSink)> = self
                    .lan
                    .sinks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| **id != self.me)
                    .map(|(_, pair)| pair.clone())
                    .collect();
                for (session, sink) in targets {
                    let batch = tauri_plugin_ios_bonjour::BonjourBatch {
                        session,
                        events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                            instance: service.instance().to_string(),
                            txt: service.txt().clone(),
                        }],
                    };
                    sink(serde_json::to_string(&batch).unwrap());
                }
                Ok(())
            })
        }

        fn deregister(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                self.log.lock().unwrap().push("deregister".into());
                let prev = self.fail_deregister.fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                );
                if prev.is_ok() {
                    return Err(crate::sync::error::SyncError::Engine(
                        crate::sync::error::EngineError::Discovery(
                            "simulated withdraw error".into(),
                        ),
                    ));
                }
                let removed = self.lan.adverts.lock().unwrap().remove(&self.me);
                if let Some(service) = removed {
                    let targets: Vec<(u64, crate::sync::discovery::native::RawBatchSink)> = self
                        .lan
                        .sinks
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(id, _)| **id != self.me)
                        .map(|(_, pair)| pair.clone())
                        .collect();
                    for (session, sink) in targets {
                        let batch = tauri_plugin_ios_bonjour::BonjourBatch {
                            session,
                            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Lost {
                                instance: service.instance().to_string(),
                            }],
                        };
                        sink(serde_json::to_string(&batch).unwrap());
                    }
                }
                Ok(())
            })
        }

        fn start_browse(
            &self,
            on_batch: crate::sync::discovery::native::RawBatchSink,
        ) -> BoxFut<'_, SyncResult<u64>> {
            Box::pin(async move {
                let session = self
                    .lan
                    .next_session
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("start_browse:{session}"));
                self.lan
                    .sinks
                    .lock()
                    .unwrap()
                    .insert(self.me, (session, on_batch.clone()));
                self.emit_live_to(self.me, session, &on_batch);
                Ok(session)
            })
        }

        fn stop_browse(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                self.log.lock().unwrap().push("stop_browse".into());
                self.lan.sinks.lock().unwrap().remove(&self.me);
                Ok(())
            })
        }

        fn refresh(&self) -> BoxFut<'_, SyncResult<tauri_plugin_ios_bonjour::RefreshAck>> {
            Box::pin(async move {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.log.lock().unwrap().push("refresh".into());
                if let Some((session, sink)) = self.lan.sinks.lock().unwrap().get(&self.me).cloned()
                {
                    self.emit_live_to(self.me, session, &sink);
                }
                Ok(tauri_plugin_ios_bonjour::RefreshAck {
                    browsing: true,
                    refreshed_advert: self.lan.adverts.lock().unwrap().contains_key(&self.me),
                })
            })
        }
    }

    fn spawn_test_native_bridge(
        engine: SyncEngine,
        native: crate::sync::discovery::NativeDiscovery,
        mut rx: tokio::sync::mpsc::Receiver<tauri_plugin_ios_bonjour::BonjourBatch>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = native.wait_closed() => break,
                    maybe_batch = rx.recv() => {
                        let Some(batch) = maybe_batch else { break; };
                        let outcome = native.handle_batch(batch).await;
                        for ev in &outcome.events {
                            let _ = engine.on_discovery_event(ev).await;
                        }
                        if outcome.registration_stopped {
                            engine.on_lan_registration_stopped();
                        }
                    }
                }
            }
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i03_native_bonjour_recovers_from_stale_ticket_addresses() {
        let a = device("111111");
        let b = device("222222");
        let (ticket_a, ticket_b) = first_pair(&a, &b).await;

        let lan = Arc::new(FakeNativeLan::default());
        let ea = boot(&a);
        let eb = boot(&b);
        let pa = FakeNativePlugin::new(lan.clone(), ea.identity().device_id());
        let pb = FakeNativePlugin::new(lan.clone(), eb.identity().device_id());

        let (da, rxa) = ea.start_native_lan_discovery(pa.clone()).await.unwrap();
        let (db, rxb) = eb.start_native_lan_discovery(pb.clone()).await.unwrap();
        let ba = spawn_test_native_bridge(ea.clone(), da.clone(), rxa.unwrap());
        let bb = spawn_test_native_bridge(eb.clone(), db.clone(), rxb.unwrap());

        ea.resume_after_init(Some(a.pin.clone())).await;
        eb.resume_after_init(Some(b.pin.clone())).await;

        let new_a = wait_for_ticket(&ea).await;
        let new_b = wait_for_ticket(&eb).await;
        assert_ne!(ports(&new_a), ports(&ticket_a), "A got a new UDP port");
        assert_ne!(ports(&new_b), ports(&ticket_b), "B got a new UDP port");

        let elapsed = wait_both_connected(&ea, &eb, RECOVERY_BOUND).await;
        assert!(
            elapsed.is_some(),
            "native Bonjour must reconnect both restarted peers from stale tickets"
        );
        assert!(
            pa.log().iter().any(|l| l.starts_with("register:"))
                && pb.log().iter().any(|l| l.starts_with("register:")),
            "both sides published through the native plugin"
        );

        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        da.shutdown().await;
        db.shutdown().await;
        ba.await.unwrap();
        bb.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i03_native_bonjour_withdraw_failure_is_retried() {
        let a = device("333333");
        let ea = boot(&a);
        let peer_id = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        pair_by_hand(&ea, peer_id, "corvux1:unused".into(), &a.pin).await;

        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), ea.identity().device_id());
        let (da, _rx) = ea.start_native_lan_discovery(plugin.clone()).await.unwrap();
        ea.start_listening_iroh(a.pin.clone()).await.unwrap();
        wait_for_ticket(&ea).await;

        assert!(
            wait_until(Duration::from_secs(5), || async {
                plugin.log().iter().any(|l| l.starts_with("register:"))
            })
            .await,
            "paired peer triggers native register"
        );

        // Fail the first withdraw; unpairing the last peer must still retry
        // and eventually succeed without any new address event.
        plugin
            .fail_deregister
            .store(1, std::sync::atomic::Ordering::SeqCst);
        ea.unpair(peer_id).await.unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || async {
                plugin
                    .log()
                    .iter()
                    .filter(|l| l.as_str() == "deregister")
                    .count()
                    >= 2
                    && !lan
                        .adverts
                        .lock()
                        .unwrap()
                        .contains_key(&ea.identity().device_id())
            })
            .await,
            "failed withdraw must be retried until the advert comes down: {:?}",
            plugin.log()
        );

        ea.stop().await.unwrap();
        da.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i03_native_bonjour_foreground_refresh_reemits_and_refreshes_plugin() {
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, mut rx) = crate::sync::discovery::NativeDiscovery::start(
            me,
            crate::sync::discovery::mdns::paired_lookup(|_| async { true }),
            plugin.clone(),
        )
        .await;
        let rx = rx.as_mut().unwrap();

        let peer_txt: std::collections::BTreeMap<String, String> = [
            ("device_id".into(), peer.as_hex()),
            ("port".into(), "44444".into()),
            ("node_id".into(), "cd".repeat(32)),
            ("iroh_addrs".into(), "192.168.1.44:44444".into()),
        ]
        .into_iter()
        .collect();
        let svc = tauri_plugin_ios_bonjour::Service::new(
            tauri_plugin_ios_bonjour::Service::instance_name(&peer.as_hex()).unwrap(),
            44444,
            peer_txt,
        )
        .unwrap();
        lan.adverts.lock().unwrap().insert(peer, svc.clone());

        let (session, sink) = lan.sinks.lock().unwrap().get(&me).cloned().unwrap();
        let batch = tauri_plugin_ios_bonjour::BonjourBatch {
            session,
            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                instance: svc.instance().into(),
                txt: svc.txt().clone(),
            }],
        };
        let raw = serde_json::to_string(&batch).unwrap();
        sink(raw.clone());
        let first = rx.recv().await.unwrap();
        assert_eq!(native.handle_batch(first).await.events.len(), 1);

        // Unchanged sighting before refresh is deduped.
        sink(raw.clone());
        let dup = rx.recv().await.unwrap();
        assert!(native.handle_batch(dup).await.events.is_empty());

        // Foreground refresh resets emit cache and calls plugin.refresh().
        native.publisher().refresh().await;
        assert_eq!(
            plugin.refreshes.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let refreshed = rx.recv().await.unwrap();
        assert_eq!(
            native.handle_batch(refreshed).await.events.len(),
            1,
            "unchanged returning peer must re-emit after refresh"
        );
        native.shutdown().await;
    }

    #[tokio::test]
    async fn i03_native_bonjour_drops_stale_callbacks_after_stop_and_roost_switch() {
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_c = started.clone();
        let release_c = release.clone();
        let paired = crate::sync::discovery::mdns::paired_lookup(move |_| {
            let s = started_c.clone();
            let r = release_c.clone();
            async move {
                s.notify_one();
                r.notified().await;
                true
            }
        });

        let (native, mut rx) =
            crate::sync::discovery::NativeDiscovery::start(me, paired, plugin.clone()).await;
        let rx = rx.as_mut().unwrap();
        let (session, sink) = lan.sinks.lock().unwrap().get(&me).cloned().unwrap();
        let txt: std::collections::BTreeMap<String, String> = [
            ("device_id".into(), peer.as_hex()),
            ("port".into(), "45555".into()),
            ("node_id".into(), "cd".repeat(32)),
            ("iroh_addrs".into(), "192.168.1.55:45555".into()),
        ]
        .into_iter()
        .collect();
        let make_batch = |sess| tauri_plugin_ios_bonjour::BonjourBatch {
            session: sess,
            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                instance: tauri_plugin_ios_bonjour::Service::instance_name(&peer.as_hex()).unwrap(),
                txt: txt.clone(),
            }],
        };

        // Wrong session id is dropped immediately.
        assert!(native
            .handle_batch(make_batch(session + 99))
            .await
            .events
            .is_empty());

        // Mid-await shutdown (roost switch) drops the in-flight batch.
        sink(serde_json::to_string(&make_batch(session)).unwrap());
        let in_flight_batch = rx.recv().await.unwrap();
        let handle_task = tokio::spawn({
            let n = native.clone();
            async move { n.handle_batch(in_flight_batch).await }
        });
        started.notified().await;
        native.shutdown().await;
        release.notify_one();
        let out = handle_task.await.unwrap();
        assert!(
            out.events.is_empty(),
            "batch in flight across shutdown must be dropped"
        );
        native.wait_closed().await;

        // Post-shutdown sink invocation is dropped too.
        sink(serde_json::to_string(&make_batch(session)).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn i03_native_bonjour_unknown_peer_gains_no_trust_and_oversized_batch_rejected() {
        use crate::sync::discovery::native::{
            decode_native_batch_json, MAX_NATIVE_BATCH_EVENTS, MAX_NATIVE_BATCH_JSON_BYTES,
        };

        // Pre-parse byte bound rejects oversized raw JSON before deserializing.
        let huge = vec![b' '; MAX_NATIVE_BATCH_JSON_BYTES + 1];
        assert!(decode_native_batch_json(&huge).is_err());

        // Too many events in batch.
        let too_many = serde_json::json!({
            "session": 1,
            "events": (0..=MAX_NATIVE_BATCH_EVENTS)
                .map(|i| serde_json::json!({ "kind": "lost", "instance": format!("corvux-{i:016x}") }))
                .collect::<Vec<_>>()
        });
        assert!(decode_native_batch_json(too_many.to_string().as_bytes()).is_err());

        // > 16 TXT keys rejected during map deserialization.
        let mut many_txt = serde_json::Map::new();
        for i in 0..17 {
            many_txt.insert(format!("k{i}"), serde_json::json!("v"));
        }
        let bad_keys = serde_json::json!({
            "session": 1,
            "events": [{ "kind": "found", "instance": "corvux-0001020304050607", "txt": many_txt }]
        });
        assert!(decode_native_batch_json(bad_keys.to_string().as_bytes()).is_err());

        // Entry > 255 bytes rejected during map deserialization.
        let bad_entry = serde_json::json!({
            "session": 1,
            "events": [{ "kind": "found", "instance": "corvux-0001020304050607", "txt": { "iroh_addrs": "1".repeat(250) } }]
        });
        assert!(decode_native_batch_json(bad_entry.to_string().as_bytes()).is_err());

        // Total TXT > 1 KiB rejected during map deserialization.
        let bad_total = serde_json::json!({
            "session": 1,
            "events": [{
                "kind": "found",
                "instance": "corvux-0001020304050607",
                "txt": {
                    "a": "x".repeat(202),
                    "b": "x".repeat(202),
                    "c": "x".repeat(202),
                    "d": "x".repeat(202),
                    "e": "x".repeat(207),
                }
            }]
        });
        assert!(decode_native_batch_json(bad_total.to_string().as_bytes()).is_err());

        // Instance > 255 bytes rejected.
        let bad_inst = serde_json::json!({
            "session": 1,
            "events": [{ "kind": "lost", "instance": "x".repeat(256) }]
        });
        assert!(decode_native_batch_json(bad_inst.to_string().as_bytes()).is_err());

        // Unpaired peer gains zero trust; spoofed public IP stripped; alerts
        // emit no DiscoveryEvents; RegistrationStopped sets the flag.
        let d = device("444444");
        let engine = boot(&d);
        let stranger = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let stranger_node = iroh::SecretKey::from_bytes(&[7u8; 32]).public();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), engine.identity().device_id());
        let (native, _) = engine.start_native_lan_discovery(plugin).await.unwrap();
        let session = lan.sinks.lock().unwrap()[&engine.identity().device_id()].0;

        let spoofed_txt: std::collections::BTreeMap<String, String> = [
            ("device_id".into(), stranger.as_hex()),
            ("port".into(), "46666".into()),
            ("node_id".into(), stranger_node.to_string()),
            (
                "iroh_addrs".into(),
                "8.8.8.8:46666,192.168.1.66:46666".into(),
            ),
        ]
        .into_iter()
        .collect();
        let batch = tauri_plugin_ios_bonjour::BonjourBatch {
            session,
            events: vec![
                tauri_plugin_ios_bonjour::BonjourEvent::Found {
                    instance: tauri_plugin_ios_bonjour::Service::instance_name(&stranger.as_hex())
                        .unwrap(),
                    txt: spoofed_txt,
                },
                tauri_plugin_ios_bonjour::BonjourEvent::PermissionDenied {
                    source: "browse".into(),
                    code: -65570,
                    message: "denied".into(),
                },
                tauri_plugin_ios_bonjour::BonjourEvent::BrowseError {
                    source: Some("browse".into()),
                    code: -65537,
                    message: "err".into(),
                },
                tauri_plugin_ios_bonjour::BonjourEvent::RegistrationStopped {
                    instance: "corvux-0001020304050607".into(),
                },
            ],
        };
        let outcome = native.handle_batch(batch).await;
        assert!(outcome.registration_stopped);
        assert_eq!(outcome.events.len(), 1);
        let DiscoveryEvent::Found(ref peer) = outcome.events[0] else {
            panic!("expected Found");
        };
        assert_eq!(peer.addr, "192.168.1.66", "display addr skips public IP");
        assert_eq!(
            peer.iroh_addrs,
            vec!["192.168.1.66:46666".parse::<SocketAddr>().unwrap()],
            "public IP dropped"
        );
        assert_eq!(
            engine.on_discovery_event(&outcome.events[0]).await,
            Some(crate::sync::engine::lan_hint::LanHintOutcome::NotPaired)
        );
        assert!(
            engine.peer_store_lock().await.list().is_empty(),
            "unknown peer gained no trust"
        );

        engine.stop().await.unwrap();
        native.shutdown().await;
    }

    #[tokio::test]
    async fn i03_native_bonjour_paired_peer_survives_unpaired_flood() {
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let paired_id = DeviceId([0xee; 16]);
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, _) = crate::sync::discovery::NativeDiscovery::start(
            me,
            crate::sync::discovery::mdns::paired_lookup(move |id| async move { id == paired_id }),
            plugin,
        )
        .await;
        let session = lan.sinks.lock().unwrap()[&me].0;

        let make_found = |id: DeviceId| tauri_plugin_ios_bonjour::BonjourEvent::Found {
            instance: tauri_plugin_ios_bonjour::Service::instance_name(&id.as_hex()).unwrap(),
            txt: [
                ("device_id".into(), id.as_hex()),
                ("port".into(), "47777".into()),
                ("node_id".into(), "cd".repeat(32)),
                ("iroh_addrs".into(), "192.168.1.77:47777".into()),
            ]
            .into_iter()
            .collect(),
        };

        // Add the paired peer first, then flood with 300 unpaired peers.
        let out = native
            .handle_batch(tauri_plugin_ios_bonjour::BonjourBatch {
                session,
                events: vec![make_found(paired_id)],
            })
            .await;
        assert_eq!(out.events.len(), 1);

        for chunk_start in (0u16..300).step_by(64) {
            let events = (chunk_start..(chunk_start + 64).min(300))
                .map(|i| {
                    let mut raw = [0u8; 16];
                    raw[..2].copy_from_slice(&i.to_be_bytes());
                    make_found(DeviceId(raw))
                })
                .collect();
            let flooded = native
                .handle_batch(tauri_plugin_ios_bonjour::BonjourBatch { session, events })
                .await;
            for ev in flooded.events {
                if let DiscoveryEvent::Lost { device_id } = ev {
                    assert_ne!(
                        device_id, paired_id,
                        "unpaired flood must never evict the paired peer"
                    );
                }
            }
        }

        // The paired peer is still cached, so an identical advert stays deduped.
        let recheck = native
            .handle_batch(tauri_plugin_ios_bonjour::BonjourBatch {
                session,
                events: vec![make_found(paired_id)],
            })
            .await;
        assert!(
            recheck.events.is_empty(),
            "paired peer stayed in cache despite 300-peer flood"
        );
        native.shutdown().await;
    }

    // ── I05: interrupted-sync / compatibility / denial-restore regressions ───

    /// Rust side of I05: a Local Network denial changes no trust or pairing
    /// state, and events re-reported by a foreground refresh on the UNCHANGED
    /// owner session are accepted and reconnect paired peers without
    /// re-pairing. A batch on any other session (what the pre-I05 Swift
    /// `refresh()` produced) is dropped.
    ///
    /// The fake plugin keeps the session across `refresh()` by construction,
    /// so this test cannot see a Swift regression. The Swift bug itself is
    /// guarded by `BonjourCoreTests.swift`, which `tests/ios_bonjour_swift_core.rs`
    /// runs under `cargo test` on macOS.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i05_native_bonjour_denial_then_foreground_restore_recovers_without_repair() {
        let a = device("555551");
        let b = device("555552");
        let (ticket_a, ticket_b) = first_pair(&a, &b).await;

        let lan = Arc::new(FakeNativeLan::default());
        let ea = boot(&a);
        let eb = boot(&b);
        let pa = FakeNativePlugin::new(lan.clone(), ea.identity().device_id());
        let pb = FakeNativePlugin::new(lan.clone(), eb.identity().device_id());

        let (da, rxa) = ea.start_native_lan_discovery(pa.clone()).await.unwrap();
        let (db, rxb) = eb.start_native_lan_discovery(pb.clone()).await.unwrap();
        let ba = spawn_test_native_bridge(ea.clone(), da.clone(), rxa.unwrap());
        let bb = spawn_test_native_bridge(eb.clone(), db.clone(), rxb.unwrap());

        // Local Network denied on A: browse reports PermissionDenied(-65570)
        // on the owner session. It yields no discovery event, no re-publish
        // request, and leaves the pairing intact.
        let session_a = lan.sinks.lock().unwrap()[&ea.identity().device_id()].0;
        let denied = da
            .handle_batch(tauri_plugin_ios_bonjour::BonjourBatch {
                session: session_a,
                events: vec![tauri_plugin_ios_bonjour::BonjourEvent::PermissionDenied {
                    source: "browse".into(),
                    code: -65570,
                    message:
                        "local network access denied (kDNSServiceErr_PolicyDenied), code -65570"
                            .into(),
                }],
            })
            .await;
        assert!(
            denied.events.is_empty(),
            "a denial is not a discovery event"
        );
        assert!(!denied.registration_stopped);
        assert_eq!(ea.peer_store_lock().await.list().len(), 1, "pairing kept");

        ea.resume_after_init(Some(a.pin.clone())).await;
        eb.resume_after_init(Some(b.pin.clone())).await;
        let new_a = wait_for_ticket(&ea).await;
        let new_b = wait_for_ticket(&eb).await;
        assert_ne!(ports(&new_a), ports(&ticket_a));
        assert_ne!(ports(&new_b), ports(&ticket_b));

        // Contract: a batch stamped with any session other than the owner's
        // is dropped, which is why the Swift refresh must keep `ownerSession`.
        // Built from B's identity, not read from the fake LAN: B's publish
        // loop registers its advert asynchronously.
        let b_hex = eb.identity().device_id().as_hex();
        let bumped = da
            .handle_batch(tauri_plugin_ios_bonjour::BonjourBatch {
                session: session_a + 1,
                events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                    instance: tauri_plugin_ios_bonjour::Service::instance_name(&b_hex).unwrap(),
                    txt: [
                        ("device_id".to_string(), b_hex.clone()),
                        ("port".to_string(), "47995".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                }],
            })
            .await;
        assert!(
            bumped.events.is_empty(),
            "a batch on a session other than the owner's is dropped"
        );

        // Foreground restore on the unchanged owner session: the re-reported
        // Found events are accepted and reconnect both peers.
        let refreshes_before = pa.refreshes.load(std::sync::atomic::Ordering::SeqCst);
        da.publisher().refresh().await;
        assert!(
            pa.refreshes.load(std::sync::atomic::Ordering::SeqCst) > refreshes_before,
            "refresh reached the plugin"
        );
        let elapsed = wait_both_connected(&ea, &eb, RECOVERY_BOUND).await;
        assert!(
            elapsed.is_some(),
            "foreground restore on the same owner session must reconnect paired peers"
        );
        assert_eq!(ea.peer_store_lock().await.list().len(), 1);
        assert_eq!(eb.peer_store_lock().await.list().len(), 1);

        ea.stop().await.unwrap();
        eb.stop().await.unwrap();
        da.shutdown().await;
        db.shutdown().await;
        ba.await.unwrap();
        bb.await.unwrap();
    }

    #[tokio::test]
    async fn i05_native_bonjour_old_build_txt_is_tolerated_without_hint_or_trust() {
        let d = device("666661");
        let engine = boot(&d);
        let old_peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), engine.identity().device_id());
        let (native, _) = engine.start_native_lan_discovery(plugin).await.unwrap();
        let session = lan.sinks.lock().unwrap()[&engine.identity().device_id()].0;

        // 0.2.10-style advert: carries legacy display_name / roost_name keys
        // and omits node_id / iroh_addrs. Must parse safely, emit no LAN hint,
        // and grant zero trust.
        let legacy_txt: std::collections::BTreeMap<String, String> = [
            ("device_id".into(), old_peer.as_hex()),
            ("port".into(), "47999".into()),
            ("display_name".into(), "Old Phone".into()),
            ("roost_name".into(), "Old Roost".into()),
        ]
        .into_iter()
        .collect();
        let batch = tauri_plugin_ios_bonjour::BonjourBatch {
            session,
            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                instance: tauri_plugin_ios_bonjour::Service::instance_name(&old_peer.as_hex())
                    .unwrap(),
                txt: legacy_txt,
            }],
        };
        let outcome = native.handle_batch(batch).await;
        assert_eq!(outcome.events.len(), 1);
        let DiscoveryEvent::Found(ref peer) = outcome.events[0] else {
            panic!("expected Found");
        };
        assert_eq!(peer.node_id, None);
        assert!(peer.iroh_addrs.is_empty());
        assert_eq!(engine.on_discovery_event(&outcome.events[0]).await, None);
        assert!(engine.peer_store_lock().await.list().is_empty());

        engine.stop().await.unwrap();
        native.shutdown().await;
    }

    /// The native browser's cache expiry (iOS sweep in `commands/sync.rs`):
    /// a fresh sighting is kept, a peer silent past `SEEN_TTL` is reported
    /// `Lost` exactly once, and a shut-down browser reports nothing.
    #[tokio::test]
    async fn native_bonjour_expire_stale_reports_lost_once_after_ttl() {
        let d = device("666662");
        let engine = boot(&d);
        let peer_id = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), engine.identity().device_id());
        let (native, _) = engine.start_native_lan_discovery(plugin).await.unwrap();
        let session = lan.sinks.lock().unwrap()[&engine.identity().device_id()].0;

        let txt: std::collections::BTreeMap<String, String> = [
            ("device_id".into(), peer_id.as_hex()),
            ("port".into(), "47998".into()),
        ]
        .into_iter()
        .collect();
        let batch = tauri_plugin_ios_bonjour::BonjourBatch {
            session,
            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                instance: tauri_plugin_ios_bonjour::Service::instance_name(&peer_id.as_hex())
                    .unwrap(),
                txt,
            }],
        };
        let outcome = native.handle_batch(batch).await;
        assert!(
            matches!(outcome.events.as_slice(), [DiscoveryEvent::Found(p)] if p.device_id == peer_id),
            "premise: the peer is cached: {:?}",
            outcome.events
        );

        assert!(
            native.expire_stale().await.is_empty(),
            "a fresh sighting is not expired"
        );
        // Far past SEEN_TTL (5 min), moving the clock forward.
        let later = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let expired = native.expire_stale_at(later).await;
        assert!(
            matches!(expired.as_slice(), [DiscoveryEvent::Lost { device_id }] if *device_id == peer_id),
            "a silent peer is reported Lost: {expired:?}"
        );
        assert!(
            native.expire_stale_at(later).await.is_empty(),
            "an expired peer is reported Lost only once"
        );

        native.shutdown().await;
        assert!(
            native.expire_stale_at(later).await.is_empty(),
            "a shut-down browser reports nothing"
        );
        engine.stop().await.unwrap();
    }

    /// The iOS Bonjour plugin is one shared instance. A native discovery that a
    /// newer one has replaced is retired on the Rust side only: no
    /// `stop_browse` / `deregister` reaches the plugin, so the replacement
    /// keeps its browse and keeps receiving batches. Only a shutdown of the
    /// newest handle stops the plugin.
    #[tokio::test]
    async fn native_bonjour_superseded_handle_closes_without_stopping_the_shared_plugin() {
        use std::time::Duration;
        let d = device("666663");
        let engine = boot(&d);
        let me = engine.identity().device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let unpaired = crate::sync::discovery::mdns::paired_lookup(|_| async { false });
        let (old, _old_rx) =
            crate::sync::discovery::NativeDiscovery::start(me, unpaired.clone(), plugin.clone())
                .await;
        let (new, _new_rx) =
            crate::sync::discovery::NativeDiscovery::start(me, unpaired, plugin.clone()).await;
        let new_session = lan.sinks.lock().unwrap()[&me].0;

        let calls_before = plugin.log().len();
        old.close_superseded().await;
        let calls: Vec<String> = plugin.log()[calls_before..].to_vec();
        assert!(
            calls.is_empty(),
            "a superseded handle must not call the shared plugin: {calls:?}"
        );
        tokio::time::timeout(Duration::from_secs(1), old.wait_closed())
            .await
            .expect("the superseded handle's bridge can exit");
        // Its publisher, if an engine still held it, cannot touch the plugin
        // either: publish fails (never recorded as live), withdraw is a no-op.
        let stale_publisher = old.publisher();
        let advert = crate::sync::discovery::publish::LanAdvert {
            node_id: "00".repeat(32),
            port: 47996,
            addrs: vec!["192.168.1.66:47996".parse().unwrap()],
        };
        assert!(stale_publisher.publish(&advert).await.is_err());
        assert!(stale_publisher.withdraw().await.is_ok());
        stale_publisher.refresh().await;
        assert_eq!(
            lan.sinks.lock().unwrap()[&me].0,
            new_session,
            "the replacement's browse is still live"
        );

        let peer_id = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let found = || tauri_plugin_ios_bonjour::BonjourBatch {
            session: new_session,
            events: vec![tauri_plugin_ios_bonjour::BonjourEvent::Found {
                instance: tauri_plugin_ios_bonjour::Service::instance_name(&peer_id.as_hex())
                    .unwrap(),
                txt: [
                    ("device_id".to_string(), peer_id.as_hex()),
                    ("port".to_string(), "47997".to_string()),
                ]
                .into_iter()
                .collect(),
            }],
        };
        assert!(old.handle_batch(found()).await.events.is_empty());
        assert_eq!(new.handle_batch(found()).await.events.len(), 1);

        new.shutdown().await;
        let calls: Vec<String> = plugin.log()[calls_before..].to_vec();
        assert!(calls.iter().any(|c| c == "stop_browse"), "{calls:?}");
        assert!(calls.iter().any(|c| c == "deregister"), "{calls:?}");
        engine.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i05_native_bonjour_one_sided_restart_reconnects_while_peer_stays_up() {
        let a = device("777771");
        let b = device("777772");
        let (_ticket_a, ticket_b) = first_pair(&a, &b).await;

        let lan = Arc::new(FakeNativeLan::default());
        let ea = boot(&a);
        let eb = boot(&b);
        let pa = FakeNativePlugin::new(lan.clone(), ea.identity().device_id());
        let pb = FakeNativePlugin::new(lan.clone(), eb.identity().device_id());

        let (da, rxa) = ea.start_native_lan_discovery(pa.clone()).await.unwrap();
        let (db, rxb) = eb.start_native_lan_discovery(pb.clone()).await.unwrap();
        let ba = spawn_test_native_bridge(ea.clone(), da.clone(), rxa.unwrap());
        let bb = spawn_test_native_bridge(eb.clone(), db.clone(), rxb.unwrap());

        ea.resume_after_init(Some(a.pin.clone())).await;
        eb.resume_after_init(Some(b.pin.clone())).await;
        assert!(wait_both_connected(&ea, &eb, RECOVERY_BOUND)
            .await
            .is_some());

        // Restart only B while A stays up; B gets a new UDP port and must
        // reconnect automatically without touching A or re-pairing.
        let old_b_ports = ports(&wait_for_ticket(&eb).await);
        eb.stop().await.unwrap();
        db.shutdown().await;
        bb.await.unwrap();

        let eb2 = boot(&b);
        let pb2 = FakeNativePlugin::new(lan.clone(), eb2.identity().device_id());
        let (db2, rxb2) = eb2.start_native_lan_discovery(pb2.clone()).await.unwrap();
        let bb2 = spawn_test_native_bridge(eb2.clone(), db2.clone(), rxb2.unwrap());
        eb2.resume_after_init(Some(b.pin.clone())).await;
        let new_b_ports = ports(&wait_for_ticket(&eb2).await);
        assert_ne!(
            new_b_ports, old_b_ports,
            "restarted peer got a new UDP port"
        );
        assert_ne!(new_b_ports, ports(&ticket_b));

        assert!(
            wait_both_connected(&ea, &eb2, RECOVERY_BOUND)
                .await
                .is_some(),
            "one-sided restart must reconnect automatically"
        );
        assert_eq!(ea.peer_store_lock().await.list().len(), 1);
        assert_eq!(eb2.peer_store_lock().await.list().len(), 1);

        ea.stop().await.unwrap();
        eb2.stop().await.unwrap();
        da.shutdown().await;
        db2.shutdown().await;
        ba.await.unwrap();
        bb2.await.unwrap();
    }

    // ── I08: discovery recovery over the native bridge ─────────────────────

    /// The `found` line the Swift plugin sends for `peer`.
    fn i08_found(session: u64, peer: DeviceId) -> String {
        serde_json::json!({
            "session": session,
            "events": [{
                "kind": "found",
                "instance": tauri_plugin_ios_bonjour::Service::instance_name(&peer.as_hex())
                    .unwrap(),
                "txt": { "device_id": peer.as_hex(), "port": "47990" },
            }]
        })
        .to_string()
    }

    /// Raw control events, exactly as they cross the Swift channel.
    fn i08_control(session: u64, kinds: &[&str]) -> String {
        let events: Vec<serde_json::Value> = kinds
            .iter()
            .map(|kind| match *kind {
                "registrationStopped" => serde_json::json!({
                    "kind": kind, "instance": "corvux-0001020304050607",
                }),
                _ => serde_json::json!({ "kind": kind }),
            })
            .collect();
        serde_json::json!({ "session": session, "events": events }).to_string()
    }

    /// Handle everything queued, as the bridge does: `(Found count, any
    /// registration-stopped)`.
    async fn i08_drain(
        native: &crate::sync::discovery::NativeDiscovery,
        rx: &mut tokio::sync::mpsc::Receiver<tauri_plugin_ios_bonjour::BonjourBatch>,
    ) -> (usize, bool) {
        let (mut found, mut stopped) = (0, false);
        while let Ok(batch) = rx.try_recv() {
            let outcome = native.handle_batch(batch).await;
            found += outcome
                .events
                .iter()
                .filter(|e| matches!(e, DiscoveryEvent::Found(_)))
                .count();
            stopped |= outcome.registration_stopped;
        }
        (found, stopped)
    }

    /// iOS stops our registration inside the 30-second refresh window, with
    /// every address unchanged. The advert comes back once; a stop that keeps
    /// repeating is restored with a growing wait, never in a tight loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn i08_registration_stopped_inside_the_refresh_window_is_restored() {
        let d = device("135790");
        let engine = boot(&d);
        let me = engine.identity().device_id();
        let (peer, _) = some_identity();
        pair_by_hand(&engine, peer, "corvux1:unused".into(), &d.pin).await;
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, rx) = engine
            .start_native_lan_discovery(plugin.clone())
            .await
            .unwrap();
        let bridge = spawn_test_native_bridge(engine.clone(), native.clone(), rx.unwrap());
        engine.start_listening_iroh(d.pin.clone()).await.unwrap();
        wait_for_ticket(&engine).await;
        let registers = || {
            plugin
                .log()
                .iter()
                .filter(|l| l.starts_with("register:"))
                .count()
        };
        assert!(wait_until(Duration::from_secs(5), || async { registers() > 0 }).await);
        // A wake just refreshed the advert, so another refresh is throttled.
        engine.refresh_lan_publication().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let before = registers();

        let system_stops_it = || {
            let (session, sink) = lan.sinks.lock().unwrap()[&me].clone();
            lan.adverts.lock().unwrap().remove(&me);
            sink(i08_control(session, &["registrationStopped"]));
        };
        system_stops_it();
        assert!(
            wait_until(Duration::from_secs(3), || async { registers() > before }).await,
            "the advert must come back although no address changed"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(registers(), before + 1, "exactly one new registration");
        assert!(lan.adverts.lock().unwrap().contains_key(&me));

        system_stops_it();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(registers(), before + 1, "a repeated stop backs off");
        assert!(
            wait_until(Duration::from_secs(8), || async {
                registers() == before + 2
            })
            .await,
            "and is still restored"
        );

        // Stop (and so a roost switch) while a restore is waiting: nothing is
        // published afterwards.
        system_stops_it();
        engine.stop().await.unwrap();
        native.shutdown().await;
        let after_stop = registers();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(registers(), after_stop, "no registration after stop");
        bridge.await.unwrap();
    }

    /// Swift restarts its browser on foreground and tells Rust first, so the
    /// same unchanged peer is accepted at once, not after `REEMIT_AFTER`. A
    /// restart notice from another session changes nothing.
    #[tokio::test]
    async fn i08_a_browse_restart_lets_an_unchanged_peer_through_at_once() {
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, rx) = crate::sync::discovery::NativeDiscovery::start(
            me,
            crate::sync::discovery::mdns::paired_lookup(|_| async { true }),
            plugin,
        )
        .await;
        let mut rx = rx.unwrap();
        let (session, sink) = lan.sinks.lock().unwrap().get(&me).cloned().unwrap();

        sink(i08_found(session, peer));
        assert_eq!(i08_drain(&native, &mut rx).await.0, 1, "first sighting");
        sink(i08_found(session, peer));
        assert_eq!(i08_drain(&native, &mut rx).await.0, 0, "repeat suppressed");

        sink(i08_control(session + 7, &["browseRestarted"]));
        sink(i08_found(session, peer));
        assert_eq!(
            i08_drain(&native, &mut rx).await.0,
            0,
            "a late notice from another session is rejected"
        );

        sink(i08_control(session, &["browseRestarted"]));
        sink(i08_found(session, peer));
        assert_eq!(
            i08_drain(&native, &mut rx).await.0,
            1,
            "the fresh sighting after a restart is accepted at once"
        );
        native.shutdown().await;
    }

    /// The batch queue is full when the system stops our registration and the
    /// browser restarts. Neither notice may be lost with the dropped batch.
    #[tokio::test]
    async fn i08_control_notices_survive_a_full_batch_queue() {
        use crate::sync::discovery::native::MAX_PENDING_NATIVE_BATCHES;
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, rx) = crate::sync::discovery::NativeDiscovery::start(
            me,
            crate::sync::discovery::mdns::paired_lookup(|_| async { true }),
            plugin,
        )
        .await;
        let mut rx = rx.unwrap();
        let (session, sink) = lan.sinks.lock().unwrap().get(&me).cloned().unwrap();

        sink(i08_found(session, peer));
        assert_eq!(i08_drain(&native, &mut rx).await.0, 1);
        for _ in 0..MAX_PENDING_NATIVE_BATCHES {
            sink(i08_found(session, peer));
        }
        // This batch does not fit.
        sink(i08_control(
            session,
            &["browseRestarted", "registrationStopped"],
        ));
        assert_eq!(
            rx.len(),
            MAX_PENDING_NATIVE_BATCHES,
            "premise: it was dropped"
        );

        let (found, stopped) = i08_drain(&native, &mut rx).await;
        assert!(stopped, "the stopped registration is still reported");
        assert_eq!(found, 1, "the restart still applies, once");
        native.shutdown().await;
    }

    /// Swift re-states a peer its browser still holds. Each sighting moves the
    /// expiry, so the peer stays past five minutes and goes once they stop.
    /// This is the Rust half of the contract; the re-statement itself is
    /// pinned by the Swift suite.
    #[tokio::test]
    async fn i08_a_repeated_sighting_keeps_the_peer_past_five_minutes() {
        use std::time::Duration;
        let me = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let peer = Identity::load_or_create(tempdir().unwrap().path())
            .unwrap()
            .device_id();
        let lan = Arc::new(FakeNativeLan::default());
        let plugin = FakeNativePlugin::new(lan.clone(), me);
        let (native, rx) = crate::sync::discovery::NativeDiscovery::start(
            me,
            crate::sync::discovery::mdns::paired_lookup(|_| async { true }),
            plugin,
        )
        .await;
        let mut rx = rx.unwrap();
        let (session, sink) = lan.sinks.lock().unwrap().get(&me).cloned().unwrap();
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        // Every 30 s for ten minutes.
        for period in 0..=20 {
            sink(i08_found(session, peer));
            let batch = rx.try_recv().unwrap();
            native.handle_batch_at(batch, at(period * 30)).await;
            assert!(
                native
                    .expire_stale_at(at(period * 30 + 29))
                    .await
                    .is_empty(),
                "still seen at {} s",
                period * 30
            );
        }
        // The last sighting was at 600 s.
        assert!(native.expire_stale_at(at(600 + 299)).await.is_empty());
        assert_eq!(native.expire_stale_at(at(600 + 301)).await.len(), 1);
        native.shutdown().await;
    }
}

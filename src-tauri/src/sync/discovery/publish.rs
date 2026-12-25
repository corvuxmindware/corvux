//! Publish the live iroh endpoint on the LAN, independent of any TCP listener.
//!
//! # Why this exists
//!
//! iroh 1.0.1 has no LAN discovery of its own. After both devices of a pair
//! restart, each one's stored ticket points at the OTHER's old UDP port, and
//! the only thing that can fix that without the internet is the peer
//! advertising its *current* address on the LAN (mDNS). That advert used to be
//! published only from the legacy-TCP branch of `sync_try_autostart`, which is
//! disabled — so on a cold restart nothing was published and both sides sat on
//! `dial timed out` against stale tickets.
//!
//! # One owner
//!
//! The engine owns exactly one publish loop per live iroh endpoint. It starts
//! in `start_listening_iroh` (so EVERY bind and rebind is covered: autostart,
//! manual hosting, lazy bind for an outbound dial, strict-P2P rebind) and stops
//! with the endpoint. Nothing else announces the iroh address.
//!
//! # What is published
//!
//! Only: the NodeId (public identity, same value as in a pairing ticket), the
//! LAN direct UDP addresses of the endpoint, and the UDP port. Never a PIN, a
//! token, a ticket or a pairing secret — and never a display name or a roost
//! name (review 2026-12-20, #2: the first cut handed those to the mDNS record
//! although this very paragraph promised otherwise). Port 0 is never
//! published, and an endpoint with no LAN address is WITHDRAWN rather than
//! advertised empty. A publisher failure is retried with bounded backoff and
//! never marks an address as published.
//!
//! # Who may see it
//!
//! The advert is automatic: it goes to every device on every network the user
//! joins, café Wi-Fi included. Two rules keep that acceptable:
//!
//! - **Nothing to reconnect to, nothing announced.** The engine feeds this
//!   loop the endpoint's addresses only while the roost has at least one
//!   paired peer (`SyncEngine::spawn_lan_publish`); with none it feeds an
//!   empty set, which withdraws the advert. A fresh install stays dark.
//! - **No names.** The record is the minimum a paired peer needs to dial us.
//!
//! What a LAN observer can STILL see is listed in `discovery::mdns`: the
//! service type, a permanent device id (instance name + `device_id`), the
//! iroh `node_id`, the UDP port and the device's own LAN addresses. Those
//! identify the device across networks; that is inherent to addressing it by
//! a stable key and is a design decision for a later change, not something
//! this loop can hide.
//!
//! # Compatibility note (service type)
//!
//! The record still goes out as `_corvux-sync._tcp.local.` while `port` now
//! carries a UDP (QUIC) port. Renaming the service type would make an updated
//! build invisible to an unupdated one for browsing, and nothing today dials
//! the record's SRV port as TCP (the legacy TCP listener is disabled), so the
//! name is left as it is. A peer that predates the iroh keys reads the same
//! record it always did and simply ignores `node_id` / `iroh_addrs`; a peer
//! that predates this change still SENDS the name keys, which this build reads
//! as optional. Moving to a `_udp` service — or declaring both during a
//! transition — is a deliberate, versioned protocol change and must update
//! the Apple `NSBonjourServices` declarations with it.

use std::collections::BTreeSet;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use tracing::{debug, warn};

use crate::sync::error::SyncResult;

/// Boxed future, so [`LanPublisher`] stays object-safe without a macro crate.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The production [`LanPublisher`]: registers the iroh endpoint's QUIC/UDP
/// port and LAN addresses as the mDNS service. The ENGINE owns the publish
/// loop (one owner for every bind, rebind and stop), so this is the only
/// place that calls `Discovery::announce`.
///
/// The advert carries no secret and no name: device id, node id, port and
/// LAN addresses only (`discovery::mdns` lists exactly what a LAN observer
/// can see). The engine publishes it only while this roost has a paired peer.
pub struct MdnsPublisher {
    pub discovery: super::Discovery,
}

impl LanPublisher for MdnsPublisher {
    fn publish<'a>(&'a self, advert: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
        Box::pin(async move {
            self.discovery
                .announce(advert.port, &advert.node_id, &advert.addrs)
                .await
        })
    }

    fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
        Box::pin(async move { self.discovery.unannounce().await })
    }

    fn refresh(&self) -> BoxFut<'_, ()> {
        Box::pin(async move { self.discovery.rebrowse() })
    }
}

/// A cap on advertised addresses. mDNS trims further to one TXT string.
const MAX_PUBLISHED_ADDRS: usize = 8;
/// First retry delay after a failed registration; doubles up to `RETRY_MAX`.
const RETRY_INITIAL: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// A registration the platform stopped is put back at once. One stopped again
/// within this time waits, longer each time (the retry delays above), so a
/// platform that keeps stopping it cannot spin the loop.
const RESTORE_STABLE: Duration = Duration::from_secs(60);

/// What a LAN peer needs to dial us right now. Contains nothing secret and
/// nothing that names the device or the roost: `discovery::mdns` turns
/// exactly this into the TXT record, and lists what a LAN observer can see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanAdvert {
    /// iroh EndpointId, hex.
    pub node_id: String,
    /// UDP port of the iroh endpoint. Never 0.
    pub port: u16,
    /// LAN-only direct addresses (private / link-local / ULA), sorted, deduped.
    pub addrs: Vec<SocketAddr>,
}

/// Where adverts go. The production implementation registers an mDNS service;
/// tests supply a recorder or an in-process LAN.
pub trait LanPublisher: Send + Sync + 'static {
    /// Register (or replace) our advert.
    fn publish<'a>(&'a self, advert: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>>;
    /// Remove our advert (we have no LAN address any more). An `Err` means the
    /// advert may still be up: the loop does not mark it withdrawn and retries.
    fn withdraw(&self) -> BoxFut<'_, SyncResult<()>>;
    /// Re-announce / re-browse after a wake or foreground (best effort).
    /// Default: nothing to do.
    fn refresh(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
    /// True once after the platform took our registration down on its own
    /// (iOS can). The loop then registers it again although no address
    /// changed. Default: the platform never does.
    fn take_lost_registration(&self) -> bool {
        false
    }
}

/// What the loop should do for the latest address set.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Already published exactly this, or nothing to withdraw.
    Skip,
    Publish(LanAdvert),
    Withdraw,
}

/// Dedupe state. `published` only ever holds what a publisher ACCEPTED, so a
/// failed registration is retried instead of being remembered as done.
#[derive(Debug, Default)]
pub struct PublishState {
    published: Option<LanAdvert>,
    /// An earlier loop may have left an advert registered that this state
    /// never saw (the registration lives in the publisher, not the loop, and
    /// a loop is aborted without withdrawing on refresh / rebind). Until the
    /// first publish or withdraw, an empty address set must withdraw.
    inherited: bool,
}

impl PublishState {
    /// State for a loop that replaces another one: assume something may be
    /// registered. Withdrawing is idempotent, so the worst case is one
    /// redundant withdraw.
    pub fn inherited() -> Self {
        Self {
            published: None,
            inherited: true,
        }
    }
}

/// LAN addresses worth advertising: LAN-range IPs with a real port.
pub fn lan_addr_set(addrs: &[SocketAddr]) -> BTreeSet<SocketAddr> {
    addrs
        .iter()
        .filter(|a| a.port() != 0 && super::mdns::is_lan_addr(&a.ip()))
        .copied()
        .collect()
}

impl PublishState {
    pub fn plan(&self, node_id: &str, addrs: &[SocketAddr]) -> Plan {
        let set = lan_addr_set(addrs);
        // Sorted by (ip, port), deterministic; cap so a host with a dozen
        // virtual adapters can't make an unbounded record.
        let addrs: Vec<SocketAddr> = set.into_iter().take(MAX_PUBLISHED_ADDRS).collect();
        let Some(first) = addrs.first() else {
            return if self.published.is_some() || self.inherited {
                Plan::Withdraw
            } else {
                Plan::Skip
            };
        };
        let advert = LanAdvert {
            node_id: node_id.to_string(),
            port: first.port(),
            addrs,
        };
        if self.published.as_ref() == Some(&advert) {
            Plan::Skip
        } else {
            Plan::Publish(advert)
        }
    }

    pub fn mark_published(&mut self, advert: LanAdvert) {
        self.published = Some(advert);
        self.inherited = false;
    }

    pub fn mark_withdrawn(&mut self) {
        self.published = None;
        self.inherited = false;
    }

    /// The platform stopped the registration: publish the same advert again,
    /// and if there is nothing to publish any more, still withdraw.
    pub fn mark_lost(&mut self) {
        self.published = None;
        self.inherited = true;
    }
}

/// Drive one endpoint's advert from its address stream until the stream ends
/// (or the caller aborts the task). Every address update is planned, deduped
/// and published; a failed publish is retried with bounded backoff even when no
/// new address arrives.
pub async fn run_publish_loop<S>(node_id: String, mut addrs: S, publisher: Arc<dyn LanPublisher>)
where
    S: Stream<Item = Vec<SocketAddr>> + Unpin,
{
    // A loop is restarted (refresh, rebind) without withdrawing, so the
    // previous loop's advert may still be registered: review round 2, N1.
    let mut state = PublishState::inherited();
    let mut latest: Option<Vec<SocketAddr>> = None;
    let mut retry_in: Option<Duration> = None;
    let mut warned = false;
    let mut lost_at: Option<tokio::time::Instant> = None;
    let mut restore_wait = Duration::ZERO;
    let mut hold_until: Option<tokio::time::Instant> = None;
    loop {
        match retry_in {
            Some(wait) => {
                tokio::select! {
                    next = addrs.next() => match next {
                        Some(a) => latest = Some(a),
                        None => break,
                    },
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            None => match addrs.next().await {
                Some(a) => latest = Some(a),
                None => break,
            },
        }
        // Only a registration we believe is up can be lost. A failed publish
        // has its own retry below.
        if publisher.take_lost_registration() && state.published.is_some() {
            state.mark_lost();
            let now = tokio::time::Instant::now();
            restore_wait = match lost_at {
                Some(at) if now.saturating_duration_since(at) < RESTORE_STABLE => {
                    (restore_wait * 2).clamp(RETRY_INITIAL, RETRY_MAX)
                }
                _ => Duration::ZERO,
            };
            lost_at = Some(now);
            hold_until = Some(now + restore_wait);
        }
        if let Some(until) = hold_until {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if !left.is_zero() {
                retry_in = Some(left);
                continue;
            }
            hold_until = None;
            // Not a failed publish: its backoff must not start from the wait.
            retry_in = None;
        }
        let Some(current) = latest.as_deref() else {
            continue;
        };
        match state.plan(&node_id, current) {
            Plan::Skip => retry_in = None,
            Plan::Withdraw => match publisher.withdraw().await {
                Ok(()) => {
                    state.mark_withdrawn();
                    retry_in = None;
                }
                Err(e) => {
                    // Not withdrawn: an advert may still be up, so keep
                    // planning a withdraw and retry on the publish backoff.
                    if !warned {
                        warn!(error = %e, "lan withdraw failed, will retry");
                        warned = true;
                    } else {
                        debug!(error = %e, "lan withdraw failed again, will retry");
                    }
                    retry_in = Some(match retry_in {
                        Some(d) => (d * 2).min(RETRY_MAX),
                        None => RETRY_INITIAL,
                    });
                }
            },
            Plan::Publish(advert) => match publisher.publish(&advert).await {
                Ok(()) => {
                    debug!(
                        port = advert.port,
                        n = advert.addrs.len(),
                        "lan publish: ok"
                    );
                    state.mark_published(advert);
                    retry_in = None;
                    warned = false;
                }
                Err(e) => {
                    if !warned {
                        warn!(error = %e, "lan publish failed — will retry");
                        warned = true;
                    } else {
                        debug!(error = %e, "lan publish failed again — will retry");
                    }
                    retry_in = Some(match retry_in {
                        Some(d) => (d * 2).min(RETRY_MAX),
                        None => RETRY_INITIAL,
                    });
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::error::{EngineError, SyncError};
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    fn stream_of(
        rx: mpsc::UnboundedReceiver<Vec<SocketAddr>>,
    ) -> futures_util::stream::BoxStream<'static, Vec<SocketAddr>> {
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) })
            .boxed()
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[derive(Default)]
    struct Recorder {
        log: Mutex<Vec<String>>,
        fail_next: Mutex<u32>,
        fail_withdraw: Mutex<u32>,
        /// Set by a test to say the platform stopped the registration.
        lost: std::sync::atomic::AtomicBool,
    }
    impl LanPublisher for Recorder {
        fn publish<'a>(&'a self, ad: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
            Box::pin(async move {
                let mut f = self.fail_next.lock().unwrap();
                if *f > 0 {
                    *f -= 1;
                    self.log.lock().unwrap().push("publish-failed".into());
                    return Err(SyncError::Engine(EngineError::Discovery("boom".into())));
                }
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("publish {} {:?}", ad.port, ad.addrs));
                Ok(())
            })
        }
        fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
            Box::pin(async move {
                let mut f = self.fail_withdraw.lock().unwrap();
                if *f > 0 {
                    *f -= 1;
                    self.log.lock().unwrap().push("withdraw-failed".into());
                    return Err(SyncError::Engine(EngineError::Discovery("boom".into())));
                }
                self.log.lock().unwrap().push("withdraw".into());
                Ok(())
            })
        }
        fn take_lost_registration(&self) -> bool {
            self.lost.swap(false, std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[test]
    fn plan_publishes_only_lan_addrs_and_never_port_zero() {
        let st = PublishState::default();
        let all = [
            sa("8.8.8.8:4000"),
            sa("127.0.0.1:4000"),
            sa("192.168.1.5:0"),
            sa("192.168.1.5:4000"),
            sa("10.0.0.2:4000"),
        ];
        let Plan::Publish(ad) = st.plan("n", &all) else {
            panic!("a LAN address is present")
        };
        assert_eq!(ad.addrs, vec![sa("10.0.0.2:4000"), sa("192.168.1.5:4000")]);
        assert_eq!(ad.port, 4000);
    }

    #[test]
    fn plan_withdraws_once_when_the_lan_address_disappears_and_never_advertises_empty() {
        let mut st = PublishState::default();
        assert_eq!(st.plan("n", &[]), Plan::Skip, "nothing to withdraw yet");
        assert_eq!(st.plan("n", &[sa("8.8.8.8:1")]), Plan::Skip);
        let Plan::Publish(ad) = st.plan("n", &[sa("192.168.1.5:4000")]) else {
            panic!()
        };
        st.mark_published(ad);
        assert_eq!(st.plan("n", &[sa("192.168.1.5:4000")]), Plan::Skip);
        assert_eq!(st.plan("n", &[sa("8.8.8.8:1")]), Plan::Withdraw);
        st.mark_withdrawn();
        assert_eq!(st.plan("n", &[]), Plan::Skip, "withdraw happens once");
    }

    #[test]
    fn plan_caps_the_number_of_published_addresses() {
        let many: Vec<SocketAddr> = (1..=40)
            .map(|i| sa(&format!("192.168.1.{i}:4000")))
            .collect();
        let Plan::Publish(ad) = PublishState::default().plan("n", &many) else {
            panic!()
        };
        assert_eq!(ad.addrs.len(), MAX_PUBLISHED_ADDRS);
    }

    #[tokio::test(start_paused = true)]
    async fn loop_dedupes_republishes_on_change_and_withdraws_when_empty() {
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        let a = vec![sa("192.168.1.5:4000")];
        tx.send(a.clone()).unwrap();
        tx.send(a.clone()).unwrap(); // identical -> skipped
        tx.send(vec![sa("192.168.1.5:4000"), sa("8.8.8.8:4000")])
            .unwrap(); // only WAN churn -> skipped
        tx.send(vec![sa("192.168.1.6:5000")]).unwrap(); // moved -> republish
        tx.send(vec![]).unwrap(); // gone -> withdraw
        drop(tx);
        task.await.unwrap();
        let log = rec.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "publish 4000 [192.168.1.5:4000]".to_string(),
                "publish 5000 [192.168.1.6:5000]".to_string(),
                "withdraw".to_string(),
            ]
        );
    }

    /// Review round 2, N1. The mDNS registration outlives a publish loop, so a
    /// replacement loop whose first address set is empty must withdraw
    /// whatever an earlier loop may have left registered.
    #[tokio::test(start_paused = true)]
    async fn a_restarted_loop_that_starts_empty_withdraws_the_old_advert() {
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let first = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        tx.send(vec![sa("192.168.1.5:4000")]).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        first.abort();
        let _ = first.await;

        let (tx2, rx2) = mpsc::unbounded_channel();
        let second = tokio::spawn(run_publish_loop("n".into(), stream_of(rx2), rec.clone()));
        tx2.send(vec![]).unwrap();
        tx2.send(vec![]).unwrap(); // still empty -> nothing more to do
        drop(tx2);
        second.await.unwrap();
        let log = rec.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "publish 4000 [192.168.1.5:4000]".to_string(),
                "withdraw".to_string(),
            ]
        );
    }

    #[test]
    fn a_state_inherited_from_an_earlier_loop_withdraws_once_when_empty() {
        let mut st = PublishState::inherited();
        assert_eq!(st.plan("n", &[]), Plan::Withdraw);
        st.mark_withdrawn();
        assert_eq!(st.plan("n", &[]), Plan::Skip);
        let mut st = PublishState::inherited();
        let Plan::Publish(ad) = st.plan("n", &[sa("192.168.1.5:4000")]) else {
            panic!("a LAN address is present")
        };
        st.mark_published(ad);
        st.mark_withdrawn();
        assert_eq!(st.plan("n", &[]), Plan::Skip, "nothing left to withdraw");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_registration_is_retried_without_a_new_address() {
        let rec = Arc::new(Recorder::default());
        *rec.fail_next.lock().unwrap() = 2;
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        tx.send(vec![sa("192.168.1.5:4000")]).unwrap();
        // No further address update: only the retry timer can recover this.
        tokio::time::sleep(Duration::from_secs(20)).await;
        let log = rec.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "publish-failed".to_string(),
                "publish-failed".to_string(),
                "publish 4000 [192.168.1.5:4000]".to_string(),
            ],
            "a failure must not be remembered as published"
        );
        drop(tx);
        task.await.unwrap();
    }

    /// Review #12: a failed withdraw must not be remembered as done; the loop
    /// retries it without any new address event.
    #[tokio::test(start_paused = true)]
    async fn a_failed_withdraw_is_retried_without_a_new_address() {
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        tx.send(vec![sa("192.168.1.5:4000")]).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        *rec.fail_withdraw.lock().unwrap() = 1;
        tx.send(vec![]).unwrap();
        // No further address update: only the retry timer can recover this.
        tokio::time::sleep(Duration::from_secs(20)).await;
        let log = rec.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "publish 4000 [192.168.1.5:4000]".to_string(),
                "withdraw-failed".to_string(),
                "withdraw".to_string(),
            ],
            "a failed withdraw must be retried, then stop once it succeeds"
        );
        drop(tx);
        task.await.unwrap();
    }

    /// A registration the platform stopped comes back without any address
    /// change: at once the first time, then later each time it is stopped
    /// again, and normally once it has stayed up.
    #[tokio::test(start_paused = true)]
    async fn a_lost_registration_is_restored_with_a_growing_wait() {
        use std::sync::atomic::Ordering::SeqCst;
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        let a = vec![sa("192.168.1.5:4000")];
        let count = || rec.log.lock().unwrap().len();
        let settle = |ms| tokio::time::sleep(Duration::from_millis(ms));
        // The engine wakes the loop with the unchanged address set.
        let stop_it = || {
            rec.lost.store(true, SeqCst);
            tx.send(a.clone()).unwrap();
        };
        tx.send(a.clone()).unwrap();
        settle(10).await;
        assert_eq!(count(), 1);

        stop_it();
        settle(10).await;
        assert_eq!(count(), 2, "first stop: restored at once");

        for (already, wait) in [(2, 2_000), (3, 4_000), (4, 8_000)] {
            stop_it();
            settle(wait - 100).await;
            // Other wakes during the wait must not cut it short.
            tx.send(a.clone()).unwrap();
            settle(10).await;
            assert_eq!(count(), already, "held for {wait} ms");
            settle(200).await;
            assert_eq!(count(), already + 1, "restored after {wait} ms");
        }

        settle(RESTORE_STABLE.as_millis() as u64).await;
        stop_it();
        settle(10).await;
        assert_eq!(count(), 6, "stable for a while: at once again");
        settle(120_000).await;
        assert_eq!(count(), 6, "one registration per stop");
        drop(tx);
        task.await.unwrap();
    }

    /// Losing a registration when nothing was up, or when the address is gone
    /// too, publishes nothing new; a maybe-live advert is still withdrawn.
    #[tokio::test(start_paused = true)]
    async fn a_lost_registration_with_no_address_left_is_withdrawn() {
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_publish_loop("n".into(), stream_of(rx), rec.clone()));
        tx.send(vec![sa("192.168.1.5:4000")]).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        rec.lost.store(true, std::sync::atomic::Ordering::SeqCst);
        tx.send(vec![]).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            rec.log.lock().unwrap().last().map(String::as_str),
            Some("withdraw")
        );
        drop(tx);
        task.await.unwrap();
    }
}

//! Platform-neutral bridge between the iOS native Bonjour plugin
//! (`tauri-plugin-ios-bonjour`) and the existing sync discovery pipeline.
//!
//! All trust decisions stay in Rust:
//! - Incoming raw JSON batches are length-checked BEFORE deserialization and
//!   parsed with bounded visitors (`events`, `txt` keys, entry bytes, total
//!   TXT bytes, instance bytes) so an oversized payload is rejected before an
//!   unbounded map or vec is ever allocated (SYN-I6).
//! - Every `Found` event goes through [`mdns::decode_lan_txt`] (device-id
//!   validation, self-filtering, LAN-only address filtering, old-peer name
//!   tolerance) and [`mdns::remember_peer`] (same `MAX_SEEN_PEERS = 256`
//!   paired-peer eviction protection as desktop/Android/macOS).
//! - Every `Lost` event matches cached entries with [`mdns::full_name_matches`].
//! - Late batches from stopped, replaced, or prior-roost sessions are dropped
//!   by both `closed` and `active_session` checks (before AND after awaiting
//!   `is_paired`).
//!
//! # Limits and recovery
//!
//! A batch over [`MAX_NATIVE_BATCH_JSON_BYTES`] or [`MAX_NATIVE_BATCH_EVENTS`]
//! is refused whole, and one that finds [`MAX_PENDING_NATIVE_BATCHES`] waiting
//! is dropped. Swift splits its output well below the first two. A sighting
//! that is lost comes back because Swift re-states what its browser still holds
//! every 30 s, at most 256 at a time: the 64 it tracks every time, the rest in
//! turn. That also keeps an unchanged peer (which `NWBrowser` mentions only
//! once) alive here past [`mdns`]'s expiry, and delivers a newcomer Swift
//! could not track under its 64-result cap: paired peers are recognised and
//! protected HERE, not in Swift. A removal that was dropped is caught by the
//! expiry. The bound: on a network with thousands of adverts an untracked
//! peer waits adverts / 192 periods for its turn, long enough to expire.
//!
//! Of the one-shot notices, browser restarted and registration stopped are
//! kept when their batch is dropped. Permission denied and browse error are
//! not: they are only logged.
//! - Publishing goes through [`NativeBonjourPublisher`] using
//!   [`mdns::build_txt_properties`] (exact allowlist, no names or secrets) and
//!   propagates plugin errors so `run_publish_loop` retries with backoff.
//! - Zero `tokio::spawn` calls live here (SYN-I4): the caller drains the
//!   bounded batch channel in its existing discovery bridge task.

// Platform-neutral so macOS unit/integration tests drive it with a fake plugin;
// production callers live behind `cfg(target_os = "ios")`.
#![cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use tokio::sync::{mpsc, Mutex, Notify};
use tracing::{debug, warn};

pub use tauri_plugin_ios_bonjour::{
    BonjourBatch, BonjourEvent, RefreshAck, Service, MAX_INSTANCE_BYTES, MAX_LIVE_RESULTS,
    MAX_TXT_BYTES, MAX_TXT_KEYS,
};

use crate::sync::error::{EngineError, SyncError, SyncResult};
use crate::sync::identity::DeviceId;

use super::mdns::{self, DiscoveryEvent, PairedLookup, SeenPeer};
use super::publish::{BoxFut, LanAdvert, LanPublisher};

/// Max raw JSON bytes accepted for one native Bonjour batch before parsing.
/// Swift splits at 64 KiB of encoded events: JSON escaping can make one 1 KiB
/// record several times longer, so a count alone would not bound this.
pub const MAX_NATIVE_BATCH_JSON_BYTES: usize = 96 * 1024;
/// Max events accepted in one batch (Swift sends <= 64).
pub const MAX_NATIVE_BATCH_EVENTS: usize = MAX_LIVE_RESULTS * 2;
/// Max batches buffered between the Swift channel callback and the Rust bridge.
pub const MAX_PENDING_NATIVE_BATCHES: usize = 64;
/// Max byte length of `source` / `message` metadata fields in alert events.
const MAX_SOURCE_BYTES: usize = 32;
const MAX_MESSAGE_BYTES: usize = 512;
const TXT_MAX_STRING_BYTES: usize = tauri_plugin_ios_bonjour::TXT_MAX_STRING_BYTES;

/// Callback invoked with a raw JSON batch string from Swift (or a fake plugin).
pub type RawBatchSink = Arc<dyn Fn(String) + Send + Sync>;

/// Interface implemented by the iOS plugin adapter and by fake plugins in tests.
pub trait NativeBonjourPlugin: Send + Sync + 'static {
    fn register(&self, service: Service) -> BoxFut<'_, SyncResult<()>>;
    fn deregister(&self) -> BoxFut<'_, SyncResult<()>>;
    fn start_browse(&self, on_batch: RawBatchSink) -> BoxFut<'_, SyncResult<u64>>;
    fn stop_browse(&self) -> BoxFut<'_, SyncResult<()>>;
    fn refresh(&self) -> BoxFut<'_, SyncResult<RefreshAck>>;
}

/// Result of processing one native batch on [`NativeDiscovery`].
#[derive(Debug, Default)]
pub struct NativeBatchOutcome {
    pub events: Vec<DiscoveryEvent>,
    /// True when the active session reported `RegistrationStopped`, so the
    /// bridge should ask the engine to re-publish its live advert.
    pub registration_stopped: bool,
}

/// Bounded map deserializer enforcing `MAX_TXT_KEYS`, per-entry 255 B, and
/// total `MAX_TXT_BYTES` (1 KiB) WHILE inserting — never building an oversized
/// `BTreeMap` in memory first.
struct BoundedTxtMap(BTreeMap<String, String>);

impl<'de> Deserialize<'de> for BoundedTxtMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct TxtVisitor;

        impl<'de> Visitor<'de> for TxtVisitor {
            type Value = BoundedTxtMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded Bonjour TXT map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut out = BTreeMap::new();
                let mut total_bytes = 0usize;
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if out.len() >= MAX_TXT_KEYS {
                        return Err(de::Error::custom("too many TXT keys"));
                    }
                    let entry_bytes = key.len().saturating_add(1).saturating_add(value.len());
                    if entry_bytes > TXT_MAX_STRING_BYTES {
                        return Err(de::Error::custom("TXT entry exceeds 255 bytes"));
                    }
                    total_bytes = total_bytes.saturating_add(entry_bytes);
                    if total_bytes > MAX_TXT_BYTES {
                        return Err(de::Error::custom("TXT record exceeds 1 KiB"));
                    }
                    out.insert(key, value);
                }
                Ok(BoundedTxtMap(out))
            }
        }

        deserializer.deserialize_map(TxtVisitor)
    }
}

/// Bounded event payload parsed without building unbounded maps/vecs.
enum BoundedEvent {
    Found {
        instance: String,
        txt: BTreeMap<String, String>,
    },
    Lost {
        instance: String,
    },
    PermissionDenied {
        source: String,
        code: i32,
        message: String,
    },
    BrowseError {
        source: Option<String>,
        code: i32,
        message: String,
    },
    RegistrationStopped {
        instance: String,
    },
    BrowseRestarted,
}

impl<'de> Deserialize<'de> for BoundedEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct EventVisitor;

        impl<'de> Visitor<'de> for EventVisitor {
            type Value = BoundedEvent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded Bonjour event object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind: Option<String> = None;
                let mut instance: Option<String> = None;
                let mut txt: Option<BoundedTxtMap> = None;
                let mut source: Option<String> = None;
                let mut code: Option<i32> = None;
                let mut message: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            let v: String = map.next_value()?;
                            if v.len() > MAX_SOURCE_BYTES {
                                return Err(de::Error::custom("event kind too long"));
                            }
                            kind = Some(v);
                        }
                        "instance" => {
                            let v: Option<String> = map.next_value()?;
                            if let Some(ref s) = v {
                                if s.len() > MAX_INSTANCE_BYTES {
                                    return Err(de::Error::custom("instance name too long"));
                                }
                            }
                            instance = v;
                        }
                        "txt" => {
                            txt = map.next_value::<Option<BoundedTxtMap>>()?;
                        }
                        "source" => {
                            let v: Option<String> = map.next_value()?;
                            if let Some(ref s) = v {
                                if s.len() > MAX_SOURCE_BYTES {
                                    return Err(de::Error::custom("source too long"));
                                }
                            }
                            source = v;
                        }
                        "code" => {
                            code = map.next_value::<Option<i32>>()?;
                        }
                        "message" => {
                            let v: Option<String> = map.next_value()?;
                            if let Some(ref s) = v {
                                if s.len() > MAX_MESSAGE_BYTES {
                                    return Err(de::Error::custom("message too long"));
                                }
                            }
                            message = v;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                match kind.as_deref() {
                    Some("found") => Ok(BoundedEvent::Found {
                        instance: instance.ok_or_else(|| de::Error::missing_field("instance"))?,
                        txt: txt.ok_or_else(|| de::Error::missing_field("txt"))?.0,
                    }),
                    Some("lost") => Ok(BoundedEvent::Lost {
                        instance: instance.ok_or_else(|| de::Error::missing_field("instance"))?,
                    }),
                    Some("permissionDenied") => Ok(BoundedEvent::PermissionDenied {
                        source: source.ok_or_else(|| de::Error::missing_field("source"))?,
                        code: code.ok_or_else(|| de::Error::missing_field("code"))?,
                        message: message.ok_or_else(|| de::Error::missing_field("message"))?,
                    }),
                    Some("browseError") => Ok(BoundedEvent::BrowseError {
                        source,
                        code: code.ok_or_else(|| de::Error::missing_field("code"))?,
                        message: message.ok_or_else(|| de::Error::missing_field("message"))?,
                    }),
                    Some("registrationStopped") => Ok(BoundedEvent::RegistrationStopped {
                        instance: instance.ok_or_else(|| de::Error::missing_field("instance"))?,
                    }),
                    Some("browseRestarted") => Ok(BoundedEvent::BrowseRestarted),
                    Some(_) => Err(de::Error::custom("unknown Bonjour event kind")),
                    None => Err(de::Error::missing_field("kind")),
                }
            }
        }

        deserializer.deserialize_map(EventVisitor)
    }
}

struct BoundedEvents(Vec<BonjourEvent>);

impl<'de> Deserialize<'de> for BoundedEvents {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct EventsVisitor;

        impl<'de> Visitor<'de> for EventsVisitor {
            type Value = BoundedEvents;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded array of Bonjour events")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(ev) = seq.next_element::<BoundedEvent>()? {
                    if out.len() >= MAX_NATIVE_BATCH_EVENTS {
                        return Err(de::Error::custom("too many events in batch"));
                    }
                    let converted = match ev {
                        BoundedEvent::Found { instance, txt } => {
                            BonjourEvent::Found { instance, txt }
                        }
                        BoundedEvent::Lost { instance } => BonjourEvent::Lost { instance },
                        BoundedEvent::PermissionDenied {
                            source,
                            code,
                            message,
                        } => BonjourEvent::PermissionDenied {
                            source,
                            code,
                            message,
                        },
                        BoundedEvent::BrowseError {
                            source,
                            code,
                            message,
                        } => BonjourEvent::BrowseError {
                            source,
                            code,
                            message,
                        },
                        BoundedEvent::RegistrationStopped { instance } => {
                            BonjourEvent::RegistrationStopped { instance }
                        }
                        BoundedEvent::BrowseRestarted => BonjourEvent::BrowseRestarted,
                    };
                    out.push(converted);
                }
                Ok(BoundedEvents(out))
            }
        }

        deserializer.deserialize_seq(EventsVisitor)
    }
}

struct BoundedBatchWire {
    session: u64,
    events: Vec<BonjourEvent>,
}

impl<'de> Deserialize<'de> for BoundedBatchWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct BatchVisitor;

        impl<'de> Visitor<'de> for BatchVisitor {
            type Value = BoundedBatchWire;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bounded BonjourBatch object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut session: Option<u64> = None;
                let mut events: Option<BoundedEvents> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "session" => session = Some(map.next_value()?),
                        "events" => events = Some(map.next_value()?),
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(BoundedBatchWire {
                    session: session.ok_or_else(|| de::Error::missing_field("session"))?,
                    events: events.ok_or_else(|| de::Error::missing_field("events"))?.0,
                })
            }
        }

        deserializer.deserialize_map(BatchVisitor)
    }
}

/// Rejects an oversized raw payload on its byte length BEFORE invoking
/// `serde_json`, then parses with bounded map/vec visitors.
pub fn decode_native_batch_json(bytes: &[u8]) -> Result<BonjourBatch, &'static str> {
    if bytes.len() > MAX_NATIVE_BATCH_JSON_BYTES {
        return Err("native Bonjour batch exceeds byte limit");
    }
    let wire: BoundedBatchWire =
        serde_json::from_slice(bytes).map_err(|_| "invalid or oversized native Bonjour batch")?;
    Ok(BonjourBatch {
        session: wire.session,
        events: wire.events,
    })
}

/// The notices of a batch the full queue refused. Swift does not re-state
/// them, so the next handled batch applies them.
#[derive(Default)]
struct DroppedNotices {
    browse_restarted: bool,
    registration_stopped: bool,
}

struct NativeDiscoveryInner {
    plugin: Arc<dyn NativeBonjourPlugin>,
    dropped: StdMutex<DroppedNotices>,
    /// The system took our registration down and the publish loop has not yet
    /// registered it again.
    registration_lost: AtomicBool,
    our_device_id: DeviceId,
    is_paired: PairedLookup,
    closed: AtomicBool,
    closed_notify: Notify,
    active_session: AtomicU64,
    seen: Mutex<HashMap<DeviceId, SeenPeer>>,
}

/// Handle owning one native Bonjour discovery lifecycle (mirrors [`mdns::Discovery`]).
#[derive(Clone)]
pub struct NativeDiscovery {
    inner: Arc<NativeDiscoveryInner>,
}

impl NativeDiscovery {
    /// Create a native discovery handle, start browsing, and return a bounded
    /// receiver of validated batches. If `start_browse` fails, returns
    /// `(handle, None)` so the publisher stays installed and callers can still
    /// shut down cleanly (same contract as `SyncEngine::start_lan_discovery`).
    pub async fn start(
        our_device_id: DeviceId,
        is_paired: PairedLookup,
        plugin: Arc<dyn NativeBonjourPlugin>,
    ) -> (Self, Option<mpsc::Receiver<BonjourBatch>>) {
        let inner = Arc::new(NativeDiscoveryInner {
            plugin: plugin.clone(),
            our_device_id,
            is_paired,
            closed: AtomicBool::new(false),
            closed_notify: Notify::new(),
            active_session: AtomicU64::new(0),
            seen: Mutex::new(HashMap::new()),
            dropped: StdMutex::new(DroppedNotices::default()),
            registration_lost: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel(MAX_PENDING_NATIVE_BATCHES);
        let sink_inner = inner.clone();
        let on_batch: RawBatchSink = Arc::new(move |json: String| {
            if sink_inner.closed.load(Ordering::SeqCst) {
                return;
            }
            let batch = match decode_native_batch_json(json.as_bytes()) {
                Ok(batch) => batch,
                Err(reason) => {
                    debug!(reason, "sync: dropping invalid native Bonjour batch");
                    return;
                }
            };
            let current = sink_inner.active_session.load(Ordering::SeqCst);
            if current != 0 && batch.session != current {
                return;
            }
            // Held across the send, so the batch that takes the notices
            // cannot run between the refusal and their being recorded.
            let mut dropped = sink_inner.dropped.lock().unwrap_or_else(|p| p.into_inner());
            match tx.try_send(batch) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(batch)) => {
                    for event in &batch.events {
                        match event {
                            BonjourEvent::BrowseRestarted => dropped.browse_restarted = true,
                            BonjourEvent::RegistrationStopped { .. } => {
                                dropped.registration_stopped = true
                            }
                            _ => {}
                        }
                    }
                    debug!("sync: native Bonjour batch queue full — dropping batch");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    debug!("sync: native Bonjour batch queue closed — dropping batch");
                }
            }
        });

        let handle = Self { inner };
        match plugin.start_browse(on_batch).await {
            Ok(session) => {
                if handle.inner.closed.load(Ordering::SeqCst) {
                    let _ = plugin.stop_browse().await;
                    return (handle, None);
                }
                handle.inner.active_session.store(session, Ordering::SeqCst);
                (handle, Some(rx))
            }
            Err(e) => {
                warn!(error = %e, "sync: native Bonjour browse failed to start");
                (handle, None)
            }
        }
    }

    /// Build the [`LanPublisher`] adapter tied to this discovery handle so
    /// `refresh()` resets `seen` emit timestamps together with Swift's browse
    /// restart.
    pub fn publisher(&self) -> Arc<dyn LanPublisher> {
        Arc::new(NativeBonjourPublisher {
            inner: self.inner.clone(),
        })
    }

    fn session_is_live(&self, session: u64) -> bool {
        if self.inner.closed.load(Ordering::SeqCst) {
            return false;
        }
        let active = self.inner.active_session.load(Ordering::SeqCst);
        active != 0 && session == active
    }

    /// Process one bounded batch from the bridge. Drops stale batches from
    /// stopped or replaced sessions both before AND after awaiting `is_paired`.
    pub async fn handle_batch(&self, batch: BonjourBatch) -> NativeBatchOutcome {
        self.handle_batch_at(batch, std::time::Instant::now()).await
    }

    /// [`Self::handle_batch`] with the sighting time given, so a test can show
    /// that a repeated sighting moves the expiry.
    pub async fn handle_batch_at(
        &self,
        batch: BonjourBatch,
        now: std::time::Instant,
    ) -> NativeBatchOutcome {
        let mut outcome = NativeBatchOutcome::default();
        if !self.session_is_live(batch.session) {
            return outcome;
        }
        let dropped =
            std::mem::take(&mut *self.inner.dropped.lock().unwrap_or_else(|p| p.into_inner()));
        if dropped.browse_restarted {
            mdns::reset_last_emit(&mut *self.inner.seen.lock().await);
        }
        if dropped.registration_stopped {
            self.registration_stopped(&mut outcome);
        }

        for event in batch.events {
            if !self.session_is_live(batch.session) {
                break;
            }
            match event {
                BonjourEvent::Found { instance: _, txt } => {
                    // Display-only IP picked from the first LAN `iroh_addrs`
                    // entry (never a spoofed public IP).
                    let addr = first_lan_ip(&txt);
                    let port = txt
                        .get("port")
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(0);
                    match mdns::decode_lan_txt(&txt, self.inner.our_device_id, addr, port) {
                        Ok(Some(peer)) => {
                            // Ask BEFORE taking `seen` lock: the lookup awaits
                            // the pairing store.
                            let paired = (self.inner.is_paired)(peer.device_id).await;
                            // Re-check session after the await so a concurrent
                            // stop or roost switch drops this event cleanly.
                            if !self.session_is_live(batch.session) {
                                break;
                            }
                            let mut seen = self.inner.seen.lock().await;
                            let remembered =
                                mdns::remember_peer(&mut seen, peer.clone(), paired, now);
                            drop(seen);
                            if let Some(device_id) = remembered.evicted {
                                outcome.events.push(DiscoveryEvent::Lost { device_id });
                            }
                            if remembered.emit {
                                outcome.events.push(DiscoveryEvent::Found(peer));
                            }
                        }
                        Ok(None) => {
                            // Our own advertisement — skip silently.
                        }
                        Err(reason) => {
                            debug!(reason, "sync: ignoring malformed native Bonjour peer");
                        }
                    }
                }
                BonjourEvent::Lost { instance } => {
                    let mut seen = self.inner.seen.lock().await;
                    let removed_id = seen
                        .iter()
                        .find(|(_, entry)| mdns::full_name_matches(&entry.peer, &instance))
                        .map(|(id, _)| *id);
                    if let Some(device_id) = removed_id {
                        seen.remove(&device_id);
                        drop(seen);
                        outcome.events.push(DiscoveryEvent::Lost { device_id });
                    }
                }
                BonjourEvent::PermissionDenied { source, code, .. } => {
                    // Never log TXT records, names, or device ids.
                    warn!(source = %source, code, "sync: local network access denied by iOS");
                }
                BonjourEvent::BrowseError { code, .. } => {
                    debug!(code, "sync: native Bonjour browse error");
                }
                BonjourEvent::RegistrationStopped { .. } => {
                    self.registration_stopped(&mut outcome);
                }
                BonjourEvent::BrowseRestarted => {
                    mdns::reset_last_emit(&mut *self.inner.seen.lock().await);
                }
            }
        }
        outcome
    }

    fn registration_stopped(&self, outcome: &mut NativeBatchOutcome) {
        self.inner.registration_lost.store(true, Ordering::SeqCst);
        outcome.registration_stopped = true;
    }

    /// Expire cached peers older than `SEEN_TTL`, mirroring `mdns::Discovery`.
    /// Swift re-states a peer its browser still holds, so this catches only
    /// removals that never arrived.
    pub async fn expire_stale(&self) -> Vec<DiscoveryEvent> {
        self.expire_stale_at(std::time::Instant::now()).await
    }

    /// [`Self::expire_stale`] against an explicit clock, so a test can move
    /// past `SEEN_TTL` forward in time. (Backdating the cache instead would
    /// need `Instant` subtraction, which panics on Windows soon after boot,
    /// SYN-I18.)
    pub async fn expire_stale_at(&self, now: std::time::Instant) -> Vec<DiscoveryEvent> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let expired = mdns::expire_seen(&mut *self.inner.seen.lock().await, now);
        expired
            .into_iter()
            .map(|device_id| DiscoveryEvent::Lost { device_id })
            .collect()
    }

    /// Completes once [`Self::shutdown`] has been called, so the bridge task
    /// can exit immediately even if a sender clone outlives shutdown.
    pub async fn wait_closed(&self) {
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        let notified = self.inner.closed_notify.notified();
        if self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }

    /// Retire a handle that a newer native discovery has already replaced.
    /// Closes it on the Rust side only (no further batches, bridge exits,
    /// cache cleared) and makes NO plugin call: the newer `start_browse` and
    /// `register` already replaced this handle's browse and advert inside the
    /// shared Swift plugin, and a `stop_browse` / `deregister` from here
    /// would stop the replacement's instead.
    pub async fn close_superseded(&self) {
        self.close_local().await;
    }

    async fn close_local(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.active_session.store(0, Ordering::SeqCst);
        self.inner.closed_notify.notify_waiters();
        self.inner.seen.lock().await.clear();
    }

    /// Stop native browsing and withdraw the advert. Drops all future batches.
    ///
    /// The Swift plugin is ONE process-wide instance: `stop_browse` and
    /// `deregister` stop whatever browse and advert are live, whoever started
    /// them. Call this only on the newest handle. A handle that a newer
    /// discovery has already replaced must use [`Self::close_superseded`].
    pub async fn shutdown(&self) {
        self.close_local().await;
        if let Err(e) = self.inner.plugin.stop_browse().await {
            debug!(error = %e, "sync: native Bonjour stop_browse failed on shutdown");
        }
        if let Err(e) = self.inner.plugin.deregister().await {
            debug!(error = %e, "sync: native Bonjour deregister failed on shutdown");
        }
    }
}

/// [`LanPublisher`] backed by the native Bonjour plugin (I01 + I02).
/// Uses [`mdns::build_txt_properties`] verbatim and propagates errors so
/// `run_publish_loop` retries with backoff.
struct NativeBonjourPublisher {
    inner: Arc<NativeDiscoveryInner>,
}

// A closed handle (shut down, or superseded by a newer discovery) never
// touches the shared Swift plugin: its advert and browse may now belong to the
// replacement, so `publish`, `withdraw` and `refresh` all stop at `closed`.
impl LanPublisher for NativeBonjourPublisher {
    fn publish<'a>(&'a self, advert: &'a LanAdvert) -> BoxFut<'a, SyncResult<()>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::SeqCst) {
                // An error, not Ok: the publish loop must never record a
                // closed handle's advert as live.
                return Err(SyncError::Engine(EngineError::Discovery(
                    "native Bonjour discovery is closed".into(),
                )));
            }
            let instance = Service::instance_name(&self.inner.our_device_id.as_hex())
                .map_err(|e| SyncError::Engine(EngineError::Discovery(e.to_string())))?;
            let txt_map: BTreeMap<String, String> = mdns::build_txt_properties(
                self.inner.our_device_id,
                advert.port,
                &advert.node_id,
                &advert.addrs,
            )
            .into_iter()
            .collect();
            let service = Service::new(instance, advert.port, txt_map)
                .map_err(|e| SyncError::Engine(EngineError::Discovery(e.to_string())))?;
            self.inner.plugin.register(service).await
        })
    }

    fn withdraw(&self) -> BoxFut<'_, SyncResult<()>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::SeqCst) {
                // Nothing of ours is left to withdraw: `shutdown` already
                // deregistered, or the live advert belongs to a newer handle.
                return Ok(());
            }
            self.inner.plugin.deregister().await
        })
    }

    fn take_lost_registration(&self) -> bool {
        self.inner.registration_lost.swap(false, Ordering::SeqCst)
    }

    fn refresh(&self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::SeqCst) {
                return;
            }
            mdns::reset_last_emit(&mut *self.inner.seen.lock().await);
            match self.inner.plugin.refresh().await {
                Ok(_) => {}
                Err(e) => {
                    warn!(error = %e, "sync: native Bonjour refresh failed");
                }
            }
        })
    }
}

fn first_lan_ip(txt: &BTreeMap<String, String>) -> String {
    txt.get("iroh_addrs")
        .into_iter()
        .flat_map(|s| s.split(','))
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .find(|sa| mdns::is_lan_addr(&sa.ip()))
        .map(|sa| sa.ip().to_string())
        .unwrap_or_default()
}

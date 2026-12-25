//! The startup path the command layer and the tests share.
//!
//! `sync_try_autostart` / `sync_init_inner` / the discovery bridge used to
//! hold this logic inline, so the cold-restart tests re-implemented it by hand
//! and a regression in the command layer passed every test. These methods are
//! the single copy: production calls them, and so do the tests.

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::sync::crypto::pairing::Pin;
use crate::sync::discovery::publish::MdnsPublisher;
use crate::sync::discovery::{Discovery, DiscoveryEvent, NativeBonjourPlugin, NativeDiscovery};
use crate::sync::error::SyncResult;
use tauri_plugin_ios_bonjour::BonjourBatch;

use super::engine::SyncEngine;
use super::lan_hint::LanHintOutcome;

impl SyncEngine {
    /// What autostart does once the engine exists: bring the iroh listener
    /// back with the saved hosting PIN (if any), then redial every known peer.
    /// `None` = a device that only ever paired by scanning; it binds lazily on
    /// its first dial. A listener failure is logged and the redial still runs
    /// (outbound-only). Callers must NOT hold the global engine mutex here:
    /// both steps do network I/O.
    pub async fn resume_after_init(&self, iroh_pin: Option<Pin>) {
        if let Some(pin) = iroh_pin {
            if let Err(e) = self.start_listening_iroh(pin).await {
                warn!(error = %e, "sync: iroh listener resume failed");
            }
        } else {
            debug!("sync: no iroh hosting PIN available — outbound-only iroh");
        }
        self.reconnect_all_known_peers().await;
    }

    /// The LAN-hint half of the discovery bridge. A `Found` advert that names
    /// an iroh node id and carries addresses is handed to
    /// [`SyncEngine::on_lan_advert`] (which gates on pairing and the
    /// NodeId/device binding). Everything else returns `None`. Address hint
    /// only: auth is unchanged.
    pub async fn on_discovery_event(&self, ev: &DiscoveryEvent) -> Option<LanHintOutcome> {
        let DiscoveryEvent::Found(peer) = ev else {
            return None;
        };
        let node_id_str = peer.node_id.as_deref()?;
        if peer.iroh_addrs.is_empty() {
            return None;
        }
        match node_id_str.parse::<iroh::EndpointId>() {
            Ok(node_id) => {
                let outcome = self
                    .on_lan_advert(peer.device_id, node_id, peer.iroh_addrs.clone())
                    .await;
                debug!(?outcome, "sync: LAN advert handled");
                Some(outcome)
            }
            Err(e) => {
                debug!(error = %e, "sync: discovered peer's node_id did not parse -- ignoring LAN advert");
                None
            }
        }
    }

    /// Start mDNS: the daemon, the engine-owned publisher, and the browser.
    /// The caller must have taken the Android multicast lock BEFORE this (the
    /// browser needs it to see any peer).
    ///
    /// The receiver is `None` when the browser failed to start (warned, not
    /// fatal): the publisher is still installed and the `Discovery` still
    /// returned so the caller can own and shut it down, but there is nothing
    /// to bridge. Manual IP pairing still works.
    #[allow(clippy::type_complexity)]
    pub async fn start_lan_discovery(
        &self,
    ) -> SyncResult<(Discovery, Option<mpsc::UnboundedReceiver<DiscoveryEvent>>)> {
        let discovery = Discovery::start(self.identity().device_id())?;
        let (tx, rx) = mpsc::unbounded_channel();
        // SY-6: tell the bounded advert cache which advertisers are paired
        // peers, so a flood of fake LAN adverts can never push one out.
        let paired = self.paired_lookup();
        // H1: publish the live iroh endpoint over mDNS. The engine owns the
        // loop, so it also covers an endpoint bound before or after this.
        self.set_lan_publisher(Some(Arc::new(MdnsPublisher {
            discovery: discovery.clone(),
        })))
        .await;
        match discovery.browse_with_paired(tx, paired) {
            Ok(()) => Ok((discovery, Some(rx))),
            Err(e) => {
                warn!(error = %e, "sync: mdns browse failed to start");
                Ok((discovery, None))
            }
        }
    }

    /// Start the native iOS Bonjour path (no raw `mdns-sd` socket).
    ///
    /// Installs [`NativeBonjourPublisher`] as the engine-owned publisher and
    /// begins bounded native browsing. Returns `(handle, None)` if browsing
    /// fails to start so the publisher stays installed and callers still own
    /// shutdown — exact same return shape as [`Self::start_lan_discovery`].
    #[allow(clippy::type_complexity)]
    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    pub async fn start_native_lan_discovery(
        &self,
        plugin: Arc<dyn NativeBonjourPlugin>,
    ) -> SyncResult<(NativeDiscovery, Option<mpsc::Receiver<BonjourBatch>>)> {
        let (discovery, rx) =
            NativeDiscovery::start(self.identity().device_id(), self.paired_lookup(), plugin).await;
        self.set_lan_publisher(Some(discovery.publisher())).await;
        Ok((discovery, rx))
    }
}

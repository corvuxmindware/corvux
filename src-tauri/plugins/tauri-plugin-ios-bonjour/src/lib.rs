//! Corvux-internal Tauri plugin that publishes the live iroh port over
//! native Bonjour on iOS.
//!
//! # Why this exists
//!
//! iOS blocks the raw multicast that `mdns-sd` uses without the
//! `com.apple.developer.networking.multicast` entitlement, which Corvux does
//! not have, so after both devices of a pair restart an iPhone neither
//! announces nor hears anything. Bonjour for a service type declared in
//! `NSBonjourServices` (`_corvux-sync._tcp`) needs only the Local Network
//! permission (Apple TN3179).
//!
//! # What it does, and does not, do
//!
//! - Publishes ONE registration that names the port iroh already bound. It
//!   never binds a socket: an `NWListener` would advertise its OWN port, not
//!   iroh's.
//! - Advertises only what Rust hands it. The TXT record is the allowlist
//!   `sync::discovery::mdns::build_txt_properties` builds (device id, port,
//!   node id, LAN addresses) and the instance name is `corvux-<16 hex>`; the
//!   Swift side builds nothing. [`models::Service::new`] refuses anything
//!   else before it can reach the network — no display name, roost name,
//!   path, PIN, token or ticket.
//! - Does not browse, and makes no trust decision: an advert is an address
//!   hint, and pairing stays in Rust.
//! - Has NO webview-reachable command. Rust drives it through
//!   [`IosBonjourExt`], so page script can never advertise anything.
//!
//! Desktop / Android do not register the plugin. The platform-neutral half
//! ([`Registration`], [`Service`]) compiles everywhere, so the app crate's
//! `tests/ios_bonjour_registration.rs` drives it on a Mac against a fake
//! [`Registrar`].

#[cfg(target_os = "ios")]
use tauri::{
    plugin::{Builder, TauriPlugin},
    Manager, Runtime,
};
#[cfg(not(target_os = "ios"))]
use tauri::{
    plugin::{Builder, TauriPlugin},
    Runtime,
};

pub use error::{Error, Result};
pub use models::{
    BonjourBatch, BonjourEvent, RefreshAck, RegisterAck, RegisterArgs, Service, ALLOWED_TXT_KEYS,
    INSTANCE_PREFIX, MAX_INSTANCE_BYTES, MAX_LIVE_RESULTS, MAX_TXT_BYTES, MAX_TXT_KEYS,
    TXT_MAX_STRING_BYTES,
};
pub use registration::{
    BoxFut, Registrar, Registration, Slot, DEREGISTER_TIMEOUT, REGISTER_TIMEOUT,
};

mod error;
mod models;
mod registration;

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_ios_bonjour);

/// The single registration and browse handle this app owns. Present in state
/// only on iOS.
///
/// It is created once, in [`init`], and every caller shares it: the Swift
/// plugin keeps a single native registration slot and a single browser, so a
/// second Rust-side handle would let one caller believe nothing is up while
/// another's advert or browser still is.
#[cfg(target_os = "ios")]
pub struct IosBonjour {
    registration: std::sync::Arc<Registration>,
    browser: std::sync::Arc<dyn BrowserBridge>,
}

#[cfg(target_os = "ios")]
impl std::fmt::Debug for IosBonjour {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IosBonjour").finish_non_exhaustive()
    }
}

/// Callback receiving raw JSON batches from Swift before deserialization so
/// the sync layer can enforce byte and map limits first.
#[cfg(target_os = "ios")]
pub type RawBatchCallback = std::sync::Arc<dyn Fn(String) + Send + Sync>;

/// How long `startBrowse`, `stopBrowse`, or `refresh` may wait on Swift.
#[cfg(target_os = "ios")]
pub const BROWSE_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(target_os = "ios")]
trait BrowserBridge: Send + Sync + 'static {
    fn start_browse(&self, on_json: RawBatchCallback) -> BoxFut<'_, Result<u64>>;
    fn stop_browse(&self) -> BoxFut<'_, Result<()>>;
    fn refresh(&self) -> BoxFut<'_, Result<RefreshAck>>;
}

#[cfg(target_os = "ios")]
impl IosBonjour {
    /// Shared handle on the registration. `publish` replaces, `withdraw` is
    /// idempotent, and both return the plugin's error.
    pub fn registration(&self) -> std::sync::Arc<Registration> {
        self.registration.clone()
    }

    /// Start (or replace) the native Bonjour browse session. Returns the
    /// monotonic Swift session id; raw JSON batches are passed to `on_json`.
    pub async fn start_browse(&self, on_json: RawBatchCallback) -> Result<u64> {
        match tokio::time::timeout(BROWSE_CALL_TIMEOUT, self.browser.start_browse(on_json)).await {
            Ok(inner) => inner,
            Err(_) => Err(Error::Timeout("startBrowse")),
        }
    }

    /// Stop the native Bonjour browse session and release its channel.
    pub async fn stop_browse(&self) -> Result<()> {
        match tokio::time::timeout(BROWSE_CALL_TIMEOUT, self.browser.stop_browse()).await {
            Ok(inner) => inner,
            Err(_) => Err(Error::Timeout("stopBrowse")),
        }
    }

    /// Refresh browsing (if running) and the active live advert (if any).
    pub async fn refresh(&self) -> Result<RefreshAck> {
        match tokio::time::timeout(BROWSE_CALL_TIMEOUT, self.browser.refresh()).await {
            Ok(inner) => inner,
            Err(_) => Err(Error::Timeout("refresh")),
        }
    }
}

#[cfg(target_os = "ios")]
pub trait IosBonjourExt<R: Runtime> {
    fn ios_bonjour(&self) -> &IosBonjour;
}

#[cfg(target_os = "ios")]
impl<R: Runtime, T: tauri::Manager<R>> IosBonjourExt<R> for T {
    fn ios_bonjour(&self) -> &IosBonjour {
        self.state::<IosBonjour>().inner()
    }
}

/// The Swift plugin as a [`Registrar`] and [`BrowserBridge`]. Each call is one
/// async plugin invoke; nothing blocks a worker thread and no engine lock is
/// held here.
#[cfg(target_os = "ios")]
struct PluginRegistrar<R: Runtime>(tauri::plugin::PluginHandle<R>);

#[cfg(target_os = "ios")]
impl<R: Runtime> BrowserBridge for PluginRegistrar<R> {
    fn start_browse(&self, on_json: RawBatchCallback) -> BoxFut<'_, Result<u64>> {
        Box::pin(async move {
            #[derive(serde::Serialize)]
            struct StartBrowseArgs {
                handler: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>,
            }
            #[derive(serde::Deserialize)]
            struct StartBrowseAck {
                session: u64,
            }
            let channel = tauri::ipc::Channel::new(move |body: tauri::ipc::InvokeResponseBody| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                    on_json(json);
                }
                Ok(())
            });
            let ack: StartBrowseAck = self
                .0
                .run_mobile_plugin_async("startBrowse", StartBrowseArgs { handler: channel })
                .await
                .map_err(Error::from)?;
            Ok(ack.session)
        })
    }

    fn stop_browse(&self) -> BoxFut<'_, Result<()>> {
        Box::pin(async move {
            let (): () = self
                .0
                .run_mobile_plugin_async("stopBrowse", ())
                .await
                .map_err(Error::from)?;
            Ok(())
        })
    }

    fn refresh(&self) -> BoxFut<'_, Result<RefreshAck>> {
        Box::pin(async move {
            let ack: RefreshAck = self
                .0
                .run_mobile_plugin_async("refresh", ())
                .await
                .map_err(Error::from)?;
            Ok(ack)
        })
    }
}

#[cfg(target_os = "ios")]
impl<R: Runtime> Registrar for PluginRegistrar<R> {
    fn register<'a>(&'a self, service: &'a Service) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            let ack: RegisterAck = self
                .0
                .run_mobile_plugin_async("register", RegisterArgs::from(service))
                .await
                .map_err(Error::from)?;
            // Swift reports what mDNSResponder actually registered. The port
            // must be the one asked for: a listener of the plugin's own would
            // name a different one. The instance name may legitimately differ
            // when mDNSResponder renamed the service to resolve a conflict;
            // identity rides in the TXT `device_id`, not in the name.
            if ack.port != service.port() {
                return Err(Error::Mismatch(format!(
                    "asked for port {}, registered {}",
                    service.port(),
                    ack.port
                )));
            }
            Ok(())
        })
    }

    fn deregister(&self) -> BoxFut<'_, Result<()>> {
        Box::pin(async move {
            let (): () = self
                .0
                .run_mobile_plugin_async("deregister", ())
                .await
                .map_err(Error::from)?;
            Ok(())
        })
    }
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("ios-bonjour")
        .setup(|app, api| {
            #[cfg(target_os = "ios")]
            {
                let handle = api.register_ios_plugin(init_plugin_ios_bonjour)?;
                let shared = std::sync::Arc::new(PluginRegistrar(handle));
                let registrar: std::sync::Arc<dyn Registrar> = shared.clone();
                let browser: std::sync::Arc<dyn BrowserBridge> = shared;
                app.manage(IosBonjour {
                    registration: std::sync::Arc::new(Registration::new(registrar)),
                    browser,
                });
            }
            #[cfg(not(target_os = "ios"))]
            let _ = (app, api);
            Ok(())
        })
        .build()
}

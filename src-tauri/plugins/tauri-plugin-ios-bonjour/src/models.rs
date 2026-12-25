//! What the plugin may advertise, and the shapes that cross into Swift.
//!
//! The advert is the minimum a paired peer needs to dial this device: see
//! `sync::discovery::mdns` ("Privacy — what a LAN observer can see"). Rust
//! builds it (`build_txt_properties` is the allowlist); this module only
//! REFUSES anything else before it can reach the network. Swift receives
//! these values verbatim and builds nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Prefix of the DNS-SD instance name; `corvux-<first 16 hex of the device id>`,
/// the name `sync::discovery::mdns` registers on every other platform.
pub const INSTANCE_PREFIX: &str = "corvux-";

/// The only TXT keys an automatic advert may carry — the same four
/// `sync::discovery::mdns::build_txt_properties` emits. Nothing that names a
/// device or a roost, and no PIN, token, ticket or path, can be advertised
/// through this plugin: the check is exact, not a denylist.
pub const ALLOWED_TXT_KEYS: [&str; 4] = ["device_id", "iroh_addrs", "node_id", "port"];

/// RFC 6763 §6.1: one TXT string (`key=value`) is length-prefixed by a single
/// byte, so it can't exceed 255 bytes.
pub const TXT_MAX_STRING_BYTES: usize = 255;

/// One registration: the service instance, the port it names, and its TXT.
///
/// Only [`Service::new`] builds one, so nothing unvalidated can be advertised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    instance: String,
    port: u16,
    txt: BTreeMap<String, String>,
}

impl Service {
    /// Validate an advert. Refuses a port of 0, an instance name that is not
    /// `corvux-<16 hex>`, any TXT key outside [`ALLOWED_TXT_KEYS`], a TXT
    /// entry over one TXT string, and a TXT `port` that disagrees with `port`.
    pub fn new(
        instance: impl Into<String>,
        port: u16,
        txt: BTreeMap<String, String>,
    ) -> Result<Self> {
        let instance = instance.into();
        if !is_valid_instance(&instance) {
            return Err(Error::InvalidAdvert(
                "instance name must be `corvux-` followed by 16 lowercase hex characters".into(),
            ));
        }
        if port == 0 {
            return Err(Error::InvalidAdvert("port 0 is never advertised".into()));
        }
        for (key, value) in &txt {
            // Neither the key nor the value is repeated in the error: a caller
            // that hands us a secret must not have it echoed anywhere.
            if !ALLOWED_TXT_KEYS.contains(&key.as_str()) {
                return Err(Error::InvalidAdvert(format!(
                    "TXT key is not on the allowlist ({})",
                    ALLOWED_TXT_KEYS.join(", ")
                )));
            }
            if key.len() + 1 + value.len() > TXT_MAX_STRING_BYTES {
                return Err(Error::InvalidAdvert(
                    "TXT entry is over one TXT string".into(),
                ));
            }
        }
        if let Some(txt_port) = txt.get("port") {
            if txt_port != &port.to_string() {
                // A peer prefers the TXT `port` over the SRV port, so a mismatch
                // would send it to the wrong port.
                return Err(Error::InvalidAdvert(
                    "TXT port differs from the registered port".into(),
                ));
            }
        }
        Ok(Self {
            instance,
            port,
            txt,
        })
    }

    /// `corvux-<first 16 hex of the device id>` from the full 32-hex device
    /// id — the instance name every other platform registers.
    pub fn instance_name(device_id_hex: &str) -> Result<String> {
        if device_id_hex.len() != 32
            || !device_id_hex
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Error::InvalidAdvert(
                "device id must be 32 lowercase hex characters".into(),
            ));
        }
        Ok(format!("{INSTANCE_PREFIX}{}", &device_id_hex[..16]))
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn txt(&self) -> &BTreeMap<String, String> {
        &self.txt
    }
}

fn is_valid_instance(instance: &str) -> bool {
    match instance.strip_prefix(INSTANCE_PREFIX) {
        Some(hex) => hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        None => false,
    }
}

/// `register` arguments. Field names are the JSON keys Swift decodes, so they
/// must not be renamed.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub struct RegisterArgs<'a> {
    pub instance: &'a str,
    pub port: u16,
    pub txt: &'a BTreeMap<String, String>,
}

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
impl<'a> From<&'a Service> for RegisterArgs<'a> {
    fn from(service: &'a Service) -> Self {
        Self {
            instance: service.instance(),
            port: service.port(),
            txt: service.txt(),
        }
    }
}

/// What Swift reports once mDNSResponder accepted the registration. The port
/// it names must be the port that was asked for; a listener of the plugin's
/// own would advertise a different one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub struct RegisterAck {
    /// The instance name as registered. May differ from the request when
    /// mDNSResponder renamed the service to resolve a name conflict; the
    /// device identity rides in the TXT `device_id`, not in this name.
    pub instance: String,
    pub port: u16,
}

/// Hard bounds mirrored from `ios/Sources/BonjourCore.swift` so I03's bridge
/// can also reject oversized payloads before building a map.
pub const MAX_LIVE_RESULTS: usize = 64;
pub const MAX_TXT_BYTES: usize = 1024;
pub const MAX_TXT_KEYS: usize = 16;
pub const MAX_INSTANCE_BYTES: usize = 255;

/// One event pushed by Swift's `NWBrowser` / `NetService` plugin over a
/// backend-only Tauri `Channel` (I02). No trust decision is made in Swift:
/// I03 routes `Found` payloads through `sync::discovery::mdns::decode_lan_txt`
/// and `remember_peer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BonjourEvent {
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
    /// Swift restarted its browser (app foreground). Sightings after this
    /// are new even if nothing about the peer changed.
    BrowseRestarted,
}

/// One coalesced batch emitted by Swift, tagged with the monotonic browse
/// `session` so I03 can drop late events from stopped or replaced sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BonjourBatch {
    pub session: u64,
    pub events: Vec<BonjourEvent>,
}

/// Response to `refresh`: reports whether browsing was restarted and whether
/// an active live registration was refreshed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshAck {
    pub browsing: bool,
    pub refreshed_advert: bool,
}

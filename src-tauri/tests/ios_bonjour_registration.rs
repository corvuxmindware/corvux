//! The iOS Bonjour plugin's registration slot, driven by a FAKE registrar.
//!
//! Runs on any host: nothing here touches Bonjour. `Registration` is the
//! platform-neutral half of `plugins/tauri-plugin-ios-bonjour` — the one
//! slot, what it believes is up, and the errors it hands back — and the Swift
//! plugin is only the thing that performs the call. These tests pin the four
//! properties the engine's publish loop (`sync::discovery::publish`) relies on:
//!
//! - the advert names EXACTLY the port it was given (iroh's UDP port, never a
//!   socket the plugin bound);
//! - a publish REPLACES: there is never a second registration;
//! - withdrawal is IDEMPOTENT: once down, a repeated withdraw is `Ok` and
//!   makes no plugin call, while a failed one is retried;
//! - every FAILURE reaches the caller and is never remembered as success.
//!
//! They also pin the advert allowlist the plugin enforces before anything can
//! reach the network (no display name, roost name, path, PIN or token) and the
//! JSON shape `IosBonjourPlugin.swift` decodes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tauri_plugin_ios_bonjour::{
    BoxFut, Error, RegisterAck, RegisterArgs, Registrar, Registration, Service, Slot,
    ALLOWED_TXT_KEYS, DEREGISTER_TIMEOUT, INSTANCE_PREFIX, REGISTER_TIMEOUT, TXT_MAX_STRING_BYTES,
};

/// Stands in for the Swift plugin: one slot, a log of every call, and
/// switches for the failure modes the real one can produce.
#[derive(Default)]
struct FakeRegistrar {
    live: StdMutex<Option<Service>>,
    log: StdMutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    /// Refuse this many registrations the way Bonjour refuses one.
    fail_register: AtomicU32,
    /// Fail this many withdrawals without a rejection, the way a lost
    /// transport does.
    fail_deregister: AtomicU32,
    hang_register: AtomicBool,
    hang_deregister: AtomicBool,
    /// Report a registration other than the one asked for.
    wrong_ack: AtomicBool,
}

impl FakeRegistrar {
    fn enter(&self) {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// The plugin does its work off-thread; give other tasks a chance.
    async fn round_trip(&self) {
        tokio::task::yield_now().await;
    }

    fn take_fail(counter: &AtomicU32) -> bool {
        counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn live_port(&self) -> Option<u16> {
        self.live.lock().unwrap().as_ref().map(Service::port)
    }
}

impl Registrar for FakeRegistrar {
    fn register<'a>(&'a self, service: &'a Service) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(async move {
            self.log.lock().unwrap().push(format!(
                "register {}:{}",
                service.instance(),
                service.port()
            ));
            self.enter();
            self.round_trip().await;
            if self.hang_register.load(Ordering::SeqCst) {
                return std::future::pending().await;
            }
            if Self::take_fail(&self.fail_register) {
                self.leave();
                return Err(Error::Rejected {
                    code: Some("-65570".into()),
                    message: "Bonjour registration failed".into(),
                });
            }
            *self.live.lock().unwrap() = Some(service.clone());
            self.leave();
            if self.wrong_ack.load(Ordering::SeqCst) {
                // Like the iOS registrar when Swift's ack names another port.
                return Err(Error::Mismatch(format!(
                    "asked for port {}, registered 4001",
                    service.port()
                )));
            }
            Ok(())
        })
    }

    fn deregister(&self) -> BoxFut<'_, Result<(), Error>> {
        Box::pin(async move {
            self.log.lock().unwrap().push("deregister".into());
            self.enter();
            self.round_trip().await;
            if self.hang_deregister.load(Ordering::SeqCst) {
                return std::future::pending().await;
            }
            if Self::take_fail(&self.fail_deregister) {
                self.leave();
                return Err(Error::Other("the webview is unreachable".into()));
            }
            *self.live.lock().unwrap() = None;
            self.leave();
            Ok(())
        })
    }
}

const INSTANCE: &str = "corvux-0001020304050607";

fn service(port: u16) -> Service {
    let txt: BTreeMap<String, String> = [
        ("device_id".to_string(), "ab".repeat(16)),
        ("port".to_string(), port.to_string()),
        ("node_id".to_string(), "cd".repeat(32)),
        ("iroh_addrs".to_string(), format!("192.168.1.5:{port}")),
    ]
    .into_iter()
    .collect();
    Service::new(INSTANCE, port, txt).unwrap()
}

fn pair() -> (Arc<Registration>, Arc<FakeRegistrar>) {
    let fake = Arc::new(FakeRegistrar::default());
    (Arc::new(Registration::new(fake.clone())), fake)
}

// ── The registration slot ──────────────────────────────────────────────────

/// "The exact port": the advert names iroh's UDP port — not a socket the
/// plugin bound, not 0 — and the TXT agrees with it.
#[tokio::test]
async fn publish_registers_exactly_the_requested_port_and_txt() {
    let (reg, fake) = pair();
    assert_eq!(reg.current().await, Slot::Empty);
    reg.publish(service(52_012)).await.unwrap();

    let Slot::Live(live) = reg.current().await else {
        panic!("the plugin confirmed the registration");
    };
    assert_eq!(live.port(), 52_012);
    assert_eq!(live.instance(), INSTANCE);
    assert_eq!(live.txt()["port"], "52012");
    assert_eq!(live.txt()["iroh_addrs"], "192.168.1.5:52012");
    assert_eq!(live.txt()["device_id"], "ab".repeat(16));
    assert_eq!(
        live.txt().len(),
        4,
        "the four allowlisted keys, nothing else"
    );
    assert_eq!(
        fake.live_port(),
        Some(52_012),
        "the plugin has that same one up"
    );
    assert_eq!(fake.log(), vec![format!("register {INSTANCE}:52012")]);
}

/// "One registration": a publish replaces; there is never a second one.
#[tokio::test]
async fn a_publish_replaces_the_previous_registration() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    reg.publish(service(5000)).await.unwrap();
    reg.publish(service(6000)).await.unwrap();

    assert_eq!(
        fake.live_port(),
        Some(6000),
        "the newest advert is the one that is up"
    );
    assert_eq!(reg.current().await, Slot::Live(service(6000)));
    assert_eq!(fake.max_in_flight.load(Ordering::SeqCst), 1);

    // And the engine's own dedupe is not second-guessed: an identical
    // publish (a foreground refresh) reaches the plugin again, because
    // iOS may have dropped the registration while suspended.
    reg.publish(service(6000)).await.unwrap();
    assert_eq!(fake.log().len(), 4);
    assert_eq!(reg.current().await, Slot::Live(service(6000)));
}

/// "Idempotent withdrawal": once down, a repeated withdraw is `Ok` and makes
/// no plugin call.
#[tokio::test]
async fn withdraw_is_idempotent() {
    let (reg, fake) = pair();
    reg.withdraw().await.unwrap();
    reg.withdraw().await.unwrap();
    assert!(fake.log().is_empty(), "nothing was ever up: no plugin call");
    assert_eq!(reg.current().await, Slot::Empty);

    reg.publish(service(4000)).await.unwrap();
    reg.withdraw().await.unwrap();
    assert_eq!(fake.live_port(), None, "the advert is down");
    assert_eq!(reg.current().await, Slot::Empty);

    let calls = fake.log().len();
    reg.withdraw().await.unwrap();
    reg.withdraw().await.unwrap();
    assert_eq!(
        fake.log().len(),
        calls,
        "a second withdraw makes no plugin call"
    );
    assert_eq!(reg.current().await, Slot::Empty);
}

/// "Failure propagation": a refused registration is an `Err` that keeps the
/// native code, and is never remembered as published.
#[tokio::test]
async fn a_failed_registration_is_an_error_and_is_not_believed() {
    let (reg, fake) = pair();
    fake.fail_register.store(1, Ordering::SeqCst);
    let err = reg.publish(service(4000)).await.unwrap_err();
    assert!(
        matches!(err, Error::Rejected { ref code, .. } if code.as_deref() == Some("-65570")),
        "the native code reaches the caller: {err:?}"
    );
    assert_eq!(reg.current().await, Slot::Unknown);
    assert_eq!(fake.live_port(), None);

    // The loop retries: the same publish then succeeds.
    reg.publish(service(4000)).await.unwrap();
    assert_eq!(reg.current().await, Slot::Live(service(4000)));
}

/// A failed withdraw is an `Err`, the advert may still be up, and the next
/// withdraw calls the plugin again (the publish loop retries on `Err`).
#[tokio::test]
async fn a_failed_withdraw_is_an_error_and_is_retried() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    fake.fail_deregister.store(1, Ordering::SeqCst);

    assert!(reg.withdraw().await.is_err());
    assert_eq!(reg.current().await, Slot::Unknown);
    assert_eq!(fake.live_port(), Some(4000), "still up");

    reg.withdraw().await.unwrap();
    assert_eq!(fake.live_port(), None);
    assert_eq!(reg.current().await, Slot::Empty);
    assert_eq!(
        fake.log(),
        vec![
            format!("register {INSTANCE}:4000"),
            "deregister".to_string(),
            "deregister".to_string(),
        ]
    );
}

/// After ANY failure the slot is `Unknown`, so a withdraw does not assume the
/// advert is down — it asks the plugin.
#[tokio::test]
async fn a_withdraw_after_a_failed_publish_reaches_the_plugin() {
    let (reg, fake) = pair();
    fake.fail_register.store(1, Ordering::SeqCst);
    assert!(reg.publish(service(4000)).await.is_err());
    assert_eq!(fake.log().len(), 1);

    reg.withdraw().await.unwrap();
    assert_eq!(
        fake.log().len(),
        2,
        "Unknown is not Empty: the plugin is asked"
    );
    assert_eq!(fake.log()[1], "deregister");
    assert_eq!(reg.current().await, Slot::Empty);
}

/// A publish that replaces a live advert and then fails leaves `Unknown`: the
/// old advert may or may not have been taken down first.
#[tokio::test]
async fn a_failed_replacement_is_unknown_not_the_old_advert() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    fake.fail_register.store(1, Ordering::SeqCst);
    assert!(reg.publish(service(5000)).await.is_err());
    assert_eq!(
        reg.current().await,
        Slot::Unknown,
        "not Live(4000), not Empty"
    );

    // The loop's next plan (withdraw, or a retry) reconciles with the plugin.
    reg.publish(service(5000)).await.unwrap();
    assert_eq!(fake.live_port(), Some(5000));
}

/// A hung plugin call is bounded, reported, and never believed.
#[tokio::test(start_paused = true)]
async fn a_registration_that_never_answers_times_out() {
    let (reg, fake) = pair();
    fake.hang_register.store(true, Ordering::SeqCst);
    let publish = tokio::spawn({
        let reg = reg.clone();
        async move { reg.publish(service(4000)).await }
    });
    // Not yet: the bound is a full REGISTER_TIMEOUT.
    tokio::time::sleep(REGISTER_TIMEOUT - Duration::from_millis(1)).await;
    assert!(!publish.is_finished());
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert!(matches!(
        publish.await.unwrap(),
        Err(Error::Timeout("register"))
    ));
    assert_eq!(reg.current().await, Slot::Unknown);
    assert_eq!(fake.live_port(), None);
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_that_never_answers_times_out() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    fake.hang_deregister.store(true, Ordering::SeqCst);

    let withdraw = tokio::spawn({
        let reg = reg.clone();
        async move { reg.withdraw().await }
    });
    tokio::time::sleep(DEREGISTER_TIMEOUT - Duration::from_millis(1)).await;
    assert!(!withdraw.is_finished());
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert!(matches!(
        withdraw.await.unwrap(),
        Err(Error::Timeout("deregister"))
    ));
    assert_eq!(
        reg.current().await,
        Slot::Unknown,
        "a timed-out withdraw may have left the advert up"
    );
}

/// The plugin confirming a different port than the one asked for is an
/// error, not a success.
#[tokio::test]
async fn a_registration_other_than_the_one_asked_for_is_not_believed() {
    let (reg, fake) = pair();
    fake.wrong_ack.store(true, Ordering::SeqCst);
    assert!(matches!(
        reg.publish(service(4000)).await,
        Err(Error::Mismatch(_))
    ));
    assert_eq!(reg.current().await, Slot::Unknown);
}

/// Wait (bounded) until `cond` holds, letting other tasks run.
async fn settle_until(what: &str, cond: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !cond() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} never happened"));
}

/// The engine's publish loop is aborted on every refresh and on stop, which
/// drops a publish mid-call — and the plugin may still finish that
/// registration afterwards. The slot must not keep believing the earlier
/// state (nothing up), or the next withdraw skips the plugin and an advert
/// nothing any longer knows about stays up.
#[tokio::test]
async fn an_abandoned_publish_leaves_the_slot_unknown() {
    let (reg, fake) = pair();
    fake.hang_register.store(true, Ordering::SeqCst);
    let publish = tokio::spawn({
        let reg = reg.clone();
        async move { reg.publish(service(4000)).await }
    });
    settle_until("the call reaches the plugin", || fake.log().len() == 1).await;
    publish.abort();
    let _ = publish.await;
    assert_eq!(
        reg.current().await,
        Slot::Unknown,
        "not Empty: the plugin may still be registering"
    );

    // The plugin finishes "late", as the Swift side would.
    *fake.live.lock().unwrap() = Some(service(4000));
    reg.withdraw().await.unwrap();
    assert_eq!(
        fake.live_port(),
        None,
        "an advert registered after its call was abandoned still comes down"
    );
    assert_eq!(fake.log().last().unwrap(), "deregister");
    assert_eq!(reg.current().await, Slot::Empty);
}

/// Abandoning a replacement must leave neither the OLD advert believed live
/// nor the new one forgotten.
#[tokio::test]
async fn an_abandoned_replacement_is_unknown_not_the_old_advert() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    fake.hang_register.store(true, Ordering::SeqCst);
    let publish = tokio::spawn({
        let reg = reg.clone();
        async move { reg.publish(service(5000)).await }
    });
    settle_until("the replacement reaches the plugin", || {
        fake.log().len() == 2
    })
    .await;
    publish.abort();
    let _ = publish.await;
    assert_eq!(
        reg.current().await,
        Slot::Unknown,
        "not Live(4000), not Empty"
    );

    *fake.live.lock().unwrap() = Some(service(5000));
    reg.withdraw().await.unwrap();
    assert_eq!(fake.live_port(), None);
    assert_eq!(reg.current().await, Slot::Empty);
}

#[tokio::test]
async fn an_abandoned_withdraw_leaves_the_slot_unknown() {
    let (reg, fake) = pair();
    reg.publish(service(4000)).await.unwrap();
    fake.hang_deregister.store(true, Ordering::SeqCst);
    let withdraw = tokio::spawn({
        let reg = reg.clone();
        async move { reg.withdraw().await }
    });
    settle_until("the withdraw reaches the plugin", || fake.log().len() == 2).await;
    withdraw.abort();
    let _ = withdraw.await;
    assert_eq!(
        reg.current().await,
        Slot::Unknown,
        "not Empty: the plugin may not have stopped it"
    );

    fake.hang_deregister.store(false, Ordering::SeqCst);
    reg.withdraw().await.unwrap();
    assert_eq!(fake.live_port(), None);
    assert_eq!(reg.current().await, Slot::Empty);
}

/// Two publishes at once cannot interleave at the plugin.
#[tokio::test]
async fn concurrent_publishes_are_serialized() {
    let (reg, fake) = pair();
    let (a, b) = tokio::join!(
        {
            let reg = reg.clone();
            async move { reg.publish(service(4000)).await }
        },
        {
            let reg = reg.clone();
            async move { reg.publish(service(5000)).await }
        }
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        fake.max_in_flight.load(Ordering::SeqCst),
        1,
        "one call at a time"
    );
    assert_eq!(fake.log().len(), 2);
    assert_eq!(
        reg.current().await,
        Slot::Live(service(5000)),
        "the later publish wins"
    );
}

// ── The advert: only what Rust allowlists ───────────────────────────────────

fn txt() -> BTreeMap<String, String> {
    service(4000).txt().clone()
}

/// The instance name is `corvux-<first 16 hex of the device id>`, the name
/// `sync::discovery::mdns` registers on every other platform.
#[test]
fn instance_name_is_the_first_16_hex_of_the_device_id() {
    let hex = "0123456789abcdef0123456789abcdef";
    let instance = Service::instance_name(hex).unwrap();
    assert_eq!(instance, format!("corvux-{}", &hex[..16]));
    assert!(Service::instance_name("short").is_err());
    assert!(
        Service::instance_name(&"A".repeat(32)).is_err(),
        "no uppercase"
    );
    assert!(Service::instance_name(&"g".repeat(32)).is_err(), "hex only");
}

#[test]
fn the_advert_is_only_the_allowlisted_keys() {
    assert_eq!(
        ALLOWED_TXT_KEYS,
        ["device_id", "iroh_addrs", "node_id", "port"],
        "the four keys `mdns.rs::build_txt_properties` emits"
    );
    let s = Service::new(INSTANCE, 4000, txt()).unwrap();
    assert_eq!(s.port(), 4000);
    assert_eq!(s.txt(), &txt());

    let mut with_name = txt();
    with_name.insert("display_name".into(), "Alex's iPhone".into());
    assert!(matches!(
        Service::new(INSTANCE, 4000, with_name),
        Err(Error::InvalidAdvert(_))
    ));

    let mut with_secret = txt();
    with_secret.insert("pin".into(), "123456".into());
    let err = Service::new(INSTANCE, 4000, with_secret).unwrap_err();
    assert!(
        !err.to_string().contains("123456") && !err.to_string().contains("pin"),
        "a refused key or value is never echoed: {err}"
    );

    let mut with_path = txt();
    with_path.insert("roost_path".into(), "/Users/x/Notes".into());
    assert!(Service::new(INSTANCE, 4000, with_path).is_err());

    // The two optional iroh keys may be absent, exactly as `mdns.rs` omits
    // them before the iroh listener binds.
    let two: BTreeMap<String, String> = [
        ("device_id".to_string(), "ab".repeat(16)),
        ("port".to_string(), "4000".to_string()),
    ]
    .into_iter()
    .collect();
    assert_eq!(Service::new(INSTANCE, 4000, two).unwrap().port(), 4000);
}

#[test]
fn port_zero_a_foreign_instance_name_and_a_txt_that_disagrees_are_refused() {
    assert!(
        Service::new(INSTANCE, 0, txt()).is_err(),
        "port 0 is never advertised"
    );
    assert!(
        Service::new("Alex's iPhone", 4000, txt()).is_err(),
        "a name is not an instance"
    );
    assert!(
        Service::new("corvux-00010203040506", 4000, txt()).is_err(),
        "15 hex"
    );
    assert!(
        Service::new("corvux-0001020304050607x", 4000, txt()).is_err(),
        "17 chars"
    );
    assert!(
        Service::new("corvux-000102030405060G", 4000, txt()).is_err(),
        "not hex"
    );
    assert!(
        Service::new("corvux-00010203040506070", 4000, txt()).is_err(),
        "a device id is 16 bytes, so 16 hex"
    );

    let mut stale = txt();
    stale.insert("port".into(), "4001".to_string());
    assert!(
        Service::new(INSTANCE, 4000, stale).is_err(),
        "TXT port must equal the registered port: a peer prefers it over the SRV port"
    );

    let mut long = txt();
    long.insert("iroh_addrs".into(), "1".repeat(TXT_MAX_STRING_BYTES));
    assert!(Service::new(INSTANCE, 4000, long).is_err());
    // `iroh_addrs=` + value is exactly one TXT string: the bound is inclusive.
    let mut edge = txt();
    edge.insert(
        "iroh_addrs".into(),
        "1".repeat(TXT_MAX_STRING_BYTES - "iroh_addrs".len() - 1),
    );
    assert!(Service::new(INSTANCE, 4000, edge).is_ok());
}

// ── The wire contract with IosBonjourPlugin.swift ───────────────────────────

/// Swift decodes `instance`, `port` and `txt` by these exact names, and
/// `port` as a number.
#[test]
fn register_args_carry_exactly_what_swift_decodes() {
    let s = service(4000);
    let json = serde_json::to_value(RegisterArgs::from(&s)).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "instance": INSTANCE,
            "port": 4000,
            "txt": {
                "device_id": "ab".repeat(16),
                "iroh_addrs": "192.168.1.5:4000",
                "node_id": "cd".repeat(32),
                "port": "4000",
            }
        })
    );

    let ack: RegisterAck =
        serde_json::from_str(r#"{"instance":"corvux-0001020304050607","port":4000}"#).unwrap();
    assert_eq!(ack.port, 4000);
    assert_eq!(ack.instance, s.instance());
}

fn plugin_file(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("plugins/tauri-plugin-ios-bonjour")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The Swift side is a courier, not a publisher of its own making: it must
/// put the TXT record on the wire exactly as received and must never bind a
/// socket — iroh already owns the port, and a listener would advertise its
/// own. A listener is also a listening surface the plugin does not need.
#[test]
fn the_swift_publisher_binds_nothing_and_builds_no_txt() {
    let swift = plugin_file("ios/Sources/IosBonjourPlugin.swift");
    let code: String = swift
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for banned in [
        "NWListener",
        "NWConnection",
        "NWConnectionGroup",
        "DNSServiceCreateDelegate",
        "CFSocket",
        "GCDAsyncSocket",
        "import Socket",
    ] {
        assert!(
            !code.contains(banned),
            "the Bonjour plugin must not open a socket (`{banned}` found)"
        );
    }
    assert!(
        code.contains("NetService.data(fromTXTRecord: txt.mapValues")
            && code.contains("setTXTRecord(txtData(args.txt))"),
        "the TXT record must be the one Rust sent, encoded verbatim"
    );
    for built in [
        "display_name",
        "roost_name",
        "node_id:",
        "device_id:",
        "\"pin\"",
        "token",
    ] {
        assert!(
            !code.contains(built),
            "Swift must not build TXT values (`{built}` found)"
        );
    }
}

/// No command of this plugin is reachable from the webview: page script must
/// never be able to advertise a record. The build script declares no
/// commands and the default permission set is empty.
#[test]
fn no_plugin_command_is_reachable_from_the_webview() {
    let build = plugin_file("build.rs");
    assert!(
        build.contains("const COMMANDS: &[&str] = &[];"),
        "the Bonjour plugin must declare no webview command"
    );
    let default = plugin_file("permissions/default.toml");
    assert!(
        default.contains("permissions = []"),
        "the default permission set must stay empty"
    );
    for entry in std::fs::read_dir(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("plugins/tauri-plugin-ios-bonjour/permissions"),
    )
    .expect("permissions dir")
    {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with("allow-"),
            "an `allow-*.toml` would let a capability grant a Bonjour command: {name}"
        );
    }
    for cap in [
        "capabilities/default.json",
        "capabilities/mobile.json",
        "capabilities/desktop.json",
    ] {
        let json =
            std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(cap))
                .expect(cap);
        assert!(
            !json.contains("ios-bonjour"),
            "{cap} must not grant the Bonjour plugin to the webview"
        );
    }
}

// ── Ties to the existing advert implementation ──────────────────────────────

fn mdns_source() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sync/discovery/mdns.rs"),
    )
    .expect("mdns.rs")
}

/// The plugin refuses every TXT key but the ones `build_txt_properties`
/// emits. A key added on either side is a privacy decision that must be made
/// on both (same guard as `sync_invariants` review2, for the native path).
#[test]
fn the_plugin_allowlist_is_the_mdns_producers_allowlist() {
    let src = mdns_source();
    let body = src
        .split("fn build_txt_properties(")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .expect("build_txt_properties body");

    let mut keys: Vec<String> = Vec::new();
    for line in body.lines() {
        let Some(at) = line.find("insert(") else {
            continue;
        };
        let arg = line[at + "insert(".len()..]
            .split(',')
            .next()
            .unwrap_or("")
            .trim();
        let key = match arg.split('"').nth(1) {
            Some(literal) => literal.to_string(),
            None => {
                // A const key: resolve its literal.
                let name = arg.strip_suffix(".into()").unwrap_or(arg);
                let decl = src
                    .lines()
                    .find(|l| l.contains(&format!("const {name}: &str = ")))
                    .unwrap_or_else(|| panic!("mdns.rs declares `{name}`"));
                decl.split('"')
                    .nth(1)
                    .expect("a string literal")
                    .to_string()
            }
        };
        keys.push(key);
    }
    keys.sort();
    let mut want: Vec<&str> = ALLOWED_TXT_KEYS.to_vec();
    want.sort();
    assert_eq!(
        keys, want,
        "the plugin's TXT allowlist and the mdns-sd producer's diverged"
    );
}

/// `corvux-<first 16 hex of the device id>`: the plugin validates the name
/// every other platform registers, so the same device is the same instance
/// everywhere.
#[test]
fn the_instance_name_is_the_one_mdns_registers() {
    let src = mdns_source();
    assert!(
        src.contains("let instance = format!(\"corvux-{}\", &hex[..16]);"),
        "mdns.rs changed how it builds the instance name: change the plugin with it"
    );
    assert_eq!(INSTANCE_PREFIX, "corvux-");
    let hex = "ab".repeat(16);
    assert_eq!(
        Service::instance_name(&hex).unwrap(),
        format!("corvux-{}", "ab".repeat(8))
    );
}

/// A registration iOS stopped is restored through its own path. A refresh is
/// throttled to one per 30 s, which left the advert down.
#[test]
fn a_stopped_registration_is_not_routed_through_the_throttled_refresh() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/sync.rs"),
    )
    .expect("read commands/sync.rs");
    let sites: Vec<usize> = src
        .match_indices("if outcome.registration_stopped {")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(sites.len(), 1, "the iOS discovery bridge moved");
    let block = &src[sites[0]..];
    let block = &block[..block.find('}').expect("the block closes")];
    assert!(
        block.contains("engine.on_lan_registration_stopped()"),
        "the bridge must restore a stopped registration:\n{block}"
    );
}

/// The other way a registration goes down: `didNotPublish`. A foreground
/// re-publish has no caller to reject, so the plugin has to tell Rust.
#[test]
fn a_failed_registration_without_a_caller_is_reported_to_rust() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("plugins/tauri-plugin-ios-bonjour/ios/Sources/IosBonjourPlugin.swift"),
    )
    .expect("read IosBonjourPlugin.swift");
    let failed = &src[src.find("func failed(").expect("failed() exists")..];
    let failed = &failed[..failed.find("func stopped(").expect("stopped() follows")];
    assert!(
        failed.contains("registrationFailureEvents(")
            && failed.contains("callerWaiting: matchesPending")
            && failed.contains("browseController.emitSystemEvent(event)"),
        "failed() must report a registration nobody is waiting on:\n{failed}"
    );
}

/// The Swift plugin is ONE shared instance. Once a new native browse has
/// started, a discovery it replaced must be retired with
/// `shutdown_superseded` (Rust side only). Its `shutdown` would call
/// `stop_browse` / `deregister` and stop the replacement's browse and advert.
#[test]
fn a_replaced_native_discovery_never_stops_the_shared_plugin() {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands/sync.rs"),
    )
    .expect("read commands/sync.rs");
    let sites: Vec<usize> = src
        .match_indices("slot.replace(LanDiscovery::Native(")
        .map(|(i, _)| i)
        .collect();
    assert!(!sites.is_empty(), "the iOS discovery install site moved");
    for at in sites {
        let end = src[at..]
            .find("drop(slot);")
            .map(|n| at + n)
            .expect("the install block releases the slot");
        let block = &src[at..end];
        assert!(
            block.contains("shutdown_superseded()") && !block.contains(".shutdown()"),
            "a replaced native discovery must use shutdown_superseded():\n{block}"
        );
    }
}

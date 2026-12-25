//! Guard tests for the iOS bundle config that App Store review depends on.
//!
//! These read the committed `gen/apple` files and assert the keys that, if
//! silently dropped (e.g. by a `tauri ios init` regen), would cause an App
//! Store rejection or break LAN sync. They run on any host — pure file reads,
//! no iOS toolchain needed.

use std::fs;
use std::path::PathBuf;

fn apple_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gen/apple")
}

#[test]
fn privacy_manifest_declares_required_reason_apis() {
    // Apple rejects builds (since 2024-05-01) that use a required-reason API
    // without declaring it. We must ship a privacy manifest covering at least
    // the file-timestamp + UserDefaults categories the framework layer hits.
    let path = apple_dir().join("PrivacyInfo.xcprivacy");
    let xml = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("PrivacyInfo.xcprivacy missing at {}: {e}", path.display()));

    for needle in [
        "NSPrivacyAccessedAPICategoryFileTimestamp",
        "C617.1",
        "NSPrivacyAccessedAPICategoryUserDefaults",
        "CA92.1",
        // `sysinfo::Disks` (ai::capability::detect, free space before a model
        // download) links `statfs`/`fstatfs` — seen in `nm -u` of build 24.
        "NSPrivacyAccessedAPICategoryDiskSpace",
        "E174.1",
        "NSPrivacyTracking",
    ] {
        assert!(
            xml.contains(needle),
            "PrivacyInfo.xcprivacy is missing `{needle}` — App Store Connect will reject the build"
        );
    }
}

/// The manifest only counts if it is INSIDE the .app. Through build 24 the
/// file sat in `gen/apple/` but neither project.yml nor the committed
/// project.pbxproj referenced it, so every TestFlight build shipped without
/// it (verified: no `*.xcprivacy` in `build/corvux_iOS.xcarchive`). Both files
/// are checked because builds use the hand-maintained pbxproj (manual App
/// Store signing lives there) while a regen reads project.yml.
#[test]
fn privacy_manifest_is_wired_into_the_app_bundle() {
    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");
    let entry = yml
        .split("- path: ")
        .find(|chunk| chunk.starts_with("PrivacyInfo.xcprivacy"))
        .expect("project.yml sources must list `- path: PrivacyInfo.xcprivacy`");
    let entry_head: String = entry.lines().take(3).collect::<Vec<_>>().join("\n");
    assert!(
        entry_head.contains("buildPhase: resources"),
        "project.yml must put PrivacyInfo.xcprivacy in `buildPhase: resources`, got:\n{entry_head}"
    );

    let pbx = fs::read_to_string(apple_dir().join("corvux.xcodeproj/project.pbxproj"))
        .expect("project.pbxproj");
    let phase_start = pbx
        .find("isa = PBXResourcesBuildPhase;")
        .expect("pbxproj has no PBXResourcesBuildPhase");
    let phase = &pbx[phase_start..];
    let phase = &phase[..phase.find("};").expect("unterminated resources phase")];
    assert!(
        phase.contains("PrivacyInfo.xcprivacy in Resources"),
        "project.pbxproj's Resources build phase does not copy PrivacyInfo.xcprivacy into the app"
    );
    assert!(
        pbx.contains("path = PrivacyInfo.xcprivacy;"),
        "project.pbxproj has no PBXFileReference for PrivacyInfo.xcprivacy"
    );
}

/// v1 ships iPhone-only (decision 2026-11-06). iPad support can be ADDED in a
/// later update, but once an App Store version supports iPad it can never be
/// removed — so it must not slip in via a regen (xcodegen defaults to "1,2").
/// Change this test deliberately when iPad layout + 13" screenshots are ready.
#[test]
fn ios_targets_iphone_only_until_ipad_is_a_deliberate_decision() {
    let pbx = fs::read_to_string(apple_dir().join("corvux.xcodeproj/project.pbxproj"))
        .expect("project.pbxproj");
    let families: Vec<&str> = pbx
        .lines()
        .filter(|l| l.contains("TARGETED_DEVICE_FAMILY"))
        .map(str::trim)
        .collect();
    assert!(
        !families.is_empty(),
        "pbxproj sets no TARGETED_DEVICE_FAMILY"
    );
    for line in &families {
        assert_eq!(
            *line, "TARGETED_DEVICE_FAMILY = 1;",
            "every build configuration must target iPhone only"
        );
    }
    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");
    assert!(
        yml.contains("TARGETED_DEVICE_FAMILY: \"1\""),
        "project.yml must pin TARGETED_DEVICE_FAMILY: \"1\" or a regen re-adds iPad"
    );
}

/// Export compliance (revised 2026-11-07): Corvux uses only standard
/// algorithms (XChaCha20-Poly1305 + X25519 for E2E sync, rustls TLS) and is
/// not distributed in France. For exactly those answers App Store Connect's
/// encryption questionnaire says no documents are needed and the plist should
/// declare `false`. `true` makes the upload demand an
/// `ITSEncryptionExportComplianceCode` that only exists after documents are
/// filed, so build 25 was refused ("key value []", 2026-11-06). Enabling France
/// later needs the French declaration filed first, then this flips to `true`
/// with the code App Store Connect issues.
#[test]
fn ios_declares_standard_encryption_as_exempt() {
    for rel in ["../../Info.plist", "corvux_iOS/Info.plist"] {
        let xml = fs::read_to_string(apple_dir().join(rel)).expect(rel);
        let after = xml
            .split("<key>ITSAppUsesNonExemptEncryption</key>")
            .nth(1)
            .unwrap_or_else(|| panic!("{rel} lacks ITSAppUsesNonExemptEncryption"));
        assert!(
            after.trim_start().starts_with("<false/>"),
            "{rel}: ITSAppUsesNonExemptEncryption must be <false/>"
        );
    }
    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");
    assert!(
        yml.contains("ITSAppUsesNonExemptEncryption: false"),
        "project.yml must carry ITSAppUsesNonExemptEncryption: false or a regen drops it"
    );
}

/// Every permission prompt needs its usage string or iOS kills the app on the
/// first request (and App Review rejects under 5.1.1). xcodegen rewrites
/// corvux_iOS/Info.plist from project.yml's `info.properties` on any regen —
/// that wiped these keys once (2026-11-06) — so both files must carry them.
#[test]
fn usage_strings_survive_in_plist_and_regen_source() {
    let plist = fs::read_to_string(apple_dir().join("corvux_iOS/Info.plist")).expect("Info.plist");
    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");
    for key in [
        "NSCameraUsageDescription",
        "NSMicrophoneUsageDescription",
        "NSPhotoLibraryUsageDescription",
        "NSLocalNetworkUsageDescription",
        "NSBonjourServices",
        "ITSAppUsesNonExemptEncryption",
    ] {
        assert!(
            plist.contains(&format!("<key>{key}</key>")),
            "Info.plist lacks {key}"
        );
        assert!(
            yml.contains(&format!("{key}:")),
            "project.yml info.properties lacks {key}"
        );
    }
}

#[test]
fn info_plist_declares_bonjour_service_for_lan_sync() {
    // iOS 14+ blocks mDNS browsing unless the Bonjour service types are
    // declared alongside NSLocalNetworkUsageDescription. The service type must
    // match `sync::discovery::mdns::SERVICE_TYPE` (`_corvux-sync._tcp.local.`).
    let path = apple_dir().join("corvux_iOS/Info.plist");
    let xml = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("Info.plist missing at {}: {e}", path.display()));

    assert!(
        xml.contains("NSLocalNetworkUsageDescription"),
        "Info.plist missing NSLocalNetworkUsageDescription"
    );
    assert!(
        xml.contains("NSBonjourServices"),
        "Info.plist missing NSBonjourServices — iOS will silently block mDNS peer discovery"
    );
    assert!(
        xml.contains("_corvux-sync._tcp"),
        "NSBonjourServices must list `_corvux-sync._tcp` to match the mDNS SERVICE_TYPE"
    );
}

// ---------------------------------------------------------------------------
// Local-network prompt: one truthful sentence, identical everywhere it lives.
// ---------------------------------------------------------------------------

fn src_tauri() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The `<string>` that follows `<key>{key}</key>` in a plist, XML-decoded.
fn plist_string(xml: &str, key: &str) -> String {
    let after = xml
        .split(&format!("<key>{key}</key>"))
        .nth(1)
        .unwrap_or_else(|| panic!("plist lacks <key>{key}</key>"));
    let body = after
        .trim_start()
        .strip_prefix("<string>")
        .unwrap_or_else(|| panic!("{key} is not a <string>"));
    unescape_xml(&body[..body.find("</string>").expect("unterminated <string>")])
}

/// The `<string>` entries of the `<array>` that follows `<key>{key}</key>`.
fn plist_string_array(xml: &str, key: &str) -> Vec<String> {
    let after = xml
        .split(&format!("<key>{key}</key>"))
        .nth(1)
        .unwrap_or_else(|| panic!("plist lacks <key>{key}</key>"));
    let body = after
        .trim_start()
        .strip_prefix("<array>")
        .unwrap_or_else(|| panic!("{key} is not an <array>"));
    let body = &body[..body.find("</array>").expect("unterminated <array>")];
    body.split("<string>")
        .skip(1)
        .map(|chunk| unescape_xml(&chunk[..chunk.find("</string>").expect("unterminated entry")]))
        .collect()
}

/// A `Key: "value"` line of project.yml's `info.properties`.
fn yml_quoted(yml: &str, key: &str) -> String {
    let line = yml
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{key}:")))
        .unwrap_or_else(|| panic!("project.yml lacks {key}"));
    let value = line.split_once(':').expect("key: value").1.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or_else(|| panic!("{key} must be a double-quoted YAML string"));
    value.replace("\\\"", "\"")
}

/// `sync::discovery::mdns::SERVICE_TYPE` minus the `.local.` domain — the form
/// `NSBonjourServices` wants. Read from the source so a rename there fails here.
fn mdns_service_type() -> String {
    let src = fs::read_to_string(src_tauri().join("src/sync/discovery/mdns.rs")).expect("mdns.rs");
    let line = src
        .lines()
        .find(|l| l.contains("pub const SERVICE_TYPE"))
        .expect("mdns.rs must declare SERVICE_TYPE");
    let value = line.split('"').nth(1).expect("SERVICE_TYPE literal");
    value
        .strip_suffix(".local.")
        .unwrap_or_else(|| panic!("SERVICE_TYPE `{value}` must end in .local."))
        .to_string()
}

/// The prompt a user reads on the first LAN access. It used to promise that
/// "no traffic leaves the network" on "the same Wi-Fi" — false, because the
/// engine also dials directly over the internet (NAT punching) and, only when
/// the user opts in, through encrypted forwarding or an offline queue. The
/// iPhone, iPad and Mac prompts must be one sentence that stays true.
#[test]
fn local_network_prompt_is_identical_everywhere_and_stays_true() {
    const PROMPT: &str =
        "Corvux uses your local network to find your other devices and sync notes directly with them.";
    let ios =
        fs::read_to_string(apple_dir().join("corvux_iOS/Info.plist")).expect("iOS Info.plist");
    let shared = fs::read_to_string(src_tauri().join("Info.plist")).expect("shared Info.plist");
    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");

    let sources = [
        (
            "corvux_iOS/Info.plist",
            plist_string(&ios, "NSLocalNetworkUsageDescription"),
        ),
        (
            "src-tauri/Info.plist",
            plist_string(&shared, "NSLocalNetworkUsageDescription"),
        ),
        (
            "project.yml",
            yml_quoted(&yml, "NSLocalNetworkUsageDescription"),
        ),
    ];
    for (name, text) in &sources {
        assert_eq!(
            text, PROMPT,
            "{name}: the local-network prompt must be the agreed sentence, byte for byte \
             (a regen or a one-file edit would otherwise make iOS and macOS disagree)"
        );
        let lower = text.to_lowercase();
        for stale in [
            "no traffic leaves",
            "same wi-fi",
            "same wifi",
            "never leaves",
        ] {
            assert!(
                !lower.contains(stale),
                "{name}: prompt must not promise `{stale}` — cross-network sync is possible"
            );
        }
    }
}

#[test]
fn bonjour_service_matches_the_mdns_service_type_in_every_apple_config() {
    let want = vec![mdns_service_type()];
    let ios =
        fs::read_to_string(apple_dir().join("corvux_iOS/Info.plist")).expect("iOS Info.plist");
    let shared = fs::read_to_string(src_tauri().join("Info.plist")).expect("shared Info.plist");
    assert_eq!(
        plist_string_array(&ios, "NSBonjourServices"),
        want,
        "iOS Info.plist"
    );
    assert_eq!(
        plist_string_array(&shared, "NSBonjourServices"),
        want,
        "src-tauri/Info.plist"
    );

    let yml = fs::read_to_string(apple_dir().join("project.yml")).expect("project.yml");
    let line = yml
        .lines()
        .find(|l| l.trim_start().starts_with("NSBonjourServices:"))
        .expect("project.yml lacks NSBonjourServices");
    assert!(
        line.contains(&format!("[{}]", want[0])),
        "project.yml NSBonjourServices must be exactly [{}], got `{}`",
        want[0],
        line.trim()
    );
}

/// I01 (2026-12-21): the native iOS publisher is a fourth place the service
/// type lives. It must register the SAME type as the Rust `mdns-sd` path and
/// as `NSBonjourServices` above, or an iPhone advertises something neither
/// Windows, Android nor Mac browses for. NetService wants the trailing dot.
#[test]
fn native_bonjour_publisher_registers_the_mdns_service_type() {
    let want = mdns_service_type();
    let swift = fs::read_to_string(
        src_tauri().join("plugins/tauri-plugin-ios-bonjour/ios/Sources/IosBonjourPlugin.swift"),
    )
    .expect("IosBonjourPlugin.swift");
    let declared: Vec<&str> = swift
        .lines()
        .filter(|l| l.contains("private static let type = "))
        .collect();
    assert_eq!(
        declared.len(),
        1,
        "the publisher declares its service type exactly once"
    );
    assert_eq!(
        declared[0].trim(),
        format!("private static let type = \"{want}.\""),
        "the Swift publisher must advertise `{want}.`"
    );
    assert!(
        swift.contains("private static let domain = \"local.\""),
        "the advert is link-local only: never a wide-area domain"
    );
}

/// The multicast entitlement is requested from Apple per app and must exist in
/// the provisioning profile before it appears here (Xcode rejects an
/// entitlement the profile does not carry). Until then the file stays empty and
/// says why; this pins the explanation so nobody "fixes" it by adding the key.
#[test]
fn ios_entitlements_do_not_claim_multicast_until_the_profile_carries_it() {
    let xml = fs::read_to_string(apple_dir().join("corvux_iOS/corvux_iOS.entitlements"))
        .expect("entitlements");
    let body = xml.split("-->").last().expect("entitlements body");
    // Allowlist, like the macOS `entitlements_grant_mic_and_camera_and_nothing_dangerous`:
    // today the file is an empty `<dict/>`; the only keys that may appear without
    // a deliberate change to this test are the optional iCloud ones the file's own
    // comment anticipates (pick an iCloud Drive roost folder).
    const ALLOWED: [&str; 3] = [
        "com.apple.developer.icloud-services",
        "com.apple.developer.icloud-container-identifiers",
        "com.apple.developer.ubiquity-container-identifiers",
    ];
    for key in body.split("<key>").skip(1) {
        let key = key.split("</key>").next().unwrap_or("");
        assert!(
            ALLOWED.contains(&key),
            "corvux_iOS.entitlements declares `{key}`: add it to ALLOWED in this test only after \
             the provisioning profile carries it and it has been reviewed"
        );
    }
    assert!(
        !body.contains("com.apple.developer.networking.multicast"),
        "corvux_iOS.entitlements must not declare the multicast entitlement until the \
         provisioning profile carries it (Xcode rejects an entitlement the profile lacks); \
         update this test in the same change that adds the capability. Other entitlements \
         (iCloud, App Groups) are fine."
    );
}

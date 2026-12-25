//! Keeps the Swift `BonjourCore` unit tests in the Rust release gate.
//!
//! The I05 bug (a foreground refresh changed the session Rust validates, so
//! Rust dropped every native Bonjour batch for the rest of the launch) lives
//! in `plugins/tauri-plugin-ios-bonjour/ios/Sources/BonjourCore.swift`. The
//! Rust engine tests drive a fake plugin and cannot see it; only the Swift
//! tests in `ios/Tests/BonjourCoreTests.swift` can. Those used to run only
//! when someone remembered a manual `swiftc` command.
//!
//! - On every host this pins that the session-ownership tests still exist.
//! - On macOS `cargo test` compiles and runs the whole Swift suite and fails
//!   on any Swift failure, a missing `swiftc`, or a suite that shrank.

use std::path::{Path, PathBuf};

/// Tests that guard the owner-session contract with Rust's `active_session`.
const REQUIRED_TESTS: &[&str] = &[
    "foreground refresh replaces running browser without duplicates and skips when stopped",
    "stop cancels browser and timer and drops all stale callbacks including sync cancel",
    "refresh keeps the owner session on alerts and system events and drops pre-refresh timers",
    "BonjourBatch encodes exact JSON wire keys expected by Rust",
    "a flush larger than one Rust batch is split so nothing is dropped",
    "a device that arrives while all 64 slots are full is still delivered",
    "an unchanged peer is re-stated while the browser sees it and lost once it is gone",
    "re-statement stops with the session and while the browser is unhealthy",
    "a foreground refresh announces the restart before any new result",
    "more results than one snapshot carries are all re-stated in turn",
    "devices already tracked are re-stated every period however crowded the network gets",
    "a failed re-publish with no caller waiting tells Rust the advert stopped",
];

/// The suite may grow; it must never silently shrink below this.
const MIN_SWIFT_TESTS: usize = 18;

fn ios_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/tauri-plugin-ios-bonjour/ios")
}

fn swift_tests_source() -> String {
    let path = ios_dir().join("Tests/BonjourCoreTests.swift");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn the_swift_session_ownership_tests_are_still_present() {
    let source = swift_tests_source();
    for name in REQUIRED_TESTS {
        assert!(
            source.contains(&format!("test(\"{name}\")")),
            "BonjourCoreTests.swift no longer declares the test {name:?}"
        );
    }
    let declared = source.matches("\ntest(\"").count();
    assert!(
        declared >= MIN_SWIFT_TESTS,
        "BonjourCoreTests.swift declares {declared} tests, expected at least {MIN_SWIFT_TESTS}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn the_swift_bonjour_core_suite_passes() {
    use std::process::Command;

    let ios = ios_dir();
    let out_dir =
        std::env::temp_dir().join(format!("corvux-bonjour-core-tests-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("create a temp dir for the Swift test binary");
    let binary = out_dir.join("bonjour-core-tests");

    let compile = Command::new("swiftc")
        .arg(ios.join("Sources/BonjourCore.swift"))
        .arg(ios.join("Tests/BonjourCoreTests.swift"))
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap_or_else(|e| {
            panic!("swiftc is required on macOS to run the Swift BonjourCore tests: {e}")
        });
    assert!(
        compile.status.success(),
        "swiftc failed to build the Swift BonjourCore tests:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&binary)
        .output()
        .expect("run the Swift BonjourCore tests");
    let _ = std::fs::remove_dir_all(&out_dir);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "Swift BonjourCore tests failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    for name in REQUIRED_TESTS {
        assert!(
            stdout.contains(&format!("PASS {name}")),
            "Swift test {name:?} did not report PASS:\n{stdout}"
        );
    }
    let passed = stdout.lines().filter(|l| l.starts_with("PASS ")).count();
    assert!(
        passed >= MIN_SWIFT_TESTS,
        "only {passed} Swift tests passed, expected at least {MIN_SWIFT_TESTS}:\n{stdout}"
    );
}

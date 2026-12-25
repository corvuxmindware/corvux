//! Guard: the phone builds must get SQLite's full-text search (FTS5).
//!
//! Cargo reads `.cargo/config.toml` from the folder it is started in and that
//! folder's parents, never from the crate it builds. The Android build starts
//! cargo from the repository root, so the FTS5 setting did nothing while it lived in
//! `src-tauri/.cargo/config.toml`: every Android release up to 0.2.11 searched
//! with slow, unranked `LIKE` (found 2026-12-22). `build.rs` stops such a build;
//! this test keeps the setting, and that stop, in place.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Config lines that are not comments, with the spaces removed.
fn settings(toml: &str) -> Vec<String> {
    toml.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.replace(' ', ""))
        .collect()
}

#[test]
fn every_phone_target_gets_full_text_search() {
    let config = settings(&read("../.cargo/config.toml"));
    for triple in [
        "aarch64-apple-ios",
        "aarch64-apple-ios-sim",
        "x86_64-apple-ios",
        "aarch64-linux-android",
        "armv7-linux-androideabi",
        "i686-linux-android",
        "x86_64-linux-android",
    ] {
        let want = format!("CFLAGS_{triple}={{value=\"-DSQLITE_ENABLE_FTS5=1\",force=true}}");
        assert!(
            config.contains(&want),
            ".cargo/config.toml must set FTS5 for {triple}"
        );
    }
    assert!(config.contains(&"CFLAGS=\"-DSQLITE_ENABLE_FTS5=1\"".to_string()));
}

#[test]
fn build_environment_is_not_kept_where_the_android_build_cannot_see_it() {
    let config = settings(&read(".cargo/config.toml"));
    assert!(
        !config.iter().any(|line| line.starts_with("[env")),
        "put [env] in the root .cargo/config.toml: the Android build never reads src-tauri/.cargo"
    );
}

#[test]
fn a_phone_build_without_the_setting_is_stopped() {
    let build = read("build.rs");
    let main = &build[build.find("fn main()").expect("main")..];
    let main = &main[..main.find("\n}\n").expect("end of main")];
    assert!(
        main.contains("require_full_text_search();"),
        "build.rs must check that the FTS5 setting reached the build"
    );
    assert!(build.contains("assert!(!mobile,"));
}

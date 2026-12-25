fn main() {
    // Re-run the build script (and re-embed the Windows .ico / macOS .icns into
    // the compiled binary) whenever any icon file changes. Cargo otherwise has
    // no way of knowing that `icons/*` feed into the compiled exe's resources,
    // so icon swaps quietly leave the previous binary's icon in place.
    println!("cargo:rerun-if-changed=icons");
    println!("cargo:rerun-if-changed=tauri.conf.json");
    require_full_text_search();
    // Surface the iOS bundleVersion (TestFlight build number) to the binary so
    // diagnostic reports can print "0.1.9 (build 15)" instead of a bare
    // version. Multiple TestFlight builds share one marketing version, and
    // debugging from a report that can't say WHICH build produced it has
    // already cost a mis-attributed repro. Cheap string scan on purpose — no
    // JSON dependency in the build script for one field; absent/odd shapes
    // fall back to "unknown".
    println!(
        "cargo:rustc-env=CORVUX_BUNDLE_BUILD={}",
        read_bundle_version().unwrap_or_else(|| "unknown".into())
    );
    tauri_build::build();
}

/// The SQLite setting from `../.cargo/config.toml` must have reached this build.
/// Cargo skips that file without a word when it is started from the wrong
/// folder, and the app then falls back to slow, unranked search. That is how
/// Android shipped without FTS5 up to 0.2.11 (found 2026-12-22). A phone build
/// stops here; a desktop build only warns, because CFLAGS may be the
/// developer's own.
fn require_full_text_search() {
    const DEFINE: &str = "-DSQLITE_ENABLE_FTS5=1";
    let target = std::env::var("TARGET").unwrap_or_default();
    let target_key = format!("CFLAGS_{target}");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    println!("cargo:rerun-if-env-changed={target_key}");
    let has = |key: &str| std::env::var(key).is_ok_and(|flags| flags.contains(DEFINE));
    let mobile = target.contains("android") || target.contains("apple-ios");
    if has(&target_key) || (!mobile && has("CFLAGS")) {
        return;
    }
    let problem = format!(
        "SQLite would be built without full-text search (FTS5) for {target}: \
         the repository's .cargo/config.toml was not read or does not list this target. \
         Start the build from the repository root or src-tauri/."
    );
    assert!(!mobile, "{problem}");
    println!("cargo:warning={problem}");
}

fn read_bundle_version() -> Option<String> {
    let conf = std::fs::read_to_string("tauri.conf.json").ok()?;
    let key_at = conf.find("\"bundleVersion\"")?;
    let after_colon = conf[key_at..].find(':')? + key_at + 1;
    let rest = conf[after_colon..].trim_start();
    let value = rest.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

//! Source-level guard: no file watcher may hold one descriptor per watched
//! file (FW-1).
//!
//! 2026-11-30, iOS: `notify`'s `RecommendedWatcher` is kqueue on iOS and the
//! BSDs — one open descriptor per watched file AND directory, plus kqueue
//! 1.1.1 leaking descriptors on every delete / atomic replace. Two roost
//! watchers over a 1,777-note roost exhausted the process's descriptor table
//! (EMFILE: sync, secret store, sockets and unpair all failed). The fix routes
//! every watcher through `fs_watch::PER_FILE_FD_WATCHER`: on those targets the
//! roost watcher polls (`sync/engine/poll_watcher.rs`) and the skill/subagent
//! watchers use `fs_watch::DirPoller`. These checks keep it that way without
//! anyone having to remember:
//!
//! - every file that constructs a notify watcher also consults the policy, and
//!   the set of such files is pinned (a new one must be added here on purpose);
//! - the policy covers iOS, and the roost watcher's default backend obeys it;
//! - notify's `macos_kqueue` feature is never enabled (it would make macOS
//!   kqueue too);
//! - the pollers touch the roost only through `roostfs::observe` (no raw fs,
//!   no `WalkDir`, which keeps up to 10 directory handles open and follows
//!   symlinks), and that module stays list + `lstat` only: one `read_dir`
//!   inside `list_dir` (closed before the walk moves on), no content read, no
//!   write, no symlink follow.
//!
//! Runs without building the crate (the path is bound at compile time):
//! `CARGO_MANIFEST_DIR=<src-tauri> rustc --edition 2021 --test tests/fs_watch_guard.rs -o /tmp/fwg && /tmp/fwg`.
//! Verified red against the pre-fix tree (all three watcher files flagged)
//! and green after it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn rel_key(path: &Path) -> String {
    path.strip_prefix(manifest_dir())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn read(rel: &str) -> String {
    fs::read_to_string(manifest_dir().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Lines of `text` with `//` comment tails stripped (doc comments mention the
/// very names this guard looks for).
fn code_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|raw| match raw.find("//") {
            Some(i) => raw[..i].to_string(),
            None => raw.to_string(),
        })
        .collect()
}

/// Code lines minus every `#[cfg(...test...)]`-gated item (brace-tracked),
/// so test-only probes don't count as production code.
fn production_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i64;
    let mut skip_below = -1i64;
    let mut pending_test = false;
    for code in code_lines(text) {
        let opens = code.matches('{').count() as i64;
        let closes = code.matches('}').count() as i64;
        let trimmed = code.trim_start();
        if skip_below >= 0 {
            depth += opens - closes;
            if depth < skip_below {
                skip_below = -1;
            }
            continue;
        }
        if trimmed.starts_with("#[cfg(") && code.contains("test") {
            if opens > 0 {
                let before = depth;
                depth += opens - closes;
                if depth > before {
                    skip_below = before + 1;
                }
            } else if !trimmed.contains(';') {
                pending_test = true;
            }
            continue;
        }
        if pending_test {
            let before = depth;
            depth += opens - closes;
            if opens > 0 {
                skip_below = before + 1;
                pending_test = false;
            } else if trimmed.contains(';') {
                pending_test = false;
            }
            continue;
        }
        depth += opens - closes;
        out.push(code);
    }
    out
}

/// Ways to construct a notify watcher. kqueue is what `RecommendedWatcher`
/// resolves to on iOS, so any of these can be the bug.
const WATCHER_CONSTRUCTORS: [&str; 7] = [
    "new_debouncer(",
    "new_debouncer_opt(",
    "recommended_watcher(",
    "RecommendedWatcher::new(",
    "KqueueWatcher",
    "PollWatcher::new(",
    "PollWatcher::with_",
];

/// Files allowed to construct a notify watcher. Each one must ALSO consult
/// `PER_FILE_FD_WATCHER` (checked below). Adding a watcher = add it here after
/// making it poll on per-descriptor targets.
const WATCHER_FILES: [&str; 3] = [
    "src/sync/engine/watcher.rs",
    "src/ai/skills/watcher.rs",
    "src/ai/subagents/watcher.rs",
];

#[test]
fn fw1_every_notify_watcher_consults_the_backend_policy() {
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src"), &mut files);
    let mut constructing = BTreeSet::new();
    let mut unguarded = Vec::new();
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let code = code_lines(&text).join("\n");
        if WATCHER_CONSTRUCTORS.iter().any(|c| code.contains(c)) {
            let key = rel_key(&path);
            if !code.contains("PER_FILE_FD_WATCHER") {
                unguarded.push(key.clone());
            }
            constructing.insert(key);
        }
    }
    assert!(
        unguarded.is_empty(),
        "FW-1: these files construct a notify watcher without consulting \
         `fs_watch::PER_FILE_FD_WATCHER` — on iOS that watcher is kqueue (one fd per \
         file, leaking on every save): {unguarded:?}. Poll on those targets \
         (`fs_watch::spawn_dir_poller`, or `RoostWatcher::start`)."
    );
    let expected: BTreeSet<String> = WATCHER_FILES.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        constructing, expected,
        "FW-1: the set of files constructing notify watchers changed. A new watcher must \
         poll on PER_FILE_FD_WATCHER targets; then list it in WATCHER_FILES. A removed one \
         must be dropped from the list."
    );
}

#[test]
fn fw1_policy_covers_ios_and_the_roost_watcher_obeys_it() {
    let policy = read("src/fs_watch.rs");
    let start = policy
        .find("pub(crate) const PER_FILE_FD_WATCHER: bool = cfg!(any(")
        .expect("FW-1: fs_watch.rs must define PER_FILE_FD_WATCHER as a cfg!(any(...)) list");
    let definition = &policy[start..start + policy[start..].find(");").expect("end of cfg!")];
    assert!(
        definition.contains("target_os = \"ios\""),
        "FW-1: PER_FILE_FD_WATCHER must include iOS (notify is kqueue there)"
    );

    let watcher = production_lines(&read("src/sync/engine/watcher.rs")).join("\n");
    let for_target = &watcher[watcher.find("const fn for_target()").expect("for_target")..];
    let for_target = &for_target[..for_target.find("\n    }\n").expect("end of for_target")];
    assert!(
        for_target.contains("PER_FILE_FD_WATCHER") && for_target.contains("Self::Poll"),
        "FW-1: WatchBackend::for_target must choose Poll on PER_FILE_FD_WATCHER targets"
    );
    let start_fn = &watcher[watcher.find("pub fn start(").expect("RoostWatcher::start")..];
    let start_fn = &start_fn[..start_fn.find("\n    }\n").expect("end of start")];
    assert!(
        start_fn.contains("WatchBackend::for_target()"),
        "FW-1: RoostWatcher::start must use the target's backend"
    );
    let native = &watcher[watcher.find("fn start_native(").expect("start_native")..];
    let native_guard = &native[..native
        .find("new_debouncer(")
        .expect("debouncer in start_native")];
    assert!(
        native_guard.contains("PER_FILE_FD_WATCHER"),
        "FW-1: start_native must refuse on PER_FILE_FD_WATCHER targets before building a debouncer"
    );
}

#[test]
fn fw1_notify_kqueue_feature_is_never_enabled() {
    let manifest = code_lines(&read("Cargo.toml"))
        .iter()
        .map(|l| l.split('#').next().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !manifest.contains("macos_kqueue"),
        "FW-1: notify's `macos_kqueue` feature makes macOS use kqueue too (one fd per file)"
    );
}

/// Raw filesystem calls. The pollers must have none: they reach the roost
/// only through `roostfs::observe`.
const RAW_FS: [&str; 11] = [
    "std::fs::",
    "tokio::fs::",
    "fs::read",
    "fs::write",
    "fs::metadata",
    "fs::symlink_metadata",
    "File::open",
    "WalkDir",
    "walkdir::",
    // Path lookups that follow symlinks (and, on APFS, match other cases).
    ".exists()",
    "canonicalize(",
];

#[test]
fn fw1_pollers_touch_the_roost_only_through_roostfs_observe() {
    for rel in ["src/fs_watch.rs", "src/sync/engine/poll_watcher.rs"] {
        for line in production_lines(&read(rel)) {
            if let Some(needle) = RAW_FS.iter().find(|n| line.contains(*n)) {
                panic!(
                    "FW-1: {rel} uses `{needle}` directly — pollers must go through \
                     `roostfs::observe` (one descriptor at a time, lstat only): {}",
                    line.trim()
                );
            }
        }
    }
}

/// `roostfs::observe` stays observe-only: one `read_dir`, inside `list_dir`
/// (which closes it before returning), `lstat` only, no content, no writes,
/// no symlink following, no canonicalize.
#[test]
fn fw1_roostfs_observe_is_list_and_lstat_only() {
    let rel = "src/roostfs/observe.rs";
    let code = production_lines(&read(rel));
    const FORBIDDEN: [&str; 14] = [
        "fs::read(",
        "read_to_string",
        "File::open",
        "File::create",
        "OpenOptions",
        "fs::write",
        "remove_file",
        "remove_dir",
        "rename(",
        "create_dir",
        "fs::metadata(",
        "canonicalize(",
        "read_link",
        "WalkDir",
    ];
    let mut in_list_dir = false;
    let mut read_dirs = 0;
    for line in &code {
        if let Some(needle) = FORBIDDEN.iter().find(|n| line.contains(*n)) {
            panic!(
                "FW-1: {rel} must stay observe-only, found `{needle}`: {}",
                line.trim()
            );
        }
        if line.contains("fn list_dir(") {
            in_list_dir = true;
        } else if in_list_dir && line.starts_with('}') {
            in_list_dir = false;
        }
        if line.contains("read_dir(") {
            assert!(
                in_list_dir,
                "FW-1: {rel} reads a directory outside `list_dir`"
            );
            read_dirs += 1;
        }
    }
    assert_eq!(read_dirs, 1, "FW-1: exactly one read_dir, in list_dir");
}

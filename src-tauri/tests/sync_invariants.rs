//! Source-level ratchet guards for the sync subsystem (Area S).
//!
//! These make two `cx-area-sync` invariants fail the build instead of relying
//! on review memory:
//!   SYN-I1 — RoostFs-only roost access: no NEW raw `std::fs` / `tokio::fs`
//!            call sites on the sync surface (route through `RoostFs` /
//!            `resolve_fs` so `safe_resolve` rejects symlink escapes).
//!   SYN-I4 — structured lifecycle: no NEW untracked `tokio::spawn` sites
//!            (every task must be owned, cancellable, and drained by stop()).
//!            Roost transitions also preserve `init → lifecycle` lock order.
//!   SYN-I11 — per-peer state is roost-scoped: keychain keys for paired-peer
//!            secrets are built ONLY by `PeerSecret` in `peer_store.rs`
//!            (scoped to one roost's registry), anywhere in the crate.
//!   SY-1   — the first-pair enrollment window is opened only after the
//!            native-dialog gate, in every pairing command (review 2026-11-12).
//!   SY-3   — prefs flows that need no PIN cannot reach the secret store
//!            (`sy3_*`); SY-4 — unpair forgets the first-pair confirmation
//!            (`sy4_*`); SY-5 — removed roosts lose their PIN slots, mobile
//!            secret writes are fsynced (`sy5_*`); SY-7 — the pairing trust
//!            record file is inside the raw-fs / spawn ratchets and has its
//!            own lock rules (`sy7_*`).
//!   SY-Q   — the only HTTP client on the sync surface is the queue client's, and
//!            it never follows redirects (`syq_*`).
//!   SYN-I12 — transport reads are cancel-safe: no tokio composite read helper
//!            (`read_exact`, `read_u32`, …) anywhere on the sync surface
//!            (`syn_i12_*`, 2026-12-12 desync); a `FrameReader` lives in its
//!            transport, never one per read.
//!
//! ## Production-only counting (fixed 2026-07-11)
//!
//! The first cut counted EVERY textual `std::fs::` line, including
//! `#[cfg(test)]` modules and comments. A code-map showed that made the
//! baselines meaningless — e.g. `peer.rs`'s "33" were 100% `TempDir` test
//! scaffolding; its production raw-fs is zero. A ratchet that counts test
//! noise trains people to ignore it, which is worse than no ratchet.
//!
//! `count_production_lines` now skips any line inside a `#[cfg(...test...)]`
//! block — tracked by brace depth, so an inline `#[cfg(test)] fn` mid-`impl`
//! and a `#[cfg(all(test, feature = "…"))] mod` are both excluded — and strips
//! `//` comments before matching. The baselines below are the REAL production
//! surface: ~13 raw-fs and ~17 spawn sites, not the ~91 / ~40 the blunt count
//! reported.
//!
//! Ratchet semantics (strict, both directions): a count above baseline fails
//! (you added a site — route it correctly, or, for legitimate app-private
//! state, raise the baseline WITH a justifying comment); a count below baseline
//! also fails (you removed sites — lower the baseline so it can't creep back).
//! Baselines audited @ 77f79fc. Each entry is tagged ROOST-PATH (must reach 0)
//! or APP-PRIVATE (legitimate, pinned).

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Recursively collect `.rs` files under `dir`.
fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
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

/// Path relative to the manifest dir, normalized to forward slashes.
fn rel_key(path: &Path) -> String {
    path.strip_prefix(manifest_dir())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Count PRODUCTION lines in `path` containing any of `needles`, excluding any
/// line inside a `#[cfg(...test...)]`-gated item. This codebase gates test code
/// inline in several forms — `#[cfg(test)] mod tests` at file end, `#[cfg(test)]`
/// on a single method mid-`impl`, and `#[cfg(all(test, feature = "…"))] mod` —
/// so we track brace depth to skip exactly the gated block, not "everything
/// after the first cfg". `//` line-comments are stripped before both brace
/// counting and needle matching (so a stale doc-comment mentioning `std::fs`
/// or a comment brace can't skew the result).
///
/// Heuristic caveats (all benign here, and any drift shows up as a count that
/// no longer matches the audited baseline — a loud failure, not a silent pass):
/// naive brace counting doesn't strip string/char literals, and block comments
/// aren't handled.
fn count_production_lines(path: &Path, needles: &[&str]) -> usize {
    let Ok(text) = fs::read_to_string(path) else {
        return 0;
    };
    production_code_lines(&text)
        .iter()
        .filter(|code| !code.trim_start().is_empty() && needles.iter().any(|n| code.contains(n)))
        .count()
}

/// The production lines of `text`, in order, with `//` comment tails stripped
/// and every `#[cfg(...test...)]`-gated block removed (see
/// [`count_production_lines`] for the rules and caveats). Leading whitespace
/// is kept, so callers can still tell a column-0 item from an indented one.
fn production_code_lines(text: &str) -> Vec<String> {
    // A whole test-only file (`#![cfg(test)]` as its first code line, e.g.
    // `transport/sim.rs`) has no production lines. Only the first code line
    // counts: an inner attribute deeper down (an inline `mod x { #![cfg(test)]
    // … }`) must not switch the ratchets off for the whole file.
    let first_code = text.lines().map(str::trim).find(|line| {
        !line.is_empty()
            && !line.starts_with("//")
            && !line.starts_with("/*")
            && !line.starts_with('*')
    });
    if first_code == Some("#![cfg(test)]") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut depth = 0i64; // running brace depth
    let mut skip_below = -1i64; // if >=0, we're inside a test block; exit when depth < this
    let mut pending_test = false; // saw a test-cfg attr, awaiting its block/`;`

    for raw in text.lines() {
        // Strip a line-comment tail so `//` braces and `// std::fs` mentions
        // don't count. A `//` inside a string or char literal is NOT a comment
        // (`support::strip_line_comment`; the old `find("//")` miscounted braces
        // on such a line and let test code count as production).
        let code = support::strip_line_comment(raw);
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

        let is_test_cfg = trimmed.starts_with("#[cfg(") && code.contains("test");
        if is_test_cfg {
            if opens > 0 {
                // attr + block open on one line
                let before = depth;
                depth += opens - closes;
                if depth > before {
                    skip_below = before + 1;
                }
            } else if !trimmed.contains(';') {
                pending_test = true; // block opens on a later line
            }
            depth += if opens > 0 { 0 } else { opens - closes };
            continue;
        }

        if pending_test {
            let before = depth;
            depth += opens - closes;
            if opens > 0 {
                skip_below = before + 1; // gated block just opened
                pending_test = false;
            } else if trimmed.contains(';') {
                pending_test = false; // single-line gated item (use/const)
            }
            continue;
        }

        depth += opens - closes;
        out.push(code.to_string());
    }
    out
}

/// The sync surface outside `src/sync/`: the IPC layer. `sync_endpoint.rs`
/// holds the pairing trust records (raw `std::fs`, a static tokio lane + a static
/// std mutex), so it is a sync file for every ratchet below — it used to sit
/// outside all of them (review 2026-11-12, SY-7).
const SYNC_COMMAND_FILES: [&str; 2] = ["src/commands/sync.rs", "src/commands/sync_endpoint.rs"];

/// Compare per-file production counts of `needles` across the sync surface
/// (`src/sync/**` + [`SYNC_COMMAND_FILES`]) against `baseline`, reporting every
/// deviation with remediation. `src/roostfs/` is the hardened backend and lives
/// OUTSIDE `src/sync/`, so it is never in scope — no exclusion needed.
fn run_ratchet(
    invariant: &str,
    needles: &[&str],
    baseline: &BTreeMap<&str, usize>,
    remediation: &str,
) {
    let root = manifest_dir();
    let mut files = Vec::new();
    collect_rs_files(&root.join("src/sync"), &mut files);
    for rel in SYNC_COMMAND_FILES {
        let file = root.join(rel);
        assert!(file.exists(), "sync surface file moved or renamed: {rel}");
        files.push(file);
    }
    check_ratchet(invariant, &files, needles, baseline, remediation);
}

/// The ratchet comparison itself, over an explicit file set (so an invariant
/// whose class can appear anywhere in the crate can scan all of `src/`).
fn check_ratchet(
    invariant: &str,
    files: &[PathBuf],
    needles: &[&str],
    baseline: &BTreeMap<&str, usize>,
    remediation: &str,
) {
    let mut actual: BTreeMap<String, usize> = BTreeMap::new();
    for f in files {
        let n = count_production_lines(f, needles);
        if n > 0 {
            actual.insert(rel_key(f), n);
        }
    }

    let mut violations = Vec::new();
    for (file, count) in &actual {
        match baseline.get(file.as_str()) {
            None => violations.push(format!(
                "NEW production {invariant} site(s): {file} ({count}) — classify and route correctly, \
                 or add a baseline entry WITH a justifying comment"
            )),
            Some(base) if count > base => violations.push(format!(
                "{file}: {count}, baseline {base} — site(s) ADDED"
            )),
            Some(base) if count < base => violations.push(format!(
                "{file}: {count}, baseline {base} — sites removed (good): lower the baseline to {count}"
            )),
            _ => {}
        }
    }
    for (file, base) in baseline {
        if !actual.contains_key(*file) {
            violations.push(format!(
                "{file}: 0, baseline {base} — file clean or moved: remove/update its baseline entry"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "\n== {invariant} ratchet violated ==\n{}\n\n{remediation}\n\
         Baselines: src-tauri/tests/sync_invariants.rs\n",
        violations.join("\n")
    );
}

/// SYN-I1: no new raw filesystem access on the production sync surface.
#[test]
fn syn_i1_no_new_raw_fs_on_sync_surface() {
    // Audited @ 77f79fc; SYN-B2 CLOSED 2026-07-11 — vault_id now routes through
    // NativeFs's symlink-safe resolve, so ZERO production ROOST-PATH raw-fs
    // remains on the sync surface. Every roost read/write/delete goes through
    // resolve_fs → RoostFs. The entries below are legitimate APP-PRIVATE state
    // (app_data_dir, never the roost).
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([
        // Shared atomic preference persistence removed the local write + rename.
        ("src/commands/sync.rs", 6), // APP-PRIVATE — prefs.json + tls.bin under app_data_dir/sync
        // APP-PRIVATE — the pairing trust record `app_data_dir/confirmed_sync_peers.json`
        // (read, write-tmp, rename) + a read-only listing of `<app_data>/vaults` to find the
        // paired-peer registries (marked, exactly-named index dirs only, SA-1). Never the
        // roost. SY-7: this file was outside the ratchet until 2026-11-12.
        ("src/commands/sync_endpoint.rs", 4),
        ("src/sync/engine/engine.rs", 1), // APP-PRIVATE — DocStore/PeerStore state_dir (never the roost)
        // App-private history file under state_dir. One bounded read and a
        // directory fsync on Unix after atomic replacement. No roost paths.
        ("src/sync/store/daily_deletes.rs", 2),
    ]);
    run_ratchet(
        "SYN-I1 raw fs (std::fs / tokio::fs)",
        &["std::fs::", "tokio::fs::"],
        &baseline,
        "ROOST-PATH (notes/attachments/.corvux/trash): route through the RoostFs backend \
         (resolve_fs / NativeFs) — never a raw-fs fallback. APP-PRIVATE state or test code: \
         adjust the baseline WITH a justifying comment.",
    );
}

/// SYN-I4: zero raw `tokio::spawn` in the engine-owned sync surface. W4 landed
/// the engine-owned `CancellationToken` + `TaskTracker` (`SyncEngine::spawn_tracked`),
/// so EVERY engine task is now owned, cancel-aware, and drained by `stop()`.
/// The only remaining raw spawns are the two tasks with a lifecycle SEPARATE
/// from the engine (below) — they are not `stop()`'s to drain.
#[test]
fn syn_i4_no_new_untracked_spawns_in_sync() {
    // Post-W4 baseline: engine-owned files are at ZERO raw `tokio::spawn` — the
    // ratchet fails LOUD if any reappears (a new task that isn't `spawn_tracked`
    // is by definition undrained by `stop()`). The two survivors are separate
    // lifecycles, not engine tasks:
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([
        // Discovery mDNS browse loop — owned by the `Discovery` daemon (shut
        // down via `discovery.shutdown()` in `sync_stop`), not the engine.
        ("src/sync/discovery/mdns.rs", 1),
    ]);
    run_ratchet(
        "SYN-I4 untracked tokio::spawn",
        &["tokio::spawn"],
        &baseline,
        "Engine sync tasks MUST go through `SyncEngine::spawn_tracked` (tracked + cancel-aware, \
         drained by stop()). A raw `tokio::spawn` in an engine-owned file is a SYN-B7 regression: \
         answer 'who cancels this on stop()/reset?' — the answer is spawn_tracked. If you truly \
         added a separate-lifecycle task, add a baseline entry WITH a justifying comment.",
    );
}

/// SYN-I4 (OS threads): the ratchet above counts `tokio::spawn` only, so an
/// OS thread on the sync surface would escape it. Pinned: exactly one, the
/// iOS roost poller (FW-1). It is not an engine task — it is shared with the
/// index watcher and exits when its LAST subscription drops; the engine's own
/// subscription is dropped synchronously in `stop()`, so nothing is delivered
/// to a stopped engine. A new OS thread needs the same answer to "who stops
/// this, and what can it touch after stop()?".
#[test]
fn syn_i4_os_threads_on_sync_surface_are_pinned() {
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([("src/sync/engine/poll_watcher.rs", 1)]);
    run_ratchet(
        "SYN-I4 OS thread",
        &["thread::spawn", "thread::Builder"],
        &baseline,
        "An OS thread on the sync surface is outside the engine's TaskTracker, so stop() \
         doesn't drain it. Prefer `SyncEngine::spawn_tracked` (or `spawn_blocking` awaited in \
         place). If a dedicated thread is truly needed, add a baseline entry WITH its \
         stop/ownership story.",
    );
}

/// SYN-I12: transport reads are cancel-safe. `run_sync_loop` races
/// `transport.recv()` against timers in `tokio::select!`, so a dropped `recv`
/// must lose no bytes. tokio's composite read helpers (`read_exact`,
/// `read_u32`, `read_to_end`, …) keep half-read bytes inside the future and
/// are NOT cancel-safe; one of them in the frame reader caused the 2026-12-12
/// iPhone <-> Windows desync (`frame exceeds max size (2799330047 bytes)`).
/// Wire reads go through `transport::frame::FrameReader`, which keeps the
/// partial frame in the struct and awaits only the cancel-safe `read`.
/// Behavioural proof: `frame_survives_cancellation_mid_frame` and
/// `recv_survives_select_cancellation_over_real_quic`.
#[test]
fn syn_i12_no_cancel_unsafe_reads_on_sync_surface() {
    // Wire reads remain at zero. The sole match is a bounded blocking
    // std::io::Read of the app-private timestamp file during engine startup.
    // It has no network stream, await point or select! race.
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([("src/sync/store/daily_deletes.rs", 1)]);
    // Prefixes, so the `_le` variants (`read_u32_le`, …) and 128-bit forms are
    // covered too. The cancel-safe `read` / `read_buf` are not matched.
    run_ratchet(
        "SYN-I12 cancel-unsafe read",
        &[
            ".read_exact",
            ".read_u",
            ".read_i",
            ".read_f32",
            ".read_f64",
            ".read_to_",
            ".read_line",
            ".read_until",
            "AsyncReadExt::read_exact",
            "AsyncReadExt::read_u",
            "AsyncReadExt::read_i",
            "AsyncReadExt::read_f",
            "AsyncReadExt::read_to_",
            "AsyncReadExt::read_line",
            "AsyncReadExt::read_until",
            "io::copy(",
            "io::copy_buf(",
        ],
        &baseline,
        "Read wire frames through `transport::frame::FrameReader` (one per stream, stored in the \
         transport), never with tokio's composite read helpers: they are not cancel-safe, and the \
         sync loop cancels `recv` whenever a timer or control message wins its `select!`.",
    );
}

/// SYN-I12, second half: a `FrameReader` is only cancel-safe if it OUTLIVES
/// the read. `FrameReader::default().read_frame(..)` inside `recv` would be a
/// fresh, stateless reader per call — the old bug again, with the ratchet
/// above still green. So production construction and use are pinned: one
/// reader per transport struct (built in its two constructors), read in its
/// one `recv`. A new transport adds its entries here, with the reader stored
/// as a field.
#[test]
fn syn_i12_frame_readers_live_in_the_transport() {
    // Built with the handshake cap (A3) in each transport's two constructors;
    // `split()` moves the same reader into the session's receive half.
    let constructed: BTreeMap<&str, usize> = BTreeMap::from([
        ("src/sync/transport/iroh.rs", 2), // accept + connect → `frames` field
        ("src/sync/transport/tcp_tls.rs", 2), // accept + connect → `frames` field
    ]);
    run_ratchet(
        "SYN-I12 FrameReader construction",
        &[
            "FrameReader::default()",
            "FrameReader::new()",
            "FrameReader::for_handshake()",
        ],
        &constructed,
        "Build a `FrameReader` once per stream and store it in the transport struct. Building one \
         per read throws away a half-read frame whenever `recv` is cancelled.",
    );
    // Two per transport: the handshake `Transport::recv` and the session
    // half's `TransportRx::recv`, both through the stored `self.frames`.
    let used: BTreeMap<&str, usize> = BTreeMap::from([
        ("src/sync/transport/iroh.rs", 2),
        ("src/sync/transport/tcp_tls.rs", 2),
    ]);
    run_ratchet(
        "SYN-I12 FrameReader use",
        &[".read_frame("],
        &used,
        "Frames are read only in a transport's `recv`, through the reader stored on the \
         transport (`self.frames.read_frame(..)`).",
    );
}

/// SYN-I14: when this device forgets changes it wrote on a note (drops its
/// copy, or replaces it with another device's after a failed merge), it must
/// write on under a fresh actor (`DocStore::retire_actor`). Otherwise its next
/// change reuses a sequence number a peer already holds, and that peer
/// refuses every later change on the note ("duplicate seq") — found by the
/// sync simulation, 2026-12-12. Loading another device's bytes is the only
/// way to replace a copy, so every such load is pinned: a new one must be
/// reviewed for the retirement, then baselined.
#[test]
fn syn_i14_replacing_a_copy_retires_our_actor() {
    let retire: BTreeMap<&str, usize> = BTreeMap::from([
        ("src/sync/engine/peer.rs", 1), // FullDoc: adopt after a failed merge
        ("src/sync/engine/queue_ops.rs", 1), // queue twin of the FullDoc adopt
        // remove, gc_tombstones, wipe_all, retire_actor_unless_kept (its
        // definition + its own retire_actor call)
        ("src/sync/store/doc_store.rs", 5),
    ]);
    run_ratchet(
        "SYN-I14 actor retirement",
        &["retire_actor()", "retire_actor_unless_kept("],
        &retire,
        "Every path that forgets this device's own changes on a note retires the actor \
         BEFORE the replacement copy is loaded. Removing a call re-opens duplicate-seq forks.",
    );
    let loads: BTreeMap<&str, usize> = BTreeMap::from([
        // merge attempt, adopt after a failed merge (retired), adopt into empty
        ("src/sync/engine/peer.rs", 3),
        ("src/sync/engine/queue_ops.rs", 3),
        ("src/sync/store/doc_store.rs", 1), // our own stored copy
        ("src/sync/crdt/mod.rs", 2),        // the definition + NoteDoc::load delegating
    ]);
    run_ratchet(
        "SYN-I14 loads of saved docs",
        &["load_with_actor("],
        &loads,
        "A new place that loads another device's saved doc may REPLACE our copy: if it does, \
         call `DocStore::retire_actor()` first and load with the new `our_actor_id()`.",
    );
}

/// SYN-I4: roost switching and sync init share one lock order. This is a
/// source-level guard because the old AB/BA cycle required a rare interleaving
/// and ordinary async tests could pass thousands of times without scheduling
/// it. The transition must never call the public shutdown wrapper (which takes
/// `init`) while already holding `lifecycle`.
#[test]
fn syn_i4_roost_transition_uses_init_then_lifecycle() {
    let source =
        fs::read_to_string(manifest_dir().join("src/commands/roost.rs")).expect("read roost.rs");
    let install = source
        .split("async fn install_roost_backend")
        .nth(1)
        .and_then(|s| s.split("fn clear_backend_scoped_state").next())
        .expect("install_roost_backend body");
    let init = install
        .find("sync_state.init.lock().await")
        .expect("init lock");
    let lifecycle = install
        .find("sync_state.lifecycle.lock().await")
        .expect("lifecycle lock");
    assert!(
        init < lifecycle,
        "roost switch lock order must be init → lifecycle"
    );
    let stop = source
        .split("async fn stop_sync_for_roost_switch")
        .nth(1)
        .and_then(|s| s.split("async fn scan_directory_blocking").next())
        .expect("stop_sync_for_roost_switch body");
    assert!(
        stop.contains("sync_shutdown_without_disabling_init_locked"),
        "roost switch must call the shutdown leaf that assumes init is held"
    );
    assert!(
        !stop.contains("sync_shutdown_without_disabling(app"),
        "public shutdown reacquires init and would deadlock under lifecycle"
    );
}

/// F1 (review 2026-12-13, finding 1; SYN-I3): only the ENGINE authors a local
/// tombstone. `SyncEngine::commit_tombstone` takes the note lock and checks, in
/// the same critical section as the commit, that the note exists / is not
/// already deleted / (for a delete inferred from disk) that the file is still
/// absent. A peer task used to carry a fallback `mark_deleted` with no checks of
/// its own: the engine fans `Removed` out AFTER committing, a task that ran late
/// received it after the note was restored and recreated, and tombstoned the new
/// note again (then propagated that delete). A peer task is transport: its
/// `handle_local` only marks notes dirty.
///
/// Two checks, both textual (production lines only):
/// 1. Ratchet over the whole crate: the production call sites of `mark_deleted(`
///    are pinned per file. A new one fails until someone shows it holds the note
///    lock and checks existence first, then baselines it here.
/// 2. `peer.rs::handle_local` never touches the doc store, the note locks or a
///    tombstone, so it cannot become a writer again under another name.
///
/// Limits: text, not control flow. The behaviour is proven by
/// `peer::tests::f1_*` / `review_probe_stale_remove` and `sim_tests::f1_*`.
#[test]
fn f1_only_the_engine_authors_tombstones() {
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src"), &mut files);
    check_ratchet(
        "F1 tombstone author (mark_deleted call)",
        &files,
        &["mark_deleted("],
        &BTreeMap::from([
            // The definition of `NoteDoc::mark_deleted` (not a call site).
            ("src/sync/crdt/mod.rs", 1),
            // `commit_tombstone`: THE local writer (note lock + checks).
            ("src/sync/engine/fanout.rs", 1),
            // Inbound legacy `NoteDelete` frame: a REMOTE peer's delete, applied
            // under the note lock after an `exists` check (`handle_inbound`).
            ("src/sync/engine/peer.rs", 1),
        ]),
        "Only `SyncEngine::commit_tombstone` (fanout.rs) may author a LOCAL tombstone: it holds the \
         note lock and checks existence / not-already-deleted / file-still-absent in the same \
         critical section as the commit. A peer task, the watcher, a scan or a command must call \
         `mark_note_deleted` / `verify_then_tombstone` instead of `mark_deleted` — a tombstone \
         written without those checks deletes a note the user has since recreated.",
    );

    let handler = fn_body(
        &production_lines_of("src/sync/engine/peer.rs"),
        "handle_local",
    );
    for forbidden in [
        "doc_store",
        "note_locks",
        "load_or_create",
        "mark_deleted",
        ".save(",
        "save_authored",
    ] {
        assert!(
            !handler.iter().any(|l| l.contains(forbidden)),
            "F1: `peer.rs::handle_local` uses `{forbidden}`. A peer task must never write a note \
             or a tombstone (the engine already committed it before fanning `Removed` out); it \
             only marks the note dirty with `ctx.dirty.insert_urgent`."
        );
    }
    assert!(
        handler.iter().any(|l| l.contains("insert_urgent")),
        "F1: `handle_local` no longer marks notes dirty: the `fn_body` match is wrong or the handler \
         stopped transmitting local changes"
    );

    // 3. The tombstone FIELD itself is written only inside `NoteDoc`. Counting
    // `mark_deleted(` calls (check 1) is bypassed by a raw
    // `tx.put(ROOT, FIELD_DELETED, true)` anywhere else; the field's name is the
    // other half of the choke point. (Audit round A, 2026-12-13.)
    let allowed = ["src/sync/crdt/mod.rs", "src/sync/crdt/schema.rs"];
    for file in &files {
        let key = rel_key(file);
        if allowed.contains(&key.as_str()) {
            continue;
        }
        assert_eq!(
            count_production_lines(file, &["FIELD_DELETED"]),
            0,
            "F1: `{key}` names `FIELD_DELETED` (or `FIELD_DELETED_AT`). Only `sync/crdt/mod.rs` \
             (`NoteDoc::mark_deleted` / `restore` / `is_deleted`) may write or read the tombstone \
             field; a raw write elsewhere is a tombstone with no note lock and no existence / \
             file-absent check. Go through `SyncEngine::commit_tombstone`."
        );
    }
}

/// SYN-I11: per-peer sync secrets are scoped to ONE roost's peer registry.
/// The keychain is one store per install while `peers.bin` is per roost, so a
/// key built from the peer device id alone lets the same device paired in two
/// roosts overwrite (and on unpair, delete) the other roost's credentials. The
/// only place allowed to spell a secret kind is `PeerSecret::kind()`, which
/// `scoped_key` / `legacy_key` wrap. Scans the WHOLE crate, not just
/// `src/sync`, because a stray `format!("sync_pin:{id}")` in any command
/// module would reintroduce the bug.
#[test]
fn syn_i11_peer_secret_keys_only_via_peer_secret() {
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src"), &mut files);
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([
        // The four `PeerSecret::kind()` match arms — the single choke point.
        ("src/sync/store/peer_store.rs", 4),
    ]);
    check_ratchet(
        "SYN-I11 paired-peer secret key",
        &files,
        &[
            "\"sync_pin",
            "\"sync_queue_key",
            "\"sync_resumption_token",
            "\"sync_peer_vault_id",
        ],
        &baseline,
        "Build paired-peer keychain keys ONLY via `PeerSecret::scoped_key` in \
         src/sync/store/peer_store.rs. A key from the device id alone collides across roosts \
         (the same phone paired in Work and Personal) — see cx-area-sync SYN-I11. A new secret \
         kind = a new `PeerSecret` variant (and raise this baseline by one, with a comment).",
    );
}

/// SY-1 (review 2026-11-12): the first-pair enrollment window admits INBOUND
/// first pairs from any NodeId, and every IPC argument comes from the webview.
/// So every production call that opens it must sit AFTER the native-dialog
/// gate in the same function. `sync_connect_iroh` used to open it before
/// parsing the PIN and before `authorize_first_pair`, so a hijacked renderer
/// looping the command with garbage kept the window open with no dialog.
///
/// Two checks, both textual (production lines only — tests and comments are
/// stripped by `production_code_lines`):
/// 1. Ratchet: the set of `open_enrollment_window(` call sites is pinned, so
///    a new opener anywhere in the crate fails until someone gates it and
///    adds it here.
/// 2. Order: in `commands/sync.rs`, each such call is preceded, inside its
///    enclosing top-level fn (header line excluded), by a gate call
///    (`authorize_pairing_reveal(` / `authorize_first_pair(` /
///    `gate_iroh_first_pair(`, which runs `authorize_first_pair` first). In
///    `sync_connect_iroh` the call must be the deferred `||` closure handed to
///    the gate, and inside `gate_iroh_first_pair` the order must be PIN parse
///    → ticket decode → gate → window. Limits: it sees text order, not
///    control flow (an `if` that skips the gate would pass); the behaviour is
///    proven by `commands::sync::iroh_pre_dial_gate_tests`.
#[test]
fn sy1_enrollment_window_opens_only_after_native_gate() {
    const OPEN: &str = "open_enrollment_window(";

    // 1. Ratchet over the whole crate.
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src"), &mut files);
    let baseline: BTreeMap<&str, usize> = BTreeMap::from([
        // sync_start_listening, sync_listen_iroh, the `||` closure in
        // sync_connect_iroh, and the call inside gate_iroh_first_pair.
        ("src/commands/sync.rs", 4),
        // The definition `pub fn open_enrollment_window(&self)` itself.
        ("src/sync/engine/engine.rs", 1),
    ]);
    check_ratchet(
        "SY-1 enrollment-window opener",
        &files,
        &[OPEN],
        &baseline,
        "Open the first-pair enrollment window only AFTER the native gate \
         (`authorize_pairing_reveal` / `authorize_first_pair`) returned Ok and the inputs \
         parsed. A new opener must be gated, then added to this baseline with a comment.",
    );

    // 1b. SA-4: `open_after_confirm` RESETS the guess counter of an open window.
    // That is only safe for code that just received a real human "yes", so it
    // may be reached from exactly one place: `SyncEngine::open_enrollment_window`
    // (whose own callers are pinned above). A direct call from anywhere else —
    // an accept path, a reconnect, a new command — would hand out a fresh guess
    // budget with no dialog.
    check_ratchet(
        "SA-4 counter-resetting window opener",
        &files,
        &["open_after_confirm("],
        &BTreeMap::from([
            // The single call inside `SyncEngine::open_enrollment_window`.
            ("src/sync/engine/engine.rs", 1),
            // The definition `pub fn open_after_confirm(` itself.
            ("src/sync/crypto/pairing.rs", 1),
        ]),
        "`EnrollmentWindow::open_after_confirm` resets the failure counter and may only be \
         called from `SyncEngine::open_enrollment_window`, which is itself reachable only \
         after a native confirmation. Route new openers through that function.",
    );

    // 2. Source order inside commands/sync.rs.
    let text = fs::read_to_string(manifest_dir().join("src/commands/sync.rs"))
        .expect("read commands/sync.rs");
    let lines = production_code_lines(&text);
    let is_fn_header =
        |l: &str| !l.starts_with(char::is_whitespace) && l.contains("fn ") && !l.trim().is_empty();
    const GATES: [&str; 3] = [
        "authorize_pairing_reveal(",
        "authorize_first_pair(",
        "gate_iroh_first_pair(",
    ];
    let mut checked = 0;
    for (i, line) in lines.iter().enumerate() {
        if !line.contains(OPEN) {
            continue;
        }
        let start = (0..i)
            .rev()
            .find(|&j| is_fn_header(&lines[j]))
            .expect("enclosing fn for an enrollment-window opener");
        let header = &lines[start];
        let body_before = &lines[start + 1..i];
        let gated = body_before
            .iter()
            .any(|l| GATES.iter().any(|g| l.contains(g)));
        assert!(
            gated,
            "SY-1: `{}` opens the enrollment window without a preceding native gate in `{}`",
            line.trim(),
            header.trim()
        );
        if header.contains("fn sync_connect_iroh(") {
            assert!(
                line.contains("||"),
                "SY-1: sync_connect_iroh must open the window only through the closure \
                 handed to gate_iroh_first_pair, found `{}`",
                line.trim()
            );
        }
        if header.contains("fn gate_iroh_first_pair(") {
            let pos = |needle: &str| {
                body_before
                    .iter()
                    .position(|l| l.contains(needle))
                    .unwrap_or_else(|| panic!("gate_iroh_first_pair: `{needle}` missing"))
            };
            let (pin, ticket, gate) = (
                pos("Pin::parse("),
                pos("decode_ticket("),
                pos("authorize_first_pair("),
            );
            assert!(
                pin < gate && ticket < gate,
                "SY-1: PIN parse and ticket decode must precede the native gate"
            );
        }
        checked += 1;
    }
    assert_eq!(
        checked, 4,
        "expected the 4 pinned openers in commands/sync.rs"
    );
}

// ── Review 2026-11-12, SY-3 / SY-4 / SY-5 / SY-7 ─────────────────────────────
//
// Textual guards over the IPC layer (`commands/sync.rs`, `commands/sync_endpoint.rs`).
// Same limits as SY-1 above: they see source order and the enclosing function, not
// control flow; the behaviour is proven by the unit tests named in each message.

/// A column-0 line that opens a function (`fn`, `pub async fn`, …).
fn is_top_level_fn(line: &str) -> bool {
    !line.starts_with(char::is_whitespace) && line.contains("fn ") && !line.trim().is_empty()
}

/// Name of the top-level function enclosing (or declared on) line `i`.
fn enclosing_fn(lines: &[String], i: usize) -> String {
    (0..=i)
        .rev()
        .find(|&j| is_top_level_fn(&lines[j]))
        .and_then(|j| lines[j].split("fn ").nth(1))
        .and_then(|rest| rest.split(['(', '<']).next())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// The production lines of function `name`, header included (to its closing
/// column-0 `}`).
fn fn_body(lines: &[String], name: &str) -> Vec<String> {
    let start = lines
        .iter()
        .position(|l| is_top_level_fn(l) && l.contains(&format!("fn {name}(")))
        .unwrap_or_else(|| panic!("fn {name} not found"));
    let end = (start + 1..lines.len())
        .find(|&j| lines[j].starts_with('}'))
        .unwrap_or(lines.len() - 1);
    lines[start..=end].to_vec()
}

fn production_lines_of(rel: &str) -> Vec<String> {
    let text =
        fs::read_to_string(manifest_dir().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
    production_code_lines(&text)
}

/// Functions (enclosing, header lines excluded) that contain `needle`, sorted.
fn callers_of(lines: &[String], needle: &str) -> Vec<String> {
    let mut out: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains(needle) && !is_top_level_fn(l))
        .map(|(i, _)| enclosing_fn(lines, i))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// SY-3: a prefs load that fails closed on the secret store took down init,
/// autostart, the queue/strict-P2P settings and — worst — `sync_stop` (the
/// engine stopped, then the load failed, so `enabled` stayed true and sync
/// resumed on the next launch against the user's choice). The fix splits the
/// prefs: `StoredPrefs` (no secret store, ever) for every flow that needs only
/// non-secret settings, `load_prefs_with_pins` only where a PIN is used.
///
/// This pins the split: the secret-bearing loader/saver and every direct
/// `secret_store` call in `commands/sync.rs` have an exact, named list of
/// callers. A new caller fails here until someone argues it needs a PIN.
#[test]
fn sy3_secret_bearing_prefs_loads_are_limited_to_pin_consumers() {
    let lines = production_lines_of("src/commands/sync.rs");

    assert!(
        !lines
            .iter()
            .any(|l| l.contains("load_sync_prefs(") || l.contains("save_sync_prefs(")),
        "SY-3: `load_sync_prefs`/`save_sync_prefs` no longer exist — non-secret flows use \
         `load_stored_prefs`/`save_stored_prefs`, PIN flows `load_prefs_with_pins`/`save_prefs_with_pins`"
    );

    // Needle -> the exact set of functions (other than its own definition) that may use it.
    let pinned: [(&str, &[&str]); 4] = [
        // The PIN consumers: the listener PIN at autostart, "Show pairing code",
        // and the iroh dialer's own sticky PIN.
        (
            "load_prefs_with_pins(",
            &[
                "sync_connect_iroh",
                "sync_listen_iroh",
                "sync_try_autostart",
            ],
        ),
        // Writers of a PIN (or the migration that moves a plaintext one).
        (
            "save_prefs_with_pins(",
            &[
                "hydrate_prefs",
                "sync_connect_iroh",
                "sync_listen_iroh",
                "sync_start_listening",
                "sync_try_autostart",
            ],
        ),
        (
            "hydrate_prefs(",
            &["load_prefs_with_pins", "sync_try_autostart"],
        ),
        // Every direct secret-store call: hydrate (get), save (set), purge (delete).
        (
            "secret_store::",
            &[
                "hydrate_prefs",
                "purge_hosting_pins",
                "save_prefs_with_pins",
            ],
        ),
    ];
    for (needle, allowed) in pinned {
        let callers = callers_of(&lines, needle);
        let own = needle.trim_end_matches(['(', ':']);
        let callers: Vec<&str> = callers
            .iter()
            .map(String::as_str)
            .filter(|c| *c != own)
            .collect();
        assert_eq!(
            callers, allowed,
            "SY-3: callers of `{needle}` in commands/sync.rs changed. A flow that needs only \
             non-secret settings must use `load_stored_prefs`/`save_stored_prefs` (they cannot \
             reach the secret store); a flow that really needs a PIN must be added here."
        );
    }

    // `sync_stop` must record the user's choice without any secret access.
    let stop = fn_body(&lines, "sync_stop");
    let stop_text = stop.join("\n");
    assert!(
        stop_text.contains("record_stop_in_prefs("),
        "SY-3: sync_stop must clear `enabled` through record_stop_in_prefs"
    );
    for forbidden in ["with_pins", "secret_store", "hydrate", "load_stored_prefs"] {
        assert!(
            !stop_text.contains(forbidden),
            "SY-3: sync_stop must not touch `{forbidden}` — it cannot depend on the keychain"
        );
    }

    // The stored-prefs layer itself never names the secret store.
    for name in [
        "read_stored_prefs",
        "write_stored_prefs",
        "save_stored_prefs",
        "load_stored_prefs",
        "record_stop_in_prefs",
        "bring_up_prefs",
    ] {
        let body = fn_body(&lines, name).join("\n");
        assert!(
            !body.contains("secret_store") && !body.contains("strip_hosting_pins"),
            "SY-3: `{name}` must not reach the secret store"
        );
    }
}

/// SY-4: `sync_unpair` must drop the peer's first-pair confirmation (record AND
/// session memory) — and must do it BEFORE `engine.unpair`, so a record that
/// cannot be cleared refuses the unpair instead of leaving a silent re-pair path
/// open. Behaviour: `sync_endpoint::first_pair_gate_tests::unpairing_*`.
#[test]
fn sy4_unpair_forgets_the_confirmation_before_dropping_the_peer() {
    let lines = production_lines_of("src/commands/sync.rs");
    let body = fn_body(&lines, "sync_unpair");
    let pos = |needle: &str| {
        body.iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("SY-4: sync_unpair lost `{needle}`"))
    };
    let (keys, forget, unpair) = (
        pos("confirm_keys_for_peer"),
        pos("forget_confirmed_peer("),
        pos(".unpair("),
    );
    assert!(
        keys < forget && forget < unpair,
        "SY-4: sync_unpair must read the peer's keys, clear its confirmation, THEN unpair"
    );
}

/// SY-5b: a removed roost's hosting-PIN slots (keyed by the roost PATH) are
/// deleted at the one place that sees every removal — the authorized manifest
/// write — and SY-5a: the mobile secret store's `write_atomic` fsyncs the file
/// and its directory.
#[test]
fn sy5_removed_roosts_lose_their_pin_slots_and_mobile_writes_are_durable() {
    let roost = production_lines_of("src/commands/roost.rs");
    assert_eq!(
        callers_of(&roost, "purge_hosting_pins("),
        ["write_roost_manifest"],
        "SY-5b: the hosting-PIN purge must run from write_roost_manifest's removal block"
    );

    // The mobile module is `cfg(any(android, ios, test))`, which the production
    // splitter treats as test code — read the raw text.
    let text =
        fs::read_to_string(manifest_dir().join("src/secret_store.rs")).expect("secret_store.rs");
    let section = |from: &str, to: &str| {
        text.split(from)
            .nth(1)
            .and_then(|s| s.split(to).next())
            .unwrap_or_else(|| panic!("secret_store.rs lost `{from}`"))
            .to_string()
    };
    let write_atomic = section("fn write_atomic(", "fn write_synced(");
    assert!(
        write_atomic.contains("write_synced(")
            && write_atomic.contains("sync_parent_dir(")
            && write_atomic.contains("fs::rename("),
        "SY-5a: write_atomic must write+fsync the temp, rename, then fsync the directory"
    );
    assert!(
        write_atomic.find("write_synced(") < write_atomic.find("fs::rename(")
            && write_atomic.find("fs::rename(") < write_atomic.find("sync_parent_dir("),
        "SY-5a: order must be fsync file -> rename -> fsync directory"
    );
    assert!(
        section("fn write_synced(", "fn sync_parent_dir(").contains(".sync_all()"),
        "SY-5a: the temp file must be fsynced before the rename"
    );
}

/// SY-7: `commands/sync_endpoint.rs` (pairing trust records) is a sync file for
/// the raw-fs and spawn ratchets above (via `SYNC_COMMAND_FILES`). This adds the
/// lock rules those line-counting ratchets cannot express:
///
/// * its two static locks are exactly the known ones;
/// * the std mutex's guard is only ever a temporary inside one expression
///   (never a `let` binding), so it cannot be held across an `.await`;
/// * once the tokio record lane is taken a function awaits nothing else — in
///   particular never the native dialog, which can stay open for minutes;
/// * the record is written only under that lane.
#[test]
fn sy7_pairing_trust_record_lock_discipline() {
    let lines = production_lines_of("src/commands/sync_endpoint.rs");

    // 1. The static locks, by name.
    let statics: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("static ") && l.contains("Mutex"))
        .collect();
    assert_eq!(
        statics.len(),
        2,
        "SY-7: sync_endpoint.rs static locks changed: {statics:?}. A new lock needs its own \
         rule here (what may be awaited while it is held?)"
    );
    assert!(statics
        .iter()
        .any(|l| l.contains("CONFIRMED_PEERS_WRITE") && l.contains("tokio::sync::Mutex")));
    assert!(statics
        .iter()
        .any(|l| l.contains("SESSION_CONFIRMED_PEERS") && l.contains("std::sync::Mutex")));

    // 2. The std guard is never bound.
    let mut uses = 0;
    for line in &lines {
        if let Some(at) = line.find("session_confirmed_peers()") {
            if line.contains("fn session_confirmed_peers(") {
                continue;
            }
            uses += 1;
            assert!(
                line[at + "session_confirmed_peers()".len()..].starts_with('.')
                    && !line.trim_start().starts_with("let "),
                "SY-7: `session_confirmed_peers()` must be used as a temporary in one expression \
                 (never bound to a variable that could live across an .await): `{}`",
                line.trim()
            );
        }
    }
    assert!(
        uses >= 4,
        "SY-7: expected the session-set call sites, found {uses}"
    );

    // 3. After taking the record lane: no further await, no dialog.
    let lane_fns: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.contains("CONFIRMED_PEERS_WRITE.lock()"))
        .map(|(i, _)| enclosing_fn(&lines, i))
        .collect();
    assert_eq!(
        lane_fns,
        ["record_user_confirmation", "forget_confirmed_peer"],
        "SY-7: the set of functions that take the record lane changed"
    );
    for name in &lane_fns {
        let body = fn_body(&lines, name);
        let taken = body
            .iter()
            .position(|l| l.contains("CONFIRMED_PEERS_WRITE.lock()"))
            .expect("lane line");
        for line in &body[taken + 1..] {
            assert!(
                !line.contains(".await") && !line.contains(".confirm("),
                "SY-7: `{name}` awaits `{}` while holding the record lane — a native dialog or \
                 any other await under this lock stalls every pairing and unpair",
                line.trim()
            );
        }
    }

    // 4. The record is only written under the lane.
    assert_eq!(
        callers_of(&lines, "save_confirmed_peers("),
        ["forget_confirmed_peer", "record_user_confirmation"],
        "SY-7: `confirmed_sync_peers.json` must only be rewritten from a function that holds \
         CONFIRMED_PEERS_WRITE (an unlocked read-modify-write loses concurrent confirmations)"
    );
}

/// SY-Q: the store-and-forward queue client must never follow an HTTP redirect.
/// reqwest's default policy follows up to 10 hops and re-sends the body on a
/// 307/308, so a queue server (or any hop in front of it) could bounce the signed
/// auth proof, the bearer token and the pushed ciphertext to a host of its choosing.
///
/// 1. Ratchet: the only HTTP client built on the sync surface is the queue
///    client's, so a second one (which would have its own, unreviewed redirect
///    policy) fails until someone classifies it here.
/// 2. Policy: that one builder sets `Policy::none()` and nothing weakens it.
///
/// Limits: text, not behaviour. The behaviour is proven by
/// `queue::client::tests::queue_client_never_follows_a_redirect`.
#[test]
fn syq_queue_http_client_never_follows_redirects() {
    let root = manifest_dir();
    let mut files = Vec::new();
    collect_rs_files(&root.join("src/sync"), &mut files);
    for rel in SYNC_COMMAND_FILES {
        files.push(root.join(rel));
    }
    check_ratchet(
        "SY-Q HTTP client on the sync surface",
        &files,
        &["Client::builder(", "reqwest::Client::new(", "reqwest::get("],
        &BTreeMap::from([
            // The queue client's `build_http_client()`.
            ("src/sync/queue/client.rs", 1),
        ]),
        "Every HTTP client on the sync surface must refuse redirects \
         (`.redirect(reqwest::redirect::Policy::none())`). Reuse the queue client's builder, or \
         classify the new client here WITH a comment naming its redirect policy.",
    );

    let text = fs::read_to_string(root.join("src/sync/queue/client.rs")).expect("read client.rs");
    let lines = production_code_lines(&text);
    assert!(
        lines
            .iter()
            .any(|l| l.contains(".redirect(reqwest::redirect::Policy::none())")),
        "SY-Q: the queue HTTP client no longer sets `redirect(Policy::none())`"
    );
    for weaker in ["Policy::limited(", "Policy::default()", "Policy::custom("] {
        assert!(
            !lines.iter().any(|l| l.contains(weaker)),
            "SY-Q: the queue HTTP client uses `{weaker}`; it must never follow a redirect"
        );
    }
}

/// F5 (review finding 5): the queue server replaces a pending row for a
/// `(sender, dedup key)` in ARRIVAL order, so two uploads for one note racing
/// each other can leave the recipient with the OLDER text while the sender
/// shows nothing pending. Two things prevent it, and both depend on every
/// upload taking ONE path:
///
/// 1. `SyncEngine::attempt_outbox_delivery` allows one upload per
///    `(peer, note)` (`outbox::PushClaims`, an RAII claim);
/// 2. `try_queue_push` stamps each upload with a persisted, increasing
///    revision (`x-corvux-rev`) the server uses to refuse an older one.
///
/// A second production caller of `try_queue_push`, or a second place that
/// builds a queue push request, would bypass both. Pinned here: `try_queue_push`
/// is called only by the claimed outbox path, `push_with` (the revision-carrying
/// push) only by `try_queue_push`'s attempt, and a plain `push(` — which carries
/// no revision — has no production caller at all.
///
/// Limits: text, not behaviour. The behaviour is proven by
/// `queue_ops::tests::review_probe_out_of_order_over_http`,
/// `queue_ops::tests::f5_*` and `outbox_store::tests::f5_*`.
#[test]
fn f5_queue_uploads_take_the_one_claimed_and_revised_path() {
    run_ratchet(
        "F5 try_queue_push callers",
        &[".try_queue_push("],
        &BTreeMap::from([
            // push_outbox_entry, reached only through deliver_claimed.
            ("src/sync/engine/outbox.rs", 1),
        ]),
        "Every queue upload must go through `SyncEngine::attempt_outbox_delivery` (one upload per \
         (peer, note), see outbox::PushClaims). Enqueue an outbox intent instead of pushing \
         directly.",
    );
    run_ratchet(
        "F5 push_outbox_entry callers",
        &[".push_outbox_entry("],
        &BTreeMap::from([
            // deliver_claimed, inside the claim loop.
            ("src/sync/engine/outbox.rs", 1),
        ]),
        "`push_outbox_entry` assumes the caller holds the key's PushClaim and a push slot.",
    );
    run_ratchet(
        "F5 revised queue pushes",
        &[".push_with("],
        &BTreeMap::from([
            // queue_push_attempt: the one place that sends a revision.
            // (`QueueClient::push`, the unrevised delegation, is `#[cfg(test)]`
            // since audit F6-3, so it no longer counts here.)
            ("src/sync/engine/queue_ops.rs", 1),
        ]),
        "A queue push must carry the persisted revision (`OutboxStore::next_revision`), or an \
         older upload that lands late can replace a newer one.",
    );
    run_ratchet(
        "F5 unrevised queue pushes",
        &["client.push(", "queue_client.push("],
        &BTreeMap::new(),
        "A production queue push without a revision bypasses the order guard; use \
         `queue_push_attempt`.",
    );
    // The text ratchet above only sees variables NAMED `client` / `queue_client`
    // (a `q.push(` or `a_client.push(` would slip through), so the compiler is
    // the real guard: the unrevised `push` exists only in test builds (audit
    // F6-3). Pin that it stays that way.
    assert_unscoped_queue_calls_are_test_only();
}

/// Audit F6-3: `QueueClient`'s unscoped calls (`push`, `manifest`, `pull`,
/// `delete`, `revoke`) must not exist in a production build, so no production
/// caller — whatever its variable is called — can list, pull, ack or revoke
/// another roost's frames, or push without a revision. Their declarations must
/// therefore sit inside a `#[cfg(test)]` item: none may appear among the
/// production lines of `queue/client.rs`. (The scoped `*_in` / `push_with`
/// variants are different names, so these needles do not match them.)
fn assert_unscoped_queue_calls_are_test_only() {
    let production = production_lines_of("src/sync/queue/client.rs");
    for decl in [
        "pub async fn push(",
        "pub async fn manifest(",
        "pub async fn pull(",
        "pub async fn delete(",
        "pub async fn revoke(",
    ] {
        assert!(
            !production.iter().any(|l| l.contains(decl)),
            "audit F6-3: `{decl}` is in the production `QueueClient`; the unscoped queue calls \
             must stay `#[cfg(test)]` so the compiler refuses a production caller that bypasses \
             the roost's mailbox filter or the push revision"
        );
    }
    // ...and the scoped ones must still be there (a rename would make the
    // check above vacuous).
    for decl in [
        "pub async fn push_with(",
        "pub async fn manifest_in(",
        "pub async fn pull_in(",
        "pub async fn delete_in(",
        "pub async fn revoke_in(",
    ] {
        assert!(
            production.iter().any(|l| l.contains(decl)),
            "audit F6-3: `{decl}` is missing from the production `QueueClient`"
        );
    }
}

/// F6 (review finding 6): the queue addresses a DEVICE, but a device can sync
/// several roosts with the same peer, so opening one roost used to consume (ACK
/// and delete) the frames of another. Three things keep that from coming back,
/// and each depends on every queue call going through one path:
///
/// 1. every production list / pull / ack / revoke carries the roost's mailbox
///    filter (`manifest_in` / `pull_in` / `delete_in` / `revoke_in`); the
///    unscoped forms (an old client's view) do not exist in a production build
///    (`#[cfg(test)]` on `QueueClient`, audit F6-3), so the compiler refuses a
///    caller whatever its variable is called, and the text search below stays
///    as a second guard;
/// 2. the mailbox tag is derived at exactly three sites (the sender's push, the
///    recipient's filter, the revoke), so the two ends cannot drift;
/// 3. a frame this roost could not apply is deleted ONLY by
///    `settle_unprocessed`, and only after `should_delete_unprocessable` said
///    so (garbage at once; a frame another roost might open is kept, bounded).
///    The only other delete is the ACK of a frame that was just applied.
///
/// Limits: text, not behaviour. The behaviour is proven by the `f6_*`
/// tests in `queue_ops`, `queue`, `queue::protocol` and `peer_store`, and by
/// the queue service's own end-to-end tests, which are not part of this
/// repository.
#[test]
fn f6_queue_frames_are_scoped_to_the_roost_and_deleted_only_by_the_one_rule() {
    assert_unscoped_queue_calls_are_test_only();
    run_ratchet(
        "F6 unscoped queue calls",
        &[
            "client.manifest(",
            "client.pull(",
            "client.delete(",
            "client.revoke(",
        ],
        &BTreeMap::new(),
        "A production queue call without the roost's mailbox filter lists, pulls, acks or revokes \
         another roost's frames on the same device. Use `manifest_in` / `pull_in` / `delete_in` / \
         `revoke_in` with this roost's `MailboxFilter`.",
    );
    for (needle, engine_sites, what) in [
        ("client.manifest_in(", 1, "list"),
        ("client.pull_in(", 1, "pull"),
        // The ACK of an applied frame + `settle_unprocessed`'s one delete.
        ("client.delete_in(", 2, "ack/delete"),
        ("client.revoke_in(", 1, "revoke"),
    ] {
        run_ratchet(
            &format!("F6 scoped queue {what}"),
            &[needle],
            &BTreeMap::from([("src/sync/engine/queue_ops.rs", engine_sites)]),
            "A new production caller of a scoped queue call needs the roost's filter and a \
             decision about frames it cannot apply: go through `try_queue_pull_all` / \
             `revoke_queued_for_peer`.",
        );
    }
    run_ratchet(
        "F6 mailbox tag derivation",
        &["queue::mailbox_tag(", "pub fn mailbox_tag("],
        &BTreeMap::from([
            // The sender's push, the recipient's filter, the revoke.
            ("src/sync/engine/queue_ops.rs", 3),
            // The definition.
            ("src/sync/queue/mod.rs", 1),
        ]),
        "The sender and the recipient must derive the same tag from the same inputs; a fourth \
         derivation site is a way for them to drift (a frame nobody asks for).",
    );

    let lines = production_lines_of("src/sync/engine/queue_ops.rs");
    // One decision function, called from one place.
    assert_eq!(
        callers_of(&lines, "should_delete_unprocessable("),
        vec!["settle_unprocessed".to_string()],
        "F6: only `settle_unprocessed` may decide that a frame this roost could not apply is deleted"
    );
    // ...and that is the only delete in it.
    let settle = fn_body(&lines, "settle_unprocessed");
    assert_eq!(
        settle.iter().filter(|l| l.contains(".delete_in(")).count(),
        1,
        "F6: `settle_unprocessed` must hold the one delete of an unprocessable frame"
    );
    assert!(
        settle
            .iter()
            .any(|l| l.contains("should_delete_unprocessable(")),
        "F6: `settle_unprocessed` no longer asks `should_delete_unprocessable`"
    );
    // The only other delete is the ACK, which must come after the apply.
    let apply = lines
        .iter()
        .position(|l| l.contains(".apply_queue_full_doc("))
        .expect("the pull loop applies frames");
    let settle_start = lines
        .iter()
        .position(|l| l.starts_with("async fn settle_unprocessed("))
        .expect("settle_unprocessed exists");
    let acks: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| *i < settle_start || *i >= settle_start + settle.len())
        .filter(|(_, l)| l.contains(".delete_in("))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(acks.len(), 1, "F6: exactly one ACK of an applied frame");
    assert!(
        acks[0] > apply,
        "F6: the ACK must come after `apply_queue_full_doc` (a frame is never acked unapplied)"
    );
}

/// F3 (2026-12-13): ONE note identity, and it is the canonical (NFC) path.
///
/// Two filenames that differ only in Unicode form (`café.md` as one code point
/// vs `e` + a combining accent) are ONE note to sync: one document, one lock,
/// one journal / outbox / intent / claim entry, one wire name. The DocStore
/// already folded them while the note locks, the render journal and the other
/// maps keyed by the raw string, so two files took two locks over one shared
/// history and one of them was silently missing from sync.
///
/// The rules this pins (audit GB-7 widened them: the first cut scanned only
/// `src/sync` + `commands/sync*.rs`, counted only `NotePath(..)`, and looked for
/// `roost_fs.as_ref()` while the code spells it `as_deref()`):
/// 1. `protocol::canonical_note_str` is the ONLY Unicode normalizer on the sync
///    surface AND in the IPC layer (`src/commands/`): the `.nfc()` call, the
///    `UnicodeNormalization` import and the `is_nfc` check. The two command
///    files below normalize something that is not a note identity.
/// 2. A `NotePath` is built from a raw string only by `NotePath::canonical`
///    (and by the decoder, which calls it). Every direct `NotePath(..)` and
///    `.map(NotePath)` construction in production — sync AND commands — is
///    listed below with the reason it is safe; a new one must be classified.
/// 3. Every String-keyed collection on the sync surface is classified: it is
///    either keyed by the canonical identity (and the file folds the key through
///    the one function, pinned in rule 4) or it holds something that is not a
///    note path. A new one fails until it is. The same for a collection keyed
///    by a TUPLE (a `(DeviceId, String)` key is a note-keyed map too) or by a
///    `NotePath` (typed, but only as canonical as every place that built it).
/// 4. Every structure keyed by a note folds its key through the one function.
/// 5. Disk access goes through `resolve_fs` (the alias-aware handle), never the
///    raw backend. Every place that hands the raw `Option<&dyn RoostFs>` on
///    (`roost_fs.as_deref()` / `.as_ref()`) is counted, and the helpers that
///    receive it must resolve it.
///
/// Limits: text, not behaviour. The behaviour is proven by `note_name::tests::f3_*`
/// and `gb_*`, `engine::tests::review_probe_distinct_unicode_names` and
/// `engine::tests::f3_*` / `gb_*`, `peer::tests::f3_*`, `note_locks::tests::f3_*` and
/// the store `f3_*` tests. Brace counting reads inside string literals: keep any
/// string with a brace and a `://` (the `//` tail stripper) off one line.
#[test]
fn f3_note_identity_has_one_normalizer_and_no_raw_keys() {
    let root = manifest_dir();
    // The sync surface plus the whole IPC layer.
    let mut surface = Vec::new();
    collect_rs_files(&root.join("src/sync"), &mut surface);
    collect_rs_files(&root.join("src/commands"), &mut surface);

    // 1. One normalizer.
    check_ratchet(
        "F3 Unicode normalizer",
        &surface,
        &[".nfc()", "UnicodeNormalization", "is_nfc("],
        &BTreeMap::from([
            // canonical_note_str: the import, the `is_nfc` check and the `.nfc()`.
            ("src/sync/protocol/mod.rs", 3),
            // `id_stem`: the last segment of a graph note id (the id is NFC, lowercase). An
            // index key, not a sync identity.
            ("src/commands/edit_history.rs", 2),
        ]),
        "Normalize a note path ONLY through `protocol::canonical_note_str` / \
         `NotePath::canonical`. A second normalizer is a second identity. (A path or \
         id comparison that is not a note identity belongs in the baseline with its reason.)",
    );

    // 2. Direct NotePath(..) construction, sync and commands.
    check_ratchet(
        "F3 direct NotePath(..) construction",
        &surface,
        &["NotePath(", "map(NotePath)"],
        &BTreeMap::from([
            // conflict_note_path / conflict_copy_rel: a name derived from an already
            // canonical note path (stem + hash suffix), or from the exact path being replaced.
            ("src/sync/engine/peer.rs", 2),
            // The type itself, the wire decoder (it folds the string through
            // `canonical_note_str` first) and `NotePath::canonical`.
            ("src/sync/protocol/mod.rs", 5),
            // idle(): the map KEY, which is canonical.
            ("src/sync/store/delete_intent_store.rs", 1),
            // due(): a note_path stored canonical (enqueue / load fold it).
            ("src/sync/store/outbox_store.rs", 1),
            // snapshot(): the map KEY, which is canonical.
            ("src/sync/store/render_journal.rs", 1),
            // snapshot(): the set's members, which are canonical (insert / load fold them).
            ("src/sync/store/pending_trash_store.rs", 1),
            // retain_only(): the map KEY, which is canonical (failed/settled/reset_under fold it).
            ("src/sync/engine/render_backoff.rs", 1),
            // `.map(NotePath)` over `DiskSeen::snapshot()`, whose keys are canonical (`mark`
            // folds them): the notes the engine saw on disk, for the mass-missing count.
            ("src/sync/engine/removal_guard.rs", 1),
            // make_removed / make_removed_prefix: the removal's name EXACTLY as the OS reported
            // it, on purpose (the index watcher keys its purge by it); the engine folds it with
            // `LocalChange::into_identity` where it consumes the event. The ONLY non-canonical
            // NotePath that flows, pinned by the next entry below.
            ("src/sync/engine/watcher.rs", 2),
        ]),
        "Build a note path from a raw string with `NotePath::canonical(..)`. A direct \
         `NotePath(raw)` / `.map(NotePath)` is allowed only where the string is already \
         canonical (a DocStore key, a conflict-copy name derived from one, the decoder).",
    );
    // The engine's watcher loop is the only consumer of the exact-name removals.
    let engine = production_lines_of("src/sync/engine/engine.rs");
    assert!(
        engine
            .iter()
            .any(|l| l.contains("WatcherEvent::Change(change) => change.into_identity()")),
        "F3: the sync engine's watcher loop must fold a removal's exact name with \
         `into_identity()` before it keys a lock, a disk_seen entry or a tombstone by it"
    );

    // 3. String-keyed collections on the sync surface.
    run_ratchet(
        "F3 String-keyed collections",
        &[
            "HashMap<String",
            "BTreeMap<String",
            "HashSet<String",
            "BTreeSet<String",
            "DashMap<String",
        ],
        &BTreeMap::from([
            // Not note paths: the pairing rate-limit key, DNS-SD TXT records, the hosting
            // config keyed by ROOST path, the confirmed-peer id sets.
            ("src/sync/crypto/pairing.rs", 1),
            // mdns.rs: the TXT record we build (2) and the native browser's TXT map that
            // `decode_lan_txt` reads (1, iOS native discovery, 2026-12-20). Keys are TXT field names.
            ("src/sync/discovery/mdns.rs", 3),
            // native.rs: bounded DNS-SD TXT maps (field name -> value, I03). Not note paths.
            ("src/sync/discovery/native.rs", 4),
            ("src/commands/sync.rs", 2),
            ("src/commands/sync_endpoint.rs", 6),
            // Keyed by the CANONICAL note identity (rule 4 pins that each folds its key).
            ("src/sync/engine/disk_seen.rs", 2),
            ("src/sync/engine/note_locks.rs", 1),
            ("src/sync/store/delete_intent_store.rs", 5),
            ("src/sync/store/pending_trash_store.rs", 2),
            // The open set (canonical) and, while a log is replayed, the raw open names
            // (`RawReplay`, folded oldest-first by `fold`).
            ("src/sync/store/render_journal.rs", 3),
            // The warned identities (canonical) a SAF session reports through the once-per-
            // collision gate (`unreported_name_collisions`).
            ("src/sync/engine/relay.rs", 1),
            // note_name.rs: the scan-time identity grouping, exact-path map (GE-1), and warned identities.
            ("src/sync/engine/note_name.rs", 7),
            // render_backoff.rs: per-note retry backoff keyed by canonical note identity (GE-3; field + lock fn).
            ("src/sync/engine/render_backoff.rs", 2),
            // Attachment refs, canonical via `parse_attachment_refs` (the note twin).
            ("src/sync/engine/peer.rs", 3),
            // The disk walk, compared as canonical identities against `DiskSeen`.
            ("src/sync/engine/removal_guard.rs", 1),
            // The disk listing (rel -> abs): EXACT on-disk names on purpose.
            ("src/sync/engine/watcher.rs", 1),
        ]),
        "A String-keyed map/set on the sync surface must be keyed by the canonical note \
         identity (fold the key through `canonical_note_str`, and add the file to the \
         rule-4 list below) or hold something that is not a note path. Classify it.",
    );
    // 3b. Tuple-keyed and NotePath-keyed collections.
    run_ratchet(
        "F3 tuple- and NotePath-keyed collections",
        &[
            "HashMap<(",
            "BTreeMap<(",
            "HashSet<(",
            "BTreeSet<(",
            "DashMap<(",
            "HashMap<NotePath",
            "BTreeMap<NotePath",
            "HashSet<NotePath",
            "BTreeSet<NotePath",
            "DashMap<NotePath",
        ],
        &BTreeMap::from([
            // Change hashes `(actor bytes, seq)`: not note paths.
            ("src/sync/crdt/mod.rs", 1),
            // The outbox's `(DeviceId, NotePath)` key: its note is folded on entry
            // (`into_canonical()` here, `canonical_note_str` in outbox_store).
            ("src/sync/engine/outbox.rs", 2),
            // Typed `NotePath` sets and maps of a session: every NotePath in a session came from the
            // wire decoder (canonical), `DocStore` (canonical) or a caller that folded it.
            ("src/sync/engine/peer.rs", 10),
            ("src/sync/engine/session_io.rs", 5),
            ("src/sync/protocol/sync.rs", 1),
            // GE-3: the notes still journalled this pass (canonical keys from `render_pending_all`).
            ("src/sync/engine/fanout.rs", 1),
            // GE-3: `retain_only`'s argument set (canonical keys).
            ("src/sync/engine/render_backoff.rs", 1),
        ]),
        "A map or set keyed by a tuple that holds a note path, or by a `NotePath`, is a note-keyed \
         structure: fold the note through `canonical_note_str` / `into_canonical()` when it is \
         inserted AND looked up, add its file to the rule-4 list, and classify it here.",
    );

    // 4. Every note-keyed structure folds its key.
    for (file, needle) in [
        ("src/sync/engine/note_locks.rs", "canonical_note_str"),
        ("src/sync/engine/disk_seen.rs", "canonical_note_str"),
        ("src/sync/engine/render_backoff.rs", "canonical_note_str"),
        ("src/sync/engine/outbox.rs", "into_canonical()"),
        ("src/sync/engine/session_io.rs", "into_canonical"),
        ("src/sync/protocol/sync.rs", "into_canonical()"),
        ("src/sync/store/render_journal.rs", "canonical_note_str"),
        ("src/sync/store/outbox_store.rs", "canonical_note_str"),
        (
            "src/sync/store/pending_trash_store.rs",
            "canonical_note_str",
        ),
        (
            "src/sync/store/delete_intent_store.rs",
            "canonical_note_str",
        ),
        ("src/sync/store/doc_store.rs", "is_canonical()"),
        ("src/sync/store/doc_store.rs", "NotePath::canonical("),
        ("src/commands/files.rs", "canonical_note_str"),
        ("src/sync/engine/peer.rs", "AliasFs::borrowed"),
    ] {
        let lines = production_lines_of(file);
        assert!(
            lines.iter().any(|l| l.contains(needle)),
            "F3: `{file}` no longer calls `{needle}`: its note-keyed state would be keyed by the \
             raw spelling again (two files that differ only in Unicode form would take two \
             locks / two entries over one shared history)."
        );
    }

    // 5. Disk access through the alias-aware handle only.
    run_ratchet(
        "F3 raw roost backend handle",
        &["roost_fs.as_ref()", "roost_fs.as_deref()"],
        &BTreeMap::from([
            // Every line here hands the raw handle to `resolve_fs(..)` or to a helper that
            // resolves it (checked just below): the engine's `inner.roost_fs` / a session's
            // `ctx.roost_fs`.
            ("src/sync/engine/delete_intents.rs", 2), // round D F1: `read_note_on_disk`
            ("src/sync/engine/fanout.rs", 6),
            ("src/sync/engine/note_name.rs", 2),
            ("src/sync/engine/peer.rs", 13), // +2 round D F2: `deleted_by_user_pending`
            ("src/sync/engine/queue_ops.rs", 5), // +1 round D F2: `deleted_by_user_pending`
            ("src/sync/engine/removal_guard.rs", 1),
            ("src/sync/engine/scan.rs", 5),
        ]),
        "Reach the roost through `peer::resolve_fs(..)` (the alias-aware handle that maps a \
         canonical key to the exact on-disk spelling). A raw `roost_fs.as_deref()` addresses \
         files by the key only, which misses a differently spelled file and can create a twin; \
         pass it only to `resolve_fs` or to a helper that does, and baseline it here.",
    );
    // ...and the helpers that receive the raw handle do resolve it.
    let peer = production_lines_of("src/sync/engine/peer.rs");
    for helper in [
        "read_note_on_disk",
        "render_received",
        "trash_in_roost",
        "write_conflict_bytes",
    ] {
        assert!(
            fn_body(&peer, helper)
                .iter()
                .any(|l| l.contains("resolve_fs(")),
            "F3: `{helper}` takes the raw roost handle and no longer resolves it through \
             `resolve_fs(..)`: it would address files by the canonical key only"
        );
    }
    assert!(
        fn_body(&peer, "keep_replaced_bytes")
            .iter()
            .any(|l| l.contains("write_conflict_bytes(")),
        "F3: `keep_replaced_bytes` must pass the raw handle to `write_conflict_bytes`"
    );
    assert!(
        fn_body(&peer, "deleted_by_user_pending")
            .iter()
            .any(|l| l.contains("read_note_on_disk(")),
        "F3: `deleted_by_user_pending` must pass the raw handle to `read_note_on_disk`"
    );
}

/// Audit round A (2026-12-13), finding 2: a user's delete moves the file away
/// BEFORE its tombstone is committed. In that gap a renderer that creates the
/// "missing" note file undoes the delete with no event. The class is every code
/// path that can CREATE a note file in the roost from the DocStore: all of them
/// consult the engine's open delete intents (`DeleteIntents::contains`, keyed by
/// the canonical note) at the creator itself, under the note lock the tombstone
/// commit also takes.
///
/// Two checks, both textual (production lines of `src/sync/engine` only):
/// 1. the engine's note-file writers are pinned per file. A new one fails until
///    someone shows it refuses to create a note whose delete is pending, then
///    baselines it here;
/// 2. the creators that render a doc (every `render_received` call and
///    `write_recovered_inner`) visibly pass / read the intents.
///
/// Limits: text, not control flow. The behaviour is proven by the `ga_*` tests
/// (`peer::tests`, `queue_ops::tests`, `engine::tests`).
#[test]
fn ga_every_note_file_creator_consults_the_delete_intents() {
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src/sync/engine"), &mut files);
    check_ratchet(
        "GA note-file writer (create / write_atomic / write_atomic_if_unchanged)",
        &files,
        &[".create(", ".write_atomic(", ".write_atomic_if_unchanged("],
        &BTreeMap::from([
            // `AliasFs`: the three trait methods that forward to the real backend.
            ("src/sync/engine/note_name.rs", 3),
            // The blob write (attachments, not notes), the conflict-copy write (a
            // `.conflict-` path, never the note's own) and `render_received`'s
            // checked write (guarded by the intent check just above it).
            ("src/sync/engine/peer.rs", 3),
            // `write_recovered_inner`: create-only guarded by the intent check;
            // the overwrite is `restore_note`'s explicit undo.
            ("src/sync/engine/scan.rs", 2),
        ]),
        "A new writer of note files in the sync engine must refuse to create a note whose user \
         delete is still pending (`DeleteIntents::contains`), exactly like \
         `peer::render_received` and `scan.rs::write_recovered_inner`: the file is missing \
         because the user deleted it, not because it needs restoring.",
    );

    // 2a. Every `render_received(` call passes the engine's intents.
    let mut call_sites = 0;
    for file in [
        "src/sync/engine/peer.rs",
        "src/sync/engine/fanout.rs",
        "src/sync/engine/queue_ops.rs",
    ] {
        let lines = production_lines_of(file);
        for (i, line) in lines.iter().enumerate() {
            if !line.contains("render_received(") || line.contains("fn render_received(") {
                continue;
            }
            call_sites += 1;
            // The call's argument lines: up to and including the `.await`.
            let mut passes_intents = false;
            for l in lines[i..].iter().take(14) {
                passes_intents |= l.contains("delete_intents");
                if l.contains(".await") {
                    break;
                }
            }
            assert!(
                passes_intents,
                "GA: a `render_received(` call in `{file}` does not pass the delete intents. A \
                 renderer without them recreates a note the user just deleted (the intent is the \
                 only record of the delete until its tombstone commits)."
            );
        }
    }
    assert_eq!(
        call_sites, 4,
        "GA: expected exactly 4 production `render_received(` call sites (live reconcile, the \
         local-save render, the journal replay, the queue adopt); found {call_sites}. A new one \
         must pass the delete intents; update this count with it."
    );

    // 2b. The recovery writer reads them.
    let scan = production_lines_of("src/sync/engine/scan.rs");
    let start = scan
        .iter()
        .position(|l| l.contains("async fn write_recovered_inner("))
        .expect("write_recovered_inner not found");
    let end = (start + 1..scan.len())
        .find(|&j| scan[j].starts_with("    }"))
        .unwrap_or(scan.len() - 1);
    assert!(
        scan[start..=end]
            .iter()
            .any(|l| l.contains("delete_intents.contains(")),
        "GA: `write_recovered_inner` no longer checks the delete intents before creating a note \
         file: a missing file the user deleted would be restored by recovery."
    );
}

/// Audit round D, F6: `Path::exists()` maps every I/O error (EACCES, EIO,
/// flaky disk) to `false` ("absent"). In the sync stores that turned an
/// unreadable probe into "this device never held the note" (settling a delete
/// intent with no tombstone, seeding a fresh doc over a stored one, closing a
/// render-journal entry), "no outbox" (dropping intents & revisions), "no
/// peer registry" (wiping pairings), or "no identity" (regenerating keypair).
///
/// 1. `DocStore::exists` stays `#[cfg(test)]` (production uses `try_exists`).
/// 2. Production lines of `src/sync/store/*.rs` and `src/sync/identity.rs`
///    contain ZERO `.exists()` calls.
#[test]
fn gd_doc_store_exists_is_never_read_as_a_decision() {
    let doc_store = production_lines_of("src/sync/store/doc_store.rs");
    assert!(
        !doc_store.iter().any(|l| l.contains("pub fn exists(")),
        "GD-F6: `DocStore::exists` must stay `#[cfg(test)]`; production code must call `try_exists` \
         and decide explicitly what an unknown probe means"
    );
    assert!(
        doc_store.iter().any(|l| l.contains("pub fn try_exists(")),
        "GD-F6: `DocStore::try_exists` is missing"
    );

    let root = manifest_dir();
    let mut store_files = Vec::new();
    collect_rs_files(&root.join("src/sync/store"), &mut store_files);
    store_files.push(root.join("src/sync/identity.rs"));
    check_ratchet(
        "GD-F6 Path::exists() in sync stores/identity",
        &store_files,
        &[".exists()"],
        &BTreeMap::new(),
        "Use `Path::try_exists()` instead of `Path::exists()` in sync persistence stores and \
         identity loading: `exists()` silently turns I/O errors into `false` (absent).",
    );
}

/// H1: one owner for the LAN advert. The engine's publish loop
/// (`sync/discovery/publish.rs`) drives `LanPublisher`; the ONLY production
/// caller of `Discovery::announce` is `MdnsPublisher` in
/// `sync/discovery/publish.rs`. A second announce site (the old TCP-gated announce plus
/// re-announce task) is what left a restarted pair undiscoverable, because the
/// announce was never reached while the legacy TCP listener was disabled.
#[test]
fn h1_lan_announce_has_a_single_owner() {
    let root = manifest_dir().join("src");
    let mut files = Vec::new();
    collect_rs_files(&root, &mut files);
    let mut hits = Vec::new();
    for f in files {
        let rel = rel_key(&f);
        if rel == "src/sync/discovery/mdns.rs" {
            continue; // definition + its own tests
        }
        let text = std::fs::read_to_string(&f).unwrap();
        // Whitespace-stripped so a call split across lines is still seen.
        let flat: String = production_code_lines(&text)
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        for _ in flat.matches("discovery.announce(") {
            hits.push(rel.clone());
        }
        for _ in flat.matches("spawn_reannounce_task") {
            hits.push(rel.clone());
        }
    }
    assert_eq!(
        hits,
        vec!["src/sync/discovery/publish.rs".to_string()],
        "`Discovery::announce` must be called from exactly one place (MdnsPublisher)"
    );
    assert!(
        std::fs::read_to_string(root.join("sync/discovery/publish.rs"))
            .unwrap()
            .contains("impl LanPublisher for MdnsPublisher"),
        "the single announce site must be the LanPublisher implementation"
    );
}

// ── Security review 2026-12-20 (LAN discovery / cold restart) ──────────────
//
// Textual guards, same limits as above: they see source text, not behaviour.
// The behaviour is proven by the `review*` / `cold_restart_*` lib tests in
// `sync/engine/cold_restart_tests.rs` and the `diagnostics::tests` module.

/// Review #1 (High). `Instant::now() - DURATION` PANICS while the process is
/// younger than `DURATION` on Windows, where `Instant` is clocked from boot —
/// and release builds abort on it (`panic = "abort"`). The first H3 cut did
/// exactly that in `hint_notify`, so a paired desktop that autostarts at
/// login crashed for two minutes after every boot: the very case the change
/// existed to fix. Linux test hosts never saw it.
///
/// Sync code moves an `Instant` backwards only with `checked_sub` /
/// `saturating_sub`, or does not stamp one at all (`Option<Instant>`). The
/// needle is whitespace-stripped, so a subtraction split over lines is seen;
/// one on an `Instant` held in a variable is not — review those by hand.
#[test]
fn review1_no_instant_subtraction_on_the_sync_surface() {
    let root = manifest_dir();
    let mut files = Vec::new();
    collect_rs_files(&root.join("src/sync"), &mut files);
    for rel in SYNC_COMMAND_FILES {
        files.push(root.join(rel));
    }
    let mut hits = Vec::new();
    for f in files {
        let text = fs::read_to_string(&f).unwrap();
        let flat: String = production_code_lines(&text)
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if flat.contains("Instant::now()-") {
            hits.push(rel_key(&f));
        }
    }
    assert!(
        hits.is_empty(),
        "`Instant::now() - …` aborts a release build on Windows for the first \
         `…` of every boot (found in {hits:?}). Use `Option<Instant>`, `checked_sub` \
         or `saturating_sub`. Test: `review1_a_wake_only_entry_is_never_a_hint`."
    );
}

/// Review #2 (High). The automatic mDNS record reaches every device on every
/// network the user joins, café Wi-Fi included. It is an ALLOWLIST: the four
/// keys a paired peer needs to dial us, and no fifth — least of all a display
/// name or a roost name. The first H3 cut handed both to the record while
/// `publish.rs` promised it carried neither.
#[test]
fn review2_lan_advert_txt_record_is_an_allowlist_without_names() {
    let lines = production_lines_of("src/sync/discovery/mdns.rs");
    let body = fn_body(&lines, "build_txt_properties");
    let mut keys = Vec::new();
    for line in &body {
        let mut rest = line.as_str();
        while let Some(at) = rest.find("insert(") {
            let after = &rest[at + "insert(".len()..];
            keys.push(after.split(',').next().unwrap_or("").trim().to_string());
            rest = after;
        }
    }
    keys.sort();
    let mut expected = vec![
        "\"device_id\".into()",
        "\"node_id\".into()",
        "\"port\".into()",
        "TXT_IROH_ADDRS_KEY.into()",
    ];
    expected.sort();
    assert_eq!(
        keys, expected,
        "a key was added to or removed from the automatic LAN advert — that is a \
         privacy decision, not a refactor"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("const TXT_IROH_ADDRS_KEY: &str = \"iroh_addrs\";")),
        "the one non-literal key must stay `iroh_addrs`"
    );
    let text = body.concat();
    for banned in ["display_name", "roost_name"] {
        assert!(
            !text.contains(banned),
            "`{banned}` must never be broadcast: it names a person / a notebook"
        );
    }
    // And the only producer hands the publisher none.
    let publisher = fn_body(
        &production_lines_of("src/commands/sync.rs"),
        "sync_init_inner",
    )
    .concat();
    assert!(
        !publisher.contains("display_name: engine_for_discovery"),
        "DiscoveryPublisher must not be given the device name"
    );
    assert!(
        production_lines_of("src/sync/engine/lan_hint.rs")
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .contains("ifengine.has_paired_peers().await"),
        "the publish loop must be gated on this roost having a paired peer. \
         Test: `review2_no_publish_without_a_paired_peer`."
    );
}

/// Review #6 (Low). The engine owns the LAN publish loop and `stop()` aborts
/// it. Discovery therefore shuts down AFTER the engine, everywhere both are
/// torn down — the other order left a window in which the still-live loop
/// re-registered the advert after `unannounce()` had removed it. And a
/// superseded engine's discovery is shut down before the new daemon binds,
/// instead of being silently overwritten (it used to leak, and went on
/// answering for the old roost under the same service name).
#[test]
fn review6_discovery_shuts_down_after_the_engine() {
    let lines = production_lines_of("src/commands/sync.rs");
    for name in ["sync_stop", "sync_shutdown_without_disabling_init_locked"] {
        let body = fn_body(&lines, name).concat();
        let stop = body
            .find("engine.stop().await")
            .unwrap_or_else(|| panic!("{name}: engine stop not found"));
        let shut = body
            .find("discovery.shutdown().await")
            .unwrap_or_else(|| panic!("{name}: discovery shutdown not found"));
        assert!(
            stop < shut,
            "{name}: the engine (owner of the LAN publish loop) must stop BEFORE discovery shuts down"
        );
    }
    let init = fn_body(&lines, "sync_init_inner").concat();
    let positions = (
        init.find("old.stop().await")
            .expect("superseded engine stop"),
        init.find("old.shutdown().await")
            .expect("superseded discovery shutdown"),
        init.find("start_lan_discovery()")
            .expect("new discovery start"),
    );
    assert!(
        positions.0 < positions.1 && positions.1 < positions.2,
        "a superseded engine goes first, then ITS discovery, and only then may the new daemon start"
    );
    assert!(
        !init.contains("*state.discovery.lock().await = Some(discovery)"),
        "never overwrite an installed Discovery without shutting it down first"
    );
}

/// D10 (2026-12-21): a paired device's display name is personal text ("Alex's
/// iPhone"). Sync diagnostics identify a peer only by its short `DeviceId`
/// (`Display` = 8 hex chars + "…"). No production sync line may hand a name
/// field to a log macro as a `%`/`?` field or a format argument. User-facing
/// names (status structs, UI events, the peer store) are untouched: they never
/// go through a log macro.
#[test]
fn d10_sync_logging_never_carries_device_names() {
    const NAMES: [&str; 5] = [
        "display_name",
        "peer_name",
        "device_name",
        "own_display_name",
        "peer_display_name",
    ];
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src/sync"), &mut files);
    for f in SYNC_COMMAND_FILES {
        files.push(manifest_dir().join(f));
    }
    let mut hits = Vec::new();
    for path in &files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let lines = production_code_lines(&text);
        // Walk log-macro spans (call start to the line ending in `);`).
        let mut in_macro = false;
        for line in &lines {
            let starts = ["trace!(", "debug!(", "info!(", "warn!(", "error!("]
                .iter()
                .any(|m| line.contains(m));
            if starts {
                in_macro = true;
            }
            if in_macro {
                let names_a_field = NAMES.iter().any(|n| {
                    line.contains(&format!("%{n}"))
                        || line.contains(&format!("?{n}"))
                        || line.contains(&format!("%ctx.{n}"))
                        || line.contains(&format!(".{n}"))
                        || line.contains(&format!("= {n}"))
                        || line.contains(&format!("{{{n}}}"))
                        || line.trim_start().starts_with(&format!("{n},"))
                });
                if names_a_field {
                    hits.push(format!("{}: {}", rel_key(path), line.trim()));
                }
            }
            if line.trim_end().ends_with(';') {
                in_macro = false;
            }
        }
    }
    assert!(
        hits.is_empty(),
        "sync log macros must identify peers by DeviceId, never by display name:\n{}",
        hits.join("\n")
    );
}

/// The arguments of the call whose `(` is at `open`, split at top-level
/// commas. Each argument is its text and the code inside it: the text without
/// string literals and comments, but with every `${…}` of a template.
fn ts_call_args(text: &str, open: usize) -> Vec<(String, String)> {
    #[derive(PartialEq)]
    enum In {
        Code,
        Str(char),
        Template,
    }
    let mut args = vec![(String::new(), String::new())];
    // One entry per open bracket; `true` for the `{` of a `${`.
    let mut brackets: Vec<bool> = Vec::new();
    let mut state = In::Code;
    let mut chars = text[open..].chars().peekable();
    while let Some(c) = chars.next() {
        let arg = args.last_mut().expect("an argument");
        match state {
            In::Str(quote) => {
                arg.0.push(c);
                if c == '\\' {
                    arg.0.extend(chars.next());
                } else if c == quote {
                    state = In::Code;
                }
            }
            In::Template => {
                arg.0.push(c);
                if c == '\\' {
                    arg.0.extend(chars.next());
                } else if c == '`' {
                    state = In::Code;
                } else if c == '$' && chars.peek() == Some(&'{') {
                    arg.0.extend(chars.next());
                    arg.1.push(' ');
                    brackets.push(true);
                    state = In::Code;
                }
            }
            In::Code => {
                if c == '/' && chars.peek() == Some(&'/') {
                    for d in chars.by_ref() {
                        if d == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                match c {
                    '"' | '\'' => state = In::Str(c),
                    '`' => state = In::Template,
                    '(' | '[' | '{' => {
                        brackets.push(false);
                        if brackets.len() == 1 {
                            continue;
                        }
                    }
                    ')' | ']' | '}' => {
                        if brackets.pop() == Some(true) {
                            arg.0.push(c);
                            arg.1.push(' ');
                            state = In::Template;
                            continue;
                        }
                        if brackets.is_empty() {
                            break;
                        }
                    }
                    ',' if brackets.len() == 1 => {
                        args.push((String::new(), String::new()));
                        continue;
                    }
                    _ => {}
                }
                arg.0.push(c);
                if !matches!(state, In::Str(_) | In::Template) {
                    arg.1.push(c);
                }
            }
        }
    }
    args.retain(|(text, _)| !text.trim().is_empty());
    args
}

/// Every `.ts` / `.tsx` file under `dir`, except the generated bindings.
fn ts_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read a frontend source directory") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            ts_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "ts" || e == "tsx")
            && !path.ends_with("lib/bindings.ts")
        {
            out.push(path);
        }
    }
}

fn identifiers(code: &str) -> impl Iterator<Item = String> + '_ {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
}

/// What makes one `log.<level>(scope, message, details)` call unsafe, if
/// anything does. The default report masks a value only when it can tell what
/// it is: a recognised key of a structured detail, never a bare value and
/// never words inside the message.
fn private_log_argument(args: &[(String, String)]) -> Option<&'static str> {
    const NAME_FIELDS: [&str; 10] = [
        "display_name",
        "displayName",
        "device_name",
        "deviceName",
        "peer_name",
        "peerName",
        "roost_name",
        "roostName",
        "vault_name",
        "vaultName",
    ];
    /// Identifiers that hold a note's path, title or caption.
    const PRIVATE_WORDS: [&str; 29] = [
        "p",
        "path",
        "relpath",
        "rel_path",
        "abs",
        "abspath",
        "abs_path",
        "probepath",
        "display",
        "name",
        "title",
        "label",
        "loglabel",
        "notepath",
        "note_path",
        "filename",
        "file_name",
        "oldpath",
        "newpath",
        "oldname",
        "newname",
        "file",
        "folder",
        "dir",
        "id",
        "noteid",
        "note_id",
        "docid",
        "doc_id",
    ];
    let private = |code: &str| identifiers(code).any(|w| PRIVATE_WORDS.contains(&w.as_str()));
    if args
        .iter()
        .any(|(_, code)| NAME_FIELDS.iter().any(|f| code.contains(f)))
    {
        return Some("a device or roost name");
    }
    if let Some((_, message)) = args.get(1) {
        // `props.label` is a pane's fixed name ("Editor"), not user text.
        let message = message.replace("props.label", "");
        if private(&message) {
            return Some("a note path, title or caption in the message");
        }
        if message.contains("device_id") && !message.contains("shortDeviceId(") {
            return Some("a full device id in the message");
        }
    }
    if let Some((details, code)) = args.get(2) {
        let details = details.trim();
        let bare = !details.starts_with('{')
            && details
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '?' | '!'));
        if bare && private(details.rsplit('.').next().unwrap_or(details)) {
            return Some("a private value as bare details (give it a `path` or `title` key)");
        }
        // `name` and `label` are not keys the redactor recognises.
        let unrecognised = code.split([',', '{', '}']).any(|entry| {
            let key = entry.split(':').next().unwrap_or("").trim();
            matches!(key, "name" | "label" | "display" | "p")
        });
        if details.starts_with('{') && unrecognised {
            return Some("a private value under a key the redactor does not recognise");
        }
    }
    None
}

/// I07 / I09: the frontend half of D10. A renderer log line reaches the bug
/// report from the frontend ring, and a device's display name, a note's path,
/// title or caption is personal text. No `log.*` call anywhere in `src/` may
/// put one in its message. A peer is named by its short DeviceId; a path or a
/// title goes into structured details under a key the redactor recognises
/// (`path`, `title`), which the default report masks whole.
#[test]
fn d10_frontend_log_calls_never_carry_names_or_paths() {
    const CALLS: [&str; 4] = ["log.debug(", "log.info(", "log.warn(", "log.error("];
    let src = manifest_dir().join("../src");
    let mut files = Vec::new();
    ts_sources(&src, &mut files);
    let mut calls = 0;
    let mut hits = Vec::new();
    for path in &files {
        let text = fs::read_to_string(path).expect("read a frontend source");
        for call in CALLS {
            for (at, _) in text.match_indices(call) {
                let line_start = text[..at].rfind('\n').map_or(0, |n| n + 1);
                let before = text[line_start..at].trim_start();
                if before.starts_with("//") || before.starts_with('*') {
                    continue;
                }
                calls += 1;
                let args = ts_call_args(&text, at + call.len() - 1);
                if let Some(why) = private_log_argument(&args) {
                    let line = text[..at].matches('\n').count() + 1;
                    let file = path.strip_prefix(&src).unwrap_or(path);
                    hits.push(format!("src/{}:{line}: {why}", file.display()));
                }
            }
        }
    }
    assert!(calls > 80, "only {calls} frontend log calls found");
    hits.sort();
    assert!(
        hits.is_empty(),
        "a frontend log call must not carry a device name or a note path/title:\n{}",
        hits.join("\n")
    );
}

#[test]
fn d10_frontend_scanner_sees_what_it_claims_to() {
    let flagged = |call: &str| {
        let args = ts_call_args(call, call.find('(').expect("a call"));
        private_log_argument(&args).is_some()
    };
    for bad in [
        r#"log.warn("a", `failed for ${p}`, err)"#,
        r#"log.warn("a", `failed for ${display}, again`)"#,
        r#"log.warn("a", "failed for " + note.path)"#,
        r#"log.warn("a", `x ${fn({ q: 1 })} ${logLabel()}`)"#,
        r#"log.warn("a", "failed", entry.path)"#,
        r#"log.warn("a", "failed", { name, e })"#,
        r#"log.warn("a", "failed", { label: logLabel(), e })"#,
        r#"log.warn("a", `unpair ${peer.device_id} failed`)"#,
        r#"log.warn("a", "peer", { who: peer.display_name })"#,
        "log.warn(\n  \"a\",\n  // why, (maybe)\n  `gone ${probePath}`,\n)",
        r#"log.warn("a", `open ${file} failed`)"#,
        r#"log.warn("a", `bad ${oldName} in ${folder}`)"#,
        r#"log.warn("a", "failed", note.id)"#,
    ] {
        assert!(flagged(bad), "not flagged: {bad}");
    }
    for good in [
        r#"log.warn("a", "failed", { path: p, e: err })"#,
        r#"log.warn("a", "the path, name and title, {p}", err)"#,
        r#"log.warn("a", `unpair ${shortDeviceId(peer.device_id)} failed`, e)"#,
        r#"log.warn("a", `merged ${added.length} roost(s)`)"#,
        r#"log.warn("pane", `${props.label} pane crashed`, err)"#,
        r#"log.warn("a", "failed", { title: logLabel(), e })"#,
    ] {
        assert!(!flagged(good), "flagged: {good}");
    }
}

//! Guards the app-lifecycle → sync wiring (2026-12-14).
//!
//! `RunEvent::Resumed` is tao's `StartCause::Poll`, which the runtime never lets
//! happen after startup — it is not "the app came back". The real signals are
//! the mobile `WindowEvent::Resumed` / `Suspended` and, on macOS, the
//! `NSWorkspaceDidWakeNotification` observer. These textual checks keep them
//! wired to ONE coalesced reconnect, and keep a second engine, poller or
//! reconnect timer from creeping into the lifecycle module. Pure file reads.

#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Source with `//` comments removed, so prose cannot satisfy or trip a check.
fn code(src: &str) -> String {
    src.lines()
        .map(support::strip_line_comment)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_real_lifecycle_events_are_handled_and_coalesced() {
    let lib = code(&read("src/lib.rs"));
    for needle in [
        "tauri::WindowEvent::Resumed",
        "tauri::WindowEvent::Suspended",
        "lifecycle::begin_suspend_grace",
        "lifecycle::observe_system_wake",
        "lifecycle::Wake::System",
        "lifecycle::Wake::Foreground",
    ] {
        assert!(
            lib.contains(needle),
            "src/lib.rs must wire `{needle}` (see src/lifecycle.rs for why)"
        );
    }
    // The mobile-only variants must stay behind cfg(mobile): they do not exist
    // on desktop, so an ungated arm breaks the desktop build.
    for variant in ["WindowEvent::Resumed", "WindowEvent::Suspended"] {
        let mut seen = 0;
        for (at, _) in lib.match_indices(variant) {
            seen += 1;
            assert!(
                lib[..at]
                    .rsplit('\n')
                    .take(8)
                    .any(|l| l.contains("cfg(mobile)")),
                "`{variant}` (occurrence {seen}) must sit behind #[cfg(mobile)]"
            );
        }
        assert!(seen >= 1, "`{variant}` must be handled");
    }
    // The old handler called the engine directly while holding its lock. Every
    // trigger goes through lifecycle::request_reconnect now.
    assert!(
        !lib.contains("force_reconnect_all"),
        "src/lib.rs must not call force_reconnect_all itself; use lifecycle::request_reconnect"
    );
}

#[test]
fn lifecycle_adds_no_second_poller_timer_or_untracked_task() {
    let src = code(&read("src/lifecycle.rs"));
    // Strip the test module: tests may spawn and sleep.
    let production = src.split("#[cfg(test)]").next().unwrap();
    for banned in [
        "interval(",
        "tokio::spawn",
        "async_runtime::spawn",
        "std::thread::spawn",
        "loop {",
    ] {
        assert!(
            !production.contains(banned),
            "src/lifecycle.rs must stay event-driven; found `{banned}`"
        );
    }
    // Spawning is allowed only on the background runtime handle, only for the
    // two one-shot jobs (reconnect, suspension grace).
    assert_eq!(
        production.matches(".spawn(").count(),
        2,
        "lifecycle may spawn exactly two one-shot jobs on the background runtime"
    );
}

#[test]
fn the_suspension_grace_ends_its_task_through_the_once_only_guards() {
    let src = code(&read("src/lifecycle.rs"));
    let production = src.split("#[cfg(test)]").next().unwrap();
    assert_eq!(
        production.matches(".endBackgroundTask(").count(),
        1,
        "the UIKit end may be called from exactly one place (`end_task`)"
    );
    // Two once-only stages: any-thread request, and the main-thread UIKit end
    // that the expiration handler also calls directly.
    assert_eq!(production.matches("GraceEnd::new(").count(), 2);
    // Only the main-thread stage reaches `end_task` (plus the early-expiry path
    // right after the id is stored).
    assert_eq!(
        production.matches("end_task(").count(),
        3,
        "def + stage 2 + early expiry"
    );
}

/// Audit 2026-12-14 (F4): `state.engine` is taken by every save and sync IPC, so
/// holding it across `force_reconnect_all` (a queue pull over the network) stalled
/// them for as long as a slow queue server took. Both callers clone the engine
/// and let go; that is only safe because the pull is a tracked task.
#[test]
fn reconnect_callers_release_the_engine_mutex_before_network_work() {
    let squash = |s: &str| -> String { s.split_whitespace().collect() };

    let life = code(&read("src/lifecycle.rs"));
    let life = squash(life.split("#[cfg(test)]").next().unwrap());
    assert!(
        life.contains(".engine.lock().await.clone()"),
        "lifecycle must clone the engine out of the mutex"
    );
    assert!(
        !life.contains("letguard=") && !life.contains("guard.as_ref()"),
        "lifecycle must not keep a mutex guard alive across the reconnect"
    );

    let sync = code(&read("src/commands/sync.rs"));
    let at = sync
        .find("pub async fn sync_reconnect_all")
        .expect("sync_reconnect_all");
    let body = squash(&sync[at..sync[at..].find("\n}\n").map(|e| at + e).unwrap()]);
    assert!(
        body.contains(".engine.lock().await.clone()") && !body.contains("letguard"),
        "sync_reconnect_all must clone the engine and release the mutex"
    );

    // The pull stays a tracked, stop-cancelled task.
    let q = code(&read("src/sync/engine/dial.rs"));
    assert!(
        squash(&q).contains("self.queue_pull_now().await"),
        "force_reconnect_all must pull the queue through the tracked `queue_pull_now`"
    );
}

/// The class behind audit F4/N2: a plain `try_queue_pull_all` is network work that
/// `stop()` cannot cancel, which forces its caller to hold `state.engine` across
/// it. IPC commands and the lifecycle module must use the tracked variants
/// (`queue_pull_tracked` / `queue_pull_now`).
#[test]
fn commands_and_lifecycle_never_call_the_untracked_queue_pull() {
    for rel in ["src/lifecycle.rs", "src/commands/sync.rs"] {
        let src = code(&read(rel));
        let production = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            !production.contains("try_queue_pull_all"),
            "{rel} must pull the queue through the tracked `queue_pull_tracked`/`queue_pull_now`"
        );
    }
}

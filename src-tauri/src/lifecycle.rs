//! App lifecycle → sync bridge: wake, foreground and iOS suspension.
//!
//! Three jobs, one rule — **no second engine, poller or reconnect timer**. Every
//! trigger here ends in the existing [`SyncEngine::force_reconnect_all`] (backoff
//! reset + one redial pass + an optional queue pull) or, for suspension, one
//! bounded pass over work the engine already tracks.
//!
//! # Why this module exists (evidence, 2026-12-14)
//!
//! `tauri::RunEvent::Resumed` is NOT "the app came back". In `tauri-runtime-wry`
//! it is emitted for `tao`'s `Event::NewEvents(StartCause::Poll)`, and the runtime
//! sets `ControlFlow::Wait` after every event, so `Poll` only happens before the
//! first event. The real signals are different:
//!
//! - **iOS foreground** — `RunEvent::WindowEvent { WindowEvent::Resumed }`
//!   (`applicationWillEnterForeground` / `sceneWillEnterForeground`), mobile only.
//! - **iOS leaving the foreground** — `WindowEvent::Suspended`
//!   (`applicationWillResignActive`).
//! - **macOS** — tao has no resume event at all. A Mac that sleeps while Corvux
//!   is unfocused gets no focus event on wake, so nothing nudges the sync links
//!   that idled out; only `NSWorkspaceDidWakeNotification` says so.
//!
//! The webview's own `visibilitychange` / `focus` (see `app/effects.ts`) still
//! covers a user returning to a visible window and goes straight to the
//! `sync_reconnect_all` command, which is NOT behind this module's coalescer (it
//! is also the manual "Reconnect" button, which must never be swallowed). The
//! worst case is therefore two reconnect passes for one return; dial dedup
//! (`connect_peer_via_iroh`) keeps that from producing a second connection, and
//! a second queue pull is idempotent. This module covers what the webview
//! cannot see.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tauri::{AppHandle, Manager};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

// ---------------------------------------------------------------------------
// Wake / foreground → reconnect
// ---------------------------------------------------------------------------

/// Why a reconnect is being asked for (for the log; the coalescer treats every
/// reason alike).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    /// The app came back to the foreground (iOS), or the event loop resumed.
    Foreground,
    /// The machine woke from sleep (macOS `NSWorkspaceDidWakeNotification`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    System,
}

/// Triggers closer together than this are one event: a wake is followed by a
/// focus regain, an iOS foreground by the webview's own focus, and so on.
pub(crate) const COALESCE_WINDOW: Duration = Duration::from_secs(3);

/// Collapses bursts of lifecycle triggers into one reconnect.
///
/// Leading-edge: the first trigger runs at once, the rest inside the window are
/// dropped. That is enough because the reconnect resets every peer's backoff, so
/// the supervisor's own ticks keep retrying if the network is not up yet.
///
/// Timed with the WALL clock on purpose. Rust's `Instant` stops while an Apple
/// device sleeps, so "open the app, lock the phone, unlock it hours later" (or a
/// lid-close just after a trigger) would look under 3 s old and the real wake
/// would be dropped. `SystemTime` keeps counting through sleep. A clock that
/// steps backwards makes `duration_since` fail, which counts as "not recent":
/// the worst outcome is one extra reconnect, never a lost one.
#[derive(Default)]
pub(crate) struct Coalescer {
    last: Option<SystemTime>,
}

impl Coalescer {
    pub(crate) fn admit(&mut self, now: SystemTime) -> bool {
        let recent = self
            .last
            .and_then(|last| now.duration_since(last).ok())
            .is_some_and(|age| age < COALESCE_WINDOW);
        if !recent {
            self.last = Some(now);
        }
        !recent
    }
}

static GATE: Mutex<Option<Coalescer>> = Mutex::new(None);

fn admit_now() -> bool {
    let mut gate = GATE.lock().unwrap_or_else(PoisonError::into_inner);
    gate.get_or_insert_with(Coalescer::default)
        .admit(SystemTime::now())
}

/// Does the installed engine serve the roost that is open right now?
///
/// A wake that lands in the middle of a roost switch must not redial the roost
/// being left: the switch tears that engine down and the new roost's own init
/// connects. `None` = no roost open (closed, or a failed switch).
pub(crate) fn engine_serves_open_roost(engine_roost: &str, open_roost: Option<&str>) -> bool {
    open_roost.is_some_and(|open| crate::commands::sync::same_sync_roost(engine_roost, open))
}

/// Ask for a reconnect of the open roost's sync engine. Cheap, never blocks the
/// caller (the event-loop thread), and safe to call from any trigger.
pub(crate) fn request_reconnect(app: &AppHandle, why: Wake) {
    let app = app.clone();
    // The event-loop callback has no tokio context on Windows release builds
    // (see `background_runtime`), and this module is called from it.
    crate::background_runtime::handle().spawn(async move {
        reconnect_open_roost(&app, why).await;
    });
}

async fn reconnect_open_roost(app: &AppHandle, why: Wake) {
    let fs_state = app.state::<crate::commands::files::RoostFsState>();
    let sync_state = app.state::<crate::commands::sync::SyncEngineState>();
    // Read the open roost FIRST and let go of it: it must never nest with the
    // engine lock (lock order, `SyncEngineState::lifecycle`).
    let open = fs_state.current().await.map(|fs| fs.root_id());
    // Clone the engine out and release the mutex BEFORE the network work: every
    // save and sync IPC takes `state.engine`, so holding it across the queue
    // pull stalled them for as long as a slow queue server took (audit
    // 2026-12-14, F4). That is safe now because `force_reconnect_all`'s pull is
    // a tracked task (`queue_pull_now`): `stop()` cancels it, and dials already
    // refuse on a stopped engine.
    let engine = sync_state.engine.lock().await.clone();
    let Some(engine) = engine else {
        return;
    };
    if !engine_serves_open_roost(&engine.roost_path(), open.as_deref()) {
        debug!("lifecycle: skipped reconnect — the engine is not for the open roost");
        return;
    }
    // The coalescing window is spent only on a trigger that has something to
    // wake: a startup `Resumed` with no engine, or a wake in the middle of a
    // roost switch, must not swallow the real focus/foreground that follows.
    if !admit_now() {
        debug!(?why, "lifecycle: reconnect coalesced into an earlier one");
        return;
    }
    info!(?why, "lifecycle: waking sync links");
    engine.force_reconnect_all().await;
}

/// macOS: call `on_wake` every time the Mac wakes from sleep.
///
/// Registered once, for the life of the process (the observer token is leaked on
/// purpose). The callback runs on the thread that posts the notification, so it
/// must be quick and thread-safe.
#[cfg(target_os = "macos")]
pub(crate) fn observe_system_wake(on_wake: impl Fn() + Send + Sync + 'static) {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
    use objc2_foundation::NSNotification;

    // `NSWorkspaceDidWakeNotification` is posted on the WORKSPACE's notification
    // center, not `NSNotificationCenter.defaultCenter`.
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| on_wake());
    // SAFETY: the notification name is a framework constant; `queue: None` runs
    // the block on the posting thread, and the closure is `Send + Sync`, which
    // is what the API's "block must be sendable" requirement asks for.
    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidWakeNotification),
            None,
            None,
            &block,
        )
    };
    std::mem::forget(token);
}

// ---------------------------------------------------------------------------
// iOS: finish in-flight work before the OS freezes the process
// ---------------------------------------------------------------------------

/// Settle time after `WindowEvent::Suspended` before looking at the engine. The
/// webview's `visibilitychange → saveAllTabs()` (effects.ts) fires at the same
/// moment; holding the process alive this long lets that IPC reach the Rust save
/// path and finish its write. It is a delay, not a proof: nothing observes the
/// save completing.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
pub(crate) const GRACE_SETTLE: Duration = Duration::from_millis(1_500);

/// How long we work before ending the task ourselves. iOS grants roughly 30 s
/// and calls the expiration handler when it runs out; stopping earlier leaves
/// headroom and means a normal run never reaches the handler.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
pub(crate) const GRACE_BUDGET: Duration = Duration::from_secs(20);

/// Ends an OS background task **exactly once**, whichever of completion, expiry
/// and budget gets there first. A second `UIApplication.endBackgroundTask:` for
/// the same identifier is a UIKit error, and a task that is never ended gets the
/// app terminated when its time runs out.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
pub(crate) struct GraceEnd {
    ended: AtomicBool,
    end: Box<dyn Fn() + Send + Sync>,
}

#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
impl GraceEnd {
    pub(crate) fn new(end: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            ended: AtomicBool::new(false),
            end: Box::new(end),
        }
    }

    /// `true` if this call ended the task, `false` if it was already ended.
    pub(crate) fn end(&self) -> bool {
        if self.ended.swap(true, Ordering::AcqRel) {
            return false;
        }
        (self.end)();
        true
    }
}

/// How a grace period ended.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GraceOutcome {
    Completed,
    /// The OS said time is up (the expiration handler cancelled `expired`).
    Expired,
    /// Our own budget ran out first.
    OutOfBudget,
}

/// Run `work` until it completes, the OS expires the task, or `budget` passes —
/// then end the task once. The `work` FUTURE is dropped at that point; a tracked
/// engine task it started (`drain_outbox_now`) keeps running and is only
/// cancelled by `stop()`. That is safe: nothing `work` does is needed for
/// durability (the outbox, render journal and DocStore are on disk at every
/// step), and the next foreground retries whatever did not finish.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))] // used by the iOS grace; tested everywhere
pub(crate) async fn run_grace<W>(
    end: Arc<GraceEnd>,
    expired: CancellationToken,
    budget: Duration,
    work: W,
) -> GraceOutcome
where
    W: Future<Output = ()>,
{
    let outcome = tokio::select! {
        () = work => GraceOutcome::Completed,
        () = expired.cancelled() => GraceOutcome::Expired,
        () = tokio::time::sleep(budget) => GraceOutcome::OutOfBudget,
    };
    end.end();
    outcome
}

/// `WindowEvent::Suspended`: ask iOS for a short background task and use it to
/// let in-flight local commits finish and pending deliveries go out. No-op on
/// every platform but iOS (Android's `onPause` has no equivalent need: a
/// foreground-less Android process keeps running).
#[cfg(not(target_os = "ios"))]
#[allow(dead_code)] // called only from the mobile arm of the run-event handler
pub(crate) fn begin_suspend_grace(_app: &AppHandle) {}

#[cfg(target_os = "ios")]
pub(crate) fn begin_suspend_grace(app: &AppHandle) {
    use std::sync::atomic::AtomicUsize;

    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2_foundation::NSString;
    use objc2_ui_kit::{UIApplication, UIBackgroundTaskInvalid};

    /// One grace at a time: `willResignActive` also fires for Control Center,
    /// a system alert or Face ID, and each would otherwise stack another task.
    static ACTIVE: AtomicBool = AtomicBool::new(false);

    /// THE `endBackgroundTask:` call. Main thread only; callers guarantee it is
    /// reached once per task through a `GraceEnd`.
    fn end_task(id: usize) {
        if id == 0 {
            // Not stored yet (the handler ran inside `begin…`); the real id is
            // ended right after the store, see below.
            return;
        }
        match MainThreadMarker::new() {
            Some(mtm) => UIApplication::sharedApplication(mtm).endBackgroundTask(id),
            None => tracing::warn!("lifecycle: endBackgroundTask off the main thread — skipped"),
        }
    }

    if ACTIVE.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        // UIKit objects are main-thread only, and the event-loop callback is the
        // main thread. Anything else is a wiring bug — do nothing rather than
        // guess.
        tracing::warn!("lifecycle: suspend grace skipped — not on the main thread");
        ACTIVE.store(false, Ordering::Release);
        return;
    };

    let task = Arc::new(AtomicUsize::new(0));
    let expired = CancellationToken::new();
    // Stage 2, main thread only: the actual UIKit end. Once-only, and it is what
    // the expiration handler calls DIRECTLY, so the handler always ends the task
    // before it returns (Apple's contract) even when a normal completion has
    // already asked for the end and its hop to the main thread is still queued.
    let on_main = Arc::new(GraceEnd::new({
        let task = task.clone();
        move || {
            end_task(task.load(Ordering::Acquire));
            ACTIVE.store(false, Ordering::Release);
        }
    }));
    // Stage 1, any thread: what `run_grace` calls. Hops to the main thread.
    let end = Arc::new(GraceEnd::new({
        let app = app.clone();
        let on_main = on_main.clone();
        move || {
            if MainThreadMarker::new().is_some() {
                on_main.end();
            } else {
                let on_main = on_main.clone();
                if let Err(e) = app.run_on_main_thread(move || {
                    on_main.end();
                }) {
                    tracing::warn!(error = %e, "lifecycle: could not end the background task");
                }
            }
        }
    }));

    let handler = {
        let expired = expired.clone();
        let on_main = on_main.clone();
        RcBlock::new(move || {
            expired.cancel();
            on_main.end();
        })
    };
    let name = NSString::from_str("corvux-suspend-grace");
    let id = UIApplication::sharedApplication(mtm)
        .beginBackgroundTaskWithName_expirationHandler(Some(&name), Some(&handler));
    // SAFETY: `UIBackgroundTaskInvalid` is a UIKit constant.
    if id == unsafe { UIBackgroundTaskInvalid } {
        tracing::warn!("lifecycle: iOS refused a background task — nothing to extend");
        ACTIVE.store(false, Ordering::Release);
        return;
    }
    task.store(id, Ordering::Release);
    if expired.is_cancelled() {
        // The handler ran before the id was stored (it ended id 0, a no-op):
        // end the real task now instead of leaking it into the watchdog.
        end_task(id);
        ACTIVE.store(false, Ordering::Release);
        return;
    }

    let app = app.clone();
    crate::background_runtime::handle().spawn(async move {
        let outcome = run_grace(end, expired, GRACE_BUDGET, async {
            tokio::time::sleep(GRACE_SETTLE).await;
            // Clone the engine and let go of the lock: the settle step waits on
            // network pushes, and `state.engine` must stay free for `sync_stop`.
            let engine = app
                .state::<crate::commands::sync::SyncEngineState>()
                .engine
                .lock()
                .await
                .clone();
            if let Some(engine) = engine {
                engine.settle_before_suspend().await;
            }
        })
        .await;
        info!(?outcome, "lifecycle: suspend grace finished");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn t0() -> SystemTime {
        SystemTime::now()
    }

    #[test]
    fn a_burst_of_triggers_is_one_reconnect() {
        let mut c = Coalescer::default();
        let start = t0();
        assert!(c.admit(start));
        assert!(!c.admit(start + Duration::from_millis(400)));
        assert!(!c.admit(start + Duration::from_millis(2_900)));
        // Outside the window the next trigger is a new event.
        assert!(c.admit(start + COALESCE_WINDOW));
    }

    #[test]
    fn a_focus_regain_right_after_a_wake_is_the_same_event() {
        let mut c = Coalescer::default();
        let start = t0();
        assert!(c.admit(start)); // the wake
        assert!(!c.admit(start + Duration::from_millis(700))); // the focus
    }

    #[test]
    fn a_wake_hours_later_is_never_swallowed_because_the_clock_counts_sleep() {
        // An `Instant` stops during sleep, so a trigger just before a lid-close
        // or a phone lock looked milliseconds old at the wake (audit F5). The
        // wall clock has moved eight hours.
        let mut c = Coalescer::default();
        let start = t0();
        assert!(c.admit(start));
        assert!(c.admit(start + Duration::from_secs(8 * 3600)));
    }

    #[test]
    fn a_clock_stepped_backwards_costs_an_extra_reconnect_never_a_lost_one() {
        let mut c = Coalescer::default();
        let start = t0();
        assert!(c.admit(start));
        assert!(c.admit(start - Duration::from_secs(60)));
    }

    #[test]
    fn the_engine_is_only_redialed_for_the_roost_that_is_open() {
        assert!(engine_serves_open_roost("/r/notes", Some("/r/notes")));
        assert!(engine_serves_open_roost("/r/notes/", Some("/r/notes")));
        // A switch in flight: the engine belongs to the roost being left.
        assert!(!engine_serves_open_roost("/r/notes", Some("/r/work")));
        // Nothing open (closed roost, or a switch that failed): never redial.
        assert!(!engine_serves_open_roost("/r/notes", None));
    }

    fn counting_end() -> (Arc<GraceEnd>, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        let end = Arc::new(GraceEnd::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        (end, count)
    }

    #[test]
    fn the_task_is_ended_once_however_many_paths_try() {
        let (end, count) = counting_end();
        assert!(end.end());
        assert!(!end.end());
        assert!(!end.end());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn completion_and_expiry_racing_on_threads_end_the_task_once() {
        for _ in 0..200 {
            let (end, count) = counting_end();
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    let end = end.clone();
                    std::thread::spawn(move || end.end())
                })
                .collect();
            let winners = threads
                .into_iter()
                .map(|t| t.join().expect("thread"))
                .filter(|won| *won)
                .count();
            assert_eq!(winners, 1);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finished_work_ends_the_task_once() {
        let (end, count) = counting_end();
        let outcome = run_grace(
            end.clone(),
            CancellationToken::new(),
            GRACE_BUDGET,
            tokio::time::sleep(Duration::from_secs(2)),
        )
        .await;
        assert_eq!(outcome, GraceOutcome::Completed);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // A late expiry callback from the OS is a no-op.
        assert!(!end.end());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_os_expiry_stops_the_work_and_ends_the_task_once() {
        let (end, count) = counting_end();
        let expired = CancellationToken::new();
        let trip = expired.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            trip.cancel();
        });
        let outcome = run_grace(end, expired, GRACE_BUDGET, std::future::pending::<()>()).await;
        assert_eq!(outcome, GraceOutcome::Expired);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn work_that_outlasts_the_budget_is_cut_off_before_the_os_does_it() {
        let (end, count) = counting_end();
        let outcome = run_grace(
            end,
            CancellationToken::new(),
            GRACE_BUDGET,
            std::future::pending::<()>(),
        )
        .await;
        assert_eq!(outcome, GraceOutcome::OutOfBudget);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // Our budget leaves margin under the ~30 s iOS grants.
        assert!(GRACE_BUDGET <= Duration::from_secs(25));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_wake_notification_reaches_the_observer() {
        use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};

        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        observe_system_wake(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        // The notification the OS posts on wake, posted by hand on the same
        // (workspace) center the observer is registered on.
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: posting a framework notification name with no object.
        unsafe { center.postNotificationName_object(NSWorkspaceDidWakeNotification, None) };
        assert!(
            seen.load(Ordering::SeqCst) >= 1,
            "the observer must run for NSWorkspaceDidWakeNotification"
        );
    }
}

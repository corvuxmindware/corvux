//! Retry backoff for received changes whose write to disk keeps failing (GE-3).
//!
//! A journalled note (a received change committed to the DocStore, its file not
//! written yet) is retried on every supervisor tick (15 s). One that is blocked
//! for a lasting reason (two files carry its name written two ways, its folder
//! cannot be read, the disk is full) used to cost a folder listing and a log
//! warning per note per tick, for as long as the reason lasted.
//!
//! Each failing note now waits longer after every failure: 10 s, 20 s, 40 s ...
//! up to 10 minutes. Inside the window the supervisor skips the note entirely
//! (no listing, no warning). The wait resets when the note settles, and when a
//! file of that name or a folder above it is removed or renamed (the user may
//! just have fixed the collision). A change the USER makes to the note (a save,
//! an edit event) never waits: those paths settle the note directly.
//!
//! In memory only, and bounded by the render journal (an entry exists only for a
//! note that failed while journalled, and the supervisor prunes it to the notes
//! still journalled). A restart starts every note afresh, which is what the
//! startup replay wants.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::sync::protocol::{canonical_note_str, NotePath};

/// The wait after the first failure; doubled after each further one.
const BASE_DELAY: Duration = Duration::from_secs(10);
/// The longest wait.
const MAX_DELAY: Duration = Duration::from_secs(600);

struct Entry {
    failures: u32,
    next_attempt: Instant,
}

#[derive(Default)]
pub(super) struct RenderBackoff {
    notes: Mutex<HashMap<String, Entry>>,
}

/// How long to wait after the `failures`-th failure in a row.
fn delay_after(failures: u32) -> Duration {
    BASE_DELAY
        .checked_mul(1u32 << failures.saturating_sub(1).min(16))
        .map_or(MAX_DELAY, |d| d.min(MAX_DELAY))
}

impl RenderBackoff {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.notes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// May the supervisor try this note now? True for a note that has not failed.
    pub(super) fn is_due(&self, note: &NotePath, now: Instant) -> bool {
        self.lock()
            .get(canonical_note_str(&note.0).as_ref())
            .is_none_or(|entry| now >= entry.next_attempt)
    }

    /// The note failed again: wait longer before the next try.
    pub(super) fn failed(&self, note: &NotePath, now: Instant) {
        let mut notes = self.lock();
        let entry = notes
            .entry(canonical_note_str(&note.0).into_owned())
            .or_insert(Entry {
                failures: 0,
                next_attempt: now,
            });
        entry.failures = entry.failures.saturating_add(1);
        entry.next_attempt = now + delay_after(entry.failures);
    }

    /// The note settled (or was decided): forget its failures.
    pub(super) fn settled(&self, note: &NotePath) {
        self.lock().remove(canonical_note_str(&note.0).as_ref());
    }

    /// A file or folder at `under` was removed or renamed: whatever blocked the
    /// notes at or below it may be fixed now, so they try again at the next tick.
    pub(super) fn reset_under(&self, under: &str) {
        let under = canonical_note_str(under);
        let below = format!("{under}/");
        self.lock()
            .retain(|note, _| note != under.as_ref() && !note.starts_with(&below));
    }

    /// Keep only the notes still journalled: a note that left the journal has
    /// nothing left to retry.
    pub(super) fn retain_only(&self, still_pending: &HashSet<NotePath>) {
        self.lock()
            .retain(|note, _| still_pending.contains(&NotePath(note.clone())));
    }

    /// Notes currently waiting (for tests and diagnostics).
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.lock().len()
    }

    /// Pretend `by` has passed (tests).
    #[cfg(test)]
    pub(super) fn age_by(&self, by: Duration) {
        for entry in self.lock().values_mut() {
            entry.next_attempt = entry
                .next_attempt
                .checked_sub(by)
                .unwrap_or(entry.next_attempt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> NotePath {
        NotePath(s.into())
    }

    #[test]
    fn ge_the_wait_doubles_from_ten_seconds_to_ten_minutes() {
        let secs: Vec<u64> = (1..=9).map(|f| delay_after(f).as_secs()).collect();
        assert_eq!(secs, vec![10, 20, 40, 80, 160, 320, 600, 600, 600]);
        // Far beyond any realistic count: still the cap, never an overflow.
        assert_eq!(delay_after(u32::MAX), MAX_DELAY);
    }

    #[test]
    fn ge_a_failing_note_is_skipped_inside_its_window_and_due_after_it() {
        let backoff = RenderBackoff::default();
        let t0 = Instant::now();
        let note = n("a.md");
        assert!(backoff.is_due(&note, t0), "a note that never failed is due");
        backoff.failed(&note, t0);
        assert!(!backoff.is_due(&note, t0 + Duration::from_secs(9)));
        assert!(backoff.is_due(&note, t0 + Duration::from_secs(10)));
        // The second failure waits twice as long.
        let t1 = t0 + Duration::from_secs(10);
        backoff.failed(&note, t1);
        assert!(!backoff.is_due(&note, t1 + Duration::from_secs(19)));
        assert!(backoff.is_due(&note, t1 + Duration::from_secs(20)));
        // Another note is unaffected.
        assert!(backoff.is_due(&n("b.md"), t0));
    }

    #[test]
    fn ge_settling_or_fixing_the_name_resets_the_wait() {
        let backoff = RenderBackoff::default();
        let t0 = Instant::now();
        for note in ["a.md", "dir/b.md", "dir/sub/c.md", "other/d.md"] {
            backoff.failed(&n(note), t0);
        }
        backoff.settled(&n("a.md"));
        assert!(backoff.is_due(&n("a.md"), t0));
        // A folder was removed or renamed: everything below it tries again.
        backoff.reset_under("dir");
        assert!(backoff.is_due(&n("dir/b.md"), t0));
        assert!(backoff.is_due(&n("dir/sub/c.md"), t0));
        assert!(
            !backoff.is_due(&n("other/d.md"), t0),
            "a sibling folder keeps waiting"
        );
        // A prefix that is only a NAME prefix ("other" vs "others") is not below it.
        backoff.reset_under("othe");
        assert!(!backoff.is_due(&n("other/d.md"), t0));
        // One file's removal resets that note.
        backoff.reset_under("other/d.md");
        assert!(backoff.is_due(&n("other/d.md"), t0));
        assert_eq!(backoff.waiting(), 0);
    }

    #[test]
    fn ge_the_map_is_pruned_to_the_notes_still_journalled() {
        let backoff = RenderBackoff::default();
        let t0 = Instant::now();
        for note in ["a.md", "b.md", "c.md"] {
            backoff.failed(&n(note), t0);
        }
        let still: HashSet<NotePath> = [n("b.md")].into_iter().collect();
        backoff.retain_only(&still);
        assert_eq!(backoff.waiting(), 1);
        assert!(!backoff.is_due(&n("b.md"), t0));
        assert!(backoff.is_due(&n("a.md"), t0));
    }

    /// The key is the canonical note identity (F3): either spelling of one name
    /// is one entry.
    #[test]
    fn ge_the_two_unicode_spellings_of_a_name_share_one_wait() {
        let backoff = RenderBackoff::default();
        let t0 = Instant::now();
        backoff.failed(&n("caf\u{e9}.md"), t0);
        assert!(!backoff.is_due(&n("cafe\u{301}.md"), t0));
        backoff.settled(&n("cafe\u{301}.md"));
        assert!(backoff.is_due(&n("caf\u{e9}.md"), t0));
    }
}

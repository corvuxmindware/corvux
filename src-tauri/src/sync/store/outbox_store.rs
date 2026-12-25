// len + is_empty exposed for status/observability callers
#![allow(dead_code)]

//! Durable client outbox for store-and-forward delivery.
//!
//! When a local change can't reach a known peer right now — the peer is
//! offline and the queue push failed (network down, queue server
//! unreachable), or a live peer's channel closed mid-send — we record a
//! delivery *intent* here so the change isn't lost until the next time the
//! user happens to edit that same note.
//!
//! # Why intent-only (no payload)
//!
//! We deliberately store only `(peer_device, note_path)` plus retry
//! metadata — **never** the encrypted payload. The canonical Automerge doc
//! already lives durably in the [`DocStore`](super::doc_store::DocStore);
//! the queue push regenerates the ciphertext from it at drain time. Copying
//! payloads here would double disk usage, risk pushing a stale snapshot when
//! a newer edit exists, and (because a throwaway doc has a different actor
//! history) risk the "two independent docs welded into one" CRDT divergence.
//! Regenerating from the single source of truth sidesteps all three.
//!
//! This depends on the DocStore being authoritative on *every* local edit —
//! see `SyncEngine::apply_local_change`, which is the single writer.
//!
//! # Storage
//!
//! A single `outbox.bin` file (postcard-encoded, versioned envelope),
//! rewritten atomically (temp + rename) on every mutation. The set is
//! bounded by `offline-peers × notes-edited-while-offline`, which is tiny in
//! practice, so full-file rewrites are fine — same rationale as
//! [`PeerStore`](super::peer_store::PeerStore). No secrets live here, so
//! unlike the peer store there's no keychain indirection.
//!
//! After the envelope the file carries a small [`Trailer`] with the queue
//! push-revision ceiling (see [`OutboxStore::next_revision`]). It lives here,
//! not in a file of its own, so the revision and the intents are written by
//! the same atomic rewrite, and `clear()` (docstore reset) keeps it: a reset
//! must never let revisions go backwards.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::sync::error::StoreError;
use crate::sync::identity::DeviceId;
use crate::sync::protocol::{canonical_note_str, NotePath};

use super::outbox_file;

/// File format version. Bump on any incompatible on-disk layout change.
const OUTBOX_FILE_VERSION: u16 = 1;

/// Per-entry retry backoff schedule (milliseconds), indexed by the number
/// of failed attempts so far. Exponential-ish, capped at 1h: a peer that's
/// been offline for hours doesn't need sub-minute retries, but a transient
/// blip recovers quickly. Entry 0 (just enqueued, not yet tried) is due
/// immediately so the write-ahead path attempts delivery at once.
fn backoff_delay_ms(attempt_count: u32) -> u64 {
    match attempt_count {
        0 => 0,
        1 => 30_000,      // 30s
        2 => 60_000,      // 1m
        3 => 5 * 60_000,  // 5m
        4 => 15 * 60_000, // 15m
        _ => 60 * 60_000, // 1h cap
    }
}

/// One pending delivery: "note `note_path` needs to reach peer
/// `device_id`." Content is NOT stored — see the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OutboxEntry {
    device_id: [u8; 16],
    note_path: String,
    /// Last time this (peer, note) was enqueued. Unix millis. This is the
    /// TTL-reap anchor: it's refreshed on *every* enqueue (not just the
    /// first), so a note the user keeps editing while a peer is offline
    /// isn't reaped on a stale original-failure timestamp. The queue copy
    /// the recipient eventually pulls reflects the *current* doc anyway, so
    /// "kept alive by recent edits" is the correct semantic.
    ///
    /// Wire-compatible with the pre-rename `first_failed_at_millis` (same
    /// position + type); old entries simply use their first-failure time as
    /// the anchor until the next enqueue refreshes it.
    last_enqueued_at_millis: u64,
    /// How many delivery attempts have failed. Drives the backoff.
    attempt_count: u32,
    /// Earliest time the next attempt should run. Unix millis.
    next_retry_at_millis: u64,
    /// Which enqueue this entry last recorded: a store-wide counter, bumped
    /// on every enqueue, so a push can tell whether a newer local edit
    /// arrived after it snapshotted the doc (see
    /// [`OutboxStore::remove_if_generation`]). In memory only: skipped by
    /// serde, so the on-disk layout is unchanged and older files still load.
    /// Entries loaded from disk get fresh generations.
    #[serde(skip)]
    generation: u64,
}

/// What [`OutboxStore::remove_if_generation`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// The pushed snapshot covered the latest enqueue; the intent is gone.
    Removed,
    /// A newer enqueue arrived after the push snapshotted the doc. The intent
    /// stays and is due now, so the newer edit is pushed too.
    Superseded,
    /// Nothing to settle (already delivered, cleared or reaped).
    Absent,
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    version: u16,
    entries: Vec<OutboxEntry>,
}

/// Bytes appended AFTER the [`Envelope`] in `outbox.bin` (F5). The envelope is
/// unchanged, so a build without this trailer still reads the file (postcard's
/// `from_bytes` ignores bytes after the value) and a file without it still
/// loads here (high-water 0). A later extra is appended after this struct the
/// same way, never inserted before it.
#[derive(Debug, Serialize, Deserialize)]
struct Trailer {
    /// Upper bound of every push revision ever handed out (see
    /// [`OutboxStore::next_revision`]).
    revision_ceiling: u64,
}

/// Append-only second trailer in `outbox.bin` (after [`Trailer`]): per-`(peer, note)`
/// wall-clock deadlines (unix millis) for ambiguous transport timeouts on queue
/// pushes. Persisted so an app restart between a timed-out upload and a newer
/// edit cannot drop uncertainty against an older queue server that ignores
/// `x-corvux-rev`. Omitted when empty; older builds ignore trailing bytes.
#[derive(Debug, Serialize, Deserialize)]
struct AmbiguousRecord {
    device_id: [u8; 16],
    note_path: String,
    until_millis: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct TrailerV2 {
    ambiguous: Vec<AmbiguousRecord>,
}

/// Window (milliseconds) after an ambiguous transport timeout during which a
/// timed-out older upload could still arrive late at an older queue server
/// that ignores `x-corvux-rev`.
pub const AMBIGUOUS_UPLOAD_WINDOW_MS: u64 = 30_000;

/// How far ahead of the revision being handed out the persisted ceiling is
/// set (milliseconds' worth of revisions). A revision below the ceiling needs
/// no disk write, so a burst costs one fsync, not one per push.
const REVISION_LEASE: u64 = 60_000;

/// F5-1: how far ahead of our own clock a revision may be before it is not
/// believed (about a year, in milliseconds). Revisions are clock-based, so a
/// real one only runs ahead of the clock when an earlier run's clock was ahead
/// or a heal lifted it ([`revision_is_plausible`]); a queue server that answers
/// with something far beyond that is broken or hostile.
const MAX_REVISION_LEAD_MS: u64 = 366 * 24 * 60 * 60 * 1000;

/// F5-1: no revision at or above this is ever handed out, persisted or
/// believed, whatever the clock says. No clock reaches it (it is about 292
/// million years in milliseconds); it exists so the counter can never get near
/// `u64::MAX`, where a saturating add would hand out EQUAL revisions and the
/// queue server (equal = replace) would quietly fall back to arrival order.
const REVISION_HARD_LIMIT: u64 = u64::MAX / 2;

/// F5-1: is `revision` one this store may take as real? Used for a revision the
/// queue server reports it holds (a `409 StaleRevision(held)` — untrusted input
/// from a server we do not control) and for the high-water mark read back from
/// `outbox.bin`. False for anything at or above [`REVISION_HARD_LIMIT`] and for
/// anything more than [`MAX_REVISION_LEAD_MS`] ahead of `now_millis`.
pub fn revision_is_plausible(now_millis: u64, revision: u64) -> bool {
    revision < REVISION_HARD_LIMIT && revision <= now_millis.saturating_add(MAX_REVISION_LEAD_MS)
}

/// The system clock in unix milliseconds (0 if it reads before 1970).
fn system_now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

type Key = ([u8; 16], String);

/// In-memory outbox backed by `outbox.bin`. Loads on construction; every
/// mutation rewrites the whole file atomically.
pub struct OutboxStore {
    path: PathBuf,
    entries: BTreeMap<Key, OutboxEntry>,
    /// Source of [`OutboxEntry::generation`]. Never reused within a process,
    /// so an intent removed and re-enqueued can't be mistaken for the old one.
    next_generation: u64,
    /// The highest revision handed out so far (in memory).
    last_revision: u64,
    /// Persisted upper bound of every revision handed out, ever (the trailer).
    /// Always `>= last_revision`; a restart resumes ABOVE it.
    revision_ceiling: u64,
    /// Persisted deadlines (`until_millis`) for `(peer, note)` pushes that
    /// ended in an ambiguous transport error (e.g. request timeout) and may
    /// still arrive late at an older server lacking `x-corvux-rev`. Keyed by
    /// canonical note identity (F3).
    ambiguous_until: BTreeMap<Key, u64>,
}

impl OutboxStore {
    /// The ONE key constructor: the note is keyed by its canonical identity
    /// (F3), so two spellings of one name are one intent.
    fn key(device: DeviceId, note: &NotePath) -> Key {
        (device.0, canonical_note_str(&note.0).into_owned())
    }

    /// Load the outbox from the sync state dir, or return an empty one if
    /// the file doesn't exist yet.
    pub fn load(state_dir: &std::path::Path) -> Result<Self, StoreError> {
        Self::load_at(state_dir, system_now_millis())
    }

    /// [`Self::load`] with the clock passed in (the high-water mark read back is
    /// checked against it, see [`revision_is_plausible`]).
    fn load_at(state_dir: &std::path::Path, now_millis: u64) -> Result<Self, StoreError> {
        let path = outbox_file(state_dir);
        // A failed probe is an error, not "no file": an empty outbox would drop
        // every durable delivery intent at the next save (F6 class).
        if !path.try_exists()? {
            return Ok(Self {
                path,
                entries: BTreeMap::new(),
                next_generation: 1,
                last_revision: 0,
                revision_ceiling: 0,
                ambiguous_until: BTreeMap::new(),
            });
        }
        let bytes = fs::read(&path)?;
        let (env, rest) = postcard::take_from_bytes::<Envelope>(&bytes)
            .map_err(|e| StoreError::Decode(format!("outbox file: {e}")))?;
        // F5: the trailer is absent in a file written before it existed (and
        // in one an older build rewrote): no revision was ever handed out
        // that the clock-based start below doesn't already clear. An
        // unreadable trailer is treated the same, loudly, rather than failing
        // the whole outbox over a value only used for ordering.
        let (mut revision_ceiling, rest_v2) = if rest.is_empty() {
            (0, &[][..])
        } else {
            match postcard::take_from_bytes::<Trailer>(rest) {
                Ok((t, tail)) => (t.revision_ceiling, tail),
                Err(e) => {
                    tracing::warn!(error = %e, "outbox: unreadable revision trailer, restarting revisions from the clock");
                    (0, &[][..])
                }
            }
        };
        let mut ambiguous_until: BTreeMap<Key, u64> = BTreeMap::new();
        let mut ambiguous_changed = false;
        if !rest_v2.is_empty() {
            match postcard::from_bytes::<TrailerV2>(rest_v2) {
                Ok(t2) => {
                    let max_until = now_millis.saturating_add(AMBIGUOUS_UPLOAD_WINDOW_MS);
                    for rec in t2.ambiguous {
                        if rec.until_millis <= now_millis {
                            ambiguous_changed = true;
                            continue;
                        }
                        let canonical = canonical_note_str(&rec.note_path);
                        let key_path = match canonical {
                            std::borrow::Cow::Borrowed(_) => rec.note_path,
                            std::borrow::Cow::Owned(s) => {
                                ambiguous_changed = true;
                                s
                            }
                        };
                        let clamped_until = rec.until_millis.min(max_until);
                        if clamped_until != rec.until_millis {
                            ambiguous_changed = true;
                        }
                        let slot = ambiguous_until
                            .entry((rec.device_id, key_path))
                            .or_insert(0);
                        if clamped_until > *slot {
                            *slot = clamped_until;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "outbox: unreadable ambiguous-push trailer — ignoring");
                    ambiguous_changed = true;
                }
            }
        }
        // F5-1: a high-water mark that no clock could have produced (a hostile
        // queue server's `StaleRevision(u64::MAX)` once persisted by a build
        // without the plausibility check, or a damaged file) must not survive a
        // restart: every later revision would sit at or above it, and at the top
        // of the range they would all be EQUAL. Treated like an unreadable
        // trailer: restart from the clock, and fix the file below. The persisted
        // value runs one lease ahead of the revisions handed out (and a heal at
        // the very edge of the plausible range, plus a burst of pushes after it,
        // can add a little more), hence two leases of slack. Known cost: a run
        // whose clock was more than a year ahead and was then corrected also
        // loses its high-water mark here; a queue row that run left behind is
        // refused as implausible until the recipient pulls it or it expires
        // (30 days), see `SyncEngine::try_queue_push`.
        let mut clamped = false;
        if !revision_is_plausible(
            now_millis.saturating_add(2 * REVISION_LEASE),
            revision_ceiling,
        ) {
            tracing::warn!(
                "outbox: implausible revision high-water mark in the file, restarting revisions from the clock"
            );
            revision_ceiling = 0;
            clamped = true;
        }
        if env.version != OUTBOX_FILE_VERSION {
            return Err(StoreError::Decode(format!(
                "outbox file version {} unsupported (expected {OUTBOX_FILE_VERSION})",
                env.version
            )));
        }
        let mut next_generation = 1;
        // F3 migration: fold every persisted note path to the canonical
        // identity. Two intents for one canonical (peer, note) merge into the
        // one that is due EARLIEST (the other's delivery is covered by it: the
        // push regenerates the current doc), keeping the latest enqueue as the
        // TTL anchor. When anything changed the store is rewritten once.
        let mut respelled = false;
        let mut entries: BTreeMap<Key, OutboxEntry> = BTreeMap::new();
        for mut e in env.entries {
            let canonical = canonical_note_str(&e.note_path);
            if matches!(canonical, std::borrow::Cow::Owned(_)) {
                respelled = true;
                e.note_path = canonical.into_owned();
            }
            e.generation = next_generation;
            next_generation += 1;
            match entries.entry((e.device_id, e.note_path.clone())) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(e);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    respelled = true;
                    let kept = slot.get_mut();
                    kept.last_enqueued_at_millis =
                        kept.last_enqueued_at_millis.max(e.last_enqueued_at_millis);
                    if e.next_retry_at_millis < kept.next_retry_at_millis {
                        kept.next_retry_at_millis = e.next_retry_at_millis;
                        kept.attempt_count = e.attempt_count;
                    }
                }
            }
        }
        let rewrite = respelled || clamped || ambiguous_changed;
        let store = Self {
            path,
            entries,
            next_generation,
            // Resume above everything ever handed out: the ceiling is an
            // upper bound of it, so the first revision of this run beats all
            // of the last run's even if the clock went backwards meanwhile.
            last_revision: revision_ceiling,
            revision_ceiling,
            ambiguous_until,
        };
        if rewrite {
            if let Err(e) = store.flush() {
                tracing::warn!(error = %e, "outbox: could not rewrite the file (canonical note names / revision high-water mark)");
            }
        }
        Ok(store)
    }

    /// The next push revision: strictly greater than every revision this store
    /// ever handed out (also across restarts and backwards clock jumps), at
    /// least `now_millis` and at least `floor + 1`. Persisted BEFORE it is
    /// returned (same discipline as the actor generation, SYN-I14): if the
    /// write fails nothing is handed out and the state is unchanged, so a push
    /// is never sent under a revision a restart could hand out again.
    ///
    /// Revisions order one sender's pushes for one `(peer, note)` on the queue
    /// server, which refuses to let an older one replace a newer one. A single
    /// store-wide counter is monotone per key a fortiori. Because the persisted
    /// `revision_ceiling` runs `REVISION_LEASE` ahead of the value in use, the
    /// file is rewritten only when a revision passes it (about once a minute
    /// under steady load), not once per push.
    ///
    /// `floor` is a revision the server reported it already holds for this
    /// key (0 = none): a lost or reset high-water mark must not leave the
    /// sender stuck below a row that outranks it.
    ///
    /// F5-1: fails CLOSED, never saturates. `floor` comes from a server we do
    /// not control, so one that is not [`revision_is_plausible`] is refused
    /// (nothing is handed out or persisted), and so is any revision that would
    /// reach [`REVISION_HARD_LIMIT`]: with a saturating add every later revision
    /// of that roost would be equal, and the queue server (equal = replace)
    /// would quietly fall back to arrival order, across restarts and a server
    /// switch. The caller treats the refusal like any failed push (back off).
    pub fn next_revision(&mut self, now_millis: u64, floor: u64) -> Result<u64, StoreError> {
        let refuse = || {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "push revision out of range",
            ))
        };
        if !revision_is_plausible(now_millis, floor) {
            return Err(refuse());
        }
        let after_last = self.last_revision.checked_add(1).ok_or_else(refuse)?;
        let revision = now_millis.max(after_last).max(floor + 1);
        if revision >= REVISION_HARD_LIMIT {
            return Err(refuse());
        }
        if revision > self.revision_ceiling {
            let previous = self.revision_ceiling;
            // `revision < REVISION_HARD_LIMIT`, so this cannot overflow.
            self.revision_ceiling = revision + REVISION_LEASE;
            if let Err(e) = self.flush() {
                self.revision_ceiling = previous;
                return Err(e);
            }
        }
        self.last_revision = revision;
        Ok(revision)
    }

    fn bump_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        generation
    }

    /// Write-ahead enqueue: record that `note` must reach `device`. Called
    /// *before* the first push attempt, so a crash anywhere after this still
    /// leaves a durable intent that the drainer will retry.
    ///
    /// Idempotent per (peer, note): if an entry already exists we preserve
    /// its `attempt_count` + `next_retry_at` (so a fresh edit doesn't restart
    /// the backoff clock and hammer a down server) but DO refresh
    /// `last_enqueued_at` — recent edits keep the intent alive against TTL
    /// reaping. The push regenerates the *current* doc anyway, so the
    /// existing entry already covers the new content.
    ///
    /// Returns whether the caller should attempt delivery **now**: `true`
    /// for a freshly-inserted intent or an existing one whose backoff has
    /// elapsed; `false` for an existing intent still inside its backoff
    /// window (the periodic drainer will pick it up when due). This is the
    /// gate that stops frequent saves from hammering a dead queue.
    pub fn enqueue(
        &mut self,
        device: DeviceId,
        note: &NotePath,
        now_millis: u64,
    ) -> Result<bool, StoreError> {
        use std::collections::btree_map::Entry;
        let key = Self::key(device, note);
        let canonical_path = key.1.clone();
        let generation = self.bump_generation();
        let attempt_now = match self.entries.entry(key) {
            Entry::Occupied(mut slot) => {
                let entry = slot.get_mut();
                // Refresh the TTL anchor and the generation (a push already
                // in flight must not clear this newer edit); preserve backoff.
                entry.last_enqueued_at_millis = now_millis;
                entry.generation = generation;
                entry.next_retry_at_millis <= now_millis
            }
            Entry::Vacant(slot) => {
                slot.insert(OutboxEntry {
                    device_id: device.0,
                    note_path: canonical_path,
                    last_enqueued_at_millis: now_millis,
                    attempt_count: 0,
                    next_retry_at_millis: now_millis, // due immediately
                    generation,
                });
                true
            }
        };
        // Both arms mutate (insert, or anchor refresh), so always persist.
        self.flush()?;
        Ok(attempt_now)
    }

    /// Drop every intent addressed to `device`. Called when a peer is
    /// unpaired so its queued deliveries don't linger as ghost pending work
    /// (the peer no longer has a queue key, so they could never deliver).
    /// Returns the number removed.
    pub fn remove_peer(&mut self, device: DeviceId) -> Result<usize, StoreError> {
        let before = self.entries.len();
        self.entries.retain(|(dev, _), _| *dev != device.0);
        let amb_before = self.ambiguous_until.len();
        self.ambiguous_until.retain(|(dev, _), _| *dev != device.0);
        let removed = before - self.entries.len();
        if removed > 0 || self.ambiguous_until.len() != amb_before {
            self.flush()?;
        }
        Ok(removed)
    }

    /// Drop every intent. Called when the docstore is wiped
    /// (`reset_docstore`): the canonical docs the outbox would regenerate
    /// payloads from are gone, so the intents are stale.
    pub fn clear(&mut self) -> Result<(), StoreError> {
        if !self.entries.is_empty() || !self.ambiguous_until.is_empty() {
            self.entries.clear();
            self.ambiguous_until.clear();
            self.flush()?;
        }
        Ok(())
    }

    /// Record a failed delivery attempt: bump the attempt counter and push
    /// `next_retry_at` out by the backoff for the new count. No-op if the
    /// entry was cleared (delivered) in the meantime.
    pub fn record_failure(
        &mut self,
        device: DeviceId,
        note: &NotePath,
        now_millis: u64,
    ) -> Result<(), StoreError> {
        let key = Self::key(device, note);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.attempt_count = entry.attempt_count.saturating_add(1);
            entry.next_retry_at_millis =
                now_millis.saturating_add(backoff_delay_ms(entry.attempt_count));
            self.flush()?;
        }
        Ok(())
    }

    /// Keep an intent pending for one confirmation re-push at
    /// `next_retry_at_millis` without bumping its error backoff. Used after an
    /// ambiguous timeout against an older queue server that cannot enforce
    /// `x-corvux-rev`: we refuse to clear the outbox (and silently report 0
    /// pending) while the timed-out older upload could still arrive late and
    /// overwrite the newer one.
    pub fn defer_confirmation(
        &mut self,
        device: DeviceId,
        note: &NotePath,
        next_retry_at_millis: u64,
    ) -> Result<(), StoreError> {
        let key = Self::key(device, note);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.attempt_count = 0;
            entry.next_retry_at_millis = next_retry_at_millis;
            self.flush()?;
        }
        Ok(())
    }

    /// Durably record that a queue push for `(device, note)` ended in an
    /// ambiguous transport error (timeout / drop after send): the upload may
    /// still arrive late at an older queue server. Persisted in `outbox.bin`
    /// (`TrailerV2`) so a restart cannot forget uncertainty.
    pub fn record_ambiguous(
        &mut self,
        device: DeviceId,
        note: &NotePath,
        now_millis: u64,
    ) -> Result<(), StoreError> {
        let key = Self::key(device, note);
        let until = now_millis.saturating_add(AMBIGUOUS_UPLOAD_WINDOW_MS);
        self.ambiguous_until.insert(key, until);
        self.flush()
    }

    /// Remaining wait (milliseconds, clamped to [`AMBIGUOUS_UPLOAD_WINDOW_MS`]
    /// so a backwards clock jump can never stall recovery) before an ambiguous
    /// timeout window for `(device, note)` has elapsed. `None` if no ambiguous
    /// timeout is active or its deadline has passed.
    pub fn ambiguous_remaining_ms(
        &self,
        device: DeviceId,
        note: &NotePath,
        now_millis: u64,
    ) -> Option<u64> {
        let until = *self.ambiguous_until.get(&Self::key(device, note))?;
        if until <= now_millis {
            return None;
        }
        Some(
            until
                .saturating_sub(now_millis)
                .min(AMBIGUOUS_UPLOAD_WINDOW_MS),
        )
    }

    /// Clear any durable ambiguous-timeout mark for `(device, note)`.
    pub fn clear_ambiguous(&mut self, device: DeviceId, note: &NotePath) -> Result<(), StoreError> {
        if self
            .ambiguous_until
            .remove(&Self::key(device, note))
            .is_some()
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Test helper: expire an active ambiguous deadline so confirmation drain
    /// can be exercised without sleeping 30 s.
    #[cfg(test)]
    pub fn expire_ambiguous_for_test(&mut self, device: DeviceId, note: &NotePath) {
        if let Some(until) = self.ambiguous_until.get_mut(&Self::key(device, note)) {
            *until = 0;
        }
    }

    /// Test helper: make an existing intent due at `now_millis`.
    #[cfg(test)]
    pub fn make_due(&mut self, device: DeviceId, note: &NotePath, now_millis: u64) {
        if let Some(entry) = self.entries.get_mut(&Self::key(device, note)) {
            entry.next_retry_at_millis = now_millis;
        }
    }

    /// The intent's current generation, or `None` if there is no intent.
    /// A push reads this BEFORE it snapshots the doc, then settles with
    /// [`Self::remove_if_generation`].
    pub fn generation(&self, device: DeviceId, note: &NotePath) -> Option<u64> {
        self.entries
            .get(&Self::key(device, note))
            .map(|e| e.generation)
    }

    /// Settle a successful push that covered the doc as of `generation`.
    ///
    /// Removes the intent only if no enqueue happened since: otherwise the
    /// pushed snapshot may predate a newer local edit, and removing the
    /// intent would leave that edit with no durable delivery record (it
    /// would reach an offline peer only after yet another edit). In that
    /// case the intent is kept and made due now with its backoff reset (the
    /// queue just accepted a push), so the next attempt pushes the newer doc.
    pub fn remove_if_generation(
        &mut self,
        device: DeviceId,
        note: &NotePath,
        generation: u64,
        now_millis: u64,
    ) -> Result<SettleOutcome, StoreError> {
        let key = Self::key(device, note);
        let Some(entry) = self.entries.get_mut(&key) else {
            return Ok(SettleOutcome::Absent);
        };
        if entry.generation == generation {
            self.entries.remove(&key);
            self.ambiguous_until.remove(&key);
            self.flush()?;
            return Ok(SettleOutcome::Removed);
        }
        entry.attempt_count = 0;
        entry.next_retry_at_millis = now_millis;
        self.flush()?;
        Ok(SettleOutcome::Superseded)
    }

    /// Clear an entry unconditionally. Test-only on purpose: delivery must
    /// settle with [`Self::remove_if_generation`], so a push can't clear an
    /// edit it didn't carry, and the compiler now rejects any other settle.
    #[cfg(test)]
    pub fn remove(&mut self, device: DeviceId, note: &NotePath) -> Result<bool, StoreError> {
        let removed = self.entries.remove(&Self::key(device, note)).is_some();
        if removed {
            self.flush()?;
        }
        Ok(removed)
    }

    /// Is (peer, note) still pending AND due at `now_millis`? False once it
    /// was delivered (removed) or backed off by a failure. Re-checked by a
    /// delivery attempt after it waits for a push slot, so a queued burst
    /// doesn't re-push intents another attempt already settled.
    pub fn is_due(&self, device: DeviceId, note: &NotePath, now_millis: u64) -> bool {
        self.entries
            .get(&Self::key(device, note))
            .is_some_and(|e| e.next_retry_at_millis <= now_millis)
    }

    /// Every (peer, note) whose `next_retry_at` has arrived. The drainer
    /// walks this set and attempts delivery for each.
    pub fn due(&self, now_millis: u64) -> Vec<(DeviceId, NotePath)> {
        self.entries
            .values()
            .filter(|e| e.next_retry_at_millis <= now_millis)
            .map(|e| (DeviceId(e.device_id), NotePath(e.note_path.clone())))
            .collect()
    }

    /// Drop entries last enqueued before `cutoff_millis` (the queue message
    /// TTL window). After the TTL the peer's queued copies have expired, so
    /// a still-undelivered intent can never be picked up — reaping it stops
    /// pointless perpetual retries. Anchored on the *last* enqueue (not the
    /// first failure), so a note the user is actively re-editing stays alive.
    /// Returns the number reaped.
    pub fn reap(&mut self, cutoff_millis: u64) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, e| e.last_enqueued_at_millis >= cutoff_millis);
        let reaped = before - self.entries.len();
        if reaped > 0 {
            // Best-effort persist; an unflushed reap just re-reaps next pass.
            if let Err(e) = self.flush() {
                tracing::warn!(error = %e, "outbox: reap flush failed");
            }
        }
        reaped
    }

    /// Pending-delivery count per peer device id. Feeds the sync status
    /// surface so the UI can show "N changes waiting for <peer>".
    pub fn pending_by_peer(&self) -> BTreeMap<[u8; 16], u32> {
        let mut counts: BTreeMap<[u8; 16], u32> = BTreeMap::new();
        for entry in self.entries.values() {
            *counts.entry(entry.device_id).or_insert(0) += 1;
        }
        counts
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn flush(&self) -> Result<(), StoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let env = Envelope {
            version: OUTBOX_FILE_VERSION,
            entries: self.entries.values().cloned().collect(),
        };
        let mut bytes =
            postcard::to_allocvec(&env).map_err(|e| StoreError::Encode(e.to_string()))?;
        // F5: the revision ceiling rides after the envelope (see `Trailer`).
        bytes.extend(
            postcard::to_allocvec(&Trailer {
                revision_ceiling: self.revision_ceiling,
            })
            .map_err(|e| StoreError::Encode(e.to_string()))?,
        );
        // P1: ambiguous-push deadlines ride in an optional second trailer so
        // older builds ignore them and empty stores keep byte-identical layout.
        if !self.ambiguous_until.is_empty() {
            let ambiguous = self
                .ambiguous_until
                .iter()
                .map(|((device_id, note_path), &until_millis)| AmbiguousRecord {
                    device_id: *device_id,
                    note_path: note_path.clone(),
                    until_millis,
                })
                .collect();
            bytes.extend(
                postcard::to_allocvec(&TrailerV2 { ambiguous })
                    .map_err(|e| StoreError::Encode(e.to_string()))?,
            );
        }
        let tmp = self.path.with_extension("bin.tmp");
        // fsync the temp file BEFORE the rename. The outbox is the write-ahead
        // log that redelivers a push after "app killed / power loss mid-push";
        // an unsynced fs::write can leave a zero-length/stale outbox behind the
        // rename on power loss, silently breaking that durability guarantee.
        {
            use std::io::Write;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn dev(id: u8) -> DeviceId {
        DeviceId([id; 16])
    }
    fn note(p: &str) -> NotePath {
        NotePath(p.into())
    }
    fn load(dir: &std::path::Path) -> OutboxStore {
        OutboxStore::load(dir).unwrap()
    }

    #[test]
    fn empty_when_file_absent() {
        let dir = tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn enqueue_then_reload_roundtrips() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 1000).unwrap();
        store.enqueue(dev(2), &note("b.md"), 1000).unwrap();

        let reloaded = load(dir.path());
        assert_eq!(reloaded.len(), 2);
        // Both are due at/after their enqueue time.
        assert_eq!(reloaded.due(1000).len(), 2);
    }

    #[test]
    fn new_entry_is_due_immediately_and_signals_attempt() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        // A freshly-inserted intent signals "attempt now".
        assert!(store.enqueue(dev(1), &note("a.md"), 5000).unwrap());
        assert_eq!(store.due(5000), vec![(dev(1), note("a.md"))]);
    }

    #[test]
    fn enqueue_is_idempotent_preserves_backoff_and_throttles_attempts() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        assert!(store.enqueue(dev(1), &note("a.md"), 1000).unwrap());
        store.record_failure(dev(1), &note("a.md"), 1000).unwrap();
        // After one failure, not due until 1000 + 30s.
        assert!(store.due(1000).is_empty());

        // A re-enqueue (user edits the note again) must NOT reset the backoff
        // clock AND must signal "do not attempt now" — this is the gate that
        // stops frequent saves from hammering a dead queue.
        assert!(
            !store.enqueue(dev(1), &note("a.md"), 1000).unwrap(),
            "re-enqueue inside the backoff window must not trigger an attempt"
        );
        assert!(store.due(1000).is_empty());
        assert_eq!(store.len(), 1);

        // Once the backoff has elapsed, a re-enqueue signals "attempt now"
        // again (without resetting the entry).
        assert!(
            store.enqueue(dev(1), &note("a.md"), 31_000).unwrap(),
            "re-enqueue after the backoff window should attempt"
        );
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn remove_peer_drops_only_that_peers_intents() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        store.enqueue(dev(1), &note("b.md"), 0).unwrap();
        store.enqueue(dev(2), &note("c.md"), 0).unwrap();

        assert_eq!(store.remove_peer(dev(1)).unwrap(), 2);
        assert_eq!(store.len(), 1);
        assert_eq!(store.due(0), vec![(dev(2), note("c.md"))]);
        // Idempotent.
        assert_eq!(store.remove_peer(dev(1)).unwrap(), 0);

        // Survives a reload.
        assert_eq!(load(dir.path()).len(), 1);
    }

    #[test]
    fn clear_drops_everything() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        store.enqueue(dev(2), &note("c.md"), 0).unwrap();
        store.clear().unwrap();
        assert!(store.is_empty());
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn record_failure_advances_backoff() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();

        store.record_failure(dev(1), &note("a.md"), 0).unwrap(); // count=1 → +30s
        assert!(store.due(29_999).is_empty());
        assert_eq!(store.due(30_000).len(), 1);

        store.record_failure(dev(1), &note("a.md"), 30_000).unwrap(); // count=2 → +60s
        assert!(store.due(89_999).is_empty());
        assert_eq!(store.due(90_000).len(), 1);
    }

    #[test]
    fn is_due_tracks_removal_and_backoff() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        assert!(!store.is_due(dev(1), &note("a.md"), 0), "absent = not due");
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        assert!(store.is_due(dev(1), &note("a.md"), 0));
        store.record_failure(dev(1), &note("a.md"), 0).unwrap(); // +30s
        assert!(!store.is_due(dev(1), &note("a.md"), 29_999), "backed off");
        assert!(store.is_due(dev(1), &note("a.md"), 30_000));
        store.remove(dev(1), &note("a.md")).unwrap();
        assert!(!store.is_due(dev(1), &note("a.md"), 60_000), "delivered");
    }

    #[test]
    fn remove_clears_entry() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        assert!(store.remove(dev(1), &note("a.md")).unwrap());
        assert!(!store.remove(dev(1), &note("a.md")).unwrap()); // idempotent
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn reap_drops_expired_entries() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("old.md"), 0).unwrap();
        store.enqueue(dev(2), &note("new.md"), 1_000_000).unwrap();

        // Cutoff at 500_000: the entry last enqueued at 0 is expired.
        let reaped = store.reap(500_000);
        assert_eq!(reaped, 1);
        assert_eq!(store.len(), 1);
        assert_eq!(store.due(1_000_000), vec![(dev(2), note("new.md"))]);
    }

    #[test]
    fn re_enqueue_refreshes_ttl_anchor() {
        // A note that's been failing to deliver for a long time (near the
        // TTL) but is edited again must NOT be reaped on its stale original
        // timestamp — the fresh enqueue keeps it alive for another window.
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        store.record_failure(dev(1), &note("a.md"), 0).unwrap(); // anchor stays at 0

        // User edits the same note again much later.
        let fresh = 1_000_000;
        store.enqueue(dev(1), &note("a.md"), fresh).unwrap();

        // A reap whose cutoff would have dropped the ORIGINAL t=0 anchor must
        // now KEEP the entry — the re-enqueue refreshed the anchor to `fresh`.
        assert_eq!(
            store.reap(fresh - 1),
            0,
            "fresh re-enqueue must reset the TTL anchor"
        );
        assert_eq!(store.len(), 1);

        // …and it's still reapable once the cutoff passes the refreshed anchor.
        assert_eq!(store.reap(fresh + 1), 1);
        assert!(store.is_empty());
    }

    #[test]
    fn pending_by_peer_counts() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 0).unwrap();
        store.enqueue(dev(1), &note("b.md"), 0).unwrap();
        store.enqueue(dev(2), &note("c.md"), 0).unwrap();
        let by_peer = store.pending_by_peer();
        assert_eq!(by_peer.get(&[1; 16]), Some(&2));
        assert_eq!(by_peer.get(&[2; 16]), Some(&1));
    }

    #[test]
    fn rejects_wrong_version() {
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bogus = Envelope {
            version: 99,
            entries: vec![],
        };
        std::fs::write(&path, postcard::to_allocvec(&bogus).unwrap()).unwrap();
        assert!(OutboxStore::load(dir.path()).is_err());
    }

    #[test]
    fn every_enqueue_takes_a_fresh_generation() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 100).unwrap();
        let g1 = store.generation(dev(1), &note("a.md")).unwrap();
        store.enqueue(dev(1), &note("a.md"), 200).unwrap();
        let g2 = store.generation(dev(1), &note("a.md")).unwrap();
        assert_ne!(g1, g2, "a re-enqueue of the same intent bumps it");
        assert_eq!(store.generation(dev(1), &note("missing.md")), None);
    }

    /// Final-audit MEDIUM: a successful push settles only the generation it
    /// snapshotted. A newer enqueue keeps the intent, due now, backoff reset.
    #[test]
    fn settle_keeps_an_intent_a_newer_enqueue_superseded() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 100).unwrap();
        store.record_failure(dev(1), &note("a.md"), 100).unwrap();
        let pushed = store.generation(dev(1), &note("a.md")).unwrap();
        store.enqueue(dev(1), &note("a.md"), 150).unwrap(); // newer edit

        let outcome = store
            .remove_if_generation(dev(1), &note("a.md"), pushed, 200)
            .unwrap();
        assert_eq!(outcome, SettleOutcome::Superseded);
        assert!(store.is_due(dev(1), &note("a.md"), 200), "due now");
        assert_eq!(store.entries.values().next().unwrap().attempt_count, 0);

        let newer = store.generation(dev(1), &note("a.md")).unwrap();
        let outcome = store
            .remove_if_generation(dev(1), &note("a.md"), newer, 300)
            .unwrap();
        assert_eq!(outcome, SettleOutcome::Removed);
        assert!(store.is_empty());
        let outcome = store
            .remove_if_generation(dev(1), &note("a.md"), newer, 400)
            .unwrap();
        assert_eq!(outcome, SettleOutcome::Absent);
        // The settled state is what was persisted.
        assert!(load(dir.path()).is_empty());
    }

    /// Generations are store-wide, never per entry: an intent removed and
    /// re-enqueued can't be cleared by a stale push of the old one.
    #[test]
    fn settle_is_not_fooled_by_remove_then_reenqueue() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 100).unwrap();
        let old = store.generation(dev(1), &note("a.md")).unwrap();
        assert!(store.remove(dev(1), &note("a.md")).unwrap());
        store.enqueue(dev(1), &note("a.md"), 200).unwrap();
        let outcome = store
            .remove_if_generation(dev(1), &note("a.md"), old, 300)
            .unwrap();
        assert_eq!(outcome, SettleOutcome::Superseded);
        assert_eq!(store.len(), 1);
    }

    /// The generation is in memory only, so the on-disk layout is unchanged:
    /// a file written by builds before it loads (with fresh generations), and
    /// a file written now still decodes with the old layout (downgrade-safe).
    #[test]
    fn generation_does_not_change_the_file_format() {
        #[derive(Serialize, Deserialize)]
        struct OldEntry {
            device_id: [u8; 16],
            note_path: String,
            last_enqueued_at_millis: u64,
            attempt_count: u32,
            next_retry_at_millis: u64,
        }
        #[derive(Serialize, Deserialize)]
        struct OldEnvelope {
            version: u16,
            entries: Vec<OldEntry>,
        }
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = OldEnvelope {
            version: OUTBOX_FILE_VERSION,
            entries: vec![OldEntry {
                device_id: [3; 16],
                note_path: "old.md".into(),
                last_enqueued_at_millis: 10,
                attempt_count: 2,
                next_retry_at_millis: 20,
            }],
        };
        std::fs::write(&path, postcard::to_allocvec(&old).unwrap()).unwrap();

        let mut store = load(dir.path());
        assert_eq!(store.due(20), vec![(dev(3), note("old.md"))]);
        assert!(store.generation(dev(3), &note("old.md")).is_some());

        store.enqueue(dev(4), &note("new.md"), 30).unwrap(); // rewrites the file
        let back: OldEnvelope = postcard::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.entries[0].attempt_count, 2);
    }

    #[test]
    fn survives_simulated_crash_via_reload() {
        // Write-ahead durability: enqueue, drop the store (simulating a
        // crash before delivery), reload from disk — the intent is still
        // there and due.
        let dir = tempdir().unwrap();
        {
            let mut store = load(dir.path());
            store.enqueue(dev(7), &note("crash.md"), 100).unwrap();
        } // store dropped — only the on-disk file remains
        let reloaded = load(dir.path());
        assert_eq!(reloaded.due(100), vec![(dev(7), note("crash.md"))]);
    }

    // ── F5: out-of-order uploads ─────────────────────────────────────────

    #[test]
    fn f5_revisions_only_go_up() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        let mut last = 0;
        for now in [1_000, 1_000, 1_000, 5_000, 4_000, 4_000, 6_000_000] {
            let r = store.next_revision(now, 0).unwrap();
            assert!(r > last, "{r} must exceed {last} (now = {now})");
            assert!(r >= now, "never below the clock");
            last = r;
        }
    }

    /// The revision must survive a restart AND a backwards clock jump: the
    /// first revision after reloading is above everything handed out before,
    /// even when the clock now reads far less than it did.
    #[test]
    fn f5_revision_survives_restart_and_a_backwards_clock_jump() {
        let dir = tempdir().unwrap();
        let before = {
            let mut store = load(dir.path());
            let mut last = 0;
            for _ in 0..5 {
                last = store.next_revision(10_000_000, 0).unwrap();
            }
            last
        };
        // Restart with the clock hours behind.
        let mut store = load(dir.path());
        let after = store.next_revision(1_000, 0).unwrap();
        assert!(
            after > before,
            "{after} must exceed {before} after a restart"
        );
        // And a clock that goes backwards while running.
        let again = store.next_revision(500, 0).unwrap();
        assert!(again > after);
    }

    /// Hand-out within one lease window costs no disk write: the file is
    /// rewritten only when a revision passes the persisted ceiling.
    #[test]
    fn f5_the_ceiling_is_persisted_before_a_revision_is_used() {
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        let mut store = load(dir.path());
        let first = store.next_revision(1_000_000, 0).unwrap();
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        let on_disk = |path: &std::path::Path| {
            let bytes = std::fs::read(path).unwrap();
            let (_, rest) = postcard::take_from_bytes::<Envelope>(&bytes).unwrap();
            postcard::from_bytes::<Trailer>(rest)
                .unwrap()
                .revision_ceiling
        };
        assert!(
            on_disk(&path) >= first,
            "durable before the revision is returned"
        );
        // A burst inside the lease: no rewrite, ceiling unchanged.
        let ceiling = on_disk(&path);
        for i in 1..=50 {
            let r = store.next_revision(1_000_000, 0).unwrap();
            assert_eq!(r, first + i);
            assert!(r <= ceiling);
        }
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), stamp);
        // Past the lease: persisted again, still ahead of what was used.
        let far = store
            .next_revision(first + REVISION_LEASE + 10_000, 0)
            .unwrap();
        assert!(on_disk(&path) >= far);
    }

    /// If the write fails, no revision is handed out and nothing is half-set:
    /// a retry once the disk works again still returns a sane, higher value.
    #[test]
    fn f5_a_failed_persist_hands_out_nothing() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        let first = store.next_revision(1_000_000, 0).unwrap();
        // Block the next write: a directory where the temp file must go.
        let tmp = outbox_file(dir.path()).with_extension("bin.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let past_lease = first + REVISION_LEASE * 2;
        assert!(store.next_revision(past_lease, 0).is_err());
        std::fs::remove_dir(&tmp).unwrap();
        let retry = store.next_revision(past_lease, 0).unwrap();
        assert_eq!(retry, past_lease, "the failed call consumed nothing");
        assert!(load(dir.path()).next_revision(0, 0).unwrap() > retry);
    }

    /// A floor (the revision the server says it holds) lifts the next
    /// revision above it, whatever the clock and counter say.
    #[test]
    fn f5_a_floor_lifts_the_revision_above_the_one_the_server_holds() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        let r = store.next_revision(1_000, 9_999_999).unwrap();
        assert_eq!(r, 10_000_000);
        assert!(store.next_revision(1_000, 0).unwrap() > r);
    }

    /// `reset_docstore` clears the outbox; revisions must never go backwards
    /// because of it.
    #[test]
    fn f5_clearing_the_outbox_keeps_the_revision_high_water() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 1).unwrap();
        let r = store.next_revision(5_000_000, 0).unwrap();
        store.clear().unwrap();
        store.remove_peer(dev(1)).unwrap();
        let mut reloaded = load(dir.path());
        assert!(reloaded.next_revision(1, 0).unwrap() > r);
    }

    /// Layout compatibility, both ways: a file written before the trailer
    /// existed loads (high-water 0), and a file written now still decodes as
    /// the old envelope (downgrade keeps the intents).
    #[test]
    fn f5_the_trailer_keeps_the_file_readable_both_ways() {
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        // A file exactly as the previous build wrote it: envelope only.
        let old = Envelope {
            version: OUTBOX_FILE_VERSION,
            entries: vec![OutboxEntry {
                device_id: [3; 16],
                note_path: "old.md".into(),
                last_enqueued_at_millis: 10,
                attempt_count: 0,
                next_retry_at_millis: 10,
                generation: 0,
            }],
        };
        std::fs::write(&path, postcard::to_allocvec(&old).unwrap()).unwrap();
        let mut store = load(dir.path());
        assert_eq!(store.due(10), vec![(dev(3), note("old.md"))]);
        assert_eq!(store.revision_ceiling, 0);
        let r = store.next_revision(42, 0).unwrap();
        assert_eq!(r, 42);
        // The rewritten file (now with a trailer) still reads as the old layout.
        let back: Envelope = postcard::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.entries.len(), 1);
        assert_eq!(load(dir.path()).len(), 1);
    }

    #[test]
    fn f5_an_unreadable_trailer_does_not_cost_the_outbox() {
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        let mut store = load(dir.path());
        store.enqueue(dev(1), &note("a.md"), 1).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        // Cut the file right after the envelope and put a torn trailer (a
        // varint that never ends) in its place.
        let envelope_len = {
            let (_, rest) = postcard::take_from_bytes::<Envelope>(&bytes).unwrap();
            bytes.len() - rest.len()
        };
        bytes.truncate(envelope_len);
        bytes.extend_from_slice(&[0xFF; 3]);
        std::fs::write(&path, &bytes).unwrap();
        let reloaded = load(dir.path());
        assert_eq!(reloaded.len(), 1, "the intents survive");
        assert_eq!(reloaded.revision_ceiling, 0);
    }

    const F3_NFC: &str = "caf\u{e9}.md";
    const F3_NFD: &str = "cafe\u{301}.md";

    /// F3: two spellings of one name are ONE intent: the second enqueue finds
    /// the first (and its backoff), and every accessor takes either spelling.
    #[test]
    fn f3_two_spellings_are_one_intent() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        assert!(store.enqueue(dev(1), &note(F3_NFD), 1000).unwrap());
        store.record_failure(dev(1), &note(F3_NFC), 1000).unwrap();
        assert!(
            !store.enqueue(dev(1), &note(F3_NFC), 1000).unwrap(),
            "the other spelling found the same intent, still inside its backoff"
        );
        assert_eq!(store.len(), 1);
        assert!(store.generation(dev(1), &note(F3_NFD)).is_some());
        assert_eq!(store.due(10_000_000), vec![(dev(1), note(F3_NFC))]);
        let reloaded = load(dir.path());
        assert_eq!(reloaded.due(10_000_000), vec![(dev(1), note(F3_NFC))]);
    }

    /// F3 migration: an outbox written with the raw spelling holds the same
    /// (peer, note) twice. It loads as ONE canonical intent due EARLIEST, with
    /// the latest enqueue as its TTL anchor, and the file is rewritten.
    #[test]
    fn f3_a_file_with_mixed_spellings_loads_canonical_and_merges_earliest_due() {
        let dir = tempdir().unwrap();
        let path = outbox_file(dir.path());
        let entry = |note_path: &str, enqueued: u64, attempts: u32, due: u64| OutboxEntry {
            device_id: dev(1).0,
            note_path: note_path.into(),
            last_enqueued_at_millis: enqueued,
            attempt_count: attempts,
            next_retry_at_millis: due,
            generation: 0,
        };
        let env = Envelope {
            version: OUTBOX_FILE_VERSION,
            entries: vec![
                entry(F3_NFD, 100, 3, 5_000),
                entry(F3_NFC, 900, 1, 2_000),
                entry("plain.md", 50, 0, 50),
            ],
        };
        std::fs::write(&path, postcard::to_allocvec(&env).unwrap()).unwrap();

        let store = load(dir.path());
        assert_eq!(store.len(), 2, "the two spellings merged");
        let key = OutboxStore::key(dev(1), &note(F3_NFD));
        assert_eq!(key.1, F3_NFC);
        let merged = &store.entries[&key];
        assert_eq!(merged.next_retry_at_millis, 2_000, "earliest due wins");
        assert_eq!(merged.attempt_count, 1, "the earliest-due entry's backoff");
        assert_eq!(
            merged.last_enqueued_at_millis, 900,
            "latest enqueue anchors the TTL"
        );
        assert_eq!(merged.note_path, F3_NFC);
        assert!(store.is_due(dev(1), &note(F3_NFD), 2_000));

        // The file was rewritten canonically (reloads with no raw spelling).
        let on_disk: Envelope = postcard::take_from_bytes(&std::fs::read(&path).unwrap())
            .unwrap()
            .0;
        assert!(on_disk.entries.iter().all(|e| e.note_path != F3_NFD));
        assert_eq!(on_disk.entries.len(), 2);
    }

    // ── G-C (audit F5-1): the revision is never taken from a value no clock ──
    // ── could have produced ───────────────────────────────────────────────────

    const GC_NOW: u64 = 1_800_000_000_000; // a plausible "now" in unix ms
    const GC_HOUR: u64 = 60 * 60 * 1000;

    /// The trailer value currently on disk.
    fn gc_ceiling_on_disk(dir: &std::path::Path) -> u64 {
        let bytes = std::fs::read(outbox_file(dir)).unwrap();
        let (_, rest) = postcard::take_from_bytes::<Envelope>(&bytes).unwrap();
        postcard::from_bytes::<Trailer>(rest)
            .unwrap()
            .revision_ceiling
    }

    /// An `outbox.bin` whose trailer holds `ceiling`, with one intent.
    fn gc_write_file_with_ceiling(dir: &std::path::Path, ceiling: u64) {
        let env = Envelope {
            version: OUTBOX_FILE_VERSION,
            entries: vec![OutboxEntry {
                device_id: [3; 16],
                note_path: "keep.md".into(),
                last_enqueued_at_millis: 10,
                attempt_count: 0,
                next_retry_at_millis: 10,
                generation: 0,
            }],
        };
        let mut bytes = postcard::to_allocvec(&env).unwrap();
        bytes.extend(
            postcard::to_allocvec(&Trailer {
                revision_ceiling: ceiling,
            })
            .unwrap(),
        );
        std::fs::write(outbox_file(dir), bytes).unwrap();
    }

    /// A revision the server reports that no clock could have produced is
    /// refused, and refusing it changes NOTHING: not the counter, not the file.
    #[test]
    fn gc_an_implausible_floor_is_refused_and_changes_nothing() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        let first = store.next_revision(GC_NOW, 0).unwrap();
        assert_eq!(first, GC_NOW);
        let ceiling = gc_ceiling_on_disk(dir.path());

        for floor in [
            u64::MAX,
            u64::MAX - 1,
            REVISION_HARD_LIMIT,
            REVISION_HARD_LIMIT - 1,
            GC_NOW + MAX_REVISION_LEAD_MS + 1,
            GC_NOW + 10 * MAX_REVISION_LEAD_MS,
        ] {
            assert!(
                store.next_revision(GC_NOW, floor).is_err(),
                "floor {floor} must be refused"
            );
            assert_eq!(store.last_revision, first, "floor {floor}: counter moved");
            assert_eq!(
                store.revision_ceiling, ceiling,
                "floor {floor}: ceiling moved"
            );
            assert_eq!(
                gc_ceiling_on_disk(dir.path()),
                ceiling,
                "floor {floor}: persisted"
            );
        }
        // The next revisions are exactly what they would have been.
        assert_eq!(store.next_revision(GC_NOW, 0).unwrap(), first + 1);
        assert_eq!(store.next_revision(GC_NOW, 0).unwrap(), first + 2);
        assert!(
            OutboxStore::load_at(dir.path(), GC_NOW)
                .unwrap()
                .next_revision(GC_NOW, 0)
                .unwrap()
                > first + 2
        );
    }

    /// The self-heal still works for a floor a clock could have produced: a
    /// reinstall after the clock ran an hour (or, at the limit, a year) ahead.
    #[test]
    fn gc_a_plausible_floor_still_lifts_the_revision_above_it_and_is_persisted() {
        for ahead in [GC_HOUR, 30 * 24 * GC_HOUR, MAX_REVISION_LEAD_MS] {
            let dir = tempdir().unwrap();
            let mut store = load(dir.path());
            let floor = GC_NOW + ahead;
            let r = store.next_revision(GC_NOW, floor).unwrap();
            assert_eq!(r, floor + 1, "ahead = {ahead}");
            assert!(gc_ceiling_on_disk(dir.path()) >= r, "persisted before use");
            assert!(store.next_revision(GC_NOW, 0).unwrap() > r);
            // And a restart goes on above it.
            assert!(
                OutboxStore::load_at(dir.path(), GC_NOW)
                    .unwrap()
                    .next_revision(GC_NOW, 0)
                    .unwrap()
                    > r
            );
        }
    }

    #[test]
    fn gc_the_plausibility_line_is_the_clock_plus_a_year() {
        assert!(revision_is_plausible(GC_NOW, 0));
        assert!(revision_is_plausible(GC_NOW, GC_NOW));
        assert!(revision_is_plausible(GC_NOW, GC_NOW + MAX_REVISION_LEAD_MS));
        assert!(!revision_is_plausible(
            GC_NOW,
            GC_NOW + MAX_REVISION_LEAD_MS + 1
        ));
        assert!(!revision_is_plausible(GC_NOW, u64::MAX));
        // The absolute limit holds whatever the clock reads.
        assert!(!revision_is_plausible(u64::MAX, REVISION_HARD_LIMIT));
        assert!(!revision_is_plausible(u64::MAX, u64::MAX));
        assert!(revision_is_plausible(u64::MAX, REVISION_HARD_LIMIT - 1));
    }

    /// Fail closed, never saturate: once the counter itself is near the top of
    /// the range nothing is handed out (the old `saturating_add` returned the
    /// SAME revision forever, which the queue server reads as "replace").
    #[test]
    fn gc_the_counter_fails_closed_instead_of_saturating() {
        let dir = tempdir().unwrap();
        let mut store = load(dir.path());
        let ok = store.next_revision(GC_NOW, 0).unwrap();
        for last in [
            REVISION_HARD_LIMIT - 1,
            REVISION_HARD_LIMIT,
            u64::MAX - 1,
            u64::MAX,
        ] {
            store.last_revision = last;
            let before = (store.revision_ceiling, gc_ceiling_on_disk(dir.path()));
            for _ in 0..3 {
                assert!(
                    store.next_revision(GC_NOW, 0).is_err(),
                    "last = {last}: a revision was handed out"
                );
            }
            assert_eq!(store.last_revision, last);
            assert_eq!(
                (store.revision_ceiling, gc_ceiling_on_disk(dir.path())),
                before,
                "last = {last}: state changed"
            );
        }
        // A clock that reads absurdly high is refused the same way.
        store.last_revision = ok;
        assert!(store.next_revision(REVISION_HARD_LIMIT, 0).is_err());
        assert_eq!(store.last_revision, ok);
        assert_eq!(store.next_revision(GC_NOW, 0).unwrap(), ok + 1);
    }

    /// A high-water mark in the file that no clock could have produced (written
    /// by a build without the plausibility check, or damaged) is clamped on
    /// load: revisions restart from the clock, the file is fixed at once and the
    /// intents survive. A real one (even an hour ahead) is kept.
    #[test]
    fn gc_a_garbage_trailer_from_a_previous_run_is_clamped_on_load() {
        for garbage in [
            u64::MAX,
            u64::MAX - 1,
            REVISION_HARD_LIMIT,
            REVISION_HARD_LIMIT - 1,
            1u64 << 60,
            GC_NOW + 5 * MAX_REVISION_LEAD_MS,
        ] {
            let dir = tempdir().unwrap();
            gc_write_file_with_ceiling(dir.path(), garbage);
            let mut store = OutboxStore::load_at(dir.path(), GC_NOW).unwrap();
            assert_eq!(store.revision_ceiling, 0, "garbage {garbage}");
            assert_eq!(store.last_revision, 0, "garbage {garbage}");
            assert_eq!(store.len(), 1, "the intent survives");
            assert_eq!(
                gc_ceiling_on_disk(dir.path()),
                0,
                "garbage {garbage}: the file was fixed on load"
            );
            let r = store.next_revision(GC_NOW, 0).unwrap();
            assert_eq!(r, GC_NOW, "garbage {garbage}: back on the clock");
            assert!(
                OutboxStore::load_at(dir.path(), GC_NOW)
                    .unwrap()
                    .next_revision(GC_NOW, 0)
                    .unwrap()
                    > r,
                "garbage {garbage}: and it stays monotone across the next restart"
            );
        }

        // A real high-water mark is left alone, even an hour ahead of the clock
        // (and one lease ahead of the revisions it covers).
        for real in [0, GC_NOW, GC_NOW + GC_HOUR, GC_NOW + MAX_REVISION_LEAD_MS] {
            let dir = tempdir().unwrap();
            gc_write_file_with_ceiling(dir.path(), real);
            let store = OutboxStore::load_at(dir.path(), GC_NOW).unwrap();
            assert_eq!(store.revision_ceiling, real, "real {real} was clamped");
            assert_eq!(store.last_revision, real);
        }
    }

    /// Task 2: durable ambiguous-push markers (`TrailerV2`) survive restarts,
    /// normalize NFC/NFD spellings, clamp backwards clock jumps, and keep the
    /// `Envelope` + `Trailer` prefix readable by older builds.
    #[test]
    fn f5_ambiguous_push_survives_restart_and_stays_compatible_with_older_builds() {
        let dir = tempdir().unwrap();
        let peer = dev(7);
        let nfd = NotePath("cafe\u{301}.md".into());
        let nfc = NotePath("caf\u{e9}.md".into());
        let t0 = GC_NOW;

        {
            let mut store = OutboxStore::load_at(dir.path(), t0).unwrap();
            store.enqueue(peer, &nfd, t0).unwrap();
            let rev = store.next_revision(t0, 0).unwrap();
            assert!(rev >= t0);
            store.record_ambiguous(peer, &nfd, t0).unwrap();
            assert_eq!(
                store.ambiguous_remaining_ms(peer, &nfc, t0 + 5_000),
                Some(AMBIGUOUS_UPLOAD_WINDOW_MS - 5_000)
            );
        }

        // Older builds decode only Envelope (or Envelope + Trailer) cleanly!
        let raw = std::fs::read(outbox_file(dir.path())).unwrap();
        let (env, rest) = postcard::take_from_bytes::<Envelope>(&raw).unwrap();
        assert_eq!(env.entries.len(), 1);
        let (trailer, rest2) = postcard::take_from_bytes::<Trailer>(rest).unwrap();
        assert!(trailer.revision_ceiling >= t0);
        assert!(
            !rest2.is_empty(),
            "TrailerV2 present when ambiguous map non-empty"
        );

        // Reload after restart inside window: ambiguous mark is preserved!
        let reloaded = OutboxStore::load_at(dir.path(), t0 + 10_000).unwrap();
        assert_eq!(
            reloaded.ambiguous_remaining_ms(peer, &nfc, t0 + 10_000),
            Some(AMBIGUOUS_UPLOAD_WINDOW_MS - 10_000)
        );
        // Backwards clock jump after restart: clamped to AMBIGUOUS_UPLOAD_WINDOW_MS.
        let jumped_back = OutboxStore::load_at(dir.path(), t0 - 3_600_000).unwrap();
        assert_eq!(
            jumped_back.ambiguous_remaining_ms(peer, &nfc, t0 - 3_600_000),
            Some(AMBIGUOUS_UPLOAD_WINDOW_MS)
        );
        // Reload after expiry: pruned cleanly.
        let expired =
            OutboxStore::load_at(dir.path(), t0 + AMBIGUOUS_UPLOAD_WINDOW_MS + 1).unwrap();
        assert_eq!(
            expired.ambiguous_remaining_ms(peer, &nfc, t0 + AMBIGUOUS_UPLOAD_WINDOW_MS + 1),
            None
        );
    }
}

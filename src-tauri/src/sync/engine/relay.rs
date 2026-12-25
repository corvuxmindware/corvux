//! Pass news about a note from one live session to the others.
//!
//! Sync simulation finding (2026-12-12). Each session syncs a note only with
//! its own peer, and only when something marks the note dirty in THAT
//! session: a local edit, a reconnect, or a message from that peer. Two
//! gaps followed:
//!
//! - **Changed.** A change received from peer A was never offered to peer B
//!   until B's session was poked some other way. With three devices where A
//!   and B don't connect directly (a phone and a tablet both paired with a
//!   laptop), an edit on the phone reached the tablet only after a reconnect.
//! - **Replaced.** When our copy of a note is dropped or replaced (a lost
//!   history conflict), Automerge's sync state in every OTHER session still
//!   says those peers sent us their changes. They never send them again in
//!   that session, so the note stayed behind until a reconnect.
//!
//! A session reports the news; every other live session reacts: `Changed`
//! marks the note dirty (offer what we now hold), `Replaced` starts the
//! note's exchange over and asks that peer for its full copy (the peer resets
//! what it thinks it sent us when it gets the request).

use std::sync::{Arc, Weak};

use super::engine::SyncEngineInner;
use crate::sync::error::{EngineError, SyncError};
use crate::sync::identity::DeviceId;
use crate::sync::protocol::NotePath;

/// What happened to a note in one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoteNews {
    /// A peer's changes were applied to our copy.
    Changed,
    /// Our copy was dropped or replaced by another device's copy.
    Replaced,
}

/// A handle on the engine's live sessions. Weak: a session never keeps the
/// engine alive. The [`Default`] handle (tests only) reaches nobody and says so
/// ([`Relay::is_detached`]).
#[derive(Clone)]
pub(super) struct Relay {
    engine: Weak<SyncEngineInner>,
    /// Built without an engine ON PURPOSE: nobody can have deleted a note, so a
    /// renderer has no intent to respect. Only the test-only `Default` sets it;
    /// production handles come from [`Relay::new`] and it stays `false`.
    detached: bool,
}

#[cfg(test)]
impl Default for Relay {
    fn default() -> Self {
        Self {
            engine: Weak::new(),
            detached: true,
        }
    }
}

impl Relay {
    pub(super) fn new(inner: &Arc<SyncEngineInner>) -> Self {
        Self {
            engine: Arc::downgrade(inner),
            detached: false,
        }
    }

    /// Was this handle built without an engine on purpose? Never in production:
    /// a handle whose engine is gone is NOT detached, it is unable to tell (see
    /// [`Relay::delete_intents`]).
    pub(super) fn is_detached(&self) -> bool {
        self.detached
    }

    /// The engine's open user-delete intents, for a session's renderer: it must
    /// not bring back a note whose delete is not committed yet (`peer::
    /// render_received`). `None` = the engine behind this handle is gone (a
    /// session outlives its engine only while stopping). A renderer then cannot
    /// tell whether the user deleted the note, so it must NOT read `None` as "no
    /// delete is open": it writes nothing and keeps the journal entry (audit
    /// round D, F5; `reconcile_doc_to_roost_inner`).
    pub(super) fn delete_intents(
        &self,
    ) -> Option<Arc<crate::sync::store::delete_intent_store::DeleteIntents>> {
        self.engine
            .upgrade()
            .map(|inner| inner.delete_intents.clone())
    }

    /// The collisions among `collisions` (a COMPLETE listing's worth) that the
    /// user has not been told about yet, and forget the warnings of those that
    /// are gone: the once-per-collision gate the scan uses, for a session that
    /// has no engine in hand (the SAF bootstrap seed). A handle that reaches no
    /// engine (tests) has told nobody, so every collision is news.
    pub(super) fn unreported_name_collisions<'a>(
        &self,
        collisions: &'a [super::note_name::NameCollision],
    ) -> Vec<&'a super::note_name::NameCollision> {
        let Some(inner) = self.engine.upgrade() else {
            return collisions.iter().collect();
        };
        let fresh: Vec<_> = collisions
            .iter()
            .filter(|c| inner.name_warnings.first_time(&c.identity))
            .collect();
        let still: std::collections::HashSet<String> =
            collisions.iter().map(|c| c.identity.clone()).collect();
        inner.name_warnings.retain_only(&still);
        fresh
    }

    /// GE-3: a live session just settled `note`'s pending render (wrote or
    /// decided it). Forget any backoff the supervisor recorded for it.
    pub(super) fn render_settled(&self, note: &NotePath) {
        if let Some(inner) = self.engine.upgrade() {
            inner.render_backoff.settled(note);
        }
    }

    /// Tell every live session except the one with `from` about `path`.
    /// Never waits on a session: a full control channel falls back to the
    /// live-pending set, which the reconnect supervisor redelivers every tick
    /// (as a re-mark, so a dropped `Replaced` degrades to `Changed`).
    pub(super) async fn tell_others(&self, from: DeviceId, path: &NotePath, news: NoteNews) {
        let Some(inner) = self.engine.upgrade() else {
            return;
        };
        let full: Vec<DeviceId> = {
            let peers = inner.peers.read().await;
            peers
                .values()
                .filter(|handle| handle.device_id != from)
                .filter_map(|handle| {
                    let sent = match news {
                        NoteNews::Changed => handle.send_mark_dirty(path.clone()),
                        NoteNews::Replaced => handle.send_resync(path.clone()),
                    };
                    match sent {
                        Err(SyncError::Engine(EngineError::ChannelFull)) => Some(handle.device_id),
                        _ => None,
                    }
                })
                .collect()
        };
        if full.is_empty() {
            return;
        }
        let mut pending = inner.live_pending.lock().await;
        for device in full {
            pending.entry(device).or_default().insert(path.clone());
        }
    }
}

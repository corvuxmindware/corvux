//! Engine orchestration.
//!
//! The engine owns:
//! - The Tokio runtime tasks for the listen socket and per-peer connections.
//! - The shared `DocStore` + `PeerStore`.
//! - A channel for the file-watcher thread to push local changes into.
//! - The status-event broadcaster for the frontend UI.
//!
//! Submodules:
//! - [`engine`]  — `SyncEngine` orchestrator + lifecycle methods.
//! - [`state`]   — UI/event types (`PeerConnectionState`, `SyncEvent`, ...).
//! - [`accept`]  — TCP accept loop + per-incoming handshake task.
//! - [`util`]    — stateless helpers (time, roost-name decoding, ...).
//! - [`watcher`] — filesystem watcher that emits `LocalChange`s.
//! - [`peer`]    — per-connection state machine (handshake → sync loop).
//! - [`session_io`] — one session's reader task, writer task and send queue.
//! - [`note_locks`] — per-note guard serializing each note's commit+disk.
//! - [`note_name`] — note identity (NFC) vs the exact on-disk name; the alias-aware roost handle.
//! - [`disk_seen`] — evidence a note's file was on disk (gates inferred tombstones).
//! - [`removal_guard`] — mass-missing breaker: suppresses inferred deletes when the roost looks gone.

mod accept;
#[cfg(test)]
mod cold_restart_tests;
mod delete_intents;
mod dial;
mod disk_seen;
#[allow(clippy::module_inception)]
pub mod engine;
mod fanout;
mod lan_hint;
mod note_locks;
pub(crate) mod note_name;
mod outbox;
pub mod peer;
mod policy;
mod poll_watcher;
mod queue_ops;
mod relay;
mod removal_guard;
mod render_backoff;
mod scan;
mod session_io;
#[cfg(test)]
mod sim_tests;
mod startup;
pub mod state;
mod util;
#[cfg(test)]
mod version_gate_tests;
pub mod watcher;

pub use engine::SyncEngine;
pub use fanout::EditorSave;
pub use state::{PeerConnectionState, SyncEvent, SyncStatus};

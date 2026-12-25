//! The user-delete flow shared by `delete_file`, `delete_folder`, `rename_file`
//! and `move_entry` (review finding 2, 2026-12-13).
//!
//! A note that leaves its path (trashed, or renamed / moved away) must be
//! recorded as a CRDT tombstone, or the startup recovery pass renders it back
//! from its still-live doc. The file move and the tombstone commit cannot be one
//! atomic step, so the flow orders them so that a failure or a crash anywhere in
//! between is recoverable:
//!
//! 1. save a durable delete intent (`sync::store::delete_intent_store`). If that
//!    fails, STOP: the file is untouched and the user sees an error;
//! 2. move the file (the caller's `op`);
//! 3. commit the tombstones through the engine, under each note's lock;
//! 4. drop the intents that were settled.
//!
//! With sync OFF there is no engine, but a roost that synced before still has a
//! DocStore the next sync start would recover the note from. The intent is
//! written all the same (into the roost's sync state dir) and settled by the
//! engine at its next start. A roost that never synced has no DocStore and needs
//! no intent.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use crate::roostfs::RoostFs;
use crate::sync::protocol::NotePath;
use crate::sync::store::delete_intent_store::{state_dir_has_docstore, DeleteIntents, IntentGuard};

use super::sync::SyncEngineState;

/// The roost's EXISTING sync state dir (`<app data>/vaults/<id>/sync`), for the
/// sync-OFF case: the one the ENGINE will read at its next start, if it holds a
/// DocStore, else `None`. Read-only on purpose (RF-6): this never writes a
/// `vault-id.bin` into the roost or creates a state dir for a roost that never
/// synced — no DocStore means nothing a delete could be resurrected from.
pub(super) fn sync_state_dir(app: &tauri::AppHandle, roost_root: &str) -> Option<PathBuf> {
    use tauri::Manager;
    let data = match app.path().app_data_dir() {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!(error = %e, "delete flow: the app data dir could not be resolved — no delete intent is written");
            return None;
        }
    };
    sync_state_dir_in(&data, roost_root)
}

/// [`sync_state_dir`] for an explicit app data dir (tests).
///
/// The directory comes from `paths::resolved_index_dir` — the SAME choice
/// `paths::roost_db_dir` makes for the engine — and is not "the first index dir
/// that holds a DocStore": an id dir and a legacy dir can both exist, the engine
/// reads only one of them, and an intent written into the other is never seen
/// (the 2026-12-13 audit, finding 4).
fn sync_state_dir_in(data: &std::path::Path, roost_root: &str) -> Option<PathBuf> {
    let dir = crate::paths::resolved_index_dir(data, roost_root)?.join("sync");
    state_dir_has_docstore(&dir).then_some(dir)
}

/// How one command records its deletes. Open it once per command, then run the
/// file operation through [`DeleteFlow::run`].
pub(super) struct DeleteFlow<'a> {
    sync_state: &'a SyncEngineState,
    /// `None`: this roost has no sync state (never synced), nothing to record.
    intents: Option<Arc<DeleteIntents>>,
}

impl<'a> DeleteFlow<'a> {
    /// The running engine's intent set, or — with sync off — the set in the
    /// roost's sync state dir if a DocStore exists there.
    pub(super) async fn open(
        sync_state: &'a SyncEngineState,
        state_dir_when_sync_is_off: impl FnOnce() -> Option<PathBuf>,
    ) -> DeleteFlow<'a> {
        let engine = sync_state.engine.lock().await.as_ref().cloned();
        let intents = match engine {
            Some(engine) => Some(engine.delete_intents()),
            None => state_dir_when_sync_is_off()
                .filter(|dir| state_dir_has_docstore(dir))
                .map(|dir| DeleteIntents::for_state_dir(&dir)),
        };
        DeleteFlow {
            sync_state,
            intents,
        }
    }

    /// Does this roost track deletes at all? (False = never synced.)
    pub(super) fn tracks_deletes(&self) -> bool {
        self.intents.is_some()
    }

    /// Run `op` (the file move) for the notes in `note_rels` (roost-relative,
    /// markdown only) with the intent saved first. `Err` from here means either
    /// the intent could not be saved (nothing was touched) or `op` failed.
    pub(super) async fn run<F>(
        &self,
        backend: &Arc<dyn RoostFs>,
        note_rels: &[String],
        op: F,
    ) -> Result<(), String>
    where
        F: Future<Output = Result<(), String>>,
    {
        let notes: Vec<NotePath> = note_rels
            .iter()
            .map(|rel| NotePath::canonical(rel.replace('\\', "/")))
            .collect();
        let Some(intents) = self.intents.as_ref().filter(|_| !notes.is_empty()) else {
            return op.await;
        };
        // (1) Intent first. If it cannot be saved the file is left exactly as it
        // is and the user is told.
        let guard = intents.begin(&notes).map_err(|e| {
            format!("Couldn't record this delete for sync, so nothing was deleted: {e}")
        })?;
        // (2) The file move.
        if let Err(e) = op.await {
            abandon_untouched(backend, &guard, &notes).await;
            return Err(e);
        }
        // (3)+(4) Tombstones, then settle.
        self.commit(&guard, &notes).await;
        Ok(())
    }

    /// Hand the notes to the engine — but only to the engine of the SAME roost:
    /// a switch during the move would otherwise tombstone these paths in the new
    /// roost. No (matching) engine: the intents stay open and the engine that
    /// starts for this roost settles them (startup pass).
    async fn commit(&self, guard: &IntentGuard, notes: &[NotePath]) {
        let engine = self.sync_state.engine.lock().await.as_ref().cloned();
        if let Some(engine) = engine {
            if guard.is_of(&engine.delete_intents()) {
                engine.commit_user_deletes(guard, notes).await;
            }
        }
    }
}

/// The file operation failed: any note whose file is STILL there was never
/// deleted, so its intent can go now (it would be dropped at the next pass
/// anyway). A note whose file is gone (a half-done move) keeps its intent.
async fn abandon_untouched(backend: &Arc<dyn RoostFs>, guard: &IntentGuard, notes: &[NotePath]) {
    // The notes are canonical keys; a file kept under the decomposed spelling of
    // its name (NTFS, Linux) is found through the alias-aware handle, not by the
    // raw key, so its intent is dropped too (audit GB-6b).
    let fs = crate::sync::engine::note_name::AliasFs::borrowed(backend.as_ref());
    let mut untouched = Vec::new();
    for note in notes {
        if matches!(fs.exists(&note.0).await, Ok(true)) {
            untouched.push(note.clone());
        }
    }
    if let Err(e) = guard.settle(&untouched) {
        tracing::warn!(error = %e, "delete flow: could not drop the intents of notes that were not deleted (resolved at the next pass)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roostfs::native::NativeFs;
    use crate::sync::engine::SyncEngine;
    use crate::sync::identity::Identity;
    use crate::sync::transport::tcp_tls::TlsIdentity;
    use tempfile::TempDir;

    struct Fixture {
        roost: TempDir,
        app: TempDir,
        backend: Arc<dyn RoostFs>,
    }

    impl Fixture {
        fn new() -> Self {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let roost = TempDir::new().unwrap();
            let app = TempDir::new().unwrap();
            let backend: Arc<dyn RoostFs> = Arc::new(NativeFs::new(roost.path()));
            Self {
                roost,
                app,
                backend,
            }
        }

        fn state_dir(&self) -> PathBuf {
            self.app.path().join("sync-state")
        }

        fn engine(&self) -> SyncEngine {
            let identity = Arc::new(Identity::load_or_create(self.app.path()).unwrap());
            let tls = Arc::new(TlsIdentity::generate().unwrap());
            SyncEngine::new(
                self.roost.path().to_path_buf(),
                self.state_dir(),
                Some(self.backend.clone()),
                identity,
                tls,
                "test-device".into(),
            )
            .unwrap()
        }
    }

    fn state_with(engine: Option<SyncEngine>) -> SyncEngineState {
        let s = SyncEngineState::default();
        *s.engine.try_lock().unwrap() = engine;
        s
    }

    fn rels(r: &[&str]) -> Vec<String> {
        r.iter().map(|s| s.to_string()).collect()
    }

    /// Put a note in the roost AND in the engine's DocStore, the way a synced
    /// note is.
    async fn synced_note(fx: &Fixture, engine: &SyncEngine, rel: &str, text: &str) {
        if let Some((parent, _)) = rel.rsplit_once('/') {
            std::fs::create_dir_all(fx.roost.path().join(parent)).unwrap();
        }
        std::fs::write(fx.roost.path().join(rel), text).unwrap();
        engine
            .notify_local_write(NotePath(rel.into()), text.into())
            .await;
    }

    async fn is_deleted(engine: &SyncEngine, rel: &str) -> bool {
        engine
            .tombstone_state_for_test(&NotePath(rel.into()))
            .await
            .unwrap_or(false)
    }

    /// F2: step 1 fails -> nothing is touched and an error comes back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_failed_intent_save_trashes_nothing_and_reports_an_error() {
        let fx = Fixture::new();
        let engine = fx.engine();
        synced_note(&fx, &engine, "keep.md", "important").await;
        // Break the intent file: a DIRECTORY where the file goes makes every
        // atomic rewrite fail, deterministically, on every platform.
        std::fs::create_dir(fx.state_dir().join("delete_intents.bin")).unwrap();
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;

        let backend = fx.backend.clone();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let result = flow
            .run(&fx.backend, &rels(&["keep.md"]), async {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                backend.trash("keep.md").await.map_err(|e| e.to_string())
            })
            .await;

        let err = result.expect_err("a delete whose intent cannot be saved must fail");
        assert!(err.contains("nothing was deleted"), "got: {err}");
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "the file operation must not even start"
        );
        assert!(fx.roost.path().join("keep.md").exists(), "file untouched");
        assert!(!is_deleted(&engine, "keep.md").await);
    }

    /// F2: the normal path leaves no intent behind and the tombstone is in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_delete_commits_the_tombstone_and_settles_its_intent() {
        let fx = Fixture::new();
        let engine = fx.engine();
        synced_note(&fx, &engine, "gone.md", "bye").await;
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;
        let backend = fx.backend.clone();

        flow.run(&fx.backend, &rels(&["gone.md"]), async {
            backend.trash("gone.md").await.map_err(|e| e.to_string())
        })
        .await
        .unwrap();

        assert!(!fx.roost.path().join("gone.md").exists());
        assert!(is_deleted(&engine, "gone.md").await);
        assert!(engine.delete_intents().idle().is_empty(), "intent settled");
        // And recovery does not bring it back.
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!fx.roost.path().join("gone.md").exists());
    }

    /// F2: a failed file operation (nothing moved) leaves no stale intent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_failed_trash_keeps_the_note_and_drops_the_intent() {
        let fx = Fixture::new();
        let engine = fx.engine();
        synced_note(&fx, &engine, "stay.md", "still here").await;
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;

        let result = flow
            .run(&fx.backend, &rels(&["stay.md"]), async {
                Err::<(), String>("trash exploded".into())
            })
            .await;

        assert_eq!(result.unwrap_err(), "trash exploded");
        assert!(fx.roost.path().join("stay.md").exists());
        assert!(!is_deleted(&engine, "stay.md").await);
        assert!(engine.delete_intents().idle().is_empty());
    }

    /// F2: a tombstone commit that FAILS leaves the intent open, tells the user,
    /// and recovery keeps its hands off the note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_failed_commit_keeps_the_intent_and_recovery_skips_the_note() {
        let fx = Fixture::new();
        let engine = fx.engine();
        synced_note(&fx, &engine, "doomed.md", "text").await;
        let mut events = engine.events();
        // Block the tombstone's temp file so the DocStore save fails.
        std::fs::create_dir(fx.state_dir().join("docs/doomed.md.automerge.tmp")).unwrap();
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;
        let backend = fx.backend.clone();

        flow.run(&fx.backend, &rels(&["doomed.md"]), async {
            backend.trash("doomed.md").await.map_err(|e| e.to_string())
        })
        .await
        .expect("the file move succeeded; the sync failure is shown, not returned");

        assert!(
            !is_deleted(&engine, "doomed.md").await,
            "the commit really failed"
        );
        assert!(
            engine
                .delete_intents()
                .contains(&NotePath("doomed.md".into())),
            "intent stays open"
        );
        let mut told = false;
        while let Ok(ev) = events.try_recv() {
            told |= matches!(ev, crate::sync::engine::SyncEvent::NoteSyncFailed { ref path, .. } if path == "doomed.md");
        }
        assert!(told, "the user must be told");
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!fx.roost.path().join("doomed.md").exists(), "not restored");
    }

    /// F2: sync OFF but a DocStore exists -> the intent is written, and the NEXT
    /// engine start settles it instead of resurrecting the note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_delete_with_sync_off_is_not_undone_by_the_next_start() {
        let fx = Fixture::new();
        {
            // A previous session synced this roost.
            let engine = fx.engine();
            synced_note(&fx, &engine, "offline.md", "text").await;
        }
        // Sync is off now: no engine in the state.
        let state = state_with(None);
        let state_dir = fx.state_dir();
        let flow = DeleteFlow::open(&state, || Some(state_dir)).await;
        assert!(flow.tracks_deletes(), "a DocStore exists for this roost");
        let backend = fx.backend.clone();
        flow.run(&fx.backend, &rels(&["offline.md"]), async {
            backend.trash("offline.md").await.map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        drop(flow);

        // Sync starts again: startup order = resolve intents, then recover.
        let engine = fx.engine();
        assert!(engine
            .delete_intents()
            .contains(&NotePath("offline.md".into())));
        engine.resolve_delete_intents().await;
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!fx.roost.path().join("offline.md").exists());
        assert!(is_deleted(&engine, "offline.md").await);
    }

    /// F2: no engine and no DocStore -> no intent file at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_roost_that_never_synced_writes_no_intent() {
        let fx = Fixture::new();
        let state = state_with(None);
        let state_dir = fx.state_dir();
        let flow = DeleteFlow::open(&state, || Some(state_dir.clone())).await;
        assert!(!flow.tracks_deletes());
        std::fs::write(fx.roost.path().join("plain.md"), "x").unwrap();
        let backend = fx.backend.clone();
        flow.run(&fx.backend, &rels(&["plain.md"]), async {
            backend.trash("plain.md").await.map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        assert!(!fx.roost.path().join("plain.md").exists());
        assert!(
            !state_dir.join("delete_intents.bin").exists(),
            "nothing to protect: no sync state existed"
        );
    }

    /// F2: a folder of N notes is ONE intent batch (one write), all tombstoned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_folder_delete_tombstones_every_note_in_one_batch() {
        let fx = Fixture::new();
        let engine = fx.engine();
        let names: Vec<String> = (0..40).map(|i| format!("proj/sub/n{i}.md")).collect();
        for n in &names {
            synced_note(&fx, &engine, n, "body").await;
        }
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;
        let backend = fx.backend.clone();

        flow.run(&fx.backend, &names, async {
            backend
                .trash_expecting("proj", &names)
                .await
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();

        for n in &names {
            assert!(is_deleted(&engine, n).await, "{n} must be tombstoned");
        }
        assert!(engine.delete_intents().idle().is_empty());
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!fx.roost.path().join("proj").exists());
    }

    /// F2: rename = intent for the OLD path; after the move the old note is
    /// tombstoned and the new path syncs as a fresh note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_rename_tombstones_the_old_path_even_to_a_non_markdown_name() {
        let fx = Fixture::new();
        let engine = fx.engine();
        synced_note(&fx, &engine, "old.md", "text").await;
        synced_note(&fx, &engine, "other.md", "text2").await;
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;
        let backend = fx.backend.clone();

        // Markdown -> markdown.
        flow.run(&fx.backend, &rels(&["old.md"]), async {
            backend
                .rename("old.md", "new.md")
                .await
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        // Markdown -> a name sync does not track (the old gap: no tombstone).
        flow.run(&fx.backend, &rels(&["other.md"]), async {
            backend
                .rename("other.md", "other.txt")
                .await
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();

        assert!(is_deleted(&engine, "old.md").await);
        assert!(is_deleted(&engine, "other.md").await);
        assert_eq!(engine.recover_missing_files().await.unwrap(), 0);
        assert!(!fx.roost.path().join("old.md").exists());
        assert!(!fx.roost.path().join("other.md").exists());
    }

    /// F2: a command that outlives a roost switch must not tombstone its paths in
    /// the NEW roost's engine; the old roost's intents stay open for its engine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f2_a_delete_never_commits_into_another_roosts_engine() {
        let fx_a = Fixture::new();
        let fx_b = Fixture::new();
        let engine_a = fx_a.engine();
        let engine_b = fx_b.engine();
        synced_note(&fx_a, &engine_a, "x.md", "a's note").await;
        // The command opened its flow against A ...
        let state = state_with(Some(engine_a.clone()));
        let flow = DeleteFlow::open(&state, || None).await;
        let backend = fx_a.backend.clone();
        // ... and the roost switched to B while the file operation ran.
        let swap = async {
            *state.engine.lock().await = Some(engine_b.clone());
            backend.trash("x.md").await.map_err(|e| e.to_string())
        };
        flow.run(&fx_a.backend, &rels(&["x.md"]), swap)
            .await
            .unwrap();

        assert!(
            !is_deleted(&engine_b, "x.md").await,
            "B's store must never see A's delete"
        );
        assert!(
            engine_a.delete_intents().contains(&NotePath("x.md".into())),
            "A keeps the intent open for its own engine"
        );
        engine_a.resolve_delete_intents().await;
        assert!(is_deleted(&engine_a, "x.md").await);
    }

    /// Audit round A, finding 4: with no engine the flow writes its intents into
    /// the dir the engine WILL read, not into "the first index dir that holds a
    /// DocStore" (an id dir without sync state next to a legacy dir with one made
    /// the old rule pick the legacy dir the engine never reads).
    #[test]
    fn ga_the_flow_resolves_the_state_dir_the_engine_reads() {
        let data = TempDir::new().unwrap();
        let roost = TempDir::new().unwrap();
        let key = roost.path().display().to_string();
        // Never opened: nothing resolves.
        assert_eq!(sync_state_dir_in(data.path(), &key), None);

        // The id dir the engine uses, with and without sync state.
        let id = crate::sync::vault_id::ensure_vault_id_sync(roost.path()).unwrap();
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let id_dir = data.path().join("vaults").join(format!("id-{hex}"));
        std::fs::create_dir_all(&id_dir).unwrap();
        assert_eq!(
            sync_state_dir_in(data.path(), &key),
            None,
            "the engine's own dir holds no DocStore: nothing to protect"
        );
        // A DocStore without ownership evidence could belong to a backup's
        // original. Never put deletion intents in that ambiguous directory.
        std::fs::create_dir_all(id_dir.join("sync").join("docs")).unwrap();
        assert_eq!(sync_state_dir_in(data.path(), &key), None);
        let conflict = crate::paths::inspect_roost_identity(data.path(), &key)
            .unwrap()
            .unwrap();
        crate::paths::resolve_roost_identity(data.path(), &key, &conflict, true).unwrap();
        assert_eq!(
            sync_state_dir_in(data.path(), &key),
            Some(id_dir.join("sync"))
        );
    }

    /// GB-6b: a delete whose file move failed drops the intent of a note that is
    /// still there even when the file is kept under the DECOMPOSED spelling of
    /// its name (the intent is keyed by the canonical name; the raw key finds
    /// nothing on NTFS / Linux and used to leave the intent open).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gb_a_failed_trash_drops_the_intent_of_a_note_kept_under_its_decomposed_name() {
        let fx = Fixture::new();
        let engine = fx.engine();
        std::fs::write(fx.roost.path().join("cafe\u{301}.md"), "still here").unwrap();
        let state = state_with(Some(engine.clone()));
        let flow = DeleteFlow::open(&state, || None).await;

        let result = flow
            .run(&fx.backend, &rels(&["caf\u{e9}.md"]), async {
                Err::<(), String>("trash exploded".into())
            })
            .await;

        assert_eq!(result.unwrap_err(), "trash exploded");
        assert!(
            engine.delete_intents().idle().is_empty(),
            "the note was never deleted, so its intent must not stay open"
        );
    }
}

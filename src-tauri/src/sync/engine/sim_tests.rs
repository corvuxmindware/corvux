//! Sync simulation tests: whole engines over a misbehaving network.
//!
//! Each run builds 2–3 real `SyncEngine`s (real sessions, encryption,
//! DocStore, render journal, disk renders, startup replay + scan) joined by
//! simulated links (`transport::sim`) that split frames at random points,
//! delay reads, apply back-pressure and get cut mid-frame. A seeded random
//! workload then mixes:
//!
//! - **in-app edits**: read the file, append a unique token, write it and tell
//!   the engine (what the editor does);
//! - **edits by another app**: append a token straight to the file and tell
//!   nobody (another app, or iCloud delivering a change);
//! - **link cuts** and **reconnects**;
//! - **crashes**: stop the engine at whatever await it is in, then restart it
//!   on the same folders (journal replay + roost scan, like an app launch).
//!
//! Then the network heals (all links calm, full mesh) and five rules are
//! checked:
//!
//! 1. **Convergence** — every device holds the same notes with the same text.
//! 2. **Disk = doc** — every device's file shows exactly its note's text.
//! 3. **Nothing stuck** — no received change is still waiting to be written.
//! 4. **No lost edit** — every token ever appended is in its note's final
//!    text or in a conflict copy of that note on some device.
//! 5. **Clean stored copies** — every stored note loads with plain Automerge
//!    (what an older peer runs) and holds no change waiting for history.
//!
//! Edits only APPEND, so a correct CRDT sync must keep every token (no rule
//! here deletes text). A failure prints the seed and the operation log.
//!
//! Knobs: `CORVUX_SIM_SEEDS=<n>` runs n seeds per test (default 4);
//! `CORVUX_SIM_SEED=<s>` runs one seed; `CORVUX_SIM_OPS=<n>` sets operations
//! per run (default 40).

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use tempfile::{tempdir, TempDir};

    use crate::sync::crypto::pairing::Pin;
    use crate::sync::engine::peer::{self, Role};
    use crate::sync::engine::SyncEngine;
    use crate::sync::identity::Identity;
    use crate::sync::protocol::handshake::{ClientHandshake, ServerHandshake};
    use crate::sync::protocol::NotePath;
    use crate::sync::transport::sim::{sim_link, LinkConfig, LinkCut, SimTransport};
    use crate::sync::transport::tcp_tls::TlsIdentity;

    const NOTES: [&str; 6] = ["a.md", "b.md", "c.md", "dir/d.md", "dir/e.md", "f.md"];
    const ROOST_FOLDER: &str = "sim-roost";

    struct Device {
        name: String,
        roost: PathBuf,
        _roost_tmp: TempDir,
        app: TempDir,
        engine: SyncEngine,
        /// "note: reason" for every NoteSyncFailed this device emitted.
        failures: Arc<std::sync::Mutex<Vec<String>>>,
    }

    /// Record every `NoteSyncFailed` an engine emits (for failure reports).
    fn watch_failures(engine: &SyncEngine, into: &Arc<std::sync::Mutex<Vec<String>>>) {
        let mut rx = engine.events_sender().subscribe();
        let into = into.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(crate::sync::engine::SyncEvent::NoteSyncFailed { path, reason }) => {
                        into.lock().unwrap().push(format!("{path}: {reason}"));
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return,
                }
            }
        });
    }

    fn new_engine(roost: &Path, app: &Path, name: &str) -> SyncEngine {
        let _ = rustls::crypto::ring::default_provider().install_default();
        SyncEngine::new(
            roost.to_path_buf(),
            app.join("sync-state"),
            None,
            Arc::new(Identity::load_or_create(app).unwrap()),
            Arc::new(TlsIdentity::generate().unwrap()),
            name.into(),
        )
        .unwrap()
    }

    impl Device {
        fn new(name: &str) -> Self {
            let roost_tmp = tempdir().unwrap();
            let roost = roost_tmp.path().join(ROOST_FOLDER);
            std::fs::create_dir_all(&roost).unwrap();
            let app = tempdir().unwrap();
            let engine = new_engine(&roost, app.path(), name);
            let failures = Arc::new(std::sync::Mutex::new(Vec::new()));
            watch_failures(&engine, &failures);
            Self {
                name: name.into(),
                roost,
                _roost_tmp: roost_tmp,
                app,
                engine,
                failures,
            }
        }

        /// What the app does at launch: settle pending user delete intents,
        /// write out received changes that never reached disk, then scan the
        /// roost (same order as `SyncEngine::start_watcher`).
        async fn start_up(&self) {
            self.engine.resolve_delete_intents().await;
            let _ = self.engine.replay_pending_renders().await;
            let _ = self.engine.scan_roost().await;
        }

        /// Kill (stop at the current await) and relaunch on the same folders.
        async fn crash_and_restart(&mut self) {
            let _ = self.engine.stop().await;
            self.engine = new_engine(&self.roost, self.app.path(), &self.name);
            watch_failures(&self.engine, &self.failures);
            self.start_up().await;
        }

        fn read(&self, note: &str) -> String {
            std::fs::read_to_string(self.roost.join(note)).unwrap_or_default()
        }

        /// The note's change history, for failure reports: actor, sequence
        /// number, hash and the hashes it builds on (all shortened).
        async fn history(&self, note: &str) -> String {
            let store = self.engine.inner.doc_store.lock().await;
            let Ok(mut doc) = store.load_or_create(&NotePath(note.into())) else {
                return "(no doc)".into();
            };
            let short = |h: &automerge::ChangeHash| h.to_string()[..6].to_string();
            doc.inner_mut()
                .get_changes(&[])
                .iter()
                .map(|c| {
                    let actor = c.actor_id().to_hex_string();
                    format!(
                        "{}#{}={}<-[{}]",
                        &actor[..8.min(actor.len())],
                        c.seq(),
                        short(&c.hash()),
                        c.deps().iter().map(short).collect::<Vec<_>>().join(",")
                    )
                })
                .collect::<Vec<_>>()
                .join(" ")
        }

        /// Rule 5: stored copies that don't load with plain Automerge, or
        /// that hold a change still waiting for its history.
        fn unclean_stored_copies(&self) -> Vec<String> {
            use automerge::ReadDoc;
            fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
                for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path, out);
                    } else if path.extension().is_some_and(|e| e == "automerge") {
                        out.push(path);
                    }
                }
            }
            let root = crate::sync::store::docs_root(&self.app.path().join("sync-state"));
            let mut files = Vec::new();
            walk(&root, &mut files);
            let mut problems = Vec::new();
            for file in files {
                let name = file
                    .strip_prefix(&root)
                    .unwrap_or(&file)
                    .display()
                    .to_string();
                match automerge::Automerge::load(&std::fs::read(&file).unwrap_or_default()) {
                    Err(e) => problems.push(format!("{name}: doesn't load ({e})")),
                    Ok(doc) if !doc.get_missing_deps(&[]).is_empty() => {
                        problems.push(format!("{name}: holds a change waiting for its history"))
                    }
                    Ok(_) => {}
                }
            }
            problems
        }

        fn write(&self, note: &str, text: &str) {
            let path = self.roost.join(note);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, text).unwrap();
        }

        /// Notes in this device's store (not deleted) → rendered text.
        async fn notes(&self) -> BTreeMap<String, String> {
            let store = self.engine.inner.doc_store.lock().await;
            let mut out = BTreeMap::new();
            for path in store.list().unwrap_or_default() {
                if let Ok(doc) = store.load_or_create(&path) {
                    if doc.is_deleted().unwrap_or(false) {
                        continue;
                    }
                    out.insert(path.0.clone(), doc.render().unwrap_or_default());
                }
            }
            out
        }

        async fn journal_is_empty(&self) -> bool {
            self.engine
                .inner
                .doc_store
                .lock()
                .await
                .render_pending_all()
                .map(|p| p.is_empty())
                .unwrap_or(false)
        }

        /// Every conflict copy of `note` on this device's disk.
        fn conflict_copies(&self, note: &str) -> Vec<String> {
            let path = Path::new(note);
            let dir = self.roost.join(path.parent().unwrap_or(Path::new("")));
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let prefix = format!("{stem}.conflict-");
            let Ok(entries) = std::fs::read_dir(dir) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .collect()
        }
    }

    /// Start a session between two engines over `transport`s (dialer, listener),
    /// through the real `peer::spawn` + `register_peer` path.
    async fn attach(engine: &SyncEngine, transport: SimTransport, role: Role) -> bool {
        match peer::spawn(
            transport,
            role,
            engine.roost_path_buf(),
            engine.roost_fs_clone(),
            engine.doc_store_clone(),
            engine.note_locks_clone(),
            engine.pending_trash_clone(),
            engine.events_sender(),
            engine.tracker_clone(),
            engine.child_cancel_token(),
            engine.relay(),
        )
        .await
        {
            Ok((handle, task)) => {
                engine.register_peer(handle, task).await;
                true
            }
            Err(_) => false, // e.g. the link was cut during the handshake
        }
    }

    struct Sim {
        rng: StdRng,
        devices: Vec<Device>,
        links: HashMap<(usize, usize), LinkCut>,
        /// note → every token appended to it (anywhere).
        tokens: HashMap<String, Vec<String>>,
        log: Vec<String>,
        next_link_seed: u64,
        /// `CORVUX_SIM_WATCH=1`: after every operation, note the first one
        /// after which a token is gone from every device (pinpoints a loss).
        watch: bool,
        vanished: std::collections::HashSet<String>,
    }

    impl Sim {
        fn new(seed: u64, devices: usize) -> Self {
            Self {
                rng: StdRng::seed_from_u64(seed),
                devices: (0..devices)
                    .map(|i| Device::new(&format!("D{i}")))
                    .collect(),
                links: HashMap::new(),
                tokens: HashMap::new(),
                log: Vec::new(),
                next_link_seed: seed.wrapping_mul(1_000_003),
                watch: std::env::var("CORVUX_SIM_WATCH").is_ok_and(|v| v == "1"),
                vanished: std::collections::HashSet::new(),
            }
        }

        async fn connect(&mut self, a: usize, b: usize, cfg: LinkConfig) {
            if let Some(old) = self.links.remove(&(a, b)) {
                old.cut();
            }
            self.next_link_seed = self.next_link_seed.wrapping_add(1);
            let (ta, tb, cut) = sim_link(cfg, self.next_link_seed);
            let pin = Pin::parse("424242").unwrap();
            let (da, db) = (&self.devices[a].engine, &self.devices[b].engine);
            let client = ClientHandshake::new(
                da.identity().device_id(),
                da.device_name().to_string(),
                da.roost_name().to_string(),
                da.vault_id(),
                pin.clone(),
            );
            let server = ServerHandshake::new(
                db.identity().device_id(),
                db.device_name().to_string(),
                db.roost_name().to_string(),
                db.vault_id(),
                pin,
            );
            let (ok_a, ok_b) = tokio::join!(
                attach(da, ta, Role::Client { handshake: client }),
                attach(db, tb, Role::Server { handshake: server }),
            );
            self.log
                .push(format!("connect D{a}->D{b} ok={}", ok_a && ok_b));
            self.links.insert((a, b), cut);
        }

        async fn connected(&self, a: usize, b: usize) -> bool {
            let peer = self.devices[b].engine.identity().device_id();
            self.devices[a]
                .engine
                .inner
                .peers
                .read()
                .await
                .contains_key(&peer)
        }

        fn cut_random(&mut self) {
            if self.links.is_empty() {
                return;
            }
            let keys: Vec<_> = self.links.keys().copied().collect();
            let key = keys[self.rng.gen_range(0..keys.len())];
            if let Some(cut) = self.links.remove(&key) {
                cut.cut();
                self.log.push(format!("cut D{}-D{}", key.0, key.1));
            }
        }

        fn new_token(&mut self, who: &str, note: &str, n: usize) -> String {
            let token = format!("<{who}:{note}:{n}>");
            self.tokens
                .entry(note.to_string())
                .or_default()
                .push(token.clone());
            token
        }

        /// What the editor does: load the note, append a token, save with the
        /// hash of what it loaded. A conflict (the note changed since it was
        /// loaded) is what the user sees as "reload to merge": reload and try
        /// again. Only a saved token is expected to survive.
        async fn in_app_edit(&mut self, n: usize) {
            let d = self.rng.gen_range(0..self.devices.len());
            let note = NOTES[self.rng.gen_range(0..NOTES.len())];
            for attempt in 0..5 {
                let dev = &self.devices[d];
                let loaded = dev.read(note);
                let token = format!("<app{d}:{note}:{n}>");
                let text = format!("{loaded}{token}\n");
                let base = crate::sync::store::render_journal::text_hash_hex(&loaded);
                let path = dev.roost.join(note);
                let to_write = text.clone();
                let outcome = dev
                    .engine
                    .save_from_editor(
                        NotePath(note.into()),
                        text,
                        Some(&base),
                        |expected| async move {
                            if std::fs::read(&path).ok() != expected {
                                return Ok(crate::roostfs::CasWrite::Refused);
                            }
                            if let Some(parent) = path.parent() {
                                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                            }
                            std::fs::write(&path, to_write).map_err(|e| e.to_string())?;
                            Ok(crate::roostfs::CasWrite::Written)
                        },
                    )
                    .await
                    .unwrap();
                match outcome {
                    crate::sync::engine::EditorSave::Saved => {
                        self.tokens
                            .entry(note.to_string())
                            .or_default()
                            .push(token.clone());
                        self.log.push(format!("edit D{d} {note} {token}"));
                        return;
                    }
                    crate::sync::engine::EditorSave::Conflict => {
                        self.log.push(format!(
                            "edit D{d} {note}: conflict, reload (try {attempt})"
                        ));
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    crate::sync::engine::EditorSave::NotSyncing
                    | crate::sync::engine::EditorSave::WrittenNotSynced => return,
                }
            }
        }

        /// Another app appends to the file and tells nobody.
        ///
        /// It writes BETWEEN the engine's own writes of this note (it takes
        /// the note's lock). A write landing inside the instant between the
        /// engine's last check of the file and its replace can still be
        /// overwritten: that window needs an atomic swap from the OS to close
        /// and is a known residual. Writes between the engine's read and that check are
        /// covered by `a_write_by_another_app_during_a_render_is_kept`.
        async fn other_app_edit(&mut self, n: usize) {
            let d = self.rng.gen_range(0..self.devices.len());
            let note = NOTES[self.rng.gen_range(0..NOTES.len())];
            let token = self.new_token(&format!("ext{d}"), note, n);
            let dev = &self.devices[d];
            let _between_engine_writes = dev
                .engine
                .inner
                .note_locks
                .lock(&NotePath(note.into()))
                .await;
            let text = format!("{}{token}\n", dev.read(note));
            dev.write(note, &text);
            self.log.push(format!("other-app edit D{d} {note} {token}"));
        }

        async fn crash(&mut self) {
            let d = self.rng.gen_range(0..self.devices.len());
            let dead: Vec<_> = self
                .links
                .keys()
                .copied()
                .filter(|(a, b)| *a == d || *b == d)
                .collect();
            for key in dead {
                if let Some(cut) = self.links.remove(&key) {
                    cut.cut();
                }
            }
            self.devices[d].crash_and_restart().await;
            self.log.push(format!("crash+restart D{d}"));
        }

        async fn run_chaos(&mut self, ops: usize) {
            for d in &self.devices {
                d.start_up().await;
            }
            for n in 0..ops {
                let roll = self.rng.gen_range(0..100);
                match roll {
                    0..=44 => self.in_app_edit(n).await,
                    45..=51 => self.other_app_edit(n).await,
                    52..=61 => self.cut_random(),
                    62..=79 => {
                        let count = self.devices.len();
                        let a = self.rng.gen_range(0..count);
                        let b = (a + self.rng.gen_range(1..count)) % count;
                        let (a, b) = (a.min(b), a.max(b));
                        let cfg = if self.rng.gen_bool(0.7) {
                            LinkConfig::rough()
                        } else {
                            LinkConfig::calm()
                        };
                        self.connect(a, b, cfg).await;
                    }
                    80..=84 => self.crash().await,
                    _ => {}
                }
                let pause = self.rng.gen_range(0..15);
                tokio::time::sleep(Duration::from_millis(pause)).await;
                if self.watch {
                    self.watch_tokens(n).await;
                }
            }
        }

        async fn watch_tokens(&mut self, n: usize) {
            let mut lines = Vec::new();
            for (note, tokens) in &self.tokens {
                let mut kept = String::new();
                let mut detail = String::new();
                for (i, d) in self.devices.iter().enumerate() {
                    let doc = {
                        let store = d.engine.inner.doc_store.lock().await;
                        let path = NotePath(note.clone());
                        if store.exists(&path) {
                            store
                                .load_or_create(&path)
                                .ok()
                                .and_then(|doc| doc.render().ok())
                        } else {
                            None
                        }
                    };
                    kept.push_str(doc.as_deref().unwrap_or_default());
                    kept.push_str(&d.read(note));
                    for copy in d.conflict_copies(note) {
                        kept.push_str(&copy);
                    }
                    detail.push_str(&format!("\n      D{i} doc {doc:?} file {:?}", d.read(note)));
                }
                for token in tokens {
                    if !kept.contains(token.as_str()) && !self.vanished.contains(token) {
                        lines.push(format!("!! {token} gone from {note} after op {n}{detail}"));
                    }
                }
            }
            for line in lines {
                if let Some(token) = line.split_whitespace().nth(1) {
                    self.vanished.insert(token.to_string());
                }
                self.log.push(line);
            }
        }

        /// Calm network, full mesh, a rescan everywhere (ingests edits made by
        /// other apps), then wait for every device to agree.
        async fn heal(&mut self) -> bool {
            for cut in self.links.values() {
                cut.cut();
            }
            self.links.clear();
            tokio::time::sleep(Duration::from_millis(100)).await;
            for d in &self.devices {
                d.start_up().await;
            }
            let count = self.devices.len();
            for a in 0..count {
                for b in (a + 1)..count {
                    self.connect(a, b, LinkConfig::calm()).await;
                }
            }
            self.log.push("heal: full mesh, calm".into());
            let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
            let mut stable_rounds = 0;
            let mut last: Option<Vec<BTreeMap<String, String>>> = None;
            let mut round = 0u32;
            while tokio::time::Instant::now() < deadline {
                round += 1;
                // Like the app's reconnect supervisor: redial any pair whose
                // session ended (a session can end on its own, e.g. after a
                // per-session error).
                if round.is_multiple_of(7) {
                    for a in 0..count {
                        for b in (a + 1)..count {
                            if !self.connected(a, b).await {
                                self.log.push(format!("heal: D{a}-D{b} dropped, redial"));
                                self.connect(a, b, LinkConfig::calm()).await;
                            }
                        }
                    }
                }
                let mut views = Vec::new();
                for d in &self.devices {
                    views.push(d.notes().await);
                }
                let mut quiet = true;
                for d in &self.devices {
                    quiet &= d.journal_is_empty().await;
                }
                let agree = views.windows(2).all(|w| w[0] == w[1]);
                if agree && quiet && last.as_ref() == Some(&views) {
                    stable_rounds += 1;
                    if stable_rounds >= 3 {
                        return true;
                    }
                } else {
                    stable_rounds = 0;
                }
                last = Some(views);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            false
        }

        async fn check(&mut self, converged: bool) -> Vec<String> {
            let mut problems = Vec::new();
            let mut views = Vec::new();
            for d in &self.devices {
                views.push(d.notes().await);
            }
            if !converged {
                let mut links = String::new();
                let count = self.devices.len();
                for a in 0..count {
                    for b in (a + 1)..count {
                        links.push_str(&format!(
                            " D{a}-D{b}:{}",
                            if self.connected(a, b).await {
                                "up"
                            } else {
                                "down"
                            }
                        ));
                    }
                }
                problems.push(format!(
                    "rule 1 (convergence): devices did not agree within the deadline (links:{links})\n{}",
                    views
                        .iter()
                        .enumerate()
                        .map(|(i, v)| format!("  D{i}: {v:?}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
            }
            for (i, d) in self.devices.iter().enumerate() {
                for (note, text) in &views[i] {
                    let on_disk = d.read(note);
                    if &on_disk != text {
                        problems.push(format!(
                            "rule 2 (disk = doc): D{i} {note}: doc {text:?} vs file {on_disk:?}"
                        ));
                    }
                }
                if !d.journal_is_empty().await {
                    problems.push(format!(
                        "rule 3 (nothing stuck): D{i} still has received changes not written to disk"
                    ));
                }
                for problem in d.unclean_stored_copies() {
                    problems.push(format!("rule 5 (clean stored copies): D{i} {problem}"));
                }
            }
            for (note, tokens) in &self.tokens {
                let mut kept = String::new();
                for (i, d) in self.devices.iter().enumerate() {
                    if let Some(text) = views[i].get(note) {
                        kept.push_str(text);
                    }
                    kept.push_str(&d.read(note));
                    for copy in d.conflict_copies(note) {
                        kept.push_str(&copy);
                    }
                }
                for token in tokens {
                    if !kept.contains(token.as_str()) {
                        let mut detail = String::new();
                        for (i, d) in self.devices.iter().enumerate() {
                            detail.push_str(&format!(
                                "\n    D{i} doc {:?}\n    D{i} file {:?}\n    D{i} copies {:?}\n    D{i} history {}",
                                views[i].get(note),
                                d.read(note),
                                d.conflict_copies(note),
                                d.history(note).await
                            ));
                        }
                        problems.push(format!(
                            "rule 4 (no lost edit): {token} is gone from {note}{detail}"
                        ));
                    }
                }
            }
            if !problems.is_empty() {
                for (i, d) in self.devices.iter().enumerate() {
                    let failures = d.failures.lock().unwrap().clone();
                    if !failures.is_empty() {
                        problems.push(format!("  D{i} sync warnings: {failures:?}"));
                    }
                }
            }
            problems
        }

        async fn shut_down(&mut self) {
            for cut in self.links.values() {
                cut.cut();
            }
            for d in &self.devices {
                let _ = d.engine.stop().await;
            }
        }
    }

    fn env_usize(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn seeds(base: u64) -> Vec<u64> {
        if let Some(one) = std::env::var("CORVUX_SIM_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            return vec![one];
        }
        (0..env_usize("CORVUX_SIM_SEEDS", 4) as u64)
            .map(|i| base + i)
            .collect()
    }

    /// `CORVUX_SIM_TRACE=1`: print the engines' own logs (with a marker per
    /// seed) to follow a failing run step by step.
    fn init_trace() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if std::env::var("CORVUX_SIM_TRACE").is_ok() {
            ONCE.call_once(|| {
                let _ = tracing_subscriber::fmt()
                    .with_env_filter("corvux_lib::sync=debug")
                    .with_test_writer()
                    .try_init();
            });
        }
    }

    async fn run(devices: usize, base_seed: u64) {
        init_trace();
        let ops = env_usize("CORVUX_SIM_OPS", 40);
        for seed in seeds(base_seed) {
            if std::env::var("CORVUX_SIM_TRACE").is_ok() {
                eprintln!("=== SIM SEED {seed} START");
            }
            let mut sim = Sim::new(seed, devices);
            sim.run_chaos(ops).await;
            let converged = sim.heal().await;
            let problems = sim.check(converged).await;
            sim.shut_down().await;
            assert!(
                problems.is_empty(),
                "\nsync simulation FAILED — seed {seed}, {devices} devices, {ops} ops\n\
                 reproduce: CORVUX_SIM_SEED={seed} cargo test --lib sync_simulation\n\n\
                 {}\n\noperation log:\n  {}\n",
                problems.join("\n"),
                sim.log.join("\n  ")
            );
        }
    }

    /// Two devices: a phone and a computer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_simulation_two_devices() {
        run(2, 1_000).await;
    }

    /// Three devices in a mesh (e.g. phone + two computers).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_simulation_three_devices() {
        run(3, 2_000).await;
    }

    /// What the editor does, once, with no conflict expected.
    async fn editor_save(dev: &Device, note: &str, text: &str) {
        let base = crate::sync::store::render_journal::text_hash_hex(&dev.read(note));
        let path = dev.roost.join(note);
        let to_write = text.to_string();
        let outcome = dev
            .engine
            .save_from_editor(
                NotePath(note.into()),
                text.into(),
                Some(&base),
                |expected| async move {
                    if std::fs::read(&path).ok() != expected {
                        return Ok(crate::roostfs::CasWrite::Refused);
                    }
                    std::fs::write(&path, to_write).map_err(|e| e.to_string())?;
                    Ok(crate::roostfs::CasWrite::Written)
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, crate::sync::engine::EditorSave::Saved);
    }

    async fn holds_within(dev: &Device, note: &str, text: &str, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if dev.notes().await.get(note).map(String::as_str) == Some(text) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// Sync simulation finding (2026-12-12): a change received from one peer
    /// must be offered to the others. With a phone and a tablet both paired
    /// only with a laptop, an edit on the phone reached the tablet only after
    /// a reconnect. `relay.rs`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_change_travels_through_the_device_in_the_middle() {
        let mut sim = Sim::new(7, 3);
        sim.connect(0, 1, LinkConfig::calm()).await;
        sim.connect(1, 2, LinkConfig::calm()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        editor_save(&sim.devices[0], "relay.md", "first\n").await;
        let created = holds_within(
            &sim.devices[2],
            "relay.md",
            "first\n",
            Duration::from_secs(15),
        )
        .await;
        editor_save(&sim.devices[0], "relay.md", "first\nsecond\n").await;
        let edited = holds_within(
            &sim.devices[2],
            "relay.md",
            "first\nsecond\n",
            Duration::from_secs(15),
        )
        .await;
        sim.shut_down().await;
        assert!(created, "a new note on D0 must reach D2 through D1");
        assert!(edited, "an edit on D0 must reach D2 through D1");
    }

    /// F1: wait until `note` is gone from `dev`: no live copy in its store and
    /// no file on its disk.
    async fn f1_gone_within(dev: &Device, note: &str, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if !dev.notes().await.contains_key(note) && !dev.roost.join(note).exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// What the delete command does: the file goes first, then the engine
    /// commits the tombstone and fans it out.
    async fn f1_delete(dev: &Device, note: &str) {
        std::fs::remove_file(dev.roost.join(note)).unwrap();
        dev.engine.notify_local_remove(NotePath(note.into())).await;
    }

    /// F1: the peer task no longer writes tombstones itself, so a genuine delete
    /// must still reach the other device through the engine's own commit and
    /// fan-out: the note is deleted in its store and its file is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn f1_a_genuine_delete_still_reaches_the_other_device() {
        let mut sim = Sim::new(11, 2);
        sim.connect(0, 1, LinkConfig::calm()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        editor_save(&sim.devices[0], "gone.md", "text\n").await;
        let arrived = holds_within(
            &sim.devices[1],
            "gone.md",
            "text\n",
            Duration::from_secs(15),
        )
        .await;
        f1_delete(&sim.devices[0], "gone.md").await;
        let deleted = f1_gone_within(&sim.devices[1], "gone.md", Duration::from_secs(15)).await;
        let on_d0 = sim.devices[0].notes().await;
        sim.shut_down().await;
        assert!(arrived, "the note must reach D1 before it is deleted");
        assert!(deleted, "a real delete on D0 must reach D1");
        assert!(!on_d0.contains_key("gone.md"), "D0 keeps it deleted");
    }

    /// F1, end to end: delete, recreate and edit a note on D0 while D2 is away,
    /// then bring D2 back. Every device must end with the LIVE note and the
    /// latest text, on disk and in the store (no re-delete anywhere).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn f1_delete_recreate_edit_converges_live_after_a_device_returns() {
        let mut sim = Sim::new(12, 3);
        sim.connect(0, 1, LinkConfig::calm()).await;
        sim.connect(0, 2, LinkConfig::calm()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        editor_save(&sim.devices[0], "again.md", "one\n").await;
        let everywhere = holds_within(
            &sim.devices[1],
            "again.md",
            "one\n",
            Duration::from_secs(15),
        )
        .await
            && holds_within(
                &sim.devices[2],
                "again.md",
                "one\n",
                Duration::from_secs(15),
            )
            .await;

        // D2 goes away for the whole delete -> recreate -> edit.
        if let Some(cut) = sim.links.remove(&(0, 2)) {
            cut.cut();
        }
        for _ in 0..50 {
            if !sim.connected(0, 2).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        f1_delete(&sim.devices[0], "again.md").await;
        editor_save(&sim.devices[0], "again.md", "two\n").await;
        editor_save(&sim.devices[0], "again.md", "two\nthree\n").await;
        let on_d1 = holds_within(
            &sim.devices[1],
            "again.md",
            "two\nthree\n",
            Duration::from_secs(15),
        )
        .await;

        // D2 returns: full mesh, then wait for everything to settle.
        let converged = sim.heal().await;
        let mut texts = Vec::new();
        for d in &sim.devices {
            texts.push((d.notes().await.get("again.md").cloned(), d.read("again.md")));
        }
        sim.shut_down().await;
        assert!(everywhere, "the note must reach D1 and D2 first");
        assert!(on_d1, "D1 must hold the recreated, edited note");
        assert!(converged, "the three devices must settle after D2 returns");
        for (i, (stored, on_disk)) in texts.iter().enumerate() {
            assert_eq!(
                stored.as_deref(),
                Some("two\nthree\n"),
                "D{i}: the note must be live with the latest text (store)"
            );
            assert_eq!(on_disk, "two\nthree\n", "D{i}: the file must hold it too");
        }
    }

    /// F4 (review section 4): a first sync of many notes through a slow,
    /// choppy link, on two real engines. The receiver asks for the notes
    /// through a window of `DOC_PULL_WINDOW` (256) requests and must keep
    /// refilling it as each note lands — a window that never freed a slot
    /// would stall at the 256th note. One connect; no rescan, no reconnect,
    /// nothing nudging the sync. (The review's 62,137-note stop itself is
    /// pinned by `review_probe_bootstrap_all_notes`; 70,000 real files are
    /// too many for a test.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn f4_a_large_first_sync_pulls_every_note_through_a_slow_link() {
        const NOTES: usize = 2_500; // ~10 windows
        let mut sim = Sim::new(44, 2);
        for i in 0..NOTES {
            sim.devices[0].write(&format!("bulk/n{i:04}.md"), &format!("note {i}\n"));
        }
        sim.devices[0].start_up().await;
        assert_eq!(
            sim.devices[0].notes().await.len(),
            NOTES,
            "D0 holds them all"
        );

        let slow = LinkConfig {
            window: 16 * 1024,
            max_chunk: 1024,
            delay_chance: 0.02,
            max_delay: Duration::from_millis(2),
        };
        sim.connect(0, 1, slow).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
        let mut held = 0usize;
        while tokio::time::Instant::now() < deadline {
            held = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if held == NOTES && sim.devices[1].journal_is_empty().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let still_connected = sim.connected(0, 1).await && sim.connected(1, 0).await;
        let d0 = sim.devices[0].notes().await;
        let d1 = sim.devices[1].notes().await;
        let mut wrong_on_disk = 0usize;
        for i in 0..NOTES {
            let note = format!("bulk/n{i:04}.md");
            if sim.devices[1].read(&note) != format!("note {i}\n") {
                wrong_on_disk += 1;
            }
        }
        sim.shut_down().await;
        assert_eq!(held, NOTES, "D1 holds only {held} of {NOTES} notes");
        assert_eq!(d1, d0, "both devices hold the same notes and text");
        assert_eq!(wrong_on_disk, 0, "notes missing or wrong on D1's disk");
        assert!(still_connected, "it all happened on one connection");
    }

    /// Release priority 1 (deletion + recreate + rename under link cuts and
    /// restarts): exercises durable delete intents, interrupted commit,
    /// concurrent peer edit during pending delete, recreate under same name,
    /// rename old->new, and convergence across two real engines over simulated links.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gd_delete_recreate_and_rename_converge_across_cuts_and_restarts() {
        let mut sim = Sim::new(77, 2);
        sim.devices[0].write("del.md", "will stay deleted\n");
        sim.devices[0].write("recreate.md", "original\n");
        sim.devices[0].write("old-name.md", "moved body\n");
        sim.devices[0].start_up().await;
        sim.devices[1].start_up().await;

        sim.connect(0, 1, LinkConfig::calm()).await;
        assert!(
            holds_within(
                &sim.devices[1],
                "del.md",
                "will stay deleted\n",
                Duration::from_secs(15)
            )
            .await
        );
        assert!(
            holds_within(
                &sim.devices[1],
                "recreate.md",
                "original\n",
                Duration::from_secs(15)
            )
            .await
        );
        assert!(
            holds_within(
                &sim.devices[1],
                "old-name.md",
                "moved body\n",
                Duration::from_secs(15)
            )
            .await
        );

        // Disconnect to force concurrent offline edits + crashes during deletes.
        if let Some(cut) = sim.links.remove(&(0, 1)) {
            cut.cut();
        }
        for _ in 0..50 {
            if !sim.connected(0, 1).await && !sim.connected(1, 0).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // (1) D0 deletes `del.md` via intent -> file remove -> crash BEFORE commit!
        let del = NotePath("del.md".into());
        let g1 = sim.devices[0]
            .engine
            .delete_intents()
            .begin(std::slice::from_ref(&del))
            .unwrap();
        std::fs::remove_file(sim.devices[0].roost.join("del.md")).unwrap();
        drop(g1);

        // (2) D0 deletes `recreate.md`, D1 edits `recreate.md`, then D0 recreates
        // `recreate.md` with brand new text before restart!
        let rec = NotePath("recreate.md".into());
        let g2 = sim.devices[0]
            .engine
            .delete_intents()
            .begin(std::slice::from_ref(&rec))
            .unwrap();
        std::fs::remove_file(sim.devices[0].roost.join("recreate.md")).unwrap();
        drop(g2);
        // D1 edits `recreate.md` while disconnected.
        editor_save(&sim.devices[1], "recreate.md", "original\nfrom d1\n").await;
        // D0 recreates `recreate.md` with new text.
        sim.devices[0].write("recreate.md", "recreated on d0\n");

        // (3) D0 renames `old-name.md` -> `new-name.md` with crash before commit!
        let old_p = NotePath("old-name.md".into());
        let g3 = sim.devices[0]
            .engine
            .delete_intents()
            .begin(std::slice::from_ref(&old_p))
            .unwrap();
        std::fs::rename(
            sim.devices[0].roost.join("old-name.md"),
            sim.devices[0].roost.join("new-name.md"),
        )
        .unwrap();
        drop(g3);

        // Restart D0: startup runs resolve_delete_intents -> replay -> scan.
        sim.devices[0].crash_and_restart().await;

        // Reconnect and let everything converge.
        let converged = sim.heal().await;
        let del_gone = f1_gone_within(&sim.devices[1], "del.md", Duration::from_secs(15)).await;
        let old_gone =
            f1_gone_within(&sim.devices[1], "old-name.md", Duration::from_secs(15)).await;
        let new_arrived = holds_within(
            &sim.devices[1],
            "new-name.md",
            "moved body\n",
            Duration::from_secs(15),
        )
        .await;

        let d0_del_exists = sim.devices[0].roost.join("del.md").exists();
        let d0_old_exists = sim.devices[0].roost.join("old-name.md").exists();
        let d0_new = sim.devices[0].read("new-name.md");
        let d1_new = sim.devices[1].read("new-name.md");
        let d0_rec = sim.devices[0].read("recreate.md");
        let d1_rec = sim.devices[1].read("recreate.md");
        sim.shut_down().await;

        assert!(converged, "both devices must converge after reconnect");
        assert!(
            !d0_del_exists && del_gone,
            "del.md must stay deleted on both devices"
        );
        assert!(
            !d0_old_exists && old_gone,
            "old-name.md must be tombstoned on both devices after crash-interrupted rename"
        );
        assert!(new_arrived && d0_new == "moved body\n" && d1_new == "moved body\n");
        assert_eq!(d0_rec, d1_rec, "both devices must converge on recreate.md");
        assert!(
            d0_rec.contains("recreated on d0"),
            "user's recreated text must not be lost: got {d0_rec:?}"
        );
    }

    /// P2 (interrupted bootstrap + automatic continuation + long Unicode paths):
    /// D0 holds 400 notes (including long multi-byte Unicode paths). D1 begins
    /// pulling over a slow link; the link is cut mid-transfer once D1 has a
    /// partial subset, then reconnected with NO manual rescan. D1 must
    /// automatically continue and converge to all 400 notes with exact bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn f4_interrupted_bootstrap_resumes_automatically_after_reconnect() {
        const NOTES: usize = 400;
        let mut sim = Sim::new(45, 2);
        for i in 0..NOTES {
            let rel = if i % 4 == 0 {
                format!("日本語/café-folder/ノート-{i:04}.md")
            } else {
                format!("bulk/n{i:04}.md")
            };
            sim.devices[0].write(&rel, &format!("body {i} — 日本語\n"));
        }
        sim.devices[0].start_up().await;
        assert_eq!(sim.devices[0].notes().await.len(), NOTES);

        let slow = LinkConfig {
            window: 8 * 1024,
            max_chunk: 512,
            delay_chance: 0.05,
            max_delay: Duration::from_millis(3),
        };
        sim.connect(0, 1, slow).await;

        // Wait until transfer is mid-way (some arrived, not all), then cut!
        let mut partial = 0usize;
        let cut_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while tokio::time::Instant::now() < cut_deadline {
            partial = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if partial >= 40 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(partial >= 40, "bootstrap never started (partial={partial})");
        if let Some(cut) = sim.links.remove(&(0, 1)) {
            cut.cut();
        }
        for _ in 0..50 {
            if !sim.connected(0, 1).await && !sim.connected(1, 0).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Reconnect with NO manual rescan; automatic NoteList + windowed pull
        // must finish the remaining notes cleanly.
        sim.connect(0, 1, LinkConfig::calm()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut held = 0usize;
        while tokio::time::Instant::now() < deadline {
            held = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if held == NOTES && sim.devices[1].journal_is_empty().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let d0 = sim.devices[0].notes().await;
        let d1 = sim.devices[1].notes().await;
        let unclean = sim.devices[1].unclean_stored_copies();
        sim.shut_down().await;

        assert_eq!(
            held, NOTES,
            "interrupted bootstrap stopped at {held}/{NOTES}"
        );
        assert_eq!(d1, d0, "all notes including Unicode paths must converge");
        assert!(unclean.is_empty(), "unclean stored copies: {unclean:?}");
    }

    /// Task 6 (larger-scale simulated interrupted bootstrap + concurrent edits):
    /// D0 starts with 1,500 notes (~6 full `DOC_PULL_WINDOW` windows) including
    /// nested folders and long multi-byte Unicode paths. D1 pulls over a slow,
    /// back-pressured link that suffers TWO mid-transfer disconnects while D0
    /// simultaneously edits an existing note and creates a new note. Automatic
    /// continuation on reconnect (no manual rescan) must converge to all 1,501
    /// notes with exact disk bytes, empty render journals, and clean CRDT stores.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn f4_large_interrupted_bootstrap_with_concurrent_edits_converges() {
        const INITIAL: usize = 1_500;
        let mut sim = Sim::new(46, 2);
        for i in 0..INITIAL {
            let rel = if i % 10 == 0 {
                format!("日本語/プロジェクト-{:02}/café-{i:04}.md", i % 20)
            } else {
                format!("folder-{:02}/note-{i:04}.md", i % 30)
            };
            sim.devices[0].write(&rel, &format!("initial body {i}\n"));
        }
        sim.devices[0].start_up().await;
        assert_eq!(sim.devices[0].notes().await.len(), INITIAL);

        let slow = LinkConfig {
            window: 16 * 1024,
            max_chunk: 1024,
            delay_chance: 0.02,
            max_delay: Duration::from_millis(2),
        };

        // Cut #1 after >= 150 notes arrived.
        sim.connect(0, 1, slow).await;
        let mut held = 0usize;
        let d1_wait = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < d1_wait {
            held = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if held >= 150 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(held >= 150, "first window stalled at {held}");
        if let Some(cut) = sim.links.remove(&(0, 1)) {
            cut.cut();
        }
        for _ in 0..50 {
            if !sim.connected(0, 1).await && !sim.connected(1, 0).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Concurrent edits on D0 while disconnected: edit an early note + create a new one.
        editor_save(
            &sim.devices[0],
            "folder-01/note-0001.md",
            "edited mid-bootstrap\n",
        )
        .await;
        editor_save(&sim.devices[0], "live-added.md", "created mid-bootstrap\n").await;

        // Cut #2 after >= 600 notes arrived.
        sim.connect(0, 1, slow).await;
        let d2_wait = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < d2_wait {
            held = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if held >= 600 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(held >= 600, "second segment stalled at {held}");
        if let Some(cut) = sim.links.remove(&(0, 1)) {
            cut.cut();
        }
        for _ in 0..50 {
            if !sim.connected(0, 1).await && !sim.connected(1, 0).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Final reconnect -> must converge to all INITIAL + 1 notes cleanly!
        sim.connect(0, 1, LinkConfig::calm()).await;
        let total_expected = INITIAL + 1;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
        while tokio::time::Instant::now() < deadline {
            held = sim.devices[1]
                .engine
                .inner
                .doc_store
                .lock()
                .await
                .list()
                .map(|l| l.len())
                .unwrap_or(0);
            if held == total_expected
                && sim.devices[1].journal_is_empty().await
                && sim.devices[1].read("folder-01/note-0001.md") == "edited mid-bootstrap\n"
                && sim.devices[1].read("live-added.md") == "created mid-bootstrap\n"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let d0 = sim.devices[0].notes().await;
        let d1 = sim.devices[1].notes().await;
        let unclean = sim.devices[1].unclean_stored_copies();
        let disk_edited = sim.devices[1].read("folder-01/note-0001.md");
        let disk_added = sim.devices[1].read("live-added.md");
        sim.shut_down().await;

        assert_eq!(held, total_expected, "stopped at {held}/{total_expected}");
        assert_eq!(d1, d0, "all 1,501 notes must converge identically");
        assert_eq!(disk_edited, "edited mid-bootstrap\n");
        assert_eq!(disk_added, "created mid-bootstrap\n");
        assert!(unclean.is_empty(), "unclean stored copies: {unclean:?}");
    }
}

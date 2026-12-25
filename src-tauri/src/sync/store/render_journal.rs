//! Render journal: remote changes committed to the DocStore whose markdown
//! has not reached the roost yet (N4, audit 2026-12-12).
//!
//! # The bug this closes
//!
//! Receiving a remote change is two steps: commit the merged CRDT (app
//! storage), then render the note to its markdown file (the roost). If the
//! app quits, crashes or is killed between them — or the render fails — the
//! CRDT holds the remote edit while the file still holds the old text, and
//! nothing recorded that. On the next start the roost scan saw "file differs
//! from doc", took the FILE as the newer side, and diffed it back into the
//! doc: the remote edit was undone, and the undo then synced to every device.
//!
//! # How
//!
//! Before a remote change is committed, its note is journalled together with
//! the hash of the text the file is expected to hold right now (the doc's
//! render before the merge). When the render lands, the note is crossed off.
//! On start — BEFORE the roost scan — every note still open is rendered from
//! the doc ([`crate::sync::engine::SyncEngine`]'s replay). If the file no
//! longer holds the expected text, someone edited it after the interruption:
//! it is backed up as a conflict copy first, so nothing is lost. The scan
//! skips notes still open in the journal, so it can never ingest a file it
//! knows to be stale.
//!
//! # Storage
//!
//! `render_journal.log` in the sync state dir (app-private, never the roost):
//! an append-only text log, one line per event —
//! `+ <sha256-hex> <json path>` (begin) or `- <json path>` (done) — compacted
//! to the open set when it grows. Appends are flushed, not fsynced: this
//! guards against app quit / crash / kill (the realistic causes), with the
//! same power-loss durability as the DocStore write it accompanies. A torn
//! last line is ignored on load.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::sync::protocol::{canonical_note_str, NotePath};

const FILE_NAME: &str = "render_journal.log";
const TMP_NAME: &str = "render_journal.log.tmp";

/// Rewrite the log once it holds this many lines…
const COMPACT_AFTER_LINES: usize = 4096;

/// Remote changes committed but not yet rendered, persisted as an append log.
pub struct RenderJournal {
    /// `None` = in-memory only (tests, or no state dir).
    dir: Option<PathBuf>,
    /// Open notes → hash (hex) of the text their file was expected to hold
    /// before the change. Keyed by the CANONICAL note identity (F3): two
    /// spellings of one name are one entry, so they cannot hold two different
    /// expectations for one history.
    open: BTreeMap<String, String>,
    /// Lines currently in the log file (drives compaction).
    lines: usize,
    /// The file ends mid-line (a torn append from a crash): start the next
    /// record on a fresh line so it isn't glued onto the broken one.
    needs_newline: bool,
}

impl RenderJournal {
    /// Load the journal from `state_dir`, creating nothing until first use.
    pub fn load(state_dir: &std::path::Path) -> std::io::Result<Self> {
        let path = state_dir.join(FILE_NAME);
        let mut replay = RawReplay::default();
        let mut lines = 0;
        let mut needs_newline = false;
        // Bytes, not `read_to_string`: a torn append (disk full mid-write of
        // a non-ASCII path) must cost only that one line, never the whole
        // journal. Each line is parsed on its own; unreadable lines are skipped.
        match fs::read(&path) {
            Ok(bytes) => {
                needs_newline = bytes.last().is_some_and(|b| *b != b'\n');
                for raw in bytes.split(|b| *b == b'\n') {
                    if raw.is_empty() {
                        continue;
                    }
                    lines += 1;
                    if let Ok(line) = std::str::from_utf8(raw) {
                        replay.apply(lines, line);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // F3 migration: the log is replayed with the names EXACTLY as written (the
        // semantics of the build that wrote it), and only the entries still open
        // are folded to the canonical identity. See [`RawReplay`].
        let (open, respelled) = replay.fold();
        let mut journal = Self {
            dir: Some(state_dir.to_path_buf()),
            open,
            lines,
            needs_newline,
        };
        // F3 migration: a log written by a build that keyed by the raw spelling
        // may hold the same note under two spellings. They merged above (the
        // OLDEST expectation wins, as `begin` does); rewrite the log once so
        // the file itself is canonical. Best effort: if the rewrite fails the
        // next load normalizes again.
        if respelled {
            if let Err(e) = journal.compact() {
                tracing::warn!(error = %e, "render journal: could not rewrite the log with canonical names");
            }
        }
        Ok(journal)
    }

    /// A journal that never touches disk (tests).
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            dir: None,
            open: BTreeMap::new(),
            lines: 0,
            needs_newline: false,
        }
    }

    /// Record that a remote change to `note` is about to be committed, and
    /// that its file currently should hold text hashing to `expected_hex`.
    /// Call BEFORE the DocStore commit. A note already open keeps its
    /// ORIGINAL expectation (the file still holds the oldest text).
    ///
    /// Returns `true` if THIS call opened the entry. A caller whose commit
    /// then fails may close the entry only if it opened it — otherwise it
    /// would close an EARLIER change's still-unrendered entry.
    pub fn begin(&mut self, note: &NotePath, expected_hex: &str) -> std::io::Result<bool> {
        let key = canonical_note_str(&note.0);
        if self.open.contains_key(key.as_ref()) {
            return Ok(false);
        }
        self.append(&format!("+ {expected_hex} {}", encode_path(&key)))?;
        self.open.insert(key.into_owned(), expected_hex.to_string());
        Ok(true)
    }

    /// Record that `note`'s file now matches its doc (or a deliberate
    /// decision not to write it was surfaced to the user).
    pub fn done(&mut self, note: &NotePath) -> std::io::Result<()> {
        let key = canonical_note_str(&note.0);
        if self.open.remove(key.as_ref()).is_none() {
            return Ok(());
        }
        self.append(&format!("- {}", encode_path(&key)))?;
        if self.lines >= COMPACT_AFTER_LINES && self.open.len() * 4 < self.lines {
            self.compact()?;
        }
        Ok(())
    }

    pub fn contains(&self, note: &NotePath) -> bool {
        self.open.contains_key(canonical_note_str(&note.0).as_ref())
    }

    pub fn expected_hash(&self, note: &NotePath) -> Option<&str> {
        self.open
            .get(canonical_note_str(&note.0).as_ref())
            .map(String::as_str)
    }

    /// The open notes, for replay.
    pub fn snapshot(&self) -> Vec<(NotePath, String)> {
        self.open
            .iter()
            .map(|(k, v)| (NotePath(k.clone()), v.clone()))
            .collect()
    }

    fn append(&mut self, line: &str) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        fs::create_dir_all(dir)?;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(FILE_NAME))?;
        // One write per line, so a kill can't glue the next append onto it.
        let mut record = String::with_capacity(line.len() + 2);
        if std::mem::take(&mut self.needs_newline) {
            record.push('\n');
        }
        record.push_str(line);
        record.push('\n');
        if let Err(e) = f.write_all(record.as_bytes()).and_then(|_| f.flush()) {
            // A partial write may have left a fragment: start the next
            // record on a fresh line.
            self.needs_newline = true;
            return Err(e);
        }
        self.lines += 1;
        Ok(())
    }

    /// Rewrite the log as just the open set (temp file + rename).
    fn compact(&mut self) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let mut body = String::new();
        for (note, hash) in &self.open {
            body.push_str(&format!("+ {hash} {}\n", encode_path(note)));
        }
        let tmp = dir.join(TMP_NAME);
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, dir.join(FILE_NAME))?;
        self.lines = self.open.len();
        self.needs_newline = false;
        Ok(())
    }
}

fn encode_path(path: &str) -> String {
    serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into())
}

/// The log replayed with every name EXACTLY as written, then folded.
///
/// Why raw first (audit GB-5): a log written by a build that keyed by the raw
/// spelling means what THAT build meant. With `+ h1 café(NFD)`, `+ h2 café(NFC)`,
/// `- café(NFD)` it had two open notes and closed one; the other is still
/// pending. Folding line by line (the first cut) read the `-` as closing the
/// whole identity, loaded NOTHING open, lost the pending render and let the
/// scan ingest the stale file back: the N4 bug. So: replay with the raw keys
/// (the old semantics), and fold only what is still open, the OLDEST
/// expectation winning (the file still holds the oldest text, as `begin` keeps).
///
/// One line has two readings. An old build never writes `- x` unless `x` was
/// open, so a `-` line that finds nothing open under that exact name was
/// written by a build that keys canonically (a `done` after a rewrite that
/// failed): it closes every spelling of the name. Malformed (e.g. torn) lines
/// are ignored.
#[derive(Default)]
struct RawReplay {
    /// Raw name -> (line number of its `+`, expected hash).
    open: BTreeMap<String, (usize, String)>,
}

impl RawReplay {
    fn apply(&mut self, line_no: usize, line: &str) {
        if let Some(rest) = line.strip_prefix("+ ") {
            let Some((hash, json)) = rest.split_once(' ') else {
                return;
            };
            if let Ok(path) = serde_json::from_str::<String>(json) {
                self.open
                    .entry(path)
                    .or_insert_with(|| (line_no, hash.to_string()));
            }
        } else if let Some(json) = line.strip_prefix("- ") {
            if let Ok(path) = serde_json::from_str::<String>(json) {
                if self.open.remove(&path).is_none() {
                    let canonical = canonical_note_str(&path);
                    self.open
                        .retain(|raw, _| canonical_note_str(raw) != canonical);
                }
            }
        }
    }

    /// The still-open notes under their canonical names, and whether any of
    /// them was written in another spelling (the log should be rewritten).
    fn fold(self) -> (BTreeMap<String, String>, bool) {
        let mut oldest_first: Vec<(usize, String, String)> = self
            .open
            .into_iter()
            .map(|(raw, (line_no, hash))| (line_no, raw, hash))
            .collect();
        oldest_first.sort();
        let mut open = BTreeMap::new();
        let mut respelled = false;
        for (_, raw, hash) in oldest_first {
            let canonical = canonical_note_str(&raw);
            respelled |= matches!(canonical, std::borrow::Cow::Owned(_));
            open.entry(canonical.into_owned()).or_insert(hash);
        }
        (open, respelled)
    }
}

/// Hex SHA-256 of a note's text, the form the journal stores.
pub fn text_hash_hex(text: &str) -> String {
    bytes_hash_hex(text.as_bytes())
}

/// Hex SHA-256 of a file's bytes (same digest as [`text_hash_hex`] for UTF-8).
pub fn bytes_hash_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> NotePath {
        NotePath(s.into())
    }

    #[test]
    fn open_notes_survive_a_restart_and_done_ones_do_not() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut j = RenderJournal::load(dir.path()).unwrap();
            j.begin(&p("a.md"), "aa").unwrap();
            j.begin(&p("dir/b c.md"), "bb").unwrap();
            j.begin(&p("c.md"), "cc").unwrap();
            j.done(&p("c.md")).unwrap();
            j.done(&p("never-opened.md")).unwrap();
        }
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(
            j.snapshot(),
            vec![(p("a.md"), "aa".into()), (p("dir/b c.md"), "bb".into())]
        );
    }

    #[test]
    fn a_reopened_note_keeps_its_oldest_expectation() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = RenderJournal::load(dir.path()).unwrap();
        j.begin(&p("a.md"), "first").unwrap();
        j.begin(&p("a.md"), "second").unwrap();
        assert_eq!(j.expected_hash(&p("a.md")), Some("first"));
        drop(j);
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.expected_hash(&p("a.md")), Some("first"));
    }

    #[test]
    fn a_torn_last_line_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut j = RenderJournal::load(dir.path()).unwrap();
            j.begin(&p("a.md"), "aa").unwrap();
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        f.write_all(b"+ bb \"half-writ").unwrap();
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p("a.md"), "aa".into())]);
    }

    #[test]
    fn begin_reports_whether_it_opened_the_entry() {
        let mut j = RenderJournal::in_memory();
        assert!(j.begin(&p("a.md"), "x").unwrap(), "first change opens it");
        assert!(
            !j.begin(&p("a.md"), "y").unwrap(),
            "a later change finds it already open"
        );
    }

    /// A torn append in the middle of a multi-byte character (disk full)
    /// costs that one line only — the rest of the journal still loads.
    #[test]
    fn a_line_with_broken_utf8_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut j = RenderJournal::load(dir.path()).unwrap();
            j.begin(&p("నోట్.md"), "aa").unwrap();
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        // Torn mid-character AND mid-line (no newline): the crash case.
        f.write_all(b"+ bb \"\xe0\xb0").unwrap();
        drop(f);
        {
            let mut j = RenderJournal::load(dir.path()).unwrap();
            j.begin(&p("later.md"), "cc").unwrap();
        }
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(
            j.snapshot(),
            vec![(p("later.md"), "cc".into()), (p("నోట్.md"), "aa".into())]
        );
    }

    #[test]
    fn an_unreadable_journal_is_an_error_not_an_empty_journal() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(FILE_NAME)).unwrap(); // reading a dir fails
        assert!(RenderJournal::load(dir.path()).is_err());
    }

    #[test]
    fn compaction_keeps_exactly_the_open_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = RenderJournal::load(dir.path()).unwrap();
        j.begin(&p("keep.md"), "k").unwrap();
        for i in 0..COMPACT_AFTER_LINES {
            let n = p(&format!("n{i}.md"));
            j.begin(&n, "x").unwrap();
            j.done(&n).unwrap();
        }
        assert!(j.lines < COMPACT_AFTER_LINES, "the log was compacted");
        drop(j);
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p("keep.md"), "k".into())]);
    }

    const NFC: &str = "caf\u{e9}.md";
    const NFD: &str = "cafe\u{301}.md";

    /// F3: two spellings of one name are ONE entry. A second `begin` under the
    /// other spelling finds the first open and keeps its (oldest) expectation.
    #[test]
    fn f3_two_spellings_are_one_entry_and_the_oldest_expectation_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = RenderJournal::load(dir.path()).unwrap();
        assert!(j.begin(&p(NFD), "first").unwrap());
        assert!(!j.begin(&p(NFC), "second").unwrap(), "already open");
        assert!(j.contains(&p(NFC)) && j.contains(&p(NFD)));
        assert_eq!(j.expected_hash(&p(NFC)), Some("first"));
        assert_eq!(j.snapshot(), vec![(p(NFC), "first".into())]);
        j.done(&p(NFC)).unwrap();
        assert!(!j.contains(&p(NFD)), "done under one spelling closes both");
    }

    /// F3 migration: a log written by a build that kept the raw spelling holds
    /// the note under two names. It loads as one canonical entry, the OLDEST
    /// expectation wins, and the file itself is rewritten canonically.
    #[test]
    fn f3_a_log_with_mixed_spellings_loads_canonical_and_merged() {
        let dir = tempfile::tempdir().unwrap();
        let log = format!(
            "+ oldest {}\n+ newer {}\n+ other {}\n",
            serde_json::to_string(NFD).unwrap(),
            serde_json::to_string(NFC).unwrap(),
            serde_json::to_string("plain.md").unwrap(),
        );
        fs::write(dir.path().join(FILE_NAME), log).unwrap();
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(
            j.snapshot(),
            vec![(p(NFC), "oldest".into()), (p("plain.md"), "other".into())]
        );
        assert!(j.contains(&p(NFD)));
        drop(j);
        let rewritten = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            !rewritten.contains(NFD) && rewritten.contains(NFC),
            "the log was not rewritten canonically: {rewritten}"
        );
        // And it reloads to the same state.
        let again = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(again.expected_hash(&p(NFD)), Some("oldest"));
    }

    /// F3 migration: an old `done` line under the other spelling still closes it.
    #[test]
    fn f3_a_done_line_under_the_other_spelling_closes_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let log = format!(
            "+ h {}\n- {}\n",
            serde_json::to_string(NFD).unwrap(),
            serde_json::to_string(NFC).unwrap(),
        );
        fs::write(dir.path().join(FILE_NAME), log).unwrap();
        assert!(RenderJournal::load(dir.path())
            .unwrap()
            .snapshot()
            .is_empty());
    }

    fn write_log(dir: &std::path::Path, lines: &[(&str, &str)]) {
        let mut log = String::new();
        for (sign, rest) in lines {
            // `rest` is `hash name` for a `+` and `name` for a `-`.
            match rest.split_once(' ') {
                Some((hash, name)) if *sign == "+" => log.push_str(&format!(
                    "+ {hash} {}\n",
                    serde_json::to_string(name).unwrap()
                )),
                _ => log.push_str(&format!("- {}\n", serde_json::to_string(rest).unwrap())),
            }
        }
        fs::write(dir.join(FILE_NAME), log).unwrap();
    }

    /// GB-5: the audit's exact log. An old build (raw names) opened the note
    /// under BOTH spellings and closed only the decomposed one; the canonical
    /// spelling is still pending. Folding each line as it was read read the `-`
    /// as closing the whole identity: nothing loaded open, the pending render
    /// was lost and the stale file could be ingested back (the N4 bug).
    #[test]
    fn gb_an_old_log_that_closed_one_spelling_keeps_the_other_open() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            &[
                ("+", &format!("h1 {NFD}")),
                ("+", &format!("h2 {NFC}")),
                ("-", NFD),
            ],
        );
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p(NFC), "h2".into())]);
        assert!(j.contains(&p(NFC)) && j.contains(&p(NFD)));
        drop(j);
        // It reloads to the same state (the log needs no rewrite: what is still
        // open is already in the canonical spelling).
        let again = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(again.snapshot(), vec![(p(NFC), "h2".into())]);
    }

    /// The mirror: the canonical spelling was closed, the decomposed one is
    /// still open (and is the oldest).
    #[test]
    fn gb_closing_the_canonical_spelling_keeps_the_decomposed_one_open() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            &[
                ("+", &format!("h1 {NFD}")),
                ("+", &format!("h2 {NFC}")),
                ("-", NFC),
            ],
        );
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p(NFC), "h1".into())]);
    }

    /// Entries still open are folded OLDEST first, whatever their names sort as,
    /// and a note closed under its own spelling stays closed.
    #[test]
    fn gb_the_fold_keeps_the_oldest_expectation_of_the_notes_still_open() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            &[
                ("+", &format!("first {NFC}")),
                ("+", "other x.md"),
                ("+", &format!("later {NFD}")),
                ("-", "x.md"),
            ],
        );
        // NFC was opened first: it keeps its own (older) expectation.
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p(NFC), "first".into())]);

        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            &[
                ("+", &format!("first {NFD}")),
                ("+", &format!("later {NFC}")),
            ],
        );
        let j = RenderJournal::load(dir.path()).unwrap();
        assert_eq!(j.snapshot(), vec![(p(NFC), "first".into())]);
    }

    /// A build that keys canonically wrote `- <canonical>` for a note an earlier
    /// build opened under another spelling (its rewrite had not succeeded): an
    /// old build never writes a `-` for something that is not open, so this line
    /// is a canonical `done` and closes every spelling.
    #[test]
    fn gb_a_canonical_done_line_closes_a_note_opened_under_another_spelling() {
        let dir = tempfile::tempdir().unwrap();
        write_log(dir.path(), &[("+", &format!("h {NFD}")), ("-", NFC)]);
        assert!(RenderJournal::load(dir.path())
            .unwrap()
            .snapshot()
            .is_empty());
    }

    /// A migrated journal keeps working: `done` closes the entry for good.
    #[test]
    fn gb_a_migrated_journal_closes_and_stays_closed() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            &[
                ("+", &format!("h1 {NFD}")),
                ("+", &format!("h2 {NFC}")),
                ("-", NFD),
            ],
        );
        {
            let mut j = RenderJournal::load(dir.path()).unwrap();
            j.done(&p(NFD)).unwrap();
        }
        assert!(RenderJournal::load(dir.path())
            .unwrap()
            .snapshot()
            .is_empty());
    }
}

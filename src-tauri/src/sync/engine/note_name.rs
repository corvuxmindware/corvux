//! Note identity vs. the exact name on disk (F3, 2026-12-13).
//!
//! A note's IDENTITY is its canonical (NFC) roost-relative path
//! ([`NotePath::canonical`]): that is what every lock, journal, outbox row,
//! delete intent, document and wire message is keyed by. Two files whose names
//! differ only in Unicode form (`caf\u{e9}.md` vs `cafe\u{301}.md`) are one note
//! to sync. On a filesystem that tells them apart (NTFS, Linux) both can exist
//! side by side with different text; on APFS they are one file.
//!
//! The FILE is still opened by its exact on-disk spelling. This module is the
//! only place that maps one to the other:
//!
//! - [`AliasFs`] wraps the roost backend (`peer::resolve_fs` is the one door
//!   sync uses) and turns a canonical key into the exact spelling: the key
//!   itself first, else a directory listing accepting EXACTLY ONE entry whose
//!   NFC equals the key (per path component, so a differently-spelled FOLDER is
//!   found too). Two matches are a [`NameCollision`]: the operation is refused,
//!   never guessed. It runs on every backend (native, Android SAF) because it
//!   only uses `RoostFs::list`; the Kotlin `findChild` still matches names
//!   exactly, and this layer is what compensates.
//! - [`classify_listing`] is the pure scan-time twin: from one walk of the roost
//!   it separates ingestible notes from names that collide, so a scan ingests
//!   NEITHER of two colliding files, touches neither, and re-checks next time.
//!
//! A name that cannot have another spelling skips all of this (no allocation, no
//! extra call): see [`can_have_other_spelling`]. That is NOT the same as "pure
//! ASCII": three non-ASCII characters have an ASCII canonical form, so `300K.md`
//! can sit on disk as `300<KELVIN SIGN>.md` (review 2026-12-13, audit GB-3).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::roostfs::native::NativeFs;
use crate::roostfs::{CasWrite, Entry, RoostError, RoostFs};
use crate::sync::error::SyncResult;
use crate::sync::protocol::{canonical_note_str, NotePath};

use super::engine::SyncEngine;
use super::state::SyncEvent;

/// Can a name (one path component, or a whole path) exist on disk under
/// another spelling than this one, i.e. is some OTHER string's canonical form
/// equal to it?
///
/// Not for a pure-ASCII name, with three exceptions: the canonical form of
/// U+212A KELVIN SIGN is `K`, of U+037E GREEK QUESTION MARK is `;` and of
/// U+1FEF GREEK VARIA is a backtick. So `300K.md` can be on disk as
/// `300<KELVIN SIGN>.md`, and a check that stops at "the key is ASCII" never
/// lists the folder, never finds the file (the scan skipped it, the watcher
/// dropped its edits, a peer's copy was rendered as a twin). Any name with a
/// non-ASCII character, or with one of those three ASCII characters, may have
/// another spelling. Every other ASCII name keeps the zero-cost fast path. The
/// unit test `gb_the_only_ascii_foldings_are_the_three_listed` proves the list
/// against the Unicode tables.
pub(crate) fn can_have_other_spelling(name: &str) -> bool {
    !name.is_ascii() || name.bytes().any(|b| matches!(b, b'K' | b';' | b'`'))
}

/// The three ASCII characters and the one non-ASCII character each folds from
/// (the table behind [`can_have_other_spelling`]; the unit test
/// `ge_the_probe_table_matches_the_fast_path_predicate` ties the two together,
/// and `gb_the_only_ascii_foldings_are_the_three_listed` proves the table
/// against the Unicode data).
const ASCII_FOLDINGS: [(char, char); 3] = [('K', '\u{212A}'), (';', '\u{37E}'), ('`', '\u{1FEF}')];

/// More foldable characters than this in one name and probing is given up for
/// a listing: `2^4` = 16 spellings, 15 probes at most.
const MAX_PROBED_SITES: usize = 4;

/// Every spelling of a PURE-ASCII name (each foldable character as itself or as
/// its non-ASCII twin), the plain name first. `None` for a name with a
/// non-ASCII character (its other spellings cannot be listed: only a listing
/// finds them) or with more than [`MAX_PROBED_SITES`] foldable characters.
fn ascii_spellings(name: &str) -> Option<Vec<String>> {
    if !name.is_ascii() {
        return None;
    }
    let chars: Vec<char> = name.chars().collect();
    let sites: Vec<(usize, char)> = chars
        .iter()
        .enumerate()
        .filter_map(|(at, c)| {
            ASCII_FOLDINGS
                .iter()
                .find(|(ascii, _)| ascii == c)
                .map(|(_, twin)| (at, *twin))
        })
        .collect();
    if sites.len() > MAX_PROBED_SITES {
        return None;
    }
    let mut out = Vec::with_capacity(1 << sites.len());
    for mask in 0u32..(1 << sites.len()) {
        let mut spelled = chars.clone();
        for (bit, (at, twin)) in sites.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                spelled[*at] = *twin;
            }
        }
        out.push(spelled.into_iter().collect());
    }
    Some(out)
}

/// What probing the exact spellings of one name in one folder found.
enum Probe {
    /// None of them exists.
    Absent,
    /// Exactly one does: that spelling.
    One(String),
    /// Two or more answer "exists". On a volume that folds the spellings
    /// together (APFS treats the KELVIN SIGN and `K` as one name) that is ONE
    /// file, on one that keeps them apart it is a collision: a probe cannot
    /// tell, so the caller lists the folder, which can.
    Several,
}

/// Probe each of `spellings` (one path component) in `dir` with `exists`. Only
/// for a backend whose `exists` is a plain stat (`RoostFs::exists_is_cheap`).
/// An absent or not-a-folder parent means none exist; any other failure is an
/// error (fails closed, like a listing that cannot be read).
async fn probe_spellings(
    fs: &dyn RoostFs,
    dir: &str,
    spellings: &[String],
) -> Result<Probe, RoostError> {
    let mut found: Option<&String> = None;
    for spelling in spellings {
        let present = match fs.exists(&join(dir, spelling)).await {
            Ok(present) => present,
            Err(RoostError::NotFound(_) | RoostError::NotDir(_)) => false,
            Err(e) => return Err(e),
        };
        if present {
            if found.is_some() {
                return Ok(Probe::Several);
            }
            found = Some(spelling);
        }
    }
    Ok(found.map_or(Probe::Absent, |s| Probe::One(s.clone())))
}

/// Two or more on-disk names that are ONE note identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NameCollision {
    /// The canonical path (what sync keys the note by).
    pub identity: String,
    /// The exact on-disk spellings, roost-relative, sorted.
    pub spellings: Vec<String>,
}

impl NameCollision {
    /// The sentence the user sees. Names both spellings and says what to do.
    pub(crate) fn reason(&self) -> String {
        let names = self
            .spellings
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(" and ");
        format!(
            "{names} have the same name written two ways (Unicode forms), so they are one note to sync. \
             Neither was synced or changed. Rename one of them to continue."
        )
    }
}

/// What to do with the names found in one directory for one wanted component.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    /// Nothing there carries that identity.
    Absent,
    /// Exactly one entry does: its exact name.
    Unique(String),
    /// Several do: the exact names (sorted). Never guess.
    Ambiguous(Vec<String>),
}

/// PURE: among the exact `names` of one directory, find those whose canonical
/// form equals `wanted_canonical` (one path component, already canonical).
pub(crate) fn pick_name<'a>(
    names: impl IntoIterator<Item = &'a str>,
    wanted_canonical: &str,
) -> Pick {
    let mut found: Vec<String> = names
        .into_iter()
        .filter(|n| canonical_note_str(n) == wanted_canonical)
        .map(str::to_string)
        .collect();
    found.sort();
    found.dedup();
    match found.len() {
        0 => Pick::Absent,
        1 => Pick::Unique(found.remove(0)),
        _ => Pick::Ambiguous(found),
    }
}

/// The result of walking one canonical key down the roost.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Spelled {
    /// The path as it is on disk: the exact spelling of every part that exists,
    /// the canonical spelling for a part that does not exist (yet).
    Path(String),
    /// A part of the path is ambiguous.
    Collision(NameCollision),
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Walk `rel` (a canonical key) one component at a time, finding the exact
/// on-disk spelling of each component that can have another spelling (see
/// [`can_have_other_spelling`]) with at most ONE look at its parent: a listing,
/// or (GE-1) for a pure-ASCII name on a backend whose `exists` is a plain stat,
/// a probe of each exact spelling (`K` / KELVIN SIGN and the other two foldings;
/// at most 16 spellings), which reads no directory at all. Pass the RAW backend
/// (`AliasFs::raw`), not an `AliasFs`: its own misses would resolve again.
pub(crate) async fn spell_on_disk(fs: &dyn RoostFs, rel: &str) -> Result<Spelled, RoostError> {
    let canonical = canonical_note_str(rel);
    let mut exact = String::new();
    let mut identity = String::new();
    let mut parts = canonical.split('/');
    while let Some(part) = parts.next() {
        if !can_have_other_spelling(part) {
            exact = join(&exact, part);
            identity = join(&identity, part);
            continue;
        }
        identity = join(&identity, part);
        if fs.exists_is_cheap() {
            if let Some(spellings) = ascii_spellings(part) {
                match probe_spellings(fs, &exact, &spellings).await? {
                    Probe::Absent => {
                        // Not on disk (yet): the canonical spelling, and
                        // everything below it cannot exist either.
                        exact = join(&exact, part);
                        for rest in parts {
                            exact = join(&exact, rest);
                        }
                        return Ok(Spelled::Path(exact));
                    }
                    Probe::One(name) => {
                        exact = join(&exact, &name);
                        continue;
                    }
                    // Undecidable by probing: the listing below decides.
                    Probe::Several => {}
                }
            }
        }
        let entries = match fs.list(&exact).await {
            Ok(entries) => entries,
            // The parent is not there: nothing below it exists either.
            Err(RoostError::NotFound(_) | RoostError::NotDir(_)) => {
                exact = join(&exact, part);
                for rest in parts {
                    exact = join(&exact, rest);
                }
                return Ok(Spelled::Path(exact));
            }
            Err(e) => return Err(e),
        };
        match pick_name(entries.iter().map(|e| e.name.as_str()), part) {
            Pick::Unique(name) => exact = join(&exact, &name),
            Pick::Absent => {
                // Not on disk (yet): the canonical spelling, and everything
                // below it cannot exist either.
                exact = join(&exact, part);
                for rest in parts {
                    exact = join(&exact, rest);
                }
                return Ok(Spelled::Path(exact));
            }
            Pick::Ambiguous(names) => {
                return Ok(Spelled::Collision(NameCollision {
                    identity,
                    spellings: names.into_iter().map(|n| join(&exact, &n)).collect(),
                }));
            }
        }
    }
    Ok(Spelled::Path(exact))
}

fn collision_error(c: &NameCollision) -> RoostError {
    RoostError::NameCollision(c.reason())
}

/// Is the note `key` ambiguous on disk? `Ok(Some)` names the colliding
/// spellings. Runs a listing per component that can have another spelling, so
/// callers use it only where a collision decides whether to ingest or write
/// (watcher, editor save, render).
pub(crate) async fn name_collision(
    fs: &dyn RoostFs,
    key: &NotePath,
) -> Result<Option<NameCollision>, RoostError> {
    if !can_have_other_spelling(&key.0) {
        return Ok(None);
    }
    match spell_on_disk(fs, &key.0).await? {
        Spelled::Collision(c) => Ok(Some(c)),
        Spelled::Path(_) => Ok(None),
    }
}

/// The roost backend as seen by sync: every note is addressed by its canonical
/// key and opened by its exact on-disk spelling. See the module docs.
pub(crate) struct AliasFs<'a> {
    inner: Held<'a>,
}

enum Held<'a> {
    Borrowed(&'a dyn RoostFs),
    Owned(NativeFs),
}

impl<'a> AliasFs<'a> {
    pub(crate) fn borrowed(fs: &'a dyn RoostFs) -> Self {
        Self {
            inner: Held::Borrowed(fs),
        }
    }

    pub(crate) fn owned(fs: NativeFs) -> Self {
        Self {
            inner: Held::Owned(fs),
        }
    }

    fn fs(&self) -> &dyn RoostFs {
        match &self.inner {
            Held::Borrowed(f) => *f,
            Held::Owned(n) => n,
        }
    }

    /// The backend underneath, with NO name resolution: a caller that has
    /// already resolved a note's exact on-disk path (once, with
    /// [`spell_on_disk`]) reads and writes THAT path through this, so one
    /// operation costs one resolution instead of one per read, retry and write.
    pub(crate) fn raw(&self) -> &dyn RoostFs {
        self.fs()
    }

    /// For a read-like operation that just failed with `NotFound` on `rel`: the
    /// exact spelling of the file that IS there, if exactly one is. `Ok(None)` =
    /// nothing under another spelling either (the original error stands).
    ///
    /// No gate on the name here: this only runs after an exact-name MISS, and
    /// `spell_on_disk` lists nothing for a name that cannot have another
    /// spelling. (An `is_ascii` early return used to hide a file spelled with a
    /// KELVIN SIGN behind the ASCII key `K`.)
    async fn alias_of(&self, rel: &str) -> Result<Option<String>, RoostError> {
        match spell_on_disk(self.fs(), rel).await? {
            Spelled::Path(p) if p != rel => Ok(Some(p)),
            Spelled::Path(_) => Ok(None),
            Spelled::Collision(c) => Err(collision_error(&c)),
        }
    }

    /// For a write-like operation: the exact spelling to write to. An existing
    /// file (or folder) under another spelling is the note's own: its name is
    /// kept. Two candidates refuse the write. A name that does not exist yet is
    /// created with the canonical spelling.
    async fn target_of(&self, rel: &str) -> Result<String, RoostError> {
        if !can_have_other_spelling(rel) {
            return Ok(rel.to_string());
        }
        match spell_on_disk(self.fs(), rel).await? {
            Spelled::Path(p) => Ok(p),
            Spelled::Collision(c) => Err(collision_error(&c)),
        }
    }
}

#[async_trait]
impl RoostFs for AliasFs<'_> {
    async fn list(&self, rel_dir: &str) -> Result<Vec<Entry>, RoostError> {
        match self.fs().list(rel_dir).await {
            Err(RoostError::NotFound(m)) => match self.alias_of(rel_dir).await? {
                Some(exact) => self.fs().list(&exact).await,
                None => Err(RoostError::NotFound(m)),
            },
            other => other,
        }
    }

    // Delegated, not defaulted: the SAF backend overrides this with one bulk walk.
    async fn list_recursive(&self, rel_dir: &str) -> Result<Vec<Entry>, RoostError> {
        match self.fs().list_recursive(rel_dir).await {
            Err(RoostError::NotFound(m)) => match self.alias_of(rel_dir).await? {
                Some(exact) => self.fs().list_recursive(&exact).await,
                None => Err(RoostError::NotFound(m)),
            },
            other => other,
        }
    }

    async fn read(&self, rel: &str) -> Result<Vec<u8>, RoostError> {
        match self.fs().read(rel).await {
            Err(RoostError::NotFound(m)) => match self.alias_of(rel).await? {
                Some(exact) => self.fs().read(&exact).await,
                None => Err(RoostError::NotFound(m)),
            },
            other => other,
        }
    }

    async fn write_atomic(&self, rel: &str, bytes: &[u8]) -> Result<(), RoostError> {
        let target = self.target_of(rel).await?;
        self.fs().write_atomic(&target, bytes).await
    }

    async fn write_atomic_if_unchanged(
        &self,
        rel: &str,
        bytes: &[u8],
        expected: Option<&[u8]>,
    ) -> Result<CasWrite, RoostError> {
        let target = self.target_of(rel).await?;
        self.fs()
            .write_atomic_if_unchanged(&target, bytes, expected)
            .await
    }

    async fn create(&self, rel: &str, initial: &[u8]) -> Result<(), RoostError> {
        let target = self.target_of(rel).await?;
        self.fs().create(&target, initial).await
    }

    async fn trash(&self, rel: &str) -> Result<(), RoostError> {
        // Destructive: resolved through the listing, never exact-first, so two
        // candidates refuse instead of trashing whichever the OS finds first.
        let target = self.target_of(rel).await?;
        self.fs().trash(&target).await
    }

    async fn trash_expecting(&self, rel: &str, expected: &[String]) -> Result<(), RoostError> {
        let target = self.target_of(rel).await?;
        self.fs().trash_expecting(&target, expected).await
    }

    async fn rename(&self, from_rel: &str, to_rel: &str) -> Result<(), RoostError> {
        let from = match self.fs().exists(from_rel).await {
            Ok(false) => self
                .alias_of(from_rel)
                .await?
                .unwrap_or_else(|| from_rel.to_string()),
            _ => from_rel.to_string(),
        };
        let to = self.target_of(to_rel).await?;
        self.fs().rename(&from, &to).await
    }

    async fn mkdir(&self, rel_dir: &str) -> Result<(), RoostError> {
        let target = self.target_of(rel_dir).await?;
        self.fs().mkdir(&target).await
    }

    async fn rmdir(&self, rel_dir: &str) -> Result<(), RoostError> {
        match self.fs().rmdir(rel_dir).await {
            Err(RoostError::NotFound(m)) => match self.alias_of(rel_dir).await? {
                Some(exact) => self.fs().rmdir(&exact).await,
                None => Err(RoostError::NotFound(m)),
            },
            other => other,
        }
    }

    async fn exists(&self, rel: &str) -> Result<bool, RoostError> {
        match self.fs().exists(rel).await {
            Ok(false) => match self.alias_of(rel).await {
                Ok(found) => Ok(found.is_some()),
                // Two spellings are there: something exists under this name.
                Err(RoostError::NameCollision(_)) => Ok(true),
                Err(e) => Err(e),
            },
            other => other,
        }
    }

    fn exists_is_cheap(&self) -> bool {
        self.fs().exists_is_cheap()
    }

    fn display_root(&self) -> &str {
        self.fs().display_root()
    }

    fn root_id(&self) -> String {
        self.fs().root_id()
    }
}

/// One walk of the roost, sorted into notes sync may ingest and names that
/// collide (see [`classify_listing`]).
#[derive(Debug, Default)]
pub(crate) struct ListingNames {
    /// Ingestible notes: their canonical identity, in listing order.
    pub notes: Vec<NotePath>,
    /// Names that must not be ingested, one entry per identity (a file, or a
    /// FOLDER whose different spellings both exist).
    pub collisions: Vec<NameCollision>,
    /// For an ingestible note whose on-disk spelling is NOT its canonical key:
    /// canonical key -> the exact path this listing found. The walk already knows
    /// it, so the reader opens that path instead of listing the folder again for
    /// every such note (GE-1). Empty for a roost whose names are all canonical.
    pub exact: HashMap<String, String>,
}

/// PURE: split a flat listing of exact roost-relative file paths into notes to
/// ingest and collisions. Two files with one canonical path collide; two
/// FOLDERS with one canonical path collide and every file below either of them
/// is held back with them (their names resolve through an ambiguous folder).
/// Colliding names are ingested NEITHER way; nothing here touches the files.
pub(crate) fn classify_listing(rels: Vec<String>) -> ListingNames {
    // Identities that have two or more exact spellings among `exacts`. A
    // collision needs at least one non-canonical spelling, so only those are
    // indexed (a plain listing costs one `is_ascii` check per path).
    fn collisions_among(exacts: &[&str]) -> BTreeMap<String, Vec<String>> {
        let mut by_identity: HashMap<String, Vec<String>> = HashMap::new();
        for exact in exacts {
            if let std::borrow::Cow::Owned(identity) = canonical_note_str(exact) {
                by_identity
                    .entry(identity)
                    .or_default()
                    .push((*exact).to_string());
            }
        }
        if by_identity.is_empty() {
            return BTreeMap::new();
        }
        // The canonical spelling itself, when present, is one more spelling.
        for exact in exacts {
            if let Some(group) = by_identity.get_mut(*exact) {
                group.push((*exact).to_string());
            }
        }
        by_identity
            .into_iter()
            .filter_map(|(identity, mut spellings)| {
                spellings.sort();
                spellings.dedup();
                (spellings.len() > 1).then_some((identity, spellings))
            })
            .collect()
    }

    // Is any folder ABOVE `path` in `held`?
    fn under_any(path: &str, held: &HashSet<&str>) -> bool {
        let mut end = 0;
        while let Some(slash) = path[end..].find('/') {
            end += slash;
            if held.contains(&path[..end]) {
                return true;
            }
            end += 1;
        }
        false
    }

    // Every folder that holds a listed file.
    let mut dirs: HashSet<&str> = HashSet::new();
    for rel in &rels {
        let mut end = 0;
        while let Some(slash) = rel[end..].find('/') {
            end += slash;
            dirs.insert(&rel[..end]);
            end += 1;
        }
    }
    let dir_list: Vec<&str> = dirs.into_iter().collect();
    let dir_collisions = collisions_among(&dir_list);
    let file_list: Vec<&str> = rels.iter().map(String::as_str).collect();
    let file_collisions = collisions_among(&file_list);

    let mut collisions: Vec<NameCollision> = Vec::new();
    // Colliding folders, shallowest first: a collision under an already
    // colliding folder is the same problem and is not reported twice.
    let mut held_back: HashSet<&str> = HashSet::new();
    let mut by_depth: Vec<(&String, &Vec<String>)> = dir_collisions.iter().collect();
    by_depth.sort_by_key(|(identity, _)| identity.matches('/').count());
    for (identity, spellings) in by_depth {
        let nested = spellings.iter().any(|s| under_any(s, &held_back));
        for spelling in spellings {
            held_back.insert(spelling.as_str());
        }
        if !nested {
            collisions.push(NameCollision {
                identity: identity.clone(),
                spellings: spellings.clone(),
            });
        }
    }
    let mut colliding_files: HashSet<&str> = HashSet::new();
    for (identity, spellings) in &file_collisions {
        colliding_files.extend(spellings.iter().map(String::as_str));
        if !spellings.iter().any(|s| under_any(s, &held_back)) {
            collisions.push(NameCollision {
                identity: identity.clone(),
                spellings: spellings.clone(),
            });
        }
    }

    let mut notes = Vec::with_capacity(rels.len());
    let mut exact = HashMap::new();
    for rel in &rels {
        if colliding_files.contains(rel.as_str()) || under_any(rel, &held_back) {
            continue;
        }
        let note = NotePath::canonical(rel);
        if note.0 != *rel {
            exact.insert(note.0.clone(), rel.clone());
        }
        notes.push(note);
    }
    collisions.sort_by(|a, b| a.identity.cmp(&b.identity));
    ListingNames {
        notes,
        collisions,
        exact,
    }
}

/// Which collisions the user has already been told about, so a repeated scan
/// says it ONCE per collision, and says it again if it comes back.
#[derive(Default)]
pub(super) struct CollisionWarnings {
    warned: Mutex<HashSet<String>>,
}

impl CollisionWarnings {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.warned.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True the first time `identity` is reported (until it is cleared).
    pub(super) fn first_time(&self, identity: &str) -> bool {
        self.lock().insert(identity.to_string())
    }

    /// Forget every warned identity not in `still_colliding`: the user fixed it,
    /// so a later recurrence is news again.
    pub(super) fn retain_only(&self, still_colliding: &HashSet<String>) {
        self.lock().retain(|id| still_colliding.contains(id));
    }

    /// The warned identities at or below `prefix` (a note path, or a folder:
    /// `prefix` itself and everything under `prefix/`).
    fn under(&self, prefix: &str) -> Vec<String> {
        let below = format!("{prefix}/");
        self.lock()
            .iter()
            .filter(|id| id.as_str() == prefix || id.starts_with(&below))
            .cloned()
            .collect()
    }

    fn forget(&self, identity: &str) {
        self.lock().remove(identity);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// What looking at a note's name on disk found.
pub(super) enum NameCheck {
    /// One file (or none yet) answers to this identity: its EXACT on-disk path
    /// (the canonical spelling for a part that does not exist yet).
    Clear(String),
    /// Two or more do (the user was told, once).
    Collides,
    /// The folder could not be looked at, so nothing can be said about it.
    Unreadable(RoostError),
}

impl SyncEngine {
    /// Tell the user about a name collision, once (see [`CollisionWarnings`]).
    pub(super) fn warn_name_collision(&self, collision: &NameCollision) {
        if self
            .inner
            .name_warnings
            .first_time(collision.identity.as_str())
        {
            tracing::warn!(note = %collision.identity, spellings = ?collision.spellings, "sync: two files have the same name written two ways — ingesting neither");
            let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                path: collision.identity.clone(),
                reason: collision.reason(),
            });
        }
    }

    /// After a full walk: forget the warnings for collisions that are gone.
    pub(super) fn retain_name_warnings(&self, collisions: &[NameCollision]) {
        let still: HashSet<String> = collisions.iter().map(|c| c.identity.clone()).collect();
        self.inner.name_warnings.retain_only(&still);
    }

    /// A file or folder at `under` was removed or renamed: forget the warning of
    /// every collision at or below it that is gone now, so a recurrence is news
    /// again without waiting for the next scan. A collision that is still there
    /// (a third spelling, a listing that fails) keeps its warning: this never
    /// makes the user hear about the same collision twice.
    pub(super) async fn forget_resolved_name_warnings(&self, under: &str) {
        let warned = self.inner.name_warnings.under(under);
        if warned.is_empty() {
            return;
        }
        let fsh = super::peer::resolve_fs(&self.inner.roost, self.inner.roost_fs.as_deref());
        for identity in warned {
            let key = NotePath::canonical(&identity);
            if matches!(name_collision(fsh.raw(), &key).await, Ok(None)) {
                self.inner.name_warnings.forget(&identity);
            }
        }
    }

    /// Look at `note`'s name on disk. Warns (once) if it is ambiguous. A listing
    /// that fails is its own answer, NOT "no collision": the caller decides what
    /// to do without knowing. Callers hold the note's lock.
    ///
    /// GE-1: a clear answer carries the note's EXACT on-disk path. A caller that
    /// goes on to read or write the file does so at that path on the raw backend
    /// (`MaybeNative::raw`), so the operation resolves the name ONCE: at most one
    /// listing per folder that can hold another spelling, none for a plain ASCII
    /// name on a native roost (see [`spell_on_disk`]), instead of one per read,
    /// retry and write.
    pub(super) async fn check_note_name(&self, note: &NotePath) -> NameCheck {
        if !can_have_other_spelling(&note.0) {
            return NameCheck::Clear(note.0.clone());
        }
        let fsh = super::peer::resolve_fs(&self.inner.roost, self.inner.roost_fs.as_deref());
        match spell_on_disk(fsh.raw(), &note.0).await {
            Ok(Spelled::Path(exact)) => NameCheck::Clear(exact),
            Ok(Spelled::Collision(collision)) => {
                self.warn_name_collision(&collision);
                NameCheck::Collides
            }
            Err(e) => NameCheck::Unreadable(e),
        }
    }

    /// The gate every LOCAL ingest of a note passes, under the note's lock and
    /// before anything is read: `Ok(true)` = ingest; `Ok(false)` = two files have
    /// this name (ingest neither, the user was told); `Err` = the name could not
    /// be checked, which FAILS CLOSED. Ingesting on a guess is how the other
    /// spelling's text would end up in this note, and an edit that is dropped
    /// without a word never syncs, so the failure is surfaced like a failed read.
    pub(super) async fn clear_to_ingest(&self, note: &NotePath) -> SyncResult<bool> {
        Ok(self.clear_to_ingest_exact(note).await?.is_some())
    }

    /// [`Self::clear_to_ingest`] that returns the exact on-disk path of the note
    /// when it may be ingested (`None` = ingest neither file).
    pub(super) async fn clear_to_ingest_exact(
        &self,
        note: &NotePath,
    ) -> SyncResult<Option<String>> {
        match self.check_note_name(note).await {
            NameCheck::Clear(exact) => Ok(Some(exact)),
            NameCheck::Collides => Ok(None),
            NameCheck::Unreadable(e) => {
                let _ = self.inner.events.send(SyncEvent::NoteSyncFailed {
                    path: note.0.clone(),
                    reason: format!("could not check the note's file name on disk: {e}"),
                });
                Err(std::io::Error::other(e.to_string()).into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NFC: &str = "caf\u{e9}.md";
    const NFD: &str = "cafe\u{301}.md";

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn f3_pick_name_finds_the_one_spelling() {
        assert_eq!(pick_name([NFD, "x.md"], NFC), Pick::Unique(NFD.into()));
        assert_eq!(pick_name([NFC, "x.md"], NFC), Pick::Unique(NFC.into()));
        assert_eq!(pick_name(["x.md"], NFC), Pick::Absent);
    }

    #[test]
    fn f3_pick_name_refuses_two_spellings() {
        let picked = pick_name([NFC, NFD], NFC);
        let mut expected = vec![NFC.to_string(), NFD.to_string()];
        expected.sort();
        assert_eq!(picked, Pick::Ambiguous(expected));
    }

    #[test]
    fn f3_listing_with_both_spellings_ingests_neither() {
        let out = classify_listing(names(&[NFC, NFD, "plain.md"]));
        assert_eq!(out.notes, vec![NotePath("plain.md".into())]);
        assert_eq!(out.collisions.len(), 1);
        assert_eq!(out.collisions[0].identity, NFC);
        assert_eq!(out.collisions[0].spellings.len(), 2);
        let reason = out.collisions[0].reason();
        assert!(reason.contains(NFC) && reason.contains(NFD), "{reason}");
    }

    #[test]
    fn f3_listing_with_one_spelling_ingests_it_under_the_canonical_key() {
        let out = classify_listing(names(&[NFD, "plain.md"]));
        assert!(out.collisions.is_empty());
        assert_eq!(
            out.notes,
            vec![NotePath(NFC.into()), NotePath("plain.md".into())]
        );
    }

    #[test]
    fn f3_colliding_folders_hold_back_every_note_below_them() {
        let nfc_dir = "caf\u{e9}";
        let nfd_dir = "cafe\u{301}";
        let out = classify_listing(names(&[
            &format!("{nfc_dir}/a.md"),
            &format!("{nfd_dir}/b.md"),
            "other/c.md",
        ]));
        assert_eq!(out.notes, vec![NotePath("other/c.md".into())]);
        assert_eq!(out.collisions.len(), 1);
        assert_eq!(out.collisions[0].identity, nfc_dir);
        assert!(out.collisions[0].spellings.contains(&nfc_dir.to_string()));
        assert!(out.collisions[0].spellings.contains(&nfd_dir.to_string()));
    }

    #[test]
    fn f3_same_file_name_in_colliding_folders_is_one_collision_not_two_notes() {
        let out = classify_listing(names(&["caf\u{e9}/x.md", "cafe\u{301}/x.md"]));
        assert!(out.notes.is_empty());
        assert!(!out.collisions.is_empty());
    }

    #[test]
    fn f3_ascii_only_listing_is_untouched() {
        let rels = names(&["a.md", "dir/b.md", "dir/sub/c.md"]);
        let out = classify_listing(rels.clone());
        assert!(out.collisions.is_empty());
        assert_eq!(
            out.notes,
            rels.into_iter().map(NotePath).collect::<Vec<_>>()
        );
    }

    #[test]
    fn f3_warnings_say_it_once_and_again_after_it_clears() {
        let warnings = CollisionWarnings::default();
        assert!(warnings.first_time("a"));
        assert!(!warnings.first_time("a"), "second scan stays quiet");
        warnings.retain_only(&HashSet::new());
        assert_eq!(warnings.len(), 0);
        assert!(warnings.first_time("a"), "a recurrence is news again");
    }

    // ── AliasFs over an in-memory filesystem that tells the spellings apart ──
    //
    // The pure variants of the disk-access tests: they run on every platform,
    // including ones whose real filesystem folds the spellings together.

    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A tiny roost whose names are compared EXACTLY (like NTFS / ext4).
    #[derive(Default)]
    struct NameFs {
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        dirs: Mutex<BTreeSet<String>>,
        lists: AtomicUsize,
        cheap_exists: bool,
    }

    impl NameFs {
        fn with_files(files: &[(&str, &str)]) -> Self {
            let fs = Self::default();
            for (rel, text) in files {
                fs.files
                    .lock()
                    .unwrap()
                    .insert((*rel).to_string(), text.as_bytes().to_vec());
                let mut dir = String::new();
                let parts: Vec<&str> = rel.split('/').collect();
                for part in &parts[..parts.len() - 1] {
                    dir = join(&dir, part);
                    fs.dirs.lock().unwrap().insert(dir.clone());
                }
            }
            fs
        }

        fn text(&self, rel: &str) -> Option<String> {
            self.files
                .lock()
                .unwrap()
                .get(rel)
                .map(|b| String::from_utf8(b.clone()).unwrap())
        }

        fn names(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }

        fn parent_of(rel: &str) -> &str {
            rel.rsplit_once('/').map_or("", |(parent, _)| parent)
        }

        fn has_dir(&self, dir: &str) -> bool {
            dir.is_empty() || self.dirs.lock().unwrap().contains(dir)
        }
    }

    #[async_trait]
    impl RoostFs for NameFs {
        async fn list(&self, rel_dir: &str) -> Result<Vec<Entry>, RoostError> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            if !self.has_dir(rel_dir) {
                return Err(RoostError::NotFound(rel_dir.into()));
            }
            let mut out = Vec::new();
            for rel in self.files.lock().unwrap().keys() {
                if Self::parent_of(rel) == rel_dir {
                    out.push(Entry {
                        name: rel.rsplit('/').next().unwrap().to_string(),
                        rel_path: rel.clone(),
                        is_dir: false,
                    });
                }
            }
            for dir in self.dirs.lock().unwrap().iter() {
                if Self::parent_of(dir) == rel_dir {
                    out.push(Entry {
                        name: dir.rsplit('/').next().unwrap().to_string(),
                        rel_path: dir.clone(),
                        is_dir: true,
                    });
                }
            }
            Ok(out)
        }
        async fn read(&self, rel: &str) -> Result<Vec<u8>, RoostError> {
            self.files
                .lock()
                .unwrap()
                .get(rel)
                .cloned()
                .ok_or_else(|| RoostError::NotFound(rel.into()))
        }
        async fn write_atomic(&self, rel: &str, bytes: &[u8]) -> Result<(), RoostError> {
            if !self.has_dir(Self::parent_of(rel)) {
                return Err(RoostError::NotFound(rel.into()));
            }
            self.files
                .lock()
                .unwrap()
                .insert(rel.to_string(), bytes.to_vec());
            Ok(())
        }
        async fn create(&self, rel: &str, initial: &[u8]) -> Result<(), RoostError> {
            if self.files.lock().unwrap().contains_key(rel) {
                return Err(RoostError::AlreadyExists(rel.into()));
            }
            self.write_atomic(rel, initial).await
        }
        async fn trash(&self, rel: &str) -> Result<(), RoostError> {
            self.files
                .lock()
                .unwrap()
                .remove(rel)
                .map(|_| ())
                .ok_or_else(|| RoostError::NotFound(rel.into()))
        }
        async fn rename(&self, from_rel: &str, to_rel: &str) -> Result<(), RoostError> {
            let bytes = self.read(from_rel).await?;
            self.files.lock().unwrap().remove(from_rel);
            self.write_atomic(to_rel, &bytes).await
        }
        async fn mkdir(&self, rel_dir: &str) -> Result<(), RoostError> {
            if !self.dirs.lock().unwrap().insert(rel_dir.to_string()) {
                return Err(RoostError::AlreadyExists(rel_dir.into()));
            }
            Ok(())
        }
        async fn rmdir(&self, rel_dir: &str) -> Result<(), RoostError> {
            if self.dirs.lock().unwrap().remove(rel_dir) {
                Ok(())
            } else {
                Err(RoostError::NotFound(rel_dir.into()))
            }
        }
        async fn exists(&self, rel: &str) -> Result<bool, RoostError> {
            Ok(self.files.lock().unwrap().contains_key(rel)
                || self.dirs.lock().unwrap().contains(rel))
        }
        fn exists_is_cheap(&self) -> bool {
            self.cheap_exists
        }
        fn display_root(&self) -> &str {
            "mem"
        }
        fn root_id(&self) -> String {
            "mem".into()
        }
    }

    const DIR_NFC: &str = "caf\u{e9}";
    const DIR_NFD: &str = "cafe\u{301}";
    /// Two DIFFERENT non-canonical spellings of one name (combining marks in
    /// the two orders): neither is the canonical form.
    const ODD_A: &str = "a\u{301}\u{323}.md";
    const ODD_B: &str = "a\u{323}\u{301}.md";

    #[tokio::test]
    async fn f3_disk_access_prefers_the_exact_spelling() {
        let mem = NameFs::with_files(&[(NFC, "exact")]);
        let fs = AliasFs::borrowed(&mem);
        assert_eq!(fs.read(NFC).await.unwrap(), b"exact");
        assert!(fs.exists(NFC).await.unwrap());
        assert_eq!(
            mem.lists.load(Ordering::SeqCst),
            0,
            "no listing needed for a hit"
        );
    }

    #[tokio::test]
    async fn f3_disk_access_finds_the_one_alias() {
        let mem = NameFs::with_files(&[(NFD, "decomposed"), ("other.md", "x")]);
        let fs = AliasFs::borrowed(&mem);
        // The canonical key reads the file under ITS spelling.
        assert_eq!(fs.read(NFC).await.unwrap(), b"decomposed");
        assert!(fs.exists(NFC).await.unwrap());
        assert!(!fs.exists("missing\u{e9}.md").await.unwrap());
        // A write goes to that same file: never a second, canonical twin.
        fs.write_atomic(NFC, b"updated").await.unwrap();
        assert_eq!(mem.names(), vec![NFD.to_string(), "other.md".to_string()]);
        assert_eq!(mem.text(NFD).unwrap(), "updated");
        // So does a create-only write (it is already there), and a trash.
        assert!(matches!(
            fs.create(NFC, b"y").await,
            Err(RoostError::AlreadyExists(_))
        ));
        fs.trash(NFC).await.unwrap();
        assert_eq!(mem.names(), vec!["other.md".to_string()]);
    }

    #[tokio::test]
    async fn f3_disk_access_refuses_two_aliases_and_guesses_nothing() {
        let mem = NameFs::with_files(&[(ODD_A, "a"), (ODD_B, "b")]);
        let fs = AliasFs::borrowed(&mem);
        let key = NotePath::canonical(ODD_A).0;
        assert_ne!(key, ODD_A);
        assert_ne!(key, ODD_B);
        for outcome in [
            fs.read(&key).await.map(|_| ()),
            fs.write_atomic(&key, b"z").await,
            fs.trash(&key).await,
        ] {
            let Err(RoostError::NameCollision(reason)) = outcome else {
                panic!("two aliases must refuse, got {outcome:?}");
            };
            assert!(reason.contains(ODD_A) && reason.contains(ODD_B), "{reason}");
        }
        assert!(
            fs.exists(&key).await.unwrap(),
            "something exists under this name"
        );
        assert_eq!(mem.text(ODD_A).unwrap(), "a");
        assert_eq!(mem.text(ODD_B).unwrap(), "b");
        assert_eq!(mem.names().len(), 2);
    }

    #[tokio::test]
    async fn f3_a_write_refuses_when_the_exact_name_and_an_alias_both_exist() {
        let mem = NameFs::with_files(&[(NFC, "one"), (NFD, "two")]);
        let fs = AliasFs::borrowed(&mem);
        assert!(matches!(
            fs.write_atomic(NFC, b"z").await,
            Err(RoostError::NameCollision(_))
        ));
        assert!(matches!(
            fs.trash(NFC).await,
            Err(RoostError::NameCollision(_))
        ));
        assert_eq!(mem.text(NFC).unwrap(), "one");
        assert_eq!(mem.text(NFD).unwrap(), "two");
        // A name that does not collide is unaffected.
        fs.write_atomic("plain.md", b"p").await.unwrap();
    }

    #[tokio::test]
    async fn f3_a_differently_spelled_folder_is_found_and_never_duplicated() {
        let mem = NameFs::with_files(&[(&format!("{DIR_NFD}/x.md"), "in folder")]);
        let fs = AliasFs::borrowed(&mem);
        assert_eq!(fs.read("caf\u{e9}/x.md").await.unwrap(), b"in folder");
        // A NEW note in that folder goes into the existing folder.
        fs.write_atomic("caf\u{e9}/new.md", b"n").await.unwrap();
        assert_eq!(
            mem.names(),
            vec![format!("{DIR_NFD}/new.md"), format!("{DIR_NFD}/x.md")]
        );
        // mkdir of the folder is "already there", not a second folder.
        assert!(matches!(
            fs.mkdir(DIR_NFC).await,
            Err(RoostError::AlreadyExists(_))
        ));
        assert_eq!(mem.dirs.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn f3_two_folder_spellings_refuse_every_access_through_them() {
        let mem = NameFs::with_files(&[
            (&format!("{DIR_NFC}/a.md"), "a"),
            (&format!("{DIR_NFD}/b.md"), "b"),
        ]);
        let fs = AliasFs::borrowed(&mem);
        // `a.md` is found exactly; `b.md` is only reachable through the other
        // spelling, and the folder is ambiguous: refused, never guessed.
        assert_eq!(fs.read("caf\u{e9}/a.md").await.unwrap(), b"a");
        assert!(matches!(
            fs.read("caf\u{e9}/b.md").await,
            Err(RoostError::NameCollision(_))
        ));
        assert!(matches!(
            fs.write_atomic("caf\u{e9}/c.md", b"c").await,
            Err(RoostError::NameCollision(_))
        ));
        assert_eq!(mem.names().len(), 2);
    }

    #[tokio::test]
    async fn f3_ascii_names_never_cost_a_listing() {
        let mem = NameFs::with_files(&[("a/b.md", "x")]);
        let fs = AliasFs::borrowed(&mem);
        fs.write_atomic("a/c.md", b"y").await.unwrap();
        assert!(fs.read("a/missing.md").await.is_err());
        assert!(!fs.exists("a/missing.md").await.unwrap());
        fs.trash("a/c.md").await.unwrap();
        assert_eq!(mem.lists.load(Ordering::SeqCst), 0);
        assert!(name_collision(&mem, &NotePath("a/b.md".into()))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn f3_name_collision_reports_what_the_scan_would() {
        let mem = NameFs::with_files(&[(NFC, "one"), (NFD, "two")]);
        let key = NotePath(NFC.into());
        let found = name_collision(&mem, &key).await.unwrap().unwrap();
        assert_eq!(found.identity, NFC);
        assert_eq!(found.spellings.len(), 2);
        let lone = NameFs::with_files(&[(NFD, "two")]);
        assert!(name_collision(&lone, &key).await.unwrap().is_none());
    }

    // ── The same through a REAL filesystem (needs one that tells them apart) ──

    fn real_fs_distinguishes(dir: &std::path::Path) -> bool {
        std::fs::write(dir.join(NFC), "probe-one").unwrap();
        std::fs::write(dir.join(NFD), "probe-two").unwrap();
        let apart = std::fs::read_to_string(dir.join(NFC)).unwrap() == "probe-one";
        std::fs::remove_file(dir.join(NFC)).unwrap();
        let _ = std::fs::remove_file(dir.join(NFD));
        apart
    }

    #[tokio::test]
    async fn f3_real_fs_exact_hit_alias_hit_and_two_alias_refusal() {
        let root = tempfile::tempdir().unwrap();
        if !real_fs_distinguishes(root.path()) {
            return;
        }
        let native = NativeFs::new(root.path());
        let fs = AliasFs::borrowed(&native);

        // Alias hit: only the decomposed spelling exists.
        std::fs::write(root.path().join(NFD), "decomposed").unwrap();
        assert_eq!(fs.read(NFC).await.unwrap(), b"decomposed");
        fs.write_atomic(NFC, b"updated").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(NFD)).unwrap(),
            "updated"
        );
        assert!(
            !root.path().join(NFC).exists(),
            "no canonical twin was created"
        );

        // Exact hit: the canonical spelling exists too: now they collide.
        std::fs::write(root.path().join(NFC), "exact").unwrap();
        assert_eq!(
            fs.read(NFC).await.unwrap(),
            b"exact",
            "reads are exact-first"
        );
        assert!(matches!(
            fs.write_atomic(NFC, b"z").await,
            Err(RoostError::NameCollision(_))
        ));
        assert_eq!(
            std::fs::read_to_string(root.path().join(NFC)).unwrap(),
            "exact"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(NFD)).unwrap(),
            "updated"
        );
    }

    // ── GB-3: names whose canonical form is ASCII (KELVIN SIGN & co.) ───────

    /// The three non-ASCII characters whose canonical form is one ASCII
    /// character, with that character. `can_have_other_spelling` is built on this.
    const KELVIN: char = '\u{212A}';
    const GREEK_QUESTION_MARK: char = '\u{37E}';
    const GREEK_VARIA: char = '\u{1FEF}';
    const FOLDINGS: [(char, char); 3] = [
        (KELVIN, 'K'),
        (GREEK_QUESTION_MARK, ';'),
        (GREEK_VARIA, '`'),
    ];

    /// The claim behind the fast path, proven against the Unicode tables the
    /// normalizer really uses: a pure-ASCII name can be another string's
    /// canonical form ONLY through these three characters. If a Unicode update
    /// ever adds a fourth, this fails and the predicate must grow.
    #[test]
    fn gb_the_only_ascii_foldings_are_the_three_listed() {
        let mut found = Vec::new();
        for code in 0x80u32..=0x10FFFF {
            let Some(c) = char::from_u32(code) else {
                continue;
            };
            let folded = canonical_note_str(&c.to_string()).into_owned();
            if folded.is_ascii() {
                found.push((c, folded));
            }
        }
        let expected: Vec<(char, String)> = FOLDINGS
            .iter()
            .map(|(c, ascii)| (*c, ascii.to_string()))
            .collect();
        let mut found_sorted = found.clone();
        found_sorted.sort();
        let mut expected_sorted = expected;
        expected_sorted.sort();
        assert_eq!(
            found_sorted, expected_sorted,
            "a character whose canonical form is ASCII is missing from \
             `can_have_other_spelling`: {found:?}"
        );
    }

    #[test]
    fn gb_only_names_that_can_have_another_spelling_are_listed_for() {
        // Zero-cost fast path: ordinary ASCII, any depth.
        for plain in ["plain.md", "dir/sub/note-1 (copy).md", "a b/c_d.md", ""] {
            assert!(!can_have_other_spelling(plain), "{plain:?}");
        }
        // The three ASCII characters that a non-ASCII twin folds to, anywhere in the path.
        for risky in ["300K.md", "dir/Kelvin.md", "a;b.md", "a`b.md", "K/x.md"] {
            assert!(can_have_other_spelling(risky), "{risky:?}");
        }
        // Anything non-ASCII.
        for non_ascii in [NFC, NFD, "日本語.md", "d/\u{e9}.md"] {
            assert!(can_have_other_spelling(non_ascii), "{non_ascii:?}");
        }
        // Lower-case `k` has no twin (U+212A folds to the capital).
        assert!(!can_have_other_spelling("kelvin.md"));
    }

    fn twin_name(c: char) -> (String, String) {
        let ascii = FOLDINGS.iter().find(|(f, _)| *f == c).unwrap().1;
        (format!("300{ascii}.md"), format!("300{c}.md"))
    }

    /// The review's case: a LONE file spelled with the exotic character. Its key
    /// is the ASCII name; it used to be unreachable (no listing was ever done
    /// for an ASCII key), so the scan skipped it, the watcher dropped its
    /// edits, and a peer's copy was written beside it as a twin.
    #[tokio::test]
    async fn gb_a_lone_twin_spelled_file_is_found_read_written_and_trashed_in_place() {
        for (exotic, _) in FOLDINGS {
            let (key, on_disk) = twin_name(exotic);
            let mem = NameFs::with_files(&[(on_disk.as_str(), "exotic")]);
            let fs = AliasFs::borrowed(&mem);
            assert_eq!(fs.read(&key).await.unwrap(), b"exotic", "{exotic:?}");
            assert!(fs.exists(&key).await.unwrap());
            assert!(!fs.exists("300z.md").await.unwrap());
            // A write goes into that file: never an ASCII twin beside it.
            fs.write_atomic(&key, b"updated").await.unwrap();
            assert_eq!(mem.names(), vec![on_disk.clone()]);
            assert_eq!(mem.text(&on_disk).unwrap(), "updated");
            assert!(matches!(
                fs.create(&key, b"y").await,
                Err(RoostError::AlreadyExists(_))
            ));
            fs.trash(&key).await.unwrap();
            assert!(mem.names().is_empty(), "{exotic:?}");
        }
    }

    /// Both spellings on disk: collision, whatever side the ASCII name is on.
    /// Reads find the exact name first; every write and the trash refuse.
    #[tokio::test]
    async fn gb_the_ascii_name_and_its_exotic_twin_collide_and_nothing_is_guessed() {
        for (exotic, _) in FOLDINGS {
            let (key, on_disk) = twin_name(exotic);
            let mem = NameFs::with_files(&[(key.as_str(), "ascii"), (on_disk.as_str(), "exotic")]);
            let fs = AliasFs::borrowed(&mem);
            let found = name_collision(&mem, &NotePath(key.clone()))
                .await
                .unwrap()
                .expect("both spellings are there");
            assert_eq!(found.identity, key);
            assert_eq!(found.spellings.len(), 2);
            assert_eq!(fs.read(&key).await.unwrap(), b"ascii", "reads: exact first");
            for outcome in [
                fs.write_atomic(&key, b"z").await,
                fs.trash(&key).await,
                fs.create(&key, b"z").await,
            ] {
                assert!(
                    matches!(outcome, Err(RoostError::NameCollision(_))),
                    "{exotic:?}: {outcome:?}"
                );
            }
            assert_eq!(mem.text(&key).unwrap(), "ascii");
            assert_eq!(mem.text(&on_disk).unwrap(), "exotic");
        }
    }

    /// A FOLDER spelled with the exotic character is found, and a new note goes
    /// into it instead of into a second, ASCII-named folder.
    #[tokio::test]
    async fn gb_a_folder_spelled_with_the_exotic_character_is_found_and_never_duplicated() {
        let dir = format!("K{KELVIN}");
        let mem = NameFs::with_files(&[(&format!("{dir}/x.md"), "in folder")]);
        let fs = AliasFs::borrowed(&mem);
        assert_eq!(fs.read("KK/x.md").await.unwrap(), b"in folder");
        fs.write_atomic("KK/new.md", b"n").await.unwrap();
        assert_eq!(
            mem.names(),
            vec![format!("{dir}/new.md"), format!("{dir}/x.md")]
        );
        assert!(matches!(
            fs.mkdir("KK").await,
            Err(RoostError::AlreadyExists(_))
        ));
        assert_eq!(mem.dirs.lock().unwrap().len(), 1);
    }

    /// The cost stays where it was: an ordinary ASCII name never lists, a name
    /// that can have a twin lists only when something is not found (reads) or
    /// before a write (so a twin is never written beside).
    #[tokio::test]
    async fn gb_the_fast_path_stays_free_for_ordinary_names_and_for_hits() {
        let mem = NameFs::with_files(&[("a/b.md", "x"), ("300K.md", "k")]);
        let fs = AliasFs::borrowed(&mem);
        fs.write_atomic("a/c.md", b"y").await.unwrap();
        assert!(fs.read("a/missing.md").await.is_err());
        fs.trash("a/c.md").await.unwrap();
        // A hit on a name that CAN have a twin is still one exact read.
        assert_eq!(fs.read("300K.md").await.unwrap(), b"k");
        assert!(fs.exists("300K.md").await.unwrap());
        assert_eq!(mem.lists.load(Ordering::SeqCst), 0);
        // A miss on such a name lists once to look for a twin.
        assert!(fs.read("400K.md").await.is_err());
        assert_eq!(mem.lists.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gb_a_listing_pairs_the_exotic_twin_with_the_ascii_name() {
        for (exotic, _) in FOLDINGS {
            let (key, on_disk) = twin_name(exotic);
            // Lone: ingested under the ASCII key (this always worked).
            let lone = classify_listing(names(&[&on_disk, "plain.md"]));
            assert!(lone.collisions.is_empty());
            assert_eq!(
                lone.notes,
                vec![NotePath(key.clone()), NotePath("plain.md".into())]
            );
            // Both: neither is ingested, and the user hears about it.
            let both = classify_listing(names(&[&on_disk, &key, "plain.md"]));
            assert_eq!(both.notes, vec![NotePath("plain.md".into())]);
            assert_eq!(both.collisions.len(), 1);
            assert_eq!(both.collisions[0].identity, key);
            assert_eq!(both.collisions[0].spellings.len(), 2);
        }
    }

    /// Through a REAL filesystem that tells the spellings apart: the lone twin
    /// is reached by the ASCII key (the scan's read), a write lands in it, and
    /// no ASCII twin appears.
    #[tokio::test]
    async fn gb_real_fs_a_lone_exotic_file_is_reached_by_its_ascii_key() {
        let root = tempfile::tempdir().unwrap();
        let native = NativeFs::new(root.path());
        let fs = AliasFs::borrowed(&native);
        for (exotic, _) in FOLDINGS {
            let (key, on_disk) = twin_name(exotic);
            std::fs::write(root.path().join(&on_disk), "exotic").unwrap();
            if root.path().join(&key).exists() {
                // This volume folds the two names together: no twin to find.
                std::fs::remove_file(root.path().join(&on_disk)).unwrap();
                continue;
            }
            assert_eq!(fs.read(&key).await.unwrap(), b"exotic", "{exotic:?}");
            fs.write_atomic(&key, b"updated").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.path().join(&on_disk)).unwrap(),
                "updated"
            );
            assert!(
                !root.path().join(&key).exists(),
                "no ASCII twin was created"
            );
            std::fs::remove_file(root.path().join(&on_disk)).unwrap();
        }
    }

    // ── GE (perf + backoff + exact path preservation) ────────────────────────

    /// GE-1: `ASCII_FOLDINGS` and `can_have_other_spelling` must agree on
    /// every ASCII character so `spell_on_disk`'s probe table can never miss a
    /// foldable character or needlessly probe a non-foldable one.
    #[test]
    fn ge_the_probe_table_matches_the_fast_path_predicate() {
        for b in 0u8..=127 {
            let c = b as char;
            let s = c.to_string();
            let in_table = ASCII_FOLDINGS.iter().any(|(ascii, _)| *ascii == c);
            assert_eq!(
                can_have_other_spelling(&s),
                in_table,
                "mismatch for ASCII {c:?} (0x{b:02x})"
            );
        }
        for (ascii, twin) in ASCII_FOLDINGS {
            assert_eq!(
                canonical_note_str(&twin.to_string()).as_ref(),
                ascii.to_string().as_str()
            );
        }
        assert_eq!(
            ascii_spellings("300K.md"),
            Some(vec!["300K.md".into(), "300\u{212A}.md".into()])
        );
        assert_eq!(
            ascii_spellings("KKKKK.md"),
            None,
            "more than MAX_PROBED_SITES falls back to listing"
        );
        assert_eq!(
            ascii_spellings("caf\u{e9}.md"),
            None,
            "non-ASCII cannot be enumerated by probing"
        );
    }

    /// GE-1: on a backend whose `exists` is a plain stat (`NativeFs`), pure-ASCII
    /// names containing `K`, `;`, or `` ` `` resolve via exact probes with ZERO
    /// folder listings — both when the plain name or its exotic twin exists and
    /// when neither exists — yet still fall back to listing and detect a real
    /// collision when BOTH spellings exist. When `exists_is_cheap() == false`
    /// (Android SAF), `spell_on_disk` lists directly instead of probing.
    #[tokio::test]
    async fn ge_ascii_foldable_names_on_cheap_exists_backend_never_list_the_folder() {
        // 1. Cheap exists (native): 0 listings for lone plain, lone exotic, or absent.
        let mut mem = NameFs::with_files(&[
            ("300K.md", "plain"),
            ("301\u{212A}.md", "kelvin"),
            ("a;b.md", "semi"),
        ]);
        mem.cheap_exists = true;
        assert_eq!(
            spell_on_disk(&mem, "300K.md").await.unwrap(),
            Spelled::Path("300K.md".into())
        );
        assert_eq!(
            spell_on_disk(&mem, "301K.md").await.unwrap(),
            Spelled::Path("301\u{212A}.md".into())
        );
        assert_eq!(
            spell_on_disk(&mem, "a;b.md").await.unwrap(),
            Spelled::Path("a;b.md".into())
        );
        assert_eq!(
            spell_on_disk(&mem, "missingK.md").await.unwrap(),
            Spelled::Path("missingK.md".into())
        );
        assert_eq!(
            mem.lists.load(Ordering::SeqCst),
            0,
            "pure-ASCII foldable names must cost zero directory listings on NativeFs"
        );

        // 2. Real collision (both plain and exotic present): Probe::Several -> lists and refuses.
        let mut both = NameFs::with_files(&[("300K.md", "one"), ("300\u{212A}.md", "two")]);
        both.cheap_exists = true;
        assert!(matches!(
            spell_on_disk(&both, "300K.md").await.unwrap(),
            Spelled::Collision(_)
        ));
        assert_eq!(
            both.lists.load(Ordering::SeqCst),
            1,
            "ambiguous probes fall back to one directory listing to decide"
        );

        // 3. Expensive exists (SAF): lists once instead of probing.
        let mut saf = NameFs::with_files(&[("300K.md", "plain")]);
        saf.cheap_exists = false;
        assert_eq!(
            spell_on_disk(&saf, "300K.md").await.unwrap(),
            Spelled::Path("300K.md".into())
        );
        assert_eq!(saf.lists.load(Ordering::SeqCst), 1);
    }

    /// GE-1: `classify_listing` records the exact on-disk path ONLY for notes
    /// whose spelling differs from their canonical key.
    #[test]
    fn ge_classify_listing_tracks_exact_paths_only_for_non_canonical_notes() {
        let out = classify_listing(names(&["plain.md", NFD, "300\u{212A}.md"]));
        assert!(out.collisions.is_empty());
        assert_eq!(out.exact.len(), 2);
        assert_eq!(out.exact.get(NFC).map(String::as_str), Some(NFD));
        assert_eq!(
            out.exact.get("300K.md").map(String::as_str),
            Some("300\u{212A}.md")
        );
        assert!(!out.exact.contains_key("plain.md"));
    }
}

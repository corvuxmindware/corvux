//! "Corvux skill" — installs the bundled Corvux skill into the user-level
//! skill folders that AI coding tools load, so Claude Code, Codex and Cursor
//! use the corvux MCP tools instead of opening roost files with their own
//! file tools.
//!
//! Targets are fixed here; the webview only names one by id:
//!   - `claude-code` → `~/.claude/skills/corvux/SKILL.md` (Claude Code)
//!   - `agents`      → `~/.agents/skills/corvux/SKILL.md` (the shared Agent
//!     Skills folder; Codex and Cursor load it)
//!
//! The skill is `integrations/claude-code-skill.md`, bundled at build time (the
//! website download is a copy of the same file). Next to it Corvux keeps
//! `.corvux-installed`: the SHA-256 of the text it wrote. That tells three
//! cases apart:
//!   - current:  the same text as this build;
//!   - outdated: Corvux's own older text, untouched: written by an older
//!     Corvux (the stamp matches), or the exact text of an earlier release (an
//!     old website download, see `EARLIER_RELEASES`). Safe to replace;
//!   - edited:   anything else (a hand edit, or a different "corvux" skill).
//!     Corvux replaces it only when the user asks, and keeps a backup first;
//!     it never removes it.
//!
//! Remove (a button the user presses) deletes `SKILL.md` only when it is
//! current or outdated, i.e. exactly Corvux's own text, so nothing the user
//! wrote is lost.
//!
//! Only these paths are ever written or deleted: `corvux/SKILL.md`,
//! `corvux/.corvux-installed`, a `corvux/SKILL.md.<secs>.bak` backup, a
//! temporary file inside `corvux/`, and the `corvux/` folder itself when it is
//! empty after a remove. A symlinked `corvux` folder, `SKILL.md` or stamp is
//! refused, so a link can't redirect a write or a delete somewhere else.
//! Installing grants no access to anything: the skill is plain text, and the
//! MCP connection (with its own access level) is set up separately.
//!
//! Trust notes (security review, 2026-12-19):
//!   - `replace_edited` comes from the webview and is trusted. The safety is
//!     the backup, not the in-page confirm: an edited skill is moved aside,
//!     never lost, and only a normal file under `MAX_SKILL_BYTES` is touched.
//!     No privilege changes and nothing is deleted for good, so this is not an
//!     action that needs a native OS confirm (see `native_confirm.rs`).
//!   - The stamp is a hint, not proof. Whoever can write it can write
//!     `SKILL.md` too, so forging it gains nothing beyond a wrong label.
//!   - Reads (to fingerprint or back up) go through one handle that doesn't
//!     follow links or wait on pipes, and stops at `MAX_SKILL_BYTES`, so a
//!     file swapped in after a check can't be copied into a backup. Backups
//!     are private (0600 on Unix).
//!   - Writes are checked, then made: not atomic. If the skills root is a
//!     link into a folder another account can write, that account could swap
//!     `corvux/` for a link in between. Home folders aren't shared like that,
//!     so this is accepted.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The skill text this build installs.
const SKILL_TEXT: &str = include_str!("../../../integrations/claude-code-skill.md");
const SKILL_DIR: &str = "corvux";
const SKILL_FILE: &str = "SKILL.md";
const STAMP_FILE: &str = ".corvux-installed";
/// A real skill is a few KB. Anything bigger is not ours, so it is never read.
const MAX_SKILL_BYTES: u64 = 1024 * 1024;

/// Fingerprints (see `fingerprint`) of every earlier published text of this
/// skill named `corvux`, from git history: the app's
/// `integrations/claude-code-skill.md` and the website's
/// `public/downloads/corvux-SKILL.md`. People who copied one by hand have no
/// stamp; this lets Corvux offer them a plain update instead of calling their
/// untouched copy "changed outside Corvux". When the skill text changes, add
/// the fingerprint of the text being replaced here.
const EARLIER_RELEASES: &[&str] = &[
    // Corvux d603040 / website d98e95a (2026-12-19)
    "6df9ec96e5d8f480f4d5a1d74a8b5ccaf84c8e09373811cbec6a765bd1ac5f8f",
    // website e6031af (2026-06-13, "roost" wording)
    "6a5f19dc97e7a9f732a99f7e4effb6c6853d4796fd4a8a2621990d9fdde6ff21",
    // Corvux f21e555 (2026-07-09)
    "888f68330fffecc5859c3c4fe01327fbac42950d7e439de8124b934fa2bd663c",
    // website 1646122 (2026-06-01)
    "29c7e499dc727935ca554ef85bff1e536d233cb4d0661566876b0f6680260098",
    // Corvux 5b09178 / website 4535277 (2026-05-31)
    "489f8024fea85f82cc12882b259b0bc26232fed5993600f6ec37423ab84fa6c8",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    ClaudeCode,
    Agents,
}

impl Target {
    const ALL: [Target; 2] = [Target::ClaudeCode, Target::Agents];

    fn id(self) -> &'static str {
        match self {
            Target::ClaudeCode => "claude-code",
            Target::Agents => "agents",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Target::ClaudeCode => "Claude Code",
            Target::Agents => "Codex and Cursor",
        }
    }

    fn parse(id: &str) -> Result<Self, String> {
        Target::ALL
            .into_iter()
            .find(|t| t.id() == id)
            .ok_or_else(|| format!("Unknown skill target: {id}"))
    }

    /// The tool's user-level skills folder under `home`.
    fn skills_root(self, home: &Path) -> PathBuf {
        match self {
            Target::ClaudeCode => home.join(".claude").join("skills"),
            Target::Agents => home.join(".agents").join("skills"),
        }
    }

    /// Whether a tool this target serves looks installed (its config folder
    /// exists). Only a hint for the screen: installing works either way.
    fn app_found(self, home: &Path) -> bool {
        match self {
            Target::ClaudeCode => home.join(".claude").is_dir(),
            Target::Agents => [".codex", ".cursor", ".agents"]
                .iter()
                .any(|d| home.join(d).is_dir()),
        }
    }
}

/// Where a target's skill stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSkillState {
    /// No `SKILL.md`.
    Missing,
    /// The same text as this build.
    Current,
    /// Written by an older Corvux and untouched since: safe to replace.
    Outdated,
    /// Changed outside Corvux (or not Corvux's file): replaced only on request.
    Edited,
}

/// One row of the "Corvux skill" settings list.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentSkillTarget {
    pub id: String,
    pub label: String,
    /// Full path of the target's `SKILL.md`, for display.
    pub path: String,
    /// The tool's config folder exists on this computer.
    pub app_found: bool,
    pub state: AgentSkillState,
    /// Set when the skill couldn't be checked (a permission error, say). The
    /// row then offers no buttons, and `state` is `Edited` so nothing is
    /// written without asking.
    pub problem: Option<String>,
}

struct SkillPaths {
    dir: PathBuf,
    skill: PathBuf,
    stamp: PathBuf,
}

fn skill_paths(target: Target, home: &Path) -> SkillPaths {
    let dir = target.skills_root(home).join(SKILL_DIR);
    SkillPaths {
        skill: dir.join(SKILL_FILE),
        stamp: dir.join(STAMP_FILE),
        dir,
    }
}

/// CRLF → LF, so a copy whose line endings an editor or git changed still
/// counts as the same text.
fn normalized(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn fingerprint(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(normalized(bytes)))
}

/// The bytes Corvux writes: the bundled skill with LF line endings.
fn bundled_bytes() -> Vec<u8> {
    normalized(SKILL_TEXT.as_bytes())
}

fn io_err(action: &str, path: &Path, e: std::io::Error) -> String {
    format!("Couldn't {action} {}: {e}", path.display())
}

/// Refuse to act through a link at any path this module writes or deletes.
/// The skills root above `corvux/` may be a link (dotfile managers do that);
/// only Corvux's own folder and files must be real.
fn refuse_links(p: &SkillPaths) -> Result<(), String> {
    for path in [&p.dir, &p.skill, &p.stamp] {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "{} is a link, so Corvux left it alone. Remove the link and try again.",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Read `path` only if it is a regular file of at most `cap` bytes; anything
/// else (a link, a folder, a pipe, a bigger file) is `None`. One handle does
/// both the check and the read. It doesn't follow a link at the last step and
/// doesn't wait on a pipe, so nothing swapped in after an earlier check can
/// make Corvux copy another file or hang.
fn read_regular_capped(path: &Path, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Ok(None);
        }
    }
    if !meta.is_file() || meta.len() > cap {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= cap).then_some(bytes))
}

fn not_a_skill_file(path: &Path) -> String {
    format!(
        "{} isn't a normal skill file, so Corvux left it alone. \
         Move it away and try again.",
        path.display()
    )
}

fn read_stamp(p: &SkillPaths) -> Option<String> {
    let bytes = read_regular_capped(&p.stamp, 1024).ok()??;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.trim().to_string())
}

fn skill_state(p: &SkillPaths) -> Result<AgentSkillState, String> {
    let meta = match fs::symlink_metadata(&p.skill) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(AgentSkillState::Missing),
        Err(e) => return Err(io_err("check", &p.skill, e)),
    };
    // A link, a folder or an oversized file is not something Corvux wrote.
    if !meta.is_file() || meta.len() > MAX_SKILL_BYTES {
        return Ok(AgentSkillState::Edited);
    }
    let Some(bytes) =
        read_regular_capped(&p.skill, MAX_SKILL_BYTES).map_err(|e| io_err("read", &p.skill, e))?
    else {
        return Ok(AgentSkillState::Edited);
    };
    Ok(classify(
        &fingerprint(&bytes),
        &fingerprint(&bundled_bytes()),
        read_stamp(p).as_deref(),
        EARLIER_RELEASES,
    ))
}

/// The state of a `SKILL.md` whose fingerprint is `found`.
fn classify(found: &str, bundled: &str, stamp: Option<&str>, earlier: &[&str]) -> AgentSkillState {
    if found == bundled {
        AgentSkillState::Current
    } else if stamp == Some(found) || earlier.contains(&found) {
        AgentSkillState::Outdated
    } else {
        AgentSkillState::Edited
    }
}

/// Write `bytes` to `dest` through a temporary file in the same folder and a
/// rename, so a crash never leaves a half-written skill.
fn write_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".corvux-")
        .suffix(".tmp")
        .tempfile_in(dir)
        .map_err(|e| io_err("write to", dir, e))?;
    tmp.write_all(bytes)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|e| io_err("write", dest, e))?;
    tmp.persist(dest)
        .map(|_| ())
        .map_err(|e| io_err("save", dest, e.error))
}

/// Only a normal file of a normal size is backed up and replaced. A folder, a
/// pipe or a huge file named `SKILL.md` is left alone, so a backup can't hang
/// on a pipe or load gigabytes into memory.
fn check_replaceable(p: &SkillPaths) -> Result<(), String> {
    match fs::symlink_metadata(&p.skill) {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_SKILL_BYTES => Ok(()),
        Ok(_) => Err(not_a_skill_file(&p.skill)),
        Err(e) => Err(io_err("check", &p.skill, e)),
    }
}

/// Copy an edited `SKILL.md` to `SKILL.md.<secs>.bak` (never overwriting an
/// older backup) before Corvux replaces it. Call `check_replaceable` first.
fn back_up(p: &SkillPaths, now_secs: u64) -> Result<PathBuf, String> {
    let bytes = read_regular_capped(&p.skill, MAX_SKILL_BYTES)
        .map_err(|e| io_err("back up", &p.skill, e))?
        .ok_or_else(|| not_a_skill_file(&p.skill))?;
    for n in 0..100u32 {
        let name = if n == 0 {
            format!("{SKILL_FILE}.{now_secs}.bak")
        } else {
            format!("{SKILL_FILE}.{now_secs}-{n}.bak")
        };
        let backup = p.dir.join(name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            // A private copy, whatever the folder's default permissions.
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&backup) {
            Ok(mut file) => {
                file.write_all(&bytes)
                    .and_then(|()| file.sync_all())
                    .map_err(|e| io_err("write", &backup, e))?;
                return Ok(backup);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err("create", &backup, e)),
        }
    }
    Err(format!(
        "Couldn't find a free backup name in {}.",
        p.dir.display()
    ))
}

/// One row for the screen. A target that can't be checked still gets a row,
/// with the reason, so one bad folder doesn't hide the other tool.
fn describe(target: Target, home: &Path) -> AgentSkillTarget {
    let p = skill_paths(target, home);
    let (state, problem) = match skill_state(&p) {
        Ok(state) => (state, None),
        Err(e) => (AgentSkillState::Edited, Some(e)),
    };
    AgentSkillTarget {
        id: target.id().to_string(),
        label: target.label().to_string(),
        path: p.skill.display().to_string(),
        app_found: target.app_found(home),
        state,
        problem,
    }
}

fn status_all(home: &Path) -> Result<Vec<AgentSkillTarget>, String> {
    Ok(Target::ALL.into_iter().map(|t| describe(t, home)).collect())
}

fn install(
    target: Target,
    home: &Path,
    replace_edited: bool,
    now_secs: u64,
) -> Result<AgentSkillTarget, String> {
    let p = skill_paths(target, home);
    refuse_links(&p)?;
    let state = skill_state(&p)?;
    if state == AgentSkillState::Edited {
        if !replace_edited {
            return Err(format!(
                "{} was changed outside Corvux, so Corvux left it alone.",
                p.skill.display()
            ));
        }
        check_replaceable(&p)?;
    }
    fs::create_dir_all(&p.dir).map_err(|e| io_err("create", &p.dir, e))?;
    // The folder may have been created just now; check it again before writing.
    refuse_links(&p)?;
    let bundled = bundled_bytes();
    match state {
        AgentSkillState::Current => {}
        AgentSkillState::Missing | AgentSkillState::Outdated => {
            write_atomic(&p.dir, &p.skill, &bundled)?;
        }
        AgentSkillState::Edited => {
            back_up(&p, now_secs)?;
            write_atomic(&p.dir, &p.skill, &bundled)?;
        }
    }
    // Stamp even an already-current copy (one copied by hand, say), so a later
    // Corvux can tell it is untouched and update it without asking.
    let stamp = format!("{}\n", fingerprint(&bundled));
    write_atomic(&p.dir, &p.stamp, stamp.as_bytes())?;
    Ok(describe(target, home))
}

fn remove(target: Target, home: &Path) -> Result<AgentSkillTarget, String> {
    let p = skill_paths(target, home);
    refuse_links(&p)?;
    match skill_state(&p)? {
        AgentSkillState::Edited => {
            return Err(format!(
                "{} was changed outside Corvux, so Corvux left it alone. \
                 Delete the folder yourself if you want it gone.",
                p.skill.display()
            ));
        }
        AgentSkillState::Current | AgentSkillState::Outdated => {
            fs::remove_file(&p.skill).map_err(|e| io_err("remove", &p.skill, e))?;
        }
        AgentSkillState::Missing => {}
    }
    match fs::remove_file(&p.stamp) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("remove", &p.stamp, e)),
    }
    // Only an empty folder goes; a backup or the user's own files keep it.
    let _ = fs::remove_dir(&p.dir);
    Ok(describe(target, home))
}

fn home_dir() -> Result<PathBuf, String> {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .ok_or_else(|| "Couldn't find your home folder.".to_string())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Run `job` against the home folder off the async runtime (it does file
/// I/O). Desktop only: phones don't run these AI tools.
async fn on_home<T: Send + 'static>(
    job: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    if !cfg!(desktop) {
        return Err("The Corvux skill is for AI tools on a computer.".to_string());
    }
    tokio::task::spawn_blocking(move || job(&home_dir()?))
        .await
        .map_err(|e| format!("skill task failed: {e}"))?
}

/// Where the Corvux skill stands for each AI tool.
#[tauri::command]
#[specta::specta]
pub async fn agent_skill_status() -> Result<Vec<AgentSkillTarget>, String> {
    on_home(status_all).await
}

/// Install or update the Corvux skill for one target (`claude-code` or
/// `agents`). A copy changed outside Corvux is replaced only when
/// `replace_edited` is true, and is backed up first.
#[tauri::command]
#[specta::specta]
pub async fn agent_skill_install(
    target: String,
    replace_edited: bool,
) -> Result<AgentSkillTarget, String> {
    let target = Target::parse(&target)?;
    on_home(move |home| install(target, home, replace_edited, now_secs())).await
}

/// Remove the Corvux skill for one target. A copy changed outside Corvux is
/// never removed.
#[tauri::command]
#[specta::specta]
pub async fn agent_skill_remove(target: String) -> Result<AgentSkillTarget, String> {
    let target = Target::parse(&target)?;
    on_home(move |home| remove(target, home)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp home")
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn targets_are_the_fixed_skill_folders() {
        let h = Path::new("/home/u");
        assert_eq!(
            skill_paths(Target::ClaudeCode, h).skill,
            h.join(".claude/skills/corvux/SKILL.md")
        );
        assert_eq!(
            skill_paths(Target::Agents, h).skill,
            h.join(".agents/skills/corvux/SKILL.md")
        );
        assert!(Target::parse("claude-code").is_ok());
        assert!(Target::parse("agents").is_ok());
        for bad in ["", "../x", "codex", "CLAUDE-CODE", "claude-code/../.."] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_bundled_skill_is_a_valid_corvux_skill() {
        let text = String::from_utf8(bundled_bytes()).expect("utf-8");
        assert!(!text.contains('\r'));
        assert!(text.contains("Never read, search or edit roost"));
        // Frontmatter every tool accepts: only `name` and `description`
        // (claude.ai uploads reject unknown keys), the folder name as `name`,
        // and a description short enough for every loader.
        let front = text
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .map(|(front, _)| front)
            .expect("frontmatter");
        let keys: Vec<&str> = front
            .lines()
            .filter_map(|l| l.split_once(':').map(|(k, _)| k))
            .collect();
        assert_eq!(keys, vec!["name", "description"], "{front}");
        assert!(front.contains(&format!("name: {SKILL_DIR}\n")), "{front}");
        let description = front
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .expect("description")
            .trim_matches('"');
        assert!(
            !description.is_empty() && description.chars().count() <= 200,
            "description is {} chars",
            description.chars().count()
        );
    }

    #[test]
    fn install_writes_the_skill_and_a_stamp_then_reports_current() {
        let h = home();
        let before = describe(Target::ClaudeCode, h.path());
        assert_eq!(before.state, AgentSkillState::Missing);
        assert!(!before.app_found);
        assert!(before.problem.is_none());

        let row = install(Target::ClaudeCode, h.path(), false, 1).unwrap();
        assert_eq!(row.state, AgentSkillState::Current);
        assert!(row.app_found, "~/.claude now exists");
        let p = skill_paths(Target::ClaudeCode, h.path());
        assert_eq!(fs::read(&p.skill).unwrap(), bundled_bytes());
        assert_eq!(
            read_stamp(&p).unwrap(),
            fingerprint(&bundled_bytes()),
            "stamp records what was written"
        );
        assert_eq!(files_in(&p.dir), vec![".corvux-installed", "SKILL.md"]);
        // Nothing else appears in the home folder.
        assert_eq!(files_in(h.path()), vec![".claude"]);
        // Installing again is a no-op.
        assert_eq!(
            install(Target::ClaudeCode, h.path(), false, 2)
                .unwrap()
                .state,
            AgentSkillState::Current
        );
        assert_eq!(files_in(&p.dir), vec![".corvux-installed", "SKILL.md"]);
    }

    #[test]
    fn a_crlf_copy_of_the_same_text_is_current() {
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        let crlf = String::from_utf8(bundled_bytes())
            .unwrap()
            .replace('\n', "\r\n");
        fs::write(&p.skill, crlf).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Current);
    }

    #[test]
    fn an_untouched_older_skill_is_outdated_and_updates_without_asking() {
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        let old = b"---\nname: corvux\ndescription: \"old\"\n---\nold text\n";
        fs::write(&p.skill, old).unwrap();
        fs::write(&p.stamp, format!("{}\n", fingerprint(old))).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Outdated);

        let row = install(Target::Agents, h.path(), false, 5).unwrap();
        assert_eq!(row.state, AgentSkillState::Current);
        assert_eq!(fs::read(&p.skill).unwrap(), bundled_bytes());
        assert_eq!(
            files_in(&p.dir),
            vec![".corvux-installed", "SKILL.md"],
            "no backup for a file Corvux wrote"
        );
    }

    #[test]
    fn earlier_release_text_counts_as_outdated_even_without_a_stamp() {
        let bundled = "b".repeat(64);
        let old = "0".repeat(64);
        let other = "f".repeat(64);
        let earlier = [old.as_str()];
        assert_eq!(
            classify(&bundled, &bundled, None, &earlier),
            AgentSkillState::Current
        );
        assert_eq!(
            classify(&old, &bundled, None, &earlier),
            AgentSkillState::Outdated,
            "an untouched old website download"
        );
        assert_eq!(
            classify(&other, &bundled, Some(&other), &earlier),
            AgentSkillState::Outdated,
            "written by an older Corvux"
        );
        assert_eq!(
            classify(&other, &bundled, Some(&old), &earlier),
            AgentSkillState::Edited
        );
        assert_eq!(
            classify(&other, &bundled, None, &earlier),
            AgentSkillState::Edited
        );
    }

    #[test]
    fn earlier_release_fingerprints_are_well_formed() {
        let current = fingerprint(&bundled_bytes());
        let mut seen = std::collections::HashSet::new();
        for fp in EARLIER_RELEASES {
            assert_eq!(fp.len(), 64, "{fp}");
            assert!(
                fp.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{fp}"
            );
            assert_ne!(*fp, current, "the current text is not an earlier one");
            assert!(seen.insert(*fp), "duplicate {fp}");
        }
    }

    /// Fails whenever integrations/claude-code-skill.md changes, so the old
    /// text's fingerprint isn't forgotten: without it, everyone with the old
    /// text and no stamp would see "changed outside Corvux".
    #[test]
    fn the_skill_text_change_is_recorded() {
        const SHIPPED: &str = "d348fe80b178acc770f0f70006f435cabe59a6d24bd9f4d180dd0f17c946d305";
        assert_eq!(
            fingerprint(&bundled_bytes()),
            SHIPPED,
            "The skill text changed. If the old text was ever published (an app \
             release or the website download), add \"{SHIPPED}\" to \
             EARLIER_RELEASES. Then put the new fingerprint in SHIPPED."
        );
    }

    #[test]
    fn a_hand_copied_current_skill_can_be_removed() {
        // Exactly Corvux's text with no stamp (a website download): Remove
        // deletes it, since nothing the user wrote is in it.
        let h = home();
        let p = skill_paths(Target::ClaudeCode, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        fs::write(&p.skill, bundled_bytes()).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Current);
        let row = remove(Target::ClaudeCode, h.path()).unwrap();
        assert_eq!(row.state, AgentSkillState::Missing);
        assert!(!p.dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_target_that_cannot_be_checked_still_gets_a_row() {
        let h = home();
        // ~/.claude/skills is a file, so its SKILL.md can't be checked.
        fs::create_dir_all(h.path().join(".claude")).unwrap();
        fs::write(h.path().join(".claude/skills"), "not a folder").unwrap();
        let rows = status_all(h.path()).unwrap();
        assert_eq!(rows.len(), 2);
        let claude = rows.iter().find(|r| r.id == "claude-code").unwrap();
        assert!(claude.problem.is_some());
        assert_eq!(claude.state, AgentSkillState::Edited);
        let agents = rows.iter().find(|r| r.id == "agents").unwrap();
        assert!(agents.problem.is_none());
        assert_eq!(agents.state, AgentSkillState::Missing);
        assert!(install(Target::ClaudeCode, h.path(), true, 1).is_err());
    }

    #[test]
    fn an_edited_skill_is_never_replaced_without_asking() {
        let h = home();
        let p = skill_paths(Target::ClaudeCode, h.path());
        install(Target::ClaudeCode, h.path(), false, 1).unwrap();
        let mine = "---\nname: corvux\ndescription: \"mine\"\n---\nmy own rules\n";
        fs::write(&p.skill, mine).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);

        let err = install(Target::ClaudeCode, h.path(), false, 2).unwrap_err();
        assert!(err.contains("changed outside Corvux"), "{err}");
        assert_eq!(fs::read_to_string(&p.skill).unwrap(), mine);

        let err = remove(Target::ClaudeCode, h.path()).unwrap_err();
        assert!(err.contains("left it alone"), "{err}");
        assert_eq!(fs::read_to_string(&p.skill).unwrap(), mine);
    }

    #[test]
    fn replacing_an_edited_skill_keeps_a_backup() {
        let h = home();
        let p = skill_paths(Target::ClaudeCode, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        // Someone else's "corvux" skill, with no stamp at all.
        fs::write(&p.skill, "someone else's skill").unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);

        let row = install(Target::ClaudeCode, h.path(), true, 1_766_000_000).unwrap();
        assert_eq!(row.state, AgentSkillState::Current);
        assert_eq!(
            fs::read_to_string(p.dir.join("SKILL.md.1766000000.bak")).unwrap(),
            "someone else's skill"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(p.dir.join("SKILL.md.1766000000.bak"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the backup is private");
        }
        // A second replace in the same second gets its own backup.
        fs::write(&p.skill, "edited again").unwrap();
        install(Target::ClaudeCode, h.path(), true, 1_766_000_000).unwrap();
        assert_eq!(
            fs::read_to_string(p.dir.join("SKILL.md.1766000000-1.bak")).unwrap(),
            "edited again"
        );
        assert_eq!(
            fs::read_to_string(p.dir.join("SKILL.md.1766000000.bak")).unwrap(),
            "someone else's skill",
            "the older backup is kept"
        );
    }

    #[test]
    fn remove_deletes_only_corvux_files_and_an_empty_folder() {
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        // Another skill next to ours must survive.
        let other = p.dir.parent().unwrap().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("SKILL.md"), "other").unwrap();

        install(Target::Agents, h.path(), false, 1).unwrap();
        let row = remove(Target::Agents, h.path()).unwrap();
        assert_eq!(row.state, AgentSkillState::Missing);
        assert!(!p.dir.exists(), "empty corvux folder removed");
        assert_eq!(fs::read_to_string(other.join("SKILL.md")).unwrap(), "other");

        // A folder that still holds a backup is kept, with the backup.
        install(Target::Agents, h.path(), false, 1).unwrap();
        fs::write(p.dir.join("SKILL.md.9.bak"), "backup").unwrap();
        remove(Target::Agents, h.path()).unwrap();
        assert_eq!(files_in(&p.dir), vec!["SKILL.md.9.bak"]);

        // Removing when nothing is installed is fine.
        assert_eq!(
            remove(Target::Agents, h.path()).unwrap().state,
            AgentSkillState::Missing
        );
    }

    #[test]
    fn a_folder_or_oversized_file_named_skill_is_edited_and_never_replaced() {
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(p.skill.join("inner")).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
        // Even when the user asks to replace it: nothing is backed up or written.
        let err = install(Target::Agents, h.path(), true, 1).unwrap_err();
        assert!(err.contains("isn't a normal skill file"), "{err}");
        assert!(p.skill.join("inner").is_dir());
        assert_eq!(files_in(&p.dir), vec!["SKILL.md"]);

        fs::remove_dir_all(&p.skill).unwrap();
        let huge = vec![b'x'; (MAX_SKILL_BYTES + 1) as usize];
        fs::write(&p.skill, &huge).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
        let err = install(Target::Agents, h.path(), true, 1).unwrap_err();
        assert!(err.contains("isn't a normal skill file"), "{err}");
        assert_eq!(fs::read(&p.skill).unwrap(), huge, "left untouched");
        assert_eq!(files_in(&p.dir), vec!["SKILL.md"], "no backup, no stamp");
    }

    #[test]
    fn a_bad_stamp_never_makes_an_edit_look_like_ours() {
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        fs::write(&p.skill, "edited").unwrap();
        fs::write(&p.stamp, "not a hash").unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
        fs::write(&p.stamp, vec![b'a'; 4096]).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_refused_and_nothing_is_written_through_them() {
        use std::os::unix::fs::symlink;
        let h = home();
        let elsewhere = h.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();

        // corvux/ itself is a link.
        let p = skill_paths(Target::ClaudeCode, h.path());
        fs::create_dir_all(p.dir.parent().unwrap()).unwrap();
        symlink(&elsewhere, &p.dir).unwrap();
        let err = install(Target::ClaudeCode, h.path(), true, 1).unwrap_err();
        assert!(err.contains("is a link"), "{err}");
        assert!(remove(Target::ClaudeCode, h.path()).is_err());
        assert!(files_in(&elsewhere).is_empty());

        // SKILL.md is a link to a file elsewhere.
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        let target_file = elsewhere.join("victim.md");
        fs::write(&target_file, "keep me").unwrap();
        symlink(&target_file, &p.skill).unwrap();
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
        assert!(install(Target::Agents, h.path(), true, 1).is_err());
        assert!(remove(Target::Agents, h.path()).is_err());
        assert_eq!(fs::read_to_string(&target_file).unwrap(), "keep me");
    }

    #[test]
    fn reads_take_only_a_regular_file_under_the_cap() {
        let h = home();
        let file = h.path().join("f.md");
        fs::write(&file, "abcd").unwrap();
        assert_eq!(
            read_regular_capped(&file, 4).unwrap().as_deref(),
            Some(&b"abcd"[..])
        );
        assert_eq!(read_regular_capped(&file, 3).unwrap(), None, "over the cap");
        // A folder is never read (Windows refuses to open one; Unix says None).
        assert!(!matches!(read_regular_capped(h.path(), 1024), Ok(Some(_))));
        let missing = read_regular_capped(&h.path().join("nope"), 4).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    /// A link or pipe swapped in after `check_replaceable` (a race) is still
    /// never copied into a backup, and a pipe never hangs the read.
    #[cfg(unix)]
    #[test]
    fn a_link_or_pipe_swapped_in_is_never_backed_up() {
        use std::os::unix::fs::symlink;
        let h = home();
        let p = skill_paths(Target::Agents, h.path());
        fs::create_dir_all(&p.dir).unwrap();
        let secret = h.path().join("secret.txt");
        fs::write(&secret, "private").unwrap();

        // Call back_up directly, as if the swap happened after the checks.
        symlink(&secret, &p.skill).unwrap();
        assert!(read_regular_capped(&p.skill, MAX_SKILL_BYTES).is_err());
        assert!(back_up(&p, 1).is_err());
        assert_eq!(files_in(&p.dir), vec!["SKILL.md"], "no backup of the link");

        fs::remove_file(&p.skill).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&p.skill)
            .status()
            .expect("run mkfifo");
        assert!(made.success());
        assert_eq!(
            read_regular_capped(&p.skill, MAX_SKILL_BYTES).unwrap(),
            None
        );
        let err = back_up(&p, 1).unwrap_err();
        assert!(err.contains("isn't a normal skill file"), "{err}");
        assert_eq!(skill_state(&p).unwrap(), AgentSkillState::Edited);
        assert_eq!(files_in(&p.dir), vec!["SKILL.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_skills_root_is_allowed() {
        // Dotfile managers often link ~/.claude/skills into a repo.
        use std::os::unix::fs::symlink;
        let h = home();
        let real = h.path().join("dotfiles-skills");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(h.path().join(".claude")).unwrap();
        symlink(&real, h.path().join(".claude/skills")).unwrap();
        let row = install(Target::ClaudeCode, h.path(), false, 1).unwrap();
        assert_eq!(row.state, AgentSkillState::Current);
        assert_eq!(
            fs::read(real.join("corvux/SKILL.md")).unwrap(),
            bundled_bytes()
        );
    }

    #[test]
    fn agents_target_counts_codex_or_cursor_as_found() {
        let h = home();
        assert!(!Target::Agents.app_found(h.path()));
        fs::create_dir_all(h.path().join(".cursor")).unwrap();
        assert!(Target::Agents.app_found(h.path()));
        assert!(!Target::ClaudeCode.app_found(h.path()));
    }
}

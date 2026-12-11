//! Source-level guard for the wiki-link parsing rule (LR-5).
//!
//! The rule: a link never spans lines, and `[[…]]` inside a fenced block or
//! an inline `code` span is documentation, not a link. It lives in ONE
//! scanner per crate:
//!
//! * `src/parser/links.rs` in the app: `parse_links` for notes, built on the
//!   line scanner `collect_wikilinks_in_line`, which task lines use directly.
//! * `corvux-mcp/src/index.rs::extract_link_targets` in the standalone MCP,
//!   which must not link the app.
//!
//! The shared fixture (`corvux-mcp/tests/fixtures/wikilinks.json`) proves the
//! two agree. Both scanners that broke the rule (the MCP index and the
//! task-line scan) were ad-hoc delimiter searches. These guards freeze the
//! CLASS mechanically, so a future quick scanner cannot quietly bring back
//! links the app and the MCP disagree about:
//!
//!   lg1 — nothing searches for the `[[` / `]]` delimiters with an ad-hoc
//!         string or byte search;
//!   lg2 — both parsers keep their fixture test, and task lines keep going
//!         through the note parser's line scanner.
//!
//! Text-only (no crate linking), so it is fast and runs on every platform.

use std::fs;
use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name == "node_modules" {
                continue;
            }
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn rel(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Ad-hoc delimiter searches, assembled from pieces so this file does not
/// match itself.
fn delimiter_search_signatures() -> Vec<String> {
    let mut sigs = Vec::new();
    for method in [
        "find",
        "rfind",
        "split",
        "split_once",
        "rsplit_once",
        "matches",
        "match_indices",
    ] {
        for delim in ["[[", "]]"] {
            sigs.push(format!(".{method}(\"{delim}\")"));
        }
    }
    // The byte-pair form the old MCP scanner used: `bytes[i] == b'[' && …`.
    sigs.push(format!("== b'{}' && ", "["));
    sigs
}

#[test]
fn lg1_no_ad_hoc_wikilink_delimiter_search() {
    let manifest = manifest_dir();
    let mut files = Vec::new();
    collect_rs(&manifest.join("src"), &mut files);
    collect_rs(
        &manifest.join("..").join("corvux-mcp").join("src"),
        &mut files,
    );
    assert!(files.len() > 50, "lg1: source walk found too few files");

    let sigs = delimiter_search_signatures();
    let mut offenders = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).unwrap_or_default();
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if sigs.iter().any(|s| line.contains(s.as_str())) {
                offenders.push(format!("{}:{}", rel(file, &manifest), n + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "lg1: ad-hoc `[[`/`]]` delimiter search at {offenders:?}. A hand-rolled scan \
         ignores the LR-5 rule (no links across lines, none inside code), so the app \
         and the MCP disagree about which links exist. Use `parser::links::parse_links` \
         in the app, or `extract_link_targets` in corvux-mcp."
    );
}

#[test]
fn lg2_parsers_keep_the_shared_fixture_and_tasks_use_the_note_parser() {
    let manifest = manifest_dir();
    let app = manifest.join("src").join("parser").join("links.rs");
    let mcp = manifest
        .join("..")
        .join("corvux-mcp")
        .join("src")
        .join("index.rs");
    for path in [&app, &mcp] {
        let text = fs::read_to_string(path).expect("read parser source");
        assert!(
            text.contains("fn shared_wikilink_fixture_matches") && text.contains("wikilinks.json"),
            "lg2: {} lost its `shared_wikilink_fixture_matches` test. Both link parsers must \
             be asserted against corvux-mcp/tests/fixtures/wikilinks.json, or they drift apart.",
            rel(path, &manifest)
        );
    }

    let tasks = fs::read_to_string(manifest.join("src").join("parser").join("checkboxes.rs"))
        .expect("read checkboxes.rs");
    let prod = tasks.split("#[cfg(test)]").next().unwrap_or(&tasks);
    assert!(
        prod.contains("links::collect_wikilinks_in_line("),
        "lg2: task-line `[[links]]` must come from `super::links::collect_wikilinks_in_line` \
         (the line scanner behind `parse_links`), so a task and its note agree on what a \
         link is (LR-5)."
    );
}

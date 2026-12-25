//! Helpers shared by the textual guard tests (each guard file pulls this in
//! with `#[path = "support/mod.rs"] mod support;`).
#![allow(dead_code)]

/// `line` without its trailing `//` comment, ignoring a `//` that sits inside a
/// string or character literal.
///
/// The guards used `line.find("//")` and cut `"https://x"` or a `"//"` literal in
/// half. That drops everything after it on the line — including a `{` or `}` —
/// so a brace-depth counter drifted and counted test-module lines as production
/// code (the `"//"` in `commands/roost.rs` turned `roost_boundary_guard` red,
/// 2026-12-14). A missed `}` would do the opposite and hide real production
/// sites. Handles `\"` escapes and `'"'` / `'\''` char literals; a lifetime
/// (`'a`) is not mistaken for one. It does not follow a string across lines.
/// Known limit: a raw string ending in a backslash before its quote (`r"\\?\"`)
/// reads as an escape, so a trailing `//` comment on that line is not stripped.
pub fn strip_line_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => in_str = !in_str,
            b'\'' if !in_str => {
                if b.get(i + 2) == Some(&b'\'') {
                    i += 2;
                } else if b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') {
                    i += 3;
                }
            }
            b'/' if !in_str && b.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

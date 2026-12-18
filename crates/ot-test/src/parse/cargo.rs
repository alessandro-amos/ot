//! `cargo test` (libtest's text output): `test name ... FAILED` lines, one `---- name stdout ----`
//! block per failure with the panic location, and a `test result:` line per test binary (summed).

use std::sync::LazyLock;

use regex::Regex;

use super::{Counts, Found, Kind, Parsed};

static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;").unwrap()
});
static FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^test (.+?) \.\.\. FAILED$").unwrap());
static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^---- (.+?) stdout ----$").unwrap());
/// `panicked at src/lib.rs:7:5:` (Rust ≥ 1.73) or `panicked at 'msg', src/lib.rs:7:5`; the path
/// may start with a drive (`C:\x\src\lib.rs`).
static PANIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"panicked at (?:'(.*)', )?((?:[A-Za-z]:)?[^\s:]+):(\d+):\d+:?$").unwrap()
});

#[must_use]
pub fn parse(text: &str) -> Option<Parsed> {
    let lines: Vec<&str> = text.lines().collect();
    let mut counts = Counts::default();
    let mut seen = false;
    for c in lines.iter().filter_map(|l| RESULT.captures(l)) {
        seen = true;
        counts.passed += c[1].parse::<usize>().unwrap_or(0);
        counts.failed += c[2].parse::<usize>().unwrap_or(0);
        counts.skipped += c[3].parse::<usize>().unwrap_or(0);
    }
    if !seen {
        return None;
    }
    // One test binary's output ends at its `test result:` line; names are unique only inside
    // one, so each is read alone (two binaries may both fail a `tests::same`).
    let mut failures: Vec<Found> = Vec::new();
    let mut start = 0;
    for (i, line) in lines.iter().enumerate() {
        if RESULT.is_match(line) {
            binary_failures(&lines[start..i], &mut failures);
            start = i + 1;
        }
    }
    Some(Parsed {
        counts: counts.summed(),
        failures,
    })
}

/// Failures of one binary, from `test x ... FAILED` and from the `failures:` list after the
/// blocks (the only place `-q` prints them).
fn binary_failures(lines: &[&str], failures: &mut Vec<Found>) {
    let mut ids: Vec<&str> = Vec::new();
    let mut listing = false;
    for line in lines {
        if *line == "failures:" {
            listing = true;
        } else if listing && line.starts_with("    ") && !line.trim().is_empty() {
            ids.push(line.trim());
        } else {
            listing = false;
            if let Some(c) = FAILED.captures(line) {
                ids.push(c.get(1).map_or("", |m| m.as_str()));
            }
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for id in ids {
        if !seen.contains(&id) {
            seen.push(id);
            failures.push(failure(id.to_owned(), lines));
        }
    }
}

fn failure(id: String, lines: &[&str]) -> Found {
    let start = lines
        .iter()
        .position(|l| BLOCK.captures(l).is_some_and(|c| c[1] == *id));
    let body = start.map_or(&[][..], |s| {
        let rest = &lines[s + 1..];
        let end = rest
            .iter()
            .position(|l| BLOCK.is_match(l) || *l == "failures:")
            .unwrap_or(rest.len());
        &rest[..end]
    });
    let mut frames = Vec::new();
    let mut message = None;
    for (i, line) in body.iter().enumerate() {
        if let Some(c) = PANIC.captures(line) {
            if let Ok(n) = c[3].parse() {
                frames.push((c[2].to_owned(), n));
            }
            message = c.get(1).map(|m| m.as_str().to_owned()).or_else(|| {
                body[i + 1..]
                    .iter()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_owned())
            });
        }
    }
    let message = message
        .or_else(|| {
            body.iter()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_owned())
        })
        .unwrap_or_default();
    Found {
        detail: format!("---- {id} ----\n{}", body.join("\n").trim()),
        id,
        kind: Kind::Fail,
        frames,
        message,
        module: false,
    }
}

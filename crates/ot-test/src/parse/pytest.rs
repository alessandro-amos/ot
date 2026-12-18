//! pytest's text output with `-rfE`: the `FAILURES` / `ERRORS` sections (one `___ title ___`
//! block per test), the short summary (`FAILED nodeid - message`, `ERROR nodeid`) and the final
//! `=== 2 failed, 5 passed in 0.1s ===` line.

use std::sync::LazyLock;

use regex::Regex;

use super::{Counts, Found, Kind, Parsed};

static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^=*\s*((?:\d+ [a-z]+(?:, )?)+|no tests ran)(?: in [\d.]+s.*?)?\s*=*$").unwrap()
});
static PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+) ([a-z]+)").unwrap());
static SECTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^=+ (.+?) =+$").unwrap());
static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^_{2,} (.+?) _{2,}$").unwrap());
static SHORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(FAILED|ERROR) (.+?)(?: - (.*))?$").unwrap());
static LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^\s:][^:]*\.py):(\d+): ").unwrap());

struct Block<'a> {
    title: &'a str,
    lines: Vec<&'a str>,
}

#[must_use]
pub fn parse(text: &str) -> Option<Parsed> {
    let lines: Vec<&str> = text.lines().collect();
    let summary = lines.iter().rposition(|l| {
        SUMMARY.is_match(l.trim()) && (l.contains(" in ") || l.contains("no tests"))
    })?;
    let mut counts = Counts::default();
    for c in PAIR.captures_iter(lines[summary]) {
        let n: usize = c[1].parse().unwrap_or(0);
        match &c[2] {
            "passed" | "xpassed" => counts.passed += n,
            "failed" => counts.failed += n,
            "error" | "errors" => counts.errors += n,
            "skipped" | "xfailed" => counts.skipped += n,
            _ => {}
        }
    }

    // Blocks of the FAILURES and ERRORS sections.
    let mut blocks: Vec<Block> = Vec::new();
    let mut in_section = false;
    let mut short = Vec::new();
    let mut in_short = false;
    for line in &lines[..summary] {
        if let Some(c) = SECTION.captures(line) {
            let name = c.get(1).map_or("", |m| m.as_str());
            in_section = matches!(name, "FAILURES" | "ERRORS");
            in_short = name == "short test summary info";
            continue;
        }
        if in_short {
            if let Some(c) = SHORT.captures(line) {
                short.push((
                    c.get(1).map_or("", |m| m.as_str()) == "ERROR",
                    c.get(2).map_or("", |m| m.as_str()),
                    c.get(3).map_or("", |m| m.as_str()),
                ));
            }
        } else if in_section {
            if let Some(c) = BLOCK.captures(line) {
                blocks.push(Block {
                    title: c.get(1).map_or("", |m| m.as_str()),
                    lines: Vec::new(),
                });
            } else if let Some(b) = blocks.last_mut() {
                b.lines.push(line);
            }
        }
    }

    let failures = if short.is_empty() {
        blocks
            .iter()
            .map(|b| {
                let error = b.title.starts_with("ERROR ");
                found(test_name(b.title).to_owned(), error, Some(b), "")
            })
            .collect()
    } else {
        short
            .iter()
            .map(|&(error, id, msg)| {
                let block = blocks.iter().find(|b| same_test(b.title, id));
                found(id.to_owned(), error, block, msg)
            })
            .collect()
    };
    Some(Parsed {
        counts: counts.summed(),
        failures,
    })
}

fn found(id: String, error: bool, block: Option<&Block>, short_message: &str) -> Found {
    let lines = block.map_or(&[][..], |b| b.lines.as_slice());
    let message = lines
        .iter()
        .find_map(|l| l.strip_prefix("E ").map(str::trim))
        .filter(|m| !m.is_empty())
        .unwrap_or(short_message)
        .to_owned();
    let frames = lines
        .iter()
        .filter_map(|l| {
            let c = LOCATION.captures(l)?;
            Some((c[1].to_owned(), c[2].parse().ok()?))
        })
        .collect();
    let detail = match block {
        Some(b) => format!("{}\n{}", b.title, b.lines.join("\n").trim()),
        None => format!("{id} - {short_message}"),
    };
    Found {
        id,
        kind: if error { Kind::Error } else { Kind::Fail },
        frames,
        message,
        detail,
        module: false,
    }
}

/// A block title without the `ERROR at setup of` / `ERROR collecting` prefix.
fn test_name(title: &str) -> &str {
    [
        "ERROR at setup of ",
        "ERROR at teardown of ",
        "ERROR collecting ",
    ]
    .iter()
    .find_map(|p| title.strip_prefix(p))
    .unwrap_or(title)
}

/// Whether a block title (`Class.test[param]`, `ERROR collecting path`) names node id `id`
/// (`path::Class::test[param]`).
fn same_test(title: &str, id: &str) -> bool {
    let name = test_name(title);
    if title.starts_with("ERROR collecting ") {
        return name == id;
    }
    id.split_once("::")
        .is_some_and(|(_, rest)| rest.replace("::", ".") == name)
}

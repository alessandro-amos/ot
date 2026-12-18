//! `manage.py test` (unittest's text runner, `--parallel` included): blocks of
//!
//! ```text
//! ======================================================================
//! FAIL: test_x (app.tests.Class.test_x)
//! ----------------------------------------------------------------------
//! Traceback (most recent call last): …
//! ```
//!
//! then `Ran N tests in Xs` and `OK` / `FAILED (failures=a, errors=b, skipped=c)`.

use std::sync::LazyLock;

use regex::Regex;

use super::{Counts, Found, Kind, Parsed, python_exception, python_frames};

static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(FAIL|ERROR|UNEXPECTED SUCCESS): (\S+) \(([^)]*)\)").unwrap());
static RAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran (\d+) tests? in [\d.]+s$").unwrap());
static RESULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(OK|FAILED|NO TESTS RAN)(?: \((.*)\))?\s*$").unwrap());

/// Class- and module-level fixtures: the failure belongs to the class or module in parentheses.
const FIXTURES: &[&str] = &[
    "setUpClass",
    "tearDownClass",
    "setUpModule",
    "tearDownModule",
];

fn rule(line: &str, c: char) -> bool {
    line.len() >= 70 && line.chars().all(|x| x == c)
}

#[must_use]
pub fn parse(text: &str) -> Option<Parsed> {
    let lines: Vec<&str> = text.lines().collect();
    let ran = lines.iter().rposition(|l| RAN.is_match(l))?;
    let total: usize = RAN.captures(lines[ran])?[1].parse().ok()?;
    let mut counts = Counts {
        total,
        ..Counts::default()
    };
    if let Some(c) = lines[ran + 1..].iter().find_map(|l| RESULT.captures(l)) {
        for pair in c.get(2).map_or("", |m| m.as_str()).split(", ") {
            let Some((key, n)) = pair.split_once('=') else {
                continue;
            };
            let n: usize = n.parse().unwrap_or(0);
            match key {
                "failures" | "unexpected successes" => counts.failed += n,
                "errors" => counts.errors += n,
                "skipped" => counts.skipped += n,
                _ => {}
            }
        }
    }
    counts.passed = total.saturating_sub(counts.failed + counts.errors + counts.skipped);

    let mut failures = Vec::new();
    let mut i = 0;
    while i + 2 < ran {
        let header = HEADER.captures(lines[i + 1]);
        if !(rule(lines[i], '=') && rule(lines[i + 2], '-')) || header.is_none() {
            i += 1;
            continue;
        }
        let header = header?;
        let start = i + 3;
        let end = (start..=ran)
            .find(|&j| {
                j == ran
                    || (rule(lines[j], '=') && j + 1 < ran && HEADER.is_match(lines[j + 1]))
                    || (rule(lines[j], '-') && RAN.is_match(lines[j + 1]))
            })
            .unwrap_or(ran);
        let body = &lines[start..end];
        let (name, owner) = (&header[2], &header[3]);
        let module = owner.starts_with("unittest.loader._FailedTest");
        let id = if module || owner.is_empty() {
            name.to_owned()
        } else if owner.ends_with(&format!(".{name}")) || FIXTURES.contains(&name) {
            owner.to_owned()
        } else {
            format!("{owner}.{name}")
        };
        let mut detail = body.join("\n").trim_end().to_owned();
        detail.insert_str(0, &format!("{}\n", lines[i + 1]));
        failures.push(Found {
            id,
            kind: if &header[1] == "ERROR" {
                Kind::Error
            } else {
                Kind::Fail
            },
            frames: python_frames(body),
            message: python_exception(body),
            detail,
            module,
        });
        i = end;
    }
    Some(Parsed { counts, failures })
}

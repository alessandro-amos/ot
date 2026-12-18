//! vitest's JSON reporter (`--reporter=json`, Jest's shape): per file, `assertionResults` with a
//! `status` and `failureMessages` (message, then the stack). A file that failed without failing
//! tests (an import or syntax error) is one error named by the file.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Counts, Found, Kind, Parsed};

/// `at fn (/abs/file.ts:3:9)`, `at /abs/file.ts:3:9`, `at file:///abs/file.ts:3:9`, and on
/// Windows `C:\abs\file.ts:3:9`, `C:/abs/file.ts:3:9` or `file:///C:/abs/file.ts:3:9`.
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*at (?:.*?\()?(?:file://)?/?((?:[A-Za-z]:)?[/\\][^():]+):(\d+):\d+\)?\s*$")
        .unwrap()
});

/// The JSON report, or `None` when `text` holds none. Ids use file paths relative to `dir`.
#[must_use]
pub fn parse(text: &str, dir: &Path) -> Option<Parsed> {
    let report: Value = serde_json::from_str(text.trim()).ok().or_else(|| {
        // Tolerate lines printed before and after the report.
        let start = text.find("{\"num")?;
        serde_json::Deserializer::from_str(&text[start..])
            .into_iter::<Value>()
            .next()?
            .ok()
    })?;
    // vitest names files by their real path; `dir` may go through a symlink.
    let real_dir = ot_core::sys::canonicalize(dir).ok();
    let files = report.get("testResults")?.as_array()?;
    let mut counts = Counts::default();
    let mut failures = Vec::new();
    for file in files {
        let name = file.get("name").and_then(Value::as_str).unwrap_or("");
        let path = Path::new(name);
        let rel = path
            .strip_prefix(dir)
            .ok()
            .or_else(|| path.strip_prefix(real_dir.as_deref()?).ok())
            .map_or_else(|| name.to_owned(), ot_core::sys::slash);
        let tests = file
            .get("assertionResults")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let mut failed_here = false;
        for t in tests {
            match t.get("status").and_then(Value::as_str).unwrap_or("") {
                "passed" => counts.passed += 1,
                "failed" => {
                    counts.failed += 1;
                    failed_here = true;
                    let mut id = rel.clone();
                    for part in t
                        .get("ancestorTitles")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .chain(t.get("title").and_then(Value::as_str))
                    {
                        id.push_str(" > ");
                        id.push_str(part);
                    }
                    let text = t
                        .get("failureMessages")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n");
                    failures.push(found(id, Kind::Fail, &text));
                }
                _ => counts.skipped += 1,
            }
        }
        let message = file.get("message").and_then(Value::as_str).unwrap_or("");
        let status = file.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "failed" && !failed_here {
            counts.errors += 1;
            let text = if message.is_empty() {
                "the file failed without a message"
            } else {
                message
            };
            failures.push(found(rel, Kind::Error, text));
        }
    }
    Some(Parsed {
        counts: counts.summed(),
        failures,
    })
}

fn found(id: String, kind: Kind, text: &str) -> Found {
    let mut frames: Vec<(String, u32)> = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(|l| {
            let c = FRAME.captures(l)?;
            Some((c[1].to_owned(), c[2].parse().ok()?))
        })
        .collect();
    frames.reverse(); // JS stacks list the innermost frame first
    let detail = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| {
            !(FRAME.is_match(l) && (l.contains("/node_modules/") || l.contains("\\node_modules\\")))
        })
        .filter(|l| !l.trim_start().starts_with("at new Promise"))
        .collect::<Vec<_>>()
        .join("\n");
    Found {
        message: text
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_owned(),
        detail: format!("{id}\n{detail}"),
        id,
        kind,
        frames,
        module: false,
    }
}

//! Parsing `git diff` output: the file list from `--raw -z` (exact paths, renames, blob ids)
//! and the hunks from the patch, paired file by file.

/// One changed file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub file: String,
    /// Old path of a rename or copy
    pub from: Option<String>,
    pub status: &'static str,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
    /// Blob ids of both sides; `None` for a missing side or the working tree
    pub old_blob: Option<String>,
    pub new_blob: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// First old and new line (1-based; 0 for an empty side)
    pub old: u32,
    pub new: u32,
    /// What git prints after `@@ … @@` (the enclosing function line)
    pub header: String,
    /// Lines with their `+`, `-`, ` ` or `\` marker
    pub lines: Vec<String>,
}

impl FileDiff {
    #[must_use]
    pub fn count(&self, marker: char) -> usize {
        self.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.starts_with(marker))
            .count()
    }
}

fn status_name(code: u8) -> &'static str {
    match code {
        b'A' => "added",
        b'D' => "deleted",
        b'R' => "renamed",
        b'C' => "copied",
        b'T' => "type_changed",
        b'U' => "unmerged",
        _ => "modified",
    }
}

/// Files of `git diff --raw -z --no-abbrev`: `:mode mode old new STATUS\0path\0[path\0]`.
#[must_use]
pub fn raw(raw: &[u8]) -> Vec<FileDiff> {
    let mut fields = raw
        .split(|&b| b == 0)
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let mut out = Vec::new();
    while let Some(meta) = fields.next() {
        let Some(meta) = meta.strip_prefix(':') else {
            continue;
        };
        let parts: Vec<&str> = meta.split(' ').collect();
        let [_, _, old, new, code] = parts[..] else {
            continue;
        };
        let Some(&first) = code.as_bytes().first() else {
            continue;
        };
        let Some(path) = fields.next() else { break };
        let (from, file) = if matches!(first, b'R' | b'C') {
            let Some(to) = fields.next() else { break };
            (Some(path), to)
        } else {
            (None, path)
        };
        let blob = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_owned());
        out.push(FileDiff {
            file,
            from,
            status: status_name(first),
            binary: false,
            hunks: Vec::new(),
            old_blob: blob(old),
            new_blob: blob(new),
        });
    }
    out
}

/// One `diff --git` section of a patch.
#[derive(Debug, Default)]
struct Section {
    header: String,
    binary: bool,
    hunks: Vec<Hunk>,
}

fn sections(patch: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            out.push(Section {
                header: line.to_owned(),
                ..Section::default()
            });
            continue;
        }
        let Some(cur) = out.last_mut() else { continue };
        if let Some(h) = parse_hunk_header(line) {
            cur.hunks.push(h);
        } else if let Some(h) = cur.hunks.last_mut() {
            // Inside hunks every line has a marker; `--- x` there is a removed `-- x`.
            if line.starts_with(['+', '-', ' ', '\\']) {
                h.lines.push(line.to_owned());
            } else if line.is_empty() {
                h.lines.push(" ".to_owned());
            }
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            cur.binary = true;
        }
    }
    out
}

/// `@@ -a[,b] +c[,d] @@ header`.
fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, header) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let start = |r: &str| r.split(',').next()?.parse::<u32>().ok();
    Some(Hunk {
        old: start(old)?,
        new: start(new)?,
        header: header.trim().to_owned(),
        lines: Vec::new(),
    })
}

/// Attaches the patch's hunks to the files of [`raw`]. Sections come in the same order
/// as the file list; one whose header names the file is preferred (headers quote unusual paths,
/// so order is the fallback).
pub fn attach(files: &mut [FileDiff], patch: &str) {
    let mut sections = sections(patch).into_iter().map(Some).collect::<Vec<_>>();
    let mut next = 0;
    for f in files {
        let from = f.from.as_deref().unwrap_or(&f.file);
        let expected = format!("diff --git a/{from} b/{}", f.file);
        let found = (next..sections.len())
            .find(|&i| sections[i].as_ref().is_some_and(|s| s.header == expected));
        let index = found.or_else(|| (next..sections.len()).find(|&i| sections[i].is_some()));
        if let Some(i) = index
            && let Some(s) = sections[i].take()
        {
            f.binary = s.binary;
            f.hunks = s.hunks;
            next = i + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_reads_renames_blobs_and_odd_paths() {
        let input = b":100644 100644 aa 0000 M\0a b.py\0:100644 100644 bb cc R087\0old.rs\0new.rs\0:000000 100644 0000 dd A\0x\"y.txt\0:100644 000000 ee 0000 D\0gone.c\0";
        let files = raw(input);
        let blobs: Vec<_> = files
            .iter()
            .map(|f| (f.old_blob.as_deref(), f.new_blob.as_deref()))
            .collect();
        assert_eq!(
            blobs,
            [
                (Some("aa"), None),
                (Some("bb"), Some("cc")),
                (None, Some("dd")),
                (Some("ee"), None)
            ]
        );
        let got: Vec<_> = files
            .into_iter()
            .map(|f| (f.status, f.from, f.file))
            .collect();
        assert_eq!(
            got,
            [
                ("modified", None, "a b.py".into()),
                ("renamed", Some("old.rs".into()), "new.rs".into()),
                ("added", None, "x\"y.txt".into()),
                ("deleted", None, "gone.c".into()),
            ]
        );
    }

    #[test]
    fn hunks_keep_markers_and_dashes_inside_hunks() {
        let patch = "diff --git a/a b.py b/a b.py\nindex 1..2 100644\n--- a/a b.py\n+++ b/a b.py\n@@ -1,3 +1,3 @@ def f():\n x\n--- y\n+++ z\n\\ No newline at end of file\ndiff --git a/bin b/bin\nBinary files a/bin and b/bin differ\n";
        let mut files = raw(b":1 1 a b M\0a b.py\0:1 1 c d M\0bin\0");
        attach(&mut files, patch);
        assert_eq!(files[0].hunks.len(), 1);
        let h = &files[0].hunks[0];
        assert_eq!((h.old, h.new, h.header.as_str()), (1, 1, "def f():"));
        assert_eq!(
            h.lines,
            [" x", "--- y", "+++ z", "\\ No newline at end of file"]
        );
        assert_eq!((files[0].count('+'), files[0].count('-')), (1, 1));
        assert!(files[1].binary && files[1].hunks.is_empty());
    }

    #[test]
    fn quoted_headers_fall_back_to_order() {
        let patch = "diff --git \"a/x\\\"y\" \"b/x\\\"y\"\n@@ -0,0 +1 @@\n+q\ndiff --git a/z b/z\n@@ -1 +1 @@\n-a\n+b\n";
        let mut files = raw(b":0 1 0 a A\0x\"y\0:1 1 b c M\0z\0");
        attach(&mut files, patch);
        assert_eq!(files[0].hunks[0].lines, ["+q"]);
        assert_eq!(files[1].hunks[0].lines, ["-a", "+b"]);
    }

    #[test]
    fn hunk_headers_without_counts() {
        let h = parse_hunk_header("@@ -0,0 +1 @@").unwrap();
        assert_eq!((h.old, h.new, h.header.as_str()), (0, 1, ""));
        assert!(parse_hunk_header("@@ bad").is_none());
    }
}

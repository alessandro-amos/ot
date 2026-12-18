//! Running `git`: fixed config that makes output parseable whatever the user's settings, capped
//! output, a timeout, and no user string ever read as an option.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Largest diff read at once.
pub const DIFF_CAP: usize = 32 << 20;
/// Largest file version read for symbols.
pub const BLOB_CAP: usize = 4 << 20;
/// Output of small commands (rev-parse, status, log pages).
pub const SMALL_CAP: usize = 8 << 20;
const STDERR_CAP: usize = 16 << 10;
const TIMEOUT: Duration = Duration::from_secs(60);

/// Settings that would change the formats parsed here.
const CONFIG: &[&str] = &[
    "-c",
    "core.quotePath=false",
    "-c",
    "color.ui=never",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.relative=false",
    "-c",
    "log.showSignature=false",
];

/// Exit code and output of one command.
pub struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Runs `git <args>` in `dir`. Output past `cap` is an error (the command is killed).
///
/// # Errors
/// `git` cannot start, times out, or writes more than `cap` bytes.
pub async fn run(dir: &Path, args: &[&str], cap: usize) -> Result<Output, String> {
    run_with_input(dir, args, None, cap).await
}

/// [`run`] with `input` on stdin, written while the output is read.
///
/// # Errors
/// See [`run`].
pub async fn run_with_input(
    dir: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    cap: usize,
) -> Result<Output, String> {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(CONFIG)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C")
        .env_remove("GIT_EXTERNAL_DIFF")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("git: no pipes".into());
    };
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        // A failed write shows up as git's exit status or missing output.
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
    }
    let work = async {
        let (out, err) = tokio::join!(read_capped(stdout, cap), read_capped(stderr, STDERR_CAP));
        let status = child.wait().await.map_err(|e| format!("git: {e}"))?;
        Ok::<_, String>((out, err, status))
    };
    let what = args.first().copied().unwrap_or("git");
    let ((stdout, over), (stderr, _), status) = tokio::time::timeout(TIMEOUT, work)
        .await
        .map_err(|_| format!("git {what} timed out after {}s", TIMEOUT.as_secs()))??;
    if over {
        return Err(format!(
            "git {what}: output over {} MiB; narrow it with `paths`",
            cap >> 20
        ));
    }
    Ok(Output {
        ok: status.success(),
        stdout,
        stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
    })
}

/// [`run`], with a non-zero exit as the error (git's message).
///
/// # Errors
/// See [`run`]; git fails.
pub async fn git(dir: &Path, args: &[&str], cap: usize) -> Result<Vec<u8>, String> {
    let out = run(dir, args, cap).await?;
    if out.ok {
        Ok(out.stdout)
    } else {
        let what = args.first().copied().unwrap_or("git");
        let msg = out.stderr.lines().take(3).collect::<Vec<_>>().join("; ");
        let hint = if msg.contains("not a git repository") {
            "; pass `repo`, a repository under the root"
        } else {
            ""
        };
        Err(if msg.is_empty() {
            format!("git {what} failed")
        } else {
            format!("git {what}: {msg}{hint}")
        })
    }
}

/// [`git`] as text, trimmed.
///
/// # Errors
/// See [`git`].
pub async fn line(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = git(dir, args, SMALL_CAP).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Reads at most `cap` bytes; `true` when there was more (the pipe is then closed, so the writer
/// stops).
async fn read_capped(mut r: impl AsyncRead + Unpin, cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => return (out, false),
            Ok(n) if out.len() + n > cap => return (out, true),
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
}

/// Contents of blobs by id, with one `cat-file --batch-check` (sizes) and one `cat-file --batch`
/// for those up to [`BLOB_CAP`]; larger or missing ones are left out.
///
/// # Errors
/// git fails.
pub async fn blobs(dir: &Path, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, String> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let request = |ids: &[&str]| {
        ids.iter()
            .flat_map(|id| [id.as_bytes(), b"\n"])
            .flatten()
            .copied()
            .collect::<Vec<u8>>()
    };
    let check = run_with_input(
        dir,
        &["cat-file", "--batch-check"],
        Some(request(ids)),
        SMALL_CAP,
    )
    .await?;
    let mut wanted = Vec::new();
    let mut total = 0;
    for line in String::from_utf8_lossy(&check.stdout).lines() {
        let mut f = line.split(' ');
        if let (Some(id), Some("blob"), Some(Ok(size))) =
            (f.next(), f.next(), f.next().map(str::parse::<usize>))
            && size <= BLOB_CAP
        {
            total += size + 100;
            wanted.push(id.to_owned());
        }
    }
    if wanted.is_empty() {
        return Ok(out);
    }
    let refs: Vec<&str> = wanted.iter().map(String::as_str).collect();
    let got = run_with_input(dir, &["cat-file", "--batch"], Some(request(&refs)), total).await?;
    if !got.ok {
        return Err(format!("git cat-file: {}", got.stderr));
    }
    let mut rest = &got.stdout[..];
    while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
        let header = String::from_utf8_lossy(&rest[..nl]).into_owned();
        rest = &rest[nl + 1..];
        let mut f = header.split(' ');
        let (Some(id), Some(_), Some(Ok(size))) =
            (f.next(), f.next(), f.next().map(str::parse::<usize>))
        else {
            continue; // `<id> missing`
        };
        let Some(body) = rest.get(..size) else { break };
        out.insert(id.to_owned(), body.to_vec());
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(out)
}

/// A revision from the agent: never an option. Resolved to a full commit id.
///
/// # Errors
/// `rev` starts with `-`, or names no commit.
pub async fn commit(dir: &Path, rev: &str) -> Result<String, String> {
    resolve(dir, rev)
        .await?
        .ok_or_else(|| format!("unknown revision: {rev}"))
}

/// [`commit`], `None` when `rev` names no commit.
///
/// # Errors
/// `rev` starts with `-`, or git cannot run.
pub async fn resolve(dir: &Path, rev: &str) -> Result<Option<String>, String> {
    if rev.starts_with('-') || rev.is_empty() {
        return Err(format!("not a revision: {rev:?}"));
    }
    let spec = format!("{rev}^{{commit}}");
    let out = run(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
        SMALL_CAP,
    )
    .await?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok((out.ok && !sha.is_empty()).then_some(sha))
}

/// Pathspecs after `--` (so never options); none = `.`, which keeps whole-repo commands inside
/// the directory git runs in.
#[must_use]
pub fn pathspecs(paths: &[String]) -> Vec<&str> {
    let mut out = vec!["--"];
    if paths.is_empty() {
        out.push(".");
    } else {
        out.extend(paths.iter().map(String::as_str));
    }
    out
}

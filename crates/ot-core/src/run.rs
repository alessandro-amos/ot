//! Subprocesses for extensions that wrap a CLI: a timeout, a cap on captured output that fails
//! fast, and a non-zero exit reported as an error by [`Output::checked`].
//!
//! The child is killed when the timeout passes or either stream passes the cap: the first stream
//! to overflow ends the call without waiting for the other one (a capped result would be silently
//! incomplete, and a child that keeps writing to stderr must not hold the call open).

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Error texts keep this many trailing characters.
const ERROR_TAIL: usize = 2000;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout: Duration,
    /// Bytes kept per stream.
    pub cap: usize,
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// The command's own message for a failed run: the end of stderr, else of stdout, else the
    /// exit status.
    #[must_use]
    pub fn failure(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        if text.is_empty() {
            format!("exited with {}", self.status)
        } else {
            tail(text, ERROR_TAIL).to_owned()
        }
    }

    /// Stdout of a successful run.
    ///
    /// # Errors
    /// A non-zero exit, with [`Output::failure`] as the message.
    pub fn checked(self) -> Result<String, String> {
        if self.status.success() {
            Ok(self.stdout)
        } else {
            Err(self.failure())
        }
    }
}

/// Last `max` characters of `text`, on a char boundary.
#[must_use]
pub fn tail(text: &str, max: usize) -> &str {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let start = text.char_indices().nth(count - max).map_or(0, |(i, _)| i);
    &text[start..]
}

/// Runs `cmd` with stdout and stderr captured separately; stdin is closed.
///
/// # Errors
/// The program cannot start, the timeout passes, or a stream passes the cap. A non-zero exit is
/// not an error here (see [`Output::checked`]).
pub async fn run(mut cmd: Command, limits: Limits) -> Result<Output, String> {
    let program = program_name(&cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| spawn_error(&program, &e))?;
    drop(cmd);
    let out = child.stdout.take().ok_or("stdout not captured")?;
    let err = child.stderr.take().ok_or("stderr not captured")?;
    let work = async {
        let (stdout, stderr) = tokio::try_join!(
            read_capped(out, limits.cap, &program),
            read_capped(err, limits.cap, &program)
        )?;
        let status = child.wait().await.map_err(|e| format!("{program}: {e}"))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    // On error or timeout `child` is dropped, which kills it.
    tokio::time::timeout(limits.timeout, work)
        .await
        .map_err(|_| timed_out(&program, limits.timeout))?
}

/// [`run`] with stdout and stderr written to one pipe, so their lines keep the order in which
/// the program wrote them. The text is [`Output::stdout`]; `stderr` stays empty.
///
/// # Errors
/// Same as [`run`].
pub async fn run_merged(mut cmd: Command, limits: Limits) -> Result<Output, String> {
    let program = program_name(&cmd);
    let (reader, writer) = std::io::pipe().map_err(|e| format!("pipe: {e}"))?;
    let writer2 = writer.try_clone().map_err(|e| format!("pipe: {e}"))?;
    cmd.stdin(Stdio::null())
        .stdout(writer)
        .stderr(writer2)
        .kill_on_drop(true);
    let spawned = cmd.spawn();
    // The command holds the pipe's write ends; drop them so the read end sees EOF when the child
    // (and anything it spawned) exits.
    drop(cmd);
    let mut child = spawned.map_err(|e| spawn_error(&program, &e))?;
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())
        .map_err(|e| format!("pipe: {e}"))?;
    let work = async {
        let stdout = read_capped(reader, limits.cap, &program).await?;
        let status = child.wait().await.map_err(|e| format!("{program}: {e}"))?;
        Ok(Output {
            status,
            stdout,
            stderr: String::new(),
        })
    };
    tokio::time::timeout(limits.timeout, work)
        .await
        .map_err(|_| timed_out(&program, limits.timeout))?
}

/// The whole stream, or an error as soon as it passes `cap` bytes.
async fn read_capped(
    stream: impl AsyncRead + Unpin,
    cap: usize,
    program: &str,
) -> Result<String, String> {
    let mut buf = Vec::new();
    stream
        .take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .map_err(|e| format!("{program}: {e}"))?;
    if buf.len() > cap {
        return Err(format!(
            "{program}: output passed {} KiB; narrow the request",
            cap >> 10
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn program_name(cmd: &Command) -> String {
    let program = std::path::Path::new(cmd.as_std().get_program());
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn spawn_error(program: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{program} not found in PATH")
    } else {
        format!("{program}: {e}")
    }
}

fn timed_out(program: &str, timeout: Duration) -> String {
    format!("{program}: timed out after {}s", timeout.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Limits = Limits {
        timeout: Duration::from_secs(20),
        cap: 1 << 10,
    };

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn tail_keeps_the_end_on_char_boundaries() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
        assert_eq!(tail("aéé", 2), "éé");
    }

    #[test]
    fn exit_codes_and_streams() {
        let out = block_on(run(sh("printf abc; printf err >&2; exit 3"), QUICK)).unwrap();
        assert_eq!((out.stdout.as_str(), out.stderr.as_str()), ("abc", "err"));
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.checked().unwrap_err(), "err");
        let silent = block_on(run(sh("exit 4"), QUICK)).unwrap();
        assert!(silent.failure().starts_with("exited with"));
        let ok = block_on(run(sh("echo fine"), QUICK)).unwrap();
        assert_eq!(ok.checked().unwrap(), "fine\n");
    }

    #[test]
    fn overflow_fails_fast_on_either_stream() {
        let started = std::time::Instant::now();
        let err = block_on(run(sh("yes"), QUICK)).unwrap_err();
        assert_eq!(err, "sh: output passed 1 KiB; narrow the request");
        let err = block_on(run(sh("head -c 4000 /dev/zero; exec sleep 30"), QUICK)).unwrap_err();
        assert!(err.contains("output passed"), "{err}");
        let err =
            block_on(run(sh("head -c 4000 /dev/zero >&2; exec sleep 30"), QUICK)).unwrap_err();
        assert!(err.contains("output passed"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let at_cap = block_on(run(sh("head -c 1024 /dev/zero"), QUICK)).unwrap();
        assert_eq!(at_cap.stdout.len(), 1024);
    }

    #[test]
    fn timeout_and_missing_program() {
        let quick = Limits {
            timeout: Duration::from_millis(100),
            cap: 1024,
        };
        let err = block_on(run(sh("exec sleep 5"), quick)).unwrap_err();
        assert_eq!(err, "sh: timed out after 0s");
        let err = block_on(run(Command::new("ot-no-such-program"), QUICK)).unwrap_err();
        assert_eq!(err, "ot-no-such-program not found in PATH");
    }

    #[test]
    fn merged_keeps_stream_order() {
        let out = block_on(run_merged(
            sh("echo 1; echo 2 >&2; echo 3; echo 4 >&2"),
            QUICK,
        ))
        .unwrap();
        assert_eq!(out.stdout, "1\n2\n3\n4\n");
        let err = block_on(run_merged(sh("yes >&2"), QUICK)).unwrap_err();
        assert!(err.contains("output passed"), "{err}");
    }
}

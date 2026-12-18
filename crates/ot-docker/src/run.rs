//! Runs one CLI command with a timeout and a cap on captured output.
//!
//! The child is killed when the timeout passes or a stream passes the cap (fail fast: a capped
//! result would be silently incomplete). A non-zero exit is reported to the caller, which decides
//! whether partial output is still useful.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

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
    /// The command's own message for a failed run: stderr, else stdout, else the exit status.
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
            text.to_owned()
        }
    }
}

/// Runs `cmd` with stdout and stderr captured separately.
///
/// # Errors
/// The program cannot start, the timeout passes, or a stream passes the cap.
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
    tokio::time::timeout(limits.timeout, work)
        .await
        .map_err(|_| timed_out(&program, limits.timeout))?
}

/// Runs `cmd` with stdout and stderr written to one pipe, so their lines keep the order in which
/// the program wrote them. The text is returned as [`Output::stdout`]; `stderr` stays empty.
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

async fn read_capped(
    mut stream: impl AsyncRead + Unpin,
    cap: usize,
    program: &str,
) -> Result<String, String> {
    let mut buf = Vec::new();
    loop {
        buf.reserve(16 * 1024);
        let n = stream
            .read_buf(&mut buf)
            .await
            .map_err(|e| format!("{program}: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() > cap {
            return Err(format!(
                "{program}: output passed {} KiB; narrow the request",
                cap / 1024
            ));
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn program_name(cmd: &Command) -> String {
    cmd.as_std().get_program().to_string_lossy().into_owned()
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

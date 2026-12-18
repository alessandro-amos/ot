//! Subprocesses for extensions that wrap a CLI: a timeout, a cap on captured output that fails
//! fast, and a non-zero exit reported as an error by [`Output::checked`].
//!
//! The child is killed when the timeout passes or either stream passes the cap: the first stream
//! to overflow ends the call without waiting for the other one (a capped result would be silently
//! incomplete, and a child that keeps writing to stderr must not hold the call open).
//!
//! The child runs in a process group of its own (a Job Object on Windows), and the whole group
//! is killed on timeout, overflow or when the call is dropped, so workers it started (a test
//! runner's `--parallel`) do not outlive it. After a normal exit the group is left alone.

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
    isolate(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| spawn_error(&program, &e))?;
    drop(cmd);
    // Declared after `child`, so it is dropped (and kills the group) first.
    let mut group = Group::of(&child);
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
    // On error or timeout `group` and `child` are dropped, which kills them.
    let out = tokio::time::timeout(limits.timeout, work)
        .await
        .map_err(|_| timed_out(&program, limits.timeout))?;
    group.settle(out.is_ok());
    out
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
    isolate(&mut cmd);
    let spawned = cmd.spawn();
    // The command holds the pipe's write ends; drop them so the read end sees EOF when the child
    // (and anything it spawned) exits.
    drop(cmd);
    let mut child = spawned.map_err(|e| spawn_error(&program, &e))?;
    let mut group = Group::of(&child);
    let work = async {
        let stdout = read_pipe(reader, limits.cap, &program).await?;
        let status = child.wait().await.map_err(|e| format!("{program}: {e}"))?;
        Ok(Output {
            status,
            stdout,
            stderr: String::new(),
        })
    };
    let out = tokio::time::timeout(limits.timeout, work)
        .await
        .map_err(|_| timed_out(&program, limits.timeout))?;
    group.settle(out.is_ok());
    out
}

/// Starts the child as the leader of a new process group; on Windows, without a console window
/// of its own (an MCP server started by a GUI client would flash one per call).
fn isolate(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(crate::sys::CREATE_NO_WINDOW);
}

/// Kills the child's process group when dropped, unless the child was reaped normally.
#[cfg(unix)]
struct Group(Option<nix::unistd::Pid>);

#[cfg(unix)]
impl Group {
    fn of(child: &tokio::process::Child) -> Self {
        Self(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .map(nix::unistd::Pid::from_raw),
        )
    }

    /// After a clean exit the group is not touched (its id may be free to reuse once empty).
    fn settle(&mut self, exited: bool) {
        if exited {
            self.0 = None;
        }
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            // The leader is not reaped yet, so `pgid` still names its group.
            let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

/// A Job Object holding the child and everything it starts, killed when the job's handle closes
/// (on drop) unless the child exited normally. A process the child starts in the instant before
/// it joins the job is not in it.
#[cfg(windows)]
struct Group(Option<win32job::Job>);

#[cfg(windows)]
impl Group {
    fn of(child: &tokio::process::Child) -> Self {
        let job = || {
            let mut info = win32job::ExtendedLimitInfo::new();
            info.limit_kill_on_job_close();
            let job = win32job::Job::create_with_limit_info(&info).ok()?;
            job.assign_process(child.raw_handle()? as isize).ok()?;
            Some(job)
        };
        Self(job())
    }

    /// After a clean exit, whatever the child left running is left alone, as on Unix.
    fn settle(&mut self, exited: bool) {
        if exited && let Some(job) = self.0.take() {
            let _ = job.set_extended_limit_info(win32job::ExtendedLimitInfo::new().clear_limits());
        }
    }
}

/// The read end of an anonymous pipe, read to the end or past `cap`.
#[cfg(unix)]
async fn read_pipe(
    reader: std::io::PipeReader,
    cap: usize,
    program: &str,
) -> Result<String, String> {
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())
        .map_err(|e| format!("pipe: {e}"))?;
    read_capped(reader, cap, program).await
}

/// Windows has no async anonymous pipes in tokio: a thread reads it. It ends at EOF, which comes
/// when the child and its job are gone.
#[cfg(windows)]
async fn read_pipe(
    reader: std::io::PipeReader,
    cap: usize,
    program: &str,
) -> Result<String, String> {
    use std::io::Read;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read = reader.take(limit).read_to_end(&mut buf).map(|_| buf);
        let _ = tx.send(read);
    });
    let buf = rx
        .await
        .map_err(|_| format!("{program}: pipe reader stopped"))?
        .map_err(|e| format!("{program}: {e}"))?;
    capped(buf, cap, program)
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
    capped(buf, cap, program)
}

fn capped(buf: Vec<u8>, cap: usize, program: &str) -> Result<String, String> {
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
    // `C:\...\git.exe`, found by `sys::program`, is shown as `git`.
    let name = if cfg!(windows) {
        program.file_stem()
    } else {
        program.file_name()
    };
    name.unwrap_or(program.as_os_str())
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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
        #[cfg(unix)]
        {
            let err = block_on(run(sh("exec sleep 5"), quick)).unwrap_err();
            assert_eq!(err, "sh: timed out after 0s");
        }
        #[cfg(windows)]
        {
            let err = block_on(run(cmd("ping -n 6 127.0.0.1"), quick)).unwrap_err();
            assert_eq!(err, "cmd: timed out after 0s");
        }
        let err = block_on(run(Command::new("ot-no-such-program"), QUICK)).unwrap_err();
        assert_eq!(err, "ot-no-such-program not found in PATH");
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    #[cfg(unix)]
    fn leaves_no_orphan(merged: bool) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let script = format!("sleep 100 & echo $! > '{}'; sleep 100", file.display());
        let quick = Limits {
            timeout: Duration::from_millis(300),
            cap: 1024,
        };
        let err = if merged {
            block_on(run_merged(sh(&script), quick)).unwrap_err()
        } else {
            block_on(run(sh(&script), quick)).unwrap_err()
        };
        assert!(err.contains("timed out"), "{err}");
        let pid: i32 = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid), "background sleep {pid} outlived the call");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_the_whole_group() {
        leaves_no_orphan(false);
        leaves_no_orphan(true);
    }

    #[cfg(unix)]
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

    #[cfg(windows)]
    fn cmd(script: &str) -> Command {
        let mut cmd = crate::sys::command("cmd");
        cmd.args(["/D", "/C", script]);
        cmd
    }

    #[cfg(windows)]
    #[test]
    fn windows_streams_and_merge() {
        let out = block_on(run(cmd("echo abc& echo err 1>&2& exit /b 3"), QUICK)).unwrap();
        assert_eq!((out.stdout.trim(), out.stderr.trim()), ("abc", "err"));
        assert_eq!(out.status.code(), Some(3));
        let out = block_on(run_merged(cmd("echo 1& echo 2 1>&2& echo 3"), QUICK)).unwrap();
        assert_eq!(
            out.stdout.replace("\r\n", "\n").replace(" \n", "\n"),
            "1\n2\n3\n"
        );
        let err = block_on(run_merged(
            cmd("for /L %i in (1,1,500) do @echo xxxxxxxxxx"),
            QUICK,
        ))
        .unwrap_err();
        assert!(err.contains("output passed"), "{err}");
    }

    /// Whether a process with this id runs, from `tasklist`.
    #[cfg(windows)]
    fn alive_on_windows(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    /// The Job Object takes the grandchild with it on timeout.
    #[cfg(windows)]
    #[test]
    fn windows_timeout_kills_the_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let script = format!(
            "$p = Start-Process -FilePath ping -ArgumentList '-n','100','127.0.0.1' -PassThru \
             -WindowStyle Hidden; Set-Content -LiteralPath '{}' -Value $p.Id; Start-Sleep 100",
            file.display()
        );
        let powershell = || {
            let mut cmd = crate::sys::command("powershell");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            cmd
        };
        let limits = Limits {
            timeout: Duration::from_secs(10),
            cap: 1 << 16,
        };
        for merged in [false, true] {
            let _ = std::fs::remove_file(&file);
            let err = if merged {
                block_on(run_merged(powershell(), limits)).unwrap_err()
            } else {
                block_on(run(powershell(), limits)).unwrap_err()
            };
            assert!(err.contains("timed out"), "{err}");
            let pid: u32 = std::fs::read_to_string(&file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while alive_on_windows(pid) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                !alive_on_windows(pid),
                "grandchild {pid} outlived the job (merged: {merged})"
            );
        }
    }
}

//! Tunnels (ssh / kube / command) opened on first use and kept up between calls and sessions.
//!
//! State lives in `$XDG_STATE_HOME/ot` (else `~/.local/state/ot`): `tunnel-<conn>.json` (pid,
//! start, and the process's own start time from `ps` so a reused pid is never mistaken for it),
//! `.lock` (one opener at a time across `ot` processes) and `.log` (its output). A tunnel whose
//! port answers is reused whoever opened it; only a process this tool started is ever signalled.
//! `ps` and `kill` (on Windows PowerShell's `Get-Process` and `taskkill`) are run by absolute
//! path, never looked up in `PATH`.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::conn::{Conn, Tunnel};

#[must_use]
pub fn state_dir() -> PathBuf {
    ot_core::sys::state_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ot")
}

fn file(name: &str, ext: &str) -> PathBuf {
    state_dir().join(format!("tunnel-{name}{ext}"))
}

#[must_use]
pub fn port_up(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    port != 0 && TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// A system tool by absolute path (`PATH` may come from the project).
#[cfg(unix)]
fn system(name: &str) -> Option<PathBuf> {
    let candidates: &[&'static str] = match name {
        "ps" => &["/bin/ps", "/usr/bin/ps"],
        _ => &["/bin/kill", "/usr/bin/kill"],
    };
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// A system tool by absolute path under `%SystemRoot%\System32`.
#[cfg(windows)]
fn system(name: &str) -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let rel = match name {
        "ps" => r"System32\WindowsPowerShell\v1.0\powershell.exe",
        _ => r"System32\taskkill.exe",
    };
    Some(PathBuf::from(root).join(rel)).filter(|p| p.is_file())
}

/// When process `pid` started, as `ps` (on Windows `Get-Process`) prints it; `None` when there
/// is no such process.
fn start_time(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let mut cmd = Command::new(system("ps")?);
    #[cfg(unix)]
    cmd.args(["-o", "lstart=", "-p", &pid.to_string()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Process -Id {pid}).StartTime.ToUniversalTime().ToString('o')"),
        ])
        .creation_flags(ot_core::sys::CREATE_NO_WINDOW);
    }
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Kills `pid` and what it started: its process group on Unix (it leads one, see `ensure`),
/// `taskkill /T` on Windows.
fn stop_tree(pid: u32) {
    #[cfg(unix)]
    if let Some(kill) = system("kill") {
        let _ = Command::new(kill)
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    terminate(pid);
}

fn terminate(pid: u32) {
    if let Some(kill) = system("kill") {
        let mut cmd = Command::new(kill);
        #[cfg(unix)]
        cmd.args(["-TERM", &pid.to_string()]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(ot_core::sys::CREATE_NO_WINDOW);
        }
        let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    pid: u32,
    started: String,
    /// The process's start time when this tool spawned it.
    #[serde(default)]
    process_start: String,
}

impl State {
    /// Whether the recorded process is still the one this tool started.
    fn is_ours(&self) -> bool {
        !self.process_start.is_empty()
            && start_time(self.pid).as_deref() == Some(&self.process_start)
    }
}

fn read_state(name: &str) -> State {
    std::fs::read_to_string(file(name, ".json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn clear_state(name: &str) {
    let _ = std::fs::remove_file(file(name, ".json"));
}

/// A tunnel's state as shown to agents.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Status {
    pub kind: String,
    pub local_port: u16,
    pub up: bool,
    // The process this tool started, when still alive
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

#[must_use]
pub fn status(name: &str, t: &Tunnel) -> Status {
    let st = read_state(name);
    let ours = st.is_ours();
    Status {
        kind: t.kind.clone(),
        local_port: t.local_port,
        up: port_up(t.local_port),
        pid: ours.then_some(st.pid),
        since: ours.then_some(st.started),
    }
}

fn argv(c: &Conn, t: &Tunnel) -> Result<Vec<String>, String> {
    let port = t.local_port;
    let need = |v: &Option<String>, what: &str| {
        v.clone()
            .ok_or_else(|| format!("{}: tunnel `{what}` is required", c.name))
    };
    Ok(match t.kind.as_str() {
        "ssh" => {
            let mut a: Vec<String> = [
                "ssh",
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ConnectTimeout=20",
                "-o",
                "BatchMode=yes",
                "-L",
            ]
            .map(str::to_owned)
            .into();
            a.push(format!("127.0.0.1:{port}:{}", need(&t.target, "target")?));
            a.extend(t.ssh_args.iter().cloned());
            a.push(need(&t.host, "host")?);
            a
        }
        "kube" => {
            let target = need(&t.target, "target")?;
            let remote = target.rsplit(':').next().unwrap_or(&target).to_owned();
            let mut a = vec!["kubectl".to_owned()];
            if let Some(ctx) = &t.context {
                a.extend(["--context".into(), ctx.clone()]);
            }
            if let Some(ns) = &t.namespace {
                a.extend(["-n".into(), ns.clone()]);
            }
            a.extend([
                "port-forward".into(),
                "--address".into(),
                "127.0.0.1".into(),
                need(&t.resource, "resource")?,
                format!("{port}:{remote}"),
            ]);
            a
        }
        "command" if !t.command.is_empty() => t.command.clone(),
        "command" => return Err(format!("{}: tunnel `command` is required", c.name)),
        other => {
            return Err(format!(
                "{}: unknown tunnel kind {other:?} (ssh|kube|command)",
                c.name
            ));
        }
    })
}

/// Brings `c`'s tunnel up unless its port already answers. Blocking: call it off the runtime.
///
/// # Errors
/// The tunnel command fails or the port does not answer within `wait_sec` (default 25).
pub fn ensure(c: &Conn) -> Result<(), String> {
    let Some(t) = &c.tunnel else { return Ok(()) };
    if !c.origin.trusted {
        // conn::load already refuses these; checked again where the command runs.
        return Err(format!(
            "{}: tunnels are only allowed in the global config",
            c.name
        ));
    }
    let port = t.local_port;
    if port_up(port) {
        return Ok(());
    }
    let cmd = argv(c, t)?;
    let dir = state_dir();
    create_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let lock = std::fs::File::create(file(&c.name, ".lock")).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    if port_up(port) {
        // another session opened it meanwhile
        return Ok(());
    }
    let old = read_state(&c.name);
    if old.is_ours() {
        terminate(old.pid); // ours, alive but no port: stuck
    }
    clear_state(&c.name);
    let log_path = file(&c.name, ".log");
    let log = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let mut child = {
        let mut command = ot_core::sys::std_command(&cmd[0]);
        command
            .args(&cmd[1..])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP: a Ctrl+C in the client's console does not reach it.
            command.creation_flags(ot_core::sys::CREATE_NO_WINDOW | 0x0000_0200);
        }
        command
            .spawn()
            .map_err(|e| format!("tunnel {}: {}: {e}", c.name, cmd[0]))?
    };
    let wait = t
        .wait_sec
        .filter(|w| w.is_finite())
        .unwrap_or(25.0)
        .clamp(0.0, 600.0);
    let deadline = Instant::now() + Duration::from_secs_f64(wait);
    while Instant::now() < deadline {
        if port_up(port) {
            let st = State {
                pid: child.id(),
                started: chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
                process_start: start_time(child.id()).unwrap_or_default(),
            };
            let _ = std::fs::write(
                file(&c.name, ".json"),
                serde_json::to_string(&st).unwrap_or_default(),
            );
            // Detached on purpose: the tunnel outlives this call (and this process).
            drop(child);
            return Ok(());
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if child.try_wait().ok().flatten().is_none() {
        // The whole tree: `kubectl`/a `command` wrapper may have started the real forwarder.
        stop_tree(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
    let log = std::fs::read(&log_path).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let tail: String = {
        let chars: Vec<char> = log.chars().collect();
        chars[chars.len().saturating_sub(600)..].iter().collect()
    };
    Err(format!(
        "tunnel {} did not come up on 127.0.0.1:{port}:\n{tail}",
        c.name
    ))
}

/// The directory and its parents; on Unix, readable only by the user (on Windows the profile's
/// own permissions apply).
pub(crate) fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Stops the tunnel process this tool started, if it is still running.
#[must_use]
pub fn close(c: &Conn, t: &Tunnel) -> String {
    let st = read_state(&c.name);
    clear_state(&c.name);
    if st.is_ours() {
        terminate(st.pid);
        return format!("closed (pid {})", st.pid);
    }
    if port_up(t.local_port) {
        "not closed: the port is served by a process ot did not start".into()
    } else {
        "not running".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_processes_we_started_count() {
        let me = std::process::id();
        let ours = State {
            pid: me,
            started: "x".into(),
            process_start: start_time(me).unwrap(),
        };
        assert!(ours.is_ours());
        let stale = State {
            pid: 99_999_999,
            started: "stale".into(),
            process_start: String::new(),
        };
        assert!(!stale.is_ours());
        let reused = State {
            process_start: "Thu Jan  1 00:00:00 1970 (another)".into(),
            ..ours
        };
        assert!(!reused.is_ours(), "same pid, another process");
    }

    #[test]
    fn ssh_and_kube_argv() {
        let toml = r#"
            [connections.p]
            engine = "postgres"
            tunnel = { kind = "ssh", host = "bastion", local_port = 15432, target = "10.0.0.5:5432", ssh_args = ["-p", "2222"] }
            [connections.k]
            engine = "postgres"
            tunnel = { kind = "kube", context = "prod", resource = "svc/pg", local_port = 15433, target = "5432" }
        "#;
        let opts: toml::Table = toml.parse().unwrap();
        let layer = ot_core::config::Layer {
            path: "/g/config.toml".into(),
            trusted: true,
            extensions: std::collections::BTreeMap::new(),
        };
        let (_, conns) = crate::conn::load(&[(&layer, &opts)]).unwrap();
        let p = conns["p"].as_ref().unwrap();
        let a = argv(p, p.tunnel.as_ref().unwrap()).unwrap();
        assert_eq!(a[0], "ssh");
        assert_eq!(
            &a[a.len() - 5..],
            [
                "-L",
                "127.0.0.1:15432:10.0.0.5:5432",
                "-p",
                "2222",
                "bastion"
            ]
        );
        assert!(a.contains(&"BatchMode=yes".to_owned()));
        let k = conns["k"].as_ref().unwrap();
        assert_eq!(
            argv(k, k.tunnel.as_ref().unwrap()).unwrap().join(" "),
            "kubectl --context prod port-forward --address 127.0.0.1 svc/pg 15433:5432"
        );
    }

    /// A tunnel that never comes up is killed with what it started.
    #[cfg(unix)]
    #[test]
    fn a_failed_tunnel_leaves_no_child_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let name = format!("ot-test-tree-{}", std::process::id());
        let script = format!("sleep 100 & echo $! > '{}'; sleep 100", pid_file.display());
        let toml = format!(
            "[connections.{name}]\nengine = \"postgres\"\ntunnel = {{ kind = \"command\", \
             local_port = {port}, wait_sec = 1.0, command = [\"sh\", \"-c\", {script:?}] }}\n"
        );
        let opts: toml::Table = toml.parse().unwrap();
        let layer = ot_core::config::Layer {
            path: "/g/config.toml".into(),
            trusted: true,
            extensions: std::collections::BTreeMap::new(),
        };
        let (_, conns) = crate::conn::load(&[(&layer, &opts)]).unwrap();
        let err = ensure(conns[&name].as_ref().unwrap()).unwrap_err();
        assert!(err.contains("did not come up"), "{err}");
        for ext in [".json", ".lock", ".log"] {
            let _ = std::fs::remove_file(file(&name, ext));
        }
        let bg: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while start_time(bg).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            start_time(bg).is_none(),
            "background child {bg} outlived the tunnel"
        );
    }
}

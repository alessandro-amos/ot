//! Tunnels (ssh / kube / command) opened on first use and kept up between calls and sessions.
//!
//! State lives in `$XDG_STATE_HOME/ot` (else `~/.local/state/ot`): `tunnel-<conn>.json` (pid,
//! start), `.lock` (one opener at a time across `ot` processes) and `.log` (its output). A tunnel
//! whose port answers is reused whoever opened it.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::conn::{Conn, Tunnel};

#[must_use]
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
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

fn alive(pid: u32) -> bool {
    pid > 0
        && Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

fn terminate(pid: u32) {
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    pid: u32,
    started: String,
}

fn read_state(name: &str) -> State {
    std::fs::read_to_string(file(name, ".json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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
    Status {
        kind: t.kind.clone(),
        local_port: t.local_port,
        up: port_up(t.local_port),
        pid: alive(st.pid).then_some(st.pid),
        since: (!st.started.is_empty()).then_some(st.started),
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
    let old = read_state(&c.name).pid;
    if alive(old) {
        terminate(old); // alive but no port: stuck
    }
    let log_path = file(&c.name, ".log");
    let log = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let mut child = {
        use std::os::unix::process::CommandExt;
        Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("tunnel {}: {}: {e}", c.name, cmd[0]))?
    };
    let wait = Duration::from_secs_f64(t.wait_sec.unwrap_or(25.0).max(0.0));
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if port_up(port) {
            let st = State {
                pid: child.id(),
                started: chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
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

pub(crate) fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Stops the tunnel process this tool started, if it is still running.
#[must_use]
pub fn close(c: &Conn, t: &Tunnel) -> String {
    let pid = read_state(&c.name).pid;
    if alive(pid) {
        terminate(pid);
        return format!("closed (pid {pid})");
    }
    if port_up(t.local_port) {
        "not running (port is up, opened by something else)".into()
    } else {
        "not running".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

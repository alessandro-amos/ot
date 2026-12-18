//! Typed views of the docker CLI's JSON output (`ps`/`stats` `--format '{{json .}}'`, `inspect`,
//! `compose config --format json`).

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::mask::{Env, EnvMode, Masker, split_pair};

const PROJECT_LABEL: &str = "com.docker.compose.project";
const SERVICE_LABEL: &str = "com.docker.compose.service";
const WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";
/// Characters kept from the end of the last health probe's output.
const PROBE_OUTPUT: usize = 400;

/// One JSON document per non-empty line.
///
/// # Errors
/// A line that is not JSON.
pub fn json_lines(text: &str) -> Result<Vec<Value>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| format!("unexpected docker output: {e}")))
        .collect()
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn keys(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn non_empty<T>(v: Vec<T>) -> Option<Vec<T>> {
    (!v.is_empty()).then_some(v)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Container {
    pub name: String,
    pub image: String,
    /// running, exited, …
    pub state: String,
    /// `Up 3 hours (healthy)`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ports: Option<String>,
    // Compose project and service labels
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

impl Container {
    /// One row of `docker ps --format '{{json .}}'`.
    #[must_use]
    pub fn from_ps(row: &Value) -> Self {
        let labels: BTreeMap<&str, &str> = row
            .get("Labels")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .split(',')
            .filter(|l| !l.is_empty())
            .map(split_pair)
            .collect();
        let status = text(row, "Status").unwrap_or_default();
        let health = text(row, "HealthStatus")
            .filter(|h| h != "none")
            .or_else(|| {
                ["unhealthy", "healthy", "starting"]
                    .into_iter()
                    .find(|h| status.contains(&format!("({h}")))
                    .map(str::to_owned)
            });
        Self {
            name: text(row, "Names").unwrap_or_default(),
            image: text(row, "Image").unwrap_or_default(),
            state: text(row, "State").unwrap_or_default(),
            status,
            health,
            ports: text(row, "Ports"),
            project: labels.get(PROJECT_LABEL).map(|s| (*s).to_owned()),
            service: labels.get(SERVICE_LABEL).map(|s| (*s).to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Health {
    pub status: String,
    pub failing_streak: u64,
    /// Of the last probe, its last 400 characters
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ComposeLabels {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Inspected {
    pub name: String,
    pub image: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    // When not running
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oom_killed: Option<bool>,
    pub restarts: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    // Entrypoint + cmd
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Container port → `host_ip:host_port` bindings (empty: exposed, not published)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ports: Option<BTreeMap<String, Vec<String>>>,
    /// `source:destination`, `:ro` when read-only
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compose: Option<ComposeLabels>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Env>,
}

impl Inspected {
    /// One element of `docker inspect`'s array.
    #[must_use]
    pub fn from_inspect(c: &Value, masker: &Masker, mode: EnvMode) -> Self {
        let null = Value::Null;
        let state = c.get("State").unwrap_or(&null);
        let config = c.get("Config").unwrap_or(&null);
        let net = c.get("NetworkSettings").unwrap_or(&null);
        let status = text(state, "Status").unwrap_or_default();
        let labels = config.get("Labels").and_then(Value::as_object);
        let label = |k: &str| labels.and_then(|l| l.get(k)).and_then(Value::as_str);
        let compose = ComposeLabels {
            project: label(PROJECT_LABEL).map(str::to_owned),
            service: label(SERVICE_LABEL).map(str::to_owned),
            working_dir: label(WORKING_DIR_LABEL).map(str::to_owned),
        };
        let ports: BTreeMap<String, Vec<String>> = net
            .get("Ports")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(port, binds)| {
                let binds = binds
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| {
                        let ip = b.get("HostIp").and_then(Value::as_str).unwrap_or_default();
                        let port = b
                            .get("HostPort")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        format!("{ip}:{port}")
                    })
                    .collect();
                (port.clone(), binds)
            })
            .collect();
        let mounts = c
            .get("Mounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|m| {
                let source = text(m, "Source").or_else(|| text(m, "Name"));
                let dest = text(m, "Destination").unwrap_or_default();
                let ro = if m.get("RW").and_then(Value::as_bool) == Some(true) {
                    ""
                } else {
                    ":ro"
                };
                format!("{}:{dest}{ro}", source.unwrap_or_default())
            })
            .collect();
        let command = [config.get("Entrypoint"), config.get("Cmd")]
            .into_iter()
            .flat_map(strings)
            .collect::<Vec<_>>()
            .join(" ");
        let env_items = strings(config.get("Env"));
        Self {
            name: text(c, "Name")
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned(),
            image: text(config, "Image").unwrap_or_default(),
            exit_code: (status != "running")
                .then(|| state.get("ExitCode").and_then(Value::as_i64))
                .flatten(),
            state: status,
            started: text(state, "StartedAt"),
            error: text(state, "Error"),
            oom_killed: state
                .get("OOMKilled")
                .and_then(Value::as_bool)
                .filter(|&b| b),
            restarts: c.get("RestartCount").and_then(Value::as_u64).unwrap_or(0),
            restart_policy: c
                .get("HostConfig")
                .and_then(|h| h.get("RestartPolicy"))
                .and_then(|p| text(p, "Name")),
            health: state
                .get("Health")
                .filter(|h| h.is_object())
                .map(|h| health(h, masker)),
            command: (!command.is_empty()).then(|| masker.urls(&command)),
            ports: (!ports.is_empty()).then_some(ports),
            mounts: non_empty(mounts),
            networks: non_empty(keys(net.get("Networks"))),
            compose: (compose.project.is_some()
                || compose.service.is_some()
                || compose.working_dir.is_some())
            .then_some(compose),
            env: masker.env(env_items.iter().map(|e| split_pair(e)), mode),
        }
    }
}

fn health(h: &Value, masker: &Masker) -> Health {
    let last = h
        .get("Log")
        .and_then(Value::as_array)
        .and_then(|l| l.last())
        .and_then(|p| p.get("Output"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let chars = last.chars().count();
    let tail: String = last
        .chars()
        .skip(chars.saturating_sub(PROBE_OUTPUT))
        .collect();
    Health {
        status: text(h, "Status").unwrap_or_default(),
        failing_streak: h.get("FailingStreak").and_then(Value::as_u64).unwrap_or(0),
        last_output: (!tail.is_empty()).then(|| masker.urls(&tail)),
    }
}

/// One `docker stats --no-stream` row.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Stat {
    pub name: String,
    /// Percent
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    /// `used / limit`
    pub mem: String,
    /// Percent
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_pct: Option<f64>,
    /// `rx / tx`
    pub net: String,
    /// `read / write`
    pub block: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids: Option<u64>,
}

impl Stat {
    #[must_use]
    pub fn from_stats(row: &Value) -> Self {
        let percent = |k: &str| text(row, k).and_then(|s| s.trim_end_matches('%').parse().ok());
        Self {
            name: text(row, "Name").unwrap_or_default(),
            cpu: percent("CPUPerc"),
            mem: text(row, "MemUsage").unwrap_or_default(),
            mem_pct: percent("MemPerc"),
            net: text(row, "NetIO").unwrap_or_default(),
            block: text(row, "BlockIO").unwrap_or_default(),
            pids: text(row, "PIDs").and_then(|s| s.parse().ok()),
        }
    }
}

/// A resolved compose file, summarized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Compose {
    // Project name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub services: Vec<Service>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<String>>,
    // Requested services the file does not define
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<String>>,
    /// Files compose was not allowed to read (outside the project or withheld), and why
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Service {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    // Build context
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    /// `published:target`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<String>>,
    /// `source:target`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    // Healthcheck test, joined
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Env>,
}

impl Compose {
    /// `docker compose config --format json`, limited to `want` when not empty.
    #[must_use]
    pub fn from_config(cfg: &Value, want: &[String], masker: &Masker, mode: EnvMode) -> Self {
        let defined = cfg.get("services").and_then(Value::as_object);
        let services = defined
            .into_iter()
            .flatten()
            .filter(|(name, _)| want.is_empty() || want.contains(name))
            .map(|(name, s)| service(name, s, masker, mode))
            .collect();
        let names: BTreeSet<&String> = defined.into_iter().flat_map(|m| m.keys()).collect();
        let missing: Vec<String> = want
            .iter()
            .filter(|w| !names.contains(w))
            .cloned()
            .collect();
        Self {
            name: text(cfg, "name"),
            services,
            volumes: non_empty(keys(cfg.get("volumes"))),
            networks: non_empty(keys(cfg.get("networks"))),
            missing: non_empty(missing),
            errors: None,
        }
    }
}

fn service(name: &str, s: &Value, masker: &Masker, mode: EnvMode) -> Service {
    let build = match s.get("build") {
        Some(Value::String(b)) => Some(b.clone()),
        Some(b @ Value::Object(_)) => text(b, "context"),
        _ => None,
    };
    let pair = |v: &Value, from: &str, to: &str| match v {
        Value::Object(_) => {
            let a = v.get(from).map_or_else(String::new, scalar);
            let b = v.get(to).map_or_else(String::new, scalar);
            format!("{a}:{b}")
        }
        other => scalar(other),
    };
    let list = |key: &str, from: &str, to: &str| {
        non_empty(
            s.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|v| pair(v, from, to))
                .collect(),
        )
    };
    let env: Vec<(String, String)> = match s.get("environment") {
        Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), scalar(v))).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(|e| {
                let (k, v) = split_pair(e);
                (k.to_owned(), v.to_owned())
            })
            .collect(),
        _ => Vec::new(),
    };
    let healthcheck = strings(s.get("healthcheck").and_then(|h| h.get("test"))).join(" ");
    Service {
        name: name.to_owned(),
        image: text(s, "image"),
        build,
        container_name: text(s, "container_name"),
        ports: list("ports", "published", "target"),
        depends_on: non_empty(keys(s.get("depends_on"))),
        volumes: list("volumes", "source", "target"),
        healthcheck: (!healthcheck.is_empty()).then(|| masker.urls(&healthcheck)),
        profiles: non_empty(strings(s.get("profiles"))),
        command: non_empty(
            strings(s.get("command"))
                .iter()
                .map(|c| masker.urls(c))
                .collect(),
        ),
        env: masker.env(env.iter().map(|(k, v)| (k.as_str(), v.as_str())), mode),
    }
}

/// A JSON scalar as text (`null` for an unset variable, like `json.dumps`).
fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

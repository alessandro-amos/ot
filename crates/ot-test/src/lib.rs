//! `test` extension: runs a project's declared test suites and answers with a structured result
//! (status, counts, failures with `file:line` and their first useful line) instead of the log.
//!
//! **A run executes the project's code**, so, as with `django`, `ot` loads this extension only
//! from a trusted config layer (the global file, or a project listed in `trust`). There is no free
//! shell: each suite is a fixed argv declared in the config; the agent adds only labels (test
//! names or paths, checked: no flags, no whitespace), which are appended to it. `dir` must lie
//! inside the root.
//!
//! ```toml
//! [ext.test.suites.api]
//! runner = "django"   # the parser: django (manage.py test), pytest, vitest, cargo
//! dir = "backend"     # working directory, root-relative (default: the root)
//! command = ["uv", "run", "python", "manage.py", "test", "--noinput", "--keepdb"]
//! timeout_sec = 1800  # default 600
//! env = { DJANGO_SETTINGS_MODULE = "config.settings_test" }  # committed config: no secrets
//! changed = ["python3", "scripts/changed_tests.py"]  # prints affected labels; run in the root
//! default_labels = ["apps"]     # whole-suite run only; labels from the call replace them
//! description = "backend unit tests"
//! ```
//!
//! The runner adds what its parser needs: pytest `-rfE`; vitest `--reporter=json` and
//! `--outputFile` (so the command must run vitest itself, e.g. `npx vitest run`, not `npm test`).
//! `failfast` adds `--failfast` (django), `-x` (pytest), `--bail=1` (vitest), or drops
//! `--no-fail-fast` (cargo). Labels go last; for cargo after `--`. `only_failed` turns the last
//! run's failures into labels (django `mod.Class.test`, pytest node ids, vitest files and one
//! `-t` pattern, cargo names with `--exact`). `changed` runs the suite's `changed` argv and uses
//! the labels it prints, one per line or space-separated. Exit 0 means the labels cover the
//! change. Exit 3 means the narrowing is unsafe (the labels are partial and the whole suite is
//! left to CI), with the reason on stderr: with no labels the call fails with that reason (not
//! `no_tests`); with labels they run and the result carries the reason as `warning`. Any other
//! exit is an error. The reason is cut and has the root's path removed.
//!
//! Each run is saved per project and suite (see [`store`]), so `last` and `failure` answer
//! without running anything. Output goes through one pipe (stdout and stderr in order), colors
//! off (`NO_COLOR`, `PY_COLORS=0`, `FORCE_COLOR=0`, `CARGO_TERM_COLOR=never`), capped at 64 MiB.

pub mod parse;
pub mod store;
pub mod suite;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ot_core::config::Options;
use ot_core::run::{self, Limits, Output};
use ot_core::{Extension, OneOrMany, Page, PageArgs, Root, Routed, Window};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

pub use parse::{Counts, Found, Kind, Parsed};
pub use store::{Failure, Saved, SavedFailure, Status};
pub use suite::{Runner, Suite, check_label};

/// Bytes of output kept per run; a run that prints more is reported as an error.
const OUTPUT_CAP: usize = 64 << 20;
const CHANGED: Limits = Limits {
    timeout: Duration::from_secs(120),
    cap: 1 << 20,
};
const MESSAGE_CHARS: usize = 300;
const LINE_CHARS: usize = 400;
const TAIL_LINES: usize = 30;
/// Path components of installed code: frames there are not the project's.
const VENDORED: &[&str] = &[
    "site-packages",
    "dist-packages",
    "node_modules",
    ".venv",
    "venv",
    ".tox",
    ".nox",
];

/// Builds the extension from `[ext.test]` options. Runs nothing.
///
/// # Errors
/// Invalid options.
pub fn extension(root: Root, options: &Options) -> Result<Arc<dyn Extension>, String> {
    let tests = Tests::new(root, options)?;
    Ok(Arc::new(Routed::new(tests, Tests::tool_router())))
}

pub struct Tests {
    root: Root,
    suites: BTreeMap<String, Suite>,
    cache: PathBuf,
    /// One run per suite at a time (they share the saved run and often a test database).
    locks: BTreeMap<String, tokio::sync::Mutex<()>>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SuitesArgs {
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RunArgs {
    /// Optional when there is one suite
    pub suite: Option<String>,
    /// Test labels as the runner takes them (django `app.tests.Class.test`, pytest
    /// `path::test`, vitest file filter, cargo name filter); default: the whole suite
    pub labels: Option<OneOrMany>,
    /// Labels from the suite's `changed` command (tests affected by the current change)
    pub changed: Option<bool>,
    /// The tests that failed in the last run
    pub only_failed: Option<bool>,
    /// Stop at the first failure
    pub failfast: Option<bool>,
    /// Failures listed (default 10)
    pub max_failures: Option<usize>,
    /// Default: the suite's `timeout_sec`
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LastArgs {
    pub suite: Option<String>,
    /// Failures listed (default 10)
    pub max_failures: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct FailureArgs {
    pub suite: Option<String>,
    /// Failure id from run/last
    pub id: Option<String>,
    /// 0-based position in the last run's failures (default 0)
    pub index: Option<usize>,
    /// Lines kept, from the end (default 60; 0 = all)
    pub lines: Option<usize>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SuiteInfo {
    pub name: String,
    pub runner: Runner,
    /// Root-relative
    pub dir: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Has a `changed` command
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunResult {
    pub suite: String,
    pub status: Status,
    pub counts: Counts,
    pub ms: u64,
    pub failures: Vec<Failure>,
    /// Failures not listed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more_failures: Option<usize>,
    pub run_id: String,
    /// Labels that were run (absent: the whole suite)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The `changed` command said its labels are partial (exit 3): why, from its stderr
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Last output lines, when the output could not be read as test results
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FailureDetail {
    pub index: usize,
    #[serde(flatten)]
    pub failure: Failure,
    /// The runner's text for this failure (traceback, assertion diff, captured output)
    pub text: String,
    /// Lines cut from the start
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_lines: Option<usize>,
    pub run_id: String,
}

#[tool_router]
impl Tests {
    #[tool(
        description = "Test suites declared for this project (runner, dir, command). 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn suites(
        &self,
        Parameters(args): Parameters<SuitesArgs>,
    ) -> Result<Json<Page<SuiteInfo>>, String> {
        Ok(Json(self.list_suites(args)))
    }

    #[tool(
        description = "Runs a suite (or labels, the last failures, or tests affected by the \
                       change) and returns status, counts and failures with file:line and their \
                       first line; no log. See failure for one traceback.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn run(&self, Parameters(args): Parameters<RunArgs>) -> Result<Json<RunResult>, String> {
        self.run_suite(args).await.map(Json)
    }

    #[tool(
        description = "The suite's last saved run, without running.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn last(
        &self,
        Parameters(args): Parameters<LastArgs>,
    ) -> Result<Json<RunResult>, String> {
        self.last_run(args).map(Json)
    }

    #[tool(
        description = "Full text (traceback, diff, output) of one failure of the last run, by id \
                       or index.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn failure(
        &self,
        Parameters(args): Parameters<FailureArgs>,
    ) -> Result<Json<FailureDetail>, String> {
        self.failure_detail(args).map(Json)
    }
}

impl Tests {
    /// # Errors
    /// Invalid options.
    pub fn new(root: Root, options: &Options) -> Result<Self, String> {
        let suites = suite::from_options(&root, options)?;
        let cache = store::project_dir(root.path());
        Ok(Self {
            locks: suites
                .keys()
                .map(|k| (k.clone(), tokio::sync::Mutex::new(())))
                .collect(),
            root,
            suites,
            cache,
        })
    }

    /// The same extension keeping its runs under `cache` (tests).
    #[must_use]
    pub fn with_cache(mut self, cache: PathBuf) -> Self {
        self.cache = cache;
        self
    }

    #[must_use]
    pub fn list_suites(&self, args: SuitesArgs) -> Page<SuiteInfo> {
        let mut window = Window::new(args.page, 200);
        window.extend(self.suites.values().map(|s| SuiteInfo {
            name: s.name.clone(),
            runner: s.runner,
            dir: match self.root.display(&s.dir) {
                d if d.is_empty() => ".".into(),
                d => d,
            },
            command: s.command.join(" "),
            description: s.description.clone(),
            changed: s.changed.is_some(),
        }));
        window.finish()
    }

    /// # Errors
    /// Unknown suite, invalid labels, conflicting options, a failing `changed` command.
    pub async fn run_suite(&self, args: RunArgs) -> Result<RunResult, String> {
        let suite = self.suite(args.suite.as_deref())?;
        let shown = args.max_failures.unwrap_or(10);
        let picked = [
            args.labels.is_some(),
            args.changed == Some(true),
            args.only_failed == Some(true),
        ];
        if picked.iter().filter(|&&p| p).count() > 1 {
            return Err("pass only one of labels, changed, only_failed".into());
        }
        let dir = self.cache.join(&suite.name);
        // Before reading the last run or running `changed`: a run in progress rewrites both.
        let _one_at_a_time = self.locks[&suite.name].lock().await;
        let mut exact = false;
        let mut warning = None;
        let labels = if let Some(labels) = args.labels {
            let labels = labels.into_vec();
            labels.iter().try_for_each(|l| check_label(l))?;
            labels
        } else if args.changed == Some(true) {
            let (labels, partial) = self.changed_labels(suite).await?;
            if let Some(reason) = partial {
                if labels.is_empty() {
                    return Err(format!(
                        "`changed` could not narrow the tests safely (exit 3): {reason}"
                    ));
                }
                warning = Some(format!("`changed` labels are partial (exit 3): {reason}"));
            }
            if labels.is_empty() {
                return Ok(empty(
                    suite,
                    "the `changed` command named no affected tests",
                ));
            }
            labels
        } else if args.only_failed == Some(true) {
            let last = store::load(&dir)?
                .ok_or_else(|| format!("suite `{}` has no saved run yet", suite.name))?;
            if last.failures.is_empty() {
                return Ok(empty(suite, "the last run had no failures"));
            }
            exact = true;
            suite.runner.rerun_labels(&last.failures)
        } else {
            suite.default_labels.clone()
        };
        if let Some(bad) = labels
            .iter()
            .find(|l| (l.starts_with('-') && *l != "-t") || l.chars().any(char::is_control))
        {
            return Err(format!("refused label `{bad}`"));
        }
        suite::check_batch_labels(&ot_core::sys::program(&suite.command[0]), &labels)?;

        std::fs::create_dir_all(&dir).map_err(|e| format!("test cache: {e}"))?;
        let report = dir.join("report.json");
        let _ = std::fs::remove_file(&report);
        let mut program = suite.command.clone();
        program.extend(suite.runner.report_args(&report));
        if args.failfast == Some(true) {
            suite.runner.failfast(&mut program);
        }
        suite.runner.push_labels(&mut program, &labels, exact);
        let timeout = args
            .timeout_sec
            .unwrap_or(suite.timeout)
            .clamp(1, suite::MAX_TIMEOUT);
        let cmd = command(suite, &program, &suite.dir);
        let started = Instant::now();
        let out = run::run_merged(
            cmd,
            Limits {
                timeout: Duration::from_secs(timeout),
                cap: OUTPUT_CAP,
            },
        )
        .await;
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let report = std::fs::read_to_string(&report).ok();
        let _ = std::fs::remove_file(dir.join("report.json"));
        let raw = match &out {
            Ok(o) => o.stdout.clone(),
            Err(e) => e.clone(),
        };
        let mut saved = self.interpret(suite, out, report.as_deref(), timeout);
        saved.ms = ms;
        saved.labels = labels;
        saved.warning = warning;
        store::save(&dir, &saved, &raw)?;
        Ok(summary(&saved, shown))
    }

    /// # Errors
    /// Unknown suite, or no saved run.
    pub fn last_run(&self, args: LastArgs) -> Result<RunResult, String> {
        let suite = self.suite(args.suite.as_deref())?;
        let saved = self.saved(suite)?;
        Ok(summary(&saved, args.max_failures.unwrap_or(10)))
    }

    /// # Errors
    /// Unknown suite, no saved run, or no such failure.
    pub fn failure_detail(&self, args: FailureArgs) -> Result<FailureDetail, String> {
        let suite = self.suite(args.suite.as_deref())?;
        let saved = self.saved(suite)?;
        let index = match (&args.id, args.index) {
            (Some(id), _) => saved
                .failures
                .iter()
                .position(|f| f.failure.id == *id)
                .ok_or_else(|| format!("no failure `{id}` in the last run"))?,
            (None, i) => i.unwrap_or(0),
        };
        let f = saved.failures.get(index).ok_or_else(|| {
            format!(
                "the last run has {} failure(s); index {index} is past them",
                saved.failures.len()
            )
        })?;
        let lines: Vec<&str> = f.detail.lines().collect();
        let keep = match args.lines.unwrap_or(60) {
            0 => lines.len(),
            n => n.min(lines.len()),
        };
        let omitted = lines.len() - keep;
        Ok(FailureDetail {
            index,
            failure: f.failure.clone(),
            text: lines[omitted..]
                .iter()
                .map(|l| cut(l, LINE_CHARS))
                .collect::<Vec<_>>()
                .join("\n"),
            omitted_lines: (omitted > 0).then_some(omitted),
            run_id: saved.run_id.clone(),
        })
    }

    fn suite(&self, name: Option<&str>) -> Result<&Suite, String> {
        let names = || self.suites.keys().cloned().collect::<Vec<_>>().join(", ");
        if let Some(n) = name {
            return self
                .suites
                .get(n)
                .ok_or_else(|| format!("no suite `{n}`; suites: {}", names()));
        }
        let mut all = self.suites.values();
        match (all.next(), all.next()) {
            (Some(only), None) => Ok(only),
            (None, _) => {
                Err("no suites; declare them under [ext.test.suites.<name>] in .ot.toml".into())
            }
            _ => Err(format!("pass suite: {}", names())),
        }
    }

    fn saved(&self, suite: &Suite) -> Result<Saved, String> {
        store::load(&self.cache.join(&suite.name))?
            .ok_or_else(|| format!("suite `{}` has no saved run yet; see run", suite.name))
    }

    /// The labels `changed` printed, and its reason when it said they are partial (exit 3).
    async fn changed_labels(&self, suite: &Suite) -> Result<(Vec<String>, Option<String>), String> {
        let argv = suite
            .changed
            .as_ref()
            .ok_or_else(|| format!("suite `{}` has no `changed` command", suite.name))?;
        let out = run::run(command(suite, argv, self.root.path()), CHANGED).await?;
        let partial = match out.status.code() {
            Some(0) => None,
            Some(3) => Some(match out.stderr.trim() {
                "" => "no reason given".to_owned(),
                why => cut(&self.relative(why), MESSAGE_CHARS),
            }),
            _ => {
                return Err(format!(
                    "`changed` failed: {}",
                    cut(&self.relative(&out.failure()), MESSAGE_CHARS)
                ));
            }
        };
        let mut labels: Vec<String> = Vec::new();
        for label in out.stdout.split_whitespace() {
            check_label(label).map_err(|e| format!("`changed` printed a bad {e}"))?;
            if !labels.iter().any(|l| l == label) {
                labels.push(label.to_owned());
            }
        }
        Ok((labels, partial))
    }

    /// Reads a finished (or failed) run into what is saved.
    fn interpret(
        &self,
        suite: &Suite,
        out: Result<Output, String>,
        report: Option<&str>,
        timeout: u64,
    ) -> Saved {
        let mut saved = Saved {
            suite: suite.name.clone(),
            run_id: run_id(),
            status: Status::Error,
            counts: Counts::default(),
            ms: 0,
            labels: Vec::new(),
            message: None,
            warning: None,
            tail: None,
            failures: Vec::new(),
        };
        let out = match out {
            Ok(out) => out,
            Err(e) => {
                if e.ends_with(&format!("timed out after {timeout}s")) {
                    saved.status = Status::Timeout;
                }
                saved.message = Some(e);
                return saved;
            }
        };
        let text = parse::strip_ansi(&out.stdout);
        let parsed = match suite.runner {
            Runner::Django => parse::django::parse(&text),
            Runner::Pytest => parse::pytest::parse(&text),
            Runner::Cargo => parse::cargo::parse(&text),
            Runner::Vitest => report
                .and_then(|r| parse::vitest::parse(r, &suite.dir))
                .or_else(|| parse::vitest::parse(&text, &suite.dir)),
        };
        let code = out.status.code();
        let Some(parsed) = parsed else {
            if suite.runner == Runner::Pytest && code == Some(5) {
                saved.status = Status::NoTests;
            } else {
                saved.message = Some(format!(
                    "no test results in the output (exit {})",
                    code.map_or_else(|| "by signal".into(), |c| c.to_string())
                ));
                saved.tail = Some(self.relative(&tail(&text)));
            }
            return saved;
        };
        saved.counts = parsed.counts;
        saved.failures = parsed
            .failures
            .into_iter()
            .map(|f| self.locate(suite, f))
            .collect();
        let c = parsed.counts;
        saved.status = if !saved.failures.is_empty() || c.failed + c.errors > 0 {
            Status::Failed
        } else if c.total == 0 {
            Status::NoTests
        } else if out.status.success() {
            Status::Passed
        } else {
            saved.message = Some(format!(
                "tests passed but the command exited with {}",
                code.map_or_else(|| "a signal".into(), |c| c.to_string())
            ));
            Status::Error
        };
        if saved.status == Status::Error
            || (saved.status == Status::Failed && saved.failures.is_empty())
        {
            saved.tail = Some(self.relative(&tail(&text)));
        }
        saved
    }

    /// A parsed failure with its innermost project location, root-relative.
    fn locate(&self, suite: &Suite, found: Found) -> SavedFailure {
        let place = found
            .frames
            .iter()
            .rev()
            .find_map(|(path, line)| Some((self.project_file(&suite.dir, path)?, *line)));
        let mut id = found.id;
        if found.module
            && let Some((path, _)) = &place
            && let Ok(rel) = path.strip_prefix(&suite.dir)
            && rel.extension().is_some_and(|e| e == "py")
        {
            let module = rel.with_extension("");
            id = module
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join(".");
        }
        SavedFailure {
            failure: Failure {
                id,
                kind: found.kind,
                file: place.as_ref().map(|(p, _)| self.root.display(p)),
                line: place.map(|(_, l)| l),
                message: cut(&self.relative(&found.message), MESSAGE_CHARS),
            },
            // Root-relative paths in the text too: shorter, and as the agent names files.
            detail: self.relative(&found.detail),
        }
    }

    /// `text` with the root's absolute path left out, so paths read root-relative.
    fn relative(&self, text: &str) -> String {
        let root = self.root.path().display().to_string();
        let out = text.replace(&format!("{root}/"), "");
        if cfg!(windows) {
            // `C:\repo\x.py` and `C:/repo/x.py` both appear in tool output.
            out.replace(&format!("{root}\\"), "")
                .replace(&format!("{}/", root.replace('\\', "/")), "")
        } else {
            out
        }
    }

    /// `path` (absolute, or relative to the suite's dir) when it is a file of the project, not
    /// installed code.
    fn project_file(&self, dir: &Path, path: &str) -> Option<PathBuf> {
        let p = suite::lexical(&dir.join(path));
        let p = ot_core::sys::canonicalize(&p).unwrap_or(p);
        let rel = p.strip_prefix(self.root.path()).ok()?;
        let vendored = rel
            .components()
            .any(|c| VENDORED.iter().any(|v| c.as_os_str() == *v));
        (!vendored).then_some(p)
    }
}

fn command(suite: &Suite, argv: &[String], dir: &Path) -> Command {
    let mut cmd = ot_core::sys::command(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("PY_COLORS", "0")
        .env("FORCE_COLOR", "0")
        .env("CARGO_TERM_COLOR", "never")
        .envs(&suite.env);
    cmd
}

/// A result for a run that had nothing to do (not saved).
fn empty(suite: &Suite, message: &str) -> RunResult {
    RunResult {
        suite: suite.name.clone(),
        status: Status::NoTests,
        counts: Counts::default(),
        ms: 0,
        failures: Vec::new(),
        more_failures: None,
        run_id: String::new(),
        labels: Vec::new(),
        message: Some(message.to_owned()),
        warning: None,
        tail: None,
    }
}

fn summary(saved: &Saved, max: usize) -> RunResult {
    let shown = saved.failures.len().min(max);
    RunResult {
        suite: saved.suite.clone(),
        status: saved.status,
        counts: saved.counts,
        ms: saved.ms,
        failures: saved.failures[..shown]
            .iter()
            .map(|f| f.failure.clone())
            .collect(),
        more_failures: (saved.failures.len() > shown).then(|| saved.failures.len() - shown),
        run_id: saved.run_id.clone(),
        labels: saved.labels.clone(),
        message: saved.message.clone(),
        warning: saved.warning.clone(),
        tail: saved.tail.clone(),
    }
}

fn run_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}{:03}", now.as_secs(), now.subsec_millis())
}

/// The last [`TAIL_LINES`] non-blank lines, each cut.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..]
        .iter()
        .map(|l| cut(l, LINE_CHARS))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text` cut to `max` characters, marked with `…`.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests;

//! `django` extension: models, urls, migrations, settings and management commands of one or many
//! Django projects, from each project's live app registry instead of grepping.
//!
//! **Introspection executes the project's code**: `django.setup()` imports its settings, apps and
//! models in its own interpreter (`.venv/bin/python` included), so whoever controls the project
//! controls what runs. That is why `ot` loads this extension only from a trusted config layer (the
//! global file, or a project listed in `trust`). Project paths, `discover` and a `python` given as
//! a path must lie inside the project root; a bare `python` name (`python3.12`) is looked up on
//! `PATH`, like the defaults `python3` and `uv`.
//!
//! A project is a directory with a `manage.py`, found under the root (at most 4 levels down, hidden
//! and build directories skipped) on the first call, or listed in the config. Its settings module
//! comes from `manage.py` (`DJANGO_SETTINGS_MODULE`, "…"). Each project is introspected by running
//! the embedded `django_dump.py` (written once to `~/.cache/ot/django/`) in the project's own
//! interpreter, with the project as working directory: the configured `python`, else
//! `.venv/bin/python`, else `uv run --project <dir> [--python <uv_python>] python` when the project
//! has `uv.lock` or `pyproject.toml`, else `python3`. The result is cached in memory until a `.py`
//! or `.env` file under the project's git work tree changes (or `refresh`). Every tool is
//! read-only: the script reads the app registry, the migration graph and the applied-migrations
//! table, and masks settings whose names look secret (at any depth) and URL credentials in every
//! value; it writes nothing. Note that `uv run` may create or
//! sync the project's `.venv`, as it does for any command.
//!
//! Options (`[ext.django]`):
//!
//! ```toml
//! uv_python = "3.13"           # --python for `uv run` (projects without .venv)
//! discover = ["backend"]       # where to look for manage.py (default: the root), root-relative
//! skip_dirs = ["generated"]    # more directories never walked
//! secret_patterns = ["*_HOOK"] # more setting names to mask, as in [ext.docker]
//! [ext.django.projects.api]    # explicit projects (then the root is not searched)
//! path = "backend"
//! settings = "config.settings"
//! python = [".venv/bin/python"] # or a string split on spaces
//! ```

mod dump;
pub mod glob;
mod project;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ot_core::config::Options;
use ot_core::{Extension, OneOrMany, Page, PageArgs, Root, Routed, SecretNames, Window};
use regex::{Regex, RegexBuilder};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use dump::{Constraint, Doc, Field, Index, Migrations, Model, Reverse};
pub use project::{DUMP_SCRIPT, Project};

/// Projects introspected at the same time.
const PARALLEL: usize = 4;

/// Builds the extension from `[ext.django]` options. Runs nothing and walks nothing.
///
/// # Errors
/// Invalid options.
pub fn extension(root: Root, options: &Options) -> Result<Arc<dyn Extension>, String> {
    let django = Django::new(root, options)?;
    Ok(Arc::new(Routed::new(django, Django::tool_router())))
}

type Registry = Arc<BTreeMap<String, Arc<Project>>>;
/// Each selected project with its introspection or why it failed.
type Loaded = Vec<(Arc<Project>, Result<Arc<Doc>, String>)>;

pub struct Django {
    root: Root,
    config: Config,
    /// Projects by discovery root (`None`: the configured ones).
    registries: tokio::sync::Mutex<HashMap<Option<PathBuf>, Registry>>,
    /// Where the script is written (`~/.cache/ot/django`).
    script_dir: Option<PathBuf>,
    script: OnceLock<Result<PathBuf, String>>,
}

#[derive(Debug, Default)]
struct Config {
    uv_python: Option<String>,
    /// Secret-name regexes for the script, as a JSON list (see [`SecretNames::sources`]).
    secret_names: String,
    discover: Vec<PathBuf>,
    skip_dirs: BTreeSet<String>,
    projects: Vec<(String, ProjectSpec)>,
}

#[derive(Debug)]
struct ProjectSpec {
    path: PathBuf,
    settings: Option<String>,
    python: Option<Vec<String>>,
}

/// Which projects a tool answers about.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Target {
    /// A name, names or `*` (see projects); optional when there is one project
    pub project: Option<OneOrMany>,
    /// Introspect again even if no .py changed
    pub refresh: Option<bool>,
    /// Find projects under this directory instead (a worktree)
    pub root: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ProjectsArgs {
    /// Find projects under this directory instead (a worktree)
    pub root: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Brief,
    Full,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ModelsArgs {
    #[serde(flatten)]
    pub target: Target,
    /// `Model`, `app.Model`, db table or glob
    pub names: Option<OneOrMany>,
    /// App labels
    pub app: Option<OneOrMany>,
    /// `brief`: table, where, fields (name, type, to); `full` adds every field attribute,
    /// reverse relations, constraints, indexes, bases. Default: full when `names` is given
    pub detail: Option<Detail>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct MatchArgs {
    #[serde(flatten)]
    pub target: Target,
    /// Regex (case-insensitive)
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SettingsArgs {
    #[serde(flatten)]
    pub target: Target,
    /// Names or globs (`AUTH*`); without keys, only names are listed
    pub keys: Option<OneOrMany>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TargetArgs {
    #[serde(flatten)]
    pub target: Target,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ProjectInfo {
    pub name: String,
    pub path: String,
    // Settings module
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<String>,
    // Introspection cached
    pub loaded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ProjectModels {
    pub project: String,
    pub models: Vec<Model>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Url {
    pub pattern: String,
    // namespace:name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    // Dotted view (class for class-based views)
    pub view: String,
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    // When the project has several urlconfs (django-hosts)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub urlconf: Option<String>,
    /// Viewset method → action
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ProjectUrls {
    pub project: String,
    pub urls: Vec<Url>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Setting {
    pub name: String,
    /// Effective value (secret-looking ones `***`); absent when no `keys` were given
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ProjectSettings {
    pub project: String,
    pub settings: Vec<Setting>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ManagementCommand {
    pub name: String,
    pub app: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ProjectCommands {
    pub project: String,
    pub commands: Vec<ManagementCommand>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Overview {
    pub project: String,
    pub django: String,
    pub python: String,
    // Settings module
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<String>,
    // Installed apps outside django.*
    pub apps: Vec<String>,
    pub models_per_app: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub urls: Option<usize>,
    // Commands not from Django itself
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unapplied_migrations: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_changes_without_migration: Option<BTreeMap<String, Vec<String>>>,
    // Introspection time
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    // Sections that failed
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[tool_router]
impl Django {
    #[tool(
        description = "Django projects (dirs with manage.py). The first call per project runs \
                       django.setup in its own interpreter (seconds); results are cached until a \
                       .py changes. 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn projects(
        &self,
        Parameters(args): Parameters<ProjectsArgs>,
    ) -> Result<Json<Page<ProjectInfo>>, String> {
        self.list_projects(args).await.map(Json)
    }

    #[tool(
        description = "Models from the app registry, grouped by project. 100/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn models(
        &self,
        Parameters(args): Parameters<ModelsArgs>,
    ) -> Result<Json<Page<ProjectModels>>, String> {
        self.list_models(args).await.map(Json)
    }

    #[tool(
        description = "Resolved URL patterns grouped by project; `match` tests pattern, name and \
                       view. 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn urls(
        &self,
        Parameters(args): Parameters<MatchArgs>,
    ) -> Result<Json<Page<ProjectUrls>>, String> {
        self.list_urls(args).await.map(Json)
    }

    #[tool(
        description = "Migration state per project: unapplied (reads the database), conflicts, \
                       leaves, and model changes with no migration yet.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn migrations(
        &self,
        Parameters(args): Parameters<TargetArgs>,
    ) -> Result<Json<Page<Migrations>>, String> {
        self.list_migrations(args).await.map(Json)
    }

    #[tool(
        description = "Effective settings grouped by project, secret-looking values masked. \
                       200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn settings(
        &self,
        Parameters(args): Parameters<SettingsArgs>,
    ) -> Result<Json<Page<ProjectSettings>>, String> {
        self.list_settings(args).await.map(Json)
    }

    #[tool(
        description = "Management commands not from Django itself, grouped by project; `match` \
                       tests name and app. 200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn commands(
        &self,
        Parameters(args): Parameters<MatchArgs>,
    ) -> Result<Json<Page<ProjectCommands>>, String> {
        self.list_commands(args).await.map(Json)
    }

    #[tool(
        description = "One summary per project: versions, settings module, apps, models per \
                       app, url/command counts, migration problems.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn overview(
        &self,
        Parameters(args): Parameters<TargetArgs>,
    ) -> Result<Json<Page<Overview>>, String> {
        self.list_overview(args).await.map(Json)
    }
}

impl Django {
    /// # Errors
    /// Invalid options.
    pub fn new(root: Root, options: &Options) -> Result<Self, String> {
        let config = Config::from_options(&root, options)?;
        Ok(Self {
            root,
            config,
            registries: tokio::sync::Mutex::new(HashMap::new()),
            script_dir: project::cache_dir(),
            script: OnceLock::new(),
        })
    }

    /// # Errors
    /// `root` is not a directory inside the project.
    pub async fn list_projects(&self, args: ProjectsArgs) -> Result<Page<ProjectInfo>, String> {
        let registry = self.registry(args.root.as_deref()).await?;
        let mut window = Window::new(args.page, 200);
        window.extend(registry.values().map(|p| ProjectInfo {
            name: p.name.clone(),
            path: self.root.display(&p.path),
            settings: p.settings.clone(),
            loaded: p.loaded(),
        }));
        Ok(window.finish())
    }

    /// # Errors
    /// See [`Django::each`].
    pub async fn list_models(&self, args: ModelsArgs) -> Result<Page<ProjectModels>, String> {
        let names = args.names.map(OneOrMany::into_vec).unwrap_or_default();
        let matchers = names
            .iter()
            .map(|n| NameMatcher::new(n))
            .collect::<Result<Vec<_>, _>>()?;
        let apps: BTreeSet<String> = args
            .app
            .map(OneOrMany::into_vec)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let detail = args.detail.unwrap_or(if names.is_empty() {
            Detail::Brief
        } else {
            Detail::Full
        });
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 100, |project, doc, warnings| {
            let models = doc.models.get("models")?;
            let missing: Vec<&str> = names
                .iter()
                .zip(&matchers)
                .filter(|(_, m)| !models.iter().any(|(label, model)| m.matches(label, model)))
                .map(|(n, _)| n.as_str())
                .collect();
            if !missing.is_empty() {
                warnings.push(format!("no model matches {}", missing.join(", ")));
            }
            Ok(models
                .iter()
                .filter(|(label, _)| apps.is_empty() || apps.contains(app_of(label)))
                .filter(|(label, model)| {
                    matchers.is_empty() || matchers.iter().any(|m| m.matches(label, model))
                })
                .map(|(label, model)| {
                    let mut model = match detail {
                        Detail::Brief => model.brief(),
                        Detail::Full => model.clone(),
                    };
                    model.label.clone_from(label);
                    model.location = model.location.map(|w| self.relocate(project, &w));
                    model
                })
                .collect())
        })?;
        Ok(group(page, |project, models| ProjectModels {
            project,
            models,
        }))
    }

    /// # Errors
    /// See [`Django::each`]; an invalid `match` regex.
    pub async fn list_urls(&self, args: MatchArgs) -> Result<Page<ProjectUrls>, String> {
        let rx = args.pattern.as_deref().map(regex).transpose()?;
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 200, |project, doc, warnings| {
            let mut urls = Vec::new();
            for raw in doc.urls.get("urls")? {
                if let Some(error) = &raw.error {
                    let conf = raw.urlconf.as_deref().unwrap_or("urlconf");
                    warnings.push(format!("{conf}: {error}"));
                    continue;
                }
                let url = Url {
                    pattern: raw.pattern.clone().unwrap_or_default(),
                    name: raw.name.clone(),
                    view: raw.view.clone().unwrap_or_default(),
                    location: raw.location.as_deref().map(|w| self.relocate(project, w)),
                    urlconf: raw.urlconf.clone(),
                    actions: raw.actions.clone(),
                };
                let hit = rx.as_ref().is_none_or(|rx| {
                    [Some(&url.pattern), url.name.as_ref(), Some(&url.view)]
                        .into_iter()
                        .flatten()
                        .any(|s| rx.is_match(s))
                });
                if hit {
                    urls.push(url);
                }
            }
            Ok(urls)
        })?;
        Ok(group(page, |project, urls| ProjectUrls { project, urls }))
    }

    /// # Errors
    /// See [`Django::each`].
    pub async fn list_migrations(&self, args: TargetArgs) -> Result<Page<Migrations>, String> {
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 0, |project, doc, _| {
            let mut m = doc.migrations.get("migrations")?.clone();
            m.project.clone_from(&project.name);
            Ok(vec![m])
        })?;
        Ok(ungroup(page))
    }

    /// # Errors
    /// See [`Django::each`]; an invalid glob.
    pub async fn list_settings(&self, args: SettingsArgs) -> Result<Page<ProjectSettings>, String> {
        let keys = args.keys.map(OneOrMany::into_vec).unwrap_or_default();
        let globs = keys
            .iter()
            .map(|k| glob::compile(k))
            .collect::<Result<Vec<_>, _>>()?;
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 200, |_, doc, _| {
            let settings = doc.settings.get("settings")?;
            Ok(settings
                .iter()
                .filter(|(name, _)| globs.is_empty() || globs.iter().any(|g| g.is_match(name)))
                .map(|(name, value)| Setting {
                    name: name.clone(),
                    value: (!globs.is_empty()).then(|| value.clone()),
                })
                .collect())
        })?;
        Ok(group(page, |project, settings| ProjectSettings {
            project,
            settings,
        }))
    }

    /// # Errors
    /// See [`Django::each`]; an invalid `match` regex.
    pub async fn list_commands(&self, args: MatchArgs) -> Result<Page<ProjectCommands>, String> {
        let rx = args.pattern.as_deref().map(regex).transpose()?;
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 200, |_, doc, _| {
            Ok(doc
                .commands
                .get("commands")?
                .iter()
                .filter(|(name, app)| {
                    rx.as_ref()
                        .is_none_or(|rx| rx.is_match(name) || rx.is_match(app))
                })
                .map(|(name, app)| ManagementCommand {
                    name: name.clone(),
                    app: app.clone(),
                })
                .collect())
        })?;
        Ok(group(page, |project, commands| ProjectCommands {
            project,
            commands,
        }))
    }

    /// # Errors
    /// See [`Django::each`].
    pub async fn list_overview(&self, args: TargetArgs) -> Result<Page<Overview>, String> {
        let loaded = self.each(&args.target).await?;
        let page = Self::gather(loaded, args.page, 0, |project, doc, _| {
            Ok(vec![overview(&project.name, doc)])
        })?;
        Ok(ungroup(page))
    }

    /// Builds one page from every project's result: items of the projects that loaded, and an
    /// error per project that did not (or per warning). Fails only when no project loaded.
    fn gather<T: Serialize>(
        loaded: Loaded,
        page: PageArgs,
        default_limit: usize,
        mut items: impl FnMut(&Project, &Doc, &mut Vec<String>) -> Result<Vec<T>, String>,
    ) -> Result<Page<(String, T)>, String> {
        let mut window = Window::new(page, default_limit);
        let mut failures = Vec::new();
        let count = loaded.len();
        for (project, doc) in loaded {
            let mut warnings = Vec::new();
            let result = doc.and_then(|doc| items(&project, &doc, &mut warnings));
            for w in warnings {
                window.error(format!("{}: {w}", project.name));
            }
            match result {
                Ok(list) => window.extend(list.into_iter().map(|t| (project.name.clone(), t))),
                Err(e) => {
                    let e = format!("{}: {e}", project.name);
                    window.error(e.clone());
                    failures.push(e);
                }
            }
        }
        if count > 0 && failures.len() == count {
            return Err(failures.join("\n"));
        }
        Ok(window.finish())
    }

    /// The selected projects with their introspection, at most [`PARALLEL`] running at once.
    ///
    /// # Errors
    /// No project found, `project` missing with several projects, or an unknown name.
    async fn each(&self, target: &Target) -> Result<Loaded, String> {
        let registry = self.registry(target.root.as_deref()).await?;
        let projects = pick(&registry, target.project.clone())?;
        let script = self.script()?;
        let skip = Arc::new(self.config.skip_dirs.clone());
        let tops: BTreeSet<PathBuf> = projects.iter().map(|p| p.top.clone()).collect();
        let mut walks = tokio::task::JoinSet::new();
        for top in tops {
            let skip = Arc::clone(&skip);
            walks.spawn_blocking(move || {
                let stamp = project::fingerprint(&top, &skip);
                (top, stamp)
            });
        }
        let trees: HashMap<PathBuf, project::Stamp> = walks.join_all().await.into_iter().collect();
        let refresh = target.refresh == Some(true);
        let gate = Arc::new(tokio::sync::Semaphore::new(PARALLEL));
        let uv_python = self.config.uv_python.clone();
        let secret_names = Arc::new(self.config.secret_names.clone());
        let mut jobs = tokio::task::JoinSet::new();
        for (i, project) in projects.into_iter().enumerate() {
            let stamp = project.stamp(trees.get(&project.top).copied().unwrap_or_default());
            let gate = Arc::clone(&gate);
            let script = script.clone();
            let uv_python = uv_python.clone();
            let secret_names = Arc::clone(&secret_names);
            jobs.spawn(async move {
                let _permit = gate.acquire().await.map_err(|e| e.to_string());
                let doc = project
                    .load(stamp, refresh, &script, uv_python.as_deref(), &secret_names)
                    .await;
                (i, project, doc)
            });
        }
        let mut done = jobs.join_all().await;
        done.sort_by_key(|(i, _, _)| *i);
        Ok(done.into_iter().map(|(_, p, d)| (p, d)).collect())
    }

    fn script(&self) -> Result<PathBuf, String> {
        self.script
            .get_or_init(|| {
                let dir = self
                    .script_dir
                    .as_deref()
                    .ok_or("no cache directory (HOME unset)")?;
                project::install_script(dir)
            })
            .clone()
    }

    /// Projects found under `root` (a directory inside the project), else the configured ones.
    async fn registry(&self, root: Option<&str>) -> Result<Registry, String> {
        let key = match root {
            None => None,
            Some(dir) => {
                let real = self.root.check_read(&self.root.resolve(Some(dir)))?;
                if !real.is_dir() {
                    return Err(format!("not a directory: {dir}"));
                }
                Some(real)
            }
        };
        let mut registries = self.registries.lock().await;
        if let Some(found) = registries.get(&key) {
            return Ok(Arc::clone(found));
        }
        let roots = match &key {
            Some(dir) => vec![dir.clone()],
            None if self.config.discover.is_empty() && self.config.projects.is_empty() => {
                vec![self.root.path().to_path_buf()]
            }
            None => self.config.discover.clone(),
        };
        let explicit: Vec<(String, Project)> = if key.is_none() {
            self.config
                .projects
                .iter()
                .map(|(name, spec)| {
                    let mut p = Project::new(name.clone(), spec.path.clone());
                    if spec.settings.is_some() {
                        p.settings.clone_from(&spec.settings);
                    }
                    p.python.clone_from(&spec.python);
                    (name.clone(), p)
                })
                .collect()
        } else {
            Vec::new()
        };
        let skip = self.config.skip_dirs.clone();
        let found = tokio::task::spawn_blocking(move || {
            let mut map: BTreeMap<String, Arc<Project>> = explicit
                .into_iter()
                .map(|(n, p)| (n, Arc::new(p)))
                .collect();
            for root in roots {
                project::discover(&root, &skip, &mut map);
            }
            map
        })
        .await
        .map_err(|e| format!("discovery failed: {e}"))?;
        let found = Arc::new(found);
        registries.insert(key, Arc::clone(&found));
        Ok(found)
    }

    /// A `file:line` the script reports relative to the project directory, made root-relative.
    fn relocate(&self, project: &Project, location: &str) -> String {
        let (file, line) = location.rsplit_once(':').unwrap_or((location, ""));
        let path = project::join_lexical(&project.path, file);
        let shown = self.root.display(&path);
        if line.is_empty() {
            shown
        } else {
            format!("{shown}:{line}")
        }
    }
}

impl Config {
    fn from_options(root: &Root, options: &Options) -> Result<Self, String> {
        let mut config = Self::default();
        for (key, value) in options {
            match key.as_str() {
                "uv_python" => {
                    config.uv_python = Some(
                        value
                            .as_str()
                            .ok_or("`uv_python` must be a string")?
                            .to_owned(),
                    );
                }
                "discover" => {
                    config.discover = strings(value, "discover")?
                        .iter()
                        .map(|d| inside(root, root.path(), d, true, "discover"))
                        .collect::<Result<_, _>>()?;
                }
                "secret_patterns" => {} // read below, with the defaults
                "skip_dirs" => {
                    config.skip_dirs = strings(value, "skip_dirs")?.into_iter().collect();
                }
                "projects" => {
                    let table = value
                        .as_table()
                        .ok_or("`projects` must be a table of `[projects.<name>]` tables")?;
                    for (name, spec) in table {
                        config
                            .projects
                            .push((name.clone(), ProjectSpec::parse(root, name, spec)?));
                    }
                }
                other => return Err(format!("[ext.django]: unknown option `{other}`")),
            }
        }
        let names = SecretNames::from_option(options.get("secret_patterns"))?;
        config.secret_names = serde_json::to_string(names.sources()).map_err(|e| e.to_string())?;
        Ok(config)
    }
}

impl ProjectSpec {
    fn parse(root: &Root, name: &str, spec: &toml::Value) -> Result<Self, String> {
        let table = spec
            .as_table()
            .ok_or_else(|| format!("`projects.{name}` must be a table"))?;
        let text = |key: &str| -> Result<Option<String>, String> {
            table
                .get(key)
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| format!("`projects.{name}.{key}` must be a string"))
                })
                .transpose()
        };
        let python = match table.get("python") {
            None => None,
            Some(toml::Value::String(s)) => Some(s.split_whitespace().map(str::to_owned).collect()),
            Some(v @ toml::Value::Array(_)) => Some(strings(v, "python")?),
            Some(_) => return Err(format!("`projects.{name}.python` must be a command")),
        }
        .filter(|cmd: &Vec<String>| !cmd.is_empty());
        if let Some(other) = table
            .keys()
            .find(|k| !matches!(k.as_str(), "path" | "settings" | "python"))
        {
            return Err(format!("`projects.{name}`: unknown option `{other}`"));
        }
        let what = format!("projects.{name}.path");
        let path = inside(
            root,
            root.path(),
            text("path")?.as_deref().unwrap_or("."),
            true,
            &what,
        )?;
        if let Some(program) = python
            .as_ref()
            .map(|cmd| &cmd[0])
            .filter(|p| p.contains('/'))
        {
            // As named: a venv's python is usually a symlink to an interpreter elsewhere.
            inside(
                root,
                &path,
                program,
                false,
                &format!("projects.{name}.python"),
            )?;
        }
        Ok(Self {
            path,
            settings: text("settings")?,
            python,
        })
    }
}

/// `base/rel` resolved lexically, refused unless inside the root (and, with `follow`, also once
/// symlinks are followed, when it exists).
fn inside(
    root: &Root,
    base: &Path,
    rel: &str,
    follow: bool,
    what: &str,
) -> Result<PathBuf, String> {
    let path = project::join_lexical(base, rel);
    let resolved = if follow {
        ot_core::sys::canonicalize(&path).unwrap_or_else(|_| path.clone())
    } else {
        path.clone()
    };
    if path.starts_with(root.path()) && resolved.starts_with(root.path()) {
        Ok(path)
    } else {
        Err(format!("`{what}` must be inside the project: {rel}"))
    }
}

fn strings(value: &toml::Value, key: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect())
        .ok_or_else(|| format!("`{key}` must be a list of strings"))
}

/// The projects named by `project` (`*` = all; optional when there is only one).
fn pick(registry: &Registry, project: Option<OneOrMany>) -> Result<Vec<Arc<Project>>, String> {
    let known = || registry.keys().cloned().collect::<Vec<_>>().join(", ");
    if registry.is_empty() {
        return Err("no Django projects found (no manage.py)".into());
    }
    let names = project.map(OneOrMany::into_vec).unwrap_or_default();
    if names.is_empty() {
        if registry.len() == 1 {
            return Ok(registry.values().cloned().collect());
        }
        return Err(format!("pass `project`: one of {} or '*'", known()));
    }
    if names == ["*"] {
        return Ok(registry.values().cloned().collect());
    }
    let missing: Vec<&str> = names
        .iter()
        .filter(|n| !registry.contains_key(*n))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "unknown project(s) {}; known: {}",
            missing.join(", "),
            known()
        ));
    }
    Ok(names.iter().map(|n| Arc::clone(&registry[n])).collect())
}

fn app_of(label: &str) -> &str {
    label.split_once('.').map_or(label, |(app, _)| app)
}

/// One `names` entry: a glob on label, model name or table; else the label, model name, table or
/// class (label and model name case-insensitively).
enum NameMatcher {
    Glob(Regex),
    Exact(String),
}

impl NameMatcher {
    fn new(pattern: &str) -> Result<Self, String> {
        Ok(if glob::is_glob(pattern) {
            Self::Glob(glob::compile(pattern)?)
        } else {
            Self::Exact(pattern.to_owned())
        })
    }

    fn matches(&self, label: &str, model: &Model) -> bool {
        let short = label.split_once('.').map_or(label, |(_, m)| m);
        match self {
            Self::Glob(rx) => rx.is_match(label) || rx.is_match(short) || rx.is_match(&model.table),
            Self::Exact(p) => {
                p == label
                    || p == short
                    || *p == model.table
                    || model.class.as_deref() == Some(p)
                    || p.eq_ignore_ascii_case(label)
                    || p.eq_ignore_ascii_case(short)
            }
        }
    }
}

fn overview(project: &str, doc: &Doc) -> Overview {
    let mut errors = Vec::new();
    let mut ok = |r: Result<usize, String>| r.map_err(|e| errors.push(e)).ok();
    let mut models_per_app = BTreeMap::new();
    if let Ok(models) = doc.models.get("models") {
        for label in models.keys() {
            *models_per_app.entry(app_of(label).to_owned()).or_insert(0) += 1;
        }
    }
    let urls = ok(doc
        .urls
        .get("urls")
        .map(|u| u.iter().filter(|u| u.error.is_none()).count()));
    let commands = ok(doc.commands.get("commands").map(BTreeMap::len));
    if let Err(e) = doc.models.get("models") {
        errors.push(e);
    }
    let migrations = doc
        .migrations
        .get("migrations")
        .map_err(|e| errors.push(e))
        .ok();
    Overview {
        project: project.to_owned(),
        django: doc.django.clone(),
        python: doc.python.clone(),
        settings: doc.settings_module.clone(),
        apps: doc
            .installed_apps
            .iter()
            .filter(|a| !a.starts_with("django."))
            .cloned()
            .collect(),
        models_per_app,
        urls,
        commands,
        unapplied_migrations: migrations.and_then(|m| m.unapplied.as_ref().map(Vec::len)),
        db_error: migrations.and_then(|m| m.db_error.clone()),
        model_changes_without_migration: migrations
            .and_then(|m| m.model_changes_without_migration.clone())
            .filter(|m| !m.is_empty()),
        seconds: doc.seconds,
        errors,
    }
}

fn regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))
}

/// Groups consecutive items of the same project; counts stay per item.
fn group<T, G>(page: Page<(String, T)>, make: impl Fn(String, Vec<T>) -> G) -> Page<G> {
    let mut groups: Vec<(String, Vec<T>)> = Vec::new();
    for (project, item) in page.items {
        match groups.last_mut() {
            Some((p, items)) if *p == project => items.push(item),
            _ => groups.push((project, vec![item])),
        }
    }
    Page {
        total: page.total,
        items: groups
            .into_iter()
            .map(|(p, items)| make(p, items))
            .collect(),
        next: page.next,
        errors: page.errors,
    }
}

/// Items that already carry their project.
fn ungroup<T>(page: Page<(String, T)>) -> Page<T> {
    Page {
        total: page.total,
        items: page.items.into_iter().map(|(_, t)| t).collect(),
        next: page.next,
        errors: page.errors,
    }
}

#[cfg(test)]
mod tests;

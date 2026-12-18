//! `vue` extension: the project's Vue component libraries, read so an agent uses them instead of
//! writing raw UI.
//!
//! - `components`: what each library has (name, ready import line, one-sentence summary, props,
//!   how often apps use it), ranked by a regex.
//! - `component`: one component's API (props with type/required/default/doc, emits, slots,
//!   `defineModel`s, `defineExpose`) and up to three real uses from the apps, chosen to show
//!   different props.
//! - `check`: raw elements, hex colors, Tailwind arbitrary values and visual inline styles in
//!   `.vue`/script files (see [`check`]).
//! - `where`: every use of a component in the apps.
//!
//! Read-only: files are read (never run), under the project root, minus the deny list. Parsing is
//! in-process (tree-sitter TypeScript for scripts, a tag scanner for templates) and cached in
//! memory by mtime ([`index`]). A use counts when an app file imports the component from its
//! library (`import { Button } from '<import>'`, `import Button from '<import>/Button/Button.vue'`
//! or a relative path to the file) and writes its tag (`<Button>` or `<button-x>` for `ButtonX`);
//! globally registered components are not counted.
//!
//! Options (`[ext.vue]`):
//!
//! ```toml
//! libraries = [
//!   # `import`: the dir's import path (a list: first shown, all recognized); `named = true` when
//!   # components are named exports of `import` (a barrel) rather than `<import>/<file>.vue`.
//!   { dir = "packages/ui/src/components", import = "@acme/ui/components", name = "ui" },
//! ]
//! apps = ["apps/*/src"]                       # where uses and examples are found (globs)
//! replace = { button = "Button", input = "TextInput" }   # `native` rule: raw element → component
//! check = ["native", "hex", "arbitrary", "inline-style"] # rules on (default: all)
//! ignore = ["**/__tests__/**", "**/*.test.ts"]           # never read (globs, root-relative)
//! ```

pub mod check;
pub mod index;
pub mod script;
pub mod sfc;
pub mod template;

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ot_core::config::Options;
use ot_core::{Extension, OneOrMany, Page, PageArgs, Root, Routed, Window};
use regex::{Regex, RegexBuilder};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use check::{Rule, Violation};
pub use index::{Index, Settings};
pub use script::{Emit, Prop, Slot};

/// Script and markup files `check` reads.
const CHECKED: &[&str] = &["vue", "ts", "tsx", "js", "jsx", "mjs"];
/// Examples per component.
const EXAMPLES: usize = 3;

/// Builds the extension from `[ext.vue]` options. Reads nothing until a call.
///
/// # Errors
/// Unknown or invalid options.
pub fn extension(root: Root, options: &Options) -> Result<Arc<dyn Extension>, String> {
    let vue = Vue::new(root, options)?;
    Ok(Arc::new(Routed::new(vue, Vue::tool_router())))
}

#[derive(Clone)]
pub struct Vue {
    index: Arc<Index>,
    rules: Vec<Rule>,
    replace: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ComponentsArgs {
    /// Regex (case-insensitive) on name, summary, props and path; ranks by where it matches
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    /// Library name
    pub library: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComponentArgs {
    /// Component names (or file paths)
    pub names: OneOrMany,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CheckArgs {
    /// Files or dirs (default: the configured apps)
    pub paths: Option<OneOrMany>,
    /// Rules to run (default: the configured ones)
    pub rules: Option<Vec<Rule>>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WhereArgs {
    /// Component name (or file path)
    pub component: String,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ComponentSummary {
    pub name: String,
    pub library: String,
    /// Ready to paste
    pub import: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub props: Vec<String>,
    /// Uses in the apps
    pub uses: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ComponentDetail {
    pub name: String,
    pub library: String,
    pub import: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Markdown files next to the component
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub docs: Vec<String>,
    pub props: Vec<Prop>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub emits: Vec<Emit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<Slot>,
    /// `defineModel`: `v-model` binds `modelValue`, `v-model:x` binds `x`
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<Prop>,
    /// `defineExpose` / `expose`
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<String>,
    /// Types or values not followed (imported from a package, computed), as written
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<String>,
    pub uses: usize,
    pub examples: Vec<Example>,
}

/// One use of a component: its opening tag.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Example {
    pub file: String,
    pub line: usize,
    pub text: String,
}

#[tool_router]
impl Vue {
    #[tool(
        description = "The project's UI components (use these instead of raw HTML/Tailwind): \
                       import line, summary, props, uses in apps. Ranked by `match`. 100/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn components(
        &self,
        Parameters(args): Parameters<ComponentsArgs>,
    ) -> Result<Json<Page<ComponentSummary>>, String> {
        let vue = self.clone();
        blocking(move || vue.list(&args)).await
    }

    #[tool(
        description = "Component API: props (type, required, default, doc), emits, slots, models, \
                       expose, doc, and up to 3 real uses from the apps.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn component(
        &self,
        Parameters(args): Parameters<ComponentArgs>,
    ) -> Result<Json<Page<ComponentDetail>>, String> {
        let vue = self.clone();
        blocking(move || vue.detail(args)).await
    }

    #[tool(
        description = "Raw UI in .vue/.ts files: native elements with a library component \
                       (`native`), hex colors, Tailwind arbitrary values, visual inline styles. \
                       200/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn check(
        &self,
        Parameters(args): Parameters<CheckArgs>,
    ) -> Result<Json<Page<Violation>>, String> {
        let vue = self.clone();
        blocking(move || vue.violations(args)).await
    }

    #[tool(
        name = "where",
        description = "Every use of a component in the apps (opening tag). 100/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn where_used(
        &self,
        Parameters(args): Parameters<WhereArgs>,
    ) -> Result<Json<Page<Example>>, String> {
        let vue = self.clone();
        blocking(move || vue.uses(&args)).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<Json<T>, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("vue task failed: {e}"))?
        .map(Json)
}

impl Vue {
    /// # Errors
    /// Unknown or invalid options.
    pub fn new(root: Root, options: &Options) -> Result<Self, String> {
        let settings: Settings = options
            .clone()
            .try_into()
            .map_err(|e| format!("[ext.vue]: {e}"))?;
        let rules = settings.check.clone().unwrap_or_else(|| Rule::ALL.to_vec());
        let replace = settings.replace.clone().unwrap_or_else(|| {
            ["button", "input", "select", "textarea"]
                .into_iter()
                .map(|t| (t.to_owned(), template::pascal(t)))
                .collect()
        });
        Ok(Self {
            index: Arc::new(Index::new(root, &settings)?),
            rules,
            replace,
        })
    }

    fn need_libraries(&self) -> Result<(), String> {
        if self.index.libraries.is_empty() {
            return Err(
                "no component library configured: set `libraries = [{ dir = \"…\", \
                        import = \"…\" }]` under [ext.vue] in .ot.toml"
                    .into(),
            );
        }
        Ok(())
    }

    fn display(&self, path: &Path) -> String {
        self.index.root.display(path)
    }

    /// # Errors
    /// No library configured; an invalid regex; an unknown library.
    pub fn list(&self, args: &ComponentsArgs) -> Result<Page<ComponentSummary>, String> {
        self.need_libraries()?;
        let rx = args.pattern.as_deref().map(regex).transpose()?;
        let library = match &args.library {
            Some(name) => Some(
                self.index
                    .libraries
                    .iter()
                    .position(|l| &l.name == name)
                    .ok_or_else(|| {
                        format!("no library `{name}`; see the `library` of a component")
                    })?,
            ),
            None => None,
        };
        let snap = self.index.snapshot();
        let mut ranked: Vec<(u32, usize)> = Vec::new();
        for (i, c) in snap.components.iter().enumerate() {
            if library.is_some_and(|l| l != c.library) {
                continue;
            }
            let api = &snap.apis[i];
            let score = match &rx {
                None => 1,
                Some(rx) => {
                    let mut s = 0;
                    if rx.find(&c.name).is_some_and(|m| m.len() == c.name.len()) {
                        s += 16;
                    } else if rx.is_match(&c.name) {
                        s += 8;
                    }
                    if api.summary.as_deref().is_some_and(|t| rx.is_match(t)) {
                        s += 4;
                    }
                    if api.prop_names().iter().any(|p| rx.is_match(p)) {
                        s += 2;
                    }
                    if rx.is_match(&c.lib_rel) {
                        s += 1;
                    }
                    s
                }
            };
            if score > 0 {
                ranked.push((score, i));
            }
        }
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(snap.uses[b.1].len().cmp(&snap.uses[a.1].len()))
                .then(snap.components[a.1].name.cmp(&snap.components[b.1].name))
        });
        let mut window = Window::new(args.page, 100);
        snap.errors.iter().for_each(|e| window.error(e.clone()));
        for (_, i) in ranked {
            let c = &snap.components[i];
            let api = &snap.apis[i];
            window.push(ComponentSummary {
                name: c.name.clone(),
                library: self.index.libraries[c.library].name.clone(),
                import: c.import.clone(),
                file: self.display(&c.file),
                summary: api.summary.clone(),
                props: api.prop_names(),
                uses: snap.uses[i].len(),
            });
        }
        Ok(window.finish())
    }

    /// Unknown names are reported in `errors`, with close names.
    ///
    /// # Errors
    /// No library configured; no name given.
    pub fn detail(&self, args: ComponentArgs) -> Result<Page<ComponentDetail>, String> {
        self.need_libraries()?;
        let names = args.names.into_vec();
        if names.iter().all(String::is_empty) {
            return Err("pass at least one component name; see components".into());
        }
        let snap = self.index.snapshot();
        let mut window = Window::new(PageArgs::default(), 0);
        for name in names.iter().filter(|n| !n.is_empty()) {
            let found = self.find(&snap, name);
            if found.is_empty() {
                window.error(not_found(&snap, name));
            }
            for i in found {
                window.push(self.describe(&snap, i));
            }
        }
        Ok(window.finish())
    }

    fn find(&self, snap: &index::Snapshot, name: &str) -> Vec<usize> {
        let want = template::pascal(name.trim().trim_start_matches('<').trim_end_matches('>'));
        snap.components
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.name.eq_ignore_ascii_case(&want)
                    || self.display(&c.file) == name
                    || c.lib_rel == name
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn describe(&self, snap: &index::Snapshot, i: usize) -> ComponentDetail {
        let c = &snap.components[i];
        let api = &snap.apis[i];
        let s = &api.script;
        ComponentDetail {
            name: c.name.clone(),
            library: self.index.libraries[c.library].name.clone(),
            import: c.import.clone(),
            file: self.display(&c.file),
            summary: api.summary.clone(),
            doc: api.doc.clone(),
            docs: api.docs.iter().map(|d| self.display(d)).collect(),
            props: s.props.clone(),
            emits: s.emits.clone(),
            slots: api.slots(),
            models: s.models.clone(),
            expose: s.expose.clone(),
            unresolved: s.unresolved.clone(),
            uses: snap.uses[i].len(),
            examples: examples(&snap.uses[i])
                .into_iter()
                .map(|u| self.example(u))
                .collect(),
        }
    }

    fn example(&self, u: &index::Use) -> Example {
        Example {
            file: self.display(&u.file),
            line: u.tag.line,
            text: u.tag.text.clone(),
        }
    }

    /// # Errors
    /// No library configured; an unknown component.
    pub fn uses(&self, args: &WhereArgs) -> Result<Page<Example>, String> {
        self.need_libraries()?;
        let snap = self.index.snapshot();
        let found = self.find(&snap, &args.component);
        if found.is_empty() {
            return Err(not_found(&snap, &args.component));
        }
        let mut window = Window::new(args.page, 100);
        for i in found {
            window.extend(snap.uses[i].iter().map(|u| self.example(u)));
        }
        Ok(window.finish())
    }

    /// # Errors
    /// A path outside the project or withheld by the deny list.
    pub fn violations(&self, args: CheckArgs) -> Result<Page<Violation>, String> {
        let mut errors = Vec::new();
        let dirs = match args.paths.map(OneOrMany::into_vec) {
            Some(paths) if !paths.is_empty() => {
                let mut dirs = Vec::new();
                for p in paths {
                    let full = self.index.root.resolve(Some(&p));
                    self.index.root.check_read(&full)?;
                    dirs.push(full);
                }
                dirs
            }
            _ => {
                let dirs = self.index.app_dirs(&mut errors);
                if dirs.is_empty() {
                    return Err("pass `paths`, or set `apps` under [ext.vue] in .ot.toml".into());
                }
                dirs
            }
        };
        let rules = args.rules.unwrap_or_else(|| self.rules.clone());
        let replace = self.suggestions(&mut errors);
        let checker = check::Checker {
            rules: &rules,
            replace: &replace,
        };
        let mut files = Vec::new();
        for dir in &dirs {
            files.extend(self.index.files(dir, CHECKED, &mut errors));
        }
        files.sort();
        files.dedup();
        let found: Vec<Vec<check::Found>> = {
            use rayon::prelude::*;
            files
                .par_iter()
                .map(|f| {
                    let ext = f.extension().and_then(|e| e.to_str()).unwrap_or("");
                    std::fs::read_to_string(f)
                        .map_or_else(|_| Vec::new(), |t| checker.check(&t, ext))
                })
                .collect()
        };
        let mut window = Window::new(args.page, 200);
        for e in &errors {
            window.error(e.clone());
        }
        for (file, found) in files.iter().zip(found) {
            let shown = self.display(file);
            window.extend(found.into_iter().map(|f| Violation {
                file: shown.clone(),
                line: f.line,
                rule: f.rule,
                text: f.text,
                suggest: f.suggest,
            }));
        }
        Ok(window.finish())
    }

    /// `replace` with each component's import line when a library has it.
    fn suggestions(&self, errors: &mut Vec<String>) -> Vec<(String, String)> {
        let components = if self.index.libraries.is_empty() {
            Vec::new()
        } else {
            self.index.components(errors)
        };
        self.replace
            .iter()
            .map(|(raw, name)| {
                let hint = components
                    .iter()
                    .filter(|c| &c.name == name)
                    .min_by_key(|c| c.lib_rel.len())
                    .map_or_else(
                        || format!("{name} (no such component in the libraries)"),
                        |c| format!("{name}: {}", c.import),
                    );
                (raw.clone(), hint)
            })
            .collect()
    }
}

fn regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))
}

fn not_found(snap: &index::Snapshot, name: &str) -> String {
    let lower = name.to_lowercase();
    let mut close: Vec<&str> = snap
        .components
        .iter()
        .map(|c| c.name.as_str())
        .filter(|n| {
            let n = n.to_lowercase();
            n.contains(&lower) || lower.contains(&n)
        })
        .collect();
    close.sort_unstable();
    close.dedup();
    close.truncate(8);
    if close.is_empty() {
        format!("no component `{name}`; see components")
    } else {
        format!("no component `{name}`; close: {}", close.join(", "))
    }
}

/// Up to [`EXAMPLES`] uses, each chosen to add the most props not shown yet (ties: other files
/// first, then earlier uses).
fn examples(uses: &[index::Use]) -> Vec<&index::Use> {
    let mut picked: Vec<&index::Use> = Vec::new();
    let mut shown: Vec<&str> = Vec::new();
    while picked.len() < EXAMPLES {
        let best = uses
            .iter()
            .filter(|u| !picked.iter().any(|p| std::ptr::eq(*p, *u)))
            .min_by_key(|u| {
                let new = u
                    .tag
                    .attrs
                    .iter()
                    .filter(|a| !shown.contains(&a.as_str()))
                    .count();
                let other_file = !picked.iter().any(|p| p.file == u.file);
                (Reverse(new), Reverse(other_file), u.tag.attrs.len())
            });
        let Some(best) = best else { break };
        shown.extend(best.tag.attrs.iter().map(String::as_str));
        picked.push(best);
    }
    picked
}

#[cfg(test)]
mod tests;

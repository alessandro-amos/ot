//! What the project has: library components (with their parsed API) and where apps use them.
//!
//! Files are listed on every call (the walk honors `.gitignore`, skips hidden directories, the
//! `ignore` globs and the deny list) and parsed only when new or changed: each parse is kept in
//! memory with the file's mtime and size, and those of the files it read along the way (a relative
//! import, a README).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use ot_core::Root;
use rayon::prelude::*;
use serde::Deserialize;

use crate::script::{self, Prop, ScriptApi, Slot, Source};
use crate::sfc::{self, BlockKind, Lines, clip};
use crate::template;

/// Longest summary kept.
const SUMMARY_MAX: usize = 200;
/// Longest component doc kept.
const DOC_MAX: usize = 1500;
/// Longest opening tag shown in an example.
pub const TAG_MAX: usize = 200;

/// `[ext.vue]` options.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub libraries: Vec<LibraryConf>,
    #[serde(default)]
    pub apps: Vec<String>,
    /// Raw element → component name.
    pub replace: Option<std::collections::BTreeMap<String, String>>,
    pub check: Option<Vec<crate::check::Rule>>,
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryConf {
    pub dir: String,
    /// Import path of `dir` (or several: the first one is shown, every one is recognized).
    pub import: Imports,
    pub name: Option<String>,
    /// Components are named exports of `import` (`import { Button } from '…'`) rather than
    /// default exports of `<import>/<path>.vue`.
    #[serde(default)]
    pub named: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Imports {
    One(String),
    Many(Vec<String>),
}

impl Imports {
    fn list(&self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s.trim_end_matches('/').to_owned()],
            Self::Many(v) => v
                .iter()
                .map(|s| s.trim_end_matches('/').to_owned())
                .collect(),
        }
    }
}

/// A library, resolved.
#[derive(Debug)]
pub struct Library {
    pub name: String,
    pub dir: PathBuf,
    pub imports: Vec<String>,
    pub named: bool,
}

/// One component file of a library (no parsing needed).
#[derive(Debug, Clone)]
pub struct Component {
    pub name: String,
    pub library: usize,
    pub file: PathBuf,
    /// Path inside the library dir, `/`-separated (`Button/Button.vue`).
    pub lib_rel: String,
    pub import: String,
}

/// A parsed component.
#[derive(Debug, Default)]
pub struct Api {
    pub script: ScriptApi,
    /// `<slot>`s of the template.
    pub template_slots: Vec<Slot>,
    pub summary: Option<String>,
    pub doc: Option<String>,
    /// Markdown files next to the component that document it.
    pub docs: Vec<PathBuf>,
}

impl Api {
    /// Slots from `defineSlots`/`SlotsType`, then template `<slot>`s not already listed.
    #[must_use]
    pub fn slots(&self) -> Vec<Slot> {
        let mut out = self.script.slots.clone();
        for s in &self.template_slots {
            if !out.iter().any(|o| o.name == s.name) {
                out.push(s.clone());
            }
        }
        out
    }

    /// Props, then `defineModel`s as `modelValue` / `<name>` props.
    #[must_use]
    pub fn prop_names(&self) -> Vec<String> {
        self.script
            .props
            .iter()
            .chain(&self.script.models)
            .map(|p| p.name.clone())
            .collect()
    }
}

/// One import binding of an app file.
#[derive(Debug, Clone)]
struct Import {
    local: String,
    source: String,
    /// `default` for a default import.
    imported: String,
}

/// One component-looking tag of an app file.
#[derive(Debug, Clone)]
pub struct TagUse {
    /// `PascalCase` name.
    pub name: String,
    pub line: usize,
    pub text: String,
    pub attrs: Vec<String>,
}

#[derive(Debug, Default)]
struct AppFile {
    imports: Vec<Import>,
    tags: Vec<TagUse>,
}

/// A use of a library component in an app.
#[derive(Debug, Clone)]
pub struct Use {
    pub file: Arc<PathBuf>,
    pub tag: TagUse,
}

type Stamp = (u128, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

struct Entry<T> {
    stamps: Vec<(PathBuf, Option<Stamp>)>,
    value: Arc<T>,
}

impl<T> Entry<T> {
    fn fresh(&self) -> bool {
        self.stamps.iter().all(|(p, s)| stamp(p) == *s)
    }
}

#[derive(Default)]
struct Cache {
    apis: HashMap<PathBuf, Entry<Api>>,
    apps: HashMap<PathBuf, Entry<AppFile>>,
}

/// Libraries, apps and the parse cache.
pub struct Index {
    pub root: Root,
    pub libraries: Vec<Library>,
    apps: Vec<String>,
    ignore: GlobSet,
    cache: Mutex<Cache>,
}

/// Every component with its API, and every use found in the apps.
pub struct Snapshot {
    pub components: Vec<Component>,
    pub apis: Vec<Arc<Api>>,
    /// Uses per component, in file and line order.
    pub uses: Vec<Vec<Use>>,
    pub errors: Vec<String>,
}

impl Index {
    /// # Errors
    /// A library without `dir`/`import`, a bad glob.
    pub fn new(root: Root, settings: &Settings) -> Result<Self, String> {
        let mut libraries = Vec::new();
        for (i, lib) in settings.libraries.iter().enumerate() {
            let imports = lib.import.list();
            if imports.is_empty() || imports.iter().any(String::is_empty) {
                return Err(format!("[ext.vue] libraries[{i}]: `import` is empty"));
            }
            if !inside_root(&lib.dir) {
                return Err(format!(
                    "[ext.vue] libraries[{i}]: `dir` `{}` must be a relative path inside the project",
                    lib.dir
                ));
            }
            let name = lib.name.clone().unwrap_or_else(|| {
                Path::new(&lib.dir)
                    .file_name()
                    .map_or_else(|| lib.dir.clone(), |n| n.to_string_lossy().into_owned())
            });
            libraries.push(Library {
                name,
                dir: root.path().join(&lib.dir),
                imports,
                named: lib.named,
            });
        }
        for (i, pattern) in settings.apps.iter().enumerate() {
            if !inside_root(pattern) {
                return Err(format!(
                    "[ext.vue] apps[{i}]: `{pattern}` must be a relative path inside the project"
                ));
            }
        }
        let mut ignore = GlobSetBuilder::new();
        for g in &settings.ignore {
            ignore.add(glob(g)?);
        }
        Ok(Self {
            root,
            libraries,
            apps: settings.apps.clone(),
            ignore: ignore.build().map_err(|e| e.to_string())?,
            cache: Mutex::default(),
        })
    }

    /// Whether a root-relative path is excluded by `ignore`.
    #[must_use]
    pub fn ignored(&self, path: &Path) -> bool {
        let rel = path.strip_prefix(self.root.path()).unwrap_or(path);
        self.ignore.is_match(rel)
    }

    /// Readable files under `dir` with one of `exts`, sorted, `ignore` and the deny list applied.
    pub fn files(&self, dir: &Path, exts: &[&str], errors: &mut Vec<String>) -> Vec<PathBuf> {
        if !dir.exists() {
            errors.push(format!("no such path: {}", self.root.display(dir)));
            return Vec::new();
        }
        if !dir.is_dir() {
            return self
                .keep(dir, exts)
                .then(|| dir.to_path_buf())
                .into_iter()
                .collect();
        }
        let mut out = Vec::new();
        for entry in WalkBuilder::new(dir)
            .sort_by_file_path(Ord::cmp)
            .filter_entry(|e| e.file_name() != "node_modules" && e.file_name() != ".git")
            .build()
        {
            match entry {
                Ok(e) if e.file_type().is_some_and(|t| t.is_file()) => {
                    let p = e.into_path();
                    if self.keep(&p, exts) {
                        out.push(p);
                    }
                }
                Ok(_) => {}
                Err(e) => errors.push(e.to_string()),
            }
        }
        out
    }

    fn keep(&self, p: &Path, exts: &[&str]) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.contains(&e))
            && !self.ignored(p)
            && self.root.may_read(p)
    }

    /// App directories: `apps` globs expanded (directories only), sorted.
    pub fn app_dirs(&self, errors: &mut Vec<String>) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for pattern in &self.apps {
            match self.expand(pattern) {
                Ok(dirs) if dirs.is_empty() => {
                    errors.push(format!("apps: nothing matches `{pattern}`"));
                }
                Ok(dirs) => out.extend(dirs),
                Err(e) => errors.push(e),
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn expand(&self, pattern: &str) -> Result<Vec<PathBuf>, String> {
        // `\` separates like `/` (a config written on Windows); it is not a glob escape here.
        let pattern = pattern.replace('\\', "/");
        let pattern = pattern.trim_end_matches('/');
        if !is_glob(pattern) {
            let p = self.root.path().join(pattern);
            return Ok(if p.is_dir() { vec![p] } else { Vec::new() });
        }
        // Walk from the literal prefix, as deep as the pattern reaches.
        let parts: Vec<&str> = pattern.split('/').collect();
        let literal = parts
            .iter()
            .take_while(|p| !p.contains(['*', '?', '[', '{']))
            .count();
        let base = self.root.path().join(parts[..literal].join("/"));
        let depth = (!pattern.contains("**")).then_some(parts.len() - literal);
        let matcher = glob(pattern)?.compile_matcher();
        let mut out = Vec::new();
        for entry in WalkBuilder::new(&base)
            .max_depth(depth)
            .filter_entry(|e| {
                e.file_type().is_some_and(|t| t.is_dir()) && e.file_name() != "node_modules"
            })
            .build()
            .flatten()
        {
            let rel = entry
                .path()
                .strip_prefix(self.root.path())
                .unwrap_or(entry.path());
            if matcher.is_match(rel) {
                out.push(entry.into_path());
            }
        }
        Ok(out)
    }

    /// Every library component (files listed, nothing parsed).
    pub fn components(&self, errors: &mut Vec<String>) -> Vec<Component> {
        let mut out = Vec::new();
        for (i, lib) in self.libraries.iter().enumerate() {
            for file in self.files(&lib.dir, &["vue"], errors) {
                let lib_rel = file
                    .strip_prefix(&lib.dir)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                let name = component_name(&file);
                let import = if lib.named {
                    format!("import {{ {name} }} from '{}'", lib.imports[0])
                } else {
                    format!("import {name} from '{}/{lib_rel}'", lib.imports[0])
                };
                out.push(Component {
                    name,
                    library: i,
                    file,
                    lib_rel,
                    import,
                });
            }
        }
        out
    }

    /// Components with their parsed API (changed files reparsed in parallel).
    pub fn apis(&self, components: &[Component]) -> Vec<Arc<Api>> {
        let cached: Vec<Option<Arc<Api>>> = {
            let cache = self.lock();
            components
                .iter()
                .map(|c| {
                    cache
                        .apis
                        .get(&c.file)
                        .filter(|e| e.fresh())
                        .map(|e| Arc::clone(&e.value))
                })
                .collect()
        };
        let fresh: Vec<(usize, Entry<Api>)> = components
            .par_iter()
            .enumerate()
            .filter(|(i, _)| cached[*i].is_none())
            .map(|(i, c)| (i, self.parse_component(&c.file)))
            .collect();
        let mut out = cached;
        let mut cache = self.lock();
        for (i, entry) in fresh {
            out[i] = Some(Arc::clone(&entry.value));
            cache.apis.insert(components[i].file.clone(), entry);
        }
        out.into_iter().map(Option::unwrap_or_default).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, path: &Path) -> Option<String> {
        self.root.check_read(path).ok()?;
        std::fs::read_to_string(path).ok()
    }

    fn parse_component(&self, file: &Path) -> Entry<Api> {
        let mut stamps = vec![(file.to_path_buf(), stamp(file))];
        let text = self.read(file).unwrap_or_default();
        let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
        let blocks = sfc::blocks(&text);
        let sources: Vec<Source> = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Script)
            .map(|b| Source {
                text: b.content.to_owned(),
                tsx: matches!(b.lang(), "tsx" | "jsx"),
            })
            .collect();
        let read = |p: &Path| self.read(p);
        let script = script::analyze(&sources, &dir, &read);
        for dep in &script.deps {
            stamps.push((dep.clone(), stamp(dep)));
        }
        let template_slots = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Template)
            .map(|b| template_slots(&sfc::strip_html_comments(b.content)))
            .unwrap_or_default();

        // Doc: an HTML comment above the blocks, else the script's doc comment.
        let head = blocks.first().map_or(text.as_str(), |b| &text[..b.start]);
        let html_doc = head
            .find("<!--")
            .and_then(|s| head[s..].find("-->").map(|e| &head[s..s + e + 3]))
            .map(script::clean_comment)
            .filter(|d| !d.is_empty());
        let doc = html_doc.or_else(|| script.doc.clone());

        // Markdown next to it: `<Name>.md`, `<Name>.api.md`, then the folder's README.
        let name = component_name(file);
        let mut docs = Vec::new();
        let mut md_summary = None;
        let candidates = [
            dir.join(format!("{name}.md")),
            dir.join(format!("{name}.api.md")),
            dir.join("README.md"),
        ];
        for md in candidates {
            stamps.push((md.clone(), stamp(&md)));
            if md.is_file() && self.root.may_read(&md) {
                if md_summary.is_none() {
                    md_summary = self
                        .read(&md)
                        .and_then(|t| script::first_sentence(&t, SUMMARY_MAX));
                }
                docs.push(md);
            }
        }
        let summary = doc
            .as_deref()
            .and_then(|d| script::first_sentence(d, SUMMARY_MAX))
            .or(md_summary);
        Entry {
            stamps,
            value: Arc::new(Api {
                script,
                template_slots,
                summary,
                doc: doc.map(|d| clip_keep_lines(&d, DOC_MAX)),
                docs,
            }),
        }
    }

    /// Components, APIs and every use in the apps.
    pub fn snapshot(&self) -> Snapshot {
        let mut errors = Vec::new();
        let components = self.components(&mut errors);
        let apis = self.apis(&components);
        let mut files = Vec::new();
        for dir in self.app_dirs(&mut errors) {
            files.extend(self.files(&dir, &["vue"], &mut errors));
        }
        files.sort();
        files.dedup();
        let parsed = self.app_files(&files);
        let resolver = Resolver::new(&self.libraries, &components);
        let mut uses: Vec<Vec<Use>> = vec![Vec::new(); components.len()];
        for (file, app) in files.into_iter().zip(parsed) {
            let file = Arc::new(file);
            let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
            let mut bound: HashMap<String, usize> = HashMap::new();
            for imp in &app.imports {
                if let Some(c) = resolver.resolve(imp, &dir) {
                    // Tags are kept in PascalCase: `<my-btn>` is `import myBtn`.
                    bound.insert(template::pascal(&imp.local), c);
                }
            }
            if bound.is_empty() {
                continue;
            }
            for tag in &app.tags {
                if let Some(&c) = bound.get(tag.name.as_str()) {
                    uses[c].push(Use {
                        file: Arc::clone(&file),
                        tag: tag.clone(),
                    });
                }
            }
        }
        Snapshot {
            components,
            apis,
            uses,
            errors,
        }
    }

    fn app_files(&self, files: &[PathBuf]) -> Vec<Arc<AppFile>> {
        let cached: Vec<Option<Arc<AppFile>>> = {
            let cache = self.lock();
            files
                .iter()
                .map(|f| {
                    cache
                        .apps
                        .get(f)
                        .filter(|e| e.fresh())
                        .map(|e| Arc::clone(&e.value))
                })
                .collect()
        };
        let fresh: Vec<(usize, Entry<AppFile>)> = files
            .par_iter()
            .enumerate()
            .filter(|(i, _)| cached[*i].is_none())
            .map(|(i, f)| {
                let s = stamp(f);
                let text = self.read(f).unwrap_or_default();
                (
                    i,
                    Entry {
                        stamps: vec![(f.clone(), s)],
                        value: Arc::new(parse_app(&text)),
                    },
                )
            })
            .collect();
        let mut out = cached;
        let mut cache = self.lock();
        for (i, entry) in fresh {
            out[i] = Some(Arc::clone(&entry.value));
            cache.apps.insert(files[i].clone(), entry);
        }
        out.into_iter().map(Option::unwrap_or_default).collect()
    }
}

fn is_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', '{'])
}

/// Whether a configured path (or glob) stays inside the root: relative, and no `..` that climbs
/// above it. A glob may not use `..` at all: how far a wildcard goes down (`**` may be zero
/// levels) is unknown, so a later `..` could climb out.
fn inside_root(path: &str) -> bool {
    if path.starts_with(['/', '\\', '~']) || Path::new(path).is_absolute() || path.contains(':') {
        return false;
    }
    if is_glob(path) && path.split(['/', '\\']).any(|p| p == "..") {
        return false;
    }
    let mut depth = 0usize;
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => depth += 1,
        }
    }
    true
}

fn glob(pattern: &str) -> Result<Glob, String> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| format!("glob `{pattern}`: {e}"))
}

/// `Button.vue` → `Button`; `button-group/index.vue` → `ButtonGroup`.
fn component_name(file: &Path) -> String {
    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = if stem == "index" {
        file.parent()
            .and_then(Path::file_name)
            .map_or(stem, |n| n.to_string_lossy().into_owned())
    } else {
        stem
    };
    template::pascal(&stem)
}

fn clip_keep_lines(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// `<slot>` and `<slot name="x" :item="item">` of a template.
fn template_slots(template: &str) -> Vec<Slot> {
    let mut out: Vec<Slot> = Vec::new();
    for tag in template::tags(template) {
        if tag.name != "slot" {
            continue;
        }
        let mut name = "default".to_owned();
        let mut props = Vec::new();
        for a in &tag.attrs {
            match a.name {
                "name" => a.value.unwrap_or("default").clone_into(&mut name),
                ":name" | "v-bind:name" => name = format!("[{}]", a.value.unwrap_or("")),
                n if n.starts_with(':') || n.starts_with("v-bind") => props.push(a.key()),
                _ => {}
            }
        }
        if out.iter().any(|s| s.name == name) {
            continue;
        }
        out.push(Slot {
            name,
            props: (!props.is_empty()).then(|| props.join(", ")),
            doc: None,
        });
    }
    out
}

fn parse_app(text: &str) -> AppFile {
    let blocks = sfc::blocks(text);
    let mut app = AppFile::default();
    for b in &blocks {
        match b.kind {
            BlockKind::Script => app
                .imports
                .extend(imports(&sfc::strip_js_comments(b.content, true))),
            BlockKind::Template => {
                let clean = sfc::strip_html_comments(b.content);
                let lines = Lines::new(text);
                for tag in template::tags(&clean) {
                    // Components only: PascalCase or kebab-case with a dash.
                    let first = tag.name.chars().next().unwrap_or('a');
                    if !(first.is_ascii_uppercase() || tag.name.contains('-')) {
                        continue;
                    }
                    let mut attrs: Vec<String> = Vec::new();
                    for a in &tag.attrs {
                        let k = a.key();
                        if !attrs.contains(&k) {
                            attrs.push(k);
                        }
                    }
                    app.tags.push(TagUse {
                        name: template::pascal(tag.name),
                        line: lines.line(b.start + tag.start),
                        text: clip(tag.raw, TAG_MAX),
                        attrs,
                    });
                }
            }
            BlockKind::Style => {}
        }
    }
    app
}

/// `import X, { A, B as C } from 'src'` bindings (type-only imports skipped).
fn imports(script: &str) -> Vec<Import> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(rel) = script[at..].find("import") {
        let start = at + rel;
        at = start + 6;
        let boundary = script[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '.'));
        if !boundary {
            continue;
        }
        let Some((from, after)) = find_from(&script[at..]).map(|(f, e)| (at + f, at + e)) else {
            continue;
        };
        let clause = &script[at..from];
        if clause.contains(';') || clause.contains("import") || clause.contains('(') {
            continue;
        }
        let rest = script[after..].trim_start();
        let Some(q) = rest.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
            continue;
        };
        let source = rest[1..].split(q).next().unwrap_or("").to_owned();
        let clause = clause.trim();
        if clause.starts_with("type ") {
            continue;
        }
        let (default, named) = match clause.find('{') {
            Some(b) => (
                clause[..b].trim().trim_end_matches(',').trim(),
                clause[b + 1..].split('}').next().unwrap_or(""),
            ),
            None => (clause, ""),
        };
        if !default.is_empty() && !default.starts_with('*') {
            out.push(Import {
                local: default.to_owned(),
                source: source.clone(),
                imported: "default".into(),
            });
        }
        for spec in named.split(',') {
            let spec = spec.trim();
            if spec.is_empty() || spec.starts_with("type ") {
                continue;
            }
            let words: Vec<&str> = spec.split_whitespace().collect();
            let (imported, local) = match words.as_slice() {
                [i, "as", l] => (*i, *l),
                _ => (spec, spec),
            };
            out.push(Import {
                local: local.to_owned(),
                source: source.clone(),
                imported: imported.to_owned(),
            });
        }
    }
    out
}

/// The first `from` keyword of an import clause: preceded by whitespace or `}`, followed by
/// whitespace or a quote (line breaks included). Returns its start and end.
fn find_from(s: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    while let Some(rel) = s[at..].find("from") {
        let start = at + rel;
        let end = start + 4;
        at = end;
        let before = s[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace() || c == '}');
        let after = s[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || matches!(c, '\'' | '"'));
        if before && after {
            return Some((start, end));
        }
    }
    None
}

/// Maps an import of an app file to the library component it binds.
struct Resolver<'a> {
    libraries: &'a [Library],
    by_file: HashMap<&'a Path, usize>,
    /// `(library, lib_rel without .vue)` → component.
    by_path: HashMap<(usize, String), usize>,
    /// `(library, name)` → components with that name.
    by_name: HashMap<(usize, &'a str), Vec<usize>>,
    lib_rel: Vec<&'a str>,
}

impl<'a> Resolver<'a> {
    fn new(libraries: &'a [Library], components: &'a [Component]) -> Self {
        let mut r = Self {
            libraries,
            by_file: HashMap::new(),
            by_path: HashMap::new(),
            by_name: HashMap::new(),
            lib_rel: components.iter().map(|c| c.lib_rel.as_str()).collect(),
        };
        for (i, c) in components.iter().enumerate() {
            r.by_file.insert(c.file.as_path(), i);
            let key = c.lib_rel.trim_end_matches(".vue").to_owned();
            r.by_path.insert((c.library, key), i);
            r.by_name
                .entry((c.library, c.name.as_str()))
                .or_default()
                .push(i);
        }
        r
    }

    fn resolve(&self, imp: &Import, dir: &Path) -> Option<usize> {
        if imp.source.starts_with('.') {
            let target = dir.join(&imp.source);
            let target = ot_core::sys::canonicalize(&target).ok()?;
            return self.by_file.get(target.as_path()).copied();
        }
        for (l, lib) in self.libraries.iter().enumerate() {
            for prefix in &lib.imports {
                let rest = if imp.source == *prefix {
                    ""
                } else if let Some(r) = imp
                    .source
                    .strip_prefix(prefix.as_str())
                    .and_then(|r| r.strip_prefix('/'))
                {
                    r
                } else {
                    continue;
                };
                let rest = rest.trim_end_matches(".vue");
                if imp.imported == "default" {
                    if let Some(&c) = self.by_path.get(&(l, rest.to_owned())) {
                        return Some(c);
                    }
                    continue;
                }
                // A named export from the library root or a folder's barrel (`index.ts`).
                let Some(candidates) = self.by_name.get(&(l, imp.imported.as_str())) else {
                    continue;
                };
                // Several files with that name: the one under the barrel's folder, else the
                // shallowest.
                let inside: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&c| {
                        rest.is_empty() || self.lib_rel[c].starts_with(&format!("{rest}/"))
                    })
                    .collect();
                if let Some(c) = inside
                    .into_iter()
                    .min_by_key(|&c| (self.lib_rel[c].matches('/').count(), self.lib_rel[c].len()))
                {
                    return Some(c);
                }
            }
        }
        None
    }
}

/// The props of `api` as written by the type or runtime declaration plus `defineModel`s.
#[must_use]
pub fn all_props(api: &Api) -> Vec<Prop> {
    let mut out = api.script.props.clone();
    for m in &api.script.models {
        if !out.iter().any(|p| p.name == m.name) {
            out.push(m.clone());
        }
    }
    out
}

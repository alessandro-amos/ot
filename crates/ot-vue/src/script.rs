//! A component's API read from its `<script>` blocks with tree-sitter (TypeScript grammar).
//!
//! Covers `<script setup>` macros (`defineProps` typed or runtime, `withDefaults`, `defineEmits`,
//! `defineModel`, `defineSlots`, `defineExpose`) and the Options API (`export default
//! defineComponent({props, emits, slots, expose})`). Types and values are followed through local
//! declarations (`interface Props extends Base`, `type Props = A & {…}`, `props: sharedProps`) and
//! one level of relative import (`import { buttonProps } from './types'`). Anything else (a type
//! from a package, `Omit<…>`, a call) is reported as written in `unresolved`, never an error.

use std::path::{Path, PathBuf};

use ast_grep_core::Node;
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc};
use ast_grep_language::SupportLang;
use schemars::JsonSchema;
use serde::Serialize;

use crate::sfc::clip;

type N<'r> = Node<'r, StrDoc<SupportLang>>;

/// How deep declarations and imports are followed.
const MAX_DEPTH: usize = 6;
/// Longest `type`/`default`/`payload` text kept.
const TEXT_MAX: usize = 160;

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Prop {
    pub name: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Emit {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Slot {
    pub name: String,
    /// Slot props: the type, or the names bound on `<slot>`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub props: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

/// What one component's scripts declare.
#[derive(Debug, Clone, Default)]
pub struct ScriptApi {
    pub props: Vec<Prop>,
    pub emits: Vec<Emit>,
    pub slots: Vec<Slot>,
    /// `defineModel`: `v-model` (`modelValue`) or `v-model:<name>`
    pub models: Vec<Prop>,
    pub expose: Vec<String>,
    pub unresolved: Vec<String>,
    /// The component's doc comment (cleaned), if any.
    pub doc: Option<String>,
    /// Relative-import files read to resolve the API (their changes invalidate the cache).
    pub deps: Vec<PathBuf>,
}

/// One script source to analyze.
pub struct Source {
    pub text: String,
    pub tsx: bool,
}

/// Reads the scripts of a component in `dir`. `read` returns a file's text when the read policy
/// allows it (used for relative imports).
pub fn analyze(
    sources: &[Source],
    dir: &Path,
    read: &dyn Fn(&Path) -> Option<String>,
) -> ScriptApi {
    let greps: Vec<_> = sources
        .iter()
        .map(|s| lang(s.tsx).ast_grep(&s.text))
        .collect();
    let roots: Vec<N<'_>> = greps.iter().map(ast_grep_core::AstGrep::root).collect();
    let mut cx = Cx {
        roots,
        dir: dir.to_path_buf(),
        read,
        depth: 0,
        deps: Vec::new(),
    };
    let mut api = ScriptApi::default();
    let roots = cx.roots.clone();
    for root in &roots {
        for node in root.dfs() {
            if node.kind() == "call_expression" {
                cx.macro_call(&node, &mut api);
            } else if node.kind() == "export_statement" && is_default_export(&node) {
                if api.doc.is_none() {
                    api.doc = doc_before(&node);
                }
                if let Some(obj) = options_object(&node) {
                    cx.options(&obj, &mut api);
                }
            }
        }
    }
    if api.doc.is_none() {
        api.doc = roots.iter().find_map(|r| top_comment(r));
    }
    dedup_by_name(&mut api.props, |p| &p.name);
    dedup_by_name(&mut api.emits, |e| &e.name);
    dedup_by_name(&mut api.slots, |s| &s.name);
    api.unresolved.dedup();
    api.deps = cx.deps;
    api
}

fn lang(tsx: bool) -> SupportLang {
    if tsx {
        SupportLang::Tsx
    } else {
        SupportLang::TypeScript
    }
}

fn dedup_by_name<T>(items: &mut Vec<T>, name: impl Fn(&T) -> &String) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|i| seen.insert(name(i).clone()));
}

struct Cx<'r, 'f> {
    roots: Vec<N<'r>>,
    dir: PathBuf,
    read: &'f dyn Fn(&Path) -> Option<String>,
    depth: usize,
    deps: Vec<PathBuf>,
}

enum Decl<'r> {
    /// An interface: its body and `extends` types.
    Interface(N<'r>),
    /// `type X = …`: the value.
    Type(N<'r>),
    /// `const x = …`: the value.
    Value(N<'r>),
}

impl<'r> Cx<'r, '_> {
    fn macro_call(&mut self, call: &N<'r>, api: &mut ScriptApi) {
        let Some(name) = call.field("function").filter(|f| f.kind() == "identifier") else {
            return;
        };
        let type_arg = call
            .field("type_arguments")
            .and_then(|t| t.named_children().find(|c| !is_comment(c)));
        let args: Vec<N<'r>> = call
            .field("arguments")
            .map(|a| a.named_children().filter(|c| !is_comment(c)).collect())
            .unwrap_or_default();
        match name.text().as_ref() {
            "defineProps" => {
                if let Some(t) = &type_arg {
                    self.props_from_type(t, &mut api.props, &mut api.unresolved);
                } else if let Some(v) = args.first() {
                    self.props_from_value(v, &mut api.props, &mut api.unresolved);
                }
            }
            "withDefaults" => {
                if let Some(defaults) = args.get(1).filter(|d| d.kind() == "object") {
                    // The walk meets this call before the `defineProps` inside it: read the props
                    // here with their defaults; the copy the walk adds next is dropped by name.
                    let pairs = object_pairs(defaults);
                    let mut nested = ScriptApi::default();
                    if let Some(inner) = args.first() {
                        self.macro_call(inner, &mut nested);
                    }
                    for (key, value, _) in pairs {
                        if let Some(p) = nested.props.iter_mut().find(|p| p.name == key) {
                            p.default = Some(default_text(&value));
                        }
                    }
                    api.props.extend(nested.props);
                    api.unresolved.extend(nested.unresolved);
                }
            }
            "defineEmits" => {
                if let Some(t) = &type_arg {
                    self.emits_from_type(t, &mut api.emits, &mut api.unresolved);
                } else if let Some(v) = args.first() {
                    self.emits_from_value(v, &mut api.emits, &mut api.unresolved);
                }
            }
            "defineModel" => {
                let mut model = Prop {
                    name: "modelValue".into(),
                    ty: type_arg.as_ref().map(|t| clip(&t.text(), TEXT_MAX)),
                    ..Prop::default()
                };
                for arg in &args {
                    match arg.kind().as_ref() {
                        "string" => model.name = unquote(&arg.text()),
                        "object" => {
                            for (key, value, _) in object_pairs(arg) {
                                match key.as_str() {
                                    "required" => model.required = value.text() == "true",
                                    "default" => model.default = Some(default_text(&value)),
                                    "type" if model.ty.is_none() => {
                                        model.ty = Some(runtime_type(&value));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                model.doc = statement_doc(call);
                api.models.push(model);
            }
            "defineSlots" => {
                if let Some(t) = &type_arg {
                    self.slots_from_type(t, &mut api.slots, &mut api.unresolved);
                }
            }
            "defineExpose" => {
                if let Some(obj) = args.first().filter(|a| a.kind() == "object") {
                    api.expose.extend(object_keys(obj));
                }
            }
            _ => {}
        }
    }

    fn options(&mut self, obj: &N<'r>, api: &mut ScriptApi) {
        for (key, value, _) in object_pairs(obj) {
            match key.as_str() {
                "props" => self.props_from_value(&value, &mut api.props, &mut api.unresolved),
                "emits" => self.emits_from_value(&value, &mut api.emits, &mut api.unresolved),
                "expose" if value.kind() == "array" => api.expose.extend(string_items(&value)),
                "slots" => {
                    // `slots: Object as SlotsType<{ … }>`
                    if let Some(t) = as_type(&value).and_then(|t| generic_arg(&t)) {
                        self.slots_from_type(&t, &mut api.slots, &mut api.unresolved);
                    }
                }
                _ => {}
            }
        }
    }

    // ---- props ----

    fn props_from_type(&mut self, ty: &N<'r>, out: &mut Vec<Prop>, unresolved: &mut Vec<String>) {
        match ty.kind().as_ref() {
            "object_type" | "interface_body" => {
                for m in ty.named_children() {
                    match m.kind().as_ref() {
                        "property_signature" | "method_signature" => out.push(signature_prop(&m)),
                        _ => {}
                    }
                }
            }
            "intersection_type" | "parenthesized_type" => {
                for part in ty.named_children() {
                    self.props_from_type(&part, out, unresolved);
                }
            }
            "type_identifier" => {
                let name = ty.text().into_owned();
                self.follow(&name, ty, out, unresolved);
            }
            _ => unresolved.push(format!("props: {}", clip(&ty.text(), TEXT_MAX))),
        }
    }

    fn props_from_decl(
        &mut self,
        decl: Decl<'r>,
        out: &mut Vec<Prop>,
        unresolved: &mut Vec<String>,
    ) {
        match decl {
            Decl::Interface(node) => {
                // Own members first, then the inherited ones.
                for part in body_of(&node) {
                    self.props_from_type(&part, out, unresolved);
                }
                for part in node.named_children() {
                    if matches!(
                        part.kind().as_ref(),
                        "extends_type_clause" | "extends_clause"
                    ) {
                        for base in part.named_children() {
                            self.props_from_type(&base, out, unresolved);
                        }
                    }
                }
            }
            Decl::Type(value) => self.props_from_type(&value, out, unresolved),
            Decl::Value(value) => self.props_from_value(&value, out, unresolved),
        }
    }

    fn props_from_value(&mut self, v: &N<'r>, out: &mut Vec<Prop>, unresolved: &mut Vec<String>) {
        match v.kind().as_ref() {
            "object" => {
                for child in v.named_children() {
                    match child.kind().as_ref() {
                        "pair" => {
                            let Some(key) = child.field("key") else {
                                continue;
                            };
                            let mut prop = Prop {
                                name: unquote(&key.text()),
                                doc: comment_before(&child),
                                ..Prop::default()
                            };
                            if let Some(value) = child.field("value") {
                                self.runtime_prop(&value, &mut prop, 0);
                            }
                            out.push(prop);
                        }
                        // `{ tone }`: the constant `tone` holds the definition.
                        "shorthand_property_identifier" => {
                            let mut prop = Prop {
                                name: child.text().into_owned(),
                                doc: comment_before(&child),
                                ..Prop::default()
                            };
                            if let Some(Decl::Value(def)) = self.local_decl(&prop.name) {
                                self.runtime_prop(&def, &mut prop, 1);
                            }
                            out.push(prop);
                        }
                        "spread_element" => {
                            if let Some(inner) = child.named_children().find(|c| !is_comment(c)) {
                                self.props_from_value(&inner, out, unresolved);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "array" => out.extend(string_items(v).into_iter().map(|name| Prop {
                name,
                ..Prop::default()
            })),
            "identifier" => {
                let name = v.text().into_owned();
                self.follow(&name, v, out, unresolved);
            }
            "as_expression" | "satisfies_expression" | "parenthesized_expression" => {
                if let Some(inner) = v.named_children().next() {
                    self.props_from_value(&inner, out, unresolved);
                }
            }
            _ => unresolved.push(format!("props: {}", clip(&v.text(), TEXT_MAX))),
        }
    }

    /// Fills a runtime prop from its definition: a constructor, a list of them, or `{type,
    /// required, default}`; a local constant (`icon: iconProp`) is followed.
    fn runtime_prop(&mut self, value: &N<'r>, prop: &mut Prop, hops: usize) {
        match value.kind().as_ref() {
            "object" => {
                for (key, v, _) in object_pairs(value) {
                    match key.as_str() {
                        "type" => prop.ty = Some(runtime_type(&v)),
                        "required" => prop.required = v.text() == "true",
                        "default" => prop.default = Some(default_text(&v)),
                        _ => {}
                    }
                }
            }
            "identifier" if !is_constructor(&value.text()) && hops < MAX_DEPTH => {
                let name = value.text().into_owned();
                if let Some(Decl::Value(v)) = self.local_decl(&name) {
                    self.runtime_prop(&v, prop, hops + 1);
                } else {
                    prop.ty = Some(name);
                }
            }
            _ => prop.ty = Some(runtime_type(value)),
        }
    }

    // ---- emits ----

    fn emits_from_type(&mut self, ty: &N<'r>, out: &mut Vec<Emit>, unresolved: &mut Vec<String>) {
        match ty.kind().as_ref() {
            "object_type" | "interface_body" => {
                for m in ty.named_children() {
                    match m.kind().as_ref() {
                        // `(e: 'change', value: string): void`
                        "call_signature" => {
                            let params: Vec<N<'r>> = m
                                .field("parameters")
                                .map(|p| p.named_children().filter(|c| !is_comment(c)).collect())
                                .unwrap_or_default();
                            let Some(first) = params.first() else {
                                continue;
                            };
                            let names = param_type(first)
                                .map(|t| string_literals(&t))
                                .unwrap_or_default();
                            let payload = (params.len() > 1).then(|| {
                                clip(
                                    &params[1..]
                                        .iter()
                                        .map(|p| p.text().into_owned())
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                    TEXT_MAX,
                                )
                            });
                            for name in names {
                                out.push(Emit {
                                    name,
                                    payload: payload.clone(),
                                    doc: comment_before(&m),
                                });
                            }
                        }
                        // `change: [value: string]`
                        "property_signature" => {
                            let Some(name) = m.field("name") else {
                                continue;
                            };
                            let payload = m
                                .field("type")
                                .map(|t| annotation(&t))
                                .filter(|t| !t.is_empty() && t != "[]");
                            out.push(Emit {
                                name: unquote(&name.text()),
                                payload: payload.map(|p| clip(&p, TEXT_MAX)),
                                doc: comment_before(&m),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "type_identifier" => {
                let name = ty.text().into_owned();
                self.follow(&name, ty, out, unresolved);
            }
            _ => unresolved.push(format!("emits: {}", clip(&ty.text(), TEXT_MAX))),
        }
    }

    fn emits_from_value(&mut self, v: &N<'r>, out: &mut Vec<Emit>, unresolved: &mut Vec<String>) {
        match v.kind().as_ref() {
            "array" => out.extend(string_items(v).into_iter().map(|name| Emit {
                name,
                payload: None,
                doc: None,
            })),
            "object" => {
                for (key, _, node) in object_pairs(v) {
                    out.push(Emit {
                        name: key,
                        payload: None,
                        doc: comment_before(&node),
                    });
                }
            }
            "identifier" => {
                let name = v.text().into_owned();
                self.follow(&name, v, out, unresolved);
            }
            "as_expression" | "satisfies_expression" => {
                if let Some(inner) = v.named_children().next() {
                    self.emits_from_value(&inner, out, unresolved);
                }
            }
            _ => unresolved.push(format!("emits: {}", clip(&v.text(), TEXT_MAX))),
        }
    }

    // ---- slots ----

    fn slots_from_type(&mut self, ty: &N<'r>, out: &mut Vec<Slot>, unresolved: &mut Vec<String>) {
        match ty.kind().as_ref() {
            "object_type" | "interface_body" => {
                for m in ty.named_children() {
                    let Some(name) = m.field("name") else {
                        continue;
                    };
                    let props = match m.kind().as_ref() {
                        "method_signature" => m
                            .field("parameters")
                            .and_then(|p| p.named_children().find(|c| !is_comment(c)))
                            .and_then(|p| param_type(&p)),
                        "property_signature" => m.field("type").and_then(|t| {
                            // `name: (props: {…}) => any`, `name: void`, `name: { … }`
                            let ty = t.named_children().next()?;
                            if ty.kind() == "function_type" {
                                ty.field("parameters")
                                    .and_then(|p| p.named_children().find(|c| !is_comment(c)))
                                    .and_then(|p| param_type(&p))
                            } else {
                                Some(ty)
                            }
                        }),
                        _ => continue,
                    };
                    let props = props
                        .map(|p| clip(&p.text(), TEXT_MAX))
                        .filter(|p| !matches!(p.as_str(), "void" | "any" | "never" | "{}"));
                    out.push(Slot {
                        name: unquote(&name.text()),
                        props,
                        doc: comment_before(&m),
                    });
                }
            }
            "type_identifier" => {
                let name = ty.text().into_owned();
                self.follow(&name, ty, out, unresolved);
            }
            _ => unresolved.push(format!("slots: {}", clip(&ty.text(), TEXT_MAX))),
        }
    }

    // ---- declarations and imports ----

    /// Resolves `name` in these scripts or one relative import away and reads the declaration as
    /// `T`; otherwise records it as unresolved.
    fn follow<T: Item>(
        &mut self,
        name: &str,
        at: &N<'r>,
        out: &mut Vec<T>,
        unresolved: &mut Vec<String>,
    ) {
        let what = if at.kind() == "identifier" {
            "value"
        } else {
            "type"
        };
        if self.depth >= MAX_DEPTH {
            unresolved.push(format!("{what} {name} (too deep)"));
            return;
        }
        if let Some(decl) = self.local_decl(name) {
            self.depth += 1;
            T::from_decl(self, decl, out, unresolved);
            self.depth -= 1;
            return;
        }
        let Some((source, imported)) = self.import_of(name) else {
            unresolved.push(format!("{what} {name}"));
            return;
        };
        let Some((path, text)) = self.load(&source) else {
            unresolved.push(format!("{what} {name} from '{source}'"));
            return;
        };
        self.deps.push(path.clone());
        let tsx = path.extension().is_some_and(|e| e == "tsx" || e == "jsx");
        let grep = lang(tsx).ast_grep(&text);
        let mut inner = Cx {
            roots: vec![grep.root()],
            dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            read: self.read,
            depth: self.depth + 1,
            deps: Vec::new(),
        };
        match inner.local_decl(&imported) {
            Some(decl) => T::from_decl(&mut inner, decl, out, unresolved),
            None => unresolved.push(format!("{what} {name} from '{source}'")),
        }
        self.deps.extend(inner.deps);
    }

    fn local_decl(&self, name: &str) -> Option<Decl<'r>> {
        for root in &self.roots {
            for stmt in root.named_children() {
                let stmt = if stmt.kind() == "export_statement" {
                    match stmt.field("declaration") {
                        Some(d) => d,
                        None => continue,
                    }
                } else {
                    stmt
                };
                match stmt.kind().as_ref() {
                    "interface_declaration" if field_text(&stmt, "name") == name => {
                        return Some(Decl::Interface(stmt));
                    }
                    "type_alias_declaration" if field_text(&stmt, "name") == name => {
                        return stmt.field("value").map(Decl::Type);
                    }
                    "lexical_declaration" | "variable_declaration" => {
                        for d in stmt.named_children() {
                            if d.kind() == "variable_declarator" && field_text(&d, "name") == name {
                                return d.field("value").map(Decl::Value);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// `(source, imported name)` of a local name bound by an import.
    fn import_of(&self, name: &str) -> Option<(String, String)> {
        for root in &self.roots {
            for stmt in root.named_children() {
                if stmt.kind() != "import_statement" {
                    continue;
                }
                let Some(source) = stmt.field("source") else {
                    continue;
                };
                for node in stmt.dfs() {
                    match node.kind().as_ref() {
                        "import_specifier" => {
                            let imported = field_text(&node, "name");
                            let local = node
                                .field("alias")
                                .map_or_else(|| imported.clone(), |a| a.text().into_owned());
                            if local == name {
                                return Some((unquote(&source.text()), imported));
                            }
                        }
                        "import_clause" => {
                            if let Some(id) =
                                node.named_children().find(|c| c.kind() == "identifier")
                                && id.text() == name
                            {
                                return Some((unquote(&source.text()), "default".into()));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    }

    /// A relative module's file and text: `./x` as `x.ts`, `x.tsx`, `x.js`, `x.d.ts` or
    /// `x/index.ts`. Package imports are not followed.
    fn load(&self, source: &str) -> Option<(PathBuf, String)> {
        if !source.starts_with('.')
            || Path::new(source)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("vue"))
        {
            return None;
        }
        let base = self.dir.join(source);
        let candidates = [
            base.clone(),
            base.with_extension("ts"),
            PathBuf::from(format!("{}.ts", base.display())),
            PathBuf::from(format!("{}.tsx", base.display())),
            PathBuf::from(format!("{}.js", base.display())),
            PathBuf::from(format!("{}.d.ts", base.display())),
            base.join("index.ts"),
            base.join("index.js"),
        ];
        candidates
            .into_iter()
            .filter(|p| p.is_file())
            .find_map(|p| (self.read)(&p).map(|t| (p, t)))
    }
}

/// An API item read from a declaration (an interface, a type alias or a constant).
trait Item: Sized {
    fn from_decl<'r>(
        cx: &mut Cx<'r, '_>,
        decl: Decl<'r>,
        out: &mut Vec<Self>,
        un: &mut Vec<String>,
    );
}

impl Item for Prop {
    fn from_decl<'r>(
        cx: &mut Cx<'r, '_>,
        decl: Decl<'r>,
        out: &mut Vec<Self>,
        un: &mut Vec<String>,
    ) {
        cx.props_from_decl(decl, out, un);
    }
}

impl Item for Emit {
    fn from_decl<'r>(
        cx: &mut Cx<'r, '_>,
        decl: Decl<'r>,
        out: &mut Vec<Self>,
        un: &mut Vec<String>,
    ) {
        match decl {
            Decl::Interface(node) => {
                for part in body_of(&node) {
                    cx.emits_from_type(&part, out, un);
                }
            }
            Decl::Type(v) => cx.emits_from_type(&v, out, un),
            Decl::Value(v) => cx.emits_from_value(&v, out, un),
        }
    }
}

impl Item for Slot {
    fn from_decl<'r>(
        cx: &mut Cx<'r, '_>,
        decl: Decl<'r>,
        out: &mut Vec<Self>,
        un: &mut Vec<String>,
    ) {
        match decl {
            Decl::Interface(node) => {
                for part in body_of(&node) {
                    cx.slots_from_type(&part, out, un);
                }
            }
            Decl::Type(v) => cx.slots_from_type(&v, out, un),
            Decl::Value(_) => {}
        }
    }
}

/// The body of an interface declaration.
fn body_of<'r>(interface: &N<'r>) -> Vec<N<'r>> {
    interface
        .named_children()
        .filter(|p| matches!(p.kind().as_ref(), "interface_body" | "object_type"))
        .collect()
}

// ---- node helpers ----

fn is_comment(n: &N<'_>) -> bool {
    n.kind() == "comment"
}

fn field_text(n: &N<'_>, field: &str) -> String {
    n.field(field)
        .map(|f| f.text().into_owned())
        .unwrap_or_default()
}

fn unquote(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '\'' || c == '"' || c == '`')
        .to_owned()
}

/// `: string` → `string`.
fn annotation(t: &N<'_>) -> String {
    t.text().trim_start_matches(':').trim().to_owned()
}

fn signature_prop(m: &N<'_>) -> Prop {
    let optional = m.children().any(|c| c.kind() == "?");
    let ty = if m.kind() == "method_signature" {
        Some(clip(&m.text(), TEXT_MAX))
    } else {
        m.field("type").map(|t| clip(&annotation(&t), TEXT_MAX))
    };
    Prop {
        name: unquote(&field_text(m, "name")),
        ty,
        required: !optional,
        default: None,
        doc: comment_before(m),
    }
}

/// The type of a parameter (`e: 'change'` → `'change'`).
fn param_type<'r>(p: &N<'r>) -> Option<N<'r>> {
    p.field("type").and_then(|t| t.named_children().next())
}

/// String literals in a type (`'a' | 'b'` → `[a, b]`).
fn string_literals(t: &N<'_>) -> Vec<String> {
    t.dfs()
        .filter(|n| n.kind() == "string")
        .map(|n| unquote(&n.text()))
        .collect()
}

fn string_items(array: &N<'_>) -> Vec<String> {
    array
        .named_children()
        .filter(|c| c.kind() == "string")
        .map(|c| unquote(&c.text()))
        .collect()
}

/// `(key, value, pair node)` of each `key: value` in an object literal; methods and shorthands
/// count with themselves as the value.
fn object_pairs<'r>(obj: &N<'r>) -> Vec<(String, N<'r>, N<'r>)> {
    obj.named_children()
        .filter_map(|c| match c.kind().as_ref() {
            "pair" => {
                let key = c.field("key")?;
                Some((unquote(&key.text()), c.field("value")?, c.clone()))
            }
            "method_definition" => Some((field_text(&c, "name"), c.clone(), c.clone())),
            "shorthand_property_identifier" => Some((c.text().into_owned(), c.clone(), c.clone())),
            _ => None,
        })
        .collect()
}

fn object_keys(obj: &N<'_>) -> Vec<String> {
    object_pairs(obj).into_iter().map(|(k, _, _)| k).collect()
}

fn is_constructor(name: &str) -> bool {
    matches!(
        name,
        "String" | "Number" | "Boolean" | "Array" | "Object" | "Function" | "Date" | "Symbol"
    )
}

/// A runtime `type:` as a TypeScript-ish type: `String` → `string`, `[String, Number]` → `string
/// | number`, `Object as PropType<X>` → `X`.
fn runtime_type(v: &N<'_>) -> String {
    match v.kind().as_ref() {
        "as_expression" => as_type(v)
            .map(|t| {
                generic_arg(&t).map_or_else(|| t.text().into_owned(), |a| a.text().into_owned())
            })
            .map_or_else(|| v.text().into_owned(), |t| clip(&t, TEXT_MAX)),
        "array" => v
            .named_children()
            .filter(|c| !is_comment(c))
            .map(|c| runtime_type(&c))
            .collect::<Vec<_>>()
            .join(" | "),
        "identifier" => match v.text().as_ref() {
            "String" => "string".into(),
            "Number" => "number".into(),
            "Boolean" => "boolean".into(),
            "Array" => "unknown[]".into(),
            "Object" => "object".into(),
            "Function" => "Function".into(),
            other => other.to_owned(),
        },
        _ => clip(&v.text(), TEXT_MAX),
    }
}

/// The type after `as` / `satisfies`.
fn as_type<'r>(v: &N<'r>) -> Option<N<'r>> {
    if !matches!(v.kind().as_ref(), "as_expression" | "satisfies_expression") {
        return None;
    }
    v.named_children().filter(|c| !is_comment(c)).nth(1)
}

/// `PropType<X>` → `X` (first type argument of a generic type).
fn generic_arg<'r>(t: &N<'r>) -> Option<N<'r>> {
    if t.kind() != "generic_type" {
        return None;
    }
    t.named_children()
        .find(|c| c.kind() == "type_arguments")?
        .named_children()
        .find(|c| !is_comment(c))
}

/// A default as written; `() => x` factories show their body.
fn default_text(v: &N<'_>) -> String {
    let text = if v.kind() == "arrow_function" {
        v.field("body")
            .map_or_else(|| v.text().into_owned(), |b| b.text().into_owned())
    } else {
        v.text().into_owned()
    };
    let text = text.trim();
    let text = text
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text);
    clip(text, TEXT_MAX)
}

fn is_default_export(n: &N<'_>) -> bool {
    n.children().any(|c| c.kind() == "default")
}

/// The object of `export default {…}` or `export default defineComponent({…})`.
fn options_object<'r>(export: &N<'r>) -> Option<N<'r>> {
    let value = export
        .field("value")
        .or_else(|| export.named_children().filter(|c| !is_comment(c)).last())?;
    match value.kind().as_ref() {
        "object" => Some(value),
        "call_expression" => value
            .field("arguments")?
            .named_children()
            .find(|a| a.kind() == "object"),
        _ => None,
    }
}

/// The cleaned comment right before `n` (skipping `,`/`;`), if it ends on the line before or the
/// same line.
fn comment_before(n: &N<'_>) -> Option<String> {
    let mut prev = n.prev();
    while let Some(p) = &prev {
        if p.is_named() {
            break;
        }
        prev = p.prev();
    }
    let c = prev.filter(is_comment)?;
    if n.start_pos().line() > c.end_pos().line() + 1 {
        return None;
    }
    let text = clean_comment(&c.text());
    (!text.is_empty()).then(|| first_paragraph(&text))
}

/// The doc comment of the statement holding `call` (`/** … */ const x = defineModel()`).
fn statement_doc(call: &N<'_>) -> Option<String> {
    let stmt = call.ancestors().find(|a| {
        a.parent()
            .is_some_and(|p| p.kind() == "program" || p.kind() == "statement_block")
    })?;
    comment_before(&stmt)
}

/// The cleaned comment right before `n`, kept whole (a component's doc).
fn doc_before(n: &N<'_>) -> Option<String> {
    let c = n.prev().filter(is_comment)?;
    let text = clean_comment(&c.text());
    (!text.is_empty()).then_some(text)
}

/// The first top-level comment of a script that reads as prose (not a lint or tool directive),
/// before the first statement that is not an import.
fn top_comment(root: &N<'_>) -> Option<String> {
    for stmt in root.named_children() {
        match stmt.kind().as_ref() {
            "comment" => {
                let text = clean_comment(&stmt.text());
                if text.split_whitespace().count() >= 3 && !is_directive(&text) {
                    return Some(text);
                }
            }
            "import_statement" => {}
            _ => return None,
        }
    }
    None
}

fn is_directive(text: &str) -> bool {
    let t = text.trim_start();
    [
        "eslint",
        "@ts-",
        "prettier",
        "istanbul",
        "biome",
        "oxlint",
        "#region",
        "#endregion",
    ]
    .iter()
    .any(|d| t.starts_with(d))
}

/// Comment text without markers (`/**`, `*`, `//`, `<!--`), `JSDoc` tag lines dropped, paragraphs
/// kept.
#[must_use]
pub fn clean_comment(raw: &str) -> String {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("<!--")
        .and_then(|r| r.strip_suffix("-->"))
        .unwrap_or(raw);
    let raw = raw
        .strip_prefix("/*")
        .map_or(raw, |r| r.strip_suffix("*/").unwrap_or(r));
    let mut lines = Vec::new();
    for line in raw.lines() {
        let l = line.trim();
        let l = l.strip_prefix("//").unwrap_or(l);
        let l = l.trim_start_matches('*').trim_start_matches('!').trim();
        if l.starts_with('@') {
            break;
        }
        lines.push(l);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    lines.join("\n")
}

/// The first paragraph, lines joined.
fn first_paragraph(text: &str) -> String {
    text.split("\n\n")
        .next()
        .unwrap_or(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first sentence of prose (markdown headings, tables, fences and badges skipped), at most
/// `max` characters.
#[must_use]
pub fn first_sentence(text: &str, max: usize) -> Option<String> {
    let mut para = Vec::new();
    let mut fence = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("```") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let skip = l.starts_with('#')
            || l.starts_with('|')
            || l.starts_with("---")
            || l.starts_with('<')
            || l.starts_with("![")
            || l.starts_with('>') && para.is_empty();
        if l.is_empty() || skip {
            if !para.is_empty() {
                break;
            }
            continue;
        }
        para.push(l.trim_start_matches(['-', '*', ' ']));
    }
    let joined = para.join(" ");
    if joined.is_empty() {
        return None;
    }
    let mut end = joined.len();
    for (i, _) in joined.match_indices(". ") {
        // `e.g. `, `i.e. `: not a sentence end.
        let before = &joined[..i];
        if before.ends_with("e.g") || before.ends_with("i.e") || before.ends_with("ex") {
            continue;
        }
        end = i + 1;
        break;
    }
    Some(clip(&joined[..end], max))
}

//! `lsp` extension: `symbols`, `workspace_symbols`, `source`, `definition`, `references`,
//! `hover` and `callers` from the project's language servers.
//!
//! A server starts on the first call for a file of its language (never at `ot` startup), waits
//! for indexing once, and is reused until `ot` exits (`shutdown` + `exit`, then killed if it
//! lingers). A server that dies is restarted by the next call. Files are opened from disk and
//! re-sent when they change, since other agents edit them while the server runs.
//!
//! Positions are 1-based line and column (in characters), paths relative to the project root.
//!
//! Read policy: the file argument must pass [`Root::check_read`]; every file the server reports
//! must pass [`Root::may_show`] (results elsewhere are dropped and counted in `errors`, snippets
//! are read only from such files, and a hover whose definition, declaration or type definition
//! lies in a withheld file is refused). The server itself still reads whatever the project
//! includes, so values it computes from withheld files (a local initialized from a denied
//! constant shows that value on hover) cannot be policed without hiding those files from it.
//!
//! Built-in servers by file extension: rust-analyzer (`.rs`), clangd (C/C++), pyright (`.py`),
//! typescript-language-server (TS/JS), gopls (`.go`). See [`lang::Languages::from_options`] for
//! the `[ext.lsp]` options.

pub mod lang;
pub mod rpc;
mod session;
mod source;
pub mod text;

pub use source::{Source, SourceArgs};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, DocumentSymbol, DocumentSymbolResponse,
    GotoDefinitionResponse, Hover, HoverContents, Location, MarkedString, OneOf, Position,
    SymbolInformation, WorkspaceSymbolResponse,
};
use ot_core::config::Options;
use ot_core::{Extension, Page, PageArgs, Root, Routed, Window};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{Json, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use lang::{Language, Languages};
use session::Session;
use text::{DETAIL, Lines, SNIPPET, clip, kind_name, owner, server_path};

/// Builds the extension from `[ext.lsp]` options. Starts no process.
///
/// # Errors
/// Invalid options.
pub fn extension(root: Root, options: &Options) -> Result<Arc<dyn Extension>, String> {
    let lsp = Lsp::new(root, options)?;
    Ok(Arc::new(Routed::new(lsp, Lsp::tool_router())))
}

pub struct Lsp {
    root: Root,
    languages: Languages,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<Session>>>,
}

/// A position in a file.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct At {
    pub file: String,
    // 1-based
    pub line: u32,
    /// In characters
    pub col: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AtArgs {
    #[serde(flatten)]
    pub at: At,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReferencesArgs {
    #[serde(flatten)]
    pub at: At,
    // Also list the declaration itself
    pub include_decl: Option<bool>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolsArgs {
    pub file: String,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WorkspaceSymbolsArgs {
    /// Fuzzy
    pub query: String,
    /// Language whose server answers
    pub lang: Option<String>,
    #[serde(flatten)]
    pub page: PageArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Loc {
    pub line: u32,
    pub col: u32,
    // The source line, trimmed
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileLocs {
    pub file: String,
    pub locs: Vec<Loc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Symbol {
    pub line: u32,
    pub col: u32,
    pub kind: String,
    /// Qualified by its owner (`Type::method`, `Class.method`)
    pub name: String,
    // Signature or type, as the server gives it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileSymbols {
    pub file: String,
    pub symbols: Vec<Symbol>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Caller {
    pub line: u32,
    pub col: u32,
    // The calling function
    pub caller: String,
    pub kind: String,
    // The call-site line, trimmed
    pub text: String,
    /// All call sites when more than one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sites: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FileCallers {
    pub file: String,
    pub callers: Vec<Caller>,
}

/// An item with its file: the unit that is counted and paged, grouped by file afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InFile<T> {
    pub file: String,
    #[serde(flatten)]
    pub item: T,
}

/// Groups consecutive items of the same file, so each path is written once per run of items; a
/// file split across pages starts the next page again.
#[must_use]
pub fn group<T>(items: Vec<InFile<T>>) -> Vec<(String, Vec<T>)> {
    let mut out: Vec<(String, Vec<T>)> = Vec::new();
    for InFile { file, item } in items {
        match out.last_mut() {
            Some((last, items)) if *last == file => items.push(item),
            _ => out.push((file, vec![item])),
        }
    }
    out
}

/// Server results that may be shown, and how many were dropped by the read policy.
pub struct Shown<T> {
    pub items: Vec<InFile<T>>,
    pub omitted: usize,
}

impl<T> Default for Shown<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            omitted: 0,
        }
    }
}

impl<T> Shown<T> {
    fn push(&mut self, item: Option<InFile<T>>) {
        match item {
            Some(item) => self.items.push(item),
            None => self.omitted += 1,
        }
    }
}

/// Pages flat items (counting items, not files), then groups the page by file. Omitted results
/// are reported once in `errors`.
fn grouped<T: Serialize, G>(
    shown: Shown<T>,
    args: PageArgs,
    default: usize,
    make: impl Fn(String, Vec<T>) -> G,
) -> Page<G> {
    let mut window = Window::new(args, default);
    if shown.omitted > 0 {
        window.error(format!(
            "{} results in withheld files omitted",
            shown.omitted
        ));
    }
    window.extend(shown.items);
    let page = window.finish();
    Page {
        total: page.total,
        items: group(page.items)
            .into_iter()
            .map(|(file, items)| make(file, items))
            .collect(),
        next: page.next,
        errors: page.errors,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HoverText {
    // Empty when the server has nothing there
    pub text: String,
}

#[tool_router]
impl Lsp {
    #[tool(
        description = "Outline of `file` 100/page. The first call for a language starts its server and waits for indexing.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn symbols(
        &self,
        Parameters(args): Parameters<SymbolsArgs>,
    ) -> Result<Json<Page<Symbol>>, String> {
        self.symbols_page(args).await.map(Json)
    }

    #[tool(
        description = "Symbols across the project matching `query`, best first 20/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn workspace_symbols(
        &self,
        Parameters(args): Parameters<WorkspaceSymbolsArgs>,
    ) -> Result<Json<Page<FileSymbols>>, String> {
        self.workspace_symbols_page(args).await.map(Json)
    }

    #[tool(
        description = "Where the identifier at file:line:col is defined. 10/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn definition(
        &self,
        Parameters(args): Parameters<AtArgs>,
    ) -> Result<Json<Page<FileLocs>>, String> {
        self.definition_page(args).await.map(Json)
    }

    #[tool(
        description = "References to the identifier at file:line:col 50/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn references(
        &self,
        Parameters(args): Parameters<ReferencesArgs>,
    ) -> Result<Json<Page<FileLocs>>, String> {
        self.references_page(args).await.map(Json)
    }

    #[tool(
        description = "Type, signature and docs of the identifier at file:line:col, as plain text.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn hover(&self, Parameters(at): Parameters<At>) -> Result<Json<HoverText>, String> {
        self.hover_text(at).await.map(Json)
    }

    #[tool(
        description = "Calls into the function named at file:line:col (incoming call hierarchy). 30/page.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn callers(
        &self,
        Parameters(args): Parameters<AtArgs>,
    ) -> Result<Json<Page<FileCallers>>, String> {
        self.callers_page(args).await.map(Json)
    }

    #[tool(
        description = "Full source of symbols of `file`, as the server's outline bounds them. Unmatched names go to `errors`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn source(
        &self,
        Parameters(args): Parameters<SourceArgs>,
    ) -> Result<Json<Page<Source>>, String> {
        self.source_page(args).await.map(Json)
    }
}

impl Lsp {
    /// # Errors
    /// Invalid `[ext.lsp]` options.
    pub fn new(root: Root, options: &Options) -> Result<Self, String> {
        Ok(Self {
            root,
            languages: Languages::from_options(options)?,
            sessions: tokio::sync::Mutex::default(),
        })
    }

    /// # Errors
    /// See [`Lsp::document_symbols`].
    pub async fn symbols_page(&self, args: SymbolsArgs) -> Result<Page<Symbol>, String> {
        Ok(page(
            self.document_symbols(&args.file).await?,
            args.page,
            100,
        ))
    }

    /// # Errors
    /// See [`Lsp::find_symbols`].
    pub async fn workspace_symbols_page(
        &self,
        args: WorkspaceSymbolsArgs,
    ) -> Result<Page<FileSymbols>, String> {
        let symbols = self.find_symbols(&args.query, args.lang.as_deref()).await?;
        Ok(grouped(symbols, args.page, 20, |file, symbols| {
            FileSymbols { file, symbols }
        }))
    }

    /// # Errors
    /// See [`Lsp::at`].
    pub async fn definition_page(&self, args: AtArgs) -> Result<Page<FileLocs>, String> {
        let (session, params) = self.at(&args.at).await?;
        let targets = definitions(&session, "textDocument/definition", params).await?;
        Ok(grouped(self.locs(targets), args.page, 10, file_locs))
    }

    /// # Errors
    /// See [`Lsp::at`].
    pub async fn references_page(&self, args: ReferencesArgs) -> Result<Page<FileLocs>, String> {
        let (session, mut params) = self.at(&args.at).await?;
        params["context"] = json!({"includeDeclaration": args.include_decl.unwrap_or(false)});
        let refs: Option<Vec<Location>> =
            session.request("textDocument/references", params).await?;
        let targets = refs
            .unwrap_or_default()
            .into_iter()
            .map(|l| (l.uri, l.range.start));
        Ok(grouped(self.locs(targets), args.page, 50, file_locs))
    }

    /// # Errors
    /// See [`Lsp::at`].
    pub async fn hover_text(&self, at: At) -> Result<HoverText, String> {
        let (session, params) = self.at(&at).await?;
        let hover: Option<Hover> = session
            .request("textDocument/hover", params.clone())
            .await?;
        if hover.is_some() {
            // The text may quote a withheld file (a denied header the file includes): its
            // definition, its declaration (where doc comments often live) or its type.
            let mut targets =
                definitions(&session, "textDocument/definition", params.clone()).await?;
            for (method, provider) in [
                ("textDocument/declaration", "declarationProvider"),
                ("textDocument/typeDefinition", "typeDefinitionProvider"),
            ] {
                if session.supports(provider) {
                    targets.extend(definitions(&session, method, params.clone()).await?);
                }
            }
            let withheld = targets
                .iter()
                .any(|(uri, _)| server_path(uri.as_str()).is_some_and(|p| !self.root.may_show(&p)));
            if withheld {
                return Err("contents withheld by the deny list".into());
            }
        }
        let markdown = match hover.map(|h| h.contents) {
            None => String::new(),
            Some(HoverContents::Scalar(m)) => marked(m),
            Some(HoverContents::Array(ms)) => {
                ms.into_iter().map(marked).collect::<Vec<_>>().join("\n")
            }
            Some(HoverContents::Markup(m)) => m.value,
        };
        Ok(HoverText {
            text: text::hover_text(&markdown),
        })
    }

    /// # Errors
    /// See [`Lsp::at`].
    pub async fn callers_page(&self, args: AtArgs) -> Result<Page<FileCallers>, String> {
        let (session, params) = self.at(&args.at).await?;
        let rust = session.language.name == "rust";
        let items: Option<Vec<CallHierarchyItem>> = session
            .request("textDocument/prepareCallHierarchy", params)
            .await?;
        let mut lines = Lines::new(&self.root);
        let mut callers = Shown::default();
        for item in items.unwrap_or_default() {
            let calls: Option<Vec<CallHierarchyIncomingCall>> = session
                .request("callHierarchy/incomingCalls", json!({"item": item}))
                .await?;
            for call in calls.unwrap_or_default() {
                let from = call.from;
                let site = call
                    .from_ranges
                    .first()
                    .map_or(from.selection_range.start, |r| r.start);
                let Some(loc) = self.loc(&mut lines, from.uri.as_str(), site) else {
                    callers.omitted += 1;
                    continue;
                };
                callers.items.push(InFile {
                    file: loc.file,
                    item: Caller {
                        line: loc.item.line,
                        col: loc.item.col,
                        caller: from.name,
                        kind: kind_name(from.kind, rust).to_owned(),
                        text: loc.item.text,
                        sites: (call.from_ranges.len() > 1).then_some(call.from_ranges.len()),
                    },
                });
            }
        }
        callers.items.sort_by(|a, b| {
            (&a.file, a.item.line, a.item.col, &a.item.caller).cmp(&(
                &b.file,
                b.item.line,
                b.item.col,
                &b.item.caller,
            ))
        });
        callers.items.dedup();
        Ok(grouped(callers, args.page, 30, |file, callers| {
            FileCallers { file, callers }
        }))
    }

    /// Outline of one file, in line order, names qualified by their owner.
    ///
    /// # Errors
    /// See [`Lsp::open`].
    pub async fn document_symbols(&self, file: &str) -> Result<Vec<Symbol>, String> {
        let (ranged, _) = self.ranged_symbols(file).await?;
        Ok(ranged.into_iter().map(|r| r.symbol).collect())
    }

    /// Outline of one file with ranges, in line order, plus the file's text as synced.
    ///
    /// # Errors
    /// See [`Lsp::open`].
    pub(crate) async fn ranged_symbols(&self, file: &str) -> Result<(Vec<Ranged>, String), String> {
        let (session, uri, text) = self.open(file).await?;
        let response: Option<DocumentSymbolResponse> = session
            .request(
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri}}),
            )
            .await?;
        let style = Style::of(&session.language);
        let mut out = Vec::new();
        match response {
            None => {}
            Some(DocumentSymbolResponse::Nested(symbols)) => {
                let lines: Vec<&str> = text.lines().collect();
                outline_ranges(&symbols, None, None, style, &lines, &mut out);
            }
            Some(DocumentSymbolResponse::Flat(symbols)) => {
                let mut lines = Lines::new(&self.root);
                for s in symbols {
                    let (kind, range) = (s.kind, s.location.range);
                    // Flat symbols name only their direct container.
                    if let Some(shown) = self.flat_symbol(&mut lines, s, style) {
                        out.push(Ranged {
                            path: shown.item.name.clone(),
                            symbol: shown.item,
                            kind,
                            range,
                            selection: range,
                        });
                    }
                }
            }
        }
        out.sort_by_key(|s| (s.symbol.line, s.symbol.col));
        Ok((out, text))
    }

    /// Workspace symbols matching `query`, in the server's (relevance) order.
    ///
    /// # Errors
    /// Unknown `lang`; the server cannot start, is still indexing, or fails the request.
    pub async fn find_symbols(
        &self,
        query: &str,
        lang: Option<&str>,
    ) -> Result<Shown<Symbol>, String> {
        let language = self.languages.named(lang)?.clone();
        let session = self.ready_session(&language).await?;
        let response: Option<WorkspaceSymbolResponse> = session
            .request("workspace/symbol", json!({"query": query}))
            .await?;
        let style = Style::of(&language);
        let mut lines = Lines::new(&self.root);
        let mut shown = Shown::default();
        match response {
            None => {}
            Some(WorkspaceSymbolResponse::Flat(symbols)) => {
                for s in symbols {
                    shown.push(self.flat_symbol(&mut lines, s, style));
                }
            }
            Some(WorkspaceSymbolResponse::Nested(symbols)) => {
                for s in symbols {
                    // A location without a range would need `workspaceSymbol/resolve`.
                    let OneOf::Left(location) = s.location else {
                        continue;
                    };
                    let loc = self.loc(&mut lines, location.uri.as_str(), location.range.start);
                    shown.push(loc.map(|loc| InFile {
                        file: loc.file,
                        item: Symbol {
                            line: loc.item.line,
                            col: loc.item.col,
                            kind: kind_name(s.kind, style.rust).to_owned(),
                            name: style.qualify(s.container_name.as_deref(), &s.name),
                            detail: None,
                        },
                    }));
                }
            }
        }
        Ok(shown)
    }

    fn flat_symbol(
        &self,
        lines: &mut Lines,
        s: SymbolInformation,
        style: Style,
    ) -> Option<InFile<Symbol>> {
        let loc = self.loc(lines, s.location.uri.as_str(), s.location.range.start)?;
        Some(InFile {
            file: loc.file,
            item: Symbol {
                line: loc.item.line,
                col: loc.item.col,
                kind: kind_name(s.kind, style.rust).to_owned(),
                name: style.qualify(s.container_name.as_deref(), &s.name),
                detail: None,
            },
        })
    }

    /// The ready session for `file`'s language with `file` synced, plus position params for
    /// `at`.
    ///
    /// # Errors
    /// See [`Lsp::open`]; `line` outside the file.
    async fn at(&self, at: &At) -> Result<(Arc<Session>, Value), String> {
        let (session, uri, text) = self.open(&at.file).await?;
        let count = text.lines().count();
        let line = at.line as usize;
        if line == 0 || line > count.max(1) {
            return Err(format!(
                "line {} out of range (1..{})",
                at.line,
                count.max(1)
            ));
        }
        let character = text::col_to_utf16(text.lines().nth(line - 1).unwrap_or(""), at.col);
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": at.line - 1, "character": character},
        });
        Ok((session, params))
    }

    /// Starts (or reuses) the server for `file`, waits until it is ready, and syncs the file.
    ///
    /// # Errors
    /// No such file; no server for its extension; the server cannot start or is still indexing.
    async fn open(&self, file: &str) -> Result<(Arc<Session>, String, String), String> {
        let path = self.path(file)?;
        let (language, id) = self.languages.for_file(&path)?;
        let id = id.to_owned();
        let language = language.clone();
        let session = self.ready_session(&language).await?;
        let (uri, text) = session.sync(&path, &id).await?;
        Ok((session, uri, text))
    }

    async fn ready_session(&self, language: &Language) -> Result<Arc<Session>, String> {
        let session = {
            let mut sessions = self.sessions.lock().await;
            match sessions.get(&language.name) {
                Some(s) if s.alive() => Arc::clone(s),
                _ => {
                    let s = Arc::new(
                        Session::start(language, self.root.path(), self.languages.request_timeout)
                            .await?,
                    );
                    sessions.insert(language.name.clone(), Arc::clone(&s));
                    s
                }
            }
        };
        session.ready(self.languages.ready_timeout).await?;
        session.refresh().await?;
        Ok(session)
    }

    fn path(&self, file: &str) -> Result<PathBuf, String> {
        let path = self.root.check_read(&self.root.resolve(Some(file)))?;
        if !path.is_file() {
            return Err(format!("not a file: {file}"));
        }
        Ok(path)
    }

    /// Sorted, deduplicated locations with their source lines.
    fn locs(&self, targets: impl IntoIterator<Item = (lsp_types::Uri, Position)>) -> Shown<Loc> {
        let mut lines = Lines::new(&self.root);
        let mut shown = Shown::default();
        for (uri, pos) in targets {
            shown.push(self.loc(&mut lines, uri.as_str(), pos));
        }
        shown.items.sort_by(|a, b| {
            (&a.file, a.item.line, a.item.col).cmp(&(&b.file, b.item.line, b.item.col))
        });
        shown.items.dedup();
        shown
    }

    /// A server-reported position with its source line; `None` when the read policy withholds
    /// the file ([`Root::may_show`]).
    fn loc(&self, lines: &mut Lines, uri: &str, pos: Position) -> Option<InFile<Loc>> {
        let Some(path) = server_path(uri) else {
            return Some(InFile {
                file: uri.to_owned(),
                item: Loc {
                    line: pos.line + 1,
                    col: pos.character + 1,
                    text: String::new(),
                },
            });
        };
        if !lines.shown(&path) {
            return None;
        }
        let line = lines.get(&path, pos.line);
        Some(InFile {
            file: self.root.display(&path),
            item: Loc {
                line: pos.line + 1,
                col: line.map_or(pos.character + 1, |l| text::utf16_to_col(l, pos.character)),
                text: line.map(|l| clip(l, SNIPPET)).unwrap_or_default(),
            },
        })
    }
}

fn page<T: Serialize>(items: Vec<T>, args: PageArgs, default: usize) -> Page<T> {
    let mut window = Window::new(args, default);
    window.extend(items);
    window.finish()
}

/// Targets of `textDocument/definition` (or `declaration` / `typeDefinition`, same answer shape)
/// at `params`.
async fn definitions(
    session: &Session,
    method: &str,
    params: Value,
) -> Result<Vec<(lsp_types::Uri, Position)>, String> {
    let response: Option<GotoDefinitionResponse> = session.request(method, params).await?;
    Ok(match response {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(l)) => vec![(l.uri, l.range.start)],
        Some(GotoDefinitionResponse::Array(ls)) => {
            ls.into_iter().map(|l| (l.uri, l.range.start)).collect()
        }
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|l| (l.target_uri, l.target_selection_range.start))
            .collect(),
    })
}

fn file_locs(file: String, locs: Vec<Loc>) -> FileLocs {
    FileLocs { file, locs }
}

fn marked(m: MarkedString) -> String {
    match m {
        MarkedString::String(s) => s,
        MarkedString::LanguageString(l) => l.value,
    }
}

/// How names and kinds read in one language.
#[derive(Debug, Clone, Copy)]
struct Style {
    rust: bool,
    separator: &'static str,
}

impl Style {
    fn of(language: &Language) -> Self {
        let rust = language.name == "rust";
        let separator = if rust || language.name == "cpp" {
            "::"
        } else {
            "."
        };
        Self { rust, separator }
    }

    fn qualify(self, container: Option<&str>, name: &str) -> String {
        match container.map(owner).filter(|o| !o.is_empty()) {
            Some(o) => format!("{o}{}{name}", self.separator),
            None => name.to_owned(),
        }
    }
}

/// A symbol of one file with its LSP ranges and its name qualified by every owner.
#[derive(Debug, Clone)]
pub(crate) struct Ranged {
    pub symbol: Symbol,
    /// `Outer.Inner.name`, owners shortened as in [`Style::qualify`]
    pub path: String,
    pub kind: lsp_types::SymbolKind,
    pub range: lsp_types::Range,
    pub selection: lsp_types::Range,
}

/// Flattens a symbol tree keeping ranges; children are named `owner<sep>name` after their direct
/// parent (`parent`, as the server names it); `prefix` is the chain of short owner names so far.
fn outline_ranges(
    symbols: &[DocumentSymbol],
    prefix: Option<&str>,
    parent: Option<&str>,
    style: Style,
    lines: &[&str],
    out: &mut Vec<Ranged>,
) {
    let sep = style.separator;
    for s in symbols {
        let start = s.selection_range.start;
        let path = prefix.map_or_else(|| s.name.clone(), |p| format!("{p}{sep}{}", s.name));
        out.push(Ranged {
            symbol: Symbol {
                line: start.line + 1,
                col: lines
                    .get(start.line as usize)
                    .map_or(start.character + 1, |l| {
                        text::utf16_to_col(l, start.character)
                    }),
                kind: kind_name(s.kind, style.rust).to_owned(),
                name: style.qualify(parent, &s.name),
                detail: s
                    .detail
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .map(|d| clip(d, DETAIL)),
            },
            path,
            kind: s.kind,
            range: s.range,
            selection: s.selection_range,
        });
        if let Some(children) = &s.children {
            let own = owner(&s.name);
            let chain = match (prefix, own.is_empty()) {
                (p, true) => p.map(str::to_owned),
                (Some(p), false) => Some(format!("{p}{sep}{own}")),
                (None, false) => Some(own.to_owned()),
            };
            outline_ranges(children, chain.as_deref(), Some(&s.name), style, lines, out);
        }
    }
}

#[cfg(test)]
mod tests;

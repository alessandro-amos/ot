//! Definitions of a source file (functions, types, impls…) with their line spans, from the
//! tree-sitter grammars ast-grep ships. Spans include what belongs to a definition before its
//! keyword: decorators, `export`, `template<…>`, attributes and the comments right above it.
//!
//! Python, Rust, TypeScript/JavaScript, Go, C/C++, Java, C# and Ruby have explicit tables; other
//! grammars use a naming heuristic (`*function*_definition`, `class_declaration`, … with a
//! name).

use std::path::Path;

use ast_grep_core::Node;
use ast_grep_core::language::Language as _;
use ast_grep_core::tree_sitter::StrDoc;
use ast_grep_language::{LanguageExt, SupportLang};

type N<'a> = Node<'a, StrDoc<SupportLang>>;

/// One definition; lines are 1-based and inclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    /// Qualified by its owners (`Class.method`, `Type::method`)
    pub name: String,
    pub kind: &'static str,
    pub line: u32,
    pub end: u32,
}

/// The grammar for a path (`.h` as C++, whose grammar parses C headers too); `None` for data
/// formats, which define nothing.
#[must_use]
pub fn language(path: &str) -> Option<SupportLang> {
    let path = Path::new(path);
    if path.extension().is_some_and(|e| e == "h") {
        return Some(SupportLang::Cpp);
    }
    SupportLang::from_path(path).filter(|l| {
        !matches!(
            l,
            SupportLang::Json | SupportLang::Yaml | SupportLang::Css | SupportLang::Html
        )
    })
}

fn separator(lang: SupportLang) -> &'static str {
    match lang {
        SupportLang::Rust | SupportLang::Cpp | SupportLang::C => "::",
        _ => ".",
    }
}

/// Definitions of `src` in source order (owners before what they contain).
#[must_use]
pub fn definitions(lang: SupportLang, src: &str) -> Vec<Def> {
    let grep = lang.ast_grep(src);
    let sep = separator(lang);
    let mut out: Vec<Def> = Vec::new();
    // (node, index in `out` of its owner definition); explicit stack: trees can be deep.
    let mut stack: Vec<(N<'_>, Option<usize>)> = vec![(grep.root(), None)];
    while let Some((node, owner)) = stack.pop() {
        let mut children: Vec<_> = node.children().collect();
        children.reverse();
        for child in children {
            let Some((kind, name)) = classify(lang, &child) else {
                stack.push((child, owner));
                continue;
            };
            let owner_def = owner.map(|i| &out[i]);
            let kind = match (kind, owner_def) {
                ("function", Some(o)) if is_type(o.kind) => "method",
                (k, _) => k,
            };
            let name = match owner_def {
                Some(o) => format!("{}{sep}{name}", o.name),
                None => name,
            };
            let outer = wrapper(&child);
            out.push(Def {
                name,
                kind,
                line: to_u32(leading(&outer)) + 1,
                end: to_u32(last_line(&outer)) + 1,
            });
            stack.push((child, Some(out.len() - 1)));
        }
    }
    // The stack visits children in order but owners first; restore source order for equal
    // starts keeping owners first.
    out.sort_by_key(|d| (d.line, std::cmp::Reverse(d.end)));
    out
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn is_type(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "struct" | "impl" | "trait" | "interface" | "enum" | "union" | "record"
    )
}

/// Kind label and short name of a definition node.
fn classify(lang: SupportLang, node: &N<'_>) -> Option<(&'static str, String)> {
    let kind = node.kind();
    let named = |label: &'static str| field_text(node, "name").map(|n| (label, n));
    match lang {
        SupportLang::Python => match &*kind {
            "function_definition" => named("function"),
            "class_definition" => named("class"),
            _ => None,
        },
        SupportLang::Rust => match &*kind {
            "function_item" | "function_signature_item" => named("function"),
            "struct_item" => named("struct"),
            "enum_item" => named("enum"),
            "union_item" => named("union"),
            "trait_item" => named("trait"),
            "mod_item" => named("module"),
            "const_item" => named("const"),
            "static_item" => named("static"),
            "type_item" => named("type"),
            "macro_definition" => named("macro"),
            "impl_item" => field_text(node, "type").map(|t| ("impl", short_type(&t))),
            _ => None,
        },
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => match &*kind {
            "function_declaration" | "generator_function_declaration" => named("function"),
            "class_declaration" | "abstract_class_declaration" | "class" => named("class"),
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                named("method")
            }
            "interface_declaration" => named("interface"),
            "type_alias_declaration" => named("type"),
            "enum_declaration" => named("enum"),
            "internal_module" | "module" => named("namespace"),
            "variable_declarator" => {
                let value = node.field("value")?;
                matches!(
                    &*value.kind(),
                    "arrow_function" | "function_expression" | "function" | "generator_function"
                )
                .then(|| named("function"))?
            }
            _ => None,
        },
        SupportLang::Go => match &*kind {
            "function_declaration" => named("function"),
            "method_declaration" => {
                let name = field_text(node, "name")?;
                Some(match field_text(node, "receiver") {
                    Some(r) => ("method", format!("{}.{name}", receiver_type(&r))),
                    None => ("method", name),
                })
            }
            "type_spec" => named("type"),
            _ => None,
        },
        SupportLang::C | SupportLang::Cpp => match &*kind {
            "function_definition" => declarator_name(node).map(|n| ("function", n)),
            "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
                node.field("body")?;
                let label = match &*kind {
                    "class_specifier" => "class",
                    "struct_specifier" => "struct",
                    "union_specifier" => "union",
                    _ => "enum",
                };
                named(label)
            }
            "namespace_definition" => Some((
                "namespace",
                field_text(node, "name").unwrap_or_else(|| "<anonymous>".into()),
            )),
            _ => None,
        },
        SupportLang::Java | SupportLang::CSharp => match &*kind {
            "class_declaration" | "annotation_type_declaration" => named("class"),
            "struct_declaration" => named("struct"),
            "interface_declaration" => named("interface"),
            "enum_declaration" => named("enum"),
            "record_declaration" => named("record"),
            "method_declaration" => named("method"),
            "constructor_declaration" => named("constructor"),
            "namespace_declaration" | "file_scoped_namespace_declaration" => named("namespace"),
            _ => None,
        },
        SupportLang::Ruby => match &*kind {
            "method" | "singleton_method" => named("function"),
            "class" => named("class"),
            "module" => named("module"),
            _ => None,
        },
        _ => heuristic(node, &kind),
    }
}

/// Other grammars: `<word>_definition|_declaration|_item` where `<word>` names a definition,
/// with a `name` field or an identifier child.
fn heuristic(node: &N<'_>, kind: &str) -> Option<(&'static str, String)> {
    const WORDS: &[(&str, &str)] = &[
        ("constructor", "constructor"),
        ("method", "method"),
        ("function", "function"),
        ("class", "class"),
        ("struct", "struct"),
        ("interface", "interface"),
        ("protocol", "interface"),
        ("trait", "trait"),
        ("enum", "enum"),
        ("impl", "impl"),
        ("object", "class"),
        ("module", "module"),
    ];
    let stem = ["_definition", "_declaration", "_item"]
        .iter()
        .find_map(|s| kind.strip_suffix(s))?;
    let label = WORDS.iter().find(|(w, _)| stem.contains(w))?.1;
    let name = field_text(node, "name").or_else(|| {
        node.children()
            .find(|c| c.is_named() && c.kind().contains("identifier"))
            .map(|c| c.text().into_owned())
    })?;
    Some((label, name))
}

fn field_text(node: &N<'_>, field: &str) -> Option<String> {
    node.field(field).map(|n| n.text().into_owned())
}

/// `crate::a::Foo<T>` → `Foo`, `&'a mut Bar` → `Bar`.
fn short_type(text: &str) -> String {
    let base = text.split('<').next().unwrap_or(text);
    let last = base.rsplit("::").next().unwrap_or(base);
    last.split_whitespace()
        .last()
        .unwrap_or(last)
        .trim_start_matches('&')
        .to_owned()
}

/// `(s *Server[T])` → `Server`.
fn receiver_type(text: &str) -> String {
    let inner = text.trim_matches(|c| c == '(' || c == ')');
    let ty = inner.split_whitespace().last().unwrap_or(inner);
    let ty = ty.trim_start_matches('*');
    ty.split('[').next().unwrap_or(ty).to_owned()
}

/// Name of a C/C++ function: follows `declarator` fields down to the identifier.
fn declarator_name(node: &N<'_>) -> Option<String> {
    let mut cur = node.field("declarator");
    while let Some(n) = cur {
        match &*n.kind() {
            "identifier"
            | "field_identifier"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name"
            | "type_identifier"
            | "template_function" => {
                return Some(n.text().into_owned());
            }
            _ => {
                cur = n.field("declarator").or_else(|| {
                    n.children().find(|c| {
                        c.is_named() && {
                            let k = c.kind();
                            k.contains("declarator") || k.ends_with("identifier")
                        }
                    })
                });
            }
        }
    }
    None
}

/// The outermost node that is only this definition: `@decorator`s, `export`, `template<…>`, a
/// `const f = () => …` statement.
fn wrapper<'a>(node: &N<'a>) -> N<'a> {
    let mut cur = node.clone();
    while let Some(parent) = cur.parent() {
        let wraps = matches!(
            &*parent.kind(),
            "decorated_definition"
                | "export_statement"
                | "template_declaration"
                | "lexical_declaration"
                | "variable_declaration"
                | "type_declaration"
        ) && parent
            .named_children()
            .filter(|c| !is_leading(c) && c.kind() != "template_parameter_list")
            .count()
            == 1;
        if !wraps {
            break;
        }
        cur = parent;
    }
    cur
}

/// Comments and attributes that belong to the next definition.
fn is_leading(node: &N<'_>) -> bool {
    let kind = node.kind();
    kind.contains("comment")
        || matches!(
            &*kind,
            "attribute_item" | "decorator" | "attribute_list" | "annotation" | "marker_annotation"
        )
}

/// 0-based last line of `node`; a node that ends with its newline (a `//` comment) ends on the
/// line before.
fn last_line(node: &N<'_>) -> usize {
    let end = node.end_pos();
    let line = end.line();
    if line > node.start_pos().line() && end.column(node) == 0 {
        line - 1
    } else {
        line
    }
}

/// 0-based first line of `node` with the comments and attributes right above it (no blank line
/// between, each starting its own line).
fn leading(node: &N<'_>) -> usize {
    let mut start = node.start_pos().line();
    let mut cur = node.prev();
    while let Some(prev) = cur {
        if !is_leading(&prev) || last_line(&prev) + 1 < start {
            break;
        }
        let line = prev.start_pos().line();
        let before = prev.prev();
        if before.as_ref().is_some_and(|b| last_line(b) >= line) {
            break; // a trailing comment of the statement before
        }
        start = line;
        cur = before;
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(path: &str, src: &str) -> Vec<(String, &'static str, u32, u32)> {
        definitions(language(path).unwrap(), src)
            .into_iter()
            .map(|d| (d.name, d.kind, d.line, d.end))
            .collect()
    }

    fn s(name: &str, kind: &'static str, line: u32, end: u32) -> (String, &'static str, u32, u32) {
        (name.into(), kind, line, end)
    }

    #[test]
    fn python_methods_decorators_and_comments() {
        let src = "import x\nY = 1  # trailing\n# about A\n@dataclass\nclass A:\n    @property\n    def f(self):\n        def inner():\n            pass\n        return 1\n\nif True:\n    async def g():\n        pass\n";
        assert_eq!(
            defs("m.py", src),
            [
                s("A", "class", 3, 10),
                s("A.f", "method", 6, 10),
                s("A.f.inner", "function", 8, 9),
                s("g", "function", 13, 14),
            ]
        );
    }

    #[test]
    fn rust_items_impls_docs_and_attributes() {
        let src = "/// Doc.\n#[derive(Debug)]\npub struct P<R>(R);\n\nimpl<R: Read> Display for crate::p::P<R> {\n    // note\n    fn fmt(&self) {}\n}\n\nmod tests {\n    #[test]\n    fn t() {}\n}\n";
        assert_eq!(
            defs("a.rs", src),
            [
                s("P", "struct", 1, 3),
                s("P", "impl", 5, 8),
                s("P::fmt", "method", 6, 7),
                s("tests", "module", 10, 13),
                s("tests::t", "function", 11, 12),
            ]
        );
    }

    #[test]
    fn typescript_exports_and_arrow_functions() {
        let src = "export class C {\n  m() {}\n}\n/** doc */\nexport const f = (x: number) => x;\nconst v = 1;\ninterface I { a: number }\n";
        assert_eq!(
            defs("a.ts", src),
            [
                s("C", "class", 1, 3),
                s("C.m", "method", 2, 2),
                s("f", "function", 4, 5),
                s("I", "interface", 7, 7),
            ]
        );
    }

    #[test]
    fn go_methods_by_receiver_and_cpp_qualified_functions() {
        let go = "package p\n\ntype S struct{}\n\nfunc (s *S) Run() {}\n\nfunc F() {}\n";
        assert_eq!(
            defs("a.go", go),
            [
                s("S", "type", 3, 3),
                s("S.Run", "method", 5, 5),
                s("F", "function", 7, 7)
            ]
        );
        let cpp = "namespace n {\nclass K { int x; };\ntemplate <class T>\nint K::get(T t) const { return 1; }\n}\n";
        assert_eq!(
            defs("a.cpp", cpp),
            [
                s("n", "namespace", 1, 5),
                s("n::K", "class", 2, 2),
                s("n::K::get", "function", 3, 4),
            ]
        );
    }

    #[test]
    fn other_grammars_use_the_heuristic() {
        let kt = "class A {\n  fun f() {}\n}\n";
        let got = defs("a.kt", kt);
        assert!(got.iter().any(|d| d.0 == "A" && d.1 == "class"), "{got:?}");
    }
}

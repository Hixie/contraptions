use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::languages::classes::RecoloringHighlighter;
use crate::languages::treesitter::adapter::{
    EmbeddedColoring, EmbeddedStretch, EmbeddedUpdater, ShortComments, SourcePoint, SourceRange,
    SyntaxNode, TreeSitterGrammar, create_highlighter, descendants_of_type, highlight_lines,
    node_text,
};
use crate::languages::treesitter::{
    all_treesitter_languages, c_family, c_family_header_language, c_language, cpp_language,
    css_language, cuda_language, dart_language, go_language, hcl_language, html, html_language,
    kotlin_language, pascal_language, perl_language, python, python_language, rust_language,
    shell_language, starlark_language, swift_language, toml_language,
};
use crate::languages::registry::shebang_command;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, metadata_names_filename,
    metadata_pattern_matches_filename,
};
use crate::model::{Document, Line, Span, StructureKind, TokenClass};

fn verbatim(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn classes_of(lines: &[Line], fragment: &str) -> Vec<TokenClass> {
    let mut seen = Vec::new();
    for line in lines {
        for span in &line.spans {
            if span.text == fragment && !seen.contains(&span.cls) {
                seen.push(span.cls);
            }
        }
    }
    seen
}

fn outline(doc: &Document) -> Vec<(StructureKind, String, usize, usize)> {
    doc.flat_structure
        .iter()
        .map(|node| (node.kind, node.label.clone(), node.depth, node.start_line))
        .collect()
}

fn matches_shebang(lang: &dyn Language, shebang: &str) -> bool {
    let Some(words) = shebang_command(shebang) else {
        return false;
    };
    lang.metadata().interpreters.iter().any(|rule| {
        words.len() >= rule.0.len()
            && rule
                .0
                .iter()
                .zip(words.iter())
                .all(|(matcher, word)| matcher.matches(word))
    })
}

#[test]
fn all_eighteen_languages_compile_queries_and_expose_distinct_ids() {
    let langs = all_treesitter_languages();
    assert_eq!(langs.len(), 18);

    let expected_ids = [
        "python",
        "starlark",
        "rust",
        "go",
        "c",
        "cpp",
        "cuda",
        "c-family-header",
        "shell",
        "toml",
        "hcl",
        "swift",
        "kotlin",
        "css",
        "html",
        "pascal",
        "dart",
        "perl",
    ];
    let actual_ids: Vec<&str> = langs.iter().map(|l| l.id()).collect();
    assert_eq!(actual_ids, expected_ids);

    let unique: HashSet<&str> = actual_ids.iter().copied().collect();
    assert_eq!(unique.len(), 18);

    // Force compilation of every grammar (including fragment grammars).
    python::PYTHON_GRAMMAR.validate();
    python::PYTHON_MID_FILE_GRAMMAR.validate();
    super::starlark::STARLARK_GRAMMAR.validate();
    super::starlark::STARLARK_MID_FILE_GRAMMAR.validate();

    for lang in &langs {
        let doc = lang.parse_document("x\n", None, false);
        assert_eq!(verbatim(&doc.lines), "x\n");
        let mut hl = lang.create_highlighter("x\n", None);
        assert_eq!(verbatim(hl.lines()), "x\n");
        assert_eq!(verbatim(hl.update("y\n")), "y\n");
    }
}

#[test]
fn language_metadata_positive_and_negative_matching() {
    let py = python_language();
    assert!(metadata_names_filename(py.metadata(), Some("app.py")));
    assert!(metadata_names_filename(py.metadata(), Some("types.PYI")));
    assert!(!metadata_names_filename(py.metadata(), Some("app.pyc")));
    assert!(matches_shebang(py.as_ref(), "#!/usr/bin/env python3.12\n"));
    assert!(matches_shebang(py.as_ref(), "#!/usr/bin/env -S uv run\n"));
    assert!(!matches_shebang(py.as_ref(), "#!/usr/bin/env -S uv sync\n"));
    assert!(py.comment_lines_are_inert());
    assert!(py.doc_comments_are_statements());
    assert!(!py.doc_comments_are_code());

    let star = starlark_language();
    assert!(metadata_names_filename(star.metadata(), Some("BUILD")));
    assert!(metadata_names_filename(star.metadata(), Some("MODULE.bazel")));
    assert!(metadata_pattern_matches_filename(star.metadata(), Some("zlib.BUILD")));
    assert!(!metadata_pattern_matches_filename(star.metadata(), Some("meson.build")));

    let c = c_language();
    let cpp = cpp_language();
    let cuda = cuda_language();
    let hdr = c_family_header_language();
    assert!(metadata_pattern_matches_filename(c.metadata(), Some("main.c")));
    assert!(!metadata_pattern_matches_filename(c.metadata(), Some("main.C")));
    assert!(metadata_pattern_matches_filename(cpp.metadata(), Some("main.C")));
    assert!(!metadata_pattern_matches_filename(cpp.metadata(), Some("main.c")));
    assert!(metadata_names_filename(cpp.metadata(), Some("Widget.HPP")));
    assert!(metadata_names_filename(cuda.metadata(), Some("kernel.cu")));
    assert!(metadata_names_filename(hdr.metadata(), Some("util.h")));
    assert!(!metadata_names_filename(hdr.metadata(), Some("util.hpp")));

    let toml = toml_language();
    assert!(toml.literal_values());
    assert!(metadata_names_filename(toml.metadata(), Some("Cargo.lock")));

    let swift = swift_language();
    assert!(matches_shebang(swift.as_ref(), "#!/usr/bin/env xcrun swift\n"));
    assert!(!matches_shebang(swift.as_ref(), "#!/usr/bin/env xcrun clang\n"));

    let html_lang = html_language();
    assert!(!html_lang.comment_lines_are_inert());

    let pas = pascal_language();
    assert!(pas.comment_lines_are_inert());
    for ext in ["unit1.pas", "fpcunit.pp", "app.dpr", "lazapp.lpr"] {
        assert!(metadata_names_filename(pas.metadata(), Some(ext)));
    }
    assert_eq!(
        pas.metadata().aliases,
        &["objectpascal", "delphi", "freepascal", "fpc"]
    );
    assert!(!metadata_names_filename(pas.metadata(), Some("script.py")));

    let dart = dart_language();
    assert!(dart.comment_lines_are_inert());
    assert!(metadata_names_filename(dart.metadata(), Some("main.dart")));
    assert!(matches_shebang(dart.as_ref(), "#!/usr/bin/env dart\n"));
    assert!(!matches_shebang(dart.as_ref(), "#!/usr/bin/env dart2js\n"));

    let perl = perl_language();
    assert!(perl.comment_lines_are_inert());
    for name in [
        "script.pl", "Geometry.PM", "t/basic.t", "Manual.pod", "app.psgi", "tool.perl", "run.plx",
        "cpanfile",
    ] {
        assert!(metadata_names_filename(perl.metadata(), Some(name)), "{name}");
    }
    assert!(!metadata_names_filename(perl.metadata(), Some("script.py")));
    assert!(matches_shebang(perl.as_ref(), "#!/usr/bin/perl -w\n"));
    assert!(matches_shebang(perl.as_ref(), "#!/usr/bin/env perl5.36\n"));
    assert!(!matches_shebang(perl.as_ref(), "#!/usr/bin/env perldoc\n"));
}

#[test]
fn adapter_handles_non_ascii_offsets_and_incremental_edits() {
    let source = "# café ☕ 😀\nclass Ünicode:\n    total = 42\n";
    let doc = python_language().parse_document(source, None, false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(classes_of(&doc.lines, "42"), vec![TokenClass::Number]);
    assert_eq!(
        classes_of(&doc.lines, "Ünicode"),
        vec![TokenClass::InterfaceName]
    );

    let node = &doc.structure[0];
    assert_eq!(&source[node.start_offset..node.end_offset], "class Ünicode:\n    total = 42");
    let name_off = node.name_offset.expect("class name offset");
    assert_eq!(&source[name_off..name_off + "Ünicode".len()], "Ünicode");
    assert_eq!(node.start_line, 1);
    assert_eq!(node.start_col, 0);

    let after = source.replace("total = 42", "total = 999");
    let mut hl = python_language().create_highlighter(source, None);
    let updated = hl.update(&after).to_vec();
    assert_eq!(verbatim(&updated), after);
    assert_eq!(
        updated,
        python_language().highlight_lines(&after, None, false)
    );
}

#[test]
fn cpp_short_comments_adapter_truncates_and_reparses_cleanly() {
    // Custom ShortComments rule on the C++ grammar: any `//` comment containing `;`
    // ends at `;` so code after `;` on the same line parses as C++ code.
    struct SemicolonShortComments;
    impl ShortComments for SemicolonShortComments {
        fn next(
            &self,
            root: SyntaxNode<'_>,
            source: &str,
            from: SourcePoint,
        ) -> Option<SourceRange> {
            for comment in descendants_of_type(root, &["comment"], Some(from.point())) {
                let text = node_text(comment, source);
                if comment.start_byte() >= from.index
                    && text.starts_with("//")
                    && let Some(semi) = text.find(';')
                {
                    return Some(SourceRange {
                        start: comment.start_byte(),
                        end: comment.start_byte() + semi,
                    });
                }
            }
            None
        }
    }

    static RULE: SemicolonShortComments = SemicolonShortComments;
    static CPP_SHORT_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
        "cpp-short-comments-test",
        || tree_sitter_cpp::LANGUAGE.into(),
        c_family::CPP_GRAMMAR.highlight_query,
        c_family::CPP_GRAMMAR.structure_parents,
        c_family::CPP_GRAMMAR.structure_entry,
        None,
        None,
        Some(&RULE),
        None,
    );

    let source = "int a = 1; // note; int b = 2;\nint c = 3; // plain comment\n";
    let short_lines = highlight_lines(&CPP_SHORT_GRAMMAR, source);
    assert_eq!(verbatim(&short_lines), source);
    assert_eq!(classes_of(&short_lines, "// note"), vec![TokenClass::Comment]);
    assert_eq!(classes_of(&short_lines, "b"), vec![TokenClass::Binding]);
    assert_eq!(
        classes_of(&short_lines, "// plain comment"),
        vec![TokenClass::Comment]
    );

    // Negative check: standard C++ grammar keeps the entire line comment as one comment.
    let normal_lines = cpp_language().highlight_lines(source, None, false);
    assert_eq!(
        classes_of(&normal_lines, "// note; int b = 2;"),
        vec![TokenClass::Comment]
    );
    assert!(classes_of(&normal_lines, "b").is_empty());

    // Incremental edits moving and removing short comments match fresh highlights.
    let mut hl = create_highlighter(&CPP_SHORT_GRAMMAR, source);
    let mut cur = source.to_owned();
    for (from, to) in [
        ("// note;", "// longer note;"),
        ("int b = 2;", "int b = 22;"),
        ("// longer note;", "// no semi"),
        ("// no semi int b = 22;", "// restored; int b = 22;"),
    ] {
        cur = cur.replacen(from, to, 1);
        let updated = hl.update(&cur).to_vec();
        assert_eq!(verbatim(&updated), cur);
        assert_eq!(updated, highlight_lines(&CPP_SHORT_GRAMMAR, &cur));
    }
}

#[test]
fn adapter_embedded_memo_reuses_keys_and_slots() {
    static COLOR_CALLS: AtomicUsize = AtomicUsize::new(0);
    static UPDATE_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct NumberUpdater;
    impl EmbeddedUpdater for NumberUpdater {
        fn update(self: Box<Self>, text: &str) -> EmbeddedColoring {
            UPDATE_CALLS.fetch_add(1, Ordering::SeqCst);
            number_coloring(text)
        }
    }

    fn number_coloring(text: &str) -> EmbeddedColoring {
        let first_word = text.find(' ').unwrap_or(text.len());
        let mut classes = vec![None; text.len()];
        classes[..first_word].fill(Some(TokenClass::Number));
        EmbeddedColoring {
            classes: classes.into(),
            updater: Some(Box::new(NumberUpdater)),
        }
    }

    fn embedded_strings(root: SyntaxNode<'_>, source: &str) -> Vec<EmbeddedStretch> {
        descendants_of_type(root, &["string_content"], None)
            .into_iter()
            .enumerate()
            .map(|(ordinal, node)| {
                let text = node_text(node, source).to_owned();
                EmbeddedStretch {
                    start: node.start_byte(),
                    end: node.end_byte(),
                    key: text.clone(),
                    slot: ordinal.to_string(),
                    color: Box::new(move |_editing, earlier| {
                        COLOR_CALLS.fetch_add(1, Ordering::SeqCst);
                        match earlier.and_then(|e| e.updater) {
                            Some(u) => Some(u.update(&text)),
                            None => Some(number_coloring(&text)),
                        }
                    }),
                }
            })
            .collect()
    }

    static EMBED_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
        "python-embedded-test",
        || tree_sitter_python::LANGUAGE.into(),
        python::PYTHON_HIGHLIGHT_QUERY,
        None,
        python::PYTHON_GRAMMAR.structure_entry,
        None,
        None,
        None,
        Some(embedded_strings),
    );

    COLOR_CALLS.store(0, Ordering::SeqCst);
    UPDATE_CALLS.store(0, Ordering::SeqCst);

    let initial = "a = \"one rest\"\nb = \"one rest\"\nc = \"two\"\n";
    let mut hl = create_highlighter(&EMBED_GRAMMAR, initial);
    // Two distinct keys ("one rest" and "two"): colored once each.
    assert_eq!(COLOR_CALLS.load(Ordering::SeqCst), 2);
    assert_eq!(classes_of(hl.lines(), "one"), vec![TokenClass::Number]);
    assert_eq!(classes_of(hl.lines(), "rest"), vec![TokenClass::Plain]);

    // Update only the third string; slots 0 and 1 reuse cached classes by key,
    // and slot 2 updates via its slot updater.
    let edited = initial.replace("\"two\"", "\"three\"");
    let updated = hl.update(&edited).to_vec();
    assert_eq!(COLOR_CALLS.load(Ordering::SeqCst), 3);
    assert_eq!(UPDATE_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(updated, highlight_lines(&EMBED_GRAMMAR, &edited));
}

#[test]
fn python_highlighting_structure_and_mid_file_docstrings() {
    let source = [
        "\"\"\"Module docstring.\"\"\"",
        "",
        "@decorator",
        "class Widget:",
        "    \"\"\"Class docstring.\"\"\"",
        "    async def fetch(self, url: str) -> int:",
        "        \"\"\"Method docstring.\"\"\"",
        "        msg = f\"GET {url}\"",
        "        raw = b\"not a docstring\"",
        "        return len(msg) + len(raw)",
        "",
        "def helper(x=1):",
        "    return x",
    ]
    .join("\n");

    let py = python_language();
    let full_doc = py.parse_document(&source, Some("widget.py"), false);
    assert_eq!(verbatim(&full_doc.lines), source);
    assert_eq!(
        classes_of(&full_doc.lines, "\"\"\"Module docstring.\"\"\""),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "\"\"\"Class docstring.\"\"\""),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "\"\"\"Method docstring.\"\"\""),
        vec![TokenClass::DocComment]
    );
    // Negative: byte strings and f-strings are never docstrings.
    assert_eq!(
        classes_of(&full_doc.lines, "b\"not a docstring\""),
        vec![TokenClass::String]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "f\"GET "),
        vec![TokenClass::Template]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "decorator"),
        vec![TokenClass::CallName]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "Widget"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(
        classes_of(&full_doc.lines, "fetch"),
        vec![TokenClass::FunctionName]
    );

    // Mid-file mode: a top-level leading string is an ordinary string, while
    // class and function docstrings remain DocComment.
    let mid_doc = py.parse_document(&source, Some("widget.py"), true);
    assert_eq!(
        classes_of(&mid_doc.lines, "\"\"\"Module docstring.\"\"\""),
        vec![TokenClass::String]
    );
    assert_eq!(
        classes_of(&mid_doc.lines, "\"\"\"Class docstring.\"\"\""),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&mid_doc.lines, "\"\"\"Method docstring.\"\"\""),
        vec![TokenClass::DocComment]
    );

    assert_eq!(
        outline(&full_doc),
        vec![
            (StructureKind::Class, "class Widget".to_owned(), 0, 2),
            (StructureKind::Method, "async def fetch".to_owned(), 1, 5),
            (StructureKind::Function, "def helper".to_owned(), 0, 11),
        ]
    );
    assert!(full_doc.definitions.contains_key("Widget"));
    assert!(full_doc.definitions.contains_key("fetch"));
    assert!(full_doc.definitions.contains_key("helper"));
}

#[test]
fn starlark_highlighting_and_structure() {
    let source = [
        "\"\"\"Build rules.\"\"\"",
        "load(\"//tools:defs.bzl\", \"go_library\")",
        "",
        "DEFAULT_VISIBILITY = [\"//visibility:public\"]",
        "",
        "def custom_macro(name):",
        "    local_var = 1",
        "    go_library(name = \"ignored_inside_fn\")",
        "",
        "go_library(",
        "    name = \"sync\",",
        "    srcs = [\"sync.go\"],",
        ")",
    ]
    .join("\n");

    let star = starlark_language();
    let doc = star.parse_document(&source, Some("BUILD.bazel"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "\"\"\"Build rules.\"\"\""),
        vec![TokenClass::DocComment]
    );
    assert_eq!(classes_of(&doc.lines, "load"), vec![TokenClass::Keyword]);
    assert_eq!(
        classes_of(&doc.lines, "go_library"),
        vec![TokenClass::CallName]
    );

    // Mid-file mode does not treat leading string as module docstring.
    let mid_lines = star.highlight_lines(&source, Some("BUILD.bazel"), true);
    assert_eq!(
        classes_of(&mid_lines, "\"\"\"Build rules.\"\"\""),
        vec![TokenClass::String]
    );

    // Negative: `local_var` and `ignored_inside_fn` inside `def custom_macro` are excluded.
    assert_eq!(
        outline(&doc),
        vec![
            (
                StructureKind::Variable,
                "DEFAULT_VISIBILITY".to_owned(),
                0,
                3
            ),
            (
                StructureKind::Function,
                "def custom_macro".to_owned(),
                0,
                5
            ),
            (
                StructureKind::Object,
                "go_library sync".to_owned(),
                0,
                9
            ),
        ]
    );
    assert!(doc.definitions.contains_key("sync"));
    assert!(!doc.definitions.contains_key("local_var"));
    assert!(!doc.definitions.contains_key("ignored_inside_fn"));
}

#[test]
fn rust_highlighting_and_structure() {
    let source = [
        "//! Crate docs.",
        "/// Item docs.",
        "pub struct Point<T> {",
        "    pub x: T,",
        "}",
        "",
        "pub enum State {",
        "    Ready,",
        "}",
        "",
        "pub trait Render {",
        "    type Output;",
        "    fn draw(&self) -> Self::Output;",
        "}",
        "",
        "impl<T> Render for Point<T> {",
        "    type Output = usize;",
        "    fn draw(&self) -> usize {",
        "        let count = 1;",
        "        match State::Ready {",
        "            State::Ready => count,",
        "        }",
        "    }",
        "}",
        "",
        "macro_rules! make_pt { ($x:expr) => { $x }; }",
        "pub const MAX: usize = 10;",
    ]
    .join("\n");

    let doc = rust_language().parse_document(&source, Some("lib.rs"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "//! Crate docs."),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&doc.lines, "/// Item docs."),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&doc.lines, "Point"),
        vec![TokenClass::InterfaceName, TokenClass::TypeName]
    );
    assert_eq!(
        classes_of(&doc.lines, "draw"),
        vec![TokenClass::FunctionName]
    );
    assert_eq!(classes_of(&doc.lines, "count"), vec![TokenClass::Binding, TokenClass::Identifier]);
    // Capitalized pattern identifier `Ready` is not a binding.
    assert!(!classes_of(&doc.lines, "Ready").contains(&TokenClass::Binding));
    assert_eq!(classes_of(&doc.lines, "<"), vec![TokenClass::Punctuation]);

    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Class, "struct Point".to_owned(), 0, 2),
            (StructureKind::Variable, "x".to_owned(), 1, 3),
            (StructureKind::Class, "enum State".to_owned(), 0, 6),
            (StructureKind::Variable, "Ready".to_owned(), 1, 7),
            (StructureKind::Interface, "trait Render".to_owned(), 0, 10),
            (StructureKind::TypeAlias, "type Output".to_owned(), 1, 11),
            (StructureKind::Method, "fn draw".to_owned(), 1, 12),
            (
                StructureKind::Class,
                "impl Render for Point<T>".to_owned(),
                0,
                15
            ),
            (StructureKind::TypeAlias, "type Output".to_owned(), 1, 16),
            (StructureKind::Method, "fn draw".to_owned(), 1, 17),
            (
                StructureKind::Function,
                "macro_rules! make_pt".to_owned(),
                0,
                25
            ),
            (StructureKind::Variable, "const MAX".to_owned(), 0, 26),
        ]
    );
    assert_eq!(doc.definitions.get("Point").map(Vec::len), Some(2));
}

#[test]
fn go_highlighting_and_structure() {
    let source = [
        "//go:build linux",
        "// normal comment",
        "package server",
        "",
        "const (",
        "    _ = iota",
        "    DefaultPort = 8080",
        ")",
        "",
        "type Handler interface {",
        "    Serve(port int) error",
        "}",
        "",
        "type Server struct {",
        "    Handler",
        "    Addr string `json:\"addr\"`",
        "}",
        "",
        "type Port = int",
        "",
        "func NewServer(addr string) *Server { return nil }",
        "func (s *Server) Serve(port int) error { return nil }",
    ]
    .join("\n");

    let doc = go_language().parse_document(&source, Some("server.go"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "//go:build"),
        vec![TokenClass::Keyword]
    );
    assert_eq!(classes_of(&doc.lines, "linux"), vec![TokenClass::Keyword]);
    assert_eq!(
        classes_of(&doc.lines, "// normal comment"),
        vec![TokenClass::Comment]
    );
    assert_eq!(
        classes_of(&doc.lines, "NewServer"),
        vec![TokenClass::FunctionName]
    );

    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Object, "package server".to_owned(), 0, 2),
            (StructureKind::Variable, "const _".to_owned(), 0, 5),
            (
                StructureKind::Variable,
                "const DefaultPort".to_owned(),
                0,
                6
            ),
            (StructureKind::Interface, "type Handler".to_owned(), 0, 9),
            (StructureKind::Method, "func Serve".to_owned(), 1, 10),
            (StructureKind::Class, "type Server".to_owned(), 0, 13),
            (StructureKind::Variable, "Handler".to_owned(), 1, 14),
            (StructureKind::Variable, "Addr".to_owned(), 1, 15),
            (StructureKind::TypeAlias, "type Port".to_owned(), 0, 18),
            (StructureKind::Function, "func NewServer".to_owned(), 0, 20),
            (
                StructureKind::Method,
                "func (*Server) Serve".to_owned(),
                0,
                21
            ),
        ]
    );
    // Blank identifier `_` is not indexed as a definition.
    assert!(!doc.definitions.contains_key("_"));
    assert!(doc.definitions.contains_key("DefaultPort"));
}

#[test]
fn c_cpp_cuda_and_header_highlighting_and_structure() {
    // 1. C
    let c_src = [
        "/** Doc comment. */",
        "#define MAX_BUF 64",
        "#define SQR(x) ((x) * (x))",
        "typedef struct node { struct node *next; } node_t;",
        "int (*handler)(int);",
        "int process(struct node *this) {",
        "  int template = MAX_BUF;",
        "  return SQR(template);",
        "}",
    ]
    .join("\n");
    let c_doc = c_language().parse_document(&c_src, Some("main.c"), false);
    assert_eq!(verbatim(&c_doc.lines), c_src);
    assert_eq!(
        classes_of(&c_doc.lines, "/** Doc comment. */"),
        vec![TokenClass::DocComment]
    );
    assert_eq!(classes_of(&c_doc.lines, "template"), vec![TokenClass::Binding, TokenClass::Identifier]);
    assert_eq!(
        outline(&c_doc),
        vec![
            (StructureKind::Variable, "#define MAX_BUF".to_owned(), 0, 1),
            (StructureKind::Function, "#define SQR()".to_owned(), 0, 2),
            (StructureKind::Class, "struct node".to_owned(), 0, 3),
            (StructureKind::Variable, "next".to_owned(), 1, 3),
            (StructureKind::TypeAlias, "typedef node_t".to_owned(), 0, 3),
            (StructureKind::Variable, "handler".to_owned(), 0, 4),
            (StructureKind::Function, "process()".to_owned(), 0, 5),
        ]
    );

    // 2. C++
    let cpp_src = [
        "namespace net::v2 {",
        "template <typename T>",
        "class Box {",
        " public:",
        "  explicit Box(T v);",
        "  operator bool() const;",
        " private:",
        "  T value_;",
        "};",
        "using IntBox = Box<int>;",
        "template <typename T>",
        "Box<T>::operator bool() const { return true; }",
        "TEST_F(BoxTest, Basic) {}",
        "}",
    ]
    .join("\n");
    let cpp_doc = cpp_language().parse_document(&cpp_src, Some("box.cpp"), false);
    assert_eq!(verbatim(&cpp_doc.lines), cpp_src);
    assert_eq!(
        classes_of(&cpp_doc.lines, "namespace"),
        vec![TokenClass::StorageKeyword]
    );
    assert_eq!(
        outline(&cpp_doc),
        vec![
            (StructureKind::Object, "namespace net::v2".to_owned(), 0, 0),
            (StructureKind::Class, "class Box".to_owned(), 1, 1),
            (StructureKind::Method, "Box()".to_owned(), 2, 4),
            (StructureKind::Method, "operator bool()".to_owned(), 2, 5),
            (StructureKind::Variable, "value_".to_owned(), 2, 7),
            (StructureKind::TypeAlias, "using IntBox".to_owned(), 1, 9),
            (
                StructureKind::Method,
                "Box<T>::operator bool()".to_owned(),
                1,
                10
            ),
            (
                StructureKind::Function,
                "TEST_F(BoxTest, Basic)".to_owned(),
                1,
                12
            ),
        ]
    );
    assert!(cpp_doc.definitions.contains_key("v2"));
    assert_eq!(cpp_doc.definitions.get("operator bool").map(Vec::len), Some(2));

    // 3. CUDA
    let cuda_src = [
        "__global__ void saxpy(int n, float* y) {",
        "  __shared__ float tile[32];",
        "}",
        "struct Vec2 { __host__ __device__ float norm() const; };",
    ]
    .join("\n");
    let cuda_doc = cuda_language().parse_document(&cuda_src, Some("saxpy.cu"), false);
    assert_eq!(
        classes_of(&cuda_doc.lines, "__global__"),
        vec![TokenClass::Keyword]
    );
    assert_eq!(
        classes_of(&cuda_doc.lines, "__shared__"),
        vec![TokenClass::Keyword]
    );
    assert_eq!(
        outline(&cuda_doc),
        vec![
            (StructureKind::Function, "saxpy()".to_owned(), 0, 0),
            (StructureKind::Class, "struct Vec2".to_owned(), 0, 3),
            (StructureKind::Method, "norm()".to_owned(), 1, 3),
        ]
    );

    // 4. C-family header
    let hdr_src = "#ifndef H_\n#define H_\nstruct forward_only;\nclass Guard { Guard(); };\n#endif\n";
    let hdr_doc = c_family_header_language().parse_document(hdr_src, Some("guard.h"), false);
    assert_eq!(
        outline(&hdr_doc),
        vec![
            (StructureKind::Variable, "#define H_".to_owned(), 0, 1),
            (StructureKind::Class, "class Guard".to_owned(), 0, 3),
            (StructureKind::Method, "Guard()".to_owned(), 1, 3),
        ]
    );
}

#[test]
fn shell_highlighting_structure_and_backtick_short_comments() {
    let sh = shell_language();
    let source = [
        "#!/usr/bin/env bash",
        "log() { echo \"$*\" >&2; }",
        "function main {",
        "  helper() { return 0; }",
        "  cat <<EOF",
        "hello $USER",
        "EOF",
        "  cat <<'RAW'",
        "literal $USER",
        "RAW",
        "}",
    ]
    .join("\n");

    let doc = sh.parse_document(&source, Some("run.sh"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(classes_of(&doc.lines, "return"), vec![TokenClass::ControlKeyword]);
    assert_eq!(classes_of(&doc.lines, "USER"), vec![TokenClass::PropertyName]);
    assert_eq!(
        classes_of(&doc.lines, "literal $USER"),
        vec![TokenClass::String]
    );
    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Function, "log()".to_owned(), 0, 1),
            (StructureKind::Function, "function main".to_owned(), 0, 2),
            (StructureKind::Function, "helper()".to_owned(), 1, 3),
        ]
    );

    // Backtick command substitution short comments vs `$(...)` and plain comments.
    let bt_lines = sh.highlight_lines("echo `echo a # b`; run 1", None, false);
    assert_eq!(classes_of(&bt_lines, "# b"), vec![TokenClass::Comment]);
    assert_eq!(classes_of(&bt_lines, "run"), vec![TokenClass::CallName]);

    let escaped_bt = sh.highlight_lines("echo `echo a # b \\` c` d; run 1", None, false);
    assert_eq!(
        classes_of(&escaped_bt, "# b \\` c"),
        vec![TokenClass::Comment]
    );
    assert_eq!(classes_of(&escaped_bt, "run"), vec![TokenClass::CallName]);

    // Negative: inside `$(...)`, a comment runs to the end of the line.
    let dollar_paren = sh.highlight_lines("echo $(echo a # b); run 1", None, false);
    assert_eq!(
        classes_of(&dollar_paren, "# b); run 1"),
        vec![TokenClass::Comment]
    );
    assert!(classes_of(&dollar_paren, "run").is_empty());

    // Negative: outside backticks, backticks inside a comment do not end it.
    let plain_comment = sh.highlight_lines("echo a # use `make`; run 1", None, false);
    assert_eq!(
        classes_of(&plain_comment, "# use `make`; run 1"),
        vec![TokenClass::Comment]
    );
}

#[test]
fn shell_glob_patterns_with_quotes_and_extended_globs() {
    let sh = shell_language();
    for pattern in [
        "*.@(c|h)",
        "x@(c)",
        "*.tar.+(gz|bz2)",
        "*.!(c)",
        "a+(b)",
        "a!(b)",
        "*\\)*",
        "*\\]*",
        "*\\}*",
        "*\\|*",
        "[123456789]*' '[123456789]*",
        "a*' 'b*",
        "[' ']*",
        "+([0-9])' 'x",
        "@(a|'b c')",
        "a*'x'b*'y'c*",
        "a*$'it\\'s'b*",
        "a*'x\\'b*",
        "a\\'b*",
        "a*\\\\'b c'",
        "[12]*x[12]*",
    ] {
        let source = format!("case $a in\n  {pattern})\n    ;;\nesac\n[[ $a == {pattern} ]]\nrun 1\n");
        let lines = sh.highlight_lines(&source, None, false);
        assert_eq!(verbatim(&lines), source);
        assert_eq!(classes_of(&lines, pattern), vec![TokenClass::Regex], "{pattern}");
        assert_eq!(classes_of(&lines, ";;"), vec![TokenClass::Punctuation], "{pattern}");
        assert_eq!(classes_of(&lines, "esac"), vec![TokenClass::ControlKeyword], "{pattern}");
        assert_eq!(classes_of(&lines, "]"), vec![TokenClass::Bracket], "{pattern}");
        assert_eq!(classes_of(&lines, "run"), vec![TokenClass::CallName], "{pattern}");
    }

    // Negative: a single-quoted string outside a glob is still a string.
    let lines = sh.highlight_lines("case $a in\n  'a b') ;;\nesac\necho 'c d'\n", None, false);
    assert_eq!(classes_of(&lines, "'a b'"), vec![TokenClass::String]);
    assert_eq!(classes_of(&lines, "'c d'"), vec![TokenClass::String]);
    assert_eq!(classes_of(&lines, "esac"), vec![TokenClass::ControlKeyword]);

    // Negative: without an extended glob, a pattern such as `*.$ext` is a word
    // and its variable keeps its own highlighting. An escaped parenthesis does
    // not start an extended glob, and an escaped `*` is not a glob character.
    // A `|` after an escaped bracket still separates alternatives.
    let lines = sh.highlight_lines(
        "case $a in\n  *\\[x\\]|y|*.$ext|*.c|x.\\(|*.\\(x\\)|a\\*b) ;;\nesac\n[[ $a == *.c ]]\nrun 1\n",
        None,
        false,
    );
    assert_eq!(classes_of(&lines, "ext"), vec![TokenClass::PropertyName]);
    assert!(classes_of(&lines, "*.$ext").is_empty());
    assert_eq!(classes_of(&lines, "*\\[x\\]"), vec![TokenClass::Regex]);
    for word in ["*.c", "x.\\(", "*.\\(x\\)", "a\\*b"] {
        assert_eq!(classes_of(&lines, word), vec![TokenClass::Plain], "{word}");
    }
    assert_eq!(classes_of(&lines, "esac"), vec![TokenClass::ControlKeyword]);
    assert_eq!(classes_of(&lines, "run"), vec![TokenClass::CallName]);
}

#[test]
fn toml_highlighting_and_structure() {
    let source = [
        "# Cargo manifest",
        "[package]",
        "name = \"hixide\"",
        "edition = \"2024\"",
        "inline = { path = \"../local\", optional = true }",
        "",
        "[[bin]]",
        "name = \"hx\"",
    ]
    .join("\n");

    let doc = toml_language().parse_document(&source, Some("Cargo.toml"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "package"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(classes_of(&doc.lines, "true"), vec![TokenClass::Boolean]);

    // Negative: `path` and `optional` inside inline table `{ ... }` are not structure entries.
    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Object, "[package]".to_owned(), 0, 1),
            (StructureKind::Variable, "name".to_owned(), 1, 2),
            (StructureKind::Variable, "edition".to_owned(), 1, 3),
            (StructureKind::Variable, "inline".to_owned(), 1, 4),
            (StructureKind::Object, "[[bin]]".to_owned(), 0, 6),
            (StructureKind::Variable, "name".to_owned(), 1, 7),
        ]
    );
    assert!(!doc.definitions.contains_key("path"));
}

#[test]
fn hcl_highlighting_and_structure() {
    let source = [
        "top_setting = 42",
        "",
        "locals {",
        "  greeting = \"hello ${var.user}\"",
        "}",
        "",
        "resource \"aws_instance\" \"web\" {",
        "  ami = data.aws_ami.ubuntu.id",
        "  ingress {",
        "    port = 443",
        "  }",
        "}",
    ]
    .join("\n");

    let doc = hcl_language().parse_document(&source, Some("main.tf"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "resource"),
        vec![TokenClass::StorageKeyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "ingress"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(classes_of(&doc.lines, "var"), vec![TokenClass::Keyword]);
    assert_eq!(classes_of(&doc.lines, "data"), vec![TokenClass::Keyword]);
    assert_eq!(
        classes_of(&doc.lines, "user"),
        vec![TokenClass::Identifier]
    );

    // Negative: `ami` and `port` inside `resource`/`ingress` blocks are not definitions.
    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Variable, "top_setting".to_owned(), 0, 0),
            (StructureKind::Object, "locals".to_owned(), 0, 2),
            (StructureKind::Variable, "greeting".to_owned(), 1, 3),
            (
                StructureKind::Object,
                "resource \"aws_instance\" \"web\"".to_owned(),
                0,
                6
            ),
            (StructureKind::Object, "ingress".to_owned(), 1, 8),
        ]
    );
    assert!(doc.definitions.contains_key("web"));
    assert!(doc.definitions.contains_key("greeting"));
    assert!(!doc.definitions.contains_key("ami"));
}

#[test]
fn swift_highlighting_and_structure() {
    let source = [
        "/// Service docs.",
        "let globalLimit = 10",
        "",
        "protocol Fetcher {",
        "    func fetch(id: Int) async throws -> String",
        "}",
        "",
        "@MainActor",
        "final class Client: Fetcher {",
        "    var endpoint = \"https://example.com\"",
        "    init() {}",
        "    func fetch(id: Int) async throws -> String {",
        "        let local = \"\\(endpoint)/\\(id)\"",
        "        defer { _ = local }",
        "        return local",
        "    }",
        "}",
        "",
        "typealias ClientID = String",
        "func makeClient() -> Client { Client() }",
    ]
    .join("\n");

    let doc = swift_language().parse_document(&source, Some("Client.swift"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "/// Service docs."),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&doc.lines, "MainActor"),
        vec![TokenClass::CallName]
    );
    assert_eq!(
        classes_of(&doc.lines, "defer"),
        vec![TokenClass::ControlKeyword]
    );

    // Negative: `let local` inside `func fetch` is not a structure entry.
    assert_eq!(
        outline(&doc),
        vec![
            (
                StructureKind::Variable,
                "let globalLimit".to_owned(),
                0,
                1
            ),
            (
                StructureKind::Interface,
                "protocol Fetcher".to_owned(),
                0,
                3
            ),
            (StructureKind::Method, "func fetch".to_owned(), 1, 4),
            (StructureKind::Class, "class Client".to_owned(), 0, 7),
            (StructureKind::Variable, "var endpoint".to_owned(), 1, 9),
            (StructureKind::Method, "init".to_owned(), 1, 10),
            (StructureKind::Method, "func fetch".to_owned(), 1, 11),
            (
                StructureKind::TypeAlias,
                "typealias ClientID".to_owned(),
                0,
                18
            ),
            (
                StructureKind::Function,
                "func makeClient".to_owned(),
                0,
                19
            ),
        ]
    );
    assert!(!doc.definitions.contains_key("local"));
}

#[test]
fn kotlin_highlighting_structure_and_insignificant_line_breaks() {
    let source = [
        "/** Store docs. */",
        "val topGreeting = \"hi\"",
        "",
        "sealed interface Event",
        "",
        "data class Store(val id: Int, tag: String) {",
        "    init {}",
        "    constructor() : this(0, \"\")",
        "    fun load(): Int {",
        "        val localOnly = 1",
        "        return try { localOnly }",
        "        catch (e: IllegalStateException) { val u = \"https://example.com\" }",
        "        catch (e: Exception) { 0 }",
        "        finally { println(id) }",
        "    }",
        "    companion object Factory { const val MAX = 5 }",
        "}",
        "",
        "fun commentBrace() {",
        "    try { println(1) } // {}",
        "    catch (e: Exception) { println(2) }",
        "}",
        "",
        "typealias StoreId = Int",
    ]
    .join("\n");

    let doc = kotlin_language().parse_document(&source, Some("Store.kt"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "/** Store docs. */"),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&doc.lines, "catch"),
        vec![TokenClass::ControlKeyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "finally"),
        vec![TokenClass::ControlKeyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "// {}"),
        vec![TokenClass::Comment]
    );

    // Negative: `tag: String` (no `val`/`var`) and `localOnly` (inside method) are excluded.
    assert_eq!(
        outline(&doc),
        vec![
            (
                StructureKind::Variable,
                "val topGreeting".to_owned(),
                0,
                1
            ),
            (
                StructureKind::Interface,
                "sealed interface Event".to_owned(),
                0,
                3
            ),
            (StructureKind::Class, "data class Store".to_owned(), 0, 5),
            (StructureKind::Variable, "val id".to_owned(), 1, 5),
            (StructureKind::Method, "init".to_owned(), 1, 6),
            (StructureKind::Method, "constructor".to_owned(), 1, 7),
            (StructureKind::Method, "fun load".to_owned(), 1, 8),
            (
                StructureKind::Class,
                "companion object Factory".to_owned(),
                1,
                15
            ),
            (StructureKind::Variable, "val MAX".to_owned(), 2, 15),
            (
                StructureKind::Function,
                "fun commentBrace".to_owned(),
                0,
                18
            ),
            (
                StructureKind::TypeAlias,
                "typealias StoreId".to_owned(),
                0,
                23
            ),
        ]
    );
    assert!(!doc.definitions.contains_key("tag"));
    assert!(!doc.definitions.contains_key("localOnly"));
    assert!(doc.definitions.contains_key("Factory"));
}

#[test]
fn css_highlighting_and_structure() {
    let source = [
        "@import \"base.css\";",
        "@property --accent {",
        "  syntax: \"<color>\";",
        "  inherits: true;",
        "}",
        ":root {",
        "  --gap: 8px;",
        "  font: 14px/1.5 sans-serif;",
        "}",
        "@media (min-width: 600px) {",
        "  .card /* comment */ > #hero {",
        "    background: url(hero.svg);",
        "    padding: var(--gap);",
        "  }",
        "}",
    ]
    .join("\n");

    let doc = css_language().parse_document(&source, Some("app.css"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(classes_of(&doc.lines, "14px/1.5"), vec![TokenClass::Number]);
    assert_eq!(
        classes_of(&doc.lines, "hero.svg"),
        vec![TokenClass::String]
    );
    assert_eq!(
        classes_of(&doc.lines, "--gap"),
        vec![TokenClass::PropertyName, TokenClass::Identifier]
    );

    assert_eq!(
        outline(&doc),
        vec![
            (
                StructureKind::Import,
                "@import \"base.css\"".to_owned(),
                0,
                0
            ),
            (
                StructureKind::Variable,
                "@property --accent".to_owned(),
                0,
                1
            ),
            (StructureKind::Object, ":root".to_owned(), 0, 5),
            (StructureKind::Variable, "--gap".to_owned(), 1, 6),
            (
                StructureKind::Control,
                "@media (min-width: 600px)".to_owned(),
                0,
                9
            ),
            (StructureKind::Object, ".card > #hero".to_owned(), 1, 10),
        ]
    );
    assert!(doc.definitions.contains_key("--accent"));
    assert!(doc.definitions.contains_key("--gap"));
    assert!(!doc.definitions.contains_key("font"));
}

#[test]
fn html_highlighting_structure_and_embedded_stretches() {
    struct MockScriptLang {
        id: &'static str,
        keyword: &'static str,
        kw_cls: TokenClass,
    }

    static MOCK_META: LanguageMetadata = LanguageMetadata {
        extensions: &[],
        filenames: &[],
        filename_patterns: &[],
        aliases: &[],
        interpreters: &[],
        signatures: &[],
        shared_extensions: &[],
    };

    fn color_mock(text: &str, keyword: &str, kw_cls: TokenClass) -> Vec<Line> {
        text.split('\n')
            .map(|raw| {
                let mut spans = Vec::new();
                let mut col = 0usize;
                let mut idx = 0usize;
                let bytes = raw.as_bytes();
                while idx < bytes.len() {
                    if raw[idx..].starts_with(keyword) {
                        spans.push(Span::simple(col, keyword, kw_cls));
                        col += keyword.chars().count();
                        idx += keyword.len();
                    } else if bytes[idx] == b'"' {
                        let end = raw[idx + 1..]
                            .find('"')
                            .map_or(raw.len(), |p| idx + 1 + p + 1);
                        let seg = &raw[idx..end];
                        spans.push(Span::simple(col, seg, TokenClass::String));
                        col += seg.chars().count();
                        idx = end;
                    } else if bytes[idx].is_ascii_digit() {
                        let mut end = idx + 1;
                        while end < bytes.len() && bytes[end].is_ascii_digit() {
                            end += 1;
                        }
                        let seg = &raw[idx..end];
                        spans.push(Span::simple(col, seg, TokenClass::Number));
                        col += seg.chars().count();
                        idx = end;
                    } else {
                        let ch = raw[idx..].chars().next().expect("valid UTF-8");
                        let cls = if ch.is_whitespace() {
                            TokenClass::Whitespace
                        } else {
                            TokenClass::Plain
                        };
                        let mut s = String::new();
                        s.push(ch);
                        spans.push(Span::simple(col, s, cls));
                        col += 1;
                        idx += ch.len_utf8();
                    }
                }
                Line::with_spans(raw, spans)
            })
            .collect()
    }

    impl Language for MockScriptLang {
        fn id(&self) -> &str {
            self.id
        }
        fn metadata(&self) -> &LanguageMetadata {
            &MOCK_META
        }
        fn parse_document(&self, text: &str, _f: Option<&str>, _m: bool) -> Document {
            let lines = self.highlight_lines(text, None, false);
            Document {
                text: Arc::from(text),
                lines,
                structure: Vec::new(),
                flat_structure: Vec::new(),
                definitions: Default::default(),
            }
        }
        fn highlight_lines(&self, text: &str, _f: Option<&str>, _m: bool) -> Vec<Line> {
            color_mock(text, self.keyword, self.kw_cls)
        }
        fn create_highlighter(&self, text: &str, _f: Option<&str>) -> Box<dyn Highlighter> {
            let kw = self.keyword;
            let cls = self.kw_cls;
            Box::new(RecoloringHighlighter::new(text, move |s| {
                color_mock(s, kw, cls)
            }))
        }
        fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<crate::model::StructureNode> {
            crate::diffremap::remap_structure(ctx)
        }
    }

    let js_mock: Arc<dyn Language> = Arc::new(MockScriptLang {
        id: "typescript",
        keyword: "const",
        kw_cls: TokenClass::StorageKeyword,
    });
    let json_mock: Arc<dyn Language> = Arc::new(MockScriptLang {
        id: "json",
        keyword: "imports",
        kw_cls: TokenClass::PropertyName,
    });

    html::with_test_host_lookup(
        move |name| match name {
            "typescript" => Some(js_mock.clone()),
            "json" => Some(json_mock.clone()),
            "css" => Some(css_language()),
            _ => None,
        },
        || {
            let source = [
                "<!DOCTYPE html>",
                "<html lang=\"en\">",
                "<head>",
                "  <style>p.lead { color: red; }</style>",
                "  <style type=\"text/less\">p.ignored { color: blue; }</style>",
                "  <script type=\"module\">const count = 42;</script>",
                "  <script type=\"importmap\">{\"imports\": 7}</script>",
                "  <script type=\"\u{00a0}text/javascript\">const skipped = 9;</script>",
                "</head>",
                "<body id=\"main\">",
                "  <a id=\"u&amp;v\" onclick=\"const x = &quot;hi&quot;;\" style=\"margin: 4px\">Go</a>",
                "  <p id=\"&varphiZ x&notin y&ltimeout\" title=\"const plain\"></p>",
                "</body>",
                "</html>",
            ]
            .join("\n");

            let html_lang = html_language();
            let doc = html_lang.parse_document(&source, Some("index.html"), false);
            assert_eq!(verbatim(&doc.lines), source);

            // CSS `<style>` colored, `<style type="text/less">` left plain.
            assert_eq!(
                classes_of(&doc.lines, ".lead"),
                vec![TokenClass::InterfaceName]
            );
            assert_eq!(
                classes_of(&doc.lines, "p.ignored"),
                vec![TokenClass::Plain]
            );

            // JS `<script type="module">` colored, non-ASCII NBSP `<script type="\u00a0...">` left plain.
            assert_eq!(
                classes_of(&doc.lines, "42"),
                vec![TokenClass::Number]
            );
            assert_eq!(
                classes_of(&doc.lines, "skipped"),
                vec![TokenClass::Plain]
            );

            // JSON `<script type="importmap">` colored.
            assert_eq!(classes_of(&doc.lines, "7"), vec![TokenClass::Number]);

            // Event handler character references decoded for coloring, `style` attribute colored,
            // and non-event `title="const plain"` kept as plain markup string.
            assert_eq!(
                classes_of(&doc.lines, "&quot;hi&quot;"),
                vec![TokenClass::String]
            );
            assert_eq!(
                classes_of(&doc.lines, "margin"),
                vec![TokenClass::PropertyName]
            );
            assert_eq!(classes_of(&doc.lines, "4px"), vec![TokenClass::Number]);
            assert_eq!(
                classes_of(&doc.lines, "\"const plain\""),
                vec![TokenClass::String]
            );

            assert_eq!(
                outline(&doc),
                vec![
                    (StructureKind::Object, "html".to_owned(), 0, 1),
                    (StructureKind::Object, "head".to_owned(), 1, 2),
                    (StructureKind::Object, "style".to_owned(), 2, 3),
                    (StructureKind::Object, "style".to_owned(), 2, 4),
                    (StructureKind::Object, "script".to_owned(), 2, 5),
                    (StructureKind::Object, "script".to_owned(), 2, 6),
                    (StructureKind::Object, "script".to_owned(), 2, 7),
                    (StructureKind::Object, "body main".to_owned(), 1, 9),
                    (StructureKind::Object, "a u&v".to_owned(), 2, 10),
                    (
                        StructureKind::Object,
                        "p &varphiZ x&notin y&ltimeout".to_owned(),
                        2,
                        11
                    ),
                ]
            );

            // Incremental editing over embedded HTML stretches matches fresh highlight.
            let mut hl = html_lang.create_highlighter(&source, Some("index.html"));
            let edited = source.replace("margin: 4px", "margin: 8px; --gap: 2px");
            let updated = hl.update(&edited).to_vec();
            assert_eq!(verbatim(&updated), edited);
            assert_eq!(
                updated,
                html_lang.highlight_lines(&edited, Some("index.html"), false)
            );
        },
    );
}

#[test]
fn pascal_highlighting_and_structure() {
    let source = [
        "{$mode objfpc}",
        "/// Unit documentation.",
        "unit Geometry;",
        "",
        "interface",
        "",
        "const",
        "  MaxShapes = $FF;",
        "",
        "type",
        "  IShape = interface",
        "    function Area: Double;",
        "  end;",
        "",
        "  TPoint = record",
        "    X, Y: Double;",
        "  end;",
        "",
        "  TCircle = class(TInterfacedObject, IShape)",
        "  private",
        "    FRadius: Double;",
        "  public",
        "    constructor Create(ARadius: Double);",
        "    destructor Destroy; override;",
        "    function Area: Double;",
        "    property Radius: Double read FRadius;",
        "  end;",
        "",
        "var",
        "  GlobalCount: Integer;",
        "",
        "function MakeUnitCircle: TCircle;",
        "",
        "implementation",
        "",
        "constructor TCircle.Create(ARadius: Double);",
        "begin",
        "  FRadius := ARadius;",
        "end;",
        "",
        "destructor TCircle.Destroy;",
        "begin",
        "  inherited Destroy;",
        "end;",
        "",
        "function TCircle.Area: Double;",
        "var",
        "  LocalScale: Double;",
        "begin",
        "  LocalScale := 3.14159;",
        "  if FRadius <= 0.0 then",
        "    Exit;",
        "  Result := LocalScale * FRadius * FRadius;",
        "end;",
        "",
        "function MakeUnitCircle: TCircle;",
        "begin",
        "  Result := TCircle.Create(1.0);",
        "end;",
        "",
        "end.",
    ]
    .join("\n");

    let pas = pascal_language();
    let doc = pas.parse_document(&source, Some("Geometry.pas"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "{$mode"),
        vec![TokenClass::Keyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "objfpc}"),
        vec![TokenClass::Keyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "/// Unit documentation."),
        vec![TokenClass::DocComment]
    );
    assert_eq!(classes_of(&doc.lines, "$FF"), vec![TokenClass::Number]);
    assert_eq!(
        classes_of(&doc.lines, "Geometry"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(
        classes_of(&doc.lines, "Double"),
        vec![TokenClass::TypeKeyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "ARadius"),
        vec![TokenClass::Parameter, TokenClass::Identifier]
    );
    assert_eq!(
        classes_of(&doc.lines, "Exit"),
        vec![TokenClass::ControlKeyword]
    );
    assert_eq!(classes_of(&doc.lines, ":="), vec![TokenClass::Operator]);

    // Negative: `LocalScale` declared inside `TCircle.Area` is local and excluded from structure.
    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Object, "unit Geometry".to_owned(), 0, 2),
            (StructureKind::Variable, "const MaxShapes".to_owned(), 1, 7),
            (StructureKind::Interface, "interface IShape".to_owned(), 1, 10),
            (StructureKind::Method, "function Area".to_owned(), 2, 11),
            (StructureKind::Class, "record TPoint".to_owned(), 1, 14),
            (StructureKind::Variable, "X, Y".to_owned(), 2, 15),
            (StructureKind::Class, "class TCircle".to_owned(), 1, 18),
            (StructureKind::Variable, "FRadius".to_owned(), 2, 20),
            (StructureKind::Method, "constructor Create".to_owned(), 2, 22),
            (StructureKind::Method, "destructor Destroy".to_owned(), 2, 23),
            (StructureKind::Method, "function Area".to_owned(), 2, 24),
            (StructureKind::Variable, "property Radius".to_owned(), 2, 25),
            (StructureKind::Variable, "var GlobalCount".to_owned(), 1, 29),
            (
                StructureKind::Function,
                "function MakeUnitCircle".to_owned(),
                1,
                31
            ),
            (
                StructureKind::Method,
                "constructor TCircle.Create".to_owned(),
                1,
                35
            ),
            (
                StructureKind::Method,
                "destructor TCircle.Destroy".to_owned(),
                1,
                40
            ),
            (
                StructureKind::Method,
                "function TCircle.Area".to_owned(),
                1,
                45
            ),
            (
                StructureKind::Function,
                "function MakeUnitCircle".to_owned(),
                1,
                55
            ),
        ]
    );
    assert!(doc.definitions.contains_key("TCircle"));
    assert!(doc.definitions.contains_key("MakeUnitCircle"));
    assert!(!doc.definitions.contains_key("LocalScale"));
}

#[test]
fn dart_highlighting_and_structure() {
    let source = [
        "#!/usr/bin/env dart",
        "/// Geometry library.",
        "// Implementation note.",
        "typedef Metric = double Function(Point);",
        "",
        "mixin Measurable {",
        "  double measure();",
        "}",
        "",
        "enum Axis {",
        "  horizontal,",
        "  vertical;",
        "  bool get isVertical => this == Axis.vertical;",
        "}",
        "",
        "class Point with Measurable {",
        "  final double x;",
        "  final double y;",
        "  const Point(this.x, this.y);",
        "  factory Point.origin() => const Point(0.0, 0.0);",
        "  @override",
        "  double measure() {",
        "    final localSum = x + y;",
        "    return localSum;",
        "  }",
        "  Point operator +(Point other) => Point(x + other.x, y + other.y);",
        "}",
        "",
        "extension PointFormatting on Point {",
        "  String describe() => '(${x}, $y)';",
        "}",
        "",
        "double distanceFromOrigin(Point p) => p.measure();",
    ]
    .join("\n");

    let dart = dart_language();
    let doc = dart.parse_document(&source, Some("geometry.dart"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "#!/usr/bin/env dart"),
        vec![TokenClass::Comment]
    );
    assert_eq!(
        classes_of(&doc.lines, "/// Geometry library."),
        vec![TokenClass::DocComment]
    );
    assert_eq!(
        classes_of(&doc.lines, "// Implementation note."),
        vec![TokenClass::Comment]
    );
    assert_eq!(
        classes_of(&doc.lines, "Metric"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(
        classes_of(&doc.lines, "double"),
        vec![TokenClass::TypeKeyword]
    );
    assert_eq!(
        classes_of(&doc.lines, "override"),
        vec![TokenClass::CallName]
    );
    assert_eq!(
        classes_of(&doc.lines, "distanceFromOrigin"),
        vec![TokenClass::FunctionName]
    );

    // Negative: `localSum` inside `Point.measure()` is local and not in structure.
    assert_eq!(
        outline(&doc),
        vec![
            (
                StructureKind::TypeAlias,
                "typedef Metric".to_owned(),
                0,
                3
            ),
            (
                StructureKind::Interface,
                "mixin Measurable".to_owned(),
                0,
                5
            ),
            (StructureKind::Method, "measure()".to_owned(), 1, 6),
            (StructureKind::Class, "enum Axis".to_owned(), 0, 9),
            (StructureKind::Variable, "horizontal".to_owned(), 1, 10),
            (StructureKind::Variable, "vertical".to_owned(), 1, 11),
            (StructureKind::Method, "get isVertical".to_owned(), 1, 12),
            (StructureKind::Class, "class Point".to_owned(), 0, 15),
            (StructureKind::Variable, "x".to_owned(), 1, 16),
            (StructureKind::Variable, "y".to_owned(), 1, 17),
            (StructureKind::Method, "const Point()".to_owned(), 1, 18),
            (
                StructureKind::Method,
                "factory Point.origin()".to_owned(),
                1,
                19
            ),
            (StructureKind::Method, "measure()".to_owned(), 1, 21),
            (StructureKind::Method, "operator +".to_owned(), 1, 25),
            (
                StructureKind::Class,
                "extension PointFormatting".to_owned(),
                0,
                28
            ),
            (StructureKind::Method, "describe()".to_owned(), 1, 29),
            (
                StructureKind::Function,
                "distanceFromOrigin()".to_owned(),
                0,
                32
            ),
        ]
    );
    assert!(doc.definitions.contains_key("Metric"));
    assert!(doc.definitions.contains_key("Point"));
    assert!(doc.definitions.contains_key("origin"));
    assert!(doc.definitions.contains_key("distanceFromOrigin"));
    assert!(!doc.definitions.contains_key("localSum"));
}

#[test]
fn perl_highlighting_and_structure() {
    let source = [
        "#!/usr/bin/env perl",
        "use strict;",
        "use List::Util qw(sum max);",
        "",
        "=head1 NAME",
        "",
        "Geometry - points and circles",
        "",
        "=cut",
        "",
        "package Geometry::Point;",
        "",
        "# Make a point.",
        "sub new {",
        "    my ($class, %args) = @_;",
        "    my $self = { x => $args{x} // 0 };",
        "    return bless $self, $class;",
        "}",
        "",
        "sub describe ($self, $prefix) {",
        "    my $label = \"at $self->{x}\";",
        "    $label =~ s/at/near/g if $label =~ m/^at/i;",
        "    print STDERR <<\"END\";",
        "Point $label",
        "END",
        "    return length($label) + 0x1F;",
        "}",
        "",
        "package Geometry::Circle {",
        "    sub area { my $self = shift; return 3.14 * $self->{r} ** 2 }",
        "}",
        "sub after_block { 1 }",
        "",
        "Geometry::Point->new(x => 1)->describe('p');",
        "__DATA__",
        "my $not_code = 1;",
    ]
    .join("\n");

    let perl = perl_language();
    let doc = perl.parse_document(&source, Some("Geometry.pm"), false);
    assert_eq!(verbatim(&doc.lines), source);
    assert_eq!(
        classes_of(&doc.lines, "#!/usr/bin/env perl"),
        vec![TokenClass::Comment]
    );
    assert_eq!(
        classes_of(&doc.lines, "# Make a point."),
        vec![TokenClass::Comment]
    );
    assert_eq!(classes_of(&doc.lines, "=head1 NAME"), vec![TokenClass::DocComment]);
    assert_eq!(classes_of(&doc.lines, "use"), vec![TokenClass::Keyword]);
    assert_eq!(classes_of(&doc.lines, "List::Util"), vec![TokenClass::TypeName]);
    assert_eq!(classes_of(&doc.lines, "qw(sum max)"), vec![TokenClass::String]);
    assert_eq!(
        classes_of(&doc.lines, "Geometry::Circle"),
        vec![TokenClass::InterfaceName]
    );
    assert_eq!(classes_of(&doc.lines, "sub"), vec![TokenClass::StorageKeyword]);
    assert_eq!(classes_of(&doc.lines, "my"), vec![TokenClass::StorageKeyword]);
    assert_eq!(classes_of(&doc.lines, "return"), vec![TokenClass::ControlKeyword]);
    assert_eq!(classes_of(&doc.lines, "describe"), vec![
        TokenClass::FunctionName,
        TokenClass::CallName,
    ]);
    assert_eq!(classes_of(&doc.lines, "bless"), vec![TokenClass::CallName]);
    assert_eq!(classes_of(&doc.lines, "length"), vec![TokenClass::CallName]);
    assert_eq!(classes_of(&doc.lines, "class"), vec![TokenClass::Binding, TokenClass::Identifier]);
    assert_eq!(classes_of(&doc.lines, "prefix"), vec![TokenClass::Parameter]);
    assert_eq!(classes_of(&doc.lines, "label"), vec![
        TokenClass::Binding,
        TokenClass::Identifier,
    ]);
    assert_eq!(classes_of(&doc.lines, "$"), vec![TokenClass::Punctuation]);
    assert_eq!(classes_of(&doc.lines, "x"), vec![TokenClass::PropertyName]);
    // Variables inside a string keep their own color, and the text around them is string.
    assert_eq!(classes_of(&doc.lines, "\"at "), vec![TokenClass::String]);
    assert_eq!(classes_of(&doc.lines, "Point "), vec![TokenClass::String]);
    assert_eq!(classes_of(&doc.lines, "s/at/"), vec![TokenClass::Regex]);
    assert_eq!(classes_of(&doc.lines, "near"), vec![TokenClass::String]);
    assert_eq!(classes_of(&doc.lines, "m/^at/i"), vec![TokenClass::Regex]);
    assert_eq!(classes_of(&doc.lines, "=~"), vec![TokenClass::Operator]);
    assert_eq!(classes_of(&doc.lines, "*"), vec![TokenClass::Operator]);
    assert_eq!(classes_of(&doc.lines, "%"), vec![TokenClass::Punctuation]);
    assert_eq!(classes_of(&doc.lines, "0x1F"), vec![TokenClass::Number]);
    assert_eq!(classes_of(&doc.lines, "__DATA__"), vec![TokenClass::Keyword]);
    // Text after `__DATA__` is data the program can read, not a comment.
    assert_eq!(
        classes_of(&doc.lines, "my $not_code = 1;"),
        vec![TokenClass::String]
    );

    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Class, "package Geometry::Point".to_owned(), 0, 10),
            (StructureKind::Function, "sub new".to_owned(), 1, 13),
            (StructureKind::Function, "sub describe".to_owned(), 1, 19),
            (StructureKind::Class, "package Geometry::Circle".to_owned(), 1, 28),
            (StructureKind::Function, "sub area".to_owned(), 2, 29),
            (StructureKind::Function, "sub after_block".to_owned(), 1, 31),
        ]
    );
    // `package NAME;` holds the code after it, including the code after a
    // `package NAME { ... }` block, which returns to the earlier package.
    assert_eq!(doc.structure.len(), 1);
    let point = &doc.structure[0];
    assert_eq!((point.start_line, point.end_line, point.end_col), (10, 33, 44));
    assert_eq!(point.children.len(), 4);
    let definition = &doc.definitions["Geometry::Point"][0];
    assert_eq!((definition.end_offset, definition.end_line), (point.end_offset, 33));
    assert_eq!(point.children[2].end_line, 30);
    assert!(doc.definitions.contains_key("describe"));
    assert!(doc.definitions.contains_key("Geometry::Circle"));
    // Negative: lexical variables are not declarations in the structure.
    assert!(!doc.definitions.contains_key("label"));
}

#[test]
fn perl_bindings_calls_and_evaluated_replacements() {
    let source = [
        "for my ($key, $value) (%pairs) { try { die } catch ($error) { warn $error } }",
        "for state $kept (1, 2) { }",
        "for my \\$alias (@refs) { }",
        "my $here = __PACKAGE__ . &helper(1);",
        "sub with_prototype($$) { }",
        "sub with_default ($count = 1) { }",
        "$text =~ s{(\\d+)}{ $1 + offset() }ge;",
        "$text =~ s{(\\d+)}{ $1 + offset() }g;",
    ]
    .join("\n");
    let doc = perl_language().parse_document(&source, Some("bindings.pl"), false);
    assert_eq!(verbatim(&doc.lines), source);
    for name in ["key", "value", "kept", "alias", "here"] {
        assert_eq!(classes_of(&doc.lines, name), vec![TokenClass::Binding], "{name}");
    }
    assert_eq!(
        classes_of(&doc.lines, "error"),
        vec![TokenClass::Binding, TokenClass::Identifier]
    );
    assert_eq!(classes_of(&doc.lines, "pairs"), vec![TokenClass::Identifier]);
    assert_eq!(classes_of(&doc.lines, "__PACKAGE__"), vec![TokenClass::Keyword]);
    assert_eq!(classes_of(&doc.lines, "helper"), vec![TokenClass::CallName]);
    assert_eq!(classes_of(&doc.lines, "($$)"), vec![TokenClass::Punctuation]);
    assert_eq!(classes_of(&doc.lines, "="), vec![TokenClass::Operator]);
    assert_eq!(classes_of(&doc.lines, "count"), vec![TokenClass::Parameter]);

    // With `e`, the replacement is code; without it, the replacement is a string.
    let evaluated = &doc.lines[6];
    let plain = &doc.lines[7];
    assert_eq!(classes_of(std::slice::from_ref(evaluated), "offset"), vec![TokenClass::CallName]);
    assert_eq!(classes_of(std::slice::from_ref(evaluated), "+"), vec![TokenClass::Operator]);
    assert_eq!(
        classes_of(std::slice::from_ref(plain), " + offset() "),
        vec![TokenClass::String]
    );

    // The incremental highlighter colors evaluated replacements the same way.
    let mut hl = perl_language().create_highlighter("", None);
    assert_eq!(hl.update(&source), doc.lines.as_slice());
}

#[test]
fn perl_package_statements_hold_code_to_the_end_of_their_scope() {
    let source = [
        "{",
        "    package Inside;",
        "    sub held { 1 }",
        "}",
        "sub outside { 2 }",
        "package Outer {",
        "    package Inner;",
        "    sub nested { 3 }",
        "}",
        "class Shape;",
        "method area { 0 }",
        "# Drawing follows.",
        "role Drawable;",
        "method draw { 1 }",
    ]
    .join("\n");
    let doc = perl_language().parse_document(&source, Some("scopes.pm"), false);
    assert_eq!(
        outline(&doc),
        vec![
            (StructureKind::Class, "package Inside".to_owned(), 0, 1),
            (StructureKind::Function, "sub held".to_owned(), 1, 2),
            (StructureKind::Function, "sub outside".to_owned(), 0, 4),
            (StructureKind::Class, "package Outer".to_owned(), 0, 5),
            (StructureKind::Class, "package Inner".to_owned(), 1, 6),
            (StructureKind::Function, "sub nested".to_owned(), 2, 7),
            (StructureKind::Class, "class Shape".to_owned(), 0, 9),
            (StructureKind::Method, "method area".to_owned(), 1, 10),
            (StructureKind::Interface, "role Drawable".to_owned(), 0, 12),
            (StructureKind::Method, "method draw".to_owned(), 1, 13),
        ]
    );
    let ends: Vec<usize> = doc.structure.iter().map(|node| node.end_line).collect();
    assert_eq!(ends, vec![2, 4, 8, 10, 13]);
}

#[test]
fn deep_nesting_three_thousand_perl_evaluated_replacements_is_stack_safe() {
    let handle = std::thread::Builder::new()
        .name("deep-perl-replacements".to_owned())
        .stack_size(512 * 1024)
        .spawn(|| {
            let mut source = "1".to_owned();
            for _ in 0..3_000 {
                source = format!("s{{x}}{{{source}}}e");
            }
            let lines = perl_language().highlight_lines(&source, None, false);
            assert_eq!(verbatim(&lines), source);
        })
        .expect("spawn thread");
    handle.join().expect("3,000 nested s///e replacements must not overflow stack");
}

#[test]
fn deep_nesting_fifteen_thousand_python_parens_is_stack_safe() {
    // Run on a constrained 512 KiB stack thread to prove zero call-stack recursion.
    let handle = std::thread::Builder::new()
        .name("deep-python-parens".to_owned())
        .stack_size(512 * 1024)
        .spawn(|| {
            const DEPTH: usize = 15_000;
            let mut source = String::with_capacity(4 + DEPTH * 2 + 2);
            source.push_str("x = ");
            for _ in 0..DEPTH {
                source.push('(');
            }
            source.push('1');
            for _ in 0..DEPTH {
                source.push(')');
            }
            source.push('\n');

            let doc = python_language().parse_document(&source, Some("deep.py"), false);
            assert_eq!(verbatim(&doc.lines), source);
            assert!(doc.structure.is_empty());

            let max_depth = doc.lines[0]
                .spans
                .iter()
                .filter_map(|s| s.bracket_depth())
                .max();
            assert_eq!(max_depth, Some(DEPTH - 1));
            assert_eq!(doc.lines[0].spans.last().and_then(|s| s.bracket_depth()), Some(0));
        })
        .expect("spawn thread");
    handle.join().expect("15,000 nested Python parens must not overflow stack");
}

#[test]
fn deep_nesting_fifteen_hundred_c_structs_is_stack_safe() {
    let handle = std::thread::Builder::new()
        .name("deep-c-structs".to_owned())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            const DEPTH: usize = 1_500;
            let mut source = String::with_capacity(DEPTH * 32);
            for i in 0..DEPTH {
                source.push_str(&format!("struct s{i} {{ "));
            }
            source.push_str("int leaf; ");
            for i in (0..DEPTH).rev() {
                if i == 0 {
                    source.push_str("};\n");
                } else {
                    source.push_str(&format!("}} f{i}; "));
                }
            }

            let doc = c_language().parse_document(&source, Some("deep.c"), false);
            assert_eq!(verbatim(&doc.lines), source);
            assert_eq!(doc.structure.len(), 1);
            assert_eq!(doc.structure[0].label, "struct s0");

            let max_struct_depth = doc
                .flat_structure
                .iter()
                .filter(|n| n.kind == StructureKind::Class)
                .map(|n| n.depth)
                .max();
            assert_eq!(max_struct_depth, Some(DEPTH - 1));

            let struct_count = doc
                .flat_structure
                .iter()
                .filter(|n| n.kind == StructureKind::Class)
                .count();
            assert_eq!(struct_count, DEPTH);
            assert!(doc.definitions.contains_key("s1499"));
            assert!(doc.definitions.contains_key("leaf"));
        })
        .expect("spawn thread");
    handle.join().expect("1,500 nested C structs must not overflow stack");
}

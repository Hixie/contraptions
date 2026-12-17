use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, all_children, collapse_whitespace,
    create_highlighter, descendants_of_type, highlight_lines, named_children, node_text,
    parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

fn is_cuda_qualifier(text: &str) -> bool {
    matches!(
        text,
        "__global__"
            | "__device__"
            | "__host__"
            | "__shared__"
            | "__constant__"
            | "__managed__"
            | "__grid_constant__"
            | "__noinline__"
            | "__forceinline__"
            | "__launch_bounds__"
    )
}

macro_rules! c_query_body {
    () => {
        r###"
((comment) @docComment
  (#match? @docComment "^(///([^/]|$)|//!|/[*][*][^*/]|/[*]!)"))
(comment) @comment

[(string_literal) (char_literal) (system_lib_string)] @string
(number_literal) @number
[(true) (false)] @boolean
(null) @keyword

[
  "#include" "#define" "#if" "#ifdef" "#ifndef" "#elif" "#elifdef"
  "#elifndef" "#else" "#endif" "defined" (preproc_directive)
] @keyword
(preproc_def name: (identifier) @binding)
(preproc_function_def name: (identifier) @functionName)
(preproc_params (identifier) @parameter)

; A type keyword is a name only where the parser recovered from syntax it could
; not read, such as a qualifier a dialect adds before a function's type.
((identifier) @typeKeyword
  (#any-of? @typeKeyword
    "void" "char" "short" "int" "long" "float" "double" "signed" "unsigned"))
((identifier) @keyword
  (#any-of? @keyword "inline" "static" "extern" "const" "volatile"))
[(primitive_type) (sized_type_specifier)] @typeKeyword

; A named type with a body declares its name, and a type name in a declarator
; is the name a typedef declares.
(_ name: (type_identifier) @interfaceName body: (_))
(_ declarator: (type_identifier) @interfaceName)

(function_declarator declarator: [(identifier) (field_identifier)] @functionName)
(call_expression
  function: [
    (identifier) @callName
    (field_expression field: (field_identifier) @callName)
  ])
; A parameter's name, behind up to two pointers or arrays, and a function
; pointer's.
(parameter_declaration
  declarator: [
    (identifier) @parameter
    (_ declarator: (identifier) @parameter)
    (_ declarator: (_ declarator: (identifier) @parameter))
    (function_declarator
      declarator: (parenthesized_declarator
        (pointer_declarator declarator: (identifier) @parameter)))
  ])
; Any other name in a declarator is a value the declaration binds, behind
; however many pointers and arrays.
(_ declarator: (identifier) @binding)
(enumerator name: (identifier) @binding)
[(field_identifier) (statement_identifier)] @propertyName

[
  (storage_class_specifier) (type_qualifier) (attribute_specifier)
  (ms_call_modifier) (ms_pointer_modifier)
] @keyword
[
  "sizeof" "offsetof" "_Alignof" "alignof" "__alignof" "__alignof__"
  "_alignof" "_Alignas" "alignas" "_Generic" "asm" "__asm" "__asm__"
  "__volatile__" "__attribute" "__declspec" "__extension__"
] @keyword
["struct" "union" "enum" "typedef"] @storageKeyword
[
  "if" "else" "for" "while" "do" "switch" "case" "default" "break"
  "continue" "return" "goto"
] @controlKeyword

(conditional_expression ":" @operator)
[
  "!" "!=" "%" "%=" "&" "&&" "&=" "*" "*=" "+" "++" "+=" "-" "--" "-="
  "->" "/" "/=" "<" "<<" "<<=" "<=" "=" "==" ">" ">=" ">>" ">>=" "?" "^"
  "^=" "|" "|=" "||" "~"
] @operator
["(" ")" "[" "]" "{" "}"] @bracket
["," ";" "." ":" "..." "[[" "]]"] @punctuation

(type_identifier) @typeName
(identifier) @identifier
"###
    };
}

const C_QUERY: &str = c_query_body!();

const CPP_HIGHLIGHT_QUERY: &str = concat!(
    r###"
(this) @keyword
(auto) @typeKeyword
(raw_string_literal) @string
(raw_string_literal ["(" ")"] @string)

; CUDA's qualifiers, which the C++ grammar reads as names, and the casts, which
; it reads as calls of templates.
([(type_identifier) (field_identifier) (identifier)] @keyword
  (#match? @keyword "^__(global|device|host|shared|constant|managed|grid_constant|noinline|forceinline|launch_bounds)__$"))
((identifier) @keyword
  (#any-of? @keyword
    "static_cast" "dynamic_cast" "reinterpret_cast" "const_cast"))

(namespace_definition name: (namespace_identifier) @interfaceName)
(nested_namespace_specifier (namespace_identifier) @interfaceName)
(alias_declaration name: (type_identifier) @interfaceName)

; A name qualified by one or two scopes, as in Fd::Close and
; std::chrono::now.
(function_declarator
  declarator: [
    (template_function name: (identifier) @functionName)
    (qualified_identifier
      name: [
        (identifier) @functionName
        (qualified_identifier name: (identifier) @functionName)
      ])
  ])
(destructor_name (identifier) @functionName)
(template_function name: (identifier) @callName)
(template_method name: (field_identifier) @callName)
(call_expression
  function: (qualified_identifier
    name: [
      (identifier) @callName
      (qualified_identifier name: (identifier) @callName)
    ]))
; A reference parameter's name, as in T& x, T&& x, and T*& x.
(parameter_declaration
  declarator: [
    (reference_declarator
      [(identifier) @parameter (_ declarator: (identifier) @parameter)])
    (_ declarator: (reference_declarator (identifier) @parameter))
  ])
(variadic_declarator (identifier) @parameter)
(optional_parameter_declaration
  declarator: [
    (identifier) @parameter
    (_ declarator: (identifier) @parameter)
    (_ declarator: (_ declarator: (identifier) @parameter))
    (reference_declarator (identifier) @parameter)
    (_ declarator: (reference_declarator (identifier) @parameter))
  ])
(structured_binding_declarator (identifier) @binding)
(reference_declarator (identifier) @binding)
(namespace_identifier) @typeName

(linkage_specification "extern" @keyword)
(default_method_clause "default" @keyword)

[(access_specifier) (virtual_specifier)] @keyword
["class" "namespace" "template" "typename" "using" "concept"] @storageKeyword
[
  "virtual" "friend" "explicit" "mutable" "noexcept" "constinit" "consteval"
  "operator" "new" "delete" "requires" "static_assert" "decltype" "inline"
] @keyword
(attribute name: (identifier) @keyword)
["try" "catch" "throw" "co_await" "co_return" "co_yield"] @controlKeyword
(template_argument_list ["<" ">"] @punctuation)
(template_parameter_list ["<" ">"] @punctuation)
[
  "<=>" "->*" ".*" "and" "or" "not" "xor" "bitand" "bitor" "compl" "and_eq"
  "or_eq" "xor_eq" "not_eq"
] @operator
"::" @punctuation
"###,
    c_query_body!()
);

static STRUCTURE_PARENTS: &[&str] = &[
    "translation_unit",
    "declaration_list",
    "linkage_specification",
    "namespace_definition",
    "template_declaration",
    "preproc_if",
    "preproc_ifdef",
    "preproc_elif",
    "preproc_elifdef",
    "preproc_else",
    "declaration",
    "field_declaration",
    "type_definition",
    "struct_specifier",
    "union_specifier",
    "class_specifier",
    "field_declaration_list",
    "friend_declaration",
    "ERROR",
];

fn c_ts_language() -> tree_sitter::Language {
    tree_sitter_c::LANGUAGE.into()
}

fn cpp_ts_language() -> tree_sitter::Language {
    tree_sitter_cpp::LANGUAGE.into()
}

fn is_declarator_wrapper(kind: &str) -> bool {
    matches!(
        kind,
        "init_declarator"
            | "pointer_declarator"
            | "array_declarator"
            | "reference_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator"
    )
}

fn is_nameless(kind: &str) -> bool {
    matches!(kind, "ERROR" | "structured_binding_declarator")
}

fn is_declaration(kind: &str) -> bool {
    matches!(kind, "declaration" | "field_declaration" | "type_definition")
}

fn is_declarator_kind(kind: &str) -> bool {
    is_declarator_wrapper(kind)
        || matches!(
            kind,
            "function_declarator"
                | "identifier"
                | "field_identifier"
                | "type_identifier"
                | "qualified_identifier"
                | "destructor_name"
                | "operator_cast"
        )
}

fn last_named_child(node: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let count = node.named_child_count();
    if count == 0 {
        None
    } else {
        node.named_child((count - 1) as u32)
    }
}

struct Declared<'tree> {
    name: SyntaxNode<'tree>,
    is_function: bool,
}

fn declared<'tree>(declarator: SyntaxNode<'tree>) -> Option<Declared<'tree>> {
    let mut is_function = false;
    let mut current = Some(declarator);
    while let Some(node) = current {
        if is_nameless(node.kind()) {
            return None;
        }
        if node.kind() == "function_declarator" {
            let next = node.child_by_field_name("declarator");
            is_function = match next {
                Some(n) if n.kind() == "parenthesized_declarator" => !named_children(n)
                    .iter()
                    .any(|child| is_declarator_wrapper(child.kind())),
                _ => true,
            };
            current = next;
        } else if is_declarator_wrapper(node.kind()) {
            current = node.child_by_field_name("declarator").or_else(|| {
                named_children(node).into_iter().find(|child| {
                    !child.is_extra()
                        && !child.kind().starts_with("ms_")
                        && child.kind() != "attribute_declaration"
                })
            });
        } else {
            let conversion = own_name(node).kind() == "operator_cast";
            return Some(Declared {
                name: node,
                is_function: is_function || conversion,
            });
        }
    }
    None
}

fn own_name(mut name: SyntaxNode<'_>) -> SyntaxNode<'_> {
    loop {
        if name.kind() == "nested_namespace_specifier" {
            let Some(last) = last_named_child(name) else {
                return name;
            };
            name = last;
        } else if let Some(inner) = name.child_by_field_name("name") {
            name = inner;
        } else {
            return name;
        }
    }
}

fn plain_text(node: SyntaxNode<'_>, end: usize, source: &str) -> String {
    let start = node.start_byte();
    let clamped_end = start.max(end).min(node.end_byte());
    let slice = &source[start..clamped_end];
    if node.child_count() == 0 || (!slice.contains("//") && !slice.contains("/*")) {
        return collapse_whitespace(slice);
    }
    let mut raw = String::new();
    let mut from = start;
    for comment in descendants_of_type(node, &["comment"], None) {
        if comment.start_byte() >= end {
            break;
        }
        if comment.start_byte() > from {
            raw.push_str(&source[from..comment.start_byte()]);
        }
        from = comment.end_byte();
    }
    let final_end = from.max(end).min(node.end_byte());
    if final_end > from {
        raw.push_str(&source[from..final_end]);
    }
    collapse_whitespace(&raw)
}

fn name_text(mut name: SyntaxNode<'_>, source: &str) -> String {
    let mut prefix = String::new();
    while name.kind() == "qualified_identifier"
        && let Some(inner) = name.child_by_field_name("name")
    {
        if let Some(scope) = name.child_by_field_name("scope") {
            prefix.push_str(&plain_text(scope, scope.end_byte(), source));
        }
        prefix.push_str("::");
        name = inner;
    }
    let tail = if name.kind() != "operator_cast" {
        plain_text(name, name.end_byte(), source)
    } else {
        let mut declarator = name.child_by_field_name("declarator");
        while let Some(d) = declarator {
            if d.kind().starts_with("abstract_") && d.kind() != "abstract_function_declarator" {
                declarator = d
                    .child_by_field_name("declarator")
                    .or_else(|| last_named_child(d));
            } else {
                break;
            }
        }
        let end = match declarator {
            Some(d) if d.kind() == "abstract_function_declarator" => d
                .child_by_field_name("parameters")
                .map_or(name.end_byte(), |p| p.start_byte()),
            _ => name.end_byte(),
        };
        plain_text(name, end, source)
    };
    prefix.push_str(&tail);
    prefix
}

fn make_entry<'tree>(
    kind: StructureKind,
    label: String,
    name: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let own = own_name(name);
    let text = name_text(own, source);
    if text.is_empty() {
        return None;
    }
    Some(StructureEntry {
        kind,
        label,
        name: Some(text),
        name_offset: Some(own.start_byte()),
        extent: None,
    })
}

fn with_templates(mut node: SyntaxNode<'_>) -> SyntaxNode<'_> {
    while let Some(parent) = node.parent() {
        if parent.kind() == "template_declaration" {
            node = parent;
        } else {
            break;
        }
    }
    node
}

fn is_member(node: SyntaxNode<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(cur) = parent {
        if cur.kind().starts_with("preproc_") || cur.kind() == "template_declaration" {
            parent = cur.parent();
        } else {
            break;
        }
    }
    parent.is_some_and(|p| p.kind() == "field_declaration_list")
}

fn declaration_entry<'tree>(
    node: SyntaxNode<'tree>,
    declarator: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let found = declared(declarator)?;
    if is_cuda_qualifier(node_text(found.name, source)) {
        return None;
    }
    let text = name_text(found.name, source);
    if node.kind() == "type_definition" {
        return make_entry(
            StructureKind::TypeAlias,
            format!("typedef {text}"),
            found.name,
            source,
        );
    }
    if !found.is_function {
        return make_entry(StructureKind::Variable, text, found.name, source);
    }
    let member = is_member(node) || found.name.kind() == "qualified_identifier";
    let macro_def = !member
        && node.kind() == "function_definition"
        && node.child_by_field_name("type").is_none();
    let label = if macro_def {
        plain_text(declarator, declarator.end_byte(), source)
    } else {
        format!("{text}()")
    };
    make_entry(
        if member {
            StructureKind::Method
        } else {
            StructureKind::Function
        },
        label,
        found.name,
        source,
    )
}

const NON_DECLARATOR_FIELDS: &[&str] = &["type", "value", "default_value"];

fn is_declarator(node: Option<SyntaxNode<'_>>) -> bool {
    let Some(node) = node else {
        return false;
    };
    let Some(declaration) = node.parent() else {
        return false;
    };
    is_declaration(declaration.kind())
        && is_declarator_kind(node.kind())
        && NON_DECLARATOR_FIELDS.iter().all(|field| {
            declaration
                .child_by_field_name(field)
                .is_none_or(|other| other != node)
        })
}

fn neighbor(node: SyntaxNode<'_>, next: bool) -> Option<SyntaxNode<'_>> {
    let mut sibling = if next {
        node.next_named_sibling()
    } else {
        node.prev_named_sibling()
    };
    while let Some(cur) = sibling {
        if cur.is_extra() {
            sibling = if next {
                cur.next_named_sibling()
            } else {
                cur.prev_named_sibling()
            };
        } else {
            return Some(cur);
        }
    }
    None
}

fn declarator_entry<'tree>(
    node: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    if !is_declarator(Some(node)) {
        return None;
    }
    let declaration = node.parent()?;
    let mut found = declaration_entry(declaration, node, source)?;
    let only =
        !is_declarator(neighbor(node, false)) && !is_declarator(neighbor(node, true));
    if only {
        found.extent = Some(declaration);
    }
    Some(found)
}

fn declared_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let name = node.child_by_field_name("name");
    match node.kind() {
        "function_definition" => {
            let declarator = node.child_by_field_name("declarator")?;
            declaration_entry(node, declarator, source)
        }
        "struct_specifier" | "union_specifier" | "class_specifier" | "enum_specifier" => {
            let body = node.child_by_field_name("body")?;
            let before = name.unwrap_or(body);
            let keyword = all_children(node)
                .into_iter()
                .filter(|child| !child.is_named() && child.end_byte() <= before.start_byte())
                .map(|child| child.kind())
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(name) = name {
                return make_entry(
                    StructureKind::Class,
                    format!("{keyword} {}", plain_text(name, name.end_byte(), source)),
                    name,
                    source,
                );
            }
            if is_declarator(neighbor(node, true)) {
                Some(StructureEntry {
                    kind: StructureKind::Class,
                    label: keyword,
                    name: None,
                    name_offset: None,
                    extent: None,
                })
            } else {
                None
            }
        }
        "namespace_definition" => match name {
            None => Some(StructureEntry {
                kind: StructureKind::Object,
                label: "namespace".to_owned(),
                name: None,
                name_offset: None,
                extent: None,
            }),
            Some(name) => make_entry(
                StructureKind::Object,
                format!("namespace {}", plain_text(name, name.end_byte(), source)),
                name,
                source,
            ),
        },
        "alias_declaration" => {
            let name = name?;
            make_entry(
                StructureKind::TypeAlias,
                format!("using {}", node_text(name, source)),
                name,
                source,
            )
        }
        "preproc_def" => {
            let name = name?;
            make_entry(
                StructureKind::Variable,
                format!("#define {}", node_text(name, source)),
                name,
                source,
            )
        }
        "preproc_function_def" => {
            let name = name?;
            make_entry(
                StructureKind::Function,
                format!("#define {}()", node_text(name, source)),
                name,
                source,
            )
        }
        _ => declarator_entry(node, source),
    }
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let mut found = declared_entry(node, source)?;
    found.extent = Some(with_templates(found.extent.unwrap_or(node)));
    Some(found)
}

pub static C_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "c",
    c_ts_language,
    C_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

pub static CPP_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "cpp",
    cpp_ts_language,
    CPP_HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

struct CFamilyLang {
    id: &'static str,
    grammar: &'static TreeSitterGrammar,
    meta: &'static LanguageMetadata,
}

impl Language for CFamilyLang {
    fn id(&self) -> &str {
        self.id
    }

    fn metadata(&self) -> &LanguageMetadata {
        self.meta
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(self.grammar, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(self.grammar, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(self.grammar, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

static C_META: LanguageMetadata = LanguageMetadata {
    extensions: &[],
    filenames: &[],
    filename_patterns: &[r"\.c$"],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static CPP_META: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".cc", ".cxx", ".cpp", ".c++", ".hh", ".hxx", ".hpp", ".h++", ".tcc",
    ],
    filenames: &[],
    filename_patterns: &[r"\.C$"],
    aliases: &["c++", "cxx"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static CUDA_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".cu", ".cuh"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &[],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

static C_FAMILY_HEADER_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".h"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["h"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub fn c_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            Arc::new(CFamilyLang {
                id: "c",
                grammar: &C_GRAMMAR,
                meta: &C_META,
            })
        })
        .clone()
}

pub fn cpp_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            Arc::new(CFamilyLang {
                id: "cpp",
                grammar: &CPP_GRAMMAR,
                meta: &CPP_META,
            })
        })
        .clone()
}

pub fn cuda_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            Arc::new(CFamilyLang {
                id: "cuda",
                grammar: &CPP_GRAMMAR,
                meta: &CUDA_META,
            })
        })
        .clone()
}

pub fn c_family_header_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            Arc::new(CFamilyLang {
                id: "c-family-header",
                grammar: &CPP_GRAMMAR,
                meta: &C_FAMILY_HEADER_META,
            })
        })
        .clone()
}

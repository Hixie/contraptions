use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::GetSpan;
use serde_json::Value;

use crate::decoder::decode_utf8;
use crate::languages::lsp::{
    LspSemantics, available_server_for_language, is_workspace_stop_boundary, line_and_preview,
    normalize_lexical, within_workspace,
};
use crate::languages::typescript::parse::{normalize_type, parse_options, source_type_for};
use crate::languages::{
    DefTarget, DiffOffsetMap, FileLocation, Semantics, SemanticsOptions, lookup_language_for_file,
    probe_is_binary,
};
use crate::model::Line;

// ============================================================================
// JSONC Config & Workspace Discovery (`deno.json`, `deno.jsonc`, `tsconfig.json`)
// ============================================================================

/// Strip `//` line comments, `/* */` block comments, and trailing commas before `}` or `]`
/// from JSONC text while leaving string literal contents untouched.
pub fn strip_jsonc(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let ch = raw[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if in_string {
            out.push(ch);
            if ch == '\\' && i + ch_len < len {
                let next_ch = raw[i + ch_len..].chars().next().unwrap();
                out.push(next_ch);
                i += ch_len + next_ch.len_utf8();
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
            i += ch_len;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        if ch == '/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if ch == '/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            out.push(' ');
            continue;
        }

        if ch == ',' {
            let next_sig = next_non_trivia_byte(bytes, i + 1);
            if matches!(next_sig, Some(b'}' | b']')) {
                i += 1;
                continue;
            }
        }

        out.push(ch);
        i += ch_len;
    }

    out
}

fn next_non_trivia_byte(bytes: &[u8], mut j: usize) -> Option<u8> {
    let len = bytes.len();
    while j < len {
        let b = bytes[j];
        if b.is_ascii_whitespace() {
            j += 1;
        } else if b == b'/' && j + 1 < len && bytes[j + 1] == b'/' {
            j += 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
        } else if b == b'/' && j + 1 < len && bytes[j + 1] == b'*' {
            j += 2;
            while j + 1 < len && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = (j + 2).min(len);
        } else {
            return Some(b);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct PrefixMap {
    pub key_prefix: String,
    pub base_dir: PathBuf,
    pub val_prefix: String,
}

#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub import_map: HashMap<String, PathBuf>,
    pub prefix_maps: Vec<PrefixMap>,
    pub base_urls: Vec<PathBuf>,
}

fn is_local_specifier(value: &str) -> bool {
    value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('/')
        || Path::new(value).is_absolute()
}

pub fn discover_config(cwd: &str) -> WorkspaceConfig {
    let temp_boundary = std::env::temp_dir();
    let home_boundary = std::env::var_os("HOME").map(PathBuf::from);
    discover_config_with_boundaries(
        Path::new(cwd),
        home_boundary.as_deref(),
        Some(temp_boundary.as_path()),
    )
}

fn discover_config_with_boundaries(
    cwd_path: &Path,
    home_boundary: Option<&Path>,
    temp_boundary: Option<&Path>,
) -> WorkspaceConfig {
    let mut root = cwd_path.to_path_buf();
    let mut import_map: HashMap<String, PathBuf> = HashMap::new();
    let mut prefix_maps: Vec<PrefixMap> = Vec::new();
    let mut base_urls: Vec<PathBuf> = Vec::new();

    let mut dir: &Path = cwd_path;
    for _ in 0..64 {
        if is_workspace_stop_boundary(dir, home_boundary, temp_boundary) {
            break;
        }
        for deno_file in ["deno.json", "deno.jsonc"] {
            let cfg_path = dir.join(deno_file);
            if let Ok(raw) = fs::read_to_string(&cfg_path) {
                root = dir.to_path_buf();
                for (key, val) in parse_deno_imports(&raw) {
                    if import_map.contains_key(&key) || !is_local_specifier(&val) {
                        continue;
                    }
                    let resolved = if Path::new(&val).is_absolute() {
                        PathBuf::from(&val)
                    } else {
                        dir.join(&val)
                    };
                    if key.ends_with('/') {
                        prefix_maps.push(PrefixMap {
                            key_prefix: key.clone(),
                            base_dir: dir.to_path_buf(),
                            val_prefix: val.clone(),
                        });
                    }
                    import_map.insert(key, resolved);
                }
            }
        }

        let tsconfig_path = dir.join("tsconfig.json");
        if tsconfig_path.exists() {
            root = dir.to_path_buf();
            if let Ok(raw) = fs::read_to_string(&tsconfig_path) {
                parse_tsconfig_paths(
                    &raw,
                    dir,
                    &mut import_map,
                    &mut prefix_maps,
                    &mut base_urls,
                );
            }
        }

        for marker in ["package.json", ".git"] {
            if dir.join(marker).exists() {
                root = dir.to_path_buf();
            }
        }

        if dir.join(".git").exists() {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent;
    }

    WorkspaceConfig {
        cwd: cwd_path.to_path_buf(),
        root,
        import_map,
        prefix_maps,
        base_urls,
    }
}

fn parse_deno_imports(raw: &str) -> Vec<(String, String)> {
    let cleaned = strip_jsonc(raw);
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&cleaned) else {
        return Vec::new();
    };
    let Some(Value::Object(imports)) = root.get("imports") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, v) in imports {
        if let Value::String(s) = v {
            out.push((k.clone(), s.clone()));
        }
    }
    out
}

fn parse_tsconfig_paths(
    raw: &str,
    config_dir: &Path,
    import_map: &mut HashMap<String, PathBuf>,
    prefix_maps: &mut Vec<PrefixMap>,
    base_urls: &mut Vec<PathBuf>,
) {
    let cleaned = strip_jsonc(raw);
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&cleaned) else {
        return;
    };
    let Some(Value::Object(compiler_opts)) = root.get("compilerOptions") else {
        return;
    };

    let base_dir = if let Some(Value::String(base_url)) = compiler_opts.get("baseUrl") {
        let b = if Path::new(base_url).is_absolute() {
            PathBuf::from(base_url)
        } else {
            config_dir.join(base_url)
        };
        if !base_urls.contains(&b) {
            base_urls.push(b.clone());
        }
        b
    } else {
        config_dir.to_path_buf()
    };

    let Some(Value::Object(paths)) = compiler_opts.get("paths") else {
        return;
    };

    for (pattern, targets) in paths {
        let Some(target_str) = targets
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
        else {
            continue;
        };

        if let (Some(key_prefix), Some(val_prefix)) =
            (pattern.strip_suffix('*'), target_str.strip_suffix('*'))
        {
            if !prefix_maps.iter().any(|m| m.key_prefix == key_prefix) {
                prefix_maps.push(PrefixMap {
                    key_prefix: key_prefix.to_owned(),
                    base_dir: base_dir.clone(),
                    val_prefix: val_prefix.to_owned(),
                });
            }
        } else if !pattern.contains('*') && !import_map.contains_key(pattern) {
            let target_path = if Path::new(target_str).is_absolute() {
                PathBuf::from(target_str)
            } else {
                base_dir.join(target_str)
            };
            import_map.insert(pattern.clone(), target_path);
        }
    }
}

fn resolve_module_specifier(
    spec: &str,
    containing_dir: &Path,
    config: &WorkspaceConfig,
) -> Option<PathBuf> {
    if let Some(exact) = config.import_map.get(spec)
        && let Some(found) = resolve_file_candidates(exact)
    {
        return within_workspace(&found, &config.root).then_some(found);
    }

    let mut best_prefix: Option<&PrefixMap> = None;
    for mapping in &config.prefix_maps {
        if spec.starts_with(mapping.key_prefix.as_str()) {
            match best_prefix {
                None => best_prefix = Some(mapping),
                Some(prev) if mapping.key_prefix.len() > prev.key_prefix.len() => {
                    best_prefix = Some(mapping);
                }
                _ => {}
            }
        }
    }
    if let Some(mapping) = best_prefix {
        let remainder = &spec[mapping.key_prefix.len()..];
        if remainder.contains('\\')
            || remainder.contains('\0')
            || remainder.split('/').any(|seg| seg == "..")
            || (mapping.val_prefix.ends_with('.') && remainder.starts_with('.'))
        {
            return None;
        }
        let raw_candidate = if Path::new(&mapping.val_prefix).is_absolute() {
            PathBuf::from(format!("{}{remainder}", mapping.val_prefix))
        } else {
            let joined = format!("{}{remainder}", mapping.val_prefix);
            mapping
                .base_dir
                .join(joined.strip_prefix('/').unwrap_or(&joined))
        };
        let candidate_base = normalize_lexical(&raw_candidate);
        if let Some(found) = resolve_file_candidates(&candidate_base) {
            return within_workspace(&found, &config.root).then_some(found);
        }
    }

    if spec.starts_with("./") || spec.starts_with("../") {
        let candidate = resolve_file_candidates(&containing_dir.join(spec))?;
        return within_workspace(&candidate, &config.root).then_some(candidate);
    }

    if Path::new(spec).is_absolute() {
        let candidate = resolve_file_candidates(Path::new(spec))?;
        return within_workspace(&candidate, &config.root).then_some(candidate);
    }

    for base_url in &config.base_urls {
        if let Some(found) = resolve_file_candidates(&base_url.join(spec))
            && within_workspace(&found, &config.root)
        {
            return Some(found);
        }
    }

    None
}

fn resolve_file_candidates(base: &Path) -> Option<PathBuf> {
    if base.is_file() {
        return Some(normalize_lexical(base));
    }

    // TypeScript `.js` -> `.ts`/`.tsx`/`.d.ts`, `.mjs` -> `.mts`, `.cjs` -> `.cts`, `.jsx` -> `.tsx` remap.
    let base_str = base.to_string_lossy();
    if let Some(stem) = base_str.strip_suffix(".js") {
        for ext in [".ts", ".tsx", ".d.ts"] {
            let p = PathBuf::from(format!("{stem}{ext}"));
            if p.is_file() {
                return Some(normalize_lexical(&p));
            }
        }
    } else if let Some(stem) = base_str.strip_suffix(".mjs") {
        for ext in [".mts", ".d.mts"] {
            let p = PathBuf::from(format!("{stem}{ext}"));
            if p.is_file() {
                return Some(normalize_lexical(&p));
            }
        }
    } else if let Some(stem) = base_str.strip_suffix(".cjs") {
        for ext in [".cts", ".d.cts"] {
            let p = PathBuf::from(format!("{stem}{ext}"));
            if p.is_file() {
                return Some(normalize_lexical(&p));
            }
        }
    } else if let Some(stem) = base_str.strip_suffix(".jsx") {
        let p = PathBuf::from(format!("{stem}.tsx"));
        if p.is_file() {
            return Some(normalize_lexical(&p));
        }
    }

    for ext in [
        ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".js", ".jsx", ".mjs", ".cjs",
    ] {
        let p = PathBuf::from(format!("{base_str}{ext}"));
        if p.is_file() {
            return Some(normalize_lexical(&p));
        }
    }

    for index in [
        "index.ts",
        "index.tsx",
        "index.mts",
        "index.d.ts",
        "index.js",
        "index.jsx",
        "index.mjs",
    ] {
        let p = base.join(index);
        if p.is_file() {
            return Some(normalize_lexical(&p));
        }
    }

    None
}

// ============================================================================
// Owned Arena-Free Semantic Intermediate Representation (`ModuleModel`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ModuleId {
    Virtual,
    Real(PathBuf),
}

#[derive(Debug, Clone)]
enum TypeExpr {
    Primitive(String),
    Any,
    UnknownKeyword,
    Literal(String),
    Object(Vec<TypePropIr>),
    Array(Box<TypeExpr>),
    Tuple(Vec<TupleSlotIr>),
    Union(Vec<TypeExpr>),
    Intersection(Vec<TypeExpr>),
    Function {
        params: Vec<(String, bool, TypeExpr)>,
        ret: Box<TypeExpr>,
    },
    Ref {
        name: String,
        type_args: Vec<TypeExpr>,
        local_sym: Option<usize>,
    },
    Typeof(Box<ValueExpr>),
    Raw(String),
}

#[derive(Debug, Clone)]
struct TypePropIr {
    key: String,
    optional: bool,
    ty: TypeExpr,
    decl_offset: usize,
}

#[derive(Debug, Clone)]
enum TupleSlotIr {
    Normal(TypeExpr),
    Optional(TypeExpr),
    Rest(TypeExpr),
}

#[derive(Debug, Clone)]
enum MemberKeyIr {
    Static(String),
    SignedInt(i64),
    Dynamic,
}

impl MemberKeyIr {
    fn as_property_name(&self) -> Option<String> {
        match self {
            Self::Static(s) => Some(s.clone()),
            Self::SignedInt(n) => Some(n.to_string()),
            Self::Dynamic => None,
        }
    }
}

#[derive(Debug, Clone)]
struct ParamIr {
    name: String,
    ty: Option<TypeExpr>,
}

#[derive(Debug, Clone)]
enum ObjectPropIr {
    Prop {
        key: String,
        val: ValueExpr,
        decl_offset: usize,
    },
    Spread(ValueExpr),
}

#[derive(Debug, Clone)]
enum UnaryOpIr {
    Not,
    Typeof,
    Numeric,
    Void,
}

#[derive(Debug, Clone)]
enum BinaryOpIr {
    Add,
    Numeric,
    Boolean,
}

#[derive(Debug, Clone)]
enum LogicalOpIr {
    And,
    Or,
    Nullish,
}

#[derive(Debug, Clone)]
enum ArrayElemIr {
    Normal(ValueExpr),
    Spread(ValueExpr),
}

#[derive(Debug, Clone)]
enum ValueExpr {
    SymbolRef(usize),
    UnresolvedIdent(String),
    Literal {
        literal: String,
        widened: String,
    },
    Object(Vec<ObjectPropIr>),
    Array(Vec<ArrayElemIr>),
    Function {
        is_async: bool,
        type_params: Vec<String>,
        params: Vec<ParamIr>,
        explicit_return: Option<TypeExpr>,
        return_exprs: Vec<ValueExpr>,
    },
    OptionalChain(Box<ValueExpr>),
    Call {
        callee: Box<ValueExpr>,
        type_args: Vec<TypeExpr>,
        args: Vec<ValueExpr>,
    },
    New {
        callee: Box<ValueExpr>,
        type_args: Vec<TypeExpr>,
    },
    Member {
        object: Box<ValueExpr>,
        key: MemberKeyIr,
    },
    As {
        expr: Box<ValueExpr>,
        ty: TypeExpr,
        is_const: bool,
    },
    Satisfies {
        expr: Box<ValueExpr>,
        ty: TypeExpr,
    },
    NonNull(Box<ValueExpr>),
    Await(Box<ValueExpr>),
    Unary {
        op: UnaryOpIr,
        arg: Box<ValueExpr>,
    },
    Binary {
        op: BinaryOpIr,
        left: Box<ValueExpr>,
        right: Box<ValueExpr>,
    },
    Logical {
        op: LogicalOpIr,
        left: Box<ValueExpr>,
        right: Box<ValueExpr>,
    },
    Conditional {
        consequent: Box<ValueExpr>,
        alternate: Box<ValueExpr>,
    },
    Unknown,
}

#[derive(Debug, Clone)]
enum SymbolOrigin {
    Value {
        is_const: bool,
        explicit_type: Option<TypeExpr>,
        init: Option<ValueExpr>,
    },
    Class {
        name: String,
        members: Vec<ObjectPropIr>,
    },
    TypeDecl {
        name: String,
        def: TypeExpr,
    },
    Enum {
        name: String,
        members: Vec<(String, usize)>,
    },
    ImportNamed {
        specifier: String,
        imported: String,
    },
    ImportDefault {
        specifier: String,
    },
    ImportNamespace {
        specifier: String,
    },
}

#[derive(Debug, Clone)]
struct SymbolEntry {
    name: String,
    decl_offset: usize,
    origin: SymbolOrigin,
}

#[derive(Debug, Clone)]
enum ExportEntry {
    Local(usize),
    DefaultExpr {
        expr: ValueExpr,
        decl_offset: usize,
    },
    ReExport {
        specifier: String,
        imported: String,
    },
    ReExportNamespace {
        specifier: String,
    },
}

#[derive(Debug, Clone)]
enum QuerySite {
    Symbol(usize),
    MemberAccess {
        receiver: ValueExpr,
        key: MemberKeyIr,
    },
    Expr(ValueExpr),
}

#[derive(Debug, Clone)]
struct SpanQuery {
    start: usize,
    end: usize,
    priority: u8,
    site: QuerySite,
}

struct ModuleModel {
    containing_dir: PathBuf,
    file_path: Option<PathBuf>,
    text: String,
    symbols: Vec<SymbolEntry>,
    exports: HashMap<String, ExportEntry>,
    star_reexports: Vec<String>,
    queries: Vec<SpanQuery>,
}

impl ModuleModel {
    fn analyze(
        containing_dir: PathBuf,
        file_path: Option<PathBuf>,
        file_name_hint: Option<&str>,
        text: String,
    ) -> Self {
        let allocator = Allocator::default();
        let st = source_type_for(file_name_hint);
        let mut parsed = Parser::new(&allocator, &text, st)
            .with_options(parse_options())
            .parse();

        let fallback_alloc;
        if parsed.fatal_error && st.is_jsx() {
            fallback_alloc = Allocator::default();
            let retry = Parser::new(&fallback_alloc, &text, st.with_jsx(false))
                .with_options(parse_options())
                .parse();
            if !retry.fatal_error {
                return extract_module_model(
                    containing_dir,
                    file_path,
                    text.clone(),
                    &text,
                    &retry.program,
                );
            }
        }

        if parsed.fatal_error {
            return Self {
                containing_dir,
                file_path,
                text,
                symbols: Vec::new(),
                exports: HashMap::new(),
                star_reexports: Vec::new(),
                queries: Vec::new(),
            };
        }

        let _ = &mut parsed.diagnostics;
        extract_module_model(
            containing_dir,
            file_path,
            text.clone(),
            &text,
            &parsed.program,
        )
    }

    fn queries_at(&self, offset: usize) -> Vec<&QuerySite> {
        let mut matches: Vec<&SpanQuery> = self
            .queries
            .iter()
            .filter(|q| offset >= q.start && offset < q.end)
            .collect();
        matches.sort_by(|a, b| {
            let len_a = a.end - a.start;
            let len_b = b.end - b.start;
            len_a.cmp(&len_b).then_with(|| b.priority.cmp(&a.priority))
        });
        matches.into_iter().map(|q| &q.site).collect()
    }
}

fn extract_module_model<'a>(
    containing_dir: PathBuf,
    file_path: Option<PathBuf>,
    owned_text: String,
    text: &'a str,
    program: &'a Program<'a>,
) -> ModuleModel {
    let sem_ret = SemanticBuilder::new().with_build_nodes(true).build(program);
    let semantic = sem_ret.semantic;
    let scoping = semantic.scoping();

    let sym_count = scoping.symbols_len();
    let mut symbols: Vec<SymbolEntry> = Vec::with_capacity(sym_count);
    for sym_id in scoping.symbol_ids() {
        let sp = scoping.symbol_span(sym_id);
        symbols.push(SymbolEntry {
            name: scoping.symbol_name(sym_id).to_owned(),
            decl_offset: sp.start as usize,
            origin: SymbolOrigin::Value {
                is_const: scoping.symbol_flags(sym_id).is_const_variable(),
                explicit_type: None,
                init: None,
            },
        });
    }

    let mut queries: Vec<SpanQuery> = Vec::new();
    let mut exports: HashMap<String, ExportEntry> = HashMap::new();
    let mut star_reexports: Vec<String> = Vec::new();

    for node in semantic.nodes().iter() {
        match node.kind() {
            AstKind::BindingIdentifier(bind) => {
                if let Some(sym_id) = bind.symbol_id.get() {
                    queries.push(SpanQuery {
                        start: bind.span.start as usize,
                        end: bind.span.end as usize,
                        priority: 10,
                        site: QuerySite::Symbol(sym_id.index()),
                    });
                }
            }
            AstKind::IdentifierReference(ident) => {
                if let Some(ref_id) = ident.reference_id.get()
                    && let Some(sym_id) = scoping.get_reference(ref_id).symbol_id()
                {
                    queries.push(SpanQuery {
                        start: ident.span.start as usize,
                        end: ident.span.end as usize,
                        priority: 10,
                        site: QuerySite::Symbol(sym_id.index()),
                    });
                } else {
                    queries.push(SpanQuery {
                        start: ident.span.start as usize,
                        end: ident.span.end as usize,
                        priority: 5,
                        site: QuerySite::Expr(ValueExpr::UnresolvedIdent(
                            ident.name.as_str().to_owned(),
                        )),
                    });
                }
            }
            AstKind::VariableDeclaration(vd) => {
                let is_const = vd.kind == VariableDeclarationKind::Const;
                for decl in &vd.declarations {
                    let explicit = decl
                        .type_annotation
                        .as_ref()
                        .map(|ta| lower_ts_type(&ta.type_annotation, text, scoping));
                    let init_ir = decl.init.as_ref().map(|e| lower_expr(e, text, scoping));
                    populate_binding_pattern(
                        &decl.id,
                        is_const,
                        explicit,
                        init_ir,
                        text,
                        scoping,
                        &mut symbols,
                    );
                }
            }
            AstKind::Function(f) => {
                if let Some(id_bind) = &f.id
                    && let Some(sym_id) = id_bind.symbol_id.get()
                {
                    let fn_expr = lower_function(f, text, scoping, &mut symbols);
                    symbols[sym_id.index()].origin = SymbolOrigin::Value {
                        is_const: true,
                        explicit_type: None,
                        init: Some(fn_expr),
                    };
                } else {
                    populate_formal_params(&f.params, text, scoping, &mut symbols);
                }
            }
            AstKind::ArrowFunctionExpression(arrow) => {
                populate_formal_params(&arrow.params, text, scoping, &mut symbols);
            }
            AstKind::Class(cls) => {
                let class_name = cls
                    .id
                    .as_ref()
                    .map_or_else(|| " anonymous".to_owned(), |id| id.name.as_str().to_owned());
                let members = lower_class_members(cls, text, scoping, &mut symbols);
                if let Some(id_bind) = &cls.id
                    && let Some(sym_id) = id_bind.symbol_id.get()
                {
                    symbols[sym_id.index()].origin = SymbolOrigin::Class {
                        name: class_name,
                        members,
                    };
                }
            }
            AstKind::TSInterfaceDeclaration(iface) => {
                if let Some(sym_id) = iface.id.symbol_id.get() {
                    let props = lower_ts_signatures(&iface.body.body, text, scoping);
                    symbols[sym_id.index()].origin = SymbolOrigin::TypeDecl {
                        name: iface.id.name.as_str().to_owned(),
                        def: TypeExpr::Object(props),
                    };
                }
            }
            AstKind::TSTypeAliasDeclaration(ta) => {
                if let Some(sym_id) = ta.id.symbol_id.get() {
                    let def = lower_ts_type(&ta.type_annotation, text, scoping);
                    symbols[sym_id.index()].origin = SymbolOrigin::TypeDecl {
                        name: ta.id.name.as_str().to_owned(),
                        def,
                    };
                }
            }
            AstKind::TSEnumDeclaration(en) => {
                if let Some(sym_id) = en.id.symbol_id.get() {
                    let mut members = Vec::new();
                    for m in &en.body.members {
                        let m_name = match &m.id {
                            TSEnumMemberName::Identifier(id) => id.name.as_str().to_owned(),
                            TSEnumMemberName::String(s) | TSEnumMemberName::ComputedString(s) => {
                                s.value.as_str().to_owned()
                            }
                            TSEnumMemberName::ComputedTemplateString(t) => {
                                slice_span_str(text, t.span).to_owned()
                            }
                        };
                        members.push((m_name, m.span.start as usize));
                    }
                    symbols[sym_id.index()].origin = SymbolOrigin::Enum {
                        name: en.id.name.as_str().to_owned(),
                        members,
                    };
                }
            }
            AstKind::ImportDeclaration(imp) => {
                let spec_str = imp.source.value.as_str().to_owned();
                if let Some(specs) = &imp.specifiers {
                    for spec in specs {
                        match spec {
                            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                if let Some(sym_id) = named.local.symbol_id.get() {
                                    let imported_name = module_export_name_str(&named.imported);
                                    symbols[sym_id.index()].origin = SymbolOrigin::ImportNamed {
                                        specifier: spec_str.clone(),
                                        imported: imported_name,
                                    };
                                }
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                if let Some(sym_id) = def.local.symbol_id.get() {
                                    symbols[sym_id.index()].origin = SymbolOrigin::ImportDefault {
                                        specifier: spec_str.clone(),
                                    };
                                }
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                if let Some(sym_id) = ns.local.symbol_id.get() {
                                    symbols[sym_id.index()].origin =
                                        SymbolOrigin::ImportNamespace {
                                            specifier: spec_str.clone(),
                                        };
                                }
                            }
                        }
                    }
                }
            }
            AstKind::StaticMemberExpression(mem) => {
                let receiver = lower_expr(&mem.object, text, scoping);
                let key = MemberKeyIr::Static(mem.property.name.as_str().to_owned());
                queries.push(SpanQuery {
                    start: mem.property.span.start as usize,
                    end: mem.property.span.end as usize,
                    priority: 12,
                    site: QuerySite::MemberAccess {
                        receiver: receiver.clone(),
                        key: key.clone(),
                    },
                });
                queries.push(SpanQuery {
                    start: mem.span.start as usize,
                    end: mem.span.end as usize,
                    priority: 3,
                    site: QuerySite::Expr(ValueExpr::Member {
                        object: Box::new(receiver),
                        key,
                    }),
                });
            }
            AstKind::PrivateFieldExpression(mem) => {
                let receiver = lower_expr(&mem.object, text, scoping);
                let key = MemberKeyIr::Static(format!("#{}", mem.field.name.as_str()));
                queries.push(SpanQuery {
                    start: mem.field.span.start as usize,
                    end: mem.field.span.end as usize,
                    priority: 12,
                    site: QuerySite::MemberAccess {
                        receiver: receiver.clone(),
                        key: key.clone(),
                    },
                });
            }
            AstKind::ComputedMemberExpression(mem) => {
                let receiver = lower_expr(&mem.object, text, scoping);
                let key = lower_member_key_expr(&mem.expression, text);
                let arg_span = mem.expression.span();
                queries.push(SpanQuery {
                    start: arg_span.start as usize,
                    end: arg_span.end as usize,
                    priority: 12,
                    site: QuerySite::MemberAccess {
                        receiver: receiver.clone(),
                        key: key.clone(),
                    },
                });
                queries.push(SpanQuery {
                    start: mem.span.start as usize,
                    end: mem.span.end as usize,
                    priority: 3,
                    site: QuerySite::Expr(ValueExpr::Member {
                        object: Box::new(receiver),
                        key,
                    }),
                });
            }
            _ => {}
        }
    }

    // Collect top-level module exports.
    for stmt in &program.body {
        match stmt {
            Statement::ExportDeclaration(ed) => {
                register_exported_declaration(&ed.declaration, &mut exports);
            }
            Statement::ExportNamedDeclaration(en) => {
                for spec in &en.specifiers {
                    let exported = module_export_name_str(&spec.exported);
                    if let Some(sym_idx) = resolve_export_local(&spec.local, scoping) {
                        exports.insert(exported, ExportEntry::Local(sym_idx));
                    }
                }
            }
            Statement::ExportFromDeclaration(ef) => {
                let src = ef.source.value.as_str().to_owned();
                for spec in &ef.specifiers {
                    let imported = module_export_name_str(&spec.local);
                    let exported = module_export_name_str(&spec.exported);
                    exports.insert(
                        exported,
                        ExportEntry::ReExport {
                            specifier: src.clone(),
                            imported,
                        },
                    );
                }
            }
            Statement::ExportAllDeclaration(ea) => {
                let src = ea.source.value.as_str().to_owned();
                if let Some(alias) = &ea.exported {
                    exports.insert(
                        module_export_name_str(alias),
                        ExportEntry::ReExportNamespace { specifier: src },
                    );
                } else {
                    star_reexports.push(src);
                }
            }
            Statement::ExportDefaultDeclaration(ed) => match &ed.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id_bind) = &f.id
                        && let Some(sym_id) = id_bind.symbol_id.get()
                    {
                        exports.insert("default".to_owned(), ExportEntry::Local(sym_id.index()));
                    } else {
                        let expr = lower_function(f, text, scoping, &mut symbols);
                        exports.insert(
                            "default".to_owned(),
                            ExportEntry::DefaultExpr {
                                expr,
                                decl_offset: f.span.start as usize,
                            },
                        );
                    }
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id_bind) = &c.id
                        && let Some(sym_id) = id_bind.symbol_id.get()
                    {
                        exports.insert("default".to_owned(), ExportEntry::Local(sym_id.index()));
                    }
                }
                ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => {
                    if let Some(sym_id) = i.id.symbol_id.get() {
                        exports.insert("default".to_owned(), ExportEntry::Local(sym_id.index()));
                    }
                }
                _ => {
                    let e = ed.declaration.to_expression();
                    exports.insert(
                        "default".to_owned(),
                        ExportEntry::DefaultExpr {
                            expr: lower_expr(e, text, scoping),
                            decl_offset: e.span().start as usize,
                        },
                    );
                }
            },
            _ => {}
        }
    }

    ModuleModel {
        containing_dir,
        file_path,
        text: owned_text,
        symbols,
        exports,
        star_reexports,
        queries,
    }
}

fn register_exported_declaration(
    decl: &Declaration<'_>,
    exports: &mut HashMap<String, ExportEntry>,
) {
    match decl {
        Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_pattern_export_symbols(&d.id, exports);
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id
                && let Some(sym_id) = id.symbol_id.get()
            {
                exports.insert(id.name.as_str().to_owned(), ExportEntry::Local(sym_id.index()));
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id
                && let Some(sym_id) = id.symbol_id.get()
            {
                exports.insert(id.name.as_str().to_owned(), ExportEntry::Local(sym_id.index()));
            }
        }
        Declaration::TSInterfaceDeclaration(i) => {
            if let Some(sym_id) = i.id.symbol_id.get() {
                exports.insert(
                    i.id.name.as_str().to_owned(),
                    ExportEntry::Local(sym_id.index()),
                );
            }
        }
        Declaration::TSTypeAliasDeclaration(t) => {
            if let Some(sym_id) = t.id.symbol_id.get() {
                exports.insert(
                    t.id.name.as_str().to_owned(),
                    ExportEntry::Local(sym_id.index()),
                );
            }
        }
        Declaration::TSEnumDeclaration(e) => {
            if let Some(sym_id) = e.id.symbol_id.get() {
                exports.insert(
                    e.id.name.as_str().to_owned(),
                    ExportEntry::Local(sym_id.index()),
                );
            }
        }
        _ => {}
    }
}

fn collect_pattern_export_symbols(
    pat: &BindingPattern<'_>,
    exports: &mut HashMap<String, ExportEntry>,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(sym_id) = id.symbol_id.get() {
                exports.insert(id.name.as_str().to_owned(), ExportEntry::Local(sym_id.index()));
            }
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_pattern_export_symbols(&p.value, exports);
            }
            if let Some(r) = &obj.rest {
                collect_pattern_export_symbols(&r.argument, exports);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in arr.elements.iter().flatten() {
                collect_pattern_export_symbols(el, exports);
            }
            if let Some(r) = &arr.rest {
                collect_pattern_export_symbols(&r.argument, exports);
            }
        }
        BindingPattern::AssignmentPattern(ap) => {
            collect_pattern_export_symbols(&ap.left, exports);
        }
    }
}

fn resolve_export_local(local: &ModuleExportName<'_>, scoping: &Scoping) -> Option<usize> {
    match local {
        ModuleExportName::IdentifierReference(id) => {
            let ref_id = id.reference_id.get()?;
            scoping.get_reference(ref_id).symbol_id().map(|s| s.index())
        }
        ModuleExportName::IdentifierName(id) => scoping
            .find_binding(scoping.root_scope_id(), id.name)
            .map(|s| s.index()),
        ModuleExportName::StringLiteral(_) => None,
    }
}

fn module_export_name_str(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.as_str().to_owned(),
        ModuleExportName::IdentifierReference(id) => id.name.as_str().to_owned(),
        ModuleExportName::StringLiteral(s) => s.value.as_str().to_owned(),
    }
}

fn populate_binding_pattern(
    pat: &BindingPattern<'_>,
    is_const: bool,
    explicit_type: Option<TypeExpr>,
    init: Option<ValueExpr>,
    text: &str,
    scoping: &Scoping,
    symbols: &mut [SymbolEntry],
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            if let Some(sym_id) = id.symbol_id.get() {
                symbols[sym_id.index()].origin = SymbolOrigin::Value {
                    is_const,
                    explicit_type,
                    init,
                };
            }
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                if let Some(key) = extract_static_property_key(&prop.key, text) {
                    let sub_init = init.as_ref().map(|src| ValueExpr::Member {
                        object: Box::new(src.clone()),
                        key: MemberKeyIr::Static(key.clone()),
                    });
                    let sub_ty = explicit_type.as_ref().and_then(|ty| match ty {
                        TypeExpr::Object(props) => props
                            .iter()
                            .find(|p| p.key == key)
                            .map(|p| p.ty.clone()),
                        _ => None,
                    });
                    populate_binding_pattern(
                        &prop.value,
                        is_const,
                        sub_ty,
                        sub_init,
                        text,
                        scoping,
                        symbols,
                    );
                }
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for (idx, el) in arr.elements.iter().enumerate() {
                let Some(inner) = el else {
                    continue;
                };
                let sub_init = init.as_ref().map(|src| ValueExpr::Member {
                    object: Box::new(src.clone()),
                    key: MemberKeyIr::SignedInt(idx as i64),
                });
                let sub_ty = explicit_type.as_ref().and_then(|ty| match ty {
                    TypeExpr::Array(elem) => Some((**elem).clone()),
                    TypeExpr::Tuple(slots) => slots.get(idx).map(|slot| match slot {
                        TupleSlotIr::Normal(t) | TupleSlotIr::Optional(t) | TupleSlotIr::Rest(t) => {
                            t.clone()
                        }
                    }),
                    _ => None,
                });
                populate_binding_pattern(
                    inner,
                    is_const,
                    sub_ty,
                    sub_init,
                    text,
                    scoping,
                    symbols,
                );
            }
        }
        BindingPattern::AssignmentPattern(ap) => {
            let fallback_init = init.or_else(|| Some(lower_expr(&ap.right, text, scoping)));
            populate_binding_pattern(
                &ap.left,
                is_const,
                explicit_type,
                fallback_init,
                text,
                scoping,
                symbols,
            );
        }
    }
}

fn populate_formal_params(
    params: &FormalParameters<'_>,
    text: &str,
    scoping: &Scoping,
    symbols: &mut [SymbolEntry],
) {
    for p in &params.items {
        let explicit = p
            .type_annotation
            .as_ref()
            .map(|ta| lower_ts_type(&ta.type_annotation, text, scoping));
        let default_init = p
            .initializer
            .as_ref()
            .map(|e| lower_expr(e, text, scoping));
        populate_binding_pattern(
            &p.pattern,
            false,
            explicit,
            default_init,
            text,
            scoping,
            symbols,
        );
    }
    if let Some(rest) = &params.rest {
        let explicit = rest
            .type_annotation
            .as_ref()
            .map(|ta| lower_ts_type(&ta.type_annotation, text, scoping));
        populate_binding_pattern(
            &rest.rest.argument,
            false,
            explicit,
            None,
            text,
            scoping,
            symbols,
        );
    }
}

fn lower_function(
    f: &Function<'_>,
    text: &str,
    scoping: &Scoping,
    symbols: &mut [SymbolEntry],
) -> ValueExpr {
    populate_formal_params(&f.params, text, scoping, symbols);
    let type_params = extract_type_param_names(&f.type_parameters);
    let params = lower_param_irs(&f.params, text, scoping);
    let explicit_return = f
        .return_type
        .as_ref()
        .map(|rt| lower_ts_type(&rt.type_annotation, text, scoping));
    let return_exprs = f
        .body
        .as_ref()
        .map_or_else(Vec::new, |b| collect_return_exprs(b, text, scoping));
    ValueExpr::Function {
        is_async: f.r#async,
        type_params,
        params,
        explicit_return,
        return_exprs,
    }
}

fn lower_arrow(arrow: &ArrowFunctionExpression<'_>, text: &str, scoping: &Scoping) -> ValueExpr {
    let type_params = extract_type_param_names(&arrow.type_parameters);
    let params = lower_param_irs(&arrow.params, text, scoping);
    let explicit_return = arrow
        .return_type
        .as_ref()
        .map(|rt| lower_ts_type(&rt.type_annotation, text, scoping));
    let return_exprs = match &arrow.body {
        ArrowFunctionBody::FunctionBody(b) => collect_return_exprs(b, text, scoping),
        _ => vec![lower_expr(arrow.body.to_expression(), text, scoping)],
    };
    ValueExpr::Function {
        is_async: arrow.r#async,
        type_params,
        params,
        explicit_return,
        return_exprs,
    }
}

fn extract_type_param_names(
    tp: &Option<oxc_allocator::Box<'_, TSTypeParameterDeclaration<'_>>>,
) -> Vec<String> {
    tp.as_ref()
        .map(|d| d.params.iter().map(|p| p.name.name.as_str().to_owned()).collect())
        .unwrap_or_default()
}

fn lower_param_irs(
    params: &FormalParameters<'_>,
    text: &str,
    scoping: &Scoping,
) -> Vec<ParamIr> {
    params
        .items
        .iter()
        .map(|p| {
            let name = match &p.pattern {
                BindingPattern::BindingIdentifier(id) => id.name.as_str().to_owned(),
                other => slice_span_str(text, other.span()).to_owned(),
            };
            let ty = p
                .type_annotation
                .as_ref()
                .map(|ta| lower_ts_type(&ta.type_annotation, text, scoping));
            ParamIr { name, ty }
        })
        .collect()
}

fn collect_return_exprs(
    body: &FunctionBody<'_>,
    text: &str,
    scoping: &Scoping,
) -> Vec<ValueExpr> {
    let mut out = Vec::new();
    let mut stack: Vec<&Statement<'_>> = body.statements.iter().rev().collect();
    while let Some(stmt) = stack.pop() {
        match stmt {
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    out.push(lower_expr(arg, text, scoping));
                } else {
                    out.push(ValueExpr::UnresolvedIdent("undefined".to_owned()));
                }
            }
            Statement::BlockStatement(b) => {
                for s in b.body.iter().rev() {
                    stack.push(s);
                }
            }
            Statement::IfStatement(s) => {
                if let Some(alt) = &s.alternate {
                    stack.push(alt);
                }
                stack.push(&s.consequent);
            }
            Statement::ForStatement(s) => stack.push(&s.body),
            Statement::ForInStatement(s) => stack.push(&s.body),
            Statement::ForOfStatement(s) => stack.push(&s.body),
            Statement::WhileStatement(s) => stack.push(&s.body),
            Statement::DoWhileStatement(s) => stack.push(&s.body),
            Statement::LabeledStatement(s) => stack.push(&s.body),
            Statement::WithStatement(s) => stack.push(&s.body),
            Statement::SwitchStatement(s) => {
                for c in s.cases.iter().rev() {
                    for cs in c.consequent.iter().rev() {
                        stack.push(cs);
                    }
                }
            }
            Statement::TryStatement(t) => {
                if let Some(f) = &t.finalizer {
                    for s in f.body.iter().rev() {
                        stack.push(s);
                    }
                }
                if let Some(h) = &t.handler {
                    for s in h.body.body.iter().rev() {
                        stack.push(s);
                    }
                }
                for s in t.block.body.iter().rev() {
                    stack.push(s);
                }
            }
            _ => {}
        }
    }
    out
}

fn lower_class_members(
    cls: &Class<'_>,
    text: &str,
    scoping: &Scoping,
    symbols: &mut [SymbolEntry],
) -> Vec<ObjectPropIr> {
    let mut members = Vec::new();
    for el in &cls.body.body {
        match el {
            ClassElement::MethodDefinition(m) => {
                if m.r#static || m.kind == MethodDefinitionKind::Constructor {
                    populate_formal_params(&m.value.params, text, scoping, symbols);
                    continue;
                }
                let fn_expr = lower_function(&m.value, text, scoping, symbols);
                if let Some(key) = extract_static_property_key(&m.key, text) {
                    members.push(ObjectPropIr::Prop {
                        key,
                        val: fn_expr,
                        decl_offset: m.span.start as usize,
                    });
                }
            }
            ClassElement::PropertyDefinition(p) => {
                if p.r#static {
                    continue;
                }
                if let Some(key) = extract_static_property_key(&p.key, text) {
                    let val = if let Some(ta) = &p.type_annotation {
                        ValueExpr::As {
                            expr: Box::new(ValueExpr::Unknown),
                            ty: lower_ts_type(&ta.type_annotation, text, scoping),
                            is_const: false,
                        }
                    } else if let Some(v) = &p.value {
                        lower_expr(v, text, scoping)
                    } else {
                        ValueExpr::Unknown
                    };
                    members.push(ObjectPropIr::Prop {
                        key,
                        val,
                        decl_offset: p.span.start as usize,
                    });
                }
            }
            ClassElement::AccessorProperty(p) => {
                if p.r#static {
                    continue;
                }
                if let Some(key) = extract_static_property_key(&p.key, text) {
                    let val = if let Some(ta) = &p.type_annotation {
                        ValueExpr::As {
                            expr: Box::new(ValueExpr::Unknown),
                            ty: lower_ts_type(&ta.type_annotation, text, scoping),
                            is_const: false,
                        }
                    } else if let Some(v) = &p.value {
                        lower_expr(v, text, scoping)
                    } else {
                        ValueExpr::Unknown
                    };
                    members.push(ObjectPropIr::Prop {
                        key,
                        val,
                        decl_offset: p.span.start as usize,
                    });
                }
            }
            _ => {}
        }
    }
    members
}

fn lower_expr(expr: &Expression<'_>, text: &str, scoping: &Scoping) -> ValueExpr {
    match expr {
        Expression::Identifier(id) => {
            if let Some(ref_id) = id.reference_id.get()
                && let Some(sym_id) = scoping.get_reference(ref_id).symbol_id()
            {
                ValueExpr::SymbolRef(sym_id.index())
            } else {
                ValueExpr::UnresolvedIdent(id.name.as_str().to_owned())
            }
        }
        Expression::NumericLiteral(n) => {
            let lit = if n.value.fract() == 0.0
                && n.value.is_finite()
                && n.value.abs() < 9_007_199_254_740_991.0
            {
                format!("{}", n.value as i64)
            } else {
                slice_span_str(text, n.span).to_owned()
            };
            ValueExpr::Literal {
                literal: lit,
                widened: "number".to_owned(),
            }
        }
        Expression::StringLiteral(s) => ValueExpr::Literal {
            literal: serde_json::to_string(s.value.as_str())
                .unwrap_or_else(|_| format!("\"{}\"", s.value.as_str())),
            widened: "string".to_owned(),
        },
        Expression::BooleanLiteral(b) => ValueExpr::Literal {
            literal: if b.value {
                "true".to_owned()
            } else {
                "false".to_owned()
            },
            widened: "boolean".to_owned(),
        },
        Expression::BigIntLiteral(b) => ValueExpr::Literal {
            literal: format!("{}n", b.value.as_str()),
            widened: "bigint".to_owned(),
        },
        Expression::NullLiteral(_) => ValueExpr::Literal {
            literal: "null".to_owned(),
            widened: "null".to_owned(),
        },
        Expression::RegExpLiteral(_) => ValueExpr::Literal {
            literal: "RegExp".to_owned(),
            widened: "RegExp".to_owned(),
        },
        Expression::TemplateLiteral(t) => {
            if t.expressions.is_empty() && t.quasis.len() == 1 {
                let val = t.quasis[0]
                    .value
                    .cooked
                    .as_deref()
                    .unwrap_or(t.quasis[0].value.raw.as_str());
                ValueExpr::Literal {
                    literal: serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\"")),
                    widened: "string".to_owned(),
                }
            } else {
                ValueExpr::Literal {
                    literal: "string".to_owned(),
                    widened: "string".to_owned(),
                }
            }
        }
        Expression::ObjectExpression(obj) => {
            let mut props = Vec::new();
            for pk in &obj.properties {
                match pk {
                    ObjectPropertyKind::ObjectProperty(p) => {
                        if let Some(key) = extract_static_property_key(&p.key, text) {
                            props.push(ObjectPropIr::Prop {
                                key,
                                val: lower_expr(&p.value, text, scoping),
                                decl_offset: p.span.start as usize,
                            });
                        }
                    }
                    ObjectPropertyKind::SpreadProperty(s) => {
                        props.push(ObjectPropIr::Spread(lower_expr(&s.argument, text, scoping)));
                    }
                }
            }
            ValueExpr::Object(props)
        }
        Expression::ArrayExpression(arr) => {
            let mut elems = Vec::new();
            for el in &arr.elements {
                match el {
                    ArrayExpressionElement::SpreadElement(s) => {
                        elems.push(ArrayElemIr::Spread(lower_expr(&s.argument, text, scoping)));
                    }
                    ArrayExpressionElement::Elision(_) => {}
                    _ => elems.push(ArrayElemIr::Normal(lower_expr(
                        el.to_expression(),
                        text,
                        scoping,
                    ))),
                }
            }
            ValueExpr::Array(elems)
        }
        Expression::ArrowFunctionExpression(arrow) => lower_arrow(arrow, text, scoping),
        Expression::FunctionExpression(f) => {
            let type_params = extract_type_param_names(&f.type_parameters);
            let params = lower_param_irs(&f.params, text, scoping);
            let explicit_return = f
                .return_type
                .as_ref()
                .map(|rt| lower_ts_type(&rt.type_annotation, text, scoping));
            let return_exprs = f
                .body
                .as_ref()
                .map_or_else(Vec::new, |b| collect_return_exprs(b, text, scoping));
            ValueExpr::Function {
                is_async: f.r#async,
                type_params,
                params,
                explicit_return,
                return_exprs,
            }
        }
        Expression::CallExpression(call) => ValueExpr::Call {
            callee: Box::new(lower_expr(&call.callee, text, scoping)),
            type_args: call
                .type_arguments
                .as_ref()
                .map(|ta| {
                    ta.params
                        .iter()
                        .map(|t| lower_ts_type(t, text, scoping))
                        .collect()
                })
                .unwrap_or_default(),
            args: call
                .arguments
                .iter()
                .filter_map(|a| match a {
                    Argument::SpreadElement(_) => None,
                    _ => Some(lower_expr(a.to_expression(), text, scoping)),
                })
                .collect(),
        },
        Expression::NewExpression(new_expr) => ValueExpr::New {
            callee: Box::new(lower_expr(&new_expr.callee, text, scoping)),
            type_args: new_expr
                .type_arguments
                .as_ref()
                .map(|ta| {
                    ta.params
                        .iter()
                        .map(|t| lower_ts_type(t, text, scoping))
                        .collect()
                })
                .unwrap_or_default(),
        },
        Expression::StaticMemberExpression(m) => ValueExpr::Member {
            object: Box::new(lower_expr(&m.object, text, scoping)),
            key: MemberKeyIr::Static(m.property.name.as_str().to_owned()),
        },
        Expression::PrivateFieldExpression(m) => ValueExpr::Member {
            object: Box::new(lower_expr(&m.object, text, scoping)),
            key: MemberKeyIr::Static(format!("#{}", m.field.name.as_str())),
        },
        Expression::ComputedMemberExpression(m) => ValueExpr::Member {
            object: Box::new(lower_expr(&m.object, text, scoping)),
            key: lower_member_key_expr(&m.expression, text),
        },
        Expression::ChainExpression(c) => {
            let inner = match &c.expression {
                ChainElement::CallExpression(call) => ValueExpr::Call {
                    callee: Box::new(lower_expr(&call.callee, text, scoping)),
                    type_args: Vec::new(),
                    args: Vec::new(),
                },
                ChainElement::TSNonNullExpression(nn) => {
                    ValueExpr::NonNull(Box::new(lower_expr(&nn.expression, text, scoping)))
                }
                ChainElement::StaticMemberExpression(m) => ValueExpr::Member {
                    object: Box::new(lower_expr(&m.object, text, scoping)),
                    key: MemberKeyIr::Static(m.property.name.as_str().to_owned()),
                },
                ChainElement::PrivateFieldExpression(m) => ValueExpr::Member {
                    object: Box::new(lower_expr(&m.object, text, scoping)),
                    key: MemberKeyIr::Static(format!("#{}", m.field.name.as_str())),
                },
                ChainElement::ComputedMemberExpression(m) => ValueExpr::Member {
                    object: Box::new(lower_expr(&m.object, text, scoping)),
                    key: lower_member_key_expr(&m.expression, text),
                },
            };
            ValueExpr::OptionalChain(Box::new(inner))
        }
        Expression::ParenthesizedExpression(p) => lower_expr(&p.expression, text, scoping),
        Expression::TSInstantiationExpression(p) => lower_expr(&p.expression, text, scoping),
        Expression::TSNonNullExpression(p) => {
            ValueExpr::NonNull(Box::new(lower_expr(&p.expression, text, scoping)))
        }
        Expression::TSAsExpression(a) => {
            let raw_ty = slice_span_str(text, a.type_annotation.span()).trim();
            let is_const = raw_ty == "const";
            ValueExpr::As {
                expr: Box::new(lower_expr(&a.expression, text, scoping)),
                ty: lower_ts_type(&a.type_annotation, text, scoping),
                is_const,
            }
        }
        Expression::TSTypeAssertion(a) => ValueExpr::As {
            expr: Box::new(lower_expr(&a.expression, text, scoping)),
            ty: lower_ts_type(&a.type_annotation, text, scoping),
            is_const: false,
        },
        Expression::TSSatisfiesExpression(s) => ValueExpr::Satisfies {
            expr: Box::new(lower_expr(&s.expression, text, scoping)),
            ty: lower_ts_type(&s.type_annotation, text, scoping),
        },
        Expression::AwaitExpression(a) => {
            ValueExpr::Await(Box::new(lower_expr(&a.argument, text, scoping)))
        }
        Expression::UnaryExpression(u) => {
            if matches!(
                u.operator,
                UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus
            ) && let Expression::NumericLiteral(n) = &u.argument
            {
                let val = if u.operator == UnaryOperator::UnaryNegation {
                    -n.value
                } else {
                    n.value
                };
                let lit = if val.fract() == 0.0 && val.is_finite() {
                    format!("{}", val as i64)
                } else {
                    format!("{val}")
                };
                return ValueExpr::Literal {
                    literal: lit,
                    widened: "number".to_owned(),
                };
            }
            let op = match u.operator {
                UnaryOperator::LogicalNot => UnaryOpIr::Not,
                UnaryOperator::Typeof => UnaryOpIr::Typeof,
                UnaryOperator::Void => UnaryOpIr::Void,
                UnaryOperator::Delete => UnaryOpIr::Not,
                _ => UnaryOpIr::Numeric,
            };
            ValueExpr::Unary {
                op,
                arg: Box::new(lower_expr(&u.argument, text, scoping)),
            }
        }
        Expression::UpdateExpression(_) => ValueExpr::Literal {
            literal: "number".to_owned(),
            widened: "number".to_owned(),
        },
        Expression::BinaryExpression(b) => {
            let op = match b.operator {
                BinaryOperator::Addition => BinaryOpIr::Add,
                BinaryOperator::Equality
                | BinaryOperator::Inequality
                | BinaryOperator::StrictEquality
                | BinaryOperator::StrictInequality
                | BinaryOperator::LessThan
                | BinaryOperator::LessEqualThan
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterEqualThan
                | BinaryOperator::In
                | BinaryOperator::Instanceof => BinaryOpIr::Boolean,
                _ => BinaryOpIr::Numeric,
            };
            ValueExpr::Binary {
                op,
                left: Box::new(lower_expr(&b.left, text, scoping)),
                right: Box::new(lower_expr(&b.right, text, scoping)),
            }
        }
        Expression::LogicalExpression(l) => {
            let op = match l.operator {
                LogicalOperator::And => LogicalOpIr::And,
                LogicalOperator::Or => LogicalOpIr::Or,
                LogicalOperator::Coalesce => LogicalOpIr::Nullish,
            };
            ValueExpr::Logical {
                op,
                left: Box::new(lower_expr(&l.left, text, scoping)),
                right: Box::new(lower_expr(&l.right, text, scoping)),
            }
        }
        Expression::ConditionalExpression(c) => ValueExpr::Conditional {
            consequent: Box::new(lower_expr(&c.consequent, text, scoping)),
            alternate: Box::new(lower_expr(&c.alternate, text, scoping)),
        },
        Expression::AssignmentExpression(a) => lower_expr(&a.right, text, scoping),
        Expression::SequenceExpression(s) => s
            .expressions
            .last()
            .map_or(ValueExpr::Unknown, |last| lower_expr(last, text, scoping)),
        _ => ValueExpr::Unknown,
    }
}

fn lower_member_key_expr(expr: &Expression<'_>, text: &str) -> MemberKeyIr {
    let mut e = expr;
    while let Expression::ParenthesizedExpression(p) = e {
        e = &p.expression;
    }
    match e {
        Expression::StringLiteral(s) => MemberKeyIr::Static(s.value.as_str().to_owned()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
            let val = t.quasis[0]
                .value
                .cooked
                .as_deref()
                .unwrap_or(t.quasis[0].value.raw.as_str());
            MemberKeyIr::Static(val.to_owned())
        }
        Expression::NumericLiteral(n) => {
            if n.value.fract() == 0.0 && n.value.is_finite() {
                MemberKeyIr::SignedInt(n.value as i64)
            } else {
                MemberKeyIr::Static(slice_span_str(text, n.span).to_owned())
            }
        }
        Expression::UnaryExpression(u)
            if matches!(
                u.operator,
                UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus
            ) =>
        {
            if let Expression::NumericLiteral(n) = &u.argument
                && n.value.fract() == 0.0
                && n.value.is_finite()
            {
                let v = n.value as i64;
                let signed = if u.operator == UnaryOperator::UnaryNegation {
                    -v
                } else {
                    v
                };
                MemberKeyIr::SignedInt(signed)
            } else {
                MemberKeyIr::Dynamic
            }
        }
        _ => MemberKeyIr::Dynamic,
    }
}

fn extract_static_property_key(key: &PropertyKey<'_>, text: &str) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_owned()),
        PropertyKey::PrivateIdentifier(id) => Some(format!("#{}", id.name.as_str())),
        _ => lower_member_key_expr(key.to_expression(), text).as_property_name(),
    }
}

fn lower_ts_type(ty: &TSType<'_>, text: &str, scoping: &Scoping) -> TypeExpr {
    match ty {
        TSType::TSStringKeyword(_) => TypeExpr::Primitive("string".to_owned()),
        TSType::TSNumberKeyword(_) => TypeExpr::Primitive("number".to_owned()),
        TSType::TSBooleanKeyword(_) => TypeExpr::Primitive("boolean".to_owned()),
        TSType::TSBigIntKeyword(_) => TypeExpr::Primitive("bigint".to_owned()),
        TSType::TSSymbolKeyword(_) => TypeExpr::Primitive("symbol".to_owned()),
        TSType::TSVoidKeyword(_) => TypeExpr::Primitive("void".to_owned()),
        TSType::TSUndefinedKeyword(_) => TypeExpr::Primitive("undefined".to_owned()),
        TSType::TSNullKeyword(_) => TypeExpr::Primitive("null".to_owned()),
        TSType::TSNeverKeyword(_) => TypeExpr::Primitive("never".to_owned()),
        TSType::TSObjectKeyword(_) => TypeExpr::Primitive("object".to_owned()),
        TSType::TSAnyKeyword(_) => TypeExpr::Any,
        TSType::TSUnknownKeyword(_) => TypeExpr::UnknownKeyword,
        TSType::TSLiteralType(l) => TypeExpr::Literal(slice_span_str(text, l.span).to_owned()),
        TSType::TSParenthesizedType(p) => lower_ts_type(&p.type_annotation, text, scoping),
        TSType::TSArrayType(a) => {
            TypeExpr::Array(Box::new(lower_ts_type(&a.element_type, text, scoping)))
        }
        TSType::TSTupleType(t) => {
            let slots = t
                .element_types
                .iter()
                .map(|el| match el {
                    TSTupleElement::TSOptionalType(o) => {
                        TupleSlotIr::Optional(lower_ts_type(&o.type_annotation, text, scoping))
                    }
                    TSTupleElement::TSRestType(r) => {
                        TupleSlotIr::Rest(lower_ts_type(&r.type_annotation, text, scoping))
                    }
                    TSTupleElement::TSNamedTupleMember(m) => {
                        let inner = match &m.element_type {
                            TSTupleElement::TSOptionalType(o) => {
                                lower_ts_type(&o.type_annotation, text, scoping)
                            }
                            TSTupleElement::TSRestType(r) => {
                                lower_ts_type(&r.type_annotation, text, scoping)
                            }
                            _ => lower_ts_type(m.element_type.to_ts_type(), text, scoping),
                        };
                        if m.optional {
                            TupleSlotIr::Optional(inner)
                        } else {
                            TupleSlotIr::Normal(inner)
                        }
                    }
                    _ => TupleSlotIr::Normal(lower_ts_type(el.to_ts_type(), text, scoping)),
                })
                .collect();
            TypeExpr::Tuple(slots)
        }
        TSType::TSTypeLiteral(lit) => {
            TypeExpr::Object(lower_ts_signatures(&lit.members, text, scoping))
        }
        TSType::TSUnionType(u) => TypeExpr::Union(
            u.types
                .iter()
                .map(|t| lower_ts_type(t, text, scoping))
                .collect(),
        ),
        TSType::TSIntersectionType(i) => TypeExpr::Intersection(
            i.types
                .iter()
                .map(|t| lower_ts_type(t, text, scoping))
                .collect(),
        ),
        TSType::TSFunctionType(f) => {
            let params = f
                .params
                .items
                .iter()
                .map(|p| {
                    let name = match &p.pattern {
                        BindingPattern::BindingIdentifier(id) => id.name.as_str().to_owned(),
                        other => slice_span_str(text, other.span()).to_owned(),
                    };
                    let p_ty = p
                        .type_annotation
                        .as_ref()
                        .map_or(TypeExpr::Any, |ta| {
                            lower_ts_type(&ta.type_annotation, text, scoping)
                        });
                    (name, p.optional, p_ty)
                })
                .collect();
            let ret = lower_ts_type(&f.return_type.type_annotation, text, scoping);
            TypeExpr::Function {
                params,
                ret: Box::new(ret),
            }
        }
        TSType::TSTypeReference(r) => {
            let (name, local_sym) = match &r.type_name {
                TSTypeName::IdentifierReference(id) => {
                    let sym = id
                        .reference_id
                        .get()
                        .and_then(|rid| scoping.get_reference(rid).symbol_id())
                        .map(|s| s.index())
                        .or_else(|| {
                            scoping
                                .find_binding(scoping.root_scope_id(), id.name)
                                .map(|s| s.index())
                        });
                    (id.name.as_str().to_owned(), sym)
                }
                TSTypeName::QualifiedName(qn) => (slice_span_str(text, qn.span).to_owned(), None),
                TSTypeName::ThisExpression(_) => ("this".to_owned(), None),
            };
            let type_args = r
                .type_arguments
                .as_ref()
                .map(|ta| {
                    ta.params
                        .iter()
                        .map(|p| lower_ts_type(p, text, scoping))
                        .collect()
                })
                .unwrap_or_default();
            TypeExpr::Ref {
                name,
                type_args,
                local_sym,
            }
        }
        TSType::TSTypeQuery(q) => {
            if let TSTypeQueryExprName::IdentifierReference(id) = &q.expr_name {
                let expr = if let Some(ref_id) = id.reference_id.get()
                    && let Some(sym_id) = scoping.get_reference(ref_id).symbol_id()
                {
                    ValueExpr::SymbolRef(sym_id.index())
                } else {
                    ValueExpr::UnresolvedIdent(id.name.as_str().to_owned())
                };
                return TypeExpr::Typeof(Box::new(expr));
            }
            TypeExpr::Raw(normalize_type(slice_span_str(text, q.span)))
        }
        other => TypeExpr::Raw(normalize_type(slice_span_str(text, other.span()))),
    }
}

fn lower_ts_signatures(
    sigs: &[TSSignature<'_>],
    text: &str,
    scoping: &Scoping,
) -> Vec<TypePropIr> {
    let mut out = Vec::new();
    for sig in sigs {
        match sig {
            TSSignature::TSPropertySignature(p) => {
                if let Some(key) = extract_static_property_key(&p.key, text) {
                    let ty = p.type_annotation.as_ref().map_or(TypeExpr::Any, |ta| {
                        lower_ts_type(&ta.type_annotation, text, scoping)
                    });
                    out.push(TypePropIr {
                        key,
                        optional: p.optional,
                        ty,
                        decl_offset: p.span.start as usize,
                    });
                }
            }
            TSSignature::TSMethodSignature(m) => {
                if let Some(key) = extract_static_property_key(&m.key, text) {
                    let params = m
                        .params
                        .items
                        .iter()
                        .map(|p| {
                            let name = match &p.pattern {
                                BindingPattern::BindingIdentifier(id) => {
                                    id.name.as_str().to_owned()
                                }
                                other => slice_span_str(text, other.span()).to_owned(),
                            };
                            let p_ty = p.type_annotation.as_ref().map_or(TypeExpr::Any, |ta| {
                                lower_ts_type(&ta.type_annotation, text, scoping)
                            });
                            (name, p.optional, p_ty)
                        })
                        .collect();
                    let ret = m.return_type.as_ref().map_or(TypeExpr::Any, |rt| {
                        lower_ts_type(&rt.type_annotation, text, scoping)
                    });
                    out.push(TypePropIr {
                        key,
                        optional: m.optional,
                        ty: TypeExpr::Function {
                            params,
                            ret: Box::new(ret),
                        },
                        decl_offset: m.span.start as usize,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn slice_span_str(text: &str, span: oxc_span::Span) -> &str {
    let s = (span.start as usize).min(text.len());
    let e = (span.end as usize).min(text.len()).max(s);
    &text[s..e]
}

// ============================================================================
// Multi-Module Type Evaluation & Definition Resolution
// ============================================================================

#[derive(Debug, Clone)]
struct DeclLocation {
    module_id: ModuleId,
    offset: usize,
    name: String,
}

#[derive(Debug, Clone)]
struct EvalMember {
    key: String,
    optional: bool,
    ty: EvalType,
    decl: Option<DeclLocation>,
}

#[derive(Debug, Clone)]
enum EvalType {
    Primitive(String),
    Literal {
        literal: String,
        widened: String,
    },
    Object(Vec<EvalMember>),
    Array(Box<EvalType>),
    Tuple(Vec<EvalType>),
    Union(Vec<EvalType>),
    Function {
        type_params: Vec<String>,
        params: Vec<(String, Option<EvalType>)>,
        ret: Box<EvalType>,
        closure_body: Option<(ModuleId, Vec<ParamIr>, Vec<ValueExpr>)>,
    },
    NamedRef {
        display: String,
        target: Option<(ModuleId, usize)>,
        type_args: Vec<EvalType>,
    },
    ClassConstructor {
        name: String,
        module_id: ModuleId,
        sym_idx: usize,
    },
    Namespace(ModuleId),
    Unknown,
}

impl EvalType {
    fn widen(self) -> Self {
        match self {
            Self::Literal { widened, .. } => Self::Primitive(widened),
            other => other,
        }
    }

    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    fn display_string(&self) -> Option<String> {
        if matches!(self, Self::Function { ret, .. } if ret.is_unknown()) {
            return None;
        }
        let raw = self.format_inner();
        useful_type(&raw)
    }

    fn format_inner(&self) -> String {
        match self {
            Self::Primitive(s) => s.clone(),
            Self::Literal { literal, .. } => literal.clone(),
            Self::Object(members) => {
                if members.is_empty() {
                    return "{}".to_owned();
                }
                let parts: Vec<String> = members
                    .iter()
                    .map(|m| {
                        let key_fmt = if is_simple_ident(&m.key) {
                            m.key.clone()
                        } else {
                            serde_json::to_string(&m.key).unwrap_or_else(|_| m.key.clone())
                        };
                        let opt = if m.optional { "?" } else { "" };
                        let ty_str = if m.ty.is_unknown() {
                            "any".to_owned()
                        } else {
                            m.ty.format_inner()
                        };
                        format!("{key_fmt}{opt}: {ty_str}")
                    })
                    .collect();
                format!("{{ {} }}", parts.join("; "))
            }
            Self::Array(elem) => {
                let inner = elem.format_inner();
                if matches!(**elem, Self::Union(_) | Self::Function { .. }) {
                    format!("({inner})[]")
                } else {
                    format!("{inner}[]")
                }
            }
            Self::Tuple(slots) => {
                let parts: Vec<String> = slots.iter().map(Self::format_inner).collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Union(items) => {
                let mut unique = Vec::new();
                for it in items {
                    let s = it.format_inner();
                    if !unique.contains(&s) {
                        unique.push(s);
                    }
                }
                unique.join(" | ")
            }
            Self::Function { params, ret, .. } => {
                let ps: Vec<String> = params
                    .iter()
                    .map(|(n, ty)| {
                        let t = ty
                            .as_ref()
                            .filter(|t| !t.is_unknown())
                            .map_or_else(|| "any".to_owned(), Self::format_inner);
                        format!("{n}: {t}")
                    })
                    .collect();
                let r = if ret.is_unknown() {
                    "void".to_owned()
                } else {
                    ret.format_inner()
                };
                format!("({}) => {r}", ps.join(", "))
            }
            Self::NamedRef {
                display, type_args, ..
            } => {
                if type_args.is_empty() {
                    display.clone()
                } else {
                    let args: Vec<String> = type_args.iter().map(Self::format_inner).collect();
                    format!("{display}<{}>", args.join(", "))
                }
            }
            Self::ClassConstructor { name, .. } => format!("typeof {name}"),
            Self::Namespace(_) => "object".to_owned(),
            Self::Unknown => String::new(),
        }
    }
}

fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn useful_type(raw: &str) -> Option<String> {
    let mut cleaned = raw.to_owned();
    while let Some(idx) = cleaned.find("import(\"") {
        if let Some(end_quote) = cleaned[idx + 8..].find("\").") {
            cleaned.replace_range(idx..idx + 8 + end_quote + 3, "");
        } else {
            break;
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() || matches!(trimmed, "any" | "error") {
        return None;
    }
    if trimmed.chars().count() > 72 {
        let head: String = trimmed.chars().take(71).collect();
        Some(format!("{head}…"))
    } else {
        Some(trimmed.to_owned())
    }
}

struct CallEvalSite<'a> {
    caller_mod: &'a ModuleId,
    type_args: &'a [TypeExpr],
    args: &'a [ValueExpr],
    type_env: &'a HashMap<String, EvalType>,
}

struct WorkspaceEngine {
    config: WorkspaceConfig,
    virtual_file: Option<(String, String)>,
    modules: HashMap<ModuleId, Arc<ModuleModel>>,
    resolved_cache: HashMap<(PathBuf, String), Option<PathBuf>>,
}

impl WorkspaceEngine {
    fn new(config: WorkspaceConfig, virtual_file: Option<(String, String)>) -> Self {
        Self {
            config,
            virtual_file,
            modules: HashMap::new(),
            resolved_cache: HashMap::new(),
        }
    }

    fn get_module(&mut self, id: &ModuleId) -> Option<Arc<ModuleModel>> {
        if let Some(existing) = self.modules.get(id) {
            return Some(Arc::clone(existing));
        }
        let model = match id {
            ModuleId::Virtual => {
                let (ref vname, ref vtext) = self.virtual_file.clone()?;
                let vpath = Path::new(vname);
                let containing_dir = if vpath.is_absolute() {
                    vpath
                        .parent()
                        .unwrap_or(self.config.cwd.as_path())
                        .to_path_buf()
                } else {
                    self.config.cwd.clone()
                };
                Arc::new(ModuleModel::analyze(
                    containing_dir,
                    None,
                    Some(vname.as_str()),
                    vtext.clone(),
                ))
            }
            ModuleId::Real(path) => {
                if !within_workspace(path, &self.config.root) {
                    return None;
                }
                let text = read_utf8_file(path)?;
                let containing_dir = path
                    .parent()
                    .unwrap_or(self.config.cwd.as_path())
                    .to_path_buf();
                let real_path = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                Arc::new(ModuleModel::analyze(
                    containing_dir,
                    Some(real_path),
                    path.to_str(),
                    text,
                ))
            }
        };
        self.modules.insert(id.clone(), Arc::clone(&model));
        Some(model)
    }

    fn resolve_import(&mut self, from_module: &ModuleId, specifier: &str) -> Option<ModuleId> {
        let model = self.get_module(from_module)?;
        let key = (model.containing_dir.clone(), specifier.to_owned());
        let resolved_path = if let Some(cached) = self.resolved_cache.get(&key) {
            cached.clone()?
        } else {
            let found = resolve_module_specifier(specifier, &model.containing_dir, &self.config);
            let canonical = found.and_then(|p| fs::canonicalize(&p).ok());
            self.resolved_cache.insert(key, canonical.clone());
            canonical?
        };
        Some(ModuleId::Real(resolved_path))
    }

    fn resolve_export(
        &mut self,
        module_id: &ModuleId,
        export_name: &str,
        visited: &mut HashSet<(ModuleId, String)>,
    ) -> Option<(ModuleId, ExportResolution)> {
        if !visited.insert((module_id.clone(), export_name.to_owned())) {
            return None;
        }
        let model = self.get_module(module_id)?;
        if let Some(entry) = model.exports.get(export_name).cloned() {
            return match entry {
                ExportEntry::Local(sym_idx) => {
                    Some((module_id.clone(), ExportResolution::Symbol(sym_idx)))
                }
                ExportEntry::DefaultExpr { expr, decl_offset } => Some((
                    module_id.clone(),
                    ExportResolution::DefaultExpr { expr, decl_offset },
                )),
                ExportEntry::ReExport {
                    specifier,
                    imported,
                } => {
                    let target_mod = self.resolve_import(module_id, &specifier)?;
                    self.resolve_export(&target_mod, &imported, visited)
                }
                ExportEntry::ReExportNamespace { specifier } => {
                    let target_mod = self.resolve_import(module_id, &specifier)?;
                    Some((target_mod, ExportResolution::Namespace))
                }
            };
        }

        if export_name != "default" {
            for star_spec in model.star_reexports.clone() {
                if let Some(target_mod) = self.resolve_import(module_id, &star_spec)
                    && let Some(found) = self.resolve_export(&target_mod, export_name, visited)
                {
                    return Some(found);
                }
            }
        }
        None
    }

    fn resolve_symbol_target(
        &mut self,
        module_id: &ModuleId,
        sym_idx: usize,
        visited: &mut HashSet<(ModuleId, usize)>,
    ) -> Option<ResolvedTarget> {
        if !visited.insert((module_id.clone(), sym_idx)) {
            return None;
        }
        let model = self.get_module(module_id)?;
        let entry = model.symbols.get(sym_idx)?.clone();
        match entry.origin {
            SymbolOrigin::ImportNamed {
                specifier,
                imported,
            } => {
                let target_mod = self.resolve_import(module_id, &specifier)?;
                let mut exp_vis = HashSet::new();
                match self.resolve_export(&target_mod, &imported, &mut exp_vis)? {
                    (m, ExportResolution::Symbol(s)) => self.resolve_symbol_target(&m, s, visited),
                    (m, ExportResolution::DefaultExpr { expr, decl_offset }) => {
                        Some(ResolvedTarget::DefaultExpr {
                            module_id: m,
                            name: entry.name,
                            decl_offset,
                            expr,
                        })
                    }
                    (m, ExportResolution::Namespace) => Some(ResolvedTarget::Namespace {
                        module_id: m,
                        name: entry.name,
                    }),
                }
            }
            SymbolOrigin::ImportDefault { specifier } => {
                let target_mod = self.resolve_import(module_id, &specifier)?;
                let mut exp_vis = HashSet::new();
                match self.resolve_export(&target_mod, "default", &mut exp_vis)? {
                    (m, ExportResolution::Symbol(s)) => self.resolve_symbol_target(&m, s, visited),
                    (m, ExportResolution::DefaultExpr { expr, decl_offset }) => {
                        Some(ResolvedTarget::DefaultExpr {
                            module_id: m,
                            name: entry.name,
                            decl_offset,
                            expr,
                        })
                    }
                    (m, ExportResolution::Namespace) => Some(ResolvedTarget::Namespace {
                        module_id: m,
                        name: entry.name,
                    }),
                }
            }
            SymbolOrigin::ImportNamespace { specifier } => {
                let target_mod = self.resolve_import(module_id, &specifier)?;
                // Verify target module is readable within workspace.
                self.get_module(&target_mod)?;
                Some(ResolvedTarget::Namespace {
                    module_id: target_mod,
                    name: entry.name,
                })
            }
            _ => Some(ResolvedTarget::Symbol {
                module_id: module_id.clone(),
                sym_idx,
                name: entry.name,
                decl_offset: entry.decl_offset,
            }),
        }
    }

    fn eval_symbol_type(
        &mut self,
        module_id: &ModuleId,
        sym_idx: usize,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        if depth > 24 {
            return EvalType::Unknown;
        }
        let mut sym_vis = HashSet::new();
        let Some(resolved) = self.resolve_symbol_target(module_id, sym_idx, &mut sym_vis) else {
            return EvalType::Unknown;
        };
        match resolved {
            ResolvedTarget::Namespace { module_id: m, .. } => EvalType::Namespace(m),
            ResolvedTarget::DefaultExpr {
                module_id: m, expr, ..
            } => self.eval_value_expr(&m, &expr, false, &HashMap::new(), active, depth + 1),
            ResolvedTarget::Symbol {
                module_id: m,
                sym_idx: s,
                ..
            } => {
                if !active.insert((m.clone(), s)) {
                    return EvalType::Unknown;
                }
                let res = self.eval_local_symbol(&m, s, active, depth + 1);
                active.remove(&(m, s));
                res
            }
        }
    }

    fn eval_local_symbol(
        &mut self,
        module_id: &ModuleId,
        sym_idx: usize,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        let Some(model) = self.get_module(module_id) else {
            return EvalType::Unknown;
        };
        let Some(entry) = model.symbols.get(sym_idx).cloned() else {
            return EvalType::Unknown;
        };
        match entry.origin {
            SymbolOrigin::Value {
                is_const,
                explicit_type,
                init,
            } => {
                if let Some(ty_ir) = explicit_type {
                    return self.eval_type_expr(module_id, &ty_ir, &HashMap::new(), active, depth + 1);
                }
                if let Some(init_expr) = init {
                    let inferred = self.eval_value_expr(
                        module_id,
                        &init_expr,
                        false,
                        &HashMap::new(),
                        active,
                        depth + 1,
                    );
                    return if is_const { inferred } else { inferred.widen() };
                }
                EvalType::Unknown
            }
            SymbolOrigin::Class { name, .. } => EvalType::ClassConstructor {
                name,
                module_id: module_id.clone(),
                sym_idx,
            },
            SymbolOrigin::TypeDecl { name, .. } => EvalType::NamedRef {
                display: name,
                target: Some((module_id.clone(), sym_idx)),
                type_args: Vec::new(),
            },
            SymbolOrigin::Enum { name, .. } => EvalType::NamedRef {
                display: name,
                target: Some((module_id.clone(), sym_idx)),
                type_args: Vec::new(),
            },
            _ => EvalType::Unknown,
        }
    }

    fn eval_type_expr(
        &mut self,
        module_id: &ModuleId,
        ty: &TypeExpr,
        type_env: &HashMap<String, EvalType>,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        if depth > 24 {
            return EvalType::Unknown;
        }
        match ty {
            TypeExpr::Primitive(s) => EvalType::Primitive(s.clone()),
            TypeExpr::Any => EvalType::Unknown,
            TypeExpr::UnknownKeyword => EvalType::Primitive("unknown".to_owned()),
            TypeExpr::Literal(s) => EvalType::Literal {
                literal: s.clone(),
                widened: s.clone(),
            },
            TypeExpr::Object(props) => {
                let members = props
                    .iter()
                    .map(|p| EvalMember {
                        key: p.key.clone(),
                        optional: p.optional,
                        ty: self.eval_type_expr(module_id, &p.ty, type_env, active, depth + 1),
                        decl: Some(DeclLocation {
                            module_id: module_id.clone(),
                            offset: p.decl_offset,
                            name: p.key.clone(),
                        }),
                    })
                    .collect();
                EvalType::Object(members)
            }
            TypeExpr::Array(elem) => EvalType::Array(Box::new(self.eval_type_expr(
                module_id,
                elem,
                type_env,
                active,
                depth + 1,
            ))),
            TypeExpr::Tuple(slots) => {
                let elems = slots
                    .iter()
                    .map(|s| match s {
                        TupleSlotIr::Normal(t) | TupleSlotIr::Optional(t) | TupleSlotIr::Rest(t) => {
                            self.eval_type_expr(module_id, t, type_env, active, depth + 1)
                        }
                    })
                    .collect();
                EvalType::Tuple(elems)
            }
            TypeExpr::Union(items) => EvalType::Union(
                items
                    .iter()
                    .map(|t| self.eval_type_expr(module_id, t, type_env, active, depth + 1))
                    .collect(),
            ),
            TypeExpr::Intersection(items) => {
                let mut merged_members: Vec<EvalMember> = Vec::new();
                let mut all_objects = !items.is_empty();
                let mut parts = Vec::new();
                for item in items {
                    let ev = self.eval_type_expr(module_id, item, type_env, active, depth + 1);
                    if let Some(obj_members) = self.expand_members_of(&ev, active, depth + 1) {
                        for m in obj_members {
                            if !merged_members.iter().any(|existing| existing.key == m.key) {
                                merged_members.push(m);
                            }
                        }
                    } else {
                        all_objects = false;
                    }
                    parts.push(ev.format_inner());
                }
                if all_objects && !merged_members.is_empty() {
                    EvalType::Object(merged_members)
                } else {
                    EvalType::Primitive(parts.join(" & "))
                }
            }
            TypeExpr::Function { params, ret } => EvalType::Function {
                type_params: Vec::new(),
                params: params
                    .iter()
                    .map(|(n, _, t)| {
                        (
                            n.clone(),
                            Some(self.eval_type_expr(module_id, t, type_env, active, depth + 1)),
                        )
                    })
                    .collect(),
                ret: Box::new(self.eval_type_expr(module_id, ret, type_env, active, depth + 1)),
                closure_body: None,
            },
            TypeExpr::Ref {
                name,
                type_args,
                local_sym,
            } => {
                if let Some(bound) = type_env.get(name) {
                    return bound.clone();
                }
                let eval_args: Vec<EvalType> = type_args
                    .iter()
                    .map(|a| self.eval_type_expr(module_id, a, type_env, active, depth + 1))
                    .collect();
                if matches!(name.as_str(), "Array" | "ReadonlyArray")
                    && let Some(first) = eval_args.first()
                {
                    return EvalType::Array(Box::new(first.clone()));
                }
                let resolved_target = local_sym.and_then(|sym| {
                    let mut vis = HashSet::new();
                    match self.resolve_symbol_target(module_id, sym, &mut vis)? {
                        ResolvedTarget::Symbol {
                            module_id: m,
                            sym_idx: s,
                            ..
                        } => Some((m, s)),
                        _ => None,
                    }
                });
                EvalType::NamedRef {
                    display: name.clone(),
                    target: resolved_target,
                    type_args: eval_args,
                }
            }
            TypeExpr::Typeof(expr) => self
                .eval_value_expr(module_id, expr, false, type_env, active, depth + 1)
                .widen(),
            TypeExpr::Raw(s) => EvalType::Primitive(s.clone()),
        }
    }

    fn eval_value_expr(
        &mut self,
        module_id: &ModuleId,
        expr: &ValueExpr,
        const_ctx: bool,
        type_env: &HashMap<String, EvalType>,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        if depth > 24 {
            return EvalType::Unknown;
        }
        match expr {
            ValueExpr::SymbolRef(sym_idx) => {
                self.eval_symbol_type(module_id, *sym_idx, active, depth + 1)
            }
            ValueExpr::UnresolvedIdent(name) => {
                if name == "undefined" {
                    EvalType::Primitive("undefined".to_owned())
                } else {
                    EvalType::Unknown
                }
            }
            ValueExpr::Literal { literal, widened } => EvalType::Literal {
                literal: literal.clone(),
                widened: widened.clone(),
            },
            ValueExpr::Object(props) => {
                let mut members: Vec<EvalMember> = Vec::new();
                for p in props {
                    match p {
                        ObjectPropIr::Prop {
                            key,
                            val,
                            decl_offset,
                        } => {
                            let raw_ty = self.eval_value_expr(
                                module_id,
                                val,
                                const_ctx,
                                type_env,
                                active,
                                depth + 1,
                            );
                            let prop_ty = if const_ctx { raw_ty } else { raw_ty.widen() };
                            let member = EvalMember {
                                key: key.clone(),
                                optional: false,
                                ty: prop_ty,
                                decl: Some(DeclLocation {
                                    module_id: module_id.clone(),
                                    offset: *decl_offset,
                                    name: key.clone(),
                                }),
                            };
                            if let Some(existing) = members.iter_mut().find(|m| m.key == *key) {
                                *existing = member;
                            } else {
                                members.push(member);
                            }
                        }
                        ObjectPropIr::Spread(spread_expr) => {
                            let spread_ty = self.eval_value_expr(
                                module_id,
                                spread_expr,
                                const_ctx,
                                type_env,
                                active,
                                depth + 1,
                            );
                            if let Some(spread_members) =
                                self.expand_members_of(&spread_ty, active, depth + 1)
                            {
                                for sm in spread_members {
                                    if let Some(existing) =
                                        members.iter_mut().find(|m| m.key == sm.key)
                                    {
                                        *existing = sm;
                                    } else {
                                        members.push(sm);
                                    }
                                }
                            }
                        }
                    }
                }
                EvalType::Object(members)
            }
            ValueExpr::Array(elems) => {
                let mut evaluated: Vec<EvalType> = Vec::new();
                for elem in elems {
                    match elem {
                        ArrayElemIr::Normal(e) => {
                            let t = self.eval_value_expr(
                                module_id,
                                e,
                                const_ctx,
                                type_env,
                                active,
                                depth + 1,
                            );
                            evaluated.push(if const_ctx { t } else { t.widen() });
                        }
                        ArrayElemIr::Spread(e) => {
                            let t = self.eval_value_expr(
                                module_id,
                                e,
                                const_ctx,
                                type_env,
                                active,
                                depth + 1,
                            );
                            match t {
                                EvalType::Array(inner) => {
                                    evaluated.push(if const_ctx { *inner } else { inner.widen() });
                                }
                                EvalType::Tuple(slots) => {
                                    for slot in slots {
                                        evaluated
                                            .push(if const_ctx { slot } else { slot.widen() });
                                    }
                                }
                                other if !other.is_unknown() => {
                                    evaluated.push(if const_ctx { other } else { other.widen() });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if const_ctx {
                    return EvalType::Tuple(evaluated);
                }
                if evaluated.is_empty() {
                    return EvalType::Unknown;
                }
                let first_fmt = evaluated[0].format_inner();
                if evaluated.iter().all(|t| t.format_inner() == first_fmt) {
                    EvalType::Array(Box::new(evaluated.into_iter().next().unwrap()))
                } else {
                    EvalType::Array(Box::new(merge_types(evaluated)))
                }
            }
            ValueExpr::Function {
                is_async,
                type_params,
                params,
                explicit_return,
                return_exprs,
            } => {
                let eval_params: Vec<(String, Option<EvalType>)> = params
                    .iter()
                    .map(|p| {
                        (
                            p.name.clone(),
                            p.ty.as_ref().map(|t| {
                                self.eval_type_expr(module_id, t, type_env, active, depth + 1)
                            }),
                        )
                    })
                    .collect();
                let raw_ret = if let Some(ret_ir) = explicit_return {
                    self.eval_type_expr(module_id, ret_ir, type_env, active, depth + 1)
                } else {
                    self.infer_return_exprs(module_id, return_exprs, type_env, active, depth + 1)
                };
                let ret = if *is_async
                    && explicit_return.is_none()
                    && !raw_ret.is_unknown()
                    && !matches!(&raw_ret, EvalType::NamedRef { display, .. } if display == "Promise")
                {
                    EvalType::NamedRef {
                        display: "Promise".to_owned(),
                        target: None,
                        type_args: vec![raw_ret],
                    }
                } else {
                    raw_ret
                };
                EvalType::Function {
                    type_params: type_params.clone(),
                    params: eval_params,
                    ret: Box::new(ret),
                    closure_body: if !type_params.is_empty() && explicit_return.is_none() {
                        Some((module_id.clone(), params.clone(), return_exprs.clone()))
                    } else {
                        None
                    },
                }
            }
            ValueExpr::OptionalChain(inner) => {
                let t =
                    self.eval_value_expr(module_id, inner, const_ctx, type_env, active, depth + 1);
                if t.is_unknown() {
                    EvalType::Unknown
                } else {
                    merge_types(vec![t, EvalType::Primitive("undefined".to_owned())])
                }
            }
            ValueExpr::Call {
                callee,
                type_args,
                args,
            } => {
                let callee_ty = self.eval_value_expr(
                    module_id,
                    callee,
                    false,
                    type_env,
                    active,
                    depth + 1,
                );
                if callee_ty.is_unknown()
                    && let ValueExpr::UnresolvedIdent(builtin) = callee.as_ref()
                {
                    match builtin.as_str() {
                        "BigInt" => return EvalType::Primitive("bigint".to_owned()),
                        "String" => return EvalType::Primitive("string".to_owned()),
                        "Number" => return EvalType::Primitive("number".to_owned()),
                        "Boolean" => return EvalType::Primitive("boolean".to_owned()),
                        _ => {}
                    }
                }
                let site = CallEvalSite {
                    caller_mod: module_id,
                    type_args,
                    args,
                    type_env,
                };
                self.eval_call_return(&site, &callee_ty, active, depth + 1)
            }
            ValueExpr::New { callee, type_args } => {
                let callee_ty = self.eval_value_expr(
                    module_id,
                    callee,
                    false,
                    type_env,
                    active,
                    depth + 1,
                );
                match callee_ty {
                    EvalType::ClassConstructor {
                        name,
                        module_id: cls_mod,
                        sym_idx,
                    } => {
                        let eval_args: Vec<EvalType> = type_args
                            .iter()
                            .map(|t| {
                                self.eval_type_expr(module_id, t, type_env, active, depth + 1)
                            })
                            .collect();
                        EvalType::NamedRef {
                            display: name,
                            target: Some((cls_mod, sym_idx)),
                            type_args: eval_args,
                        }
                    }
                    _ => EvalType::Unknown,
                }
            }
            ValueExpr::Member { object, key } => {
                let recv_ty = self.eval_value_expr(
                    module_id,
                    object,
                    false,
                    type_env,
                    active,
                    depth + 1,
                );
                self.eval_member_access(&recv_ty, key, active, depth + 1)
                    .0
            }
            ValueExpr::As { expr, ty, is_const } => {
                if *is_const {
                    self.eval_value_expr(module_id, expr, true, type_env, active, depth + 1)
                } else {
                    self.eval_type_expr(module_id, ty, type_env, active, depth + 1)
                }
            }
            ValueExpr::Satisfies { expr, ty } => {
                let val_ty =
                    self.eval_value_expr(module_id, expr, const_ctx, type_env, active, depth + 1);
                if val_ty.is_unknown() {
                    self.eval_type_expr(module_id, ty, type_env, active, depth + 1)
                } else {
                    val_ty
                }
            }
            ValueExpr::NonNull(inner) => {
                let t =
                    self.eval_value_expr(module_id, inner, const_ctx, type_env, active, depth + 1);
                strip_nullish(t)
            }
            ValueExpr::Await(inner) => {
                let t =
                    self.eval_value_expr(module_id, inner, false, type_env, active, depth + 1);
                match t {
                    EvalType::NamedRef {
                        display,
                        mut type_args,
                        ..
                    } if display == "Promise" && !type_args.is_empty() => type_args.swap_remove(0),
                    other => other,
                }
            }
            ValueExpr::Unary { op, arg } => match op {
                UnaryOpIr::Not => EvalType::Primitive("boolean".to_owned()),
                UnaryOpIr::Typeof => EvalType::Primitive("string".to_owned()),
                UnaryOpIr::Void => EvalType::Primitive("undefined".to_owned()),
                UnaryOpIr::Numeric => {
                    let arg_ty = self
                        .eval_value_expr(module_id, arg, false, type_env, active, depth + 1)
                        .widen();
                    if matches!(&arg_ty, EvalType::Primitive(s) if s == "bigint") {
                        EvalType::Primitive("bigint".to_owned())
                    } else {
                        EvalType::Primitive("number".to_owned())
                    }
                }
            },
            ValueExpr::Binary { op, left, right } => match op {
                BinaryOpIr::Boolean => EvalType::Primitive("boolean".to_owned()),
                BinaryOpIr::Numeric => EvalType::Primitive("number".to_owned()),
                BinaryOpIr::Add => {
                    let lt = self
                        .eval_value_expr(module_id, left, false, type_env, active, depth + 1)
                        .widen();
                    let rt = self
                        .eval_value_expr(module_id, right, false, type_env, active, depth + 1)
                        .widen();
                    match (&lt, &rt) {
                        (EvalType::Primitive(s), _) | (_, EvalType::Primitive(s))
                            if s == "string" =>
                        {
                            EvalType::Primitive("string".to_owned())
                        }
                        (EvalType::Primitive(a), EvalType::Primitive(b))
                            if a == "number" && b == "number" =>
                        {
                            EvalType::Primitive("number".to_owned())
                        }
                        (EvalType::Primitive(a), EvalType::Primitive(b))
                            if a == "bigint" && b == "bigint" =>
                        {
                            EvalType::Primitive("bigint".to_owned())
                        }
                        _ => EvalType::Unknown,
                    }
                }
            },
            ValueExpr::Logical { op, left, right } => {
                let lt = self.eval_value_expr(module_id, left, false, type_env, active, depth + 1);
                let rt = self.eval_value_expr(module_id, right, false, type_env, active, depth + 1);
                match op {
                    LogicalOpIr::And => rt.widen(),
                    LogicalOpIr::Or | LogicalOpIr::Nullish => {
                        merge_types(vec![strip_nullish(lt.widen()), rt.widen()])
                    }
                }
            }
            ValueExpr::Conditional {
                consequent,
                alternate,
            } => {
                let ct =
                    self.eval_value_expr(module_id, consequent, false, type_env, active, depth + 1);
                let at =
                    self.eval_value_expr(module_id, alternate, false, type_env, active, depth + 1);
                merge_types(vec![ct.widen(), at.widen()])
            }
            ValueExpr::Unknown => EvalType::Unknown,
        }
    }

    fn infer_return_exprs(
        &mut self,
        module_id: &ModuleId,
        return_exprs: &[ValueExpr],
        type_env: &HashMap<String, EvalType>,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        if return_exprs.is_empty() {
            return EvalType::Primitive("void".to_owned());
        }
        let mut evaluated = Vec::new();
        for r in return_exprs {
            let t = self
                .eval_value_expr(module_id, r, false, type_env, active, depth + 1)
                .widen();
            if !t.is_unknown() {
                evaluated.push(t);
            }
        }
        if evaluated.is_empty() {
            EvalType::Unknown
        } else {
            merge_types(evaluated)
        }
    }

    fn eval_call_return(
        &mut self,
        site: &CallEvalSite<'_>,
        callee_ty: &EvalType,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        match callee_ty {
            EvalType::Function {
                type_params,
                params,
                ret,
                closure_body,
            } => {
                if type_params.is_empty() {
                    return (**ret).clone();
                }
                let mut sub_env = site.type_env.clone();
                for (i, tp) in type_params.iter().enumerate() {
                    if let Some(explicit_arg) = site.type_args.get(i) {
                        let ev = self.eval_type_expr(
                            site.caller_mod,
                            explicit_arg,
                            site.type_env,
                            active,
                            depth + 1,
                        );
                        sub_env.insert(tp.clone(), ev);
                    }
                }
                for (i, (_, param_ty)) in params.iter().enumerate() {
                    if let Some(EvalType::NamedRef { display, .. }) = param_ty
                        && type_params.contains(display)
                        && !sub_env.contains_key(display)
                        && let Some(arg_expr) = site.args.get(i)
                    {
                        let arg_ty = self
                            .eval_value_expr(
                                site.caller_mod,
                                arg_expr,
                                false,
                                site.type_env,
                                active,
                                depth + 1,
                            )
                            .widen();
                        if !arg_ty.is_unknown() {
                            sub_env.insert(display.clone(), arg_ty);
                        }
                    }
                }
                if let EvalType::NamedRef { display, .. } = &**ret
                    && let Some(bound) = sub_env.get(display)
                {
                    return bound.clone();
                }
                if let Some((fn_mod, _, ret_exprs)) = closure_body {
                    return self.infer_return_exprs(fn_mod, ret_exprs, &sub_env, active, depth + 1);
                }
                (**ret).clone()
            }
            EvalType::NamedRef {
                target: Some((m, sym)),
                ..
            } => {
                // Calling an interface/type alias with a call signature or function alias.
                let expanded = self.expand_named_type(m, *sym, active, depth + 1);
                if matches!(expanded, EvalType::Function { .. }) {
                    self.eval_call_return(site, &expanded, active, depth + 1)
                } else {
                    EvalType::Unknown
                }
            }
            _ => EvalType::Unknown,
        }
    }

    fn expand_named_type(
        &mut self,
        module_id: &ModuleId,
        sym_idx: usize,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> EvalType {
        if depth > 24 || !active.insert((module_id.clone(), sym_idx)) {
            return EvalType::Unknown;
        }
        let res = if let Some(model) = self.get_module(module_id)
            && let Some(entry) = model.symbols.get(sym_idx).cloned()
        {
            match entry.origin {
                SymbolOrigin::TypeDecl { def, .. } => {
                    self.eval_type_expr(module_id, &def, &HashMap::new(), active, depth + 1)
                }
                SymbolOrigin::Class { members, .. } => {
                    self.eval_value_expr(
                        module_id,
                        &ValueExpr::Object(members),
                        false,
                        &HashMap::new(),
                        active,
                        depth + 1,
                    )
                }
                SymbolOrigin::Enum { name, members } => {
                    let eval_members = members
                        .into_iter()
                        .map(|(k, off)| EvalMember {
                            key: k.clone(),
                            optional: false,
                            ty: EvalType::NamedRef {
                                display: name.clone(),
                                target: Some((module_id.clone(), sym_idx)),
                                type_args: Vec::new(),
                            },
                            decl: Some(DeclLocation {
                                module_id: module_id.clone(),
                                offset: off,
                                name: k,
                            }),
                        })
                        .collect();
                    EvalType::Object(eval_members)
                }
                _ => EvalType::Unknown,
            }
        } else {
            EvalType::Unknown
        };
        active.remove(&(module_id.clone(), sym_idx));
        res
    }

    fn expand_members_of(
        &mut self,
        ty: &EvalType,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> Option<Vec<EvalMember>> {
        if depth > 24 {
            return None;
        }
        match ty {
            EvalType::Object(members) => Some(members.clone()),
            EvalType::NamedRef {
                target: Some((m, s)),
                ..
            } => {
                let expanded = self.expand_named_type(m, *s, active, depth + 1);
                self.expand_members_of(&expanded, active, depth + 1)
            }
            EvalType::ClassConstructor {
                module_id, sym_idx, ..
            } => {
                // Enum values referenced directly as `MyEnum.Member`
                let expanded = self.expand_named_type(module_id, *sym_idx, active, depth + 1);
                self.expand_members_of(&expanded, active, depth + 1)
            }
            _ => None,
        }
    }

    fn eval_member_access(
        &mut self,
        recv_ty: &EvalType,
        key: &MemberKeyIr,
        active: &mut HashSet<(ModuleId, usize)>,
        depth: usize,
    ) -> (EvalType, Vec<DeclLocation>) {
        if depth > 24 {
            return (EvalType::Unknown, Vec::new());
        }
        let non_null = strip_nullish(recv_ty.clone());

        match &non_null {
            EvalType::Namespace(ns_mod) => {
                if let Some(prop_name) = key.as_property_name() {
                    let mut exp_vis = HashSet::new();
                    if let Some((target_mod, res)) =
                        self.resolve_export(ns_mod, &prop_name, &mut exp_vis)
                    {
                        match res {
                            ExportResolution::Symbol(sym_idx) => {
                                let mut s_vis = HashSet::new();
                                let decls = self
                                    .resolve_symbol_target(&target_mod, sym_idx, &mut s_vis)
                                    .and_then(ResolvedTarget::into_decl_location)
                                    .into_iter()
                                    .collect();
                                let ty =
                                    self.eval_symbol_type(&target_mod, sym_idx, active, depth + 1);
                                return (ty, decls);
                            }
                            ExportResolution::DefaultExpr { expr, decl_offset } => {
                                let ty = self.eval_value_expr(
                                    &target_mod,
                                    &expr,
                                    false,
                                    &HashMap::new(),
                                    active,
                                    depth + 1,
                                );
                                return (
                                    ty,
                                    vec![DeclLocation {
                                        module_id: target_mod,
                                        offset: decl_offset,
                                        name: prop_name,
                                    }],
                                );
                            }
                            ExportResolution::Namespace => {
                                return (EvalType::Namespace(target_mod), Vec::new());
                            }
                        }
                    }
                }
                return (EvalType::Unknown, Vec::new());
            }
            EvalType::Tuple(slots) => {
                if let MemberKeyIr::SignedInt(idx) = key {
                    if *idx >= 0
                        && let Some(slot_ty) = slots.get(*idx as usize)
                    {
                        return (slot_ty.clone(), Vec::new());
                    }
                    return (EvalType::Primitive("undefined".to_owned()), Vec::new());
                }
                if matches!(key, MemberKeyIr::Static(k) if k == "length") {
                    return (EvalType::Primitive("number".to_owned()), Vec::new());
                }
            }
            EvalType::Array(elem) => {
                if matches!(key, MemberKeyIr::SignedInt(_) | MemberKeyIr::Dynamic) {
                    return ((**elem).clone(), Vec::new());
                }
                if matches!(key, MemberKeyIr::Static(k) if k == "length") {
                    return (EvalType::Primitive("number".to_owned()), Vec::new());
                }
                if matches!(key, MemberKeyIr::Static(k) if k == "at") {
                    return (
                        EvalType::Function {
                            type_params: Vec::new(),
                            params: vec![(
                                "index".to_owned(),
                                Some(EvalType::Primitive("number".to_owned())),
                            )],
                            ret: Box::new(EvalType::Union(vec![
                                (**elem).clone(),
                                EvalType::Primitive("undefined".to_owned()),
                            ])),
                            closure_body: None,
                        },
                        Vec::new(),
                    );
                }
            }
            EvalType::Union(variants) => {
                let mut tys = Vec::new();
                let mut decls = Vec::new();
                for v in variants {
                    let (vt, vd) = self.eval_member_access(v, key, active, depth + 1);
                    if !vt.is_unknown() {
                        tys.push(vt);
                    }
                    decls.extend(vd);
                }
                let merged = if tys.is_empty() {
                    EvalType::Unknown
                } else {
                    merge_types(tys)
                };
                return (merged, decls);
            }
            _ => {}
        }

        if let Some(prop_name) = key.as_property_name()
            && let Some(members) = self.expand_members_of(&non_null, active, depth + 1)
            && let Some(found) = members.into_iter().find(|m| m.key == prop_name)
        {
            return (found.ty, found.decl.into_iter().collect());
        }

        (EvalType::Unknown, Vec::new())
    }

    fn type_at_in_module(&mut self, module_id: &ModuleId, offset: usize) -> Option<String> {
        let model = self.get_module(module_id)?;
        if offset >= model.text.len() {
            return None;
        }
        let sites: Vec<QuerySite> = model.queries_at(offset).into_iter().cloned().collect();
        for site in sites {
            let mut active = HashSet::new();
            let ev = match site {
                QuerySite::Symbol(sym_idx) => {
                    self.eval_symbol_type(module_id, sym_idx, &mut active, 0)
                }
                QuerySite::MemberAccess { receiver, key } => {
                    let recv = self.eval_value_expr(
                        module_id,
                        &receiver,
                        false,
                        &HashMap::new(),
                        &mut active,
                        0,
                    );
                    self.eval_member_access(&recv, &key, &mut active, 0).0
                }
                QuerySite::Expr(expr) => {
                    self.eval_value_expr(module_id, &expr, false, &HashMap::new(), &mut active, 0)
                }
            };
            if let Some(display) = ev.display_string() {
                return Some(display);
            }
        }
        None
    }

    fn definitions_at_in_module(
        &mut self,
        module_id: &ModuleId,
        offset: usize,
    ) -> Vec<DeclLocation> {
        let Some(model) = self.get_module(module_id) else {
            return Vec::new();
        };
        if offset >= model.text.len() {
            return Vec::new();
        }
        let sites: Vec<QuerySite> = model.queries_at(offset).into_iter().cloned().collect();
        for site in sites {
            match site {
                QuerySite::MemberAccess { receiver, key } => {
                    let mut active = HashSet::new();
                    let recv = self.eval_value_expr(
                        module_id,
                        &receiver,
                        false,
                        &HashMap::new(),
                        &mut active,
                        0,
                    );
                    let (_, decls) = self.eval_member_access(&recv, &key, &mut active, 0);
                    if !decls.is_empty() {
                        return decls;
                    }
                }
                QuerySite::Symbol(sym_idx) => {
                    let mut vis = HashSet::new();
                    if let Some(resolved) =
                        self.resolve_symbol_target(module_id, sym_idx, &mut vis)
                        && let Some(loc) = resolved.into_decl_location()
                    {
                        return vec![loc];
                    }
                }
                QuerySite::Expr(_) => {}
            }
        }
        Vec::new()
    }
}

enum ExportResolution {
    Symbol(usize),
    DefaultExpr { expr: ValueExpr, decl_offset: usize },
    Namespace,
}

enum ResolvedTarget {
    Symbol {
        module_id: ModuleId,
        sym_idx: usize,
        name: String,
        decl_offset: usize,
    },
    DefaultExpr {
        module_id: ModuleId,
        name: String,
        decl_offset: usize,
        expr: ValueExpr,
    },
    Namespace {
        module_id: ModuleId,
        #[allow(dead_code)]
        name: String,
    },
}

impl ResolvedTarget {
    fn into_decl_location(self) -> Option<DeclLocation> {
        match self {
            Self::Symbol {
                module_id,
                name,
                decl_offset,
                ..
            } => Some(DeclLocation {
                module_id,
                offset: decl_offset,
                name,
            }),
            Self::DefaultExpr {
                module_id,
                name,
                decl_offset,
                ..
            } => Some(DeclLocation {
                module_id,
                offset: decl_offset,
                name,
            }),
            Self::Namespace { .. } => None,
        }
    }
}

fn strip_nullish(ty: EvalType) -> EvalType {
    match ty {
        EvalType::Union(items) => {
            let kept: Vec<EvalType> = items
                .into_iter()
                .filter(|t| !matches!(t, EvalType::Primitive(s) if s == "null" || s == "undefined")
                    && !matches!(t, EvalType::Literal { literal, .. } if literal == "null"))
                .collect();
            merge_types(kept)
        }
        other => other,
    }
}

fn merge_types(items: Vec<EvalType>) -> EvalType {
    let mut flat = Vec::new();
    for item in items {
        if item.is_unknown() {
            continue;
        }
        if let EvalType::Union(sub) = item {
            for s in sub {
                if !s.is_unknown() {
                    flat.push(s);
                }
            }
        } else {
            flat.push(item);
        }
    }
    let mut deduped: Vec<EvalType> = Vec::new();
    let mut seen_formats = HashSet::new();
    for item in flat {
        let fmt = item.format_inner();
        if seen_formats.insert(fmt) {
            deduped.push(item);
        }
    }
    match deduped.len() {
        0 => EvalType::Unknown,
        1 => deduped.into_iter().next().unwrap(),
        _ => EvalType::Union(deduped),
    }
}

fn read_utf8_file(path: &Path) -> Option<String> {
    let selected = lookup_language_for_file(path.to_str());
    if selected.read_only_reason().is_some() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if probe_is_binary(&bytes) {
        return None;
    }
    decode_utf8(&bytes).ok().map(|d| d.text)
}

// ============================================================================
// Public `Semantics` Implementations (Single-File / Virtual & Diff Mode)
// ============================================================================

enum BackingMode {
    Single {
        virtual_name: String,
        source_text: Mutex<String>,
    },
    Diff {
        diff_text: Mutex<Arc<str>>,
        maps: Arc<dyn DiffOffsetMap>,
    },
}

pub struct TypeScriptSemantics {
    options: SemanticsOptions,
    backing: BackingMode,
    engine: Mutex<Option<WorkspaceEngine>>,
    lsp_fallback: Option<LspSemantics>,
    disposed: AtomicBool,
}

/// Create a lazy TypeScript semantic service for `text`.
pub fn create_semantics(text: &str, options: &SemanticsOptions) -> Option<Box<dyn Semantics>> {
    let virtual_name = options
        .file_name
        .clone()
        .unwrap_or_else(|| "source.tsx".to_owned());
    let lsp_fallback = available_server_for_language("typescript", options.file_name.as_deref())
        .map(|cmd| LspSemantics::with_command(cmd, text, options));
    Some(Box::new(TypeScriptSemantics {
        options: options.clone(),
        backing: BackingMode::Single {
            virtual_name,
            source_text: Mutex::new(text.to_owned()),
        },
        engine: Mutex::new(None),
        lsp_fallback,
        disposed: AtomicBool::new(false),
    }))
}

/// Create a TypeScript semantic service for a diff view backed by `DiffOffsetMap`.
pub fn create_diff_semantics(
    diff_text: impl Into<Arc<str>>,
    maps: Arc<dyn DiffOffsetMap>,
    options: &SemanticsOptions,
) -> Option<Box<dyn Semantics>> {
    let cfg = discover_config(&options.cwd);
    let has_in_root = maps
        .root_files()
        .iter()
        .any(|p| within_workspace(Path::new(p), &cfg.root));
    if !has_in_root {
        return None;
    }
    let diff_text: Arc<str> = diff_text.into();
    let lsp_fallback = available_server_for_language("typescript", options.file_name.as_deref())
        .and_then(|cmd| {
            LspSemantics::with_diff_command(cmd, Arc::clone(&diff_text), Arc::clone(&maps), options)
        });
    Some(Box::new(TypeScriptSemantics {
        options: options.clone(),
        backing: BackingMode::Diff {
            diff_text: Mutex::new(diff_text),
            maps,
        },
        engine: Mutex::new(None),
        lsp_fallback,
        disposed: AtomicBool::new(false),
    }))
}

impl TypeScriptSemantics {
    fn with_engine<R>(&self, f: impl FnOnce(&mut WorkspaceEngine) -> R) -> R {
        let mut guard = self.engine.lock().unwrap();
        let engine = guard.get_or_insert_with(|| {
            let config = discover_config(&self.options.cwd);
            let virtual_file = match &self.backing {
                BackingMode::Single {
                    virtual_name,
                    source_text,
                } => Some((virtual_name.clone(), source_text.lock().unwrap().clone())),
                BackingMode::Diff { .. } => None,
            };
            WorkspaceEngine::new(config, virtual_file)
        });
        f(engine)
    }

    fn locate_module_and_offset(
        &self,
        offset: usize,
        engine: &WorkspaceEngine,
    ) -> Option<(ModuleId, usize)> {
        match &self.backing {
            BackingMode::Single { source_text, .. } => {
                let len = source_text.lock().unwrap().len();
                (offset < len).then_some((ModuleId::Virtual, offset))
            }
            BackingMode::Diff { maps, .. } => {
                let FileLocation {
                    path,
                    offset: file_offset,
                } = maps.to_file(offset)?;
                let p = Path::new(&path);
                if !within_workspace(p, &engine.config.root) {
                    return None;
                }
                let real = fs::canonicalize(p).ok()?;
                Some((ModuleId::Real(real), file_offset))
            }
        }
    }
}

impl Semantics for TypeScriptSemantics {
    fn type_at(&self, offset: usize) -> Option<String> {
        let native = self.with_engine(|engine| {
            let (mod_id, local_offset) = self.locate_module_and_offset(offset, engine)?;
            engine.type_at_in_module(&mod_id, local_offset)
        });
        if native.is_some() {
            return native;
        }
        self.lsp_fallback.as_ref().and_then(|lsp| lsp.type_at(offset))
    }

    fn definition_of(&self, offset: usize) -> Vec<DefTarget> {
        let targets = self.with_engine(|engine| {
            let Some((mod_id, local_offset)) = self.locate_module_and_offset(offset, engine) else {
                return Vec::new();
            };
            let decls = engine.definitions_at_in_module(&mod_id, local_offset);
            let mut out = Vec::new();

            for decl in decls {
                match (&self.backing, &decl.module_id) {
                    (BackingMode::Single { source_text, .. }, ModuleId::Virtual) => {
                        let current = source_text.lock().unwrap();
                        let (line, col, preview) = line_and_preview(&current, decl.offset);
                        out.push(DefTarget {
                            name: decl.name,
                            blob_offset: Some(decl.offset),
                            file_path: None,
                            file_offset: None,
                            line,
                            col: Some(col),
                            preview,
                        });
                    }
                    (
                        BackingMode::Single { .. },
                        ModuleId::Real(real_path),
                    ) => {
                        let Some(target_model) = engine.get_module(&decl.module_id) else {
                            continue;
                        };
                        let path_str = target_model
                            .file_path
                            .as_ref()
                            .unwrap_or(real_path)
                            .to_string_lossy()
                            .into_owned();
                        let (line, col, preview) = line_and_preview(&target_model.text, decl.offset);
                        out.push(DefTarget {
                            name: decl.name,
                            blob_offset: None,
                            file_path: Some(path_str),
                            file_offset: Some(decl.offset),
                            line,
                            col: Some(col),
                            preview,
                        });
                    }
                    (
                        BackingMode::Diff { diff_text, maps },
                        ModuleId::Real(real_path),
                    ) => {
                        let Some(target_model) = engine.get_module(&decl.module_id) else {
                            continue;
                        };
                        let path_str = real_path.to_string_lossy().into_owned();
                        let mapped_blob = maps.from_file(&path_str, decl.offset).or_else(|| {
                            maps.root_files().into_iter().find_map(|rf| {
                                let same = fs::canonicalize(&rf)
                                    .map(|c| &c == real_path)
                                    .unwrap_or(false);
                                same.then(|| maps.from_file(&rf, decl.offset)).flatten()
                            })
                        });

                        if let Some(blob_offset) = mapped_blob {
                            let current = diff_text.lock().unwrap();
                            let (line, col, preview) = line_and_preview(&current, blob_offset);
                            out.push(DefTarget {
                                name: decl.name,
                                blob_offset: Some(blob_offset),
                                file_path: None,
                                file_offset: None,
                                line,
                                col: Some(col),
                                preview,
                            });
                        } else {
                            let (line, col, preview) =
                                line_and_preview(&target_model.text, decl.offset);
                            out.push(DefTarget {
                                name: decl.name,
                                blob_offset: None,
                                file_path: Some(path_str),
                                file_offset: Some(decl.offset),
                                line,
                                col: Some(col),
                                preview,
                            });
                        }
                    }
                    _ => {}
                }
            }
            out
        });

        if !targets.is_empty() {
            return targets;
        }
        self.lsp_fallback
            .as_ref()
            .map_or_else(Vec::new, |lsp| lsp.definition_of(offset))
    }

    fn file_lines(&self, file_path: &str) -> Option<Vec<Line>> {
        let content = self.with_engine(|engine| {
            let p = Path::new(file_path);
            if !within_workspace(p, &engine.config.root) {
                return None;
            }
            let real = fs::canonicalize(p).ok()?;
            engine
                .get_module(&ModuleId::Real(real))
                .map(|m| m.text.clone())
        })?;
        let lang = lookup_language_for_file(Some(file_path));
        Some(lang.parse_document(&content, Some(file_path), false).lines)
    }

    fn prewarm(&self) {
        if self.disposed.load(Ordering::Acquire) {
            return;
        }
        self.with_engine(|engine| {
            if matches!(self.backing, BackingMode::Single { .. }) {
                let _ = engine.get_module(&ModuleId::Virtual);
            }
        });
        if self.disposed.load(Ordering::Acquire) {
            return;
        }
        if let Some(ref lsp) = self.lsp_fallback {
            lsp.prewarm();
        }
    }

    fn notify_text_changed(&self, new_text: &str) {
        let changed = match &self.backing {
            BackingMode::Single { source_text, .. } => {
                let mut cur = source_text.lock().unwrap();
                if *cur == new_text {
                    false
                } else {
                    *cur = new_text.to_owned();
                    true
                }
            }
            BackingMode::Diff { diff_text, .. } => {
                let mut cur = diff_text.lock().unwrap();
                if cur.as_ref() == new_text {
                    false
                } else {
                    *cur = Arc::from(new_text);
                    true
                }
            }
        };
        if changed {
            *self.engine.lock().unwrap() = None;
        }
        if let Some(ref lsp) = self.lsp_fallback {
            lsp.notify_text_changed(new_text);
        }
    }

    fn dispose(&self) {
        self.disposed.store(true, Ordering::Release);
        if let Some(ref lsp) = self.lsp_fallback {
            lsp.dispose();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::typescript::parse::parse_document;
    use crate::model::Document;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "hixide-ts-sem-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn cwd(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn name_offset_of(doc: &Document, name: &str) -> usize {
        doc.flat_structure
            .iter()
            .find(|n| n.name.as_deref() == Some(name))
            .and_then(|n| n.name_offset)
            .unwrap_or_else(|| panic!("missing name_offset for {name}"))
    }

    fn opts(cwd: impl Into<String>) -> SemanticsOptions {
        SemanticsOptions {
            cwd: cwd.into(),
            file_name: None,
        }
    }

    #[test]
    fn infers_binding_types_and_structural_unannotated_returns() {
        let tmp = TempDir::new();
        let src1 = "export function double(n: number): number {\n    return n * 2;\n}\nconst result = double(21);";
        let doc1 = parse_document(src1, None);
        let sem1 = create_semantics(src1, &opts(tmp.cwd())).unwrap();
        assert_eq!(
            sem1.type_at(name_offset_of(&doc1, "result")),
            Some("number".to_owned())
        );

        let src2 = "function make() {\n    return { id: 1, label: \"x\" };\n}\nconst item = make();";
        let doc2 = parse_document(src2, None);
        let sem2 = create_semantics(src2, &opts(tmp.cwd())).unwrap();
        let item_ty = sem2.type_at(name_offset_of(&doc2, "item")).unwrap();
        assert!(item_ty.contains("id: number"), "got {item_ty}");
        assert!(item_ty.contains("label: string"), "got {item_ty}");

        let src3 = "const a: { tag: \"A\" } = { tag: \"A\" };\nconst b: { tag: \"B\" } = { tag: \"B\" };\nconst c: { tag: \"C\" } = { tag: \"C\" };";
        let doc3 = parse_document(src3, None);
        let sem3 = create_semantics(src3, &opts(tmp.cwd())).unwrap();
        let ta = sem3.type_at(name_offset_of(&doc3, "a")).unwrap();
        let tb = sem3.type_at(name_offset_of(&doc3, "b")).unwrap();
        let tc = sem3.type_at(name_offset_of(&doc3, "c")).unwrap();
        assert!(ta.contains('A') && !ta.contains('B') && !ta.contains('C'));
        assert!(tb.contains('B') && !tb.contains('A') && !tb.contains('C'));
        assert!(tc.contains('C') && !tc.contains('A') && !tc.contains('B'));
    }

    #[test]
    fn resolves_deno_json_jsonc_prefix_maps_subdirs_and_tsconfig_paths() {
        // Root deno.json with launch from subdirectory + prefix import map + JSONC `//` in string + trailing comma.
        let root = TempDir::new();
        fs::write(
            root.path.join("deno.jsonc"),
            "{\n  // workspace config\n  \"name\": \"pkg // tool\",\n  \"imports\": {\n    \"ext\": \"./ext.ts\",\n    \"lib/\": \"./src/lib/\",\n  },\n}\n",
        )
        .unwrap();
        fs::write(
            root.path.join("ext.ts"),
            "export function ext(): boolean { return true; }\n",
        )
        .unwrap();
        fs::create_dir_all(root.path.join("src/lib")).unwrap();
        fs::write(
            root.path.join("src/lib/thing.ts"),
            "export const thing: number = 1;\n",
        )
        .unwrap();
        fs::write(
            root.path.join("src/thing.ts"),
            "export const thing: string = \"decoy\";\n",
        )
        .unwrap();
        fs::create_dir_all(root.path.join("sub")).unwrap();
        fs::write(root.path.join("sub/deno.json"), "{\"imports\":{}}").unwrap();

        let blob = "import { ext } from \"ext\";\nimport { thing } from \"lib/thing.ts\";\nconst flag = ext();\nconst v = thing;\n";
        let doc = parse_document(blob, None);
        let sem = create_semantics(
            blob,
            &opts(root.path.join("sub").to_string_lossy().into_owned()),
        )
        .unwrap();
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "flag")),
            Some("boolean".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "v")),
            Some("number".to_owned())
        );

        // tsconfig.json compilerOptions.paths + `.js` -> `.ts` remap + re-exports.
        let ts_proj = TempDir::new();
        fs::write(
            ts_proj.path.join("tsconfig.json"),
            "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@app/*\": [\"src/*\"]\n    }\n  }\n}",
        )
        .unwrap();
        fs::create_dir_all(ts_proj.path.join("src")).unwrap();
        fs::write(
            ts_proj.path.join("src/core.ts"),
            "export interface Thing { readonly id: string }\nexport function makeThing(): Thing { return { id: 'a' }; }\n",
        )
        .unwrap();
        fs::write(
            ts_proj.path.join("src/index.ts"),
            "export * from \"./core.js\";\n",
        )
        .unwrap();
        let ts_blob = "import { makeThing } from \"@app/index\";\nconst myThing = makeThing();\nconst myId = myThing.id;\n";
        let ts_doc = parse_document(ts_blob, None);
        let ts_sem = create_semantics(ts_blob, &opts(ts_proj.cwd())).unwrap();
        assert_eq!(
            ts_sem.type_at(name_offset_of(&ts_doc, "myThing")),
            Some("Thing".to_owned())
        );
        assert_eq!(
            ts_sem.type_at(name_offset_of(&ts_doc, "myId")),
            Some("string".to_owned())
        );
    }

    #[test]
    fn enforces_physical_workspace_containment_and_lazy_first_query() {
        let root = TempDir::new();
        let outside = TempDir::new();
        fs::write(root.path.join("deno.json"), "{\"imports\":{ \"lazy\": \"./lazy.ts\" }}").unwrap();
        fs::write(
            outside.path.join("secret.ts"),
            "export const SECRET: number = 42;\n",
        )
        .unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path.join("secret.ts"),
                root.path.join("symlink_secret.ts"),
            )
            .unwrap();
        }

        let secret_path = outside.path.join("secret.ts");
        let blob_out = format!(
            "import {{ SECRET }} from {:?};\nconst leaked = SECRET;\n",
            secret_path.to_string_lossy()
        );
        let doc_out = parse_document(&blob_out, None);
        let sem_out = create_semantics(&blob_out, &opts(root.cwd())).unwrap();
        assert_eq!(sem_out.type_at(name_offset_of(&doc_out, "leaked")), None);
        assert!(sem_out.definition_of(blob_out.rfind("SECRET").unwrap()).is_empty());
        assert!(sem_out.file_lines(secret_path.to_str().unwrap()).is_none());

        #[cfg(unix)]
        {
            let sym_blob = "import { SECRET } from \"./symlink_secret.ts\";\nconst symLeaked = SECRET;\n";
            let sym_doc = parse_document(sym_blob, None);
            let sym_sem = create_semantics(sym_blob, &opts(root.cwd())).unwrap();
            assert_eq!(sym_sem.type_at(name_offset_of(&sym_doc, "symLeaked")), None);
            assert!(
                sym_sem
                    .file_lines(root.path.join("symlink_secret.ts").to_str().unwrap())
                    .is_none()
            );
        }

        // Lazy evaluation: create semantics before `lazy.ts` exists on disk.
        let lazy_blob = "import { lazyFn } from \"lazy\";\nconst flag = lazyFn();\n";
        let lazy_doc = parse_document(lazy_blob, None);
        let lazy_sem = create_semantics(lazy_blob, &opts(root.cwd())).unwrap();
        fs::write(
            root.path.join("lazy.ts"),
            "export function lazyFn(): boolean { return true; }\n",
        )
        .unwrap();
        assert_eq!(
            lazy_sem.type_at(name_offset_of(&lazy_doc, "flag")),
            Some("boolean".to_owned())
        );
        assert!(
            lazy_sem
                .file_lines(root.path.join("lazy.ts").to_str().unwrap())
                .is_some()
        );
    }

    #[test]
    fn degrades_to_none_clamps_long_types_and_handles_extensionless_scripts() {
        let tmp = TempDir::new();
        let unknown_blob = "const mystery = someUndeclaredThing.field;\n";
        let unknown_doc = parse_document(unknown_blob, None);
        let sem = create_semantics(unknown_blob, &opts(tmp.cwd())).unwrap();
        assert_eq!(sem.type_at(name_offset_of(&unknown_doc, "mystery")), None);
        assert_eq!(sem.type_at(10_000_000), None);
        assert_eq!(create_semantics("", &opts(tmp.cwd())).unwrap().type_at(0), None);

        let big_blob = "const big = { aaaa: 1, bbbb: 2, cccc: 3, dddd: 4, eeee: 5, ffff: 6, gggg: 7 };";
        let big_doc = parse_document(big_blob, None);
        let big_sem = create_semantics(big_blob, &opts(tmp.cwd())).unwrap();
        let big_ty = big_sem.type_at(name_offset_of(&big_doc, "big")).unwrap();
        assert!(!big_ty.contains('\n'));
        assert!(big_ty.chars().count() <= 72);
        assert!(big_ty.ends_with('…'));

        let script = "#!/usr/bin/env -S deno run\nconst answer = 42;\nconsole.log(answer);\n";
        let binding = script.find("answer").unwrap();
        let use_site = script.rfind("answer").unwrap();
        let script_sem = create_semantics(
            script,
            &SemanticsOptions {
                cwd: tmp.cwd(),
                file_name: Some("/tmp/tool".to_owned()),
            },
        )
        .unwrap();
        assert_eq!(script_sem.type_at(binding), Some("42".to_owned()));
        assert_eq!(
            script_sem
                .definition_of(use_site)
                .into_iter()
                .filter_map(|d| d.blob_offset)
                .collect::<Vec<_>>(),
            vec![binding]
        );
    }

    #[test]
    fn definition_of_resolves_shadowed_bindings_external_methods_and_signed_numeric_keys() {
        let root = TempDir::new();
        fs::write(
            root.path.join("deno.json"),
            "{\"imports\":{ \"ext\": \"./ext.ts\" }}",
        )
        .unwrap();
        fs::write(
            root.path.join("ext.ts"),
            "export class Worker {\n  run(): void {}\n}\nexport const worker = new Worker();\nexport const numbered = {\n  [-1](): string { return 'neg'; },\n  [+2](): number { return 2; },\n};\n",
        )
        .unwrap();

        // Lexical shadowing in-file.
        let shadow_src = "export const helper = 1;\nfunction run() {\n  const helper = \"two\";\n  const v = helper;\n  return v;\n}";
        let shadow_sem = create_semantics(shadow_src, &opts(root.cwd())).unwrap();
        let shadow_defs = shadow_sem.definition_of(shadow_src.rfind("helper").unwrap());
        assert_eq!(shadow_defs.len(), 1);
        assert!(shadow_defs[0].preview.contains("\"two\""));

        // External method calls & signed numeric element accesses.
        let ext_src = "import { worker, numbered } from \"ext\";\nworker.run();\nworker[\"run\"]();\nconst a = numbered[-1]();\nconst b = numbered[+2]();\n";
        let ext_doc = parse_document(ext_src, None);
        let ext_sem = create_semantics(ext_src, &opts(root.cwd())).unwrap();

        assert_eq!(
            ext_sem.type_at(name_offset_of(&ext_doc, "a")),
            Some("string".to_owned())
        );
        assert_eq!(
            ext_sem.type_at(name_offset_of(&ext_doc, "b")),
            Some("number".to_owned())
        );

        let dot_run_defs = ext_sem.definition_of(ext_src.find("run()").unwrap());
        assert_eq!(dot_run_defs.len(), 1);
        assert!(dot_run_defs[0].file_path.as_deref().unwrap().ends_with("ext.ts"));
        assert_eq!(dot_run_defs[0].line, 1);
        assert_eq!(dot_run_defs[0].col, Some(2));

        let bracket_run_defs = ext_sem.definition_of(ext_src.find("\"run\"").unwrap());
        assert_eq!(bracket_run_defs.len(), 1);
        assert_eq!(bracket_run_defs[0].line, 1);

        let neg_one_offset = ext_src.find("-1").unwrap() + 1;
        let neg_defs = ext_sem.definition_of(neg_one_offset);
        assert_eq!(neg_defs.len(), 1);
        assert_eq!(neg_defs[0].line, 5);
        assert_eq!(neg_defs[0].col, Some(2));

        let pos_two_offset = ext_src.find("+2").unwrap() + 1;
        let pos_defs = ext_sem.definition_of(pos_two_offset);
        assert_eq!(pos_defs.len(), 1);
        assert_eq!(pos_defs[0].line, 6);
        assert_eq!(pos_defs[0].col, Some(2));
    }

    #[test]
    fn diff_semantics_translates_offsets_between_diff_and_workspace_files() {
        struct SimpleDiffMap {
            file_path: String,
            diff_base: usize,
            file_len: usize,
        }

        impl DiffOffsetMap for SimpleDiffMap {
            fn root_files(&self) -> Vec<String> {
                vec![self.file_path.clone()]
            }

            fn to_file(&self, diff_offset: usize) -> Option<FileLocation> {
                if diff_offset >= self.diff_base && diff_offset < self.diff_base + self.file_len {
                    Some(FileLocation {
                        path: self.file_path.clone(),
                        offset: diff_offset - self.diff_base,
                    })
                } else {
                    None
                }
            }

            fn from_file(&self, file_path: &str, file_offset: usize) -> Option<usize> {
                if file_path == self.file_path && file_offset < self.file_len {
                    Some(self.diff_base + file_offset)
                } else {
                    None
                }
            }
        }

        let root = TempDir::new();
        fs::write(root.path.join(".git"), "").unwrap();
        let file_content = "const base = 10;\nconst doubled = base * 2;\n";
        let real_file = root.path.join("calc.ts");
        fs::write(&real_file, file_content).unwrap();

        let header = "@@ -1,0 +1,2 @@\n";
        let diff_text = format!("{header}{file_content}");
        let map = Arc::new(SimpleDiffMap {
            file_path: real_file.to_string_lossy().into_owned(),
            diff_base: header.len(),
            file_len: file_content.len(),
        });

        let sem = create_diff_semantics(diff_text.as_str(), map, &opts(root.cwd())).unwrap();
        let doubled_diff_offset = header.len() + file_content.find("doubled").unwrap();
        assert_eq!(sem.type_at(doubled_diff_offset), Some("number".to_owned()));

        let base_use_diff_offset = header.len() + file_content.rfind("base").unwrap();
        let defs = sem.definition_of(base_use_diff_offset);
        assert_eq!(defs.len(), 1);
        assert_eq!(
            defs[0].blob_offset,
            Some(header.len() + file_content.find("base").unwrap())
        );
    }

    #[test]
    fn infers_async_returns_bigint_array_spread_and_optional_chaining() {
        let tmp = TempDir::new();
        let src = concat!(
            "async function f() { return 42; }\n",
            "function g() { return 42; }\n",
            "const promised = f();\n",
            "const direct = g();\n",
            "const big = BigInt(1);\n",
            "const num = Number(1);\n",
            "const nums = [1, 2];\n",
            "const spreadNums = [...nums];\n",
            "const mixedSpread = [...nums, \"x\"];\n",
            "const user: { name: string } = { name: \"Ada\" };\n",
            "const optName = user?.name;\n",
            "const reqName = user.name;\n",
        );
        let doc = parse_document(src, None);
        let sem = create_semantics(src, &opts(tmp.cwd())).unwrap();

        assert_eq!(
            sem.type_at(name_offset_of(&doc, "f")),
            Some("() => Promise<number>".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "g")),
            Some("() => number".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "promised")),
            Some("Promise<number>".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "direct")),
            Some("number".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "big")),
            Some("bigint".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "num")),
            Some("number".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "spreadNums")),
            Some("number[]".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "mixedSpread")),
            Some("(number | string)[]".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "optName")),
            Some("string | undefined".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "reqName")),
            Some("string".to_owned())
        );
    }

    #[test]
    fn resolves_bare_at_wildcard_tsconfig_paths_and_invalidates_on_text_change() {
        let proj = TempDir::new();
        fs::write(
            proj.path.join("tsconfig.json"),
            "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@*\": [\"src/*\"]\n    }\n  }\n}\n",
        )
        .unwrap();
        fs::create_dir_all(proj.path.join("src")).unwrap();
        fs::write(
            proj.path.join("src/metrics.ts"),
            "export const count: number = 7;\n",
        )
        .unwrap();

        let initial = concat!(
            "import { count } from \"@metrics\";\n",
            "import { ghost } from \"@missing\";\n",
            "const found = count;\n",
            "const missing = ghost;\n",
            "const constVal = 10;\n",
            "let localVal = 10;\n",
            "const current = localVal;\n",
        );
        let doc1 = parse_document(initial, None);
        let sem = create_semantics(initial, &opts(proj.cwd())).unwrap();

        assert_eq!(
            sem.type_at(name_offset_of(&doc1, "found")),
            Some("number".to_owned())
        );
        assert_eq!(sem.type_at(name_offset_of(&doc1, "missing")), None);
        assert!(sem.definition_of(initial.rfind("ghost").unwrap()).is_empty());
        assert_eq!(
            sem.type_at(name_offset_of(&doc1, "constVal")),
            Some("10".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc1, "current")),
            Some("number".to_owned())
        );

        let updated = concat!(
            "// updated buffer\n",
            "let localVal = \"updated\";\n",
            "const current = localVal;\n",
        );
        sem.notify_text_changed(updated);
        let doc2 = parse_document(updated, None);
        assert_eq!(
            sem.type_at(name_offset_of(&doc2, "current")),
            Some("string".to_owned())
        );
        let defs = sem.definition_of(updated.rfind("localVal").unwrap());
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].blob_offset, Some(updated.find("localVal").unwrap()));
        assert_eq!(defs[0].line, 1);
        assert_eq!(sem.type_at(updated.len() + 50), None);
    }

    #[test]
    fn resolves_tsconfig_wildcard_slash_remainders_stem_prefixes_and_rejects_traversal() {
        let outer = TempDir::new();
        let monorepo = outer.path.join("monorepo");
        let app_pkg = monorepo.join("packages/app");
        let shared_src = monorepo.join("packages/shared/src");
        fs::create_dir_all(app_pkg.join("src/icon-")).unwrap();
        fs::create_dir_all(app_pkg.join("@")).unwrap();
        fs::create_dir_all(&shared_src).unwrap();
        fs::write(monorepo.join(".git"), "").unwrap();

        let abs_icon_prefix = format!("{}/src/icon-*", app_pkg.to_string_lossy());
        fs::write(
            app_pkg.join("tsconfig.json"),
            format!(
                concat!(
                    "{{\n",
                    "  \"compilerOptions\": {{\n",
                    "    \"baseUrl\": \"src\",\n",
                    "    \"paths\": {{\n",
                    "      \"@*\": [\"*\"],\n",
                    "      \"@shared/*\": [\"../../shared/src/*\"],\n",
                    "      \"@escape/*\": [\"../../../../outside/*\"],\n",
                    "      \"icon-*\": [{:?}],\n",
                    "      \"dot-*\": [\"./.*\"]\n",
                    "    }}\n",
                    "  }}\n",
                    "}}\n",
                ),
                abs_icon_prefix
            ),
        )
        .unwrap();
        fs::write(
            app_pkg.join("src/utils.ts"),
            "export function formatLabel(n: number): string { return String(n); }\n",
        )
        .unwrap();
        fs::write(
            app_pkg.join("src/icon-alert.ts"),
            "export const alertSeverity: number = 3;\n",
        )
        .unwrap();
        fs::write(
            shared_src.join("math.ts"),
            "export const sharedAnswer: number = 42;\n",
        )
        .unwrap();
        fs::write(
            app_pkg.join("outside.ts"),
            "export const insideRootDecoy: boolean = true;\n",
        )
        .unwrap();
        fs::create_dir_all(outer.path.join("outside")).unwrap();
        fs::write(
            outer.path.join("outside/secret.ts"),
            "export const externalSecret: boolean = true;\n",
        )
        .unwrap();

        let blob = concat!(
            "import { formatLabel } from \"@/utils\";\n",
            "import { alertSeverity } from \"icon-alert\";\n",
            "import { sharedAnswer } from \"@shared/math\";\n",
            "import { insideRootDecoy } from \"@/../outside\";\n",
            "import { insideRootDecoy as dotDecoy } from \"dot-./outside\";\n",
            "import { externalSecret } from \"@escape/secret\";\n",
            "import { formatLabel as badSlash } from \"@\\\\utils\";\n",
            "const label = formatLabel(7);\n",
            "const severity = alertSeverity;\n",
            "const shared = sharedAnswer;\n",
            "const escaped = insideRootDecoy;\n",
            "const dotted = dotDecoy;\n",
            "const external = externalSecret;\n",
            "const slashed = badSlash(7);\n",
        );
        let doc = parse_document(blob, None);
        let sem = create_semantics(blob, &opts(app_pkg.to_string_lossy().into_owned())).unwrap();

        assert_eq!(
            sem.type_at(name_offset_of(&doc, "label")),
            Some("string".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "severity")),
            Some("number".to_owned())
        );
        assert_eq!(
            sem.type_at(name_offset_of(&doc, "shared")),
            Some("number".to_owned())
        );
        assert_eq!(sem.type_at(name_offset_of(&doc, "escaped")), None);
        assert_eq!(sem.type_at(name_offset_of(&doc, "dotted")), None);
        assert_eq!(sem.type_at(name_offset_of(&doc, "external")), None);
        assert_eq!(sem.type_at(name_offset_of(&doc, "slashed")), None);

        // Subpackage without `baseUrl` resolves `"@shared/*": ["../shared/src/*"]` across packages.
        let web_pkg = monorepo.join("packages/web");
        fs::create_dir_all(&web_pkg).unwrap();
        fs::write(
            web_pkg.join("tsconfig.json"),
            "{\"compilerOptions\":{\"paths\":{\"@shared/*\":[\"../shared/src/*\"]}}}\n",
        )
        .unwrap();
        let web_blob = "import { sharedAnswer } from \"@shared/math\";\nconst v = sharedAnswer;\n";
        let web_doc = parse_document(web_blob, None);
        let web_sem = create_semantics(web_blob, &opts(web_pkg.to_string_lossy().into_owned())).unwrap();
        assert_eq!(
            web_sem.type_at(name_offset_of(&web_doc, "v")),
            Some("number".to_owned())
        );

        let util_defs = sem.definition_of(blob.rfind("formatLabel(7)").unwrap());
        assert_eq!(util_defs.len(), 1);
        assert!(util_defs[0].file_path.as_deref().unwrap().ends_with("src/utils.ts"));

        let icon_defs = sem.definition_of(blob.rfind("alertSeverity;").unwrap());
        assert_eq!(icon_defs.len(), 1);
        assert!(icon_defs[0].file_path.as_deref().unwrap().ends_with("src/icon-alert.ts"));

        let shared_defs = sem.definition_of(blob.rfind("sharedAnswer;").unwrap());
        assert_eq!(shared_defs.len(), 1);
        assert!(shared_defs[0].file_path.as_deref().unwrap().ends_with("shared/src/math.ts"));

        assert!(sem.definition_of(blob.rfind("insideRootDecoy;").unwrap()).is_empty());
        assert!(sem.definition_of(blob.rfind("dotDecoy;").unwrap()).is_empty());
        assert!(sem.definition_of(blob.rfind("externalSecret;").unwrap()).is_empty());
        assert!(sem.definition_of(blob.rfind("badSlash(7)").unwrap()).is_empty());
    }

    #[test]
    fn discover_config_stops_at_home_and_canonicalized_temp_boundaries_including_step_zero() {
        let tmp = TempDir::new();
        let fake_outer = tmp.path.join("outer");
        let fake_home = fake_outer.join("home");
        let fake_temp = fake_outer.join("temp");
        let nested_in_home = fake_home.join("scratch/sub");
        fs::create_dir_all(&nested_in_home).unwrap();
        fs::create_dir_all(&fake_temp).unwrap();

        fs::write(fake_outer.join(".git"), "").unwrap();
        fs::write(
            fake_home.join(".git"),
            "",
        )
        .unwrap();
        fs::write(
            fake_home.join("tsconfig.json"),
            "{\"compilerOptions\":{\"baseUrl\":\".\",\"paths\":{\"@home/*\":[\"lib/*\"]}}}",
        )
        .unwrap();
        fs::write(
            fake_temp.join("deno.json"),
            "{\"imports\":{\"@tmp\":\"./tmp.ts\"}}",
        )
        .unwrap();

        let at_home = discover_config_with_boundaries(
            &fake_home,
            Some(&fake_home),
            Some(&fake_temp),
        );
        assert_eq!(at_home.root, fake_home);
        assert!(at_home.import_map.is_empty());
        assert!(at_home.prefix_maps.is_empty());
        assert!(at_home.base_urls.is_empty());

        let at_temp = discover_config_with_boundaries(
            &fake_temp,
            Some(&fake_home),
            Some(&fake_temp),
        );
        assert_eq!(at_temp.root, fake_temp);
        assert!(at_temp.import_map.is_empty());

        let under_home = discover_config_with_boundaries(
            &nested_in_home,
            Some(&fake_home),
            Some(&fake_temp),
        );
        assert_eq!(under_home.root, nested_in_home);
        assert!(under_home.prefix_maps.is_empty());

        let canonical_sub = fs::canonicalize(&tmp.path).unwrap().join("canon_sub");
        fs::create_dir_all(&canonical_sub).unwrap();
        let canon_cfg = discover_config(canonical_sub.to_str().unwrap());
        assert_eq!(canon_cfg.root, canonical_sub);
        assert!(canon_cfg.import_map.is_empty());
    }
}

use std::sync::{Arc, OnceLock};

use crate::diffremap::remap_structure;
use crate::languages::treesitter::adapter::{
    StructureEntry, SyntaxNode, TreeSitterGrammar, all_children, collapse_whitespace,
    create_highlighter, highlight_lines, node_text, parse_document,
};
use crate::languages::{Highlighter, HunkStructureContext, Language, LanguageMetadata};
use crate::model::{Document, Line, StructureKind, StructureNode};

const HIGHLIGHT_QUERY: &str = r#"
((comment) @docComment (#match? @docComment "^(///([^/]|$)|\\{\\*|\\(\\*\\*)"))
(comment) @comment
(pp) @keyword

(literalString) @string
(literalNumber) @number
[(kTrue) (kFalse)] @boolean
(kNil) @keyword

(program (moduleName (identifier) @interfaceName))
(library (moduleName (identifier) @interfaceName))
(unit (moduleName (identifier) @interfaceName))

(declType name: (identifier) @interfaceName)
(declType name: (genericTpl entity: (identifier) @interfaceName))
(declType name: (genericDot rhs: (identifier) @interfaceName))
(declType name: (genericDot rhs: (genericTpl entity: (identifier) @interfaceName)))

(declProc name: (identifier) @functionName)
(declProc name: (genericTpl entity: (identifier) @functionName))
(declProc name: (genericDot rhs: (identifier) @functionName))
(declProc name: (genericDot rhs: (genericTpl entity: (identifier) @functionName)))

(declProp name: (identifier) @propertyName)
(declProp getter: (identifier) @propertyName)
(declProp setter: (identifier) @callName)
(declField name: (identifier) @propertyName)
(recInitializerField name: (identifier) @propertyName)

(declArg name: (identifier) @parameter)
(genericArg name: (identifier) @typeName)
(exceptionHandler variable: (identifier) @parameter)

(declVar name: (identifier) @binding)
(varDef (identifier) @binding)
(varAssignDef (identifier) @binding)
(declConst name: (identifier) @binding)
(declEnumValue name: (identifier) @binding)
(declLabel (identifier) @propertyName)
(label (identifier) @propertyName)

(statement ((identifier) @controlKeyword
  (#match? @controlKeyword "^(?i)(exit|break|continue)$")))
(exprCall entity: ((identifier) @controlKeyword
  (#match? @controlKeyword "^(?i)(exit|break|continue)$")))

(exprCall entity: (identifier) @callName)
(exprCall entity: (exprTpl entity: (identifier) @callName))
(exprCall entity: (exprDot rhs: (identifier) @callName))
(exprCall entity: (exprDot rhs: (exprTpl entity: (identifier) @callName)))
(statement (identifier) @callName)
(statement (exprDot rhs: (identifier) @callName))
(statement (exprTpl entity: (identifier) @callName))
(statement (exprDot rhs: (exprTpl entity: (identifier) @callName)))

(exprDot rhs: (identifier) @propertyName)
(exprDot rhs: (exprTpl entity: (identifier) @propertyName))

((typeref (identifier) @typeKeyword)
  (#match? @typeKeyword "^(?i)(integer|cardinal|shortint|smallint|longint|int64|byte|word|longword|qword|uint64|nativeint|nativeuint|boolean|bytebool|wordbool|longbool|char|ansichar|widechar|unicodechar|single|double|extended|real|comp|currency|pointer|ansistring|widestring|unicodestring|shortstring|rawbytestring|utf8string|variant|olevariant)$"))
(typeref) @typeName
(genericDot (identifier) @typeName)
(genericDot (genericTpl entity: (identifier) @typeName))

[
  (kProgram) (kLibrary) (kUnit) (kInterface) (kDispInterface) (kImplementation)
  (kInitialization) (kFinalization) (kUses) (kExports) (kType) (kVar)
  (kThreadvar) (kConst) (kResourcestring) (kLabel) (kClass) (kRecord) (kObject)
  (kObjcclass) (kObjccategory) (kObjcprotocol) (kHelper) (kFunction)
  (kProcedure) (kConstructor) (kDestructor) (kOperator) (kProperty)
] @storageKeyword

[
  (kBegin) (kEnd) (kFor) (kTo) (kDownto) (kIf) (kThen) (kElse) (kDo) (kWhile)
  (kRepeat) (kUntil) (kTry) (kExcept) (kFinally) (kRaise) (kOn) (kCase)
  (kWith) (kGoto)
] @controlKeyword

[
  (kArray) (kFile) (kSet) (kString) (kPacked)
] @typeKeyword

[
  (kAsm) (kConstref) (kOut) (kAbsolute) (kRead) (kWrite) (kImplements)
  (kDefault) (kNodefault) (kStored) (kIndex) (kDispId) (kOf) (kGeneric)
  (kSpecialize) (kReference) (kPublished) (kPublic) (kProtected) (kPrivate)
  (kStrict) (kRequired) (kOptional) (kForward) (kStatic) (kVirtual) (kAbstract)
  (kSealed) (kDynamic) (kOverride) (kOverload) (kReintroduce) (kInherited)
  (kInline) (kStdcall) (kCdecl) (kCppdecl) (kPascal) (kRegister) (kMwpascal)
  (kExternal) (kName) (kMessage) (kDeprecated) (kExperimental) (kPlatform)
  (kUnimplemented) (kCvar) (kExport) (kFar) (kNear) (kSafecall) (kAssembler)
  (kNostackframe) (kInterrupt) (kNoreturn) (kIocheck) (kLocal) (kHardfloat)
  (kSoftfloat) (kMs_abi_default) (kMs_abi_cdecl) (kSaveregisters)
  (kSysv_abi_default) (kSysv_abi_cdecl) (kVectorcall) (kVarargs) (kWinapi)
  (kAlias) (kDelayed)
] @keyword

(genericTpl [(kLt) (kGt)] @punctuation)
(typerefTpl [(kLt) (kGt)] @punctuation)
(exprTpl [(kLt) (kGt)] @punctuation)

[
  (kAdd) (kSub) (kMul) (kFdiv) (kAssign) (kAssignAdd) (kAssignSub) (kAssignMul)
  (kAssignDiv) (kEq) (kLt) (kLte) (kGt) (kGte) (kNeq) (kAt) (kHat) (kOr) (kXor)
  (kDiv) (kMod) (kAnd) (kShl) (kShr) (kNot) (kIs) (kAs) (kIn) ".."
] @operator

["(" ")" "[" "]"] @bracket
[";" "," ":" (kDot) (kEndDot)] @punctuation

(identifier) @identifier
"#;

static STRUCTURE_PARENTS: &[&str] = &[
    "root",
    "program",
    "library",
    "unit",
    "interface",
    "implementation",
    "declTypes",
    "declType",
    "type",
    "declEnum",
    "declClass",
    "declIntf",
    "declHelper",
    "declSection",
    "declVariant",
    "declVariantClause",
    "declConsts",
    "declVars",
    "defProc",
    "ERROR",
];

fn ts_language() -> tree_sitter::Language {
    tree_sitter_pascal::LANGUAGE.into()
}

fn own_generic_name(mut node: SyntaxNode<'_>) -> SyntaxNode<'_> {
    loop {
        match node.kind() {
            "genericTpl" => {
                let Some(entity) = node.child_by_field_name("entity") else {
                    return node;
                };
                node = entity;
            }
            "genericDot" => {
                let Some(rhs) = node.child_by_field_name("rhs") else {
                    return node;
                };
                node = rhs;
            }
            _ => return node,
        }
    }
}

fn in_proc(node: SyntaxNode<'_>) -> bool {
    let mut scope = node.parent();
    while let Some(cur) = scope {
        if cur.kind() == "defProc" {
            return true;
        }
        scope = cur.parent();
    }
    false
}

fn in_type_decl(node: SyntaxNode<'_>) -> bool {
    let mut scope = node.parent();
    while let Some(cur) = scope {
        if matches!(cur.kind(), "declClass" | "declIntf" | "declHelper") {
            return true;
        }
        if cur.kind() == "defProc" {
            return false;
        }
        scope = cur.parent();
    }
    false
}

fn proc_keyword(header: SyntaxNode<'_>) -> Option<&'static str> {
    for child in all_children(header) {
        match child.kind() {
            "kProcedure" => return Some("procedure"),
            "kFunction" => return Some("function"),
            "kConstructor" => return Some("constructor"),
            "kDestructor" => return Some("destructor"),
            "kOperator" => return Some("operator"),
            _ => {}
        }
    }
    None
}

fn proc_entry<'tree>(
    node: SyntaxNode<'tree>,
    header: SyntaxNode<'tree>,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let kw = proc_keyword(header)?;
    let name_field = header.child_by_field_name("name")?;
    let own = own_generic_name(name_field);
    let own_text = node_text(own, source);
    if own_text.is_empty() {
        return None;
    }
    let is_method = matches!(kw, "constructor" | "destructor")
        || name_field.kind() == "genericDot"
        || in_type_decl(node);
    Some(StructureEntry {
        kind: if is_method {
            StructureKind::Method
        } else {
            StructureKind::Function
        },
        label: format!("{kw} {}", collapse_whitespace(node_text(name_field, source))),
        name: Some(own_text.to_owned()),
        name_offset: Some(own.start_byte()),
        extent: None,
    })
}

fn type_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    let name_field = node.child_by_field_name("name")?;
    let own = own_generic_name(name_field);
    let own_text = node_text(own, source);
    if own_text.is_empty() {
        return None;
    }
    let type_body = node.child_by_field_name("type");
    let (kind, kw) = match type_body.map(|t| t.kind()) {
        Some("declClass") => {
            let children = all_children(type_body.expect("checked Some"));
            if children.iter().any(|c| c.kind() == "kRecord") {
                (StructureKind::Class, "record")
            } else if children.iter().any(|c| c.kind() == "kObject") {
                (StructureKind::Class, "object")
            } else if children.iter().any(|c| c.kind() == "kObjcprotocol") {
                (StructureKind::Interface, "objcprotocol")
            } else {
                (StructureKind::Class, "class")
            }
        }
        Some("declIntf") => (StructureKind::Interface, "interface"),
        Some("declHelper") => (StructureKind::Class, "helper"),
        Some("type")
            if type_body
                .and_then(|t| t.named_child(0))
                .is_some_and(|inner| inner.kind() == "declEnum") =>
        {
            (StructureKind::Class, "type")
        }
        _ => (StructureKind::TypeAlias, "type"),
    };
    Some(StructureEntry {
        kind,
        label: format!("{kw} {}", collapse_whitespace(node_text(name_field, source))),
        name: Some(own_text.to_owned()),
        name_offset: Some(own.start_byte()),
        extent: None,
    })
}

fn multi_name_entry<'tree>(
    node: SyntaxNode<'tree>,
    prefix: &str,
    source: &str,
) -> Option<StructureEntry<'tree>> {
    let mut cursor = node.walk();
    let names: Vec<SyntaxNode<'tree>> = node
        .children_by_field_name("name", &mut cursor)
        .filter(|n| n.kind() == "identifier")
        .collect();
    let first = *names.first()?;
    let joined: Vec<&str> = names.iter().map(|n| node_text(*n, source)).collect();
    let label = if prefix.is_empty() {
        joined.join(", ")
    } else {
        format!("{prefix} {}", joined.join(", "))
    };
    Some(StructureEntry {
        kind: StructureKind::Variable,
        label,
        name: Some(node_text(first, source).to_owned()),
        name_offset: Some(first.start_byte()),
        extent: None,
    })
}

fn structure_entry<'tree>(node: SyntaxNode<'tree>, source: &str) -> Option<StructureEntry<'tree>> {
    match node.kind() {
        "unit" | "program" | "library" => {
            let kw = node.kind();
            let mod_name = all_children(node)
                .into_iter()
                .find(|c| c.kind() == "moduleName")?;
            let id = all_children(mod_name)
                .into_iter()
                .rfind(|c| c.kind() == "identifier")?;
            let full_name = collapse_whitespace(node_text(mod_name, source));
            Some(StructureEntry {
                kind: StructureKind::Object,
                label: format!("{kw} {full_name}"),
                name: Some(node_text(id, source).to_owned()),
                name_offset: Some(id.start_byte()),
                extent: None,
            })
        }
        "declType" => type_entry(node, source),
        "defProc" => {
            let header = node.child_by_field_name("header")?;
            proc_entry(node, header, source)
        }
        "declProc" => {
            if node.parent().is_some_and(|p| p.kind() == "defProc") {
                return None;
            }
            proc_entry(node, node, source)
        }
        "declProp" => {
            let name = node.child_by_field_name("name")?;
            let name_str = node_text(name, source);
            Some(StructureEntry {
                kind: StructureKind::Variable,
                label: format!("property {name_str}"),
                name: Some(name_str.to_owned()),
                name_offset: Some(name.start_byte()),
                extent: None,
            })
        }
        "declField" => multi_name_entry(node, "", source),
        "declConst" if !in_proc(node) => {
            let name = node.child_by_field_name("name")?;
            let name_str = node_text(name, source);
            Some(StructureEntry {
                kind: StructureKind::Variable,
                label: format!("const {name_str}"),
                name: Some(name_str.to_owned()),
                name_offset: Some(name.start_byte()),
                extent: None,
            })
        }
        "declVar" if !in_proc(node) => multi_name_entry(node, "var", source),
        "declEnumValue" => {
            let name = node.child_by_field_name("name")?;
            let name_str = node_text(name, source).to_owned();
            Some(StructureEntry {
                kind: StructureKind::Variable,
                label: name_str.clone(),
                name: Some(name_str),
                name_offset: Some(name.start_byte()),
                extent: None,
            })
        }
        _ => None,
    }
}

pub static PASCAL_GRAMMAR: TreeSitterGrammar = TreeSitterGrammar::new(
    "pascal",
    ts_language,
    HIGHLIGHT_QUERY,
    Some(STRUCTURE_PARENTS),
    structure_entry,
    None,
    None,
    None,
    None,
);

static PASCAL_META: LanguageMetadata = LanguageMetadata {
    extensions: &[".pas", ".pp", ".dpr", ".lpr"],
    filenames: &[],
    filename_patterns: &[],
    aliases: &["objectpascal", "delphi", "freepascal", "fpc"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[],
};

pub struct PascalLanguage;

impl Language for PascalLanguage {
    fn id(&self) -> &str {
        "pascal"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &PASCAL_META
    }

    fn comment_lines_are_inert(&self) -> bool {
        true
    }

    fn highlight_full_file_on_diff_edit(&self) -> bool {
        true
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        parse_document(&PASCAL_GRAMMAR, text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        highlight_lines(&PASCAL_GRAMMAR, text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_highlighter(&PASCAL_GRAMMAR, text)
    }

    fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        remap_structure(ctx)
    }
}

pub fn pascal_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE.get_or_init(|| Arc::new(PascalLanguage)).clone()
}

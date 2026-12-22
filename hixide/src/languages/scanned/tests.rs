use crate::languages::registry::shebang_command;
use crate::languages::{
    Language, metadata_matches_shared_extension, metadata_names_filename,
    metadata_pattern_matches_filename,
};
use crate::model::{Document, Line, Span, StructureKind, TokenClass, flatten_structure};

use super::*;

fn assert_lines_reconstruct_verbatim(lang_id: &str, text: &str, lines: &[Line]) {
    let source_lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(
        lines.len(),
        source_lines.len(),
        "{lang_id}: line count mismatch",
    );
    for (idx, (line, &expected)) in lines.iter().zip(source_lines.iter()).enumerate() {
        assert_eq!(line.text, expected, "{lang_id}: line {idx} text mismatch");
        let joined: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            joined, expected,
            "{lang_id}: line {idx} spans do not reconstruct line text",
        );
        let mut col = 0usize;
        for span in &line.spans {
            assert_eq!(
                span.col, col,
                "{lang_id}: line {idx} span column mismatch for {:?}",
                span.text,
            );
            col += span.text.chars().count();
        }
    }
}

fn assert_doc_invariants(lang: &dyn Language, text: &str, file_name: Option<&str>) -> Document {
    let doc = lang.parse_document(text, file_name, false);
    assert_eq!(&*doc.text, text, "{}: doc.text mismatch", lang.id());
    assert_lines_reconstruct_verbatim(lang.id(), text, &doc.lines);
    let hl_lines = lang.highlight_lines(text, file_name, false);
    assert_eq!(
        hl_lines, doc.lines,
        "{}: highlight_lines differs from parse_document.lines",
        lang.id(),
    );
    let mut live = lang.create_highlighter("seed", file_name);
    assert_eq!(live.update(text), doc.lines.as_slice());
    assert_eq!(doc.flat_structure, flatten_structure(&doc.structure));
    for node in &doc.flat_structure {
        assert!(
            node.start_offset <= node.end_offset && node.end_offset <= text.len(),
            "{}: invalid node byte offsets {}..{}",
            lang.id(),
            node.start_offset,
            node.end_offset,
        );
        assert!(
            text.is_char_boundary(node.start_offset) && text.is_char_boundary(node.end_offset),
            "{}: node offsets not on UTF-8 char boundaries",
            lang.id(),
        );
    }
    doc
}

fn find_span<'a>(doc: &'a Document, needle: &str) -> Option<&'a Span> {
    doc.lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .find(|s| s.text == needle)
}

#[test]
fn registry_exports_all_27_unique_scanned_languages() {
    let all = all_scanned_languages();
    let ids: Vec<&str> = all.iter().map(|l| l.id()).collect();
    assert_eq!(
        ids,
        vec![
            "gitignore",
            "dockerignore",
            "bazelignore",
            "go-mod",
            "go-sum",
            "lean",
            "lean-toolchain",
            "bazelrc",
            "make",
            "dockerfile",
            "properties",
            "ini",
            "dot",
            "dotenv",
            "git-config",
            "systemd",
            "proguard",
            "gitattributes",
            "linker-script",
            "xml",
            "directive",
            "csv",
            "tsv",
            "dat",
            "assembly",
            "sql",
            "authorized-keys",
        ]
    );
}

#[test]
fn sql_postgresql_and_mysql_dialects() {
    let lang = sql_language();
    assert!(lang.comment_lines_are_inert());
    assert!(metadata_names_filename(lang.metadata(), Some("schema.sql")));
    assert!(!metadata_names_filename(lang.metadata(), Some("schema.rs")));

    let pg = concat!(
        "-- migration\n",
        "CREATE TABLE public.users (\n",
        "  id bigserial PRIMARY KEY,\n",
        "  role user_role NOT NULL DEFAULT 'member'\n",
        ");\n",
        "ALTER TABLE public.users ADD COLUMN bio text;\n",
        "CREATE FUNCTION bump(n int, tag custom_tag) RETURNS custom_tag AS $$\n",
        "DECLARE\n",
        "  v_tmp custom_tag;\n",
        "BEGIN\n",
        "  FOR i IN 1..10 LOOP\n",
        "    PERFORM notify_user($1, n);\n",
        "  END LOOP;\n",
        "  RETURN tag;\n",
        "END;\n",
        "$$ LANGUAGE plpgsql;\n",
        "CREATE FUNCTION py_fn() RETURNS text AS $py$import sys$py$ LANGUAGE plpython3u;\n",
        "COPY public.users FROM stdin;\n",
        "1\tmember\n",
        "\\.\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), pg, Some("001.sql"));
    assert_eq!(find_span(&doc, "CREATE").unwrap().cls, TokenClass::StorageKeyword);
    assert_eq!(find_span(&doc, "users").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "id").unwrap().cls, TokenClass::Binding);
    assert_eq!(find_span(&doc, "bigserial").unwrap().cls, TokenClass::TypeKeyword);
    assert_eq!(find_span(&doc, "user_role").unwrap().cls, TokenClass::TypeName);
    assert_eq!(find_span(&doc, "bump").unwrap().cls, TokenClass::FunctionName);
    assert_eq!(find_span(&doc, "v_tmp").unwrap().cls, TokenClass::Binding);
    assert_eq!(find_span(&doc, "$1").unwrap().cls, TokenClass::Parameter);
    assert_eq!(find_span(&doc, "..").unwrap().cls, TokenClass::Punctuation);
    assert_eq!(
        find_span(&doc, "$py$import sys$py$").unwrap().cls,
        TokenClass::String,
    );

    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "table users",
            "alter table users",
            "function bump",
            "function py_fn",
        ]
    );
    assert_eq!(doc.structure[0].children.len(), 2);
    assert_eq!(doc.structure[0].children[0].label, "id");
    assert_eq!(doc.structure[1].children.len(), 1);
    assert_eq!(doc.structure[1].children[0].label, "bio");
    assert!(doc.definitions.contains_key("users"));
    assert!(doc.definitions.contains_key("bump"));

    // MySQL auto-detection via `#` comment, `DELIMITER`, and executed comments.
    let mysql = concat!(
        "# MySQL dump\n",
        "/*!40101 SET NAMES utf8mb4 */;\n",
        "/*!40000 ALTER TABLE `t` DISABLE KEYS */;\n",
        "DELIMITER //\n",
        "CREATE PROCEDURE `p`()\n",
        "BEGIN\n",
        "  DECLARE x custom_t;\n",
        "  SELECT \"it\\'s\";\n",
        "END //\n",
        "DELIMITER ;\n",
    );
    let mdoc = assert_doc_invariants(lang.as_ref(), mysql, Some("dump.sql"));
    // `ALTER TABLE ... DISABLE KEYS` inside `/*! ... */` adds no columns so it is omitted.
    assert_eq!(mdoc.structure.len(), 1);
    assert_eq!(mdoc.structure[0].label, "procedure `p`");
    assert_eq!(mdoc.structure[0].kind, StructureKind::Function);

    let utf8_pg = concat!(
        "-- café — résumé\n",
        "CREATE TABLE données (clé_α int DEFAULT -1);\n",
        "SELECT données-clé_α/2, 'café'/1, \"résumé\"-\"clé_α\" /* € / - */ FROM données;\n",
    );
    let udoc = assert_doc_invariants(lang.as_ref(), utf8_pg, Some("utf8.sql"));
    assert_eq!(
        find_span(&udoc, "données").unwrap().cls,
        TokenClass::InterfaceName
    );
    assert_eq!(find_span(&udoc, "clé_α").unwrap().cls, TokenClass::Binding);
    assert_eq!(find_span(&udoc, "'café'").unwrap().cls, TokenClass::String);
    assert_eq!(udoc.structure[0].label, "table données");

    let utf8_mysql = "# MySQL\nSELECT 1--é, \"\\é\"/2 -- résumé\n";
    let my_utf8_doc = assert_doc_invariants(lang.as_ref(), utf8_mysql, Some("my_utf8.sql"));
    assert_eq!(
        find_span(&my_utf8_doc, "--").unwrap().cls,
        TokenClass::Operator
    );
    assert_eq!(
        find_span(&my_utf8_doc, "é").unwrap().cls,
        TokenClass::Identifier
    );
    assert_eq!(
        find_span(&my_utf8_doc, "\"\\é\"").unwrap().cls,
        TokenClass::String
    );
    assert_eq!(
        find_span(&my_utf8_doc, "-- résumé").unwrap().cls,
        TokenClass::Comment
    );

    let mysql_line_start_utf8 = "# MySQL\nééééé;\n";
    let my_start_doc = assert_doc_invariants(lang.as_ref(), mysql_line_start_utf8, Some("m.sql"));
    assert_eq!(
        find_span(&my_start_doc, "ééééé").unwrap().cls,
        TokenClass::Identifier
    );
    assert_eq!(
        find_span(&my_start_doc, ";").unwrap().cls,
        TokenClass::Punctuation
    );

    let delim_doc = assert_doc_invariants(
        lang.as_ref(),
        "DELIMITER //\nSELECT 1 //\n",
        Some("delim.sql"),
    );
    assert_eq!(
        find_span(&delim_doc, "DELIMITER").unwrap().cls,
        TokenClass::Keyword
    );
    assert!(
        delim_doc
            .lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.text == "//")
            .all(|s| s.cls == TokenClass::Punctuation)
    );
}

#[test]
fn assembly_go_and_gnu_preprocessed() {
    let lang = assembly_language();
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("sys_linux_amd64.s")
    ));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("entry.S")
    ));
    assert!(metadata_pattern_matches_filename(lang.metadata(), Some("a.s")));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("vmlinux.lds.S")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("vmlinux.lds.s")
    ));
    assert_eq!(lang.metadata().aliases, &["asm"]);

    let src = concat!(
        "#include <textflag.h>\n",
        "#define DECL_FN(fn) TEXT fn(SB), NOSPLIT, $0-8\n",
        "DECL_FN(·fastAdd)\n",
        "\tMOVQ a+0(FP), AX\n",
        "loop_head:\n",
        "\tRET\n",
        "GLOBL ·table<>(SB), RODATA, $16\n",
        ".type c_entry, @function\n",
        "c_entry:\n",
        "\tmovq %rdi, %rax\n",
        ".size c_entry, .-c_entry\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("math.S"));
    assert_eq!(find_span(&doc, "#include").unwrap().cls, TokenClass::StorageKeyword);
    assert_eq!(
        find_span(&doc, "<textflag.h>").unwrap().cls,
        TokenClass::String
    );
    assert_eq!(
        find_span(&doc, "·fastAdd").unwrap().cls,
        TokenClass::FunctionName
    );
    assert_eq!(find_span(&doc, "a").unwrap().cls, TokenClass::Parameter);
    assert_eq!(find_span(&doc, "AX").unwrap().cls, TokenClass::TypeKeyword);
    assert_eq!(find_span(&doc, "%rdi").unwrap().cls, TokenClass::TypeKeyword);

    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "#define DECL_FN",
            "DECL_FN ·fastAdd",
            "GLOBL ·table<>",
            "c_entry:",
        ]
    );
    assert_eq!(doc.structure[1].children.len(), 1);
    assert_eq!(doc.structure[1].children[0].label, "loop_head:");
}

#[test]
fn linker_script_direct_and_preprocessed() {
    let lang = linker_script_language();
    assert!(metadata_names_filename(lang.metadata(), Some("kernel.ld")));
    assert!(metadata_names_filename(
        lang.metadata(),
        Some("vmlinux.lds.S")
    ));
    assert!(!metadata_names_filename(lang.metadata(), Some("entry.S")));

    let src = concat!(
        "#ifdef CONFIG_X86\n",
        "ENTRY(_start)\n",
        "#else\n",
        "ENTRY(_alt)\n",
        "#endif\n",
        "_base = 0x1000;\n",
        "MEMORY {\n",
        "  ram (rwx) : org = 0x0, len = 64K\n",
        "}\n",
        "SECTIONS {\n",
        "  .text : AT(0x1000) {\n",
        "    PROVIDE(_stext = .);\n",
        "    lib/*.o(.text*)\n",
        "  } > ram\n",
        "}\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("board.ld"));
    assert_eq!(find_span(&doc, "#ifdef").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "ENTRY").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "_base").unwrap().cls, TokenClass::Binding);
    assert_eq!(find_span(&doc, "ram").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, ".text").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "_stext").unwrap().cls, TokenClass::Binding);

    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(labels, vec!["_base", "MEMORY", "SECTIONS"]);
    assert_eq!(doc.structure[1].children[0].label, "ram");
    assert_eq!(doc.structure[2].children[0].label, ".text");
    assert_eq!(doc.structure[2].children[0].children[0].label, "_stext");
}

#[test]
fn dockerfile_metadata_stages_and_heredocs() {
    let lang = dockerfile_language();
    assert!(!lang.comment_lines_are_inert());
    assert!(metadata_names_filename(lang.metadata(), Some("Dockerfile")));
    assert!(metadata_names_filename(lang.metadata(), Some("app.dockerfile")));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile.x86_64")
    ));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Containerfile.prod")
    ));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile.userignore")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile.")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile.dockerignore")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Dockerfile.build.dockerignore")
    ));
    assert!(!metadata_pattern_matches_filename(
        lang.metadata(),
        Some("Containerfile.stage.containerignore")
    ));

    let src = concat!(
        "# syntax=docker/dockerfile:1\n",
        "ARG GO_VERSION=1.23\n",
        "FROM golang:${GO_VERSION} AS builder\n",
        "ENV CGO_ENABLED=0\n",
        "RUN --mount=type=cache,target=/root/.cache \\\n",
        "    go build -o /app .\n",
        "COPY <<EOF /etc/motd\n",
        "Hello ${GO_VERSION}\n",
        "EOF\n",
        "ENTRYPOINT [\"/app\", \"--serve\"]\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("Dockerfile"));
    assert_eq!(find_span(&doc, "syntax").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "FROM").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "builder").unwrap().cls, TokenClass::FunctionName);
    assert_eq!(find_span(&doc, "--mount").unwrap().cls, TokenClass::Parameter);
    assert!(find_span(&doc, "80").is_none());
    assert_eq!(find_span(&doc, "\"/app\"").unwrap().cls, TokenClass::String);

    assert_eq!(doc.structure.len(), 2);
    assert_eq!(doc.structure[0].label, "ARG GO_VERSION");
    assert_eq!(doc.structure[1].label, "builder");
    assert_eq!(doc.structure[1].kind, StructureKind::Class);
    assert_eq!(doc.structure[1].children.len(), 1);
    assert_eq!(doc.structure[1].children[0].label, "ENV CGO_ENABLED");
}

#[test]
fn make_rules_variables_and_shebang() {
    let lang = make_language();
    assert!(metadata_names_filename(lang.metadata(), Some("Makefile")));
    assert!(metadata_names_filename(lang.metadata(), Some("rules.mk")));
    let sb = shebang_command("#!/usr/bin/env gmake -f\n").unwrap();
    assert!(lang.metadata().interpreters[1].0[0].matches(&sb[0]));

    let src = concat!(
        "# Build rules\n",
        "CC := clang\n",
        "SRCS = $(wildcard src/*.c)\n",
        "define GEN_HDR\n",
        "\t@echo header\n",
        "endef\n",
        ".PHONY: build clean\n",
        "build: $(SRCS:.c=.o)\n",
        "\t@$(CC) -o app $^\n",
        "ifeq ($(DEBUG),1)\n",
        "CFLAGS += -g\n",
        "endif\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("Makefile"));
    assert_eq!(find_span(&doc, "CC").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, ":=").unwrap().cls, TokenClass::Operator);
    assert_eq!(find_span(&doc, "wildcard").unwrap().cls, TokenClass::CallName);
    assert_eq!(find_span(&doc, "define").unwrap().cls, TokenClass::StorageKeyword);
    assert_eq!(
        doc.lines[7]
            .spans
            .iter()
            .find(|s| s.text == "build")
            .unwrap()
            .cls,
        TokenClass::FunctionName
    );
    assert_eq!(find_span(&doc, "ifeq").unwrap().cls, TokenClass::ControlKeyword);

    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["CC", "SRCS", "define GEN_HDR", "build", "CFLAGS"]
    );
}

#[test]
fn lean_and_lean_toolchain() {
    let lean = lean_language();
    assert!(metadata_names_filename(lean.metadata(), Some("Basic.lean")));
    assert_eq!(lean.metadata().aliases, &["lean4"]);

    let src = concat!(
        "/-- Module doc /- nested -/ -/\n",
        "namespace Demo.Inner\n",
        "@[simp]\n",
        "def greet (α : Type) (p : Nat × Nat) : String :=\n",
        "  s!\"hello {p.1}\"\n",
        "structure Point where\n",
        "  x : Float := 1.25\n",
        "end Demo.Inner\n",
    );
    let doc = assert_doc_invariants(lean.as_ref(), src, Some("Demo.lean"));
    assert_eq!(
        doc.lines[0].spans[0].cls,
        TokenClass::DocComment,
    );
    assert_eq!(find_span(&doc, "simp").unwrap().cls, TokenClass::CallName);
    assert_eq!(find_span(&doc, "greet").unwrap().cls, TokenClass::FunctionName);
    assert_eq!(find_span(&doc, "Type").unwrap().cls, TokenClass::TypeKeyword);
    assert_eq!(find_span(&doc, "Point").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "1.25").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&doc, "1").unwrap().cls, TokenClass::Number);

    assert_eq!(doc.structure.len(), 1);
    assert_eq!(doc.structure[0].label, "namespace Demo.Inner");
    assert_eq!(doc.structure[0].children.len(), 2);
    assert_eq!(doc.structure[0].children[0].label, "def greet");
    assert_eq!(doc.structure[0].children[1].label, "structure Point");

    let tc = lean_toolchain_language();
    assert!(metadata_names_filename(tc.metadata(), Some("lean-toolchain")));
    let tc_doc = assert_doc_invariants(
        tc.as_ref(),
        "leanprover/lean4:v4.26.0\n",
        Some("lean-toolchain"),
    );
    assert!(tc_doc.structure.is_empty());
    assert_eq!(
        find_span(&tc_doc, "leanprover/lean4").unwrap().cls,
        TokenClass::TypeName
    );
    assert_eq!(find_span(&tc_doc, ":").unwrap().cls, TokenClass::Punctuation);
    assert_eq!(find_span(&tc_doc, "v4.26.0").unwrap().cls, TokenClass::String);
}

#[test]
fn directive_nginx_apache_netdata_and_shared_conf() {
    let lang = directive_language();
    assert!(metadata_names_filename(lang.metadata(), Some("rules.nft")));
    assert!(metadata_names_filename(lang.metadata(), Some(".htaccess")));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("nginx-prod.conf")
    ));

    let nginx = concat!(
        "http {\n",
        "  server {\n",
        "    listen 80;\n",
        "    gzip on;\n",
        "    root \"/var/www/$host\";\n",
        "  }\n",
        "}\n",
    );
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("site.conf"),
        nginx
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("unit.conf"),
        "[Service]\nExecStart=/bin/true\n"
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("script.conf"),
        "#!/bin/sh\necho hi;\n"
    ));

    let doc = assert_doc_invariants(lang.as_ref(), nginx, Some("nginx.conf"));
    assert_eq!(find_span(&doc, "listen").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "80").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&doc, "on").unwrap().cls, TokenClass::Boolean);
    assert_eq!(find_span(&doc, "$host").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(doc.structure.len(), 1);
    assert_eq!(doc.structure[0].label, "http");
    assert_eq!(doc.structure[0].children[0].label, "server");

    let apache_and_netdata = concat!(
        "<VirtualHost *:80>\n",
        "  ServerName example.com\n",
        "</VirtualHost>\n",
        "alarm: high_cpu\n",
        "  on: system.cpu\n",
    );
    let adoc = assert_doc_invariants(lang.as_ref(), apache_and_netdata, Some("httpd.conf"));
    assert_eq!(adoc.structure.len(), 2);
    assert_eq!(adoc.structure[0].label, "<VirtualHost *:80>");
    assert_eq!(adoc.structure[1].label, "alarm: high_cpu");
}

#[test]
fn dot_graphs_and_declared_nodes() {
    let lang = dot_language();
    assert!(metadata_names_filename(lang.metadata(), Some("deps.dot")));
    assert!(metadata_names_filename(lang.metadata(), Some("deps.gv")));

    let src = concat!(
        "strict digraph G {\n",
        "  rankdir=LR;\n",
        "  start [label=<<b>Start</b>>, weight=2];\n",
        "  subgraph cluster_0 {\n",
        "    worker;\n",
        "  }\n",
        "  start -> worker;\n",
        "}\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("deps.dot"));
    assert_eq!(find_span(&doc, "strict").unwrap().cls, TokenClass::StorageKeyword);
    assert_eq!(find_span(&doc, "G").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "rankdir").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, "2").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&doc, "->").unwrap().cls, TokenClass::Operator);

    assert_eq!(doc.structure.len(), 1);
    assert_eq!(doc.structure[0].label, "strict digraph G");
    assert_eq!(doc.structure[0].children.len(), 2);
    assert_eq!(doc.structure[0].children[0].label, "start");
    assert_eq!(doc.structure[0].children[1].label, "subgraph cluster_0");
    assert_eq!(doc.structure[0].children[1].children[0].label, "worker");
}

#[test]
fn systemd_units_continuations_and_dropins() {
    let lang = systemd_language();
    assert!(metadata_names_filename(lang.metadata(), Some("sshd.service")));
    assert!(metadata_names_filename(lang.metadata(), Some("backup.timer")));

    let src = concat!(
        "# Service unit\n",
        "[Unit]\n",
        "Description=Demo %i\n",
        "\n",
        "[Service]\n",
        "Restart=on\n",
        "TimeoutStopSec=1min 30s\n",
        "ExecStart=-/usr/bin/app \\\n",
        "  --flag ${PORT} $EXTRA\n",
    );
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("override.conf"),
        src
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("custom.conf"),
        "[database]\nhost=localhost\n"
    ));

    let doc = assert_doc_invariants(lang.as_ref(), src, Some("demo.service"));
    assert_eq!(find_span(&doc, "Unit").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "on").unwrap().cls, TokenClass::Boolean);
    assert_eq!(find_span(&doc, "1min").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&doc, "30s").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&doc, "/usr/bin/app").unwrap().cls, TokenClass::CallName);
    assert_eq!(find_span(&doc, "PORT").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, "EXTRA").unwrap().cls, TokenClass::PropertyName);

    assert_eq!(doc.structure.len(), 2);
    assert_eq!(doc.structure[0].label, "[Unit]");
    assert_eq!(doc.structure[1].label, "[Service]");
    assert_eq!(doc.structure[1].children.len(), 3);
}

#[test]
fn xml_elements_declarations_and_signatures() {
    let lang = xml_language();
    assert!(metadata_names_filename(lang.metadata(), Some("AndroidManifest.xml")));
    assert!(metadata_names_filename(lang.metadata(), Some("icon.svg")));
    assert!(metadata_names_filename(lang.metadata(), Some("Info.plist")));
    assert_eq!(lang.metadata().signatures, &["<?xml"]);

    let src = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE layout [\n",
        "  <!ENTITY copy \"&#169;\">\n",
        "]>\n",
        "<!-- header -->\n",
        "<layout android:id=\"@+id/root\">\n",
        "  <item name=\"title\">A &amp; B <![CDATA[<raw>]]></item>\n",
        "</layout>\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("layout.xml"));
    assert_eq!(find_span(&doc, "xml").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "version").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, "DOCTYPE").unwrap().cls, TokenClass::Keyword);
    assert_eq!(
        doc.lines[5]
            .spans
            .iter()
            .find(|s| s.text == "layout")
            .unwrap()
            .cls,
        TokenClass::TypeName
    );
    assert_eq!(find_span(&doc, "&amp;").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "<raw>").unwrap().cls, TokenClass::String);

    assert_eq!(doc.structure.len(), 1);
    assert_eq!(doc.structure[0].label, "layout @+id/root");
    assert_eq!(doc.structure[0].children.len(), 1);
    assert_eq!(doc.structure[0].children[0].label, "item title");
}

#[test]
fn gitattributes_patterns_quotes_and_macros() {
    let lang = gitattributes_language();
    assert!(metadata_names_filename(
        lang.metadata(),
        Some(".gitattributes")
    ));

    let src = concat!(
        "# Git attributes\n",
        "[attr]rust text eol=lf diff=rust\n",
        "*.rs rust\n",
        "\"docs/*.md\" -text !linguist-vendored\n",
        "!ignored_by_git text\n",
        "*.bad builtin_foo\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some(".gitattributes"));
    assert_eq!(find_span(&doc, "[attr]").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "rust").unwrap().cls, TokenClass::FunctionName);
    assert_eq!(find_span(&doc, "*").unwrap().cls, TokenClass::Regex);
    // Invalid lines (`!pattern` and `builtin_*`) are rejected by Git and omitted from structure.
    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(labels, vec!["[attr]rust", "*.rs", "\"docs/*.md\""]);

    let octal_src = concat!(
        "\"caf\\303\\251/*.txt\" text eol=lf\n",
        "caf\\303\\251/*.txt text\n",
        "\"\\377/*.bin\" -text\n",
        "\"\\041negated.txt\" text\n",
    );
    let octal_doc = assert_doc_invariants(lang.as_ref(), octal_src, Some(".gitattributes"));
    let octal_labels: Vec<&str> = octal_doc
        .structure
        .iter()
        .map(|n| n.label.as_str())
        .collect();
    assert_eq!(
        octal_labels,
        vec![
            "\"caf\\303\\251/*.txt\"",
            "caf\\303\\251/*.txt",
            "\"\\377/*.bin\"",
        ]
    );
    assert_eq!(
        octal_doc.lines[0].spans[0].text,
        "\"caf\\303\\251",
    );
    assert_eq!(octal_doc.lines[0].spans[0].cls, TokenClass::String);
    assert_eq!(octal_doc.lines[0].spans[1].text, "/");
    assert_eq!(octal_doc.lines[0].spans[1].cls, TokenClass::Punctuation);
    assert_eq!(octal_doc.lines[0].spans[2].text, "*");
    assert_eq!(octal_doc.lines[0].spans[2].cls, TokenClass::Regex);
    assert!(
        !octal_doc.lines[0]
            .spans
            .iter()
            .any(|s| s.text == "\\" && s.cls == TokenClass::Punctuation)
    );
    assert!(
        octal_doc.lines[1]
            .spans
            .iter()
            .any(|s| s.text == "\\" && s.cls == TokenClass::Punctuation)
    );
    assert!(
        octal_doc.lines[3]
            .spans
            .iter()
            .all(|s| matches!(s.cls, TokenClass::Plain | TokenClass::Whitespace))
    );

    let nul_src = "\"*\\000*.md\" text\n\"[attr]mac\\000extra\" text\n";
    let nul_doc = assert_doc_invariants(lang.as_ref(), nul_src, Some(".gitattributes"));
    let pattern_spans: Vec<(&str, TokenClass)> = nul_doc.lines[0]
        .spans
        .iter()
        .filter(|s| s.cls != TokenClass::Whitespace)
        .map(|s| (s.text.as_str(), s.cls))
        .collect();
    assert_eq!(
        pattern_spans,
        vec![
            ("\"", TokenClass::String),
            ("*", TokenClass::Regex),
            ("\\000*.md\"", TokenClass::String),
            ("text", TokenClass::PropertyName),
        ]
    );
    let macro_spans: Vec<(&str, TokenClass)> = nul_doc.lines[1]
        .spans
        .iter()
        .filter(|s| s.cls != TokenClass::Whitespace)
        .map(|s| (s.text.as_str(), s.cls))
        .collect();
    assert_eq!(
        macro_spans,
        vec![
            ("\"", TokenClass::String),
            ("[attr]", TokenClass::Keyword),
            ("mac", TokenClass::FunctionName),
            ("\\000extra\"", TokenClass::String),
            ("text", TokenClass::PropertyName),
        ]
    );
}

#[test]
fn git_config_sections_subsections_and_continuations() {
    let lang = git_config_language();
    assert!(metadata_names_filename(lang.metadata(), Some(".gitmodules")));
    assert!(metadata_names_filename(lang.metadata(), Some("user.gitconfig")));

    let src = concat!(
        "# Git config\n",
        "[core]\n",
        "\tautocrlf = input ; inline comment\n",
        "[remote \"origin\"]\n",
        "\turl = https://example.com/\\\n",
        "repo.git\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some(".gitconfig"));
    assert_eq!(find_span(&doc, "core").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "\"origin\"").unwrap().cls, TokenClass::String);
    assert_eq!(find_span(&doc, "autocrlf").unwrap().cls, TokenClass::PropertyName);

    assert_eq!(doc.structure.len(), 2);
    assert_eq!(doc.structure[0].label, "[core]");
    assert_eq!(doc.structure[1].label, "[remote \"origin\"]");
    assert_eq!(doc.structure[1].children[0].label, "url");
}

#[test]
fn ignore_git_docker_and_bazel_dialects() {
    let git = gitignore_language();
    let docker = dockerignore_language();
    let bazel = bazelignore_language();

    assert!(metadata_names_filename(git.metadata(), Some(".gitignore")));
    assert!(metadata_names_filename(
        git.metadata(),
        Some(".worktreeinclude")
    ));
    assert!(metadata_names_filename(
        docker.metadata(),
        Some("Dockerfile.build.dockerignore")
    ));
    assert!(metadata_names_filename(
        bazel.metadata(),
        Some(".bazelignore")
    ));

    let gdoc = assert_doc_invariants(
        git.as_ref(),
        "# ignore\n!keep/[[:digit:]]*.txt\n\\#literal\n",
        Some(".gitignore"),
    );
    assert_eq!(find_span(&gdoc, "!").unwrap().cls, TokenClass::Operator);
    assert_eq!(
        find_span(&gdoc, "[[:digit:]]*").unwrap().cls,
        TokenClass::Regex
    );

    let ddoc = assert_doc_invariants(
        docker.as_ref(),
        "  !  dist/[[:word:]]+  \n",
        Some(".dockerignore"),
    );
    assert_eq!(find_span(&ddoc, "!").unwrap().cls, TokenClass::Operator);
    assert_eq!(
        find_span(&ddoc, "[[:word:]]").unwrap().cls,
        TokenClass::Regex
    );

    let bdoc = assert_doc_invariants(
        bazel.as_ref(),
        "# comment\nvendor/third_party\n",
        Some(".bazelignore"),
    );
    assert_eq!(find_span(&bdoc, "/").unwrap().cls, TokenClass::Punctuation);
    assert_eq!(find_span(&bdoc, "vendor").unwrap().cls, TokenClass::String);
}

#[test]
fn bazelrc_commands_configs_and_imports() {
    let lang = bazelrc_language();
    assert!(metadata_names_filename(lang.metadata(), Some(".bazelrc")));
    assert!(metadata_names_filename(lang.metadata(), Some("ci.bazelrc")));

    let src = concat!(
        "# Bazel settings\n",
        "try-import %workspace%/user.bazelrc\n",
        "build:asan --copt=-fsanitize=address \\\n",
        "  --linkopt=-fsanitize=address\n",
        "build:asan --strip=never\n",
        "unknowncmd --ignored=1\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some(".bazelrc"));
    assert_eq!(find_span(&doc, "try-import").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "build").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "asan").unwrap().cls, TokenClass::InterfaceName);
    assert_eq!(find_span(&doc, "--copt").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, "unknowncmd").unwrap().cls, TokenClass::Plain);

    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["try-import %workspace%/user.bazelrc", "asan"]
    );
}

#[test]
fn dotenv_assignments_quotes_and_references() {
    let lang = dotenv_language();
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some(".env.local")
    ));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("app.env.example")
    ));

    let src = concat!(
        "# Environment\n",
        "export API_HOST=api.example.com # comment\n",
        "API_URL=\"https://${API_HOST:-localhost}/v1\"\n",
    );
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("prod.env"),
        src
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("vault.env"),
        "$ANSIBLE_VAULT;1.1;AES256\n"
    ));

    let doc = assert_doc_invariants(lang.as_ref(), src, Some(".env"));
    assert_eq!(
        find_span(&doc, "export").unwrap().cls,
        TokenClass::StorageKeyword
    );
    assert_eq!(
        find_span(&doc, "API_HOST").unwrap().cls,
        TokenClass::PropertyName
    );
    assert_eq!(find_span(&doc, ":-").unwrap().cls, TokenClass::Operator);
    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(labels, vec!["API_HOST", "API_URL"]);
}

#[test]
fn go_mod_and_go_sum() {
    let gomod = go_mod_language();
    assert!(metadata_names_filename(gomod.metadata(), Some("go.mod")));
    assert!(metadata_names_filename(gomod.metadata(), Some("go.work")));

    let mod_src = concat!(
        "module example.com/demo\n",
        "\n",
        "go 1.23.0\n",
        "\n",
        "require (\n",
        "\tgolang.org/x/sys v0.25.0 // indirect\n",
        ")\n",
        "replace example.com/old => ../old\n",
    );
    let mdoc = assert_doc_invariants(gomod.as_ref(), mod_src, Some("go.mod"));
    assert_eq!(find_span(&mdoc, "module").unwrap().cls, TokenClass::Keyword);
    assert_eq!(
        find_span(&mdoc, "example.com/demo").unwrap().cls,
        TokenClass::InterfaceName
    );
    assert_eq!(find_span(&mdoc, "1.23.0").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&mdoc, "v0.25.0").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&mdoc, "=>").unwrap().cls, TokenClass::Operator);
    assert_eq!(mdoc.structure.len(), 4);
    assert_eq!(mdoc.structure[2].children.len(), 1);
    assert!(mdoc.definitions.contains_key("example.com/demo"));

    let gosum = go_sum_language();
    assert!(metadata_names_filename(gosum.metadata(), Some("go.sum")));
    assert!(metadata_names_filename(
        gosum.metadata(),
        Some("go.work.sum")
    ));
    let sum_src = concat!(
        "golang.org/x/sys v0.25.0 h1:abc=\n",
        "golang.org/x/sys v0.25.0/go.mod h1:def=\n",
        "golang.org/x/text v0.18.0 h1:ghi=\n",
    );
    let sdoc = assert_doc_invariants(gosum.as_ref(), sum_src, Some("go.sum"));
    assert_eq!(find_span(&sdoc, "/go.mod").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&sdoc, "h1:abc=").unwrap().cls, TokenClass::String);
    // Consecutive lines for the same module collapse into a single structure entry.
    assert_eq!(sdoc.structure.len(), 2);
    assert_eq!(sdoc.structure[0].label, "golang.org/x/sys");
    assert_eq!(sdoc.structure[0].start_line, 0);
    assert_eq!(sdoc.structure[0].end_line, 1);
}

#[test]
fn csv_tsv_and_dat_tables() {
    let csv = csv_language();
    let tsv = tsv_language();
    let dat = dat_language();

    assert!(metadata_names_filename(csv.metadata(), Some("data.csv")));
    assert!(metadata_names_filename(tsv.metadata(), Some("data.tsv")));

    let cdoc = assert_doc_invariants(
        csv.as_ref(),
        "\"name, full\",score\nAlice,-42.5e2\n",
        Some("scores.csv"),
    );
    assert_eq!(
        find_span(&cdoc, "\"name, full\"").unwrap().cls,
        TokenClass::String
    );
    assert_eq!(find_span(&cdoc, "-42.5e2").unwrap().cls, TokenClass::Number);
    assert_eq!(find_span(&cdoc, ",").unwrap().cls, TokenClass::Punctuation);

    let tdoc = assert_doc_invariants(
        tsv.as_ref(),
        "# header comment\ncol1\t100\n",
        Some("scores.tsv"),
    );
    assert_eq!(tdoc.lines[0].spans[0].cls, TokenClass::Comment);
    assert_eq!(find_span(&tdoc, "100").unwrap().cls, TokenClass::Number);

    let dat_src = "# x y\n0.0 1.5\n1.0 2.5\n";
    assert!(metadata_matches_shared_extension(
        dat.metadata(),
        Some("curve.dat"),
        dat_src
    ));
    assert!(!metadata_matches_shared_extension(
        dat.metadata(),
        Some("pid.dat"),
        "12345\n"
    ));
    let ddoc = assert_doc_invariants(dat.as_ref(), dat_src, Some("curve.dat"));
    assert_eq!(find_span(&ddoc, "1.5").unwrap().cls, TokenClass::Number);
}

#[test]
fn ini_sections_continuations_and_ansible_hosts() {
    let lang = ini_language();
    assert!(metadata_names_filename(lang.metadata(), Some("config.ini")));
    assert!(metadata_names_filename(lang.metadata(), Some("setup.cfg")));

    let src = concat!(
        "; inventory and settings\n",
        "[webservers]\n",
        "web1.example.com ansible_port=2222 # primary\n",
        "[defaults]\n",
        "description = first line\n",
        "  continued line\n",
    );
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("app.cfg"),
        src
    ));
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("app.conf"),
        src
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("unit.conf"),
        "[Unit]\nDescription=x\n"
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("array.cfg"),
        "[true, false]\n"
    ));

    let doc = assert_doc_invariants(lang.as_ref(), src, Some("hosts.ini"));
    assert_eq!(
        find_span(&doc, "webservers").unwrap().cls,
        TokenClass::InterfaceName
    );
    assert_eq!(
        find_span(&doc, "ansible_port").unwrap().cls,
        TokenClass::PropertyName
    );
    assert_eq!(doc.structure.len(), 2);
    assert_eq!(doc.structure[0].children[0].label, "web1.example.com");
    assert_eq!(doc.structure[1].children[0].end_line, 5);
}

#[test]
fn properties_keys_escapes_and_continuations() {
    let lang = properties_language();
    assert!(metadata_names_filename(
        lang.metadata(),
        Some("gradle.properties")
    ));

    let src = concat!(
        "! comment\n",
        "org.gradle.jvmargs = -Xmx4g \\\n",
        "  -Dfile.encoding=UTF-8\n",
        "escaped\\:key: value\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("gradle.properties"));
    assert_eq!(doc.lines[0].spans[0].cls, TokenClass::Comment);
    assert_eq!(
        find_span(&doc, "org.gradle.jvmargs").unwrap().cls,
        TokenClass::PropertyName
    );
    assert_eq!(doc.structure.len(), 2);
    assert_eq!(doc.structure[0].label, "org.gradle.jvmargs");
    assert_eq!(doc.structure[1].label, "escaped\\:key");
}

#[test]
fn proguard_rules_and_shared_pro_detection() {
    let lang = proguard_language();
    assert!(metadata_names_filename(
        lang.metadata(),
        Some("proguard-rules.pro")
    ));

    let src = concat!(
        "# R8 keep rules\n",
        "-keep class com.example.App { public static void main(java.lang.String[]); }\n",
    );
    assert!(metadata_matches_shared_extension(
        lang.metadata(),
        Some("custom.pro"),
        src
    ));
    assert!(!metadata_matches_shared_extension(
        lang.metadata(),
        Some("qt_app.pro"),
        "TEMPLATE = app\nSOURCES += main.cpp\n"
    ));

    let doc = assert_doc_invariants(lang.as_ref(), src, Some("proguard-rules.pro"));
    assert!(doc.structure.is_empty());
    assert_eq!(find_span(&doc, "-keep").unwrap().cls, TokenClass::Keyword);
    assert_eq!(find_span(&doc, "class").unwrap().cls, TokenClass::Keyword);
    assert_eq!(
        find_span(&doc, "com.example.App").unwrap().cls,
        TokenClass::TypeName
    );
    assert_eq!(find_span(&doc, "void").unwrap().cls, TokenClass::TypeKeyword);
    assert_eq!(find_span(&doc, "main").unwrap().cls, TokenClass::CallName);
}

#[test]
fn authorized_keys_options_and_public_keys() {
    let lang = authorized_keys_language();
    assert!(metadata_names_filename(lang.metadata(), Some("id_ed25519.pub")));
    assert!(metadata_names_filename(lang.metadata(), Some("authorized_keys")));
    assert!(metadata_pattern_matches_filename(
        lang.metadata(),
        Some("deploy_authorized_keys2")
    ));

    let src = concat!(
        "# SSH keys\n",
        "command=\"/bin/true\",no-pty ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 deploy@prod\n",
        "ecdsa-sha2-nistp256 AAAAE2VjZHNh\n",
        "not a key line\n",
    );
    let doc = assert_doc_invariants(lang.as_ref(), src, Some("authorized_keys"));
    assert_eq!(find_span(&doc, "command").unwrap().cls, TokenClass::PropertyName);
    assert_eq!(find_span(&doc, "ssh-ed25519").unwrap().cls, TokenClass::TypeName);
    assert_eq!(
        find_span(&doc, "deploy@prod").unwrap().cls,
        TokenClass::Comment
    );
    let labels: Vec<&str> = doc.structure.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(labels, vec!["deploy@prod", "ecdsa-sha2-nistp256"]);
}

#[test]
fn deep_nesting_is_strictly_iterative() {
    let depth = 300usize;

    let xml_deep = format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
    let xdoc = xml_language().parse_document(&xml_deep, Some("deep.xml"), false);
    assert_eq!(xdoc.flat_structure.len(), depth);

    let dot_deep = format!(
        "digraph G {{ {} n; {} }}",
        "subgraph s { ".repeat(depth),
        "} ".repeat(depth)
    );
    let ddoc = dot_language().parse_document(&dot_deep, Some("deep.dot"), false);
    assert_eq!(ddoc.flat_structure.len(), depth + 2);

    let dir_deep = format!("{}listen 80;{}", "b {\n".repeat(depth), "\n}".repeat(depth));
    let ndoc = directive_language().parse_document(&dir_deep, Some("deep.conf"), false);
    assert_eq!(ndoc.flat_structure.len(), depth);

    let lean_deep = format!(
        "{}def f := 1\n{}",
        "namespace N\n".repeat(depth),
        "end N\n".repeat(depth)
    );
    let ldoc = lean_language().parse_document(&lean_deep, Some("Deep.lean"), false);
    assert_eq!(ldoc.flat_structure.len(), depth + 1);
}

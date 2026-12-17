use std::io::{self, Write};
use std::process;

use hixide::errors::ViewError;
use hixide::languages::registry::{TEMPLATE_LANGUAGE_NAMES, language_names};
use hixide::view::{ColorWhen, ViewOptions, view_main};

const DESCRIPTION: &str = "\
Interactive, syntax-aware pager for source files and diffs.

A less-like viewer for source files, diffs, and git commit output. TypeScript
and JavaScript are parsed with the TypeScript parser, with structure navigation
and optional inferred types and go-to-definition. Markdown, JSON, JSONC, YAML,
Python, Go, Swift, Kotlin, Rust, ObjectPascal, Dart, TOML, HCL, Starlark,
Bazel rc, Lean, C, C++, CUDA, CSS, HTML, shell, makefile, Dockerfile, Java
properties, INI, dotenv, Graphviz DOT, ProGuard, Git attributes, Git
configuration, GNU linker script, XML, Org, CSV, TSV, assembly and SQL files
use syntax highlighting selected from language metadata, as do Go's 'go.mod',
'go.work', 'go.sum' and 'go.work.sum' files, Lean's 'lean-toolchain' files,
Git, Docker and Bazel ignore files, and '.dat' files that hold a numeric table.
Kotlin covers Gradle's '.gradle.kts' build scripts, ObjectPascal ('pascal')
covers '.pas', '.pp', '.dpr' and '.lpr' source and project files, Dart ('dart')
covers '.dart' source files, HCL covers OpenTofu and Terraform configuration,
HTML colors its scripts as JavaScript or JSON and its style sheets as CSS,
Starlark covers Bazel's BUILD, '.bzl' and '.bazel' files, '.bazelrc' files use
the Bazel rc language, a '.h' header is colored with the C++ grammar unless
piped with '--language c', shell covers Bash and POSIX shell, makefiles color
their recipes as shell, Dockerfiles color the shell form of their commands as
shell, INI covers Ansible configuration and inventories, dotenv covers
environment files such as '.env' and '.env.example', Git configuration covers
'.gitmodules' and '.gitconfig', linker scripts cover '.ld' and '.lds' files and
the '.lds.S' and '.ld.S' files that the C preprocessor reads first, XML covers
Android manifests and resources, SVG and Apple property lists, and SQL covers
PostgreSQL, SQLite and MySQL scripts. Python interpreter shebangs select
Python, 'swift' and 'xcrun swift' shebangs select Swift, 'kotlin' shebangs
select Kotlin, 'dart' shebangs select Dart, 'sh', 'bash', 'dash' and 'ash'
shebangs select shell, and 'make' and 'gmake' shebangs select the makefile
language. Node, Deno and Bun shebangs select the TypeScript and JavaScript
language family. For a name no language claims, source that starts with an XML
declaration ('<?xml'), after any byte order mark, selects XML. A Jinja ('.j2',
'.jinja', '.jinja2') or Terraform ('.tftpl') template is colored as the
language the rest of its name selects, with the template's own syntax colored
inside it. Known binary filenames, NUL-containing input and invalid UTF-8
select the binary language. Its rendered view is a read-only hex dump with
control pictures for bytes that have no printable ASCII character. Unnamed
source and named files with unrecognized syntax remain plain text. Piped source
can select syntax explicitly with '--language' or supply a virtual name with
'--filename'. Either option suppresses unified-diff auto-detection; use
'--diff' instead for a diff. The Markdown language also has a rendered view
that formats headings, lists, quotes, tables, links, emphasis and code while
retaining source line positions. Source views remain verbatim and add color
only. Directive configuration covers nginx, Apache httpd, nftables, Netdata
health alerts and sysusers.d. Logs, checksums, version files, PID files and
keys are plain text by name.

Raw unified diffs are detected automatically when their structural header is the
first nonblank line. Standard Git commit output is detected from its complete
header. Binary detection examines bytes; beyond shebangs, XML declarations and
the opening of a file whose extension several syntaxes share, such as '.conf',
source content is not used to guess a language. Piping 'git diff' in gives added
and removed lines their tints, full syntax color, a structure tree of the code
each hunk touches, and the semantic features (inferred types, go-to-definition)
answered against the CURRENT state of the workspace files the diff names.
In a diff, T hides and shows test files: those whose names follow common test
conventions, and those the repository marks with the 'test' Git attribute. A
'.gitattributes' line such as 'scripts/test-* test' marks paths as tests, and
'-test' marks paths as not tests whatever their names.

COMMON USAGE:
  git diff origin/main | hixide        # diff mode
  hixide path/to/file.ts               # view a saved file
  generate-source | hixide --filename script.py
  hixide --rendered README.md

KEYS (press ? in the viewer for the full list):
  mouse wheel, ↑/↓ or k/j scroll · ←/→ h/l pan · Space/PgUp page
  g/G top/bottom · / search
  structure tree: w/s sibling · a/d parent/child · Tab/⇧Tab depth-first
  Enter info card · in it: ↑/↓ pick a reference · Enter opens it · z reveals it
  v source/rendered · t look up a definition · # line numbers · \\ wrap mode
  b blame: when each line last changed, and who changed it · q quit
  P push the checked-out branch to origin, then handle its pull request
  L land the branch's pull request · O settings, such as how P and L work

When stdout is not a terminal (piped/redirected) it prints the colorized text
and exits, like less.";

fn help_text() -> String {
    format!(
        "Usage: hixide [options] [file]

{DESCRIPTION}

Options:
  -h, --help                 Show this help.
  --color <when>             Colorize: always | auto | never (auto = when stdout is a TTY). (Default: \"auto\")
  --plain                    Do not launch the interactive pager; print colorized text and exit.
  -n, --line-numbers         Show line numbers (toggle with # in the viewer).
  --rendered                 Start in the rendered view when the input language supports one.
  --language <language>      Select piped source explicitly: {}. {TEMPLATE_LANGUAGE_NAMES}
  --filename <filename>      Select piped source as though it had this filename.
  --diff                     Treat the input as a unified diff, overriding auto-detection.
  --no-diff                  Treat the input as source even if it looks like a diff.

Examples:
  git diff origin/main | hixide  View a diff with syntax color, structure navigation and types.
  hixide file.ts                 Open a saved source file.",
        language_names().join(", ")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Help,
    Run(ViewOptions),
}

fn parse_cli_args<S: AsRef<str>>(args: &[S]) -> Result<CliAction, ViewError> {
    let mut help = false;
    let mut color_raw = "auto".to_owned();
    let mut plain = false;
    let mut line_numbers = false;
    let mut rendered = false;
    let mut language: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut diff: Option<bool> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0usize;
    let mut after_double_dash = false;

    while i < args.len() {
        let arg = args[i].as_ref();
        if after_double_dash {
            positionals.push(arg.to_owned());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (opt_name, inline_val) = match long.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (long, None),
            };
            match opt_name {
                "help" => {
                    reject_inline_value(opt_name, inline_val)?;
                    help = true;
                }
                "plain" => {
                    reject_inline_value(opt_name, inline_val)?;
                    plain = true;
                }
                "line-numbers" => {
                    reject_inline_value(opt_name, inline_val)?;
                    line_numbers = true;
                }
                "rendered" => {
                    reject_inline_value(opt_name, inline_val)?;
                    rendered = true;
                }
                "diff" => {
                    reject_inline_value(opt_name, inline_val)?;
                    diff = Some(true);
                }
                "no-diff" => {
                    reject_inline_value(opt_name, inline_val)?;
                    diff = Some(false);
                }
                "color" => {
                    color_raw = take_string_value(opt_name, inline_val, args, &mut i)?;
                }
                "language" => {
                    language = Some(take_string_value(opt_name, inline_val, args, &mut i)?);
                }
                "filename" => {
                    filename = Some(take_string_value(opt_name, inline_val, args, &mut i)?);
                }
                _ => {
                    return Err(ViewError::new(format!("Unknown option '--{opt_name}'")));
                }
            }
            i += 1;
            continue;
        }
        if let Some(shorts) = arg.strip_prefix('-')
            && !shorts.is_empty()
        {
            let mut last_flag = ' ';
            for ch in shorts.chars() {
                match ch {
                    'h' => {
                        help = true;
                        last_flag = 'h';
                    }
                    'n' => {
                        line_numbers = true;
                        last_flag = 'n';
                    }
                    '=' if last_flag != ' ' => {
                        return Err(ViewError::new(format!(
                            "Option '-{last_flag}' does not take an argument"
                        )));
                    }
                    other => {
                        return Err(ViewError::new(format!("Unknown option '-{other}'")));
                    }
                }
            }
            i += 1;
            continue;
        }

        positionals.push(arg.to_owned());
        i += 1;
    }

    if help {
        return Ok(CliAction::Help);
    }
    if positionals.len() > 1 {
        return Err(ViewError::new(format!(
            "Too many arguments: {}",
            positionals[1..].join(" ")
        )));
    }
    let color = ColorWhen::parse(&color_raw)?;
    Ok(CliAction::Run(ViewOptions {
        color,
        plain,
        line_numbers,
        rendered,
        file: positionals.into_iter().next(),
        language,
        filename,
        diff,
    }))
}

fn reject_inline_value(opt_name: &str, inline_val: Option<&str>) -> Result<(), ViewError> {
    if inline_val.is_some() {
        return Err(ViewError::new(format!(
            "Option '--{opt_name}' does not take an argument"
        )));
    }
    Ok(())
}

fn take_string_value<S: AsRef<str>>(
    opt_name: &str,
    inline_val: Option<&str>,
    args: &[S],
    i: &mut usize,
) -> Result<String, ViewError> {
    if let Some(val) = inline_val {
        return Ok(val.to_owned());
    }
    let Some(next) = args.get(*i + 1).map(AsRef::as_ref) else {
        return Err(ViewError::new(format!(
            "Option '--{opt_name} <value>' argument missing"
        )));
    };
    if next.starts_with('-') && next != "-" {
        return Err(ViewError::new(format!(
            "Option '--{opt_name} <value>' argument missing"
        )));
    }
    *i += 1;
    Ok(next.to_owned())
}

fn write_stdout_line<W: Write>(mut out: W, text: &str) -> Result<(), ViewError> {
    for slice in [text.as_bytes(), b"\n"] {
        let mut offset = 0usize;
        while offset < slice.len() {
            match out.write(&slice[offset..]) {
                Ok(0) => {
                    return Err(ViewError::new("hixide: output stream accepted no bytes."));
                }
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                Err(err) => return Err(ViewError::new(format!("hixide: {err}"))),
            }
        }
    }
    match out.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(ViewError::new(format!("hixide: {err}"))),
    }
}

fn run_cli<S: AsRef<str>>(args: &[S]) -> Result<(), ViewError> {
    match parse_cli_args(args)? {
        CliAction::Help => write_stdout_line(io::stdout().lock(), &help_text()),
        CliAction::Run(options) => view_main(options),
    }
}

fn main() {
    let raw_args: Vec<String> = std::env::args()
        .skip(1)
        .collect();
    if let Err(err) = run_cli(&raw_args) {
        let _ = writeln!(io::stderr().lock(), "{}", err.message);
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_flag_and_bundled_short_flags_print_usage_with_pascal_and_dart() {
        for flag in ["--help", "-h", "-nh", "-hn"] {
            assert_eq!(parse_cli_args(&[flag]).unwrap(), CliAction::Help);
        }
        let text = help_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Usage: hixide [options] [file]");
        assert!(text.contains("--rendered"));
        assert!(text.contains("ObjectPascal ('pascal')"));
        assert!(text.contains("'.pas'"));
        assert!(text.contains("'.dpr'"));
        assert!(text.contains("'.lpr'"));
        assert!(text.contains("Dart ('dart')"));
        assert!(text.contains("'.dart'"));
        assert!(text.contains(TEMPLATE_LANGUAGE_NAMES));
    }

    #[test]
    fn parses_all_options_inline_values_double_dash_and_last_diff_flag_wins() {
        let action = parse_cli_args(&[
            "--plain",
            "-n",
            "--rendered",
            "--color=always",
            "--language",
            "pascal",
            "--filename=unit.pas",
            "--diff",
            "--no-diff",
        ])
        .unwrap();
        let CliAction::Run(opts) = action else {
            panic!("expected Run");
        };
        assert!(opts.plain);
        assert!(opts.line_numbers);
        assert!(opts.rendered);
        assert_eq!(opts.color, ColorWhen::Always);
        assert_eq!(opts.language.as_deref(), Some("pascal"));
        assert_eq!(opts.filename.as_deref(), Some("unit.pas"));
        assert_eq!(opts.diff, Some(false));
        assert_eq!(opts.file, None);

        let CliAction::Run(diff_wins) =
            parse_cli_args(&["--no-diff", "--diff", "--", "-weird-name.ts"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(diff_wins.diff, Some(true));
        assert_eq!(diff_wins.file.as_deref(), Some("-weird-name.ts"));
    }

    #[test]
    fn rejects_unknown_flags_extra_positionals_bad_color_and_missing_option_values() {
        let unknown_long = parse_cli_args(&["--not-a-real-flag"]).unwrap_err();
        assert!(unknown_long.message.contains("--not-a-real-flag"));

        let negated_plain = parse_cli_args(&["--no-plain"]).unwrap_err();
        assert!(negated_plain.message.contains("--no-plain"));

        let unknown_short = parse_cli_args(&["-nx"]).unwrap_err();
        assert!(unknown_short.message.contains("-x"));

        let bool_with_val = parse_cli_args(&["--plain=true"]).unwrap_err();
        assert!(bool_with_val.message.contains("--plain"));

        let short_with_val = parse_cli_args(&["-n=1"]).unwrap_err();
        assert!(short_with_val.message.contains("-n"));

        let missing_val = parse_cli_args(&["--color"]).unwrap_err();
        assert!(missing_val.message.contains("--color"));

        let missing_before_flag = parse_cli_args(&["--language", "--plain"]).unwrap_err();
        assert!(missing_before_flag.message.contains("--language"));

        let bad_color = parse_cli_args(&["--plain", "--color", "rainbow"]).unwrap_err();
        assert_eq!(
            bad_color.message,
            "--color must be always, auto, or never (got \"rainbow\")"
        );

        let extra_args = parse_cli_args(&["--plain", "a.ts", "b.ts", "c.ts"]).unwrap_err();
        assert_eq!(extra_args.message, "Too many arguments: b.ts c.ts");
    }

    #[test]
    fn write_stdout_line_ignores_broken_pipe_cleanly() {
        struct ImmediateEpipe;
        impl Write for ImmediateEpipe {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
            }
        }

        write_stdout_line(ImmediateEpipe, &help_text()).expect("EPIPE must succeed cleanly");
    }

    #[test]
    fn run_cli_views_pascal_and_dart_files_and_rejects_empty_file_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "hixide-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let pas_path = dir.join("hello.pas");
        std::fs::write(&pas_path, "program Hello;\nbegin\nend.\n").unwrap();
        run_cli(&[
            "--plain",
            "--color=never",
            "-n",
            pas_path.to_str().unwrap(),
        ])
        .expect("pascal plain run");

        let dart_path = dir.join("hello.dart");
        std::fs::write(&dart_path, "void main() {\n  final x = 42;\n}\n").unwrap();
        run_cli(&[
            "--plain",
            "--color=always",
            dart_path.to_str().unwrap(),
        ])
        .expect("dart colored plain run");

        let empty_path = dir.join("empty.dart");
        std::fs::write(&empty_path, "  \n\t\n").unwrap();
        let err = run_cli(&["--plain", empty_path.to_str().unwrap()]).unwrap_err();
        assert_eq!(
            err.message,
            format!("hixide: \"{}\" is empty.", empty_path.display())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

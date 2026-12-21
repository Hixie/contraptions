use std::io::{self, Write};
use std::process;

use hixide::errors::ViewError;
use hixide::languages::registry::{TEMPLATE_LANGUAGE_NAMES, language_names};
use hixide::view::{ColorWhen, ViewOptions, view_main, write_stdout_line};

const DESCRIPTION: &str = "\
Interactive, syntax-aware pager for source files and diffs.

A less-like viewer for source files, diffs, and Git commit output. Syntax
highlighting and structure navigation cover TypeScript, JavaScript, Markdown,
JSON, JSONC, JSON Lines, YAML, Python, Go, Swift, Kotlin, Rust, ObjectPascal,
Dart, TOML, HCL, Starlark, Bazel rc, Lean, C, C++, CUDA, CSS, HTML, shell,
makefile, Dockerfile, Java properties, INI, dotenv, Graphviz DOT, ProGuard,
Git attributes, Git configuration, systemd units, directive configuration,
authorized keys, ignore files, GNU linker script, XML, Org, CSV, TSV, assembly,
and SQL files. Go's 'go.mod', 'go.work', 'go.sum', and 'go.work.sum' files,
Lean's 'lean-toolchain' files, and '.dat' files that hold a numeric table also
use language metadata.

TypeScript and JavaScript are parsed with the oxc Rust parser and resolve
bindings, import maps, and inferred types directly in process. Installed
Language Server Protocol servers also provide inferred types and
go-to-definition in the background for Rust, ObjectPascal, Dart, C, C++, CUDA,
Swift, Go, Python, Kotlin, TypeScript, and JavaScript.

Kotlin covers Gradle's '.gradle.kts' build scripts. ObjectPascal ('pascal')
covers '.pas', '.pp', '.dpr', and '.lpr' source files. Dart ('dart') covers
'.dart' source files. HCL covers OpenTofu and Terraform configuration. HTML
colors its scripts as JavaScript or JSON and its style sheets as CSS. Starlark
covers Bazel's BUILD, '.bzl', and '.bazel' files, while '.bazelrc' files use
the Bazel rc language. A '.h' header is colored with the C++ grammar unless
piped with '--language c'. Shell covers Bash and POSIX shell, makefiles color
their recipes as shell, and Dockerfiles color the shell form of their commands
as shell. INI covers Ansible configuration and inventories. Dotenv covers
environment files such as '.env' and '.env.example'. Git configuration covers
'.gitmodules' and '.gitconfig'. Linker scripts cover '.ld' and '.lds' files
and the '.lds.S' and '.ld.S' files that the C preprocessor reads first. XML
covers Android manifests and resources, SVG, and Apple property lists. SQL
covers PostgreSQL, SQLite, and MySQL scripts. Directive configuration covers
nginx, Apache httpd, nftables, Netdata health alerts, and sysusers.d.

Python interpreter shebangs select Python. 'swift' and 'xcrun swift' shebangs
select Swift. 'kotlin' shebangs select Kotlin, and 'dart' shebangs select Dart.
'sh', 'bash', 'dash', and 'ash' shebangs select shell. 'make' and 'gmake'
shebangs select the makefile language. Node, Deno, and Bun shebangs select the
TypeScript and JavaScript language family. For a name no language claims,
source that starts with an XML declaration ('<?xml'), after any byte order
mark, selects XML. A Jinja ('.j2', '.jinja', '.jinja2') or Terraform ('.tftpl')
template is colored as the language the rest of its name selects, with the
template's own syntax colored inside it.

Known binary filenames, NUL-containing input, and invalid UTF-8 select the
binary language. Its rendered view is a read-only hex dump with control
pictures for bytes that have no printable ASCII character. Unnamed source and
named files with unrecognized syntax remain plain text. Logs, checksums,
version files, PID files, and keys are plain text by name. Piped source can
select syntax explicitly with '--language' or supply a virtual name with
'--filename'. Either option suppresses unified-diff auto-detection; pass
'--diff' to view a diff. The Markdown language has a rendered view that formats
headings, lists, quotes, tables, links, emphasis, and code while retaining
source line positions. Source views remain verbatim and add color only.

Raw unified diffs are detected automatically when their structural header is the
first nonblank line. Standard Git commit output is detected from its complete
header. Binary detection examines bytes. Beyond shebangs, XML declarations, and
the opening of a file whose extension several syntaxes share, such as '.conf',
source content is not used to guess a language. Piping 'git diff' in gives added
and removed lines their tints, full syntax color, a structure tree of the code
each hunk touches, and semantic features (inferred types and go-to-definition)
answered against the current state of the workspace files the diff names.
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

When standard output is not a terminal, it prints the colorized text and exits,
like less.";

fn help_text() -> String {
    format!(
        "Usage: hixide [options] [file]

{DESCRIPTION}

Options:
  -h, --help                 Show this help.
  --color <when>             Colorize: always, auto (when standard output is a terminal), or never. (Default: \"auto\")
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

fn run_cli<S: AsRef<str>>(args: &[S]) -> Result<(), ViewError> {
    match parse_cli_args(args)? {
        CliAction::Help => {
            let mut stdout = io::stdout().lock();
            write_stdout_line(&mut stdout, &help_text())
        }
        CliAction::Run(options) => view_main(options),
    }
}

fn collect_os_args<I: IntoIterator<Item = std::ffi::OsString>>(
    args: I,
) -> Result<Vec<String>, ViewError> {
    let mut out = Vec::new();
    for os in args {
        match os.into_string() {
            Ok(s) => out.push(s),
            Err(bad) => {
                return Err(ViewError::new(format!(
                    "hixide: argument is not valid UTF-8: {}",
                    bad.to_string_lossy()
                )));
            }
        }
    }
    Ok(out)
}

fn main() {
    let res = collect_os_args(std::env::args_os().skip(1)).and_then(|args| run_cli(&args));
    if let Err(err) = res {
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
        for line in DESCRIPTION.lines() {
            assert!(
                line.chars().count() <= 80,
                "DESCRIPTION line exceeds 80 columns ({}): {line}",
                line.chars().count()
            );
        }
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

        let mut sink = ImmediateEpipe;
        write_stdout_line(&mut sink, &help_text()).expect("EPIPE must succeed cleanly");
    }

    #[test]
    fn run_cli_views_pascal_and_dart_files_and_rejects_empty_file_cleanly() {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "hixide-cli-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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

    #[test]
    fn launcher_script_skips_test_mtimes_and_isolates_cargo_stdout_and_target_dir() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "hixide-launcher-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let repo = root.join("repo");
        let fake_bin = root.join("fake-bin");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("target/release")).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();

        let source_launcher = concat!(env!("CARGO_MANIFEST_DIR"), "/hixide");
        let launcher = repo.join("hixide");
        std::fs::copy(source_launcher, &launcher).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"hixide\"\n").unwrap();
        std::fs::write(repo.join("Cargo.lock"), "# lock\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn run() {}\n").unwrap();
        std::fs::write(repo.join("src/tests.rs"), "#[test] fn smoke() {}\n").unwrap();

        let stub_bin = repo.join("target/release/hixide");
        std::fs::write(&stub_bin, "#!/bin/sh\nprintf 'stub:%s\\n' \"$*\"\n").unwrap();
        std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let stamp = repo.join("target/release/.hixide.stamp");
        std::fs::write(&stamp, "").unwrap();

        let cargo_log = root.join("cargo.log");
        let fake_cargo = fake_bin.join("cargo");
        std::fs::write(
            &fake_cargo,
            format!(
                "#!/bin/sh\nprintf 'NOISY CARGO STDOUT\\n'\nprintf 'TARGET=%s\\nARGS=%s\\n' \"${{CARGO_TARGET_DIR:-}}\" \"$*\" >> '{}'\n",
                cargo_log.to_str().unwrap()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

        let set_mtime = |ts: &str, paths: &[&std::path::Path]| {
            let status = Command::new("touch")
                .arg("-t")
                .arg(ts)
                .args(paths)
                .status()
                .expect("run touch -t");
            assert!(status.success(), "touch -t {ts} failed");
        };

        let cargo_toml = repo.join("Cargo.toml");
        let cargo_lock = repo.join("Cargo.lock");
        let lib_rs = repo.join("src/lib.rs");
        let tests_rs = repo.join("src/tests.rs");
        let src_dir = repo.join("src");

        // Stamp (00:01) is newer than Cargo.toml, Cargo.lock, and src/lib.rs (00:00),
        // while src/tests.rs and src/ directory mtime (00:02) are newer than stamp.
        set_mtime("202001010000", &[&cargo_toml, &cargo_lock, &lib_rs]);
        set_mtime("202001010001", &[&stamp]);
        set_mtime("202001010002", &[&tests_rs, &src_dir]);

        let inherited_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{inherited_path}", fake_bin.display());
        let poison_target = root.join("poison-target");

        let clean_out = Command::new("/bin/sh")
            .arg(&launcher)
            .args(["--plain", "alpha"])
            .env("PATH", &test_path)
            .env("CARGO_TARGET_DIR", &poison_target)
            .output()
            .expect("run launcher without rebuild");
        assert!(
            clean_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&clean_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&clean_out.stdout), "stub:--plain alpha\n");
        assert!(
            !cargo_log.exists(),
            "touching src/tests.rs and src/ directory mtime must not invoke cargo"
        );

        // Make src/lib.rs newer than .hixide.stamp: cargo must run with stdout redirected away from fd 1
        // and CARGO_TARGET_DIR isolated from the caller's environment.
        set_mtime("202001010003", &[&lib_rs]);
        let rebuild_out = Command::new("/bin/sh")
            .arg(&launcher)
            .args(["--plain", "beta"])
            .env("PATH", &test_path)
            .env("CARGO_TARGET_DIR", &poison_target)
            .output()
            .expect("run launcher with rebuild");
        assert!(
            rebuild_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&rebuild_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&rebuild_out.stdout),
            "stub:--plain beta\n"
        );
        assert!(
            String::from_utf8_lossy(&rebuild_out.stderr).contains("NOISY CARGO STDOUT"),
            "cargo stdout must redirect to stderr"
        );

        let canon_repo = std::fs::canonicalize(&repo).unwrap();
        let expected_target = canon_repo.join("target");
        let logged = std::fs::read_to_string(&cargo_log).expect("cargo must have been invoked");
        assert!(
            !logged.contains(&*poison_target.to_string_lossy()),
            "caller CARGO_TARGET_DIR leaked into cargo invocation: {logged}"
        );
        assert!(
            logged.contains(&format!("TARGET={}", expected_target.display())),
            "expected isolated CARGO_TARGET_DIR in log: {logged}"
        );
        assert!(
            logged.contains(&format!("--target-dir {}", expected_target.display())),
            "expected --target-dir in log: {logged}"
        );

        // Dash-prefixed symlink invocation without Cargo.lock resolves cleanly and preserves arguments.
        std::fs::remove_file(&cargo_lock).unwrap();
        let dash_link = root.join("-hixide");
        std::os::unix::fs::symlink(&launcher, &dash_link).unwrap();
        let symlink_out = Command::new("/bin/sh")
            .current_dir(&root)
            .args(["--", "-hixide", "--plain", "gamma"])
            .env("PATH", &test_path)
            .output()
            .expect("run launcher through dash-prefixed symlink");
        assert!(
            symlink_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&symlink_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&symlink_out.stdout),
            "stub:--plain gamma\n"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

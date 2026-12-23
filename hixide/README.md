# hixide

`hixide` is an interactive, syntax-aware terminal pager for source files,
unified diffs, and Git commit output on macOS and Linux. When standard output is
not a terminal, it prints the colorized output and exits, like `less`.

## Running it

Invoke the launcher script directly or put a symbolic link to it on `PATH`:

```sh
git diff origin/main | ./hixide
./hixide path/to/file.ts
./hixide --rendered README.md
generate-source | ./hixide --filename script.py
generate-bytes | ./hixide --language binary
```

To use it as your default pager and Git pager, point `PAGER` at the launcher:

```sh
export PAGER="$HOME/dev/contraptions/hixide/hixide"
```

`hixide` is a single native binary built with a Rust 2024 toolchain (`cargo`
1.85 or newer and a C compiler for the statically linked Tree-sitter grammars).
When `target/release/hixide` is absent, or when `Cargo.toml`, `Cargo.lock`, or a
file under `src/` or `vendor/` (other than `tests.rs` and `*_tests.rs` files) is
newer than the last build, the launcher runs `build.pl` with Perl. That helper
takes an exclusive lock on `target/.hixide-build.lock` and builds the release
binary with `cargo build --release --locked`. Subsequent runs execute
`target/release/hixide` directly. A build counts as covering the files saved
before it started, so a file saved while cargo runs causes another build on the
next launch.

While it builds, the helper draws one animated line on standard error when that
is a terminal. The line names the crates compiling or the step it is waiting
for, and the file whose change caused the build. It also shows a progress bar,
the elapsed time, and an estimate based on the previous build, which
`target/.hixide-build.stats` records. A launcher that waits more than a second
for another launcher's lock shows how long it has waited and the other
launcher's progress, which the building launcher writes to
`target/.hixide-build.status`. When standard error is not a terminal, the helper
prints one plain line per build or wait instead. If the build fails, it prints
everything cargo printed, warnings included; a successful build prints none of
it. `NO_COLOR` turns the colors off.

## Options

- `--color <always|auto|never>`: emit ANSI color always, only on a terminal
  (`auto`, the default), or never.
- `--plain`: print output and exit instead of starting the interactive pager.
- `-n`, `--line-numbers`: show line numbers (toggle in the pager with `#`).
- `--rendered`: start in the rendered view when the language supports one (such
  as Markdown or binary hex dumps).
- `--language <name>`: select syntax for piped input by language identifier or
  alias, including template combinations such as `jinja-shell`.
- `--filename <name>`: select syntax for piped input as though it had that
  filename.
- `--diff` / `--no-diff`: force or suppress unified-diff mode.

## Features

- Syntax highlighting and structure navigation (`w`/`s`/`a`/`d`, `Tab`,
  `Shift-Tab`) across TypeScript, JavaScript, Markdown, JSON, JSONC, JSON Lines,
  YAML, Python, Perl, Go, Swift, Kotlin, Rust, ObjectPascal, Dart, TOML,
  HCL, Starlark, Bazel rc, Lean, C, C++, CUDA, CSS, HTML, shell, makefiles,
  Dockerfiles, INI, dotenv, Java properties, Graphviz DOT, ProGuard, Git config,
  Git attributes, systemd units, directive configuration, authorized keys,
  ignore files, GNU linker scripts, XML, Org mode, CSV/TSV/tables, assembly,
  SQL, Jinja and Terraform templates, and binary hex dumps.
- Inferred types and go-to-definition (`Enter` for the info card, `t` to look up
  a definition). TypeScript and JavaScript resolve bindings, module import maps
  (`deno.json`, `deno.jsonc`, and `tsconfig.json`), and structural types
  directly in Rust. They also query `tsgo` or `typescript-language-server` when
  either program is installed on `PATH`. Rust (`rust-analyzer`), ObjectPascal
  (`pasls`), Dart (`dart language-server --protocol=lsp`), C, C++, and CUDA
  (`clangd`), Swift (`sourcekit-lsp`), Go (`gopls`), Python
  (`pyright-langserver` or `pylsp`), Perl (`perlnavigator`), and Kotlin
  (`kotlin-language-server`) start their Language Server Protocol server over
  standard input and output in the background when installed on `PATH`.
- In-place editing (`e`) for files and diffs, including amending the commit
  message and changed files of `git show` output (`F3` or `Ctrl-X Ctrl-S`),
  reverting hunks or files (`Ctrl-R`), expanding hunk context (`Ctrl-L`), and
  resurrecting deleted lines (`R`).
- Diff file filtering (`f`, `F`, `E`, `T` for tests, `M` for Markdown, `C` for
  comment-only files), file and commit index (`i`), and commit stepping
  (`<`/`>`).
- Git blame column (`b`), line wrapping (`\`), and non-printable display modes
  (`c`).
- Smartcase search (`/`). The search skips escape sequences that the current
  non-printable display mode hides, and matches backspace overstrikes that it
  draws as one character as that character. In ANSI color mode, a word that
  `man` prints in bold or underline therefore matches as typed.
- Branch publishing (`P` to push and create a pull request, `L` to land an open
  pull request, `O` for settings).

## Git configuration

`hixide` reads its settings from Git configuration (editable in the `O` dialog
or with `git config`):

- `hixide.pullRequestTool`: `link`, `api`, `browser` (default), or `touch-gate`.
- `hixide.touchGateToken`: token name for the `touch-gate` server.
- `hixide.quitOnPullRequest`: boolean; quit and print the pull request URL when
  the pull request opens or merges.
- `hixide.quitDelay`: delay in milliseconds (16 to 10000; 16 means immediate,
  default 2000) before quitting after a pull request opens or merges.
- `hixide.webhookRelay`: `host:port` of a GitHub webhook relay to watch for pull
  request events, over TLS 1.3, such as `github-webhooks.example.com:443`.

In a diff, `T` hides files whose names match common test conventions or whose
paths carry the `test` Git attribute in `.gitattributes`.

## Webhook relay protocol

When `hixide.quitOnPullRequest` is `true`, `hixide.webhookRelay` is set, and
`hixide.pullRequestTool` is `"browser"` or `"link"`, `hixide` watches a GitHub
webhook relay so that it notices as soon as a pushed branch's pull request is
opened or an open pull request is merged. (With `"api"` or `"touch-gate"`,
`hixide` receives the result directly and does not connect to the relay. On `P`,
it watches only when the push output offers a pull request creation URL.) This
is the same wire protocol used by
[`webhook-relay-wait`](../webhook-relay-wait/README.md#the-relay-protocol).

- **Connecting.** `hixide` opens a TCP connection to `host:port` (for IPv6,
  `[host]:port`), turns on TCP keepalive (`SO_KEEPALIVE`), and completes a TLS
  1.3 handshake. The relay's certificate must name `host` and come from a
  certificate authority that `webpki-roots` lists, as GitHub's must; otherwise
  the watch fails. There is no HTTP: the relay subscribes the client when the
  handshake completes, and `hixide` sends nothing after it. Because the relay
  keeps no history for disconnected clients, `hixide` connects before opening the
  browser page or showing the link.
- **Frames.** Each delivery arrives as a 4-byte big-endian unsigned integer
  giving the length in bytes, followed immediately by that many bytes containing
  the raw HTTP request GitHub sent
  (`<request-line>\r\n<headers>\r\n\r\n<body>`). The next frame follows
  immediately with no separator.
  `hixide` rejects frames larger than 32 MiB (`33,554,432` bytes) and ends the
  watch. If the connection closes (either between frames or partway through
  one), the watch fails without reconnecting.
- **Headers and body.** Header names are matched case-insensitively after the
  request line and before the first `\r\n\r\n`. `X-GitHub-Event` is required and
  names the GitHub event. `X-GitHub-Delivery` is optional and is not used for
  matching. If `Content-Type` starts with `application/x-www-form-urlencoded`,
  `hixide` parses the JSON from the form's `payload` field; otherwise it parses
  the raw body as JSON. Individual frames whose headers or JSON cannot be parsed
  are ignored without ending the watch.
- **Events `hixide` acts on.**
  - _Pull request opened_ (`P`): `X-GitHub-Event: pull_request` with JSON
    `action` equal to `"opened"`. The `pull_request` object must carry a
    `head.repo.html_url` matching the pushed `origin` GitHub repository URL
    (case-insensitively), `head.ref` matching the pushed branch name, `head.sha`
    matching the pushed commit SHA, and an `html_url` with the GitHub pull
    request URL shape (`https://github.com/<owner>/<repo>/pull/<number>`).
  - _Pull request merged_ (`L`): `X-GitHub-Event: pull_request` with JSON
    `action` equal to `"closed"` and `pull_request.merged` equal to `true`. The
    `pull_request` object must carry `number` matching the pull request number,
    `base.repo.full_name` matching the target repository (from `upstream`,
    `github`, or `origin`, case-insensitively), and an `html_url` with the
    GitHub pull request URL shape.
- **Trust and access.** The relay is expected to validate GitHub's
  `X-Hub-Signature-256` signature before forwarding deliveries and to restrict
  access to its subscriber port at the network layer, since it does not know who
  connects to it. `hixide` does not check webhook signatures.

## Development

```sh
cargo build --release --locked
cargo check --tests
cargo test
```

See [DEPENDENCIES.md](DEPENDENCIES.md) for updating the locked Rust and
Tree-sitter crates.

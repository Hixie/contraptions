# `hixide` dependencies

`Cargo.toml` declares the crates that `hixide` compiles into a single native
binary. `Cargo.lock` locks the exact versions and SHA-256 checksums of the
entire dependency graph.

## TypeScript and JavaScript (`oxc`)

TypeScript, TSX, JavaScript, and JSX parsing, syntax highlighting, structure
trees, and in-process symbol and type resolution run on the `oxc` crates
(`oxc_allocator`, `oxc_ast`, `oxc_ast_visit`, `oxc_parser`, `oxc_semantic`,
`oxc_span`, and `oxc_syntax`, locked at `0.152.0`) in
`src/languages/typescript/parse.rs` and `src/languages/typescript/semantics.rs`.
All seven `oxc_*` crates share internal syntax types. Update them to the same
release version together. Run `cargo test --lib languages::typescript` after any
update.

## Tree-sitter grammars

`tree-sitter` (`0.27.3`) compiles the C Tree-sitter runtime into the binary.
Each grammar crate compiles its C parser tables through Cargo's `cc` build
script and exposes a `LanguageFn` function pointer through
`tree-sitter-language`:

- `tree-sitter-python` (`0.25.0`): parses both Python
  (`src/languages/treesitter/python.rs`) and Starlark
  (`src/languages/treesitter/starlark.rs`). Starlark adds its own highlight
  patterns onto Python's grammar. Updating `tree-sitter-python` requires
  running both the Python and Starlark tests.
- `tree-sitter-rust` (`0.24.2`): Rust (`src/languages/treesitter/rust_lang.rs`).
- `tree-sitter-go` (`0.25.0`): Go (`src/languages/treesitter/go_lang.rs`).
- `tree-sitter-c` (`0.24.2`) and `tree-sitter-cpp` (`0.23.4`): C, C++, CUDA, and
  `.h` headers (`src/languages/treesitter/c_family.rs`).
- `tree-sitter-bash` (`0.25.1`): Bash and POSIX shell
  (`src/languages/treesitter/shell.rs`). See the next section: `hixide`
  builds a patched copy of this crate.
- `tree-sitter-toml-ng` (`0.7.0`): TOML
  (`src/languages/treesitter/toml_lang.rs`).
- `tree-sitter-hcl` (`1.1.0`): HCL, OpenTofu, and Terraform
  (`src/languages/treesitter/hcl.rs`).
- `tree-sitter-swift` (`0.7.4`): Swift (`src/languages/treesitter/swift.rs`).
- `tree-sitter-kotlin-ng` (`1.1.0`): Kotlin and `.gradle.kts`
  (`src/languages/treesitter/kotlin.rs`).
- `tree-sitter-css` (`0.25.0`): CSS (`src/languages/treesitter/css.rs`).
- `tree-sitter-html` (`0.23.2`): HTML (`src/languages/treesitter/html.rs`),
  which delegates inline `<script>` and `<style>` regions to the TypeScript,
  JSON, and CSS highlighters.
- `tree-sitter-pascal` (`0.10.2`): ObjectPascal, Delphi, and FreePascal
  (`src/languages/treesitter/pascal.rs`).
- `tree-sitter-dart-orchard` (`0.7.1`): Dart
  (`src/languages/treesitter/dart.rs`).
- `ts-parser-perl` (`2.1.4`): Perl (`src/languages/treesitter/perl.rs`). This
  crate publishes the grammar of the `tree-sitter-perl/tree-sitter-perl`
  repository. The crate named `tree-sitter-perl` holds a different grammar
  and depends on `tree-sitter` `0.26`, which would compile a second copy of
  the runtime into the binary.

`src/languages/treesitter/tests.rs` compiles and validates every grammar's
highlight query against its compiled node kinds. Whenever you update
`tree-sitter` or any `tree-sitter-*` crate, run
`cargo test --lib languages::treesitter::tests` and open a sample file in
`./hixide` to confirm that all query node and field names match the updated
grammar.

### Patched `tree-sitter-bash`

`vendor/tree-sitter-bash/` holds the published `tree-sitter-bash` `0.25.1`
crate with three changes to `src/scanner.c`, the part of the grammar that
reads glob patterns. The `[patch.crates-io]` section of `Cargo.toml` builds
`hixide` against that copy. Without the changes, each of these patterns, in a
`case` item or on the right of `==` in `[[ ]]`, fails to parse, and the
highlighting after it is lost, often to the end of the file:

- A glob pattern containing a single-quoted string with a space in it, such
  as `[0-9]*' '[0-9]*`. The published scanner reads the `'` as an ordinary
  character and ends the pattern at the space. The patched scanner reads a
  single-quoted string inside a glob pattern, spaces included, as part of
  the pattern. In a `$'...'` string, a backslash escapes the next character.
- An extended glob that follows other unquoted characters, such as
  `*.@(c|h)` or `x@(c)`. The published scanner gives up on a glob pattern
  whose second character is `.`, `@`, `+`, or `!`, and the pattern is then
  read as a word, which cannot contain an extended glob. The patched scanner
  reads such a pattern as a glob pattern when it contains an extended glob,
  and gives up as before otherwise, so that patterns such as `*.c` and
  `*.$ext` are still read as words.
- A glob pattern containing an escaped character that has a meaning in a
  pattern, such as `*\)*` or `*\]*`. After the first character of a
  pattern, the published scanner reads only an escaped space or `"` as one
  escaped character. It reads the character after any other backslash as
  unescaped, so `\)` ends the pattern and `\|` splits it in two. It also
  ends a pattern at an unmatched `]` or `}`. The patched scanner reads every
  backslash after the first character and the character after it as one
  escaped character, and reads an unmatched `]` or `}` as part of the
  pattern, as bash does.

The crate does not include its parser tests. `test/corpus/` holds the tests
from the upstream repository, at the commit that `.cargo_vcs_info.json` in the
published crate names, plus three tests at the end of `statements.txt` that
cover the three changes. To run the tests, install the `tree-sitter`
command-line tool that generated `src/parser.c` (its first line names the
version) with
`cargo install --locked --root DIR tree-sitter-cli --version VERSION`, then
run `XDG_CACHE_HOME=CACHE DIR/bin/tree-sitter test --rebuild` in
`vendor/tree-sitter-bash/`. The tool stores each compiled grammar in a cache
under its language name, so give each copy of the grammar its own `CACHE`
directory, as an absolute path; the tool ignores a relative one. Otherwise a
run can silently test a grammar compiled from another copy.

To update the grammar, copy the new published crate and the upstream test
corpus from the same commit over `vendor/tree-sitter-bash/`, leaving out
Cargo's `.cargo-ok`, `.cargo_vcs_info.json`, `Cargo.lock`, and
`Cargo.toml.orig`. Then reapply whichever changes upstream has not made, along
with their tests, and run the tests. Once a published release has all three
changes, delete `vendor/tree-sitter-bash/` and the `[patch.crates-io]`
section.

## TLS and terminal libraries

GitHub HTTPS requests (`src/github.rs`), TLS 1.3 connections to the webhook
relay (`src/github_relay.rs`), and certificate-pinned TLS 1.3 connections to
`touch-gate` (`src/touchgate.rs`) use `rustls` (`0.23`), `ring` (`0.17`), and
`webpki-roots` (`1.0`). Compiling the TLS implementation into the binary keeps
TLS behavior consistent across macOS and Linux. Raw terminal control,
window-size `ioctl` queries, signal delivery, and event multiplexing in
`src/pager.rs` use `libc` (`0.2`).

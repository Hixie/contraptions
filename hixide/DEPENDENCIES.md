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
All seven `oxc_*` crates share internal syntax types, so update them to the same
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
  patterns onto Python's grammar, so rolling `tree-sitter-python` requires
  running both the Python and Starlark tests.
- `tree-sitter-rust` (`0.24.2`): Rust (`src/languages/treesitter/rust_lang.rs`).
- `tree-sitter-go` (`0.25.0`): Go (`src/languages/treesitter/go_lang.rs`).
- `tree-sitter-c` (`0.24.2`) and `tree-sitter-cpp` (`0.23.4`): C, C++, CUDA, and
  `.h` headers (`src/languages/treesitter/c_family.rs`).
- `tree-sitter-bash` (`0.25.1`): Bash and POSIX shell
  (`src/languages/treesitter/shell.rs`).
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

`src/languages/treesitter/tests.rs` compiles and validates every grammar's
highlight query against its compiled node kinds. Whenever you update
`tree-sitter` or any `tree-sitter-*` crate, run
`cargo test --lib languages::treesitter::tests` and open a sample file in
`./hixide` to confirm that all query node and field names match the updated
grammar.

## TLS and terminal libraries

GitHub HTTPS requests (`src/github.rs`), TLS 1.3 connections to the webhook
relay (`src/github_relay.rs`), and certificate-pinned TLS 1.3 connections to
`touch-gate` (`src/touchgate.rs`) use `rustls` (`0.23`), `ring` (`0.17`), and
`webpki-roots` (`1.0`). Compiling the TLS implementation into the
binary keeps TLS behavior consistent across macOS and Linux. Raw terminal
control, window-size `ioctl` queries, signal delivery, and `poll` multiplexing
in `src/pager.rs` use `libc` (`0.2`).

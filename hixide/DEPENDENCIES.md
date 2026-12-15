# `hixide` dependencies

This guide covers the Tree-sitter runtime and grammar packages that `hixide`
loads. `package.json` pins their exact versions and `package-lock.json` locks
the dependency tree. `.npmrc` sets `ignore-scripts=true` so `npm ci` and
`npm install` do not run scripts that packages declare for installation.

## Tree-sitter

`package.json` pins `web-tree-sitter` and `tree-sitter-python` to exact
versions. `hixide` colors and navigates Python through them. Each grammar
package ships a compiled WebAssembly parser whose binary interface must match
the runtime that loads it. A version range on either package could pair a parser
with a runtime that rejects it when a view opens a Python file rather than when
dependencies install. Update the two packages together. Run the Python tests
afterward.

`src/languages/python/python.ts` loads `tree-sitter-python`. It imports the
package's `package.json` so type checking verifies that the package is
installed, and resolves the compiled `.wasm` grammar file beside it with
`import.meta.resolve`. The Tree-sitter adapter then reads that file from disk.
Type checking does not exercise the WebAssembly load, so check any roll by
running `hixide` against a `.py` file.

Starlark, whose syntax is a subset of Python's, runs on the same compiled
grammar through `src/languages/starlark/starlark.ts`, with Python's highlight
query and one pattern of its own. Rolling `tree-sitter-python` therefore also
needs the Starlark tests, and `hixide` against a Bazel `BUILD` file.

Swift reaches its grammar through `src/languages/swift/swift.ts`, pinned to
`@binclusive/tree-sitter-swift-wasm`. The Swift grammar is
[`alex-pinkus/tree-sitter-swift`](https://github.com/alex-pinkus/tree-sitter-swift),
whose own npm package ships no compiled WebAssembly grammar; its WebAssembly
build is published only as an asset on each GitHub release. Version 0.1.0 holds
the 0.7.3 release's `tree-sitter-swift.wasm`, whose SHA-256 is
`0258a7ef17303a8079ffe0748b3583d59656b5c3e8653fca7b6451b3e6689eb2`. Before
rolling it, confirm that the package's `wasm/tree-sitter-swift.wasm` has the
same digest as the upstream release asset, then run the Swift tests and `hixide`
against a `.swift` file.

Kotlin reaches its grammar through `src/languages/kotlin/kotlin.ts`, pinned to
`@binclusive/tree-sitter-kotlin-wasm`. The Kotlin grammar is
[`tree-sitter-grammars/tree-sitter-kotlin`](https://github.com/tree-sitter-grammars/tree-sitter-kotlin).
Version 0.1.0 holds the 1.1.0 release's `tree-sitter-kotlin.wasm`, whose SHA-256
is `7009d69453bc8735e438b2818a633efb21c88f99782769abba60dffedfab73f7`. Before
rolling it, confirm that the package's `wasm/tree-sitter-kotlin.wasm` matches
the upstream release asset digest, roll it with `web-tree-sitter`, and run the
Kotlin tests and `hixide` against a `.kt` file.

TOML (`src/languages/toml/toml.ts`, `@tree-sitter-grammars/tree-sitter-toml`),
HCL (`src/languages/hcl/hcl.ts`, `@tree-sitter-grammars/tree-sitter-hcl`), Rust
(`src/languages/rust/rust.ts`, `tree-sitter-rust`), C and C++
(`src/languages/c-family/c-family.ts`, `tree-sitter-c` and `tree-sitter-cpp`),
Shell (`src/languages/shell/shell.ts`, `tree-sitter-bash`), Go
(`src/languages/go/go.ts`, `tree-sitter-go`), CSS (`src/languages/css/css.ts`,
`tree-sitter-css`), and HTML (`src/languages/html/html.ts`, `tree-sitter-html`)
all ship their WebAssembly builds directly in their official packages. Pin each
package to an exact version and update them together with `web-tree-sitter`.
Keep `tree-sitter-c` inside the version range that `tree-sitter-cpp` declares so
`package-lock.json` holds one copy, then run the matching language tests and
`hixide` against a sample file.

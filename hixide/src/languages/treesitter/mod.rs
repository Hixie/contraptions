pub mod adapter;
pub mod c_family;
pub mod css;
pub mod dart;
pub mod go_lang;
pub mod hcl;
pub mod html;
pub mod kotlin;
pub mod pascal;
pub mod perl;
pub mod python;
pub mod rust_lang;
pub mod shell;
pub mod starlark;
pub mod swift;
pub mod toml_lang;

use std::sync::Arc;

use crate::languages::Language;

pub use c_family::{c_family_header_language, c_language, cpp_language, cuda_language};
pub use css::css_language;
pub use dart::dart_language;
pub use go_lang::go_language;
pub use hcl::hcl_language;
pub use html::html_language;
pub use kotlin::kotlin_language;
pub use pascal::pascal_language;
pub use perl::perl_language;
pub use python::python_language;
pub use rust_lang::rust_language;
pub use shell::shell_language;
pub use starlark::starlark_language;
pub use swift::swift_language;
pub use toml_lang::toml_language;

/// All 18 Tree-sitter-backed language implementations.
pub fn all_treesitter_languages() -> Vec<Arc<dyn Language>> {
    vec![
        python_language(),
        starlark_language(),
        rust_language(),
        go_language(),
        c_language(),
        cpp_language(),
        cuda_language(),
        c_family_header_language(),
        shell_language(),
        toml_language(),
        hcl_language(),
        swift_language(),
        kotlin_language(),
        css_language(),
        html_language(),
        pascal_language(),
        dart_language(),
        perl_language(),
    ]
}

#[cfg(test)]
mod tests;

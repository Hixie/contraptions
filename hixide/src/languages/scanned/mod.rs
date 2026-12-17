mod common;

pub mod assembly;
pub mod authorized_keys;
pub mod bazelrc;
pub mod directive;
pub mod dockerfile;
pub mod dot;
pub mod dotenv;
pub mod gitattributes;
pub mod gitconfig;
pub mod go_mod_sum;
pub mod ignore;
pub mod ini;
pub mod lean;
pub mod linker_script;
pub mod make;
pub mod proguard;
pub mod properties;
pub mod sql;
pub mod systemd;
pub mod table;
pub mod xml;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::languages::Language;

pub use assembly::{AssemblyLanguage, assembly_language};
pub use authorized_keys::{AuthorizedKeysLanguage, authorized_keys_language};
pub use bazelrc::{BazelrcLanguage, bazelrc_language};
pub use directive::{DirectiveLanguage, directive_language};
pub use dockerfile::{DockerfileLanguage, dockerfile_language};
pub use dot::{DotLanguage, dot_language};
pub use dotenv::{DotenvLanguage, dotenv_language};
pub use gitattributes::{
    GitAttributesLanguage, gitattributes_language, gitattributes_language as git_attributes_language,
};
pub use gitconfig::{
    GitConfigLanguage, git_config_language, git_config_language as gitconfig_language,
};
pub use go_mod_sum::{GoModLanguage, GoSumLanguage, go_mod_language, go_sum_language};
pub use ignore::{bazelignore_language, dockerignore_language, gitignore_language};
pub use ini::{IniLanguage, ini_language};
pub use lean::{
    LeanLanguage, LeanToolchainLanguage, lean_language, lean_toolchain_language,
};
pub use linker_script::{LinkerScriptLanguage, linker_script_language};
pub use make::{MakeLanguage, make_language};
pub use proguard::{ProguardLanguage, proguard_language};
pub use properties::{PropertiesLanguage, properties_language};
pub use sql::{SqlLanguage, sql_language};
pub use systemd::{SystemdLanguage, systemd_language};
pub use table::{csv_language, dat_language, tsv_language};
pub use xml::{XmlLanguage, xml_language};

/// All 27 scanned configuration, build, data, and systems languages, ordered most specific first.
pub fn all_scanned_languages() -> Vec<Arc<dyn Language>> {
    vec![
        gitignore_language(),
        dockerignore_language(),
        bazelignore_language(),
        go_mod_language(),
        go_sum_language(),
        lean_language(),
        lean_toolchain_language(),
        bazelrc_language(),
        make_language(),
        dockerfile_language(),
        properties_language(),
        ini_language(),
        dot_language(),
        dotenv_language(),
        git_config_language(),
        systemd_language(),
        proguard_language(),
        gitattributes_language(),
        linker_script_language(),
        xml_language(),
        directive_language(),
        csv_language(),
        tsv_language(),
        dat_language(),
        assembly_language(),
        sql_language(),
        authorized_keys_language(),
    ]
}

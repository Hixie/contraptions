use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::decoder::{DecodedLanguageSource, DecoderId, Utf8BinaryProbe};
use crate::languages::binary::binary_language;
use crate::languages::jinja::{JINJA_SYNTAX, jinja_language};
use crate::languages::json::{json_language, json_lines_language, jsonc_language};
use crate::languages::markdown::markdown_language;
use crate::languages::org::org_language;
use crate::languages::plain_text::plain_text_language as full_plain_text_language;
use crate::languages::scanned::{
    assembly_language, authorized_keys_language, bazelignore_language, bazelrc_language,
    csv_language, dat_language, directive_language, dockerfile_language, dockerignore_language,
    dot_language, dotenv_language, git_config_language, gitattributes_language, gitignore_language,
    go_mod_language, go_sum_language, ini_language, lean_language, lean_toolchain_language,
    linker_script_language, make_language, proguard_language, properties_language, sql_language,
    systemd_language, tsv_language, xml_language,
};
use crate::languages::template::{TemplateSyntax, template_host_name, template_language};
use crate::languages::terraform_template::{
    TERRAFORM_TEMPLATE_SYNTAX, terraform_template_language,
};
use crate::languages::treesitter::{
    c_family_header_language, c_language, cpp_language, css_language, cuda_language, dart_language,
    go_language, hcl_language, html_language, kotlin_language, pascal_language, perl_language,
    python_language, rust_language, shell_language, starlark_language, swift_language,
    toml_language,
};
use crate::languages::typescript::type_script_language;
use crate::languages::yaml::yaml_language;
use crate::languages::{
    DiffOffsetMap, FileLocation, InterpreterRule, Language, LanguageInputKind, Semantics,
    SemanticsOptions, basename_of, decode_with_decoder, metadata_matches_shared_extension,
    metadata_names_filename, metadata_pattern_matches_filename,
};

pub const TEMPLATE_LANGUAGE_NAMES: &str =
    "A template syntax over another language joins their names with \"-\", as in jinja-shell.";

pub static TEMPLATE_SYNTAXES: &[TemplateSyntax] = &[JINJA_SYNTAX, TERRAFORM_TEMPLATE_SYNTAX];

/// Every language supported by the pager, ordered most specific first, with plain-text last.
pub fn all_languages() -> &'static [Arc<dyn Language>] {
    static ALL: OnceLock<Vec<Arc<dyn Language>>> = OnceLock::new();
    ALL.get_or_init(|| {
        vec![
            type_script_language(),
            markdown_language(),
            jsonc_language(),
            json_language(),
            json_lines_language(),
            yaml_language(),
            gitignore_language(),
            dockerignore_language(),
            bazelignore_language(),
            python_language(),
            go_language(),
            go_mod_language(),
            go_sum_language(),
            swift_language(),
            kotlin_language(),
            rust_language(),
            pascal_language(),
            dart_language(),
            perl_language(),
            toml_language(),
            hcl_language(),
            lean_language(),
            lean_toolchain_language(),
            c_language(),
            cpp_language(),
            cuda_language(),
            c_family_header_language(),
            starlark_language(),
            bazelrc_language(),
            css_language(),
            shell_language(),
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
            html_language(),
            xml_language(),
            org_language(),
            directive_language(),
            csv_language(),
            tsv_language(),
            dat_language(),
            assembly_language(),
            sql_language(),
            authorized_keys_language(),
            jinja_language(),
            terraform_template_language(),
            binary_language(),
            full_plain_text_language(),
        ]
    })
}

pub type LanguageMap = HashMap<String, Arc<dyn Language>>;
pub type NamedLanguageIndex = (Vec<String>, LanguageMap);

/// Build the explicit-name index and reject ambiguous identifiers or aliases.
pub fn index_languages_by_name(
    languages: &[Arc<dyn Language>],
) -> Result<NamedLanguageIndex, String> {
    let mut keys = Vec::new();
    let mut named: LanguageMap = HashMap::new();
    for language in languages {
        let mut names = Vec::with_capacity(1 + language.metadata().aliases.len());
        names.push(language.id());
        names.extend_from_slice(language.metadata().aliases);
        for name in names {
            if let Some(existing) = named.get(name) {
                return Err(format!(
                    "Language name \"{name}\" belongs to both {} and {}",
                    existing.id(),
                    language.id()
                ));
            }
            keys.push(name.to_owned());
            named.insert(name.to_owned(), language.clone());
        }
    }
    Ok((keys, named))
}

fn named_languages() -> &'static NamedLanguageIndex {
    static NAMED: OnceLock<NamedLanguageIndex> = OnceLock::new();
    NAMED.get_or_init(|| {
        index_languages_by_name(all_languages())
            .unwrap_or_else(|err| panic!("hixide: duplicate language name: {err}"))
    })
}

pub(crate) const MAX_TEMPLATE_LAYERS: usize = 4;

/// Look up a language by stable identifier or alias, or `<template>-<host>` (such as `jinja-shell`).
pub fn language_for_name(name: &str) -> Option<Arc<dyn Language>> {
    language_for_name_depth(name, 0)
}

fn language_for_name_depth(name: &str, depth: usize) -> Option<Arc<dyn Language>> {
    if let Some(found) = named_languages().1.get(name) {
        return Some(found.clone());
    }
    if depth >= MAX_TEMPLATE_LAYERS {
        return None;
    }
    for &syntax in TEMPLATE_SYNTAXES {
        let prefix = format!("{}-", syntax.id);
        if let Some(rest) = name.strip_prefix(&prefix)
            && let Some(host) = language_for_name_depth(rest, depth + 1)
            && host.input_kind() == LanguageInputKind::Text
        {
            return Some(template_language(syntax, host));
        }
    }
    None
}

pub fn language_names() -> Vec<String> {
    named_languages().0.clone()
}

fn language_under_template<F>(file_name: &str, mut host_for: F) -> Option<Arc<dyn Language>>
where
    F: FnMut(&str) -> Option<Arc<dyn Language>>,
{
    for &syntax in TEMPLATE_SYNTAXES {
        let Some(host_name) = template_host_name(syntax, file_name) else {
            continue;
        };
        let host = host_for(host_name)
            .filter(|h| h.input_kind() == LanguageInputKind::Text)
            .unwrap_or_else(full_plain_text_language);
        return Some(template_language(syntax, host));
    }
    None
}

/// The language selected by filename metadata alone, or `None` when none claims it.
pub fn language_matching_filename(file_name: Option<&str>) -> Option<Arc<dyn Language>> {
    language_matching_filename_depth(file_name, 0)
}

fn language_matching_filename_depth(
    file_name: Option<&str>,
    depth: usize,
) -> Option<Arc<dyn Language>> {
    let name = file_name?;
    if depth < MAX_TEMPLATE_LAYERS
        && let Some(tmpl) = language_under_template(name, |host_name| {
            language_matching_filename_depth(Some(host_name), depth + 1)
        })
    {
        return Some(tmpl);
    }
    if let Some(lang) = all_languages()
        .iter()
        .find(|lang| metadata_names_filename(lang.metadata(), Some(name)))
    {
        return Some(lang.clone());
    }
    all_languages()
        .iter()
        .find(|lang| metadata_pattern_matches_filename(lang.metadata(), Some(name)))
        .cloned()
}

/// The language selected by filename metadata, falling back to plain-text.
pub fn language_for_file(file_name: Option<&str>) -> Arc<dyn Language> {
    language_matching_filename(file_name).unwrap_or_else(full_plain_text_language)
}

/// Whether `file_name` alone settles its language without reading file content.
pub fn filename_settles_language(file_name: Option<&str>) -> bool {
    filename_settles_language_depth(file_name, 0)
}

fn filename_settles_language_depth(file_name: Option<&str>, depth: usize) -> bool {
    let Some(name) = file_name else {
        return false;
    };
    if depth >= MAX_TEMPLATE_LAYERS {
        return false;
    }
    let mut host_settled = true;
    let template = language_under_template(name, |host_name| {
        host_settled = filename_settles_language_depth(Some(host_name), depth + 1);
        language_matching_filename_depth(Some(host_name), depth + 1)
    });
    match template {
        None => language_matching_filename_depth(Some(name), depth).is_some(),
        Some(_) => host_settled,
    }
}

fn language_matching_source(file_name: Option<&str>, text: &str) -> Option<Arc<dyn Language>> {
    if let Some(lang) = all_languages()
        .iter()
        .find(|lang| metadata_matches_shared_extension(lang.metadata(), file_name, text))
    {
        return Some(lang.clone());
    }
    if let Some(lang) = language_for_shebang(text) {
        return Some(lang);
    }
    all_languages()
        .iter()
        .find(|lang| {
            lang.metadata()
                .signatures
                .iter()
                .any(|sig| text.starts_with(sig))
        })
        .cloned()
}

/// Select a language from filename metadata or ordered lazy source prefixes.
pub fn language_matching_sources<'a, I>(
    file_name: Option<&str>,
    sources: I,
) -> Option<Arc<dyn Language>>
where
    I: IntoIterator<Item = &'a str>,
{
    let collected: Vec<&'a str> = sources.into_iter().collect();
    language_matching_sources_slice(file_name, &collected)
}

fn language_matching_sources_slice(
    file_name: Option<&str>,
    sources: &[&str],
) -> Option<Arc<dyn Language>> {
    language_matching_sources_slice_depth(file_name, sources, 0)
}

fn language_matching_sources_slice_depth(
    file_name: Option<&str>,
    sources: &[&str],
    depth: usize,
) -> Option<Arc<dyn Language>> {
    if depth < MAX_TEMPLATE_LAYERS
        && let Some(name) = file_name
        && let Some(tmpl) = language_under_template(name, |host_name| {
            language_matching_sources_slice_depth(Some(host_name), sources, depth + 1)
        })
    {
        return Some(tmpl);
    }
    if let Some(by_filename) = language_matching_filename_depth(file_name, depth) {
        return Some(by_filename);
    }
    for &source in sources {
        let stripped = source.strip_prefix('\u{FEFF}').unwrap_or(source);
        if let Some(selected) = language_matching_source(file_name, stripped) {
            return Some(selected);
        }
    }
    None
}

/// Select a language for complete source text, falling back to plain-text.
pub fn language_for_source(file_name: Option<&str>, text: &str) -> Arc<dyn Language> {
    language_matching_sources_slice(file_name, &[text]).unwrap_or_else(full_plain_text_language)
}

pub struct ByteLanguageDetector {
    pub preview_byte_limit: usize,
    probe: Utf8BinaryProbe,
    byte_lang: Option<Arc<dyn Language>>,
}

impl ByteLanguageDetector {
    pub fn write(&mut self, bytes: &[u8]) -> Option<Arc<dyn Language>> {
        let lang = self.byte_lang.as_ref()?;
        self.probe.write(bytes).then(|| lang.clone())
    }

    pub fn finish(&mut self) -> Option<Arc<dyn Language>> {
        let lang = self.byte_lang.as_ref()?;
        self.probe.finish().then(|| lang.clone())
    }
}

pub fn create_byte_language_detector() -> ByteLanguageDetector {
    let byte_lang = all_languages()
        .iter()
        .find(|l| l.input_kind() == LanguageInputKind::Bytes)
        .cloned();
    let preview_byte_limit = byte_lang
        .as_ref()
        .map_or(0, |l| l.preview_byte_limit());
    ByteLanguageDetector {
        preview_byte_limit,
        probe: Utf8BinaryProbe::new(),
        byte_lang,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeLanguageInputOptions {
    pub byte_language_detection_complete: bool,
}

/// Select a language from raw bytes and decode them once.
pub fn decode_language_input(
    file_name: Option<&str>,
    bytes: &[u8],
    options: DecodeLanguageInputOptions,
) -> (Arc<dyn Language>, DecodedLanguageSource) {
    let by_filename = language_matching_filename(file_name);
    if let Some(ref lang) = by_filename
        && lang.input_kind() == LanguageInputKind::Bytes
    {
        let decoded = decode_with_decoder(lang.decoder_id(), bytes)
            .expect("raw byte decoder never fails");
        return (lang.clone(), decoded);
    }
    if !options.byte_language_detection_complete {
        let mut detector = create_byte_language_detector();
        if let Some(detected) = detector.write(bytes).or_else(|| detector.finish()) {
            let decoded = decode_with_decoder(detected.decoder_id(), bytes)
                .expect("raw byte decoder never fails");
            return (detected, decoded);
        }
    }
    let decoder = by_filename
        .as_ref()
        .map_or(DecoderId::Utf8, |l| l.decoder_id());
    match decode_with_decoder(decoder, bytes) {
        Ok(source) => {
            let language = language_matching_sources_slice(file_name, &[source.text.as_str()])
                .unwrap_or_else(full_plain_text_language);
            (language, source)
        }
        Err(_) => {
            let byte_fallback = all_languages()
                .iter()
                .find(|l| l.input_kind() == LanguageInputKind::Bytes)
                .cloned()
                .unwrap_or_else(binary_language);
            let source = decode_with_decoder(byte_fallback.decoder_id(), bytes)
                .expect("raw byte decoder never fails");
            (byte_fallback, source)
        }
    }
}

// ============================================================================
// Shebang & `env -S` Command Parsing
// ============================================================================

fn language_for_shebang(text: &str) -> Option<Arc<dyn Language>> {
    let command = shebang_command(text)?;
    all_languages()
        .iter()
        .find(|lang| {
            lang.metadata()
                .interpreters
                .iter()
                .any(|rule| interpreter_matches(rule, &command))
        })
        .cloned()
}

fn interpreter_matches(rule: &InterpreterRule, command: &[String]) -> bool {
    let words = rule.0;
    words.len() <= command.len()
        && words
            .iter()
            .zip(command.iter())
            .all(|(matcher, actual)| matcher.matches(actual))
}

/// Extract command words from a direct shebang or an `env` (including `env -S`) shebang.
pub fn shebang_command(text: &str) -> Option<Vec<String>> {
    let first_line = text
        .split('\n')
        .next()?
        .strip_suffix('\r')
        .unwrap_or_else(|| text.split('\n').next().unwrap_or(""));
    let after_bang = first_line.strip_prefix("#!")?;
    let command = after_bang.trim_start();
    if command.is_empty() {
        return None;
    }
    let sep = command.find(char::is_whitespace);
    let (executable, rest) = match sep {
        None => (command, ""),
        Some(idx) => (&command[..idx], &command[idx..]),
    };
    let direct = basename_of(executable);
    if direct != "env" {
        let mut out = vec![direct.to_owned()];
        out.extend(rest.split_whitespace().map(ToOwned::to_owned));
        return Some(out);
    }
    env_command_from_shebang(rest)
}

fn non_ws_spans(input: &str) -> Vec<(usize, &str)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in input.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                spans.push((s, &input[s..idx]));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        spans.push((s, &input[s..]));
    }
    spans
}

fn env_command_from_shebang(input: &str) -> Option<Vec<String>> {
    let matches = non_ws_spans(input);
    let mut options = true;
    let mut index = 0usize;
    while index < matches.len() {
        let (byte_pos, word) = matches[index];
        if options {
            let rest = &input[byte_pos + word.len()..];
            if word == "--" {
                options = false;
                index += 1;
                continue;
            }
            if word == "-S" || word == "--split-string" {
                return split_env_command(rest);
            }
            if let Some(after_eq) = word.strip_prefix("--split-string=") {
                let combined = format!("{after_eq}{rest}");
                return split_env_command(&combined);
            }
            if let Some(split_offset) = env_combined_split_offset(word) {
                let combined = format!("{}{rest}", &word[split_offset..]);
                return split_env_command(&combined);
            }
            if env_option_takes_following_word(word) {
                index += 2;
                continue;
            }
            if word.starts_with('-') {
                index += 1;
                continue;
            }
        }
        if is_env_assignment(word) {
            options = false;
            index += 1;
            continue;
        }
        let mut out = vec![basename_of(word).to_owned()];
        for &(_, following) in &matches[index + 1..] {
            out.push(following.to_owned());
        }
        return Some(out);
    }
    None
}

fn is_env_assignment(word: &str) -> bool {
    match word.find('=') {
        Some(idx) => idx > 0,
        None => false,
    }
}

fn env_combined_split_offset(word: &str) -> Option<usize> {
    let bytes = word.as_bytes();
    if bytes.first() != Some(&b'-') {
        return None;
    }
    let mut index = 1usize;
    while index < bytes.len() && matches!(bytes[index], b'i' | b'v' | b'0') {
        index += 1;
    }
    (bytes.get(index) == Some(&b'S')).then_some(index + 1)
}

fn env_option_takes_following_word(word: &str) -> bool {
    if matches!(word, "--unset" | "--chdir" | "--path" | "--argv0") {
        return true;
    }
    let bytes = word.as_bytes();
    if bytes.first() != Some(&b'-') {
        return false;
    }
    let mut index = 1usize;
    while index < bytes.len() && matches!(bytes[index], b'i' | b'v' | b'0') {
        index += 1;
    }
    index + 1 == bytes.len() && matches!(bytes[index], b'u' | b'C' | b'P' | b'a')
}

#[derive(Clone)]
struct EnvWord {
    text: String,
    stable: bool,
}

struct EnvWordFrame {
    words: Vec<EnvWord>,
    index: usize,
}

fn next_env_word(frames: &mut Vec<EnvWordFrame>) -> Option<EnvWord> {
    while let Some(frame) = frames.last_mut() {
        if frame.index < frame.words.len() {
            let word = frame.words[frame.index].clone();
            frame.index += 1;
            return Some(word);
        }
        frames.pop();
    }
    None
}

fn make_env_word(text: String, stable: bool) -> EnvWord {
    let is_non_empty = !text.is_empty();
    EnvWord {
        text,
        stable: stable && is_non_empty,
    }
}

fn env_word_suffix(word: &EnvWord, start: usize) -> EnvWord {
    let text = word.text[start..].to_owned();
    let stable = word.stable && !text.is_empty() && !text.starts_with('#');
    EnvWord { text, stable }
}

fn split_env_word(word: &EnvWord) -> Option<Vec<EnvWord>> {
    if word.stable {
        Some(vec![word.clone()])
    } else {
        split_shebang_words(&word.text)
    }
}

fn split_env_command(input: &str) -> Option<Vec<String>> {
    let words = split_shebang_words(input)?;
    env_command(words)
}

fn env_command(initial_words: Vec<EnvWord>) -> Option<Vec<String>> {
    let mut frames = vec![EnvWordFrame {
        words: initial_words,
        index: 0,
    }];
    let mut options = true;
    loop {
        let word = next_env_word(&mut frames)?;
        let text = word.text.as_str();
        if options {
            if text == "--" {
                options = false;
                continue;
            }
            let split_string = if text == "-S" || text == "--split-string" {
                Some(next_env_word(&mut frames)?)
            } else if text.starts_with("--split-string=") {
                Some(env_word_suffix(&word, "--split-string=".len()))
            } else if let Some(offset) = env_combined_split_offset(text) {
                if offset < text.len() {
                    Some(env_word_suffix(&word, offset))
                } else {
                    Some(next_env_word(&mut frames)?)
                }
            } else {
                None
            };
            if let Some(split_target) = split_string {
                let split_words = split_env_word(&split_target)?;
                frames.push(EnvWordFrame {
                    words: split_words,
                    index: 0,
                });
                continue;
            }
            if env_option_takes_following_word(text) {
                next_env_word(&mut frames)?;
                continue;
            }
            if text.starts_with('-') {
                continue;
            }
        }
        if is_env_assignment(text) {
            options = false;
            continue;
        }
        let mut command = vec![basename_of(text).to_owned()];
        while let Some(following) = next_env_word(&mut frames) {
            command.push(following.text);
        }
        return Some(command);
    }
}

fn env_split_escape(ch: char) -> Option<char> {
    match ch {
        'f' => Some('\x0C'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' | '\t' => Some('\t'),
        'v' => Some('\x0B'),
        ' ' => Some(' '),
        '#' => Some('#'),
        '$' => Some('$'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '\\' => Some('\\'),
        _ => None,
    }
}

fn env_text_is_stable(text: &str, at_start: bool) -> bool {
    !(text.contains([' ', '\t', '\\', '\'', '"', '$']) || (at_start && text.starts_with('#')))
}

fn split_shebang_words(input: &str) -> Option<Vec<EnvWord>> {
    static VAR_RE: OnceLock<Regex> = OnceLock::new();
    let var_re = VAR_RE.get_or_init(|| Regex::new(r"^\$\{[A-Za-z_][A-Za-z0-9_]*\}").unwrap());

    let mut words = Vec::new();
    let mut word = String::new();
    let mut stable = true;
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        if escaped {
            escaped = false;
            if quote == Some('\'') && ch != '\'' && ch != '\\' {
                word.push('\\');
                word.push(ch);
                stable = false;
                started = true;
                i += 1;
                continue;
            }
            if ch == 'c' {
                if quote == Some('"') {
                    return None;
                }
                break;
            }
            if ch == '_' {
                if quote == Some('"') {
                    word.push(' ');
                    stable = false;
                    started = true;
                } else if started {
                    words.push(make_env_word(std::mem::take(&mut word), stable));
                    stable = true;
                    started = false;
                }
                i += 1;
                continue;
            }
            let replacement = env_split_escape(ch)?;
            let mut buf = [0u8; 4];
            let rep_str = replacement.encode_utf8(&mut buf);
            stable = stable && env_text_is_stable(rep_str, word.is_empty());
            word.push(replacement);
            started = true;
            i += 1;
            continue;
        }
        if ch == '$' && quote != Some('\'') {
            let m = var_re.find(&input[byte_idx..])?;
            let variable = m.as_str();
            word.push_str(variable);
            started = true;
            i += variable.chars().count();
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                started = true;
            } else if ch == '\\' {
                escaped = true;
            } else {
                let mut buf = [0u8; 4];
                let ch_str = ch.encode_utf8(&mut buf);
                stable = stable && env_text_is_stable(ch_str, word.is_empty());
                word.push(ch);
                started = true;
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            started = true;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == ' ' || ch == '\t' {
            if started {
                words.push(make_env_word(std::mem::take(&mut word), stable));
                stable = true;
                started = false;
            }
        } else if ch == '#' && !started {
            break;
        } else {
            let mut buf = [0u8; 4];
            let ch_str = ch.encode_utf8(&mut buf);
            stable = stable && env_text_is_stable(ch_str, word.is_empty());
            word.push(ch);
            started = true;
        }
        i += 1;
    }

    if escaped || quote.is_some() {
        return None;
    }
    if started {
        words.push(make_env_word(word, stable));
    }
    Some(words)
}

// ============================================================================
// Diff Semantics Selection & Global Resolver Installation
// ============================================================================

struct ScopedDiffOffsetMap {
    inner: Arc<dyn DiffOffsetMap>,
    allowed: HashSet<String>,
    ordered_files: Vec<String>,
}

impl DiffOffsetMap for ScopedDiffOffsetMap {
    fn root_files(&self) -> Vec<String> {
        self.ordered_files.clone()
    }

    fn to_file(&self, diff_offset: usize) -> Option<FileLocation> {
        let loc = self.inner.to_file(diff_offset)?;
        self.allowed.contains(&loc.path).then_some(loc)
    }

    fn from_file(&self, file_path: &str, file_offset: usize) -> Option<usize> {
        if !self.allowed.contains(file_path) {
            return None;
        }
        self.inner.from_file(file_path, file_offset)
    }
}

/// Select and scope a `Semantics` implementation for a multi-file diff view.
pub fn diff_semantics_for(
    diff_text: impl Into<Arc<str>>,
    maps: Arc<dyn DiffOffsetMap>,
    root_file_languages: &[(String, Arc<dyn Language>)],
    options: &SemanticsOptions,
) -> Option<Box<dyn Semantics>> {
    let diff_text: Arc<str> = diff_text.into();
    let mut tried: HashSet<String> = HashSet::new();
    for (_, lang) in root_file_languages {
        if !tried.insert(lang.id().to_owned()) {
            continue;
        }
        let ordered_files: Vec<String> = root_file_languages
            .iter()
            .filter(|(_, l)| l.id() == lang.id())
            .map(|(path, _)| path.clone())
            .collect();
        let allowed: HashSet<String> = ordered_files.iter().cloned().collect();
        let scoped: Arc<dyn DiffOffsetMap> = Arc::new(ScopedDiffOffsetMap {
            inner: maps.clone(),
            allowed,
            ordered_files,
        });
        if let Some(semantics) =
            lang.create_diff_semantics(Arc::clone(&diff_text), scoped, options)
        {
            return Some(semantics);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_unique_names_and_resolves_core_and_new_languages() {
        assert!(all_languages().len() >= 55);
        assert_eq!(language_for_file(Some("src/main.rs")).id(), "rust");
        assert_eq!(language_for_file(Some("src/session.ts")).id(), "typescript");
        assert_eq!(language_for_file(Some("engine.pas")).id(), "pascal");
        assert_eq!(language_for_file(Some("widget.dart")).id(), "dart");
        assert_eq!(language_for_file(Some("lib/Geometry.pm")).id(), "perl");
        assert_eq!(language_for_source(None, "#!/usr/bin/perl -w\nprint 1;\n").id(), "perl");
        assert_eq!(language_for_file(Some("deploy.sh.j2")).id(), "jinja-shell");
        assert_eq!(
            language_for_name("jinja-shell").unwrap().id(),
            "jinja-shell"
        );
        assert_eq!(language_for_name("delphi").unwrap().id(), "pascal");
        assert_eq!(language_for_name("objectpascal").unwrap().id(), "pascal");
    }

    #[test]
    fn shebang_env_split_string_resolves_interpreters() {
        assert_eq!(
            language_for_source(None, "#!/usr/bin/env -S deno run --allow-read\nconst x = 1;\n")
                .id(),
            "typescript"
        );
        assert_eq!(
            language_for_source(None, "#!/usr/bin/env -iS uv run python3\nx = 1\n").id(),
            "python"
        );
        assert_eq!(
            language_for_source(Some("deploy.j2"), "#!/usr/bin/env bash\necho {{ x }}\n").id(),
            "jinja-shell"
        );
    }
}

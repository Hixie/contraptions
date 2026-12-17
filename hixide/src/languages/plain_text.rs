use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::languages::classes::RecoloringHighlighter;
use crate::languages::{
    Highlighter, HunkStructureContext, Language, LanguageMetadata, SharedExtension,
};
use crate::model::{Document, Line, StructureNode};

fn opens_without_object(text: &str) -> bool {
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    !trimmed.starts_with('{')
}

pub fn plain_text_lines(text: &str) -> Vec<Line> {
    text.split('\n').map(Line::plain).collect()
}

pub fn plain_text_document(text: &str) -> Document {
    Document {
        text: text.to_owned(),
        lines: plain_text_lines(text),
        structure: Vec::new(),
        flat_structure: Vec::new(),
        definitions: HashMap::new(),
    }
}

pub fn create_plain_text_highlighter(initial: &str) -> Box<dyn Highlighter> {
    Box::new(RecoloringHighlighter::new(initial, plain_text_lines))
}

pub struct PlainTextLanguage;

static PLAIN_TEXT_METADATA: LanguageMetadata = LanguageMetadata {
    extensions: &[
        ".txt",
        ".stdout",
        ".out",
        ".sha256",
        ".sha512",
        ".pid",
        ".pids",
        ".port",
        ".pem",
        ".crt",
        ".key",
        ".gitkeep",
        ".nojekyll",
    ],
    filenames: &[
        "LICENSE",
        "NOTICE",
        "AUTHORS",
        "CONTRIBUTORS",
        "COPYING",
        "CNAME",
        ".nvmrc",
        "protocol-version",
        "known_hosts",
        "ssh_known_hosts",
        "github-known-hosts",
        ".bazelversion",
    ],
    filename_patterns: &[
        r"(?i)^(?:LICENSE|NOTICE)\..+$",
        r"(?i)^(?:[A-Za-z0-9_]+_)?(?:SHA[0-9]+|MD5)SUMS$",
        r"^(?:[A-Z0-9]+_)*VERSION$",
        r"^\.[a-z]+-version$",
    ],
    aliases: &["text", "plaintext"],
    interpreters: &[],
    signatures: &[],
    shared_extensions: &[
        SharedExtension {
            extension: ".log",
            content: opens_without_object,
        },
        SharedExtension {
            extension: ".stderr",
            content: opens_without_object,
        },
    ],
};

impl Language for PlainTextLanguage {
    fn id(&self) -> &str {
        "plain-text"
    }

    fn metadata(&self) -> &LanguageMetadata {
        &PLAIN_TEXT_METADATA
    }

    fn parse_document(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Document {
        plain_text_document(text)
    }

    fn highlight_lines(&self, text: &str, _file_name: Option<&str>, _mid_file: bool) -> Vec<Line> {
        plain_text_lines(text)
    }

    fn create_highlighter(&self, text: &str, _file_name: Option<&str>) -> Box<dyn Highlighter> {
        create_plain_text_highlighter(text)
    }

    fn hunk_structure(&self, _ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
        Vec::new()
    }
}

pub static PLAIN_TEXT_LANGUAGE: PlainTextLanguage = PlainTextLanguage;

pub fn plain_text_language() -> Arc<dyn Language> {
    static INSTANCE: OnceLock<Arc<dyn Language>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Arc::new(PlainTextLanguage))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::{
        metadata_matches_shared_extension, metadata_names_filename,
        metadata_pattern_matches_filename,
    };

    #[test]
    fn matches_plain_text_filenames_patterns_and_shared_logs() {
        let meta = PLAIN_TEXT_LANGUAGE.metadata();
        assert!(metadata_names_filename(meta, Some("notes.txt")));
        assert!(metadata_names_filename(meta, Some("LICENSE")));
        assert!(metadata_names_filename(meta, Some("known_hosts")));
        assert!(metadata_pattern_matches_filename(meta, Some("LICENSE.apache")));
        assert!(metadata_pattern_matches_filename(meta, Some("SHA256SUMS")));
        assert!(metadata_pattern_matches_filename(meta, Some("FOO_SHA512SUMS")));
        assert!(metadata_pattern_matches_filename(meta, Some("APP_VERSION")));
        assert!(metadata_pattern_matches_filename(meta, Some(".ruby-version")));
        assert!(!metadata_pattern_matches_filename(meta, Some("main.rs")));

        assert!(metadata_matches_shared_extension(
            meta,
            Some("run.log"),
            "2026-12-16 started\n",
        ));
        assert!(!metadata_matches_shared_extension(
            meta,
            Some("run.log"),
            "  {\"event\":\"started\"}\n",
        ));
    }

    #[test]
    fn builds_plain_lines_and_updates_highlighter() {
        let doc = PLAIN_TEXT_LANGUAGE.parse_document("alpha\n\nbeta", None, false);
        assert_eq!(doc.lines.len(), 3);
        assert_eq!(doc.lines[0].text, "alpha");
        assert!(doc.lines[1].spans.is_empty());
        assert!(doc.structure.is_empty());

        let mut hl = PLAIN_TEXT_LANGUAGE.create_highlighter("one", None);
        assert_eq!(hl.lines()[0].text, "one");
        let updated = hl.update("one\ntwo");
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[1].text, "two");
    }
}

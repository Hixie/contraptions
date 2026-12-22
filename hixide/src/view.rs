use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::commitmsg::{find_commit_headers, real_git};
use crate::decoder::{DecodedLanguageSource, UTF8_BOM, has_utf8_bom_bytes};
use crate::diff::{DiffLine, DiffModel, detect_diff, parse_diff};
use crate::diffdoc::{
    BuiltDiffDocument, DeferredSectionHighlighter, DiffFileLanguages, PendingParses, RealWorkspace,
    WorkspaceCache, build_diff_document_with_options, diff_languages, real_workspace,
};
use crate::diffedit::diff_source;
use crate::editsource::{EditableSource, FileSourceOptions, file_source, readonly_source};
use crate::errors::ViewError;
use crate::highlight::render_line_colored_into;
use crate::languages::registry::{
    DecodeLanguageInputOptions, TEMPLATE_LANGUAGE_NAMES, decode_language_input, diff_semantics_for,
    language_for_name, language_names,
};
use crate::languages::{
    DiffOffsetMap, Language, LanguageInputKind, RenderInputExtent, Semantics, SemanticsOptions,
    decode_with_decoder,
};
use crate::loadinput::{BufferedViewInput, LoadedViewInput, load_view_input};
use crate::model::{Document, Line, ViewMode};
use crate::pager::{PagerOptions, run_pager};
use crate::session::SessionOptions;

const PRINT_CHUNK_BYTES: usize = 64 * 1024;
// Reserve sixteen digits and a trailing space when the total line count is not yet known.
const STREAM_UNKNOWN_COUNT_GUTTER_WIDTH: usize = 17;

/// When ANSI color escapes should be emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorWhen {
    Always,
    #[default]
    Auto,
    Never,
}

impl ColorWhen {
    pub fn parse(value: &str) -> Result<Self, ViewError> {
        match value {
            "always" => Ok(Self::Always),
            "auto" => Ok(Self::Auto),
            "never" => Ok(Self::Never),
            _ => Err(ViewError::new(format!(
                "--color must be always, auto, or never (got \"{value}\")"
            ))),
        }
    }
}

/// Command-line and programmatic options for `view_main`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewOptions {
    pub color: ColorWhen,
    pub plain: bool,
    pub line_numbers: bool,
    pub rendered: bool,
    pub file: Option<String>,
    pub language: Option<String>,
    pub filename: Option<String>,
    pub diff: Option<bool>,
}

/// Explicit syntax selection for source received through a pipe.
#[derive(Clone, Default)]
pub struct SourceSelection {
    pub language: Option<Arc<dyn Language>>,
    pub file_name: Option<String>,
}

/// Retained bytes with selection and extent established by the input stream.
pub type ViewByteInput = BufferedViewInput;

/// Accepted in-memory input representations for [`build_view`] and [`build_prepared_view`].
#[derive(Clone, Debug)]
pub enum ViewInput {
    Buffered(BufferedViewInput),
    RawBytes(Vec<u8>),
}

impl ViewInput {
    fn into_buffered(self) -> BufferedViewInput {
        match self {
            Self::Buffered(b) => b,
            Self::RawBytes(bytes) => {
                let byte_length = bytes.len();
                BufferedViewInput {
                    bytes,
                    language: None,
                    byte_language_detection_complete: false,
                    extent: RenderInputExtent {
                        byte_length,
                        complete: true,
                    },
                }
            }
        }
    }
}

impl From<&str> for ViewInput {
    fn from(value: &str) -> Self {
        Self::RawBytes(value.as_bytes().to_vec())
    }
}

impl From<String> for ViewInput {
    fn from(value: String) -> Self {
        Self::RawBytes(value.into_bytes())
    }
}

impl From<&String> for ViewInput {
    fn from(value: &String) -> Self {
        Self::RawBytes(value.as_bytes().to_vec())
    }
}

impl From<&[u8]> for ViewInput {
    fn from(value: &[u8]) -> Self {
        Self::RawBytes(value.to_vec())
    }
}

impl<const N: usize> From<&[u8; N]> for ViewInput {
    fn from(value: &[u8; N]) -> Self {
        Self::RawBytes(value.to_vec())
    }
}

impl From<Vec<u8>> for ViewInput {
    fn from(value: Vec<u8>) -> Self {
        Self::RawBytes(value)
    }
}

impl From<&Vec<u8>> for ViewInput {
    fn from(value: &Vec<u8>) -> Self {
        Self::RawBytes(value.clone())
    }
}

impl From<BufferedViewInput> for ViewInput {
    fn from(value: BufferedViewInput) -> Self {
        Self::Buffered(value)
    }
}

impl From<&BufferedViewInput> for ViewInput {
    fn from(value: &BufferedViewInput) -> Self {
        Self::Buffered(value.clone())
    }
}

/// Lazy constructor for optional language or diff semantic services.
pub type SemanticsFactory = Box<dyn Fn() -> Option<Box<dyn Semantics>> + Send>;

/// Parsed document, lazy semantic factory, and editable backing source produced by [`build_view`].
pub struct BuiltView {
    pub doc: Document,
    pub semantics: SemanticsFactory,
    pub edit_source: Box<dyn EditableSource>,
}

/// Parsed document, lazy semantic factory, editable source, and deferred background highlighter
/// produced by [`build_prepared_view`].
pub struct PreparedView {
    pub doc: Document,
    pub semantics: SemanticsFactory,
    pub edit_source: Box<dyn EditableSource>,
    pub section_highlighter: Option<Arc<DeferredSectionHighlighter>>,
    pub parses_ended: Box<dyn FnOnce() + Send>,
}

/// Entry point for `hixide`: loads input, parses it as a unified diff or with the selected
/// language, and either launches the interactive TTY pager or streams formatted output to stdout.
pub fn view_main(options: ViewOptions) -> Result<(), ViewError> {
    let selection = piped_selection(&options)?;
    let stdout_tty = io::stdout().is_terminal();
    let interactive = !options.plain && stdout_tty;
    let file_name = selection
        .file_name
        .as_deref()
        .or(options.file.as_deref());
    let input = load_view_input(
        options.file.as_deref().map(Path::new),
        file_name,
        selection.language.clone(),
        interactive,
        options.diff != Some(true),
    )
    .map_err(|err| format_input_io_error(options.file.as_deref(), &err))?;

    let mut stdout = io::stdout().lock();
    run_loaded_view(
        options,
        selection,
        input,
        stdout_tty,
        &mut stdout,
        run_pager,
    )
}

fn format_input_io_error(file: Option<&str>, err: &io::Error) -> ViewError {
    match file {
        Some(path) => ViewError::new(format!("hixide: \"{path}\": {err}")),
        None => ViewError::new(format!("hixide: {err}")),
    }
}

fn run_loaded_view<W, P>(
    options: ViewOptions,
    selection: SourceSelection,
    input: LoadedViewInput,
    stdout_tty: bool,
    out: &mut W,
    pager_fn: P,
) -> Result<(), ViewError>
where
    W: Write + ?Sized,
    P: FnOnce(
        Document,
        PagerOptions,
        Option<Box<dyn Semantics>>,
        Option<Box<dyn EditableSource>>,
    ) -> Result<(), ViewError>,
{
    let interactive = !options.plain && stdout_tty;
    let color = match options.color {
        ColorWhen::Always => true,
        ColorWhen::Never => false,
        ColorWhen::Auto => stdout_tty,
    };

    match input {
        LoadedViewInput::RenderedStream(stream) => {
            let line_count = stream.line_count;
            let lines = stream.into_binary_lines();
            print_result_lines(out, lines, line_count, color, options.line_numbers)
        }
        LoadedViewInput::Bytes(buffered) => {
            let had_utf8_bom = has_utf8_bom_bytes(&buffered.bytes);
            let raw_bytes = (!interactive && !options.rendered && !color && !options.line_numbers)
                .then(|| buffered.bytes.clone());
            let lines_only = !interactive && !options.rendered;
            let PreparedView {
                doc,
                semantics,
                edit_source,
                section_highlighter,
                parses_ended,
            } = build_prepared_view_internal(
                buffered,
                options.file.as_deref(),
                options.diff,
                selection,
                interactive,
                lines_only,
                color,
            )?;

            if !edit_source.allows_empty_input() && doc.text.trim().is_empty() {
                return Err(ViewError::new(match options.file.as_deref() {
                    Some(file) => format!("hixide: \"{file}\" is empty."),
                    None => concat!(
                        "hixide: no input. Pipe a diff or source file in, e.g.\n",
                        "  git diff origin/main | hixide\n",
                        "or pass a file: hixide path/to/file.ts"
                    )
                    .to_owned(),
                }));
            }

            if interactive {
                let sem = (semantics)();
                return pager_fn(
                    doc,
                    PagerOptions {
                        session: SessionOptions {
                            color: true,
                            show_line_numbers: options.line_numbers,
                            view_mode: options.rendered.then_some(ViewMode::Rendered),
                            now: None,
                        },
                        section_highlighter,
                        parses_ended: Some(parses_ended),
                    },
                    sem,
                    Some(edit_source),
                );
            }

            let want_rendered =
                options.rendered || edit_source.default_view_mode() == ViewMode::Rendered;
            let rendered_doc = if want_rendered {
                edit_source.render(&doc).map_err(ViewError::new)?
            } else {
                None
            };
            let showing_unrendered = rendered_doc.is_none();
            let shown = rendered_doc.as_ref().unwrap_or(&doc);

            if showing_unrendered
                && !color
                && !options.line_numbers
                && let Some(ref raw) = raw_bytes
            {
                let _ = write_bytes_catching_epipe(out, raw)?;
                flush_catching_epipe(out)?;
                return Ok(());
            }
            if showing_unrendered
                && had_utf8_bom
                && !write_bytes_catching_epipe(out, &UTF8_BOM)?
            {
                return Ok(());
            }
            print_document(out, shown, color, options.line_numbers)
        }
    }
}

pub fn piped_selection(options: &ViewOptions) -> Result<SourceSelection, ViewError> {
    validate_source_selection(
        options.file.as_deref(),
        options.diff,
        options.language.is_some() || options.filename.is_some(),
    )?;
    let Some(ref lang_name) = options.language else {
        return Ok(SourceSelection {
            language: None,
            file_name: options.filename.clone(),
        });
    };
    let Some(language) = language_for_name(lang_name) else {
        return Err(ViewError::new(format!(
            "hixide: unknown language \"{lang_name}\". Available languages: {}. {TEMPLATE_LANGUAGE_NAMES}",
            language_names().join(", ")
        )));
    };
    Ok(SourceSelection {
        language: Some(language),
        file_name: options.filename.clone(),
    })
}

fn validate_source_selection(
    file: Option<&str>,
    force_diff: Option<bool>,
    source_selected: bool,
) -> Result<(), ViewError> {
    if !source_selected {
        return Ok(());
    }
    if file.is_some() {
        return Err(ViewError::new(
            "hixide: --language and --filename cannot be used with a file argument",
        ));
    }
    if force_diff == Some(true) {
        return Err(ViewError::new(
            "hixide: --diff cannot be combined with --language or --filename",
        ));
    }
    Ok(())
}

/// Parse `input` into a [`Document`], lazy semantic service, and [`EditableSource`].
pub fn build_view(
    input: impl Into<ViewInput>,
    file: Option<&str>,
    force_diff: Option<bool>,
    selection: SourceSelection,
) -> Result<BuiltView, ViewError> {
    let selected = select_view(input.into(), file, force_diff, &selection)?;
    built_view(&selected, None, false, true)
}

/// Parse `input` into a [`PreparedView`], optionally deferring large whole-file diff parses
/// into `parses` for background completion in the interactive pager.
pub fn build_prepared_view(
    input: impl Into<ViewInput>,
    file: Option<&str>,
    force_diff: Option<bool>,
    selection: SourceSelection,
    defer_parses: bool,
) -> Result<PreparedView, ViewError> {
    build_prepared_view_internal(input, file, force_diff, selection, defer_parses, false, true)
}

fn build_prepared_view_internal(
    input: impl Into<ViewInput>,
    file: Option<&str>,
    force_diff: Option<bool>,
    selection: SourceSelection,
    defer_parses: bool,
    lines_only: bool,
    color: bool,
) -> Result<PreparedView, ViewError> {
    let selected = select_view(input.into(), file, force_diff, &selection)?;
    let pending = defer_parses.then(PendingParses::default);
    let BuiltView {
        doc,
        semantics,
        edit_source,
    } = built_view(&selected, pending.as_ref(), lines_only, color)?;
    let section_highlighter = pending
        .as_ref()
        .and_then(PendingParses::take_bound_section_highlighter);
    let pending_for_end = pending;
    let parses_ended: Box<dyn FnOnce() + Send> = Box::new(move || {
        if let Some(p) = pending_for_end {
            p.settle();
        }
    });
    Ok(PreparedView {
        doc,
        semantics,
        edit_source,
        section_highlighter,
        parses_ended,
    })
}

enum SelectedMode {
    Diff {
        model: Arc<DiffModel>,
        ws: RealWorkspace,
        file_languages: Vec<DiffFileLanguages>,
    },
    Source {
        language: Arc<dyn Language>,
    },
}

struct ViewSelection {
    extent: RenderInputExtent,
    decoded: DecodedLanguageSource,
    text: String,
    file: Option<String>,
    file_name: Option<String>,
    mode: SelectedMode,
}

fn select_view(
    input: ViewInput,
    file: Option<&str>,
    force_diff: Option<bool>,
    selection: &SourceSelection,
) -> Result<ViewSelection, ViewError> {
    let loaded = input.into_buffered();
    let extent = loaded.extent;
    let source_selected = selection.language.is_some() || selection.file_name.is_some();
    validate_source_selection(file, force_diff, source_selected)?;

    let file_name: Option<String> = selection
        .file_name
        .clone()
        .or_else(|| file.map(str::to_owned));
    let selected_decoder = selection
        .language
        .clone()
        .or_else(|| loaded.language.clone());

    let (selected_language, mut decoded) = match selected_decoder {
        None => decode_language_input(
            file_name.as_deref(),
            &loaded.bytes,
            DecodeLanguageInputOptions {
                byte_language_detection_complete: loaded.byte_language_detection_complete,
            },
        ),
        Some(decoder_lang) => {
            let source = decode_input(decoder_lang.as_ref(), &loaded.bytes, file_name.as_deref())?;
            (decoder_lang, source)
        }
    };
    drop(loaded);

    let text = std::mem::take(&mut decoded.text);
    let detect_content = force_diff != Some(false)
        && !source_selected
        && selected_language.input_kind() == LanguageInputKind::Text;
    let commit_output = detect_content && looks_like_commit_output(&text);

    let parsed_diff = if force_diff == Some(true) || commit_output {
        parse_diff(&text)
    } else if detect_content {
        detect_diff(&text)
    } else {
        None
    };

    let model: Option<DiffModel> = parsed_diff.or_else(|| {
        (force_diff == Some(true) || commit_output).then(|| DiffModel {
            files: Vec::new(),
            lines: text.split('\n').map(|_| DiffLine::other()).collect(),
        })
    });

    let mode = if let Some(diff_model) = model {
        let ws = real_workspace(safe_cwd());
        let file_languages = diff_languages(&text, &diff_model, &ws);
        SelectedMode::Diff {
            model: Arc::new(diff_model),
            ws,
            file_languages,
        }
    } else {
        let language = selection.language.clone().unwrap_or(selected_language);
        SelectedMode::Source { language }
    };

    Ok(ViewSelection {
        extent,
        decoded,
        text,
        file: file.map(str::to_owned),
        file_name,
        mode,
    })
}

fn built_view(
    selected: &ViewSelection,
    pending: Option<&PendingParses>,
    lines_only: bool,
    color: bool,
) -> Result<BuiltView, ViewError> {
    let cwd = safe_cwd();
    let cwd_str = cwd.to_string_lossy().into_owned();

    match &selected.mode {
        SelectedMode::Diff {
            model,
            ws,
            file_languages,
        } => {
            if let Some(pend) = pending {
                pend.set_shared_model(Arc::clone(model));
            }
            let cache = WorkspaceCache::new();
            let BuiltDiffDocument { doc, maps, edit } = build_diff_document_with_options(
                &selected.text,
                model,
                ws,
                Some(&cache),
                ViewMode::Source,
                Some(file_languages),
                pending,
            )
            .map_err(ViewError::new)?;

            let sem_text: Arc<str> = edit
                .source_text
                .clone()
                .unwrap_or_else(|| Arc::from(selected.text.as_str()));
            let sem_maps = Arc::clone(&maps);
            let sem_cwd = cwd_str;
            let semantics: SemanticsFactory = Box::new(move || {
                let root_langs = sem_maps.root_files_with_languages().to_vec();
                let offset_map: Arc<dyn DiffOffsetMap> = sem_maps.clone();
                diff_semantics_for(
                    Arc::clone(&sem_text),
                    offset_map,
                    &root_langs,
                    &SemanticsOptions {
                        cwd: sem_cwd.clone(),
                        file_name: None,
                    },
                )
            });

            let edit_source = diff_source(
                ws.clone(),
                edit,
                Some(cache),
                Some(real_git(&cwd)),
                pending.cloned(),
            );

            Ok(BuiltView {
                doc,
                semantics,
                edit_source,
            })
        }
        SelectedMode::Source { language } => {
            let doc = if lines_only && language.default_view_mode() != ViewMode::Rendered {
                if !color {
                    Document::plain(selected.text.as_str())
                } else {
                    let lines = language.highlight_lines(
                        &selected.text,
                        selected.file_name.as_deref(),
                        false,
                    );
                    Document {
                        text: Arc::from(selected.text.as_str()),
                        lines,
                        structure: Vec::new(),
                        flat_structure: Vec::new(),
                        definitions: std::collections::HashMap::new(),
                    }
                }
            } else {
                language.parse_document(&selected.text, selected.file_name.as_deref(), false)
            };

            let sem_lang = Arc::clone(language);
            let sem_text = Arc::clone(&doc.text);
            let sem_file_name = selected.file_name.clone();
            let sem_cwd = cwd_str;
            let semantics: SemanticsFactory = Box::new(move || {
                sem_lang.create_semantics(
                    &sem_text,
                    &SemanticsOptions {
                        cwd: sem_cwd.clone(),
                        file_name: sem_file_name.clone(),
                    },
                )
            });

            let edit_source = if let Some(ref path) = selected.file {
                let decoded_for_encode = selected.decoded.clone();
                file_source(
                    path.clone(),
                    Some(Arc::clone(language)),
                    FileSourceOptions {
                        encode: Some(Arc::new(move |text: &str| decoded_for_encode.encode(text))),
                        render_extent: Some(selected.extent),
                    },
                )
            } else {
                readonly_source(
                    "This view is of a pipe — there is no underlying file to edit.",
                    Some(Arc::clone(language)),
                    selected.file_name.clone(),
                    Some(selected.extent),
                )
            };

            Ok(BuiltView {
                doc,
                semantics,
                edit_source,
            })
        }
    }
}

fn decode_input(
    language: &dyn Language,
    bytes: &[u8],
    file_name: Option<&str>,
) -> Result<DecodedLanguageSource, ViewError> {
    decode_with_decoder(language.decoder_id(), bytes).map_err(|_| {
        let source = match file_name {
            None => "piped input".to_owned(),
            Some(name) => format!("\"{name}\""),
        };
        ViewError::new(format!(
            "hixide: {source} cannot be decoded as {} for language \"{}\".",
            language.decoder_id().as_str(),
            language.id()
        ))
    })
}

fn email_from_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\AFrom: .+<[^<>]*>\z").expect("email From regex"))
}

fn email_date_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\ADate: .+").expect("email Date regex"))
}

fn email_subject_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\ASubject: .+").expect("email Subject regex"))
}

fn commit_author_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:Author:\s+.*<[^<>]*>\z|author .*<[^<>]*> -?\d+ [+-]\d{4}\z)")
            .expect("commit author regex")
    })
}

/// Recognize standard `git show`, `git log`, and `git format-patch` commit output, including
/// empty commits with no message body or file hunks.
pub fn looks_like_commit_output(text: &str) -> bool {
    let mut raw_lines = text.split('\n');
    let mut offset = 0usize;
    let mut first = None;
    for raw_line in raw_lines.by_ref() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !line.trim().is_empty() {
            first = Some((line, offset + raw_line.len()));
            break;
        }
        offset += raw_line.len() + 1;
    }
    let Some((first_line, after_first)) = first else {
        return false;
    };

    let has_four_hex = |slice: Option<&[u8]>| -> bool {
        slice.is_some_and(|bytes| {
            bytes.len() == 4 && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    };

    if first_line.starts_with("commit ") || first_line.starts_with("From ") {
        let hex_start = if first_line.starts_with("commit ") { 7 } else { 5 };
        if !has_four_hex(first_line.as_bytes().get(hex_start..hex_start + 4)) {
            return false;
        }
        let mut header_para = Vec::with_capacity(8);
        header_para.push(first_line);
        let mut found_sep = false;
        for raw_line in raw_lines {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                header_para.push("");
                found_sep = true;
                break;
            }
            header_para.push(line);
        }
        if !found_sep {
            return false;
        }
        let commits = find_commit_headers(&header_para);
        let Some(commit) = commits.into_iter().find(|candidate| candidate.line == 0) else {
            return false;
        };
        let headers = &header_para[1..header_para.len() - 1];
        let from_prefix = format!("From {} ", commit.sha);
        if first_line.starts_with(&from_prefix) {
            return headers.iter().any(|l| email_from_header_re().is_match(l))
                && headers.iter().any(|l| email_date_header_re().is_match(l))
                && headers.iter().any(|l| email_subject_header_re().is_match(l));
        }
        let commit_prefix = format!("commit {}", commit.sha);
        if !first_line.starts_with(&commit_prefix) {
            return false;
        }
        return headers
            .iter()
            .any(|line| commit_author_header_re().is_match(line));
    }

    if !has_four_hex(first_line.as_bytes().get(0..4)) {
        return false;
    }
    let commits = find_commit_headers(&[first_line]);
    if !commits.iter().any(|candidate| candidate.line == 0) {
        return false;
    }
    text[after_first..].contains("\ndiff --git ")
}

fn safe_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn line_number_gutter_width(line_count: Option<usize>, line_numbers: bool) -> usize {
    if !line_numbers {
        0
    } else if let Some(count) = line_count {
        4.max(count.to_string().len() + 1)
    } else {
        STREAM_UNKNOWN_COUNT_GUTTER_WIDTH
    }
}

pub fn print_document<W: Write + ?Sized>(
    out: &mut W,
    doc: &Document,
    color: bool,
    line_numbers: bool,
) -> Result<(), ViewError> {
    print_result_lines(
        out,
        doc.lines.iter().cloned().map(Ok),
        Some(doc.lines.len()),
        color,
        line_numbers,
    )
}

pub fn print_result_lines<W, I>(
    out: &mut W,
    lines: I,
    line_count: Option<usize>,
    color: bool,
    line_numbers: bool,
) -> Result<(), ViewError>
where
    W: Write + ?Sized,
    I: IntoIterator<Item = io::Result<Line>>,
{
    let gutter_width = line_number_gutter_width(line_count, line_numbers);
    let mut chunk = String::with_capacity(PRINT_CHUNK_BYTES + 1024);

    for (index, item) in lines.into_iter().enumerate() {
        let line = item.map_err(|e| ViewError::new(format!("hixide: {e}")))?;
        if index > 0 {
            chunk.push('\n');
        }
        if gutter_width > 0 {
            let _ = write!(chunk, "{:>width$} ", index + 1, width = gutter_width - 1);
        }
        render_line_colored_into(&line, color, &mut chunk);

        if chunk.len() >= PRINT_CHUNK_BYTES {
            if !write_bytes_catching_epipe(out, chunk.as_bytes())? {
                return Ok(());
            }
            chunk.clear();
        }
    }

    if !chunk.is_empty() && !write_bytes_catching_epipe(out, chunk.as_bytes())? {
        return Ok(());
    }
    flush_catching_epipe(out)
}

/// Write `text` followed by a newline to `out`, treating `BrokenPipe` as a clean exit.
pub fn write_stdout_line<W: Write + ?Sized>(out: &mut W, text: &str) -> Result<(), ViewError> {
    if write_bytes_catching_epipe(out, text.as_bytes())?
        && write_bytes_catching_epipe(out, b"\n")?
    {
        flush_catching_epipe(out)?;
    }
    Ok(())
}

/// Write `data` to `out`, returning `Ok(false)` cleanly if `out` fails with `BrokenPipe`.
fn write_bytes_catching_epipe<W: Write + ?Sized>(
    out: &mut W,
    data: &[u8],
) -> Result<bool, ViewError> {
    let mut offset = 0usize;
    while offset < data.len() {
        match out.write(&data[offset..]) {
            Ok(0) => {
                return Err(ViewError::new("hixide: output stream accepted no bytes."));
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(false),
            Err(err) => return Err(ViewError::new(format!("hixide: {err}"))),
        }
    }
    Ok(true)
}

fn flush_catching_epipe<W: Write + ?Sized>(out: &mut W) -> Result<(), ViewError> {
    loop {
        match out.flush() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(err) => return Err(ViewError::new(format!("hixide: {err}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::binary::MAX_BINARY_VIEW_BYTES;
    use crate::languages::plain_text_language;
    use crate::loadinput::load_view_input_from_reader;
    use crate::model::{StructureKind, TokenClass};
    use std::fs;

    const SRC: &str = "export const x = 1;\nconst y = x + 1;\n";
    const DIFF: &str = concat!(
        "diff --git a/a.ts b/a.ts\n",
        "--- a/a.ts\n",
        "+++ b/a.ts\n",
        "@@ -1,2 +1,2 @@\n",
        "-const x = 1;\n",
        "+const x = 2;\n",
        " const y = x;\n"
    );

    struct BrokenPipeWriter {
        fail_after: usize,
        written: Vec<u8>,
    }

    impl Write for BrokenPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written.len() >= self.fail_after {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
            }
            let take = buf.len().min(self.fail_after - self.written.len());
            self.written.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.written.len() >= self.fail_after {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
            }
            Ok(())
        }
    }

    #[test]
    fn color_when_parses_valid_values_and_rejects_invalid_ones() {
        assert_eq!(ColorWhen::parse("always").unwrap(), ColorWhen::Always);
        assert_eq!(ColorWhen::parse("auto").unwrap(), ColorWhen::Auto);
        assert_eq!(ColorWhen::parse("never").unwrap(), ColorWhen::Never);
        let err = ColorWhen::parse("rainbow").unwrap_err();
        assert_eq!(
            err.message,
            "--color must be always, auto, or never (got \"rainbow\")"
        );
    }

    #[test]
    fn build_view_handles_named_files_pipes_shebangs_and_virtual_filenames() {
        let named = build_view(SRC, Some("transformed.ts"), None, SourceSelection::default())
            .expect("named file");
        assert!(!named.doc.lines.is_empty());
        assert!(named.edit_source.editable());
        let _ = (named.semantics)();

        let piped = build_view(SRC, None, None, SourceSelection::default()).expect("piped");
        assert!(piped.doc.structure.is_empty());
        assert!(!piped.edit_source.editable());
        assert!(piped.doc.lines.iter().all(|l| {
            l.spans.iter().all(|s| s.cls == TokenClass::Plain)
        }));

        let shebang = "#!/usr/bin/env python3\ndef greet():\n    return 'hi'\n";
        let py_piped =
            build_view(shebang, None, None, SourceSelection::default()).expect("py shebang");
        assert!(py_piped.doc.lines.iter().any(|l| {
            l.spans
                .iter()
                .any(|s| s.cls == TokenClass::StorageKeyword && s.text == "def")
        }));
        assert!(!py_piped.edit_source.editable());

        let virtual_py = build_view(
            "def greet(name):\n    return name\n",
            None,
            None,
            SourceSelection {
                language: None,
                file_name: Some("scripts/greet.py".to_owned()),
            },
        )
        .expect("virtual filename");
        assert!(virtual_py.doc.lines.iter().any(|l| {
            l.spans.iter().any(|s| s.cls == TokenClass::StorageKeyword)
        }));
        assert!(!virtual_py.edit_source.editable());
        assert_eq!(virtual_py.edit_source.path(), None);
    }

    #[test]
    fn build_view_validates_selection_conflicts_and_unknown_or_undecodable_languages() {
        let file_conflict = build_view(
            SRC,
            Some("actual.ts"),
            None,
            SourceSelection {
                language: Some(plain_text_language()),
                file_name: None,
            },
        )
        .err()
        .expect("conflict");
        assert_eq!(
            file_conflict.message,
            "hixide: --language and --filename cannot be used with a file argument"
        );

        let diff_conflict = build_view(
            DIFF,
            None,
            Some(true),
            SourceSelection {
                language: None,
                file_name: Some("virtual.ts".to_owned()),
            },
        )
        .err()
        .expect("diff conflict");
        assert_eq!(
            diff_conflict.message,
            "hixide: --diff cannot be combined with --language or --filename"
        );

        let unknown_lang = piped_selection(&ViewOptions {
            language: Some("ruby-nonexistent".to_owned()),
            ..ViewOptions::default()
        })
        .err()
        .expect("unknown language");
        assert!(unknown_lang
            .message
            .starts_with("hixide: unknown language \"ruby-nonexistent\". Available languages: "));
        assert!(unknown_lang.message.contains("pascal"));
        assert!(unknown_lang.message.contains("dart"));
        assert!(unknown_lang.message.contains(TEMPLATE_LANGUAGE_NAMES));

        let undecodable = build_view(
            &[0xffu8],
            None,
            None,
            SourceSelection {
                language: Some(plain_text_language()),
                file_name: None,
            },
        )
        .err()
        .expect("invalid utf-8");
        assert_eq!(
            undecodable.message,
            "hixide: piped input cannot be decoded as utf-8 for language \"plain-text\"."
        );
    }

    #[test]
    fn diff_and_commit_detection_respect_bom_flags_and_commit_headers() {
        let mut with_bom = UTF8_BOM.to_vec();
        with_bom.extend_from_slice(DIFF.as_bytes());
        let bom_diff =
            build_view(with_bom, None, None, SourceSelection::default()).expect("bom diff");
        assert!(bom_diff.edit_source.is_diff());
        assert_eq!(&*bom_diff.doc.text, DIFF);

        let forced_no_diff =
            build_view(DIFF, None, Some(false), SourceSelection::default()).expect("no-diff");
        assert!(!forced_no_diff.edit_source.is_diff());
        assert!(
            !forced_no_diff
                .doc
                .flat_structure
                .iter()
                .any(|n| n.kind == StructureKind::Hunk)
        );

        let forced_diff =
            build_view("const a = 1;\n", None, Some(true), SourceSelection::default())
                .expect("forced diff");
        assert!(forced_diff.edit_source.is_diff());

        let sha = "0123456789abcdef0123456789abcdef01234567";
        let empty_commit = format!(
            "commit {sha}\nAuthor: A B <a@b.example>\nDate:   Wed Jul 1 12:00:00 2026 -0700\n\n    Subject\n"
        );
        assert!(looks_like_commit_output(&empty_commit));
        assert!(
            build_view(&empty_commit, None, None, SourceSelection::default())
                .unwrap()
                .edit_source
                .is_diff()
        );

        let crlf_commit = empty_commit.replace('\n', "\r\n");
        assert!(looks_like_commit_output(&crlf_commit));

        let raw_commit = format!(
            "commit {sha}\ntree {}\nauthor A B <a@b.example> 1782932400 -0700\n\n    Subject\n",
            "a".repeat(40)
        );
        assert!(looks_like_commit_output(&raw_commit));

        let email_commit = format!(
            "From {sha} Mon Sep 17 00:00:00 2001\nFrom: A B <a@b.example>\nDate: Wed, 1 Jul 2026 12:00:00 -0700\nSubject: [PATCH] Subject\n\nBody\n"
        );
        assert!(looks_like_commit_output(&email_commit));

        let oneline_with_diff = format!("{sha} Subject\n{DIFF}");
        assert!(looks_like_commit_output(&oneline_with_diff));

        // Negative cases: missing blank line separator or missing Author metadata must remain source.
        let prose_commit = format!("commit {sha}\n\n    Ordinary prose\n");
        assert!(!looks_like_commit_output(&prose_commit));
        let no_sep_commit = format!("commit {sha}\nAuthor: A B <a@b.example>");
        assert!(!looks_like_commit_output(&no_sep_commit));
        let no_sep_email = format!(
            "From {sha} Mon Sep 17 00:00:00 2001\nFrom: A B <a@b.example>\nDate: now\nSubject: x"
        );
        assert!(!looks_like_commit_output(&no_sep_email));
    }

    #[test]
    fn redirected_output_preserves_bom_streams_binary_and_handles_epipe_and_empty_inputs() {
        // 1. Exact byte pass-through with BOM when unrendered, uncolored, no line numbers.
        let mut raw_bom_text = UTF8_BOM.to_vec();
        raw_bom_text.extend_from_slice(b"value\n");

        let loaded_plain =
            load_view_input_from_reader(io::Cursor::new(raw_bom_text.clone()), None, None, false, true)
                .unwrap();
        let mut out_plain = Vec::new();
        run_loaded_view(
            ViewOptions {
                color: ColorWhen::Never,
                plain: true,
                ..ViewOptions::default()
            },
            SourceSelection::default(),
            loaded_plain,
            false,
            &mut out_plain,
            |_, _, _, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(out_plain, raw_bom_text);

        // 2. BOM preserved ahead of formatted line-numbered output.
        let loaded_numbered =
            load_view_input_from_reader(io::Cursor::new(raw_bom_text), None, None, false, true)
                .unwrap();
        let mut out_numbered = Vec::new();
        run_loaded_view(
            ViewOptions {
                color: ColorWhen::Never,
                plain: true,
                line_numbers: true,
                ..ViewOptions::default()
            },
            SourceSelection::default(),
            loaded_numbered,
            false,
            &mut out_numbered,
            |_, _, _, _| unreachable!(),
        )
        .unwrap();
        let mut expected_numbered = UTF8_BOM.to_vec();
        expected_numbered.extend_from_slice(b"  1 value\n  2 ");
        assert_eq!(out_numbered, expected_numbered);

        // 3. Large binary stream rendered in chunks without omission notice.
        let mut large_bin = vec![0x41u8; MAX_BINARY_VIEW_BYTES + 16];
        large_bin[0] = 0xff;
        let loaded_bin =
            load_view_input_from_reader(io::Cursor::new(large_bin), None, None, false, true)
                .unwrap();
        assert!(matches!(loaded_bin, LoadedViewInput::RenderedStream(_)));
        let mut out_bin = Vec::new();
        run_loaded_view(
            ViewOptions {
                color: ColorWhen::Never,
                plain: true,
                ..ViewOptions::default()
            },
            SourceSelection::default(),
            loaded_bin,
            false,
            &mut out_bin,
            |_, _, _, _| unreachable!(),
        )
        .unwrap();
        let bin_str = String::from_utf8(out_bin).unwrap();
        let bin_lines: Vec<&str> = bin_str.split('\n').collect();
        assert_eq!(bin_lines.len(), MAX_BINARY_VIEW_BYTES / 16 + 2);
        assert!(bin_lines[0].starts_with("00000000  ff 41"));
        assert_eq!(*bin_lines.last().unwrap(), "00040010");
        assert!(!bin_str.contains("omitted"));

        // 4. Downstream EPIPE exits cleanly with Ok(()).
        let many_lines: String = (0..3000)
            .map(|i| format!("export const item_{i} = {i};\n"))
            .collect();
        let loaded_many = load_view_input_from_reader(
            io::Cursor::new(many_lines.into_bytes()),
            Some("many.ts"),
            None,
            false,
            true,
        )
        .unwrap();
        let mut pipe_writer = BrokenPipeWriter {
            fail_after: 128,
            written: Vec::new(),
        };
        run_loaded_view(
            ViewOptions {
                color: ColorWhen::Always,
                plain: true,
                filename: Some("many.ts".to_owned()),
                ..ViewOptions::default()
            },
            SourceSelection {
                language: None,
                file_name: Some("many.ts".to_owned()),
            },
            loaded_many,
            false,
            &mut pipe_writer,
            |_, _, _, _| unreachable!(),
        )
        .expect("EPIPE must return Ok(())");

        // 5. Empty pipe vs empty file error messages.
        let empty_pipe =
            load_view_input_from_reader(io::Cursor::new(b"  \n\t\n".to_vec()), None, None, false, true)
                .unwrap();
        let pipe_err = run_loaded_view(
            ViewOptions {
                plain: true,
                ..ViewOptions::default()
            },
            SourceSelection::default(),
            empty_pipe,
            false,
            &mut Vec::new(),
            |_, _, _, _| unreachable!(),
        )
        .unwrap_err();
        assert!(pipe_err.message.starts_with("hixide: no input. Pipe a diff or source file in"));

        let empty_file = load_view_input_from_reader(
            io::Cursor::new(b"   \n".to_vec()),
            Some("empty.ts"),
            None,
            false,
            true,
        )
        .unwrap();
        let file_err = run_loaded_view(
            ViewOptions {
                plain: true,
                file: Some("empty.ts".to_owned()),
                ..ViewOptions::default()
            },
            SourceSelection::default(),
            empty_file,
            false,
            &mut Vec::new(),
            |_, _, _, _| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(file_err.message, "hixide: \"empty.ts\" is empty.");
    }

    #[test]
    fn build_prepared_view_defers_large_workspace_files_and_releases_on_parses_ended() {
        let big_file = "src/diffedit.rs";
        let full_text = fs::read_to_string(big_file).expect("read src/diffedit.rs");
        assert!(full_text.chars().count() > crate::diffdoc::IN_PLACE_PARSE_BUDGET);
        let first_line = full_text.lines().next().unwrap_or("");
        let diff = format!(
            "diff --git a/{big_file} b/{big_file}\n--- a/{big_file}\n+++ b/{big_file}\n@@ -1 +1 @@\n-// old\n+{first_line}\n"
        );

        let mut deferred =
            build_prepared_view(&diff, None, None, SourceSelection::default(), true).unwrap();
        let highlighter = deferred
            .section_highlighter
            .as_ref()
            .expect("expected deferred section highlighter");
        assert_eq!(highlighter.pending_file_count(), 1);

        // Rendering before background completion keeps off-budget and large-file sections deferred
        // instead of synchronously parsing them on the startup path, and renders/preserves them
        // once background highlighting completes and `parses_ended` settles `PendingParses`.
        let pad_count = (crate::diffdoc::IN_PLACE_PARSE_BUDGET / 1024) + 4;
        let pad_hunk: String = format!("+{}\n", "p".repeat(1023)).repeat(pad_count);
        let md_diff = format!(
            concat!(
                "diff --git a/README.md b/README.md\n",
                "--- a/README.md\n",
                "+++ b/README.md\n",
                "@@ -1 +1 @@\n",
                "-old\n",
                "+**bold**\n",
                "diff --git a/pad.txt b/pad.txt\n",
                "new file mode 100644\n",
                "--- /dev/null\n",
                "+++ b/pad.txt\n",
                "@@ -0,0 +1,{pad_count} @@\n",
                "{pad_hunk}",
                "diff --git a/LATE.md b/LATE.md\n",
                "new file mode 100644\n",
                "--- /dev/null\n",
                "+++ b/LATE.md\n",
                "@@ -0,0 +1 @@\n",
                "+**late**\n",
                "{diff}",
            ),
            pad_count = pad_count,
            pad_hunk = pad_hunk,
            diff = diff,
        );
        let deferred_md =
            build_prepared_view(&md_diff, None, None, SourceSelection::default(), true).unwrap();
        let full_sync = build_view(&md_diff, None, None, SourceSelection::default()).unwrap();
        let sync_rendered = full_sync
            .edit_source
            .render(&full_sync.doc)
            .unwrap()
            .expect("sync rendered diff document");
        let initial_rendered = deferred_md
            .edit_source
            .render(&deferred_md.doc)
            .unwrap()
            .expect("rendered diff document");
        assert_eq!(initial_rendered.lines[5].text, "+bold");
        let late_md_idx = initial_rendered
            .lines
            .iter()
            .position(|l| l.text == "+**late**")
            .expect("off-budget LATE.md stays unrendered before settle");
        let last_idx = initial_rendered.lines.len() - 2;
        assert_eq!(
            initial_rendered.lines[last_idx].spans,
            deferred_md.doc.lines[last_idx].spans,
            "off-budget code section stays deferred while PendingParses is unsettled"
        );
        assert!(
            initial_rendered.structure[3].children[0].children.is_empty(),
            "off-budget code section AST children stay deferred before settle"
        );
        (deferred_md.parses_ended)();
        let settled_rendered = deferred_md
            .edit_source
            .render(&deferred_md.doc)
            .unwrap()
            .expect("settled rendered diff document");
        assert_eq!(settled_rendered.lines[late_md_idx].text, "+late");
        assert_ne!(
            initial_rendered.lines[last_idx].spans,
            settled_rendered.lines[last_idx].spans,
            "large workspace file highlights once parses_ended settles PendingParses"
        );
        assert_eq!(settled_rendered, sync_rendered);

        let completed = highlighter.highlight_section(0, None);
        let colored_rebuilt = deferred.edit_source.parse(&diff, None);
        assert_ne!(deferred.doc.lines, colored_rebuilt.lines);
        crate::diffdoc::apply_completed_sections(&mut deferred.doc, vec![completed]);
        assert_eq!(deferred.doc.lines, colored_rebuilt.lines);
        (deferred.parses_ended)();
        let after_release = deferred.edit_source.parse(&diff, None);
        assert_eq!(colored_rebuilt.lines, after_release.lines);
    }

    #[test]
    fn looks_like_commit_output_recognizes_commit_email_and_oneline_headers_and_rejects_prose() {
        let crlf_empty_commit =
            "\r\n  \r\ncommit a1b2c3d4e5f6\r\nAuthor: Alice <alice@example.com>\r\nDate: Mon\r\n\r\n    Empty commit\r\n";
        assert!(looks_like_commit_output(crlf_empty_commit));

        let format_patch = "From a1b2c3d4 Mon Sep 17 00:00:00 2001\nFrom: Alice <alice@example.com>\nDate: Mon, 1 Jan 2026 00:00:00 +0000\nSubject: [PATCH] Add helper\n\n";
        assert!(looks_like_commit_output(format_patch));

        let oneline_with_diff = "a1b2c3d4 Add helper\ndiff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
        assert!(looks_like_commit_output(oneline_with_diff));
        let crlf_oneline_with_leading_blanks =
            "\r\n  \r\na1b2c3d4 Add helper\r\ndiff --git a/src/lib.rs b/src/lib.rs\r\n";
        assert!(looks_like_commit_output(crlf_oneline_with_leading_blanks));

        // Negative cases: hex-prefixed prose without a diff section, non-hex commit prefix,
        // unseparated commit header paragraph, and email header missing Subject.
        assert!(!looks_like_commit_output("a1b2c3d4 Add helper"));
        assert!(!looks_like_commit_output(
            "a1b2c3d4 Add helper\nplain notes without diff section\n"
        ));
        assert!(!looks_like_commit_output(
            "commit draft notes\nAuthor: Alice <alice@example.com>\n\n"
        ));
        assert!(!looks_like_commit_output(
            "commit a1b2c3d4e5f6\nAuthor: Alice <alice@example.com>\nDate: Mon"
        ));
        assert!(!looks_like_commit_output(
            "From a1b2c3d4 Mon Sep 17 00:00:00 2001\nFrom: Alice <alice@example.com>\nDate: Mon\n\n"
        ));
        assert!(!looks_like_commit_output("   \r\n\t\n"));
    }
}

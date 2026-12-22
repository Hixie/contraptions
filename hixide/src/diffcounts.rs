use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use ring::digest::{Algorithm, Context as DigestContext, SHA1_FOR_LEGACY_USE_ONLY, SHA256};

use crate::diff::{
    DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffModel, parse_diff, side_start, strip_first_char,
};
use crate::diffdoc::{DiffFileLanguages, DiffWorkspace, diff_languages};
use crate::languages::Language;
use crate::lines::{LineSlice, compute_line_starts};
use crate::model::{Line, TokenClass};

/// Line-count policy used in the diff jump list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiffCountMode {
    #[default]
    Normal,
    Whitespace,
    Comments,
}

/// Policies in the order the jump-list shortcut cycles through them.
pub const DIFF_COUNT_MODES: [DiffCountMode; 3] = [
    DiffCountMode::Normal,
    DiffCountMode::Whitespace,
    DiffCountMode::Comments,
];

impl DiffCountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Whitespace => "whitespace",
            Self::Comments => "comments",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Normal => Self::Whitespace,
            Self::Whitespace => Self::Comments,
            Self::Comments => Self::Normal,
        }
    }
}

/// Short human-readable summary label for `mode`.
pub fn diff_count_mode_label(mode: DiffCountMode) -> &'static str {
    match mode {
        DiffCountMode::Normal => "normal",
        DiffCountMode::Whitespace => "ignore whitespace-only changes",
        DiffCountMode::Comments => "ignore comments and whitespace",
    }
}

/// Added and removed line counts for one file or an entire diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffLineCounts {
    pub adds: usize,
    pub dels: usize,
}

/// Aggregate and per-file added/removed line counts in document order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffCounts {
    pub totals: DiffLineCounts,
    pub files: Vec<DiffLineCounts>,
}

/// Complete-side syntax context for one diff file.
#[derive(Clone)]
pub struct DiffCountFileContext {
    pub languages: DiffFileLanguages,
    pub old_lines: Option<Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>>,
    pub new_lines: Option<Arc<dyn Fn() -> Option<Vec<Line>> + Send + Sync>>,
}

impl DiffCountFileContext {
    pub fn new(languages: DiffFileLanguages) -> Self {
        Self {
            languages,
            old_lines: None,
            new_lines: None,
        }
    }

    pub fn with_old_lines(
        mut self,
        f: impl Fn() -> Option<Vec<Line>> + Send + Sync + 'static,
    ) -> Self {
        self.old_lines = Some(Arc::new(f));
        self
    }

    pub fn with_new_lines(
        mut self,
        f: impl Fn() -> Option<Vec<Line>> + Send + Sync + 'static,
    ) -> Self {
        self.new_lines = Some(Arc::new(f));
        self
    }

    pub fn old_lines(&self) -> Option<Vec<Line>> {
        self.old_lines.as_ref().and_then(|f| f())
    }

    pub fn new_lines(&self) -> Option<Vec<Line>> {
        self.new_lines.as_ref().and_then(|f| f())
    }
}

struct EmptyWorkspace;

impl DiffWorkspace for EmptyWorkspace {
    fn resolve(&self, _path: &str) -> Option<String> {
        None
    }

    fn read(&self, _abs_path: &str) -> Option<String> {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeSide {
    Add,
    Del,
}

#[derive(Clone)]
struct ChangedLine {
    file: usize,
    kind: ChangeSide,
    text: String,
    fallback_text: Option<String>,
    line: Line,
}

fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

fn without_whitespace(text: &str) -> String {
    text.chars().filter(|&c| !is_js_whitespace(c)).collect()
}

/// Sum per-file [`DiffLineCounts`] into a single total.
pub fn sum_diff_line_counts(counts: &[DiffLineCounts]) -> DiffLineCounts {
    let mut adds = 0usize;
    let mut dels = 0usize;
    for c in counts {
        adds += c.adds;
        dels += c.dels;
    }
    DiffLineCounts { adds, dels }
}

/// Order counts by net growth (`adds - dels`), largest growth first, breaking ties by
/// total changed lines (`adds + dels`), largest first.
pub fn compare_net_change(a: DiffLineCounts, b: DiffLineCounts) -> Ordering {
    let a_net = (a.adds as isize) - (a.dels as isize);
    let b_net = (b.adds as isize) - (b.dels as isize);
    b_net
        .cmp(&a_net)
        .then_with(|| (b.adds + b.dels).cmp(&(a.adds + a.dels)))
}

fn decrement(counts: &mut DiffLineCounts, kind: ChangeSide) {
    match kind {
        ChangeSide::Add => counts.adds = counts.adds.saturating_sub(1),
        ChangeSide::Del => counts.dels = counts.dels.saturating_sub(1),
    }
}

fn discount_pairs(
    lines: &[ChangedLine],
    counts: &mut [DiffLineCounts],
    key_of: impl Fn(&ChangedLine) -> String,
) {
    let mut deletions: HashMap<String, VecDeque<usize>> = HashMap::new();
    for line in lines {
        if line.kind == ChangeSide::Del {
            deletions
                .entry(key_of(line))
                .or_default()
                .push_back(line.file);
        }
    }
    for addition in lines {
        if addition.kind != ChangeSide::Add {
            continue;
        }
        let key = key_of(addition);
        if let Some(bucket) = deletions.get_mut(&key)
            && let Some(del_file) = bucket.pop_front()
        {
            decrement(&mut counts[del_file], ChangeSide::Del);
            decrement(&mut counts[addition.file], ChangeSide::Add);
        }
    }
}

fn without_comments(line: &ChangedLine) -> String {
    if let Some(ref fb) = line.fallback_text {
        return fb.clone();
    }
    if !line.line.spans.is_empty() {
        let joined: String = line.line.spans.iter().map(|s| s.text.as_str()).collect();
        if joined == line.line.text {
            let mut first = true;
            let mut out = String::new();
            for span in &line.line.spans {
                let part = if first {
                    first = false;
                    strip_first_char(&span.text)
                } else {
                    span.text.as_str()
                };
                if !span.cls.is_comment() {
                    out.push_str(part);
                }
            }
            return out;
        }
    }
    line.text.clone()
}

/// Compute added and removed line counts for `text` under `mode`.
pub fn diff_counts(
    text: &str,
    lines: &[Line],
    mode: DiffCountMode,
    contexts: Option<&[DiffCountFileContext]>,
) -> DiffCounts {
    let Some(model) = parse_diff(text) else {
        return DiffCounts::default();
    };
    diff_counts_with_model(text, &model, lines, mode, contexts)
}

/// Compute added and removed line counts for `text` and pre-parsed `model` under `mode`.
pub fn diff_counts_with_model(
    text: &str,
    model: &DiffModel,
    lines: &[Line],
    mode: DiffCountMode,
    contexts: Option<&[DiffCountFileContext]>,
) -> DiffCounts {
    let mut counts: Vec<DiffLineCounts> = model
        .files
        .iter()
        .map(|file| {
            let mut adds = 0usize;
            let mut dels = 0usize;
            for hunk in &file.hunks {
                if let Some(slice) = model.lines.get((hunk.header_line + 1)..=hunk.end_line) {
                    for entry in slice {
                        match entry.kind {
                            DiffLineKind::Add => adds += 1,
                            DiffLineKind::Del => dels += 1,
                            _ => {}
                        }
                    }
                }
            }
            DiffLineCounts { adds, dels }
        })
        .collect();

    match mode {
        DiffCountMode::Normal => {}
        DiffCountMode::Whitespace => {
            let line_starts = compute_line_starts(text);
            let raw_lines = LineSlice::new(text, &line_starts);
            let mut deletions: HashMap<String, usize> = HashMap::new();
            for (file_index, file) in model.files.iter().enumerate() {
                let file_counts = &mut counts[file_index];
                if file_counts.adds > 0 && file_counts.dels > 0 {
                    deletions.clear();
                    for hunk in &file.hunks {
                        for i in (hunk.header_line + 1)..=hunk.end_line {
                            if model.lines.get(i).map(|l| l.kind) == Some(DiffLineKind::Del) {
                                let key = without_whitespace(strip_first_char(raw_lines.line(i)));
                                *deletions.entry(key).or_insert(0) += 1;
                            }
                        }
                    }
                    for hunk in &file.hunks {
                        for i in (hunk.header_line + 1)..=hunk.end_line {
                            if model.lines.get(i).map(|l| l.kind) == Some(DiffLineKind::Add) {
                                let key = without_whitespace(strip_first_char(raw_lines.line(i)));
                                if let Some(rem) = deletions.get_mut(&key)
                                    && *rem > 0
                                {
                                    *rem -= 1;
                                    file_counts.adds -= 1;
                                    file_counts.dels -= 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        DiffCountMode::Comments => {
            let line_starts = compute_line_starts(text);
            let raw_lines = LineSlice::new(text, &line_starts);
            let mut changed: Vec<ChangedLine> = Vec::new();
            let mut decided: Option<Vec<DiffFileLanguages>> = None;

            for (file_index, file) in model.files.iter().enumerate() {
                let context = contexts.and_then(|c| c.get(file_index));
                let langs = match context {
                    Some(ctx) => &ctx.languages,
                    None => {
                        let list = decided
                            .get_or_insert_with(|| diff_languages(text, model, &EmptyWorkspace));
                        &list[file_index]
                    }
                };
                let fallback = fallback_comment_lines(
                    raw_lines,
                    &model.lines,
                    lines,
                    file,
                    langs,
                    context,
                );

                for hunk in &file.hunks {
                    for i in (hunk.header_line + 1)..=hunk.end_line {
                        let kind = match model.lines.get(i).map(|l| l.kind) {
                            Some(DiffLineKind::Add) => ChangeSide::Add,
                            Some(DiffLineKind::Del) => ChangeSide::Del,
                            _ => continue,
                        };
                        let raw_line = raw_lines.line(i);
                        changed.push(ChangedLine {
                            file: file_index,
                            kind,
                            text: strip_first_char(raw_line).to_owned(),
                            fallback_text: fallback.get(&i).cloned(),
                            line: lines
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| Line::with_spans(raw_line, Vec::new())),
                        });
                    }
                }
            }

            let mut remaining = Vec::new();
            for line in changed {
                let normalized = without_whitespace(&without_comments(&line));
                if normalized.is_empty() {
                    decrement(&mut counts[line.file], line.kind);
                } else {
                    remaining.push(line);
                }
            }
            discount_pairs(&remaining, &mut counts, |line| {
                without_whitespace(&without_comments(line))
            });
        }
    }

    DiffCounts {
        totals: sum_diff_line_counts(&counts),
        files: counts,
    }
}

/// Determine for each file in `text` whether its changes modify only comments,
/// verified against both complete Git blob sides in `contexts`.
pub fn comment_only_files(text: &str, contexts: &[DiffCountFileContext]) -> Vec<bool> {
    let Some(model) = parse_diff(text) else {
        return Vec::new();
    };
    comment_only_files_with_model(text, &model, contexts)
}

/// Determine for each file in pre-parsed `model` whether its changes modify only comments,
/// verified against both complete Git blob sides in `contexts`.
pub fn comment_only_files_with_model(
    text: &str,
    model: &DiffModel,
    contexts: &[DiffCountFileContext],
) -> Vec<bool> {
    let mut line_starts: Option<Vec<usize>> = None;
    model
        .files
        .iter()
        .enumerate()
        .map(|(file_index, file)| {
            let (Some(first_hunk), Some(context)) = (file.hunks.first(), contexts.get(file_index))
            else {
                return false;
            };
            let (Some(old_object), Some(new_object)) =
                (file.old_object.as_deref(), file.new_object.as_deref())
            else {
                return false;
            };
            if file.old_path != file.new_path {
                return false;
            }
            let starts = line_starts.get_or_insert_with(|| compute_line_starts(text));
            let raw_lines = LineSlice::new(text, starts);
            if !(file.header_line..first_hunk.header_line).all(|idx| {
                let line = raw_lines.line(idx);
                line.starts_with("diff ")
                    || line.starts_with("index ")
                    || line.starts_with("--- ")
                    || line.starts_with("+++ ")
            }) {
                return false;
            }
            let Some(old_lines) = context.old_lines() else {
                return false;
            };
            let Some(new_lines) = context.new_lines() else {
                return false;
            };
            let Some(old_mark) = byte_order_mark(&old_lines, old_object) else {
                return false;
            };
            if Some(old_mark) != byte_order_mark(&new_lines, new_object) {
                return false;
            }
            let Some(old_code) = side_code(&old_lines, context.languages.old_language.as_ref())
            else {
                return false;
            };
            Some(old_code) == side_code(&new_lines, context.languages.new_language.as_ref())
        })
        .collect()
}

fn hex_starts_with(bytes: &[u8], prefix: &str) -> bool {
    if prefix.len() > bytes.len() * 2 {
        return false;
    }
    let mut hex = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex.starts_with(prefix)
}

fn matches_git_blob(alg: &'static Algorithm, mark: &str, text: &str, object: &str) -> bool {
    let len = mark.len() + text.len();
    let header = format!("blob {len}\0");
    let mut ctx = DigestContext::new(alg);
    ctx.update(header.as_bytes());
    ctx.update(mark.as_bytes());
    ctx.update(text.as_bytes());
    let digest = ctx.finish();
    hex_starts_with(digest.as_ref(), object)
}

fn byte_order_mark(lines: &[Line], object: &str) -> Option<&'static str> {
    let text: String = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ["", "\u{FEFF}"].into_iter().find(|&mark| {
        matches_git_blob(&SHA1_FOR_LEGACY_USE_ONLY, mark, &text, object)
            || matches_git_blob(&SHA256, mark, &text, object)
    })
}

fn has_unescaped_backtick(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'`' {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

fn ends_with_backslash(text: &str) -> bool {
    text.strip_suffix('\r').unwrap_or(text).ends_with('\\')
}

fn indentation(text: &str) -> usize {
    text.chars().take_while(|&c| is_js_whitespace(c)).count()
}

const COMMENT_CODE: char = '\0';

fn side_code(lines: &[Line], language: &dyn Language) -> Option<String> {
    let mut code: Vec<String> = Vec::new();
    let mut header = String::new();
    let mut documented = false;

    fn push_code(
        code: &mut Vec<String>,
        header: &mut String,
        documented: &mut bool,
        text: String,
    ) {
        if !text.trim_matches(is_js_whitespace).is_empty() {
            if *documented
                && indentation(&text) <= indentation(header)
                && header
                    .replace(COMMENT_CODE, "")
                    .trim_end_matches(is_js_whitespace)
                    .ends_with(':')
            {
                code.push(COMMENT_CODE.to_string());
            }
            *header = text.clone();
            *documented = false;
        }
        code.push(text);
    }

    let mut verbatim = lines.first().is_some_and(|l| l.text.starts_with("#!"));
    let is_shell = language.id() == "shell";

    for line in lines {
        if line.text.contains(COMMENT_CODE) {
            return None;
        }
        let span_joined: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        if span_joined != line.text {
            return None;
        }
        if verbatim {
            let next_v = ends_with_backslash(&line.text);
            push_code(&mut code, &mut header, &mut documented, line.text.clone());
            verbatim = next_v;
            continue;
        }

        let is_comment_span: Vec<bool> = line
            .spans
            .iter()
            .map(|span| {
                span.cls.is_comment()
                    && !(language.doc_comments_are_code() && span.cls == TokenClass::DocComment)
            })
            .collect();

        // A shell comment inside a backtick command substitution terminates at the first
        // unescaped backtick, so any comment span still holding an unescaped backtick
        // cannot be trusted to leave trailing commands untouched.
        if is_shell
            && line
                .spans
                .iter()
                .enumerate()
                .any(|(idx, span)| is_comment_span[idx] && has_unescaped_backtick(&span.text))
        {
            return None;
        }

        let has_comments = is_comment_span.iter().any(|&c| c);
        if language.comment_lines_are_inert()
            && !line.comment_is_code
            && has_comments
            && line
                .spans
                .iter()
                .enumerate()
                .all(|(idx, span)| is_comment_span[idx] || span.cls == TokenClass::Whitespace)
        {
            if language.doc_comments_are_statements()
                && line.spans.iter().any(|s| s.cls == TokenClass::DocComment)
            {
                documented = true;
            }
            continue;
        }

        let mut text = String::new();
        for (idx, span) in line.spans.iter().enumerate() {
            if is_comment_span[idx] {
                text.push(COMMENT_CODE);
                let trimmed_len = span.text.trim_end_matches(is_js_whitespace).len();
                text.push_str(&span.text[trimmed_len..]);
            } else {
                text.push_str(&span.text);
            }
        }
        let next_v = ends_with_backslash(&text);
        push_code(&mut code, &mut header, &mut documented, text);
        verbatim = next_v;
    }

    push_code(
        &mut code,
        &mut header,
        &mut documented,
        COMMENT_CODE.to_string(),
    );
    Some(code.join("\n"))
}

//
// Multiline fallback comment scanner across diff hunks
//

struct CommentSyntax {
    lines: Vec<&'static str>,
    blocks: Vec<(&'static str, &'static str)>,
    nested_blocks: bool,
    skip_highlighted_code: bool,
    heredocs: bool,
    rust_literals: bool,
}

#[derive(Clone)]
struct RustLiteral {
    open_len: usize,
    close: String,
    escapes: bool,
}

#[derive(Clone)]
struct HeredocState {
    end: String,
    strip_tabs: bool,
}

#[derive(Clone)]
struct BlockState {
    open: &'static str,
    close: &'static str,
    depth: usize,
    nested: bool,
}

#[derive(Default)]
struct CommentState {
    block: Option<BlockState>,
    literal: Option<RustLiteral>,
    heredocs: VecDeque<HeredocState>,
    in_step: bool,
}

fn fallback_comment_lines(
    raw_lines: LineSlice<'_>,
    diff_lines: &[DiffLine],
    rendered_lines: &[Line],
    file: &DiffFile,
    langs: &DiffFileLanguages,
    context: Option<&DiffCountFileContext>,
) -> HashMap<usize, String> {
    let old_syntax = fallback_syntax_for(file.old_path.as_deref(), langs.old_language.as_ref());
    let new_syntax = fallback_syntax_for(file.new_path.as_deref(), langs.new_language.as_ref());
    if old_syntax.is_none() && new_syntax.is_none() {
        return HashMap::new();
    }

    let mut result = HashMap::new();
    let old_lines = old_syntax
        .as_ref()
        .and_then(|_| context.and_then(DiffCountFileContext::old_lines));
    let new_lines = new_syntax
        .as_ref()
        .and_then(|_| context.and_then(DiffCountFileContext::new_lines));

    let mut old_state = CommentState {
        in_step: old_lines.is_some() || file.hunks.first().is_some_and(|h| h.old_start == 1),
        ..CommentState::default()
    };
    let mut new_state = CommentState {
        in_step: new_lines.is_some() || file.hunks.first().is_some_and(|h| h.new_start == 1),
        ..CommentState::default()
    };

    let mut old_next_line = 0usize;
    let mut new_next_line = 0usize;

    for (hunk_index, hunk) in file.hunks.iter().enumerate() {
        let old_start = side_start(hunk.old_start, hunk.old_count);
        let new_start = side_start(hunk.new_start, hunk.new_count);

        if let (Some(syn), Some(complete)) = (old_syntax.as_ref(), old_lines.as_deref()) {
            scan_complete_lines(complete, old_next_line, old_start, syn, &mut old_state);
        } else if hunk_index > 0 {
            reconcile_state_after_gap(
                raw_lines,
                diff_lines,
                &file.hunks[hunk_index - 1],
                &file.hunks[hunk_index..],
                &mut old_state,
                old_syntax.as_ref(),
                true,
            );
        }

        if let (Some(syn), Some(complete)) = (new_syntax.as_ref(), new_lines.as_deref()) {
            scan_complete_lines(complete, new_next_line, new_start, syn, &mut new_state);
        } else if hunk_index > 0 {
            reconcile_state_after_gap(
                raw_lines,
                diff_lines,
                &file.hunks[hunk_index - 1],
                &file.hunks[hunk_index..],
                &mut new_state,
                new_syntax.as_ref(),
                false,
            );
        }

        for i in (hunk.header_line + 1)..=hunk.end_line {
            let kind = diff_lines.get(i).map(|l| l.kind);
            let text = strip_first_char(raw_lines.line(i));
            let rendered = rendered_lines.get(i);
            match kind {
                Some(DiffLineKind::Ctx) => {
                    if let Some(ref syn) = old_syntax
                        && should_scan_fallback(syn, rendered, &old_state, true)
                    {
                        let _ = strip_common_comments(text, syn, &mut old_state);
                    }
                    if let Some(ref syn) = new_syntax
                        && should_scan_fallback(syn, rendered, &new_state, true)
                    {
                        let _ = strip_common_comments(text, syn, &mut new_state);
                    }
                }
                Some(DiffLineKind::Del) => {
                    if let Some(ref syn) = old_syntax
                        && should_scan_fallback(syn, rendered, &old_state, true)
                    {
                        result.insert(i, strip_common_comments(text, syn, &mut old_state));
                    }
                }
                Some(DiffLineKind::Add) => {
                    if let Some(ref syn) = new_syntax
                        && should_scan_fallback(syn, rendered, &new_state, true)
                    {
                        result.insert(i, strip_common_comments(text, syn, &mut new_state));
                    }
                }
                _ => {}
            }
        }

        old_next_line = old_start + hunk.old_count;
        new_next_line = new_start + hunk.new_count;
    }

    result
}

fn scan_complete_lines(
    lines: &[Line],
    start: usize,
    end: usize,
    syntax: &CommentSyntax,
    state: &mut CommentState,
) {
    let limit = end.min(lines.len());
    for line in lines.iter().take(limit).skip(start) {
        if should_scan_fallback(syntax, Some(line), state, false) {
            let _ = strip_common_comments(&line.text, syntax, state);
        }
    }
}

fn reconcile_state_after_gap(
    raw_lines: LineSlice<'_>,
    diff_lines: &[DiffLine],
    previous: &DiffHunk,
    remaining: &[DiffHunk],
    state: &mut CommentState,
    syntax: Option<&CommentSyntax>,
    is_old_side: bool,
) {
    let current = &remaining[0];
    let previous_end = if is_old_side {
        previous.old_start + previous.old_count
    } else {
        previous.new_start + previous.new_count
    };
    let current_start = if is_old_side {
        current.old_start
    } else {
        current.new_start
    };
    if previous_end == current_start {
        return;
    }
    state.in_step = false;
    if state.literal.as_ref().is_some_and(|l| l.escapes) {
        state.literal = None;
    }

    let mut texts: Vec<&str> = Vec::new();
    for hunk in remaining {
        for i in (hunk.header_line + 1)..=hunk.end_line {
            let kind = diff_lines.get(i).map(|l| l.kind);
            let include = kind == Some(DiffLineKind::Ctx)
                || (is_old_side && kind == Some(DiffLineKind::Del))
                || (!is_old_side && kind == Some(DiffLineKind::Add));
            if include {
                texts.push(strip_first_char(raw_lines.line(i)));
            }
        }
    }

    if let Some(ref blk) = state.block
        && !texts.iter().any(|t| has_visible_close(t, blk.close, syntax))
    {
        state.block = None;
    }
    if let Some(ref lit) = state.literal
        && !texts
            .iter()
            .any(|t| has_visible_close(t, &lit.close, syntax))
    {
        state.literal = None;
    }
    if !state.heredocs.is_empty() {
        let first_visible = state
            .heredocs
            .iter()
            .position(|hd| texts.iter().any(|t| is_heredoc_end(t, hd)));
        match first_visible {
            None => state.heredocs.clear(),
            Some(pos) => {
                for _ in 0..pos {
                    state.heredocs.pop_front();
                }
            }
        }
    }
}

fn has_visible_close(text: &str, token: &str, syntax: Option<&CommentSyntax>) -> bool {
    let mut quote: Option<char> = None;
    let mut token_inside_current_quote = false;
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid utf8 boundary");
        if let Some(q) = quote {
            if text[i..].starts_with(token) {
                token_inside_current_quote = true;
            }
            if ch == '\\' {
                let after_bs = i + 1;
                if after_bs <= text.len() && text[after_bs..].starts_with(token) {
                    token_inside_current_quote = true;
                }
                let next_len = text
                    .get(after_bs..)
                    .and_then(|s| s.chars().next())
                    .map_or(0, char::len_utf8);
                i = after_bs + next_len;
            } else {
                if ch == q {
                    quote = None;
                    token_inside_current_quote = false;
                }
                i += ch.len_utf8();
            }
        } else {
            if syntax
                .is_some_and(|s| s.lines.iter().any(|marker| starts_line_comment(text, i, marker)))
            {
                return false;
            }
            if text[i..].starts_with(token) {
                return true;
            }
            if matches!(ch, '"' | '\'' | '`') {
                quote = Some(ch);
                token_inside_current_quote = false;
            }
            i += ch.len_utf8();
        }
    }
    quote.is_some() && token_inside_current_quote
}

fn inside_arithmetic(text: &str, offset: usize) -> bool {
    let before = &text[..offset];
    before.split("((").count() > before.split("))").count()
}

fn is_heredoc_end(text: &str, heredoc: &HeredocState) -> bool {
    let candidate = if heredoc.strip_tabs {
        text.trim_start_matches('\t')
    } else {
        text
    };
    candidate == heredoc.end
}

fn should_scan_fallback(
    syntax: &CommentSyntax,
    line: Option<&Line>,
    state: &CommentState,
    has_diff_marker: bool,
) -> bool {
    let Some(line) = line else {
        return true;
    };
    if !syntax.skip_highlighted_code || state.block.is_some() {
        return true;
    }
    let source = if has_diff_marker {
        strip_first_char(&line.text)
    } else {
        line.text.as_str()
    };
    if source.starts_with("    ") || source.starts_with('\t') {
        return false;
    }
    let mut first = true;
    let mut found_code = false;
    for span in &line.spans {
        let part = if first && has_diff_marker {
            first = false;
            strip_first_char(&span.text)
        } else {
            first = false;
            span.text.as_str()
        };
        if without_whitespace(part).is_empty() {
            continue;
        }
        if !matches!(span.cls, TokenClass::String | TokenClass::Template) {
            return true;
        }
        found_code = true;
    }
    !found_code
}

fn fallback_syntax_for(path: Option<&str>, language: &dyn Language) -> Option<CommentSyntax> {
    if !matches!(
        language.id(),
        "plain-text" | "markdown" | "shell" | "rust"
    ) {
        return None;
    }
    let syntax = comment_syntax_for(path.unwrap_or(""), language);
    if !syntax.lines.is_empty() || !syntax.blocks.is_empty() {
        Some(syntax)
    } else {
        None
    }
}

fn parse_heredoc_opener(rest: &str) -> Option<HeredocState> {
    let after_angles = rest.strip_prefix("<<")?;
    let (strip_tabs, mut cur) = match after_angles.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, after_angles),
    };
    cur = cur.trim_start_matches(is_js_whitespace);
    if let Some(r) = cur.strip_prefix('\\') {
        cur = r;
    }
    let mut chars = cur.chars();
    let first = chars.next()?;
    let (quote, ident_str) = if first == '\'' || first == '"' {
        (Some(first), chars.as_str())
    } else {
        (None, cur)
    };
    let mut ident_chars = ident_str.chars();
    let head = ident_chars.next()?;
    if !(head.is_ascii_alphabetic() || head == '_') {
        return None;
    }
    let mut len = head.len_utf8();
    for ch in ident_chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            len += ch.len_utf8();
        } else {
            break;
        }
    }
    let end = &ident_str[..len];
    let tail = &ident_str[len..];
    if let Some(q) = quote
        && !tail.starts_with(q)
    {
        return None;
    }
    Some(HeredocState {
        end: end.to_owned(),
        strip_tabs,
    })
}

fn strip_common_comments(text: &str, syntax: &CommentSyntax, state: &mut CommentState) -> String {
    if let Some(active) = state.heredocs.front() {
        if is_heredoc_end(text, active) {
            state.heredocs.pop_front();
        }
        return text.to_owned();
    }

    let mut start = 0usize;
    let mut result = String::new();
    if let Some(ref lit) = state.literal {
        let Some(end) = literal_end(text, lit, 0) else {
            return text.to_owned();
        };
        result.push_str(&text[..end]);
        start = end;
        state.literal = None;
    }

    let mut quote: Option<char> = None;
    let mut heredocs: Vec<HeredocState> = Vec::new();
    let mut i = start;

    while i < text.len() {
        if let Some(ref mut blk) = state.block {
            if blk.nested && text[i..].starts_with(blk.open) {
                blk.depth += 1;
                i += blk.open.len();
            } else if text[i..].starts_with(blk.close) {
                blk.depth -= 1;
                let close_len = blk.close.len();
                if blk.depth == 0 {
                    state.block = None;
                }
                i += close_len;
            } else {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }

        let ch = text[i..].chars().next().expect("valid utf8 boundary");
        if syntax.rust_literals && quote.is_none() {
            if let Some(lit) = rust_literal_at(text, i) {
                let end = literal_end(text, &lit, i + lit.open_len);
                if end.is_some() || !lit.escapes || state.in_step {
                    match end {
                        None => {
                            result.push_str(&text[i..]);
                            state.literal = Some(lit);
                            break;
                        }
                        Some(end_idx) => {
                            result.push_str(&text[i..end_idx]);
                            i = end_idx;
                            continue;
                        }
                    }
                }
            }
            if ch == '\'' {
                result.push(ch);
                i += 1;
                continue;
            }
        }

        if let Some(q) = quote {
            result.push(ch);
            if ch == '\\' && i + 1 < text.len() {
                let next_ch = text[i + 1..].chars().next().expect("valid utf8");
                result.push(next_ch);
                i += 1 + next_ch.len_utf8();
            } else {
                if ch == q {
                    quote = None;
                }
                i += ch.len_utf8();
            }
            continue;
        }

        if matches!(ch, '"' | '\'' | '`') && closing_quote(text, i, ch).is_some() {
            quote = Some(ch);
            result.push(ch);
            i += 1;
            continue;
        }

        if syntax.heredocs
            && (i == 0 || text.as_bytes()[i - 1] != b'<')
            && !inside_arithmetic(text, i)
            && let Some(hd) = parse_heredoc_opener(&text[i..])
        {
            heredocs.push(hd);
        }

        if let Some(&(open, close)) = syntax
            .blocks
            .iter()
            .find(|&&(open, _)| text[i..].starts_with(open))
        {
            state.block = Some(BlockState {
                open,
                close,
                depth: 1,
                nested: syntax.nested_blocks,
            });
            i += open.len();
            continue;
        }

        if syntax
            .lines
            .iter()
            .any(|marker| starts_line_comment(text, i, marker))
        {
            break;
        }

        result.push(ch);
        i += ch.len_utf8();
    }

    for hd in heredocs {
        state.heredocs.push_back(hd);
    }
    result
}

fn rust_literal_at(text: &str, index: usize) -> Option<RustLiteral> {
    static RAW_RE: OnceLock<Regex> = OnceLock::new();
    static CHAR_RE: OnceLock<Regex> = OnceLock::new();
    let raw_re = RAW_RE.get_or_init(|| Regex::new(r#"^b?r(#*)""#).expect("rust raw string re"));
    let char_re = CHAR_RE.get_or_init(|| {
        Regex::new(r"^'(?:[^'\\\n]|\\(?:x[0-9A-Fa-f]{2}|u\{[0-9A-Fa-f]{1,6}\}|.))'")
            .expect("rust char literal re")
    });

    let rest = &text[index..];
    if let Some(caps) = raw_re.captures(rest) {
        return Some(RustLiteral {
            open_len: caps[0].len(),
            close: format!("\"{}", &caps[1]),
            escapes: false,
        });
    }
    if rest.starts_with('"') {
        return Some(RustLiteral {
            open_len: 1,
            close: "\"".to_owned(),
            escapes: true,
        });
    }
    char_re.find(rest).map(|m| RustLiteral {
        open_len: m.as_str().len(),
        close: String::new(),
        escapes: false,
    })
}

fn literal_end(text: &str, literal: &RustLiteral, from: usize) -> Option<usize> {
    let mut i = from;
    loop {
        if literal.escapes && i < text.len() && text.as_bytes()[i] == b'\\' {
            let next_len = text
                .get(i + 1..)
                .and_then(|s| s.chars().next())
                .map_or(1, char::len_utf8);
            i += 1 + next_len;
            if i > text.len() {
                return None;
            }
            continue;
        }
        if text[i..].starts_with(&literal.close) {
            return Some(i + literal.close.len());
        }
        if i >= text.len() {
            return None;
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
}

fn starts_line_comment(text: &str, index: usize, marker: &str) -> bool {
    if !text[index..].starts_with(marker) {
        return false;
    }
    if marker == "//" && index > 0 && text.as_bytes()[index - 1] == b':' {
        return false;
    }
    if marker == "#"
        && index > 0
        && !text[..index]
            .chars()
            .next_back()
            .is_some_and(is_js_whitespace)
    {
        return false;
    }
    true
}

fn closing_quote(text: &str, start: usize, quote: char) -> Option<usize> {
    let mut i = start + quote.len_utf8();
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid utf8 boundary");
        if ch == '\\' {
            let next_len = text
                .get(i + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            i += 1 + next_len;
        } else if ch == quote {
            return Some(i);
        } else {
            i += ch.len_utf8();
        }
    }
    None
}

fn comment_syntax_for(path: &str, language: &dyn Language) -> CommentSyntax {
    static C_FAMILY_RE: OnceLock<Regex> = OnceLock::new();
    static HTML_BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static MD_RE: OnceLock<Regex> = OnceLock::new();
    static HASH_EXT_RE: OnceLock<Regex> = OnceLock::new();
    static HASH_NAME_RE: OnceLock<Regex> = OnceLock::new();
    static SHELL_EXT_RE: OnceLock<Regex> = OnceLock::new();
    static HS_RE: OnceLock<Regex> = OnceLock::new();
    static LISP_RE: OnceLock<Regex> = OnceLock::new();

    let c_re = C_FAMILY_RE.get_or_init(|| {
        Regex::new(r"\.(?:c|cc|cpp|cxx|h|hh|hpp|hxx|m|mm|java|go|rs|swift|kt|kts|scala|groovy|cs|fs|fsx|dart|php|scss|sass|less|proto|sol|zig|vue|svelte)$")
            .expect("c family re")
    });
    let html_re = HTML_BLOCK_RE.get_or_init(|| {
        Regex::new(r"\.(?:html?|xml|svg|md|markdown|mdown|mkd|mdx|vue|svelte)$")
            .expect("html block re")
    });
    let md_re =
        MD_RE.get_or_init(|| Regex::new(r"\.(?:md|markdown|mdown|mkd|mdx)$").expect("md re"));
    let hash_ext_re = HASH_EXT_RE.get_or_init(|| {
        Regex::new(r"\.(?:py|pyi|pyw|ya?ml|sh|bash|zsh|fish|rb|pl|pm|r|ex|exs|php|tf|hcl|toml|ini|cfg|conf|properties)$")
            .expect("hash ext re")
    });
    let hash_name_re = HASH_NAME_RE.get_or_init(|| {
        Regex::new(r"(?:^|/)(?:dockerfile|makefile|gnumakefile)(?:\..*)?$").expect("hash name re")
    });
    let shell_ext_re =
        SHELL_EXT_RE.get_or_init(|| Regex::new(r"\.(?:sh|bash|zsh)$").expect("shell ext re"));
    let hs_re = HS_RE.get_or_init(|| Regex::new(r"\.(?:hs|lhs)$").expect("hs re"));
    let lisp_re = LISP_RE
        .get_or_init(|| Regex::new(r"\.(?:lisp|cl|clj|cljs|edn|scm|rkt|el)$").expect("lisp re"));

    let lower = path.to_ascii_lowercase();
    let shell = language.id() == "shell";
    let rust = language.id() == "rust";
    let mut lines: Vec<&'static str> = Vec::new();
    let mut blocks: Vec<(&'static str, &'static str)> = Vec::new();
    let mut nested_blocks = false;
    let mut skip_highlighted_code = false;
    let mut heredocs = false;

    let mut add_line = |marker: &'static str| {
        if !lines.contains(&marker) {
            lines.push(marker);
        }
    };

    if rust || c_re.is_match(&lower) {
        add_line("//");
        blocks.push(("/*", "*/"));
    }
    if html_re.is_match(&lower) {
        blocks.push(("<!--", "-->"));
    }
    if md_re.is_match(&lower) {
        skip_highlighted_code = true;
    }
    if hash_ext_re.is_match(&lower) || hash_name_re.is_match(&lower) || shell {
        add_line("#");
    }
    if shell || shell_ext_re.is_match(&lower) {
        heredocs = true;
    }
    if lower.ends_with(".sql") {
        add_line("--");
        blocks.push(("/*", "*/"));
    }
    if lower.ends_with(".lua") {
        add_line("--");
    }
    if hs_re.is_match(&lower) {
        add_line("--");
        blocks.push(("{-", "-}"));
        nested_blocks = true;
    }
    if rust {
        nested_blocks = true;
    }
    if lisp_re.is_match(&lower) {
        add_line(";");
    }

    CommentSyntax {
        lines,
        blocks,
        nested_blocks,
        skip_highlighted_code,
        heredocs,
        rust_literals: rust,
    }
}

//
// Test-path detection (shared with file folding)
//

pub use crate::fold::is_test_path;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commitmsg::git_blob_sha1;
    use crate::diffdoc::build_diff_document;
    use crate::diffremap::remap_structure;
    use crate::languages::classes::RecoloringHighlighter;
    use crate::languages::{Highlighter, HunkStructureContext, LanguageMetadata};
    use crate::model::{Document, Span, StructureNode};

    struct MockLang {
        id: &'static str,
        inert: bool,
        doc_is_code: bool,
        doc_is_stmt: bool,
    }

    static MOCK_META: LanguageMetadata = LanguageMetadata {
        extensions: &[],
        filenames: &[],
        filename_patterns: &[],
        aliases: &[],
        interpreters: &[],
        signatures: &[],
        shared_extensions: &[],
    };

    impl Language for MockLang {
        fn id(&self) -> &str {
            self.id
        }
        fn metadata(&self) -> &LanguageMetadata {
            &MOCK_META
        }
        fn comment_lines_are_inert(&self) -> bool {
            self.inert
        }
        fn doc_comments_are_code(&self) -> bool {
            self.doc_is_code
        }
        fn doc_comments_are_statements(&self) -> bool {
            self.doc_is_stmt
        }
        fn parse_document(
            &self,
            text: &str,
            _file_name: Option<&str>,
            _mid_file: bool,
        ) -> Document {
            Document::plain(text)
        }
        fn create_highlighter(
            &self,
            text: &str,
            _file_name: Option<&str>,
        ) -> Box<dyn Highlighter> {
            Box::new(RecoloringHighlighter::new(text, |s| {
                s.split('\n').map(Line::plain).collect()
            }))
        }
        fn hunk_structure(&self, ctx: HunkStructureContext<'_>) -> Vec<StructureNode> {
            remap_structure(ctx)
        }
    }

    fn simple_highlight_line(text: &str) -> Line {
        if let Some(stripped) = text.strip_prefix("///") {
            let _ = stripped;
            Line::single_span(text, TokenClass::DocComment)
        } else if let Some(idx) = text.find('#') {
            let mut spans = Vec::new();
            let before = &text[..idx];
            if !before.is_empty() {
                if before.trim().is_empty() {
                    spans.push(Span::simple(0, before, TokenClass::Whitespace));
                } else {
                    spans.push(Span::simple(0, before, TokenClass::Plain));
                }
            }
            spans.push(Span::simple(
                before.chars().count(),
                &text[idx..],
                TokenClass::Comment,
            ));
            Line::with_spans(text, spans)
        } else if let Some(idx) = text.find("\"\"\"") {
            let mut spans = Vec::new();
            let before = &text[..idx];
            if !before.is_empty() {
                spans.push(Span::simple(0, before, TokenClass::Whitespace));
            }
            spans.push(Span::simple(
                before.chars().count(),
                &text[idx..],
                TokenClass::DocComment,
            ));
            Line::with_spans(text, spans)
        } else {
            Line::plain(text)
        }
    }

    #[test]
    fn discounts_whitespace_pairs_multiline_comments_heredocs_and_rust_raw_strings() {
        let ws_diff = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1 +1 @@
-let value = 1; // old
+let   value = 1; // new
";
        let model = parse_diff(ws_diff).unwrap();
        let built = build_diff_document(ws_diff, &model, &EmptyWorkspace);

        assert_eq!(
            diff_counts(ws_diff, &built.doc.lines, DiffCountMode::Normal, None).totals,
            DiffLineCounts { adds: 1, dels: 1 }
        );
        // Comments differ ("// old" vs "// new"), so whitespace-only keeps 1/1 while comments mode discounts to 0/0.
        assert_eq!(
            diff_counts(ws_diff, &built.doc.lines, DiffCountMode::Whitespace, None).totals,
            DiffLineCounts { adds: 1, dels: 1 }
        );
        assert_eq!(
            diff_counts(ws_diff, &built.doc.lines, DiffCountMode::Comments, None).totals,
            DiffLineCounts { adds: 0, dels: 0 }
        );

        // Shell heredocs keep `#` lines inside the heredoc body as data rather than comments.
        let heredoc_diff = "\
diff --git a/run.sh b/run.sh
--- a/run.sh
+++ b/run.sh
@@ -1,4 +1,4 @@
 cat <<EOF
-# old data
+# new data
 EOF
-# old trailing comment
+# new trailing comment
";
        let hd_model = parse_diff(heredoc_diff).unwrap();
        let hd_built = build_diff_document(heredoc_diff, &hd_model, &EmptyWorkspace);
        assert_eq!(
            diff_counts(
                heredoc_diff,
                &hd_built.doc.lines,
                DiffCountMode::Comments,
                None
            )
            .totals,
            DiffLineCounts { adds: 1, dels: 1 }
        );

        // Rust raw strings spanning diff gaps keep `//` inside the raw string counted.
        let rust_lang: Arc<dyn Language> = Arc::new(MockLang {
            id: "rust",
            inert: true,
            doc_is_code: true,
            doc_is_stmt: false,
        });
        let raw_str_diff = "\
diff --git a/main.rs b/main.rs
--- a/main.rs
+++ b/main.rs
@@ -1,2 +1,2 @@
 let s = r#\"
-// old 1
+// new 1
@@ -20,2 +20,2 @@
-// old 2
+// new 2
 \"#;
";
        let rs_model = parse_diff(raw_str_diff).unwrap();
        let rs_built = build_diff_document(raw_str_diff, &rs_model, &EmptyWorkspace);
        let rs_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&rust_lang),
            new_language: rust_lang,
        })];
        assert_eq!(
            diff_counts(
                raw_str_diff,
                &rs_built.doc.lines,
                DiffCountMode::Comments,
                Some(&rs_ctx)
            )
            .totals,
            DiffLineCounts { adds: 2, dels: 2 }
        );
    }

    #[test]
    fn comment_only_files_honors_doc_comments_docstrings_and_rejects_shell_unescaped_backticks() {
        let make_diff = |path: &str, before: &str, after: &str| -> String {
            let old_sha = &git_blob_sha1(before.as_bytes())[..7];
            let new_sha = &git_blob_sha1(after.as_bytes())[..7];
            let old_lines: Vec<&str> = before.trim_end_matches('\n').split('\n').collect();
            let new_lines: Vec<&str> = after.trim_end_matches('\n').split('\n').collect();
            let mut d = format!(
                "diff --git a/{path} b/{path}\nindex {old_sha}..{new_sha} 100644\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n",
                old_lines.len(),
                new_lines.len()
            );
            for l in old_lines {
                d.push('-');
                d.push_str(l);
                d.push('\n');
            }
            for l in new_lines {
                d.push('+');
                d.push_str(l);
                d.push('\n');
            }
            d
        };

        // 1. Shell file with normal comment vs unescaped backtick inside comment span.
        let shell_lang: Arc<dyn Language> = Arc::new(MockLang {
            id: "shell",
            inert: true,
            doc_is_code: false,
            doc_is_stmt: false,
        });
        let sh_ok_before = "# old note\necho hi # escaped \\`ok\\`\n";
        let sh_ok_after = "# new note\necho hi # changed \\`ok\\`\n";
        let sh_ok_diff = make_diff("run.sh", sh_ok_before, sh_ok_after);
        let sh_ok_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&shell_lang),
            new_language: Arc::clone(&shell_lang),
        })
        .with_old_lines(move || {
            Some(sh_ok_before.split('\n').map(simple_highlight_line).collect())
        })
        .with_new_lines(move || {
            Some(sh_ok_after.split('\n').map(simple_highlight_line).collect())
        })];
        assert_eq!(comment_only_files(&sh_ok_diff, &sh_ok_ctx), vec![true]);

        // Unescaped backtick inside a shell comment span must refuse comment-only status!
        let sh_bt_before = "echo `foo` `bar # baz`; run 1\n";
        let sh_bt_after = "echo `foo` `bar # baz`; run 2\n";
        let sh_bt_diff = make_diff("danger.sh", sh_bt_before, sh_bt_after);
        let sh_bt_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&shell_lang),
            new_language: shell_lang,
        })
        .with_old_lines(move || {
            Some(sh_bt_before.split('\n').map(simple_highlight_line).collect())
        })
        .with_new_lines(move || {
            Some(sh_bt_after.split('\n').map(simple_highlight_line).collect())
        })];
        assert_eq!(comment_only_files(&sh_bt_diff, &sh_bt_ctx), vec![false]);

        // 2. Rust doc_comments_are_code: editing `///` returns false.
        let rust_lang: Arc<dyn Language> = Arc::new(MockLang {
            id: "rust",
            inert: true,
            doc_is_code: true,
            doc_is_stmt: false,
        });
        let rs_before = "/// Old doc\nfn run() {}\n";
        let rs_after = "/// New doc\nfn run() {}\n";
        let rs_diff = make_diff("lib.rs", rs_before, rs_after);
        let rs_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&rust_lang),
            new_language: rust_lang,
        })
        .with_old_lines(move || Some(rs_before.split('\n').map(simple_highlight_line).collect()))
        .with_new_lines(move || Some(rs_after.split('\n').map(simple_highlight_line).collect()))];
        assert_eq!(comment_only_files(&rs_diff, &rs_ctx), vec![false]);

        // 3. Python doc_comments_are_statements: removing sole docstring in body returns false,
        // while editing it returns true.
        let py_lang: Arc<dyn Language> = Arc::new(MockLang {
            id: "python",
            inert: true,
            doc_is_code: false,
            doc_is_stmt: true,
        });
        let py_before = "class Gone:\n    \"\"\"Old.\"\"\"\nx = 1\n";
        let py_edited = "class Gone:\n    \"\"\"New.\"\"\"\nx = 1\n";
        let py_removed = "class Gone:\n    # replaced by comment\nx = 1\n";

        let py_edit_diff = make_diff("m.py", py_before, py_edited);
        let py_edit_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&py_lang),
            new_language: Arc::clone(&py_lang),
        })
        .with_old_lines(move || Some(py_before.split('\n').map(simple_highlight_line).collect()))
        .with_new_lines(move || Some(py_edited.split('\n').map(simple_highlight_line).collect()))];
        assert_eq!(comment_only_files(&py_edit_diff, &py_edit_ctx), vec![true]);

        let py_rem_diff = make_diff("m.py", py_before, py_removed);
        let py_rem_ctx = [DiffCountFileContext::new(DiffFileLanguages {
            old_language: Arc::clone(&py_lang),
            new_language: py_lang,
        })
        .with_old_lines(move || Some(py_before.split('\n').map(simple_highlight_line).collect()))
        .with_new_lines(move || Some(py_removed.split('\n').map(simple_highlight_line).collect()))];
        assert_eq!(comment_only_files(&py_rem_diff, &py_rem_ctx), vec![false]);
    }

    #[test]
    fn matches_fold_test_path_conventions_and_net_change_ordering() {
        assert!(is_test_path("test/foo.rs"));
        assert!(is_test_path("src/view.test.ts"));
        assert!(is_test_path("src/ParserTests.swift"));
        assert!(is_test_path("app/src/androidTest/Main.kt"));
        assert!(is_test_path("pkg/foo_test.go"));
        assert!(is_test_path("py/test_parser.py"));
        assert!(is_test_path("py/conftest.py"));
        assert!(is_test_path("snap/output.golden"));

        assert!(!is_test_path("src/test-runner.ts"));
        assert!(!is_test_path("docs/api_spec.md"));
        assert!(!is_test_path("logs/x.test.ts.jsonl"));

        assert_eq!(diff_count_mode_label(DiffCountMode::Normal), "normal");
        assert_eq!(
            diff_count_mode_label(DiffCountMode::Whitespace),
            "ignore whitespace-only changes"
        );
        assert_eq!(
            diff_count_mode_label(DiffCountMode::Comments),
            "ignore comments and whitespace"
        );

        let a = DiffLineCounts { adds: 10, dels: 2 };
        let b = DiffLineCounts { adds: 9, dels: 1 };
        let c = DiffLineCounts { adds: 20, dels: 5 };
        let mut items = [a, b, c];
        items.sort_by(|x, y| compare_net_change(*x, *y));
        // c has net +15; a and b both have net +8, and a has total 12 > b's total 10.
        assert_eq!(items, [c, a, b]);
    }

    #[test]
    fn diff_counts_with_model_and_comment_only_files_with_model_match_all_modes() {
        let multi_file_diff = "\
diff --git a/first.rs b/first.rs
--- a/first.rs
+++ b/first.rs
@@ -1,2 +1,2 @@
-let moved = 1;
-let   spaced = 2;
+let spaced   = 2;
+let fresh = 3;
diff --git a/second.rs b/second.rs
--- a/second.rs
+++ b/second.rs
@@ -1 +1,2 @@
 fn keep() {}
+let moved = 1;
diff --git a/added.rs b/added.rs
new file mode 100644
--- /dev/null
+++ b/added.rs
@@ -0,0 +1 @@
+let only_added = 4;
";
        let model = parse_diff(multi_file_diff).expect("parse multi-file diff");
        let built = build_diff_document(multi_file_diff, &model, &EmptyWorkspace);

        // Normal mode counts every added and deleted line without discounting pairs, even with empty rendered lines.
        let normal = diff_counts_with_model(multi_file_diff, &model, &[], DiffCountMode::Normal, None);
        assert_eq!(
            normal.files,
            vec![
                DiffLineCounts { adds: 2, dels: 2 },
                DiffLineCounts { adds: 1, dels: 0 },
                DiffLineCounts { adds: 1, dels: 0 },
            ]
        );
        assert_eq!(normal.totals, DiffLineCounts { adds: 4, dels: 2 });

        // Whitespace mode discounts intra-file whitespace-only pairs (`spaced`) while keeping cross-file moves (`moved`).
        let whitespace =
            diff_counts_with_model(multi_file_diff, &model, &[], DiffCountMode::Whitespace, None);
        assert_eq!(
            whitespace.files,
            vec![
                DiffLineCounts { adds: 1, dels: 1 },
                DiffLineCounts { adds: 1, dels: 0 },
                DiffLineCounts { adds: 1, dels: 0 },
            ]
        );
        assert_eq!(whitespace.totals, DiffLineCounts { adds: 3, dels: 1 });

        // Comments mode discounts both intra-file whitespace changes and cross-file code moves, leaving only genuinely new code.
        let comments = diff_counts_with_model(
            multi_file_diff,
            &model,
            &built.doc.lines,
            DiffCountMode::Comments,
            None,
        );
        assert_eq!(
            comments.files,
            vec![
                DiffLineCounts { adds: 1, dels: 0 },
                DiffLineCounts { adds: 0, dels: 0 },
                DiffLineCounts { adds: 1, dels: 0 },
            ]
        );
        assert_eq!(comments.totals, DiffLineCounts { adds: 2, dels: 0 });

        // Verify comment_only_files_with_model matches positive comment edits and rejects non-comment changes.
        let shell_lang: Arc<dyn Language> = Arc::new(MockLang {
            id: "shell",
            inert: true,
            doc_is_code: false,
            doc_is_stmt: false,
        });
        let before_ok = "# old\necho 1\n";
        let after_ok = "# new\necho 1\n";
        let after_code = "# new\necho 2\n";
        let old_sha = &git_blob_sha1(before_ok.as_bytes())[..7];
        let new_ok_sha = &git_blob_sha1(after_ok.as_bytes())[..7];
        let new_code_sha = &git_blob_sha1(after_code.as_bytes())[..7];
        let two_diff = format!(
            "diff --git a/a.sh b/a.sh\nindex {old_sha}..{new_ok_sha} 100644\n--- a/a.sh\n+++ b/a.sh\n@@ -1,2 +1,2 @@\n-# old\n+# new\n echo 1\n\
             diff --git a/b.sh b/b.sh\nindex {old_sha}..{new_code_sha} 100644\n--- a/b.sh\n+++ b/b.sh\n@@ -1,2 +1,2 @@\n-# old\n-echo 1\n+# new\n+echo 2\n"
        );
        let two_model = parse_diff(&two_diff).expect("parse two_diff");
        let two_ctx = [
            DiffCountFileContext::new(DiffFileLanguages {
                old_language: Arc::clone(&shell_lang),
                new_language: Arc::clone(&shell_lang),
            })
            .with_old_lines(move || Some(before_ok.split('\n').map(simple_highlight_line).collect()))
            .with_new_lines(move || Some(after_ok.split('\n').map(simple_highlight_line).collect())),
            DiffCountFileContext::new(DiffFileLanguages {
                old_language: Arc::clone(&shell_lang),
                new_language: shell_lang,
            })
            .with_old_lines(move || Some(before_ok.split('\n').map(simple_highlight_line).collect()))
            .with_new_lines(move || {
                Some(after_code.split('\n').map(simple_highlight_line).collect())
            }),
        ];
        assert_eq!(
            comment_only_files_with_model(&two_diff, &two_model, &two_ctx),
            vec![true, false]
        );
    }
}

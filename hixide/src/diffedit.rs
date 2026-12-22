use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

use crate::ansi::cp_len;
use crate::commitmsg::{
    CommitHeader, CommitMessage, GitRunner, MESSAGE_INDENT, extract_message,
    find_commit_header_candidates_for_diff, find_commit_headers, find_commit_headers_for_diff,
    find_commit_messages, find_commit_messages_for_diff, message_at, same_commit,
    without_transport_cr,
};
use crate::diff::{
    DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffModel, parse_diff, parse_index_line,
    side_start, strip_first_char,
};
use crate::diffcounts::DiffCountFileContext;
use crate::diffdoc::{
    DiffEdit, DiffFileLanguages, DiffWorkspace, PendingParses, WorkspaceCache,
    build_diff_document_with_options, compute_old_file_lines, diff_languages,
    render_diff_document_from_source,
};
use crate::editsource::{
    EditPolicy, EditRegionKind, EditableSource, ExpandResult, HunkRoom, ParsedHunk, PendingAmend,
    RevealedRange, RevertResult, RevertScope, SaveOptions, short_name,
};
use crate::languages::{Highlighter, Language, can_render_diff_lines, plain_text_language};
use crate::lines::{LineSlice, compute_line_starts, lines_equal_text, same_str};
use crate::model::{
    BlameRequest, BlameTarget, Document, FileBlameRequest, Line, LineBg, LineEnding,
    LineEndingProvenance, Span, TokenClass, ViewMode,
};

const DEFAULT_EXPAND_AMOUNT: usize = 10;
const MAX_COMPARED_LINE_PAIRS: usize = 1 << 22;

static EMPTY_DIFF_MODEL: DiffModel = DiffModel {
    files: Vec::new(),
    lines: Vec::new(),
};

fn first_char(s: &str) -> Option<char> {
    s.chars().next()
}

fn compute_hunk_offsets(model: &DiffModel) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(model.files.len());
    let mut total = 0usize;
    for file in &model.files {
        offsets.push(total);
        total += file.hunks.len();
    }
    offsets
}

#[derive(Debug, Clone)]
struct MutableHunk {
    abs_path: Option<String>,
    new_start: usize,
    new_count: usize,
    verified: bool,
    old_file_has_utf8_bom: Option<bool>,
    new_file_has_utf8_bom: Option<bool>,
    old_no_trailing_newline: bool,
    new_no_trailing_newline: bool,
    commit_sha: Option<String>,
    writable: Option<bool>,
    resurrectable: Option<bool>,
}

fn splice_start(hunk: &MutableHunk) -> usize {
    side_start(hunk.new_start, hunk.new_count)
}

fn is_writable(hunk: &MutableHunk) -> bool {
    hunk.writable
        .unwrap_or(hunk.verified && hunk.abs_path.is_some())
}

fn can_resurrect(hunk: &MutableHunk) -> bool {
    hunk.resurrectable
        .unwrap_or_else(|| is_writable(hunk) && hunk.new_count > 0)
}

fn ranges_overlap(a: &MutableHunk, b: &MutableHunk) -> bool {
    let a_start = splice_start(a);
    let b_start = splice_start(b);
    let a_end = a_start + a.new_count;
    let b_end = b_start + b.new_count;
    if a.new_count == 0 {
        return a_start >= b_start && a_start <= b_end;
    }
    if b.new_count == 0 {
        return b_start >= a_start && b_start <= a_end;
    }
    a_start < b_end && b_start < a_end
}

fn mutable_hunks(edit: &DiffEdit, commit_owners: &[Option<String>]) -> Vec<MutableHunk> {
    let mut claimed: HashMap<String, Vec<MutableHunk>> = HashMap::new();
    edit.hunks
        .iter()
        .enumerate()
        .map(|(index, hunk)| {
            let mut out = MutableHunk {
                abs_path: hunk.abs_path.clone(),
                new_start: hunk.new_start,
                new_count: hunk.new_count,
                verified: hunk.verified,
                old_file_has_utf8_bom: hunk.old_file_has_utf8_bom,
                new_file_has_utf8_bom: hunk.new_file_has_utf8_bom,
                old_no_trailing_newline: hunk.old_no_trailing_newline,
                new_no_trailing_newline: hunk.new_no_trailing_newline,
                commit_sha: commit_owners.get(index).cloned().flatten(),
                writable: None,
                resurrectable: None,
            };
            let file = hunk
                .abs_path
                .as_ref()
                .and_then(|p| edit.file_text.get(p).map(Arc::as_ref));
            let anchored = hunk.verified
                && hunk.abs_path.is_some()
                && (hunk.new_count > 0
                    || (hunk.new_start == 0 && hunk.new_count == 0 && file == Some("")));
            let overlaps = hunk
                .abs_path
                .as_ref()
                .and_then(|p| claimed.get(p))
                .is_some_and(|prior| prior.iter().any(|other| ranges_overlap(other, &out)));
            let writable = anchored && !overlaps;
            out.writable = Some(writable);
            out.resurrectable = Some(writable);
            if writable && let Some(ref p) = out.abs_path {
                claimed.entry(p.clone()).or_default().push(out.clone());
            }
            out
        })
        .collect()
}

fn hunk_commit_owners_with_scan(
    slice: &LineSlice<'_>,
    model: &DiffModel,
    headers: &[CommitHeader],
    candidates: &[CommitHeader],
    git: Option<&dyn GitRunner>,
) -> Vec<Option<String>> {
    let mut owners = Vec::new();
    for file in &model.files {
        let mut owner: Option<String> = None;
        if !candidates.is_empty()
            && let Some(g) = git
            && g.supports_commit_matches_diff()
        {
            let first_hunk = file
                .hunks
                .first()
                .map_or(file.end_line + 1, |h| h.header_line);
            let limit = first_hunk.min(slice.len());
            let objects = (file.header_line..limit)
                .find_map(|idx| parse_index_line(without_transport_cr(slice.line(idx))));
            if let Some((old_obj, new_obj)) = objects {
                for candidate in candidates.iter().rev() {
                    if candidate.line >= file.header_line {
                        continue;
                    }
                    if g.commit_matches_diff(
                        &candidate.sha,
                        file.old_path.as_deref(),
                        file.new_path.as_deref(),
                        old_obj,
                        new_obj,
                    ) {
                        owner = Some(candidate.sha.clone());
                        break;
                    }
                }
            }
        } else {
            let ci = headers.partition_point(|h| h.line < file.header_line);
            if let Some(header) = ci.checked_sub(1).and_then(|i| headers.get(i)) {
                owner = Some(header.sha.clone());
            }
        }
        for _ in &file.hunks {
            owners.push(owner.clone());
        }
    }
    owners
}

#[derive(Clone, Debug)]
struct FileContentLine {
    text: String,
    ending: LineEnding,
}

fn file_content_lines(text: &str) -> Vec<FileContentLine> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<&str> = text.split('\n').collect();
    let trailing_newline = text.ends_with('\n');
    if trailing_newline {
        raw.pop();
    }
    let len = raw.len();
    raw.into_iter()
        .enumerate()
        .map(|(index, line)| {
            let has_newline = index + 1 < len || trailing_newline;
            if has_newline && let Some(stripped) = line.strip_suffix('\r') {
                FileContentLine {
                    text: stripped.to_owned(),
                    ending: LineEnding::Crlf,
                }
            } else {
                FileContentLine {
                    text: line.to_owned(),
                    ending: if has_newline {
                        LineEnding::Lf
                    } else {
                        LineEnding::None
                    },
                }
            }
        })
        .collect()
}

fn nearby_line_ending(
    lines: &[FileContentLine],
    start: usize,
    count: usize,
    fallback: LineEnding,
) -> LineEnding {
    let candidates = [
        (count > 0).then(|| lines.get(start)).flatten(),
        start.checked_sub(1).and_then(|i| lines.get(i)),
        start.checked_sub(2).and_then(|i| lines.get(i)),
        lines.get(start + count),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.ending != LineEnding::None {
            return candidate.ending;
        }
    }
    fallback
}

fn nearby_provenance_ending(
    index: usize,
    provenance: &[Option<LineEndingProvenance>],
    fallback: LineEnding,
) -> LineEnding {
    for current in (0..index).rev() {
        if let Some(Some(p)) = provenance.get(current)
            && p.ending != LineEnding::None
        {
            return p.ending;
        }
    }
    for item in provenance.iter().skip(index + 1) {
        if let Some(p) = item
            && p.ending != LineEnding::None
        {
            return p.ending;
        }
    }
    fallback
}

fn file_line_endings(text: &str) -> Vec<LineEnding> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut endings = Vec::new();
    let mut line_start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > line_start && bytes[i - 1] == b'\r' {
                endings.push(LineEnding::Crlf);
            } else {
                endings.push(LineEnding::Lf);
            }
            line_start = i + 1;
        }
    }
    if line_start < bytes.len() {
        endings.push(LineEnding::None);
    }
    endings
}

fn baseline_line_provenance(
    body_ends_with_cr: bool,
    original_ending: Option<LineEnding>,
    diff_uses_crlf_transport: bool,
) -> Option<LineEndingProvenance> {
    let ending = original_ending?;
    Some(LineEndingProvenance {
        ending,
        body_carries_crlf_ending: !diff_uses_crlf_transport
            && ending == LineEnding::Crlf
            && body_ends_with_cr,
    })
}

fn reconstructed_file_line(
    body: &str,
    provenance: Option<LineEndingProvenance>,
    needs_ending: bool,
    nearby_ending: LineEnding,
) -> FileContentLine {
    let mut text = body.to_owned();
    let mut ending = provenance.map_or(LineEnding::None, |p| p.ending);
    if provenance.is_some_and(|p| p.body_carries_crlf_ending) && text.ends_with('\r') {
        text.pop();
    } else if provenance.is_none() && needs_ending && text.ends_with('\r') {
        text.pop();
        ending = LineEnding::Crlf;
    }
    if !needs_ending {
        ending = LineEnding::None;
    } else if ending == LineEnding::None {
        ending = nearby_ending;
    }
    FileContentLine { text, ending }
}

struct HunkNewSide {
    lines: Vec<String>,
    source_rows: Vec<usize>,
    no_trailing_newline: bool,
    fallback_ending: LineEnding,
}

fn hunk_new_side(
    slice: &LineSlice<'_>,
    model: &DiffModel,
    hunk: &DiffHunk,
    info: &MutableHunk,
) -> HunkNewSide {
    let mut lines = Vec::new();
    let mut source_rows = Vec::new();
    let mut no_trailing_newline = false;
    let crlf_transport = slice
        .get(hunk.header_line)
        .is_some_and(|h| h.ends_with('\r'));
    let mut final_new_side_line: Option<usize> = None;

    for line in (hunk.header_line + 1)..=hunk.end_line {
        if matches!(
            model.lines.get(line).map(|l| l.kind),
            Some(DiffLineKind::Ctx | DiffLineKind::Add)
        ) {
            final_new_side_line = Some(line);
        }
    }

    for line in (hunk.header_line + 1)..=hunk.end_line {
        let kind = model.lines.get(line).map(|l| l.kind);
        if matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Add)) {
            let raw = slice.line(line);
            let mut body = strip_first_char(raw);
            if crlf_transport && let Some(s) = body.strip_suffix('\r') {
                body = s;
            }
            let source_line = model.lines.get(line).and_then(|l| l.new_line);
            let clean = if source_line == Some(0) && info.new_file_has_utf8_bom == Some(true) {
                body.strip_prefix('\u{FEFF}').unwrap_or(body)
            } else {
                body
            };
            lines.push(clean.to_owned());
            source_rows.push(line);
        }
        if kind == Some(DiffLineKind::Meta)
            && Some(line.saturating_sub(1)) == final_new_side_line
            && (info.old_no_trailing_newline || info.new_no_trailing_newline)
            && slice
                .get(line)
                .is_some_and(|s| without_transport_cr(s) == "\\ No newline at end of file")
        {
            no_trailing_newline = true;
        }
    }

    HunkNewSide {
        lines,
        source_rows,
        no_trailing_newline,
        fallback_ending: if crlf_transport {
            LineEnding::Crlf
        } else {
            LineEnding::Lf
        },
    }
}

enum CachedFileEndings {
    PureLf {
        lf_lines: usize,
        has_unterminated_tail: bool,
    },
    Mixed(Vec<LineEnding>),
}

impl CachedFileEndings {
    fn from_text(text: &str) -> Self {
        if text.is_empty() {
            return Self::PureLf {
                lf_lines: 0,
                has_unterminated_tail: false,
            };
        }
        if !text.as_bytes().contains(&b'\r') {
            let lf_lines = text.as_bytes().iter().filter(|&&b| b == b'\n').count();
            return Self::PureLf {
                lf_lines,
                has_unterminated_tail: !text.ends_with('\n'),
            };
        }
        Self::Mixed(file_line_endings(text))
    }

    fn len(&self) -> usize {
        match self {
            Self::PureLf {
                lf_lines,
                has_unterminated_tail,
            } => *lf_lines + usize::from(*has_unterminated_tail),
            Self::Mixed(endings) => endings.len(),
        }
    }

    fn get(&self, index: usize) -> Option<LineEnding> {
        match self {
            Self::PureLf {
                lf_lines,
                has_unterminated_tail,
            } => {
                if index < *lf_lines {
                    Some(LineEnding::Lf)
                } else if *has_unterminated_tail && index == *lf_lines {
                    Some(LineEnding::None)
                } else {
                    None
                }
            }
            Self::Mixed(endings) => endings.get(index).copied(),
        }
    }
}

fn diff_line_ending_provenance(
    text: &str,
    file_text: &HashMap<String, Arc<str>>,
    hunks: &[MutableHunk],
    changed_hunks: Option<&HashSet<usize>>,
    parsed_model: Option<&DiffModel>,
    line_starts: Option<&[usize]>,
) -> Vec<Option<LineEndingProvenance>> {
    let owned_starts;
    let starts = match line_starts {
        Some(s) => s,
        None => {
            owned_starts = compute_line_starts(text);
            &owned_starts
        }
    };
    let slice = LineSlice::new(text, starts);
    let mut provenance = vec![None; slice.len()];
    let owned_model;
    let model = match parsed_model {
        Some(m) => m,
        None => {
            let Some(m) = parse_diff(text) else {
                return provenance;
            };
            owned_model = m;
            &owned_model
        }
    };

    let text_has_cr = text.as_bytes().contains(&b'\r');
    let mut endings_by_path: HashMap<&str, CachedFileEndings> = HashMap::new();
    let mut hunk_index = 0usize;
    for file in &model.files {
        for hunk in &file.hunks {
            let idx = hunk_index;
            hunk_index += 1;
            let Some(info) = hunks.get(idx) else {
                continue;
            };
            if changed_hunks.is_some_and(|set| !set.contains(&idx)) {
                continue;
            }
            let Some(ref abs_path) = info.abs_path else {
                continue;
            };
            let Some(base) = file_text.get(abs_path) else {
                continue;
            };
            let base_endings = endings_by_path
                .entry(abs_path.as_str())
                .or_insert_with(|| CachedFileEndings::from_text(base));
            let base_endings_len = base_endings.len();
            let has_virtual_trailing = splice_start(info) + info.new_count == base_endings_len + 1
                && (base.is_empty() || base.ends_with('\n'));
            let crlf_diff = text_has_cr
                && slice
                    .get(hunk.header_line)
                    .is_some_and(|h| h.ends_with('\r'));
            let start = splice_start(info);
            let mut row_offset = 0usize;
            for (line, slot) in provenance
                .iter_mut()
                .enumerate()
                .take(hunk.end_line + 1)
                .skip(hunk.header_line + 1)
            {
                if !matches!(
                    model.lines.get(line).map(|l| l.kind),
                    Some(DiffLineKind::Ctx | DiffLineKind::Add)
                ) {
                    continue;
                }
                let file_idx = start + row_offset;
                row_offset += 1;
                let orig_ending = base_endings.get(file_idx).or_else(|| {
                    (has_virtual_trailing && file_idx == base_endings_len)
                        .then_some(LineEnding::None)
                });
                let body_ends_cr = text_has_cr
                    && !crlf_diff
                    && strip_first_char(slice.line(line)).ends_with('\r');
                *slot = baseline_line_provenance(body_ends_cr, orig_ending, crlf_diff);
            }
        }
    }
    provenance
}

struct FileSplice {
    start_index: usize,
    new_count: usize,
    new_side: Vec<String>,
    line_endings: Vec<Option<LineEndingProvenance>>,
    no_trailing_newline: bool,
    fallback_ending: LineEnding,
}

fn collect_file_outputs(
    text: &str,
    file_text: &HashMap<String, Arc<str>>,
    hunks: &[MutableHunk],
    line_endings: &[Option<LineEndingProvenance>],
    changed_hunks: Option<&HashSet<usize>>,
    parsed_model: Option<&DiffModel>,
    line_starts: Option<&[usize]>,
) -> (Vec<String>, HashMap<String, String>) {
    let owned_starts;
    let starts = match line_starts {
        Some(s) => s,
        None => {
            owned_starts = compute_line_starts(text);
            &owned_starts
        }
    };
    let slice = LineSlice::new(text, starts);
    let owned_model;
    let model = match parsed_model {
        Some(m) => m,
        None => {
            let Some(m) = parse_diff(text) else {
                return (Vec::new(), HashMap::new());
            };
            owned_model = m;
            &owned_model
        }
    };

    let mut path_order: Vec<String> = Vec::new();
    let mut by_file: HashMap<String, Vec<FileSplice>> = HashMap::new();
    let mut hunk_index = 0usize;

    for file in &model.files {
        for hunk in &file.hunks {
            let idx = hunk_index;
            hunk_index += 1;
            let Some(info) = hunks.get(idx) else {
                continue;
            };
            if changed_hunks.is_some_and(|set| !set.contains(&idx)) || !is_writable(info) {
                continue;
            }
            let Some(ref abs_path) = info.abs_path else {
                continue;
            };
            let current = hunk_new_side(&slice, model, hunk, info);
            let row_endings = current
                .source_rows
                .iter()
                .map(|&row| line_endings.get(row).copied().flatten())
                .collect();
            if !by_file.contains_key(abs_path) {
                path_order.push(abs_path.clone());
            }
            by_file.entry(abs_path.clone()).or_default().push(FileSplice {
                start_index: splice_start(info),
                new_count: info.new_count,
                new_side: current.lines,
                line_endings: row_endings,
                no_trailing_newline: current.no_trailing_newline,
                fallback_ending: current.fallback_ending,
            });
        }
    }

    let mut out = HashMap::new();
    let mut kept_order = Vec::new();
    for path in path_order {
        let Some(base) = file_text.get(&path) else {
            continue;
        };
        let Some(mut splices) = by_file.remove(&path) else {
            continue;
        };
        let mut file_lines = file_content_lines(base);
        let represented_line_count = splices
            .iter()
            .map(|s| s.start_index + s.new_count)
            .max()
            .unwrap_or(0);
        if represented_line_count == file_lines.len() + 1
            && (base.is_empty() || base.ends_with('\n'))
        {
            file_lines.push(FileContentLine {
                text: String::new(),
                ending: LineEnding::None,
            });
        }
        let base_line_count = file_lines.len();
        splices.sort_by_key(|b| std::cmp::Reverse(b.start_index));

        for h in splices {
            let ending =
                nearby_line_ending(&file_lines, h.start_index, h.new_count, h.fallback_ending);
            let reaches_eof = h.start_index + h.new_count == base_line_count;
            let new_side_len = h.new_side.len();
            let mut replacement = Vec::with_capacity(new_side_len);
            for (index, body) in h.new_side.iter().enumerate() {
                let inherited = h.line_endings.get(index).copied().flatten();
                let final_file_line = reaches_eof && index + 1 == new_side_len;
                let needs_ending = if !final_file_line {
                    true
                } else if h.no_trailing_newline {
                    false
                } else if let Some(inh) = inherited {
                    inh.ending != LineEnding::None
                } else if h.new_count > 0 {
                    base.ends_with('\n')
                } else {
                    true
                };
                let near = nearby_provenance_ending(index, &h.line_endings, ending);
                replacement.push(reconstructed_file_line(body, inherited, needs_ending, near));
            }
            let end_idx = (h.start_index + h.new_count).min(file_lines.len());
            file_lines.splice(h.start_index.min(end_idx)..end_idx, replacement);
        }

        let mut rebuilt = String::with_capacity(base.len());
        for line in file_lines {
            rebuilt.push_str(&line.text);
            rebuilt.push_str(line.ending.as_str());
        }
        kept_order.push(path.clone());
        out.insert(path, rebuilt);
    }
    (kept_order, out)
}

fn changed_hunk_indices(original: &str, current: &str) -> HashSet<usize> {
    if original == current {
        return HashSet::new();
    }
    let (Some(before), Some(after)) = (parse_diff(original), parse_diff(current)) else {
        return HashSet::new();
    };
    let bodies = |model: &DiffModel, text: &str| -> Vec<String> {
        let raw: Vec<&str> = text.split('\n').collect();
        model
            .files
            .iter()
            .flat_map(|file| {
                file.hunks
                    .iter()
                    .map(|hunk| raw[hunk.header_line..=hunk.end_line].join("\n"))
            })
            .collect()
    };
    let before_bodies = bodies(&before, original);
    let after_bodies = bodies(&after, current);
    after_bodies
        .iter()
        .enumerate()
        .filter_map(|(idx, body)| (before_bodies.get(idx) != Some(body)).then_some(idx))
        .collect()
}

fn baseline_with_current_hunks(original: &str, current: &str) -> String {
    let (Some(before), Some(after)) = (parse_diff(original), parse_diff(current)) else {
        return original.to_owned();
    };
    fn collect_hunks(model: &DiffModel) -> Vec<(Option<&str>, DiffHunk)> {
        model
            .files
            .iter()
            .flat_map(|f| {
                let path = f.new_path.as_deref().or(f.old_path.as_deref());
                f.hunks.iter().cloned().map(move |h| (path, h))
            })
            .collect()
    }
    let before_hunks = collect_hunks(&before);
    let after_hunks = collect_hunks(&after);
    if before_hunks.len() != after_hunks.len()
        || before_hunks
            .iter()
            .zip(after_hunks.iter())
            .any(|((pa, _), (pb, _))| pa != pb)
    {
        return original.to_owned();
    }
    let mut baseline_lines: Vec<String> = original.split('\n').map(str::to_owned).collect();
    let current_lines: Vec<&str> = current.split('\n').collect();
    for ((_, bh), (_, ah)) in before_hunks.iter().zip(after_hunks.iter()).rev() {
        let repl: Vec<String> = current_lines[ah.header_line..=ah.end_line]
            .iter()
            .map(|&s| s.to_owned())
            .collect();
        baseline_lines.splice(bh.header_line..=bh.end_line, repl);
    }
    baseline_lines.join("\n")
}

fn plan_saved_hunk_ranges(
    text: &str,
    hunks: &[MutableHunk],
    changed_hunks: Option<&HashSet<usize>>,
) -> Result<Vec<(usize, usize, usize)>, String> {
    let parsed: Vec<DiffHunk> = parse_diff(text)
        .map(|m| m.files.into_iter().flat_map(|f| f.hunks).collect())
        .unwrap_or_default();
    if parsed.len() != hunks.len() {
        return Err("The edited diff no longer matches its saved hunk map.".to_owned());
    }

    struct SavedChange<'a> {
        index: usize,
        path: &'a str,
        start: usize,
        old_count: usize,
        new_count: usize,
    }

    let saved: Vec<SavedChange<'_>> = hunks
        .iter()
        .enumerate()
        .filter_map(|(index, hunk)| {
            let include = changed_hunks.is_none_or(|set| set.contains(&index));
            if include && is_writable(hunk) && let Some(ref p) = hunk.abs_path {
                Some(SavedChange {
                    index,
                    path: p.as_str(),
                    start: splice_start(hunk),
                    old_count: hunk.new_count,
                    new_count: parsed[index].new_count,
                })
            } else {
                None
            }
        })
        .collect();

    let mut updates = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if !is_writable(hunk) {
            continue;
        }
        let Some(ref path) = hunk.abs_path else {
            continue;
        };
        let own = saved.iter().find(|c| c.index == index);
        let shift: isize = saved
            .iter()
            .filter(|c| c.path == path && c.start < splice_start(hunk))
            .map(|c| c.new_count as isize - c.old_count as isize)
            .sum();
        let start = (splice_start(hunk) as isize + shift).max(0) as usize;
        let new_count = own.map_or(hunk.new_count, |c| c.new_count);
        let new_start = if new_count == 0 { start } else { start + 1 };
        updates.push((index, new_start, new_count));
    }
    Ok(updates)
}

fn save_status(changed: usize, amended: Option<&str>) -> String {
    let noun = if changed == 1 { "file" } else { "files" };
    let saved = format!("Saved {changed} {noun}");
    match amended {
        Some(a) => format!("{saved}; {a}"),
        None => saved,
    }
}

//
// Revert
//

fn retain_baseline_line_endings(
    baseline: &str,
    current: &str,
    baseline_endings: &[Option<LineEndingProvenance>],
    current_endings: &[Option<LineEndingProvenance>],
) -> Vec<Option<LineEndingProvenance>> {
    let base_count = baseline.split('\n').count();
    let mut retained: Vec<Option<LineEndingProvenance>> = (0..base_count)
        .map(|idx| baseline_endings.get(idx).copied().flatten())
        .collect();
    let (Some(baseline_model), Some(current_model)) = (parse_diff(baseline), parse_diff(current))
    else {
        return retained;
    };
    for (file_index, baseline_file) in baseline_model.files.iter().enumerate() {
        let Some(current_file) = current_model.files.get(file_index) else {
            continue;
        };
        for (hunk_index, baseline_hunk) in baseline_file.hunks.iter().enumerate() {
            let Some(current_hunk) = current_file.hunks.get(hunk_index) else {
                continue;
            };
            let mut by_old_line: HashMap<usize, LineEndingProvenance> = HashMap::new();
            for row in (current_hunk.header_line + 1)..=current_hunk.end_line {
                if let (Some(old_line), Some(Some(ending))) = (
                    current_model.lines.get(row).and_then(|l| l.old_line),
                    current_endings.get(row),
                ) {
                    by_old_line.insert(old_line, *ending);
                }
            }
            for row in (baseline_hunk.header_line + 1)..=baseline_hunk.end_line {
                if retained.get(row).copied().flatten().is_some() {
                    continue;
                }
                if let Some(old_line) = baseline_model.lines.get(row).and_then(|l| l.old_line)
                    && let Some(&ending) = by_old_line.get(&old_line)
                {
                    retained[row] = Some(ending);
                }
            }
        }
    }
    retained
}

fn revert_message(
    base_lines: &[&str],
    cur_lines: &[&str],
    cursor_line: usize,
    baseline_endings: &[Option<LineEndingProvenance>],
    current_endings: &[Option<LineEndingProvenance>],
) -> Option<RevertResult> {
    let cur_msgs = find_commit_messages(cur_lines);
    let idx = cur_msgs
        .iter()
        .position(|m| cursor_line >= m.start && cursor_line <= m.end)?;
    let cur = &cur_msgs[idx];
    let base_msgs = find_commit_messages(base_lines);
    let base = base_msgs.get(idx)?;

    let mut out_lines = Vec::new();
    out_lines.extend_from_slice(&cur_lines[..cur.start]);
    out_lines.extend_from_slice(&base_lines[base.start..=base.end]);
    out_lines.extend_from_slice(&cur_lines[cur.end + 1..]);

    let get_end = |slice: &[Option<LineEndingProvenance>], i: usize| {
        slice.get(i).copied().flatten()
    };
    let mut endings = Vec::with_capacity(out_lines.len());
    for i in 0..cur.start {
        endings.push(get_end(current_endings, i));
    }
    for i in base.start..=base.end {
        endings.push(get_end(baseline_endings, i));
    }
    for i in (cur.end + 1)..cur_lines.len() {
        endings.push(get_end(current_endings, i));
    }

    Some(RevertResult {
        text: out_lines.join("\n"),
        cursor_line: cur.start,
        line_endings: Some(endings),
    })
}

fn revert_diff(
    original: &str,
    current: &str,
    cursor_line: usize,
    scope: RevertScope,
    current_endings: &[Option<LineEndingProvenance>],
    baseline_endings: &[Option<LineEndingProvenance>],
) -> Option<RevertResult> {
    if original == current {
        return None;
    }
    let base_lines: Vec<&str> = original.split('\n').collect();
    let retained_baseline =
        retain_baseline_line_endings(original, current, baseline_endings, current_endings);
    if scope == RevertScope::All {
        return Some(RevertResult {
            text: original.to_owned(),
            cursor_line: cursor_line.min(base_lines.len().saturating_sub(1)),
            line_endings: Some(retained_baseline),
        });
    }
    let cur_lines: Vec<&str> = current.split('\n').collect();
    if scope == RevertScope::Message {
        return revert_message(
            &base_lines,
            &cur_lines,
            cursor_line,
            &retained_baseline,
            current_endings,
        );
    }
    let cur = parse_diff(current)?;
    let base = parse_diff(original)?;
    let file_idx = cur
        .files
        .iter()
        .position(|f| cursor_line >= f.header_line && cursor_line <= f.end_line)?;
    let cur_file = &cur.files[file_idx];
    let base_file = base.files.get(file_idx)?;
    if base_file.new_path.as_deref().or(base_file.old_path.as_deref())
        != cur_file.new_path.as_deref().or(cur_file.old_path.as_deref())
    {
        return None;
    }

    let splice_range = |cs: usize, ce: usize, bs: usize, be: usize| -> RevertResult {
        let mut out_lines = Vec::new();
        out_lines.extend_from_slice(&cur_lines[..cs]);
        out_lines.extend_from_slice(&base_lines[bs..=be]);
        out_lines.extend_from_slice(&cur_lines[ce + 1..]);

        let get_end =
            |slice: &[Option<LineEndingProvenance>], i: usize| slice.get(i).copied().flatten();
        let mut endings = Vec::with_capacity(out_lines.len());
        for i in 0..cs {
            endings.push(get_end(current_endings, i));
        }
        for i in bs..=be {
            endings.push(get_end(&retained_baseline, i));
        }
        for i in (ce + 1)..cur_lines.len() {
            endings.push(get_end(current_endings, i));
        }
        RevertResult {
            text: out_lines.join("\n"),
            cursor_line: cs,
            line_endings: Some(endings),
        }
    };

    let hunk_idx = if scope == RevertScope::Chunk {
        cur_file
            .hunks
            .iter()
            .position(|h| cursor_line >= h.header_line && cursor_line <= h.end_line)
    } else {
        None
    };

    if scope == RevertScope::File || hunk_idx.is_none() {
        return Some(splice_range(
            cur_file.header_line,
            cur_file.end_line,
            base_file.header_line,
            base_file.end_line,
        ));
    }
    let h_idx = hunk_idx.expect("checked some");
    let cur_hunk = &cur_file.hunks[h_idx];
    let base_hunk = base_file.hunks.get(h_idx)?;
    Some(splice_range(
        cur_hunk.header_line,
        cur_hunk.end_line,
        base_hunk.header_line,
        base_hunk.end_line,
    ))
}

//
// Context expansion (`Ctrl-L`)
//

fn new_side_text(
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    file: &DiffFile,
) -> Option<Arc<str>> {
    let new_path = file.new_path.as_deref()?;
    let abs_path = ws.resolve(new_path)?;
    cache
        .and_then(|c| c.file(&abs_path))
        .and_then(|wf| wf.file_text)
        .or_else(|| ws.read(&abs_path).map(Arc::from))
}

fn file_line_count(content: &str) -> usize {
    let mut count = if content.is_empty() || content.ends_with('\n') {
        0
    } else {
        1
    };
    count += content.as_bytes().iter().filter(|&&b| b == b'\n').count();
    count
}

fn hunk_room(
    range_index: usize,
    range: &MutableHunk,
    hunks: &[(usize, &MutableHunk)],
    file_len: usize,
) -> (usize, HunkRoom) {
    let range_start = splice_start(range);
    let down_from = range_start + range.new_count;
    let mut prev_end = 0usize;
    let mut next_start: Option<usize> = None;

    for &(idx, hunk) in hunks {
        if idx == range_index || hunk.abs_path != range.abs_path {
            continue;
        }
        let start = splice_start(hunk);
        let end = start + hunk.new_count;
        if end <= range_start {
            prev_end = prev_end.max(end);
        }
        if start >= down_from {
            next_start = Some(next_start.map_or(start, |cur| cur.min(start)));
        }
    }

    let room = HunkRoom {
        up: range_start.saturating_sub(prev_end),
        down: next_start.unwrap_or(file_len).saturating_sub(down_from),
        at_file_top: range_start == 0,
        at_file_bottom: down_from >= file_len,
    };
    (down_from, room)
}

struct LocatedHunk<'a> {
    hunk: &'a DiffHunk,
    file: &'a DiffFile,
    index: usize,
}

fn locate_hunk_with_offsets<'a>(
    model: &'a DiffModel,
    hunk_offsets: &[usize],
    line: usize,
) -> Option<LocatedHunk<'a>> {
    let file_idx = diff_file_index_at(model, line)?;
    let file = &model.files[file_idx];
    let hi = file.hunks.partition_point(|h| h.end_line < line);
    let hunk = file.hunks.get(hi)?;
    if line < hunk.header_line || line > hunk.end_line {
        return None;
    }
    let base = hunk_offsets
        .get(file_idx)
        .copied()
        .unwrap_or_else(|| model.files[..file_idx].iter().map(|f| f.hunks.len()).sum());
    Some(LocatedHunk {
        hunk,
        file,
        index: base + hi,
    })
}

fn locate_hunk_at(model: &DiffModel, line: usize) -> Option<LocatedHunk<'_>> {
    locate_hunk_with_offsets(model, &[], line)
}

fn expansion_body_lines(
    lines: &[&str],
    hunk: &DiffHunk,
    range: &MutableHunk,
    up: bool,
) -> Vec<String> {
    let old_start = side_start(hunk.old_start, hunk.old_count) as isize;
    let new_start = side_start(hunk.new_start, hunk.new_count) as isize;
    let inserted_old_start = if up {
        old_start - lines.len() as isize
    } else {
        old_start + hunk.old_count as isize
    };
    let inserted_new_start = if up {
        new_start - lines.len() as isize
    } else {
        new_start + hunk.new_count as isize
    };

    let mut out = Vec::with_capacity(lines.len());
    for (offset, &line) in lines.iter().enumerate() {
        let old_bom = if inserted_old_start + offset as isize == 0
            && range.old_file_has_utf8_bom == Some(true)
        {
            "\u{FEFF}"
        } else {
            ""
        };
        let new_bom = if inserted_new_start + offset as isize == 0
            && range.new_file_has_utf8_bom == Some(true)
        {
            "\u{FEFF}"
        } else {
            ""
        };
        let old_line = format!("{old_bom}{line}");
        let new_line = format!("{new_bom}{line}");
        if old_line == new_line {
            out.push(format!(" {new_line}"));
        } else {
            out.push(format!("-{old_line}"));
            out.push(format!("+{new_line}"));
        }
    }
    out
}

fn expansion_line_ending_provenance(
    lines: &[String],
    revealed: &[LineEnding],
    diff_uses_crlf_transport: bool,
) -> Vec<Option<LineEndingProvenance>> {
    let mut new_side_index = 0usize;
    lines
        .iter()
        .map(|line| {
            let marker = first_char(line)?;
            if !matches!(marker, ' ' | '+' | '-') {
                return None;
            }
            let ending = revealed
                .get(new_side_index)
                .copied()
                .unwrap_or(LineEnding::Lf);
            if marker != '-' {
                new_side_index += 1;
            }
            Some(LineEndingProvenance {
                ending,
                body_carries_crlf_ending: ending == LineEnding::Crlf && !diff_uses_crlf_transport,
            })
        })
        .collect()
}

fn append_no_newline_marker(lines: &mut Vec<String>, crlf_diff: bool) {
    if lines.is_empty() {
        return;
    }
    let transport = if crlf_diff { "\r" } else { "" };
    let marker = format!("\\ No newline at end of file{transport}");
    let paired = lines.len() >= 2
        && lines[lines.len() - 1].starts_with('+')
        && lines[lines.len() - 2].starts_with('-');
    if paired {
        let added = format!("{}{transport}", lines.pop().expect("added"));
        let removed = format!("{}{transport}", lines.pop().expect("removed"));
        lines.push(removed);
        lines.push(marker.clone());
        lines.push(added);
        lines.push(marker);
    } else if let Some(last) = lines.last_mut() {
        last.push_str(transport);
        lines.push(marker);
    }
}

fn apply_expansion(text: &str, hunk: &DiffHunk, up: bool, ctx: &[String], k: usize) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let h = hunk.header_line;
    let body_end = hunk.end_line + 1;
    let header_raw = lines.get(h).copied().unwrap_or("");
    let header_ending = if header_raw.ends_with('\r') { "\r" } else { "" };
    let header_text = header_raw.strip_suffix('\r').unwrap_or(header_raw);
    let suffix = match header_text.find(" @@") {
        Some(pos) => &header_text[pos + 3..],
        None => "",
    };

    let mut old_start = hunk.old_start as isize;
    let mut new_start = hunk.new_start as isize;
    let old_count = hunk.old_count;
    let new_count = hunk.new_count;
    if up {
        old_start += if old_count == 0 {
            1 - k as isize
        } else {
            -(k as isize)
        };
        new_start += if new_count == 0 {
            1 - k as isize
        } else {
            -(k as isize)
        };
    } else {
        if old_count == 0 {
            old_start += 1;
        }
        if new_count == 0 {
            new_start += 1;
        }
    }
    let header = format!(
        "@@ -{},{} +{},{} @@{suffix}{header_ending}",
        old_start.max(0),
        old_count + k,
        new_start.max(0),
        new_count + k
    );

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + ctx.len());
    out.extend(lines[..h].iter().map(|&s| s.to_owned()));
    out.push(header);
    if up {
        out.extend(ctx.iter().cloned());
        out.extend(lines[h + 1..].iter().map(|&s| s.to_owned()));
    } else {
        out.extend(lines[h + 1..body_end].iter().map(|&s| s.to_owned()));
        out.extend(ctx.iter().cloned());
        out.extend(lines[body_end..].iter().map(|&s| s.to_owned()));
    }
    out.join("\n")
}

fn drop_header_between(text: &str, first: usize) -> Option<(String, usize)> {
    let model = parse_diff(text)?;
    let all: Vec<&DiffHunk> = model.files.iter().flat_map(|f| f.hunks.iter()).collect();
    let a = *all.get(first)?;
    let b = *all.get(first + 1)?;
    if b.header_line != a.end_line + 1 {
        return None;
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let header_ending = if lines.get(a.header_line).is_some_and(|l| l.ends_with('\r')) {
        "\r"
    } else {
        ""
    };
    let next_ending = if lines.get(b.header_line).is_some_and(|l| l.ends_with('\r')) {
        "\r"
    } else {
        ""
    };
    if header_ending != next_ending {
        return None;
    }
    let ctx_suffix = if a.context.is_empty() {
        String::new()
    } else {
        format!(" {}", a.context)
    };
    let header = format!(
        "@@ -{},{} +{},{} @@{ctx_suffix}{header_ending}",
        a.old_start,
        a.old_count + b.old_count,
        a.new_start,
        a.new_count + b.new_count
    );
    let mut out = Vec::with_capacity(lines.len() - 1);
    out.extend_from_slice(&lines[..a.header_line]);
    out.push(&header);
    out.extend_from_slice(&lines[a.header_line + 1..b.header_line]);
    out.extend_from_slice(&lines[b.header_line + 1..]);
    Some((out.join("\n"), b.header_line))
}

fn join_adjacent(
    text: &str,
    baseline: &str,
    hunks: &mut Vec<MutableHunk>,
    first: usize,
) -> Option<(String, String)> {
    if first + 1 >= hunks.len() {
        return None;
    }
    {
        let a = &hunks[first];
        let b = &hunks[first + 1];
        if a.abs_path.is_none() || a.abs_path != b.abs_path {
            return None;
        }
        if a.commit_sha != b.commit_sha {
            return None;
        }
        if a.new_start + a.new_count != b.new_start {
            return None;
        }
        if !is_writable(a) || !is_writable(b) {
            return None;
        }
    }
    let (joined_text, _) = drop_header_between(text, first)?;
    let (joined_base, _) = drop_header_between(baseline, first)?;
    let removed = hunks.remove(first + 1);
    hunks[first].new_count += removed.new_count;
    hunks[first].old_no_trailing_newline |= removed.old_no_trailing_newline;
    hunks[first].new_no_trailing_newline |= removed.new_no_trailing_newline;
    Some((joined_text, joined_base))
}

struct ExpandRequest<'a> {
    current: &'a str,
    baseline: &'a str,
    cursor_line: usize,
    up_in: Option<bool>,
    amount: usize,
}

fn expand_context_inner(
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    hunks: &mut Vec<MutableHunk>,
    req: ExpandRequest<'_>,
) -> Option<ExpandResult> {
    let ExpandRequest {
        current,
        baseline,
        cursor_line,
        up_in,
        amount,
    } = req;
    let model = parse_diff(current)?;
    let at = locate_hunk_at(&model, cursor_line)?;
    let content = new_side_text(ws, cache, at.file)?;
    let range = hunks.get(at.index)?.clone();
    let content_lines_with_endings = file_content_lines(&content);
    let file_line_endings: Vec<LineEnding> = content_lines_with_endings
        .iter()
        .map(|l| l.ending)
        .collect();
    let file_lines: Vec<&str> = content.split('\n').collect();
    let file_has_trailing_newline = content.ends_with('\n');
    let indexed_hunks: Vec<(usize, &MutableHunk)> = hunks.iter().enumerate().collect();
    let (down_from, room) = hunk_room(at.index, &range, &indexed_hunks, file_line_endings.len());

    let target = at.hunk;
    let index = at.index;
    let up = match up_in {
        Some(dir) => dir,
        None => {
            let mut dir = (cursor_line * 2) <= (target.header_line + 1 + target.end_line);
            if dir && room.up == 0 {
                dir = false;
            }
            if !dir && room.down == 0 {
                dir = true;
            }
            dir
        }
    };
    let avail = if up { room.up } else { room.down };
    let k = amount.min(avail);
    if k == 0 {
        return None;
    }

    let context_start = if up {
        splice_start(&range) - k
    } else {
        down_from
    };
    let revealed_lines = &file_lines[context_start..context_start + k];
    let revealed_endings = &file_line_endings[context_start..context_start + k];
    let mut ctx = expansion_body_lines(revealed_lines, target, &range, up);
    let current_uses_crlf = current
        .split('\n')
        .nth(target.header_line)
        .is_some_and(|l| l.ends_with('\r'));
    let reveals_unterminated_eof =
        !up && !file_has_trailing_newline && context_start + k == file_lines.len();
    if reveals_unterminated_eof {
        append_no_newline_marker(&mut ctx, current_uses_crlf);
    }
    let inserted_line_endings =
        expansion_line_ending_provenance(&ctx, revealed_endings, current_uses_crlf);
    let revealed = if up {
        RevealedRange {
            from: splice_start(&range) - k + 1,
            to: splice_start(&range),
        }
    } else {
        RevealedRange {
            from: down_from + 1,
            to: down_from + k,
        }
    };

    let base_model = parse_diff(baseline)?;
    let base_hunks: Vec<&DiffHunk> = base_model
        .files
        .iter()
        .flat_map(|f| f.hunks.iter())
        .collect();
    let base_hunk = *base_hunks.get(index)?;
    let mut base_ctx = expansion_body_lines(revealed_lines, base_hunk, &range, up);
    if reveals_unterminated_eof {
        let base_crlf = baseline
            .split('\n')
            .nth(base_hunk.header_line)
            .is_some_and(|l| l.ends_with('\r'));
        append_no_newline_marker(&mut base_ctx, base_crlf);
    }

    let text = apply_expansion(current, target, up, &ctx, k);
    let new_baseline = apply_expansion(baseline, base_hunk, up, &base_ctx, k);

    if reveals_unterminated_eof {
        hunks[index].old_no_trailing_newline = true;
        hunks[index].new_no_trailing_newline = true;
    }
    let zero_count = hunks[index].new_count == 0;
    hunks[index].new_count += k;
    if zero_count {
        hunks[index].new_start = if up {
            (hunks[index].new_start as isize + 1 - k as isize).max(0) as usize
        } else {
            hunks[index].new_start + 1
        };
    } else if up {
        hunks[index].new_start = hunks[index].new_start.saturating_sub(k);
    }

    let inserted_at = if up {
        target.header_line + 1
    } else {
        target.end_line + 1
    };
    let inserted_rows = ctx.len();
    let joined = if up && index == 0 {
        None
    } else {
        join_adjacent(
            &text,
            &new_baseline,
            hunks,
            if up { index - 1 } else { index },
        )
    };
    let removed_at = joined.as_ref().map(|_| {
        if up {
            inserted_at - 1
        } else {
            inserted_at
        }
    });
    let moved = |n: usize| -> usize {
        let plus = if n >= inserted_at { inserted_rows } else { 0 };
        let minus = usize::from(removed_at.is_some_and(|r| n > r));
        (n + plus).saturating_sub(minus)
    };
    let merged_header = if removed_at.is_some() && up && index > 0 {
        model
            .files
            .iter()
            .flat_map(|f| f.hunks.iter())
            .nth(index - 1)
            .map(|h| h.header_line)
    } else {
        None
    };
    let cursor_after = if let (Some(mh), Some(rem)) = (merged_header, removed_at)
        && cursor_line == rem
    {
        mh
    } else {
        moved(cursor_line)
    };

    let (final_text, final_baseline) = joined.unwrap_or((text, new_baseline));
    Some(ExpandResult {
        text: final_text,
        baseline: final_baseline,
        cursor_line: cursor_after,
        inserted_at,
        inserted: inserted_rows,
        inserted_line_endings,
        up,
        removed_at,
        revealed,
    })
}

//
// Incremental live diff highlighter
//

#[derive(Clone)]
struct DiffSide {
    file_name: Option<String>,
    language: Arc<dyn Language>,
}

struct LocalDiffLineEdit {
    new_diff_line: usize,
    before: Line,
    after: String,
}

fn diff_file_side(file: &DiffFile, is_old: bool, langs: &DiffFileLanguages) -> DiffSide {
    if is_old {
        DiffSide {
            file_name: file.old_path.clone().or_else(|| file.new_path.clone()),
            language: Arc::clone(&langs.old_language),
        }
    } else {
        DiffSide {
            file_name: file.new_path.clone().or_else(|| file.old_path.clone()),
            language: Arc::clone(&langs.new_language),
        }
    }
}

fn diff_file_index_at(model: &DiffModel, line: usize) -> Option<usize> {
    let idx = model.files.partition_point(|file| file.end_line < line);
    let file = model.files.get(idx)?;
    (line >= file.header_line).then_some(idx)
}

fn diff_side_at(
    model: Option<&DiffModel>,
    line: usize,
    languages: &[DiffFileLanguages],
) -> DiffSide {
    let Some(model) = model else {
        return DiffSide {
            file_name: None,
            language: plain_text_language(),
        };
    };
    let Some(file_idx) = diff_file_index_at(model, line) else {
        return DiffSide {
            file_name: None,
            language: plain_text_language(),
        };
    };
    let is_old = model.lines.get(line).map(|l| l.kind) == Some(DiffLineKind::Del);
    diff_file_side(&model.files[file_idx], is_old, &languages[file_idx])
}

fn old_line_spans_at(
    model: Option<&DiffModel>,
    line: usize,
    old_file_lines: Option<&(dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync)>,
) -> Option<Vec<Span>> {
    let model = model?;
    let entry = model.lines.get(line)?;
    if entry.kind != DiffLineKind::Del {
        return None;
    }
    let old_line = entry.old_line?;
    let file_idx = diff_file_index_at(model, line)?;
    old_file_lines?(file_idx)?
        .get(old_line)
        .map(|l| l.spans.clone())
}

fn diff_line_render(line_text: &str, file_side: &DiffSide, old_spans: Option<&[Span]>) -> Line {
    if line_text.is_empty() {
        return Line::default();
    }
    if line_text.starts_with("@@ ") {
        return Line::single_span(line_text, TokenClass::DiffHunk);
    }
    let marker_ch = line_text.chars().next().expect("non-empty line");
    let marker = &line_text[..marker_ch.len_utf8()];
    let cls = match marker_ch {
        '+' => TokenClass::DiffAdd,
        '-' => TokenClass::DiffDel,
        _ => TokenClass::Whitespace,
    };
    let mut spans = vec![Span::simple(0, marker, cls)];
    let code = &line_text[marker.len()..];
    let old_text: Option<String> =
        old_spans.map(|sp| sp.iter().map(|s| s.text.as_str()).collect());
    let use_old = old_text
        .as_deref()
        .is_some_and(|ot| ot == code || format!("{ot}\r") == code);

    let fallback_lines;
    let content_spans: &[Span] = if use_old {
        old_spans.unwrap_or(&[])
    } else {
        fallback_lines =
            file_side
                .language
                .highlight_lines(code, file_side.file_name.as_deref(), false);
        fallback_lines
            .first()
            .map_or(&[], |l| l.spans.as_slice())
    };
    for s in content_spans {
        let mut shifted = s.clone();
        shifted.col += 1;
        spans.push(shifted);
    }
    if use_old
        && let Some(ref ot) = old_text
        && ot != code
    {
        spans.push(Span::simple(
            cp_len(ot) + 1,
            &code[ot.len()..],
            TokenClass::Whitespace,
        ));
    }
    let bg = match marker_ch {
        '+' => Some(LineBg::Add),
        '-' => Some(LineBg::Del),
        _ => None,
    };
    let mut line = Line::with_spans(line_text, spans);
    line.bg = bg;
    line
}

fn local_diff_line_edit(
    old_raw: &[&str],
    new_raw: &[&str],
    old_highlighted: &[Line],
    changed_start: usize,
    common_suffix: usize,
) -> Option<LocalDiffLineEdit> {
    let old_changed = &old_raw[changed_start..old_raw.len() - common_suffix];
    let new_changed = &new_raw[changed_start..new_raw.len() - common_suffix];
    let (before_line, after_line) = if old_changed.len() == 1
        && new_changed.len() == 1
        && matches!(first_char(old_changed[0]), Some('+' | ' '))
        && first_char(old_changed[0]) == first_char(new_changed[0])
    {
        (changed_start, changed_start)
    } else if old_changed.len() == 1
        && new_changed.len() == 2
        && first_char(old_changed[0]) == Some(' ')
        && new_changed[0] == format!("-{}", strip_first_char(old_changed[0]))
        && first_char(new_changed[1]) == Some('+')
    {
        (changed_start, changed_start + 1)
    } else {
        return None;
    };

    let highlighted = old_highlighted.get(before_line)?;
    let raw = *old_raw.get(before_line)?;
    let marker_ch = first_char(raw)?;
    let marker_str = &raw[..marker_ch.len_utf8()];
    let marker_span = highlighted.spans.first()?;
    if marker_span.col != 0
        || marker_span.text != marker_str
        || marker_span.text.chars().count() != 1
    {
        return None;
    }
    let before = Line::with_spans(
        &raw[marker_str.len()..],
        highlighted.spans[1..]
            .iter()
            .map(|s| {
                let mut c = s.clone();
                c.col = c.col.saturating_sub(1);
                c
            })
            .collect(),
    );
    Some(LocalDiffLineEdit {
        new_diff_line: after_line,
        before,
        after: strip_first_char(new_raw[after_line]).to_owned(),
    })
}

#[derive(Clone)]
struct CompleteHighlightSnapshot {
    file_text: HashMap<String, Arc<str>>,
    hunks: Vec<MutableHunk>,
}

struct CompleteHunkSide<'a> {
    hunk: &'a DiffHunk,
    is_old: bool,
    complete: &'a [Line],
    file_side: &'a DiffSide,
    line_offset: isize,
}

fn apply_complete_hunk_side(
    raw_lines: &[&str],
    model: &DiffModel,
    lines: &mut [Line],
    side: CompleteHunkSide<'_>,
) {
    let CompleteHunkSide {
        hunk,
        is_old,
        complete,
        file_side,
        line_offset,
    } = side;
    for line in (hunk.header_line + 1)..=hunk.end_line {
        let Some(entry) = model.lines.get(line) else {
            continue;
        };
        let (included, source_line) = if is_old {
            (entry.kind == DiffLineKind::Del, entry.old_line)
        } else {
            (
                matches!(entry.kind, DiffLineKind::Ctx | DiffLineKind::Add),
                entry.new_line,
            )
        };
        let Some(sl) = source_line else {
            continue;
        };
        if !included {
            continue;
        }
        let target_idx = sl as isize + line_offset;
        let spans = (target_idx >= 0)
            .then(|| complete.get(target_idx as usize).map(|l| l.spans.as_slice()))
            .flatten();
        lines[line] = diff_line_render(raw_lines[line], file_side, spans);
    }
}

fn rehighlight_hunk_side(
    raw_lines: &[&str],
    model: &DiffModel,
    lines: &mut [Line],
    hunk: &DiffHunk,
    is_old: bool,
    file_side: &DiffSide,
) {
    let mut fragment: Vec<(usize, &str)> = Vec::new();
    for (line, &raw) in raw_lines
        .iter()
        .enumerate()
        .take(hunk.end_line + 1)
        .skip(hunk.header_line + 1)
    {
        let kind = model.lines.get(line).map(|l| l.kind);
        let included = if is_old {
            matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Del))
        } else {
            matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Add))
        };
        if included {
            fragment.push((line, strip_first_char(raw)));
        }
    }
    let joined = fragment
        .iter()
        .map(|&(_, code)| code)
        .collect::<Vec<_>>()
        .join("\n");
    let mid_file = (if is_old {
        hunk.old_start
    } else {
        hunk.new_start
    }) > 1;
    let highlighted =
        file_side
            .language
            .highlight_lines(&joined, file_side.file_name.as_deref(), mid_file);
    for (idx, &(diff_line, _)) in fragment.iter().enumerate() {
        if is_old && model.lines.get(diff_line).map(|l| l.kind) == Some(DiffLineKind::Ctx) {
            continue;
        }
        lines[diff_line] = diff_line_render(
            raw_lines[diff_line],
            file_side,
            highlighted.get(idx).map(|l| l.spans.as_slice()),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn rehighlight_touched_hunks(
    full_text: &str,
    raw_lines: &[&str],
    model: Option<&DiffModel>,
    lines: &mut [Line],
    changed_start: usize,
    changed_end: usize,
    old_file_lines: Option<&(dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync)>,
    languages: &[DiffFileLanguages],
    complete_files: Option<&CompleteHighlightSnapshot>,
    complete_highlighters: &mut HashMap<String, Box<dyn Highlighter>>,
    local_edit: Option<&LocalDiffLineEdit>,
    line_endings: Option<&[Option<LineEndingProvenance>]>,
) {
    let Some(model) = model else {
        return;
    };
    let changed_last = changed_start.max(changed_end.saturating_sub(1));

    struct TouchedFile<'a> {
        file_index: usize,
        old_side: DiffSide,
        new_side: DiffSide,
        touched: Vec<(&'a DiffHunk, Option<&'a MutableHunk>)>,
    }

    let mut stateful_files = Vec::new();
    let mut hunk_index = 0usize;
    for (file_index, file) in model.files.iter().enumerate() {
        let old_side = diff_file_side(file, true, &languages[file_index]);
        let new_side = diff_file_side(file, false, &languages[file_index]);
        let mut touched = Vec::new();
        for hunk in &file.hunks {
            let cur_idx = hunk_index;
            hunk_index += 1;
            if (old_side.language.highlight_full_file_on_diff_edit()
                || new_side.language.highlight_full_file_on_diff_edit())
                && changed_last >= hunk.header_line
                && changed_start <= hunk.end_line
            {
                touched.push((
                    hunk,
                    complete_files.and_then(|cf| cf.hunks.get(cur_idx)),
                ));
            }
        }
        if !touched.is_empty() {
            stateful_files.push(TouchedFile {
                file_index,
                old_side,
                new_side,
                touched,
            });
        }
    }
    if stateful_files.is_empty() {
        return;
    }

    let mut full_new_files: Option<HashMap<String, String>> = None;
    let mut applied_new_paths: HashSet<String> = HashSet::new();

    for tf in stateful_files {
        if tf.old_side.language.highlight_full_file_on_diff_edit() {
            let complete_old = old_file_lines.and_then(|f| f(tf.file_index));
            for &(hunk, _) in &tf.touched {
                if let Some(ref co) = complete_old {
                    apply_complete_hunk_side(
                        raw_lines,
                        model,
                        lines,
                        CompleteHunkSide {
                            hunk,
                            is_old: true,
                            complete: co,
                            file_side: &tf.old_side,
                            line_offset: 0,
                        },
                    );
                } else {
                    rehighlight_hunk_side(raw_lines, model, lines, hunk, true, &tf.old_side);
                }
            }
        }

        if tf.new_side.language.highlight_full_file_on_diff_edit() {
            if let Some(le) = local_edit
                && tf
                    .touched
                    .iter()
                    .any(|&(h, _)| le.new_diff_line > h.header_line && le.new_diff_line <= h.end_line)
                && let Some(locally_hl) = tf
                    .new_side
                    .language
                    .highlight_diff_line_edit_locally(&le.before, &le.after)
            {
                lines[le.new_diff_line] = diff_line_render(
                    raw_lines[le.new_diff_line],
                    &tf.new_side,
                    Some(&locally_hl.spans),
                );
                continue;
            }

            let writable_path = tf
                .touched
                .iter()
                .find_map(|&(_, info)| {
                    let i = info?;
                    is_writable(i).then_some(i.abs_path.as_deref()).flatten()
                });

            let complete_text = if let (Some(path), Some(cf)) = (writable_path, complete_files) {
                let map = full_new_files.get_or_insert_with(|| {
                    let computed_endings;
                    let endings = match line_endings {
                        Some(e) => e,
                        None => {
                            computed_endings = diff_line_ending_provenance(
                                full_text,
                                &cf.file_text,
                                &cf.hunks,
                                None,
                                Some(model),
                                None,
                            );
                            &computed_endings
                        }
                    };
                    collect_file_outputs(
                        full_text,
                        &cf.file_text,
                        &cf.hunks,
                        endings,
                        None,
                        Some(model),
                        None,
                    )
                    .1
                });
                map.get(path).cloned()
            } else {
                None
            };

            if let (Some(ct), Some(path), Some(cf)) =
                (complete_text, writable_path, complete_files)
            {
                let key = format!("{}\0{path}", tf.new_side.language.id());
                if applied_new_paths.insert(key.clone()) {
                    let complete_new: Vec<Line> =
                        if let Some(hl) = complete_highlighters.get_mut(&key) {
                            hl.update(&ct).to_vec()
                        } else {
                            let hl = tf
                                .new_side
                                .language
                                .create_highlighter(&ct, tf.new_side.file_name.as_deref());
                            let initial_lines = hl.lines().to_vec();
                            complete_highlighters.insert(key, hl);
                            initial_lines
                        };

                    struct CompleteEntry<'a> {
                        hunk: &'a DiffHunk,
                        info: &'a MutableHunk,
                        side: DiffSide,
                    }
                    let mut entries = Vec::new();
                    let mut idx = 0usize;
                    for (fi, f) in model.files.iter().enumerate() {
                        let side = diff_file_side(f, false, &languages[fi]);
                        for h in &f.hunks {
                            let cur = idx;
                            idx += 1;
                            if let Some(info) = cf.hunks.get(cur)
                                && info.abs_path.as_deref() == Some(path)
                                && is_writable(info)
                            {
                                entries.push(CompleteEntry {
                                    hunk: h,
                                    info,
                                    side: side.clone(),
                                });
                            }
                        }
                    }
                    entries.sort_by_key(|e| splice_start(e.info));
                    let mut delta: isize = 0;
                    for entry in entries {
                        let start = splice_start(entry.info) as isize;
                        if entry.side.language.id() == tf.new_side.language.id() {
                            let h_start = side_start(entry.hunk.new_start, entry.hunk.new_count) as isize;
                            apply_complete_hunk_side(
                                raw_lines,
                                model,
                                lines,
                                CompleteHunkSide {
                                    hunk: entry.hunk,
                                    is_old: false,
                                    complete: &complete_new,
                                    file_side: &entry.side,
                                    line_offset: start + delta - h_start,
                                },
                            );
                        }
                        delta += entry.hunk.new_count as isize - entry.info.new_count as isize;
                    }
                }
            } else {
                for &(hunk, _) in &tf.touched {
                    rehighlight_hunk_side(raw_lines, model, lines, hunk, false, &tf.new_side);
                }
            }
        }
    }
}

type OldFileLinesFn = Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>;
type DiffLanguagesFn = Arc<dyn Fn(&str, &DiffModel) -> Vec<DiffFileLanguages> + Send + Sync>;

/// Incremental syntax highlighter for unified diffs.
pub struct DiffHighlighter {
    text: String,
    lines: Vec<Line>,
    old_file_lines: Option<OldFileLinesFn>,
    languages_for: DiffLanguagesFn,
    complete_files: Option<CompleteHighlightSnapshot>,
    complete_highlighters: HashMap<String, Box<dyn Highlighter>>,
}

impl DiffHighlighter {
    pub fn update_with_endings(
        &mut self,
        next: &str,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> &[Line] {
        if next == self.text {
            return &self.lines;
        }
        let old_raw: Vec<&str> = self.text.split('\n').collect();
        let new_raw: Vec<&str> = next.split('\n').collect();
        let min_len = old_raw.len().min(new_raw.len());
        let mut p = 0usize;
        while p < min_len && old_raw[p] == new_raw[p] {
            p += 1;
        }
        let mut s = 0usize;
        while s < min_len - p && old_raw[old_raw.len() - 1 - s] == new_raw[new_raw.len() - 1 - s] {
            s += 1;
        }
        let local_edit = local_diff_line_edit(&old_raw, &new_raw, &self.lines, p, s);
        let model = parse_diff(next);
        let next_languages = match model.as_ref() {
            Some(m) => (self.languages_for)(next, m),
            None => Vec::new(),
        };
        let old_fn = self.old_file_lines.as_deref();
        let recolored: Vec<Line> = new_raw[p..new_raw.len() - s]
            .iter()
            .enumerate()
            .map(|(i, &l)| {
                let side = diff_side_at(model.as_ref(), p + i, &next_languages);
                let old_sp = old_line_spans_at(model.as_ref(), p + i, old_fn);
                diff_line_render(l, &side, old_sp.as_deref())
            })
            .collect();

        let mut next_lines = Vec::with_capacity(new_raw.len());
        next_lines.extend_from_slice(&self.lines[..p]);
        next_lines.extend(recolored);
        next_lines.extend_from_slice(&self.lines[old_raw.len() - s..]);

        rehighlight_touched_hunks(
            next,
            &new_raw,
            model.as_ref(),
            &mut next_lines,
            p,
            new_raw.len() - s,
            old_fn,
            &next_languages,
            self.complete_files.as_ref(),
            &mut self.complete_highlighters,
            local_edit.as_ref(),
            line_endings,
        );

        self.lines = next_lines;
        self.text.clear();
        self.text.push_str(next);
        &self.lines
    }
}

impl Highlighter for DiffHighlighter {
    fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn update(&mut self, text: &str) -> &[Line] {
        self.update_with_endings(text, None)
    }
}

struct NoHighlightWorkspace;

impl DiffWorkspace for NoHighlightWorkspace {
    fn resolve(&self, _path: &str) -> Option<String> {
        None
    }

    fn read(&self, _abs_path: &str) -> Option<String> {
        None
    }
}

fn create_diff_highlighter(
    initial_text: &str,
    seed: Option<&[Line]>,
    old_file_lines: Option<OldFileLinesFn>,
    languages_for: Option<DiffLanguagesFn>,
    complete_files: Option<CompleteHighlightSnapshot>,
    initial_line_endings: Option<&[Option<LineEndingProvenance>]>,
) -> DiffHighlighter {
    let languages_for = languages_for.unwrap_or_else(|| {
        Arc::new(|text: &str, model: &DiffModel| diff_languages(text, model, &NoHighlightWorkspace))
    });
    let mut complete_highlighters = HashMap::new();
    let lines = match seed {
        Some(s) => s.to_vec(),
        None => {
            let initial_raw: Vec<&str> = initial_text.split('\n').collect();
            let initial_model = parse_diff(initial_text);
            let initial_langs = match initial_model.as_ref() {
                Some(m) => languages_for(initial_text, m),
                None => Vec::new(),
            };
            let old_fn = old_file_lines.as_deref();
            let mut rendered: Vec<Line> = initial_raw
                .iter()
                .enumerate()
                .map(|(idx, &line)| {
                    let side = diff_side_at(initial_model.as_ref(), idx, &initial_langs);
                    let old_sp = old_line_spans_at(initial_model.as_ref(), idx, old_fn);
                    diff_line_render(line, &side, old_sp.as_deref())
                })
                .collect();
            if initial_model.is_some() {
                rehighlight_touched_hunks(
                    initial_text,
                    &initial_raw,
                    initial_model.as_ref(),
                    &mut rendered,
                    0,
                    initial_raw.len(),
                    old_fn,
                    &initial_langs,
                    complete_files.as_ref(),
                    &mut complete_highlighters,
                    None,
                    initial_line_endings,
                );
            }
            rendered
        }
    };

    DiffHighlighter {
        text: initial_text.to_owned(),
        lines,
        old_file_lines,
        languages_for,
        complete_files,
        complete_highlighters,
    }
}

//
// Blame targets
//

type CommitLines = HashMap<String, Vec<Vec<String>>>;

fn commit_regions(commits: &[CommitHeader], model: &DiffModel) -> Vec<(String, usize, usize)> {
    commits
        .iter()
        .enumerate()
        .map(|(idx, commit)| {
            let limit = commits.get(idx + 1).map_or(model.lines.len(), |c| c.line);
            let mut end = commit.line + 1;
            while end < limit
                && model.lines.get(end).map(|l| l.kind) == Some(DiffLineKind::Other)
            {
                end += 1;
            }
            (commit.sha.clone(), commit.line, end)
        })
        .collect()
}

fn compute_commit_lines_with_headers(
    slice: &LineSlice<'_>,
    model: Option<&DiffModel>,
    commits: &[CommitHeader],
) -> CommitLines {
    let Some(model) = model else {
        return HashMap::new();
    };
    let regions = commit_regions(commits, model);
    let mut out: CommitLines = HashMap::new();
    for (sha, start, end) in regions {
        let region_lines: Vec<String> = (start..end)
            .map(|idx| without_transport_cr(slice.line(idx)).to_owned())
            .collect();
        out.entry(sha).or_default().push(region_lines);
    }
    out
}

fn unchanged_lines(current: &[&str], before: &[String]) -> Vec<bool> {
    let min_len = current.len().min(before.len());
    let mut head = 0usize;
    while head < min_len && current[head] == before[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < min_len - head
        && current[current.len() - 1 - tail] == before[before.len() - 1 - tail]
    {
        tail += 1;
    }
    let mut unchanged: Vec<bool> = (0..current.len())
        .map(|i| i < head || i >= current.len() - tail)
        .collect();
    let a = &current[head..current.len() - tail];
    let b = &before[head..before.len() - tail];
    if a.len().saturating_mul(b.len()) > MAX_COMPARED_LINE_PAIRS {
        return unchanged;
    }
    let width = b.len() + 1;
    let mut shared = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            shared[i * width + j] = if a[i] == b[j] {
                shared[(i + 1) * width + j + 1] + 1
            } else {
                shared[(i + 1) * width + j].max(shared[i * width + j + 1])
            };
        }
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            unchanged[head + i] = true;
            i += 1;
            j += 1;
        } else if shared[(i + 1) * width + j] >= shared[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    unchanged
}

//
// Diff count contexts reconstruction
//

fn hunk_side_has_no_newline(
    hunk: &DiffHunk,
    is_old: bool,
    raw: &LineSlice<'_>,
    diff_lines: &[DiffLine],
) -> bool {
    for i in (hunk.header_line + 1)..=hunk.end_line {
        let kind = diff_lines.get(i).map(|l| l.kind);
        let belongs = kind == Some(DiffLineKind::Ctx)
            || (is_old && kind == Some(DiffLineKind::Del))
            || (!is_old && kind == Some(DiffLineKind::Add));
        if belongs
            && raw
                .get(i + 1)
                .is_some_and(|next| without_transport_cr(next) == "\\ No newline at end of file")
        {
            return true;
        }
    }
    false
}

fn reconstruct_new_side(
    file: &DiffFile,
    old_lines: &[Line],
    raw: &LineSlice<'_>,
    diff_lines: &[DiffLine],
) -> String {
    let mut lines: Vec<String> = old_lines.iter().map(|l| l.text.clone()).collect();
    let old_trailing_newline = lines.len() > 1 && lines.last().is_some_and(String::is_empty);
    let old_line_count = if lines.len() == 1 && lines[0].is_empty() {
        0
    } else {
        lines.len() - usize::from(old_trailing_newline)
    };
    let mut trailing_newline = old_trailing_newline;
    let mut hunks: Vec<&DiffHunk> = file.hunks.iter().collect();
    hunks.sort_by(|a, b| {
        side_start(b.old_start, b.old_count)
            .cmp(&side_start(a.old_start, a.old_count))
            .then_with(|| b.header_line.cmp(&a.header_line))
    });
    for hunk in hunks {
        let mut replacement = Vec::new();
        let header_crlf = raw
            .get(hunk.header_line)
            .is_some_and(|h| h.ends_with('\r'));
        for i in (hunk.header_line + 1)..=hunk.end_line {
            if matches!(
                diff_lines.get(i).map(|l| l.kind),
                Some(DiffLineKind::Ctx | DiffLineKind::Add)
            ) {
                let mut t = strip_first_char(raw.line(i));
                if header_crlf && let Some(s) = t.strip_suffix('\r') {
                    t = s;
                }
                replacement.push(t.to_owned());
            }
        }
        let start = side_start(hunk.old_start, hunk.old_count);
        if start + hunk.old_count == old_line_count {
            let old_no_nl = hunk_side_has_no_newline(hunk, true, raw, diff_lines);
            let new_no_nl = hunk_side_has_no_newline(hunk, false, raw, diff_lines);
            if old_no_nl || new_no_nl {
                trailing_newline = !new_no_nl;
            } else if old_line_count == 0 && hunk.new_count > 0 {
                trailing_newline = true;
            }
        }
        let end = (start + hunk.old_count).min(lines.len());
        lines.splice(start.min(end)..end, replacement);
    }
    if trailing_newline && !lines.last().is_some_and(String::is_empty) {
        lines.push(String::new());
    }
    if !trailing_newline && lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

//
// Policy helpers
//

fn editable_hunk_info<'a>(
    model: Option<&DiffModel>,
    hunk_offsets: &[usize],
    save_hunks: &'a [MutableHunk],
    row: usize,
) -> Option<&'a MutableHunk> {
    let model = model?;
    let located = locate_hunk_with_offsets(model, hunk_offsets, row)?;
    if row <= located.hunk.header_line {
        return None;
    }
    save_hunks
        .get(located.index)
        .filter(|info| is_writable(info))
}

fn editable_hunk_region(
    model: Option<&DiffModel>,
    hunk_offsets: &[usize],
    save_hunks: &[MutableHunk],
    line_text: &str,
    row: usize,
) -> Option<EditRegionKind> {
    let info = editable_hunk_info(model, hunk_offsets, save_hunks, row)?;
    match first_char(line_text) {
        Some('+' | ' ') => Some(EditRegionKind::Hunk),
        Some('-') if can_resurrect(info) => Some(EditRegionKind::Removed),
        _ => None,
    }
}

fn editable_start(
    model: Option<&DiffModel>,
    hunk_offsets: &[usize],
    save_hunks: &[MutableHunk],
    line_text: &str,
    row: usize,
) -> Option<usize> {
    let info = editable_hunk_info(model, hunk_offsets, save_hunks, row)?;
    if !matches!(first_char(line_text), Some('+' | ' ')) {
        return None;
    }
    let has_bom_prefix = info.new_file_has_utf8_bom == Some(true)
        && model.and_then(|m| m.lines.get(row)).and_then(|l| l.new_line) == Some(0)
        && line_text.chars().nth(1) == Some('\u{FEFF}');
    Some(if has_bom_prefix { 2 } else { 1 })
}

fn diff_logical_end(
    model: Option<&DiffModel>,
    hunk_offsets: &[usize],
    lines: &[String],
    row: usize,
) -> usize {
    let line = lines.get(row).map_or("", String::as_str);
    let length = cp_len(line);
    if !line.ends_with('\r') {
        return length;
    }
    let hunk = model
        .and_then(|m| locate_hunk_with_offsets(m, hunk_offsets, row).map(|lh| lh.hunk));
    let no_trailing_nl = lines
        .get(row + 1)
        .is_some_and(|next| without_transport_cr(next) == "\\ No newline at end of file");
    if let Some(h) = hunk
        && row > h.header_line
        && no_trailing_nl
        && !lines.get(h.header_line).is_some_and(|hdr| hdr.ends_with('\r'))
    {
        return length;
    }
    if row + 1 < lines.len() {
        length.saturating_sub(1)
    } else {
        length
    }
}

//
// DiffSource + DiffEditPolicy implementation
//

struct EditedWorkspace<'a> {
    base: &'a dyn DiffWorkspace,
    edits: &'a HashMap<String, String>,
}

impl DiffWorkspace for EditedWorkspace<'_> {
    fn resolve(&self, path: &str) -> Option<String> {
        self.base.resolve(path)
    }

    fn read(&self, abs_path: &str) -> Option<String> {
        self.edits
            .get(abs_path)
            .cloned()
            .or_else(|| self.base.read(abs_path))
    }

    fn has_utf8_bom(&self, abs_path: &str) -> Option<bool> {
        self.base.has_utf8_bom(abs_path)
    }

    fn read_current(&self, abs_path: &str) -> Option<(String, bool)> {
        if let Some(edited) = self.edits.get(abs_path) {
            return Some((
                edited.clone(),
                self.base.has_utf8_bom(abs_path).unwrap_or(false),
            ));
        }
        self.base.read_current(abs_path)
    }

    fn encode_file(&self, abs_path: &str, text: &str) -> Result<Vec<u8>, String> {
        self.base.encode_file(abs_path, text)
    }

    fn read_blob(&self, object: &str) -> Option<String> {
        self.base.read_blob(object)
    }

    fn blob_has_utf8_bom(&self, object: &str) -> Option<bool> {
        self.base.blob_has_utf8_bom(object)
    }

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, Arc<str>>> {
        self.base.read_blobs(objects)
    }
}

#[derive(Clone)]
struct CachedParse {
    text: Arc<str>,
    line_starts: Arc<Vec<usize>>,
    model: Option<Arc<DiffModel>>,
    hunk_offsets: Arc<Vec<usize>>,
    revision: Option<u64>,
    commits: Arc<OnceLock<Arc<Vec<CommitHeader>>>>,
    messages: Arc<OnceLock<Arc<Vec<CommitMessage>>>>,
}

impl CachedParse {
    fn from_arc(text: Arc<str>, revision: Option<u64>) -> Self {
        let line_starts = Arc::new(compute_line_starts(&text));
        let model = parse_diff(&text).map(Arc::new);
        let hunk_offsets = Arc::new(
            model
                .as_deref()
                .map_or_else(Vec::new, compute_hunk_offsets),
        );
        Self {
            text,
            line_starts,
            model,
            hunk_offsets,
            revision,
            commits: Arc::new(OnceLock::new()),
            messages: Arc::new(OnceLock::new()),
        }
    }

    fn commits(&self) -> &Arc<Vec<CommitHeader>> {
        self.commits.get_or_init(|| {
            let model = self.model.as_deref().unwrap_or(&EMPTY_DIFF_MODEL);
            Arc::new(find_commit_headers_for_diff(
                &self.text,
                Some(&self.line_starts),
                model,
            ))
        })
    }

    fn messages(&self) -> &Arc<Vec<CommitMessage>> {
        self.messages.get_or_init(|| {
            let model = self.model.as_deref().unwrap_or(&EMPTY_DIFF_MODEL);
            Arc::new(find_commit_messages_for_diff(
                &self.text,
                Some(&self.line_starts),
                model,
            ))
        })
    }
}

struct DiffEditState {
    expected_files: HashMap<String, Arc<str>>,
    expected_boms: HashMap<String, bool>,
    unrestored_writes: HashMap<String, String>,
    save_hunks: Vec<MutableHunk>,
    hunks_by_path: Option<HashMap<Option<String>, Vec<usize>>>,
    file_line_counts: HashMap<String, Option<usize>>,
    expected_head: Option<String>,
    unedited_text: Option<Arc<str>>,
    resolved_commits: HashMap<String, Option<String>>,
    blame_root: Option<Option<String>>,
    saved_blame: Option<(Arc<str>, CommitLines)>,
    last_parse: Option<CachedParse>,
}

struct DiffSourceCore {
    ws: Arc<dyn DiffWorkspace>,
    edit: DiffEdit,
    initial_parse: Option<CachedParse>,
    cache: Option<WorkspaceCache>,
    git: Option<Arc<dyn GitRunner>>,
    pending: Option<PendingParses>,
    shown_head: Option<String>,
    shown_ref: Option<String>,
    has_rendered_view: bool,
    state: Mutex<DiffEditState>,
}

impl DiffSourceCore {
    fn parsed_for_text(&self, text: &str) -> CachedParse {
        if let Some(ref init) = self.initial_parse
            && same_str(&init.text, text)
        {
            return init.clone();
        }
        {
            let state = self.state.lock().expect("diff edit state mutex");
            if let Some(ref cached) = state.last_parse
                && same_str(&cached.text, text)
            {
                return cached.clone();
            }
        }
        let built = CachedParse::from_arc(Arc::from(text), None);
        self.state.lock().expect("diff edit state mutex").last_parse = Some(built.clone());
        built
    }

    fn matches_shown_head(&self, sha: &str) -> bool {
        let Some(ref shown) = self.shown_head else {
            return false;
        };
        let Some(ref git) = self.git else {
            return same_commit(sha, shown);
        };
        if !git.supports_resolve_commit() {
            return same_commit(sha, shown);
        }
        {
            let state = self.state.lock().expect("diff edit state mutex");
            if let Some(cached) = state.resolved_commits.get(sha) {
                return cached.as_deref() == Some(shown.as_str());
            }
        }
        let resolved = git.resolve_commit(sha);
        let matches = resolved.as_deref() == Some(shown.as_str());
        self.state
            .lock()
            .expect("diff edit state mutex")
            .resolved_commits
            .insert(sha.to_owned(), resolved);
        matches
    }

    fn editable_message<S: AsRef<str>>(&self, lines: &[S]) -> Option<CommitMessage> {
        find_commit_messages(lines)
            .into_iter()
            .find(|m| self.matches_shown_head(&m.sha))
    }

    fn represented_commit<S: AsRef<str>>(&self, lines: &[S]) -> Option<String> {
        find_commit_headers(lines)
            .into_iter()
            .find(|c| self.matches_shown_head(&c.sha))
            .map(|c| c.sha)
    }

    fn classify(&self, lines: &[String], revision: Option<u64>) -> CachedParse {
        {
            let mut state = self.state.lock().expect("diff edit state mutex");
            if let Some(ref mut cached) = state.last_parse {
                if revision.is_some()
                    && cached.revision == revision
                    && cached.line_starts.len() == lines.len()
                {
                    return cached.clone();
                }
                if (revision.is_none() || cached.revision.is_none())
                    && cached.line_starts.len() == lines.len()
                    && lines_equal_text(lines, &cached.text)
                {
                    if revision.is_some() {
                        cached.revision = revision;
                    }
                    return cached.clone();
                }
            }
        }

        let built = if let Some(ref init) = self.initial_parse
            && init.line_starts.len() == lines.len()
            && lines_equal_text(lines, &init.text)
        {
            let mut c = init.clone();
            c.revision = revision;
            c
        } else {
            CachedParse::from_arc(Arc::from(lines.join("\n")), revision)
        };
        self.state.lock().expect("diff edit state mutex").last_parse = Some(built.clone());
        built
    }

    fn edited_languages(&self, text: &str, model: &DiffModel) -> Vec<DiffFileLanguages> {
        if self.edit.languages.len() == model.files.len() {
            self.edit.languages.clone()
        } else {
            diff_languages(text, model, self.ws.as_ref())
        }
    }

    fn old_file_lines_resolver(
        &self,
        model: &Arc<DiffModel>,
        text: &Arc<str>,
        line_starts: &Arc<Vec<usize>>,
        languages: &[DiffFileLanguages],
    ) -> OldFileLinesFn {
        let base_fn = self.edit.old_file_lines_fn();
        let ws = Arc::clone(&self.ws);
        let model_ref = Arc::clone(model);
        let text_ref = Arc::clone(text);
        let starts_ref = Arc::clone(line_starts);
        let langs_arc = Arc::new(languages.to_vec());
        let (expected_files, expected_boms, hunk_paths) = {
            let state = self.state.lock().expect("diff edit state mutex");
            let mut by_file = vec![None; model_ref.files.len()];
            let mut gi = 0usize;
            for (fi, f) in model_ref.files.iter().enumerate() {
                for _ in &f.hunks {
                    if by_file[fi].is_none()
                        && let Some(Some(p)) = state.save_hunks.get(gi).map(|h| &h.abs_path)
                    {
                        by_file[fi] = Some(p.clone());
                    }
                    gi += 1;
                }
            }
            (
                state.expected_files.clone(),
                state.expected_boms.clone(),
                Arc::new(by_file),
            )
        };
        let cached: Mutex<Option<(usize, Vec<Line>)>> = Mutex::new(None);
        Arc::new(move |file_index| {
            if let Some(lines) = base_fn(file_index) {
                return Some(lines);
            }
            if let Some((idx, ref lines)) = *cached.lock().expect("lazy old_file_lines mutex")
                && idx == file_index
            {
                return Some(lines.clone());
            }
            let file = model_ref.files.get(file_index)?;
            let old_lang = langs_arc.get(file_index)?.old_language.as_ref();
            let new_file = hunk_paths
                .get(file_index)
                .and_then(|p| p.as_deref())
                .and_then(|abs| {
                    let ft = expected_files.get(abs)?;
                    Some((ft.as_ref(), expected_boms.get(abs).copied()))
                });
            let built = compute_old_file_lines(
                file,
                old_lang,
                &text_ref,
                &starts_ref,
                &model_ref.lines,
                ws.as_ref(),
                new_file,
            )?;
            *cached.lock().expect("lazy old_file_lines mutex") = Some((file_index, built.clone()));
            Some(built)
        })
    }

    fn compute_stateful_edits(
        &self,
        text: &str,
        model: &DiffModel,
        line_starts: &[usize],
        languages: &[DiffFileLanguages],
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> HashMap<String, String> {
        let (expected_files, save_hunks, is_unedited) = {
            let state = self.state.lock().expect("diff edit state mutex");
            (
                state.expected_files.clone(),
                state.save_hunks.clone(),
                state
                    .unedited_text
                    .as_deref()
                    .is_some_and(|u| same_str(u, text)),
            )
        };
        if is_unedited {
            return HashMap::new();
        }
        let mut stateful_paths = HashSet::new();
        let mut hunk_index = 0usize;
        for (file_index, file) in model.files.iter().enumerate() {
            let langs = &languages[file_index];
            let needs_complete = langs.old_language.highlight_full_file_on_diff_edit()
                || langs.new_language.highlight_full_file_on_diff_edit();
            for _ in &file.hunks {
                let idx = hunk_index;
                hunk_index += 1;
                if needs_complete
                    && let Some(Some(path)) = save_hunks.get(idx).map(|h| &h.abs_path)
                {
                    stateful_paths.insert(path.clone());
                }
            }
        }
        if stateful_paths.is_empty() {
            return HashMap::new();
        }
        let stateful_hunks: HashSet<usize> = save_hunks
            .iter()
            .enumerate()
            .filter_map(|(idx, h)| {
                h.abs_path
                    .as_ref()
                    .is_some_and(|p| stateful_paths.contains(p))
                    .then_some(idx)
            })
            .collect();
        let computed_endings;
        let endings = match line_endings {
            Some(e) => e,
            None => {
                computed_endings = diff_line_ending_provenance(
                    text,
                    &expected_files,
                    &save_hunks,
                    Some(&stateful_hunks),
                    Some(model),
                    Some(line_starts),
                );
                &computed_endings
            }
        };
        let (_, outputs) = collect_file_outputs(
            text,
            &expected_files,
            &save_hunks,
            endings,
            Some(&stateful_hunks),
            Some(model),
            Some(line_starts),
        );
        outputs
            .into_iter()
            .filter(|(path, edited)| {
                stateful_paths.contains(path)
                    && expected_files.get(path).map(Arc::as_ref) != Some(edited.as_str())
            })
            .collect()
    }

    fn with_diff_build_env<T>(
        &self,
        text: &str,
        settle_when_unedited: bool,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
        include_stateful_edits: bool,
        plain_fallback: impl FnOnce() -> T,
        build: impl FnOnce(
            &DiffModel,
            &dyn DiffWorkspace,
            Option<&WorkspaceCache>,
            &[DiffFileLanguages],
            Option<&PendingParses>,
        ) -> T,
    ) -> T {
        let is_unedited = self
            .state
            .lock()
            .expect("diff edit state mutex")
            .unedited_text
            .as_deref()
            .is_some_and(|u| same_str(u, text));
        if (settle_when_unedited || !is_unedited)
            && let Some(ref pend) = self.pending
        {
            pend.settle();
        }
        let parsed = self.parsed_for_text(text);
        let Some(ref model) = parsed.model else {
            return plain_fallback();
        };
        let languages = self.edited_languages(text, model);
        let stateful_edits = if include_stateful_edits && !is_unedited {
            self.compute_stateful_edits(
                text,
                model,
                &parsed.line_starts,
                &languages,
                line_endings,
            )
        } else {
            HashMap::new()
        };
        if stateful_edits.is_empty() {
            return build(
                model,
                self.ws.as_ref(),
                self.cache.as_ref(),
                &languages,
                self.pending.as_ref(),
            );
        }
        let edited_ws = EditedWorkspace {
            base: self.ws.as_ref(),
            edits: &stateful_edits,
        };
        let editing_cache = self
            .cache
            .as_ref()
            .map(|c| c.editing(stateful_edits.keys().cloned()));
        build(
            model,
            &edited_ws,
            editing_cache.as_ref(),
            &languages,
            self.pending.as_ref(),
        )
    }

    fn reparse(
        &self,
        text: &str,
        view_mode: ViewMode,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
        include_stateful_edits: bool,
    ) -> Document {
        self.with_diff_build_env(
            text,
            view_mode == ViewMode::Source,
            line_endings,
            include_stateful_edits,
            || plain_text_language().parse_document(text, None, false),
            |model, ws, cache, languages, pending| {
                build_diff_document_with_options(
                    text,
                    model,
                    ws,
                    cache,
                    view_mode,
                    Some(languages),
                    pending,
                )
                .map(|b| b.doc)
                .unwrap_or_else(|_| plain_text_language().parse_document(text, None, false))
            },
        )
    }

    fn render_from_source(
        &self,
        source: &Document,
        include_stateful_edits: bool,
    ) -> Result<Document, String> {
        let text: &str = &source.text;
        self.with_diff_build_env(
            text,
            false,
            None,
            include_stateful_edits,
            || Ok(plain_text_language().parse_document(text, None, false)),
            |model, ws, cache, languages, pending| {
                render_diff_document_from_source(source, model, ws, cache, languages, pending)
            },
        )
    }

    fn compute_expand_room_at(&self, current: &str, hunk_header_line: usize) -> Option<HunkRoom> {
        let parsed = self.parsed_for_text(current);
        let model = parsed.model.as_ref()?;
        let file_idx = diff_file_index_at(model, hunk_header_line)?;
        let file = &model.files[file_idx];
        let hi = file
            .hunks
            .binary_search_by_key(&hunk_header_line, |h| h.header_line)
            .ok()?;
        let cur_idx = parsed.hunk_offsets[file_idx] + hi;

        let new_path = file.new_path.as_deref()?;
        let cached_len = {
            let state = self.state.lock().expect("diff edit state mutex");
            state.save_hunks.get(cur_idx)?;
            state.file_line_counts.get(new_path).copied()
        };
        let file_len = match cached_len {
            Some(opt_len) => opt_len,
            None => {
                let computed =
                    new_side_text(self.ws.as_ref(), self.cache.as_ref(), file)
                        .map(|c| file_line_count(&c));
                self.state
                    .lock()
                    .expect("diff edit state mutex")
                    .file_line_counts
                    .insert(new_path.to_owned(), computed);
                computed
            }
        }?;

        let mut state = self.state.lock().expect("diff edit state mutex");
        if state.hunks_by_path.is_none() {
            let mut map: HashMap<Option<String>, Vec<usize>> = HashMap::new();
            for (idx, h) in state.save_hunks.iter().enumerate() {
                map.entry(h.abs_path.clone()).or_default().push(idx);
            }
            state.hunks_by_path = Some(map);
        }
        let range = state.save_hunks.get(cur_idx)?.clone();
        let peer_indices = state
            .hunks_by_path
            .as_ref()
            .and_then(|m| m.get(&range.abs_path))
            .cloned()
            .unwrap_or_default();
        let peers: Vec<(usize, &MutableHunk)> = peer_indices
            .iter()
            .filter_map(|&idx| state.save_hunks.get(idx).map(|h| (idx, h)))
            .collect();
        let (_, room) = hunk_room(cur_idx, &range, &peers, file_len);
        Some(room)
    }

    fn build_diff_count_contexts(&self, text: &str) -> Vec<DiffCountFileContext> {
        let parsed = self.parsed_for_text(text);
        let Some(ref model) = parsed.model else {
            return Vec::new();
        };
        let decided = self.edited_languages(text, model);
        let old_fn =
            self.old_file_lines_resolver(model, &parsed.text, &parsed.line_starts, &decided);

        (0..model.files.len())
            .map(|file_index| {
                let langs = decided[file_index].clone();
                let old_fn_1 = Arc::clone(&old_fn);
                let old_fn_2 = Arc::clone(&old_fn);
                let new_lang = Arc::clone(&langs.new_language);
                let text_ref = Arc::clone(&parsed.text);
                let starts_ref = Arc::clone(&parsed.line_starts);
                let model_ref = Arc::clone(model);
                let file_name = model.files[file_index]
                    .new_path
                    .clone()
                    .or_else(|| model.files[file_index].old_path.clone());

                DiffCountFileContext::new(langs)
                    .with_old_lines(move || old_fn_1(file_index))
                    .with_new_lines(move || {
                        let old = old_fn_2(file_index)?;
                        let slice = LineSlice::new(&text_ref, &starts_ref);
                        let rebuilt = reconstruct_new_side(
                            &model_ref.files[file_index],
                            &old,
                            &slice,
                            &model_ref.lines,
                        );
                        Some(new_lang.highlight_lines(&rebuilt, file_name.as_deref(), false))
                    })
            })
            .collect()
    }

    fn ensure_blame_root(&self) -> Option<String> {
        let existing = self
            .state
            .lock()
            .expect("diff edit state mutex")
            .blame_root
            .clone();
        if let Some(root) = existing {
            return root;
        }
        let root = self.git.as_ref().and_then(|g| g.repo_root());
        self.state.lock().expect("diff edit state mutex").blame_root = Some(root.clone());
        root
    }

    fn ensure_saved_blame(&self, baseline: &str) -> CommitLines {
        {
            let state = self.state.lock().expect("diff edit state mutex");
            if let Some((ref base_t, ref commits)) = state.saved_blame
                && same_str(base_t, baseline)
            {
                return commits.clone();
            }
        }
        let parsed = self.parsed_for_text(baseline);
        let slice = LineSlice::new(&parsed.text, &parsed.line_starts);
        let commits = compute_commit_lines_with_headers(
            &slice,
            parsed.model.as_deref(),
            parsed.commits(),
        );
        let mut state = self.state.lock().expect("diff edit state mutex");
        state.saved_blame = Some((Arc::clone(&parsed.text), commits.clone()));
        commits
    }

    fn blame_file_request(
        &self,
        path: Option<&str>,
        rev: Option<String>,
        object: Option<String>,
    ) -> Option<FileBlameRequest> {
        let p = path?;
        if let Some(abs) = self.ws.resolve(p) {
            let ap = Path::new(&abs);
            let dir = ap
                .parent()
                .map_or_else(|| ".".to_owned(), |d| d.to_string_lossy().into_owned());
            let base = ap
                .file_name()
                .map_or_else(|| abs.clone(), |n| n.to_string_lossy().into_owned());
            return Some(FileBlameRequest {
                cwd: dir,
                path: base,
                rev,
                contents: None,
                object,
            });
        }
        let top = rev.as_ref().and_then(|_| self.ensure_blame_root())?;
        Some(FileBlameRequest {
            cwd: top,
            path: p.to_owned(),
            rev,
            contents: None,
            object,
        })
    }

    fn compute_blame_targets_for_lines(
        &self,
        text: &str,
        baseline: &str,
        doc_lines: &[usize],
    ) -> Vec<Option<BlameTarget>> {
        if doc_lines.is_empty() {
            return Vec::new();
        }
        let parsed = self.parsed_for_text(text);
        let Some(model) = parsed.model.as_deref() else {
            return vec![None; doc_lines.len()];
        };
        let baseline_unchanged = same_str(text, baseline);
        let slice = LineSlice::new(&parsed.text, &parsed.line_starts);
        let commits = parsed.commits();

        let mut new_requests: HashMap<usize, Option<FileBlameRequest>> = HashMap::new();
        let mut old_requests: HashMap<usize, Option<FileBlameRequest>> = HashMap::new();
        let mut disk_files: HashMap<String, Option<(String, Vec<usize>, bool)>> = HashMap::new();
        let mut verified_hunks: HashMap<(usize, usize), bool> = HashMap::new();
        let mut saved_blame: Option<CommitLines> = None;
        let mut commit_unchanged: HashMap<usize, Vec<bool>> = HashMap::new();
        let mut out = Vec::with_capacity(doc_lines.len());

        for &doc_line in doc_lines {
            if doc_line >= parsed.line_starts.len() {
                out.push(None);
                continue;
            }
            if let Some(file_idx) = diff_file_index_at(model, doc_line) {
                let file = &model.files[file_idx];
                let hi = file.hunks.partition_point(|h| h.end_line < doc_line);
                let Some(hunk) = file
                    .hunks
                    .get(hi)
                    .filter(|h| doc_line > h.header_line && doc_line <= h.end_line)
                else {
                    out.push(None);
                    continue;
                };
                let Some(dl) = model.lines.get(doc_line) else {
                    out.push(None);
                    continue;
                };
                if dl.new_line.is_none() && dl.old_line.is_none() {
                    out.push(None);
                    continue;
                }
                let ci = commits.partition_point(|c| c.line < file.header_line);
                let commit = ci.checked_sub(1).and_then(|i| commits.get(i));
                let line_body = strip_first_char(slice.line(doc_line)).to_owned();

                if let Some(nl) = dl.new_line {
                    let ns_opt = new_requests
                        .entry(file_idx)
                        .or_insert_with(|| {
                            self.blame_file_request(
                                file.new_path.as_deref(),
                                commit.map(|c| c.sha.clone()),
                                None,
                            )
                        })
                        .clone();
                    let Some(ns) = ns_opt else {
                        out.push(None);
                        continue;
                    };
                    if commit.is_none() {
                        let hunk_ok = *verified_hunks.entry((file_idx, hi)).or_insert_with(|| {
                            let joined = Path::new(&ns.cwd)
                                .join(&ns.path)
                                .to_string_lossy()
                                .into_owned();
                            let disk_entry = disk_files.entry(joined).or_insert_with_key(|p| {
                                let (disk_text, disk_has_bom) = self.ws.read_current(p)?;
                                let disk_starts = compute_line_starts(&disk_text);
                                Some((disk_text, disk_starts, disk_has_bom))
                            });
                            let Some((disk_text, disk_starts, disk_has_bom)) = disk_entry.as_ref()
                            else {
                                return false;
                            };
                            let total_lines = if disk_text.is_empty() {
                                usize::from(*disk_has_bom)
                            } else if disk_text.ends_with('\n') {
                                disk_starts.len() - 1
                            } else {
                                disk_starts.len()
                            };
                            let disk_slice = LineSlice::new(disk_text, disk_starts);
                            for row in (hunk.header_line + 1)..=hunk.end_line {
                                let Some(entry) = model.lines.get(row) else {
                                    continue;
                                };
                                let Some(row_nl) = entry.new_line else {
                                    continue;
                                };
                                if row_nl >= total_lines {
                                    return false;
                                }
                                if row_nl + 1 == total_lines {
                                    let no_newline_at_eof = row < hunk.end_line
                                        && model.lines.get(row + 1).map(|l| l.kind)
                                            == Some(DiffLineKind::Meta)
                                        && without_transport_cr(slice.line(row + 1))
                                            == "\\ No newline at end of file";
                                    if no_newline_at_eof == disk_text.ends_with('\n') {
                                        return false;
                                    }
                                }
                                let row_body = strip_first_char(slice.line(row));
                                let Some(expected_body) = (if row_nl == 0 && *disk_has_bom {
                                    row_body.strip_prefix('\u{FEFF}')
                                } else {
                                    Some(row_body)
                                }) else {
                                    return false;
                                };
                                let matches = if disk_text.is_empty() {
                                    without_transport_cr(expected_body).is_empty()
                                } else {
                                    disk_slice.get(row_nl).is_some_and(|d| {
                                        without_transport_cr(d)
                                            == without_transport_cr(expected_body)
                                    })
                                };
                                if !matches {
                                    return false;
                                }
                            }
                            true
                        });
                        if !hunk_ok {
                            out.push(None);
                            continue;
                        }
                    }
                    out.push(Some(BlameTarget {
                        request: BlameRequest::File(ns),
                        line: nl,
                        text: Some(line_body),
                    }));
                    continue;
                }

                let Some(ol) = dl.old_line else {
                    out.push(None);
                    continue;
                };
                let os_opt = old_requests
                    .entry(file_idx)
                    .or_insert_with(|| {
                        let obj = file.old_object.as_ref()?;
                        let rev = match commit {
                            Some(c) => c
                                .parent
                                .clone()
                                .unwrap_or_else(|| format!("{}^", c.sha)),
                            None => "HEAD".to_owned(),
                        };
                        self.blame_file_request(
                            file.old_path.as_deref(),
                            Some(rev),
                            Some(obj.clone()),
                        )
                    })
                    .clone();
                out.push(os_opt.map(|os| BlameTarget {
                    request: BlameRequest::File(os),
                    line: ol,
                    text: Some(line_body),
                }));
                continue;
            }

            if commits.is_empty() {
                out.push(None);
                continue;
            }
            let Some(ci) = commits.partition_point(|c| c.line <= doc_line).checked_sub(1) else {
                out.push(None);
                continue;
            };
            let commit = &commits[ci];
            let limit = commits.get(ci + 1).map_or(model.lines.len(), |c| c.line);
            let mut end = commit.line + 1;
            while end < limit
                && model.lines.get(end).map(|l| l.kind) == Some(DiffLineKind::Other)
            {
                end += 1;
            }
            if doc_line >= end {
                out.push(None);
                continue;
            }
            let Some(repo_cwd) = self.ensure_blame_root() else {
                out.push(None);
                continue;
            };
            let line_unchanged = if baseline_unchanged {
                true
            } else {
                let saved = saved_blame.get_or_insert_with(|| self.ensure_saved_blame(baseline));
                let unchanged = commit_unchanged.entry(ci).or_insert_with(|| {
                    let nth = commits[..ci]
                        .iter()
                        .filter(|c| c.sha == commit.sha)
                        .count();
                    let current_region: Vec<&str> = (commit.line..end)
                        .map(|idx| without_transport_cr(slice.line(idx)))
                        .collect();
                    let before = saved
                        .get(&commit.sha)
                        .and_then(|list| list.get(nth))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    unchanged_lines(&current_region, before)
                });
                unchanged.get(doc_line - commit.line).copied().unwrap_or(false)
            };
            if line_unchanged {
                out.push(Some(BlameTarget {
                    request: BlameRequest::Commit {
                        cwd: repo_cwd,
                        rev: commit.sha.clone(),
                    },
                    line: 0,
                    text: None,
                }));
            } else {
                out.push(None);
            }
        }
        out
    }

    fn compute_blame_targets(&self, text: &str, baseline: &str) -> Vec<Option<BlameTarget>> {
        let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        let doc_lines: Vec<usize> = (0..line_count).collect();
        self.compute_blame_targets_for_lines(text, baseline, &doc_lines)
    }

    fn compute_pending_amend(
        &self,
        commit_contents_changed: bool,
        baseline: &str,
        current: &str,
    ) -> Option<PendingAmend> {
        if baseline == current {
            return None;
        }
        let cur_lines: Vec<&str> = current.split('\n').collect();
        let base_lines: Vec<&str> = baseline.split('\n').collect();
        let msg = self.editable_message(&cur_lines);
        let base_msg = self.editable_message(&base_lines);
        let message_changed = match (msg.as_ref(), base_msg.as_ref()) {
            (Some(m), Some(bm)) => {
                extract_message(&cur_lines, m) != extract_message(&base_lines, bm)
            }
            _ => msg != base_msg,
        };
        if !message_changed && !commit_contents_changed {
            return None;
        }
        let Some(ref m) = msg else {
            if let Some(bm) = base_msg {
                return Some(PendingAmend {
                    sha: bm.sha,
                    subject: String::new(),
                });
            }
            let commit_sha = self.represented_commit(&cur_lines)?;
            self.represented_commit(&base_lines)?;
            return Some(PendingAmend {
                sha: commit_sha,
                subject: "(empty commit message)".to_owned(),
            });
        };
        let new_text = extract_message(&cur_lines, m);
        let subject = new_text
            .split('\n')
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .to_owned();
        Some(PendingAmend {
            sha: m.sha.clone(),
            subject,
        })
    }
}

struct DiffEditPolicy {
    core: Arc<DiffSourceCore>,
}

impl EditPolicy for DiffEditPolicy {
    fn edit_start(&self, lines: &[String], row: usize) -> Option<usize> {
        self.edit_start_at_revision(lines, row, None)
    }

    fn edit_start_at_revision(
        &self,
        lines: &[String],
        row: usize,
        revision: Option<u64>,
    ) -> Option<usize> {
        match self.region_kind_at_revision(lines, row, revision)? {
            EditRegionKind::Hunk => {
                let parsed = self.core.classify(lines, revision);
                let state = self.core.state.lock().expect("diff edit state mutex");
                let line_text = lines.get(row).map_or("", String::as_str);
                editable_start(
                    parsed.model.as_deref(),
                    &parsed.hunk_offsets,
                    &state.save_hunks,
                    line_text,
                    row,
                )
            }
            EditRegionKind::Message => Some(MESSAGE_INDENT.len()),
            EditRegionKind::Removed => None,
        }
    }

    fn not_editable_message(&self, lines: &[String], row: usize) -> Option<String> {
        self.not_editable_message_at_revision(lines, row, None)
    }

    fn not_editable_message_at_revision(
        &self,
        lines: &[String],
        row: usize,
        revision: Option<u64>,
    ) -> Option<String> {
        self.core.shown_head.as_ref()?;
        let parsed = self.core.classify(lines, revision);
        let commit = parsed.commits().iter().take_while(|c| c.line <= row).last()?;
        if !self.core.matches_shown_head(&commit.sha) {
            Some("This line belongs to a commit other than HEAD and cannot be edited.".to_owned())
        } else {
            None
        }
    }

    fn region_kind(&self, lines: &[String], row: usize) -> Option<EditRegionKind> {
        self.region_kind_at_revision(lines, row, None)
    }

    fn region_kind_at_revision(
        &self,
        lines: &[String],
        row: usize,
        revision: Option<u64>,
    ) -> Option<EditRegionKind> {
        let parsed = self.core.classify(lines, revision);
        let line_text = lines.get(row).map_or("", String::as_str);
        {
            let state = self.core.state.lock().expect("diff edit state mutex");
            if let Some(kind) = editable_hunk_region(
                parsed.model.as_deref(),
                &parsed.hunk_offsets,
                &state.save_hunks,
                line_text,
                row,
            ) {
                return Some(kind);
            }
        }
        if self.core.shown_head.is_some()
            && let Some(m) = message_at(parsed.messages(), row)
            && self.core.matches_shown_head(&m.sha)
        {
            return Some(EditRegionKind::Message);
        }
        None
    }

    fn hunk_at(&self, lines: &[String], row: usize) -> Option<ParsedHunk> {
        let parsed = self.core.classify(lines, None);
        let model = parsed.model.as_deref()?;
        let hunk = locate_hunk_with_offsets(model, &parsed.hunk_offsets, row)?
            .hunk
            .clone();
        (row > hunk.header_line).then(|| ParsedHunk {
            model: model.clone(),
            hunk,
        })
    }

    fn has_utf8_bom(&self, lines: &[String], row: usize) -> Option<bool> {
        self.has_utf8_bom_at_revision(lines, row, None)
    }

    fn has_utf8_bom_at_revision(
        &self,
        lines: &[String],
        row: usize,
        revision: Option<u64>,
    ) -> Option<bool> {
        let parsed = self.core.classify(lines, revision);
        let state = self.core.state.lock().expect("diff edit state mutex");
        editable_hunk_info(
            parsed.model.as_deref(),
            &parsed.hunk_offsets,
            &state.save_hunks,
            row,
        )
        .and_then(|info| info.new_file_has_utf8_bom)
    }

    fn insert_prefix(&self) -> &str {
        "+"
    }

    fn message_indent(&self) -> &str {
        MESSAGE_INDENT
    }
}

struct ReadOnlyDiffSource {
    core: Arc<DiffSourceCore>,
    reason: String,
}

impl EditableSource for ReadOnlyDiffSource {
    fn label(&self) -> Option<&str> {
        None
    }

    fn is_diff(&self) -> bool {
        true
    }

    fn diff_model(&self, text: &str) -> Option<Arc<DiffModel>> {
        self.core.parsed_for_text(text).model
    }

    fn diff_count_contexts(&self, text: &str) -> Option<Vec<DiffCountFileContext>> {
        Some(self.core.build_diff_count_contexts(text))
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        self.core.ws.declared_tests(paths)
    }

    fn editable(&self) -> bool {
        false
    }

    fn reason(&self) -> Option<&str> {
        Some(&self.reason)
    }

    fn has_renderer(&self) -> bool {
        self.core.has_rendered_view
    }

    fn parse(
        &self,
        text: &str,
        _line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Document {
        self.core.reparse(text, ViewMode::Source, None, false)
    }

    fn render(&self, source: &Document) -> Result<Option<Document>, String> {
        if !self.core.has_rendered_view {
            return Ok(None);
        }
        self.core.render_from_source(source, false).map(Some)
    }

    fn save(
        &self,
        _text: &str,
        _line_endings: &[Option<LineEndingProvenance>],
        _baseline: Option<&str>,
        _options: Option<SaveOptions>,
    ) -> Result<String, String> {
        Ok("Nothing to save — this diff matches no file on disk.".to_owned())
    }

    fn blame_targets(&self, text: &str, baseline: &str) -> Option<Vec<Option<BlameTarget>>> {
        Some(self.core.compute_blame_targets(text, baseline))
    }

    fn blame_targets_for_lines(
        &self,
        text: &str,
        baseline: &str,
        doc_lines: &[usize],
    ) -> Vec<Option<BlameTarget>> {
        self.core
            .compute_blame_targets_for_lines(text, baseline, doc_lines)
    }
}

struct WritableDiffSource {
    core: Arc<DiffSourceCore>,
    label: Option<String>,
    policy: DiffEditPolicy,
}

impl EditableSource for WritableDiffSource {
    fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    fn is_diff(&self) -> bool {
        true
    }

    fn diff_model(&self, text: &str) -> Option<Arc<DiffModel>> {
        self.core.parsed_for_text(text).model
    }

    fn diff_count_contexts(&self, text: &str) -> Option<Vec<DiffCountFileContext>> {
        Some(self.core.build_diff_count_contexts(text))
    }

    fn declared_tests(&self, paths: &[String]) -> Option<HashMap<String, bool>> {
        self.core.ws.declared_tests(paths)
    }

    fn editable(&self) -> bool {
        true
    }

    fn has_renderer(&self) -> bool {
        self.core.has_rendered_view
    }

    fn parse(
        &self,
        text: &str,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Document {
        self.core.reparse(text, ViewMode::Source, line_endings, true)
    }

    fn render(&self, source: &Document) -> Result<Option<Document>, String> {
        if !self.core.has_rendered_view {
            return Ok(None);
        }
        self.core.render_from_source(source, true).map(Some)
    }

    fn create_highlighter(
        &self,
        text: &str,
        seed_lines: Option<&[Line]>,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<Box<dyn Highlighter>> {
        let snapshot = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            CompleteHighlightSnapshot {
                file_text: state.expected_files.clone(),
                hunks: state.save_hunks.clone(),
            }
        };
        let parsed = self.core.parsed_for_text(text);
        let old_fn = match parsed.model.as_ref() {
            Some(model) => {
                let langs = self.core.edited_languages(text, model);
                self.core
                    .old_file_lines_resolver(model, &parsed.text, &parsed.line_starts, &langs)
            }
            None => self.core.edit.old_file_lines_fn(),
        };
        let core_ref = Arc::clone(&self.core);
        let langs_for: DiffLanguagesFn =
            Arc::new(move |t: &str, m: &DiffModel| core_ref.edited_languages(t, m));
        Some(Box::new(create_diff_highlighter(
            text,
            seed_lines,
            Some(old_fn),
            Some(langs_for),
            Some(snapshot),
            line_endings,
        )))
    }

    fn line_ending_provenance(&self, text: &str) -> Option<Vec<Option<LineEndingProvenance>>> {
        let parsed = self.core.parsed_for_text(text);
        let state = self.core.state.lock().expect("diff edit state mutex");
        Some(diff_line_ending_provenance(
            text,
            &state.expected_files,
            &state.save_hunks,
            None,
            parsed.model.as_deref(),
            Some(&parsed.line_starts),
        ))
    }

    fn dirty_labels(&self, original: &str, current: &str) -> Option<Vec<String>> {
        let parsed = self.core.parsed_for_text(current);
        let (expected_files, save_hunks) = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            (state.expected_files.clone(), state.save_hunks.clone())
        };
        let endings = diff_line_ending_provenance(
            current,
            &expected_files,
            &save_hunks,
            None,
            parsed.model.as_deref(),
            Some(&parsed.line_starts),
        );
        let changed = changed_hunk_indices(original, current);
        let (ordered_paths, _) = collect_file_outputs(
            current,
            &expected_files,
            &save_hunks,
            &endings,
            Some(&changed),
            parsed.model.as_deref(),
            Some(&parsed.line_starts),
        );
        Some(
            ordered_paths
                .into_iter()
                .map(|p| short_name(&p).to_owned())
                .collect(),
        )
    }

    fn revert(
        &self,
        original: &str,
        current: &str,
        cursor_line: usize,
        scope: RevertScope,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> Option<RevertResult> {
        let parsed_orig = self.core.parsed_for_text(original);
        let baseline_endings = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            diff_line_ending_provenance(
                original,
                &state.expected_files,
                &state.save_hunks,
                None,
                parsed_orig.model.as_deref(),
                Some(&parsed_orig.line_starts),
            )
        };
        revert_diff(
            original,
            current,
            cursor_line,
            scope,
            line_endings.unwrap_or(&[]),
            &baseline_endings,
        )
    }

    fn supports_expand(&self) -> bool {
        true
    }

    fn expand_context(
        &self,
        current: &str,
        baseline: &str,
        cursor_line: usize,
        up: Option<bool>,
    ) -> Option<ExpandResult> {
        let mut state = self.core.state.lock().expect("diff edit state mutex");
        state.unedited_text = None;
        state.hunks_by_path = None;
        expand_context_inner(
            self.core.ws.as_ref(),
            self.core.cache.as_ref(),
            &mut state.save_hunks,
            ExpandRequest {
                current,
                baseline,
                cursor_line,
                up_in: up,
                amount: DEFAULT_EXPAND_AMOUNT,
            },
        )
    }

    fn expand_room_at(&self, current: &str, hunk_header_line: usize) -> Option<HunkRoom> {
        self.core.compute_expand_room_at(current, hunk_header_line)
    }

    fn policy(&self) -> Option<&dyn EditPolicy> {
        Some(&self.policy)
    }

    fn logical_end(&self, lines: &[String], row: usize) -> Option<usize> {
        self.logical_end_at_revision(lines, row, None)
    }

    fn logical_end_at_revision(
        &self,
        lines: &[String],
        row: usize,
        revision: Option<u64>,
    ) -> Option<usize> {
        let parsed = self.core.classify(lines, revision);
        Some(diff_logical_end(
            parsed.model.as_deref(),
            &parsed.hunk_offsets,
            lines,
            row,
        ))
    }

    fn pending_amend(&self, baseline: &str, current: &str) -> Option<PendingAmend> {
        let changed = changed_hunk_indices(baseline, current);
        let commit_hunk_changed = {
            let save_hunks = self
                .core
                .state
                .lock()
                .expect("diff edit state mutex")
                .save_hunks
                .clone();
            changed.iter().any(|&idx| {
                save_hunks
                    .get(idx)
                    .and_then(|h| h.commit_sha.as_deref())
                    .is_some_and(|sha| self.core.matches_shown_head(sha))
            })
        };
        self.core
            .compute_pending_amend(commit_hunk_changed, baseline, current)
    }

    fn baseline_after_save(
        &self,
        baseline: &str,
        current: &str,
        options: Option<SaveOptions>,
    ) -> String {
        if options.and_then(|o| o.amend_commit) == Some(false) {
            baseline_with_current_hunks(baseline, current)
        } else {
            current.to_owned()
        }
    }

    fn blame_targets(&self, text: &str, baseline: &str) -> Option<Vec<Option<BlameTarget>>> {
        Some(self.core.compute_blame_targets(text, baseline))
    }

    fn blame_targets_for_lines(
        &self,
        text: &str,
        baseline: &str,
        doc_lines: &[usize],
    ) -> Vec<Option<BlameTarget>> {
        self.core
            .compute_blame_targets_for_lines(text, baseline, doc_lines)
    }

    fn save(
        &self,
        text: &str,
        line_endings: &[Option<LineEndingProvenance>],
        baseline: Option<&str>,
        options: Option<SaveOptions>,
    ) -> Result<String, String> {
        {
            self.core
                .state
                .lock()
                .expect("diff edit state mutex")
                .unedited_text = None;
        }
        let parsed = self.core.parsed_for_text(text);
        if line_endings.len() != parsed.line_starts.len() {
            return Err("Edited diff row provenance is incomplete.".to_owned());
        }

        let (expected_files, expected_boms, unrestored_writes, save_hunks, expected_head) = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            (
                state.expected_files.clone(),
                state.expected_boms.clone(),
                state.unrestored_writes.clone(),
                state.save_hunks.clone(),
                state.expected_head.clone(),
            )
        };

        let changed_hunks = baseline.map(|base| changed_hunk_indices(base, text));
        let amended_hunks: HashSet<usize> = changed_hunks
            .iter()
            .flatten()
            .copied()
            .filter(|&idx| {
                save_hunks
                    .get(idx)
                    .and_then(|h| h.commit_sha.as_deref())
                    .is_some_and(|sha| self.core.matches_shown_head(sha))
            })
            .collect();

        let (ordered_changed_paths, changes) = collect_file_outputs(
            text,
            &expected_files,
            &save_hunks,
            line_endings,
            changed_hunks.as_ref(),
            parsed.model.as_deref(),
            Some(&parsed.line_starts),
        );
        let advanced_hunks = if changes.is_empty() {
            Vec::new()
        } else {
            plan_saved_hunk_ranges(text, &save_hunks, changed_hunks.as_ref())?
        };

        let pending = if options.and_then(|o| o.amend_commit) == Some(false) {
            None
        } else {
            baseline.and_then(|base| {
                self.core
                    .compute_pending_amend(!amended_hunks.is_empty(), base, text)
            })
        };

        let mut replacement_message: Option<String> = None;
        if pending.is_some()
            && let Some(base) = baseline
        {
            let cur_lines: Vec<&str> = text.split('\n').collect();
            let base_lines: Vec<&str> = base.split('\n').collect();
            let msg = self.core.editable_message(&cur_lines);
            let base_msg = self.core.editable_message(&base_lines);
            let msg_changed = match (msg.as_ref(), base_msg.as_ref()) {
                (Some(m), Some(bm)) => {
                    extract_message(&cur_lines, m) != extract_message(&base_lines, bm)
                }
                _ => msg != base_msg,
            };
            if msg_changed {
                replacement_message = Some(match msg {
                    None => String::new(),
                    Some(m) => extract_message(&cur_lines, &m),
                });
            }
        }

        let mut commit_files: HashMap<String, String> = HashMap::new();
        if pending.is_some() {
            let cur_lines: Vec<&str> = text.split('\n').collect();
            let commit = self.core.represented_commit(&cur_lines);
            let (Some(git), Some(_), Some(exp_head), Some(_), Some(_)) = (
                self.core.git.as_ref(),
                commit.as_ref(),
                expected_head.as_deref(),
                self.core.shown_head.as_ref(),
                baseline,
            ) else {
                return Err("No commit to amend.".to_owned());
            };
            let live = git.head_sha();
            if live.as_deref().is_none_or(|l| !same_commit(exp_head, l)) {
                return Err(
                    "HEAD has moved since this diff was shown; the commit was not amended."
                        .to_owned(),
                );
            }
            if let Some(ref shown_r) = self.core.shown_ref
                && git.head_ref().as_ref() != Some(shown_r)
            {
                return Err(
                    "HEAD now names a different branch; the commit was not amended.".to_owned(),
                );
            }

            let mut amended_paths: Vec<String> = Vec::new();
            let mut seen_amended = HashSet::new();
            for &idx in &amended_hunks {
                if let Some(Some(p)) = save_hunks.get(idx).map(|h| &h.abs_path)
                    && seen_amended.insert(p.clone())
                {
                    amended_paths.push(p.clone());
                }
            }
            amended_paths.sort();

            let mut commit_base: HashMap<String, String> = HashMap::new();
            for path in &amended_paths {
                let committed = git
                    .file_at_commit(exp_head, path)?
                    .ok_or_else(|| format!("The shown commit does not contain {path}."))?;
                commit_base.insert(path.clone(), committed);
            }
            let (_, pager_files) = collect_file_outputs(
                text,
                &expected_files,
                &save_hunks,
                line_endings,
                Some(&amended_hunks),
                parsed.model.as_deref(),
                Some(&parsed.line_starts),
            );
            for path in &amended_paths {
                let (Some(committed), Some(before), Some(after)) = (
                    commit_base.get(path),
                    expected_files.get(path),
                    pager_files.get(path),
                ) else {
                    return Err(format!(
                        "Could not rebuild {path} for the amended commit."
                    ));
                };
                commit_files.insert(
                    path.clone(),
                    git.apply_file_changes(committed, before, after, path)?,
                );
            }
        }

        struct PlannedWrite {
            path: String,
            before: String,
            before_bom: bool,
            written_bom: bool,
            contents: String,
        }

        let mut writes = Vec::new();
        for path in &ordered_changed_paths {
            let contents = &changes[path];
            let Some((before, before_bom)) = self.core.ws.read_current(path) else {
                return Err(format!("Could not read {path}; no files were saved."));
            };
            let expected = expected_files.get(path);
            let expected_bom = expected_boms.get(path).copied().unwrap_or(false);
            let matches_expected =
                expected.map(Arc::as_ref) == Some(before.as_str()) && before_bom == expected_bom;
            let matches_target = &before == contents && before_bom == expected_bom;
            let matches_unrestored = unrestored_writes.get(path) == Some(&before);
            if !matches_expected && !matches_target && !matches_unrestored {
                return Err(format!(
                    "{path} changed after this view opened; no files were saved."
                ));
            }
            if !matches_target {
                writes.push(PlannedWrite {
                    path: path.clone(),
                    before,
                    before_bom,
                    written_bom: expected_bom,
                    contents: contents.clone(),
                });
            }
        }

        let mut attempted: Vec<&PlannedWrite> = Vec::new();
        let attempt = (|| -> Result<(Option<String>, Option<String>), String> {
            for w in &writes {
                attempted.push(w);
                self.core.ws.write(&w.path, &w.contents)?;
            }
            if pending.is_some()
                && let (Some(git), Some(exp_head)) =
                    (self.core.git.as_ref(), expected_head.as_deref())
            {
                let mut expected_workspace = HashMap::with_capacity(changes.len());
                for (path, contents) in &changes {
                    expected_workspace.insert(
                        path.clone(),
                        self.core.ws.encode_file(path, contents)?,
                    );
                }
                let res = git.amend_commit(
                    replacement_message.as_deref(),
                    &commit_files,
                    exp_head,
                    self.core.shown_ref.as_deref(),
                    Some(&expected_workspace),
                )?;
                return Ok((Some(res.status), Some(res.head)));
            }
            Ok((None, None))
        })();

        match attempt {
            Ok((amended_status, new_head)) => {
                let mut state = self.core.state.lock().expect("diff edit state mutex");
                if let Some(nh) = new_head {
                    state.expected_head = Some(nh);
                }
                state.file_line_counts.clear();
                for (path, contents) in changes {
                    if let Some(ref cache) = self.core.cache {
                        cache.forget(&path);
                    }
                    state.unrestored_writes.remove(&path);
                    state.expected_files.insert(path, Arc::from(contents));
                }
                for (hunk_idx, new_start, new_count) in advanced_hunks {
                    state.save_hunks[hunk_idx].new_start = new_start;
                    state.save_hunks[hunk_idx].new_count = new_count;
                }
                Ok(save_status(writes.len(), amended_status.as_deref()))
            }
            Err(detail) => {
                let mut rollback_errors = Vec::new();
                let mut left_unrestored = Vec::new();
                for w in attempted.into_iter().rev() {
                    let (live, live_bom) = match self.core.ws.read_current(&w.path) {
                        Some((t, b)) => (Some(t), Some(b)),
                        None => (None, None),
                    };
                    if live.as_deref() == Some(w.before.as_str())
                        && live_bom == Some(w.before_bom)
                    {
                        continue;
                    }
                    if live.as_deref() != Some(w.contents.as_str())
                        || live_bom != Some(w.written_bom)
                    {
                        if live.as_deref() == Some(w.contents.as_str()) {
                            left_unrestored.push((w.path.clone(), w.contents.clone()));
                        }
                        rollback_errors
                            .push(format!("{} changed again and was not restored", w.path));
                        continue;
                    }
                    if let Err(rb_err) = self.core.ws.write(&w.path, &w.before) {
                        rollback_errors.push(rb_err);
                    }
                }
                if !left_unrestored.is_empty() {
                    let mut state = self.core.state.lock().expect("diff edit state mutex");
                    for (path, contents) in left_unrestored {
                        state.unrestored_writes.insert(path, contents);
                    }
                }
                if rollback_errors.is_empty() {
                    Err(detail)
                } else {
                    Err(format!(
                        "{detail}; restoring files failed: {}",
                        rollback_errors.join("; ")
                    ))
                }
            }
        }
    }
}

/// Build an [`EditableSource`] for a unified diff or `git show` / `git log -p` buffer.
pub fn diff_source(
    ws: impl DiffWorkspace + 'static,
    mut edit: DiffEdit,
    cache: Option<WorkspaceCache>,
    git: Option<Arc<dyn GitRunner>>,
    pending: Option<PendingParses>,
) -> Box<dyn EditableSource> {
    let ws_arc: Arc<dyn DiffWorkspace> = Arc::new(ws);
    if let Some(ref pend) = pending {
        pend.set_workspace(Arc::clone(&ws_arc));
    }

    let mut files: Vec<String> = Vec::new();
    let mut seen_files = HashSet::new();
    for h in &edit.hunks {
        if let Some(ref p) = h.abs_path
            && edit.file_text.contains_key(p)
            && seen_files.insert(p.clone())
        {
            files.push(p.clone());
        }
    }
    for k in edit.file_text.keys() {
        if seen_files.insert(k.clone()) {
            files.push(k.clone());
        }
    }

    if edit.model.is_none()
        && let Some(ref src) = edit.source_text
    {
        edit.model = parse_diff(src).map(Arc::new);
    }
    let initial_line_starts = edit.line_starts.clone().or_else(|| {
        let src = edit.source_text.as_ref()?;
        if let Some(ref c) = cache {
            Some(c.lines_of_arc(src).line_starts)
        } else {
            Some(Arc::new(compute_line_starts(src)))
        }
    });
    let initial_hunk_offsets = Arc::new(
        edit.model
            .as_deref()
            .map_or_else(Vec::new, compute_hunk_offsets),
    );

    let shown_head = git.as_ref().and_then(|g| g.head_sha());
    let shown_ref = git.as_ref().and_then(|g| g.head_ref());
    let has_rendered_view = edit.languages.iter().any(|l| {
        can_render_diff_lines(l.old_language.as_ref())
            || can_render_diff_lines(l.new_language.as_ref())
    });

    let need_candidates = git
        .as_ref()
        .is_some_and(|g| g.supports_commit_matches_diff());
    let (commit_owners, initial_parse, initial_messages) =
        match (edit.source_text.as_ref(), initial_line_starts) {
            (Some(src), Some(starts)) => {
                let model_ref = edit.model.as_deref().unwrap_or(&EMPTY_DIFF_MODEL);
                let headers = find_commit_headers_for_diff(src, Some(&starts), model_ref);
                let messages = find_commit_messages_for_diff(src, Some(&starts), model_ref);
                let candidates = if need_candidates {
                    find_commit_header_candidates_for_diff(src, Some(&starts), model_ref)
                } else {
                    Vec::new()
                };
                let slice = LineSlice::new(src, &starts);
                let owners = match edit.model.as_deref() {
                    Some(model) => hunk_commit_owners_with_scan(
                        &slice,
                        model,
                        &headers,
                        &candidates,
                        git.as_deref(),
                    ),
                    None => Vec::new(),
                };
                let msgs_for_check = messages.clone();
                let commits_lock = OnceLock::new();
                let _ = commits_lock.set(Arc::new(headers));
                let messages_lock = OnceLock::new();
                let _ = messages_lock.set(Arc::new(messages));
                let parsed = CachedParse {
                    text: Arc::clone(src),
                    line_starts: starts,
                    model: edit.model.clone(),
                    hunk_offsets: initial_hunk_offsets,
                    revision: None,
                    commits: Arc::new(commits_lock),
                    messages: Arc::new(messages_lock),
                };
                (owners, Some(parsed), msgs_for_check)
            }
            _ => (Vec::new(), None, Vec::new()),
        };

    let save_hunks = mutable_hunks(&edit, &commit_owners);
    let has_resurrectable = save_hunks.iter().any(can_resurrect);
    let expected_files = edit.file_text.clone();
    let mut expected_boms = HashMap::with_capacity(expected_files.len());
    for path in expected_files.keys() {
        let has_bom = edit
            .file_boms
            .get(path)
            .copied()
            .or_else(|| ws_arc.has_utf8_bom(path))
            .unwrap_or(false);
        expected_boms.insert(path.clone(), has_bom);
    }
    let unedited_text = edit.source_text.clone();
    let last_parse = initial_parse.clone();

    let core = Arc::new(DiffSourceCore {
        ws: ws_arc,
        edit,
        initial_parse,
        cache,
        git,
        pending,
        shown_head: shown_head.clone(),
        shown_ref,
        has_rendered_view,
        state: Mutex::new(DiffEditState {
            expected_files,
            expected_boms,
            unrestored_writes: HashMap::new(),
            save_hunks,
            hunks_by_path: None,
            file_line_counts: HashMap::new(),
            expected_head: shown_head,
            unedited_text,
            resolved_commits: HashMap::new(),
            blame_root: None,
            saved_blame: None,
            last_parse,
        }),
    });

    let has_editable_msg = core.shown_head.is_some()
        && initial_messages
            .iter()
            .any(|m| core.matches_shown_head(&m.sha));
    let has_verified = core.edit.has_verified_lines;
    if !has_verified && !has_resurrectable && !has_editable_msg {
        return Box::new(ReadOnlyDiffSource {
            core,
            reason: "This diff doesn't match any file on disk, so there is nothing to edit."
                .to_owned(),
        });
    }

    let label = match files.len() {
        0 => None,
        1 => Some(short_name(&files[0]).to_owned()),
        n => Some(format!("{n} files")),
    };
    let policy = DiffEditPolicy {
        core: Arc::clone(&core),
    };
    Box::new(WritableDiffSource {
        core,
        label,
        policy,
    })
}

//
// In-place diff/commit editing operations (context split/collapse, `R` resurrection,
// `Enter` split, `Backspace` removal, and `@@` hunk count adjustment)
//

/// Adjust the old and new line counts of the `@@` hunk header at `hunk_header`,
/// shifting a zero-count range start across the `0 <-> 1` boundary.
pub fn adjust_hunk_counts(
    lines: &mut [String],
    hunk_header: usize,
    old_delta: isize,
    new_delta: isize,
) -> bool {
    if old_delta == 0 && new_delta == 0 {
        return false;
    }
    static HUNK_EDIT_RE: OnceLock<Regex> = OnceLock::new();
    let re = HUNK_EDIT_RE.get_or_init(|| {
        Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@([^\r]*)(\r?)$")
            .expect("hunk edit re")
    });
    let Some(header_line) = lines.get(hunk_header) else {
        return false;
    };
    let Some(caps) = re.captures(header_line) else {
        return false;
    };
    let adjust = |start_s: &str, count_s: Option<&str>, delta: isize| -> (usize, usize) {
        let mut start: usize = start_s.parse().unwrap_or(0);
        let count: usize = count_s.map_or(1, |s| s.parse().unwrap_or(1));
        let next = (count as isize + delta).max(0) as usize;
        if count == 0 && next > 0 {
            start += 1;
        }
        if count > 0 && next == 0 {
            start = start.saturating_sub(1);
        }
        (start, next)
    };
    let (old_s, old_c) = adjust(&caps[1], caps.get(2).map(|m| m.as_str()), old_delta);
    let (new_s, new_c) = adjust(&caps[3], caps.get(4).map(|m| m.as_str()), new_delta);
    let suffix = caps.get(5).map_or("", |m| m.as_str());
    let cr = caps.get(6).map_or("", |m| m.as_str());
    lines[hunk_header] = format!("@@ -{old_s},{old_c} +{new_s},{new_c} @@{suffix}{cr}");
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commitmsg::real_git;
    use crate::diffdoc::{build_diff_document, real_workspace};
    use crate::editsource::{FileSourceOptions, file_source, readonly_source};
    use crate::keys::Key;
    use crate::session::{Session, SessionOptions};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn move_cursor(session: &mut Session, row: usize, col: usize) {
        session.handle_key(
            &Key {
                name: "<".to_owned(),
                alt: true,
                ..Key::default()
            },
            None,
        );
        for _ in 0..row {
            session.handle_key(&Key::named("down"), None);
        }
        session.handle_key(&Key::named("home"), None);
        for _ in 0..col {
            session.handle_key(&Key::named("right"), None);
        }
    }

    fn type_str(session: &mut Session, s: &str) {
        for ch in s.chars() {
            let mut buf = [0u8; 4];
            session.handle_key(&Key::typed(ch.encode_utf8(&mut buf)), None);
        }
    }

    fn ctrl_key(name: &str) -> Key {
        Key {
            name: format!("ctrl-{name}"),
            ctrl: true,
            ..Key::default()
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("hixide-diffedit-{label}-{pid}-{n}"));
            if fs::create_dir(&candidate).is_ok() {
                return candidate;
            }
        }
    }

    struct TempGuard(PathBuf);

    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn edits_context_and_added_lines_splits_collapses_resurrects_reverts_and_saves_crlf_and_bom() {
        let root = TempGuard(temp_dir("edit"));
        // File uses UTF-8 BOM + CRLF line endings!
        let initial_bytes = [
            &crate::decoder::UTF8_BOM[..],
            b"line 1\r\nline 2\r\nline 3\r\n",
        ]
        .concat();
        let file_path = root.0.join("m.txt");
        fs::write(&file_path, &initial_bytes).expect("write m.txt");

        let diff = "\
diff --git a/m.txt b/m.txt
--- a/m.txt
+++ b/m.txt
@@ -1,3 +1,3 @@
 \u{FEFF}line 1\r
-old 2\r
+line 2\r
 line 3\r
";
        let ws = real_workspace(&root.0);
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let source = diff_source(ws, built.edit, None, None, None);
        assert!(source.editable());
        assert_eq!(source.label(), Some("m.txt"));

        let mut session = Session::new(
            built.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(source),
            None,
        );
        session.handle_key(&Key::typed("e"), None);

        move_cursor(&mut session, 7, 7);
        type_str(&mut session, "!");
        let buf = session.buffer.as_ref().unwrap();
        assert_eq!(buf.lines()[7], "-line 3\r");
        assert_eq!(buf.lines()[8], "+line 3!\r");
        assert_eq!(buf.row, 8);

        session.handle_key(&Key::named("backspace"), None);
        assert_eq!(
            session.buffer.as_ref().unwrap().text(),
            diff,
            "pair collapsed back to original context line"
        );
        assert!(!session.buffer.as_ref().unwrap().dirty());

        move_cursor(&mut session, 5, 1);
        type_str(&mut session, "X");
        assert!(session.message.contains("press R to resurrect"));
        session.handle_key(&Key::typed("R"), None);
        assert_eq!(session.buffer.as_ref().unwrap().lines()[5], " old 2\r");
        assert!(
            session.buffer.as_ref().unwrap().lines()[3].starts_with("@@ -1,3 +1,4 @@")
        );

        session.handle_key(&ctrl_key("r"), None);
        session.handle_key(&Key::typed("h"), None);
        assert_eq!(session.buffer.as_ref().unwrap().text(), diff);

        move_cursor(&mut session, 6, 7);
        type_str(&mut session, " updated");
        session.handle_key(&Key::named("f3"), None);
        assert_eq!(session.message, "Saved 1 file");

        let saved_bytes = fs::read(&file_path).expect("read saved bytes");
        assert!(saved_bytes.starts_with(&crate::decoder::UTF8_BOM));
        assert_eq!(
            &saved_bytes[3..],
            b"line 1\r\nline 2 updated\r\nline 3\r\n"
        );
    }

    #[test]
    fn expands_context_and_joins_touching_adjacent_hunks() {
        let root = TempGuard(temp_dir("expand"));
        let full_file: String = (1..=8).map(|i| format!("line {i}\n")).collect();
        fs::write(root.0.join("f.txt"), &full_file).expect("write f.txt");

        let diff = "\
diff --git a/f.txt b/f.txt
--- a/f.txt
+++ b/f.txt
@@ -2,1 +2,1 @@ first
-old 2
+line 2
@@ -5,1 +5,1 @@ second
-old 5
+line 5
";
        let ws = real_workspace(&root.0);
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        let source = diff_source(ws, built.edit, None, None, None);

        assert_eq!(
            source.expand_room_at(diff, 3),
            Some(HunkRoom {
                up: 1,
                down: 2,
                at_file_top: false,
                at_file_bottom: false,
            })
        );
        assert_eq!(source.expand_room_at(diff, 4), None);

        let expanded = source
            .expand_context(diff, diff, 5, Some(false))
            .expect("expand down");
        assert_eq!(expanded.revealed, RevealedRange { from: 3, to: 4 });
        assert!(expanded.removed_at.is_some(), "adjacent hunk header removed");

        let ws2 = real_workspace(&root.0);
        let built2 = build_diff_document(diff, &model, &ws2);
        let source2 = diff_source(ws2, built2.edit, None, None, None);
        let mut session = Session::new(
            built2.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(source2),
            None,
        );
        session.handle_key(&Key::typed("e"), None);
        move_cursor(&mut session, 5, 1);
        session.handle_key(&ctrl_key("l"), None);
        assert!(
            !session.buffer.as_ref().unwrap().dirty(),
            "expanding context updates baseline simultaneously"
        );

        let parsed = parse_diff(&session.buffer.as_ref().unwrap().text()).expect("valid joined diff");
        assert_eq!(parsed.files[0].hunks.len(), 1);
        assert_eq!(parsed.files[0].hunks[0].new_start, 2);
        assert_eq!(parsed.files[0].hunks[0].new_count, 4);
    }

    #[test]
    fn amends_head_commit_message_and_hunk_in_real_git_and_computes_blame_targets() {
        let root = TempGuard(temp_dir("gitshow"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "a@b.test"]);
        git_cmd(&root.0, &["config", "user.name", "Author"]);

        fs::write(root.0.join("app.txt"), "alpha\nbeta\ngamma\n").expect("write v1");
        git_cmd(&root.0, &["add", "app.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "initial"]);

        fs::write(root.0.join("app.txt"), "alpha\nBETA\ngamma\n").expect("write v2");
        git_cmd(&root.0, &["add", "app.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Original subject\n\nBody line."]);

        let show = git_cmd(&root.0, &["show", "HEAD"]);
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let head_before = git.head_sha().expect("head before");

        let model = parse_diff(&show).expect("parse git show");
        let built = build_diff_document(&show, &model, &ws);
        let source = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);

        let targets = source.blame_targets(&show, &show).expect("blame targets");
        assert!(matches!(
            targets[0].as_ref().map(|t| &t.request),
            Some(BlameRequest::Commit { rev, .. }) if rev == &head_before
        ));
        let add_row = show
            .split('\n')
            .position(|l| l == "+BETA")
            .expect("find +BETA");
        assert!(matches!(
            targets[add_row].as_ref().map(|t| &t.request),
            Some(BlameRequest::File(FileBlameRequest { path, rev: Some(r), .. }))
                if path == "app.txt" && r == &head_before
        ));

        let mut session = Session::new(
            built.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(source),
            None,
        );
        session.handle_key(&Key::typed("e"), None);

        let subj_row = session
            .buffer
            .as_ref()
            .unwrap()
            .lines()
            .iter()
            .position(|l| l == "    Original subject")
            .expect("subject row");
        let subj_len = session.buffer.as_ref().unwrap().lines()[subj_row].len();
        move_cursor(&mut session, subj_row, subj_len);
        type_str(&mut session, " v2");

        let beta_row = session
            .buffer
            .as_ref()
            .unwrap()
            .lines()
            .iter()
            .position(|l| l == "+BETA")
            .expect("+BETA row");
        move_cursor(&mut session, beta_row, 5);
        type_str(&mut session, "_2");

        session.handle_key(&Key::named("f3"), None);
        session.handle_key(&Key::typed("s"), None);
        assert!(session.message.starts_with("Saved 1 file"));
        assert_eq!(git.head_sha().as_deref(), Some(head_before.as_str()));
        assert_eq!(
            fs::read_to_string(root.0.join("app.txt")).expect("disk after file-only"),
            "alpha\nBETA_2\ngamma\n"
        );
        assert!(
            session.buffer.as_ref().unwrap().dirty(),
            "commit message edit remains unsaved after file-only save"
        );

        session.handle_key(&Key::named("f3"), None);
        session.handle_key(&Key::typed("a"), None);
        assert_eq!(session.message, "Saved 0 files; Amended the commit");
        let head_after = git.head_sha().expect("head after");
        assert_ne!(head_after, head_before);
        assert_eq!(
            git_cmd(&root.0, &["log", "-1", "--format=%s"]).trim(),
            "Original subject v2"
        );
    }

    #[test]
    fn file_source_and_readonly_source_save_revert_and_blame() {
        let root = TempGuard(temp_dir("filesrc"));
        let p = root.0.join("note.txt");
        fs::write(&p, "hello\n").expect("write note.txt");

        let fs_src = file_source(
            p.to_string_lossy().into_owned(),
            None,
            FileSourceOptions::default(),
        );
        assert!(fs_src.editable());
        assert_eq!(fs_src.label(), Some("note.txt"));
        assert_eq!(
            fs_src.dirty_labels("hello\n", "world\n"),
            Some(vec!["note.txt".to_owned()])
        );
        let blamed = fs_src.blame_targets("a\nb", "a\nb").expect("file blame");
        assert_eq!(blamed.len(), 2);
        assert_eq!(
            fs_src
                .revert("hello\n", "world\n", 99, RevertScope::Chunk, None)
                .expect("file revert")
                .text,
            "hello\n"
        );
        assert_eq!(
            fs_src.save("world\n", &[], None, None).expect("file save"),
            "Saved 1 file"
        );
        assert_eq!(fs::read_to_string(&p).expect("read saved"), "world\n");

        let ro = readonly_source("Piped input is read-only.", None, None, None);
        assert!(!ro.editable());
        assert_eq!(
            ro.save("x", &[], None, None).expect("ro save returns reason"),
            "Piped input is read-only."
        );
    }

    #[test]
    fn amend_via_diff_source_handles_double_bom_body_and_rolls_back_bom_stripping_hook() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempGuard(temp_dir("doublebom"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "a@b.test"]);
        git_cmd(&root.0, &["config", "user.name", "Author"]);

        let file_path = root.0.join("bom_lead.txt");
        fs::write(&file_path, b"\xef\xbb\xbf\xef\xbb\xbfline 1\nline 2\n").expect("write v1");
        git_cmd(&root.0, &["add", "bom_lead.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "initial"]);

        fs::write(&file_path, b"\xef\xbb\xbf\xef\xbb\xbfline 1\nLINE 2\n").expect("write v2");
        git_cmd(&root.0, &["add", "bom_lead.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Update line 2"]);

        let show = git_cmd(&root.0, &["show", "HEAD"]);
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let head_v2 = git.head_sha().expect("head v2");

        let model = parse_diff(&show).expect("parse show");
        let built = build_diff_document(&show, &model, &ws);
        let source = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);
        let mut session = Session::new(
            built.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(source),
            None,
        );
        session.handle_key(&Key::typed("e"), None);

        let add_row = session
            .buffer
            .as_ref()
            .unwrap()
            .lines()
            .iter()
            .position(|l| l == "+LINE 2")
            .expect("+LINE 2 row");
        move_cursor(&mut session, add_row, 7);
        type_str(&mut session, "B");
        session.handle_key(&Key::named("f3"), None);
        session.handle_key(&Key::typed("a"), None);
        assert_eq!(session.message, "Saved 1 file; Amended the commit");
        let head_v2b = git.head_sha().expect("head v2b");
        assert_ne!(head_v2b, head_v2);
        assert_eq!(
            fs::read(&file_path).expect("read disk after amend"),
            b"\xef\xbb\xbf\xef\xbb\xbfline 1\nLINE 2B\n"
        );
        assert_eq!(git_cmd(&root.0, &["status", "--porcelain"]), "");

        // Install a post-commit hook that strips the single UTF-8 byte order mark on disk.
        let single_path = root.0.join("single_bom.txt");
        fs::write(&single_path, b"\xef\xbb\xbfalpha\nbeta\n").expect("write single v1");
        git_cmd(&root.0, &["add", "single_bom.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "add single bom"]);
        fs::write(&single_path, b"\xef\xbb\xbfalpha\nBETA\n").expect("write single v2");
        git_cmd(&root.0, &["add", "single_bom.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "update single bom"]);

        let single_show = git_cmd(&root.0, &["show", "HEAD"]);
        let single_ws = real_workspace(&root.0);
        let single_head = git.head_sha().expect("single head");
        let single_model = parse_diff(&single_show).expect("parse single show");
        let single_built = build_diff_document(&single_show, &single_model, &single_ws);
        let single_source = diff_source(
            single_ws,
            single_built.edit,
            None,
            Some(Arc::clone(&git)),
            None,
        );
        let mut single_session = Session::new(
            single_built.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(single_source),
            None,
        );
        single_session.handle_key(&Key::typed("e"), None);

        let hooks_dir = root.0.join(".git").join("hooks");
        fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
        let post_commit = hooks_dir.join("post-commit");
        let canon_single = fs::canonicalize(&single_path).expect("canonical single_bom.txt");
        fs::write(
            &post_commit,
            format!(
                "#!/bin/sh\nprintf 'alpha\\nBETAC\\n' > '{}'\n",
                canon_single.to_string_lossy()
            ),
        )
        .expect("write bom-stripping hook");
        fs::set_permissions(&post_commit, fs::Permissions::from_mode(0o755)).expect("chmod hook");

        let single_add_row = single_session
            .buffer
            .as_ref()
            .unwrap()
            .lines()
            .iter()
            .position(|l| l == "+BETA")
            .expect("+BETA row");
        move_cursor(&mut single_session, single_add_row, 5);
        type_str(&mut single_session, "C");
        single_session.handle_key(&Key::named("f3"), None);
        single_session.handle_key(&Key::typed("a"), None);
        assert!(
            single_session
                .message
                .contains("changed while commit hooks ran; no commit was amended."),
            "unexpected message: {}",
            single_session.message
        );
        assert!(
            single_session
                .message
                .contains("changed again and was not restored"),
            "unexpected message: {}",
            single_session.message
        );
        assert_eq!(git.head_sha().as_deref(), Some(single_head.as_str()));
        assert_eq!(
            fs::read(&single_path).expect("hook bytes left untouched"),
            b"alpha\nBETAC\n"
        );

        // Removing the BOM-stripping post-commit hook and retrying amend restores the baseline BOM
        // on disk and leaves a clean working tree.
        fs::remove_file(&post_commit).expect("remove bom-stripping hook");
        single_session.handle_key(&Key::named("f3"), None);
        single_session.handle_key(&Key::typed("a"), None);
        assert_eq!(single_session.message, "Saved 1 file; Amended the commit");
        let single_head_amended = git.head_sha().expect("amended single head");
        assert_ne!(single_head_amended, single_head);
        assert_eq!(
            fs::read(&single_path).expect("bom restored on disk"),
            b"\xef\xbb\xbfalpha\nBETAC\n"
        );
        assert_eq!(git_cmd(&root.0, &["status", "--porcelain"]), "");

        // External BOM-only modification on disk before save is rejected without overwriting the file.
        let ext_show = git_cmd(&root.0, &["show", "HEAD"]);
        let ext_ws = real_workspace(&root.0);
        let ext_model = parse_diff(&ext_show).expect("parse ext show");
        let ext_built = build_diff_document(&ext_show, &ext_model, &ext_ws);
        let ext_source = diff_source(ext_ws, ext_built.edit, None, None, None);
        let mut ext_session = Session::new(
            ext_built.doc,
            SessionOptions::default(),
            100,
            30,
            None,
            Some(ext_source),
            None,
        );
        ext_session.handle_key(&Key::typed("e"), None);

        // Strip only the UTF-8 BOM on disk while leaving the decoded text identical to baseline.
        fs::write(&single_path, b"alpha\nBETAC\n").expect("strip bom externally");
        let ext_add_row = ext_session
            .buffer
            .as_ref()
            .unwrap()
            .lines()
            .iter()
            .position(|l| l == "+BETAC")
            .expect("+BETAC row");
        move_cursor(&mut ext_session, ext_add_row, 6);
        type_str(&mut ext_session, "D");
        ext_session.handle_key(&Key::named("f3"), None);
        assert!(
            ext_session
                .message
                .contains("changed after this view opened; no files were saved."),
            "unexpected message: {}",
            ext_session.message
        );
        assert_eq!(
            fs::read(&single_path).expect("external bom-stripped bytes untouched"),
            b"alpha\nBETAC\n"
        );
    }

    #[test]
    fn lazy_expand_room_at_diff_model_and_revision_classify_avoid_unrelated_file_reads() {
        #[derive(Default)]
        struct CountingState {
            files: HashMap<String, String>,
            reads: Vec<String>,
            resolves: Vec<String>,
        }

        #[derive(Clone)]
        struct CountingWs(Arc<Mutex<CountingState>>);

        impl DiffWorkspace for CountingWs {
            fn resolve(&self, path: &str) -> Option<String> {
                let mut st = self.0.lock().unwrap();
                st.resolves.push(path.to_owned());
                let abs = format!("/ws/{path}");
                st.files.contains_key(&abs).then_some(abs)
            }

            fn read(&self, abs_path: &str) -> Option<String> {
                let mut st = self.0.lock().unwrap();
                st.reads.push(abs_path.to_owned());
                st.files.get(abs_path).cloned()
            }
        }

        let mut files = HashMap::new();
        for name in ["a.rs", "b.rs", "c.rs"] {
            let text: String = (1..=10).map(|i| format!("// {name} line {i}\n")).collect();
            files.insert(format!("/ws/{name}"), text);
        }
        let ws = CountingWs(Arc::new(Mutex::new(CountingState {
            files,
            reads: Vec::new(),
            resolves: Vec::new(),
        })));

        let diff = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -3,1 +3,1 @@
-// a.rs old 3
+// a.rs line 3
diff --git a/b.rs b/b.rs
--- a/b.rs
+++ b/b.rs
@@ -4,1 +4,1 @@
-// b.rs old 4
+// b.rs line 4
@@ -8,1 +8,1 @@
-// b.rs old 8
+// b.rs line 8
diff --git a/c.rs b/c.rs
--- a/c.rs
+++ b/c.rs
@@ -2,1 +2,1 @@
-// c.rs old 2
+// c.rs line 2
";
        let model = parse_diff(diff).expect("parse diff");
        let built = build_diff_document(diff, &model, &ws);
        {
            let mut st = ws.0.lock().unwrap();
            st.reads.clear();
            st.resolves.clear();
        }

        let source = diff_source(ws.clone(), built.edit, None, None, None);
        assert!(source.supports_expand());
        assert_eq!(source.diff_model(diff).as_deref(), Some(&model));
        assert!(ws.0.lock().unwrap().reads.is_empty());

        let b_hunk_0 = model.files[1].hunks[0].header_line;
        let b_hunk_1 = model.files[1].hunks[1].header_line;
        let room_0 = source
            .expand_room_at(diff, b_hunk_0)
            .expect("room for b.rs hunk 0");
        assert_eq!(
            room_0,
            HunkRoom {
                up: 3,
                down: 3,
                at_file_top: false,
                at_file_bottom: false,
            }
        );
        // Only b.rs was read; a.rs and c.rs were untouched, and the second hunk in b.rs hits the
        // cached line count with zero additional disk reads.
        assert_eq!(ws.0.lock().unwrap().reads, vec!["/ws/b.rs".to_owned()]);
        let room_1 = source
            .expand_room_at(diff, b_hunk_1)
            .expect("room for b.rs hunk 1");
        assert_eq!(
            room_1,
            HunkRoom {
                up: 3,
                down: 2,
                at_file_top: false,
                at_file_bottom: false,
            }
        );
        assert_eq!(ws.0.lock().unwrap().reads, vec!["/ws/b.rs".to_owned()]);

        // Negative cases: non-hunk lines and out-of-bounds indices return None.
        assert_eq!(source.expand_room_at(diff, b_hunk_0 + 1), None);
        assert_eq!(source.expand_room_at(diff, 0), None);
        assert_eq!(source.expand_room_at(diff, 999), None);

        assert_eq!(
            source.expand_room_at(diff, model.files[0].hunks[0].header_line),
            Some(HunkRoom {
                up: 2,
                down: 7,
                at_file_top: false,
                at_file_bottom: false,
            })
        );
        assert_eq!(
            source.expand_room_at(diff, model.files[2].hunks[0].header_line),
            Some(HunkRoom {
                up: 1,
                down: 8,
                at_file_top: false,
                at_file_bottom: false,
            })
        );

        // Verify revision-keyed policy queries and updated diff_model after expansion.
        let policy = source.policy().expect("writable policy");
        let lines: Vec<String> = diff.split('\n').map(str::to_owned).collect();
        assert_eq!(
            policy.region_kind_at_revision(&lines, b_hunk_0 + 1, Some(1)),
            Some(EditRegionKind::Removed)
        );
        assert_eq!(
            policy.region_kind_at_revision(&lines, b_hunk_0 + 2, Some(1)),
            Some(EditRegionKind::Hunk)
        );
        assert_eq!(
            policy.edit_start_at_revision(&lines, b_hunk_0 + 2, Some(1)),
            Some(1)
        );

        let expanded = source
            .expand_context(diff, diff, b_hunk_0 + 2, Some(true))
            .expect("expand up");
        assert_eq!(
            source
                .diff_model(&expanded.text)
                .as_ref()
                .map(|m| m.files[1].hunks[0].new_count),
            Some(4)
        );
        assert!(source.diff_model("not a diff\n").is_none());

        // Read-only diff source does not advertise context expansion.
        ws.0.lock().unwrap().files.clear();
        let ro_built = build_diff_document(diff, &model, &ws);
        let ro_source = diff_source(ws, ro_built.edit, None, None, None);
        assert!(!ro_source.editable());
        assert!(!ro_source.supports_expand());
        assert_eq!(ro_source.diff_model(diff).as_deref(), Some(&model));
    }

    #[test]
    fn blame_targets_for_lines_and_diff_count_contexts_match_batch_across_commits_and_unverified_files() {
        use crate::diffcounts::{DiffCountMode, diff_counts_with_model};

        let root = TempGuard(temp_dir("blameat"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "a@b.test"]);
        git_cmd(&root.0, &["config", "user.name", "Author"]);

        fs::write(root.0.join("one.rs"), "fn one() {\n    let a = 1;\n}\n").expect("write one v1");
        fs::write(root.0.join("two.rs"), "fn two() {\n    let b = 2;\n}\n").expect("write two v1");
        git_cmd(&root.0, &["add", "one.rs", "two.rs"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "initial"]);

        fs::write(
            root.0.join("one.rs"),
            "// added comment\nfn one() {\n    let a = 1;\n}\n",
        )
        .expect("write one v2");
        fs::write(
            root.0.join("two.rs"),
            "fn two() {\n    let b = 20;\n}\n",
        )
        .expect("write two v2");
        git_cmd(&root.0, &["add", "one.rs", "two.rs"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "Subject line\n\nSecond paragraph."]);

        let show = git_cmd(&root.0, &["show", "HEAD"]);
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let model = parse_diff(&show).expect("parse show");
        let built = build_diff_document(&show, &model, &ws);
        let edit_source_text = built.edit.source_text.clone();
        let source = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);

        // Edited text modifies one middle character of a commit-message line (preserving byte
        // length, first byte, and last byte) so unchanged_lines exercises both positive and
        // negative commit-region blame rows without false positives from boundary heuristics.
        let edited_show = show.replacen("    Second paragraph.", "    Sec0nd paragraph.", 1);
        assert_eq!(edited_show.len(), show.len());
        assert_eq!(edited_show.as_bytes().first(), show.as_bytes().first());
        assert_eq!(edited_show.as_bytes().last(), show.as_bytes().last());
        let expected_targets = source
            .blame_targets(&edited_show, &built.doc.text)
            .expect("full blame_targets");
        let modified_msg_line = show
            .lines()
            .position(|l| l == "    Second paragraph.")
            .expect("message line");
        assert_eq!(expected_targets[modified_msg_line], None);
        for (idx, expected) in expected_targets.iter().enumerate() {
            assert_eq!(
                source.blame_targets_for_lines(&edited_show, &built.doc.text, &[idx]),
                vec![expected.clone()],
                "blame_targets_for_lines mismatch at line {idx}"
            );
        }
        assert_eq!(
            source.blame_targets_for_lines(
                &edited_show,
                &built.doc.text,
                &[expected_targets.len() + 5],
            ),
            vec![None]
        );

        // Comment discounting via diff_count_contexts discounts one.rs's comment-only addition
        // while keeping two.rs's code change.
        let contexts = source
            .diff_count_contexts(&show)
            .expect("diff_count_contexts");
        let counts = diff_counts_with_model(
            &show,
            &model,
            &built.doc.lines,
            DiffCountMode::Comments,
            Some(&contexts),
        );
        assert_eq!(counts.files[0].adds, 0);
        assert_eq!(counts.files[0].dels, 0);
        assert_eq!(counts.files[1].adds, 1);
        assert_eq!(counts.files[1].dels, 1);

        // Working-tree diff (no commit header): diverge two.rs on disk and verify single-row
        // blame_targets_for_lines rejects unverified new-side rows in two.rs while still resolving
        // one.rs and deleted rows.
        let wt_diff = git_cmd(&root.0, &["diff", "HEAD~1", "HEAD"]);
        fs::write(root.0.join("two.rs"), "completely diverged on disk\n").expect("diverge two.rs");
        let wt_ws = real_workspace(&root.0);
        let wt_model = parse_diff(&wt_diff).expect("parse wt diff");
        let wt_built = build_diff_document(&wt_diff, &wt_model, &wt_ws);
        let wt_source = diff_source(wt_ws, wt_built.edit, None, Some(git), None);
        let wt_expected = wt_source
            .blame_targets(&wt_diff, &wt_diff)
            .expect("wt blame_targets");
        for (idx, expected) in wt_expected.iter().enumerate() {
            assert_eq!(
                wt_source.blame_targets_for_lines(&wt_diff, &wt_diff, &[idx]),
                vec![expected.clone()],
                "working-tree blame_targets_for_lines mismatch at line {idx}"
            );
        }

        // Batch viewport blame queries match full blame_targets on both unedited and edited
        // commit diffs, working-tree diffs, and read-only diff sources.
        let shared_show: &str = &built.doc.text;
        assert!(Arc::ptr_eq(
            &built.doc.text,
            edit_source_text.as_ref().unwrap()
        ));
        assert_eq!(
            source.blame_targets_for_lines(shared_show, shared_show, &[]),
            Vec::new()
        );
        let unedited_expected = source
            .blame_targets(shared_show, shared_show)
            .expect("unedited blame_targets");
        assert!(unedited_expected[modified_msg_line].is_some());
        let mut show_indices: Vec<usize> = (0..unedited_expected.len()).collect();
        show_indices.push(unedited_expected.len() + 3);
        let mut expected_with_oob = unedited_expected;
        expected_with_oob.push(None);
        assert_eq!(
            source.blame_targets_for_lines(shared_show, shared_show, &show_indices),
            expected_with_oob
        );

        let edited_indices: Vec<usize> = (0..expected_targets.len()).collect();
        assert_eq!(
            source.blame_targets_for_lines(&edited_show, shared_show, &edited_indices),
            expected_targets
        );

        let wt_indices: Vec<usize> = (0..wt_expected.len()).collect();
        assert_eq!(
            wt_source.blame_targets_for_lines(
                &wt_built.doc.text,
                &wt_built.doc.text,
                &wt_indices,
            ),
            wt_expected
        );

        fs::write(root.0.join("one.rs"), "also diverged on disk\n").expect("diverge one.rs");
        let ro_ws = real_workspace(&root.0);
        let ro_built = build_diff_document(&wt_diff, &wt_model, &ro_ws);
        let ro_source = diff_source(ro_ws, ro_built.edit, None, None, None);
        assert!(!ro_source.editable());
        let ro_expected = ro_source
            .blame_targets(&wt_diff, &wt_diff)
            .expect("readonly blame_targets");
        assert_eq!(
            ro_source.blame_targets_for_lines(
                &ro_built.doc.text,
                &ro_built.doc.text,
                &wt_indices,
            ),
            ro_expected
        );
    }

    #[test]
    fn shared_text_provenance_matches_owned_text_and_updates_across_expand() {
        let root = TempGuard(temp_dir("unedited-prov"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "a@b.test"]);
        git_cmd(&root.0, &["config", "user.name", "Author"]);

        fs::write(root.0.join("empty.txt"), "before\n").expect("write empty v1");
        fs::write(root.0.join("lf.txt"), "one\ntwo\nthree\nfour\n").expect("write lf v1");
        fs::write(root.0.join("no_nl.txt"), "head\nold tail").expect("write no_nl v1");
        fs::write(root.0.join("crlf.txt"), "first\r\nsecond\r\n").expect("write crlf v1");
        git_cmd(&root.0, &["add", "empty.txt", "lf.txt", "no_nl.txt", "crlf.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "v1"]);

        fs::write(root.0.join("empty.txt"), "").expect("write empty v2");
        fs::write(root.0.join("lf.txt"), "one\ntwo\nTHREE\nfour\n").expect("write lf v2");
        fs::write(root.0.join("no_nl.txt"), "head\nnew tail").expect("write no_nl v2");
        fs::write(root.0.join("crlf.txt"), "first\r\nSECOND\r\n").expect("write crlf v2");

        // Pure-LF diff across empty, trailing-newline, and unterminated-tail files shares the
        // exact Arc<str> pointer between Document and DiffEdit.
        let lf_diff = git_cmd(&root.0, &["diff", "--", "empty.txt", "lf.txt", "no_nl.txt"]);
        let lf_ws = real_workspace(&root.0);
        let lf_model = parse_diff(&lf_diff).expect("parse lf diff");
        let lf_built = build_diff_document(&lf_diff, &lf_model, &lf_ws);
        assert!(Arc::ptr_eq(
            &lf_built.doc.text,
            lf_built.edit.source_text.as_ref().unwrap()
        ));
        let lf_src = diff_source(lf_ws, lf_built.edit, None, None, None);
        assert_eq!(
            lf_src.line_ending_provenance(&lf_built.doc.text),
            lf_src.line_ending_provenance(&lf_diff)
        );

        // Mixed LF + CRLF diff provenance before and after context expansion.
        let mixed_diff = git_cmd(&root.0, &["diff", "-U0", "--", "lf.txt", "crlf.txt"]);
        let mixed_ws = real_workspace(&root.0);
        let mixed_model = parse_diff(&mixed_diff).expect("parse mixed diff");
        let mixed_built = build_diff_document(&mixed_diff, &mixed_model, &mixed_ws);
        let mixed_src = diff_source(mixed_ws, mixed_built.edit, None, None, None);
        let before_expand = mixed_src.line_ending_provenance(&mixed_built.doc.text);
        assert_eq!(before_expand, mixed_src.line_ending_provenance(&mixed_diff));

        let hunk_body_line = mixed_model.files[1].hunks[0].header_line + 1;
        let expanded = mixed_src
            .expand_context(&mixed_diff, &mixed_diff, hunk_body_line, Some(true))
            .expect("expand context up");
        let after_expand = mixed_src.line_ending_provenance(&expanded.text);
        assert!(after_expand.is_some());
        assert_ne!(after_expand, before_expand);
    }

    #[test]
    fn uncommitted_utf8_bom_diff_resolves_line_zero_blame_target_and_rejects_diverged_disk() {
        use crate::blame::blame_runner;

        let root = TempGuard(temp_dir("bom-blame"));
        git_cmd(&root.0, &["init", "-q", "-b", "main"]);
        git_cmd(&root.0, &["config", "user.email", "alice@example.test"]);
        git_cmd(&root.0, &["config", "user.name", "Alice"]);

        let bom_path = root.0.join("bom.txt");
        fs::write(&bom_path, b"\xef\xbb\xbffirst line\nsecond line\n").expect("write v1");
        git_cmd(&root.0, &["add", "bom.txt"]);
        git_cmd(&root.0, &["commit", "-q", "-m", "initial bom file"]);

        fs::write(&bom_path, b"\xef\xbb\xbffirst line\nSECOND LINE\n").expect("write uncommitted");
        let diff = git_cmd(&root.0, &["diff"]);
        let line0_row = diff
            .split('\n')
            .position(|l| l == " \u{FEFF}first line")
            .expect("BOM-prefixed context row");
        let del_row = diff
            .split('\n')
            .position(|l| l == "-second line")
            .expect("deleted row");
        let add_row = diff
            .split('\n')
            .position(|l| l == "+SECOND LINE")
            .expect("added row");

        // Positive case: disk matches diff (with UTF-8 BOM stripped by ws.read), resolving
        // Some(BlameTarget) on line 0 whose text matches real `git blame --porcelain` output.
        let ws = real_workspace(&root.0);
        let git = real_git(&root.0);
        let model = parse_diff(&diff).expect("parse diff");
        let built = build_diff_document(&diff, &model, &ws);
        let source = diff_source(ws, built.edit, None, Some(Arc::clone(&git)), None);

        let targets =
            source.blame_targets_for_lines(&diff, &diff, &[line0_row, del_row, add_row]);
        assert_eq!(targets.len(), 3);
        let t0 = targets[0].as_ref().expect("line 0 blame target");
        assert_eq!(t0.line, 0);
        assert_eq!(t0.text.as_deref(), Some("\u{FEFF}first line"));
        assert!(targets[1].is_some(), "deleted line blames HEAD");
        let t_add = targets[2].as_ref().expect("added line blame target");
        assert_eq!(t_add.line, 1);
        assert_eq!(t_add.text.as_deref(), Some("SECOND LINE"));

        let blame_lines = blame_runner()
            .run(&t0.request)
            .expect("real git blame on BOM file");
        assert_eq!(blame_lines[0].author, "Alice");
        assert_eq!(Some(blame_lines[0].text.as_str()), t0.text.as_deref());

        // Negative case 1: line 1 text on disk diverges from the diff hunk.
        fs::write(&bom_path, b"\xef\xbb\xbfdiverged first\nSECOND LINE\n")
            .expect("diverge line 1 text");
        let div_ws = real_workspace(&root.0);
        let div_built = build_diff_document(&diff, &model, &div_ws);
        let div_source = diff_source(div_ws, div_built.edit, None, Some(Arc::clone(&git)), None);
        let div_targets =
            div_source.blame_targets_for_lines(&diff, &diff, &[line0_row, del_row, add_row]);
        assert_eq!(div_targets[0], None);
        assert!(div_targets[1].is_some(), "deleted old-side row still blames HEAD");
        assert_eq!(div_targets[2], None);

        // Negative case 2: UTF-8 BOM stripped on disk while line text stays identical.
        fs::write(&bom_path, b"first line\nSECOND LINE\n").expect("strip BOM on disk");
        let nobom_ws = real_workspace(&root.0);
        let nobom_built = build_diff_document(&diff, &model, &nobom_ws);
        let nobom_source =
            diff_source(nobom_ws, nobom_built.edit, None, Some(Arc::clone(&git)), None);
        let nobom_targets =
            nobom_source.blame_targets_for_lines(&diff, &diff, &[line0_row, del_row, add_row]);
        assert_eq!(nobom_targets[0], None);
        assert!(nobom_targets[1].is_some());
        assert_eq!(nobom_targets[2], None);

        // Negative case 3: extra trailing empty `+` line in diff past disk EOF is rejected.
        fs::write(&bom_path, b"\xef\xbb\xbffirst line\nSECOND LINE\n")
            .expect("restore matching 2-line BOM file");
        let extra_empty_diff = diff
            .replacen("@@ -1,2 +1,2 @@", "@@ -1,2 +1,3 @@", 1)
            .replacen("+SECOND LINE\n", "+SECOND LINE\n+\n", 1);
        let extra_line_row = extra_empty_diff
            .split('\n')
            .position(|l| l == "+")
            .expect("extra trailing empty + row");
        let extra_ws = real_workspace(&root.0);
        let extra_model = parse_diff(&extra_empty_diff).expect("parse extra-line diff");
        let extra_built = build_diff_document(&extra_empty_diff, &extra_model, &extra_ws);
        let extra_source =
            diff_source(extra_ws, extra_built.edit, None, Some(Arc::clone(&git)), None);
        let extra_targets = extra_source.blame_targets_for_lines(
            &extra_empty_diff,
            &extra_empty_diff,
            &[line0_row, del_row, add_row, extra_line_row],
        );
        assert_eq!(extra_targets[0], None);
        assert!(extra_targets[1].is_some(), "deleted old-side row still blames HEAD");
        assert_eq!(extra_targets[2], None);
        assert_eq!(extra_targets[3], None);

        // Negative case 4: disk loses trailing EOF newline while diff hunk expects trailing `\n`.
        fs::write(&bom_path, b"\xef\xbb\xbffirst line\nSECOND LINE")
            .expect("strip trailing newline on disk");
        let eof_ws = real_workspace(&root.0);
        let eof_built = build_diff_document(&diff, &model, &eof_ws);
        let eof_source = diff_source(eof_ws, eof_built.edit, None, Some(git), None);
        let eof_targets =
            eof_source.blame_targets_for_lines(&diff, &diff, &[line0_row, del_row, add_row]);
        assert_eq!(eof_targets[0], None);
        assert!(eof_targets[1].is_some());
        assert_eq!(eof_targets[2], None);
    }

    #[test]
    fn reparse_settles_pending_parses_on_expand_and_edit_while_unedited_render_preserves_pending() {
        let root = TempGuard(temp_dir("settle-reparse"));
        fs::write(root.0.join("guide.md"), "# Heading\n\nSome **bold** text.\n")
            .expect("write guide.md");
        fs::write(
            root.0.join("lib.rs"),
            "// header\npub fn compute() -> i32 {\n    1\n}\n// footer\n",
        )
        .expect("write lib.rs");

        let diff = "\
diff --git a/guide.md b/guide.md
--- a/guide.md
+++ b/guide.md
@@ -1,3 +1,3 @@
 # Heading
 
-Some *old* text.
+Some **bold** text.
diff --git a/lib.rs b/lib.rs
--- a/lib.rs
+++ b/lib.rs
@@ -2,3 +2,3 @@
 pub fn compute() -> i32 {
-    0
+    1
 }
";
        let ws = real_workspace(&root.0);
        let model = parse_diff(diff).expect("parse diff");
        let cache = WorkspaceCache::new();
        let pending = PendingParses::new(0);
        let built = build_diff_document_with_options(
            diff,
            &model,
            &ws,
            Some(&cache),
            ViewMode::Source,
            None,
            Some(&pending),
        )
        .expect("deferred startup build");
        assert!(!built.doc.definitions.contains_key("compute"));
        assert!(!pending.is_settled());

        let source = diff_source(
            ws,
            built.edit,
            Some(cache),
            None,
            Some(pending.clone()),
        );
        assert!(source.has_renderer());

        // Negative: rendering an unedited source while sections are still pending does NOT settle
        // PendingParses and skips unfinished renderable sections in O(1).
        let unedited_rendered = source
            .render(&built.doc)
            .expect("render ok")
            .expect("has renderer");
        assert!(!pending.is_settled());
        assert_eq!(unedited_rendered, built.doc);

        // Positive: expanding context via Ctrl-L (`expand_context` + `source.parse`) settles
        // PendingParses so off-budget code sections receive full AST structure and definitions.
        let lib_hunk_body = model.files[1].hunks[0].header_line + 1;
        let expanded = source
            .expand_context(diff, diff, lib_hunk_body, Some(true))
            .expect("expand lib.rs context up");
        let reparsed = source.parse(&expanded.text, None);
        assert!(pending.is_settled());
        assert!(reparsed.definitions.contains_key("compute"));
        let rendered_after_expand = source
            .render(&reparsed)
            .expect("render after expand")
            .expect("rendered doc");
        assert!(rendered_after_expand.definitions.contains_key("compute"));
        assert_ne!(rendered_after_expand.lines, reparsed.lines);
    }
}

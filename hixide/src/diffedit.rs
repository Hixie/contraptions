use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;

use crate::ansi::cp_len;
use crate::commitmsg::{
    CommitHeader, CommitMessage, GitRunner, MESSAGE_INDENT, extract_message,
    find_commit_header_candidates, find_commit_headers, find_commit_messages, message_at,
    same_commit, without_transport_cr,
};
use crate::diff::{DiffFile, DiffHunk, DiffLine, DiffLineKind, DiffModel, parse_diff};
use crate::diffcounts::DiffCountFileContext;
use crate::diffdoc::{
    DiffEdit, DiffFileLanguages, DiffWorkspace, PendingParses, WorkspaceCache,
    build_diff_document_with_options, diff_languages,
};
use crate::editsource::{
    EditPolicy, EditRegionKind, EditableSource, ExpandResult, HunkRoom, ParsedHunk, PendingAmend,
    RevealedRange, RevertResult, RevertScope, SaveOptions, short_name,
};
use crate::languages::{Highlighter, Language, can_render_diff_lines, plain_text_language};
use crate::model::{
    BlameRequest, BlameTarget, Document, FileBlameRequest, Line, LineBg, LineEnding,
    LineEndingProvenance, Span, TokenClass, ViewMode,
};

const DEFAULT_EXPAND_AMOUNT: usize = 10;
const MAX_COMPARED_LINE_PAIRS: usize = 1 << 22;

fn strip_first_char(s: &str) -> &str {
    let mut chars = s.chars();
    chars.next();
    chars.as_str()
}

fn first_char(s: &str) -> Option<char> {
    s.chars().next()
}

fn side_start(start: usize, count: usize) -> usize {
    if count == 0 {
        start
    } else {
        start.saturating_sub(1)
    }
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
                .and_then(|p| edit.file_text.get(p).map(String::as_str));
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

fn hunk_commit_owners(text: &str, git: Option<&dyn GitRunner>) -> Vec<Option<String>> {
    let Some(model) = parse_diff(text) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let headers = find_commit_headers(&lines);
    let candidates = find_commit_header_candidates(&lines);
    static INDEX_LINE_RE: OnceLock<Regex> = OnceLock::new();
    let index_re = INDEX_LINE_RE.get_or_init(|| {
        Regex::new(r"^index ([0-9a-f]{4,64})\.\.([0-9a-f]{4,64})(?:\s|$)").expect("index re")
    });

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
            let objects = lines[file.header_line..first_hunk.min(lines.len())]
                .iter()
                .find_map(|line| index_re.captures(without_transport_cr(line)));
            if let Some(caps) = objects {
                for candidate in candidates.iter().rev() {
                    if candidate.line >= file.header_line {
                        continue;
                    }
                    if g.commit_matches_diff(
                        &candidate.sha,
                        file.old_path.as_deref(),
                        file.new_path.as_deref(),
                        &caps[1],
                        &caps[2],
                    ) {
                        owner = Some(candidate.sha.clone());
                        break;
                    }
                }
            }
        } else {
            for header in &headers {
                if header.line >= file.header_line {
                    break;
                }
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

fn baseline_line_provenance(
    body: &str,
    original: Option<&FileContentLine>,
    diff_uses_crlf_transport: bool,
) -> Option<LineEndingProvenance> {
    let orig = original?;
    Some(LineEndingProvenance {
        ending: orig.ending,
        body_carries_crlf_ending: !diff_uses_crlf_transport
            && orig.ending == LineEnding::Crlf
            && body.ends_with('\r'),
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

fn hunk_new_side<S: AsRef<str>>(
    raw_lines: &[S],
    model: &DiffModel,
    hunk: &DiffHunk,
    info: &MutableHunk,
) -> HunkNewSide {
    let mut lines = Vec::new();
    let mut source_rows = Vec::new();
    let mut no_trailing_newline = false;
    let crlf_transport = raw_lines
        .get(hunk.header_line)
        .is_some_and(|h| h.as_ref().ends_with('\r'));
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
            let raw = raw_lines.get(line).map_or("", |s| s.as_ref());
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
            && raw_lines
                .get(line)
                .is_some_and(|s| without_transport_cr(s.as_ref()) == "\\ No newline at end of file")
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

fn diff_line_ending_provenance(
    text: &str,
    file_text: &HashMap<String, String>,
    hunks: &[MutableHunk],
    changed_hunks: Option<&HashSet<usize>>,
    parsed_model: Option<&DiffModel>,
) -> Vec<Option<LineEndingProvenance>> {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut provenance = vec![None; raw_lines.len()];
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
            let mut file_lines = file_content_lines(base);
            if splice_start(info) + info.new_count == file_lines.len() + 1
                && (base.is_empty() || base.ends_with('\n'))
            {
                file_lines.push(FileContentLine {
                    text: String::new(),
                    ending: LineEnding::None,
                });
            }
            let side = hunk_new_side(&raw_lines, model, hunk, info);
            let crlf_diff = side.fallback_ending == LineEnding::Crlf;
            for (row_offset, &source_row) in side.source_rows.iter().enumerate() {
                provenance[source_row] = baseline_line_provenance(
                    &side.lines[row_offset],
                    file_lines.get(splice_start(info) + row_offset),
                    crlf_diff,
                );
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
    file_text: &HashMap<String, String>,
    hunks: &[MutableHunk],
    line_endings: &[Option<LineEndingProvenance>],
    changed_hunks: Option<&HashSet<usize>>,
    parsed_model: Option<&DiffModel>,
) -> (Vec<String>, HashMap<String, String>) {
    let raw_lines: Vec<&str> = text.split('\n').collect();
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
            let current = hunk_new_side(&raw_lines, model, hunk, info);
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
        splices.sort_by(|a, b| b.start_index.cmp(&a.start_index));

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
) -> Option<String> {
    let new_path = file.new_path.as_deref()?;
    let abs_path = ws.resolve(new_path)?;
    cache
        .and_then(|c| c.file(&abs_path))
        .and_then(|wf| wf.file_text)
        .or_else(|| ws.read(&abs_path))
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

fn locate_hunk_at(model: &DiffModel, line: usize) -> Option<LocatedHunk<'_>> {
    let mut found = None;
    let mut gi = 0usize;
    for f in &model.files {
        for h in &f.hunks {
            if line >= h.header_line && line <= h.end_line {
                found = Some(LocatedHunk {
                    hunk: h,
                    file: f,
                    index: gi,
                });
            }
            gi += 1;
        }
    }
    found
}

fn expand_room(
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    hunks: &[MutableHunk],
    current: &str,
) -> HashMap<usize, HunkRoom> {
    let mut out = HashMap::new();
    let Some(model) = parse_diff(current) else {
        return out;
    };
    let mut by_file: HashMap<Option<String>, Vec<(usize, &MutableHunk)>> = HashMap::new();
    for (idx, h) in hunks.iter().enumerate() {
        by_file.entry(h.abs_path.clone()).or_default().push((idx, h));
    }
    let mut line_counts: HashMap<Option<String>, Option<usize>> = HashMap::new();
    let mut gi = 0usize;
    for f in &model.files {
        for h in &f.hunks {
            let cur_idx = gi;
            gi += 1;
            let Some(range) = hunks.get(cur_idx) else {
                continue;
            };
            let file_len = *line_counts
                .entry(f.new_path.clone())
                .or_insert_with(|| new_side_text(ws, cache, f).map(|c| file_line_count(&c)));
            if let Some(len) = file_len {
                let peers = by_file
                    .get(&range.abs_path)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let (_, room) = hunk_room(cur_idx, range, peers, len);
                out.insert(h.header_line, room);
            }
        }
    }
    out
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

fn expand_context_inner(
    ws: &dyn DiffWorkspace,
    cache: Option<&WorkspaceCache>,
    hunks: &mut Vec<MutableHunk>,
    current: &str,
    baseline: &str,
    cursor_line: usize,
    up_in: Option<bool>,
    amount: usize,
) -> Option<ExpandResult> {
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
    model
        .files
        .iter()
        .position(|file| line >= file.header_line && line <= file.end_line)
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
    Line {
        text: line_text.to_owned(),
        spans,
        bg,
        ..Line::default()
    }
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
    file_text: HashMap<String, String>,
    hunks: Vec<MutableHunk>,
}

fn apply_complete_hunk_side(
    raw_lines: &[&str],
    model: &DiffModel,
    lines: &mut [Line],
    hunk: &DiffHunk,
    is_old: bool,
    complete: &[Line],
    file_side: &DiffSide,
    line_offset: isize,
) {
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
    for line in (hunk.header_line + 1)..=hunk.end_line {
        let kind = model.lines.get(line).map(|l| l.kind);
        let included = if is_old {
            matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Del))
        } else {
            matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Add))
        };
        if included {
            fragment.push((line, strip_first_char(raw_lines[line])));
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
                        hunk,
                        true,
                        co,
                        &tf.old_side,
                        0,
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
                                entry.hunk,
                                false,
                                &complete_new,
                                &entry.side,
                                start + delta - h_start,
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

/// Incremental syntax highlighter for unified diffs.
pub struct DiffHighlighter {
    text: String,
    lines: Vec<Line>,
    old_file_lines: Option<Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>>,
    languages_for: Arc<dyn Fn(&str, &DiffModel) -> Vec<DiffFileLanguages> + Send + Sync>,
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

/// Build an incremental [`DiffHighlighter`] seeded with `initial_text` and optional pre-rendered
/// `seed` lines.
pub fn create_diff_highlighter(
    initial_text: &str,
    seed: Option<&[Line]>,
    old_file_lines: Option<Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>>,
    languages_for: Option<Arc<dyn Fn(&str, &DiffModel) -> Vec<DiffFileLanguages> + Send + Sync>>,
    line_endings: Option<&[Option<LineEndingProvenance>]>,
) -> DiffHighlighter {
    create_diff_highlighter_internal(
        initial_text,
        seed,
        old_file_lines,
        languages_for,
        None,
        line_endings,
    )
}

fn create_diff_highlighter_internal(
    initial_text: &str,
    seed: Option<&[Line]>,
    old_file_lines: Option<Arc<dyn Fn(usize) -> Option<Vec<Line>> + Send + Sync>>,
    languages_for: Option<Arc<dyn Fn(&str, &DiffModel) -> Vec<DiffFileLanguages> + Send + Sync>>,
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

fn compute_commit_lines(text: &str) -> CommitLines {
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(model) = parse_diff(text) else {
        return HashMap::new();
    };
    let regions = commit_regions(&find_commit_headers(&lines), &model);
    let mut out: CommitLines = HashMap::new();
    for (sha, start, end) in regions {
        let region_lines: Vec<String> = lines[start..end]
            .iter()
            .map(|&l| without_transport_cr(l).to_owned())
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

fn diff_blame_targets(
    text: &str,
    saved: &CommitLines,
    ws: &dyn DiffWorkspace,
    mut root_fn: impl FnMut() -> Option<String>,
) -> Vec<Option<BlameTarget>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut targets = vec![None; lines.len()];
    let Some(model) = parse_diff(text) else {
        return targets;
    };
    let commits = find_commit_headers(&lines);
    let cwd = if commits.is_empty() {
        None
    } else {
        root_fn()
    };
    if let Some(ref repo_cwd) = cwd {
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (sha, start, end) in commit_regions(&commits, &model) {
            let request = BlameRequest::Commit {
                cwd: repo_cwd.clone(),
                rev: sha.clone(),
            };
            let nth = *seen.get(&sha).unwrap_or(&0);
            seen.insert(sha.clone(), nth + 1);
            let current: Vec<&str> = lines[start..end]
                .iter()
                .map(|&l| without_transport_cr(l))
                .collect();
            let before = saved
                .get(&sha)
                .and_then(|list| list.get(nth))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for (i, is_unchanged) in unchanged_lines(&current, before).into_iter().enumerate() {
                if is_unchanged {
                    targets[start + i] = Some(BlameTarget {
                        request: request.clone(),
                        line: 0,
                        text: None,
                    });
                }
            }
        }
    }

    let mut file_at = |path: Option<&str>,
                       rev: Option<String>,
                       object: Option<String>|
     -> Option<FileBlameRequest> {
        let p = path?;
        if let Some(abs) = ws.resolve(p) {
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
        let top = rev.as_ref().and_then(|_| root_fn())?;
        Some(FileBlameRequest {
            cwd: top,
            path: p.to_owned(),
            rev,
            contents: None,
            object,
        })
    };

    for file in &model.files {
        let commit = commits.iter().rfind(|c| c.line < file.header_line);
        let new_side = file_at(
            file.new_path.as_deref(),
            commit.map(|c| c.sha.clone()),
            None,
        );
        let old_side = file.old_object.as_ref().and_then(|obj| {
            let rev = match commit {
                Some(c) => c
                    .parent
                    .clone()
                    .unwrap_or_else(|| format!("{}^", c.sha)),
                None => "HEAD".to_owned(),
            };
            file_at(file.old_path.as_deref(), Some(rev), Some(obj.clone()))
        });
        let on_disk: Option<Vec<String>> = if commit.is_some() {
            None
        } else {
            new_side.as_ref().and_then(|ns| {
                let joined = Path::new(&ns.cwd).join(&ns.path);
                ws.read(&joined.to_string_lossy())
                    .map(|s| s.split('\n').map(str::to_owned).collect())
            })
        };

        for hunk in &file.hunks {
            let mut added: Vec<(usize, usize, String)> = Vec::new();
            for row in (hunk.header_line + 1)..=hunk.end_line {
                let Some(dl) = model.lines.get(row) else {
                    continue;
                };
                let text = strip_first_char(lines[row]).to_owned();
                if let Some(nl) = dl.new_line {
                    added.push((row, nl, text));
                } else if let (Some(ol), Some(os)) = (dl.old_line, old_side.as_ref()) {
                    targets[row] = Some(BlameTarget {
                        request: BlameRequest::File(os.clone()),
                        line: ol,
                        text: Some(text),
                    });
                }
            }
            let verified_on_disk = commit.is_some()
                || added.iter().all(|(_, line, text)| {
                    on_disk.as_ref().is_some_and(|disk| {
                        disk.get(*line)
                            .is_some_and(|d| without_transport_cr(d) == without_transport_cr(text))
                    })
                });
            if verified_on_disk && let Some(ref ns) = new_side {
                for (row, line, text) in added {
                    targets[row] = Some(BlameTarget {
                        request: BlameRequest::File(ns.clone()),
                        line,
                        text: Some(text),
                    });
                }
            }
        }
    }
    targets
}

//
// Diff count contexts reconstruction
//

fn hunk_side_has_no_newline(
    hunk: &DiffHunk,
    is_old: bool,
    raw: &[&str],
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
    raw: &[&str],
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
                let mut t = strip_first_char(raw.get(i).copied().unwrap_or(""));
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
    save_hunks: &'a [MutableHunk],
    row: usize,
) -> Option<&'a MutableHunk> {
    let model = model?;
    let mut gi = 0usize;
    for f in &model.files {
        for h in &f.hunks {
            let idx = gi;
            gi += 1;
            if row > h.header_line && row <= h.end_line {
                return save_hunks.get(idx).filter(|info| is_writable(info));
            }
        }
    }
    None
}

fn editable_hunk_region(
    model: Option<&DiffModel>,
    save_hunks: &[MutableHunk],
    line_text: &str,
    row: usize,
) -> Option<EditRegionKind> {
    let info = editable_hunk_info(model, save_hunks, row)?;
    match first_char(line_text) {
        Some('+' | ' ') => Some(EditRegionKind::Hunk),
        Some('-') if can_resurrect(info) => Some(EditRegionKind::Removed),
        _ => None,
    }
}

fn editable_start(
    model: Option<&DiffModel>,
    save_hunks: &[MutableHunk],
    line_text: &str,
    row: usize,
) -> Option<usize> {
    let info = editable_hunk_info(model, save_hunks, row)?;
    if !matches!(first_char(line_text), Some('+' | ' ')) {
        return None;
    }
    let has_bom_prefix = info.new_file_has_utf8_bom == Some(true)
        && model.and_then(|m| m.lines.get(row)).and_then(|l| l.new_line) == Some(0)
        && line_text.chars().nth(1) == Some('\u{FEFF}');
    Some(if has_bom_prefix { 2 } else { 1 })
}

fn diff_logical_end(model: Option<&DiffModel>, lines: &[String], row: usize) -> usize {
    let line = lines.get(row).map_or("", String::as_str);
    let length = cp_len(line);
    if !line.ends_with('\r') {
        return length;
    }
    let hunk = model.and_then(|m| locate_hunk_at(m, row).map(|lh| lh.hunk));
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

    fn read_blob(&self, object: &str) -> Option<String> {
        self.base.read_blob(object)
    }

    fn blob_has_utf8_bom(&self, object: &str) -> Option<bool> {
        self.base.blob_has_utf8_bom(object)
    }

    fn read_blobs(&self, objects: &[String]) -> Option<HashMap<String, String>> {
        self.base.read_blobs(objects)
    }
}

#[derive(Default)]
struct ClassifyMemo {
    text: String,
    model: Option<DiffModel>,
    commits: Vec<CommitHeader>,
    messages: Vec<CommitMessage>,
    initialized: bool,
}

struct DiffEditState {
    expected_files: HashMap<String, String>,
    save_hunks: Vec<MutableHunk>,
    expected_head: Option<String>,
    unedited_text: Option<String>,
    resolved_commits: HashMap<String, Option<String>>,
    blame_root: Option<Option<String>>,
    saved_blame: Option<(String, CommitLines)>,
    last_parse: Option<(String, Option<DiffModel>)>,
    classify_memo: ClassifyMemo,
}

struct DiffSourceCore {
    ws: Arc<dyn DiffWorkspace>,
    edit: DiffEdit,
    cache: Option<WorkspaceCache>,
    git: Option<Arc<dyn GitRunner>>,
    pending: Option<PendingParses>,
    shown_head: Option<String>,
    shown_ref: Option<String>,
    has_rendered_view: bool,
    state: Mutex<DiffEditState>,
}

impl DiffSourceCore {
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

    fn classify(
        &self,
        lines: &[String],
    ) -> (Option<DiffModel>, Vec<CommitHeader>, Vec<CommitMessage>) {
        let text = lines.join("\n");
        let mut state = self.state.lock().expect("diff edit state mutex");
        if !state.classify_memo.initialized || state.classify_memo.text != text {
            let model = parse_diff(&text);
            let commits = find_commit_headers(lines);
            let messages = find_commit_messages(lines);
            state.classify_memo = ClassifyMemo {
                text,
                model,
                commits,
                messages,
                initialized: true,
            };
        }
        (
            state.classify_memo.model.clone(),
            state.classify_memo.commits.clone(),
            state.classify_memo.messages.clone(),
        )
    }

    fn edited_languages(&self, text: &str, model: &DiffModel) -> Vec<DiffFileLanguages> {
        if self.edit.languages.len() == model.files.len() {
            self.edit.languages.clone()
        } else {
            diff_languages(text, model, self.ws.as_ref())
        }
    }

    fn parse_diff_remembered(&self, text: &str) -> Option<DiffModel> {
        {
            let state = self.state.lock().expect("diff edit state mutex");
            if let Some((ref last_t, ref last_m)) = state.last_parse
                && last_t == text
            {
                return last_m.clone();
            }
        }
        let parsed = parse_diff(text);
        self.state.lock().expect("diff edit state mutex").last_parse =
            Some((text.to_owned(), parsed.clone()));
        parsed
    }

    fn compute_stateful_edits(
        &self,
        text: &str,
        model: &DiffModel,
        languages: &[DiffFileLanguages],
        line_endings: Option<&[Option<LineEndingProvenance>]>,
    ) -> HashMap<String, String> {
        let (expected_files, save_hunks, is_unedited) = {
            let state = self.state.lock().expect("diff edit state mutex");
            (
                state.expected_files.clone(),
                state.save_hunks.clone(),
                state.unedited_text.as_deref() == Some(text),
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
        );
        outputs
            .into_iter()
            .filter(|(path, edited)| {
                stateful_paths.contains(path) && expected_files.get(path) != Some(edited)
            })
            .collect()
    }

    fn reparse(
        &self,
        text: &str,
        view_mode: ViewMode,
        line_endings: Option<&[Option<LineEndingProvenance>]>,
        include_stateful_edits: bool,
    ) -> Document {
        let Some(model) = self.parse_diff_remembered(text) else {
            return plain_text_language().parse_document(text, None, false);
        };
        let languages = self.edited_languages(text, &model);
        let stateful_edits = if include_stateful_edits {
            self.compute_stateful_edits(text, &model, &languages, line_endings)
        } else {
            HashMap::new()
        };
        if stateful_edits.is_empty() {
            return build_diff_document_with_options(
                text,
                &model,
                self.ws.as_ref(),
                self.cache.as_ref(),
                view_mode,
                Some(&languages),
                self.pending.as_ref(),
            )
            .map(|b| b.doc)
            .unwrap_or_else(|_| plain_text_language().parse_document(text, None, false));
        }
        let edited_ws = EditedWorkspace {
            base: self.ws.as_ref(),
            edits: &stateful_edits,
        };
        let editing_cache = self
            .cache
            .as_ref()
            .map(|c| c.editing(stateful_edits.keys().cloned()));
        build_diff_document_with_options(
            text,
            &model,
            &edited_ws,
            editing_cache.as_ref(),
            view_mode,
            Some(&languages),
            self.pending.as_ref(),
        )
        .map(|b| b.doc)
        .unwrap_or_else(|_| plain_text_language().parse_document(text, None, false))
    }

    fn build_diff_count_contexts(&self, text: &str) -> Vec<DiffCountFileContext> {
        let Some(model) = parse_diff(text) else {
            return Vec::new();
        };
        let raw_arc: Arc<Vec<String>> = Arc::new(text.split('\n').map(str::to_owned).collect());
        let diff_lines_arc: Arc<Vec<DiffLine>> = Arc::new(model.lines.clone());
        let decided = self.edited_languages(text, &model);
        let old_fn = self.edit.old_file_lines_fn();

        model
            .files
            .into_iter()
            .enumerate()
            .map(|(file_index, file)| {
                let langs = decided[file_index].clone();
                let old_fn_1 = Arc::clone(&old_fn);
                let old_fn_2 = Arc::clone(&old_fn);
                let new_lang = Arc::clone(&langs.new_language);
                let raw_ref = Arc::clone(&raw_arc);
                let dl_ref = Arc::clone(&diff_lines_arc);
                let file_name = file.new_path.clone().or_else(|| file.old_path.clone());

                DiffCountFileContext::new(langs)
                    .with_old_lines(move || old_fn_1(file_index))
                    .with_new_lines(move || {
                        let old = old_fn_2(file_index)?;
                        let raw_slices: Vec<&str> = raw_ref.iter().map(String::as_str).collect();
                        let rebuilt = reconstruct_new_side(&file, &old, &raw_slices, &dl_ref);
                        Some(new_lang.highlight_lines(&rebuilt, file_name.as_deref(), false))
                    })
            })
            .collect()
    }

    fn compute_blame_targets(&self, text: &str, baseline: &str) -> Vec<Option<BlameTarget>> {
        let commits = {
            let mut state = self.state.lock().expect("diff edit state mutex");
            if state
                .saved_blame
                .as_ref()
                .is_none_or(|(b, _)| b != baseline)
            {
                state.saved_blame = Some((baseline.to_owned(), compute_commit_lines(baseline)));
            }
            state.saved_blame.as_ref().expect("saved_blame").1.clone()
        };
        diff_blame_targets(text, &commits, self.ws.as_ref(), || {
            let existing = self.state.lock().expect("diff edit state mutex").blame_root.clone();
            if let Some(root) = existing {
                return root;
            }
            let root = self.git.as_ref().and_then(|g| g.repo_root());
            self.state.lock().expect("diff edit state mutex").blame_root = Some(root.clone());
            root
        })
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
        match self.region_kind(lines, row)? {
            EditRegionKind::Hunk => {
                let (model, _, _) = self.core.classify(lines);
                let state = self.core.state.lock().expect("diff edit state mutex");
                let line_text = lines.get(row).map_or("", String::as_str);
                editable_start(model.as_ref(), &state.save_hunks, line_text, row)
            }
            EditRegionKind::Message => Some(MESSAGE_INDENT.len()),
            EditRegionKind::Removed => None,
        }
    }

    fn not_editable_message(&self, lines: &[String], row: usize) -> Option<String> {
        self.core.shown_head.as_ref()?;
        let (_, commits, _) = self.core.classify(lines);
        let commit = commits.iter().take_while(|c| c.line <= row).last()?;
        if !self.core.matches_shown_head(&commit.sha) {
            Some("This line belongs to a commit other than HEAD and cannot be edited.".to_owned())
        } else {
            None
        }
    }

    fn region_kind(&self, lines: &[String], row: usize) -> Option<EditRegionKind> {
        let (model, _, messages) = self.core.classify(lines);
        let line_text = lines.get(row).map_or("", String::as_str);
        {
            let state = self.core.state.lock().expect("diff edit state mutex");
            if let Some(kind) =
                editable_hunk_region(model.as_ref(), &state.save_hunks, line_text, row)
            {
                return Some(kind);
            }
        }
        if self.core.shown_head.is_some()
            && let Some(m) = message_at(&messages, row)
            && self.core.matches_shown_head(&m.sha)
        {
            return Some(EditRegionKind::Message);
        }
        None
    }

    fn hunk_at(&self, lines: &[String], row: usize) -> Option<ParsedHunk> {
        let (model, _, _) = self.core.classify(lines);
        let model = model?;
        let hunk = locate_hunk_at(&model, row)?.hunk.clone();
        (row > hunk.header_line).then_some(ParsedHunk { model, hunk })
    }

    fn has_utf8_bom(&self, lines: &[String], row: usize) -> Option<bool> {
        let (model, _, _) = self.core.classify(lines);
        let state = self.core.state.lock().expect("diff edit state mutex");
        editable_hunk_info(model.as_ref(), &state.save_hunks, row)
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
        Ok(Some(
            self.core
                .reparse(&source.text, ViewMode::Rendered, None, false),
        ))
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
        Ok(Some(self.core.reparse(
            &source.text,
            ViewMode::Rendered,
            None,
            true,
        )))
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
        let core_ref = Arc::clone(&self.core);
        let langs_for: Arc<dyn Fn(&str, &DiffModel) -> Vec<DiffFileLanguages> + Send + Sync> =
            Arc::new(move |t: &str, m: &DiffModel| core_ref.edited_languages(t, m));
        Some(Box::new(create_diff_highlighter_internal(
            text,
            seed_lines,
            Some(self.core.edit.old_file_lines_fn()),
            Some(langs_for),
            Some(snapshot),
            line_endings,
        )))
    }

    fn line_ending_provenance(&self, text: &str) -> Option<Vec<Option<LineEndingProvenance>>> {
        let state = self.core.state.lock().expect("diff edit state mutex");
        Some(diff_line_ending_provenance(
            text,
            &state.expected_files,
            &state.save_hunks,
            None,
            None,
        ))
    }

    fn dirty_labels(&self, original: &str, current: &str) -> Option<Vec<String>> {
        let (expected_files, save_hunks) = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            (state.expected_files.clone(), state.save_hunks.clone())
        };
        let endings =
            diff_line_ending_provenance(current, &expected_files, &save_hunks, None, None);
        let changed = changed_hunk_indices(original, current);
        let (ordered_paths, _) = collect_file_outputs(
            current,
            &expected_files,
            &save_hunks,
            &endings,
            Some(&changed),
            None,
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
        let baseline_endings = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            diff_line_ending_provenance(
                original,
                &state.expected_files,
                &state.save_hunks,
                None,
                None,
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

    fn expand_context(
        &self,
        current: &str,
        baseline: &str,
        cursor_line: usize,
        up: Option<bool>,
    ) -> Option<ExpandResult> {
        let mut state = self.core.state.lock().expect("diff edit state mutex");
        state.unedited_text = None;
        expand_context_inner(
            self.core.ws.as_ref(),
            self.core.cache.as_ref(),
            &mut state.save_hunks,
            current,
            baseline,
            cursor_line,
            up,
            DEFAULT_EXPAND_AMOUNT,
        )
    }

    fn expand_room(&self, current: &str) -> Option<HashMap<usize, HunkRoom>> {
        let hunks = self
            .core
            .state
            .lock()
            .expect("diff edit state mutex")
            .save_hunks
            .clone();
        Some(expand_room(
            self.core.ws.as_ref(),
            self.core.cache.as_ref(),
            &hunks,
            current,
        ))
    }

    fn policy(&self) -> Option<&dyn EditPolicy> {
        Some(&self.policy)
    }

    fn logical_end(&self, lines: &[String], row: usize) -> Option<usize> {
        let (model, _, _) = self.core.classify(lines);
        Some(diff_logical_end(model.as_ref(), lines, row))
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
        if line_endings.len() != text.split('\n').count() {
            return Err("Edited diff row provenance is incomplete.".to_owned());
        }

        let (expected_files, save_hunks, expected_head) = {
            let state = self.core.state.lock().expect("diff edit state mutex");
            (
                state.expected_files.clone(),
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
            None,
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
                None,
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
            contents: String,
        }

        let mut writes = Vec::new();
        for path in &ordered_changed_paths {
            let contents = &changes[path];
            let Some(before) = self.core.ws.read(path) else {
                return Err(format!("Could not read {path}; no files were saved."));
            };
            let expected = expected_files.get(path);
            if Some(&before) != expected && &before != contents {
                return Err(format!(
                    "{path} changed after this view opened; no files were saved."
                ));
            }
            if &before != contents {
                writes.push(PlannedWrite {
                    path: path.clone(),
                    before,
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
                let res = git.amend_commit(
                    replacement_message.as_deref(),
                    &commit_files,
                    exp_head,
                    self.core.shown_ref.as_deref(),
                    Some(&changes),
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
                for (path, contents) in changes {
                    if let Some(ref cache) = self.core.cache {
                        cache.forget(&path);
                    }
                    state.expected_files.insert(path, contents);
                }
                for (hunk_idx, new_start, new_count) in advanced_hunks {
                    state.save_hunks[hunk_idx].new_start = new_start;
                    state.save_hunks[hunk_idx].new_count = new_count;
                }
                Ok(save_status(writes.len(), amended_status.as_deref()))
            }
            Err(detail) => {
                let mut rollback_errors = Vec::new();
                for w in attempted.into_iter().rev() {
                    let live = self.core.ws.read(&w.path);
                    if live.as_deref() == Some(w.before.as_str()) {
                        continue;
                    }
                    if live.as_deref() != Some(w.contents.as_str()) {
                        rollback_errors
                            .push(format!("{} changed again and was not restored", w.path));
                        continue;
                    }
                    if let Err(rb_err) = self.core.ws.write(&w.path, &w.before) {
                        rollback_errors.push(rb_err);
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
    edit: DiffEdit,
    cache: Option<WorkspaceCache>,
    git: Option<Arc<dyn GitRunner>>,
    pending: Option<PendingParses>,
) -> Box<dyn EditableSource> {
    let ws_arc: Arc<dyn DiffWorkspace> = Arc::new(ws);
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

    let shown_head = git.as_ref().and_then(|g| g.head_sha());
    let shown_ref = git.as_ref().and_then(|g| g.head_ref());
    let has_rendered_view = edit.languages.iter().any(|l| {
        can_render_diff_lines(l.old_language.as_ref())
            || can_render_diff_lines(l.new_language.as_ref())
    });
    let commit_owners =
        hunk_commit_owners(edit.source_text.as_deref().unwrap_or(""), git.as_deref());
    let save_hunks = mutable_hunks(&edit, &commit_owners);
    let has_resurrectable = save_hunks.iter().any(can_resurrect);
    let expected_files = edit.file_text.clone();
    let unedited_text = edit.source_text.clone();

    let core = Arc::new(DiffSourceCore {
        ws: ws_arc,
        edit,
        cache,
        git,
        pending,
        shown_head: shown_head.clone(),
        shown_ref,
        has_rendered_view,
        state: Mutex::new(DiffEditState {
            expected_files,
            save_hunks,
            expected_head: shown_head,
            unedited_text,
            resolved_commits: HashMap::new(),
            blame_root: None,
            saved_blame: None,
            last_parse: None,
            classify_memo: ClassifyMemo::default(),
        }),
    });

    let source_lines: Vec<&str> = core
        .edit
        .source_text
        .as_deref()
        .unwrap_or("")
        .split('\n')
        .collect();
    if core.edit.lines.is_empty()
        && !has_resurrectable
        && core.editable_message(&source_lines).is_none()
    {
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

/// Interactive in-place diff and commit-message buffer editor backed by an [`EditableSource`].
pub struct DiffEditor<'a> {
    source: &'a dyn EditableSource,
    pub lines: Vec<String>,
    pub line_endings: Vec<Option<LineEndingProvenance>>,
    pub baseline: String,
    pub row: usize,
    pub col: usize,
    split_row: Option<usize>,
    pub status_message: String,
}

impl<'a> DiffEditor<'a> {
    pub fn new(source: &'a dyn EditableSource, initial_text: &str) -> Self {
        let lines: Vec<String> = initial_text.split('\n').map(str::to_owned).collect();
        let line_endings = source
            .line_ending_provenance(initial_text)
            .unwrap_or_else(|| vec![None; lines.len()]);
        Self {
            source,
            lines,
            line_endings,
            baseline: initial_text.to_owned(),
            row: 0,
            col: 0,
            split_row: None,
            status_message: String::new(),
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn dirty(&self) -> bool {
        self.text() != self.baseline
    }

    pub fn logical_line_end(&self, row: usize) -> usize {
        let line = self.lines.get(row).map_or("", String::as_str);
        let phys = cp_len(line);
        let ordinary = if line.ends_with('\r') && row + 1 < self.lines.len() {
            phys.saturating_sub(1)
        } else {
            phys
        };
        self.source
            .logical_end(&self.lines, row)
            .unwrap_or(ordinary)
            .min(phys)
    }

    pub fn move_to(&mut self, row: usize, col: usize) {
        self.row = row.min(self.lines.len().saturating_sub(1));
        self.col = col.min(self.logical_line_end(self.row));
    }

    fn splice_lines(
        &mut self,
        row: usize,
        count: usize,
        replacement: Vec<String>,
        cursor_row_offset: usize,
        cursor_col: usize,
    ) {
        let end = (row + count).min(self.lines.len());
        let removed_endings = self.line_endings[row..end].to_vec();
        let repl_endings: Vec<Option<LineEndingProvenance>> = if count == replacement.len() {
            removed_endings
        } else if count == 0 {
            vec![None; replacement.len()]
        } else {
            let inherited = removed_endings.into_iter().rev().flatten().next();
            vec![inherited; replacement.len()]
        };
        self.lines.splice(row..end, replacement);
        self.line_endings.splice(row..end, repl_endings);
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.line_endings.push(None);
        }
        self.row = (row + cursor_row_offset).min(self.lines.len() - 1);
        self.col = cursor_col.min(cp_len(&self.lines[self.row]));
    }

    pub fn can_resurrect_removed_line(&self) -> bool {
        let Some(pol) = self.source.policy() else {
            return false;
        };
        self.lines
            .get(self.row)
            .is_some_and(|l| first_char(l) == Some('-'))
            && pol.region_kind(&self.lines, self.row) == Some(EditRegionKind::Removed)
    }

    fn not_editable_reason(&self) -> String {
        if self.can_resurrect_removed_line() {
            return "This removed line isn't editable; press R to resurrect it.".to_owned();
        }
        self.source
            .policy()
            .and_then(|p| p.not_editable_message(&self.lines, self.row))
            .unwrap_or_else(|| "This line isn't editable.".to_owned())
    }

    fn in_message_row(&self) -> bool {
        self.source
            .policy()
            .is_some_and(|p| p.region_kind(&self.lines, self.row) == Some(EditRegionKind::Message))
    }

    fn prepare_context_edit(&mut self) {
        if self.source.policy().is_none() || self.in_message_row() {
            return;
        }
        let Some(line) = self.lines.get(self.row) else {
            return;
        };
        if first_char(line) != Some(' ') {
            return;
        }
        let content = strip_first_char(line).to_owned();
        let col = self.col;
        let row = self.row;
        self.splice_lines(
            row,
            1,
            vec![format!("-{content}"), format!("+{content}")],
            1,
            col,
        );
        self.split_row = Some(self.row);
    }

    fn collapse_unchanged_pair(&mut self) {
        if self.source.policy().is_none() || Some(self.row) != self.split_row || self.row == 0 {
            return;
        }
        let cur = &self.lines[self.row];
        let above = &self.lines[self.row - 1];
        if first_char(cur) == Some('+')
            && first_char(above) == Some('-')
            && strip_first_char(cur) == strip_first_char(above)
        {
            let body = strip_first_char(cur).to_owned();
            let col = self.col;
            let start_row = self.row - 1;
            self.splice_lines(start_row, 2, vec![format!(" {body}")], 0, col);
            self.split_row = None;
        }
    }

    fn parsed_hunk_at(&self, row: usize) -> Option<ParsedHunk> {
        if let Some(pol) = self.source.policy()
            && let Some(ph) = pol.hunk_at(&self.lines, row)
        {
            return Some(ph);
        }
        let model = parse_diff(&self.text())?;
        for f in &model.files {
            for h in &f.hunks {
                if row > h.header_line && row <= h.end_line {
                    return Some(ParsedHunk {
                        model: model.clone(),
                        hunk: h.clone(),
                    });
                }
            }
        }
        None
    }

    /// Insert characters on the current row past the protected diff marker,
    /// splitting a context line into a `-`/`+` pair and collapsing if equal.
    pub fn insert_text(&mut self, text: &str) -> Result<(), String> {
        if !self.source.editable() {
            let msg = self
                .source
                .reason()
                .unwrap_or("This view is read-only.")
                .to_owned();
            self.status_message = msg.clone();
            return Err(msg);
        }
        if let Some(pol) = self.source.policy() {
            if text.contains('\n') {
                let msg = "Multi-line paste is not supported in diff lines.".to_owned();
                self.status_message = msg.clone();
                return Err(msg);
            }
            let Some(start) = pol.edit_start(&self.lines, self.row) else {
                let msg = self.not_editable_reason();
                self.status_message = msg.clone();
                return Err(msg);
            };
            let end = self.logical_line_end(self.row);
            if self.col > end {
                self.col = end;
            }
            if self.col < start {
                self.col = start;
            }
            self.prepare_context_edit();
        }

        let mut chars: Vec<char> = self.lines[self.row].chars().collect();
        let insert_chars: Vec<char> = text.chars().collect();
        let pos = self.col.min(chars.len());
        chars.splice(pos..pos, insert_chars.iter().copied());
        self.lines[self.row] = chars.into_iter().collect();
        self.col = pos + insert_chars.len();
        self.collapse_unchanged_pair();
        let clamp_end = self.logical_line_end(self.row);
        if self.col > clamp_end {
            self.col = clamp_end;
        }
        Ok(())
    }

    /// Delete one character backward, collapse an undone context edit back to a context line,
    /// remove an empty diff line, or refuse deleting the protected diff marker.
    pub fn backspace(&mut self) -> Result<(), String> {
        if !self.source.editable() {
            let msg = self
                .source
                .reason()
                .unwrap_or("This view is read-only.")
                .to_owned();
            self.status_message = msg.clone();
            return Err(msg);
        }
        let Some(pol) = self.source.policy() else {
            if self.col > 0 {
                let mut chars: Vec<char> = self.lines[self.row].chars().collect();
                chars.remove(self.col - 1);
                self.lines[self.row] = chars.into_iter().collect();
                self.col -= 1;
            } else if self.row > 0 {
                let prev_end = self.logical_line_end(self.row - 1);
                let prev_chars: String = self.lines[self.row - 1].chars().take(prev_end).collect();
                let cur = self.lines.remove(self.row);
                let cur_end = self.line_endings.remove(self.row);
                self.lines[self.row - 1] = format!("{prev_chars}{cur}");
                self.line_endings[self.row - 1] = cur_end;
                self.row -= 1;
                self.col = prev_end;
            }
            return Ok(());
        };

        let Some(start) = pol.edit_start(&self.lines, self.row) else {
            let msg = self.not_editable_reason();
            self.status_message = msg.clone();
            return Err(msg);
        };
        let end = self.logical_line_end(self.row);
        if self.col > end {
            self.col = end;
        }
        if self.col > start {
            self.prepare_context_edit();
            let mut chars: Vec<char> = self.lines[self.row].chars().collect();
            chars.remove(self.col - 1);
            self.lines[self.row] = chars.into_iter().collect();
            self.col -= 1;
            self.collapse_unchanged_pair();
            return Ok(());
        }
        if self.logical_line_end(self.row) <= start && self.row > 0 {
            self.remove_diff_line(start);
            self.collapse_unchanged_pair();
            return Ok(());
        }
        let msg = "The diff marker column cannot be deleted.".to_owned();
        self.status_message = msg.clone();
        Err(msg)
    }

    fn remove_diff_line(&mut self, marker_len: usize) {
        let marker = first_char(&self.lines[self.row]);
        let is_context = marker == Some(' ')
            && self
                .source
                .policy()
                .is_some_and(|p| p.region_kind(&self.lines, self.row) == Some(EditRegionKind::Hunk));
        let parsed = self.parsed_hunk_at(self.row);
        let hunk_header = parsed.as_ref().map(|p| p.hunk.header_line);
        self.transfer_protected_prefix(marker_len, parsed.as_ref());

        if is_context {
            let rest = strip_first_char(&self.lines[self.row]).to_owned();
            self.lines[self.row] = format!("-{rest}");
            self.col = 1.min(cp_len(&self.lines[self.row]));
            if let Some(hdr) = hunk_header {
                adjust_hunk_counts(&mut self.lines, hdr, 0, -1);
            }
            return;
        }

        let prev_ending = self.line_endings[self.row - 1];
        self.lines.remove(self.row);
        self.line_endings.remove(self.row);
        self.row -= 1;
        self.line_endings[self.row] = prev_ending;
        self.col = self.logical_line_end(self.row);
        if let Some(hdr) = hunk_header {
            let old_delta = if matches!(marker, Some(' ' | '-')) {
                -1
            } else {
                0
            };
            let new_delta = if matches!(marker, Some(' ' | '+')) {
                -1
            } else {
                0
            };
            adjust_hunk_counts(&mut self.lines, hdr, old_delta, new_delta);
        }
    }

    fn transfer_protected_prefix(&mut self, marker_len: usize, parsed: Option<&ParsedHunk>) {
        let Some(parsed) = parsed else {
            return;
        };
        let prefix: String = self.lines[self.row]
            .chars()
            .skip(1)
            .take(marker_len.saturating_sub(1))
            .collect();
        if prefix.is_empty() {
            return;
        }
        for row in (self.row + 1)..=parsed.hunk.end_line {
            let kind = parsed.model.lines.get(row).map(|l| l.kind);
            if !matches!(kind, Some(DiffLineKind::Ctx | DiffLineKind::Add)) {
                continue;
            }
            let body = if kind == Some(DiffLineKind::Add) || first_char(&self.lines[row]) == Some(' ')
            {
                strip_first_char(&self.lines[row]).to_owned()
            } else {
                self.lines[row].clone()
            };
            if kind == Some(DiffLineKind::Add) {
                self.lines[row] = format!("+{prefix}{body}");
            } else {
                let saved_row = self.row;
                let saved_col = self.col;
                self.splice_lines(
                    row,
                    1,
                    vec![format!("-{body}"), format!("+{prefix}{body}")],
                    0,
                    1,
                );
                self.row = saved_row;
                self.col = saved_col;
            }
            return;
        }
    }

    /// Split the current line on `Enter`, inserting `+`-prefixed diff lines or indented
    /// commit-message lines and updating `@@` hunk counts.
    pub fn insert_newline(&mut self) -> Result<(), String> {
        if !self.source.editable() {
            let msg = self
                .source
                .reason()
                .unwrap_or("This view is read-only.")
                .to_owned();
            self.status_message = msg.clone();
            return Err(msg);
        }
        let Some(pol) = self.source.policy() else {
            let chars: Vec<char> = self.lines[self.row].chars().collect();
            let end = self.logical_line_end(self.row);
            let split = self.col.min(end);
            let suffix: String = chars[end..].iter().collect();
            let before: String = chars[..split].iter().collect::<String>() + &suffix;
            let after: String = chars[split..end].iter().collect::<String>() + &suffix;
            let row = self.row;
            self.splice_lines(row, 1, vec![before, after], 1, 0);
            return Ok(());
        };

        let Some(start) = pol.edit_start(&self.lines, self.row) else {
            let msg = self.not_editable_reason();
            self.status_message = msg.clone();
            return Err(msg);
        };
        let end = self.logical_line_end(self.row);
        if self.col > end {
            self.col = end;
        }
        if self.col < start {
            self.col = start;
        }

        if self.in_message_row() {
            let indent = pol.message_indent().to_owned();
            let chars: Vec<char> = self.lines[self.row].chars().collect();
            let split = self.col.min(end);
            let suffix: String = chars[end..].iter().collect();
            let before: String = chars[..split].iter().collect::<String>() + &suffix;
            let after: String =
                indent.clone() + &chars[split..end].iter().collect::<String>() + &suffix;
            let row = self.row;
            self.splice_lines(row, 1, vec![before, after], 1, cp_len(&indent));
            return Ok(());
        }

        let prefix = pol.insert_prefix().to_owned();
        let hunk_header = self.parsed_hunk_at(self.row).map(|p| p.hunk.header_line);
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let on_context = chars.first() == Some(&' ');
        let transport = if end < chars.len() { "\r" } else { "" };

        if on_context && self.col <= start {
            let protected_prefix: String = chars[1..start].iter().collect();
            let row = self.row;
            if !protected_prefix.is_empty() {
                let content: String = chars[start..end].iter().collect();
                self.splice_lines(
                    row,
                    1,
                    vec![
                        format!("-{protected_prefix}{content}{transport}"),
                        format!("{prefix}{protected_prefix}{transport}"),
                        format!("{prefix}{content}{transport}"),
                    ],
                    2,
                    1,
                );
            } else {
                self.splice_lines(row, 0, vec![format!("{prefix}{transport}")], 1, start);
            }
            self.split_row = None;
        } else if on_context && self.col < end {
            self.prepare_context_edit();
            self.split_diff_line(&prefix);
        } else if on_context {
            let next_row = self.row + 1;
            self.splice_lines(
                next_row,
                0,
                vec![format!("{prefix}{transport}")],
                0,
                cp_len(&prefix),
            );
        } else {
            self.split_diff_line(&prefix);
        }

        if let Some(hdr) = hunk_header {
            adjust_hunk_counts(&mut self.lines, hdr, 0, 1);
        }
        Ok(())
    }

    fn split_diff_line(&mut self, prefix: &str) {
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let logical_end = self.logical_line_end(self.row);
        let transport = if logical_end < chars.len() { "\r" } else { "" };
        let split = self.col.min(logical_end);
        let before: String = chars[..split].iter().collect();
        let after: String = chars[split..logical_end].iter().collect();
        let row = self.row;
        self.splice_lines(
            row,
            1,
            vec![
                format!("{before}{transport}"),
                format!("{prefix}{after}{transport}"),
            ],
            1,
            cp_len(prefix),
        );
    }

    /// Resurrect a removed (`-`) diff line back onto the new side (`R` key).
    pub fn resurrect_removed_line(&mut self) -> Result<bool, String> {
        if !self.can_resurrect_removed_line() {
            return Ok(false);
        }
        let target_row = self.row;
        let parsed = self.parsed_hunk_at(target_row);
        let hunk_header = parsed.as_ref().map(|p| p.hunk.header_line);
        let line = self.lines[target_row].clone();
        let old_has_utf8_bom = parsed
            .as_ref()
            .and_then(|p| p.model.lines.get(target_row))
            .and_then(|l| l.old_line)
            == Some(0)
            && line.chars().nth(1) == Some('\u{FEFF}');
        let new_has_utf8_bom = self
            .source
            .policy()
            .and_then(|p| p.has_utf8_bom(&self.lines, target_row))
            == Some(true);

        let carries_new_utf8_bom = new_has_utf8_bom
            && parsed.as_ref().is_some_and(|p| {
                let mut ins_line = if p.hunk.new_count == 0 {
                    p.hunk.new_start
                } else {
                    p.hunk.new_start - 1
                };
                for cand in (p.hunk.header_line + 1)..target_row {
                    if matches!(
                        p.model.lines.get(cand).map(|l| l.kind),
                        Some(DiffLineKind::Ctx | DiffLineKind::Add)
                    ) {
                        ins_line += 1;
                    }
                }
                ins_line == 0
            });

        let new_side_bom_carrier = if carries_new_utf8_bom {
            parsed.as_ref().and_then(|p| {
                ((p.hunk.header_line + 1)..=p.hunk.end_line).find(|&r| {
                    let dl = p.model.lines.get(r);
                    matches!(dl.map(|l| l.kind), Some(DiffLineKind::Ctx | DiffLineKind::Add))
                        && dl.and_then(|l| l.new_line) == Some(0)
                        && self.lines.get(r).and_then(|s| s.chars().nth(1)) == Some('\u{FEFF}')
                })
            })
        } else {
            None
        };

        let Some(hdr) = hunk_header else {
            return Err("the hunk header of a resurrectable line did not parse".to_owned());
        };
        if !adjust_hunk_counts(&mut self.lines, hdr, 0, 1) {
            return Err("the hunk header of a resurrectable line did not parse".to_owned());
        }

        let skip_chars = if old_has_utf8_bom { 2 } else { 1 };
        let decoded_content: String = line.chars().skip(skip_chars).collect();
        let new_content = format!(
            "{}{decoded_content}",
            if carries_new_utf8_bom { "\u{FEFF}" } else { "" }
        );
        let as_context = old_has_utf8_bom == carries_new_utf8_bom;
        self.splice_lines(
            target_row,
            1,
            if as_context {
                vec![format!(" {new_content}")]
            } else {
                vec![line, format!("+{new_content}")]
            },
            usize::from(!as_context),
            1 + usize::from(carries_new_utf8_bom),
        );

        if let Some(carrier_orig) = new_side_bom_carrier {
            let carrier_row =
                carrier_orig + usize::from(!as_context && carrier_orig >= target_row);
            let carrier = self.lines[carrier_row].clone();
            match first_char(&carrier) {
                Some('+') => {
                    let stripped: String = carrier.chars().skip(2).collect();
                    self.lines[carrier_row] = format!("+{stripped}");
                }
                Some(' ') => {
                    let cur_row = self.row;
                    let cur_col = self.col;
                    let stripped: String = carrier.chars().skip(2).collect();
                    self.splice_lines(
                        carrier_row,
                        1,
                        vec![format!("-\u{FEFF}{stripped}"), format!("+{stripped}")],
                        0,
                        1,
                    );
                    self.move_to(cur_row + usize::from(carrier_row < cur_row), cur_col);
                }
                _ => {}
            }
        }

        self.collapse_unchanged_pair();
        self.status_message = "Resurrected the removed line.".to_owned();
        Ok(true)
    }

    /// Revert edits at `scope` (`Ctrl-R`).
    pub fn revert(&mut self, scope: RevertScope) -> bool {
        let current = self.text();
        let Some(res) = self.source.revert(
            &self.baseline,
            &current,
            self.row,
            scope,
            Some(&self.line_endings),
        ) else {
            return false;
        };
        self.lines = res.text.split('\n').map(str::to_owned).collect();
        self.line_endings = res
            .line_endings
            .unwrap_or_else(|| vec![None; self.lines.len()]);
        self.split_row = None;
        self.move_to(res.cursor_line, 0);
        true
    }

    /// Reveal surrounding context around the cursor's hunk (`Ctrl-L`).
    pub fn expand_context(&mut self, up: Option<bool>) -> Option<ExpandResult> {
        let current = self.text();
        let res = self
            .source
            .expand_context(&current, &self.baseline, self.row, up)?;
        let mut next_endings = self.line_endings.clone();
        let ins_at = res.inserted_at.min(next_endings.len());
        next_endings.splice(ins_at..ins_at, res.inserted_line_endings.clone());
        if let Some(rem) = res.removed_at {
            let adjusted = if rem >= res.inserted_at {
                rem + res.inserted
            } else {
                rem
            };
            if adjusted < next_endings.len() {
                next_endings.remove(adjusted);
            }
        }
        self.lines = res.text.split('\n').map(str::to_owned).collect();
        self.baseline = res.baseline.clone();
        next_endings.resize(self.lines.len(), None);
        self.line_endings = next_endings;
        self.split_row = None;
        self.move_to(res.cursor_line, self.col);
        Some(res)
    }

    /// Persist edits to disk and/or amend `HEAD`, updating the clean baseline and row provenance.
    pub fn save(&mut self, options: Option<SaveOptions>) -> Result<String, String> {
        let current = self.text();
        let status = self.source.save(
            &current,
            &self.line_endings,
            Some(&self.baseline),
            options,
        )?;
        self.baseline = self
            .source
            .baseline_after_save(&self.baseline, &current, options);
        self.line_endings = self
            .source
            .line_ending_provenance(&current)
            .unwrap_or_else(|| vec![None; self.lines.len()]);
        self.split_row = None;
        self.status_message = status.clone();
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commitmsg::real_git;
    use crate::diffdoc::{build_diff_document, real_workspace};
    use crate::editsource::{FileSourceOptions, file_source, readonly_source};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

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

        let mut editor = DiffEditor::new(source.as_ref(), diff);

        // 1. Edit context line (" line 3\r" at row 7): splits into -/+ pair, then collapses when undone!
        editor.move_to(7, 7);
        editor.insert_text("!").expect("edit context");
        assert_eq!(editor.lines[7], "-line 3\r");
        assert_eq!(editor.lines[8], "+line 3!\r");
        assert_eq!(editor.row, 8);
        assert_eq!(
            source.dirty_labels(&editor.baseline, &editor.text()),
            Some(vec!["m.txt".to_owned()])
        );

        editor.backspace().expect("undo char");
        assert_eq!(editor.text(), diff, "pair collapsed back to original context line");
        assert_eq!(
            source.dirty_labels(&editor.baseline, &editor.text()),
            Some(Vec::new())
        );

        // 2. Removed line refuses text editing, then resurrects on `R`!
        editor.move_to(5, 1);
        let err = editor.insert_text("X").expect_err("removed line is protected");
        assert!(err.contains("press R to resurrect"));
        assert!(editor.resurrect_removed_line().expect("resurrect"));
        assert_eq!(editor.lines[5], " old 2\r");
        assert!(editor.lines[3].starts_with("@@ -1,3 +1,4 @@"));

        // 3. Revert chunk (`Ctrl-R`) restores baseline, then edit added line and save preserving BOM + CRLF!
        assert!(editor.revert(RevertScope::Chunk));
        assert_eq!(editor.text(), diff);

        editor.move_to(6, 7);
        editor.insert_text(" updated").expect("edit added line");
        let status = editor.save(None).expect("save");
        assert_eq!(status, "Saved 1 file");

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

        let rooms = source.expand_room(diff).expect("expand_room");
        assert_eq!(
            rooms.get(&3),
            Some(&HunkRoom {
                up: 1,
                down: 2,
                at_file_top: false,
                at_file_bottom: false,
            })
        );

        // Expand hunk 0 downward across the 2-line gap (lines 3 and 4): the two hunks touch and join!
        let mut editor = DiffEditor::new(source.as_ref(), diff);
        editor.move_to(5, 1);
        let expanded = editor.expand_context(Some(false)).expect("expand down");
        assert_eq!(expanded.revealed, RevealedRange { from: 3, to: 4 });
        assert!(expanded.removed_at.is_some(), "adjacent hunk header removed");
        assert!(!editor.dirty(), "expanding context updates baseline simultaneously");

        let parsed = parse_diff(&editor.text()).expect("valid joined diff");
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

        // Verify blame targets attribute commit header/message lines to HEAD and added line to app.txt@HEAD.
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

        // Edit both the commit message subject and the `+BETA` hunk line, then save!
        let mut editor = DiffEditor::new(source.as_ref(), &show);
        let subj_row = editor
            .lines
            .iter()
            .position(|l| l == "    Original subject")
            .expect("subject row");
        editor.move_to(subj_row, editor.lines[subj_row].len());
        editor.insert_text(" v2").expect("edit commit subject");

        let beta_row = editor
            .lines
            .iter()
            .position(|l| l == "+BETA")
            .expect("+BETA row");
        editor.move_to(beta_row, 5);
        editor.insert_text("_2").expect("edit hunk line");

        let pending = source
            .pending_amend(&editor.baseline, &editor.text())
            .expect("pending amend");
        assert_eq!(pending.sha, head_before);
        assert_eq!(pending.subject, "Original subject v2");

        // File-only save keeps the commit message dirty without rewriting history yet.
        let file_only_status = editor
            .save(Some(SaveOptions {
                amend_commit: Some(false),
            }))
            .expect("file-only save");
        assert_eq!(file_only_status, "Saved 1 file");
        assert_eq!(git.head_sha().as_deref(), Some(head_before.as_str()));
        assert_eq!(
            fs::read_to_string(root.0.join("app.txt")).expect("disk after file-only"),
            "alpha\nBETA_2\ngamma\n"
        );
        assert!(
            editor.dirty(),
            "commit message edit remains unsaved after file-only save"
        );

        // Full save amends HEAD!
        let amend_status = editor.save(None).expect("amend save");
        assert_eq!(amend_status, "Saved 0 files; Amended the commit");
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
}

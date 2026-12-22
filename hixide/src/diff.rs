use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Meta,
    Hunk,
    Ctx,
    Add,
    Del,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub new_line: Option<usize>,
    pub old_line: Option<usize>,
}

impl DiffLine {
    pub const fn other() -> Self {
        Self {
            kind: DiffLineKind::Other,
            new_line: None,
            old_line: None,
        }
    }

    pub const fn meta() -> Self {
        Self {
            kind: DiffLineKind::Meta,
            new_line: None,
            old_line: None,
        }
    }

    pub const fn hunk() -> Self {
        Self {
            kind: DiffLineKind::Hunk,
            new_line: None,
            old_line: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub header_line: usize,
    pub end_line: usize,
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub old_object: Option<String>,
    pub new_object: Option<String>,
    pub header_line: usize,
    pub end_line: usize,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffModel {
    pub files: Vec<DiffFile>,
    pub lines: Vec<DiffLine>,
}

/// Which repository paths the repository explicitly marks with `test` or `-test`
/// in `.gitattributes`.
pub type DeclaredTests = Box<dyn Fn(&[String]) -> HashMap<String, bool> + Send + Sync>;

fn diff_git_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^diff --git (?:"?a/)?(.*?)"? (?:"?b/)(.*?)"?$"#).expect("diff --git regex")
    })
}

struct ParsedHunkHeader<'a> {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    context: &'a str,
}

fn take_ascii_usize(s: &str, default_on_overflow: usize) -> Option<(usize, &str)> {
    let bytes = s.as_bytes();
    let mut len = 0usize;
    let mut value: Option<usize> = Some(0);
    while len < bytes.len() && bytes[len].is_ascii_digit() {
        let digit = usize::from(bytes[len] - b'0');
        value = value.and_then(|v| v.checked_mul(10)?.checked_add(digit));
        len += 1;
    }
    if len == 0 {
        return None;
    }
    Some((value.unwrap_or(default_on_overflow), &s[len..]))
}

fn parse_hunk_header(line: &str) -> Option<ParsedHunkHeader<'_>> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_start, rest) = take_ascii_usize(rest, 0)?;
    let (old_count, rest) = if let Some(after_comma) = rest.strip_prefix(',') {
        take_ascii_usize(after_comma, 1)?
    } else {
        (1, rest)
    };
    let rest = rest.strip_prefix(" +")?;
    let (new_start, rest) = take_ascii_usize(rest, 0)?;
    let (new_count, rest) = if let Some(after_comma) = rest.strip_prefix(',') {
        take_ascii_usize(after_comma, 1)?
    } else {
        (1, rest)
    };
    let rest = rest.strip_prefix(" @@")?;
    Some(ParsedHunkHeader {
        old_start,
        old_count,
        new_start,
        new_count,
        context: rest.trim(),
    })
}

pub(crate) fn parse_index_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("index ")?;
    let bytes = rest.as_bytes();
    let mut dot = 0usize;
    while dot < bytes.len() && (bytes[dot].is_ascii_digit() || (b'a'..=b'f').contains(&bytes[dot]))
    {
        dot += 1;
    }
    if !(4..=64).contains(&dot) || bytes.get(dot..dot + 2) != Some(b"..") {
        return None;
    }
    let new_start = dot + 2;
    let mut end = new_start;
    while end < bytes.len() && (bytes[end].is_ascii_digit() || (b'a'..=b'f').contains(&bytes[end]))
    {
        end += 1;
    }
    if !(4..=64).contains(&(end - new_start)) {
        return None;
    }
    if end < rest.len() && !rest[end..].chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    Some((&rest[..dot], &rest[new_start..end]))
}

fn parse_unquoted_diff_git_paths(rest: &str) -> Option<(&str, &str)> {
    if rest.contains('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 5 && (bytes.len() - 5).is_multiple_of(2) {
        let k = (bytes.len() - 5) / 2;
        if bytes.starts_with(b"a/")
            && bytes[2 + k] == b' '
            && bytes[2 + k + 1..].starts_with(b"b/")
            && bytes[2..2 + k] == bytes[2 + k + 3..]
        {
            return Some((&rest[2..2 + k], &rest[2 + k + 3..]));
        }
    }
    let after_a = rest.strip_prefix("a/").unwrap_or(rest);
    let pos = after_a.find(" b/")?;
    let new_path = &after_a[pos + 3..];
    if new_path.contains(" b/") {
        return None;
    }
    Some((&after_a[..pos], new_path))
}

pub(crate) fn strip_first_char(s: &str) -> &str {
    let mut chars = s.chars();
    chars.next();
    chars.as_str()
}

pub(crate) fn side_start(start: usize, count: usize) -> usize {
    if count == 0 {
        start
    } else {
        start.saturating_sub(1)
    }
}

fn clean(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

struct ScannedLine<'a> {
    text: &'a str,
    number: usize,
    next_offset: Option<usize>,
}

fn line_at(text: &str, offset: usize, number: usize) -> ScannedLine<'_> {
    match text[offset..].find('\n') {
        Some(rel) => {
            let end = offset + rel;
            ScannedLine {
                text: clean(&text[offset..end]),
                number,
                next_offset: Some(end + 1),
            }
        }
        None => ScannedLine {
            text: clean(&text[offset..]),
            number,
            next_offset: None,
        },
    }
}

fn first_non_empty_line(text: &str) -> Option<ScannedLine<'_>> {
    let mut offset = 0usize;
    let mut number = 0usize;
    loop {
        let line = line_at(text, offset, number);
        if !line.text.trim().is_empty() {
            return Some(line);
        }
        offset = line.next_offset?;
        number += 1;
    }
}

pub fn detect_diff(text: &str) -> Option<DiffModel> {
    let first = first_non_empty_line(text)?;
    let git = first.text.starts_with("diff --git ");
    let second = first
        .next_offset
        .map(|off| line_at(text, off, first.number + 1));
    let third = second
        .as_ref()
        .and_then(|s| s.next_offset.map(|off| line_at(text, off, s.number + 1)));
    let plain = first.text.starts_with("--- ")
        && second
            .as_ref()
            .is_some_and(|s| s.text.starts_with("+++ "))
        && third
            .as_ref()
            .is_some_and(|t| parse_hunk_header(t.text).is_some());
    if !git && !plain {
        return None;
    }
    let model = parse_diff(text)?;
    let first_file = model.files.iter().find(|f| f.header_line == first.number)?;
    if git && first_file.end_line == first_file.header_line {
        return None;
    }
    Some(model)
}

pub fn parse_diff(text: &str) -> Option<DiffModel> {
    let mut iter = text.split('\n').peekable();
    let mut lines: Vec<DiffLine> = Vec::new();
    let mut files: Vec<DiffFile> = Vec::new();

    struct OpenFile {
        old_path: Option<String>,
        new_path: Option<String>,
        old_object: Option<String>,
        new_object: Option<String>,
        header_line: usize,
        hunks: Vec<DiffHunk>,
        end_line: usize,
        combined: bool,
    }

    let mut file: Option<OpenFile> = None;
    let close_file = |file: &mut Option<OpenFile>, files: &mut Vec<DiffFile>| {
        if let Some(f) = file.take()
            && !f.combined
            && (!f.hunks.is_empty() || f.old_path.is_some() || f.new_path.is_some())
        {
            files.push(DiffFile {
                old_path: f.old_path,
                new_path: f.new_path,
                old_object: f.old_object,
                new_object: f.new_object,
                header_line: f.header_line,
                end_line: f.end_line,
                hunks: f.hunks,
            });
        }
    };

    let mut i = 0usize;
    while let Some(raw_line) = iter.next() {
        let line = clean(raw_line);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            close_file(&mut file, &mut files);
            let mut open = OpenFile {
                old_path: None,
                new_path: None,
                old_object: None,
                new_object: None,
                header_line: i,
                hunks: Vec::new(),
                end_line: i,
                combined: false,
            };
            if let Some((old_p, new_p)) = parse_unquoted_diff_git_paths(rest) {
                open.old_path = Some(old_p.to_owned());
                open.new_path = Some(new_p.to_owned());
            } else if let Some((old_p, new_p)) = parse_diff_git_paths(rest) {
                open.old_path = Some(old_p);
                open.new_path = Some(new_p);
            } else if (rest.contains('"') || rest.contains(" b/"))
                && let Some(caps) = diff_git_re().captures(line)
            {
                open.old_path = Some(caps[1].to_owned());
                open.new_path = Some(caps[2].to_owned());
            }
            file = Some(open);
            lines.push(DiffLine::meta());
            i += 1;
            continue;
        }

        if line.starts_with("diff --cc ") || line.starts_with("diff --combined ") {
            close_file(&mut file, &mut files);
            file = Some(OpenFile {
                old_path: None,
                new_path: None,
                old_object: None,
                new_object: None,
                header_line: i,
                hunks: Vec::new(),
                end_line: i,
                combined: true,
            });
            lines.push(DiffLine::meta());
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("--- ") {
            if file.as_ref().is_some_and(|f| !f.hunks.is_empty()) {
                close_file(&mut file, &mut files);
            }
            let open = file.get_or_insert_with(|| OpenFile {
                old_path: None,
                new_path: None,
                old_object: None,
                new_object: None,
                header_line: i,
                hunks: Vec::new(),
                end_line: i,
                combined: false,
            });
            open.old_path = strip_side(rest);
            lines.push(DiffLine::meta());
            open.end_line = i;
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ")
            && let Some(open) = file.as_mut()
        {
            open.new_path = strip_side(rest);
            lines.push(DiffLine::meta());
            open.end_line = i;
            i += 1;
            continue;
        }

        if let Some(open) = file.as_mut()
            && is_file_meta(line)
        {
            if let Some((old_obj, new_obj)) = parse_index_line(line) {
                open.old_object = Some(old_obj.to_owned());
                open.new_object = Some(new_obj.to_owned());
            } else if let Some(from) = line
                .strip_prefix("rename from ")
                .or_else(|| line.strip_prefix("copy from "))
            {
                open.old_path = Some(decode_meta_path(from));
            } else if let Some(to) = line
                .strip_prefix("rename to ")
                .or_else(|| line.strip_prefix("copy to "))
            {
                open.new_path = Some(decode_meta_path(to));
            }
            lines.push(DiffLine::meta());
            open.end_line = i;
            i += 1;
            continue;
        }

        if let Some(open) = file.as_mut()
            && !open.combined
            && let Some(hunk) = parse_hunk_header(line)
        {
            let old_start = hunk.old_start;
            let old_count = hunk.old_count;
            let new_start = hunk.new_start;
            let new_count = hunk.new_count;
            let context = hunk.context.to_owned();

            lines.push(DiffLine::hunk());
            let header_line = i;
            i += 1;

            let mut old_left = old_count;
            let mut new_left = new_count;
            let mut old_line = old_start.saturating_sub(1);
            let mut new_line = new_start.saturating_sub(1);

            while (old_left > 0 || new_left > 0)
                && let Some(&raw_body) = iter.peek()
            {
                let body = clean(raw_body);
                let first = body.as_bytes().first().copied();
                if first == Some(b'\\') {
                    lines.push(DiffLine::meta());
                } else if first == Some(b'+') && new_left > 0 {
                    lines.push(DiffLine {
                        kind: DiffLineKind::Add,
                        new_line: Some(new_line),
                        old_line: None,
                    });
                    new_line += 1;
                    new_left -= 1;
                } else if first == Some(b'-') && old_left > 0 {
                    lines.push(DiffLine {
                        kind: DiffLineKind::Del,
                        new_line: None,
                        old_line: Some(old_line),
                    });
                    old_line += 1;
                    old_left -= 1;
                } else if (first == Some(b' ') || first.is_none()) && old_left > 0 && new_left > 0 {
                    lines.push(DiffLine {
                        kind: DiffLineKind::Ctx,
                        new_line: Some(new_line),
                        old_line: Some(old_line),
                    });
                    new_line += 1;
                    old_line += 1;
                    new_left -= 1;
                    old_left -= 1;
                } else {
                    break;
                }
                iter.next();
                i += 1;
            }
            if iter.peek().is_some_and(|raw_next| raw_next.starts_with('\\')) {
                iter.next();
                lines.push(DiffLine::meta());
                i += 1;
            }
            let end_line = i - 1;
            open.hunks.push(DiffHunk {
                header_line,
                end_line,
                old_start,
                old_count,
                new_start,
                new_count,
                context,
            });
            open.end_line = end_line;
            continue;
        }

        lines.push(DiffLine::other());
        i += 1;
    }
    close_file(&mut file, &mut files);

    if files.is_empty() {
        None
    } else {
        Some(DiffModel { files, lines })
    }
}

fn strip_side(path: &str) -> Option<String> {
    let trimmed = path.trim();
    let decoded = if trimmed.starts_with('"') {
        decode_c_style(trimmed)
    } else {
        trimmed.split('\t').next().unwrap_or("").trim().to_owned()
    };
    if decoded == "/dev/null" {
        return None;
    }
    if let Some(rest) = decoded
        .strip_prefix("a/")
        .or_else(|| decoded.strip_prefix("b/"))
    {
        return Some(rest.to_owned());
    }
    Some(decoded)
}

fn decode_meta_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') {
        decode_c_style(trimmed)
    } else {
        trimmed.to_owned()
    }
}

fn take_c_quoted_token(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let decoded = decode_c_style(&s[..=i]);
                return Some((decoded, &s[i + 1..]));
            }
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    None
}

fn parse_diff_git_paths(rest: &str) -> Option<(String, String)> {
    let trimmed = rest.trim();
    if !trimmed.contains('"') {
        return None;
    }
    let (old_raw, after_old) = if trimmed.starts_with('"') {
        take_c_quoted_token(trimmed)?
    } else {
        let sp = trimmed.find(' ')?;
        (trimmed[..sp].to_owned(), &trimmed[sp..])
    };
    let after_old = after_old.trim_start();
    let (new_raw, tail) = if after_old.starts_with('"') {
        take_c_quoted_token(after_old)?
    } else {
        (after_old.to_owned(), "")
    };
    if !tail.trim().is_empty() {
        return None;
    }
    let old_clean = old_raw.strip_prefix("a/").unwrap_or(&old_raw).to_owned();
    let new_clean = new_raw.strip_prefix("b/").unwrap_or(&new_raw).to_owned();
    Some((old_clean, new_clean))
}

pub fn decode_c_style(quoted: &str) -> String {
    let fallback = || {
        let s = quoted.strip_prefix('"').unwrap_or(quoted);
        s.strip_suffix('"').unwrap_or(s).to_owned()
    };
    let bytes = quoted.as_bytes();
    if bytes.first() != Some(&b'"') {
        return fallback();
    }
    let mut out: Vec<u8> = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return String::from_utf8_lossy(&out).into_owned();
        }
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let Some(&next) = bytes.get(i + 1) else {
            return fallback();
        };
        if (b'0'..=b'7').contains(&next) {
            let mut val: u16 = 0;
            let mut j = i + 1;
            while j < bytes.len() && j - (i + 1) < 3 && (b'0'..=b'7').contains(&bytes[j]) {
                val = val * 8 + u16::from(bytes[j] - b'0');
                j += 1;
            }
            out.push((val & 0xff) as u8);
            i = j;
            continue;
        }
        let simple = match next {
            b'a' => 7,
            b'b' => 8,
            b't' => 9,
            b'n' => 10,
            b'v' => 11,
            b'f' => 12,
            b'r' => 13,
            b'"' => 34,
            b'\\' => 92,
            _ => return fallback(),
        };
        out.push(simple);
        i += 2;
    }
    fallback()
}

fn is_file_meta(line: &str) -> bool {
    line.starts_with("index ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("similarity index ")
        || line.starts_with("dissimilarity index ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("copy from ")
        || line.starts_with("copy to ")
        || line.starts_with("Binary files ")
        || line.starts_with("GIT binary patch")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_and_plain_diffs() {
        let diff = "diff --git a/src/foo.rs b/src/foo.rs\nindex 1234567..89abcde 100644\n--- a/src/foo.rs\n+++ b/src/foo.rs\n@@ -1,2 +1,3 @@ fn main\n fn a() {}\n-fn old() {}\n+fn new1() {}\n+fn new2() {}\n";
        let model = detect_diff(diff).expect("detect diff");
        assert_eq!(model.files.len(), 1);
        assert_eq!(model.files[0].new_path.as_deref(), Some("src/foo.rs"));
        assert_eq!(model.files[0].old_object.as_deref(), Some("1234567"));
        assert_eq!(model.files[0].hunks[0].context, "fn main");
        assert_eq!(model.lines[5].kind, DiffLineKind::Ctx);
        assert_eq!(model.lines[6].kind, DiffLineKind::Del);
        assert_eq!(model.lines[7].kind, DiffLineKind::Add);
        assert_eq!(model.lines[8].new_line, Some(2));
    }

    #[test]
    fn decodes_octal_c_style_quoted_paths() {
        // UTF-8 for "café.rs": é = 0xc3 0xa9 = \303\251
        assert_eq!(decode_c_style(r#""a/caf\303\251.rs""#), "a/café.rs");
        assert_eq!(decode_c_style(r#""unterminated"#), "unterminated");

        let rename_only = "diff --git \"a/caf\\303\\251.rs\" \"b/na\\303\\257ve.rs\"\nsimilarity index 100%\nrename from \"caf\\303\\251.rs\"\nrename to \"na\\303\\257ve.rs\"\n";
        let model = detect_diff(rename_only).expect("detect c-quoted rename diff");
        assert_eq!(model.files.len(), 1);
        assert_eq!(model.files[0].old_path.as_deref(), Some("café.rs"));
        assert_eq!(model.files[0].new_path.as_deref(), Some("naïve.rs"));
    }

    #[test]
    fn parses_symmetric_asymmetric_single_line_zero_count_and_rejects_malformed_headers() {
        let diff = concat!(
            "diff --git a/pkg/alpha.rs b/pkg/beta.rs\n",
            "similarity index 88%\n",
            "rename from pkg/alpha.rs\n",
            "rename to pkg/beta.rs\n",
            "index 0123abcd..fedc9876\n",
            "--- a/pkg/alpha.rs\n",
            "+++ b/pkg/beta.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "\\ No newline at end of file\n",
            "diff --git a/pkg/added.rs b/pkg/added.rs\n",
            "new file mode 100644\n",
            "index 0000000000000000000000000000000000000000..1111111111111111111111111111111111111111 100644\n",
            "--- /dev/null\n",
            "+++ b/pkg/added.rs\n",
            "@@ -0,0 +1,5 @@fn init\n",
            "+l1\n",
            "+l2\n",
            "+l3\n",
            "+l4\n",
            "+l5\n",
            "diff --git \"a/dir with spaces/f.rs\" \"b/dir with spaces/f.rs\"\n",
            "old mode 100644\n",
            "new mode 100755\n",
        );
        let model = detect_diff(diff).expect("valid multi-file diff");
        assert_eq!(model.files.len(), 3);

        assert_eq!(model.files[0].old_path.as_deref(), Some("pkg/alpha.rs"));
        assert_eq!(model.files[0].new_path.as_deref(), Some("pkg/beta.rs"));
        assert_eq!(model.files[0].old_object.as_deref(), Some("0123abcd"));
        assert_eq!(model.files[0].new_object.as_deref(), Some("fedc9876"));
        assert_eq!(model.files[0].hunks.len(), 1);
        assert_eq!(
            (
                model.files[0].hunks[0].old_start,
                model.files[0].hunks[0].old_count,
                model.files[0].hunks[0].new_start,
                model.files[0].hunks[0].new_count,
                model.files[0].hunks[0].context.as_str(),
            ),
            (1, 1, 1, 1, "")
        );
        assert_eq!(model.lines[10].kind, DiffLineKind::Meta);

        assert_eq!(model.files[1].old_path, None);
        assert_eq!(model.files[1].new_path.as_deref(), Some("pkg/added.rs"));
        assert_eq!(
            model.files[1].old_object.as_deref(),
            Some("0000000000000000000000000000000000000000")
        );
        assert_eq!(
            (
                model.files[1].hunks[0].old_start,
                model.files[1].hunks[0].old_count,
                model.files[1].hunks[0].new_start,
                model.files[1].hunks[0].new_count,
                model.files[1].hunks[0].context.as_str(),
            ),
            (0, 0, 1, 5, "fn init")
        );

        assert_eq!(
            model.files[2].old_path.as_deref(),
            Some("dir with spaces/f.rs")
        );
        assert_eq!(
            model.files[2].new_path.as_deref(),
            Some("dir with spaces/f.rs")
        );

        // Malformed `diff --git`, `index`, and `@@` headers do not produce files,
        // object identifiers, or hunks.
        assert_eq!(parse_diff("diff --git missing_b_side\n"), None);
        assert_eq!(
            detect_diff("--- a/f.rs\n+++ b/f.rs\n@@ -1, +1 @@\n-a\n+b\n"),
            None
        );

        let malformed_meta_and_hunks = concat!(
            "diff --git a/src/ok.rs b/src/ok.rs\n",
            "index 123..4567 100644\n",
            "index 1234..5678trailing\n",
            "index 1234ABCD..5678abcd 100644\n",
            "--- a/src/ok.rs\n",
            "+++ b/src/ok.rs\n",
            "@@ -1, +1,2 @@\n",
            "@@ - +1 @@\n",
            "@@ -1,2 +1,2 @\n",
            "@@ -1,1 +1,1 @@ valid\n",
            "-before\n",
            "+after\n",
        );
        let parsed = parse_diff(malformed_meta_and_hunks).expect("file with one valid hunk");
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].old_object, None);
        assert_eq!(parsed.files[0].new_object, None);
        assert_eq!(parsed.files[0].hunks.len(), 1);
        assert_eq!(parsed.files[0].hunks[0].context, "valid");
        assert_eq!(parsed.lines[6].kind, DiffLineKind::Other);
        assert_eq!(parsed.lines[7].kind, DiffLineKind::Other);
        assert_eq!(parsed.lines[8].kind, DiffLineKind::Other);
        assert_eq!(parsed.lines[9].kind, DiffLineKind::Hunk);
    }
}

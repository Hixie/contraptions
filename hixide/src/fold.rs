use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::ansi::cp_len;
use crate::diff::{DiffFile, DiffLineKind, DiffModel, parse_diff};
use crate::languages::lookup_language_for_file;
use crate::model::{Line, Span, TokenClass};

pub use crate::diff::DeclaredTests;

/// One file touched by a diff, with its line range and classification flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFileRange {
    pub index: usize,
    pub header_line: usize,
    pub end_line: usize,
    pub path: String,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub binary: bool,
    pub is_test: bool,
    pub is_markdown: bool,
    pub adds: usize,
    pub dels: usize,
}

/// Lookup function returning `.gitattributes` `test` or `-test` markings for repository paths.
pub type DeclaredTestsLookup<'a> = dyn Fn(&[String]) -> HashMap<String, bool> + 'a;

/// Inspect `text` as a diff and build the per-file ranges and collapsed summary lines.
pub fn diff_files(
    text: &str,
    declared_tests: Option<&DeclaredTestsLookup<'_>>,
) -> Vec<DiffFileRange> {
    let Some(model) = parse_diff(text) else {
        return Vec::new();
    };
    diff_files_with_model(text, &model, declared_tests)
}

/// Build per-file ranges and collapsed summary lines from an already parsed [`DiffModel`].
pub fn diff_files_with_model(
    text: &str,
    model: &DiffModel,
    declared_tests: Option<&DeclaredTestsLookup<'_>>,
) -> Vec<DiffFileRange> {
    if model.files.is_empty() {
        return Vec::new();
    }
    let path_of = |old_path: Option<&str>, new_path: Option<&str>| -> String {
        new_path
            .or(old_path)
            .unwrap_or("(unknown file)")
            .to_owned()
    };
    let all_paths: Vec<String> = model
        .files
        .iter()
        .map(|f| path_of(f.old_path.as_deref(), f.new_path.as_deref()))
        .collect();
    let declared = declared_tests.map(|fn_decl| fn_decl(&all_paths));
    let mut cur_line = 0usize;
    let mut iter = text.split('\n');

    model
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let mut adds = 0usize;
            let mut dels = 0usize;
            for h in &file.hunks {
                let start = h.header_line.saturating_add(1);
                let end = h.end_line.min(model.lines.len().saturating_sub(1));
                if start <= end && start < model.lines.len() {
                    for dl in &model.lines[start..=end] {
                        match dl.kind {
                            DiffLineKind::Add => adds += 1,
                            DiffLineKind::Del => dels += 1,
                            _ => {}
                        }
                    }
                }
            }
            let binary = file_has_binary_marker(&mut cur_line, &mut iter, file);
            let path = all_paths[index].clone();
            let is_test = declared
                .as_ref()
                .and_then(|m| m.get(&path).copied())
                .unwrap_or_else(|| is_test_path(&path));
            let is_markdown = is_markdown_path(&path);
            DiffFileRange {
                index,
                header_line: file.header_line,
                end_line: file.end_line,
                path,
                old_path: file.old_path.clone(),
                new_path: file.new_path.clone(),
                binary,
                is_test,
                is_markdown,
                adds,
                dels,
            }
        })
        .collect()
}

/// Rebuild `file`'s collapsed summary line using replacement line counts.
pub fn diff_file_summary(file: &DiffFileRange, adds: usize, dels: usize) -> Line {
    summary_line(
        file.old_path.as_deref(),
        file.new_path.as_deref(),
        adds,
        dels,
        file.binary,
    )
}

fn is_binary_marker_line(line: &str) -> bool {
    line.starts_with("Binary files") || line.starts_with("GIT binary")
}

fn file_has_binary_marker(
    cur_line: &mut usize,
    iter: &mut std::str::Split<'_, char>,
    file: &DiffFile,
) -> bool {
    let mut check_range = |from: usize, to: usize| -> bool {
        if from > to {
            return false;
        }
        while *cur_line < from {
            if iter.next().is_none() {
                return false;
            }
            *cur_line += 1;
        }
        while *cur_line <= to {
            let Some(line) = iter.next() else {
                return false;
            };
            *cur_line += 1;
            if is_binary_marker_line(line) {
                return true;
            }
        }
        false
    };

    if file.hunks.is_empty() {
        return check_range(file.header_line, file.end_line);
    }
    let first_hunk = &file.hunks[0];
    if file.header_line < first_hunk.header_line
        && check_range(file.header_line, first_hunk.header_line - 1)
    {
        return true;
    }
    for pair in file.hunks.windows(2) {
        let gap_start = pair[0].end_line.saturating_add(1);
        if gap_start < pair[1].header_line && check_range(gap_start, pair[1].header_line - 1) {
            return true;
        }
    }
    let after_last = file
        .hunks
        .last()
        .expect("non-empty hunks")
        .end_line
        .saturating_add(1);
    after_last <= file.end_line && check_range(after_last, file.end_line)
}

fn summary_line(
    old_path: Option<&str>,
    new_path: Option<&str>,
    adds: usize,
    dels: usize,
    binary: bool,
) -> Line {
    let mut spans = Vec::new();
    let mut text = String::new();
    let mut col = 0usize;
    let mut add = |s: &str, cls: TokenClass| {
        spans.push(Span::simple(col, s, cls));
        col += cp_len(s);
        text.push_str(s);
    };

    add("▸ ", TokenClass::Punctuation);
    if let (Some(old_p), Some(new_p)) = (old_path, new_path)
        && old_p != new_p
    {
        add(old_p, TokenClass::SectionHeader);
        add(" → ", TokenClass::DiffMeta);
        add(new_p, TokenClass::SectionHeader);
    } else {
        add(
            new_path.or(old_path).unwrap_or("(unknown file)"),
            TokenClass::SectionHeader,
        );
    }

    if binary {
        add("  (binary)", TokenClass::DiffMeta);
    } else if new_path.is_none() {
        add("  ", TokenClass::Whitespace);
        add(&format!("−{dels} (deleted)"), TokenClass::DiffDel);
    } else if old_path.is_none() {
        add("  ", TokenClass::Whitespace);
        add(&format!("+{adds} (new)"), TokenClass::DiffAdd);
    } else {
        add("  ", TokenClass::Whitespace);
        add(&format!("+{adds}"), TokenClass::DiffAdd);
        add(" ", TokenClass::Whitespace);
        add(&format!("−{dels}"), TokenClass::DiffDel);
    }
    Line::with_spans(text, spans)
}

/// Bidirectional mapping between full document lines and folded display lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldPlan {
    doc_line_count: usize,
    display_line_count: usize,
    summaries: HashMap<usize, Line>,
    doc_to_display_map: Option<Vec<usize>>,
    display_to_doc_map: Option<Vec<usize>>,
}

impl FoldPlan {
    pub fn len(&self) -> usize {
        self.display_line_count
    }

    pub fn is_empty(&self) -> bool {
        self.display_line_count == 0
    }

    pub fn doc_to_display(&self, doc_line: usize) -> usize {
        match &self.doc_to_display_map {
            Some(map) => {
                if map.is_empty() {
                    0
                } else {
                    map[doc_line.min(map.len() - 1)]
                }
            }
            None => doc_line.min(self.display_line_count.saturating_sub(1)),
        }
    }

    pub fn display_to_doc(&self, display_row: usize) -> usize {
        match &self.display_to_doc_map {
            Some(map) => {
                if map.is_empty() {
                    0
                } else {
                    map[display_row.min(map.len() - 1)]
                }
            }
            None => display_row.min(self.display_line_count.saturating_sub(1)),
        }
    }

    pub fn line<'a>(&'a self, doc_lines: &'a [Line], display_row: usize) -> Option<&'a Line> {
        if display_row >= self.display_line_count {
            return None;
        }
        let doc_idx = self.display_to_doc(display_row);
        self.summaries
            .get(&doc_idx)
            .or_else(|| doc_lines.get(doc_idx))
    }

    /// Return a fold plan omitting display rows `from..to` without cloning the underlying document.
    pub fn without_display_range(&self, from: usize, to: usize) -> Self {
        let f = from.min(self.display_line_count);
        let t = to.min(self.display_line_count).max(f);
        if f == t {
            return self.clone();
        }
        let dropped = t - f;
        let new_display_len = self.display_line_count - dropped;
        let mut display_to_doc_map = Vec::with_capacity(new_display_len);
        for row in 0..f {
            display_to_doc_map.push(self.display_to_doc(row));
        }
        for row in t..self.display_line_count {
            display_to_doc_map.push(self.display_to_doc(row));
        }
        let mut doc_to_display_map = Vec::with_capacity(self.doc_line_count);
        for doc_line in 0..self.doc_line_count {
            let old_disp = self.doc_to_display(doc_line);
            let new_disp = if old_disp >= t {
                old_disp - dropped
            } else if old_disp >= f {
                f.min(new_display_len.saturating_sub(1))
            } else {
                old_disp
            };
            doc_to_display_map.push(new_disp);
        }
        Self {
            doc_line_count: self.doc_line_count,
            display_line_count: new_display_len,
            summaries: self.summaries.clone(),
            doc_to_display_map: Some(doc_to_display_map),
            display_to_doc_map: Some(display_to_doc_map),
        }
    }
}

/// Identity fold plan with nothing collapsed.
pub fn identity_fold(doc_lines: &[Line]) -> FoldPlan {
    let count = doc_lines.len();
    FoldPlan {
        doc_line_count: count,
        display_line_count: count,
        summaries: HashMap::new(),
        doc_to_display_map: None,
        display_to_doc_map: None,
    }
}

/// Build a fold plan replacing each file in `collapsed` with its single summary line.
pub fn build_fold_plan(
    doc_lines: &[Line],
    files: &[DiffFileRange],
    collapsed: &HashSet<usize>,
) -> FoldPlan {
    if collapsed.is_empty() {
        return identity_fold(doc_lines);
    }
    let hidden: Vec<&DiffFileRange> = files
        .iter()
        .filter(|f| collapsed.contains(&f.index))
        .collect();
    if hidden.is_empty() {
        return identity_fold(doc_lines);
    }

    let doc_line_count = doc_lines.len();
    let mut summaries = HashMap::with_capacity(hidden.len());
    let mut skip = vec![false; doc_line_count];
    let mut skipped_count = 0usize;
    for f in hidden {
        if f.header_line < doc_line_count {
            summaries.insert(f.header_line, diff_file_summary(f, f.adds, f.dels));
        }
        let end = f.end_line.min(doc_line_count.saturating_sub(1));
        if f.header_line < end {
            for item in &mut skip[f.header_line + 1..=end] {
                if !*item {
                    *item = true;
                    skipped_count += 1;
                }
            }
        }
    }

    let display_capacity = doc_line_count.saturating_sub(skipped_count);
    let mut doc_to_display_map = vec![0usize; doc_line_count];
    let mut display_to_doc_map = Vec::with_capacity(display_capacity);
    let mut last_display = 0usize;

    for (i, &is_skipped) in skip.iter().enumerate() {
        if is_skipped {
            doc_to_display_map[i] = last_display;
            continue;
        }
        let row = display_to_doc_map.len();
        display_to_doc_map.push(i);
        doc_to_display_map[i] = row;
        last_display = row;
    }

    let display_line_count = display_to_doc_map.len();
    FoldPlan {
        doc_line_count,
        display_line_count,
        summaries,
        doc_to_display_map: Some(doc_to_display_map),
        display_to_doc_map: Some(display_to_doc_map),
    }
}

/// Whether `path` selects the Markdown language.
pub fn is_markdown_path(path: &str) -> bool {
    lookup_language_for_file(Some(path)).id() == "markdown"
}

const TEST_SEGMENTS: &[&str] = &[
    "test",
    "tests",
    "t",
    "xt",
    "__tests__",
    "testdata",
    "fixtures",
    "fixture",
    "mocks",
    "__mocks__",
    "__snapshots__",
    "baselines",
    "integration",
    "e2e",
];

fn seg_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.]tests\z").expect("seg suffix regex"))
}

fn seg_helper_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\Atest[-_]?(?:support|utils?|helpers?)\z").expect("seg helper regex")
    })
}

fn seg_camel_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:[a-z\d]Tests?|[A-Z]Tests)\z").expect("seg camel regex"))
}

fn base_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\.(?:test|spec|stories)|[-_]test|[-_]fixtures?)(?:\.d)?\.[^.]+\z")
            .expect("base marker regex")
    })
}

fn camel_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:[A-Z][a-z\d]+(?:Tests?|Fixtures?)|[A-Z](?:Tests|Fixtures))(?:\.d)?\.[^.]+\z",
        )
        .expect("camel file regex")
    })
}

fn base_helper_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\Atest[-_]?(?:support|utils?|helpers?)\.").expect("base helper regex")
    })
}

fn is_test_segment(segment: &str) -> bool {
    let s = segment.to_ascii_lowercase();
    TEST_SEGMENTS.contains(&s.as_str())
        || seg_suffix_re().is_match(&s)
        || seg_helper_re().is_match(&s)
        || seg_camel_re().is_match(segment)
}

/// Whether `path` conventionally names a test or test-support file.
pub fn is_test_path(path: &str) -> bool {
    let mut segs: Vec<&str> = path.split(['/', '\\']).collect();
    let name = segs.pop().unwrap_or("");
    let base = name.to_ascii_lowercase();
    if segs.into_iter().any(is_test_segment) {
        return true;
    }
    base_marker_re().is_match(&base)
        || camel_file_re().is_match(name)
        || base == "tests.rs"
        || base.ends_with("_tests.rs")
        || (base.starts_with("test_") && base.ends_with(".py"))
        || base.ends_with("_spec.rb")
        || base_helper_re().is_match(&base)
        || base == "conftest.py"
        || base.ends_with(".golden")
        || base.ends_with(".t")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_FILES: &str = "\
diff --git a/src/app.ts b/src/app.ts
index 1111111..2222222 100644
--- a/src/app.ts
+++ b/src/app.ts
@@ -1,2 +1,2 @@
 keep
-old
+new
diff --git a/src/app.test.ts b/src/app.test.ts
index 3333333..4444444 100644
--- a/src/app.test.ts
+++ b/src/app.test.ts
@@ -1 +1,2 @@
 x
+added
";

    #[test]
    fn diff_files_ranges_counts_categories_and_summaries() {
        let files = diff_files(TWO_FILES, None);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/app.ts");
        assert_eq!((files[0].header_line, files[0].end_line), (0, 7));
        assert!(!files[0].is_test && !files[0].is_markdown);
        assert_eq!(files[0], files[0].clone());
        assert_ne!(files[0], files[1]);
        assert_eq!(
            diff_file_summary(&files[0], files[0].adds, files[0].dels).text,
            "▸ src/app.ts  +1 −1"
        );
        assert_eq!(files[1].path, "src/app.test.ts");
        assert!(files[1].is_test && !files[1].is_markdown);
        assert_eq!(
            diff_file_summary(&files[1], files[1].adds, files[1].dels).text,
            "▸ src/app.test.ts  +1 −0"
        );
        assert_eq!(
            diff_file_summary(&files[0], 5, 3).text,
            "▸ src/app.ts  +5 −3"
        );

        let override_files = diff_files(
            TWO_FILES,
            Some(&|paths: &[String]| {
                paths
                    .iter()
                    .map(|p| (p.clone(), p == "src/app.ts"))
                    .collect()
            }),
        );
        assert!(override_files[0].is_test);
        assert!(!override_files[1].is_test);
    }

    #[test]
    fn diff_files_new_deleted_renamed_binary_and_non_diff() {
        let created = diff_files(
            "diff --git a/new.ts b/new.ts\nnew file mode 100644\n--- /dev/null\n+++ b/new.ts\n@@ -0,0 +1,2 @@\n+a\n+b\n",
            None,
        );
        assert_eq!(
            diff_file_summary(&created[0], created[0].adds, created[0].dels).text,
            "▸ new.ts  +2 (new)"
        );

        let deleted = diff_files(
            "diff --git a/gone.ts b/gone.ts\ndeleted file mode 100644\n--- a/gone.ts\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n",
            None,
        );
        assert_eq!(
            diff_file_summary(&deleted[0], deleted[0].adds, deleted[0].dels).text,
            "▸ gone.ts  −2 (deleted)"
        );

        let renamed = diff_files(
            "diff --git a/old.ts b/new.ts\nrename from old.ts\nrename to new.ts\n--- a/old.ts\n+++ b/new.ts\n@@ -1 +1 @@\n-x\n+y\n",
            None,
        );
        assert_eq!(
            diff_file_summary(&renamed[0], renamed[0].adds, renamed[0].dels).text,
            "▸ old.ts → new.ts  +1 −1"
        );

        let binary = diff_files(
            "diff --git a/img.png b/img.png\nindex 1111111..2222222 100644\nBinary files a/img.png and b/img.png differ\n",
            None,
        );
        assert_eq!(
            diff_file_summary(&binary[0], binary[0].adds, binary[0].dels).text,
            "▸ img.png  (binary)"
        );

        assert!(diff_files("just some text\nnot a diff\n", None).is_empty());
    }

    #[test]
    fn fold_plan_maps_between_doc_and_display() {
        let model = parse_diff(TWO_FILES).expect("parse TWO_FILES");
        let files = diff_files_with_model(TWO_FILES, &model, None);
        assert_eq!(files, diff_files(TWO_FILES, None));
        let doc_lines: Vec<Line> = TWO_FILES.split('\n').map(Line::plain).collect();

        let empty_id = identity_fold(&[]);
        assert!(empty_id.is_empty());
        assert_eq!(empty_id.len(), 0);
        assert_eq!(empty_id.doc_to_display(3), 0);
        assert_eq!(empty_id.display_to_doc(3), 0);
        assert_eq!(empty_id.line(&[], 0), None);

        let id = identity_fold(&doc_lines);
        assert!(!id.is_empty());
        assert_eq!(id.len(), doc_lines.len());
        assert_eq!(id.doc_to_display(2), 2);
        assert_eq!(id.display_to_doc(1), 1);
        // Uncollapsed lines borrow directly from `doc_lines` without cloning.
        assert!(std::ptr::eq(
            id.line(&doc_lines, 2).expect("line 2"),
            &doc_lines[2]
        ));
        assert_eq!(id.line(&doc_lines, doc_lines.len()), None);

        let collapsed = HashSet::from([0usize]);
        let plan = build_fold_plan(&doc_lines, &files, &collapsed);
        assert_eq!(
            plan.line(&doc_lines, 0).expect("summary row").text,
            diff_file_summary(&files[0], files[0].adds, files[0].dels).text
        );
        assert_eq!(
            plan.line(&doc_lines, 1).expect("second file header").text,
            "diff --git a/src/app.test.ts b/src/app.test.ts"
        );
        assert!(std::ptr::eq(
            plan.line(&doc_lines, 1).expect("borrowed uncollapsed line"),
            &doc_lines[8]
        ));
        assert_eq!(plan.len(), doc_lines.len() - 7);
        assert_eq!(plan.line(&doc_lines, plan.len()), None);
        assert_eq!(plan.doc_to_display(0), 0);
        assert_eq!(plan.doc_to_display(5), 0);
        assert_eq!(plan.doc_to_display(8), 1);
        assert_eq!(plan.display_to_doc(0), 0);
        assert_eq!(plan.display_to_doc(1), 8);

        // Collapsing an unknown file index yields an identity fold plan.
        let untouched = build_fold_plan(&doc_lines, &files, &HashSet::from([99usize]));
        assert_eq!(untouched, id);
        assert_eq!(untouched.len(), doc_lines.len());
    }

    #[test]
    fn markdown_and_test_path_classification() {
        for md in [
            "README.md",
            "docs/guide.MARKDOWN",
            "notes.mdown",
            "notes.mkd",
            "components/example.MDX",
            "win\\docs\\ReadMe.Md",
            "trailing/README.md/",
        ] {
            assert!(is_markdown_path(md), "expected markdown: {md}");
            assert_eq!(
                is_markdown_path(md),
                lookup_language_for_file(Some(md)).id() == "markdown",
                "registry parity for {md}"
            );
        }
        for non_md in [
            "src/app.ts",
            "src/lib.RS",
            "config/app.YAML",
            "Cargo.lock",
            "notes.md.ts",
            "docs/markdown",
            "notes.mkdn",
            "docs/notes.org",
            "templates/guide.md.j2",
            "archive/file.unknownlongextension",
        ] {
            assert!(!is_markdown_path(non_md), "expected non-markdown: {non_md}");
            assert_eq!(
                is_markdown_path(non_md),
                lookup_language_for_file(Some(non_md)).id() == "markdown",
                "registry parity for {non_md}"
            );
        }

        for p in [
            "src/app.test.ts",
            "pkg/foo.spec.js",
            "pkg/foo_test.go",
            "a/b/test-helpers.ts",
            "a/b/test_utils.py",
            "test/view-fold.test.ts",
            "packages/x/tests/helper.ts",
            "app/__tests__/x.ts",
            "fixtures/data.json",
            "testdata/sample.bin",
            "components/Button.stories.tsx",
            "conftest.py",
            "goldens/output.golden",
            "packages/x/integration/helper.ts",
            "packages/x/integration/pattern/board.tsx",
            "packages/x/e2e/login.ts",
            "src/__snapshots__/app.test.ts.snap",
            "packages/x/baselines/main.tsx/contract.json",
            "packages/x/browser-tests/repro.tsx",
            "base/test-support/src/mod.ts",
            "src/test-utils/mock-document.ts",
            "src/test_helpers.rb",
            "patterns/dev/render-test/render-test.tsx",
            "types/api.test.d.ts",
            "spec/models/user_spec.rb",
            "packages/x/tile-layout-fixtures.ts",
            "packages/x/login-fixture.ts",
            "pkg/test_parse.py",
            "goldens/OUTPUT.GOLDEN",
            "packages\\x\\integration\\helper.ts",
            "app/src/androidTest/java/com/example/Rules.kt",
            "apple/AppTests/Support.swift",
            "apple/AppUITests/Launch.swift",
            "src/main/kotlin/ParserTest.kt",
            "Sources/ParserTests.swift",
            "Probe/RouteFixtures.swift",
            "Probe/RouteFixture.swift",
            "Sources/JSONTests.swift",
            "Sources/HTTPTests/Client.swift",
            "types/ParserTests.d.ts",
            "t/basic.t",
            "dist/xt/author/pod.t",
            "t/lib/Helper.pm",
            "lib/strict.t",
        ] {
            assert!(is_test_path(p), "expected test path: {p}");
        }

        for p in [
            "src/app.ts",
            "lib/latest.ts",
            "docs/README.md",
            "attestation.ts",
            "tasks/test-records-gather.ts",
            "runtime/cli/lib/test-runner.ts",
            ".github/workflows/test-selection.yml",
            "docs/specs/test-records.md",
            "docs/specs/SES_SANDBOXING_SPEC.md",
            "scripts/cell-spec.ts",
            "tasks/aliases/Browser.test.ts.jsonl",
            "runtime/toolshed/routes/integrations/oauth.ts",
            "src/latest/app.ts",
            "src/mock-doc.ts",
            "pkg/test_parse.ts",
            "tasks/aliases/x-test.ts.jsonl",
            "bin/test",
            "Sources/Contest/Latest.swift",
            "Sources/TestRunner.swift",
            "Sources/Attest/Tests.swift",
            "Sources/RouteTests.swift.json",
            "cmake/CTest.cmake",
            "src/experiments/ABTest.kt",
            "scripts/runTests.ts",
            "lib/isTest.ts",
            "lib/Geometry.pm",
            "script/tidy.pl",
            "src/fmt.txt",
        ] {
            assert!(!is_test_path(p), "expected non-test path: {p}");
        }
    }
}

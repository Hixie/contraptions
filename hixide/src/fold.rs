use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::ansi::cp_len;
use crate::diff::{DiffLineKind, parse_diff};
use crate::languages::{basename_of, lookup_language_by_name, lookup_language_for_file};
use crate::model::{Line, Span, TokenClass};

pub use crate::diff::DeclaredTests;

/// One file touched by a diff, with its line range and collapsed one-line summary.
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
    pub summary: Line,
}

/// Inspect `text` as a diff and build the per-file ranges and collapsed summary lines.
pub fn diff_files(
    text: &str,
    declared_tests: Option<&dyn Fn(&[String]) -> HashMap<String, bool>>,
) -> Vec<DiffFileRange> {
    let Some(model) = parse_diff(text) else {
        return Vec::new();
    };
    let raw: Vec<&str> = text.split('\n').collect();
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

    model
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let mut adds = 0usize;
            let mut dels = 0usize;
            for i in file.header_line..=file.end_line {
                if let Some(dl) = model.lines.get(i) {
                    match dl.kind {
                        DiffLineKind::Add => adds += 1,
                        DiffLineKind::Del => dels += 1,
                        _ => {}
                    }
                }
            }
            let binary = any_binary(&raw, file.header_line, file.end_line);
            let path = all_paths[index].clone();
            let is_test = declared
                .as_ref()
                .and_then(|m| m.get(&path).copied())
                .unwrap_or_else(|| is_test_path(&path));
            let is_markdown = is_markdown_path(&path);
            let summary = summary_line(
                file.old_path.as_deref(),
                file.new_path.as_deref(),
                adds,
                dels,
                binary,
            );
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
                summary,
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

fn any_binary(raw: &[&str], from: usize, to: usize) -> bool {
    let end = to.min(raw.len().saturating_sub(1));
    if from >= raw.len() || from > end {
        return false;
    }
    raw[from..=end]
        .iter()
        .any(|line| line.starts_with("Binary files") || line.starts_with("GIT binary"))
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
    pub display_lines: Vec<Line>,
    doc_to_display_map: Option<Vec<usize>>,
    display_to_doc_map: Option<Vec<usize>>,
}

impl FoldPlan {
    pub fn doc_to_display(&self, doc_line: usize) -> usize {
        match &self.doc_to_display_map {
            Some(map) => {
                if map.is_empty() {
                    0
                } else {
                    map[doc_line.min(map.len() - 1)]
                }
            }
            None => doc_line.min(self.display_lines.len().saturating_sub(1)),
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
            None => display_row.min(self.display_lines.len().saturating_sub(1)),
        }
    }
}

/// Identity fold plan with nothing collapsed.
pub fn identity_fold(doc_lines: &[Line]) -> FoldPlan {
    FoldPlan {
        display_lines: doc_lines.to_vec(),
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
    let hidden: Vec<&DiffFileRange> = files
        .iter()
        .filter(|f| collapsed.contains(&f.index))
        .collect();
    if hidden.is_empty() {
        return identity_fold(doc_lines);
    }

    let mut summary_at: HashMap<usize, &Line> = HashMap::with_capacity(hidden.len());
    let mut skip = vec![false; doc_lines.len()];
    for f in hidden {
        summary_at.insert(f.header_line, &f.summary);
        let end = f.end_line.min(doc_lines.len().saturating_sub(1));
        if f.header_line < end {
            for item in &mut skip[f.header_line + 1..=end] {
                *item = true;
            }
        }
    }

    let mut display_lines = Vec::with_capacity(doc_lines.len());
    let mut doc_to_display_map = vec![0usize; doc_lines.len()];
    let mut display_to_doc_map = Vec::with_capacity(doc_lines.len());
    let mut last_display = 0usize;

    for (i, doc_line) in doc_lines.iter().enumerate() {
        if skip[i] {
            doc_to_display_map[i] = last_display;
            continue;
        }
        let row = display_lines.len();
        let chosen = summary_at.get(&i).copied().unwrap_or(doc_line);
        display_lines.push(chosen.clone());
        display_to_doc_map.push(i);
        doc_to_display_map[i] = row;
        last_display = row;
    }

    FoldPlan {
        display_lines,
        doc_to_display_map: Some(doc_to_display_map),
        display_to_doc_map: Some(display_to_doc_map),
    }
}

/// Whether `path` selects the Markdown language.
pub fn is_markdown_path(path: &str) -> bool {
    if lookup_language_by_name("markdown").is_some() {
        return lookup_language_for_file(Some(path)).id() == "markdown";
    }
    let lower = basename_of(path).to_ascii_lowercase();
    [".md", ".markdown", ".mdown", ".mkd", ".mdx"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

const TEST_SEGMENTS: &[&str] = &[
    "test",
    "tests",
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
        || (base.starts_with("test_") && base.ends_with(".py"))
        || base.ends_with("_spec.rb")
        || base_helper_re().is_match(&base)
        || base == "conftest.py"
        || base.ends_with(".golden")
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
        assert_eq!(files[0].summary.text, "▸ src/app.ts  +1 −1");
        assert_eq!(files[1].path, "src/app.test.ts");
        assert!(files[1].is_test && !files[1].is_markdown);
        assert_eq!(files[1].summary.text, "▸ src/app.test.ts  +1 −0");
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
        assert_eq!(created[0].summary.text, "▸ new.ts  +2 (new)");

        let deleted = diff_files(
            "diff --git a/gone.ts b/gone.ts\ndeleted file mode 100644\n--- a/gone.ts\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n",
            None,
        );
        assert_eq!(deleted[0].summary.text, "▸ gone.ts  −2 (deleted)");

        let renamed = diff_files(
            "diff --git a/old.ts b/new.ts\nrename from old.ts\nrename to new.ts\n--- a/old.ts\n+++ b/new.ts\n@@ -1 +1 @@\n-x\n+y\n",
            None,
        );
        assert_eq!(renamed[0].summary.text, "▸ old.ts → new.ts  +1 −1");

        let binary = diff_files(
            "diff --git a/img.png b/img.png\nindex 1111111..2222222 100644\nBinary files a/img.png and b/img.png differ\n",
            None,
        );
        assert_eq!(binary[0].summary.text, "▸ img.png  (binary)");

        assert!(diff_files("just some text\nnot a diff\n", None).is_empty());
    }

    #[test]
    fn fold_plan_maps_between_doc_and_display() {
        let files = diff_files(TWO_FILES, None);
        let doc_lines: Vec<Line> = TWO_FILES.split('\n').map(Line::plain).collect();

        let id = identity_fold(&doc_lines);
        assert_eq!(id.display_lines.len(), doc_lines.len());
        assert_eq!(id.doc_to_display(2), 2);
        assert_eq!(id.display_to_doc(1), 1);

        let collapsed = HashSet::from([0usize]);
        let plan = build_fold_plan(&doc_lines, &files, &collapsed);
        assert_eq!(plan.display_lines[0].text, files[0].summary.text);
        assert_eq!(
            plan.display_lines[1].text,
            "diff --git a/src/app.test.ts b/src/app.test.ts"
        );
        assert_eq!(plan.display_lines.len(), doc_lines.len() - 7);
        assert_eq!(plan.doc_to_display(0), 0);
        assert_eq!(plan.doc_to_display(5), 0);
        assert_eq!(plan.doc_to_display(8), 1);
        assert_eq!(plan.display_to_doc(0), 0);
        assert_eq!(plan.display_to_doc(1), 8);
    }

    #[test]
    fn markdown_and_test_path_classification() {
        for md in [
            "README.md",
            "docs/guide.MARKDOWN",
            "notes.mdown",
            "notes.mkd",
            "components/example.MDX",
        ] {
            assert!(is_markdown_path(md), "expected markdown: {md}");
        }
        for non_md in ["src/app.ts", "notes.md.ts", "docs/markdown"] {
            assert!(!is_markdown_path(non_md), "expected non-markdown: {non_md}");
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
        ] {
            assert!(!is_test_path(p), "expected non-test path: {p}");
        }
    }
}

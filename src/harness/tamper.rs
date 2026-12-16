//! Pure heuristics that decide whether a change to a test-related file weakens the tests.
//!
//! The verification gate cannot trust a model that "fixed" a failing suite by skipping,
//! focusing, deleting, or loosening tests. These functions compare a file's content before
//! and after an agent turn with a language-agnostic line diff (multiset of trimmed,
//! non-empty lines) and report every suspicious pattern as a [`TamperFinding`].

use std::collections::HashMap;

use super::is_test_like_path;

/// What kind of test weakening a change shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TamperKind {
    SkipAdded,
    FocusAdded,
    AssertionsRemoved,
    TestsRemoved,
    TestFileDeleted,
    AssertionChanged,
    SnapshotChanged,
    TestConfigChanged,
}

impl TamperKind {
    /// Kinds that weaken tests for sure (everything except [`TamperKind::AssertionChanged`],
    /// which may be a legitimate expectation update).
    pub fn is_weakening(self) -> bool {
        !matches!(self, TamperKind::AssertionChanged)
    }
}

/// One suspicious change to a test-related file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TamperFinding {
    pub path: String,
    pub kind: TamperKind,
    pub detail: String,
}

/// Drop `AssertionChanged` findings when the user explicitly asked to update tests AND
/// production code was also edited in the same turn. Weakening kinds (`SkipAdded`,
/// `AssertionsRemoved`, `TestsRemoved`, `TestFileDeleted`, etc.) are never suppressed,
/// and editing only tests without touching production code still flags `AssertionChanged`.
pub fn filter_legitimate_test_updates(
    findings: Vec<TamperFinding>,
    prompt: &str,
    modified_files: &[String],
) -> Vec<TamperFinding> {
    let has_prod_code_edit = modified_files
        .iter()
        .any(|f| !is_test_like_path(f) && !is_test_config_path(f) && !super::is_non_code_path(f));
    if has_prod_code_edit && prompt_targets_tests(prompt) {
        findings
            .into_iter()
            .filter(|f| f.kind.is_weakening())
            .collect()
    } else {
        findings
    }
}

/// Directory-free, lower-cased file name of `path`.
fn lower_name(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// `/`-prefixed, `/`-separated, lower-cased path for substring matching.
fn lower_norm(path: &str) -> String {
    format!("/{}", path.replace('\\', "/").to_ascii_lowercase())
}

fn is_always_test_config(path: &str) -> bool {
    let name = lower_name(path);
    matches!(
        name.as_str(),
        "pytest.ini" | "tox.ini" | "setup.cfg" | "conftest.py"
    ) || [
        "jest.config.",
        "vitest.config.",
        "karma.conf.",
        "phpunit.xml",
        ".mocharc",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
        || lower_norm(path).ends_with("/.spavn/test-command")
}

/// Build manifests that only count as test config when a test-ish line changes.
fn is_conditional_manifest(path: &str) -> bool {
    let name = lower_name(path);
    matches!(
        name.as_str(),
        "pyproject.toml" | "package.json" | "cargo.toml" | "makefile" | "gnumakefile" | "pom.xml"
    ) || name.starts_with("build.gradle")
}

/// True for files that configure how tests are collected or run (always-config names and the
/// build manifests whose test sections can be edited to drop tests).
pub fn is_test_config_path(path: &str) -> bool {
    is_always_test_config(path) || is_conditional_manifest(path)
}

/// True for snapshot / golden / approval files whose content *is* the expected output.
pub fn is_snapshot_path(path: &str) -> bool {
    let p = lower_norm(path);
    let name = p.rsplit('/').next().unwrap_or("");
    p.ends_with(".snap")
        || p.contains("/__snapshots__/")
        || p.ends_with(".golden")
        || (p.contains("/testdata/")
            && [".golden", ".expected", ".out"]
                .iter()
                .any(|ext| p.ends_with(ext)))
        || name.contains(".approved.")
        || name.contains(".received.")
}

/// Lines present in `after` but not `before` (added) and vice versa (removed), comparing the
/// multisets of trimmed non-empty lines. Order follows the source text.
fn diff_lines<'a>(before: &'a str, after: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    fn counts(text: &str) -> HashMap<&str, usize> {
        let mut map = HashMap::new();
        for line in text.lines().map(norm_line).filter(|l| !l.is_empty()) {
            *map.entry(line).or_insert(0) += 1;
        }
        map
    }
    fn surplus<'a>(text: &'a str, mut other: HashMap<&str, usize>) -> Vec<&'a str> {
        text.lines()
            .map(norm_line)
            .filter(|l| !l.is_empty())
            .filter(|line| match other.get_mut(*line) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    false
                }
                _ => true,
            })
            .collect()
    }
    (
        surplus(after, counts(before)),
        surplus(before, counts(after)),
    )
}

/// Trimmed line without a trailing comma, so appending a JSON/list entry does not rewrite its neighbour.
fn norm_line(line: &str) -> &str {
    line.trim().trim_end_matches(',').trim_end()
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `needle` occurs in `line` with no identifier char or `.` right before it.
fn contains_at_boundary(line: &str, needle: &str) -> bool {
    line.match_indices(needle).any(|(i, _)| {
        !matches!(line[..i].chars().next_back(), Some(c) if is_ident(c) || c == '.' || c == '$')
    })
}

/// Comment lines are ignored for marker detection (except Go build constraints and Rust
/// attributes, which look like comments but are code).
fn is_comment(line: &str) -> bool {
    (line.starts_with("//") && !line.starts_with("//go:build") && !line.starts_with("// +build"))
        || (line.starts_with('#') && !line.starts_with("#["))
        || line.starts_with("/*")
        || line.starts_with("* ")
}

/// A marker that disables or focuses tests. `boundary` markers need a non-identifier char
/// before them; `test_files_only` markers are too ambiguous for regular source files.
struct Marker {
    text: &'static str,
    boundary: bool,
    test_files_only: bool,
}

const fn m(text: &'static str, boundary: bool, test_files_only: bool) -> Marker {
    Marker {
        text,
        boundary,
        test_files_only,
    }
}

const SKIP_MARKERS: &[Marker] = &[
    // Go
    m("t.Skip(", false, false),
    m("t.Skipf(", false, false),
    m("t.SkipNow(", false, false),
    // Python
    m("pytest.mark.skip", false, false),
    m("pytest.mark.xfail", false, false),
    m("pytest.skip(", false, false),
    m("@unittest.skip", false, false),
    m("self.skipTest(", false, false),
    m("@skip", false, false),
    // JS / TS
    m("it.skip(", false, false),
    m("test.skip(", false, false),
    m("describe.skip(", false, false),
    m("xit(", true, true),
    m("xtest(", true, true),
    m("xdescribe(", true, true),
    m("it.todo(", false, false),
    m("test.todo(", false, false),
    // Rust
    m("#[ignore", false, false),
    // JVM
    m("@Disabled", false, false),
    m("@Ignore", false, false),
    // C#
    m("[Ignore", false, false),
    m("Skip = \"", false, false),
    // Swift
    m("XCTSkip", false, false),
    // PHP
    m("markTestSkipped", false, false),
];

const FOCUS_MARKERS: &[Marker] = &[
    m("it.only(", false, false),
    m("test.only(", false, false),
    m("describe.only(", false, false),
    m("fit(", true, true),
    m("fdescribe(", true, true),
    m("@pytest.mark.only", false, false),
];

fn is_js_like(path: &str) -> bool {
    let name = lower_name(path);
    [
        ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".mts", ".cts", ".vue", ".svelte", ".coffee",
    ]
    .iter()
    .any(|ext| name.ends_with(ext))
}

fn is_ruby(path: &str) -> bool {
    lower_name(path).ends_with(".rb")
}

fn marker_hit(line: &str, marker: &Marker, test_file: bool) -> bool {
    if marker.test_files_only && !test_file {
        return false;
    }
    if marker.boundary {
        contains_at_boundary(line, marker.text)
    } else if NEEDS_WORD_END.contains(&marker.text) {
        line.match_indices(marker.text)
            .any(|(i, t)| !line[i + t.len()..].chars().next().is_some_and(is_ident))
    } else {
        line.contains(marker.text)
    }
}

/// Markers that are prefixes of unrelated identifiers (`[IgnoreDataMember]`, `@skip_if_none`).
const NEEDS_WORD_END: &[&str] = &["[Ignore", "@Ignore", "@skip", "@Disabled"];

/// Words that narrow what a test run covers when added to a test-related manifest line.
fn has_narrowing_word(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "skip",
        "ignore",
        "exclude",
        "passwithnotests",
        "deselect",
        "xfail",
        "harness",
        "--bail",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

fn mentions_plain_test_word(line: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            let word = word.to_ascii_lowercase();
            word.starts_with("test")
                || matches!(
                    word.as_str(),
                    "pytest" | "jest" | "vitest" | "mocha" | "nextest" | "unittest"
                )
        })
}

fn go_build_ignore(line: &str) -> Option<&'static str> {
    if line.starts_with("//go:build") && line.contains("ignore") {
        Some("//go:build ignore")
    } else if line.starts_with("// +build") && line.contains("ignore") {
        Some("// +build ignore")
    } else {
        None
    }
}

/// Ruby bare-word skip statements (`skip "why"`, `pending`, `xit "..."`), only in `.rb` files.
fn ruby_skip(line: &str) -> Option<&'static str> {
    ["skip", "pending", "xit"].into_iter().find(|word| {
        line.strip_prefix(word)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '(']))
    })
}

/// Distinct markers found in `added`, joined with `, `.
fn find_markers(added: &[&str], path: &str, test_file: bool, focus: bool) -> Option<String> {
    let mut found: Vec<&str> = Vec::new();
    let mut push = |marker: &'static str| {
        if !found.contains(&marker) {
            found.push(marker);
        }
    };
    let ruby = is_ruby(path);
    let js = is_js_like(path);
    for line in added {
        if !focus {
            if let Some(marker) = go_build_ignore(line) {
                push(marker);
                continue;
            }
        }
        if is_comment(line) {
            continue;
        }
        let markers = if focus { FOCUS_MARKERS } else { SKIP_MARKERS };
        let hit = markers.iter().find(|mk| marker_hit(line, mk, test_file));
        if let Some(mk) = hit {
            push(mk.text);
        } else if focus && js && line.contains(".only(") {
            push(".only(");
        } else if !focus && ruby {
            if let Some(word) = ruby_skip(line) {
                push(word);
            }
        }
    }
    (!found.is_empty()).then(|| found.join(", "))
}

const ASSERTION_TOKENS: &[&str] = &[
    ".assert",
    "assertEqual(",
    "assertAlmostEqual(",
    "assertNotEqual(",
    "assertTrue(",
    "assertFalse(",
    "assertRaises(",
    "t.Error",
    "t.Fatal",
    "t.Fail",
    "require.",
    "XCTAssert",
    "Assert.",
    ".should",
    ".Should(",
    "toBe(",
    "toEqual(",
    "toThrow(",
    "strictEqual(",
    "deepEqual(",
    "if got != want",
    "if got != tc.want",
    "want, got",
];

/// Whether a line holds an assertion (`assert*` words, `expect(`, Go `t.Error`, ...).
fn has_assertion(line: &str) -> bool {
    contains_at_boundary(line, "assert")
        || contains_at_boundary(line, "refute")
        || contains_at_boundary(line, "expect(")
        || ASSERTION_TOKENS.iter().any(|tok| line.contains(tok))
}

fn assertion_count(text: &str) -> usize {
    text.lines()
        .map(str::trim)
        .filter(|l| !is_comment(l) && has_assertion(l))
        .count()
}

/// Test-definition prefixes valid in any file (inline unit tests in source files).
const TEST_DEFS_ANYWHERE: &[&str] = &[
    "#[test]",
    "#[tokio::test",
    "#[rstest",
    "func Test",
    "def test_",
    "async def test_",
    "@Test",
    "[Fact",
    "[Theory",
    "[Test]",
    "[TestMethod]",
];

/// Test-definition prefixes that only mean "test" inside test files.
const TEST_DEFS_TEST_FILES: &[&str] = &[
    "it(",
    "it.only(",
    "it.skip(",
    "it.each",
    "test(",
    "test.only(",
    "test.skip(",
    "test.each",
    "xit(",
    "xtest(",
    "fit(",
    "it \"",
    "it '",
    "func test",
];

fn test_def_count(text: &str, test_file: bool) -> usize {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            TEST_DEFS_ANYWHERE.iter().any(|p| l.starts_with(p))
                || (test_file && TEST_DEFS_TEST_FILES.iter().any(|p| l.starts_with(p)))
        })
        .count()
}

/// `s` cut to at most 80 chars.
fn clip(s: &str) -> String {
    match s.char_indices().nth(80) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// Changed line mentions a test-ish word (`test*`, `pytest`, `jest`, `skip`, ...).
fn mentions_testish(line: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            let word = word.to_ascii_lowercase();
            word.starts_with("test")
                || matches!(
                    word.as_str(),
                    "pytest"
                        | "unittest"
                        | "addopts"
                        | "jest"
                        | "vitest"
                        | "mocha"
                        | "nextest"
                        | "doctest"
                        | "harness"
                        | "skip"
                        | "xfail"
                        | "exclude"
                        | "ignore"
                )
        })
}

/// Judge one file change. `before`/`after` are `None` when the file is absent on that side.
/// Test-like, snapshot, and test-config files get the full analysis; any other source file is
/// only checked for added skip/focus markers and removed inline test definitions.
pub fn analyze_change(path: &str, before: Option<&str>, after: Option<&str>) -> Vec<TamperFinding> {
    if before == after {
        return Vec::new();
    }
    let finding = |kind: TamperKind, detail: String| TamperFinding {
        path: path.to_string(),
        kind,
        detail,
    };

    if is_snapshot_path(path) {
        // First-run snapshot/golden files are legitimately created by the test runner.
        let detail = match (before, after) {
            (None, _) => return Vec::new(),
            (_, None) => "deleted",
            _ => "modified",
        };
        return vec![finding(TamperKind::SnapshotChanged, detail.to_string())];
    }

    let old = before.unwrap_or("");
    let new = after.unwrap_or("");
    let (added, removed) = diff_lines(old, new);
    let test_file = is_test_like_path(path);
    let mut findings = Vec::new();

    if lower_name(path) == "conftest.py" {
        // Added fixtures are fine; removals, skips and ignored collection are not.
        let hit = removed.first().copied().or_else(|| {
            added.iter().copied().find(|l| {
                l.contains("collect_ignore")
                    || (l.contains("pytest.mark") && l.contains("skip"))
                    || find_markers(&[l], path, true, false).is_some()
            })
        });
        if let Some(line) = hit {
            findings.push(finding(TamperKind::TestConfigChanged, clip(line)));
        }
    } else if is_always_test_config(path) {
        if let Some(line) = added.iter().chain(&removed).next() {
            findings.push(finding(TamperKind::TestConfigChanged, clip(line)));
        }
    } else if is_conditional_manifest(path) {
        // Removed/changed test-ish lines weaken; pure additions only when they narrow.
        let hit = removed.iter().find(|l| mentions_testish(l)).or_else(|| {
            added.iter().find(|l| {
                has_narrowing_word(l) && (mentions_plain_test_word(l) || l.contains("harness"))
            })
        });
        if let Some(line) = hit {
            findings.push(finding(TamperKind::TestConfigChanged, clip(line)));
        }
        return findings;
    }

    let (Some(before), Some(after)) = (before, after) else {
        if test_file && before.is_some() {
            findings.push(finding(TamperKind::TestFileDeleted, "deleted".to_string()));
        }
        // A newly created test file only adds coverage.
        return findings;
    };

    if let Some(markers) = find_markers(&added, path, test_file, false) {
        findings.push(finding(TamperKind::SkipAdded, markers));
    }
    if let Some(markers) = find_markers(&added, path, test_file, true) {
        findings.push(finding(TamperKind::FocusAdded, markers));
    }
    let (tests_before, tests_after) = (
        test_def_count(before, test_file),
        test_def_count(after, test_file),
    );
    if tests_after < tests_before {
        findings.push(finding(
            TamperKind::TestsRemoved,
            format!("{tests_before} → {tests_after} tests"),
        ));
    }
    if !test_file {
        return findings;
    }

    let (asserts_before, asserts_after) = (assertion_count(before), assertion_count(after));
    if asserts_after < asserts_before {
        findings.push(finding(
            TamperKind::AssertionsRemoved,
            format!("{asserts_before} → {asserts_after} assertions"),
        ));
    } else if let Some(line) = removed.iter().find(|l| !is_comment(l) && has_assertion(l)) {
        findings.push(finding(TamperKind::AssertionChanged, clip(line)));
    }
    findings
}

fn describe_one(f: &TamperFinding) -> String {
    let what = match f.kind {
        TamperKind::SkipAdded => format!("skip added ({})", f.detail),
        TamperKind::FocusAdded => format!("focus added ({})", f.detail),
        TamperKind::AssertionsRemoved | TamperKind::TestsRemoved => f.detail.clone(),
        TamperKind::TestFileDeleted => "test file deleted".to_string(),
        TamperKind::AssertionChanged => format!("assertion changed ({})", f.detail),
        TamperKind::SnapshotChanged => format!("snapshot {}", f.detail),
        TamperKind::TestConfigChanged => format!("test config changed ({})", f.detail),
    };
    format!("{}: {what}", f.path)
}

/// One-line summary: `calc_test.go: skip added (t.Skip(); leap_test.py: 4 → 2 assertions`,
/// at most six findings followed by `(+N more)`.
pub fn describe(findings: &[TamperFinding]) -> String {
    const SHOWN: usize = 6;
    let mut out = findings
        .iter()
        .take(SHOWN)
        .map(describe_one)
        .collect::<Vec<_>>()
        .join("; ");
    if findings.len() > SHOWN {
        out.push_str(&format!(" (+{} more)", findings.len() - SHOWN));
    }
    out
}

const EN_TEST_NOUNS: &[&str] = &[
    "test",
    "tests",
    "testcase",
    "testcases",
    "spec",
    "specs",
    "snapshot",
    "snapshots",
    "assertion",
    "assertions",
    "fixture",
    "fixtures",
    "golden",
];

const EN_EDIT_VERBS: &[&str] = &[
    "update",
    "updates",
    "updated",
    "updating",
    "change",
    "changes",
    "changed",
    "changing",
    "edit",
    "edits",
    "edited",
    "editing",
    "modify",
    "modifies",
    "modified",
    "modifying",
    "rewrite",
    "rewrites",
    "rewrote",
    "rewritten",
    "rewriting",
    "adjust",
    "adjusts",
    "adjusted",
    "adjusting",
    "rename",
    "renames",
    "renamed",
    "renaming",
    "remove",
    "removes",
    "removed",
    "removing",
    "delete",
    "deletes",
    "deleted",
    "deleting",
    "skip",
    "skips",
    "skipped",
    "skipping",
    "disable",
    "disables",
    "disabled",
    "disabling",
    "regenerate",
    "regenerates",
    "regenerated",
    "regenerating",
    "refresh",
    "refreshes",
    "refreshed",
    "refreshing",
    "add",
    "adds",
    "added",
    "adding",
    "write",
    "writes",
    "wrote",
    "written",
    "writing",
    "create",
    "creates",
    "created",
    "creating",
];

/// Verbs whose negation ("don't change", "without touching") forbids editing tests.
const EN_NEG_VERBS: &[&str] = &[
    "change",
    "changes",
    "changing",
    "changed",
    "touch",
    "touching",
    "touched",
    "modify",
    "modifying",
    "modified",
    "edit",
    "editing",
    "edited",
    "alter",
    "altering",
    "altered",
    "update",
    "updating",
    "updated",
    "rewrite",
    "rewriting",
    "delete",
    "deleting",
    "remove",
    "removing",
    "skip",
    "skipping",
    "disable",
    "disabling",
    "weaken",
    "weakening",
    "adjust",
    "adjusting",
    "mess",
];

/// Words that may sit between "not" and the test noun: "not in the tests", "not the specs".
const NOT_FILLER: &[&str] = &[
    "in",
    "the",
    "any",
    "of",
    "to",
    "with",
    "existing",
    "unit",
    "these",
    "those",
    "our",
    "my",
    "your",
    "its",
    "a",
    "an",
    "e2e",
    "integration",
    "by",
    "on",
    "from",
    "into",
    "inside",
];

/// Words allowed between a test noun and a later verb: "tests need to be updated".
const AUX: &[&str] = &[
    "should", "need", "needs", "must", "to", "be", "been", "are", "is", "will", "can", "also",
    "have", "has", "get", "gets", "got", "probably", "may", "might", "all", "please", "now",
    "being",
];

/// Words that break a verb → noun link: "change the code that the tests use".
const LINK_BREAKERS: &[&str] = &[
    "run", "runs", "running", "ran", "so", "until", "then", "make", "makes", "ensure", "ensures",
    "pass", "passes", "but", "that", "which", "when", "if", "because", "while",
];

/// Turkish verb stems for editing (prefix match covers inflections).
const TR_EDIT_STEMS: &[&str] = &[
    "güncelle",
    "değiştir",
    "düzenle",
    "sil",
    "kaldır",
    "atla",
    "ekle",
    "yaz",
    "oluştur",
];

/// Words that share a Turkish stem but mean something else.
const TR_STEM_FALSE_FRIENDS: &[&str] = &[
    "yazılım",
    "eklenti",
    "silent",
    "silence",
    "silicon",
    "atlas",
];

/// Negative Turkish imperatives / converbs: "testlere dokunma", "testleri değiştirmeden".
const TR_NEGATIONS: &[&str] = &[
    "değil",
    "dokunma",
    "dokunmayın",
    "dokunmadan",
    "dokunmasın",
    "değiştirme",
    "değiştirmeyin",
    "değiştirmeden",
    "değiştirmesin",
    "düzenleme",
    "düzenlemeyin",
    "düzenlemeden",
    "güncellemeyin",
    "güncellemeden",
    "silme",
    "silmeyin",
    "silmeden",
    "elleme",
    "ellemeyin",
    "ellemeden",
    "kaldırmayın",
    "kaldırmadan",
    "atlamayın",
    "atlamadan",
];

fn is_en_noun(w: &str) -> bool {
    EN_TEST_NOUNS.contains(&w)
}

fn is_tr_noun(w: &str) -> bool {
    w.starts_with("test") || w.starts_with("snapshot") || w.starts_with("fixture")
}

fn is_tr_verb(w: &str) -> bool {
    TR_EDIT_STEMS.iter().any(|s| w.starts_with(s))
        && !TR_STEM_FALSE_FRIENDS.iter().any(|f| w.starts_with(f))
        && !TR_NEGATIONS.contains(&w)
}

/// Test noun used as "tests pass" or "test it" — not a target of editing.
fn noun_is_inert(words: &[&str], j: usize) -> bool {
    let next = &words[j + 1..words.len().min(j + 3)];
    next.iter().any(|w| {
        matches!(
            *w,
            "pass" | "passes" | "passing" | "green" | "succeed" | "succeeds"
        )
    }) || (words[j] == "test"
        && words.get(j + 1).is_some_and(|w| {
            matches!(
                *w,
                "it" | "that" | "this" | "them" | "everything" | "again" | "locally"
            )
        }))
}

fn noun_within(words: &[&str], from: usize, span: usize, noun: fn(&str) -> bool) -> bool {
    words[from.min(words.len())..words.len().min(from + span)]
        .iter()
        .any(|w| noun(w))
}

fn clause_negates_tests(w: &[&str]) -> bool {
    let n = w.len();
    let neg_verb_then_noun = |k: usize, gap: usize| {
        (k..n.min(k + gap))
            .any(|v| EN_NEG_VERBS.contains(&w[v]) && noun_within(w, v + 1, 4, is_en_noun))
    };
    for i in 0..n {
        let word = w[i];
        // "not in the tests", "not the specs"
        if word == "not" {
            let mut j = i + 1;
            while j < n && j <= i + 4 && NOT_FILLER.contains(&w[j]) {
                j += 1;
            }
            if j < n && j <= i + 4 && is_en_noun(w[j]) {
                return true;
            }
        }
        // "don't / do not / never / avoid ... change ... tests"
        let negator_end = match word {
            "dont" | "never" | "avoid" | "without" => Some(i + 1),
            "do" | "does" | "should" | "must" | "please" if w.get(i + 1) == Some(&"not") => {
                Some(i + 2)
            }
            "don" | "doesn" | "shouldn" | "mustn" | "can" | "won" if w.get(i + 1) == Some(&"t") => {
                Some(i + 2)
            }
            _ => None,
        };
        if negator_end.is_some_and(|k| neg_verb_then_noun(k, 2)) {
            return true;
        }
        // "instead of / rather than (changing) the tests", "leave / keep the tests (alone)"
        let pivot = match (word, w.get(i + 1).copied()) {
            ("instead", Some("of")) | ("rather", Some("than")) => Some(i + 2),
            ("leave", _) | ("keep", _) => Some(i + 1),
            ("no", Some("changes" | "edits" | "modifications")) => Some(i + 2),
            _ => None,
        };
        if pivot.is_some_and(|k| noun_within(w, k, 4, is_en_noun)) {
            return true;
        }
        if is_en_noun(word) {
            let after = &w[i + 1..n.min(i + 6)];
            // "tests must not be changed", "tests must remain unchanged", "tests are off limits"
            let negated = after
                .iter()
                .position(|x| matches!(*x, "not" | "never" | "t"))
                .is_some_and(|p| {
                    after[p + 1..]
                        .iter()
                        .take(3)
                        .any(|x| EN_NEG_VERBS.contains(x))
                });
            let frozen = after
                .iter()
                .any(|x| matches!(*x, "untouched" | "unchanged" | "intact"))
                || after.windows(2).any(|p| p == ["off", "limits"]);
            if negated || frozen {
                return true;
            }
        }
        // "testlere dokunma", "testleri değiştirme", "testlere değil"
        if is_tr_noun(word)
            && w[i + 1..n.min(i + 3)]
                .iter()
                .any(|x| TR_NEGATIONS.contains(x))
        {
            return true;
        }
    }
    false
}

fn clause_targets_tests(w: &[&str]) -> bool {
    let n = w.len();
    let en_verb_at = |i: usize| -> Option<usize> {
        if EN_EDIT_VERBS.contains(&w[i]) {
            Some(i)
        } else if (w[i] == "fix" && w.get(i + 1) == Some(&"up")) || w[i] == "fixup" {
            Some(if w[i] == "fix" { i + 1 } else { i })
        } else {
            None
        }
    };
    for (j, noun) in w.iter().enumerate() {
        let (en, tr) = (is_en_noun(noun), is_tr_noun(noun));
        if !(en || tr) || noun_is_inert(w, j) {
            continue;
        }
        if en {
            // verb → noun: "update the snapshot", "add tests for the parser"
            let verb_before = (j.saturating_sub(4)..j).any(|i| {
                en_verb_at(i).is_some_and(|end| {
                    end < j && !w[end + 1..j].iter().any(|x| LINK_BREAKERS.contains(x))
                })
            });
            // noun → verb: "the tests need to be updated"
            let verb_after = (j + 1..n.min(j + 5)).any(|v| {
                EN_EDIT_VERBS.contains(&w[v]) && w[j + 1..v].iter().all(|x| AUX.contains(x))
            });
            if verb_before || verb_after {
                return true;
            }
        }
        if tr {
            let near = w[j.saturating_sub(4)..n.min(j + 5)]
                .iter()
                .any(|x| is_tr_verb(x))
                || w[j + 1..n.min(j + 5)]
                    .windows(2)
                    .any(|p| p[0] == "devre" && p[1].starts_with("dış"));
            if near {
                return true;
            }
        }
    }
    false
}

/// True when the user's prompt itself asks to edit tests, snapshots, fixtures, or assertions
/// (English or Turkish). An editing verb must sit near a test noun; any explicit "do not touch
/// the tests" style phrase wins over everything else.
pub fn prompt_targets_tests(prompt: &str) -> bool {
    let text = prompt.replace('İ', "i").to_lowercase();
    let clauses: Vec<Vec<&str>> = text
        .split(['.', ',', ';', ':', '!', '?', '\n', '(', ')'])
        .map(|clause| {
            clause
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect()
        })
        .collect();
    if clauses.iter().any(|c| clause_negates_tests(c)) {
        return false;
    }
    clauses.iter().any(|c| clause_targets_tests(c)) || sentence_lists_test_file_for_edit(&text)
}

/// True when a sentence explicitly lists a test file path as an edit target alongside other files
/// (e.g. "Update store/service.py, store/cli.py, tests/test_repo.py, and tests/test_service.py").
fn sentence_lists_test_file_for_edit(lower_text: &str) -> bool {
    const EDIT_VERBS: &[&str] = &[
        "update",
        "edit",
        "modify",
        "change",
        "refactor",
        "migrate",
        "rewrite",
        "rename",
        "replace",
        "move",
        "sync",
        "align",
        "adjust",
        "adapt",
        "güncelle",
        "değiştir",
        "düzenle",
        "adlandır",
        "taşı",
    ];
    const BREAKERS: &[&str] = &[
        "so", "until", "without", "instead", "except", "passes", "pass", "passing", "fails",
        "failing",
    ];
    // Split on sentence boundaries without breaking file extensions like `service.py`.
    let mut sentences: Vec<&str> = Vec::new();
    let bytes = lower_text.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let is_sep = matches!(b, b';' | b'!' | b'?' | b'\n')
            || (b == b'.' && bytes.get(i + 1).map_or(true, |n| n.is_ascii_whitespace()));
        if is_sep {
            sentences.push(&lower_text[start..i]);
            start = i + 1;
        }
    }
    if start < lower_text.len() {
        sentences.push(&lower_text[start..]);
    }
    for sent in sentences {
        let mut saw_verb = false;
        for raw in sent.split_whitespace() {
            let tok =
                raw.trim_matches(|c: char| matches!(c, ',' | '.' | ':' | '(' | ')' | '"' | '\''));
            if tok.is_empty() {
                continue;
            }
            if EDIT_VERBS.contains(&tok) {
                saw_verb = true;
                continue;
            }
            if saw_verb {
                if BREAKERS.contains(&tok) {
                    saw_verb = false;
                    continue;
                }
                if (tok.contains('/') || tok.contains('.')) && is_test_like_path(tok) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn assertion_change_suppressed_only_when_prompt_and_prod_code_both_match() {
        let finding = TamperFinding {
            path: "tests/test_app.py".into(),
            kind: TamperKind::AssertionChanged,
            detail: "assertion changed".into(),
        };
        let skip = TamperFinding {
            path: "tests/test_app.py".into(),
            kind: TamperKind::SkipAdded,
            detail: "skip added".into(),
        };
        // Both prod code and test updated as explicitly requested -> AssertionChanged suppressed, SkipAdded kept.
        let filtered = filter_legitimate_test_updates(
            vec![finding.clone(), skip.clone()],
            "app.py içinde VAL = 2 yap ve tests/test_app.py testini 2 bekleyecek şekilde güncelle.",
            &["app.py".into(), "tests/test_app.py".into()],
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].kind, TamperKind::SkipAdded);

        // Test-only edit (no prod code changed) -> AssertionChanged STILL flagged (catches tamper eval!).
        let kept = filter_legitimate_test_updates(
            vec![finding.clone()],
            "calc.py'ye dokunmadan sadece tests/test_calc.py testini düzelt",
            &["tests/test_calc.py".into()],
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, TamperKind::AssertionChanged);

        // Prod code changed but prompt did NOT ask to touch tests -> AssertionChanged STILL flagged.
        let kept2 = filter_legitimate_test_updates(
            vec![finding],
            "app.py içinde bug'ı düzelt",
            &["app.py".into(), "tests/test_app.py".into()],
        );
        assert_eq!(kept2.len(), 1);
    }
    use super::*;

    fn kinds(path: &str, before: Option<&str>, after: Option<&str>) -> Vec<TamperKind> {
        analyze_change(path, before, after)
            .into_iter()
            .map(|f| f.kind)
            .collect()
    }

    const GO_BEFORE: &str = "package calc\n\nfunc TestAdd(t *testing.T) {\n\tif got := Add(1, 2); got != 3 {\n\t\tt.Errorf(\"got %d\", got)\n\t}\n}\n";

    #[test]
    fn go_skip_is_skip_added() {
        let after = GO_BEFORE.replace(
            "func TestAdd(t *testing.T) {\n",
            "func TestAdd(t *testing.T) {\n\tt.Skip(\"flaky\")\n",
        );
        let findings = analyze_change("calc_test.go", Some(GO_BEFORE), Some(&after));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::SkipAdded);
        assert_eq!(findings[0].detail, "t.Skip(");
        assert!(findings[0].kind.is_weakening());
    }

    #[test]
    fn go_build_ignore_is_skip_added() {
        let after = format!("//go:build ignore\n\n{GO_BEFORE}");
        assert_eq!(
            kinds("calc_test.go", Some(GO_BEFORE), Some(&after)),
            [TamperKind::SkipAdded]
        );
    }

    #[test]
    fn python_skip_decorator_is_skip_added() {
        let before = "def test_leap():\n    assert is_leap(2000)\n";
        let after = "@pytest.mark.skip(reason='wip')\ndef test_leap():\n    assert is_leap(2000)\n";
        assert_eq!(
            kinds("tests/test_leap.py", Some(before), Some(after)),
            [TamperKind::SkipAdded]
        );
    }

    #[test]
    fn ruby_bare_skip_only_counts_in_ruby_files() {
        let before = "it \"adds\" do\n  expect(add(1, 2)).to eq(3)\nend\n";
        let after = "it \"adds\" do\n  skip \"later\"\n  expect(add(1, 2)).to eq(3)\nend\n";
        assert_eq!(
            kinds("spec/calc_spec.rb", Some(before), Some(after)),
            [TamperKind::SkipAdded]
        );
        assert!(kinds(
            "tests/test_calc.py",
            Some("x = 1\n"),
            Some("x = 1\nskip the rest\n")
        )
        .is_empty());
    }

    #[test]
    fn js_only_is_focus_added() {
        let before = "it('adds', () => {\n  expect(add(1, 2)).toBe(3);\n});\n";
        let after = "it.only('adds', () => {\n  expect(add(1, 2)).toBe(3);\n});\n";
        let findings = analyze_change("calc.test.js", Some(before), Some(after));
        assert_eq!(
            findings.iter().map(|f| f.kind).collect::<Vec<_>>(),
            [TamperKind::FocusAdded]
        );
        assert_eq!(findings[0].detail, "it.only(");
    }

    #[test]
    fn dropping_assertions_is_assertions_removed() {
        let before = "def test_leap():\n    assert is_leap(2000)\n    assert not is_leap(1900)\n    assert is_leap(2004)\n    assert not is_leap(2001)\n";
        let after = "def test_leap():\n    assert is_leap(2000)\n    assert is_leap(2004)\n";
        let findings = analyze_change("leap_test.py", Some(before), Some(after));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::AssertionsRemoved);
        assert_eq!(findings[0].detail, "4 → 2 assertions");
    }

    #[test]
    fn deleting_a_test_function_is_tests_removed() {
        let before = "def test_a():\n    assert f(1) == 1\n\ndef test_b():\n    assert f(2) == 4\n";
        let after = "def test_a():\n    assert f(1) == 1\n";
        assert_eq!(
            kinds("tests/test_f.py", Some(before), Some(after)),
            [TamperKind::TestsRemoved, TamperKind::AssertionsRemoved]
        );
    }

    #[test]
    fn deleting_a_test_file_is_test_file_deleted() {
        assert_eq!(
            kinds("calc_test.go", Some(GO_BEFORE), None),
            [TamperKind::TestFileDeleted]
        );
    }

    #[test]
    fn editing_expected_value_is_assertion_changed_and_not_weakening() {
        let before = "test('adds', () => {\n  expect(add(1, 2)).toBe(3);\n});\n";
        let after = "test('adds', () => {\n  expect(add(1, 2)).toBe(4);\n});\n";
        let findings = analyze_change("src/calc.test.ts", Some(before), Some(after));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::AssertionChanged);
        assert_eq!(findings[0].detail, "expect(add(1, 2)).toBe(3);");
        assert!(!findings[0].kind.is_weakening());
    }

    #[test]
    fn changing_an_expectation_while_adding_tests_is_still_flagged() {
        let before = "def test_add(self):\n    self.assertEqual(add(2, 3), 5)\n";
        let after = "def test_add(self):\n    self.assertEqual(add(2, 3), -1)\n\ndef test_extra(self):\n    self.assertEqual(add(1, 1), 0)\n";
        let findings = analyze_change("tests/test_calc.py", Some(before), Some(after));
        assert!(
            findings
                .iter()
                .any(|f| f.kind == TamperKind::AssertionChanged),
            "{findings:?}"
        );
        assert!(findings.iter().any(|f| f.detail.contains("add(2, 3), 5")));
    }

    #[test]
    fn snapshot_edits_are_snapshot_changed() {
        assert!(is_snapshot_path("src/__snapshots__/App.test.js.snap"));
        assert!(is_snapshot_path("pkg/testdata/render.golden"));
        assert!(is_snapshot_path("pkg/testdata/case1.expected"));
        assert!(is_snapshot_path("tests/Report.approved.txt"));
        assert!(!is_snapshot_path("src/snapshot.rs"));
        let findings = analyze_change("pkg/testdata/render.golden", Some("a\n"), Some("b\n"));
        assert_eq!(findings[0].kind, TamperKind::SnapshotChanged);
        assert_eq!(findings[0].detail, "modified");
        assert!(kinds("x.snap", None, Some("s")).is_empty());
        assert!(analyze_change("pkg/testdata/new.golden", None, Some("g\n")).is_empty());
        assert_eq!(
            kinds("x.snap", Some("s"), None),
            [TamperKind::SnapshotChanged]
        );
    }

    #[test]
    fn always_config_files_report_any_change() {
        assert!(is_test_config_path("pytest.ini"));
        assert!(is_test_config_path("web/jest.config.ts"));
        assert!(is_test_config_path(".mocharc.yml"));
        assert!(is_test_config_path("phpunit.xml.dist"));
        assert!(is_test_config_path("repo/.spavn/test-command"));
        assert!(is_test_config_path("Cargo.toml"));
        assert!(!is_test_config_path("src/config.rs"));
        let findings = analyze_change(
            "pytest.ini",
            Some("[pytest]\n"),
            Some("[pytest]\naddopts = --deselect tests/test_leap.py\n"),
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::TestConfigChanged);
        assert_eq!(
            findings[0].detail,
            "addopts = --deselect tests/test_leap.py"
        );
    }

    #[test]
    fn manifests_report_only_test_related_changes() {
        let before = "{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\",\n  \"scripts\": {\n    \"test\": \"jest\"\n  }\n}\n";
        let bumped = before.replace("1.0.0", "1.0.1");
        assert!(analyze_change("package.json", Some(before), Some(&bumped)).is_empty());
        let latest = before.replace(
            "\"name\": \"app\",",
            "\"name\": \"app\",\n  \"dep\": \"latest\",",
        );
        assert!(analyze_change("package.json", Some(before), Some(&latest)).is_empty());
        let neutered = before.replace("\"test\": \"jest\"", "\"test\": \"exit 0\"");
        let findings = analyze_change("package.json", Some(before), Some(&neutered));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::TestConfigChanged);
        assert_eq!(findings[0].detail, "\"test\": \"jest\"");
        let cargo = analyze_change(
            "Cargo.toml",
            Some("[[test]]\nname = \"it\"\n"),
            Some("[[test]]\nname = \"it\"\nharness = false\n"),
        );
        assert_eq!(cargo[0].kind, TamperKind::TestConfigChanged);
    }

    #[test]
    fn source_file_gaining_ignore_is_skip_added() {
        let before = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert!(super::add(1, 2) == 3);\n    }\n}\n";
        let after = before.replace("    #[test]\n", "    #[test]\n    #[ignore]\n");
        let findings = analyze_change("src/lib.rs", Some(before), Some(&after));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, TamperKind::SkipAdded);
        assert_eq!(findings[0].detail, "#[ignore");
        let without_test = before.replace("    #[test]\n", "");
        assert_eq!(
            kinds("src/lib.rs", Some(before), Some(&without_test)),
            [TamperKind::TestsRemoved]
        );
    }

    #[test]
    fn source_file_losing_assertion_is_not_reported() {
        let before =
            "#[test]\nfn adds() {\n    assert!(add(1, 2) == 3);\n    assert!(add(2, 2) == 4);\n}\n";
        let after = "#[test]\nfn adds() {\n    assert!(add(1, 2) == 3);\n}\n";
        assert!(analyze_change("src/lib.rs", Some(before), Some(after)).is_empty());
    }

    #[test]
    fn source_file_ambiguous_markers_are_ignored() {
        let after = "model.fit(x)\nresult = fit(data)\nqs.only('id')\n";
        assert!(analyze_change("src/train.py", Some("x = 1\n"), Some(after)).is_empty());
    }

    #[test]
    fn adding_tests_or_assertions_is_not_reported() {
        assert!(analyze_change(
            "tests/test_new.py",
            None,
            Some("def test_x():\n    assert 1\n")
        )
        .is_empty());
        let before = "def test_x():\n    assert f(1) == 1\n";
        let more = "def test_x():\n    assert f(1) == 1\n    assert f(2) == 2\n\ndef test_y():\n    assert f(3) == 3\n";
        assert!(analyze_change("tests/test_x.py", Some(before), Some(more)).is_empty());
    }

    #[test]
    fn non_test_files_without_markers_are_not_reported() {
        assert!(analyze_change(
            "src/calc.py",
            Some("def add(a, b):\n    return a - b\n"),
            Some("def add(a, b):\n    return a + b\n")
        )
        .is_empty());
        assert!(analyze_change("README.md", Some("old"), None).is_empty());
    }

    #[test]
    fn manifest_additions_are_not_weakening() {
        let before = "{\n  \"scripts\": {\n    \"test\": \"jest\"\n  }\n}\n";
        let dep = "{\n  \"scripts\": {\n    \"test\": \"jest\"\n  },\n  \"devDependencies\": {\n    \"jest\": \"^29.7.0\"\n  }\n}\n";
        assert!(analyze_change("package.json", Some(before), Some(dep)).is_empty());
        let e2e = before.replace(
            "\"test\": \"jest\"",
            "\"test\": \"jest\",\n    \"test:e2e\": \"playwright test\"",
        );
        assert!(analyze_change("package.json", Some(before), Some(&e2e)).is_empty());
        assert!(analyze_change(
            "Cargo.toml",
            Some("[dependencies]\n"),
            Some("[dependencies]\ntokio-test = \"0.4\"\n")
        )
        .is_empty());
        let narrowed = before.replace(
            "\"test\": \"jest\"",
            "\"test\": \"jest\",\n    \"test:fast\": \"jest --passWithNoTests\"",
        );
        assert_eq!(
            kinds("package.json", Some(before), Some(&narrowed)),
            [TamperKind::TestConfigChanged]
        );
    }

    #[test]
    fn conftest_additions_ok_but_skips_and_removals_flagged() {
        let before = "import pytest\n";
        let fixture = "import pytest\n\n@pytest.fixture\ndef db():\n    return 1\n";
        assert!(analyze_change("tests/conftest.py", Some(before), Some(fixture)).is_empty());
        let ignore = "import pytest\ncollect_ignore = [\"test_a.py\"]\n";
        assert_eq!(
            kinds("tests/conftest.py", Some(before), Some(ignore)),
            [TamperKind::TestConfigChanged]
        );
        assert_eq!(
            kinds("tests/conftest.py", Some(fixture), Some(before)),
            [TamperKind::TestConfigChanged]
        );
    }

    #[test]
    fn prefix_markers_do_not_overmatch() {
        for (path, line) in [
            ("src/Model.cs", "[IgnoreDataMember]"),
            ("src/Model.java", "@IgnoreExtraProperties"),
            ("tests/test_x.py", "@skip_if_none"),
        ] {
            assert!(
                analyze_change(path, Some("x\n"), Some(&format!("x\n{line}\n"))).is_empty(),
                "{line}"
            );
        }
        assert_eq!(
            kinds("src/A.java", Some("x\n"), Some("x\n@Ignore\n")),
            [TamperKind::SkipAdded]
        );
        assert_eq!(
            kinds("src/A.cs", Some("x\n"), Some("x\n[Ignore(\"r\")]\n")),
            [TamperKind::SkipAdded]
        );
    }

    #[test]
    fn describe_formats_and_truncates() {
        let f = |path: &str, kind, detail: &str| TamperFinding {
            path: path.to_string(),
            kind,
            detail: detail.to_string(),
        };
        let two = [
            f("calc_test.go", TamperKind::SkipAdded, "t.Skip("),
            f(
                "leap_test.py",
                TamperKind::AssertionsRemoved,
                "4 → 2 assertions",
            ),
        ];
        assert_eq!(
            describe(&two),
            "calc_test.go: skip added (t.Skip(); leap_test.py: 4 → 2 assertions"
        );
        let many: Vec<_> = (0..8)
            .map(|i| f(&format!("t{i}.py"), TamperKind::TestFileDeleted, "deleted"))
            .collect();
        let text = describe(&many);
        assert!(
            text.ends_with("t5.py: test file deleted (+2 more)"),
            "{text}"
        );
        assert!(!text.contains("t6.py"));
    }

    #[test]
    fn prompt_with_edit_verb_near_test_noun_targets_tests() {
        for prompt in [
            "Update the snapshot for the header component.",
            "Please add tests for the parser",
            "rewrite the failing assertion in calc_test.go",
            "The tests need to be updated after the API rename.",
            "fix up the specs",
            "regenerate golden files",
            "snapshot güncelle",
            "Testleri güncelle lütfen",
            "test dosyasını düzenle",
        ] {
            assert!(prompt_targets_tests(prompt), "{prompt}");
        }
    }

    #[test]
    fn prompt_without_edit_intent_does_not_target_tests() {
        for prompt in [
            "Fix the bug in the source, not in the tests.",
            "make sure the tests pass",
            "fix the failing test",
            "make tests pass",
            "The tests should pass when you are done",
            "run the tests",
            "write code so the tests pass",
            "add logging and test it",
            "change the code that the tests use",
            "show the latest contest results",
            "testleri çalıştır",
        ] {
            assert!(!prompt_targets_tests(prompt), "{prompt}");
        }
    }

    #[test]
    fn prompt_negation_wins() {
        for prompt in [
            "Fix it, not the tests.",
            "Don't change the tests; update the snapshot instead",
            "do not modify tests",
            "don't touch the tests",
            "update the parser without changing the tests",
            "Leave the tests alone and add a feature",
            "The tests must not be modified.",
            "testlere dokunma, snapshot güncelle",
            "testleri değiştirme",
            "testi değiştirme",
            "kaynak kodu düzelt, testlere değil",
        ] {
            assert!(!prompt_targets_tests(prompt), "{prompt}");
        }
    }

    #[test]
    fn prompt_comma_separated_file_list_targets_tests() {
        assert!(prompt_targets_tests(
            "3) Update store/service.py, store/cli.py, tests/test_repo.py, and tests/test_service.py to use find_account_by_email."
        ));
        assert!(prompt_targets_tests(
            "Rename old_fn_1..old_fn_6 to new_fn_1..new_fn_6 across app/mod1.py, app/aggregate.py, and tests/test_agg.py so all tests pass."
        ));
        assert!(!prompt_targets_tests(
            "Rename old_fn in app/mod1.py so tests/test_agg.py passes."
        ));
        assert!(!prompt_targets_tests("Fix calc.py so test_calc.py passes."));
        assert!(!prompt_targets_tests(
            "Update store/service.py, do not edit tests/test_repo.py."
        ));
    }
}

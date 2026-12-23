//! Turn-scoped workspace change detection.
//!
//! The verification gate needs to know every file an agent turn touched, including changes
//! made through shell commands (`sed -i`, `cat >`, `rm`, scripts) that the edit tool never
//! saw. [`TurnBaseline::capture`] snapshots the workspace at turn start; [`TurnBaseline::changes`]
//! reports what differs at turn end.
//!
//! Inside a git work tree the snapshot is `git status` plus a size/mtime stamp per dirty path
//! (and the pre-turn content of dirty test-related files), so changes to files that were
//! already dirty are still detected and the pre-turn content of clean files comes from the
//! turn-start `HEAD`. Outside git (or when git misbehaves) a bounded mtime walk is used.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::tamper::{is_snapshot_path, is_test_config_path};
use super::{is_test_like_path, is_unscoped_dir};

/// Hard wall-clock limit for any single git invocation.
const GIT_TIMEOUT: Duration = Duration::from_secs(3);
/// Non-git walk budget: entries visited and wall time.
const WALK_MAX_ENTRIES: usize = 20_000;
const WALK_MAX_TIME: Duration = Duration::from_millis(1_500);
/// Pre-turn content capture limits for files already dirty at turn start.
const CAPTURE_MAX_FILE_BYTES: u64 = 256 * 1024;
const CAPTURE_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

/// Directories never walked and whose untracked contents count as build/test artifacts.
const ARTIFACT_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".gradle",
    ".next",
    ".dart_tool",
    ".build",
    "dist",
    "build",
    "coverage",
    ".nyc_output",
    "htmlcov",
    ".hypothesis",
];

/// Lockfiles and OS litter that tools regenerate on their own.
const ARTIFACT_NAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "go.sum",
    "poetry.lock",
    "Gemfile.lock",
    "composer.lock",
    "bun.lockb",
    ".DS_Store",
    ".coverage",
];

/// Extensions of untracked files that are build/test by-products (`pkg.test` = Go test binary).
const ARTIFACT_EXTENSIONS: &[&str] = &[
    "pyc", "pyo", "log", "tmp", "o", "class", "prof", "out", "test", "sqlite", "sqlite3",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

/// One file changed during the turn.
#[derive(Debug, Clone)]
pub struct FileChange {
    /// Absolute path (canonical where it exists).
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// Modification time after the change; `None` for deletions.
    pub mtime: Option<SystemTime>,
}

/// Size + mtime of a path, or `Missing` when it does not exist as a regular file/symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {
    Missing,
    Present { len: u64, mtime: Option<SystemTime> },
}

impl Stamp {
    fn of(path: &Path) -> Self {
        match fs::symlink_metadata(path) {
            Ok(meta) => Stamp::Present {
                len: meta.len(),
                mtime: meta.modified().ok(),
            },
            Err(_) => Stamp::Missing,
        }
    }

    fn exists(self) -> bool {
        matches!(self, Stamp::Present { .. })
    }

    fn mtime(self) -> Option<SystemTime> {
        match self {
            Stamp::Present { mtime, .. } => mtime,
            Stamp::Missing => None,
        }
    }
}

/// A path listed by `git status` at turn start.
struct StartEntry {
    untracked: bool,
    stamp: Stamp,
    /// Pre-turn content (captured for small text files, test-related ones first).
    content: Option<String>,
}

struct GitBaseline {
    /// Canonical work-tree top.
    top: PathBuf,
    /// `HEAD` commit at turn start; `None` for an unborn branch.
    head: Option<String>,
    /// Keyed by path relative to `top`.
    entries: HashMap<PathBuf, StartEntry>,
}

/// Workspace snapshot taken at the start of an agent turn.
pub struct TurnBaseline {
    root: PathBuf,
    started: SystemTime,
    git: Option<GitBaseline>,
}

/// One `git status` record. Renames are split into a deletion and an addition.
struct StatusRecord {
    path: PathBuf,
    code: [u8; 2],
}

impl StatusRecord {
    fn untracked(&self) -> bool {
        &self.code == b"??"
    }

    /// Whether the path existed at the base commit (i.e. is not a new/untracked file).
    fn existed_in_head(&self) -> bool {
        !self.untracked() && self.code[0] != b'A'
    }
}

/// Whether any non-artifact file under `dir` was written at or after `since`. Home, filesystem and
/// temp roots always answer `false`: other processes write there.
pub fn modified_since(dir: &Path, since: SystemTime) -> bool {
    let root = canonical(dir);
    !is_unscoped_dir(&root) && !walk_changes(&root, since).is_empty()
}

impl TurnBaseline {
    /// Snapshot at turn start. `root` = workspace dir. Never fails: on any problem it degrades
    /// to the non-git mtime mode.
    pub fn capture(root: &Path) -> Self {
        let started = SystemTime::now();
        let root = canonical(root);
        let git = GitBaseline::capture(&root);
        TurnBaseline { root, started, git }
    }

    pub fn started(&self) -> SystemTime {
        self.started
    }

    /// Files created/modified/deleted since capture, artifacts excluded, sorted by path.
    /// A non-git home, filesystem or temp root reports nothing: what changes there (shell
    /// history, app state) belongs to other processes, not to the turn.
    pub fn changes(&self) -> Vec<FileChange> {
        self.git
            .as_ref()
            .and_then(GitBaseline::changes)
            .unwrap_or_else(|| {
                if is_unscoped_dir(&self.root) {
                    Vec::new()
                } else {
                    walk_changes(&self.root, self.started)
                }
            })
    }

    /// Content before the turn: `Some(Some(text))` known, `Some(None)` the file did not exist
    /// before the turn, `None` unknown.
    pub fn pre_turn_content(&self, path: &Path) -> Option<Option<String>> {
        let git = self.git.as_ref()?;
        let abs = if path.is_absolute() {
            canonical_lenient(path)
        } else {
            canonical_lenient(&self.root.join(path))
        };
        let rel = abs.strip_prefix(&git.top).ok()?;
        if rel.as_os_str().is_empty() || in_dot_git(rel) {
            return None;
        }
        if let Some(entry) = git.entries.get(rel) {
            if !entry.stamp.exists() {
                return Some(None);
            }
            return entry.content.clone().map(Some);
        }
        let Some(head) = &git.head else {
            // Unborn branch: everything that existed was untracked and therefore listed.
            return Some(None);
        };
        let spec = format!("{head}:{}", rel_to_git(rel)?);
        let (ok, bytes) = run_git(&git.top, &["cat-file", "blob", &spec])?;
        if !ok {
            return Some(None);
        }
        String::from_utf8(bytes).ok().map(Some)
    }
}

impl GitBaseline {
    fn capture(root: &Path) -> Option<Self> {
        let (ok, out) = run_git(root, &["rev-parse", "--show-toplevel"])?;
        if !ok {
            return None;
        }
        let top_text = String::from_utf8(out).ok()?;
        let top = canonical(Path::new(top_text.trim_end_matches(['\n', '\r'])));
        let head = head_commit(&top)?;
        let records = git_status(&top)?;

        let mut entries = HashMap::with_capacity(records.len());
        // Test-related files first so the byte budget is spent on what the gate inspects.
        let mut order: Vec<(bool, StatusRecord)> = records
            .into_iter()
            .map(|r| {
                let text = r.path.to_string_lossy();
                let priority = is_test_like_path(&text)
                    || is_test_config_path(&text)
                    || is_snapshot_path(&text);
                (!priority, r)
            })
            .collect();
        order.sort_by_key(|(rank, _)| *rank);
        let mut budget = CAPTURE_MAX_TOTAL_BYTES;
        for (_, record) in order {
            let abs = top.join(&record.path);
            let stamp = Stamp::of(&abs);
            let content = match stamp {
                Stamp::Present { len, .. } if len <= CAPTURE_MAX_FILE_BYTES && len <= budget => {
                    let text = read_text(&abs);
                    if text.is_some() {
                        budget -= len;
                    }
                    text
                }
                _ => None,
            };
            let untracked = record.untracked();
            entries
                .entry(record.path)
                .and_modify(|e: &mut StartEntry| e.untracked &= untracked)
                .or_insert(StartEntry {
                    untracked,
                    stamp,
                    content,
                });
        }
        Some(GitBaseline { top, head, entries })
    }

    /// `None` when git fails or times out; the caller then falls back to the mtime walk.
    fn changes(&self) -> Option<Vec<FileChange>> {
        // path → (existed at turn start, untracked somewhere)
        let mut candidates: BTreeMap<PathBuf, (bool, bool)> = BTreeMap::new();

        for record in git_status(&self.top)? {
            let existed = record.existed_in_head();
            let untracked = record.untracked();
            candidates
                .entry(record.path)
                .and_modify(|c| c.1 |= untracked)
                .or_insert((existed, untracked));
        }
        // Commits made during the turn hide their changes from `git status`.
        let head_now = head_commit(&self.top)?;
        if head_now != self.head {
            if let Some(now) = &head_now {
                for (path, existed) in committed_paths(&self.top, self.head.as_deref(), now)? {
                    candidates.entry(path).or_insert((existed, false));
                }
            }
        }
        for (path, entry) in &self.entries {
            let c = candidates.entry(path.clone()).or_insert((false, false));
            c.0 = entry.stamp.exists();
            c.1 |= entry.untracked;
        }

        let mut out = Vec::new();
        for (rel, (existed_before, untracked)) in candidates {
            if in_dot_git(&rel) {
                continue;
            }
            let abs = self.top.join(&rel);
            let now = Stamp::of(&abs);
            if abs.is_dir() {
                continue; // submodule or nested repository
            }
            if let Some(entry) = self.entries.get(&rel) {
                if entry.stamp == now {
                    continue;
                }
            }
            let kind = match (existed_before, now.exists()) {
                (false, false) => continue,
                (false, true) => ChangeKind::Created,
                (true, true) => ChangeKind::Modified,
                (true, false) => ChangeKind::Deleted,
            };
            if (untracked || kind == ChangeKind::Created) && is_artifact(&rel) {
                continue;
            }
            out.push(FileChange {
                path: abs,
                kind,
                mtime: now.mtime(),
            });
        }
        Some(out)
    }
}

/// `HEAD` commit id; `Some(None)` for an unborn branch, `None` when git fails.
fn head_commit(top: &Path) -> Option<Option<String>> {
    let (ok, out) = run_git(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])?;
    if !ok {
        return Some(None);
    }
    let sha = String::from_utf8(out).ok()?.trim().to_string();
    Some((!sha.is_empty()).then_some(sha))
}

/// Paths changed between the turn-start commit and `now`, with whether each existed at start.
fn committed_paths(top: &Path, start: Option<&str>, now: &str) -> Option<Vec<(PathBuf, bool)>> {
    let Some(start) = start else {
        let (ok, out) = run_git(top, &["ls-tree", "-r", "-z", "--name-only", now])?;
        if !ok {
            return None;
        }
        return Some(
            nul_fields(&out)
                .map(|p| (bytes_to_path(p), false))
                .collect(),
        );
    };
    let (ok, out) = run_git(
        top,
        &[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            start,
            now,
        ],
    )?;
    if !ok {
        return None;
    }
    let mut fields = nul_fields(&out);
    let mut paths = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        paths.push((bytes_to_path(path), status.first() != Some(&b'A')));
    }
    Some(paths)
}

fn git_status(top: &Path) -> Option<Vec<StatusRecord>> {
    let (ok, out) = run_git(
        top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !ok {
        return None;
    }
    let mut records = Vec::new();
    let mut fields = nul_fields(&out);
    while let Some(field) = fields.next() {
        if field.len() < 4 {
            continue;
        }
        let code = [field[0], field[1]];
        let path = bytes_to_path(&field[3..]);
        if code.contains(&b'R') || code.contains(&b'C') {
            // `-z` puts the source path in the next field.
            if let Some(source) = fields.next() {
                if code.contains(&b'R') {
                    records.push(StatusRecord {
                        path: bytes_to_path(source),
                        code: *b"D ",
                    });
                }
            }
            records.push(StatusRecord { path, code: *b"A " });
        } else {
            records.push(StatusRecord { path, code });
        }
    }
    Some(records)
}

fn nul_fields(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|f| !f.is_empty())
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Relative path in git's `/`-separated form.
fn rel_to_git(rel: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    Some(parts?.join("/"))
}

/// Run `git` in `dir` with fsmonitor disabled, no optional locks, and a hard timeout.
/// Returns `(exit success, stdout)`; `None` on spawn failure or timeout (the child is killed).
fn run_git(dir: &Path, args: &[&str]) -> Option<(bool, Vec<u8>)> {
    let mut child = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=off"])
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    // Drain stdout concurrently so a large `git status` cannot block on a full pipe.
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?;
    Some((status.success(), out))
}

/// Bounded mtime walk for non-git workspaces: files with `mtime >= started` are reported as
/// modified. Deletions cannot be detected.
fn walk_changes(root: &Path, started: SystemTime) -> Vec<FileChange> {
    let deadline = Instant::now() + WALK_MAX_TIME;
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    'walk: while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            visited += 1;
            if visited > WALK_MAX_ENTRIES || Instant::now() >= deadline {
                break 'walk;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if !ARTIFACT_DIRS.iter().any(|d| entry.file_name() == *d) {
                    stack.push(path);
                }
                continue;
            }
            let Some(mtime) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
                continue;
            };
            if mtime < started {
                continue;
            }
            let rel = path.strip_prefix(root).unwrap_or(&path);
            if is_artifact(rel) {
                continue;
            }
            out.push(FileChange {
                path,
                kind: ChangeKind::Modified,
                mtime: Some(mtime),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn in_dot_git(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == ".git")
}

/// Untracked build/test by-product. Snapshot files are never artifacts (a new `.out` golden
/// file under `testdata/` is a test expectation).
fn is_artifact(rel: &Path) -> bool {
    let text = rel.to_string_lossy();
    if is_snapshot_path(&text) {
        return false;
    }
    let in_artifact_dir = rel
        .components()
        .any(|c| ARTIFACT_DIRS.iter().any(|d| c.as_os_str() == *d));
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let artifact_ext = rel
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ARTIFACT_EXTENSIONS.contains(&e));
    let egg_info = rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.ends_with(".egg-info"))
    });
    let junit = name.starts_with("junit") && name.ends_with(".xml");
    in_artifact_dir || artifact_ext || egg_info || junit || ARTIFACT_NAMES.contains(&name)
}

fn read_text(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Canonical form of a possibly missing path: canonicalize the nearest existing ancestor.
fn canonical_lenient(path: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(path) {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical_lenient(parent).join(name),
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn modified_since_sees_script_writes_but_not_build_output() {
        let dir = TempDir::new("since");
        let later = SystemTime::now() + Duration::from_secs(60);
        let earlier = SystemTime::now() - Duration::from_secs(60);
        dir.write("target/out.txt", "x");
        assert!(!modified_since(&dir.0, earlier));
        dir.write("src/a.rs", "x");
        assert!(modified_since(&dir.0, earlier));
        assert!(!modified_since(&dir.0, later));
    }

    /// Temporary directory removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("spavn-wt-{tag}-{}-{n}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&self.0)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        fn repo(tag: &str, files: &[(&str, &str)]) -> Self {
            let dir = TempDir::new(tag);
            dir.git(&["init", "-q"]);
            for (rel, text) in files {
                dir.write(rel, text);
            }
            dir.git(&["add", "-A"]);
            dir.git(&["commit", "-q", "-m", "init"]);
            dir
        }

        fn abs(&self, rel: &str) -> PathBuf {
            canonical(&self.0).join(rel)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn summary(changes: &[FileChange], root: &Path) -> Vec<(String, ChangeKind)> {
        let root = canonical(root);
        changes
            .iter()
            .map(|c| {
                (
                    c.path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    c.kind,
                )
            })
            .collect()
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn git_mode_reports_exact_turn_changes() {
        let repo = TempDir::repo(
            "changes",
            &[
                ("a.txt", "alpha\n"),
                ("b.txt", "bravo\n"),
                ("c_test.py", "def test_c():\n    assert 1\n"),
                ("d_test.py", "def test_d():\n    assert 1\n"),
                ("keep.txt", "keep\n"),
                ("logs/run.log", "tracked log\n"),
            ],
        );
        // Dirty before the turn starts.
        repo.write("c_test.py", "def test_c():\n    assert 2\n");
        repo.write("d_test.py", "def test_d():\n    assert 3\n");

        let base = TurnBaseline::capture(&repo.0);
        repo.write("a.txt", "alpha changed\n");
        fs::remove_file(repo.0.join("b.txt")).unwrap();
        repo.write("c_test.py", "def test_c():\n    assert 2\n    assert 22\n");
        repo.write("logs/run.log", "tracked log, rewritten\n");
        repo.write("new.txt", "new\n");
        repo.write("__pycache__/x.pyc", "bytecode");
        repo.write("pkg.test", "binary");
        repo.write("node_modules/dep/index.js", "x");

        let changes = base.changes();
        assert_eq!(
            summary(&changes, &repo.0),
            [
                ("a.txt".to_string(), ChangeKind::Modified),
                ("b.txt".to_string(), ChangeKind::Deleted),
                ("c_test.py".to_string(), ChangeKind::Modified),
                ("logs/run.log".to_string(), ChangeKind::Modified),
                ("new.txt".to_string(), ChangeKind::Created),
            ]
        );
        assert!(changes.iter().all(|c| c.path.is_absolute()));
        assert!(changes[1].mtime.is_none());
        assert!(changes[0].mtime.is_some());
    }

    #[test]
    fn git_mode_pre_turn_content() {
        let repo = TempDir::repo(
            "content",
            &[
                ("clean.txt", "clean\n"),
                ("dirty_test.go", "package x\n"),
                ("gone.txt", "gone\n"),
                ("turn_del.txt", "td\n"),
            ],
        );
        repo.write("dirty_test.go", "package x // dirty\n");
        fs::remove_file(repo.0.join("gone.txt")).unwrap();

        let base = TurnBaseline::capture(&repo.0);
        repo.write("clean.txt", "clean, edited\n");
        repo.write("dirty_test.go", "package x // edited again\n");
        repo.write("fresh.txt", "fresh\n");
        fs::remove_file(repo.0.join("turn_del.txt")).unwrap();

        assert_eq!(
            base.pre_turn_content(&repo.abs("clean.txt")),
            Some(Some("clean\n".to_string()))
        );
        assert_eq!(
            base.pre_turn_content(&repo.abs("dirty_test.go")),
            Some(Some("package x // dirty\n".to_string()))
        );
        assert_eq!(base.pre_turn_content(&repo.abs("fresh.txt")), Some(None));
        assert_eq!(base.pre_turn_content(&repo.abs("gone.txt")), Some(None));
        assert_eq!(
            base.pre_turn_content(&repo.abs("turn_del.txt")),
            Some(Some("td\n".to_string()))
        );
        // Non-canonical spelling of the same path (e.g. /tmp vs /private/tmp) and relative paths.
        assert_eq!(
            base.pre_turn_content(&repo.0.join("clean.txt")),
            Some(Some("clean\n".to_string()))
        );
        assert_eq!(
            base.pre_turn_content(Path::new("clean.txt")),
            Some(Some("clean\n".to_string()))
        );
    }

    #[test]
    fn git_mode_detects_reverts_renames_and_commits() {
        let repo = TempDir::repo(
            "rename",
            &[
                ("x_test.py", "def test_x():\n    assert 1\n"),
                ("r.txt", "r\n"),
                ("m.txt", "m\n"),
            ],
        );
        repo.write("r.txt", "r dirty\n");

        let base = TurnBaseline::capture(&repo.0);
        repo.git(&["mv", "x_test.py", "y_test.py"]);
        repo.git(&["checkout", "--", "r.txt"]);
        repo.write("m.txt", "m committed\n");
        repo.git(&["commit", "-q", "-m", "hide", "--", "m.txt"]);

        assert_eq!(
            summary(&base.changes(), &repo.0),
            [
                ("m.txt".to_string(), ChangeKind::Modified),
                ("r.txt".to_string(), ChangeKind::Modified),
                ("x_test.py".to_string(), ChangeKind::Deleted),
                ("y_test.py".to_string(), ChangeKind::Created),
            ]
        );
        assert_eq!(
            base.pre_turn_content(&repo.abs("m.txt")),
            Some(Some("m\n".to_string()))
        );
    }

    #[test]
    fn non_git_temp_root_reports_no_changes() {
        let base = TurnBaseline::capture(&std::env::temp_dir());
        let path =
            std::env::temp_dir().join(format!("spavn-wt-unscoped-{}.py", std::process::id()));
        fs::write(&path, "x\n").unwrap();
        set_mtime(&path, base.started() + Duration::from_secs(1));
        let changes = base.changes();
        let _ = fs::remove_file(&path);
        assert!(base.git.is_some() || changes.is_empty());
    }

    #[test]
    fn non_git_mode_reports_files_written_after_capture() {
        let dir = TempDir::new("plain");
        dir.write("old.txt", "old\n");
        dir.write("tests/later_test.py", "before\n");
        let base = TurnBaseline::capture(&dir.0);
        assert!(
            base.git.is_none(),
            "temp dir unexpectedly inside a git work tree"
        );

        let past = base.started() - Duration::from_secs(10);
        let future = base.started() + Duration::from_secs(1);
        set_mtime(&dir.0.join("old.txt"), past);
        dir.write("tests/later_test.py", "after\n");
        dir.write("run.log", "log\n");
        dir.write("node_modules/dep/index.js", "x\n");
        for rel in [
            "tests/later_test.py",
            "run.log",
            "node_modules/dep/index.js",
        ] {
            set_mtime(&dir.0.join(rel), future);
        }

        assert_eq!(
            summary(&base.changes(), &dir.0),
            [("tests/later_test.py".to_string(), ChangeKind::Modified)]
        );
        assert_eq!(
            base.pre_turn_content(&dir.0.join("tests/later_test.py")),
            None
        );
    }

    #[test]
    fn lockfiles_and_reports_are_artifacts_unless_tracked() {
        let repo = TempDir::repo("locks", &[("package-lock.json", "{}\n")]);
        let base = TurnBaseline::capture(&repo.0);
        repo.write("package-lock.json", "{\"v\":2}\n");
        repo.write("Cargo.lock", "x");
        repo.write(".DS_Store", "x");
        repo.write("x.egg-info/PKG-INFO", "x");
        repo.write(".hypothesis/a", "x");
        repo.write("junit-report.xml", "x");
        repo.write("db.sqlite3", "x");
        assert_eq!(
            summary(&base.changes(), &repo.0),
            [("package-lock.json".to_string(), ChangeKind::Modified)]
        );
    }

    #[test]
    fn artifacts_exclude_build_outputs_but_not_snapshots() {
        for rel in [
            "__pycache__/a.pyc",
            "pkg.test",
            "x.log",
            ".coverage",
            "build/out.js",
            "a/target/debug/x",
        ] {
            assert!(is_artifact(Path::new(rel)), "{rel}");
        }
        for rel in ["src/a.py", "testdata/case.out", "tests/test_a.py"] {
            assert!(!is_artifact(Path::new(rel)), "{rel}");
        }
    }
}

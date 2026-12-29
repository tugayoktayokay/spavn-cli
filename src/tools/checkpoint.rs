//! `checkpoint` / `rewind` tools: workspace snapshots via tar, stored per project under
//! `~/.spavn/checkpoints/<name>-<path hash>/`. `rewind` unpacks the requested snapshot into a
//! staging directory, swaps it in (preserving `.git`, `.spavn`, `target`, `node_modules`) and
//! archives the replaced files as a safety checkpoint. Every step is journaled in staging, so the
//! next `checkpoint` or `rewind` undoes or completes one that was killed halfway. The replaced
//! files themselves stay in `.spavn/rewind-previous` until the next rewind.

use super::*;

/// Top-level entries that are neither archived nor touched by a rewind.
const PRESERVED: [&str; 4] = [".git", ".spavn", "target", "node_modules"];
const ARCHIVE_EXT: &str = ".tar.gz";
const SAFETY_PREFIX: &str = "pre-rewind-";
const LEGACY_PREFIX: &str = "legacy:";

fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Keyed by the full path: two projects that share a directory name must never see each other's
/// snapshots, or a rewind would replace one project with the other.
fn checkpoints_dir(root: &Path) -> PathBuf {
    let real = real_path(root).to_string_lossy().into_owned();
    crate::config::spavn_dir().join("checkpoints").join(format!(
        "{}-{:016x}",
        crate::spavn_engine::project_slug(&real),
        fnv1a_hash64(real.as_bytes())
    ))
}

/// Pre-hash location, keyed by directory name only. Its archives may belong to another project of
/// the same name, so they are listed but only ever used through an explicit `legacy:<id>`.
fn legacy_checkpoints_dir(root: &Path) -> PathBuf {
    crate::config::spavn_dir()
        .join("checkpoints")
        .join(crate::spavn_engine::project_slug(&root.to_string_lossy()))
}

/// Refuses roots a snapshot must never replace: the home directory, anything above it, and any
/// directory that holds SPAVN's own state (including the checkpoints themselves).
fn check_root(root: &Path) -> Result<(), String> {
    let real = real_path(root);
    if !home_dir().is_absolute() {
        return Err("refused: the home directory is unknown (HOME is unset)".to_string());
    }
    let holds = |p: PathBuf| real_path(&p).starts_with(&real);
    if holds(home_dir()) || holds(crate::config::spavn_dir()) {
        return Err(format!(
            "refused: {} is or contains the home/SPAVN directory; run this inside a project",
            real.display()
        ));
    }
    Ok(())
}

/// The counter keeps ids unique: the macOS clock only ticks in microseconds, so two threads can
/// read the same time.
fn stamp_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("cp-{}-{seq}", now_nanos())
}

fn nanos(time: std::time::SystemTime) -> u128 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    nanos(std::time::SystemTime::now())
}

/// Sidecar with the creation time: a copied or restored archive gets a new mtime.
fn created_path(archive: &Path) -> PathBuf {
    archive.with_file_name(format!("{}.created", archive_id(archive)))
}

fn run_tar(cmd: &mut Command) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("tar unavailable: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "tar failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Top-level entries of `root` that belong in a checkpoint. They are named to tar one by one because
/// bsdtar (macOS, Windows) applies `--exclude=./target` at every depth, which silently dropped
/// `src/target` or a vendored repository's `.git` from the archive.
fn checkpoint_entries(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|e| format!("read workspace: {e}"))? {
        let name = entry
            .map_err(|e| format!("read workspace: {e}"))?
            .file_name();
        if !PRESERVED.iter().any(|p| name == *p) {
            entries.push(Path::new(".").join(name));
        }
    }
    if entries.is_empty() {
        return Err("nothing to archive: the workspace is empty".to_string());
    }
    Ok(entries)
}

/// Flags for the fastest gzip level. The default level took more than twice as long on a real 8 GB
/// workspace for an archive only about 10% smaller.
fn fast_gzip_args() -> &'static [&'static str] {
    static ARGS: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();
    ARGS.get_or_init(|| {
        let version = Command::new("tar").arg("--version").output();
        let version = version.map(|o| o.stdout).unwrap_or_default();
        let version = String::from_utf8_lossy(&version);
        if version.contains("bsdtar") {
            &["-z", "--options", "gzip:compression-level=1"]
        } else if version.contains("GNU tar") {
            &["-I", "gzip -1"]
        } else {
            &["-z"]
        }
    })
}

/// Names `entries` to tar. A list file has no length limit and takes any file name literally.
#[cfg(unix)]
fn add_entries(cmd: &mut Command, entries: &[PathBuf], list: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in entries {
        names.extend_from_slice(entry.as_os_str().as_bytes());
        names.push(0);
    }
    std::fs::write(list, names)?;
    cmd.arg("--null").arg("-T").arg(list);
    Ok(())
}

#[cfg(not(unix))]
fn add_entries(cmd: &mut Command, entries: &[PathBuf], _list: &Path) -> std::io::Result<()> {
    cmd.args(entries);
    Ok(())
}

/// Archives `entries` of `root`. Writes to a temporary name and never replaces an existing archive.
fn create_archive(
    root: &Path,
    entries: &[PathBuf],
    dir: &Path,
    id: &str,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("checkpoint dir: {e}"))?;
    crate::config::set_owner_only_mode(dir, 0o700);
    let archive = dir.join(format!("{id}{ARCHIVE_EXT}"));
    if archive.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", archive.display()));
    }
    let partial = dir.join(format!("{id}.{}.partial", stamp_id()));
    let mut cmd = Command::new("tar");
    cmd.args(fast_gzip_args());
    cmd.arg("-cf").arg(&partial).arg("-C").arg(root);
    let list = dir.join(format!("{id}.{}.list.partial", stamp_id()));
    let archived = add_entries(&mut cmd, entries, &list)
        .map_err(|e| format!("checkpoint list: {e}"))
        .and_then(|()| run_tar(&mut cmd));
    let _ = std::fs::remove_file(&list);
    let result = archived.and_then(|()| {
        crate::config::set_owner_only_mode(&partial, 0o600);
        // On disk before a rewind deletes the originals. Windows needs write access to flush.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .and_then(|f| f.sync_all())
            .and_then(|()| std::fs::write(created_path(&archive), now_nanos().to_string()))
            .and_then(|()| rename_new(&partial, &archive))
            .map(|()| sync_dir(dir))
            .map_err(|e| format!("checkpoint save: {e}"))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    Ok(archive)
}

/// Persists a rename: without it a crash can bring the archive back under its `.partial` name.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn archive_id(path: &Path) -> &str {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.strip_suffix(ARCHIVE_EXT).unwrap_or(n))
        .unwrap_or("?")
}

/// Archives in `dir`, oldest first.
fn list_archives(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(u128, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.to_string_lossy().ends_with(ARCHIVE_EXT))
        .map(|p| {
            let created = std::fs::read_to_string(created_path(&p))
                .ok()
                .and_then(|text| text.trim().parse().ok());
            let modified = || {
                std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .map(nanos)
                    .unwrap_or(0)
            };
            (created.unwrap_or_else(modified), p)
        })
        .collect();
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

fn exact_archive(root: &Path, id: &str) -> Option<PathBuf> {
    let (dir, id) = match id.strip_prefix(LEGACY_PREFIX) {
        Some(legacy) => (legacy_checkpoints_dir(root), legacy),
        None => (checkpoints_dir(root), id),
    };
    list_archives(&dir)
        .into_iter()
        .find(|p| archive_id(p) == id)
}

/// Empty/`latest` means the newest checkpoint the user made: safety snapshots are skipped, or a
/// second `rewind` would undo the first. Otherwise an exact id wins over a unique substring.
fn resolve_archive(root: &Path, id: &str) -> Result<PathBuf, String> {
    let archives = list_archives(&checkpoints_dir(root));
    let want = id.trim();
    if want.is_empty() || want.eq_ignore_ascii_case("latest") {
        return archives
            .into_iter()
            .rev()
            .find(|p| !archive_id(p).starts_with(SAFETY_PREFIX))
            .ok_or_else(|| "no checkpoint for this project; `list` shows any others".to_string());
    }
    if let Some(p) = exact_archive(root, want) {
        return Ok(p);
    }
    let matches: Vec<&PathBuf> = archives
        .iter()
        .filter(|p| archive_id(p).contains(want))
        .collect();
    match matches.as_slice() {
        [] => Err(format!("no checkpoint matching `{want}`")),
        [one] => Ok(one.to_path_buf()),
        many => Err(format!(
            "`{want}` is ambiguous: {}",
            many.iter()
                .map(|p| archive_id(p))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Rename that refuses to replace something already at `to` (plain `rename` overwrites silently).
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    #[cfg(target_os = "macos")]
    if let Some(done) = rename_exclusive(from, to) {
        return done;
    }
    std::fs::rename(from, to)
}

/// Atomic form of the check above, so a file saved in between is not replaced either.
/// `None` when the filesystem does not support it.
#[cfg(target_os = "macos")]
fn rename_exclusive(from: &Path, to: &Path) -> Option<std::io::Result<()>> {
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn renamex_np(
            from: *const std::ffi::c_char,
            to: *const std::ffi::c_char,
            flags: std::ffi::c_uint,
        ) -> i32;
    }
    const RENAME_EXCL: std::ffi::c_uint = 4;
    const ENOTSUP: i32 = 45;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes()).ok()?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes()).ok()?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        return Some(Ok(()));
    }
    let err = std::io::Error::last_os_error();
    (err.raw_os_error() != Some(ENOTSUP)).then_some(Err(err))
}

/// Flushes the unpacked snapshot before the rewind commits to it.
fn sync_filesystems() {
    #[cfg(unix)]
    {
        extern "C" {
            fn sync();
        }
        // SAFETY: takes no arguments and cannot fail.
        unsafe { sync() }
    }
}

/// Names of the non-preserved top-level entries of `dir`, sorted.
fn entry_names(dir: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if !PRESERVED.iter().any(|p| name == *p) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn move_entries(from: &Path, to: &Path) -> std::io::Result<()> {
    for name in entry_names(from)? {
        rename_new(&from.join(&name), &to.join(&name))?;
    }
    Ok(())
}

/// Deletes a tree even when it holds read-only directories (a Go module cache, for one).
fn force_remove(path: &Path) -> std::io::Result<()> {
    if std::fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    make_writable(path);
    std::fs::remove_dir_all(path)
}

#[cfg_attr(not(unix), allow(clippy::permissions_set_readonly_false))]
fn make_writable(path: &Path) {
    let Ok(meta) = path.symlink_metadata() else {
        return;
    };
    #[cfg(unix)]
    if meta.is_dir() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            make_writable(&entry.path());
        }
    }
}

/// `.spavn/rewind-previous` and whatever an earlier cleanup could not finish deleting.
fn leftover_dirs(root: &Path) -> Vec<PathBuf> {
    let state = root.join(".spavn");
    std::fs::read_dir(state)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name == "rewind-previous" || name.starts_with("rewind-trash-")
        })
        .map(|e| e.path())
        .collect()
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Held for the whole of a `checkpoint` or `rewind`. The OS releases it when the process dies, so
/// staging found while holding it always belongs to a rewind that was killed.
struct WorkspaceLock {
    _file: std::fs::File,
}

impl WorkspaceLock {
    fn acquire(root: &Path) -> Result<Self, String> {
        let dir = checkpoints_dir(root);
        std::fs::create_dir_all(&dir).map_err(|e| format!("checkpoint dir: {e}"))?;
        crate::config::set_owner_only_mode(&dir, 0o700);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0); // a second open fails for as long as this handle lives
        }
        let busy = |e: std::io::Error| {
            format!("another checkpoint or rewind is running in this workspace ({e})")
        };
        let file = options.open(dir.join("lock")).map_err(busy)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            // A process another thread is forking holds a copy of this descriptor until its
            // exec, so a lock that looks taken is retried before it is believed.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            // SAFETY: plain syscall on a descriptor that `file` keeps open.
            while unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
                if std::time::Instant::now() >= deadline {
                    return Err(busy(std::io::Error::last_os_error()));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // Nobody else can be writing here now, so these are leftovers of a killed run.
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|x| x == "partial") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(Self { _file: file })
    }
}

/// Marker: every original is in `old`, snapshot entries may be live.
const MOVED_OUT: &str = "moved-out";
/// Marker: the snapshot is live and the originals are archived. From here on, only go forward.
const COMMITTED: &str = "committed";

/// Working directory of the one rewind a workspace can have, and its journal.
struct Staging {
    /// Inside `.spavn`, so it shares the workspace's filesystem and is itself preserved.
    path: PathBuf,
}

impl Staging {
    fn at(root: &Path) -> Self {
        Self {
            path: root.join(".spavn").join("rewind-in-progress"),
        }
    }

    fn create(root: &Path) -> Result<Self, String> {
        let staging = Self::at(root);
        let made = std::fs::create_dir_all(root.join(".spavn"))
            .and_then(|()| std::fs::create_dir(&staging.path))
            .and_then(|()| std::fs::create_dir(staging.incoming()))
            .and_then(|()| std::fs::create_dir(staging.replaced()))
            // Kept after the rewind as `rewind-previous`; it must not show up in `git status`.
            .and_then(|()| std::fs::write(staging.path.join(".gitignore"), "*\n"));
        if let Err(e) = made {
            let _ = staging.discard();
            return Err(format!("staging: {e}"));
        }
        Ok(staging)
    }

    fn incoming(&self) -> PathBuf {
        self.path.join("new")
    }

    fn replaced(&self) -> PathBuf {
        self.path.join("old")
    }

    fn mark(&self, marker: &str) -> std::io::Result<()> {
        std::fs::File::create(self.path.join(marker))?.sync_all()
    }

    fn marked(&self, marker: &str) -> bool {
        exists(&self.path.join(marker))
    }

    fn discard(&self) -> std::io::Result<()> {
        // Another process with a different lock may still be moving originals in: never delete those.
        if let Err(e) = std::fs::remove_dir(self.replaced()) {
            if exists(&self.replaced()) {
                return Err(e);
            }
        }
        // `old` is gone or empty by now, so only the snapshot side can hold read-only trees.
        force_remove(&self.path)?;
        if let Some(state_dir) = self.path.parent() {
            let _ = std::fs::remove_dir(state_dir); // only succeeds when empty
        }
        Ok(())
    }

    /// Undoes a rewind that did not commit, and says what was done. Works from the directory
    /// contents alone and is repeatable, so it serves both a failed step and a killed process.
    /// `incoming` never regains an entry except here, so whatever it lacks relative to the list
    /// written by `swap` is live in the workspace.
    fn roll_back(&self, root: &Path) -> Result<String, String> {
        let mut stuck = 0usize;
        let was_live = self.marked(MOVED_OUT);
        if was_live {
            let names = self.path.join("names");
            for name in entry_names(&names).map_err(|e| self.needs_help(&e.to_string()))? {
                let (live, home) = (root.join(&name), self.incoming().join(&name));
                if !exists(&home) && exists(&live) && rename_new(&live, &home).is_err() {
                    stuck += 1;
                    continue;
                }
                // Handled: a repeated run must not take the restored original for this entry.
                let _ = std::fs::remove_file(names.join(&name));
            }
        }
        for name in entry_names(&self.replaced()).map_err(|e| self.needs_help(&e.to_string()))? {
            if rename_new(&self.replaced().join(&name), &root.join(&name)).is_err() {
                stuck += 1;
            }
        }
        if stuck > 0 {
            return Err(self.needs_help(&format!("{stuck} entries could not be moved back")));
        }
        if !was_live {
            let _ = self.discard();
            return Ok("workspace left unchanged".to_string());
        }
        // An editor may have saved into the live snapshot: set it aside, do not delete it.
        let aside = self
            .path
            .with_file_name(format!("rewind-discarded-{}", stamp_id()));
        std::fs::rename(&self.path, &aside)
            .map_err(|e| format!("original files restored, but cleanup failed: {e}"))?;
        Ok(format!(
            "original files restored. The snapshot, with any edit saved meanwhile, is in {}",
            aside.join("new").display()
        ))
    }

    fn needs_help(&self, what: &str) -> String {
        format!(
            "{what}. The originals are kept in {}; fix the cause (often a newer file in the way) \
             and run `rewind` or `checkpoint` again to finish",
            self.replaced().display()
        )
    }

    /// After the commit: nested repositories get their current `.git` back and the replaced files
    /// become `rewind-previous`, because a program that had one open may still be writing to it.
    ///
    /// `keep_displaced` is for a rewind that was killed after its commit: the `.git` found live
    /// there may hold commits made since, so it is set aside instead of discarded.
    fn finish(&self, root: &Path, keep_displaced: bool) -> std::io::Result<Option<PathBuf>> {
        let spare = self.path.join("snapshot-git");
        std::fs::create_dir_all(&spare)?;
        keep_nested_git(&self.replaced(), root, &spare, true)?;
        let state = root.join(".spavn");
        let mut aside = None;
        if keep_displaced && std::fs::read_dir(&spare)?.next().is_some() {
            let dest = state.join(format!("rewind-discarded-{}", stamp_id()));
            std::fs::rename(&spare, &dest)?;
            aside = Some(dest);
        }
        // Renamed away first, so a tree that cannot be deleted never blocks the next rewind.
        for old in leftover_dirs(root) {
            let trash = state.join(format!("rewind-trash-{}", stamp_id()));
            std::fs::rename(&old, &trash)?;
            let _ = force_remove(&trash);
        }
        std::fs::rename(&self.path, previous_dir(root))?;
        Ok(aside)
    }
}

fn previous_dir(root: &Path) -> PathBuf {
    root.join(".spavn").join("rewind-previous")
}

/// Moves each nested `.git` from `old` into the same directory of `live`, like the top-level one:
/// history is not rewound, so later commits survive. The snapshot's own copy goes to `spare`.
/// Repeatable: a `.git` that is no longer in `old` has already been handled.
fn keep_nested_git(old: &Path, live: &Path, spare: &Path, top: bool) -> std::io::Result<()> {
    for entry in std::fs::read_dir(old)? {
        let entry = entry?;
        let target = live.join(entry.file_name());
        if entry.file_name() == ".git" && !top {
            if exists(&target) {
                std::fs::rename(&target, spare.join(stamp_id()))?;
            }
            std::fs::rename(entry.path(), &target)?;
        } else if entry.file_type()?.is_dir() && target.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            keep_nested_git(&entry.path(), &target, spare, false)?;
        }
    }
    Ok(())
}

/// Finishes or undoes a rewind whose process was killed. Call with the workspace lock held.
fn recover(root: &Path) -> Result<Option<String>, String> {
    let staging = Staging::at(root);
    if !exists(&staging.path) {
        return Ok(None);
    }
    if staging.marked(COMMITTED) {
        let aside = staging
            .finish(root, true)
            .map_err(|e| format!("completing an interrupted rewind failed: {e}"))?;
        return Ok(Some(match aside {
            Some(dir) => format!(
                "an interrupted rewind was completed; nested repositories changed since had their \
                 newer .git set aside in {}",
                dir.display()
            ),
            None => "an interrupted rewind was completed".to_string(),
        }));
    }
    if !exists(&staging.replaced()) {
        let _ = staging.discard(); // killed while creating staging: nothing had moved
        return Ok(None);
    }
    let done = staging
        .roll_back(root)
        .map_err(|e| format!("undoing an interrupted rewind failed: {e}"))?;
    Ok(Some(format!("an interrupted rewind was undone: {done}")))
}

/// Swaps the unpacked snapshot in, then runs `keep`, which must secure the replaced files. If any
/// step fails everything is moved back. `between` runs between the two moves.
fn swap<T>(
    root: &Path,
    staging: &Staging,
    between: impl FnOnce(),
    keep: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let steps = || -> std::io::Result<()> {
        // Empty files, not a text list: any file name round-trips.
        let names = staging.path.join("names");
        std::fs::create_dir(&names)?;
        for name in entry_names(&staging.incoming())? {
            std::fs::File::create(names.join(name))?;
        }
        move_entries(root, &staging.replaced())?;
        staging.mark(MOVED_OUT)?;
        between();
        move_entries(&staging.incoming(), root)
    };
    steps()
        .map_err(|e| e.to_string())
        .and_then(|()| keep())
        .and_then(|kept| {
            sync_filesystems();
            let marked = staging.mark(COMMITTED);
            marked.map(|()| kept).map_err(|e| e.to_string())
        })
        .map_err(|e| {
            // A half-written marker must not turn the rollback into a commit.
            let _ = std::fs::remove_file(staging.path.join(COMMITTED));
            match staging.roll_back(root) {
                Ok(done) => format!("{e}; {done}"),
                Err(problem) => format!("{e}; {problem}"),
            }
        })
}

/// Unpack, swap, safety checkpoint. Returns the safety id and any notes for the user.
fn rewind_to(root: &Path, archive: &Path) -> Result<(String, Vec<String>), String> {
    let _lock = WorkspaceLock::acquire(root)?;
    let mut notes: Vec<String> = recover(root)?.into_iter().collect();
    // What recovery did must reach the user even when this rewind then fails.
    let recovered = notes.clone();
    let annotate = |e: String| {
        recovered
            .iter()
            .fold(e, |e, note| format!("{e}\nNote: {note}"))
    };
    let staging = Staging::create(root).map_err(annotate)?;
    let mut unpack = Command::new("tar");
    unpack.arg("-xzpf").arg(archive);
    if let Err(e) = run_tar(unpack.arg("-C").arg(staging.incoming())) {
        let _ = staging.discard();
        return Err(annotate(format!("{e}; workspace left unchanged")));
    }
    let safety_id =
        swap(root, &staging, || {}, || save_replaced(root, &staging)).map_err(annotate)?;
    notes.push(match staging.finish(root, false) {
        Ok(_) => format!(
            "the replaced files are also in {} until the next rewind (`checkpoint` op `clean` \
             removes them)",
            previous_dir(root).display()
        ),
        Err(e) => format!("cleanup is incomplete and will be retried next time: {e}"),
    });
    Ok((safety_id, notes))
}

/// Archives exactly the files about to be deleted. A snapshot taken before the swap would miss
/// anything saved while the archive was being unpacked.
fn save_replaced(root: &Path, staging: &Staging) -> Result<String, String> {
    let id = format!("{SAFETY_PREFIX}{}", stamp_id());
    create_archive(
        &staging.replaced(),
        &[PathBuf::from(".")],
        &checkpoints_dir(root),
        &id,
    )
    .map_err(|e| format!("safety checkpoint failed: {e}"))?;
    Ok(id)
}

pub(crate) fn exec_checkpoint(ctx: &mut ToolContext, args: &Value) -> String {
    let root = ctx.effective_workspace_cwd();
    let dir = checkpoints_dir(&root);
    let op = get_str_alias(args, &["op", "action", "command"])
        .trim()
        .to_ascii_lowercase();
    match op.as_str() {
        "" | "create" | "save" | "snapshot" => {
            let id = args
                .get("id")
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.replace(['/', '\\', ' ', ':'], "-"))
                .unwrap_or_else(stamp_id);
            if id.eq_ignore_ascii_case("latest") || id.starts_with(SAFETY_PREFIX) {
                return format!("checkpoint error: `{id}` is a reserved name.");
            }
            if exact_archive(&root, &id).is_some() {
                return format!(
                    "checkpoint error: `{id}` already exists; pick another id or delete it first."
                );
            }
            let save = || {
                check_root(&root)?;
                let _lock = WorkspaceLock::acquire(&root)?;
                let note = recover(&root)?;
                let made = checkpoint_entries(&root)
                    .and_then(|entries| create_archive(&root, &entries, &dir, &id));
                match (made, note) {
                    (Ok(path), note) => Ok((path, note)),
                    (Err(e), Some(note)) => Err(format!("{e}\nNote: {note}")),
                    (Err(e), None) => Err(e),
                }
            };
            match save() {
                Ok((p, note)) => format!(
                    "Checkpoint saved: {} ({}){}",
                    id,
                    p.display(),
                    note.map(|n| format!("\nNote: {n}")).unwrap_or_default()
                ),
                Err(e) => format!("checkpoint error: {e}"),
            }
        }
        "list" => {
            let mut out = String::from("Checkpoints:\n");
            let legacy = list_archives(&legacy_checkpoints_dir(&root));
            let current = list_archives(&dir);
            if current.is_empty() && legacy.is_empty() {
                return "No checkpoints for this project.".to_string();
            }
            for (items, prefix) in [(current, ""), (legacy, LEGACY_PREFIX)] {
                for p in items.iter().rev() {
                    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                    out.push_str(&format!("- {prefix}{} ({size} bytes)\n", archive_id(p)));
                }
            }
            if out.contains(LEGACY_PREFIX) {
                out.push_str(
                    "`legacy:` entries may belong to another project with this directory name.\n",
                );
            }
            out.trim_end().to_string()
        }
        "delete" | "rm" => {
            let id = get_str_alias(args, &["id", "name"]).trim();
            // Exact ids only: `latest` or a substring must never pick what gets destroyed.
            let deleted = exact_archive(&root, id)
                .ok_or_else(|| format!("delete needs an exact id from `list`, got `{id}`"))
                .and_then(|p| {
                    let _ = std::fs::remove_file(created_path(&p));
                    std::fs::remove_file(&p)
                        .map(|()| p)
                        .map_err(|e| e.to_string())
                });
            match deleted {
                Ok(p) => format!("Checkpoint deleted: {}", p.display()),
                Err(e) => format!("checkpoint error: {e}"),
            }
        }
        "clean" => {
            let clean = || {
                check_root(&root)?;
                let _lock = WorkspaceLock::acquire(&root)?;
                let found = leftover_dirs(&root);
                if found.is_empty() {
                    return Ok("Nothing to clean.".to_string());
                }
                for dir in &found {
                    force_remove(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                }
                let _ = std::fs::remove_dir(root.join(".spavn")); // only when empty
                Ok::<_, String>(format!("Removed {}", found[0].display()))
            };
            clean().unwrap_or_else(|e| format!("checkpoint error: {e}"))
        }
        other => {
            format!(
                "checkpoint error: unknown op `{other}`. Supported: create, list, delete, clean."
            )
        }
    }
}

pub(crate) fn exec_rewind(ctx: &mut ToolContext, args: &Value) -> String {
    let root = ctx.effective_workspace_cwd();
    let id = get_str_alias(args, &["id", "name", "checkpoint"]);
    let rewound = check_root(&root)
        .and_then(|()| resolve_archive(&root, id))
        .and_then(|archive| rewind_to(&root, &archive).map(|done| (archive, done)));
    let legacy_note = if id.trim().starts_with(LEGACY_PREFIX) {
        "\nNote: old-format archives made on macOS or Windows lack nested .git, .spavn, target and \
         node_modules directories; recover those from the safety checkpoint."
    } else {
        ""
    };
    match rewound {
        Ok((archive, (safety_id, notes))) => format!(
            "Rewound workspace to {} (safety checkpoint: {}){}{legacy_note}",
            archive_id(&archive),
            safety_id,
            notes
                .iter()
                .map(|n| format!("\nNote: {n}"))
                .collect::<String>()
        ),
        Err(e) => format!("rewind error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `f` with a private `SPAVN_HOME` and a workspace holding `a.txt` and `sub/b.txt`.
    fn with_workspace(f: impl FnOnce(&Path, &mut ToolContext)) {
        let base =
            std::env::temp_dir().join(format!("spavn-{}-{}", std::process::id(), stamp_id()));
        let root = base.join("one/app");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), "two\n").unwrap();
        crate::test_support::with_spavn_home(&base.join("state"), || {
            f(&root, &mut context(&root));
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    fn context(root: &Path) -> ToolContext {
        ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            root.to_path_buf(),
            crate::spavn_engine::AgentPhase::Code,
        )
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn save(ctx: &mut ToolContext, id: &str) {
        let out = exec_checkpoint(ctx, &json!({"op": "create", "id": id}));
        assert!(out.contains(&format!("Checkpoint saved: {id}")), "{out}");
    }

    fn assert_no_partial(dir: &Path) {
        let partial = |e: &std::fs::DirEntry| e.path().extension().is_some_and(|x| x == "partial");
        assert!(!std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .any(|e| partial(&e)));
    }

    fn save_legacy(root: &Path, id: &str) {
        let entries = checkpoint_entries(root).unwrap();
        create_archive(root, &entries, &legacy_checkpoints_dir(root), id).unwrap();
    }

    #[test]
    fn checkpoint_and_rewind_restore_workspace() {
        with_workspace(|root, ctx| {
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::write(root.join(".git/HEAD"), "before").unwrap();
            save(ctx, "test");
            std::fs::write(root.join(".git/HEAD"), "after").unwrap();
            std::fs::write(root.join("a.txt"), "changed\n").unwrap();
            std::fs::remove_file(root.join("sub/b.txt")).unwrap();
            std::fs::write(root.join("extra.txt"), "new\n").unwrap();
            let out = exec_rewind(ctx, &json!({"id": "test"}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert!(!out.contains("incomplete"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            assert_eq!(read(root.join(".git/HEAD")), "after");
            assert!(!root.join("extra.txt").exists());
            assert!(!Staging::at(root).path.exists(), "staging must be gone");
            // What was replaced stays at hand until `clean`.
            let previous = previous_dir(root);
            assert_eq!(read(previous.join("old/extra.txt")), "new\n");
            assert_eq!(read(previous.join(".gitignore")), "*\n");
            assert!(exec_checkpoint(ctx, &json!({"op": "clean"})).contains("Removed"));
            assert!(!previous.exists());
        });
    }

    #[test]
    fn a_corrupt_archive_leaves_the_workspace_untouched() {
        with_workspace(|root, ctx| {
            save(ctx, "bad");
            let archive = checkpoints_dir(root).join("bad.tar.gz");
            let bytes = std::fs::read(&archive).unwrap();
            std::fs::write(&archive, &bytes[..bytes.len() / 2]).unwrap();
            std::fs::write(root.join("a.txt"), "precious\n").unwrap();
            let out = exec_rewind(ctx, &json!({"id": "bad"}));
            assert!(out.contains("workspace left unchanged"), "{out}");
            assert_eq!(read(root.join("a.txt")), "precious\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            assert!(!root.join(".spavn").exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_safety_checkpoint_aborts_the_rewind() {
        use std::os::unix::fs::PermissionsExt;
        with_workspace(|root, ctx| {
            save(ctx, "good");
            std::fs::write(root.join("a.txt"), "precious\n").unwrap();
            let dir = checkpoints_dir(root);
            let locked = root.join("locked");
            std::fs::write(&locked, "x").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read(&locked).is_ok() {
                return; // running as root: permissions cannot make tar fail
            }
            let out = exec_rewind(ctx, &json!({"id": "good"}));
            assert!(out.contains("safety checkpoint failed"), "{out}");
            assert!(!Staging::at(root).path.exists(), "staging must be gone");
            assert_eq!(read(root.join("a.txt")), "precious\n");
            assert!(locked.exists());
            assert_eq!(list_archives(&dir).len(), 1);
            assert_no_partial(&dir);
        });
    }

    /// Staging holding a different `a.txt`, ready for `swap`.
    fn staged(root: &Path) -> Staging {
        let staging = Staging::create(root).unwrap();
        std::fs::write(staging.incoming().join("a.txt"), "snapshot\n").unwrap();
        staging
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_after_some_moves_is_rolled_back() {
        use std::os::unix::fs::PermissionsExt;
        with_workspace(|root, _| {
            let staging = staged(root);
            let sub = root.join("sub");
            let set = |mode| {
                std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            // Moving a directory to another parent needs write access to it. Entries move in name
            // order, so `a.txt` is already out when `sub` fails.
            set(0o555);
            if std::fs::write(sub.join("probe"), "").is_ok() {
                set(0o755);
                return; // running as root
            }
            let unreachable = || panic!("must fail during the first move");
            let err = swap(root, &staging, unreachable, || Ok(())).unwrap_err();
            set(0o755);
            assert!(err.contains("workspace left unchanged"), "{err}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            assert!(!root.join(".spavn").exists());
        });
    }

    #[test]
    fn a_file_written_during_the_swap_survives_and_so_does_the_original() {
        with_workspace(|root, _| {
            let staging = staged(root);
            let write_late = || {
                assert!(!root.join("a.txt").exists(), "originals are out by now");
                std::fs::write(root.join("a.txt"), "concurrent\n").unwrap();
            };
            let err = swap(root, &staging, write_late, || Ok(())).unwrap_err();
            assert!(err.contains("1 entries could not be moved back"), "{err}");
            assert_eq!(read(root.join("a.txt")), "concurrent\n");
            assert_eq!(read(staging.replaced().join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
        });
    }

    #[test]
    fn the_safety_checkpoint_holds_edits_made_after_unpacking() {
        with_workspace(|root, ctx| {
            let staging = staged(root);
            std::fs::write(root.join("a.txt"), "late edit\n").unwrap();
            let id = swap(root, &staging, || {}, || save_replaced(root, &staging)).unwrap();
            staging.finish(root, false).unwrap();
            assert_eq!(read(root.join("a.txt")), "snapshot\n");
            let out = exec_rewind(ctx, &json!({"id": id}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_eq!(read(root.join("a.txt")), "late edit\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
        });
    }

    #[test]
    fn nested_directories_named_like_preserved_ones_survive() {
        with_workspace(|root, ctx| {
            let nested = [
                "src/target/mod.rs",
                "vendor/lib/.spavn/x",
                "pkg/node_modules/x",
            ];
            let write_all = |text: &str| {
                for path in nested {
                    let path = root.join(path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, text).unwrap();
                }
            };
            let assert_all = |text: &str| {
                for path in nested {
                    assert_eq!(read(root.join(path)), text, "{path}");
                }
            };
            write_all("first");
            save(ctx, "nested");
            write_all("second");
            let out = exec_rewind(ctx, &json!({"id": "nested"}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_all("first");
            // The safety checkpoint must hold them too: it is the only copy of what was replaced.
            let out = exec_rewind(ctx, &json!({"id": SAFETY_PREFIX}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_all("second");
        });
    }

    #[test]
    fn an_edit_saved_before_a_failed_safety_checkpoint_is_kept() {
        with_workspace(|root, _| {
            let staging = staged(root);
            let fail_late = || -> Result<(), String> {
                std::fs::write(root.join("a.txt"), "late edit\n").unwrap();
                Err("disk full".to_string())
            };
            let err = swap(root, &staging, || {}, fail_late).unwrap_err();
            assert!(err.contains("rewind-discarded-"), "{err}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert!(!staging.path.exists());
            let aside = std::fs::read_dir(root.join(".spavn"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(read(aside.join("new/a.txt")), "late edit\n");
        });
    }

    #[test]
    fn an_id_that_looks_like_an_archive_name_is_not_replaced() {
        with_workspace(|root, ctx| {
            save(ctx, "foo.tar.gz");
            let out = exec_checkpoint(ctx, &json!({"op": "create", "id": "foo.tar.gz"}));
            assert!(out.contains("already exists"), "{out}");
            let dir = checkpoints_dir(root);
            let entries = checkpoint_entries(root).unwrap();
            assert!(create_archive(root, &entries, &dir, "foo.tar.gz").is_err());
            assert_eq!(list_archives(&dir).len(), 1);
            assert_no_partial(&dir);
        });
    }

    /// Runs `swap` and kills it by panicking, which leaves staging exactly as a crash would.
    fn killed(root: &Path, between: impl FnOnce(), keep: impl FnOnce() -> Result<(), String>) {
        let staging = staged(root);
        let run = std::panic::AssertUnwindSafe(|| swap(root, &staging, between, keep));
        let _ = std::panic::catch_unwind(run);
        assert!(staging.path.exists());
    }

    #[test]
    fn a_rewind_killed_before_the_commit_is_undone_by_the_next_command() {
        with_workspace(|root, ctx| {
            killed(root, || panic!("killed between the moves"), || Ok(()));
            assert!(!root.join("a.txt").exists());
            let out = exec_checkpoint(ctx, &json!({"op": "create", "id": "one"}));
            assert!(out.contains("was undone"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");

            killed(root, || {}, || panic!("killed while archiving"));
            assert_eq!(read(root.join("a.txt")), "snapshot\n");
            let out = exec_checkpoint(ctx, &json!({"op": "create", "id": "two"}));
            assert!(out.contains("was undone"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
        });
    }

    #[test]
    fn a_rewind_killed_during_the_first_move_or_the_rollback_is_undone() {
        with_workspace(|root, _| {
            // First move: `a.txt` is out, `sub` is not, no marker yet.
            let staging = staged(root);
            std::fs::create_dir(staging.path.join("names")).unwrap();
            std::fs::write(staging.path.join("names/a.txt"), "").unwrap();
            std::fs::rename(root.join("a.txt"), staging.replaced().join("a.txt")).unwrap();
            recover(root).unwrap();
            assert_eq!(read(root.join("a.txt")), "one\n");

            // Rollback: the snapshot is back in staging and one original is already home.
            killed(root, || {}, || panic!("killed while archiving"));
            std::fs::rename(root.join("a.txt"), staging.incoming().join("a.txt")).unwrap();
            std::fs::rename(staging.replaced().join("a.txt"), root.join("a.txt")).unwrap();
            recover(root).unwrap();
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            assert!(!staging.path.exists());
        });
    }

    #[test]
    fn a_rewind_killed_after_the_commit_is_completed() {
        with_workspace(|root, _| {
            let staging = staged(root);
            swap(root, &staging, || {}, || Ok(())).unwrap();
            let note = recover(root).unwrap().unwrap();
            assert!(note.contains("completed"), "{note}");
            assert_eq!(read(root.join("a.txt")), "snapshot\n");
            assert_eq!(read(previous_dir(root).join("old/a.txt")), "one\n");
            assert!(recover(root).unwrap().is_none());
        });
    }

    #[test]
    fn a_blocked_recovery_keeps_both_files_and_finishes_once_unblocked() {
        with_workspace(|root, ctx| {
            killed(root, || panic!("killed between the moves"), || Ok(()));
            std::fs::write(root.join("a.txt"), "newer\n").unwrap();
            let create = json!({"op": "create", "id": "later"});
            let out = exec_checkpoint(ctx, &create);
            assert!(out.contains("could not be moved back"), "{out}");
            assert_eq!(read(root.join("a.txt")), "newer\n");
            assert_eq!(read(Staging::at(root).replaced().join("a.txt")), "one\n");
            std::fs::rename(root.join("a.txt"), root.join("mine.txt")).unwrap();
            let out = exec_checkpoint(ctx, &create);
            assert!(out.contains("was undone"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("mine.txt")), "newer\n");
        });
    }

    #[cfg(unix)]
    #[test]
    fn permissions_survive_a_rewind() {
        use std::os::unix::fs::PermissionsExt;
        with_workspace(|root, ctx| {
            let file = root.join("a.txt");
            let set = |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode));
            set(0o666).unwrap();
            save(ctx, "good");
            set(0o600).unwrap();
            assert!(exec_rewind(ctx, &json!({"id": "good"})).contains("Rewound workspace"));
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o666, "the umask must not strip group write");
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_previous_tree_that_cannot_be_deleted_does_not_block_the_next_rewind() {
        use std::os::unix::fs::PermissionsExt;
        with_workspace(|root, ctx| {
            save(ctx, "good");
            assert!(exec_rewind(ctx, &json!({})).contains("Rewound workspace"));
            let locked = previous_dir(root).join("old/sub");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
            let out = exec_rewind(ctx, &json!({}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert!(!out.contains("incomplete"), "{out}");
            assert!(leftover_dirs(root)
                .iter()
                .all(|d| d.ends_with("rewind-previous")));
            assert!(exec_checkpoint(ctx, &json!({"op": "clean"})).contains("Removed"));
            assert!(leftover_dirs(root).is_empty());
        });
    }

    #[test]
    fn a_rewind_killed_after_the_commit_keeps_newer_nested_history() {
        with_workspace(|root, ctx| {
            let head = |dir: &Path| dir.join("vendor/lib/.git/HEAD");
            std::fs::create_dir_all(head(root).parent().unwrap()).unwrap();
            std::fs::write(head(root), "original").unwrap();
            let staging = staged(root);
            std::fs::create_dir_all(head(&staging.incoming()).parent().unwrap()).unwrap();
            std::fs::write(head(&staging.incoming()), "from the snapshot").unwrap();
            swap(root, &staging, || {}, || Ok(())).unwrap(); // committed, then killed
            std::fs::write(head(root), "commits made after the kill").unwrap();
            let out = exec_checkpoint(ctx, &json!({"op": "create", "id": "next"}));
            assert!(out.contains("set aside in"), "{out}");
            assert_eq!(read(head(root)), "original");
            // Neither the next rewind nor `clean` may delete what was set aside.
            save(ctx, "good");
            assert!(exec_rewind(ctx, &json!({"id": "good"})).contains("Rewound workspace"));
            exec_checkpoint(ctx, &json!({"op": "clean"}));
            let aside = std::fs::read_dir(root.join(".spavn"))
                .unwrap()
                .flatten()
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("rewind-discarded-")
                })
                .expect("the displaced .git must still exist")
                .path();
            let kept = std::fs::read_dir(aside)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(read(kept.join("HEAD")), "commits made after the kill");
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_tree_in_a_failed_unpack_does_not_block_later_rewinds() {
        use std::os::unix::fs::PermissionsExt;
        with_workspace(|root, ctx| {
            save(ctx, "good");
            let staging = Staging::create(root).unwrap();
            let locked = staging.incoming().join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::write(locked.join("f"), "x").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
            staging.discard().unwrap();
            assert!(!staging.path.exists());
            assert!(exec_rewind(ctx, &json!({"id": "good"})).contains("Rewound workspace"));
        });
    }

    #[test]
    fn a_failure_after_recovery_still_reports_where_the_edits_went() {
        with_workspace(|root, ctx| {
            save(ctx, "bad");
            let archive = checkpoints_dir(root).join("bad.tar.gz");
            std::fs::write(&archive, b"not a tarball").unwrap();
            killed(root, || {}, || panic!("killed while archiving"));
            std::fs::write(root.join("a.txt"), "edited after the kill\n").unwrap();
            let out = exec_rewind(ctx, &json!({"id": "bad"}));
            assert!(out.contains("tar failed"), "{out}");
            assert!(out.contains("rewind-discarded-"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
        });
    }

    #[cfg(unix)]
    #[test]
    fn unusual_file_names_and_wide_roots_round_trip() {
        with_workspace(|root, ctx| {
            let odd = ["a\\tb", "-rf", "@list", "new\nline", " space ", "ğüş", "*"];
            let write = |text: &str| {
                for name in odd {
                    std::fs::write(root.join(name), text).unwrap();
                }
            };
            write("first");
            // Together these names are far longer than one command line may be.
            let wide = |i: usize| root.join(format!("{i:05}-{}", "x".repeat(200)));
            for i in 0..6000 {
                std::fs::write(wide(i), "").unwrap();
            }
            save(ctx, "good");
            write("second");
            std::fs::remove_file(wide(5999)).unwrap();
            let out = exec_rewind(ctx, &json!({"id": "good"}));
            assert!(out.contains("Rewound workspace"), "{out}");
            for name in odd {
                assert_eq!(read(root.join(name)), "first", "{name:?}");
            }
            assert!(wide(5999).exists());
            assert_no_partial(&checkpoints_dir(root));
        });
    }

    #[test]
    fn rename_new_never_replaces() {
        with_workspace(|root, _| {
            assert!(rename_new(&root.join("a.txt"), &root.join("sub/b.txt")).is_err());
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            #[cfg(target_os = "macos")]
            {
                let done = rename_exclusive(&root.join("a.txt"), &root.join("sub/b.txt"));
                assert!(matches!(done, Some(Err(_)) | None));
                assert_eq!(read(root.join("sub/b.txt")), "two\n");
            }
            rename_new(&root.join("a.txt"), &root.join("c.txt")).unwrap();
            assert_eq!(read(root.join("c.txt")), "one\n");
        });
    }

    #[test]
    fn a_running_command_locks_the_workspace() {
        with_workspace(|root, ctx| {
            save(ctx, "good");
            let stale = checkpoints_dir(root).join("x.partial");
            std::fs::write(&stale, "x").unwrap();
            let lock = WorkspaceLock::acquire(root).unwrap();
            assert!(!stale.exists(), "leftovers of a killed run are removed");
            for out in [
                exec_rewind(ctx, &json!({})),
                exec_checkpoint(ctx, &json!({"op": "create", "id": "half"})),
            ] {
                assert!(out.contains("is running in this workspace"), "{out}");
            }
            drop(lock);
            assert!(exec_rewind(ctx, &json!({})).contains("Rewound workspace"));
        });
    }

    #[test]
    fn nested_repositories_keep_their_current_history() {
        with_workspace(|root, ctx| {
            let repo = root.join("vendor/lib");
            let write = |text: &str| {
                std::fs::create_dir_all(repo.join(".git")).unwrap();
                std::fs::write(repo.join(".git/HEAD"), text).unwrap();
                std::fs::write(repo.join("lib.rs"), text).unwrap();
            };
            write("first");
            save(ctx, "good");
            write("second");
            // A repository the snapshot does not know goes away, but stays recoverable.
            std::fs::create_dir_all(root.join("added/.git")).unwrap();
            std::fs::write(root.join("added/.git/HEAD"), "added").unwrap();
            let out = exec_rewind(ctx, &json!({"id": "good"}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_eq!(read(repo.join("lib.rs")), "first");
            assert_eq!(read(repo.join(".git/HEAD")), "second");
            assert!(!root.join("added").exists());
            let out = exec_rewind(ctx, &json!({"id": SAFETY_PREFIX}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_eq!(read(root.join("added/.git/HEAD")), "added");
            assert_eq!(read(repo.join(".git/HEAD")), "second");
        });
    }

    #[test]
    fn latest_is_the_newest_user_checkpoint_not_the_safety_one() {
        with_workspace(|root, ctx| {
            // `zzz` sorts last by name but is older.
            save(ctx, "zzz");
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(root.join("a.txt"), "second\n").unwrap();
            save(ctx, "aaa");
            // A copy or a backup restore can make the older archive look newer.
            let older = checkpoints_dir(root).join("zzz.tar.gz");
            let bytes = std::fs::read(&older).unwrap();
            std::fs::remove_file(&older).unwrap();
            std::fs::write(&older, bytes).unwrap();
            for _ in 0..2 {
                std::fs::write(root.join("a.txt"), "scratch\n").unwrap();
                let out = exec_rewind(ctx, &json!({}));
                assert!(out.contains("Rewound workspace to aaa"), "{out}");
                assert_eq!(read(root.join("a.txt")), "second\n");
            }
        });
    }

    #[test]
    fn projects_with_the_same_name_do_not_share_checkpoints() {
        with_workspace(|root, ctx| {
            save(ctx, "mine");
            let other = root.parent().unwrap().parent().unwrap().join("two/app");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("other.txt"), "keep").unwrap();
            for args in [json!({}), json!({"id": "mine"})] {
                let out = exec_rewind(&mut context(&other), &args);
                assert!(out.contains("rewind error"), "{out}");
            }
            assert_eq!(read(other.join("other.txt")), "keep");
        });
    }

    #[test]
    fn old_format_archives_need_the_legacy_prefix() {
        with_workspace(|root, ctx| {
            save_legacy(root, "fix");
            std::fs::write(root.join("a.txt"), "changed\n").unwrap();
            for args in [json!({}), json!({"id": "fix"})] {
                let out = exec_rewind(ctx, &args);
                assert!(out.contains("rewind error"), "{out}");
            }
            // The project's own checkpoint is found even though a legacy id matches exactly.
            save(ctx, "fix-1");
            let out = exec_rewind(ctx, &json!({"id": "fix"}));
            assert!(out.contains("Rewound workspace to fix-1"), "{out}");
            assert!(exec_checkpoint(ctx, &json!({"op": "list"})).contains("legacy:fix"));
            let out = exec_rewind(ctx, &json!({"id": "legacy:fix"}));
            assert!(out.contains("Rewound workspace"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
        });
    }

    #[test]
    fn delete_takes_exact_ids_only_and_create_never_replaces() {
        with_workspace(|root, ctx| {
            save_legacy(root, "old");
            save(ctx, "fix-1");
            for id in ["", "latest", "fix", "old"] {
                let out = exec_checkpoint(ctx, &json!({"op": "delete", "id": id}));
                assert!(out.contains("exact id"), "{id}: {out}");
            }
            for id in ["fix-1", "latest", "pre-rewind-x"] {
                let out = exec_checkpoint(ctx, &json!({"op": "create", "id": id}));
                assert!(out.contains("checkpoint error"), "{id}: {out}");
            }
            assert_eq!(list_archives(&checkpoints_dir(root)).len(), 1);
            let out = exec_checkpoint(ctx, &json!({"op": "delete", "id": "fix-1"}));
            assert!(out.contains("Checkpoint deleted"), "{out}");
            assert!(list_archives(&checkpoints_dir(root)).is_empty());
            assert_eq!(list_archives(&legacy_checkpoints_dir(root)).len(), 1);
        });
    }

    /// Manual trial on a copy of a real project:
    /// `SPAVN_HOME=… SPAVN_TRIAL_ROOT=… SPAVN_TRIAL_OP=create|rewind cargo test -- --ignored trial`.
    #[test]
    #[ignore = "needs SPAVN_TRIAL_ROOT"]
    fn trial_on_a_real_project() {
        let root = PathBuf::from(std::env::var("SPAVN_TRIAL_ROOT").expect("SPAVN_TRIAL_ROOT"));
        let mut ctx = context(&root);
        let args = json!({"op": "create", "id": "trial"});
        let out = match std::env::var("SPAVN_TRIAL_OP").as_deref() {
            Ok("rewind") => exec_rewind(&mut ctx, &json!({"id": "trial"})),
            _ => exec_checkpoint(&mut ctx, &args),
        };
        println!("{out}");
        assert!(!out.contains("error"), "{out}");
    }

    #[test]
    fn home_and_its_parents_are_refused() {
        let _env = crate::test_support::lock_env();
        let home = home_dir();
        assert!(check_root(&home).is_err());
        assert!(check_root(home.parent().unwrap_or(&home)).is_err());
        assert!(check_root(&home.join("some-project")).is_ok());
    }
}

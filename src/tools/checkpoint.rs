//! `checkpoint` / `rewind` tools: workspace snapshots via tar, stored per project under
//! `~/.spavn/checkpoints/<name>-<path hash>/`. `rewind` unpacks the requested snapshot into a
//! staging directory, swaps it in (preserving `.git`, `.spavn`, `target`, `node_modules`) and
//! archives the replaced files as a safety checkpoint. Nothing is deleted until all that succeeded.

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
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("cp-{stamp}-{seq}")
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
    let partial = dir.join(format!("{id}.{}.partial", stamp_id()));
    let mut cmd = Command::new("tar");
    cmd.arg("-czf").arg(&partial).arg("-C").arg(root);
    let result = run_tar(cmd.args(entries)).and_then(|()| {
        crate::config::set_owner_only_mode(&partial, 0o600);
        // On disk before a rewind deletes the originals. Windows needs write access to flush.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .and_then(|f| f.sync_all())
            .and_then(|()| rename_new(&partial, &archive))
            .map_err(|e| format!("checkpoint save: {e}"))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    Ok(archive)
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
    let mut out: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.to_string_lossy().ends_with(ARCHIVE_EXT))
        .map(|p| {
            let modified = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (modified, p)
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
    std::fs::rename(from, to)
}

/// Moves every non-preserved top-level entry of `from` into `to`, recording each completed move.
fn move_entries(
    from: &Path,
    to: &Path,
    moved: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<()> {
    let mut entries = std::fs::read_dir(from)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if PRESERVED.iter().any(|p| name == *p) {
            continue;
        }
        let target = to.join(&name);
        rename_new(&entry.path(), &target)?;
        moved.push((entry.path(), target));
    }
    Ok(())
}

/// The one staging directory a workspace can have. Creating it is atomic, so it is also the lock
/// against a concurrent rewind; one left behind by a crash still holds the user's files in `old`,
/// so it is reported and never cleaned up automatically.
struct Staging {
    /// Inside `.spavn`, so it shares the workspace's filesystem and is itself preserved.
    path: PathBuf,
}

impl Staging {
    fn path_for(root: &Path) -> PathBuf {
        root.join(".spavn").join("rewind-in-progress")
    }

    fn check_idle(root: &Path) -> Result<(), String> {
        let path = Self::path_for(root);
        if path.symlink_metadata().is_err() {
            return Ok(());
        }
        Err(format!(
            "another rewind is running or was interrupted. If none is running, files it had set \
             aside are in {}; compare them with the workspace, move back what you need, then \
             remove {}",
            path.join("old").display(),
            path.display()
        ))
    }

    fn acquire(root: &Path) -> Result<Self, String> {
        Self::check_idle(root)?;
        let path = Self::path_for(root);
        std::fs::create_dir_all(root.join(".spavn"))
            .and_then(|()| std::fs::create_dir(&path))
            .map_err(|e| format!("staging: {e}"))?;
        let staging = Self { path };
        for dir in [staging.incoming(), staging.replaced()] {
            if let Err(e) = std::fs::create_dir(dir) {
                let _ = staging.discard();
                return Err(format!("staging: {e}"));
            }
        }
        Ok(staging)
    }

    fn incoming(&self) -> PathBuf {
        self.path.join("new")
    }

    fn replaced(&self) -> PathBuf {
        self.path.join("old")
    }

    fn discard(&self) -> std::io::Result<()> {
        std::fs::remove_dir_all(&self.path)?;
        if let Some(state_dir) = self.path.parent() {
            let _ = std::fs::remove_dir(state_dir); // only succeeds when empty
        }
        Ok(())
    }
}

/// Swaps the unpacked snapshot in, then runs `keep`, which must secure the replaced files. If any
/// step fails everything is moved back; whatever cannot be moved back without overwriting a newer
/// file stays in staging. `between` runs between the two moves.
fn swap<T>(
    root: &Path,
    staging: &Staging,
    between: impl FnOnce(),
    keep: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let mut moved = Vec::new();
    let swapped = move_entries(root, &staging.replaced(), &mut moved)
        .and_then(|()| {
            between();
            move_entries(&staging.incoming(), root, &mut moved)
        })
        .map_err(|e| e.to_string())
        .and_then(|()| keep());
    let e = match swapped {
        Ok(kept) => return Ok(kept),
        Err(e) => e,
    };
    let stuck = moved
        .iter()
        .rev()
        .filter(|(from, to)| rename_new(to, from).is_err())
        .count();
    if stuck > 0 {
        return Err(format!(
            "{e}; {stuck} entries could not be moved back and are kept in {}",
            staging.path.display()
        ));
    }
    // Once the snapshot was live, an editor may have saved into it: set it aside, do not delete it.
    let was_live = moved
        .iter()
        .any(|(from, _)| from.starts_with(staging.incoming()));
    if was_live {
        let aside = root
            .join(".spavn")
            .join(format!("rewind-discarded-{}", stamp_id()));
        if let Err(io) = std::fs::rename(staging.incoming(), &aside) {
            return Err(format!(
                "{e}; original files restored, but {} could not be set aside: {io}",
                staging.path.display()
            ));
        }
        let _ = staging.discard();
        return Err(format!(
            "{e}; original files restored. The snapshot, with any edit saved meanwhile, is in {}",
            aside.display()
        ));
    }
    let _ = staging.discard();
    Err(format!("{e}; workspace left unchanged"))
}

/// Unpack, swap, safety checkpoint. Returns the safety id and an optional cleanup warning.
fn rewind_to(root: &Path, archive: &Path) -> Result<(String, Option<String>), String> {
    let staging = Staging::acquire(root)?;
    let mut unpack = Command::new("tar");
    unpack.arg("-xzf").arg(archive);
    if let Err(e) = run_tar(unpack.arg("-C").arg(staging.incoming())) {
        let _ = staging.discard();
        return Err(format!("{e}; workspace left unchanged"));
    }
    let safety_id = swap(root, &staging, || {}, || save_replaced(root, &staging))?;
    let warning = staging.discard().err().map(|e| {
        format!(
            "replaced files could not be removed from {}: {e}",
            staging.path.display()
        )
    });
    Ok((safety_id, warning))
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
            let saved = check_root(&root)
                .and_then(|()| Staging::check_idle(&root))
                .and_then(|()| checkpoint_entries(&root))
                .and_then(|entries| create_archive(&root, &entries, &dir, &id));
            match saved {
                Ok(p) => format!("Checkpoint saved: {} ({})", id, p.display()),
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
                    std::fs::remove_file(&p)
                        .map(|()| p)
                        .map_err(|e| e.to_string())
                });
            match deleted {
                Ok(p) => format!("Checkpoint deleted: {}", p.display()),
                Err(e) => format!("checkpoint error: {e}"),
            }
        }
        other => {
            format!("checkpoint error: unknown op `{other}`. Supported: create, list, delete.")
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
        Ok((archive, (safety_id, warning))) => format!(
            "Rewound workspace to {} (safety checkpoint: {}){}{legacy_note}",
            archive_id(&archive),
            safety_id,
            warning
                .map(|w| format!("\nWarning: {w}"))
                .unwrap_or_default()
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
            assert!(!out.contains("Warning"), "{out}");
            assert_eq!(read(root.join("a.txt")), "one\n");
            assert_eq!(read(root.join("sub/b.txt")), "two\n");
            assert_eq!(read(root.join(".git/HEAD")), "after");
            assert!(!root.join("extra.txt").exists());
            assert!(!root.join(".spavn").exists(), "staging must be removed");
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
            assert!(!Staging::path_for(root).exists(), "lock must be released");
            assert_eq!(read(root.join("a.txt")), "precious\n");
            assert!(locked.exists());
            assert_eq!(list_archives(&dir).len(), 1);
            assert_eq!(
                std::fs::read_dir(&dir).unwrap().count(),
                1,
                "no .partial left"
            );
        });
    }

    /// Staging holding a different `a.txt`, ready for `swap`.
    fn staged(root: &Path) -> Staging {
        let staging = Staging::acquire(root).unwrap();
        std::fs::write(staging.incoming().join("a.txt"), "snapshot\n").unwrap();
        staging
    }

    #[test]
    fn a_failure_after_some_moves_is_rolled_back() {
        with_workspace(|root, _| {
            let staging = staged(root);
            // Entries move in name order: `a.txt` is already out when `sub` hits this blocker.
            std::fs::write(staging.replaced().join("sub"), "blocker").unwrap();
            let err = swap(
                root,
                &staging,
                || panic!("must fail during the first move"),
                || Ok(()),
            );
            assert!(err.unwrap_err().contains("workspace left unchanged"));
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
            staging.discard().unwrap();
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
                "vendor/lib/.git/HEAD",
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
            assert_eq!(read(aside.join("a.txt")), "late edit\n");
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
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        });
    }

    #[test]
    fn an_interrupted_rewind_blocks_new_ones_and_names_the_leftovers() {
        with_workspace(|root, ctx| {
            save(ctx, "good");
            let staging = Staging::acquire(root).unwrap();
            std::fs::write(staging.replaced().join("only-copy"), "x").unwrap();
            for out in [
                exec_rewind(ctx, &json!({})),
                exec_checkpoint(ctx, &json!({"op": "create", "id": "half"})),
            ] {
                assert!(out.contains("rewind-in-progress"), "{out}");
            }
            assert_eq!(read(staging.replaced().join("only-copy")), "x");
            assert_eq!(list_archives(&checkpoints_dir(root)).len(), 1);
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

    #[test]
    fn home_and_its_parents_are_refused() {
        let _env = crate::test_support::lock_env();
        let home = home_dir();
        assert!(check_root(&home).is_err());
        assert!(check_root(home.parent().unwrap_or(&home)).is_err());
        assert!(check_root(&home.join("some-project")).is_ok());
    }
}

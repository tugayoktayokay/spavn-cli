use super::*;
use std::path::PathBuf;

fn dummy_endpoint() -> ModelEndpoint {
    ModelEndpoint {
        key: "test".to_string(),
        model: "test-model".to_string(),
        base_url: "http://127.0.0.1:8000/v1".to_string(),
        api_key: String::new(),
        label: "test".to_string(),
        is_local_flag: true,
        has_quota_pool: false,
        configured_context_window: None,
    }
}

fn run_cmd(
    input: &str,
    ctx: &mut ToolContext,
    phase: &mut AgentPhase,
    role: &mut AgentRoleKey,
    thinking: &mut bool,
) -> SlashOutcome {
    let mut ep = dummy_endpoint();
    let mut quota = String::new();
    let mut prefill = None;
    let mut sess_file = PathBuf::from("/tmp/spavn-slash-test.jsonl");
    let mut sess_name = "test".to_string();
    let mut msgs = Vec::new();
    dispatch_slash_command(
        input,
        &mut SlashCtx {
            cwd: "/tmp",
            endpoint: &mut ep,
            ctx,
            active_phase: phase,
            active_role: role,
            show_thinking: thinking,
            quota_badge: &mut quota,
            prefill_input: &mut prefill,
            session_file: &mut sess_file,
            session_name: &mut sess_name,
            messages: &mut msgs,
        },
    )
}

#[cfg(unix)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spavn-stage-{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
#[test]
fn probe_binary_rejects_a_path_that_cannot_exec() {
    let dir = scratch("probe");
    // A script, not `/bin/sh`: the probe appends `--version`, and `dash --version` (Ubuntu's
    // `/bin/sh`) exits 2, so `/bin/sh` is not a portable "this execs" control.
    let ok = dir.join("ok.sh");
    std::fs::write(&ok, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&ok, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(probe_binary(&ok), "a script that exits 0 must probe ok");

    let failing = dir.join("failing.sh");
    std::fs::write(&failing, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(
        &failing,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    assert!(
        !probe_binary(&failing),
        "a non-zero exit must fail the probe"
    );

    let junk = dir.join("spavn");
    std::fs::write(&junk, "not a binary").unwrap();
    std::fs::set_permissions(&junk, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    assert!(!probe_binary(&junk), "a non-executable file must fail");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The failure this whole path exists for: on Apple Silicon an arm64 binary with no valid
/// signature is SIGKILLed by `amfid` before `main()`, so the shell only reports `[1] killed`
/// (137). A probe that returns true for that binary would exec the session into a kill.
#[cfg(target_os = "macos")]
#[test]
fn probe_binary_rejects_a_binary_whose_signature_is_gone() {
    // The probe must see a binary that answers `--version`, so use the real release artifact
    // rather than the test harness (which treats `--version` as a filter and exits non-zero).
    let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/spavn");
    let codesign = Path::new("/usr/bin/codesign");
    if !real.exists() || !codesign.exists() {
        return;
    }
    let dir = scratch("unsigned");
    let victim = dir.join("spavn");
    if std::fs::copy(&real, &victim).is_err() {
        return;
    }
    assert!(probe_binary(&victim), "the copy must run while signed");
    let removed = std::process::Command::new(codesign)
        .arg("--remove-signature")
        .arg(&victim)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !removed.map(|s| s.success()).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    assert!(
        !probe_binary(&victim),
        "an unsigned binary is killed on exec and must never be exec'd into"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stage_binary_leaves_a_runnable_binary_on_a_fresh_inode() {
    let dir = scratch("stage");
    // A shell script, not a Mach-O: `codesign -s - -f` rewrites the signature of a Mach-O and
    // changes its size, which would make the byte comparison below test layout, not staging.
    let src = dir.join("src.sh");
    std::fs::write(&src, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&src, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let dest = dir.join("spavn");
    std::fs::write(&dest, "stale").unwrap();
    let before = std::fs::metadata(&dest).unwrap().ino();

    assert!(stage_binary(&src, &dest), "staging should succeed");
    assert_ne!(
        std::fs::metadata(&dest).unwrap().ino(),
        before,
        "rename must replace the inode, not overwrite it"
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        std::fs::read(&src).unwrap(),
        "the staged file must be a full copy of the source"
    );
    assert!(probe_binary(&dest), "the staged file must still exec");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn link_alias_replaces_a_stale_copy_with_a_symlink() {
    let dir = scratch("alias");
    let bin = dir.join("spavn");
    std::fs::write(&bin, "x").unwrap();
    let alias = dir.join("spvn");
    std::fs::write(&alias, "stale copy").unwrap();
    // `None`: the real `~/bin` must stay out of a test run.
    link_alias_in(&bin, None);
    let meta = std::fs::symlink_metadata(&alias).unwrap();
    assert!(meta.file_type().is_symlink(), "spvn must become a symlink");
    assert_eq!(std::fs::read_link(&alias).unwrap(), bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn link_alias_repoints_only_existing_entries_in_the_given_user_bin() {
    let dir = scratch("alias-userbin");
    let bin = dir.join("spavn");
    std::fs::write(&bin, "x").unwrap();
    let user_bin = dir.join("userbin");
    std::fs::create_dir_all(&user_bin).unwrap();
    std::fs::write(user_bin.join("spavn"), "stale copy").unwrap();
    link_alias_in(&bin, Some(&user_bin));
    assert_eq!(std::fs::read_link(user_bin.join("spavn")).unwrap(), bin);
    assert!(
        user_bin.join("spvn").symlink_metadata().is_err(),
        "an entry that was not there must not be created"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[test]
fn non_slash_input_returns_not_slash() {
    let mut ctx = ToolContext::new(
        AccessMode::Safe,
        "local".to_string(),
        PathBuf::from("/tmp"),
        AgentPhase::Code,
    );
    let mut phase = AgentPhase::Code;
    let mut role = AgentRoleKey::Auto;
    let mut thinking = true;
    assert!(matches!(
        run_cmd(
            "hello world",
            &mut ctx,
            &mut phase,
            &mut role,
            &mut thinking
        ),
        SlashOutcome::NotSlash
    ));
    assert!(matches!(
        run_cmd(
            "/unknown_command_xyz",
            &mut ctx,
            &mut phase,
            &mut role,
            &mut thinking
        ),
        SlashOutcome::NotSlash
    ));
}

#[test]
fn project_profile_and_registry_commands_dispatch() {
    let mut ctx = ToolContext::new(
        AccessMode::Safe,
        "local".to_string(),
        PathBuf::from("/tmp"),
        AgentPhase::Code,
    );
    let mut phase = AgentPhase::Code;
    let mut role = AgentRoleKey::Auto;
    let mut thinking = true;
    for cmd in [
        "/profile",
        "/secrets",
        "/tools",
        "/rules",
        "/checks",
        "/extensions",
    ] {
        assert!(
            matches!(
                run_cmd(cmd, &mut ctx, &mut phase, &mut role, &mut thinking),
                SlashOutcome::Handled
            ),
            "{cmd} must be handled"
        );
    }
}

#[test]
fn plan_and_code_commands_toggle_phase_and_sync_ctx() {
    let mut ctx = ToolContext::new(
        AccessMode::Safe,
        "local".to_string(),
        PathBuf::from("/tmp"),
        AgentPhase::Code,
    );
    let mut phase = AgentPhase::Code;
    let mut role = AgentRoleKey::Auto;
    let mut thinking = true;

    assert!(matches!(
        run_cmd("/plan", &mut ctx, &mut phase, &mut role, &mut thinking),
        SlashOutcome::Handled
    ));
    assert_eq!(phase, AgentPhase::Plan);
    assert_eq!(ctx.phase, AgentPhase::Plan);

    assert!(matches!(
        run_cmd("/code", &mut ctx, &mut phase, &mut role, &mut thinking),
        SlashOutcome::Handled
    ));
    assert_eq!(phase, AgentPhase::Code);
    assert_eq!(ctx.phase, AgentPhase::Code);
}

#[test]
fn access_command_updates_context_mode() {
    let mut ctx = ToolContext::new(
        AccessMode::Safe,
        "local".to_string(),
        PathBuf::from("/tmp"),
        AgentPhase::Code,
    );
    let mut phase = AgentPhase::Code;
    let mut role = AgentRoleKey::Auto;
    let mut thinking = true;

    assert!(matches!(
        run_cmd(
            "/access auto",
            &mut ctx,
            &mut phase,
            &mut role,
            &mut thinking
        ),
        SlashOutcome::Handled
    ));
    assert_eq!(ctx.access, AccessMode::Auto);

    assert!(matches!(
        run_cmd(
            "/access sovereign",
            &mut ctx,
            &mut phase,
            &mut role,
            &mut thinking
        ),
        SlashOutcome::Handled
    ));
    assert_eq!(ctx.access, AccessMode::Sovereign);
}

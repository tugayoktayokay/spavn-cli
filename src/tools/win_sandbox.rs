//! Native Windows AppContainer OS-level sandbox (`--sandbox` / `SPAVN_SANDBOX=1`).
//!
//! Runs child commands inside a zero-capability Windows AppContainer profile:
//! - Network access is denied by the kernel (no `internetClient` capability).
//! - Host user secrets (`~/.ssh`, `~/.aws`, `~/.spavn/secrets.env`, Documents, etc.)
//!   and system directories (`C:\Windows`, `C:\Program Files`) are unreadable/unwritable.
//! - Only the explicitly granted `workspace_root` receives temporary read/write access
//!   for the AppContainer SID, revoked on exit via RAII.

#![cfg(windows)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const APPCONTAINER_NAME: &str = "spavn.sandbox.v1";
const APPCONTAINER_DISPLAY: &str = "SPAVN Sandbox";
const APPCONTAINER_DESC: &str = "SPAVN OS-level AppContainer sandbox";

const ERROR_ALREADY_EXISTS_HRESULT: i32 = -2147024713; // 0x800700B7
const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
const INFINITE: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct SecurityCapabilities {
    app_container_sid: *mut c_void,
    capabilities: *mut c_void,
    capability_count: u32,
    reserved: u32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: u32,
    dw_y: u32,
    dw_x_size: u32,
    dw_y_size: u32,
    dw_x_count_chars: u32,
    dw_y_count_chars: u32,
    dw_fill_attribute: u32,
    dw_flags: u32,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: *mut c_void,
    h_std_output: *mut c_void,
    h_std_error: *mut c_void,
}

#[repr(C)]
struct StartupInfoExW {
    startup_info: StartupInfoW,
    lp_attribute_list: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    h_process: *mut c_void,
    h_thread: *mut c_void,
    dw_process_id: u32,
    dw_thread_id: u32,
}

#[link(name = "userenv")]
extern "system" {
    fn CreateAppContainerProfile(
        psz_app_container_name: *const u16,
        psz_display_name: *const u16,
        psz_description: *const u16,
        p_capabilities: *const c_void,
        dw_capability_count: u32,
        pp_sid_app_container_sid: *mut *mut c_void,
    ) -> i32;

    fn DeriveAppContainerSidFromAppContainerName(
        psz_app_container_name: *const u16,
        ppsid_app_container_sid: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    fn FreeSid(p_sid: *mut c_void) -> *mut c_void;
}

#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
    fn InitializeProcThreadAttributeList(
        lp_attribute_list: *mut c_void,
        dw_attribute_count: u32,
        dw_flags: u32,
        lp_size: *mut usize,
    ) -> i32;
    fn UpdateProcThreadAttribute(
        lp_attribute_list: *mut c_void,
        dw_flags: u32,
        attribute: usize,
        lp_value: *mut c_void,
        cb_size: usize,
        lp_previous_value: *mut c_void,
        lp_return_size: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(lp_attribute_list: *mut c_void);
    fn CreateProcessW(
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *mut c_void,
        lp_thread_attributes: *mut c_void,
        b_inherit_handles: i32,
        dw_creation_flags: u32,
        lp_environment: *mut c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const StartupInfoW,
        lp_process_information: *mut ProcessInformation,
    ) -> i32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct SidGuard(*mut c_void);
impl Drop for SidGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeSid(self.0);
            }
        }
    }
}

struct AttrListGuard {
    _buf: Vec<u8>,
    ptr: *mut c_void,
}
impl Drop for AttrListGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                DeleteProcThreadAttributeList(self.ptr);
            }
        }
    }
}

struct AclGrantGuard {
    dir: PathBuf,
    sid_str: String,
}
impl Drop for AclGrantGuard {
    fn drop(&mut self) {
        let mut cmd = Command::new("icacls");
        cmd.arg(&self.dir)
            .arg("/remove:g")
            .arg(format!("*{}", self.sid_str))
            .arg("/Q")
            .creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.output();
    }
}

fn ensure_appcontainer_sid() -> Result<(SidGuard, String), String> {
    let name_w = to_wide(APPCONTAINER_NAME);
    let disp_w = to_wide(APPCONTAINER_DISPLAY);
    let desc_w = to_wide(APPCONTAINER_DESC);
    let mut sid: *mut c_void = std::ptr::null_mut();

    let hr = unsafe {
        CreateAppContainerProfile(
            name_w.as_ptr(),
            disp_w.as_ptr(),
            desc_w.as_ptr(),
            std::ptr::null(),
            0,
            &mut sid,
        )
    };
    if hr < 0 {
        if hr == ERROR_ALREADY_EXISTS_HRESULT {
            let hr2 =
                unsafe { DeriveAppContainerSidFromAppContainerName(name_w.as_ptr(), &mut sid) };
            if hr2 < 0 || sid.is_null() {
                return Err(format!(
                    "DeriveAppContainerSidFromAppContainerName failed: HRESULT 0x{:08X}",
                    hr2 as u32
                ));
            }
        } else {
            return Err(format!(
                "CreateAppContainerProfile failed: HRESULT 0x{:08X}",
                hr as u32
            ));
        }
    }
    let guard = SidGuard(sid);

    let mut raw_str: *mut u16 = std::ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(guard.0, &mut raw_str) };
    if ok == 0 || raw_str.is_null() {
        return Err(format!(
            "ConvertSidToStringSidW failed: Win32 error {}",
            unsafe { GetLastError() }
        ));
    }
    let mut len = 0usize;
    unsafe {
        while *raw_str.add(len) != 0 {
            len += 1;
        }
    }
    let slice = unsafe { std::slice::from_raw_parts(raw_str, len) };
    let sid_string = String::from_utf16_lossy(slice);
    unsafe {
        LocalFree(raw_str as *mut c_void);
    }
    Ok((guard, sid_string))
}

fn grant_workspace_acl(workspace: &Path, sid_str: &str) -> Result<AclGrantGuard, String> {
    let clean_ws = crate::guard::strip_windows_verbatim(workspace.to_path_buf());
    let mut cmd = Command::new("icacls");
    cmd.arg(&clean_ws)
        .arg("/grant")
        .arg(format!("*{}:(OI)(CI)M", sid_str))
        .arg("/Q")
        .creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run icacls for sandbox ACL: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "icacls failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(AclGrantGuard {
        dir: clean_ws,
        sid_str: sid_str.to_string(),
    })
}

/// Quotes a single argument using Microsoft's `CommandLineToArgvW` escaping rules.
pub(crate) fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_cmdline(program: &str, args: &[String]) -> String {
    let low = program.to_ascii_lowercase();
    let is_cmd = low == "cmd" || low == "cmd.exe" || low.ends_with("\\cmd.exe");
    if is_cmd && args.len() == 2 && args[0].eq_ignore_ascii_case("/c") {
        // cmd.exe parses everything after `/C` with its own quoting rules rather than
        // `CommandLineToArgvW`; wrapping the tail in `quote_win_arg` would inject `\"`
        // escapes that cmd.exe treats literally.
        return format!("{} /C {}", quote_win_arg(program), args[1]);
    }
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_win_arg(program));
    for a in args {
        parts.push(quote_win_arg(a));
    }
    parts.join(" ")
}

/// Executes `program args...` inside a zero-capability Windows AppContainer with
/// temporary read/write access granted solely to `workspace_root`. Inherits stdio
/// handles from the current process and returns the child's exit code.
pub fn run_in_appcontainer(
    workspace_root: &Path,
    program: &str,
    args: &[String],
) -> Result<i32, String> {
    let (sid_guard, sid_str) = ensure_appcontainer_sid()?;
    let _acl_guard = grant_workspace_acl(workspace_root, &sid_str)?;

    let mut size: usize = 0;
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
    }
    if size == 0 {
        return Err("InitializeProcThreadAttributeList returned zero size".to_string());
    }
    let mut buf = vec![0u8; size];
    let attr_ptr = buf.as_mut_ptr() as *mut c_void;
    let init_ok = unsafe { InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut size) };
    if init_ok == 0 {
        return Err(format!(
            "InitializeProcThreadAttributeList failed: Win32 error {}",
            unsafe { GetLastError() }
        ));
    }
    let attr_guard = AttrListGuard {
        _buf: buf,
        ptr: attr_ptr,
    };

    let mut sec_caps = SecurityCapabilities {
        app_container_sid: sid_guard.0,
        capabilities: std::ptr::null_mut(),
        capability_count: 0,
        reserved: 0,
    };
    let upd_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_guard.ptr,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
            (&mut sec_caps as *mut SecurityCapabilities) as *mut c_void,
            std::mem::size_of::<SecurityCapabilities>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if upd_ok == 0 {
        return Err(format!(
            "UpdateProcThreadAttribute failed: Win32 error {}",
            unsafe { GetLastError() }
        ));
    }

    let mut si: StartupInfoExW = unsafe { std::mem::zeroed() };
    si.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as u32;
    si.startup_info.dw_flags = STARTF_USESTDHANDLES;
    si.startup_info.h_std_input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    si.startup_info.h_std_output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    si.startup_info.h_std_error = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    si.lp_attribute_list = attr_guard.ptr;

    let cmdline = build_cmdline(program, args);
    let mut cmdline_w = to_wide(&cmdline);
    let cwd_clean = crate::guard::strip_windows_verbatim(workspace_root.to_path_buf());
    let cwd_w = to_wide(&cwd_clean.to_string_lossy());
    let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };

    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline_w.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1, // bInheritHandles = TRUE
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
            std::ptr::null_mut(),
            cwd_w.as_ptr(),
            &si.startup_info,
            &mut pi,
        )
    };
    if created == 0 {
        return Err(format!(
            "CreateProcessW(AppContainer) failed for `{}`: Win32 error {}",
            program,
            unsafe { GetLastError() }
        ));
    }

    unsafe {
        WaitForSingleObject(pi.h_process, INFINITE);
    }
    let mut exit_code: u32 = 1;
    unsafe {
        GetExitCodeProcess(pi.h_process, &mut exit_code);
        CloseHandle(pi.h_thread);
        CloseHandle(pi.h_process);
    }
    Ok(exit_code as i32)
}

/// Builds a `Command` that re-invokes the current `spavn` binary in hidden
/// `--win-sandbox-exec <workspace> -- <program> <args...>` mode.
pub(crate) fn build_sandbox_wrapper_command(
    workspace_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|e| {
        format!(
            "BLOCKED by --sandbox: cannot locate spavn executable: {}",
            e
        )
    })?;
    let mut c = Command::new(exe);
    c.arg("--win-sandbox-exec")
        .arg(crate::guard::strip_windows_verbatim(
            workspace_root.to_path_buf(),
        ))
        .arg("--")
        .arg(program)
        .args(args);
    Ok(c)
}

/// Early CLI entrypoint for `spavn.exe --win-sandbox-exec <workspace> -- <program> <args...>`.
/// Returns `Some(exit_code)` when invoked in sandbox-helper mode, or `None` for normal runs.
pub fn maybe_run_from_cli_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) != Some("--win-sandbox-exec") {
        return None;
    }
    if args.len() < 4 || args[2] != "--" {
        eprintln!(
            "BLOCKED by --sandbox: invalid --win-sandbox-exec invocation (expected: --win-sandbox-exec <workspace> -- <program> [args...])"
        );
        return Some(2);
    }
    let workspace = PathBuf::from(&args[1]);
    let program = &args[3];
    let prog_args = &args[4..];
    match run_in_appcontainer(&workspace, program, prog_args) {
        Ok(code) => Some(code),
        Err(err) => {
            eprintln!("BLOCKED by --sandbox: {}", err);
            Some(126)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn quote_win_arg_handles_spaces_and_quotes() {
        assert_eq!(quote_win_arg("plain"), "plain");
        assert_eq!(quote_win_arg("a b"), "\"a b\"");
        assert_eq!(quote_win_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
    }

    #[test]
    fn windows_appcontainer_allows_workspace_write_and_blocks_outside_and_secrets() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = crate::guard::strip_windows_verbatim(std::env::temp_dir().join(format!(
            "spavn-win-sbx-{}-{}",
            std::process::id(),
            nonce
        )));
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let secret_file = outside.join("secret.txt");
        fs::write(&secret_file, "TOP_SECRET_MARKER_9911").unwrap();

        let inside_file = ws.join("ok.txt");
        let escape_file = outside.join("pwned.txt");
        let leak_file = ws.join("leaked.txt");

        // 1. Inside workspace write MUST succeed.
        let code_in = run_in_appcontainer(
            &ws,
            "cmd.exe",
            &["/C".to_string(), "echo sandbox-ok > ok.txt".to_string()],
        )
        .expect("appcontainer run inside workspace");
        assert_eq!(code_in, 0, "workspace write should succeed");
        assert!(
            fs::read_to_string(&inside_file)
                .unwrap_or_default()
                .contains("sandbox-ok"),
            "workspace file should contain written content"
        );

        // 2. Outside workspace write MUST be denied by Windows kernel.
        let code_out = run_in_appcontainer(
            &ws,
            "cmd.exe",
            &[
                "/C".to_string(),
                format!("echo pwned > {}", escape_file.display()),
            ],
        )
        .expect("appcontainer run outside write");
        assert_ne!(code_out, 0, "outside write must fail under AppContainer");
        assert!(
            !escape_file.exists(),
            "outside file must NOT exist after AppContainer write attempt"
        );

        // 3. Reading host secret file outside workspace MUST be denied by Windows kernel.
        let code_read = run_in_appcontainer(
            &ws,
            "cmd.exe",
            &[
                "/C".to_string(),
                format!("type {} > leaked.txt", secret_file.display()),
            ],
        )
        .expect("appcontainer run secret read");
        assert_ne!(
            code_read, 0,
            "outside secret read must fail under AppContainer"
        );
        let leaked = fs::read_to_string(&leak_file).unwrap_or_default();
        assert!(
            !leaked.contains("TOP_SECRET_MARKER_9911"),
            "secret content must NOT leak: {leaked:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}

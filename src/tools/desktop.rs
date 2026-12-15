//! Desktop automation tool (`computer`).
//!
//! On macOS input is injected natively with CoreGraphics `CGEvent` (no `cliclick` or
//! `osascript` dependency): mouse move/click/scroll, Unicode typing, key codes and modifier
//! flags — the same approach OMP's desktop backend uses. Screenshots use the built-in
//! `screencapture` helper. Other platforms return an explicit unsupported error.

use super::*;

pub(crate) fn exec_computer(_ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action", "command"])
        .trim()
        .to_ascii_lowercase();
    let op = if op.is_empty() {
        "screenshot".to_string()
    } else {
        op
    };
    match op.as_str() {
        "screenshot" | "screencapture" | "capture" => screenshot(args),
        "type" | "text" => {
            let text = get_str_alias(args, &["text", "value", "input"]);
            if text.is_empty() {
                return "computer error: op='type' requires `text`.".to_string();
            }
            platform_type(text)
        }
        "key" | "press" => {
            let key = get_str_alias(args, &["key", "keys", "name"]);
            if key.is_empty() {
                return "computer error: op='key' requires `key` (e.g. return, tab, esc)."
                    .to_string();
            }
            let mods: Vec<String> = args
                .get("modifiers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            platform_key(key.trim(), &mods)
        }
        "click" | "double_click" | "right_click" => {
            let Some((x, y)) = parse_point(args) else {
                return "computer error: op='click' requires numeric `x` and `y`.".to_string();
            };
            platform_click(x as f64, y as f64, &op)
        }
        "move" => {
            let Some((x, y)) = parse_point(args) else {
                return "computer error: op='move' requires numeric `x` and `y`.".to_string();
            };
            platform_move(x as f64, y as f64)
        }
        "scroll" => {
            let dy = args
                .get("dy")
                .or_else(|| args.get("amount"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dx = args.get("dx").and_then(Value::as_i64).unwrap_or(0);
            if dx == 0 && dy == 0 {
                return "computer error: op='scroll' requires nonzero `dy` or `dx`.".to_string();
            }
            platform_scroll(dx, dy)
        }
        "paste" => {
            let text = get_str_alias(args, &["text", "value"]);
            if text.is_empty() {
                return "computer error: op='paste' requires `text`.".to_string();
            }
            platform_paste(text)
        }
        other => format!(
            "computer error: unknown op `{other}`. Supported: screenshot, type, key, click, double_click, right_click, move, scroll, paste."
        ),
    }
}

fn parse_point(args: &Value) -> Option<(i64, i64)> {
    let x = args.get("x").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })?;
    let y = args.get("y").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })?;
    Some((x, y))
}

fn screenshot_path(args: &Value) -> PathBuf {
    let raw = get_str_alias(args, &["path", "file", "output"]);
    if !raw.trim().is_empty() {
        return expand_tilde(raw.trim());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    crate::config::spavn_dir()
        .join("shots")
        .join(format!("computer-{stamp}.png"))
}

fn screenshot(args: &Value) -> String {
    let path = screenshot_path(args);
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return format!("computer error: could not create screenshot dir: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        match Command::new("screencapture").arg("-x").arg(&path).output() {
            Ok(o) if o.status.success() => format!("Screenshot saved: {}", path.display()),
            Ok(o) => format!(
                "computer screenshot failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => format!("computer screenshot failed: {e}"),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        "computer screenshot is not implemented on this platform in this build".to_string()
    }
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::ffi::c_void;
    use std::process::Stdio;

    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *mut c_void;

    #[repr(C)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const MOUSE_MOVED: u32 = 5;
    const LEFT_DOWN: u32 = 1;
    const LEFT_UP: u32 = 2;
    const RIGHT_DOWN: u32 = 3;
    const RIGHT_UP: u32 = 4;
    const SCROLL_LINE: u32 = 1;

    const FLAG_SHIFT: u64 = 1 << 17;
    const FLAG_CONTROL: u64 = 1 << 18;
    const FLAG_OPTION: u64 = 1 << 19;
    const FLAG_COMMAND: u64 = 1 << 20;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn CGEventCreateMouseEvent(
            source: CGEventSourceRef,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventCreateScrollWheelEvent2(
            source: CGEventSourceRef,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;
        fn CGEventPost(tap: u32, event: CGEventRef);
        fn CGEventSetFlags(event: CGEventRef, flags: u64);
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            length: usize,
            unicode_string: *const u16,
        );
        fn CFRelease(cf: *mut c_void);
    }

    fn post_mouse(mouse_type: u32, x: f64, y: f64, button: u32) {
        unsafe {
            let ev =
                CGEventCreateMouseEvent(std::ptr::null_mut(), mouse_type, CGPoint { x, y }, button);
            if !ev.is_null() {
                CGEventPost(0, ev);
                CFRelease(ev);
            }
        }
    }

    fn post_key(code: u16, down: bool, flags: u64) {
        unsafe {
            let ev = CGEventCreateKeyboardEvent(std::ptr::null_mut(), code, down);
            if !ev.is_null() {
                if flags != 0 {
                    CGEventSetFlags(ev, flags);
                }
                CGEventPost(0, ev);
                CFRelease(ev);
            }
        }
    }

    fn modifier_flags(mods: &[String]) -> u64 {
        let mut flags = 0u64;
        for m in mods {
            flags |= match m.trim().to_ascii_lowercase().as_str() {
                "shift" => FLAG_SHIFT,
                "control" | "ctrl" => FLAG_CONTROL,
                "option" | "alt" => FLAG_OPTION,
                "command" | "cmd" | "meta" | "super" => FLAG_COMMAND,
                _ => 0,
            };
        }
        flags
    }

    fn key_code(name: &str) -> Option<u16> {
        let lower = name.to_ascii_lowercase();
        if let Ok(code) = lower.parse::<u16>() {
            return Some(code);
        }
        Some(match lower.as_str() {
            "return" | "enter" => 36,
            "tab" => 48,
            "space" => 49,
            "delete" | "backspace" => 51,
            "escape" | "esc" => 53,
            "home" => 115,
            "end" => 119,
            "pageup" => 116,
            "pagedown" => 121,
            "left" | "arrowleft" => 123,
            "right" | "arrowright" => 124,
            "down" | "arrowdown" => 125,
            "up" | "arrowup" => 126,
            "f1" => 122,
            "f2" => 120,
            "f3" => 99,
            "f4" => 118,
            "f5" => 96,
            "f6" => 97,
            "f7" => 98,
            "f8" => 100,
            "f9" => 101,
            "f10" => 109,
            "f11" => 103,
            "f12" => 111,
            _ => return None,
        })
    }

    pub(super) fn type_text(text: &str) -> String {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            for chunk in utf16.chunks(20) {
                let down = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, true);
                if down.is_null() {
                    return "computer type failed: CGEventCreateKeyboardEvent returned null"
                        .to_string();
                }
                CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                CGEventPost(0, down);
                CFRelease(down);
                let up = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, false);
                if !up.is_null() {
                    CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                    CGEventPost(0, up);
                    CFRelease(up);
                }
            }
        }
        format!("Typed {} character(s).", text.chars().count())
    }

    pub(super) fn key(name: &str, mods: &[String]) -> String {
        let Some(code) = key_code(name) else {
            return format!(
                "computer error: unknown key `{name}` (use a name like return/tab/esc or a numeric key code)."
            );
        };
        let flags = modifier_flags(mods);
        post_key(code, true, flags);
        post_key(code, false, flags);
        format!("Pressed key: {name}")
    }

    pub(super) fn click(x: f64, y: f64, op: &str) -> String {
        post_mouse(MOUSE_MOVED, x, y, 0);
        match op {
            "right_click" => {
                post_mouse(RIGHT_DOWN, x, y, 1);
                post_mouse(RIGHT_UP, x, y, 1);
                format!("Right-clicked at ({x:.0}, {y:.0}).")
            }
            "double_click" => {
                for _ in 0..2 {
                    post_mouse(LEFT_DOWN, x, y, 0);
                    post_mouse(LEFT_UP, x, y, 0);
                }
                format!("Double-clicked at ({x:.0}, {y:.0}).")
            }
            _ => {
                post_mouse(LEFT_DOWN, x, y, 0);
                post_mouse(LEFT_UP, x, y, 0);
                format!("Clicked at ({x:.0}, {y:.0}).")
            }
        }
    }

    pub(super) fn r#move(x: f64, y: f64) -> String {
        post_mouse(MOUSE_MOVED, x, y, 0);
        format!("Moved pointer to ({x:.0}, {y:.0}).")
    }

    pub(super) fn scroll(dx: i64, dy: i64) -> String {
        let dx = dx.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let dy = dy.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        unsafe {
            let ev =
                CGEventCreateScrollWheelEvent2(std::ptr::null_mut(), SCROLL_LINE, 2, dy, dx, 0);
            if !ev.is_null() {
                CGEventPost(0, ev);
                CFRelease(ev);
            }
        }
        format!("Scrolled dx={dx} dy={dy}.")
    }

    pub(super) fn paste(text: &str) -> String {
        let mut child = match Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
            Ok(c) => c,
            Err(e) => return format!("computer paste failed: pbcopy unavailable: {e}"),
        };
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write as _;
            if stdin.write_all(text.as_bytes()).is_err() {
                return "computer paste failed: could not write clipboard".to_string();
            }
        }
        if let Ok(status) = child.wait() {
            if !status.success() {
                return "computer paste failed: pbcopy exited non-zero".to_string();
            }
        }
        // Cmd+V
        let v_code = 9u16;
        post_key(v_code, true, FLAG_COMMAND);
        post_key(v_code, false, FLAG_COMMAND);
        "Pasted text via native clipboard + CGEvent Cmd+V.".to_string()
    }
}

#[cfg(target_os = "macos")]
fn platform_type(text: &str) -> String {
    native::type_text(text)
}
#[cfg(target_os = "macos")]
fn platform_key(key: &str, mods: &[String]) -> String {
    native::key(key, mods)
}
#[cfg(target_os = "macos")]
fn platform_click(x: f64, y: f64, op: &str) -> String {
    native::click(x, y, op)
}
#[cfg(target_os = "macos")]
fn platform_move(x: f64, y: f64) -> String {
    native::r#move(x, y)
}
#[cfg(target_os = "macos")]
fn platform_scroll(dx: i64, dy: i64) -> String {
    native::scroll(dx, dy)
}
#[cfg(target_os = "macos")]
fn platform_paste(text: &str) -> String {
    native::paste(text)
}

#[cfg(not(target_os = "macos"))]
fn platform_type(_text: &str) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(target_os = "macos"))]
fn platform_key(_key: &str, _mods: &[String]) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(target_os = "macos"))]
fn platform_click(_x: f64, _y: f64, _op: &str) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(target_os = "macos"))]
fn platform_move(_x: f64, _y: f64) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(target_os = "macos"))]
fn platform_scroll(_dx: i64, _dy: i64) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(target_os = "macos"))]
fn platform_paste(_text: &str) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_points_and_unknown_ops_are_explicit() {
        let v = json!({"x": "12", "y": 34});
        assert_eq!(parse_point(&v), Some((12, 34)));
        assert_eq!(parse_point(&json!({"x": 1})), None);
        let mut ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            std::env::temp_dir(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let out = exec_computer(&mut ctx, &json!({"op": "definitely-not-an-op"}));
        assert!(out.contains("unknown op"), "{out}");
    }
}

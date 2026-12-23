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
        match native::capture_screen(&path) {
            Ok(()) => format!("Screenshot saved (native CoreGraphics): {}", path.display()),
            Err(native_err) => match Command::new("screencapture").arg("-x").arg(&path).output() {
                Ok(o) if o.status.success() => {
                    format!("Screenshot saved: {}", path.display())
                }
                Ok(o) => format!(
                    "computer screenshot failed: native: {native_err}; screencapture: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => {
                    format!("computer screenshot failed: native: {native_err}; screencapture: {e}")
                }
            },
        }
    }
    #[cfg(target_os = "windows")]
    {
        match win::capture_screen(&path) {
            Ok(()) => format!("Screenshot saved: {}", path.display()),
            Err(e) => format!("computer screenshot failed: {e}"),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match linux::capture_screen(&path) {
            Ok(()) => format!("Screenshot saved: {}", path.display()),
            Err(e) => format!("computer screenshot failed: {e}"),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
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
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCreateImage(display: u32) -> *mut c_void;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGImageGetBytesPerRow(image: *mut c_void) -> usize;
        fn CGImageGetBitsPerPixel(image: *mut c_void) -> usize;
        fn CGImageGetBitmapInfo(image: *mut c_void) -> u32;
        fn CGImageGetDataProvider(image: *mut c_void) -> *mut c_void;
        fn CGDataProviderCopyData(provider: *mut c_void) -> *mut c_void;
        fn CFDataGetBytePtr(data: *mut c_void) -> *const u8;
        fn CFDataGetLength(data: *mut c_void) -> isize;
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

    pub(super) fn capture_screen(path: &std::path::Path) -> Result<(), String> {
        unsafe {
            let display = CGMainDisplayID();
            let image = CGDisplayCreateImage(display);
            if image.is_null() {
                return Err("CGDisplayCreateImage returned null".to_string());
            }
            let width = CGImageGetWidth(image);
            let height = CGImageGetHeight(image);
            let bpr = CGImageGetBytesPerRow(image);
            let bpp = CGImageGetBitsPerPixel(image);
            let bitmap_info = CGImageGetBitmapInfo(image);
            let provider = CGImageGetDataProvider(image);
            let data = if provider.is_null() {
                std::ptr::null_mut()
            } else {
                CGDataProviderCopyData(provider)
            };
            if data.is_null() || width == 0 || height == 0 || bpp != 32 {
                if !data.is_null() {
                    CFRelease(data);
                }
                CFRelease(image);
                return Err(format!(
                    "unsupported CGImage layout (w={width}, h={height}, bpp={bpp}, info={bitmap_info})"
                ));
            }
            let ptr = CFDataGetBytePtr(data);
            let len = CFDataGetLength(data) as usize;
            if ptr.is_null() || len < bpr.saturating_mul(height) {
                CFRelease(data);
                CFRelease(image);
                return Err("CGImage data buffer unavailable".to_string());
            }
            let bytes = std::slice::from_raw_parts(ptr, len);
            let mut rgb = vec![0u8; width * height * 3];
            let byte_order_little = (bitmap_info & 0x2000) != 0;
            let alpha_first = (bitmap_info & 0x1f) == 1 || (bitmap_info & 0x1f) == 2;
            for y in 0..height {
                let row = &bytes[y * bpr..y * bpr + width * 4];
                for x in 0..width {
                    let p = &row[x * 4..x * 4 + 4];
                    let (r, g, b) = if byte_order_little {
                        if alpha_first {
                            (p[2], p[1], p[0])
                        } else {
                            (p[1], p[2], p[3])
                        }
                    } else if alpha_first {
                        (p[1], p[2], p[3])
                    } else {
                        (p[2], p[1], p[0])
                    };
                    let o = (y * width + x) * 3;
                    rgb[o] = r;
                    rgb[o + 1] = g;
                    rgb[o + 2] = b;
                }
            }
            CFRelease(data);
            CFRelease(image);
            crate::snapcompact::write_png_rgb(path, &rgb, width as u32, height as u32)
                .map_err(|e| format!("write screenshot PNG: {e}"))
        }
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

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(clippy::upper_case_acronyms)]
    struct MOUSEINPUT {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: u32,
        time: u32,
        extra_info: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(clippy::upper_case_acronyms)]
    struct KEYBDINPUT {
        vk: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra_info: usize,
    }
    #[repr(C)]
    union INPUT_UNION {
        mi: MOUSEINPUT,
        ki: KEYBDINPUT,
    }
    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    struct INPUT {
        kind: u32,
        data: INPUT_UNION,
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn mouse_event(flags: u32, dx: u32, dy: u32, data: u32, extra: usize);
        fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
        fn SendInput(count: u32, inputs: *const INPUT, size: i32) -> u32;
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn SetClipboardData(fmt: u32, mem: *mut c_void) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(h: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h: *mut c_void) -> i32;
    }

    const KEYUP: u32 = 0x0002;
    const UNICODE: u32 = 0x0004;
    const LEFT_DOWN: u32 = 0x0002;
    const LEFT_UP: u32 = 0x0004;
    const RIGHT_DOWN: u32 = 0x0008;
    const RIGHT_UP: u32 = 0x0010;
    const WHEEL: u32 = 0x0800;

    fn vk(name: &str) -> Option<u8> {
        let lower = name.to_ascii_lowercase();
        Some(match lower.as_str() {
            "return" | "enter" => 0x0D,
            "tab" => 0x09,
            "space" => 0x20,
            "backspace" => 0x08,
            "delete" => 0x2E,
            "escape" | "esc" => 0x1B,
            "left" => 0x25,
            "up" => 0x26,
            "right" => 0x27,
            "down" => 0x28,
            "home" => 0x24,
            "end" => 0x23,
            "pageup" => 0x21,
            "pagedown" => 0x22,
            "shift" => 0x10,
            "control" | "ctrl" => 0x11,
            "option" | "alt" => 0x12,
            "command" | "cmd" | "meta" | "super" => 0x5B,
            _ => {
                let mut chars = lower.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                if ch.is_ascii_lowercase() {
                    ch.to_ascii_uppercase() as u8
                } else if ch.is_ascii_digit() {
                    ch as u8
                } else {
                    return None;
                }
            }
        })
    }

    fn tap(vk_code: u8) {
        unsafe {
            keybd_event(vk_code, 0, 0, 0);
            keybd_event(vk_code, 0, KEYUP, 0);
        }
    }

    fn modifier_down(mods: &[String]) -> Vec<u8> {
        let mut held = Vec::new();
        for m in mods {
            if matches!(
                m.trim().to_ascii_lowercase().as_str(),
                "shift" | "control" | "ctrl" | "option" | "alt" | "command" | "cmd" | "meta"
            ) {
                if let Some(code) = vk(m) {
                    unsafe { keybd_event(code, 0, 0, 0) };
                    held.push(code);
                }
            }
        }
        held
    }

    fn send_key(kind: u16, scan: u16, flags: u32) {
        let input = INPUT {
            kind: 1,
            data: INPUT_UNION {
                ki: KEYBDINPUT {
                    vk: kind,
                    scan,
                    flags,
                    time: 0,
                    extra_info: 0,
                },
            },
        };
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub(super) fn r#type(text: &str) -> String {
        for ch in text.chars() {
            if ch == '\n' {
                tap(0x0D);
            } else if ch == '\t' {
                tap(0x09);
            } else {
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    send_key(0, *unit, UNICODE);
                    send_key(0, *unit, UNICODE | KEYUP);
                }
            }
        }
        format!("Typed {} character(s).", text.chars().count())
    }

    pub(super) fn key(name: &str, mods: &[String]) -> String {
        let Some(code) = vk(name) else {
            return format!("computer error: unknown key `{name}`");
        };
        let held = modifier_down(mods);
        tap(code);
        for code in held.into_iter().rev() {
            unsafe { keybd_event(code, 0, KEYUP, 0) };
        }
        format!("Pressed key: {name}")
    }

    pub(super) fn click(x: f64, y: f64, op: &str) -> String {
        unsafe { SetCursorPos(x as i32, y as i32) };
        match op {
            "right_click" => unsafe {
                mouse_event(RIGHT_DOWN, 0, 0, 0, 0);
                mouse_event(RIGHT_UP, 0, 0, 0, 0);
            },
            "double_click" => {
                for _ in 0..2 {
                    unsafe {
                        mouse_event(LEFT_DOWN, 0, 0, 0, 0);
                        mouse_event(LEFT_UP, 0, 0, 0, 0);
                    }
                }
            }
            _ => unsafe {
                mouse_event(LEFT_DOWN, 0, 0, 0, 0);
                mouse_event(LEFT_UP, 0, 0, 0, 0);
            },
        }
        format!("Clicked at ({x:.0}, {y:.0}).")
    }

    pub(super) fn r#move(x: f64, y: f64) -> String {
        unsafe { SetCursorPos(x as i32, y as i32) };
        format!("Moved pointer to ({x:.0}, {y:.0}).")
    }

    pub(super) fn scroll(dx: i64, dy: i64) -> String {
        unsafe {
            if dy != 0 {
                mouse_event(WHEEL, 0, 0, (dy * 120) as u32, 0);
            }
            if dx != 0 {
                mouse_event(0x01000, 0, 0, (dx * 120) as u32, 0);
            }
        }
        format!("Scrolled dx={dx} dy={dy}.")
    }

    pub(super) fn paste(text: &str) -> String {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        unsafe {
            let h = GlobalAlloc(0x0002, bytes);
            if h.is_null() {
                return "computer paste failed: GlobalAlloc".to_string();
            }
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                return "computer paste failed: GlobalLock".to_string();
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(h);
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return "computer paste failed: OpenClipboard".to_string();
            }
            EmptyClipboard();
            SetClipboardData(13, h);
            CloseClipboard();
            keybd_event(0x11, 0, 0, 0);
            tap(0x56);
            keybd_event(0x11, 0, KEYUP, 0);
        }
        "Pasted text via clipboard + Ctrl+V.".to_string()
    }

    pub(super) fn capture_screen(path: &std::path::Path) -> Result<(), String> {
        let ps = format!(
            "$b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds; $bmp=New-Object System.Drawing.Bitmap $b.Width,$b.Height; $g=[System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size); $bmp.Save('{}');",
            path.display().to_string().replace('\'', "''")
        );
        let status = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Add-Type -AssemblyName System.Windows.Forms,System.Drawing; {ps}"),
            ])
            .output()
            .map_err(|e| format!("powershell unavailable: {e}"))?
            .status;
        if status.success() {
            Ok(())
        } else {
            Err("powershell screenshot failed".to_string())
        }
    }
}

#[cfg(target_os = "windows")]
fn platform_type(text: &str) -> String {
    win::r#type(text)
}
#[cfg(target_os = "windows")]
fn platform_key(key: &str, mods: &[String]) -> String {
    win::key(key, mods)
}
#[cfg(target_os = "windows")]
fn platform_click(x: f64, y: f64, op: &str) -> String {
    win::click(x, y, op)
}
#[cfg(target_os = "windows")]
fn platform_move(x: f64, y: f64) -> String {
    win::r#move(x, y)
}
#[cfg(target_os = "windows")]
fn platform_scroll(dx: i64, dy: i64) -> String {
    win::scroll(dx, dy)
}
#[cfg(target_os = "windows")]
fn platform_paste(text: &str) -> String {
    win::paste(text)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::process::Stdio;
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::xproto::{self, ConnectionExt as _};
    use x11rb::protocol::xtest::{self, ConnectionExt as _};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    fn connect() -> Result<(RustConnection, usize), String> {
        let (conn, screen) =
            x11rb::connect(None).map_err(|e| format!("cannot open X display: {e}"))?;
        match conn.extension_information(xtest::X11_EXTENSION_NAME) {
            Ok(Some(_)) => Ok((conn, screen)),
            Ok(None) => Err("XTest extension is not available on this X server".to_string()),
            Err(e) => Err(format!("XTest extension query failed: {e}")),
        }
    }

    fn root(conn: &RustConnection, screen: usize) -> xproto::Window {
        conn.setup().roots[screen].root
    }

    fn fake(
        conn: &RustConnection,
        type_: u8,
        detail: u8,
        root: xproto::Window,
        x: i16,
        y: i16,
    ) -> Result<(), String> {
        conn.xtest_fake_input(type_, detail, 0, root, x, y, 0)
            .map_err(|e| e.to_string())?;
        conn.sync().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn key_sym(name: &str) -> Option<u32> {
        let lower = name.to_ascii_lowercase();
        let sym = match lower.as_str() {
            "return" | "enter" => 0xff0d,
            "tab" => 0xff09,
            "space" => 0x20,
            "backspace" => 0xff08,
            "delete" => 0xffff,
            "escape" | "esc" => 0xff1b,
            "home" => 0xff50,
            "end" => 0xff57,
            "pageup" => 0xff55,
            "pagedown" => 0xff56,
            "left" | "arrowleft" => 0xff51,
            "up" | "arrowup" => 0xff52,
            "right" | "arrowright" => 0xff53,
            "down" | "arrowdown" => 0xff54,
            "f1" => 0xffbe,
            "f2" => 0xffbf,
            "f3" => 0xffc0,
            "f4" => 0xffc1,
            "f5" => 0xffc2,
            "f6" => 0xffc3,
            "f7" => 0xffc4,
            "f8" => 0xffc5,
            "f9" => 0xffc6,
            "f10" => 0xffc7,
            "f11" => 0xffc8,
            "f12" => 0xffc9,
            _ => {
                let mut chars = lower.chars();
                let ch = chars.next()?;
                if chars.next().is_some() || !ch.is_ascii_graphic() {
                    return None;
                }
                ch as u32
            }
        };
        Some(sym)
    }

    fn keycode(conn: &RustConnection, sym: u32) -> Option<u8> {
        let setup = conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        let count = max.saturating_sub(min).saturating_add(1);
        let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
            if chunk.contains(&sym) {
                return Some(min.saturating_add(i as u8));
            }
        }
        None
    }

    fn tap(conn: &RustConnection, root: xproto::Window, code: u8) -> Result<(), String> {
        fake(conn, xproto::KEY_PRESS_EVENT, code, root, 0, 0)?;
        fake(conn, xproto::KEY_RELEASE_EVENT, code, root, 0, 0)
    }

    pub(super) fn r#type(text: &str) -> String {
        let (conn, screen) = match connect() {
            Ok(v) => v,
            Err(e) => return format!("computer type failed: {e}"),
        };
        let root = root(&conn, screen);
        let spare = conn.setup().max_keycode;
        let original = conn
            .get_keyboard_mapping(spare, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.keysyms);
        for ch in text.chars() {
            let sym: u32 = match ch {
                '\n' => 0xff0d,
                '\t' => 0xff09,
                c if (c as u32) >= 0x20 && (c as u32) <= 0x7e => c as u32,
                c => 0x0100_0000 | (c as u32),
            };
            if conn.change_keyboard_mapping(1, spare, 1, &[sym]).is_err() {
                return "computer type failed: XChangeKeyboardMapping".to_string();
            }
            if let Err(e) = conn.sync() {
                return format!("computer type failed: {e}");
            }
            if let Err(e) = tap(&conn, root, spare) {
                return format!("computer type failed: {e}");
            }
        }
        if let Some(orig) = original {
            if !orig.is_empty() {
                let per = orig.len().min(u8::MAX as usize) as u8;
                let _ = conn.change_keyboard_mapping(1, spare, per, &orig);
                let _ = conn.sync();
            }
        }
        format!("Typed {} character(s).", text.chars().count())
    }

    pub(super) fn key(name: &str, mods: &[String]) -> String {
        let (conn, screen) = match connect() {
            Ok(v) => v,
            Err(e) => return format!("computer key failed: {e}"),
        };
        let root = root(&conn, screen);
        let Some(sym) = key_sym(name) else {
            return format!("computer error: unknown key `{name}`");
        };
        let Some(code) = keycode(&conn, sym) else {
            return format!("computer error: no keycode for `{name}`");
        };
        let mut held = Vec::new();
        for m in mods {
            let sym = match m.trim().to_ascii_lowercase().as_str() {
                "shift" => 0xffe1,
                "control" | "ctrl" => 0xffe3,
                "option" | "alt" => 0xffe9,
                "command" | "cmd" | "meta" | "super" => 0xffeb,
                _ => continue,
            };
            if let Some(c) = keycode(&conn, sym) {
                if fake(&conn, xproto::KEY_PRESS_EVENT, c, root, 0, 0).is_ok() {
                    held.push(c);
                }
            }
        }
        let result = tap(&conn, root, code);
        for c in held.into_iter().rev() {
            let _ = fake(&conn, xproto::KEY_RELEASE_EVENT, c, root, 0, 0);
        }
        match result {
            Ok(()) => format!("Pressed key: {name}"),
            Err(e) => format!("computer key failed: {e}"),
        }
    }

    pub(super) fn click(x: f64, y: f64, op: &str) -> String {
        let (conn, screen) = match connect() {
            Ok(v) => v,
            Err(e) => return format!("computer click failed: {e}"),
        };
        let root = root(&conn, screen);
        if let Err(e) = fake(
            &conn,
            xproto::MOTION_NOTIFY_EVENT,
            0,
            root,
            x as i16,
            y as i16,
        ) {
            return format!("computer click failed: {e}");
        }
        let button = if op == "right_click" { 3 } else { 1 };
        let count = if op == "double_click" { 2 } else { 1 };
        for _ in 0..count {
            if let Err(e) = fake(&conn, xproto::BUTTON_PRESS_EVENT, button, root, 0, 0) {
                return format!("computer click failed: {e}");
            }
            if let Err(e) = fake(&conn, xproto::BUTTON_RELEASE_EVENT, button, root, 0, 0) {
                return format!("computer click failed: {e}");
            }
        }
        format!("Clicked at ({x:.0}, {y:.0}).")
    }

    pub(super) fn r#move(x: f64, y: f64) -> String {
        let (conn, screen) = match connect() {
            Ok(v) => v,
            Err(e) => return format!("computer move failed: {e}"),
        };
        let root = root(&conn, screen);
        if let Err(e) = conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x as i16, y as i16) {
            return format!("computer move failed: {e}");
        }
        let _ = conn.sync();
        format!("Moved pointer to ({x:.0}, {y:.0}).")
    }

    pub(super) fn scroll(dx: i64, dy: i64) -> String {
        let (conn, screen) = match connect() {
            Ok(v) => v,
            Err(e) => return format!("computer scroll failed: {e}"),
        };
        let root = root(&conn, screen);
        let button = if dy > 0 { 4 } else { 5 };
        for _ in 0..dy.abs() {
            let _ = fake(&conn, xproto::BUTTON_PRESS_EVENT, button, root, 0, 0);
            let _ = fake(&conn, xproto::BUTTON_RELEASE_EVENT, button, root, 0, 0);
        }
        let hbutton = if dx > 0 { 7 } else { 6 };
        for _ in 0..dx.abs() {
            let _ = fake(&conn, xproto::BUTTON_PRESS_EVENT, hbutton, root, 0, 0);
            let _ = fake(&conn, xproto::BUTTON_RELEASE_EVENT, hbutton, root, 0, 0);
        }
        format!("Scrolled dx={dx} dy={dy}.")
    }

    pub(super) fn paste(text: &str) -> String {
        for clip in ["xclip", "xsel"] {
            let mut cmd = Command::new(clip);
            if clip == "xclip" {
                cmd.args(["-selection", "clipboard"]);
            } else {
                cmd.args(["--clipboard", "--input"]);
            }
            if let Ok(mut child) = cmd.stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write as _;
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().map(|s| s.success()).unwrap_or(false) {
                    return key("v", &["control".to_string()]);
                }
            }
        }
        "computer paste failed: install xclip or xsel for clipboard access".to_string()
    }

    pub(super) fn capture_screen(path: &std::path::Path) -> Result<(), String> {
        for (bin, args) in [
            ("scrot", vec![path.to_string_lossy().to_string()]),
            (
                "import",
                vec![
                    "-window".to_string(),
                    "root".to_string(),
                    path.to_string_lossy().to_string(),
                ],
            ),
        ] {
            if let Ok(out) = Command::new(bin).args(&args).output() {
                if out.status.success() {
                    return Ok(());
                }
            }
        }
        Err("no X11 screenshot helper (scrot/import) available".to_string())
    }
}

#[cfg(target_os = "linux")]
fn platform_type(text: &str) -> String {
    linux::r#type(text)
}
#[cfg(target_os = "linux")]
fn platform_key(key: &str, mods: &[String]) -> String {
    linux::key(key, mods)
}
#[cfg(target_os = "linux")]
fn platform_click(x: f64, y: f64, op: &str) -> String {
    linux::click(x, y, op)
}
#[cfg(target_os = "linux")]
fn platform_move(x: f64, y: f64) -> String {
    linux::r#move(x, y)
}
#[cfg(target_os = "linux")]
fn platform_scroll(dx: i64, dy: i64) -> String {
    linux::scroll(dx, dy)
}
#[cfg(target_os = "linux")]
fn platform_paste(text: &str) -> String {
    linux::paste(text)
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

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_type(_text: &str) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_key(_key: &str, _mods: &[String]) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_click(_x: f64, _y: f64, _op: &str) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_move(_x: f64, _y: f64) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_scroll(_dx: i64, _dy: i64) -> String {
    "computer input is not implemented on this platform in this build".to_string()
}
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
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

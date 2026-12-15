//! Desktop automation tool (`computer`) for macOS hosts.
//!
//! Ops: `screenshot`, `type`, `key`, `click`, `move`, `scroll`, `paste`.
//! Uses native macOS binaries (`screencapture`, `osascript`, `cliclick` when present);
//! everywhere else returns an explicit unsupported error rather than pretending.

use super::*;

fn apple_script_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn osa(script: &str) -> Result<String, String> {
    let out = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|e| format!("osascript unavailable: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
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

fn run_cliclick(cmd: &str) -> Result<String, String> {
    let out = Command::new("cliclick")
        .arg(cmd)
        .output()
        .map_err(|e| format!("cliclick unavailable ({e}); install with `brew install cliclick`"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok("ok".to_string())
}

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
        "screenshot" | "screencapture" | "capture" => {
            let path = screenshot_path(args);
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return format!("computer error: could not create screenshot dir: {e}");
                }
            }
            #[cfg(target_os = "macos")]
            {
                let out = Command::new("screencapture")
                    .arg("-x")
                    .arg(&path)
                    .output();
                match out {
                    Ok(o) if o.status.success() => {
                        format!("Screenshot saved: {}", path.display())
                    }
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
                "computer screenshot is only implemented on macOS".to_string()
            }
        }
        "type" | "text" => {
            let text = get_str_alias(args, &["text", "value", "input"]);
            if text.is_empty() {
                return "computer error: op='type' requires `text`.".to_string();
            }
            let script = format!(
                "tell application \"System Events\" to keystroke \"{}\"",
                apple_script_string(text)
            );
            match osa(&script) {
                Ok(_) => format!("Typed {} character(s).", text.chars().count()),
                Err(e) => format!("computer type failed: {e}"),
            }
        }
        "key" | "press" => {
            let key = get_str_alias(args, &["key", "keys", "name"]);
            if key.is_empty() {
                return "computer error: op='key' requires `key` (e.g. return, tab, esc or key code)."
                    .to_string();
            }
            let script = if let Ok(code) = key.trim().parse::<u32>() {
                format!("tell application \"System Events\" to key code {code}")
            } else {
                let name = match key.trim().to_ascii_lowercase().as_str() {
                    "enter" => "return",
                    "escape" => "esc",
                    "space" => "space",
                    "tab" => "tab",
                    "backspace" => "delete",
                    "up" | "down" | "left" | "right" => "arrow",
                    _ => key.trim(),
                };
                let modifiers: Vec<String> = args
                    .get("modifiers")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let using = if modifiers.is_empty() {
                    String::new()
                } else {
                    format!(" using {{{} down}}", modifiers.join(" down, "))
                };
                format!(
                    "tell application \"System Events\" to key \"{}\"{}",
                    apple_script_string(name),
                    using
                )
            };
            match osa(&script) {
                Ok(_) => format!("Pressed key: {key}"),
                Err(e) => format!("computer key failed: {e}"),
            }
        }
        "click" | "double_click" | "right_click" => {
            let Some((x, y)) = parse_point(args) else {
                return "computer error: op='click' requires numeric `x` and `y`.".to_string();
            };
            let verb = match op.as_str() {
                "double_click" => "dc",
                "right_click" => "rc",
                _ => "c",
            };
            match run_cliclick(&format!("{verb}:{x},{y}")) {
                Ok(_) => format!("Clicked at ({x}, {y})."),
                Err(e) => format!("computer click failed: {e}"),
            }
        }
        "move" => {
            let Some((x, y)) = parse_point(args) else {
                return "computer error: op='move' requires numeric `x` and `y`.".to_string();
            };
            match run_cliclick(&format!("m:{x},{y}")) {
                Ok(_) => format!("Moved pointer to ({x}, {y})."),
                Err(e) => format!("computer move failed: {e}"),
            }
        }
        "scroll" => {
            let dy = args
                .get("dy")
                .or_else(|| args.get("amount"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dx = args.get("dx").and_then(Value::as_i64).unwrap_or(0);
            let mut cmds = Vec::new();
            if dy != 0 {
                cmds.push(format!("{}:{}", if dy < 0 { "wu" } else { "wd" }, dy.abs()));
            }
            if dx != 0 {
                cmds.push(format!("{}:{}", if dx < 0 { "wl" } else { "wr" }, dx.abs()));
            }
            if cmds.is_empty() {
                return "computer error: op='scroll' requires nonzero `dy` or `dx`.".to_string();
            }
            match run_cliclick(&cmds.join(" ")) {
                Ok(_) => format!("Scrolled dx={dx} dy={dy}."),
                Err(e) => format!("computer scroll failed: {e}"),
            }
        }
        "paste" => {
            let text = get_str_alias(args, &["text", "value"]);
            if text.is_empty() {
                return "computer error: op='paste' requires `text`.".to_string();
            }
            let escaped = apple_script_string(text);
            let script = format!(
                "set the clipboard to \"{escaped}\"\ntell application \"System Events\" to keystroke \"v\" using command down"
            );
            match osa(&script) {
                Ok(_) => "Pasted text via clipboard.".to_string(),
                Err(e) => format!("computer paste failed: {e}"),
            }
        }
        other => format!(
            "computer error: unknown op `{other}`. Supported: screenshot, type, key, click, double_click, right_click, move, scroll, paste."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_script_escaping_and_points() {
        assert_eq!(apple_script_string("a\"b\\c"), "a\\\"b\\\\c");
        let v = json!({"x": "12", "y": 34});
        assert_eq!(parse_point(&v), Some((12, 34)));
        assert_eq!(parse_point(&json!({"x": 1})), None);
    }
}

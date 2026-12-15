//! Media tools: `tts` (speech synthesis) and `generate_image` (OpenAI-compatible images API).

use super::*;

#[cfg(test)]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn decode_b64(input: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in bytes {
        if b == b'=' {
            break;
        }
        let Some(v) = val(b) else {
            return Err(format!("invalid base64 byte: {b}"));
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

pub(crate) fn exec_tts(_ctx: &mut ToolContext, args: &Value) -> String {
    let text = get_str_alias(args, &["text", "message", "input"]);
    if text.trim().is_empty() {
        return "tts error: `text` is required.".to_string();
    }
    let voice = get_str_alias(args, &["voice"]);
    let rate = args.get("rate").and_then(Value::as_u64).unwrap_or(0);
    let raw_path = get_str_alias(args, &["path", "file", "output", "output_path"]);
    let path = if raw_path.trim().is_empty() {
        None
    } else {
        Some(expand_tilde(raw_path.trim()))
    };

    // Cloud speech models first (OMP parity: OpenAI-compatible /audio/speech).
    let api_key = std::env::var("SPAVN_TTS_API_KEY")
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .unwrap_or_default();
    let mut cloud_error: Option<String> = None;
    if !api_key.trim().is_empty() {
        let base = std::env::var("SPAVN_TTS_API_URL")
            .or_else(|_| std::env::var("OPENAI_BASE_URL"))
            .or_else(|_| std::env::var("OPENAI_API_BASE"))
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
        let url = format!("{}/audio/speech", base.trim_end_matches('/'));
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("tts-1");
        let voice_name = if voice.trim().is_empty() {
            "alloy"
        } else {
            voice.trim()
        };
        let out_path = path.clone().unwrap_or_else(|| {
            crate::config::spavn_dir().join("tts").join(format!(
                "speech-{}.mp3",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            ))
        });
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                out_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
            })
            .unwrap_or_else(|| "mp3".to_string());
        let body = json!({
            "model": model,
            "input": text,
            "voice": voice_name,
            "response_format": format,
        });
        let auth = format!("Bearer {}", api_key.trim());
        match crate::http::post_json_bytes(
            &url,
            &body.to_string(),
            &[("Authorization", auth.as_str())],
            120,
        ) {
            Ok((status, bytes)) if (200..300).contains(&status) => {
                if let Some(parent) = out_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&out_path, bytes) {
                    Ok(()) => {
                        return format!(
                            "TTS saved: {} (model={}, voice={}, format={})",
                            out_path.display(),
                            model,
                            voice_name,
                            format
                        )
                    }
                    Err(e) => {
                        cloud_error = Some(format!("tts write failed: {e}"));
                    }
                }
            }
            Ok((status, bytes)) => {
                cloud_error = Some(format!(
                    "tts API error ({status}): {}",
                    String::from_utf8_lossy(&bytes)
                        .chars()
                        .take(400)
                        .collect::<String>()
                ));
            }
            Err(e) => {
                cloud_error = Some(format!("tts HTTP error: {e}"));
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(err) = cloud_error {
        return err;
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("say");
        if !voice.trim().is_empty() {
            cmd.arg("-v").arg(voice.trim());
        }
        if rate > 0 {
            cmd.arg("-r").arg(rate.to_string());
        }
        if let Some(p) = &path {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            cmd.arg("-o").arg(p);
        }
        cmd.arg(text);
        match cmd.output() {
            Ok(o) if o.status.success() => match path {
                Some(p) => format!("TTS saved: {}", p.display()),
                None => format!("Spoke {} character(s).", text.chars().count()),
            },
            Ok(o) => format!(
                "tts failed: {}{}",
                String::from_utf8_lossy(&o.stderr).trim(),
                cloud_error
                    .as_deref()
                    .map(|e| format!(" (cloud: {e})"))
                    .unwrap_or_default()
            ),
            Err(e) => format!(
                "tts unavailable (`say`): {e}{}",
                cloud_error
                    .as_deref()
                    .map(|c| format!(" (cloud: {c})"))
                    .unwrap_or_default()
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (voice, rate, path);
        "tts is only implemented on macOS (`say`) in this build".to_string()
    }
}

pub(crate) fn exec_generate_image(_ctx: &mut ToolContext, args: &Value) -> String {
    let prompt = get_str_alias(args, &["prompt", "text", "description"]);
    if prompt.trim().is_empty() {
        return "generate_image error: `prompt` is required.".to_string();
    }
    let api_key = std::env::var("SPAVN_IMAGE_API_KEY")
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .unwrap_or_default();
    if api_key.trim().is_empty() {
        return "generate_image error: no API key (set SPAVN_IMAGE_API_KEY or OPENAI_API_KEY)."
            .to_string();
    }
    let base = std::env::var("SPAVN_IMAGE_API_URL")
        .or_else(|_| std::env::var("OPENAI_BASE_URL"))
        .or_else(|_| std::env::var("OPENAI_API_BASE"))
        .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
    let url = format!("{}/images/generations", base.trim_end_matches('/'));
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("dall-e-3");
    let size = args
        .get("size")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("1024x1024");
    let n = args.get("n").and_then(Value::as_u64).unwrap_or(1);
    let body = json!({
        "model": model,
        "prompt": prompt,
        "n": n,
        "size": size,
        "response_format": "b64_json"
    });
    let auth = format!("Bearer {}", api_key.trim());
    let (status, text) = match crate::http::post_json(
        &url,
        &body.to_string(),
        &[("Authorization", auth.as_str())],
        120,
    ) {
        Ok(r) => r,
        Err(e) => return format!("generate_image HTTP error: {e}"),
    };
    if !(200..300).contains(&status) {
        return format!(
            "generate_image API error ({status}): {}",
            text.chars().take(600).collect::<String>()
        );
    }
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let Some(data) = parsed.get("data").and_then(Value::as_array) else {
        return format!(
            "generate_image returned unexpected payload: {}",
            text.chars().take(400).collect::<String>()
        );
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let raw_path = get_str_alias(args, &["path", "file", "output", "output_path"]);
    let mut saved = Vec::new();
    for (i, item) in data.iter().enumerate() {
        let bytes = if let Some(url) = item.get("url").and_then(Value::as_str) {
            match crate::http::get_bytes_public(url, &[], 120, 64 * 1024 * 1024) {
                Ok((status, _body, bytes)) if (200..300).contains(&status) => bytes,
                Ok((status, body, _)) => {
                    return format!(
                        "generate_image download error ({status}): {}",
                        body.chars().take(300).collect::<String>()
                    )
                }
                Err(e) => return format!("generate_image download failed: {e}"),
            }
        } else if let Some(b64) = item.get("b64_json").and_then(Value::as_str) {
            match decode_b64(b64) {
                Ok(bytes) => bytes,
                Err(e) => return format!("generate_image b64 decode failed: {e}"),
            }
        } else {
            continue;
        };
        let path = if !raw_path.trim().is_empty() && data.len() == 1 {
            expand_tilde(raw_path.trim())
        } else {
            let base_name = if !raw_path.trim().is_empty() {
                let p = expand_tilde(raw_path.trim());
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("image")
                    .to_string();
                let ext = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("png")
                    .to_string();
                let parent = p.parent().unwrap_or_else(|| std::path::Path::new("."));
                parent.join(format!("{stem}-{i}.{ext}"))
            } else {
                crate::config::spavn_dir()
                    .join("images")
                    .join(format!("image-{stamp}-{i}.png"))
            };
            base_name
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&path, bytes) {
            return format!("generate_image write failed: {e}");
        }
        saved.push(path);
    }
    if saved.is_empty() {
        return "generate_image returned no image data.".to_string();
    }
    format!(
        "Generated image(s):\n{}",
        saved
            .iter()
            .map(|p| format!("- {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoder_handles_padding_and_urlsafe() {
        assert_eq!(decode_b64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_b64("aGVsbG8").unwrap(), b"hello");
        assert!(decode_b64("!!").is_err());
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}

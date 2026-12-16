//! Snapcompact-style visual archive: renders a pre-compaction transcript to
//! grayscale PNG frames using a built-in 5x7 bitmap font and a dependency-free
//! PNG/zlib encoder. The summary carries the frame paths; spavn's existing
//! image-capable `read` tool lets a vision model read the original history
//! back when the text summary is not enough.
//!
//! This is the Rust-native counterpart of OMP's `packages/snapcompact`: same
//! idea (no LLM call, local rendering, deterministic frames), reduced glyph
//! set and sampled transcript (latest messages that would be discarded).

use crate::router::ChatMessage;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const FRAME_WIDTH: usize = 640;
const CELL_W: usize = 6;
const CELL_H: usize = 12;
const MARGIN: usize = 8;
const MAX_ROWS_PER_FRAME: usize = 58;
const DEFAULT_MAX_FRAMES: usize = 4;
const SYSTEM_FONT_PX: f32 = 11.0;

fn system_font() -> Option<&'static fontdue::Font> {
    static FONT: std::sync::OnceLock<Option<fontdue::Font>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let candidates = [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "C:/Windows/Fonts/arial.ttf",
        ];
        for path in candidates {
            if let Ok(bytes) = fs::read(path) {
                if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
                {
                    return Some(font);
                }
            }
        }
        None
    })
    .as_ref()
}

fn draw_system_text(
    font: &fontdue::Font,
    canvas: &mut [u8],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    text: &str,
) {
    let mut pen_x = x as i32;
    let baseline = y as i32 + (SYSTEM_FONT_PX as i32) + 1;
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, SYSTEM_FONT_PX);
        let gx = pen_x + metrics.xmin;
        let gy = baseline - metrics.ymin - metrics.height as i32;
        for row in 0..metrics.height {
            let py = gy + row as i32;
            if py < 0 || py >= height as i32 {
                continue;
            }
            for col in 0..metrics.width {
                let px = gx + col as i32;
                if px < 0 || px >= width as i32 {
                    continue;
                }
                let alpha = bitmap[row * metrics.width + col];
                if alpha == 0 {
                    continue;
                }
                let idx = py as usize * width + px as usize;
                let bg = canvas[idx] as u16;
                let fg = 0u16;
                canvas[idx] = ((bg * (255 - alpha as u16) + fg * alpha as u16) / 255) as u8;
            }
        }
        pen_x += metrics.advance_width.round() as i32;
    }
}

/// Renders the transcript (skipping the system message) into deterministic PNG
/// frames under `~/.spavn/compaction-frames/<timestamp>-<pid>/`.
pub fn render_compaction_frames(messages: &[ChatMessage], max_frames: usize) -> Vec<PathBuf> {
    if messages.len() <= 1 {
        return Vec::new();
    }
    let max_frames = max_frames.max(1);
    let lines = transcript_lines(messages);
    let max_cols = (FRAME_WIDTH - MARGIN * 2) / CELL_W;
    let mut rows: Vec<String> = Vec::new();
    for line in lines {
        for wrapped in wrap_line(&line, max_cols) {
            rows.push(wrapped);
            if rows.len() >= max_frames * MAX_ROWS_PER_FRAME {
                break;
            }
        }
        if rows.len() >= max_frames * MAX_ROWS_PER_FRAME {
            break;
        }
    }
    if rows.is_empty() {
        return Vec::new();
    }
    static FRAME_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = FRAME_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = crate::config::spavn_dir()
        .join("compaction-frames")
        .join(format!("{}-{}-{}", stamp, std::process::id(), seq));
    if fs::create_dir_all(&dir).is_err() {
        return Vec::new();
    }
    let mut frames = Vec::new();
    for (idx, chunk) in rows.chunks(MAX_ROWS_PER_FRAME).take(max_frames).enumerate() {
        let height = (MARGIN * 2 + chunk.len() * CELL_H).max(32);
        let mut canvas = vec![255u8; FRAME_WIDTH * height];
        let font = system_font();
        for (row_idx, row) in chunk.iter().enumerate() {
            let y = MARGIN + row_idx * CELL_H;
            if let Some(font) = font {
                draw_system_text(font, &mut canvas, FRAME_WIDTH, height, MARGIN, y, row);
            } else {
                draw_text(&mut canvas, FRAME_WIDTH, height, MARGIN, y, row);
            }
        }
        let path = dir.join(format!("frame-{:04}.png", idx + 1));
        if write_png_gray(&path, &canvas, FRAME_WIDTH as u32, height as u32).is_ok() {
            frames.push(path);
        }
    }
    frames
}

/// Returns the frame paths grouped in a context note for compaction summaries.
pub fn render_compaction_note(messages: &[ChatMessage]) -> String {
    let frames = render_compaction_frames(messages, DEFAULT_MAX_FRAMES);
    if frames.is_empty() {
        return String::new();
    }
    let mut note = String::from(
        "\n\n[SPAVN SNAPCOMPACT — pre-compaction transcript rendered as PNG frames; use `read(path)` on a frame when detail is missing]:",
    );
    for path in frames {
        note.push_str(&format!("\n- {}", path.display()));
    }
    note
}

fn transcript_lines(messages: &[ChatMessage]) -> Vec<String> {
    let mut lines = Vec::new();
    let max_lines = DEFAULT_MAX_FRAMES * MAX_ROWS_PER_FRAME * 2;
    for m in messages.iter().skip(1) {
        let role = m.role.to_ascii_uppercase();
        if let Some(content) = &m.content {
            for line in content.lines() {
                let clean = line.trim_end();
                if clean.is_empty() {
                    continue;
                }
                let clipped: String = clean.chars().take(400).collect();
                lines.push(format!("{}: {}", role, clipped));
                if lines.len() >= max_lines {
                    break;
                }
            }
        }
        if let Some(tcs) = &m.tool_calls {
            for tc in tcs {
                let args: String = tc.function.arguments.chars().take(300).collect();
                lines.push(format!("TOOL {} {}", tc.function.name, args));
            }
        }
        if lines.len() >= max_lines {
            break;
        }
    }
    lines
}

fn wrap_line(line: &str, max_cols: usize) -> Vec<String> {
    if max_cols == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max_cols {
        return vec![line.to_string()];
    }
    let mut out = Vec::new();
    for chunk in chars.chunks(max_cols) {
        out.push(chunk.iter().collect());
    }
    out
}

fn draw_text(canvas: &mut [u8], width: usize, height: usize, x: usize, y: usize, text: &str) {
    let mut cursor = x;
    for ch in text.chars() {
        if cursor + 5 >= width || y + 7 >= height {
            break;
        }
        let glyph = glyph_for(ch);
        for (ry, row) in glyph.iter().enumerate() {
            for (rx, bit) in row.chars().enumerate() {
                if bit == '#' {
                    let px = cursor + rx;
                    let py = y + ry;
                    if px < width && py < height {
                        canvas[py * width + px] = 0;
                    }
                }
            }
        }
        cursor += CELL_W;
    }
}

fn glyph_for(ch: char) -> [&'static str; 7] {
    let up = ch.to_ascii_uppercase();
    match up {
        'A' => [
            ".###.", "#...#", "#...#", "#####", "#...#", "#...#", "#...#",
        ],
        'B' => [
            "####.", "#...#", "#...#", "####.", "#...#", "#...#", "####.",
        ],
        'C' => [
            ".###.", "#...#", "#....", "#....", "#....", "#...#", ".###.",
        ],
        'D' => [
            "####.", "#...#", "#...#", "#...#", "#...#", "#...#", "####.",
        ],
        'E' => [
            "#####", "#....", "#....", "####.", "#....", "#....", "#####",
        ],
        'F' => [
            "#####", "#....", "#....", "####.", "#....", "#....", "#....",
        ],
        'G' => [
            ".###.", "#...#", "#....", "#.###", "#...#", "#...#", ".###.",
        ],
        'H' => [
            "#...#", "#...#", "#...#", "#####", "#...#", "#...#", "#...#",
        ],
        'I' => [
            ".###.", "..#..", "..#..", "..#..", "..#..", "..#..", ".###.",
        ],
        'J' => [
            "..###", "...#.", "...#.", "...#.", "...#.", "#..#.", ".##..",
        ],
        'K' => [
            "#...#", "#..#.", "#.#..", "##...", "#.#..", "#..#.", "#...#",
        ],
        'L' => [
            "#....", "#....", "#....", "#....", "#....", "#....", "#####",
        ],
        'M' => [
            "#...#", "##.##", "#.#.#", "#...#", "#...#", "#...#", "#...#",
        ],
        'N' => [
            "#...#", "##..#", "#.#.#", "#..##", "#...#", "#...#", "#...#",
        ],
        'O' => [
            ".###.", "#...#", "#...#", "#...#", "#...#", "#...#", ".###.",
        ],
        'P' => [
            "####.", "#...#", "#...#", "####.", "#....", "#....", "#....",
        ],
        'Q' => [
            ".###.", "#...#", "#...#", "#...#", "#.#.#", "#..#.", ".##.#",
        ],
        'R' => [
            "####.", "#...#", "#...#", "####.", "#.#..", "#..#.", "#...#",
        ],
        'S' => [
            ".####", "#....", "#....", ".###.", "....#", "....#", "####.",
        ],
        'T' => [
            "#####", "..#..", "..#..", "..#..", "..#..", "..#..", "..#..",
        ],
        'U' => [
            "#...#", "#...#", "#...#", "#...#", "#...#", "#...#", ".###.",
        ],
        'V' => [
            "#...#", "#...#", "#...#", "#...#", "#...#", ".#.#.", "..#..",
        ],
        'W' => [
            "#...#", "#...#", "#...#", "#...#", "#.#.#", "##.##", "#...#",
        ],
        'X' => [
            "#...#", "#...#", ".#.#.", "..#..", ".#.#.", "#...#", "#...#",
        ],
        'Y' => [
            "#...#", "#...#", ".#.#.", "..#..", "..#..", "..#..", "..#..",
        ],
        'Z' => [
            "#####", "....#", "...#.", "..#..", ".#...", "#....", "#####",
        ],
        '0' => [
            ".###.", "#...#", "#..##", "#.#.#", "##..#", "#...#", ".###.",
        ],
        '1' => [
            "..#..", ".##..", "..#..", "..#..", "..#..", "..#..", ".###.",
        ],
        '2' => [
            ".###.", "#...#", "....#", "...#.", "..#..", ".#...", "#####",
        ],
        '3' => [
            "####.", "....#", "....#", ".###.", "....#", "....#", "####.",
        ],
        '4' => [
            "...#.", "..##.", ".#.#.", "#..#.", "#####", "...#.", "...#.",
        ],
        '5' => [
            "#####", "#....", "####.", "....#", "....#", "#...#", ".###.",
        ],
        '6' => [
            ".###.", "#....", "#....", "####.", "#...#", "#...#", ".###.",
        ],
        '7' => [
            "#####", "....#", "...#.", "..#..", ".#...", ".#...", ".#...",
        ],
        '8' => [
            ".###.", "#...#", "#...#", ".###.", "#...#", "#...#", ".###.",
        ],
        '9' => [
            ".###.", "#...#", "#...#", ".####", "....#", "....#", ".###.",
        ],
        '.' => [
            ".....", ".....", ".....", ".....", ".....", ".##..", ".##..",
        ],
        ',' => [
            ".....", ".....", ".....", ".....", ".##..", "..#..", ".#...",
        ],
        ':' => [
            ".....", ".##..", ".##..", ".....", ".##..", ".##..", ".....",
        ],
        ';' => [
            ".....", ".##..", ".##..", ".....", ".##..", "..#..", ".#...",
        ],
        '-' => [
            ".....", ".....", ".....", "#####", ".....", ".....", ".....",
        ],
        '_' => [
            ".....", ".....", ".....", ".....", ".....", ".....", "#####",
        ],
        '/' => [
            "....#", "...#.", "...#.", "..#..", ".#...", ".#...", "#....",
        ],
        '\\' => [
            "#....", ".#...", ".#...", "..#..", "...#.", "...#.", "....#",
        ],
        '(' => [
            "...#.", "..#..", ".#...", ".#...", ".#...", "..#..", "...#.",
        ],
        ')' => [
            ".#...", "..#..", "...#.", "...#.", "...#.", "..#..", ".#...",
        ],
        '[' => [
            ".###.", ".#...", ".#...", ".#...", ".#...", ".#...", ".###.",
        ],
        ']' => [
            ".###.", "...#.", "...#.", "...#.", "...#.", "...#.", ".###.",
        ],
        '=' => [
            ".....", ".....", "#####", ".....", "#####", ".....", ".....",
        ],
        '+' => [
            ".....", "..#..", "..#..", "#####", "..#..", "..#..", ".....",
        ],
        '*' => [
            ".....", "#.#.#", ".###.", "#####", ".###.", "#.#.#", ".....",
        ],
        '!' => [
            "..#..", "..#..", "..#..", "..#..", "..#..", ".....", "..#..",
        ],
        '?' => [
            ".###.", "#...#", "....#", "...#.", "..#..", ".....", "..#..",
        ],
        '\'' => [
            "..#..", "..#..", ".#...", ".....", ".....", ".....", ".....",
        ],
        '"' => [
            ".#.#.", ".#.#.", ".....", ".....", ".....", ".....", ".....",
        ],
        '<' => [
            "...#.", "..#..", ".#...", "#....", ".#...", "..#..", "...#.",
        ],
        '>' => [
            ".#...", "..#..", "...#.", "....#", "...#.", "..#..", ".#...",
        ],
        '|' => [
            "..#..", "..#..", "..#..", "..#..", "..#..", "..#..", "..#..",
        ],
        '#' => [
            ".#.#.", ".#.#.", "#####", ".#.#.", "#####", ".#.#.", ".#.#.",
        ],
        '%' => [
            "##..#", "##.#.", "...#.", "..#..", ".#...", ".#.##", "#..##",
        ],
        '&' => [
            ".##..", "#..#.", "#.#..", ".#...", "#.#.#", "#..#.", ".##.#",
        ],
        '@' => [
            ".###.", "#...#", "#.###", "#.#.#", "#.###", "#....", ".###.",
        ],
        ' ' => [
            ".....", ".....", ".....", ".....", ".....", ".....", ".....",
        ],
        _ => [
            "#####", "#...#", "#...#", "#...#", "#...#", "#...#", "#####",
        ],
    }
}

fn write_png_gray(path: &Path, pixels: &[u8], width: u32, height: u32) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity((width as usize + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter type: None
        let start = y * width as usize;
        raw.extend_from_slice(&pixels[start..start + width as usize]);
    }
    let idat = zlib_stored(&raw);
    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &idat);
    write_png_chunk(&mut png, b"IEND", &[]);
    let mut file = fs::File::create(path)?;
    file.write_all(&png)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn write_png_rgb(
    path: &Path,
    rgb: &[u8],
    width: u32,
    height: u32,
) -> std::io::Result<()> {
    let w = width as usize;
    let mut raw = Vec::with_capacity((w * 3 + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let start = y * w * 3;
        raw.extend_from_slice(&rgb[start..start + w * 3]);
    }
    let idat = zlib_stored(&raw);
    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &idat);
    write_png_chunk(&mut png, b"IEND", &[]);
    let mut file = fs::File::create(path)?;
    file.write_all(&png)
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(tag);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    if data.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let len = (data.len() - offset).min(65535);
            let last = offset + len >= data.len();
            out.push(if last { 1 } else { 0 });
            out.extend_from_slice(&(len as u16).to_le_bytes());
            out.extend_from_slice(&(!(len as u16)).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + len]);
            offset += len;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs() -> Vec<ChatMessage> {
        vec![
            ChatMessage::system("sys"),
            ChatMessage::user("fix the bluetooth focus regression"),
            ChatMessage::tool_result("1", "bash", "logcat output line\n".repeat(30)),
            ChatMessage::user("now verify with tests"),
        ]
    }

    #[test]
    fn renders_valid_png_frames_with_signature_and_dimensions() {
        let _env = crate::test_support::lock_env();
        let dir = std::env::temp_dir().join(format!("spavn-snap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let frames = render_compaction_frames(&msgs(), 2);
        assert!(!frames.is_empty());
        let bytes = fs::read(&frames[0]).unwrap();
        assert!(bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        assert_eq!(w, FRAME_WIDTH as u32);
        assert!(h >= 32 && h <= (MARGIN * 2 + MAX_ROWS_PER_FRAME * CELL_H) as u32);
        assert!(bytes.windows(4).any(|w| w == b"IEND"));
        for p in frames {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wraps_lines_and_sanitizes_unknown_glyphs() {
        let wrapped = wrap_line("abcdef", 2);
        assert_eq!(wrapped, vec!["ab", "cd", "ef"]);
        let g = glyph_for('ğ');
        assert_eq!(g[0], "#####");
    }

    #[test]
    #[ignore]
    fn ocr_roundtrip_reads_rendered_frame_with_tesseract() {
        let _env = crate::test_support::lock_env();
        let frames = render_compaction_frames(&msgs(), 1);
        assert!(!frames.is_empty());
        let out = std::process::Command::new("tesseract")
            .arg(&frames[0])
            .arg("stdout")
            .arg("--psm")
            .arg("6")
            .output()
            .expect("tesseract must be installed for this ignored check");
        let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        assert!(
            text.contains("bluetooth") || text.contains("focus") || text.contains("regression"),
            "OCR did not recover frame text: {text}"
        );
        for p in frames {
            let _ = fs::remove_file(p);
        }
    }
}

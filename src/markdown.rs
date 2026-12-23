use crate::hud::{char_display_width, spinner_print, term_size};
use std::rc::Rc;

const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

/// Splits a markdown table row into raw cell strings without stripping `[label](url)` links.
fn parse_table_row_cells_raw(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next_c) = chars.peek() {
                if next_c == '|' {
                    cur.push('|');
                    let _ = chars.next();
                    continue;
                }
            }
            cur.push(ch);
            continue;
        }
        if ch == '`' {
            in_code = !in_code;
            cur.push(ch);
            continue;
        }
        if ch == '|' && !in_code {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

#[cfg(test)]
fn parse_table_row_cells(line: &str) -> Vec<String> {
    parse_table_row_cells_raw(line)
        .into_iter()
        .map(|raw| {
            if raw.contains('`') {
                raw
            } else {
                strip_md_links(&raw).trim().to_string()
            }
        })
        .collect()
}

/// Splits trailing sentence punctuation (and unbalanced closing parens/brackets) off a bare URL.
/// Keeps balanced parens such as `https://en.wikipedia.org/wiki/Rust_(programming_language)`.
pub(crate) fn trim_bare_url_trailing(raw: &str) -> (&str, &str) {
    let mut end = raw.len();
    while end > 0 {
        let prefix = &raw[..end];
        let Some(ch) = prefix.chars().next_back() else {
            break;
        };
        let strip = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => true,
            ')' => {
                let opens = prefix.bytes().filter(|&b| b == b'(').count();
                let closes = prefix.bytes().filter(|&b| b == b')').count();
                closes > opens
            }
            ']' => {
                let opens = prefix.bytes().filter(|&b| b == b'[').count();
                let closes = prefix.bytes().filter(|&b| b == b']').count();
                closes > opens
            }
            '}' => {
                let opens = prefix.bytes().filter(|&b| b == b'{').count();
                let closes = prefix.bytes().filter(|&b| b == b'}').count();
                closes > opens
            }
            _ => false,
        };
        if strip {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    (&raw[..end], &raw[end..])
}

/// Checks if an inline-code span refers to an existing local file (optionally with `:line` / `#Lline`).
pub(crate) fn resolve_existing_local_file_uri(code: &str) -> Option<String> {
    let s = code.trim();
    if s.is_empty()
        || s.len() > 220
        || s.contains("://")
        || s.starts_with('-')
        || s.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (base, line) = crate::ansi::parse_file_path_and_line(s);
    if base.is_empty() {
        return None;
    }
    let has_path_shape = base.contains('/') || {
        if let Some((stem, ext)) = base.rsplit_once('.') {
            !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 10
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        } else {
            false
        }
    };
    if !has_path_shape {
        return None;
    }
    let candidate = if let Some(rest) = base.strip_prefix("~/") {
        crate::config::home_dir().join(rest)
    } else {
        std::path::PathBuf::from(base)
    };
    if candidate.exists() {
        crate::ansi::file_path_to_uri(base, line)
    } else {
        None
    }
}

/// Parses a markdown link `[label](url)` or `![alt](url)` starting at `chars[start]`.
/// Returns `Some((visible_label, target_url, next_index))`.
fn parse_md_link_at(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let is_image = chars.get(start) == Some(&'!') && chars.get(start + 1) == Some(&'[');
    let open = if is_image {
        start + 1
    } else if chars.get(start) == Some(&'[') {
        start
    } else {
        return None;
    };
    let mut close = open + 1;
    let mut b_depth = 1usize;
    while close < chars.len() {
        match chars[close] {
            '[' => b_depth += 1,
            ']' => {
                b_depth -= 1;
                if b_depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        close += 1;
    }
    if close >= chars.len() || chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let mut p_depth = 1usize;
    let mut end = close + 2;
    while end < chars.len() && p_depth > 0 {
        match chars[end] {
            '(' => p_depth += 1,
            ')' => p_depth -= 1,
            _ => {}
        }
        end += 1;
    }
    if p_depth != 0 {
        return None;
    }
    let raw_label: String = chars[open + 1..close].iter().collect();
    let label = strip_md_links(&raw_label);
    let raw_url: String = chars[close + 2..end - 1].iter().collect();
    // Support optional markdown link title: `[label](https://example.com "title")`
    let url = raw_url
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['<', '>'])
        .to_string();
    let visible = if label.is_empty() { url.clone() } else { label };
    Some((visible, url, end))
}

/// Strips simple inline markdown delimiters (`**`, `__`, `` ` ``, paired `*`) from a `[label](url)`
/// display text so links like `[**Title** — *Subtitle*](url)` never leak raw asterisks.
fn clean_link_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let chars: Vec<char> = label.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if (c == '*' || c == '_') && i + 1 < chars.len() && chars[i + 1] == c {
            i += 2;
            continue;
        }
        if c == '`' || c == '*' {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Collapses markdown image/link syntax to the label the reader sees:
/// `![alt](url)` and `[label](url)` become `alt` / `label`. Unmatched
/// brackets (a literal `[` or an unclosed link) pass through untouched.
fn strip_md_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        let is_image = chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[';
        let open = if is_image {
            i + 1
        } else if chars[i] == '[' {
            i
        } else {
            out.push(chars[i]);
            i += 1;
            continue;
        };
        let mut close = open + 1;
        // Nested-label aware: `[![img](imgurl)](linkurl)` must close at the
        // outermost `]`, not the image one.
        let mut depth = 0usize;
        while close < chars.len() {
            match chars[close] {
                '[' => depth += 1,
                ']' if depth == 0 => break,
                ']' => depth -= 1,
                _ => {}
            }
            close += 1;
        }
        if close < chars.len() && close + 1 < chars.len() && chars[close + 1] == '(' {
            let mut end = close + 2;
            // Balanced parens: `[a](b_(c))` closes at the final `)`, so a
            // wiki-style URL never leaks a stray `)` into the cell.
            let mut paren_depth = 0usize;
            while end < chars.len() {
                match chars[end] {
                    '(' => paren_depth += 1,
                    ')' if paren_depth == 0 => break,
                    ')' => paren_depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if end < chars.len() {
                let label: String = chars[open + 1..close].iter().collect();
                // The label may itself carry `[![img](u)]` pieces — collapse them too.
                out.push_str(&strip_md_links(label.trim()));
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_table_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty()
                && t.chars().any(|ch| ch == '-')
                && t.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')
        })
}

#[derive(Clone)]
struct StyledChar {
    ch: char,
    style: &'static str,
    link: Option<Rc<str>>,
}

fn parse_cell_styled_chars(raw: &str, is_header: bool) -> Vec<StyledChar> {
    let base_style: &'static str = if is_header { "\x1b[1;36m" } else { "\x1b[0m" };
    let bold_style: &'static str = "\x1b[1;97m";
    let code_style: &'static str = if is_header { "\x1b[1;97m" } else { "\x1b[36m" };
    let italic_style: &'static str = if is_header { "\x1b[1;36m" } else { "\x1b[3m" };
    let strike_style: &'static str = "\x1b[9m";
    let link_style: &'static str = if is_header {
        "\x1b[1;4;36m"
    } else {
        "\x1b[4;36m"
    };

    let mut out: Vec<StyledChar> = Vec::with_capacity(raw.len());
    let mut in_bold = false;
    let mut in_italic = false;
    let mut in_strike = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        // Inline code span: preserve raw content; attach file:// link if it exists on disk.
        if ch == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let end = i + 1 + rel_end;
                let code_text: String = chars[i + 1..end].iter().collect();
                let link: Option<Rc<str>> =
                    resolve_existing_local_file_uri(&code_text).map(Rc::from);
                for c in code_text.chars() {
                    out.push(StyledChar {
                        ch: c,
                        style: code_style,
                        link: link.clone(),
                    });
                }
                i = end + 1;
                continue;
            }
            i += 1;
            continue;
        }
        // Markdown link or image: `[label](url)` / `![alt](url)`
        if ch == '[' || (ch == '!' && chars.get(i + 1) == Some(&'[')) {
            if let Some((label, url, next_i)) = parse_md_link_at(&chars, i) {
                let resolved: Option<Rc<str>> =
                    crate::ansi::resolve_osc8_target(&url).map(Rc::from);
                let style = if resolved.is_some() {
                    link_style
                } else {
                    base_style
                };
                for c in label.chars() {
                    out.push(StyledChar {
                        ch: c,
                        style,
                        link: resolved.clone(),
                    });
                }
                i = next_i;
                continue;
            }
        }
        // Autolink `<https://...>` / `<http://...>`
        if ch == '<' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '>') {
                let candidate: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let lower = candidate.to_ascii_lowercase();
                if (lower.starts_with("http://") || lower.starts_with("https://"))
                    && !candidate.chars().any(char::is_whitespace)
                {
                    let resolved: Option<Rc<str>> =
                        crate::ansi::resolve_osc8_target(&candidate).map(Rc::from);
                    for c in candidate.chars() {
                        out.push(StyledChar {
                            ch: c,
                            style: link_style,
                            link: resolved.clone(),
                        });
                    }
                    i = i + 1 + rel_end + 1;
                    continue;
                }
            }
        }
        // Bare URL `https://...` / `http://...`
        if ch == 'h' || ch == 'H' {
            let rest: String = chars[i..].iter().take(8).collect();
            let lower = rest.to_ascii_lowercase();
            if lower.starts_with("https://") || lower.starts_with("http://") {
                let mut end = i;
                while end < chars.len()
                    && !chars[end].is_whitespace()
                    && !matches!(chars[end], '<' | '>' | '"' | '\'')
                {
                    end += 1;
                }
                let raw_url: String = chars[i..end].iter().collect();
                let (url_part, trail) = trim_bare_url_trailing(&raw_url);
                if url_part.len() > 8 {
                    let resolved: Option<Rc<str>> =
                        crate::ansi::resolve_osc8_target(url_part).map(Rc::from);
                    for c in url_part.chars() {
                        out.push(StyledChar {
                            ch: c,
                            style: link_style,
                            link: resolved.clone(),
                        });
                    }
                    for c in trail.chars() {
                        out.push(StyledChar {
                            ch: c,
                            style: base_style,
                            link: None,
                        });
                    }
                    i = end;
                    continue;
                }
            }
        }
        if ch == '~' && i + 1 < chars.len() && chars[i + 1] == '~' {
            in_strike = !in_strike;
            i += 2;
            continue;
        }
        if ch == '*' {
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                in_bold = !in_bold;
                i += 2;
                continue;
            } else {
                in_italic = !in_italic;
                i += 1;
                continue;
            }
        }
        let style = if in_strike {
            strike_style
        } else if in_bold {
            bold_style
        } else if in_italic {
            italic_style
        } else {
            base_style
        };
        out.push(StyledChar {
            ch,
            style,
            link: None,
        });
        i += 1;
    }
    out
}

fn styled_visual_width(styled: &[StyledChar]) -> usize {
    styled.iter().map(|sc| char_display_width(sc.ch)).sum()
}

fn styled_max_word_width(styled: &[StyledChar]) -> usize {
    let mut max_w = 0usize;
    let mut cur_w = 0usize;
    for sc in styled {
        if sc.ch.is_whitespace() {
            max_w = max_w.max(cur_w);
            cur_w = 0;
        } else {
            cur_w += char_display_width(sc.ch);
        }
    }
    max_w.max(cur_w)
}

fn render_styled_slice_padded(slice: &[StyledChar], target_width: usize) -> String {
    let mut out = String::with_capacity(target_width + 32);
    let mut cur_style = "";
    let mut cur_link: Option<&str> = None;
    let mut used_w = 0usize;
    for sc in slice {
        let w = char_display_width(sc.ch);
        if used_w + w > target_width {
            break;
        }
        let next_link = sc.link.as_deref();
        if next_link != cur_link {
            if cur_link.is_some() {
                out.push_str("\x1b]8;;\x07");
            }
            if let Some(uri) = next_link {
                out.push_str("\x1b]8;;");
                out.push_str(uri);
                out.push('\x07');
            }
            cur_link = next_link;
        }
        if sc.style != cur_style {
            out.push_str(sc.style);
            cur_style = sc.style;
        }
        out.push(sc.ch);
        used_w += w;
    }
    if cur_link.is_some() {
        out.push_str("\x1b]8;;\x07");
    }
    out.push_str(RESET);
    if used_w < target_width {
        out.push_str(&" ".repeat(target_width - used_w));
    }
    out
}

fn wrap_styled_cell(styled: &[StyledChar], col_width: usize) -> Vec<String> {
    let width = col_width.max(2);
    if styled.is_empty() {
        return vec![" ".repeat(width)];
    }
    let mut lines: Vec<Vec<StyledChar>> = Vec::new();
    let mut cur_line: Vec<StyledChar> = Vec::new();
    let mut cur_w = 0usize;

    let mut idx = 0usize;
    while idx < styled.len() {
        if styled[idx].ch.is_whitespace() {
            let ws_link = styled[idx].link.clone();
            while idx < styled.len() && styled[idx].ch.is_whitespace() {
                idx += 1;
            }
            if !cur_line.is_empty() && cur_w < width {
                let space_style = cur_line.last().map(|x| x.style).unwrap_or("\x1b[0m");
                cur_line.push(StyledChar {
                    ch: ' ',
                    style: space_style,
                    link: ws_link,
                });
                cur_w += 1;
            }
            continue;
        }
        let word_start = idx;
        let mut word_w = 0usize;
        while idx < styled.len() && !styled[idx].ch.is_whitespace() {
            word_w += char_display_width(styled[idx].ch);
            idx += 1;
        }
        let word = &styled[word_start..idx];

        if !cur_line.is_empty() && cur_w + word_w > width {
            while cur_line.last().map(|sc| sc.ch == ' ').unwrap_or(false) {
                cur_line.pop();
            }
            lines.push(std::mem::take(&mut cur_line));
            cur_w = 0;
        }

        for sc in word {
            let cw = char_display_width(sc.ch);
            if cur_w + cw > width && !cur_line.is_empty() {
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0;
            }
            cur_line.push(sc.clone());
            cur_w += cw;
        }
    }

    while cur_line.last().map(|sc| sc.ch == ' ').unwrap_or(false) {
        cur_line.pop();
    }
    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }

    lines
        .into_iter()
        .map(|ln| render_styled_slice_padded(&ln, width))
        .collect()
}

pub fn render_markdown_table(raw_rows: &[String], term_cols: usize) -> String {
    let parsed_rows: Vec<Vec<String>> = raw_rows
        .iter()
        .map(|r| parse_table_row_cells_raw(r))
        .filter(|cells| cells.iter().any(|c| !c.trim().is_empty()))
        .collect();
    if parsed_rows.is_empty() {
        return String::new();
    }

    let mut header_cells: Option<Vec<String>> = None;
    let mut body_rows: Vec<Vec<String>> = Vec::new();

    if parsed_rows.len() >= 2 && is_table_separator_row(&parsed_rows[1]) {
        header_cells = Some(parsed_rows[0].clone());
        for row in parsed_rows.into_iter().skip(2) {
            if !is_table_separator_row(&row) {
                body_rows.push(row);
            }
        }
    } else {
        for (idx, row) in parsed_rows.into_iter().enumerate() {
            if is_table_separator_row(&row) {
                continue;
            }
            if idx == 0 && header_cells.is_none() {
                header_cells = Some(row);
            } else {
                body_rows.push(row);
            }
        }
    }

    let num_cols = header_cells
        .as_ref()
        .map(|h| h.len())
        .into_iter()
        .chain(body_rows.iter().map(|r| r.len()))
        .max()
        .unwrap_or(0);
    if num_cols == 0 {
        return String::new();
    }

    let styled_header: Option<Vec<Vec<StyledChar>>> = header_cells.map(|mut h| {
        h.resize(num_cols, String::new());
        h.into_iter()
            .map(|c| parse_cell_styled_chars(&c, true))
            .collect()
    });
    let styled_body: Vec<Vec<Vec<StyledChar>>> = body_rows
        .into_iter()
        .map(|mut r| {
            r.resize(num_cols, String::new());
            r.into_iter()
                .map(|c| parse_cell_styled_chars(&c, false))
                .collect()
        })
        .collect();

    let mut nat_w = vec![2usize; num_cols];
    let mut min_w = vec![2usize; num_cols];
    if let Some(ref hdr) = styled_header {
        for c in 0..num_cols {
            let w = styled_visual_width(&hdr[c]).max(2);
            let mw = styled_max_word_width(&hdr[c]).clamp(2, 16);
            nat_w[c] = nat_w[c].max(w);
            min_w[c] = min_w[c].max(mw.min(w));
        }
    }
    for row in &styled_body {
        for c in 0..num_cols {
            let w = styled_visual_width(&row[c]).max(2);
            let mw = styled_max_word_width(&row[c]).clamp(2, 18);
            nat_w[c] = nat_w[c].max(w);
            min_w[c] = min_w[c].max(mw.min(w));
        }
    }

    let overhead = 3 * num_cols + 5;
    // Responsive stacked card layout when a multi-column table on a narrow terminal
    // would squeeze columns below 8 characters on average.
    if num_cols >= 3 && !styled_body.is_empty() && term_cols.saturating_sub(overhead) / num_cols < 8
    {
        let card_inner_w = term_cols.saturating_sub(6).max(4);
        let draw_card_rule = |left: &str, right: &str| -> String {
            format!(
                "  {}{}{}{}{}{}\n",
                DIM,
                CYAN,
                left,
                "─".repeat(card_inner_w + 2),
                right,
                RESET
            )
        };
        let bdr = format!("{}{}│{}", DIM, CYAN, RESET);
        let mut out = String::new();
        out.push_str(&draw_card_rule("╭", "╮"));
        for (r_idx, row) in styled_body.iter().enumerate() {
            for c in 0..num_cols {
                if row[c].is_empty() {
                    continue;
                }
                let mut combined: Vec<StyledChar> = Vec::new();
                if let Some(ref hdr) = styled_header {
                    if !hdr[c].is_empty() {
                        combined.extend_from_slice(&hdr[c]);
                        combined.push(StyledChar {
                            ch: ':',
                            style: "\x1b[2;36m",
                            link: None,
                        });
                        combined.push(StyledChar {
                            ch: ' ',
                            style: "",
                            link: None,
                        });
                    }
                }
                combined.extend_from_slice(&row[c]);
                for line in wrap_styled_cell(&combined, card_inner_w) {
                    out.push_str("  ");
                    out.push_str(&bdr);
                    out.push(' ');
                    out.push_str(&line);
                    out.push(' ');
                    out.push_str(&bdr);
                    out.push('\n');
                }
            }
            if r_idx + 1 < styled_body.len() {
                out.push_str(&draw_card_rule("├", "┤"));
            }
        }
        out.push_str(&draw_card_rule("╰", "╯"));
        return out;
    }

    let avail_w = term_cols.saturating_sub(overhead).max(num_cols * 4);
    let total_nat: usize = nat_w.iter().sum();

    let mut col_w = nat_w.clone();
    if total_nat < avail_w && total_nat > 0 {
        // Expand columns proportionally to fill the available viewport width responsively
        // so tables sit cleanly edge-to-edge on wide screens instead of looking cramped.
        let extra = avail_w - total_nat;
        let mut distributed = 0usize;
        for c in 0..num_cols {
            let add = (extra * nat_w[c]) / total_nat;
            col_w[c] += add;
            distributed += add;
        }
        if distributed < extra {
            // Give any rounding remainder to the widest (usually description) column.
            let widest = (0..num_cols)
                .max_by_key(|&c| nat_w[c])
                .unwrap_or(num_cols - 1);
            col_w[widest] += extra - distributed;
        }
    } else if total_nat > avail_w {
        let mut locked = vec![false; num_cols];
        let mut locked_sum = 0usize;
        let mut unlocked_count = num_cols;
        let short_limit = (avail_w / num_cols).clamp(8, 22);
        for c in 0..num_cols {
            if nat_w[c] <= short_limit
                && locked_sum + nat_w[c] + unlocked_count.saturating_sub(1) * 10 <= avail_w
            {
                locked[c] = true;
                locked_sum += nat_w[c];
                unlocked_count = unlocked_count.saturating_sub(1);
            }
        }
        let rem_avail = avail_w.saturating_sub(locked_sum);
        let weight_sum: f64 = (0..num_cols)
            .filter(|&c| !locked[c])
            .map(|c| (nat_w[c] as f64).sqrt())
            .sum::<f64>()
            .max(1.0);
        let mut assigned = 0usize;
        let mut last_unlocked = None;
        for c in 0..num_cols {
            if !locked[c] {
                let share =
                    ((rem_avail as f64) * ((nat_w[c] as f64).sqrt() / weight_sum)).floor() as usize;
                let w = share
                    .max(min_w[c].min(rem_avail / unlocked_count.max(1)))
                    .max(4);
                col_w[c] = w.min(nat_w[c]);
                assigned += col_w[c];
                last_unlocked = Some(c);
            }
        }
        if let Some(last_c) = last_unlocked {
            if assigned < rem_avail {
                let extra = rem_avail - assigned;
                col_w[last_c] = (col_w[last_c] + extra).min(nat_w[last_c]);
            }
        }
    }

    // Hard responsive budget: narrow terminals must never see a torn table.
    // `avail_w` and the per-column floors above can still overflow the real
    // width when the column count runs high, so squeeze proportionally here.
    let budget = term_cols.saturating_sub(overhead).max(2);
    let mut excess = col_w.iter().sum::<usize>().saturating_sub(budget);
    while excess > 0 {
        let max_w = *col_w.iter().max().unwrap_or(&2);
        let mut touched = false;
        for w in col_w.iter_mut() {
            if excess == 0 {
                break;
            }
            if *w == max_w && *w > 2 {
                *w -= 1;
                excess -= 1;
                touched = true;
            }
        }
        if !touched {
            break;
        }
    }

    let t = crate::hud::theme();
    let draw_rule = |left: &str, mid: &str, right: &str| -> String {
        let segs: Vec<String> = col_w.iter().map(|&w| "─".repeat(w + 2)).collect();
        format!(
            "  {}{}{}{}{}\n",
            t.border,
            left,
            segs.join(mid),
            right,
            RESET
        )
    };

    let mut out = String::new();
    out.push_str(&draw_rule("╭", "┬", "╮"));

    let bdr = format!("{}│{}", t.border, RESET);
    if let Some(ref hdr) = styled_header {
        let wrapped_cols: Vec<Vec<String>> = (0..num_cols)
            .map(|c| wrap_styled_cell(&hdr[c], col_w[c]))
            .collect();
        let h_height = wrapped_cols.iter().map(|v| v.len()).max().unwrap_or(1);
        for line_idx in 0..h_height {
            out.push_str("  ");
            out.push_str(&bdr);
            for (c, col_lines) in wrapped_cols.iter().enumerate() {
                let cell_str = col_lines
                    .get(line_idx)
                    .cloned()
                    .unwrap_or_else(|| " ".repeat(col_w[c]));
                out.push(' ');
                out.push_str(&cell_str);
                out.push(' ');
                out.push_str(&bdr);
            }
            out.push('\n');
        }
        if !styled_body.is_empty() {
            out.push_str(&draw_rule("├", "┼", "┤"));
        }
    }

    let wrapped_body: Vec<Vec<Vec<String>>> = styled_body
        .iter()
        .map(|row| {
            (0..num_cols)
                .map(|c| wrap_styled_cell(&row[c], col_w[c]))
                .collect()
        })
        .collect();
    let any_multiline = wrapped_body
        .iter()
        .any(|row| row.iter().any(|cell_lines| cell_lines.len() > 1));

    for (r_idx, wrapped_cols) in wrapped_body.iter().enumerate() {
        let r_height = wrapped_cols.iter().map(|v| v.len()).max().unwrap_or(1);
        for line_idx in 0..r_height {
            out.push_str("  ");
            out.push_str(&bdr);
            for (c, col_lines) in wrapped_cols.iter().enumerate() {
                let cell_str = col_lines
                    .get(line_idx)
                    .cloned()
                    .unwrap_or_else(|| " ".repeat(col_w[c]));
                out.push(' ');
                out.push_str(&cell_str);
                out.push(' ');
                out.push_str(&bdr);
            }
            out.push('\n');
        }
        if any_multiline && r_idx + 1 < wrapped_body.len() {
            out.push_str(&draw_rule("├", "┼", "┤"));
        }
    }

    out.push_str(&draw_rule("╰", "┴", "╯"));
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeLang {
    Generic,
    Json,
    Yaml,
    Toml,
    Sql,
    Diff,
    Markup,
    Plain,
}

impl CodeLang {
    fn from_fence(tag: &str) -> Self {
        let lower = tag
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        match lower.as_str() {
            "json" | "jsonc" | "jsonl" => Self::Json,
            "yaml" | "yml" => Self::Yaml,
            "toml" | "ini" => Self::Toml,
            "sql" | "postgres" | "postgresql" | "sqlite" | "mysql" => Self::Sql,
            "diff" | "patch" => Self::Diff,
            "html" | "xml" | "svg" => Self::Markup,
            "text" | "txt" | "plain" | "plaintext" | "url" | "urls" | "links" | "code" | "" => {
                Self::Plain
            }
            _ => Self::Generic,
        }
    }
}

/// Renders a plain-text fenced code line without comment/keyword highlighting, turning any
/// `http://` or `https://` URL into a real clickable OSC 8 hyperlink so both `Cmd+Click`
/// (Ghostty/iTerm2/Kitty) and direct single-click work across wrapped lines.
fn linkify_plain_code_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut pos = 0usize;
    while pos < line.len() {
        let rest = &line[pos..];
        let next_https = rest.find("https://");
        let next_http = rest.find("http://");
        let rel = match (next_https, next_http) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..rel]);
        let start = pos + rel;
        let mut end = start;
        for ch in line[start..].chars() {
            if ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '<' | '>' | '[' | ']') {
                break;
            }
            end += ch.len_utf8();
        }
        let raw_url = &line[start..end];
        let trimmed_url = raw_url.trim_end_matches(['.', ',', ';', ')', '!']);
        let trail_len = raw_url.len() - trimmed_url.len();
        if !trimmed_url.is_empty() {
            out.push_str(&crate::ansi::osc8_styled_link(trimmed_url, trimmed_url, ""));
        }
        if trail_len > 0 {
            out.push_str(&raw_url[trimmed_url.len()..]);
        }
        pos = end.max(start + 1);
    }
    out
}

fn highlight_code_line_lang(line: &str, lang: CodeLang) -> String {
    let trimmed = line.trim_start();
    match lang {
        CodeLang::Diff => {
            if trimmed.starts_with("+++") || trimmed.starts_with("---") || trimmed.starts_with("@@")
            {
                return format!("\x1b[36m{}{}", line, RESET);
            } else if line.starts_with('+') {
                return format!("\x1b[32m{}{}", line, RESET);
            } else if line.starts_with('-') {
                return format!("\x1b[31m{}{}", line, RESET);
            }
        }
        CodeLang::Yaml | CodeLang::Toml => {
            if trimmed.starts_with('#') {
                return format!("{}{}{}", DIM, line, RESET);
            }
            if lang == CodeLang::Toml && trimmed.starts_with('[') && trimmed.ends_with(']') {
                return format!("\x1b[1;36m{}{}", line, RESET);
            }
            if let Some(sep_idx) = line.find(if lang == CodeLang::Yaml { ':' } else { '=' }) {
                let key_part = &line[..sep_idx];
                if !key_part.contains('"') && !key_part.contains('\'') {
                    let sep = &line[sep_idx..sep_idx + 1];
                    let val_part = &line[sep_idx + 1..];
                    return format!(
                        "\x1b[36m{}{}{}{}{}",
                        key_part,
                        DIM,
                        sep,
                        RESET,
                        highlight_code_line(val_part)
                    );
                }
            }
        }
        CodeLang::Json => {
            if let Some(colon_idx) = line.find("\":") {
                let key_part = &line[..colon_idx + 1];
                let rest = &line[colon_idx + 1..];
                return format!("\x1b[36m{}{}{}", key_part, RESET, highlight_code_line(rest));
            }
        }
        CodeLang::Sql => {
            if trimmed.starts_with("--") {
                return format!("{}{}{}", DIM, line, RESET);
            }
        }
        CodeLang::Plain => {
            return linkify_plain_code_line(line);
        }
        CodeLang::Markup | CodeLang::Generic => {}
    }
    highlight_code_line(line)
}

fn highlight_code_line(line: &str) -> String {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || (trimmed.starts_with('#') && !trimmed.starts_with("#[")) {
        return format!("{}{}{}", DIM, line, RESET);
    }

    const KEYWORDS: &[&str] = &[
        "fn",
        "pub",
        "let",
        "mut",
        "const",
        "static",
        "struct",
        "enum",
        "impl",
        "trait",
        "for",
        "in",
        "while",
        "loop",
        "if",
        "else",
        "match",
        "return",
        "break",
        "continue",
        "use",
        "mod",
        "crate",
        "super",
        "self",
        "Self",
        "async",
        "await",
        "where",
        "type",
        "unsafe",
        "extern",
        "ref",
        "move",
        "def",
        "class",
        "import",
        "from",
        "as",
        "try",
        "except",
        "finally",
        "with",
        "yield",
        "lambda",
        "pass",
        "function",
        "var",
        "export",
        "default",
        "interface",
        "extends",
        "implements",
        "new",
        "switch",
        "case",
        "throw",
        "catch",
        "package",
        "func",
        "defer",
        "go",
        "select",
        "chan",
    ];
    const LITERALS_AND_TYPES: &[&str] = &[
        "true",
        "false",
        "None",
        "Some",
        "Ok",
        "Err",
        "null",
        "undefined",
        "True",
        "False",
        "String",
        "str",
        "usize",
        "isize",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "f32",
        "f64",
        "bool",
        "char",
        "Vec",
        "Option",
        "Result",
        "Box",
        "Arc",
        "Mutex",
        "Path",
        "PathBuf",
        "Value",
    ];

    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(line.len() + 32);

    while i < n {
        let ch = chars[i];
        if ch == '/' && i + 1 < n && chars[i + 1] == '/' && !(i > 0 && chars[i - 1] == ':') {
            let comment: String = chars[i..].iter().collect();
            out.push_str(DIM);
            out.push_str(&comment);
            out.push_str(RESET);
            break;
        }
        if ch == '"' || (ch == '\'' && (i + 2 < n && chars[i + 2] == '\'')) {
            let quote = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let lit: String = chars[start..i].iter().collect();
            out.push_str("\x1b[32m");
            out.push_str(&lit);
            out.push_str(RESET);
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if i < n && chars[i] == '!' {
                i += 1;
                out.push_str("\x1b[36m");
                out.push_str(&word);
                out.push('!');
                out.push_str(RESET);
            } else if KEYWORDS.contains(&word.as_str()) {
                out.push_str("\x1b[1;35m");
                out.push_str(&word);
                out.push_str(RESET);
            } else if LITERALS_AND_TYPES.contains(&word.as_str())
                || word
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_uppercase())
                    .unwrap_or(false)
            {
                out.push_str("\x1b[33m");
                out.push_str(&word);
                out.push_str(RESET);
            } else if i < n && chars[i] == '(' {
                out.push_str("\x1b[36m");
                out.push_str(&word);
                out.push_str(RESET);
            } else {
                out.push_str(&word);
            }
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            out.push_str("\x1b[33m");
            out.push_str(&num);
            out.push_str(RESET);
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

enum InlinePending {
    None,
    /// Saw `!` — might be `![alt](url)`.
    Bang,
    /// Saw `[` or `![` — buffering visible label until matching `]`.
    BracketLabel {
        is_image: bool,
        raw: String,
        depth: usize,
    },
    /// Saw `]` after label — waiting for `(` to confirm a link.
    AfterBracket {
        is_image: bool,
        label: String,
    },
    /// Saw `](` — buffering target URL until matching `)`.
    LinkUrl {
        is_image: bool,
        label: String,
        url: String,
        paren_depth: usize,
    },
    /// Saw `<` — checking if `<http://...>` or `<https://...>` autolink.
    AngleUrl {
        buf: String,
    },
    /// Saw `h`/`H` at non-word boundary — checking if bare `http://...` or `https://...`.
    BareUrl {
        buf: String,
    },
    /// Inside `` `...` `` — buffering single-line code span to detect local file links.
    InlineCode {
        buf: String,
    },
    /// Right after `- ` / `* ` — checking for `- [ ] ` or `- [x] ` task checkbox.
    BulletCheckbox {
        indent: String,
        buf: String,
    },
}

fn syntect_syntax_set() -> &'static syntect::parsing::SyntaxSet {
    static SS: std::sync::OnceLock<syntect::parsing::SyntaxSet> = std::sync::OnceLock::new();
    SS.get_or_init(syntect::parsing::SyntaxSet::load_defaults_newlines)
}

fn syntect_theme() -> &'static syntect::highlighting::Theme {
    static TH: std::sync::OnceLock<syntect::highlighting::Theme> = std::sync::OnceLock::new();
    TH.get_or_init(|| {
        let ts = syntect::highlighting::ThemeSet::load_defaults();
        let name = if crate::hud::theme().variant == crate::hud::ThemeVariant::Light {
            "InspiredGitHub"
        } else {
            "base16-ocean.dark"
        };
        ts.themes
            .get(name)
            .or_else(|| ts.themes.values().next())
            .cloned()
            .unwrap_or_default()
    })
}

fn make_code_highlighter(lang: &str) -> Option<syntect::easy::HighlightLines<'static>> {
    let token = lang.trim().to_ascii_lowercase();
    // Plain-text fences get no syntect grammar: the theme foreground would tint every word and
    // split the line into needless colour spans.
    if matches!(
        token.as_str(),
        "" | "text" | "txt" | "plain" | "plaintext" | "code"
    ) {
        return None;
    }
    let mapped = match token.as_str() {
        "ts" | "tsx" | "typescript" => "js",
        "jsx" => "js",
        "kt" | "kts" | "kotlin" => "java",
        "zsh" | "shell" | "bash" => "sh",
        "py" | "python3" => "py",
        "rs" => "rs",
        "yml" => "yaml",
        "dockerfile" => "sh",
        other => other,
    };
    let ss = syntect_syntax_set();
    let syntax = ss
        .find_syntax_by_token(token.as_str())
        .or_else(|| ss.find_syntax_by_token(mapped))?;
    Some(syntect::easy::HighlightLines::new(syntax, syntect_theme()))
}

fn highlight_with_syntect(
    hl: &mut syntect::easy::HighlightLines<'static>,
    line: &str,
) -> Option<String> {
    let ss = syntect_syntax_set();
    let t = crate::hud::theme();
    if t.is_no_color() {
        return Some(line.to_string());
    }
    let with_nl = format!("{}\n", line);
    let ranges = hl.highlight_line(&with_nl, ss).ok()?;
    let mut out = String::with_capacity(line.len() + 32);
    for (style, text) in ranges {
        let piece = text.trim_end_matches('\n');
        if piece.is_empty() {
            continue;
        }
        let fg = style.foreground;
        out.push_str(&t.rgb_fg(fg.r, fg.g, fg.b));
        if style
            .font_style
            .contains(syntect::highlighting::FontStyle::BOLD)
        {
            out.push_str("\x1b[1m");
        }
        if style
            .font_style
            .contains(syntect::highlighting::FontStyle::ITALIC)
        {
            out.push_str("\x1b[3m");
        }
        out.push_str(piece);
        out.push_str(RESET);
    }
    Some(out)
}

pub struct MarkdownStreamRenderer {
    at_line_start: bool,
    prefix_buf: String,
    in_code_block: bool,
    code_fence_len: usize,
    code_line_num: usize,
    code_lang: CodeLang,
    code_highlighter: Option<syntect::easy::HighlightLines<'static>>,
    heading_level: u8,
    in_quote: bool,
    in_bold: bool,
    in_italic: bool,
    in_strike: bool,
    in_inline_code: bool,
    pending_underscore: bool,
    last_word: bool,
    star_count: usize,
    tilde_count: usize,
    inline_pending: InlinePending,
    table_rows: Vec<String>,
    out_buf: String,
    render_width: Option<usize>,
}

impl Default for MarkdownStreamRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownStreamRenderer {
    pub fn new() -> Self {
        Self {
            at_line_start: true,
            prefix_buf: String::new(),
            in_code_block: false,
            code_fence_len: 0,
            code_line_num: 0,
            code_lang: CodeLang::Generic,
            code_highlighter: None,
            heading_level: 0,
            in_quote: false,
            in_bold: false,
            in_italic: false,
            in_strike: false,
            in_inline_code: false,
            pending_underscore: false,
            last_word: false,
            star_count: 0,
            tilde_count: 0,
            inline_pending: InlinePending::None,
            table_rows: Vec::new(),
            out_buf: String::new(),
            render_width: None,
        }
    }

    fn effective_cols(&self) -> usize {
        self.render_width.unwrap_or_else(|| term_size().1)
    }

    /// Renders a complete markdown string into an ANSI/OSC 8 string without printing to stdout.
    pub fn render_to_string(input: &str) -> String {
        let mut r = Self::new();
        for ch in input.chars() {
            r.push_char(ch);
        }
        r.finish_to_buf();
        std::mem::take(&mut r.out_buf)
    }

    /// Renders a complete markdown string responsively constrained to `max_width` display columns
    /// (tables, code block frames, and horizontal rules scale to match the active pane width).
    pub fn render_to_string_for_width(input: &str, max_width: usize) -> String {
        let mut r = Self::new();
        r.render_width = Some(max_width.max(24));
        for ch in input.chars() {
            r.push_char(ch);
        }
        r.finish_to_buf();
        std::mem::take(&mut r.out_buf)
    }

    fn active_restore_style(&self) -> &'static str {
        if self.heading_level > 0 {
            match self.heading_level {
                1 => "\x1b[1;4;36m",
                2 => "\x1b[1;36m",
                3 => "\x1b[1;97m",
                _ => "\x1b[1;2;36m",
            }
        } else if self.in_bold {
            "\x1b[1;97m"
        } else if self.in_quote {
            "\x1b[3m"
        } else {
            ""
        }
    }

    fn flush_table(&mut self) {
        if self.table_rows.is_empty() {
            return;
        }
        let rows = std::mem::take(&mut self.table_rows);
        let cols = self.effective_cols();
        let rendered = render_markdown_table(&rows, cols);
        self.out_buf.push_str(&rendered);
    }

    pub fn push(&mut self, chunk: &str) {
        crate::hud::record_raw_output_fragment(chunk);
        self.push_replay(chunk);
    }

    pub fn push_replay(&mut self, chunk: &str) {
        for ch in chunk.chars() {
            self.push_char(ch);
        }
        if !self.out_buf.is_empty() {
            let text = std::mem::take(&mut self.out_buf);
            spinner_print(&text);
        }
    }

    fn finish_to_buf(&mut self) {
        if self.at_line_start && !self.prefix_buf.is_empty() {
            let pending = std::mem::take(&mut self.prefix_buf);
            if self.in_code_block {
                let line = pending.trim_end_matches(['\r', '\n']);
                let trimmed_l = line.trim();
                let ticks = trimmed_l.chars().take_while(|&c| c == '`').count();
                if ticks >= self.code_fence_len.max(3) && trimmed_l[ticks..].trim().is_empty() {
                    self.in_code_block = false;
                    self.code_fence_len = 0;
                    self.code_line_num = 0;
                    self.code_lang = CodeLang::Generic;
                    let t = crate::hud::theme();
                    let rule_w = self.effective_cols().saturating_sub(6).max(16);
                    self.out_buf.push_str(&format!(
                        "\r  {}╰{}{}\n",
                        t.border,
                        "─".repeat(rule_w),
                        RESET
                    ));
                } else {
                    self.code_line_num += 1;
                    let t = crate::hud::theme();
                    self.out_buf.push_str(&format!(
                        "  {}│{}{:>3} {}│{} {}\n",
                        t.border,
                        t.muted,
                        self.code_line_num,
                        t.border,
                        RESET,
                        highlight_code_line_lang(line, self.code_lang)
                    ));
                }
            } else if pending.trim_start().starts_with('|') {
                self.table_rows.push(pending.trim().to_string());
            } else {
                self.flush_table();
                self.at_line_start = false;
                self.out_buf.push_str("  ");
                for ch in pending.chars() {
                    self.emit_inline_char(ch);
                }
            }
        }
        if self.in_code_block {
            self.in_code_block = false;
            self.code_fence_len = 0;
            self.code_line_num = 0;
            self.code_lang = CodeLang::Generic;
            let rule_w = self.effective_cols().saturating_sub(6).max(16);
            let t = crate::hud::theme();
            self.out_buf.push_str(&format!(
                "\r  {}╰{}{}\n",
                t.border,
                "─".repeat(rule_w),
                RESET
            ));
        }
        self.flush_inline_pending();
        self.flush_table();
        if self.pending_underscore {
            self.pending_underscore = false;
            self.out_buf.push('_');
        }
        self.flush_tildes(true);
        self.flush_stars(true);
        if !self.at_line_start {
            self.out_buf.push_str(RESET);
            self.out_buf.push('\n');
            self.at_line_start = true;
        } else {
            self.out_buf.push_str(RESET);
        }
    }

    pub fn finish(&mut self) {
        self.finish_to_buf();
        if !self.out_buf.is_empty() {
            let text = std::mem::take(&mut self.out_buf);
            spinner_print(&text);
        }
    }

    fn emit_osc8_link(&mut self, target: &str, display: &str) {
        let restore = self.active_restore_style();
        let clean_display = clean_link_label(display);
        let linked = crate::ansi::osc8_styled_link(target, &clean_display, restore);
        self.out_buf.push_str(&linked);
        self.last_word = clean_display
            .chars()
            .next_back()
            .map(|c| c.is_alphanumeric())
            .unwrap_or(false);
    }

    fn flush_inline_pending(&mut self) {
        let state = std::mem::replace(&mut self.inline_pending, InlinePending::None);
        match state {
            InlinePending::None => {}
            InlinePending::Bang => {
                self.out_buf.push('!');
                self.last_word = false;
            }
            InlinePending::BracketLabel { is_image, raw, .. } => {
                if is_image {
                    self.out_buf.push('!');
                }
                self.out_buf.push('[');
                for c in raw.chars() {
                    self.emit_plain_inline_char(c);
                }
            }
            InlinePending::AfterBracket { is_image, label } => {
                if is_image {
                    self.out_buf.push('!');
                }
                self.out_buf.push('[');
                for c in label.chars() {
                    self.emit_plain_inline_char(c);
                }
                self.out_buf.push(']');
                self.last_word = false;
            }
            InlinePending::LinkUrl {
                is_image,
                label,
                url,
                ..
            } => {
                if is_image {
                    self.out_buf.push('!');
                }
                self.out_buf.push('[');
                self.out_buf.push_str(&label);
                self.out_buf.push_str("](");
                self.out_buf.push_str(&url);
                self.last_word = false;
            }
            InlinePending::AngleUrl { buf } => {
                self.out_buf.push('<');
                for c in buf.chars() {
                    self.emit_plain_inline_char(c);
                }
            }
            InlinePending::BareUrl { buf } => {
                let lower = buf.to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    let (url_part, trail) = trim_bare_url_trailing(&buf);
                    if url_part.len() > 8 {
                        self.emit_osc8_link(url_part, url_part);
                        for c in trail.chars() {
                            self.emit_plain_inline_char(c);
                        }
                        return;
                    }
                }
                for c in buf.chars() {
                    self.emit_plain_inline_char(c);
                }
            }
            InlinePending::InlineCode { buf } => {
                // Unclosed backtick span: emit as open cyan inline code.
                self.out_buf.push_str("\x1b[36m");
                self.out_buf.push_str(&buf);
                self.in_inline_code = true;
            }
            InlinePending::BulletCheckbox { indent, buf } => {
                self.out_buf
                    .push_str(&format!("  {}{}\x1b[36m•{} ", indent, BOLD, RESET));
                for c in buf.chars() {
                    self.emit_inline_char(c);
                }
            }
        }
    }

    fn reset_line_styles(&mut self) {
        self.flush_inline_pending();
        self.flush_tildes(true);
        self.flush_stars(true);
        self.heading_level = 0;
        self.in_quote = false;
        self.in_bold = false;
        self.in_italic = false;
        self.in_strike = false;
        self.in_inline_code = false;
        self.last_word = false;
        if self.pending_underscore {
            self.pending_underscore = false;
            self.out_buf.push('_');
        }
        self.out_buf.push_str(RESET);
        self.out_buf.push('\n');
        self.at_line_start = true;
    }

    fn flush_stars(&mut self, at_eol: bool) {
        if self.star_count == 0 {
            return;
        }
        let count = self.star_count;
        self.star_count = 0;
        if count >= 2 {
            self.in_bold = !self.in_bold;
            if self.heading_level > 0 {
                self.out_buf.push_str(self.active_restore_style());
            } else if self.in_bold {
                self.out_buf.push_str("\x1b[1;97m");
            } else {
                self.out_buf.push_str("\x1b[22;39m");
            }
        } else if count == 1 && !at_eol {
            self.in_italic = !self.in_italic;
            if self.in_italic {
                self.out_buf.push_str("\x1b[3m");
            } else {
                self.out_buf.push_str("\x1b[23m");
            }
        }
    }

    fn flush_tildes(&mut self, _at_eol: bool) {
        if self.tilde_count == 0 {
            return;
        }
        let count = self.tilde_count;
        self.tilde_count = 0;
        if count >= 2 {
            self.in_strike = !self.in_strike;
            if self.in_strike {
                self.out_buf.push_str("\x1b[9m");
            } else {
                self.out_buf.push_str("\x1b[29m");
            }
        } else {
            self.out_buf.push('~');
        }
    }

    fn emit_inline_char(&mut self, ch: char) {
        if self.in_code_block {
            if ch == '\n' {
                self.out_buf.push_str(RESET);
                self.out_buf.push('\n');
                self.at_line_start = true;
            } else {
                self.out_buf.push(ch);
            }
            return;
        }

        if ch == '\n' {
            self.reset_line_styles();
            return;
        }

        // Advance active incremental inline state machine first.
        match std::mem::replace(&mut self.inline_pending, InlinePending::None) {
            InlinePending::None => {}
            InlinePending::BulletCheckbox { indent, mut buf } => {
                buf.push(ch);
                let is_prefix = "[ ] ".starts_with(&buf)
                    || "[x] ".starts_with(&buf)
                    || "[X] ".starts_with(&buf);
                if buf == "[ ] " {
                    self.out_buf
                        .push_str(&format!("  {}\x1b[2;36m☐\x1b[0m ", indent));
                    self.last_word = false;
                    return;
                } else if buf == "[x] " || buf == "[X] " {
                    self.out_buf
                        .push_str(&format!("  {}\x1b[32m☑\x1b[0m ", indent));
                    self.last_word = false;
                    return;
                } else if is_prefix {
                    self.inline_pending = InlinePending::BulletCheckbox { indent, buf };
                    return;
                } else {
                    self.out_buf
                        .push_str(&format!("  {}{}\x1b[36m•{} ", indent, BOLD, RESET));
                    for c in buf.chars() {
                        self.emit_inline_char(c);
                    }
                    return;
                }
            }
            InlinePending::InlineCode { mut buf } => {
                if ch == '`' {
                    let restore = self.active_restore_style();
                    if let Some(uri) = resolve_existing_local_file_uri(&buf) {
                        self.out_buf.push_str(&format!(
                            "\x1b]8;;{}\x07\x1b[36m{}\x1b[39m\x1b]8;;\x07{}",
                            uri, buf, restore
                        ));
                    } else {
                        self.out_buf.push_str("\x1b[36m");
                        self.out_buf.push_str(&buf);
                        self.out_buf.push_str("\x1b[39m");
                        self.out_buf.push_str(restore);
                    }
                    self.last_word = false;
                    return;
                }
                buf.push(ch);
                if buf.len() > 256 {
                    self.out_buf.push_str("\x1b[36m");
                    self.out_buf.push_str(&buf);
                    self.in_inline_code = true;
                } else {
                    self.inline_pending = InlinePending::InlineCode { buf };
                }
                return;
            }
            InlinePending::Bang => {
                if ch == '[' {
                    self.inline_pending = InlinePending::BracketLabel {
                        is_image: true,
                        raw: String::new(),
                        depth: 1,
                    };
                    return;
                }
                self.out_buf.push('!');
                self.last_word = false;
                // fall through to process `ch`
            }
            InlinePending::BracketLabel {
                is_image,
                mut raw,
                mut depth,
            } => {
                if ch == '[' {
                    depth += 1;
                    raw.push(ch);
                    self.inline_pending = InlinePending::BracketLabel {
                        is_image,
                        raw,
                        depth,
                    };
                    return;
                } else if ch == ']' {
                    depth -= 1;
                    if depth == 0 {
                        self.inline_pending = InlinePending::AfterBracket {
                            is_image,
                            label: raw,
                        };
                        return;
                    }
                    raw.push(ch);
                    self.inline_pending = InlinePending::BracketLabel {
                        is_image,
                        raw,
                        depth,
                    };
                    return;
                } else if raw.len() >= 256 {
                    if is_image {
                        self.out_buf.push('!');
                    }
                    self.out_buf.push('[');
                    for c in raw.chars() {
                        self.emit_plain_inline_char(c);
                    }
                    self.emit_plain_inline_char(ch);
                    return;
                } else {
                    raw.push(ch);
                    self.inline_pending = InlinePending::BracketLabel {
                        is_image,
                        raw,
                        depth,
                    };
                    return;
                }
            }
            InlinePending::AfterBracket { is_image, label } => {
                if ch == '(' {
                    self.inline_pending = InlinePending::LinkUrl {
                        is_image,
                        label,
                        url: String::new(),
                        paren_depth: 1,
                    };
                    return;
                }
                if is_image {
                    self.out_buf.push('!');
                }
                self.out_buf.push('[');
                for c in label.chars() {
                    self.emit_plain_inline_char(c);
                }
                self.out_buf.push(']');
                self.last_word = false;
                // fall through to process `ch`
            }
            InlinePending::LinkUrl {
                is_image,
                label,
                mut url,
                mut paren_depth,
            } => {
                if ch == '(' {
                    paren_depth += 1;
                    url.push(ch);
                    self.inline_pending = InlinePending::LinkUrl {
                        is_image,
                        label,
                        url,
                        paren_depth,
                    };
                    return;
                } else if ch == ')' {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        let clean_url = url
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_matches(['<', '>']);
                        let clean_label = strip_md_links(&label);
                        let visible = if clean_label.is_empty() {
                            clean_url
                        } else {
                            clean_label.as_str()
                        };
                        self.emit_osc8_link(clean_url, visible);
                        return;
                    }
                    url.push(ch);
                    self.inline_pending = InlinePending::LinkUrl {
                        is_image,
                        label,
                        url,
                        paren_depth,
                    };
                    return;
                } else if url.len() >= 2048 {
                    if is_image {
                        self.out_buf.push('!');
                    }
                    self.out_buf.push('[');
                    self.out_buf.push_str(&label);
                    self.out_buf.push_str("](");
                    self.out_buf.push_str(&url);
                    self.out_buf.push(ch);
                    return;
                } else {
                    url.push(ch);
                    self.inline_pending = InlinePending::LinkUrl {
                        is_image,
                        label,
                        url,
                        paren_depth,
                    };
                    return;
                }
            }
            InlinePending::AngleUrl { mut buf } => {
                if ch == '>' {
                    let lower = buf.to_ascii_lowercase();
                    if (lower.starts_with("http://") || lower.starts_with("https://"))
                        && buf.len() > 8
                    {
                        self.emit_osc8_link(&buf, &buf);
                    } else {
                        self.out_buf.push('<');
                        self.out_buf.push_str(&buf);
                        self.out_buf.push('>');
                    }
                    return;
                }
                if ch.is_whitespace() || buf.len() >= 2048 {
                    self.out_buf.push('<');
                    for c in buf.chars() {
                        self.emit_plain_inline_char(c);
                    }
                    // fall through to process `ch`
                } else {
                    buf.push(ch);
                    let lower = buf.to_ascii_lowercase();
                    let still_ok = if lower.len() <= 8 {
                        "https://".starts_with(&lower) || "http://".starts_with(&lower)
                    } else {
                        lower.starts_with("https://") || lower.starts_with("http://")
                    };
                    if still_ok {
                        self.inline_pending = InlinePending::AngleUrl { buf };
                        return;
                    }
                    self.out_buf.push('<');
                    for c in buf.chars() {
                        self.emit_plain_inline_char(c);
                    }
                    return;
                }
            }
            InlinePending::BareUrl { mut buf } => {
                let lower = buf.to_ascii_lowercase();
                let confirmed = lower.starts_with("http://") || lower.starts_with("https://");
                if confirmed {
                    if ch.is_whitespace()
                        || matches!(ch, '<' | '>' | '"' | '\'')
                        || buf.len() >= 2048
                    {
                        let (url_part, trail) = trim_bare_url_trailing(&buf);
                        if url_part.len() > 8 {
                            self.emit_osc8_link(url_part, url_part);
                            for c in trail.chars() {
                                self.emit_plain_inline_char(c);
                            }
                        } else {
                            for c in buf.chars() {
                                self.emit_plain_inline_char(c);
                            }
                        }
                        // fall through to process `ch`
                    } else {
                        buf.push(ch);
                        self.inline_pending = InlinePending::BareUrl { buf };
                        return;
                    }
                } else {
                    buf.push(ch);
                    let lower2 = buf.to_ascii_lowercase();
                    if "https://".starts_with(&lower2) || "http://".starts_with(&lower2) {
                        self.inline_pending = InlinePending::BareUrl { buf };
                        return;
                    }
                    for c in buf.chars() {
                        self.emit_plain_inline_char(c);
                    }
                    return;
                }
            }
        }

        // If we are inside an overflowed (>256) inline code span, wait for closing backtick.
        if self.in_inline_code {
            if ch == '`' {
                self.in_inline_code = false;
                self.last_word = false;
                self.out_buf.push_str("\x1b[39m");
                self.out_buf.push_str(self.active_restore_style());
            } else {
                self.out_buf.push(ch);
            }
            return;
        }

        // Start a new incremental inline token when applicable.
        if ch == '`' {
            self.flush_stars(false);
            self.flush_tildes(false);
            self.inline_pending = InlinePending::InlineCode { buf: String::new() };
            return;
        }
        if ch == '!' {
            self.flush_stars(false);
            self.flush_tildes(false);
            self.inline_pending = InlinePending::Bang;
            return;
        }
        if ch == '[' {
            self.flush_stars(false);
            self.flush_tildes(false);
            self.inline_pending = InlinePending::BracketLabel {
                is_image: false,
                raw: String::new(),
                depth: 1,
            };
            return;
        }
        if ch == '<' {
            self.flush_stars(false);
            self.flush_tildes(false);
            self.inline_pending = InlinePending::AngleUrl { buf: String::new() };
            return;
        }
        if (ch == 'h' || ch == 'H') && !self.last_word {
            self.flush_stars(false);
            self.flush_tildes(false);
            self.inline_pending = InlinePending::BareUrl {
                buf: ch.to_string(),
            };
            return;
        }

        self.emit_plain_inline_char(ch);
    }

    fn emit_plain_inline_char(&mut self, ch: char) {
        if ch == '*' {
            self.flush_tildes(false);
            self.star_count += 1;
            if self.star_count == 2 {
                self.flush_stars(false);
            }
            self.last_word = false;
            return;
        }
        if self.star_count == 1 && ch == ' ' {
            self.star_count = 0;
            self.out_buf.push_str("* ");
            self.last_word = false;
            return;
        }
        self.flush_stars(false);

        if ch == '~' {
            self.tilde_count += 1;
            if self.tilde_count == 2 {
                self.flush_tildes(false);
            }
            self.last_word = false;
            return;
        }
        self.flush_tildes(false);

        if ch == '_' {
            if self.pending_underscore {
                // "__" in a row: literal underscores, intraword per CommonMark
                self.pending_underscore = false;
                self.out_buf.push_str("__");
                self.last_word = true;
            } else {
                // hold: resolve on next char (prev/next word boundary decides)
                self.pending_underscore = true;
            }
            return;
        }
        if self.pending_underscore {
            self.pending_underscore = false;
            let prev_word = self.last_word;
            let next_word = ch.is_alphanumeric() || ch == '_';
            if self.in_italic {
                if prev_word && !next_word {
                    // closing `_` (word char before, boundary after)
                    self.in_italic = false;
                    self.out_buf.push_str("\x1b[23m");
                } else {
                    self.out_buf.push('_');
                }
            } else if !prev_word && next_word {
                // opening `_` (boundary before, word char after)
                self.in_italic = true;
                self.out_buf.push_str("\x1b[3m");
            } else {
                // intraword or isolated `_`: literal
                self.out_buf.push('_');
            }
        }

        self.out_buf.push(ch);
        self.last_word = ch.is_alphanumeric();
    }

    fn push_char(&mut self, ch: char) {
        if !self.at_line_start {
            self.emit_inline_char(ch);
            return;
        }

        if self.in_code_block {
            self.prefix_buf.push(ch);
            if ch == '\n' {
                let line = self.prefix_buf.trim_end_matches(['\r', '\n']);
                let trimmed_l = line.trim();
                let ticks = trimmed_l.chars().take_while(|&c| c == '`').count();
                if ticks >= self.code_fence_len.max(3) && trimmed_l[ticks..].trim().is_empty() {
                    self.in_code_block = false;
                    self.code_fence_len = 0;
                    self.code_line_num = 0;
                    self.code_lang = CodeLang::Generic;
                    self.code_highlighter = None;
                    let t = crate::hud::theme();
                    let rule_w = self.effective_cols().saturating_sub(6).max(16);
                    self.out_buf.push_str(&format!(
                        "  {}╰{}{}\n",
                        t.border,
                        "─".repeat(rule_w),
                        RESET
                    ));
                } else {
                    self.code_line_num += 1;
                    let t = crate::hud::theme();
                    let highlighted = self
                        .code_highlighter
                        .as_mut()
                        .and_then(|hl| highlight_with_syntect(hl, line))
                        .unwrap_or_else(|| highlight_code_line_lang(line, self.code_lang));
                    self.out_buf.push_str(&format!(
                        "  {}│{}{:>3} {}│{} {}\n",
                        t.border, t.muted, self.code_line_num, t.border, RESET, highlighted
                    ));
                }
                self.prefix_buf.clear();
                self.at_line_start = true;
            }
            return;
        }

        self.prefix_buf.push(ch);

        if ch == '\n' {
            let full_line = std::mem::take(&mut self.prefix_buf);
            let trimmed = full_line.trim();
            if trimmed.starts_with('|') {
                self.table_rows.push(trimmed.to_string());
                self.at_line_start = true;
                return;
            }
            self.flush_table();
            if trimmed.is_empty() {
                self.out_buf.push('\n');
                self.at_line_start = true;
                return;
            }
            if trimmed.starts_with("```") {
                let ticks = trimmed.chars().take_while(|&c| c == '`').count();
                let lang = trimmed[ticks..].trim();
                // Treat plain-text fences as unlabeled so the frame header never shows a
                // pointless `text` / `code` tag above the block.
                let plain_alias = matches!(
                    lang.to_ascii_lowercase().as_str(),
                    "" | "text" | "txt" | "plain" | "plaintext" | "code"
                );
                let label = if plain_alias { "" } else { lang };
                self.in_code_block = true;
                self.code_fence_len = ticks;
                self.code_line_num = 0;
                self.code_lang = CodeLang::from_fence(lang);
                self.code_highlighter = make_code_highlighter(lang);
                let t = crate::hud::theme();
                if label.is_empty() {
                    let rule_w = self.effective_cols().saturating_sub(5).max(8);
                    self.out_buf.push_str(&format!(
                        "  {}╭{}{}\n",
                        t.border,
                        "─".repeat(rule_w),
                        RESET
                    ));
                } else {
                    let rule_w = self
                        .effective_cols()
                        .saturating_sub(9 + label.chars().count())
                        .max(8);
                    self.out_buf.push_str(&format!(
                        "  {}╭─{} {}{}{} {}{}{}\n",
                        t.border,
                        RESET,
                        t.accent,
                        label,
                        RESET,
                        t.border,
                        "─".repeat(rule_w),
                        RESET
                    ));
                }
                self.at_line_start = true;
                return;
            }
            if trimmed.len() >= 3
                && (trimmed.chars().all(|c| c == '-')
                    || trimmed.chars().all(|c| c == '*')
                    || trimmed.chars().all(|c| c == '─'))
            {
                let rule_w = self.effective_cols().saturating_sub(4).max(16);
                self.out_buf
                    .push_str(&format!("  {}{}{}\n", DIM, "─".repeat(rule_w), RESET));
                self.at_line_start = true;
                return;
            }
            self.at_line_start = false;
            self.out_buf.push_str("  ");
            for c in full_line.chars() {
                self.emit_inline_char(c);
            }
            return;
        }

        let leading_spaces = self.prefix_buf.chars().take_while(|&c| c == ' ').count();
        if self.prefix_buf[leading_spaces..].is_empty() {
            if leading_spaces >= 8 {
                self.flush_table();
                let pending = std::mem::take(&mut self.prefix_buf);
                self.at_line_start = false;
                self.out_buf.push_str(&format!("  {}", pending));
            }
            return;
        }

        if self.prefix_buf[leading_spaces..].starts_with('|') {
            return;
        }
        self.flush_table();
        let rest = &self.prefix_buf[leading_spaces..];

        if rest.starts_with('#') {
            let hashes = rest.chars().take_while(|&c| c == '#').count();
            if rest.len() > hashes {
                let next_c = rest[hashes..].chars().next().unwrap_or(' ');
                if next_c == ' ' && hashes <= 6 {
                    self.prefix_buf.clear();
                    self.at_line_start = false;
                    self.heading_level = hashes as u8;
                    let prefix = match hashes {
                        1 => "\n  \x1b[1;4;36m▍ ",
                        2 => "\n  \x1b[1;36m▎ ",
                        3 => "\n  \x1b[1;97m▸ ",
                        _ => "\n  \x1b[1;2;36m▪ ",
                    };
                    self.out_buf.push_str(prefix);
                } else {
                    let pending = rest.to_string();
                    self.prefix_buf.clear();
                    self.at_line_start = false;
                    self.out_buf.push_str("  ");
                    for c in pending.chars() {
                        self.emit_inline_char(c);
                    }
                }
            }
            return;
        }

        if rest.starts_with("- ") || rest.starts_with("* ") {
            let indent = " ".repeat(leading_spaces.min(6));
            self.prefix_buf.clear();
            self.at_line_start = false;
            self.inline_pending = InlinePending::BulletCheckbox {
                indent,
                buf: String::new(),
            };
            return;
        }

        if rest.starts_with("• ") {
            let indent = " ".repeat(leading_spaces.min(6));
            self.prefix_buf.clear();
            self.at_line_start = false;
            self.out_buf
                .push_str(&format!("  {}{}\x1b[36m•{} ", indent, BOLD, RESET));
            return;
        }

        if rest.starts_with("> ") {
            self.prefix_buf.clear();
            self.at_line_start = false;
            self.in_quote = true;
            self.out_buf.push_str("  \x1b[2;36m▎\x1b[0m \x1b[3m");
            return;
        }

        if rest.starts_with('-') || rest.starts_with('*') {
            let is_bold_start =
                rest.starts_with("**") && rest.len() >= 3 && !rest.chars().all(|c| c == '*');
            let is_bullet_text = !rest.chars().all(|c| c == '-' || c == '*');
            if is_bold_start || is_bullet_text {
                let indent = " ".repeat(leading_spaces.min(6));
                let pending = rest.to_string();
                self.prefix_buf.clear();
                self.at_line_start = false;
                self.out_buf.push_str(&format!("  {}", indent));
                for c in pending.chars() {
                    self.emit_inline_char(c);
                }
            }
            return;
        }

        if rest.starts_with('`') {
            if !rest.chars().all(|c| c == '`') && !rest.starts_with("```") {
                let indent = " ".repeat(leading_spaces.min(6));
                let pending = rest.to_string();
                self.prefix_buf.clear();
                self.at_line_start = false;
                self.out_buf.push_str(&format!("  {}", indent));
                for c in pending.chars() {
                    self.emit_inline_char(c);
                }
            }
            return;
        }

        if rest
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
        {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let after = &rest[digits.len()..];
            if after == ". " || after == ") " {
                let indent = " ".repeat(leading_spaces.min(6));
                self.prefix_buf.clear();
                self.at_line_start = false;
                self.out_buf
                    .push_str(&format!("  {}\x1b[1;36m{}.\x1b[0m ", indent, digits));
            } else if after.len() >= 2 || (!after.is_empty() && after != "." && after != ")") {
                let indent = " ".repeat(leading_spaces.min(6));
                let pending = rest.to_string();
                self.prefix_buf.clear();
                self.at_line_start = false;
                self.out_buf.push_str(&format!("  {}", indent));
                for c in pending.chars() {
                    self.emit_inline_char(c);
                }
            }
            return;
        }

        if rest == ">" {
            return;
        }

        let indent = " ".repeat(leading_spaces.min(6));
        let pending = rest.to_string();
        self.prefix_buf.clear();
        self.at_line_start = false;
        self.out_buf.push_str(&format!("  {}", indent));
        for c in pending.chars() {
            self.emit_inline_char(c);
        }
    }
}

#[cfg(test)]
mod markdown_tests {
    use super::*;
    use super::{parse_table_row_cells, strip_md_links};

    #[test]
    fn table_cells_collapse_links_and_images_to_labels() {
        // Screenshot case: a contributors table with avatar image + profile link
        // must measure the visible labels, not the raw markdown URLs.
        let row = "| ![av](https://x/y.png) | [tugayokayokay](https://github.com/tugayokayokay) | Tugay Oktay Okay |";
        let cells = parse_table_row_cells(row);
        assert_eq!(cells, vec!["av", "tugayokayokay", "Tugay Oktay Okay"]);

        // Code spans keep their raw markdown by design.
        assert_eq!(
            parse_table_row_cells("| `[a](b)` | plain |"),
            vec!["`[a](b)`", "plain"]
        );
        // Unmatched brackets pass through untouched.
        assert_eq!(
            parse_table_row_cells("| a [literal | b |"),
            vec!["a [literal", "b"]
        );
        assert_eq!(strip_md_links("[](empty) label"), " label");
        // Nested image-in-link closes at the outermost bracket and recurses into the label.
        assert_eq!(
            strip_md_links("[![img](https://a/i.png)](https://b/u)"),
            "img"
        );
        // Wiki-style URL with balanced parens leaks no stray `)`.
        assert_eq!(strip_md_links("[a](https://b/x_(y)) ab"), "a ab");
        assert_eq!(strip_md_links("no links here"), "no links here");
    }

    #[test]
    fn parse_row_cells_splits_on_plain_pipes_only() {
        let cells = parse_table_row_cells("| a | b | c |");
        assert_eq!(cells, vec!["a", "b", "c"]);

        // Escape'li pipe hücre içinde kalmalı
        let cells = parse_table_row_cells("| a \\| b | c |");
        assert_eq!(cells, vec!["a | b", "c"]);

        // Inline code içindeki pipe bölmemeli
        let cells = parse_table_row_cells("| `x|y` | z |");
        assert_eq!(cells, vec!["`x|y`", "z"]);

        // Dış pipe'lar opsiyonel
        let cells = parse_table_row_cells("a | b");
        assert_eq!(cells, vec!["a", "b"]);
    }

    #[test]
    fn separator_row_detection() {
        assert!(is_table_separator_row(&[
            "---".to_string(),
            ":--:".to_string(),
            " - ".to_string()
        ]));
        assert!(!is_table_separator_row(&[
            "---".to_string(),
            "abc".to_string()
        ]));
        assert!(!is_table_separator_row(&["".to_string()]));
        assert!(!is_table_separator_row(&[]));
    }

    #[test]
    fn render_table_empty_input_returns_empty() {
        assert_eq!(render_markdown_table(&[], 80), "");
        // Boş hücreli satırlar (örn. tek başına "|") çöp kutu çizdirmemeli
        assert_eq!(
            render_markdown_table(&["".to_string(), "|".to_string()], 80),
            ""
        );
    }

    #[test]
    fn render_table_without_separator_uses_first_row_as_header() {
        let rows = vec!["| A | B |".to_string(), "| 1 | 2 |".to_string()];
        let out = render_markdown_table(&rows, 80);
        assert!(out.contains('╭'));
        assert!(out.contains('╰'));
        assert!(out.contains('A'));
        assert!(out.contains('1'));
    }

    #[test]
    fn render_table_resizes_ragged_rows() {
        let rows = vec![
            "| A | B | C |".to_string(),
            "|---|---|---|".to_string(),
            "| only-one |".to_string(),
        ];
        let out = render_markdown_table(&rows, 100);
        assert!(out.contains("only-one"));
        for line in out.lines() {
            assert!(
                line.contains('│')
                    || line.contains('╭')
                    || line.contains('╰')
                    || line.contains('├')
                    || line.contains('┼')
                    || line.contains('┤'),
                "unexpected table line: {line}"
            );
        }
    }

    #[test]
    fn stream_renderer_buffers_table_until_newline() {
        let mut r = MarkdownStreamRenderer::new();
        // push stdout'a (spinner_print) yazar; testte yalnızca panik/veri kaybı yokluğunu doğruluyoruz.
        r.push("| A | B |\n|---|---|\n| 1 | 2 |\n");
        r.finish();
    }
}

#[cfg(test)]
mod robustness_tests {
    use super::*;

    #[test]
    fn probe_narrow_terminal_width_overflow() {
        let rows = vec![
            "| # | Sorun | Etki | Kanıt | Durum | Not |".to_string(),
            "|---|---|---|---|---|---|".to_string(),
            "| 1 | format_string_trap | derleme kırılması | session.rs:727 | fixlendi | tr_en çifti |".to_string(),
            "| 2 | envoy_long_cell_content_that_never_stops | görsel taşma | turn.rs:564 | fixlendi | wrap |".to_string(),
            "| 3 | compact_marker_chain | dedup kırılması | turn.rs:523 | korundu | tasarım |".to_string(),
        ];
        for cols in [40usize, 50, 70, 120] {
            let out = render_markdown_table(&rows, cols);
            for line in out.lines() {
                let w = crate::ansi::visible_width(line);
                assert!(
                    w <= cols,
                    "cols={cols}: line width {w} > terminal {cols}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn table_and_stream_never_panic_on_odd_input() {
        let cells = [
            "",
            "x",
            "çğüşöı İ",
            "日本語テキスト",
            "😀😀😀",
            "a\tb",
            "**b**",
            "`c`",
            "\u{200b}",
            "|",
            "\\|",
        ];
        let widths = [0usize, 1, 2, 3, 5, 20, 80, 500];
        for w in widths {
            for a in cells {
                for b in cells {
                    let rows = vec![
                        format!("| {a} | {b} |"),
                        "|---|---|".to_string(),
                        format!("| {b} | {a} | extra |"),
                        format!("|{a}"),
                    ];
                    let _ = render_markdown_table(&rows, w);
                }
            }
        }
        let mut r = MarkdownStreamRenderer::new();
        for chunk in [
            "# Başlık ğ\n",
            "  ## x",
            "|a|b|\n|-|-|\n|1",
            "|2|\n",
            "```rs\nfn é(){}\n",
            "```\n",
            "####### 7\n",
            "**uns",
            "`tick",
            "日本",
            "\n",
            "- [ ] ",
            "1. ",
            "> q\n",
        ] {
            r.push(chunk);
        }
        r.finish();
    }

    #[test]
    fn code_line_highlighter_colors_keywords_strings_and_comments() {
        let h = super::highlight_code_line("pub fn compute(x: usize) -> String { // note");
        assert!(h.contains("\x1b[1;35mpub\x1b[0m"));
        assert!(h.contains("\x1b[1;35mfn\x1b[0m"));
        assert!(h.contains("\x1b[36mcompute\x1b[0m"));
        assert!(h.contains("\x1b[33mString\x1b[0m"));
        assert!(h.contains("// note"));
    }

    #[test]
    fn code_line_highlighter_supports_json_yaml_diff_and_unclosed_fence() {
        let j = super::highlight_code_line_lang("  \"model\": \"qwen\",", super::CodeLang::Json);
        assert!(j.contains("\x1b[36m  \"model\"\x1b[0m"));

        let y = super::highlight_code_line_lang("host: localhost", super::CodeLang::Yaml);
        assert!(y.contains("\x1b[36mhost"));

        let d_add = super::highlight_code_line_lang("+added line", super::CodeLang::Diff);
        let d_del = super::highlight_code_line_lang("-removed line", super::CodeLang::Diff);
        assert!(d_add.starts_with("\x1b[32m+added line"));
        assert!(d_del.starts_with("\x1b[31m-removed line"));

        let mut r = MarkdownStreamRenderer::new();
        r.push("```json\n{\"ok\": true}");
        assert!(r.in_code_block);
        r.finish();
        assert!(!r.in_code_block);
    }

    #[test]
    fn fullscreen_width_render_hides_raw_fences_behind_box_frame() {
        let md = "Örnek:\n```rust\nfn main() {}\n```\n";
        let out = MarkdownStreamRenderer::render_to_string_for_width(md, 60);
        let plain = crate::tools::strip_ansi_codes_for_diag(&out);
        assert!(!plain.contains("```"), "raw fence leaked: {plain}");
        assert!(plain.contains("╭─"), "expected opening frame: {plain}");
        assert!(plain.contains("rust"), "expected lang label: {plain}");
        assert!(plain.contains("│"), "expected code gutter: {plain}");
        assert!(plain.contains("fn main"), "expected code body: {plain}");
        assert!(plain.contains("╰"), "expected closing frame: {plain}");
    }

    #[test]
    fn plain_text_code_fence_has_no_header_label() {
        for fence in ["```\n", "```text\n", "```txt\n", "```plain\n"] {
            let md = format!("Örnek:\n{fence}Merhaba dünya\n```\n");
            let out = MarkdownStreamRenderer::render_to_string_for_width(&md, 60);
            assert!(!out.contains("```"), "raw fence leaked: {out}");
            assert!(
                !out.contains("text") && out.contains("╭─"),
                "plain fence must draw a bare frame without a `text` label: {out}"
            );
            assert!(out.contains("Merhaba dünya"), "expected code body: {out}");
        }
    }

    #[test]
    fn streaming_renders_markdown_links_as_osc8_hyperlinks() {
        let out = MarkdownStreamRenderer::render_to_string(
            "See [Spavn Docs](https://spavn.dev/docs) and [Wiki](https://en.wikipedia.org/wiki/Rust_(programming_language)).",
        );
        assert!(out.contains(
            "\x1b]8;;https://spavn.dev/docs\x07\x1b[4;36mSpavn Docs\x1b[24;39m\x1b]8;;\x07"
        ));
        assert!(out.contains("\x1b]8;;https://en.wikipedia.org/wiki/Rust_(programming_language)\x07\x1b[4;36mWiki\x1b[24;39m\x1b]8;;\x07"));
        // Raw markdown syntax must not leak to the reader
        assert!(!out.contains("[Spavn Docs]("));
        assert!(!out.contains("[Wiki]("));
    }

    #[test]
    fn streaming_code_block_supports_nested_fences_and_line_numbers() {
        let md = "````markdown\n```rust\nfn main() {}\n```\n````\n";
        let out = MarkdownStreamRenderer::render_to_string(md);
        let plain = crate::tools::strip_ansi_codes_for_diag(&out);
        assert!(plain.contains("markdown"), "expected lang label: {plain}");
        assert!(plain.contains("  1 "), "expected line 1 gutter: {plain}");
        assert!(plain.contains("  2 "), "expected line 2 gutter: {plain}");
        assert!(plain.contains("  3 "), "expected line 3 gutter: {plain}");
        assert!(
            plain.contains("```rust"),
            "nested triple backticks must stay inside block: {plain}"
        );
    }

    #[test]
    fn syntect_highlights_rust_and_python_multiline_constructs() {
        let md = "```python\ndef greet(name: str) -> str:\n    \"\"\"multi-line\n    docstring\"\"\"\n    return f\"hi {name}\"\n```\n";
        let out = MarkdownStreamRenderer::render_to_string(md);
        assert!(out.contains("python"), "expected python fence label: {out}");
        assert!(out.contains("greet"), "expected function name: {out}");
        assert!(
            out.contains("docstring"),
            "expected multiline docstring: {out}"
        );
        // Syntect should emit color escapes when not NO_COLOR.
        if !crate::hud::theme().is_no_color() {
            assert!(
                out.contains("\x1b[38;"),
                "expected syntect ANSI color escapes: {out}"
            );
        }
    }

    #[test]
    fn streaming_renders_bare_and_angle_urls_with_clean_punctuation() {
        let out = MarkdownStreamRenderer::render_to_string(
            "Open https://example.com/a_(b). Also <https://example.org/x>!",
        );
        assert!(out.contains("\x1b]8;;https://example.com/a_(b)\x07\x1b[4;36mhttps://example.com/a_(b)\x1b[24;39m\x1b]8;;\x07."));
        assert!(out.contains("\x1b]8;;https://example.org/x\x07\x1b[4;36mhttps://example.org/x\x1b[24;39m\x1b]8;;\x07!"));
        // Trailing period must stay outside the OSC 8 link
        assert!(!out.contains("https://example.com/a_(b).\x07"));
    }

    #[test]
    fn streaming_renders_nested_image_link_and_preserves_plain_brackets() {
        let out = MarkdownStreamRenderer::render_to_string(
            "[INFO] badge: [![build](https://img.shields.io/a.svg)](https://github.com/org/repo)",
        );
        assert!(out.contains("[INFO]"));
        assert!(out.contains(
            "\x1b]8;;https://github.com/org/repo\x07\x1b[4;36mbuild\x1b[24;39m\x1b]8;;\x07"
        ));
    }

    #[test]
    fn streaming_renders_checkboxes_strikethrough_and_heading_hierarchy() {
        let out = MarkdownStreamRenderer::render_to_string(
            "# Title\n## Section\n### Sub\n- [ ] pending\n- [x] done\n- [Link](https://spavn.dev)\n~~old~~ text and a || b",
        );
        assert!(out.contains("\x1b[1;4;36m▍ Title"));
        assert!(out.contains("\x1b[1;36m▎ Section"));
        assert!(out.contains("\x1b[1;97m▸ Sub"));
        assert!(out.contains("☐\x1b[0m pending"));
        assert!(out.contains("☑\x1b[0m done"));
        assert!(out.contains("\x1b]8;;https://spavn.dev\x07\x1b[4;36mLink\x1b[24;39m\x1b]8;;\x07"));
        assert!(out.contains("\x1b[9mold\x1b[29m"));
        // Prose `||` must NOT be corrupted into box-drawing `││`
        assert!(out.contains("a || b"));
    }

    #[test]
    fn streaming_inline_code_links_existing_local_file_with_line() {
        let out = MarkdownStreamRenderer::render_to_string(
            "Check `Cargo.toml:3` and `nonexistent_xyz_file.rs:9`",
        );
        assert!(out.contains("\x1b]8;;file://"));
        assert!(out.contains("Cargo.toml#L3\x07\x1b[36mCargo.toml:3\x1b[39m\x1b]8;;\x07"));
        assert!(!out.contains("nonexistent_xyz_file.rs#L9"));
    }

    #[test]
    fn markdown_table_preserves_clickable_osc8_links_without_bleeding_borders() {
        let rows = vec![
            "| Repo | Link |".to_string(),
            "|---|---|".to_string(),
            "| spavn | [GitHub](https://github.com/tugayoktayokay/spavn-cli) |".to_string(),
        ];
        let out = render_markdown_table(&rows, 80);
        assert!(out.contains("\x1b]8;;https://github.com/tugayoktayokay/spavn-cli\x07"));
        assert!(out.contains("GitHub"));
        assert!(!out.contains("[GitHub]("));
        // Every opened OSC 8 link must be closed before the cell border
        let opens = out.matches("\x1b]8;;https://").count();
        let closes = out.matches("\x1b]8;;\x07").count();
        assert_eq!(opens, closes);
        // Column widths stay within terminal budget
        for line in out.lines() {
            assert!(crate::ansi::visible_width(line) <= 80);
        }
    }
}

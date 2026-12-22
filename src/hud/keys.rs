//! Decoding of terminal navigation keys, mouse wheel events, and raw escape streams.
//!
//! Arrow/Home/End/Shift-Tab arrive as `ESC [ <final>` (xterm), `ESC O <final>`
//! (application cursor mode), or modified CSI sequences (`ESC [ 1 ; <mod> <final>`).
//! Scroll wheel events arrive as SGR mouse (`ESC [ < 64/65 ; col ; row M`), X10 mouse
//! (`ESC [ M <cb> <cx> <cy>`), or alternate-scroll arrows (`ESC [ A` / `ESC [ B`).
//! Every interactive input loop shares this parser and pending-escape carry-over buffer
//! so split sequences across `read(2)` boundaries can never leak `[A`, `[B`, `3M`, or
//! `<64;...` into search filters, secrets, approvals, or the composer.

use std::io;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A navigation key recognised inside a raw read buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NavKey {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    /// `Shift+Tab` — reported as `ESC [ Z`.
    BackTab,
}

/// High-level input event decoded from a raw stdin chunk for menus, pickers, and modals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerEvent {
    Nav(NavKey),
    PageUp,
    PageDown,
    Esc,
    Enter,
    Tab,
    Backspace,
    CtrlC,
    CtrlU,
    Text(String),
}

/// Result of one raw non-canonical stdin poll/read for picker loops.
pub(crate) enum PickerRead {
    Events(Vec<PickerEvent>),
    Retry,
    Interrupted,
    Eof,
}

/// Maximum lifetime of an incomplete escape tail in `SHARED_PENDING_ESC`.
/// Real split terminal sequences arrive within a few milliseconds (even over SSH/tmux well
/// under 150ms); expiring older fragments guarantees a stray `\x1b[` / `\x1b]` / `\x1b_` can
/// never wedge the keyboard and swallow subsequent typed text.
const PENDING_ESC_TTL: Duration = Duration::from_millis(150);

struct PendingEsc {
    bytes: Vec<u8>,
    saved_at: Option<Instant>,
    taken_at: Option<Instant>,
}

/// Shared carry-over buffer for split escape / mouse / OSC / UTF-8 tails across `read()`
/// boundaries AND across `LiveSpinner` <-> `read_bottom_dock_input` <-> modal handoffs.
static SHARED_PENDING_ESC: LazyLock<Mutex<PendingEsc>> = LazyLock::new(|| {
    Mutex::new(PendingEsc {
        bytes: Vec::new(),
        saved_at: None,
        taken_at: None,
    })
});

pub(crate) fn take_shared_pending_esc(dst: &mut [u8]) -> usize {
    if let Ok(mut slot) = SHARED_PENDING_ESC.lock() {
        let expired = slot
            .saved_at
            .is_some_and(|ts| ts.elapsed() > PENDING_ESC_TTL);
        if expired {
            slot.bytes.clear();
            slot.saved_at = None;
            slot.taken_at = None;
            return 0;
        }
        let take = slot.bytes.len().min(128).min(dst.len());
        if take > 0 {
            dst[..take].copy_from_slice(&slot.bytes[..take]);
            slot.bytes.clear();
            slot.taken_at = slot.saved_at.take();
            return take;
        }
        slot.taken_at = None;
    }
    0
}

pub(crate) fn save_shared_pending_esc(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut slot) = SHARED_PENDING_ESC.lock() {
        let ts = slot.taken_at.take().unwrap_or_else(Instant::now);
        if ts.elapsed() > PENDING_ESC_TTL {
            slot.bytes.clear();
            slot.saved_at = None;
            return;
        }
        slot.bytes.clear();
        let keep = bytes.len().min(128);
        slot.bytes.extend_from_slice(&bytes[..keep]);
        slot.saved_at = Some(ts);
    }
}

/// Re-saves unchanged carry-over bytes across an empty `read()` tick without extending the TTL.
pub(crate) fn requeue_shared_pending_esc(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut slot) = SHARED_PENDING_ESC.lock() {
        let Some(ts) = slot.taken_at.take() else {
            return;
        };
        if ts.elapsed() > PENDING_ESC_TTL {
            slot.bytes.clear();
            slot.saved_at = None;
            return;
        }
        slot.bytes.clear();
        let keep = bytes.len().min(128);
        slot.bytes.extend_from_slice(&bytes[..keep]);
        slot.saved_at = Some(ts);
    }
}

#[cfg(test)]
pub(crate) fn reset_shared_pending_esc_for_test(bytes: &[u8], age: Duration) {
    if let Ok(mut slot) = SHARED_PENDING_ESC.lock() {
        slot.bytes.clear();
        slot.bytes.extend_from_slice(bytes);
        let ts = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        slot.saved_at = if bytes.is_empty() { None } else { Some(ts) };
        slot.taken_at = None;
    }
}

/// Returns `true` when `rem` (starting with `0x1b` ESC) is an incomplete escape / CSI /
/// SGR-mouse / X10-mouse / SS3 / OSC / DCS / APC sequence split across two `read()` calls.
pub(crate) fn is_incomplete_escape_tail(rem: &[u8]) -> bool {
    if rem.is_empty() || rem[0] != 27 {
        return false;
    }
    if rem.len() == 1 {
        return true;
    }
    match rem[1] {
        b'[' => {
            if rem.starts_with(b"\x1b[M") {
                return rem.len() < 6;
            }
            if rem.len() >= 64 {
                return false;
            }
            !rem[2..].iter().any(|&c| (b'@'..=b'~').contains(&c))
        }
        b'O' => rem.len() < 3,
        b']' | b'P' | b'_' | b'X' | b'^' => {
            if rem.len() >= 128 {
                return false;
            }
            let body = &rem[2..];
            for i in 0..body.len() {
                if body[i] == 0x07 {
                    return false;
                }
                if body[i] == 0x1b && i + 1 < body.len() && body[i + 1] == b'\\' {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Returns the byte length of the escape sequence starting at `rem[0] == 0x1b`.
/// Assumes `rem` is non-empty and complete (or capped/truncated).
pub(crate) fn consume_escape_sequence(rem: &[u8]) -> usize {
    if rem.is_empty() {
        return 0;
    }
    if rem[0] != 27 || rem.len() == 1 {
        return 1;
    }
    match rem[1] {
        b'[' => {
            if rem.starts_with(b"\x1b[M") {
                return 6.min(rem.len());
            }
            for (i, &c) in rem.iter().enumerate().skip(2) {
                if (b'@'..=b'~').contains(&c) {
                    return i + 1;
                }
            }
            rem.len()
        }
        b'O' => 3.min(rem.len()),
        b']' | b'P' | b'_' | b'X' | b'^' => {
            let mut i = 2;
            while i < rem.len() {
                if rem[i] == 0x07 {
                    return i + 1;
                }
                if rem[i] == 0x1b && i + 1 < rem.len() && rem[i + 1] == b'\\' {
                    return i + 2;
                }
                i += 1;
            }
            rem.len()
        }
        _ => 2.min(rem.len()),
    }
}

/// Matches an orphaned SGR mouse sequence missing its leading `\x1b` (e.g. `[<65;42;12M` or
/// `<65;42;12m`), requiring three semicolon-separated digit groups terminated immediately by
/// `M` or `m` so ordinary text/code can never be misclassified.
pub(crate) fn match_orphaned_sgr_mouse_fragment(rem: &[u8]) -> Option<usize> {
    let body_start = if rem.starts_with(b"[<") {
        2
    } else if rem.starts_with(b"<") {
        1
    } else {
        return None;
    };
    let mut i = body_start;
    let max = rem.len().min(body_start + 24);
    let mut semis = 0u8;
    let mut digits_in_part = 0u8;
    while i < max {
        let b = rem[i];
        if b.is_ascii_digit() {
            digits_in_part = digits_in_part.saturating_add(1);
            if digits_in_part > 6 {
                return None;
            }
        } else if b == b';' {
            if digits_in_part == 0 || semis >= 2 {
                return None;
            }
            semis += 1;
            digits_in_part = 0;
        } else if (b == b'M' || b == b'm') && semis == 2 && digits_in_part > 0 {
            return Some(i + 1);
        } else {
            return None;
        }
        i += 1;
    }
    None
}

/// Polls stdin (`fd=0`) up to `timeout_ms` to coalesce split escape/mouse/OSC tails that
/// arrive milliseconds after `\x1b` or `\x1b[...`.
#[cfg(unix)]
pub(crate) fn coalesce_escape_continuation(
    kbuf: &mut [u8],
    mut n: usize,
    timeout_ms: i32,
) -> usize {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }
    const POLLIN: i16 = 0x0001;
    for _ in 0..8 {
        if n >= kbuf.len() {
            break;
        }
        let tail_start = kbuf[..n].iter().rposition(|&b| b == 27);
        let Some(esc_pos) = tail_start else {
            break;
        };
        if !is_incomplete_escape_tail(&kbuf[esc_pos..n]) {
            break;
        }
        let mut pfd = PollFd {
            fd: 0,
            events: POLLIN,
            revents: 0,
        };
        let ready = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if ready <= 0 || (pfd.revents & POLLIN) == 0 {
            break;
        }
        let extra = unsafe {
            super::dock::read(
                0,
                kbuf[n..].as_mut_ptr() as *mut std::ffi::c_void,
                kbuf.len() - n,
            )
        };
        if extra <= 0 {
            break;
        }
        n += extra as usize;
    }
    n
}

#[cfg(not(unix))]
pub(crate) fn coalesce_escape_continuation(_kbuf: &mut [u8], n: usize, _timeout_ms: i32) -> usize {
    n
}

/// Classifies a raw `read(2)` buffer as a navigation key, or `None` when it is not one.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn decode_nav_key(buf: &[u8]) -> Option<NavKey> {
    if buf.len() < 3 || buf[0] != 27 || (buf[1] != b'[' && buf[1] != b'O') {
        return None;
    }
    match buf[2] {
        b'A' => Some(NavKey::Up),
        b'B' => Some(NavKey::Down),
        b'C' => Some(NavKey::Right),
        b'D' => Some(NavKey::Left),
        b'H' => Some(NavKey::Home),
        b'F' => Some(NavKey::End),
        b'Z' => Some(NavKey::BackTab),
        _ => None,
    }
}

fn decode_csi_or_ss3_event(seq: &[u8]) -> Option<PickerEvent> {
    if seq.len() < 3 || seq[0] != 27 {
        return None;
    }
    if seq[1] == b'O' {
        return match seq[2] {
            b'A' => Some(PickerEvent::Nav(NavKey::Up)),
            b'B' => Some(PickerEvent::Nav(NavKey::Down)),
            b'C' => Some(PickerEvent::Nav(NavKey::Right)),
            b'D' => Some(PickerEvent::Nav(NavKey::Left)),
            b'H' => Some(PickerEvent::Nav(NavKey::Home)),
            b'F' => Some(PickerEvent::Nav(NavKey::End)),
            _ => None,
        };
    }
    if seq[1] != b'[' {
        return None;
    }
    if seq.len() == 3 {
        return match seq[2] {
            b'A' | b'a' => Some(PickerEvent::Nav(NavKey::Up)),
            b'B' | b'b' => Some(PickerEvent::Nav(NavKey::Down)),
            b'C' | b'c' => Some(PickerEvent::Nav(NavKey::Right)),
            b'D' | b'd' => Some(PickerEvent::Nav(NavKey::Left)),
            b'H' => Some(PickerEvent::Nav(NavKey::Home)),
            b'F' => Some(PickerEvent::Nav(NavKey::End)),
            b'Z' => Some(PickerEvent::Nav(NavKey::BackTab)),
            _ => None,
        };
    }
    match seq {
        b"\x1b[1~" | b"\x1b[7~" => return Some(PickerEvent::Nav(NavKey::Home)),
        b"\x1b[4~" | b"\x1b[8~" => return Some(PickerEvent::Nav(NavKey::End)),
        b"\x1b[5~" => return Some(PickerEvent::PageUp),
        b"\x1b[6~" => return Some(PickerEvent::PageDown),
        _ => {}
    }
    // Modified CSI arrows / Home / End: `\x1b[1;<mod><final>` or `\x1b[<mod><final>`.
    let body = &seq[2..seq.len() - 1];
    let final_b = seq[seq.len() - 1];
    let is_mod_arrow =
        (body.starts_with(b"1;") && body.len() == 3 && matches!(body[2], b'2'..=b'9'))
            || (body.len() == 1 && matches!(body[0], b'2'..=b'9'));
    if is_mod_arrow {
        return match final_b {
            b'A' => Some(PickerEvent::Nav(NavKey::Up)),
            b'B' => Some(PickerEvent::Nav(NavKey::Down)),
            b'C' => Some(PickerEvent::Nav(NavKey::Right)),
            b'D' => Some(PickerEvent::Nav(NavKey::Left)),
            b'H' => Some(PickerEvent::Nav(NavKey::Home)),
            b'F' => Some(PickerEvent::Nav(NavKey::End)),
            _ => None,
        };
    }
    None
}

/// Parses a raw stdin chunk into structured picker/modal events while returning any trailing
/// incomplete escape sequence or UTF-8 codepoint so callers can carry it into the next read.
///
/// Guarantees that arrows, modified arrows, SGR/X10 mouse events, OSC/DCS replies, and
/// bracketed paste markers can NEVER leak characters like `[A`, `[B`, `3M`, or `<64;...`
/// into search boxes, secret prompts, or approval modals.
pub(crate) fn parse_picker_events(buf: &[u8]) -> (Vec<PickerEvent>, Vec<u8>) {
    let mut events = Vec::new();
    let mut pending = Vec::new();
    let mut idx = 0usize;

    while idx < buf.len() {
        let b = buf[idx];
        if b == 27 {
            let rem = &buf[idx..];
            if rem.len() == 1 && idx == 0 {
                events.push(PickerEvent::Esc);
                idx += 1;
                continue;
            }
            if is_incomplete_escape_tail(rem) {
                pending.extend_from_slice(rem);
                break;
            }
            if rem.starts_with(b"\x1b[<") {
                if let Some((consumed, ev)) = super::fullscreen::parse_sgr_mouse_event(rem) {
                    match ev {
                        super::fullscreen::SgrMouseEvent::Wheel(d) if d < 0 => {
                            events.push(PickerEvent::Nav(NavKey::Up));
                        }
                        super::fullscreen::SgrMouseEvent::Wheel(d) if d > 0 => {
                            events.push(PickerEvent::Nav(NavKey::Down));
                        }
                        _ => {}
                    }
                    idx += consumed;
                    continue;
                }
                idx += consume_escape_sequence(rem);
                continue;
            }
            if rem.starts_with(b"\x1b[M") {
                let consumed = 6.min(rem.len());
                if consumed == 6 {
                    let cb = rem[3].wrapping_sub(32);
                    if (cb & 64) != 0 {
                        match cb & 3 {
                            0 => events.push(PickerEvent::Nav(NavKey::Up)),
                            1 => events.push(PickerEvent::Nav(NavKey::Down)),
                            _ => {}
                        }
                    }
                }
                idx += consumed;
                continue;
            }
            let consumed = consume_escape_sequence(rem);
            if matches!(rem.get(1), Some(b'[' | b'O')) {
                if let Some(ev) = decode_csi_or_ss3_event(&rem[..consumed]) {
                    events.push(ev);
                }
            }
            idx += consumed;
            continue;
        }

        match b {
            b'[' | b'<' => {
                if let Some(consumed) = match_orphaned_sgr_mouse_fragment(&buf[idx..]) {
                    idx += consumed;
                    continue;
                }
                let start = idx;
                idx += 1;
                while idx < buf.len() && buf[idx] >= 32 && buf[idx] != 127 {
                    if matches!(buf[idx], b'[' | b'<')
                        && match_orphaned_sgr_mouse_fragment(&buf[idx..]).is_some()
                    {
                        break;
                    }
                    idx += 1;
                }
                if let Ok(s) = std::str::from_utf8(&buf[start..idx]) {
                    if !s.is_empty() {
                        events.push(PickerEvent::Text(s.to_string()));
                    }
                }
            }
            b'\r' | b'\n' => {
                events.push(PickerEvent::Enter);
                idx += 1;
            }
            b'\t' => {
                events.push(PickerEvent::Tab);
                idx += 1;
            }
            127 | 8 => {
                events.push(PickerEvent::Backspace);
                idx += 1;
            }
            3 => {
                events.push(PickerEvent::CtrlC);
                idx += 1;
            }
            21 => {
                events.push(PickerEvent::CtrlU);
                idx += 1;
            }
            c if c < 32 => {
                idx += 1;
            }
            _ => {
                let start = idx;
                while idx < buf.len() && buf[idx] >= 32 && buf[idx] != 127 {
                    if matches!(buf[idx], b'[' | b'<')
                        && match_orphaned_sgr_mouse_fragment(&buf[idx..]).is_some()
                    {
                        break;
                    }
                    idx += 1;
                }
                let mut slice = &buf[start..idx];
                while !slice.is_empty() {
                    match std::str::from_utf8(slice) {
                        Ok(s) => {
                            if !s.is_empty() {
                                events.push(PickerEvent::Text(s.to_string()));
                            }
                            break;
                        }
                        Err(e) => {
                            let valid = e.valid_up_to();
                            if valid > 0 {
                                if let Ok(s) = std::str::from_utf8(&slice[..valid]) {
                                    events.push(PickerEvent::Text(s.to_string()));
                                }
                            }
                            if let Some(err_len) = e.error_len() {
                                slice = &slice[(valid + err_len).min(slice.len())..];
                            } else if idx == buf.len() {
                                pending.extend_from_slice(&slice[valid..]);
                                break;
                            } else {
                                slice = &slice[(valid + 1).min(slice.len())..];
                            }
                        }
                    }
                }
            }
        }
    }

    (events, pending)
}

/// Reads raw bytes from stdin (`fd=0`), coalesces split escape sequences, parses structured
/// `PickerEvent`s, and stores any incomplete trailing bytes in the shared carry-over buffer.
pub(crate) fn read_picker_events(kbuf: &mut [u8], timeout_ms: i32) -> PickerRead {
    let carry = take_shared_pending_esc(kbuf);
    let n_read = unsafe {
        super::dock::read(
            0,
            kbuf[carry..].as_mut_ptr() as *mut std::ffi::c_void,
            kbuf.len() - carry,
        )
    };
    if n_read == 0 {
        return PickerRead::Retry;
    }
    if n_read < 0 {
        if carry > 0 {
            requeue_shared_pending_esc(&kbuf[..carry]);
        }
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::Interrupted
            || err.kind() == io::ErrorKind::WouldBlock
        {
            PickerRead::Interrupted
        } else {
            PickerRead::Eof
        };
    }
    let total = coalesce_escape_continuation(kbuf, carry + n_read as usize, timeout_ms);
    let (events, pending) = parse_picker_events(&kbuf[..total]);
    if !pending.is_empty() {
        save_shared_pending_esc(&pending);
    }
    PickerRead::Events(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_csi_arrows() {
        assert_eq!(decode_nav_key(b"\x1b[A"), Some(NavKey::Up));
        assert_eq!(decode_nav_key(b"\x1b[B"), Some(NavKey::Down));
        assert_eq!(decode_nav_key(b"\x1b[C"), Some(NavKey::Right));
        assert_eq!(decode_nav_key(b"\x1b[D"), Some(NavKey::Left));
    }

    #[test]
    fn decodes_application_cursor_mode_and_shift_tab() {
        assert_eq!(decode_nav_key(b"\x1bOA"), Some(NavKey::Up));
        assert_eq!(decode_nav_key(b"\x1b[Z"), Some(NavKey::BackTab));
    }

    #[test]
    fn rejects_lone_escape_plain_keys_and_truncated_sequences() {
        assert_eq!(decode_nav_key(b"\x1b"), None);
        assert_eq!(decode_nav_key(b"\x1b["), None);
        assert_eq!(decode_nav_key(b"a"), None);
        assert_eq!(decode_nav_key(b"\x1b[1~"), None);
        assert_eq!(decode_nav_key(b"\x1b[M"), None);
    }

    #[test]
    fn scroll_burst_split_at_any_chunk_size_never_leaks_text() {
        let stream = b"\x1b[A\x1b[A\x1b[A\x1b[A\x1b[A\x1b[B\x1b[B\x1b[<64;42;12M\x1b[<65;42;12M\x1b[<0;10;5M\x1b[<35;10;5M\x1b[M`  \x1b[Ma  \x1b[M   ";
        let expected = vec![
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Down),
            PickerEvent::Nav(NavKey::Down),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Down),
            PickerEvent::Nav(NavKey::Up),
            PickerEvent::Nav(NavKey::Down),
        ];

        for chunk_size in [1usize, 2, 3, 4, 5, 7, 8, 12, stream.len()] {
            let mut pending = Vec::new();
            let mut got = Vec::new();
            let mut chunks = stream.chunks(chunk_size).peekable();
            while let Some(chunk) = chunks.next() {
                let mut combined = pending;
                combined.extend_from_slice(chunk);
                // Simulate `coalesce_escape_continuation` pulling the next bytes when
                // the buffer ends in an incomplete escape tail (e.g. a lone `\x1b`).
                while is_incomplete_escape_tail(
                    combined
                        .iter()
                        .rposition(|&b| b == 27)
                        .map_or(&[][..], |pos| &combined[pos..]),
                ) {
                    if let Some(next_chunk) = chunks.next() {
                        combined.extend_from_slice(next_chunk);
                    } else {
                        break;
                    }
                }
                let (evs, rem) = parse_picker_events(&combined);
                got.extend(evs);
                pending = rem;
            }
            assert_eq!(got, expected, "mismatch at chunk_size={}", chunk_size);
            assert!(
                pending.is_empty(),
                "leftover pending at chunk_size={}: {:?}",
                chunk_size,
                pending
            );
        }

        // A genuinely standalone ESC still produces PickerEvent::Esc.
        let (esc_ev, esc_pend) = parse_picker_events(b"\x1b");
        assert_eq!(esc_ev, vec![PickerEvent::Esc]);
        assert!(esc_pend.is_empty());
    }

    #[test]
    fn incomplete_escape_tail_covers_x10_mouse_and_osc() {
        assert!(is_incomplete_escape_tail(b"\x1b"));
        assert!(is_incomplete_escape_tail(b"\x1b["));
        assert!(is_incomplete_escape_tail(b"\x1b[<65;50;1"));
        assert!(!is_incomplete_escape_tail(b"\x1b[<65;50;13M"));
        assert!(is_incomplete_escape_tail(b"\x1b[M"));
        assert!(is_incomplete_escape_tail(b"\x1b[M` "));
        assert!(!is_incomplete_escape_tail(b"\x1b[M`  "));
        assert!(is_incomplete_escape_tail(b"\x1b]11;rgb:0000"));
        assert!(!is_incomplete_escape_tail(b"\x1b]11;rgb:0000\x07"));
        assert!(!is_incomplete_escape_tail(b"\x1b]11;rgb:0000\x1b\\"));
    }

    #[test]
    fn decodes_turkish_utf8_across_chunk_boundary_and_swallows_osc_and_paste_markers() {
        let mut combined = Vec::new();
        combined.extend_from_slice(b"\x1b[200~");
        combined.extend_from_slice("ş".as_bytes());
        let first_half = &combined[..combined.len() - 1];
        let second_half = &[combined[combined.len() - 1]];

        let (e1, p1) = parse_picker_events(first_half);
        assert!(e1.is_empty());
        assert_eq!(p1.len(), 1);

        let mut next = p1;
        next.extend_from_slice(second_half);
        next.extend_from_slice(b"\x1b[201~\x1b]11;rgb:1111/2222/3333\x07");
        let (e2, p2) = parse_picker_events(&next);
        assert_eq!(e2, vec![PickerEvent::Text("ş".to_string())]);
        assert!(p2.is_empty());
    }

    #[test]
    fn decodes_modified_arrows_and_page_keys() {
        let (evs, pend) =
            parse_picker_events(b"\x1b[1;2A\x1b[1;5B\x1b[5~\x1b[6~\x1b[1;5u\x1b[3;5~");
        assert_eq!(
            evs,
            vec![
                PickerEvent::Nav(NavKey::Up),
                PickerEvent::Nav(NavKey::Down),
                PickerEvent::PageUp,
                PickerEvent::PageDown,
            ]
        );
        assert!(pend.is_empty());
    }

    #[test]
    fn strips_orphaned_sgr_mouse_fragments_without_eating_normal_text() {
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"[<65;42;12M"), Some(11));
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"<64;10;5mrest"), Some(9));
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"[<0;120;24M"), Some(11));
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"<foo;1;2M"), None);
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"[<65;42M"), None);
        assert_eq!(match_orphaned_sgr_mouse_fragment(b"a<b"), None);

        let (evs, pend) = parse_picker_events(b"[<65;42;12M<64;10;5mqwen");
        assert_eq!(evs, vec![PickerEvent::Text("qwen".to_string())]);
        assert!(pend.is_empty());
    }

    #[test]
    fn shared_pending_esc_expires_after_ttl_so_stale_osc_cannot_eat_typing() {
        let mut dst = [0u8; 64];
        reset_shared_pending_esc_for_test(b"\x1b]", Duration::from_millis(10));
        assert_eq!(take_shared_pending_esc(&mut dst), 2);
        assert_eq!(&dst[..2], b"\x1b]");
        // Requeue preserves the original timestamp instead of resetting TTL.
        requeue_shared_pending_esc(b"\x1b]");
        assert_eq!(take_shared_pending_esc(&mut dst), 2);

        // Already-expired tail is dropped immediately on take.
        reset_shared_pending_esc_for_test(b"\x1b]1337;half", Duration::from_millis(200));
        assert_eq!(take_shared_pending_esc(&mut dst), 0);

        // Clear for subsequent tests.
        reset_shared_pending_esc_for_test(b"", Duration::ZERO);
    }
}

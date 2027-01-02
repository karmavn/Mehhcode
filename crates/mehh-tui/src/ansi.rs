use std::borrow::Cow;
use std::fmt::Write as _;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

fn scan_string_terminated_seq(b: &[u8], start: usize) -> usize {
    let mut j = start + 2;
    while j < b.len() {
        match b[j] {
            0x07 => return j + 1 - start,
            0x1b => {
                if b.get(j + 1) == Some(&b'\\') {
                    return j + 2 - start;
                }
                return 0;
            }
            0x18 | 0x1a => return 0,
            _ => j += 1,
        }
    }
    0
}

/// Return the length of the ANSI, OSC, or APC escape sequence starting at `pos`,
/// or 0 if none is found.
pub fn ansi_code_len(s: &str, pos: usize) -> usize {
    let b = s.as_bytes();
    if pos >= b.len() || b[pos] != 0x1b {
        return 0;
    }
    if pos + 1 >= b.len() {
        return 0;
    }

    match b[pos + 1] {
        // CSI sequence: ESC [ <param 0x30..=0x3F>* <intermediate 0x20..=0x2F>* <final 0x40..=0x7E>
        b'[' => {
            let mut j = pos + 2;
            while j < b.len() && (0x30..=0x3f).contains(&b[j]) {
                j += 1;
            }
            while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                j += 1;
            }
            if j < b.len() && (0x40..=0x7e).contains(&b[j]) {
                j + 1 - pos
            } else {
                0
            }
        }
        // OSC (ESC ]), APC (ESC _), DCS (ESC P) terminated by BEL (0x07) or ST (ESC \)
        b']' | b'_' | b'P' => scan_string_terminated_seq(b, pos),
        // SS3 sequence: ESC O <ASCII final byte>
        b'O' if pos + 2 < b.len() && (0x20..=0x7e).contains(&b[pos + 2]) => 3,
        _ => 0,
    }
}

#[inline]
fn is_forbidden_unicode(ch: char) -> bool {
    matches!(
        ch,
        '\u{0080}'..='\u{009F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub(crate) fn is_clean_terminal_text(
    s: &str,
    allow_newlines: bool,
    allow_tabs: bool,
) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let byte = b[i];
        if (0x20..=0x7e).contains(&byte)
            || (allow_tabs && byte == b'\t')
            || (allow_newlines && byte == b'\n')
        {
            i += 1;
            continue;
        }
        if byte < 0x80 {
            return false;
        }
        let Some(ch) = s[i..].chars().next() else {
            return false;
        };
        if is_forbidden_unicode(ch) {
            return false;
        }
        i += ch.len_utf8();
    }
    true
}

/// Strip terminal escape sequences and dangerous control / Bidi override characters,
/// returning `Cow::Borrowed` when `s` already contains no escapes, controls, or Bidi overrides.
/// Preserves `\t`, and preserves `\n` when `allow_newlines` is `true`.
pub fn sanitize_terminal_text_cow(s: &str, allow_newlines: bool) -> Cow<'_, str> {
    if is_clean_terminal_text(s, allow_newlines, true) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(sanitize_terminal_text_owned(s, allow_newlines))
}

/// Strip terminal escape sequences and dangerous control / Bidi override characters.
/// Preserves `\t`, and preserves `\n` when `allow_newlines` is `true`.
pub fn sanitize_terminal_text(s: &str, allow_newlines: bool) -> String {
    sanitize_terminal_text_cow(s, allow_newlines).into_owned()
}

fn sanitize_terminal_text_owned(s: &str, allow_newlines: bool) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut run_start = 0;

    while i < b.len() {
        let byte = b[i];
        if byte == 0x1b {
            if run_start < i {
                out.push_str(&s[run_start..i]);
            }
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
                run_start = i;
                continue;
            }
            if i + 1 < b.len() {
                let next = b[i + 1];
                // PM (ESC ^) or SOS (ESC X) terminated by BEL or ST
                if next == b'^' || next == b'X' {
                    let seq_len = scan_string_terminated_seq(b, i);
                    if seq_len > 0 {
                        i += seq_len;
                        run_start = i;
                        continue;
                    }
                } else if (0x20..=0x2f).contains(&next) {
                    // nF escape sequence: ESC <intermediate 0x20..=0x2F>+ <final 0x30..=0x7E>
                    let mut j = i + 2;
                    while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                        j += 1;
                    }
                    if j < b.len() && (0x30..=0x7e).contains(&b[j]) {
                        i = j + 1;
                        run_start = i;
                        continue;
                    }
                } else if (0x30..=0x7e).contains(&next)
                    && !matches!(next, b'[' | b']' | b'_' | b'P')
                {
                    // 2-byte ESC sequence (e.g. \x1bc, \x1b7, \x1b8, \x1bM)
                    i += 2;
                    run_start = i;
                    continue;
                }
            }
            // Bare ESC or unterminated introducer: strip ESC byte only
            i += 1;
            run_start = i;
            continue;
        }

        if (0x20..=0x7e).contains(&byte) || byte == b'\t' || (allow_newlines && byte == b'\n') {
            i += 1;
            continue;
        }
        if byte < 0x20 || byte == 0x7f {
            if run_start < i {
                out.push_str(&s[run_start..i]);
            }
            i += 1;
            run_start = i;
            continue;
        }

        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();
        if is_forbidden_unicode(ch) {
            if run_start < i {
                out.push_str(&s[run_start..i]);
            }
            i += ch_len;
            run_start = i;
        } else {
            i += ch_len;
        }
    }

    if run_start < b.len() {
        out.push_str(&s[run_start..]);
    }
    out
}

fn grapheme_width(g: &str) -> usize {
    if g == "\t" {
        3
    } else if g.chars().all(|c| c.is_control()) {
        0
    } else {
        g.width()
    }
}

pub(crate) fn next_ansi_pos(s: &str, from: usize) -> usize {
    let bytes = s.as_bytes();
    let mut pos = from;
    while let Some(rel) = bytes[pos..].iter().position(|&b| b == 0x1b) {
        let abs = pos + rel;
        if ansi_code_len(s, abs) > 0 {
            return abs;
        }
        pos = abs + 1;
    }
    s.len()
}

fn safe_ascii_prefix_len(chunk: &str) -> usize {
    let cb = chunk.as_bytes();
    let mut ascii_len = 0;
    while ascii_len < cb.len() && (0x20..=0x7e).contains(&cb[ascii_len]) {
        ascii_len += 1;
    }
    if ascii_len > 0 && ascii_len < cb.len() && cb[ascii_len] >= 0x80 {
        ascii_len -= 1;
    }
    ascii_len
}

/// Strip CSI, OSC, and APC ANSI sequences from `s`.
pub fn strip_ansi(s: &str) -> String {
    let b = s.as_bytes();
    if !b.contains(&0x1b) {
        return s.to_string();
    }
    let mut result = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b {
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
            } else {
                result.push('\x1b');
                i += 1;
            }
        } else if let Some(rel_esc) = b[i..].iter().position(|&c| c == 0x1b) {
            result.push_str(&s[i..i + rel_esc]);
            i += rel_esc;
        } else {
            result.push_str(&s[i..]);
            break;
        }
    }
    result
}

/// Compute visible display width in terminal columns.
/// Strips ANSI/APC, treats tabs as 3 spaces, zero-width as 0.
pub fn visible_width(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }

    let b = s.as_bytes();
    let mut i = 0;
    let mut width = 0;
    let mut fallback = false;
    while i < b.len() {
        let byte = b[i];
        if (0x20..=0x7e).contains(&byte) {
            width += 1;
            i += 1;
        } else if byte == b'\t' {
            width += 3;
            i += 1;
        } else if byte == b'\r' || byte == b'\n' {
            i += 1;
        } else if byte == 0x1b {
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
            } else {
                fallback = true;
                break;
            }
        } else if byte < 0x20 || byte == 0x7f {
            fallback = true;
            break;
        } else {
            let Some(ch) = s[i..].chars().next() else {
                break;
            };
            if ch >= '\u{10000}'
                || matches!(
                    ch,
                    '\u{0080}'..='\u{009F}'
                        | '\u{00AD}'
                        | '\u{0300}'..='\u{036F}'
                        | '\u{1100}'..='\u{11FF}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{20D0}'..='\u{20FF}'
                        | '\u{A960}'..='\u{A97F}'
                        | '\u{D7B0}'..='\u{D7FF}'
                        | '\u{FE00}'..='\u{FEFF}'
                )
            {
                fallback = true;
                break;
            }
            match ch.width() {
                Some(w) if w > 0 => {
                    width += w;
                    i += ch.len_utf8();
                }
                _ => {
                    fallback = true;
                    break;
                }
            }
        }
    }
    if !fallback {
        return width;
    }

    if !b.contains(&0x1b) {
        let mut width = 0;
        for g in s.graphemes(true) {
            width += grapheme_width(g);
        }
        return width;
    }

    let mut width = 0;
    let mut i = 0;
    let mut prev_non_empty = false;
    while i < b.len() {
        if b[i] == 0x1b {
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
                continue;
            }
        }
        let chunk_end = next_ansi_pos(s, i);
        let chunk = &s[i..chunk_end];
        if !chunk.is_empty() {
            if prev_non_empty && chunk.as_bytes()[0] >= 0x80 {
                let clean = strip_ansi(s);
                let mut total = 0;
                for g in clean.graphemes(true) {
                    total += grapheme_width(g);
                }
                return total;
            }
            for g in chunk.graphemes(true) {
                width += grapheme_width(g);
            }
            prev_non_empty = true;
        }
        i = chunk_end;
    }
    width
}

/// Compact representation of an active SGR foreground or background color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SgrColor {
    Basic(u8),
    Indexed(u8),
    Rgb(u8, u8, u8),
    Raw(Box<str>),
}

/// Track active ANSI SGR and OSC 8 styling attributes across line breaks.
#[derive(Debug, Clone, Default)]
pub struct AnsiCodeTracker {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub blink: bool,
    pub inverse: bool,
    pub hidden: bool,
    pub strikethrough: bool,
    pub fg_color: Option<SgrColor>,
    pub bg_color: Option<SgrColor>,
    pub active_hyperlink: Option<(String, String, String)>, // (params, url, terminator)
}

impl AnsiCodeTracker {
    pub fn process(&mut self, code: &str) {
        // OSC 8 hyperlink: \x1b]8;params;url(\x07|\x1b\\)
        if let Some(rest) = code.strip_prefix("\x1b]8;") {
            let (body, term) = if let Some(b) = rest.strip_suffix('\x07') {
                (b, "\x07")
            } else if let Some(b) = rest.strip_suffix("\x1b\\") {
                (b, "\x1b\\")
            } else {
                return;
            };
            if let Some((params, url)) = body.split_once(';') {
                if url.is_empty() {
                    self.active_hyperlink = None;
                } else {
                    self.active_hyperlink =
                        Some((params.to_string(), url.to_string(), term.to_string()));
                }
            }
            return;
        }

        // CSI SGR code: \x1b[...m
        if code.starts_with("\x1b[") && code.ends_with('m') {
            let params = &code[2..code.len() - 1];
            if !params
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
            {
                return;
            }
            if params.is_empty() || params == "0" {
                self.reset();
                return;
            }

            let mut parts = params.split(';');
            while let Some(part) = parts.next() {
                if part.contains(':') {
                    // Handle common colon-delimited sub-parameters (e.g., `4:3` curly underline,
                    // `4:0` underline off, `38:2::R:G:B` / `48:5:N`) without defaulting to `0` reset.
                    let mut sub = part.split(':');
                    if let Ok(primary) = sub.next().unwrap_or("").parse::<u32>() {
                        let rest_valid = !part.ends_with(':')
                            && part.bytes().all(|b| b.is_ascii_digit() || b == b':');
                        match primary {
                            4 => {
                                self.underline = sub.next() != Some("0");
                            }
                            38 if rest_valid => {
                                self.fg_color = Some(SgrColor::Raw(part.into()));
                            }
                            48 if rest_valid => {
                                self.bg_color = Some(SgrColor::Raw(part.into()));
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                let num: u32 = if part.is_empty() {
                    0
                } else if let Ok(n) = part.parse::<u32>() {
                    n
                } else {
                    continue;
                };
                if num == 38 || num == 48 || num == 58 {
                    let mut look = parts.clone();
                    match look.next() {
                        Some("5") => {
                            if let Some(c_str) = look.next() {
                                if let Ok(c) = c_str.parse::<u8>() {
                                    if num != 58 {
                                        let color = SgrColor::Indexed(c);
                                        if num == 38 {
                                            self.fg_color = Some(color);
                                        } else {
                                            self.bg_color = Some(color);
                                        }
                                    }
                                }
                            }
                            parts = look;
                            continue;
                        }
                        Some("2") => {
                            if let (Some(r_str), Some(g_str), Some(b_str)) =
                                (look.next(), look.next(), look.next())
                            {
                                if let (Ok(r), Ok(g), Ok(b)) = (
                                    r_str.parse::<u8>(),
                                    g_str.parse::<u8>(),
                                    b_str.parse::<u8>(),
                                ) {
                                    if num != 58 {
                                        let color = SgrColor::Rgb(r, g, b);
                                        if num == 38 {
                                            self.fg_color = Some(color);
                                        } else {
                                            self.bg_color = Some(color);
                                        }
                                    }
                                }
                            }
                            parts = look;
                            continue;
                        }
                        _ => {}
                    }
                }

                match num {
                    0 => self.reset(),
                    1 => self.bold = true,
                    2 => self.dim = true,
                    3 => self.italic = true,
                    4 | 21 => self.underline = true,
                    5 => self.blink = true,
                    7 => self.inverse = true,
                    8 => self.hidden = true,
                    9 => self.strikethrough = true,
                    22 => {
                        self.bold = false;
                        self.dim = false;
                    }
                    23 => self.italic = false,
                    24 => self.underline = false,
                    25 => self.blink = false,
                    27 => self.inverse = false,
                    28 => self.hidden = false,
                    29 => self.strikethrough = false,
                    39 => self.fg_color = None,
                    49 => self.bg_color = None,
                    30..=37 | 90..=97 => self.fg_color = Some(SgrColor::Basic(num as u8)),
                    40..=47 | 100..=107 => self.bg_color = Some(SgrColor::Basic(num as u8)),
                    _ => {}
                }
            }
        }
    }

    pub fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.fg_color = None;
        self.bg_color = None;
    }

    pub fn write_active_codes(&self, out: &mut String) {
        if !self.has_active_codes() {
            return;
        }
        let has_sgr = self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.fg_color.is_some()
            || self.bg_color.is_some();
        if has_sgr {
            out.push_str("\x1b[");
            let mut first = true;
            let mut push_sep = |out: &mut String| {
                if !first {
                    out.push(';');
                }
                first = false;
            };
            if self.bold {
                push_sep(out);
                out.push('1');
            }
            if self.dim {
                push_sep(out);
                out.push('2');
            }
            if self.italic {
                push_sep(out);
                out.push('3');
            }
            if self.underline {
                push_sep(out);
                out.push('4');
            }
            if self.blink {
                push_sep(out);
                out.push('5');
            }
            if self.inverse {
                push_sep(out);
                out.push('7');
            }
            if self.hidden {
                push_sep(out);
                out.push('8');
            }
            if self.strikethrough {
                push_sep(out);
                out.push('9');
            }
            if let Some(ref fg) = self.fg_color {
                push_sep(out);
                write_sgr_color(out, fg, 38);
            }
            if let Some(ref bg) = self.bg_color {
                push_sep(out);
                write_sgr_color(out, bg, 48);
            }
            out.push('m');
        }

        if let Some((ref params, ref url, ref term)) = self.active_hyperlink {
            out.push_str("\x1b]8;");
            out.push_str(params);
            out.push(';');
            out.push_str(url);
            out.push_str(term);
        }
    }

    pub fn write_line_end_reset(&self, out: &mut String) {
        if self.underline {
            out.push_str("\x1b[24m");
        }
        if self.strikethrough {
            out.push_str("\x1b[29m");
        }
        if self.inverse {
            out.push_str("\x1b[27m");
        }
        if self.bg_color.is_some() {
            out.push_str("\x1b[49m");
        }
        if let Some((_, _, ref term)) = self.active_hyperlink {
            out.push_str("\x1b]8;;");
            out.push_str(term);
        }
    }

    pub fn get_active_codes(&self) -> String {
        let mut res = String::new();
        self.write_active_codes(&mut res);
        res
    }

    pub fn has_active_sgr(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.fg_color.is_some()
            || self.bg_color.is_some()
    }

    pub fn has_active_codes(&self) -> bool {
        self.has_active_sgr() || self.active_hyperlink.is_some()
    }
}

pub(crate) fn close_trailing_hyperlink(line: &str, out: &mut String) {
    if !line.contains("\x1b]8;") {
        return;
    }
    let mut tracker = AnsiCodeTracker::default();
    process_ansi_in_str(line, &mut tracker);
    close_active_hyperlink(out, &tracker.active_hyperlink);
}

pub(crate) fn close_trailing_styles(line: &str, out: &mut String) {
    if !line.as_bytes().contains(&0x1b) {
        return;
    }
    let mut tracker = AnsiCodeTracker::default();
    process_ansi_in_str(line, &mut tracker);
    close_active_hyperlink(out, &tracker.active_hyperlink);
    if tracker.has_active_sgr() {
        out.push_str("\x1b[0m");
    }
}

fn write_sgr_color(out: &mut String, color: &SgrColor, ext_prefix: u8) {
    match color {
        SgrColor::Basic(n) => {
            let _ = write!(out, "{n}");
        }
        SgrColor::Indexed(c) => {
            let _ = write!(out, "{ext_prefix};5;{c}");
        }
        SgrColor::Rgb(r, g, b) => {
            let _ = write!(out, "{ext_prefix};2;{r};{g};{b}");
        }
        SgrColor::Raw(raw) => out.push_str(raw),
    }
}

#[inline]
fn close_active_hyperlink(out: &mut String, hyperlink: &Option<(String, String, String)>) {
    if let Some((_, _, ref term)) = hyperlink {
        out.push_str("\x1b]8;;");
        out.push_str(term);
    }
}

fn truncate_to_width_inner(
    s: &str,
    s_width: usize,
    max_width: usize,
    ellipsis: &str,
    pad: bool,
) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    if s.is_empty() {
        return if pad {
            (" ".repeat(max_width), max_width)
        } else {
            (String::new(), 0)
        };
    }

    if s_width <= max_width {
        if pad {
            let pad_len = max_width - s_width;
            let has_esc = s.as_bytes().contains(&0x1b);
            if pad_len == 0 && !has_esc {
                return (s.to_string(), s_width);
            }
            let mut padded = String::with_capacity(s.len() + pad_len + 8);
            padded.push_str(s);
            if has_esc {
                let mut tracker = AnsiCodeTracker::default();
                process_ansi_in_str(s, &mut tracker);
                if tracker.has_active_codes() {
                    close_active_hyperlink(&mut padded, &tracker.active_hyperlink);
                    padded.push_str("\x1b[0m");
                }
            }
            padded.extend(std::iter::repeat_n(' ', pad_len));
            return (padded, max_width);
        }
        return (s.to_string(), s_width);
    }

    let ell_width = visible_width(ellipsis);
    if ell_width >= max_width {
        let mut clipped = String::new();
        let mut cur = 0;
        let mut ell_tracker = AnsiCodeTracker::default();
        let mut pending = String::new();
        let ebytes = ellipsis.as_bytes();
        let mut ei = 0;
        while ei < ebytes.len() {
            if ebytes[ei] == 0x1b {
                let code_len = ansi_code_len(ellipsis, ei);
                if code_len > 0 {
                    pending.push_str(&ellipsis[ei..ei + code_len]);
                    ei += code_len;
                    continue;
                }
            }
            let chunk_end = next_ansi_pos(ellipsis, ei);
            let chunk = &ellipsis[ei..chunk_end];
            let mut broke = false;
            for g in chunk.graphemes(true) {
                let w = grapheme_width(g);
                if cur + w <= max_width {
                    if !pending.is_empty() {
                        process_ansi_in_str(&pending, &mut ell_tracker);
                        clipped.push_str(&pending);
                        pending.clear();
                    }
                    clipped.push_str(g);
                    cur += w;
                } else {
                    broke = true;
                    break;
                }
            }
            if broke {
                break;
            }
            ei = chunk_end;
        }
        let pad_len = if pad { max_width.saturating_sub(cur) } else { 0 };
        close_active_hyperlink(&mut clipped, &ell_tracker.active_hyperlink);
        let reset = if ell_tracker.has_active_codes() {
            "\x1b[0m"
        } else {
            ""
        };
        clipped.push_str(reset);
        clipped.extend(std::iter::repeat_n(' ', pad_len));
        return (clipped, cur + pad_len);
    }

    let target_width = max_width - ell_width;
    let mut result = String::with_capacity(s.len().min(max_width.saturating_mul(2) + 16));
    let mut kept_width = 0;
    let mut tracker = AnsiCodeTracker::default();
    let mut pending_ansi = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let byte = bytes[i];
        if byte == 0x1b {
            let code_len = ansi_code_len(s, i);
            if code_len > 0 {
                let code = &s[i..i + code_len];
                pending_ansi.push_str(code);
                i += code_len;
                continue;
            }
        }

        let chunk_end = next_ansi_pos(s, i);
        let chunk = &s[i..chunk_end];
        let ascii_len = safe_ascii_prefix_len(chunk);
        if ascii_len > 0 {
            let remaining = target_width.saturating_sub(kept_width);
            if remaining == 0 {
                break;
            }
            if !pending_ansi.is_empty() {
                process_ansi_in_str(&pending_ansi, &mut tracker);
                result.push_str(&pending_ansi);
                pending_ansi.clear();
            }
            let take = ascii_len.min(remaining);
            result.push_str(&chunk[..take]);
            kept_width += take;
            i += take;
            if kept_width >= target_width {
                break;
            }
            continue;
        }

        let mut broke = false;
        for g in chunk.graphemes(true) {
            let w = grapheme_width(g);
            if kept_width + w <= target_width {
                if !pending_ansi.is_empty() {
                    process_ansi_in_str(&pending_ansi, &mut tracker);
                    result.push_str(&pending_ansi);
                    pending_ansi.clear();
                }
                result.push_str(g);
                kept_width += w;
                i += g.len();
            } else {
                broke = true;
                break;
            }
        }
        if broke {
            break;
        }
    }

    let mut out = result;
    let ell_has_esc = ellipsis.as_bytes().contains(&0x1b);
    let mut ell_tracker = AnsiCodeTracker::default();
    if ell_has_esc {
        process_ansi_in_str(ellipsis, &mut ell_tracker);
    }

    if tracker.has_active_codes() {
        close_active_hyperlink(&mut out, &tracker.active_hyperlink);
        out.push_str("\x1b[0m");
        out.push_str(ellipsis);
        close_active_hyperlink(&mut out, &ell_tracker.active_hyperlink);
        out.push_str("\x1b[0m");
    } else {
        out.push_str(ellipsis);
        if ell_tracker.has_active_codes() {
            close_active_hyperlink(&mut out, &ell_tracker.active_hyperlink);
            out.push_str("\x1b[0m");
        }
    }

    let total_cur_width = kept_width + ell_width;
    let out_width = if pad && total_cur_width < max_width {
        out.extend(std::iter::repeat_n(' ', max_width - total_cur_width));
        max_width
    } else {
        total_cur_width
    };

    (out, out_width)
}

/// Truncate text to fit within `max_width`, preserving active SGR styling,
/// appending `ellipsis` + `\x1b[0m`, optionally padding with spaces to `max_width`,
/// and returning `(truncated_string, visible_width)`.
pub fn truncate_to_width_with_width(
    s: &str,
    max_width: usize,
    ellipsis: &str,
    pad: bool,
) -> (String, usize) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    if s.is_empty() {
        return if pad {
            (" ".repeat(max_width), max_width)
        } else {
            (String::new(), 0)
        };
    }
    let s_width = visible_width(s);
    truncate_to_width_inner(s, s_width, max_width, ellipsis, pad)
}

/// Truncate text whose visible width `s_width == visible_width(s)` is already known,
/// avoiding a redundant `visible_width` scan.
pub fn truncate_to_width_known(
    s: &str,
    s_width: usize,
    max_width: usize,
    ellipsis: &str,
    pad: bool,
) -> String {
    truncate_to_width_inner(s, s_width, max_width, ellipsis, pad).0
}

/// Truncate text to fit within `max_width`, preserving active SGR styling,
/// appending `ellipsis` + `\x1b[0m`, and optionally padding with spaces to `max_width`.
pub fn truncate_to_width(s: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    truncate_to_width_with_width(s, max_width, ellipsis, pad).0
}

/// Helper to test if a character is CJK for wrapping purposes.
pub(crate) fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{2EFF}' | // CJK Radicals Supplement
        '\u{2F00}'..='\u{2FDF}' | // Kangxi Radicals
        '\u{3000}'..='\u{303F}' | // CJK Symbols and Punctuation
        '\u{3040}'..='\u{309F}' | // Hiragana
        '\u{30A0}'..='\u{30FF}' | // Katakana
        '\u{3100}'..='\u{312F}' | // Bopomofo
        '\u{31A0}'..='\u{31BF}' | // Bopomofo Extended
        '\u{3400}'..='\u{4DBF}' | // CJK Unified Ideographs Extension A
        '\u{4E00}'..='\u{9FFF}' | // CJK Unified Ideographs
        '\u{AC00}'..='\u{D7AF}' | // Hangul Syllables
        '\u{F900}'..='\u{FAFF}'   // CJK Compatibility Ideographs
    )
}

/// Returns true when `seq` resets or closes an SGR attribute or OSC 8 hyperlink.
fn is_style_reset_seq(seq: &str) -> bool {
    if matches!(seq, "\x1b[m" | "\x1b]8;;\x07" | "\x1b]8;;\x1b\\") {
        return true;
    }
    if let Some(params) = seq.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) {
        return !params.is_empty()
            && params
                .split(';')
                .all(|p| matches!(p, "0" | "22" | "23" | "24" | "27" | "29" | "39" | "49"));
    }
    false
}

/// Move leading style/hyperlink reset sequences from `pending_ansi` onto `owned`
/// when closing a non-empty word token before whitespace or a CJK break.
fn attach_trailing_resets(pending_ansi: &mut String, owned: &mut String) {
    if pending_ansi.is_empty() || owned.is_empty() {
        return;
    }
    let mut split_at = 0;
    while split_at < pending_ansi.len() {
        let len = ansi_code_len(pending_ansi, split_at);
        if len == 0 {
            break;
        }
        let seq = &pending_ansi[split_at..split_at + len];
        if !is_style_reset_seq(seq) {
            break;
        }
        split_at += len;
    }
    if split_at > 0 {
        owned.push_str(&pending_ansi[..split_at]);
        pending_ansi.drain(..split_at);
    }
}

struct WrapToken<'a> {
    text: Cow<'a, str>,
    vis_width: usize,
    is_space: bool,
    has_esc: bool,
}

/// Split text into tokens with attached ANSI codes, precomputing width and space flags in one pass.
/// CJK grapheme clusters are split into single-grapheme tokens.
fn split_tokens_with_ansi(text: &str) -> Vec<WrapToken<'_>> {
    let mut tokens: Vec<WrapToken<'_>> = Vec::new();
    let mut slice_start: Option<usize> = None;
    let mut owned = String::new();
    let mut pending_ansi = String::new();
    let mut current_is_space: Option<bool> = None;
    let mut cur_vis_width = 0usize;
    let mut cur_has_esc = false;
    let mut i = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn flush_token<'a>(
        tokens: &mut Vec<WrapToken<'a>>,
        text: &'a str,
        end: usize,
        slice_start: &mut Option<usize>,
        owned: &mut String,
        current_is_space: &mut Option<bool>,
        cur_vis_width: &mut usize,
        cur_has_esc: &mut bool,
    ) {
        if let Some(start) = slice_start.take() {
            if start < end {
                tokens.push(WrapToken {
                    text: Cow::Borrowed(&text[start..end]),
                    vis_width: *cur_vis_width,
                    is_space: current_is_space.unwrap_or(false),
                    has_esc: *cur_has_esc,
                });
            }
            *current_is_space = None;
            *cur_vis_width = 0;
            *cur_has_esc = false;
        } else if !owned.is_empty() {
            tokens.push(WrapToken {
                text: Cow::Owned(std::mem::take(owned)),
                vis_width: *cur_vis_width,
                is_space: current_is_space.unwrap_or(true),
                has_esc: *cur_has_esc,
            });
            *current_is_space = None;
            *cur_vis_width = 0;
            *cur_has_esc = false;
        }
    }

    let bytes = text.as_bytes();
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let len = ansi_code_len(text, i);
            if len > 0 {
                if let Some(start) = slice_start.take() {
                    owned.push_str(&text[start..i]);
                }
                pending_ansi.push_str(&text[i..i + len]);
                i += len;
                continue;
            }
        }

        let attach_prev_resets = |pending_ansi: &mut String, tokens: &mut [WrapToken]| {
            if let Some(last) = tokens.last_mut() {
                if !last.is_space {
                    let before_len = pending_ansi.len();
                    attach_trailing_resets(pending_ansi, last.text.to_mut());
                    if pending_ansi.len() < before_len {
                        last.has_esc = true;
                    }
                }
            }
        };
        let attach_owned_resets =
            |pending_ansi: &mut String, owned: &mut String, cur_has_esc: &mut bool| {
                let before_len = pending_ansi.len();
                attach_trailing_resets(pending_ansi, owned);
                if pending_ansi.len() < before_len {
                    *cur_has_esc = true;
                }
            };

        let chunk_end = next_ansi_pos(text, i);
        let chunk = &text[i..chunk_end];
        let ascii_len = safe_ascii_prefix_len(chunk);
        if ascii_len > 0 {
            let chunk_bytes = chunk.as_bytes();
            let mut pos = 0usize;
            while pos < ascii_len {
                let is_space = chunk_bytes[pos] == b' ';
                let mut run_end = pos + 1;
                while run_end < ascii_len && (chunk_bytes[run_end] == b' ') == is_space {
                    run_end += 1;
                }
                let run = &chunk[pos..run_end];
                let abs_run_start = i + pos;

                if current_is_space.is_none() && is_space && !pending_ansi.is_empty() {
                    attach_prev_resets(&mut pending_ansi, &mut tokens);
                }

                if let Some(curr_space) = current_is_space {
                    if curr_space != is_space {
                        if !curr_space && !pending_ansi.is_empty() && !owned.is_empty() {
                            attach_owned_resets(&mut pending_ansi, &mut owned, &mut cur_has_esc);
                        }
                        flush_token(
                            &mut tokens,
                            text,
                            abs_run_start,
                            &mut slice_start,
                            &mut owned,
                            &mut current_is_space,
                            &mut cur_vis_width,
                            &mut cur_has_esc,
                        );
                    }
                }

                if !pending_ansi.is_empty() {
                    owned.push_str(&pending_ansi);
                    pending_ansi.clear();
                    cur_has_esc = true;
                    owned.push_str(run);
                } else if slice_start.is_none() && owned.is_empty() {
                    slice_start = Some(abs_run_start);
                    cur_has_esc = false;
                } else if !owned.is_empty() {
                    owned.push_str(run);
                }

                cur_vis_width += run.len();
                current_is_space = Some(is_space);
                pos = run_end;
            }
        }
        for (rel_g_start, g) in chunk[ascii_len..].grapheme_indices(true) {
            let abs_g_start = i + ascii_len + rel_g_start;
            let w = grapheme_width(g);
            let is_space = g == " " || g == "\t";
            let is_cjk_grapheme = !is_space && g.chars().next().is_some_and(is_cjk);

            if is_cjk_grapheme {
                if !pending_ansi.is_empty() {
                    if current_is_space == Some(false) && !owned.is_empty() {
                        attach_owned_resets(&mut pending_ansi, &mut owned, &mut cur_has_esc);
                    } else if current_is_space.is_none() {
                        attach_prev_resets(&mut pending_ansi, &mut tokens);
                    }
                }
                flush_token(
                    &mut tokens,
                    text,
                    abs_g_start,
                    &mut slice_start,
                    &mut owned,
                    &mut current_is_space,
                    &mut cur_vis_width,
                    &mut cur_has_esc,
                );
                if pending_ansi.is_empty() {
                    tokens.push(WrapToken {
                        text: Cow::Borrowed(g),
                        vis_width: w,
                        is_space: false,
                        has_esc: false,
                    });
                } else {
                    let mut tok = std::mem::take(&mut pending_ansi);
                    tok.push_str(g);
                    tokens.push(WrapToken {
                        text: Cow::Owned(tok),
                        vis_width: w,
                        is_space: false,
                        has_esc: true,
                    });
                }
                continue;
            }

            if current_is_space.is_none() && is_space && !pending_ansi.is_empty() {
                attach_prev_resets(&mut pending_ansi, &mut tokens);
            }

            if let Some(curr_space) = current_is_space {
                if curr_space != is_space {
                    if !curr_space && !pending_ansi.is_empty() && !owned.is_empty() {
                        attach_owned_resets(&mut pending_ansi, &mut owned, &mut cur_has_esc);
                    }
                    flush_token(
                        &mut tokens,
                        text,
                        abs_g_start,
                        &mut slice_start,
                        &mut owned,
                        &mut current_is_space,
                        &mut cur_vis_width,
                        &mut cur_has_esc,
                    );
                }
            }

            if !pending_ansi.is_empty() {
                owned.push_str(&pending_ansi);
                pending_ansi.clear();
                cur_has_esc = true;
                owned.push_str(g);
            } else if slice_start.is_none() && owned.is_empty() {
                slice_start = Some(abs_g_start);
                cur_has_esc = false;
            } else if !owned.is_empty() {
                owned.push_str(g);
            }

            cur_vis_width += w;
            current_is_space = Some(is_space);
        }
        i = chunk_end;
    }

    if !pending_ansi.is_empty() {
        if !owned.is_empty() {
            owned.push_str(&pending_ansi);
            cur_has_esc = true;
        } else if let Some(last) = tokens.last_mut() {
            last.text.to_mut().push_str(&pending_ansi);
            last.has_esc = true;
        } else {
            owned.push_str(&pending_ansi);
            cur_has_esc = true;
            current_is_space = Some(true);
        }
    }

    flush_token(
        &mut tokens,
        text,
        text.len(),
        &mut slice_start,
        &mut owned,
        &mut current_is_space,
        &mut cur_vis_width,
        &mut cur_has_esc,
    );
    tokens
}

fn break_long_word(word: &str, width: usize, tracker: &mut AnsiCodeTracker) -> (Vec<String>, usize) {
    if width == 0 {
        return (vec![word.to_string()], visible_width(word));
    }
    let mut lines = Vec::new();
    let mut current_line = tracker.get_active_codes();
    let mut current_w = 0;
    let bytes = word.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let code_len = ansi_code_len(word, i);
            if code_len > 0 {
                let code = &word[i..i + code_len];
                tracker.process(code);
                current_line.push_str(code);
                i += code_len;
                continue;
            }
        }

        let chunk_end = next_ansi_pos(word, i);
        let chunk = &word[i..chunk_end];
        let ascii_len = safe_ascii_prefix_len(chunk);
        if ascii_len > 0 {
            let mut offset = 0;
            while offset < ascii_len {
                let remaining = width.saturating_sub(current_w);
                if remaining == 0 {
                    tracker.write_line_end_reset(&mut current_line);
                    lines.push(current_line);
                    current_line = tracker.get_active_codes();
                    current_w = 0;
                    continue;
                }
                let take = (ascii_len - offset).min(remaining);
                current_line.push_str(&chunk[offset..offset + take]);
                current_w += take;
                offset += take;
            }
            i += ascii_len;
            continue;
        }

        for g in chunk.graphemes(true) {
            let w = grapheme_width(g);
            if current_w + w > width && current_w > 0 {
                tracker.write_line_end_reset(&mut current_line);
                lines.push(current_line);
                current_line = tracker.get_active_codes();
                current_w = 0;
            }

            current_line.push_str(g);
            current_w += w;
        }
        i = chunk_end;
    }

    if !current_line.is_empty() {
        lines.push(current_line);
    }

    (lines, current_w)
}

fn has_non_ansi_content(s: &str) -> bool {
    let b = s.as_bytes();
    if !b.contains(&0x1b) {
        return !s.is_empty();
    }
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b {
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
                continue;
            }
        }
        return true;
    }
    false
}

pub(crate) fn process_ansi_in_str(s: &str, tracker: &mut AnsiCodeTracker) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while let Some(rel_esc) = bytes[i..].iter().position(|&b| b == 0x1b) {
        let pos = i + rel_esc;
        let len = ansi_code_len(s, pos);
        if len > 0 {
            tracker.process(&s[pos..pos + len]);
            i = pos + len;
        } else {
            i = pos + 1;
        }
    }
}

fn extract_apc_sequences(s: &str) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while let Some(rel_esc) = bytes[i..].iter().position(|&b| b == 0x1b) {
        let pos = i + rel_esc;
        let len = ansi_code_len(s, pos);
        if len > 0 {
            if bytes.get(pos + 1) == Some(&b'_') {
                out.push_str(&s[pos..pos + len]);
            }
            i = pos + len;
        } else {
            i = pos + 1;
        }
    }
    out
}

fn trim_end_space_tab(s: &str) -> &str {
    s.trim_end_matches([' ', '\t'])
}

fn flush_wrapped_line(
    current_line: &str,
    tracker: &AnsiCodeTracker,
    out_lines: &mut Vec<String>,
) {
    let trimmed = trim_end_space_tab(current_line);
    if has_non_ansi_content(trimmed)
        || (trimmed.as_bytes().contains(&0x1b) && !extract_apc_sequences(trimmed).is_empty())
    {
        let mut out = trimmed.to_string();
        tracker.write_line_end_reset(&mut out);
        out_lines.push(out);
    }
}

fn wrap_single_line_into(
    line: &str,
    width: usize,
    tracker: &mut AnsiCodeTracker,
    out_lines: &mut Vec<String>,
) {
    if line.is_empty() {
        out_lines.push(String::new());
        return;
    }

    let has_esc = line.as_bytes().contains(&0x1b);
    let vis_len = visible_width(line);
    if vis_len <= width {
        if !has_esc && !tracker.has_active_codes() {
            out_lines.push(line.to_string());
            return;
        }
        let mut s = String::with_capacity(line.len() + 16);
        tracker.write_active_codes(&mut s);
        s.push_str(line);
        if has_esc {
            process_ansi_in_str(line, tracker);
        }
        tracker.write_line_end_reset(&mut s);
        out_lines.push(s);
        return;
    }

    let start_idx = out_lines.len();
    let tokens = split_tokens_with_ansi(line);
    let mut current_line = tracker.get_active_codes();
    let mut current_len = 0;

    for token in tokens {
        let token_ref = token.text.as_ref();
        let token_vis_len = token.vis_width;
        let is_space = token.is_space;
        let token_has_esc = token.has_esc;

        if token_vis_len > width {
            if current_len > 0 {
                flush_wrapped_line(&current_line, tracker, out_lines);
                current_line = tracker.get_active_codes();
                current_len = 0;
            }

            if is_space {
                if token_has_esc {
                    process_ansi_in_str(token_ref, tracker);
                }
                current_line = tracker.get_active_codes();
                if token_has_esc {
                    current_line.push_str(&extract_apc_sequences(token_ref));
                }
                current_len = 0;
                continue;
            }

            let (broken, last_w) = break_long_word(token_ref, width, tracker);
            let broken_len = broken.len();
            for (idx, b_line) in broken.into_iter().enumerate() {
                if idx + 1 < broken_len {
                    out_lines.push(b_line);
                } else {
                    current_len = last_w;
                    current_line = b_line;
                }
            }
            continue;
        }

        if current_len + token_vis_len > width && current_len > 0 {
            flush_wrapped_line(&current_line, tracker, out_lines);

            if is_space {
                if token_has_esc {
                    process_ansi_in_str(token_ref, tracker);
                }
                current_line = tracker.get_active_codes();
                if token_has_esc {
                    let apc = extract_apc_sequences(token_ref);
                    current_line.push_str(&apc);
                }
                current_len = 0;
            } else {
                current_line = tracker.get_active_codes();
                current_line.push_str(token_ref);
                current_len = token_vis_len;
                if token_has_esc {
                    process_ansi_in_str(token_ref, tracker);
                }
            }
        } else {
            current_line.push_str(token_ref);
            current_len += token_vis_len;
            if token_has_esc {
                process_ansi_in_str(token_ref, tracker);
            }
        }
    }

    flush_wrapped_line(&current_line, tracker, out_lines);

    if out_lines.len() == start_idx {
        out_lines.push(String::new());
    } else {
        for l in &mut out_lines[start_idx..] {
            let trimmed_len = trim_end_space_tab(l).len();
            l.truncate(trimmed_len);
        }
    }
}

struct LineSplitIter<'a> {
    rest: Option<&'a str>,
}

impl<'a> Iterator for LineSplitIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let s = self.rest?;
        let bytes = s.as_bytes();
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                self.rest = Some(&s[idx + 1..]);
                return Some(&s[..idx]);
            }
            if b == b'\r' {
                let next_start = if bytes.get(idx + 1) == Some(&b'\n') {
                    idx + 2
                } else {
                    idx + 1
                };
                self.rest = Some(&s[next_start..]);
                return Some(&s[..idx]);
            }
        }
        self.rest = None;
        Some(s)
    }
}

/// Wrap lines at word boundaries (breaking long words if wider than `width`),
/// tracking active SGR and OSC 8 across wrapped lines.
pub fn wrap_text_with_ansi(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    if width == 0 {
        return vec![text.to_string()];
    }

    if !text.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r') {
        if visible_width(text) <= width {
            let mut out = text.to_string();
            if text.as_bytes().contains(&0x1b) {
                let mut tracker = AnsiCodeTracker::default();
                process_ansi_in_str(text, &mut tracker);
                tracker.write_line_end_reset(&mut out);
            }
            return vec![out];
        }
        let mut result = Vec::new();
        wrap_single_line_into(text, width, &mut AnsiCodeTracker::default(), &mut result);
        return result;
    }

    let mut result = Vec::new();
    let mut tracker = AnsiCodeTracker::default();

    for line in (LineSplitIter { rest: Some(text) }) {
        wrap_single_line_into(line, width, &mut tracker, &mut result);
    }

    if result.is_empty() {
        vec![String::new()]
    } else {
        result
    }
}

/// Extract visible column slice `[start_col, end_col)` while preserving SGR styles,
/// returning `(sliced_string, emitted_visible_width)`.
pub(crate) fn slice_by_column_with_width(
    line: &str,
    start_col: usize,
    end_col: usize,
) -> (String, usize) {
    if end_col <= start_col {
        return (String::new(), 0);
    }

    let mut result = String::new();
    let mut current_col = 0usize;
    let mut emitted_any = false;
    let mut emitted_width = 0usize;
    let mut pending_apc = String::new();
    let mut pending_ansi = String::new();
    let mut tracker = AnsiCodeTracker::default();
    let mut tracker_dirty = false;
    let mut emitted_tracker = AnsiCodeTracker::default();
    let mut i = 0usize;

    let bytes = line.as_bytes();
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let code_len = ansi_code_len(line, i);
            if code_len > 0 {
                let code = &line[i..i + code_len];
                tracker.process(code);
                tracker_dirty = true;
                if current_col >= start_col && current_col < end_col {
                    if code.starts_with("\x1b_") {
                        pending_apc.push_str(code);
                    } else if emitted_any {
                        pending_ansi.push_str(code);
                    }
                }
                i += code_len;
                continue;
            }
        }

        let flush_pending = |result: &mut String,
                                 emitted_any: &mut bool,
                                 pending_ansi: &mut String,
                                 pending_apc: &mut String,
                                 tracker_dirty: &mut bool,
                                 emitted_tracker: &mut AnsiCodeTracker| {
            if !*emitted_any {
                tracker.write_active_codes(result);
                *emitted_any = true;
            } else if !pending_ansi.is_empty() {
                result.push_str(pending_ansi);
                pending_ansi.clear();
            }
            if !pending_apc.is_empty() {
                result.push_str(pending_apc);
                pending_apc.clear();
            }
            if *tracker_dirty {
                *emitted_tracker = tracker.clone();
                *tracker_dirty = false;
            }
        };

        let chunk_end = next_ansi_pos(line, i);
        let chunk = &line[i..chunk_end];
        let ascii_len = safe_ascii_prefix_len(chunk);
        if ascii_len > 0 {
            let run_end_col = current_col + ascii_len;
            let vis_start = start_col.max(current_col).min(run_end_col);
            let vis_end = end_col.max(current_col).min(run_end_col);
            if vis_end > vis_start {
                flush_pending(
                    &mut result,
                    &mut emitted_any,
                    &mut pending_ansi,
                    &mut pending_apc,
                    &mut tracker_dirty,
                    &mut emitted_tracker,
                );
                let skip = vis_start - current_col;
                let take_end = vis_end - current_col;
                result.push_str(&chunk[skip..take_end]);
                emitted_width += take_end - skip;
            }
            current_col = run_end_col;
            i += ascii_len;
            if current_col >= end_col {
                break;
            }
            continue;
        }

        for g in chunk.graphemes(true) {
            let w = grapheme_width(g);
            if w > 0 && current_col < start_col && current_col + w > start_col {
                let overlap = (current_col + w).min(end_col) - start_col;
                if overlap > 0 {
                    flush_pending(
                        &mut result,
                        &mut emitted_any,
                        &mut pending_ansi,
                        &mut pending_apc,
                        &mut tracker_dirty,
                        &mut emitted_tracker,
                    );
                    result.extend(std::iter::repeat_n(' ', overlap));
                    emitted_width += overlap;
                }
            } else {
                let in_range = if w == 0 {
                    current_col >= start_col && current_col < end_col
                } else {
                    current_col >= start_col && current_col + w <= end_col
                };
                if in_range {
                    flush_pending(
                        &mut result,
                        &mut emitted_any,
                        &mut pending_ansi,
                        &mut pending_apc,
                        &mut tracker_dirty,
                        &mut emitted_tracker,
                    );
                    result.push_str(g);
                    emitted_width += w;
                }
            }

            current_col += w;
            i += g.len();

            if current_col >= end_col {
                break;
            }
        }
        if current_col >= end_col {
            break;
        }
    }

    if !pending_apc.is_empty() {
        result.push_str(&pending_apc);
    }

    if emitted_any && emitted_tracker.has_active_codes() {
        close_active_hyperlink(&mut result, &emitted_tracker.active_hyperlink);
        result.push_str("\x1b[0m");
    }

    (result, emitted_width)
}

/// Extract visible column slice `[start_col, end_col)` while preserving SGR styles.
pub fn slice_by_column(line: &str, start_col: usize, end_col: usize) -> String {
    slice_by_column_with_width(line, start_col, end_col).0
}

/// Removes the last extended grapheme cluster from `s`, returning `true` if `s` was non-empty.
pub fn pop_last_grapheme(s: &mut String) -> bool {
    let Some((idx, _)) = s.grapheme_indices(true).next_back() else {
        return false;
    };
    s.truncate(idx);
    true
}

/// Returns ascending byte offsets for each grapheme boundary in `s`, including `0` and `s.len()`.
pub fn grapheme_bounds(s: &str) -> Vec<usize> {
    s.grapheme_indices(true)
        .map(|(idx, _)| idx)
        .chain(std::iter::once(s.len()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_visible_width(s: &str) -> usize {
        let clean = strip_ansi(s);
        let mut width = 0;
        for g in clean.graphemes(true) {
            if g == "\t" {
                width += 3;
            } else if g.chars().all(|c| c.is_control()) {
                // zero width
            } else {
                width += g.width();
            }
        }
        width
    }

    #[test]
    fn visible_width_matches_grapheme_reference() {
        let samples = [
            "",
            "plain ascii status text",
            "\x1b[38;2;120;200;255m\x1b[1m┌───┬───┐\x1b[0m",
            "\x1b[36m日本語テスト\x1b[0m and tabs\t\tcol",
            "combining: e\u{0301} + a\u{0308}",
            "vs16: \u{2764}\u{FE0F} indicator",
            "zwj: \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\x1b]8;;https://docs.rs\x07Link\x1b]8;;\x07\n",
        ];
        for sample in samples {
            assert_eq!(
                visible_width(sample),
                reference_visible_width(sample),
                "mismatch for {sample:?}"
            );
        }
    }

    #[test]
    fn ss3_requires_ascii_final_byte_and_does_not_panic_on_multibyte() {
        let s = "\x1bO\u{00E9}";
        assert_eq!(ansi_code_len(s, 0), 0);
        assert_eq!(strip_ansi(s), s);
        assert_eq!(visible_width(s), 2);
        assert_eq!(truncate_to_width(s, 2, "", false), s);
        assert_eq!(slice_by_column(s, 0, 2), s);
        assert_eq!(sanitize_terminal_text(s, false), "\u{00E9}");
        assert_eq!(ansi_code_len("\x1bOPrest", 0), 3);
    }

    #[test]
    fn sanitize_terminal_text_strips_escapes_controls_and_bidi() {
        let payload = concat!(
            "\x1b[31mred\x1b[0m ",
            "\x1b]0;title\x07",
            "\x1b_mehh:c\x07",
            "\x1bP1$q\x1b\\",
            "\x1b^pm\x1b\\",
            "\x1bOP",
            "\x1bc",
            "ok\x1b",
            "\x00\x07\x08\r\n\t",
            "\u{0080}\u{009B}\u{009F}",
            "\u{202A}a\u{202E}b\u{2066}c\u{2069}",
            "\x7f"
        );
        assert_eq!(sanitize_terminal_text(payload, true), "red ok\n\tabc");
        assert_eq!(sanitize_terminal_text(payload, false), "red ok\tabc");

        assert!(matches!(
            sanitize_terminal_text_cow("日本語 café", false),
            Cow::Borrowed("日本語 café")
        ));
        for dirty in ["a\u{009B}b", "a\u{202E}b", "a\rb", "a\x7fb"] {
            assert!(
                matches!(sanitize_terminal_text_cow(dirty, false), Cow::Owned(_)),
                "{dirty:?} must allocate Cow::Owned"
            );
        }
    }

    #[test]
    fn wrap_text_with_ansi_preserves_styles_and_resets_hyperlinks_across_multiline_fast_path() {
        let styled = "\x1b[31m\x1b[4mline1\nline2\nline3\x1b[0m";
        let lines = wrap_text_with_ansi(styled, 20);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "\x1b[31m\x1b[4mline1\x1b[24m");
        assert_eq!(lines[1], "\x1b[4;31mline2\x1b[24m");
        assert_eq!(lines[2], "\x1b[4;31mline3\x1b[0m");

        let linked = "\x1b]8;;https://example.com\x07first\nsecond\x1b]8;;\x07";
        let link_lines = wrap_text_with_ansi(linked, 20);
        assert_eq!(link_lines.len(), 2);
        assert_eq!(
            link_lines[0],
            "\x1b]8;;https://example.com\x07first\x1b]8;;\x07"
        );
        assert_eq!(
            link_lines[1],
            "\x1b]8;;https://example.com\x07second\x1b]8;;\x07"
        );
    }

    #[test]
    fn grapheme_truncation_wrapping_and_slicing_preserve_clusters_and_end_col() {
        // Combining mark after ASCII must not be detached
        let comb = "e\u{0301}bc";
        assert_eq!(truncate_to_width(comb, 2, "\u{2026}", false), "e\u{0301}\u{2026}");
        assert_eq!(slice_by_column(comb, 0, 2), "e\u{0301}b");

        // VS16 emoji (width 2) must not be split or overflow
        let vs16 = "a\u{2764}\u{FE0F}z";
        assert_eq!(truncate_to_width(vs16, 2, "", false), "a");
        assert_eq!(truncate_to_width(vs16, 3, "", false), "a\u{2764}\u{FE0F}");
        assert_eq!(slice_by_column(vs16, 0, 2), "a");
        assert_eq!(slice_by_column(vs16, 0, 3), "a\u{2764}\u{FE0F}");

        // ZWJ family emoji (width 2) stays intact across truncation, slicing, and break_long_word
        let zwj = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let two_zwj = format!("{zwj}{zwj}");
        assert_eq!(truncate_to_width(&two_zwj, 3, "\u{2026}", false), format!("{zwj}\u{2026}"));
        assert_eq!(slice_by_column(&format!("x{zwj}y"), 0, 2), "x");
        assert_eq!(slice_by_column(&format!("x{zwj}y"), 1, 3), zwj);
        let wrapped = wrap_text_with_ansi(&two_zwj, 2);
        assert_eq!(wrapped, vec![zwj.to_string(), zwj.to_string()]);
    }

    #[test]
    fn osc8_tracker_handles_short_and_unterminated_multibyte_sequences_without_panic() {
        let mut tracker = AnsiCodeTracker::default();
        for bad in ["\x1b]8;", "\x1b]8;a", "\x1b]8;;\u{00E9}", "\x1b]8;id=1;https://a\u{1F980}"] {
            tracker.process(bad);
            assert!(tracker.active_hyperlink.is_none());
        }
        tracker.process("\x1b]8;id=1;https://example.com\x07");
        assert_eq!(
            tracker.active_hyperlink,
            Some((
                "id=1".to_string(),
                "https://example.com".to_string(),
                "\x07".to_string()
            ))
        );
        tracker.process("\x1b]8;;\x1b\\");
        assert!(tracker.active_hyperlink.is_none());
    }

    #[test]
    fn wrap_single_line_fixes_apc_styles_trailing_blank_final_reset_and_wide_spaces() {
        // 1. Preserve APC sequence (CURSOR_MARKER) from dropped whitespace token
        let apc_line = "hello \x1b_mehh:c\x07 world";
        let wrapped_apc = wrap_text_with_ansi(apc_line, 5);
        assert_eq!(wrapped_apc.len(), 2, "{wrapped_apc:?}");
        assert_eq!(wrapped_apc[0], "hello");
        assert!(
            wrapped_apc[1].contains("\x1b_mehh:c\x07"),
            "APC cursor marker lost on wrap: {wrapped_apc:?}"
        );
        assert_eq!(strip_ansi(&wrapped_apc[1]), "world");

        // 2. Call process_ansi_in_str at the right time so dropped space resets/updates styles
        let reset_in_space = "\x1b[31mhello \x1b[0m world";
        let wrapped_reset = wrap_text_with_ansi(reset_in_space, 5);
        assert_eq!(wrapped_reset.len(), 2, "{wrapped_reset:?}");
        assert!(!wrapped_reset[1].contains("\x1b[31m"), "{wrapped_reset:?}");
        let reset_before_space = wrap_text_with_ansi("\x1b[31mhello\x1b[0m world", 5);
        assert_eq!(reset_before_space.len(), 2, "{reset_before_space:?}");
        assert!(
            reset_before_space[0].ends_with("\x1b[0m"),
            "trailing reset before wrapped space must not be dropped: {reset_before_space:?}"
        );
        assert!(!reset_before_space[1].contains("\x1b[31m"), "{reset_before_space:?}");

        // 6. Malformed CSI with newline/text stays bounded; colon SGR sub-params do not reset fg color.
        assert_eq!(ansi_code_len("\x1b[123\nhello", 0), 0);
        let mut sub_tracker = AnsiCodeTracker::default();
        sub_tracker.process("\x1b[31;4:3m");
        assert_eq!(sub_tracker.fg_color, Some(SgrColor::Basic(31)));
        assert!(sub_tracker.underline);

        // 3. Do not emit phantom trailing style-only blank lines
        let trailing_style = "\x1b[31mhello world   ";
        let wrapped_trailing = wrap_text_with_ansi(trailing_style, 11);
        assert_eq!(
            wrapped_trailing,
            vec!["\x1b[31mhello world".to_string()],
            "phantom trailing style-only blank line emitted: {wrapped_trailing:?}"
        );

        // 4. Append tracker.get_line_end_reset() to the final wrapped line
        let linked = "\x1b]8;;https://example.com\x07hello world\nsecond\x1b]8;;\x07";
        let wrapped_link = wrap_text_with_ansi(linked, 8);
        assert_eq!(wrapped_link.len(), 3, "{wrapped_link:?}");
        assert!(
            wrapped_link[1].ends_with("\x1b]8;;\x07"),
            "final wrapped line missing line-end reset: {wrapped_link:?}"
        );

        // 5. Break whitespace tokens wider than width
        let wide_space = "      \x1b_mehh:c\x07";
        let wrapped_space = wrap_text_with_ansi(wide_space, 4);
        assert!(
            wrapped_space.iter().all(|l| visible_width(l) <= 4),
            "wide whitespace token overflowed width: {wrapped_space:?}"
        );
        assert!(
            wrapped_space.iter().any(|l| l.contains("\x1b_mehh:c\x07")),
            "APC lost in wide whitespace token: {wrapped_space:?}"
        );
    }

    #[test]
    fn truncate_to_width_does_not_process_unemitted_ansi_codes() {
        // Closing OSC 8 and SGR are buffered before wide char that causes break;
        // tracker must NOT process them since they were not emitted.
        let s = "\x1b[31m\x1b]8;;https://example.com\x07\u{4E16}\x1b]8;;\x07\x1b[0m\u{754C}";
        let out = truncate_to_width(s, 3, "\u{2026}", false);
        assert!(
            out.contains("\x1b]8;;\x07"),
            "unclosed OSC 8 hyperlink: {out:?}"
        );
        assert!(out.ends_with("\x1b[0m"), "unclosed SGR: {out:?}");

        // Opening SGR buffered before wide char that causes break must not emit spurious reset
        let s2 = "\u{4E16}\x1b[31m\u{754C}";
        let out2 = truncate_to_width(s2, 3, "\u{2026}", false);
        assert_eq!(out2, "\u{4E16}\u{2026}");
    }

    #[test]
    fn slice_by_column_with_width_preserves_osc8_and_sgr_across_runs() {
        let line = "\x1b[31mab\x1b]8;;https://example.com\x07cd\u{4E16}\x1b]8;;\x07\x1b[0m";
        let (out, width) = slice_by_column_with_width(line, 1, 6);
        assert_eq!(
            out,
            "\x1b[31mb\x1b]8;;https://example.com\x07cd\u{4E16}\x1b]8;;\x07\x1b[0m"
        );
        assert_eq!(width, 5);
        assert_eq!(slice_by_column(line, 1, 6), out);

        // Plain ASCII runs take the tracker-dirty shortcut unchanged.
        let (plain, plain_width) = slice_by_column_with_width("plain text", 2, 6);
        assert_eq!(plain, "ain ");
        assert_eq!(plain_width, 4);
    }

    #[test]
    fn ansi_single_line_wrap_wide_space_ellipsis_and_slice_fixes() {
        // 1. Single-line fast path must still close underline/strikethrough/OSC8
        let ul = wrap_text_with_ansi("\x1b[4mhi", 20);
        assert_eq!(ul, vec!["\x1b[4mhi\x1b[24m"]);

        // 2. Wide whitespace tokens must not emit extra blank lines
        let ws = wrap_text_with_ansi("hello          world", 6);
        assert_eq!(ws, vec!["hello".to_string(), "world".to_string()]);

        // 3. ANSI-styled ellipsis when ell_width >= max_width stays width-bounded & resets
        let ell = truncate_to_width("hello", 2, "\x1b[31m...\x1b[0m", false);
        assert!(visible_width(&ell) <= 2, "{ell:?}");
        assert!(ell.ends_with("\x1b[0m"), "{ell:?}");
        assert!(!ell.contains("..."), "{ell:?}");

        // 4. slice_by_column past visible end must not emit empty ANSI pairs, and wide char straddling start_col pads 1 col
        assert_eq!(slice_by_column("ab\x1b[31m", 2, 5), "");
        let straddle = slice_by_column("\u{4E16}xy", 1, 3);
        assert_eq!(straddle, " x");
    }

    #[test]
    fn ecma48_unclosed_osc_and_csi_order_and_alm_sanitization() {
        // Unclosed repeated ESC ] must abort in O(N) on next ESC (not O(N^2))
        let unclosed = "\x1b]".repeat(20_000);
        assert_eq!(ansi_code_len(&unclosed, 0), 0);
        assert_eq!(sanitize_terminal_text(&unclosed, false), "]".repeat(20_000));

        // ESC or CAN/SUB aborts OSC/APC/DCS/PM/SOS
        assert_eq!(ansi_code_len("\x1b]0;title\x1b[31mhi", 0), 0);
        assert_eq!(ansi_code_len("\x1b]0;title\x18rest\x07", 0), 0);
        assert_eq!(ansi_code_len("\x1b]0;title\x1arest\x07", 0), 0);

        // CSI parameter bytes (0x30..=0x3F) must precede intermediate bytes (0x20..=0x2F)
        assert_eq!(ansi_code_len("\x1b[ 1m", 0), 0);
        assert_eq!(ansi_code_len("\x1b[1 m", 0), 5);

        // Arabic Letter Mark U+061C must be stripped
        assert_eq!(sanitize_terminal_text("a\u{061C}b", false), "ab");
        assert!(matches!(
            sanitize_terminal_text_cow("a\u{061C}b", false),
            Cow::Owned(_)
        ));
    }

    #[test]
    fn sgr_tracker_truncate_slice_and_wrap_regressions() {
        // Malformed 38;5;m ignored; SGR 21 sets underline (not clears bold)
        let mut tracker = AnsiCodeTracker::default();
        tracker.process("\x1b[1;21;38;5;m");
        assert!(tracker.bold);
        assert!(tracker.underline);
        assert_eq!(tracker.fg_color, None);

        // truncate_to_width resets SGR/OSC8 before padding
        let padded = truncate_to_width("\x1b[41mhi", 5, "...", true);
        assert_eq!(padded, "\x1b[41mhi\x1b[0m   ");

        // truncate_to_width resets styled ellipsis even if base had no ANSI
        let ell_styled = truncate_to_width("hello world", 8, "\x1b[90m...", false);
        assert!(ell_styled.ends_with("\x1b[0m"), "{ell_styled:?}");

        // slice_by_column closes SGR on zero-width grapheme and avoids stale prefix history
        let zwsp_slice = slice_by_column("\x1b[31m\u{200B}", 0, 1);
        assert_eq!(zwsp_slice, "\x1b[31m\u{200B}\x1b[0m");
        let clean_slice = slice_by_column("\x1b[31mhello\x1b[0m world", 6, 11);
        assert_eq!(clean_slice, "world");

        // Leading spaces before word exceeding width must not emit phantom blank line
        assert_eq!(wrap_text_with_ansi("   hello", 5), vec!["hello".to_string()]);

        // CJK character with combining mark stays intact as one grapheme cluster
        let cjk_comb = "a\u{304B}\u{3099}b";
        let wrapped_cjk = wrap_text_with_ansi(cjk_comb, 2);
        assert_eq!(
            wrapped_cjk,
            vec!["a".to_string(), "\u{304B}\u{3099}".to_string(), "b".to_string()]
        );

        // Truncated 38;5 / 38;2 sequences must not corrupt active bold/color/blink/dim
        let mut t2 = AnsiCodeTracker::default();
        t2.process("\x1b[1;31;38;5m");
        assert!(t2.bold && !t2.blink && t2.fg_color == Some(SgrColor::Basic(31)));
        t2.process("\x1b[38;2;0;10m");
        assert!(t2.bold && !t2.dim && t2.fg_color == Some(SgrColor::Basic(31)));

        // CJK trailing reset attaches to CJK token before space
        assert_eq!(
            wrap_text_with_ansi("\x1b[31m\u{4E16}\x1b[0m world", 5),
            vec!["\x1b[31m\u{4E16}\x1b[0m".to_string(), "world".to_string()]
        );
    }

    #[test]
    fn non_sgr_csi_sgr58_and_slice_trailing_ansi_regressions() {
        // Non-SGR CSI private/intermediate sequences ending in 'm' must not mutate SGR flags
        let mut t = AnsiCodeTracker::default();
        t.process("\x1b[31m");
        t.process("\x1b[>4;2m");
        t.process("\x1b[>0;1m");
        t.process("\x1b[1;31 m");
        assert!(!t.bold);
        assert!(!t.dim);
        assert_eq!(t.fg_color, Some(SgrColor::Basic(31)));

        // SGR 58;5;c and 58;2;r;g;b must consume color params without leaking blink/dim/reset
        t.process("\x1b[58;5;0m");
        assert!(!t.blink);
        assert_eq!(t.fg_color, Some(SgrColor::Basic(31)));
        t.process("\x1b[58;2;0;1;2m");
        assert!(!t.dim && !t.bold && !t.italic);
        assert_eq!(t.fg_color, Some(SgrColor::Basic(31)));

        // slice_by_column must not emit trailing ANSI codes before a dropped wide char,
        // while preserving trailing APC cursor markers within [start_col, end_col)
        assert_eq!(slice_by_column("a\x1b[31m\u{4E16}", 0, 2), "a");
        assert_eq!(slice_by_column("a\x1b_mehh:c\x07", 0, 5), "a\x1b_mehh:c\x07");

        // split_tokens_with_ansi ASCII fast-path parity with non-empty pending_ansi without reset
        let wrapped = wrap_text_with_ansi("\x1b[31mhello world\x1b[0m", 6);
        assert_eq!(
            wrapped,
            vec!["\x1b[31mhello".to_string(), "\x1b[31mworld\x1b[0m".to_string()]
        );
        let toks = split_tokens_with_ansi("foo\x1b[31m bar");
        assert!(!toks[0].has_esc);
        assert!(toks[1].has_esc);
    }

    #[test]
    fn wrap_and_pad_reset_background_and_inverse_at_line_end() {
        let code_line = "\x1b[48;2;30;32;40m\x1b[36mThe token '&&' is not a valid statement separator.\x1b[0m";
        let wrapped = wrap_text_with_ansi(code_line, 32);
        assert!(wrapped.len() >= 2, "expected wrap: {wrapped:?}");
        assert!(
            wrapped[0].ends_with("\x1b[49m"),
            "wrapped line must reset background at EOL before padding: {:?}",
            wrapped[0]
        );
        assert!(
            wrapped[1].contains("48;2;30;32;40"),
            "continuation line must re-apply background color: {:?}",
            wrapped[1]
        );
        assert!(
            wrapped[1].ends_with("\x1b[0m"),
            "continuation line must preserve trailing reset: {:?}",
            wrapped[1]
        );

        let inv_wrapped = wrap_text_with_ansi("\x1b[7mhello world\x1b[0m", 6);
        assert_eq!(inv_wrapped.len(), 2, "{inv_wrapped:?}");
        assert!(
            inv_wrapped[0].ends_with("\x1b[27m"),
            "wrapped line must reset inverse at EOL: {:?}",
            inv_wrapped[0]
        );
        assert!(
            inv_wrapped[1].starts_with("\x1b[7m"),
            "continuation line must re-apply inverse: {:?}",
            inv_wrapped[1]
        );

        assert_eq!(
            truncate_to_width("\x1b[41mhi", 2, "...", true),
            "\x1b[41mhi\x1b[0m"
        );
    }

    #[test]
    fn truncate_to_width_with_width_matches_visible_width_for_ascii_cjk_and_ansi() {
        let cases = [
            ("", 0, "...", false),
            ("", 5, "...", true),
            ("hello world", 0, "...", false),
            ("hello world", 8, "...", false),
            ("hello world", 8, "...", true),
            ("hi", 5, "...", true),
            ("hi", 5, "...", false),
            ("\u{65e5}\u{672c}\u{8a9e}\u{30c6}\u{30b9}\u{30c8}", 5, "\u{2026}", false),
            ("\u{65e5}\u{672c}\u{8a9e}\u{30c6}\u{30b9}\u{30c8}", 5, "\u{2026}", true),
            ("\x1b[31mhello world\x1b[0m", 8, "...", false),
            ("\x1b[41mhi", 5, "...", true),
            ("\x1b]8;;https://example.com\x07LinkText\x1b]8;;\x07", 5, "\u{2026}", false),
            ("hello", 2, "\x1b[31m...\x1b[0m", false),
            ("hello", 3, "\x1b[31m...\x1b[0m", true),
            ("a\u{1F600}b", 3, "\u{2026}", false),
            ("a\u{1F600}b", 4, "\u{2026}", true),
        ];
        for (s, max_w, ell, pad) in cases {
            let (out, w) = truncate_to_width_with_width(s, max_w, ell, pad);
            assert_eq!(
                w,
                visible_width(&out),
                "width mismatch for ({s:?}, {max_w}, {ell:?}, {pad}) -> {out:?}"
            );
            assert_eq!(out, truncate_to_width(s, max_w, ell, pad));
            assert_eq!(
                truncate_to_width_known(s, visible_width(s), max_w, ell, pad),
                out
            );
        }
    }

    #[test]
    fn visible_width_fallback_handles_styled_emoji_zwj_and_combining_without_strip_drift() {
        let mid_cluster_cases = [
            ("\u{2764}\x1b[31m\u{FE0F}\x1b[0m", 2),
            ("\u{1F468}\x1b[31m\u{200D}\u{1F4BB}\x1b[0m", 2),
            ("\u{1F44D}\x1b[31m\u{1F3FD}\x1b[0m", 2),
            ("e\x1b[31m\u{0301}\x1b[0m", 1),
        ];
        for (s, expected_w) in mid_cluster_cases {
            assert_eq!(visible_width(s), expected_w, "mid-cluster width for {s:?}");
            assert_eq!(
                visible_width(s),
                visible_width(&strip_ansi(s)),
                "drift vs strip_ansi for {s:?}"
            );
        }

        let styled_cases = [
            "\x1b[31m\x1b]8;;https://example.com\x07\u{1F600}\x1b]8;;\x07\x1b[0m",
            "\x1b[32m\x1b]8;;https://example.com\x07\u{1F468}\u{200D}\u{1F4BB}\x1b]8;;\x07\x1b[0m",
            "\x1b[33me\u{0301}\x1b[0m",
            "\x1b[31m\x1b]8;;https://example.com\x07\u{1F600} \u{1F468}\u{200D}\u{1F4BB} e\u{0301}\x1b]8;;\x07\x1b[0m",
            "\x1b[31mhi\x1b[0m \x1b[32m\u{1F600}\x1b[0m",
            "\u{1F600}\x1b[0m ok",
        ];
        for s in styled_cases {
            assert_eq!(
                visible_width(s),
                visible_width(&strip_ansi(s)),
                "drift vs strip_ansi for {s:?}"
            );
        }
    }

    #[test]
    fn wrap_preserves_nbsp_and_truncate_no_sgr_when_ellipsis_fills_width() {
        let wrapped = wrap_text_with_ansi("a\u{00a0}b\u{00a0}\u{00a0}c\u{00a0}d", 4);
        assert!(
            wrapped.iter().any(|l| l.contains('\u{00a0}')),
            "NBSP should not be stripped by wrap trim_end: {wrapped:?}"
        );
        let trunc = truncate_to_width("\x1b[31mhello", 2, "...", false);
        assert_eq!(trunc, "..");
    }

    #[test]
    fn grapheme_bounds_matches_unicode_clusters() {
        assert_eq!(grapheme_bounds(""), vec![0]);
        assert_eq!(grapheme_bounds("abc"), vec![0, 1, 2, 3]);
        // NFD 'e' + combining acute accent stays a single grapheme cluster.
        let nfd = "ae\u{0301}z";
        assert_eq!(grapheme_bounds(nfd), vec![0, 1, 4, 5]);
    }
}

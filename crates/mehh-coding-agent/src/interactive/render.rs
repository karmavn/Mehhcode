use super::*;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemSeverity {
    Info,
    Success,
    Warning,
    Error,
}

fn classify_system_severity(text: &str) -> SystemSeverity {
    let trimmed = text.trim_start();
    if trimmed.starts_with("Provider error:")
        || trimmed.starts_with("Agent turn failed:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("Failed ")
        || trimmed.starts_with("Login failed:")
        || trimmed.starts_with("Unknown model:")
        || trimmed.starts_with("Unknown provider")
        || trimmed.starts_with("MCP startup failed")
        || trimmed.starts_with("Overflow auto-compaction failed")
        || trimmed.starts_with("Model refused request:")
        || trimmed.starts_with("Context limit exceeded:")
    {
        return SystemSeverity::Error;
    }
    if trimmed.starts_with("Warning:")
        || trimmed.starts_with("Unknown command")
        || trimmed.starts_with("Unknown /mcp")
        || trimmed.starts_with("Nothing to retry")
    {
        return SystemSeverity::Warning;
    }
    if trimmed.starts_with("Switched ")
        || trimmed.starts_with("Reloaded ")
        || trimmed.starts_with("Saved ")
        || trimmed.starts_with("Exported session")
        || trimmed.starts_with("Imported session")
        || trimmed.starts_with("Compaction complete:")
    {
        return SystemSeverity::Success;
    }
    SystemSeverity::Info
}

fn enrich_system_recovery_hint(text: &str) -> Cow<'_, str> {
    if text.contains("/retry") {
        return Cow::Borrowed(text);
    }
    let lower = text.to_ascii_lowercase();
    if text.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("authentication failed")
    {
        return Cow::Owned(format!("{text}\nRun /connect or /login, then /retry"));
    }
    if text.contains("429") || lower.contains("rate limit") || lower.contains("too many requests") {
        return Cow::Owned(format!("{text}\nWait briefly, then run /retry"));
    }
    Cow::Borrowed(text)
}

pub(super) fn scrollbar_char(row: usize, visible: usize, total: usize, offset: usize) -> char {
    if visible == 0 || total <= visible {
        return '│';
    }
    let max_scroll = total - visible;
    let from_top = max_scroll.saturating_sub(offset.min(max_scroll));
    let thumb_row = from_top * visible.saturating_sub(1) / max_scroll.max(1);
    if row == thumb_row {
        '┃'
    } else {
        '│'
    }
}

#[cfg(test)]
pub(super) fn cap_preview_lines(preview: &str, max_lines: usize) -> String {
    let mut iter = preview.lines();
    let head: Vec<&str> = iter.by_ref().take(max_lines).collect();
    let hidden = iter.count();
    if hidden == 0 {
        return preview.to_string();
    }
    let mut out = head.join("\n");
    out.push_str(&format!("\n… (+{hidden} more lines)"));
    out
}

pub(super) fn tool_duration_label(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) => format!(" {ms}ms"),
        None => String::new(),
    }
}

pub(super) fn diff_visible_lines(diff: &str) -> (Vec<&str>, usize) {
    let mut iter = diff.lines();
    let visible: Vec<&str> = iter.by_ref().take(24).collect();
    let hidden = iter.count();
    (visible, hidden)
}

#[cfg(test)]
pub(super) fn thinking_preview(
    thinking: &str,
    expanded: bool,
    busy: bool,
    elapsed_ms: Option<u64>,
) -> String {
    thinking_preview_frame(thinking, expanded, busy, elapsed_ms, 0)
}

pub(super) fn thinking_preview_frame(
    thinking: &str,
    expanded: bool,
    busy: bool,
    elapsed_ms: Option<u64>,
    frame: usize,
) -> String {
    if expanded {
        return thinking.to_string();
    }
    if busy {
        let mut count = 0usize;
        let mut ring = [""; 3];
        for line in thinking.lines() {
            ring[count % 3] = line;
            count += 1;
        }
        let tail_len = count.min(3);
        let frames = mehh_tui::BRAILLE_FRAMES;
        let spinner = frames[frame % frames.len()];
        let mut out = format!("{spinner} Thinking ({count} lines)...\n");
        for idx in 0..tail_len {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(ring[(count - tail_len + idx) % 3]);
        }
        out
    } else {
        let count = thinking.lines().count();
        let secs = elapsed_ms.unwrap_or(0) as f64 / 1000.0;
        format!("▸ Thought for {secs:.1}s ({count} lines · Ctrl+T to expand)")
    }
}

pub(super) fn compact_count(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 999_950 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    }
}

fn path_is_under_home(raw: &str) -> bool {
    if raw == "~" || raw.starts_with("~/") {
        return true;
    }
    let Some(home) = crate::user_home_dir() else {
        return false;
    };
    let home_norm = home.to_string_lossy().replace('\\', "/");
    let home_trimmed = home_norm.trim_end_matches('/');
    if home_trimmed.is_empty() {
        return false;
    }
    if cfg!(windows) {
        let len = home_trimmed.len();
        raw.len() >= len
            && raw.is_char_boundary(len)
            && raw[..len].eq_ignore_ascii_case(home_trimmed)
            && (raw.len() == len || raw.as_bytes()[len] == b'/')
    } else {
        raw == home_trimmed
            || (raw.starts_with(home_trimmed)
                && raw.as_bytes().get(home_trimmed.len()) == Some(&b'/'))
    }
}

pub(super) fn compact_path(path: &Path, max_len: usize) -> String {
    if max_len == 0 {
        return String::new();
    }
    let raw = path.to_string_lossy().replace('\\', "/");
    if mehh_tui::visible_width(&raw) <= max_len {
        return raw;
    }
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty()).collect();
    let tail = parts
        .iter()
        .rev()
        .take(2)
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    let compact = if path_is_under_home(&raw) {
        format!("~/.../{tail}")
    } else {
        format!(".../{tail}")
    };
    if mehh_tui::visible_width(&compact) <= max_len {
        compact
    } else if max_len <= 3 {
        truncate_to_width(&raw, max_len, "", false)
    } else {
        let keep_w = max_len - 3;
        let mut rev_chars = Vec::new();
        let mut acc_w = 0usize;
        for ch in raw.chars().rev() {
            let mut buf = [0u8; 4];
            let cw = mehh_tui::visible_width(ch.encode_utf8(&mut buf));
            if acc_w + cw > keep_w {
                break;
            }
            acc_w += cw;
            rev_chars.push(ch);
        }
        let mut out = String::with_capacity(3 + rev_chars.len() * 2);
        out.push_str("...");
        for ch in rev_chars.into_iter().rev() {
            out.push(ch);
        }
        out
    }
}

fn horizontal_rule(width: usize) -> std::borrow::Cow<'static, str> {
    const RULE_256: &str = "────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────";
    if width <= 256 {
        std::borrow::Cow::Borrowed(&RULE_256[..width * 3])
    } else {
        std::borrow::Cow::Owned("─".repeat(width))
    }
}

fn expand_tabs_cow(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\t') {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(s.replace('\t', "   "))
    }
}

pub(super) struct RenderedLine {
    pub(super) text: String,
    pub(super) regions: Vec<(usize, usize, ClickAction)>,
}

impl RenderedLine {
    fn plain(text: String) -> Self {
        Self {
            text,
            regions: Vec::new(),
        }
    }

    fn with_action(mut self, col_start: usize, col_end: usize, action: ClickAction) -> Self {
        if col_end > col_start {
            self.regions.push((col_start, col_end, action));
        }
        self
    }
}

struct SpanLineBuilder {
    raw: String,
    col: usize,
    regions: Vec<(usize, usize, ClickAction)>,
}

impl SpanLineBuilder {
    fn new() -> Self {
        Self {
            raw: String::new(),
            col: 0,
            regions: Vec::new(),
        }
    }

    fn push_plain(&mut self, text: &str) {
        self.raw.push_str(text);
        self.col += mehh_tui::visible_width(text);
    }

    fn push_styled(&mut self, color: &str, text: &str) {
        if !color.is_empty() {
            self.raw.push_str(color);
            self.raw.push_str(text);
            self.raw.push_str("\x1b[0m");
        } else {
            self.raw.push_str(text);
        }
        self.col += mehh_tui::visible_width(text);
    }

    fn push_prestyled(&mut self, styled: &str) {
        self.raw.push_str(styled);
        self.col += mehh_tui::visible_width(styled);
    }

    fn push_clickable(&mut self, color: &str, text: &str, action: ClickAction) {
        let start = self.col;
        let w = mehh_tui::visible_width(text);
        if !color.is_empty() {
            self.raw.push_str(color);
            self.raw.push_str(text);
            self.raw.push_str("\x1b[0m");
        } else {
            self.raw.push_str(text);
        }
        self.col += w;
        if w > 0 {
            self.regions.push((start, start + w, action));
        }
    }

    fn push_clickable_prestyled(&mut self, styled: &str, action: ClickAction) {
        let start = self.col;
        let w = mehh_tui::visible_width(styled);
        self.raw.push_str(styled);
        self.col += w;
        if w > 0 {
            self.regions.push((start, start + w, action));
        }
    }

    fn finish(mut self, width: usize) -> RenderedLine {
        let raw_w = self.col;
        if raw_w <= width {
            return RenderedLine {
                text: self.raw,
                regions: self.regions,
            };
        }
        let text = truncate_to_width(&self.raw, width, "...", false);
        let text_w = mehh_tui::visible_width(&text).min(width);
        let max_w = text_w.saturating_sub(3);
        self.regions.retain_mut(|(s, e, _)| {
            if *s >= max_w {
                return false;
            }
            *e = (*e).min(max_w);
            *e > *s
        });
        RenderedLine {
            text,
            regions: self.regions,
        }
    }
}

fn left_right_rendered(
    left: SpanLineBuilder,
    right: SpanLineBuilder,
    width: usize,
) -> RenderedLine {
    let right_raw_w = right.col;
    let (right_text, right_w) = if right_raw_w <= width {
        (right.raw, right_raw_w)
    } else {
        let t = truncate_to_width(&right.raw, width, "...", false);
        let w = mehh_tui::visible_width(&t);
        (t, w)
    };
    let left_budget = width.saturating_sub(right_w);
    let left_raw_w = left.col;
    let (left_text, left_w) = if left_raw_w <= left_budget {
        (left.raw, left_raw_w)
    } else {
        let t = truncate_to_width(&left.raw, left_budget, "...", false);
        let w = mehh_tui::visible_width(&t);
        (t, w)
    };
    let pad = width.saturating_sub(left_w + right_w);

    let left_clickable_w = if left_raw_w > left_budget {
        left_w.saturating_sub(3)
    } else {
        left_w
    };
    let right_clickable_w = if right_raw_w > width {
        right_w.saturating_sub(3)
    } else {
        right_w
    };

    let mut regions = Vec::with_capacity(left.regions.len() + right.regions.len());
    for (s, e, action) in left.regions {
        if s < left_clickable_w {
            let clamped_e = e.min(left_clickable_w);
            if clamped_e > s {
                regions.push((s, clamped_e, action));
            }
        }
    }
    let shift = left_w + pad;
    for (s, e, action) in right.regions {
        if s < right_clickable_w {
            let clamped_e = e.min(right_clickable_w);
            let ns = s.saturating_add(shift);
            let ne = clamped_e.saturating_add(shift).min(width);
            if ns < width && ne > ns {
                regions.push((ns, ne, action));
            }
        }
    }

    let mut combined = String::with_capacity(left_text.len() + pad + right_text.len());
    combined.push_str(&left_text);
    combined.extend(std::iter::repeat_n(' ', pad));
    combined.push_str(&right_text);
    let text = if left_w + pad + right_w <= width {
        combined
    } else {
        truncate_to_width(&combined, width, "...", false)
    };

    RenderedLine { text, regions }
}

pub(super) fn left_right(left: &str, right: &str, width: usize) -> String {
    let right = truncate_to_width(right, width, "...", false);
    let right_w = mehh_tui::visible_width(&right);
    let left_w = width.saturating_sub(right_w);
    let left = truncate_to_width(left, left_w, "...", false);
    let pad = width.saturating_sub(mehh_tui::visible_width(&left) + right_w);
    let mut out = String::with_capacity(left.len() + pad + right.len());
    out.push_str(&left);
    out.extend(std::iter::repeat_n(' ', pad));
    out.push_str(&right);
    out
}

pub(super) fn ctx_bar(pct: u64, theme: &Theme) -> String {
    const FULL_BLOCKS: &str = "████████";
    const EMPTY_BLOCKS: &str = "░░░░░░░░";
    // Round up so any non-zero usage fills at least one block; otherwise a
    // large context window makes the meter look frozen at zero.
    let filled = pct.div_ceil(13).min(8) as usize;
    let color = if pct >= 85 {
        &theme.error
    } else if pct >= 70 {
        &theme.warning
    } else {
        &theme.accent
    };
    let mut out = theme.fg(color, &FULL_BLOCKS[..filled * 3]);
    out.push_str(&theme.fg(&theme.border_muted, &EMPTY_BLOCKS[..(8 - filled) * 3]));
    out
}

fn permission_badge(mode: crate::tool_inspection::PermissionMode, theme: &Theme) -> String {
    use crate::tool_inspection::PermissionMode;
    let (text, color) = match mode {
        PermissionMode::Auto => ("[auto]", &theme.warning),
        PermissionMode::SmartApprove => ("[smart]", &theme.accent),
        PermissionMode::Approve => ("[approve]", &theme.accent),
        PermissionMode::Chat => ("[chat]", &theme.dim),
    };
    theme.fg(color, text)
}

pub(super) fn elapsed_label(started: Option<std::time::Instant>, now: std::time::Instant) -> String {
    match started {
        Some(s) => format!("{:.1}s", now.saturating_duration_since(s).as_secs_f64()),
        None => String::new(),
    }
}

pub(super) fn render_user_turn(text: &str, width: usize, theme: &Theme) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let clean = mehh_tui::sanitize_terminal_text_cow(text, true);
    let expanded = expand_tabs_cow(&clean);
    let inner = width.saturating_sub(4).max(1);
    let max_body_w = width.saturating_sub(1);
    wrap_text_with_ansi(&expanded, inner)
        .into_iter()
        .map(|line| {
            let line = if mehh_tui::visible_width(&line) > max_body_w {
                truncate_to_width(&line, max_body_w, "", false)
            } else {
                line
            };
            let body_w = mehh_tui::visible_width(&line);
            let pad = width.saturating_sub(1 + body_w);
            let mut row = String::with_capacity(
                theme.user_prefix.len()
                    + theme.user_bg.len()
                    + theme.text.len()
                    + line.len()
                    + pad
                    + 16,
            );
            row.push_str(&theme.user_prefix);
            row.push('▌');
            row.push_str(theme.reset());
            row.push_str(&theme.user_bg);
            row.push_str(&theme.text);
            row.push_str(&line);
            row.extend(std::iter::repeat_n(' ', pad));
            row.push_str(theme.reset());
            row
        })
        .collect()
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(
        status,
        "failed"
            | "completed"
            | "blocked"
            | "cancelled"
            | "denied"
            | "error"
            | "aborted"
            | "timed_out"
            | "unknown"
    )
}

pub(super) fn status_icon(status: &str, is_error: bool, frame: usize, theme: &Theme) -> String {
    if is_error || matches!(status, "failed" | "error") {
        theme.fg(&theme.tool_error, "✗")
    } else if status == "completed" {
        theme.fg(&theme.tool_success, "✓")
    } else if is_terminal_tool_status(status) {
        theme.fg(&theme.tool_pending, "◌")
    } else {
        let frames = mehh_tui::BRAILLE_FRAMES;
        theme.fg(&theme.tool_pending, frames[frame % frames.len()])
    }
}

/// Modal body wrapper that renders an optional search header and footer hint inside `BorderedBox`.
struct ModalPanel<'a> {
    search_bar: Option<(&'a str, usize, usize)>,
    body: Box<dyn Component>,
    footer_hint: Option<&'static str>,
    max_height: Option<usize>,
    theme: &'a Theme,
}

impl ModalPanel<'_> {
    fn render_inner(&self, width: usize) -> Vec<String> {
        let mut search_lines = Vec::new();
        if let Some((filter, shown, total)) = self.search_bar {
            let clean_filter = mehh_tui::sanitize_terminal_text_cow(filter, false);
            let left = if clean_filter.is_empty() {
                self.theme.fg(&self.theme.dim, "  / Type to filter...")
            } else {
                self.theme.fg(&self.theme.accent, &format!("  / {clean_filter}▌"))
            };
            let right = self.theme.fg(
                if clean_filter.is_empty() {
                    &self.theme.dim
                } else {
                    &self.theme.accent
                },
                &format!("{shown}/{total}  "),
            );
            search_lines.push(left_right(&left, &right, width));
            search_lines.push(self.theme.fg(&self.theme.border_muted, &horizontal_rule(width)));
        }

        let mut hint_lines = Vec::new();
        if let Some(hint) = self.footer_hint {
            hint_lines.push(String::new());
            hint_lines.push(truncate_to_width(
                &format!("  {}", self.theme.fg(&self.theme.dim, hint)),
                width,
                "...",
                false,
            ));
        }

        let mut body_lines = self.body.render(width);
        if let Some(limit) = self.max_height {
            let chrome = search_lines.len() + hint_lines.len();
            if body_lines.len() + chrome > limit {
                if chrome >= limit {
                    hint_lines.clear();
                }
                let remaining = limit.saturating_sub(search_lines.len() + hint_lines.len());
                body_lines.truncate(remaining);
            }
        }

        let mut lines = Vec::with_capacity(search_lines.len() + body_lines.len() + hint_lines.len());
        lines.extend(search_lines);
        lines.extend(body_lines);
        lines.extend(hint_lines);
        lines
    }
}

pub(super) fn scroll_pill_text(offset: usize, max_scroll: usize, new_lines: usize) -> String {
    let pct = offset
        .min(max_scroll)
        .saturating_mul(100)
        .checked_div(max_scroll)
        .unwrap_or(100);
    format!("↑ Paused at {pct}% · +{new_lines} new lines · Ctrl+End to jump")
}

struct FastHasher128 {
    h1: u64,
    h2: u64,
}

impl FastHasher128 {
    fn new() -> Self {
        Self {
            h1: 0x243f_6a88_85a3_08d3,
            h2: 0x1319_8a2e_0370_7344,
        }
    }

    #[inline]
    fn mix64(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    #[inline]
    fn absorb(&mut self, data: &[u8]) {
        let (chunks, rem) = data.as_chunks::<8>();
        for chunk in chunks {
            let v = u64::from_le_bytes(*chunk);
            self.h1 = Self::mix64(self.h1 ^ v);
            self.h2 = Self::mix64(self.h2.rotate_left(17) ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            let v = u64::from_le_bytes(tail);
            self.h1 = Self::mix64(self.h1 ^ v ^ (rem.len() as u64));
            self.h2 = Self::mix64(self.h2.rotate_left(13) ^ v);
        }
    }

    #[inline]
    fn write_u8(&mut self, b: u8) {
        self.h1 = Self::mix64(self.h1 ^ u64::from(b));
        self.h2 = Self::mix64(self.h2.rotate_left(7) ^ u64::from(b));
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.h1 = Self::mix64(self.h1 ^ v);
        self.h2 = Self::mix64(self.h2.rotate_left(19) ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.absorb(s.as_bytes());
    }

    fn finish(self) -> [u8; 16] {
        let a = Self::mix64(self.h1 ^ self.h2.rotate_left(29));
        let b = Self::mix64(self.h2 ^ a.rotate_left(31));
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&a.to_le_bytes());
        out[8..].copy_from_slice(&b.to_le_bytes());
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IncrementalHasher128 {
    h1: u64,
    h2: u64,
    rem: [u8; 8],
    rem_len: u8,
    total_len: u64,
}

impl IncrementalHasher128 {
    pub(super) fn new() -> Self {
        Self {
            h1: 0x243f_6a88_85a3_08d3,
            h2: 0x1319_8a2e_0370_7344,
            rem: [0u8; 8],
            rem_len: 0,
            total_len: 0,
        }
    }

    #[inline]
    fn mix_chunk(h1: &mut u64, h2: &mut u64, v: u64) {
        *h1 = FastHasher128::mix64(*h1 ^ v);
        *h2 = FastHasher128::mix64(h2.rotate_left(17) ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    }

    #[inline]
    pub(super) fn absorb(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.rem_len > 0 {
            let cur = self.rem_len as usize;
            let need = 8 - cur;
            if data.len() < need {
                self.rem[cur..cur + data.len()].copy_from_slice(data);
                self.rem_len += data.len() as u8;
                return;
            }
            self.rem[cur..8].copy_from_slice(&data[..need]);
            Self::mix_chunk(&mut self.h1, &mut self.h2, u64::from_le_bytes(self.rem));
            self.rem = [0u8; 8];
            self.rem_len = 0;
            data = &data[need..];
        }
        let (chunks, tail) = data.as_chunks::<8>();
        for chunk in chunks {
            Self::mix_chunk(&mut self.h1, &mut self.h2, u64::from_le_bytes(*chunk));
        }
        if !tail.is_empty() {
            self.rem[..tail.len()].copy_from_slice(tail);
            self.rem_len = tail.len() as u8;
        }
    }

    pub(super) fn finish(&self) -> [u8; 16] {
        let mut h1 = self.h1;
        let mut h2 = self.h2;
        if self.rem_len > 0 {
            let mut tail = [0u8; 8];
            tail[..self.rem_len as usize].copy_from_slice(&self.rem[..self.rem_len as usize]);
            let v = u64::from_le_bytes(tail);
            h1 = FastHasher128::mix64(h1 ^ v ^ u64::from(self.rem_len));
            h2 = FastHasher128::mix64(h2.rotate_left(13) ^ v);
        }
        h1 = FastHasher128::mix64(h1 ^ self.total_len);
        h2 = FastHasher128::mix64(
            h2.rotate_left(19) ^ self.total_len.wrapping_mul(0x9e37_79b9_7f4a_7c15),
        );
        let a = FastHasher128::mix64(h1 ^ h2.rotate_left(29));
        let b = FastHasher128::mix64(h2 ^ a.rotate_left(31));
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&a.to_le_bytes());
        out[8..].copy_from_slice(&b.to_le_bytes());
        out
    }
}

pub(super) fn hash_str_128(s: &str) -> [u8; 16] {
    let mut h = FastHasher128::new();
    h.write_str(s);
    h.finish()
}

fn hash_assistant_item_from_parts(thinking_hash: &[u8; 16], text_hash: &[u8; 16]) -> [u8; 16] {
    let mut h = FastHasher128::new();
    h.write_u8(1);
    h.absorb(thinking_hash);
    h.absorb(text_hash);
    h.finish()
}

pub(super) fn hash_transcript_item(item: &TranscriptItem) -> [u8; 16] {
    let mut h = FastHasher128::new();
    match item {
        TranscriptItem::User(text) => {
            h.write_u8(0);
            h.write_str(text);
        }
        TranscriptItem::Assistant { thinking, text } => {
            let th = if thinking.is_empty() {
                [0u8; 16]
            } else {
                hash_str_128(thinking)
            };
            let tx = if text.is_empty() {
                [0u8; 16]
            } else {
                hash_str_128(text)
            };
            return hash_assistant_item_from_parts(&th, &tx);
        }
        TranscriptItem::ToolCall {
            id,
            name,
            status,
            is_error,
            args_summary,
            output_preview,
            diff,
            duration_ms,
        } => {
            h.write_u8(2);
            h.write_str(id);
            h.write_str(name);
            h.write_str(status);
            h.write_u8(u8::from(*is_error));
            h.write_str(args_summary);
            h.write_u64(output_preview.len() as u64);
            for line in output_preview {
                h.write_str(line);
            }
            match diff {
                Some(d) => {
                    h.write_u8(1);
                    h.write_str(d);
                }
                None => h.write_u8(0),
            }
            match duration_ms {
                Some(ms) => {
                    h.write_u8(1);
                    h.write_u64(*ms);
                }
                None => h.write_u8(0),
            }
        }
        TranscriptItem::Subagent {
            id,
            mode,
            status,
            is_error,
            children,
        } => {
            h.write_u8(3);
            h.write_str(id);
            h.write_str(mode);
            h.write_str(status);
            h.write_u8(u8::from(*is_error));
            h.write_u64(children.len() as u64);
            for child in children {
                h.write_str(&child.child_id);
                h.write_str(&child.label);
                h.write_str(&child.status);
                h.write_str(&child.detail);
            }
        }
        TranscriptItem::System(text) => {
            h.write_u8(4);
            h.write_str(text);
        }
    }
    h.finish()
}

fn hash_theme_name(name: &str) -> u64 {
    let mut h = FastHasher128::new();
    h.write_str(name);
    h.h1 ^ h.h2
}

fn is_unsafe_markdown_boundary_line(trimmed: &str, leading_spaces: usize) -> bool {
    leading_spaces >= 2
        || trimmed.starts_with(['-', '*', '+', '>', '|', '=', '<', '['])
        || trimmed.starts_with(|c: char| c.is_ascii_digit())
}

fn update_fence_state(raw_line: &str, fence: &mut Option<(char, usize)>) -> bool {
    let trimmed = raw_line.trim_start_matches(' ');
    let leading = raw_line.len() - trimmed.len();
    if leading >= 4 {
        return false;
    }
    let first = match trimmed.bytes().next() {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return false,
    };
    let count = trimmed.bytes().take_while(|&b| b == first as u8).count();
    if count < 3 {
        return false;
    }
    match *fence {
        None => {
            if first == '`' && trimmed[count..].contains('`') {
                return false;
            }
            *fence = Some((first, count));
            true
        }
        Some((fc, flen)) => {
            if fc == first && count >= flen && trimmed[count..].trim().is_empty() {
                *fence = None;
                return true;
            }
            false
        }
    }
}

fn update_html_comment_state(line: &str, in_comment: &mut bool) -> bool {
    let was_in_comment = *in_comment;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_code_ticks = 0usize;
    let mut saw_comment_boundary = false;

    while i < bytes.len() {
        if *in_comment {
            if let Some(rel) = line[i..].find("-->") {
                *in_comment = false;
                saw_comment_boundary = true;
                i += rel + 3;
            } else {
                return true;
            }
            continue;
        }
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if in_code_ticks == 0 {
                in_code_ticks = count;
            } else if count == in_code_ticks {
                in_code_ticks = 0;
            }
            i += count;
            continue;
        }
        if in_code_ticks == 0 && line[i..].starts_with("<!--") {
            *in_comment = true;
            saw_comment_boundary = true;
            i += 4;
            continue;
        }
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    was_in_comment || *in_comment || saw_comment_boundary
}

fn match_raw_html_block_open(trimmed: &str) -> Option<&'static str> {
    if !trimmed.starts_with('<') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    for (open, close) in [
        ("<pre", "</pre>"),
        ("<script", "</script>"),
        ("<style", "</style>"),
        ("<textarea", "</textarea>"),
    ] {
        if bytes
            .get(..open.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(open.as_bytes()))
            && bytes
                .get(open.len())
                .is_none_or(|&b| b == b'>' || b.is_ascii_whitespace())
        {
            return Some(close);
        }
    }
    None
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_commonmark_html_block_start(trimmed: &str) -> bool {
    if !trimmed.starts_with('<') {
        return false;
    }
    if trimmed.starts_with("<!--") || trimmed.starts_with("<?") || trimmed.starts_with("<![CDATA[") {
        return true;
    }
    if trimmed.starts_with("<!") && trimmed.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic) {
        return true;
    }
    // Type 6 block HTML tags
    let after_open = trimmed.strip_prefix("</").unwrap_or(&trimmed[1..]);
    let tag_len = after_open
        .bytes()
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    if tag_len > 0 {
        let tag = &after_open[..tag_len];
        let rest = &after_open[tag_len..];
        let valid_term = rest.is_empty()
            || rest.starts_with('>')
            || rest.starts_with("/>")
            || rest.starts_with(|c: char| c.is_ascii_whitespace());
        if valid_term
            && [
                "address", "article", "aside", "base", "basefont", "blockquote", "body",
                "caption", "center", "col", "colgroup", "dd", "details", "dialog", "dir", "div",
                "dl", "dt", "fieldset", "figcaption", "figure", "footer", "form", "frame",
                "frameset", "h1", "h2", "h3", "h4", "h5", "h6", "head", "header", "hr", "html",
                "iframe", "legend", "li", "link", "main", "menu", "menuitem", "nav", "noframes",
                "ol", "optgroup", "option", "p", "param", "search", "section", "summary", "table",
                "tbody", "td", "tfoot", "th", "thead", "title", "tr", "track", "ul",
            ]
            .iter()
            .any(|b| tag.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }
    // Type 7 complete open/close tag alone on the line (excluding autolinks like <https://...>)
    if !trimmed.contains("://") && !contains_ascii_case_insensitive(trimmed, "<mailto:") {
        let valid_name_start = after_open
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic);
        if valid_name_start {
            if let Some(gt) = trimmed.find('>') {
                let inside = &trimmed[1..gt];
                let trailing = &trimmed[gt + 1..];
                if trailing.trim().is_empty() && !inside.contains('<') && !inside.contains('@') {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SplitScanResult {
    Clean(Option<(usize, bool)>),
    SawRefLinkDef,
}

/// Scans `src[start_byte..]` for top-level block split boundaries and reference link
/// definitions, returning **absolute** byte offsets into `src` (`split_byte > start_byte`).
///
/// The `src.len() < 256` threshold bailout applies ONLY when `start_byte == 0`; for
/// `start_byte > 0`, the tail is always scanned for `SawRefLinkDef` and new splits.
pub(super) fn find_safe_markdown_split_from(src: &str, start_byte: usize) -> SplitScanResult {
    if start_byte > src.len() || !src.is_char_boundary(start_byte) {
        return SplitScanResult::Clean(None);
    }
    if start_byte == 0 && src.len() < 256 {
        return SplitScanResult::Clean(None);
    }

    let mut fence: Option<(char, usize)> = None;
    let mut in_html_comment = false;
    let mut html_raw_close: Option<&'static str> = None;
    let mut in_html_blank_term = false;
    let mut prev_non_blank_safe = false;
    let mut prev_was_html = false;
    let mut pending_blank: Option<(usize, bool)> = None;
    let mut last_safe: Option<(usize, bool)> = None;

    let mut offset = start_byte;
    for chunk in src[start_byte..].split('\n') {
        let len = chunk.len();
        let line_start = offset;
        offset += len + 1;
        let line = chunk.strip_suffix('\r').unwrap_or(chunk);
        let t_start = line.trim_start();
        let trimmed = line.trim();
        let leading = line.len() - line.trim_start_matches(' ').len();

        let prev_fence = fence;
        let toggled = update_fence_state(line, &mut fence);
        let closing_fence = prev_fence.is_some() && fence.is_none() && toggled;
        let starts_fence = prev_fence.is_none() && fence.is_some() && toggled;

        if fence.is_some() || closing_fence {
            if let Some(blank) = pending_blank.take() {
                if starts_fence && (start_byte == 0 || blank.0 > start_byte) {
                    last_safe = Some(blank);
                }
            }
            in_html_blank_term = false;
            prev_non_blank_safe = closing_fence;
            prev_was_html = false;
            continue;
        }

        if t_start.starts_with('[') && line.contains("]:") {
            return SplitScanResult::SawRefLinkDef;
        }

        if let Some(close_tag) = html_raw_close {
            pending_blank = None;
            if contains_ascii_case_insensitive(line, close_tag) {
                html_raw_close = None;
                prev_non_blank_safe = true;
                prev_was_html = true;
            } else {
                prev_non_blank_safe = false;
                prev_was_html = false;
            }
            continue;
        }

        let in_comment = if in_html_comment || leading < 4 {
            update_html_comment_state(line, &mut in_html_comment)
        } else {
            false
        };

        if trimmed.is_empty() {
            in_html_blank_term = false;
            if !in_comment && prev_non_blank_safe && pending_blank.is_none() {
                pending_blank = Some((line_start, prev_was_html));
            }
            prev_non_blank_safe = false;
            prev_was_html = false;
            continue;
        }

        if let Some((blank_start, blank_after_html)) = pending_blank.take() {
            let next_ok = !line.starts_with('\t')
                && leading < 4
                && (trimmed.starts_with('#')
                    || !is_unsafe_markdown_boundary_line(trimmed, leading));
            if next_ok && (start_byte == 0 || blank_start > start_byte) {
                last_safe = Some((blank_start, blank_after_html));
            }
        }

        if in_comment {
            prev_non_blank_safe = false;
            prev_was_html = false;
            continue;
        }

        if leading < 4 {
            if let Some(close_tag) = match_raw_html_block_open(trimmed) {
                if !contains_ascii_case_insensitive(line, close_tag) {
                    html_raw_close = Some(close_tag);
                    prev_non_blank_safe = false;
                    prev_was_html = false;
                } else {
                    prev_non_blank_safe = true;
                    prev_was_html = true;
                }
                continue;
            }
            if is_commonmark_html_block_start(trimmed) {
                in_html_blank_term = true;
                prev_non_blank_safe = true;
                prev_was_html = true;
                continue;
            }
        }

        if in_html_blank_term {
            prev_non_blank_safe = true;
            prev_was_html = true;
            continue;
        }

        let safe_line = !line.starts_with('\t')
            && leading < 4
            && !trimmed.ends_with(':')
            && !is_unsafe_markdown_boundary_line(trimmed, leading);
        prev_non_blank_safe = safe_line;
        prev_was_html = false;
    }

    SplitScanResult::Clean(last_safe)
}

#[cfg(test)]
pub(super) fn find_safe_markdown_split_with_html(src: &str) -> Option<(usize, bool)> {
    match find_safe_markdown_split_from(src, 0) {
        SplitScanResult::Clean(split) => split,
        SplitScanResult::SawRefLinkDef => None,
    }
}

/// Finds the byte index (at the start of a trailing blank-line separator) of the last
/// top-level block boundary safe to cache independently of subsequent streamed text.
#[cfg(test)]
pub(super) fn find_safe_markdown_split(src: &str) -> Option<usize> {
    find_safe_markdown_split_with_html(src).map(|(idx, _)| idx)
}

type IncrementalMarkdownParts = (
    Arc<[String]>,
    bool,
    Arc<[String]>,
    Option<super::state::StreamingMarkdownPrefix>,
);

fn md_blocks_need_blank_sep(
    prefix_lines: &[String],
    tail_lines: &[String],
    ends_with_html_block: bool,
) -> bool {
    !ends_with_html_block
        && !prefix_lines.is_empty()
        && !tail_lines.is_empty()
        && !prefix_lines.last().is_some_and(|l| l.is_empty())
        && !tail_lines.first().is_some_and(|l| l.is_empty())
}

fn append_markdown_prefix_mid(
    cached: &super::state::StreamingMarkdownPrefix,
    mid: &str,
    new_ends_with_html_block: bool,
    theme: &Theme,
    width: usize,
) -> (Arc<[String]>, bool) {
    if mid.trim().is_empty() {
        return (Arc::clone(&cached.prefix_lines), cached.ends_with_html_block);
    }
    let mid_lines = mehh_tui::render_markdown(mid, theme, width);
    let add_sep = md_blocks_need_blank_sep(
        &cached.prefix_lines,
        &mid_lines,
        cached.ends_with_html_block,
    );
    let mut combined = Vec::with_capacity(
        cached.prefix_lines.len() + mid_lines.len() + usize::from(add_sep),
    );
    combined.extend(cached.prefix_lines.iter().cloned());
    if add_sep {
        combined.push(String::new());
    }
    combined.extend(mid_lines);
    (Arc::from(combined), new_ends_with_html_block)
}

pub(super) fn render_markdown_incremental_parts(
    clean_text: Cow<'_, str>,
    theme: &Theme,
    width: usize,
    prev: Option<&super::state::StreamingMarkdownPrefix>,
    theme_generation: u64,
    trusted_append_only: bool,
) -> IncrementalMarkdownParts {
    let text: &str = clean_text.as_ref();
    let is_borrowed_clean = matches!(clean_text, Cow::Borrowed(_));
    let theme_name_hash = hash_theme_name(&theme.name);
    let compatible_prev = prev.filter(|p| {
        p.width == width
            && p.theme_name_hash == theme_name_hash
            && p.theme_generation == theme_generation
    });

    if trusted_append_only && is_borrowed_clean {
        if let Some(cached) = compatible_prev {
            if text.len() >= cached.prefix_byte_len
                && text.is_char_boundary(cached.prefix_byte_len)
                && !text[cached.prefix_byte_len..].trim().is_empty()
            {
                match find_safe_markdown_split_from(text, cached.prefix_byte_len) {
                    SplitScanResult::SawRefLinkDef => {
                        return (
                            Arc::from([]),
                            false,
                            Arc::from(mehh_tui::render_markdown(text, theme, width)),
                            None,
                        );
                    }
                    SplitScanResult::Clean(None) => {
                        let tail = text[cached.prefix_byte_len..].trim_start_matches(['\r', '\n']);
                        let prefix_lines = Arc::clone(&cached.prefix_lines);
                        let tail_lines: Arc<[String]> =
                            Arc::from(mehh_tui::render_markdown(tail, theme, width));
                        let needs_sep = md_blocks_need_blank_sep(
                            &prefix_lines,
                            &tail_lines,
                            cached.ends_with_html_block,
                        );
                        let next_cache = super::state::StreamingMarkdownPrefix {
                            prefix_byte_len: cached.prefix_byte_len,
                            prefix_hasher: cached.prefix_hasher,
                            prefix_lines: Arc::clone(&prefix_lines),
                            ends_with_html_block: cached.ends_with_html_block,
                            width,
                            theme_name_hash,
                            theme_generation,
                        };
                        return (prefix_lines, needs_sep, tail_lines, Some(next_cache));
                    }
                    SplitScanResult::Clean(Some((split_byte, new_ends_with_html_block))) => {
                        let new_tail = text[split_byte..].trim_start_matches(['\r', '\n']);
                        if new_tail.trim().is_empty() {
                            return (
                                Arc::from([]),
                                false,
                                Arc::from(mehh_tui::render_markdown(text, theme, width)),
                                None,
                            );
                        }
                        let mid = text[cached.prefix_byte_len..split_byte]
                            .trim_start_matches(['\r', '\n']);
                        let (prefix_lines, stored_ends_with_html) = append_markdown_prefix_mid(
                            cached,
                            mid,
                            new_ends_with_html_block,
                            theme,
                            width,
                        );
                        let mut next_hasher = cached.prefix_hasher;
                        next_hasher
                            .absorb(&text.as_bytes()[cached.prefix_byte_len..split_byte]);
                        let tail_lines: Arc<[String]> =
                            Arc::from(mehh_tui::render_markdown(new_tail, theme, width));
                        let needs_sep = md_blocks_need_blank_sep(
                            &prefix_lines,
                            &tail_lines,
                            stored_ends_with_html,
                        );
                        let next_cache = super::state::StreamingMarkdownPrefix {
                            prefix_byte_len: split_byte,
                            prefix_hasher: next_hasher,
                            prefix_lines: Arc::clone(&prefix_lines),
                            ends_with_html_block: stored_ends_with_html,
                            width,
                            theme_name_hash,
                            theme_generation,
                        };
                        return (prefix_lines, needs_sep, tail_lines, Some(next_cache));
                    }
                }
            }
        }
    }

    let SplitScanResult::Clean(Some((split_byte, ends_with_html_block))) =
        find_safe_markdown_split_from(text, 0)
    else {
        return (
            Arc::from([]),
            false,
            Arc::from(mehh_tui::render_markdown(text, theme, width)),
            None,
        );
    };
    let tail = text[split_byte..].trim_start_matches(['\r', '\n']);
    if tail.trim().is_empty() {
        return (
            Arc::from([]),
            false,
            Arc::from(mehh_tui::render_markdown(text, theme, width)),
            None,
        );
    }

    let prefix_src = &text[..split_byte];
    let mut prefix_hasher = IncrementalHasher128::new();
    let (prefix_lines, stored_ends_with_html) = if let Some(cached) = compatible_prev {
        if cached.prefix_byte_len == split_byte {
            prefix_hasher.absorb(prefix_src.as_bytes());
            if prefix_hasher.finish() == cached.prefix_hasher.finish() {
                (Arc::clone(&cached.prefix_lines), cached.ends_with_html_block)
            } else {
                (
                    Arc::from(mehh_tui::render_markdown(prefix_src, theme, width)),
                    ends_with_html_block,
                )
            }
        } else if cached.prefix_byte_len < split_byte
            && text.is_char_boundary(cached.prefix_byte_len)
        {
            prefix_hasher.absorb(&text.as_bytes()[..cached.prefix_byte_len]);
            let prefix_matches = prefix_hasher.finish() == cached.prefix_hasher.finish();
            prefix_hasher.absorb(&text.as_bytes()[cached.prefix_byte_len..split_byte]);
            if prefix_matches {
                let mid =
                    text[cached.prefix_byte_len..split_byte].trim_start_matches(['\r', '\n']);
                append_markdown_prefix_mid(cached, mid, ends_with_html_block, theme, width)
            } else {
                (
                    Arc::from(mehh_tui::render_markdown(prefix_src, theme, width)),
                    ends_with_html_block,
                )
            }
        } else {
            prefix_hasher.absorb(prefix_src.as_bytes());
            (
                Arc::from(mehh_tui::render_markdown(prefix_src, theme, width)),
                ends_with_html_block,
            )
        }
    } else {
        prefix_hasher.absorb(prefix_src.as_bytes());
        (
            Arc::from(mehh_tui::render_markdown(prefix_src, theme, width)),
            ends_with_html_block,
        )
    };

    let tail_lines: Arc<[String]> = Arc::from(mehh_tui::render_markdown(tail, theme, width));
    let needs_sep = md_blocks_need_blank_sep(&prefix_lines, &tail_lines, stored_ends_with_html);

    let next_cache = super::state::StreamingMarkdownPrefix {
        prefix_byte_len: split_byte,
        prefix_hasher,
        prefix_lines: Arc::clone(&prefix_lines),
        ends_with_html_block: stored_ends_with_html,
        width,
        theme_name_hash,
        theme_generation,
    };
    (prefix_lines, needs_sep, tail_lines, Some(next_cache))
}

#[cfg(test)]
fn collect_incremental_markdown_lines(
    parts: IncrementalMarkdownParts,
) -> (Vec<String>, Option<super::state::StreamingMarkdownPrefix>) {
    let (prefix_lines, needs_sep, tail_lines, next_cache) = parts;
    if prefix_lines.is_empty() && !needs_sep {
        return (tail_lines.to_vec(), next_cache);
    }
    let mut full = Vec::with_capacity(
        prefix_lines.len() + usize::from(needs_sep) + tail_lines.len(),
    );
    full.extend(prefix_lines.iter().cloned());
    if needs_sep {
        full.push(String::new());
    }
    full.extend(tail_lines.iter().cloned());
    (full, next_cache)
}

#[cfg(test)]
pub(super) fn render_markdown_incremental(
    clean_text: &str,
    theme: &Theme,
    width: usize,
    prev: Option<&super::state::StreamingMarkdownPrefix>,
    theme_generation: u64,
) -> (Vec<String>, Option<super::state::StreamingMarkdownPrefix>) {
    collect_incremental_markdown_lines(render_markdown_incremental_parts(
        Cow::Borrowed(clean_text),
        theme,
        width,
        prev,
        theme_generation,
        false,
    ))
}

#[cfg(test)]
pub(super) fn render_markdown_incremental_streaming(
    text: &str,
    theme: &Theme,
    width: usize,
    prev: Option<&super::state::StreamingMarkdownPrefix>,
    theme_generation: u64,
) -> (Vec<String>, Option<super::state::StreamingMarkdownPrefix>) {
    let clean_text = mehh_tui::sanitize_terminal_text_cow(text, true);
    collect_incremental_markdown_lines(render_markdown_incremental_parts(
        clean_text,
        theme,
        width,
        prev,
        theme_generation,
        true,
    ))
}


fn render_header(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
    no_provider: bool,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    // 1. Header — a welcome card replaces the status strip on an empty session when space permits.
    let model_name = mehh_tui::sanitize_terminal_text_cow(&session.model.name, false);
    let model_provider = mehh_tui::sanitize_terminal_text_cow(&session.model.provider, false);
    if state.items.is_empty()
        && editor.autocomplete.is_none()
        && state.selector.is_none()
        && height >= 12
        && width >= 36
    {
        let cwd_raw = session.cwd.to_string_lossy();
        let cwd_str = mehh_tui::sanitize_terminal_text_cow(&cwd_raw, false);
        let rule = horizontal_rule(width.saturating_sub(4).max(1));

        let mut row1 = SpanLineBuilder::new();
        row1.push_plain("  ");
        row1.push_styled(&theme.accent, "mehh");
        row1.push_plain(&format!(" v{}", env!("CARGO_PKG_VERSION")));

        let mut row2 = SpanLineBuilder::new();
        row2.push_plain("  ");
        if no_provider {
            row2.push_clickable(
                &theme.warning,
                "No provider connected",
                ClickAction::OpenConnectProvider,
            );
        } else {
            row2.push_clickable(
                &theme.text,
                &model_name,
                ClickAction::OpenModelPicker,
            );
        }
        row2.push_plain(" ");
        row2.push_clickable_prestyled(
            &permission_badge(effective_permission_mode(session), theme),
            ClickAction::OpenModePicker,
        );
        row2.push_styled(&theme.dim, &format!(" · {cwd_str}"));

        let mut rows = vec![
            RenderedLine::plain(String::new()),
            row1.finish(width),
            row2.finish(width),
        ];

        if no_provider {
            let mut cta = SpanLineBuilder::new();
            cta.push_plain("  ");
            cta.push_styled(&theme.warning, "No provider connected · click ");
            cta.push_clickable(
                &theme.accent,
                "[Connect Provider]",
                ClickAction::OpenConnectProvider,
            );
            cta.push_styled(&theme.dim, " or run /connect");
            rows.push(cta.finish(width));
        } else {
            rows.push(RenderedLine::plain(String::new()));
        }

        let mut quick = SpanLineBuilder::new();
        quick.push_plain("  ");
        quick.push_clickable(
            &theme.accent,
            "[Connect]",
            ClickAction::OpenConnectProvider,
        );
        quick.push_styled(&theme.dim, " · ");
        quick.push_clickable(&theme.accent, "[Models]", ClickAction::OpenModelPicker);
        quick.push_styled(&theme.dim, " · ");
        quick.push_clickable(
            &theme.accent,
            "[Sessions]",
            ClickAction::OpenSessionSwitcher,
        );
        quick.push_styled(&theme.dim, " · ");
        quick.push_clickable(
            &theme.accent,
            "[Settings]",
            ClickAction::OpenSettings,
        );
        quick.push_styled(&theme.dim, " · ");
        quick.push_clickable(&theme.dim, "/help", ClickAction::OpenHelp);
        quick.push_styled(&theme.dim, "   @file attach   Shift+Enter newline");
        rows.push(quick.finish(width));

        rows.push(RenderedLine::plain(truncate_to_width(
            &theme.fg(&theme.border_muted, &format!("  {rule}")),
            width,
            "...",
            false,
        )));
        rows
    } else {
        let clean_session_id =
            mehh_tui::sanitize_terminal_text_cow(session.session().session_id(), false);
        let short_id: String = clean_session_id.chars().take(8).collect();
        let sess_label = session
            .session()
            .session_name()
            .map(|n| {
                let clean_name = mehh_tui::sanitize_terminal_text_cow(&n, false);
                let truncated = mehh_tui::truncate_to_width(&clean_name, 16, "…", false);
                format!("session: {truncated} ▾")
            })
            .unwrap_or_else(|| format!("session: {short_id} ▾"));

        let mut left = SpanLineBuilder::new();
        left.push_styled(&theme.accent, "mehh");
        left.push_plain(" ");
        if no_provider {
            left.push_clickable(
                &theme.warning,
                "No provider connected",
                ClickAction::OpenConnectProvider,
            );
        } else {
            left.push_clickable(
                &theme.text,
                &model_name,
                ClickAction::OpenModelPicker,
            );
            left.push_styled(
                &theme.dim,
                &format!(" ({model_provider})"),
            );
        }
        left.push_plain(" ");
        left.push_clickable_prestyled(
            &permission_badge(effective_permission_mode(session), theme),
            ClickAction::OpenModePicker,
        );
        left.push_plain(" ");
        left.push_clickable(
            &theme.accent,
            "[+ connect]",
            ClickAction::OpenConnectProvider,
        );

        let mut right = SpanLineBuilder::new();
        right.push_clickable(
            &theme.warning,
            &sess_label,
            ClickAction::OpenSessionSwitcher,
        );
        right.push_plain(" ");
        right.push_clickable(&theme.accent, "[+ new]", ClickAction::NewSession);
        let cwd_compact = {
            const CWD_MAX_LEN: usize = 14;
            let mut guard = mehh_ai::lock_recover(&state.cached_compact_cwd);
            match guard.as_ref() {
                Some((cached_cwd, cached_max_len, cached_text))
                    if *cached_max_len == CWD_MAX_LEN && cached_cwd == &session.cwd =>
                {
                    cached_text.clone()
                }
                _ => {
                    let raw = compact_path(&session.cwd, CWD_MAX_LEN);
                    let sanitized = mehh_tui::sanitize_terminal_text(&raw, false);
                    *guard = Some((session.cwd.clone(), CWD_MAX_LEN, sanitized.clone()));
                    sanitized
                }
            }
        };
        right.push_styled(
            &theme.dim,
            &format!(" · {cwd_compact}"),
        );

        if height <= 6 {
            vec![left_right_rendered(left, right, width)]
        } else {
            let sep_line = theme.fg(&theme.border_muted, &horizontal_rule(width));
            vec![
                left_right_rendered(left, right, width),
                RenderedLine::plain(truncate_to_width(&sep_line, width, "", false)),
            ]
        }
    }
}

fn render_footer(
    state: &InteractiveState,
    session: &AgentSession,
    width: usize,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    // 2. Footer with a live context-window meter and clickable controls.
    let thinking_profile = mehh_ai::model_thinking_profile(&session.model);
    let effective_thinking = session.effective_thinking_level();
    let thinking_str = if !thinking_profile.supported {
        "n/a"
    } else {
        effective_thinking
            .map(thinking_level_label)
            .unwrap_or("off")
    };
    let thinking_active = thinking_profile.supported
        && effective_thinking.is_some_and(|l| l != ThinkingLevel::Off);
    let overhead_tokens = session.effective_overhead_tokens() as u64;
    let entry_count = session.session().entries().len();
    let leaf_id = session.session().leaf_id();
    let ctx_tokens = {
        let mut guard = state
            .cached_ctx_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cached_hit = guard.as_ref().and_then(|c| {
            (c.overhead_tokens == overhead_tokens
                && c.entry_count == entry_count
                && c.leaf_id.as_deref() == leaf_id)
                .then_some(c.total)
        });
        if let Some(cached) = cached_hit {
            cached
        } else {
            let fresh = session
                .session()
                .estimate_effective_context_tokens(overhead_tokens as usize)
                as u64;
            *guard = Some(super::state::CachedContextTokens {
                overhead_tokens,
                entry_count,
                leaf_id: leaf_id.map(str::to_string),
                total: fresh,
            });
            fresh
        }
    };
    let ctx_pct = ctx_tokens
        .saturating_mul(100)
        .div_ceil(session.active_context_window().max(1))
        .min(999);
    // The header already carries provider/model; the footer keeps live metrics only.
    let ctx_display_color = if ctx_pct >= 85 {
        &theme.error
    } else if ctx_pct >= 70 {
        &theme.warning
    } else {
        &theme.dim
    };

    let mut f_left = SpanLineBuilder::new();
    f_left.push_clickable(
        if thinking_active {
            &theme.accent
        } else {
            &theme.dim
        },
        &format!("thinking: {thinking_str}"),
        ClickAction::CycleThinking,
    );
    f_left.push_styled(&theme.dim, " · ctx ");
    f_left.push_styled(ctx_display_color, &format!("{ctx_pct}%"));
    f_left.push_plain(" ");
    f_left.push_prestyled(&ctx_bar(ctx_pct, theme));

    let mut f_right = SpanLineBuilder::new();
    let usage_label = if state.total_cache_read_tokens > 0 && state.total_input_tokens > 0 {
        let hit_pct =
            (state.total_cache_read_tokens as f64 / state.total_input_tokens as f64) * 100.0;
        format!(
            "{} in ({hit_pct:.0}% cache) / {} out · ${:.4} · ",
            compact_count(state.total_input_tokens),
            compact_count(state.total_output_tokens),
            state.total_cost
        )
    } else {
        format!(
            "{} in / {} out · ${:.4} · ",
            compact_count(state.total_input_tokens),
            compact_count(state.total_output_tokens),
            state.total_cost
        )
    };
    f_right.push_styled(&theme.dim, &usage_label);
    f_right.push_clickable(&theme.accent, "/help", ClickAction::OpenHelp);

    if let Some(sb) = session.try_sandbox_config() {
        let (sb_label, sb_color) = match (sb.policy, sb.network) {
            (mehh_sandbox::SandboxPolicy::ReadOnly, mehh_sandbox::NetworkMode::Off) => {
                ("[sb:ro]", &theme.accent)
            }
            (mehh_sandbox::SandboxPolicy::ReadOnly, _) => ("[sb:ro+net]", &theme.warning),
            (mehh_sandbox::SandboxPolicy::WorkspaceWrite, mehh_sandbox::NetworkMode::Off) => {
                ("[sb:ws]", &theme.dim)
            }
            (mehh_sandbox::SandboxPolicy::WorkspaceWrite, _) => ("[sb:ws+net]", &theme.warning),
            (mehh_sandbox::SandboxPolicy::DangerFullAccess, _) => ("[sb:full]", &theme.warning),
        };
        let badge_w = mehh_tui::visible_width(sb_label);
        if f_left.col + 3 + badge_w + f_right.col + 2 <= width {
            f_left.push_styled(&theme.dim, " · ");
            f_left.push_clickable(sb_color, sb_label, ClickAction::OpenSandboxStatus);
        }
    }

    vec![left_right_rendered(f_left, f_right, width)]
}

fn render_busy_and_queue_lines(
    state: &InteractiveState,
    session: &AgentSession,
    width: usize,
) -> (Vec<RenderedLine>, Option<RenderedLine>) {
    let theme = &state.theme;
    let mut busy_lines = Vec::new();
    if state.is_busy {
        let spinner = mehh_tui::BRAILLE_FRAMES[state.loader.frame % mehh_tui::BRAILLE_FRAMES.len()];
        let now = std::time::Instant::now();
        let started = *state.turn_started_at.lock().unwrap_or_else(|e| e.into_inner());
        let completed = *state.turn_completed_at.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = elapsed_label(started.or(completed), completed.unwrap_or(now));
        let clean_label = mehh_tui::sanitize_terminal_text_cow(&state.loader.label, false);
        let loader_line = format!(
            "{} {} {} · Esc to cancel",
            theme.fg(&theme.accent, spinner),
            theme.fg(&theme.text, &clean_label),
            theme.fg(&theme.dim, &elapsed)
        );
        busy_lines = wrap_text_with_ansi(&loader_line, width)
            .into_iter()
            .map(RenderedLine::plain)
            .collect();
    }
    if let Some(ref st) = state.status {
        let clean_st = mehh_tui::sanitize_terminal_text_cow(st, false);
        busy_lines.push(RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.warning, &clean_st)),
            width,
            "...",
            false,
        )));
    }
    if let Some(ref disc) = state.discovery_status {
        let clean_disc = mehh_tui::sanitize_terminal_text_cow(disc, false);
        busy_lines.push(RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.accent, &clean_disc)),
            width,
            "...",
            false,
        )));
    } else if state.mcp_connecting && !state.is_busy {
        busy_lines.push(RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.accent, "Connecting MCP servers...")),
            width,
            "...",
            false,
        )));
    }

    if !state.pending_images.is_empty() {
        let count = state.pending_images.len();
        let kb = state.pending_images_bytes().div_ceil(1024);
        let plural = if count == 1 { "" } else { "s" };
        let label = format!(
            "{count} image{plural} attached ({kb} KB) • Enter to send, Backspace/Ctrl+U on empty to remove"
        );
        busy_lines.push(RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.accent, &label)),
            width,
            "...",
            false,
        )));
    }

    // Queue counters are pills: print only the queues that actually hold messages.
    let steering = session.pending_steering_count();
    let follow_up = session.pending_follow_up_count();
    let mut queued = Vec::new();
    if steering > 0 {
        queued.push(format!("steering: {steering}"));
    }
    if follow_up > 0 {
        queued.push(format!("follow-up: {follow_up}"));
    }
    let queue_line = (!queued.is_empty()).then(|| {
        RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.dim, &queued.join(" • "))),
            width,
            "...",
            false,
        ))
    });

    (busy_lines, queue_line)
}

fn render_tool_approval_preview(
    pending: &PendingApproval,
    width: usize,
    non_pill_budget: usize,
    choices_floor: usize,
    theme: &Theme,
) -> Vec<String> {
    let preview_budget_rows = non_pill_budget.saturating_sub(choices_floor.min(non_pill_budget));
    if preview_budget_rows < 3 {
        return Vec::new();
    }
    let inner_preview_max = preview_budget_rows - 2;
    let clean_tool = mehh_tui::sanitize_terminal_text_cow(&pending.tool_name, false);
    let clean_reason = mehh_tui::sanitize_terminal_text_cow(&pending.reason, true);
    let wrap_w = width.saturating_sub(4).max(1);
    let mut detail_lines = Vec::with_capacity(inner_preview_max);
    detail_lines.push(truncate_to_width(
        &format!(
            "{}  {}",
            theme.fg(&theme.accent, "tool"),
            theme.fg(&theme.text, &clean_tool),
        ),
        wrap_w,
        "...",
        false,
    ));
    if inner_preview_max >= 2 {
        let reason_styled = theme.fg(&theme.muted, &clean_reason);
        if inner_preview_max == 2 || pending.preview.is_some() {
            detail_lines.push(truncate_to_width(&reason_styled, wrap_w, "...", false));
        } else {
            for rl in wrap_text_with_ansi(&reason_styled, wrap_w) {
                if detail_lines.len() >= inner_preview_max {
                    break;
                }
                detail_lines.push(rl);
            }
        }
    }
    if inner_preview_max >= 3 {
        if let Some(ref preview) = pending.preview {
            let clean_preview = mehh_tui::sanitize_terminal_text_cow(preview, true);
            let cmd_budget = (inner_preview_max - detail_lines.len()).clamp(1, 6);
            let max_wrap_collect = 256usize;
            let mut wrapped: Vec<String> = Vec::with_capacity(cmd_budget + 8);
            let mut total_lines = 0usize;
            let mut raw_iter = clean_preview.lines();
            while let Some(line) = raw_iter.next() {
                let wlines = wrap_text_with_ansi(line, wrap_w);
                total_lines += wlines.len();
                if wrapped.len() < max_wrap_collect {
                    let room = max_wrap_collect - wrapped.len();
                    wrapped.extend(wlines.into_iter().take(room));
                } else {
                    total_lines += raw_iter.count();
                    break;
                }
            }
            if total_lines <= cmd_budget {
                detail_lines.extend(wrapped);
            } else if cmd_budget >= 2 {
                let shown = cmd_budget - 1;
                let hidden = total_lines - shown;
                detail_lines.extend(wrapped.into_iter().take(shown));
                detail_lines.push(truncate_to_width(
                    &format!("… (+{hidden} more lines)"),
                    wrap_w,
                    "...",
                    false,
                ));
            } else if let Some(first) = wrapped.into_iter().next() {
                let hidden = total_lines.saturating_sub(1);
                detail_lines.push(truncate_to_width(
                    &format!("{first} … (+{hidden} more lines)"),
                    wrap_w,
                    "...",
                    false,
                ));
            }
        }
    }
    let panel = BorderedBox::new(Box::new(mehh_tui::RawLines {
        lines: detail_lines,
    }))
    .with_title("Command preview · verify before approving")
    .with_style(BorderStyle::Rounded)
    .with_border_color(&theme.warning)
    .with_title_color(&theme.warning);
    panel.render(width)
}

fn render_connect_input_modal(
    state: &InteractiveState,
    width: usize,
    inner_modal_budget: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let input_state = state.connect_input.as_ref();
    let (title, field_label, placeholder) = match input_state.map(|i| &i.kind) {
        Some(ConnectInputKind::ApiKey { display_name, .. }) => (
            format!(
                "Connect {} · API Key",
                mehh_tui::sanitize_terminal_text_cow(display_name, false)
            ),
            "API Key:",
            "Paste or type your API key...",
        ),
        Some(ConnectInputKind::CustomProviderId) => (
            "Custom Provider · Step 1/3".to_string(),
            "Provider ID:",
            "e.g. ollama, vllm, lmstudio",
        ),
        Some(ConnectInputKind::CustomBaseUrl { provider_id }) => (
            format!(
                "Custom Provider ({}) · Step 2/3",
                mehh_tui::sanitize_terminal_text_cow(provider_id, false)
            ),
            "Base URL:",
            "e.g. http://localhost:11434/v1",
        ),
        Some(ConnectInputKind::CustomApiKey { provider_id, .. }) => (
            format!(
                "Custom Provider ({}) · Step 3/3",
                mehh_tui::sanitize_terminal_text_cow(provider_id, false)
            ),
            "API Key (optional):",
            "Leave blank for keyless local endpoint",
        ),
        None => (
            "Connect Provider".to_string(),
            "Input:",
            "Type value...",
        ),
    };
    let display_val = if let Some(inp) = input_state {
        if inp.value.is_empty() {
            theme.fg(&theme.dim, &format!("{placeholder}▌"))
        } else if inp.masked {
            let count = inp.value.chars().count().min(48);
            theme.fg(&theme.text, &format!("{}▌", "•".repeat(count)))
        } else {
            let clean_val = mehh_tui::sanitize_terminal_text_cow(&inp.value, false);
            theme.fg(&theme.text, &format!("{clean_val}▌"))
        }
    } else {
        theme.fg(&theme.dim, "▌")
    };
    let inner_w = width.saturating_sub(4).max(1);
    let mut body_lines = Vec::with_capacity(6);
    body_lines.push(truncate_to_width(
        &theme.fg(&theme.muted, field_label),
        inner_w,
        "...",
        false,
    ));
    if inner_modal_budget >= 2 {
        body_lines.push(truncate_to_width(
            &format!("  {display_val}"),
            inner_w,
            "...",
            false,
        ));
    }
    if let Some(err) = input_state.and_then(|i| i.error.as_deref()) {
        let clean_err = mehh_tui::sanitize_terminal_text_cow(err, false);
        let err_line = truncate_to_width(
            &theme.fg(&theme.error, &format!("✗ {clean_err}")),
            inner_w,
            "...",
            false,
        );
        if body_lines.len() + 2 <= inner_modal_budget {
            body_lines.push(String::new());
            body_lines.push(err_line);
        } else if body_lines.len() < inner_modal_budget {
            body_lines.push(err_line);
        }
    }
    if body_lines.len() + 2 <= inner_modal_budget {
        body_lines.push(String::new());
        body_lines.push(truncate_to_width(
            &theme.fg(
                &theme.dim,
                "Paste or type · Enter Confirm · Ctrl+U Clear · Esc Back",
            ),
            inner_w,
            "...",
            false,
        ));
    }
    let boxed = BorderedBox::new(Box::new(mehh_tui::RawLines { lines: body_lines }))
        .with_title(title)
        .with_style(BorderStyle::Rounded)
        .with_border_color(&theme.border_accent)
        .with_title_color(&theme.text);
    boxed.render(width).into_iter().map(RenderedLine::plain).collect()
}

fn render_selector_modal(
    selector: &Selector,
    width: usize,
    inner_modal_budget: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let title = match selector.kind {
        SelectorKind::Model => "Select Model",
        SelectorKind::Mode => "Permission Mode",
        SelectorKind::Thinking => "Thinking Effort",
        SelectorKind::Theme => "Color Theme · live preview",
        SelectorKind::Tree => "Session Branches",
        SelectorKind::Resume => "Sessions",
        SelectorKind::Settings => "Settings",
        SelectorKind::Login => "Connect Provider",
        SelectorKind::ConnectMethod => "Connection Method",
        SelectorKind::ConnectInput => "Connect Provider",
        SelectorKind::ToolApproval => {
            "Tool Approval Required (y/Enter: allow · a: session · A: always · n/Esc: deny)"
        }
    };
    let selector_border = if selector.kind == SelectorKind::ToolApproval {
        &theme.warning
    } else {
        &theme.border_accent
    };
    let show_search = selector.kind != SelectorKind::ToolApproval
        && selector.kind != SelectorKind::ConnectMethod
        && inner_modal_budget >= 3;
    let footer_hint = if !show_search || selector.kind == SelectorKind::Settings {
        None
    } else if !selector.list.filter.is_empty() {
        Some("↑↓ Move · Enter Select · Backspace · Esc Clear filter")
    } else if selector.kind == SelectorKind::Theme {
        Some("↑↓ Preview · Enter Apply · Type to filter · Esc Cancel")
    } else {
        Some("↑↓ Move · Enter Select · Type to filter · Esc Close")
    };

    let search_rows = usize::from(show_search) * 2;
    let footer_hint = if inner_modal_budget >= search_rows + 3 {
        footer_hint
    } else {
        None
    };
    let inner_width = width.saturating_sub(2);
    let mut row_actions: Vec<(usize, ClickAction)> = Vec::new();
    let body_start_row = 1 + search_rows;

    let (shown, total, body): (usize, usize, Box<dyn Component>) =
        if selector.kind == SelectorKind::Settings {
            if let Some(ref sl) = selector.settings_list {
                let max_h = Some(inner_modal_budget.saturating_sub(search_rows).max(1));
                let (settings_lines, row_map, shown) =
                    sl.render_with_row_map_themed(inner_width, theme, max_h);
                let total = sl.items.len();
                for (i, mapping) in row_map.into_iter().enumerate() {
                    if let Some((filtered_idx, setting_id)) = mapping {
                        row_actions.push((
                            body_start_row + i,
                            ClickAction::ClickSettingsRow {
                                filtered_idx,
                                setting_id,
                            },
                        ));
                    }
                }
                (shown, total, Box::new(mehh_tui::RawLines { lines: settings_lines }))
            } else {
                let filtered = selector.list.filtered_indices();
                let shown = filtered.len();
                let total = selector.list.items.len();
                let max_vis = selector
                    .list
                    .max_visible
                    .min(inner_modal_budget.saturating_sub(search_rows).max(1));
                let (list_lines, vis_start, vis_end) = selector.list.render_with_filtered(
                    inner_width,
                    theme,
                    max_vis,
                    &filtered,
                );
                for (i, pos) in (vis_start..vis_end).enumerate() {
                    row_actions.push((
                        body_start_row + i,
                        ClickAction::ClickSettingsRow {
                            filtered_idx: pos,
                            setting_id: selector.list.items[filtered[pos]].id.clone(),
                        },
                    ));
                }
                (shown, total, Box::new(mehh_tui::RawLines { lines: list_lines }))
            }
        } else {
            let filtered = selector.list.filtered_indices();
            let shown = filtered.len();
            let total = selector.list.items.len();
            let overhead = search_rows + usize::from(footer_hint.is_some()) * 2;
            let cap = if show_search {
                inner_modal_budget.saturating_sub(overhead).clamp(1, 10)
            } else {
                inner_modal_budget.saturating_sub(overhead).max(1)
            };
            let max_vis = selector.list.max_visible.min(cap);
            let (list_lines, vis_start, vis_end) =
                selector.list.render_with_filtered(inner_width, theme, max_vis, &filtered);
            for (i, pos) in (vis_start..vis_end).enumerate() {
                let action = if selector.kind == SelectorKind::ToolApproval {
                    ClickAction::ApproveToolChoice(
                        selector.list.items[filtered[pos]].id.clone(),
                    )
                } else {
                    ClickAction::SelectModalRow(pos)
                };
                row_actions.push((body_start_row + i, action));
            }
            (shown, total, Box::new(mehh_tui::RawLines { lines: list_lines }))
        };

    let modal = ModalPanel {
        search_bar: show_search.then_some((selector.list.filter.as_str(), shown, total)),
        body,
        footer_hint,
        max_height: Some(inner_modal_budget),
        theme,
    };
    let boxed = BorderedBox::new(Box::new(mehh_tui::RawLines {
        lines: modal.render_inner(inner_width),
    }))
        .with_title(title)
        .with_style(BorderStyle::Rounded)
        .with_border_color(selector_border)
        .with_title_color(&theme.text);
    let rendered_box = boxed.render(width);
    let mut box_rows: Vec<RenderedLine> =
        rendered_box.into_iter().map(RenderedLine::plain).collect();
    let col_end = width.saturating_sub(1);
    let search_chrome = if show_search { search_rows } else { 0 };
    let hint_chrome = usize::from(footer_hint.is_some()) * 2;
    let total_chrome = search_chrome + hint_chrome;
    let max_body_rows = if total_chrome >= inner_modal_budget {
        inner_modal_budget.saturating_sub(search_chrome)
    } else {
        inner_modal_budget.saturating_sub(total_chrome)
    };
    for (rel_row, action) in row_actions {
        if rel_row < body_start_row + max_body_rows
            && rel_row + 1 < box_rows.len()
            && col_end > 1
        {
            box_rows[rel_row]
                .regions
                .push((1, col_end, action));
        }
    }
    box_rows
}

fn render_prompt_dock(
    state: &InteractiveState,
    editor: &Editor,
    width: usize,
    height: usize,
    non_pill_budget: usize,
    busy_lines: Vec<RenderedLine>,
    queue_line: Option<RenderedLine>,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    // Prompt dock has highest priority when no modal is open:
    // Dock > Autocomplete > Queue > Busy status.
    let inner_dock_w = width.saturating_sub(2);
    let dock_target = (height / 3).clamp(1, 8);
    let dock_inner_max = dock_target.min(non_pill_budget.saturating_sub(2).max(1));
    let mut dock_title = if state.is_busy {
        "Steer (Enter) · Follow-up (Alt+Enter) · Cancel (Esc)".to_string()
    } else {
        "Prompt".to_string()
    };
    if editor.lines.len() > 1 {
        dock_title.push_str(&format!(
            " · Ln {}/{}",
            editor.cursor_row + 1,
            editor.lines.len()
        ));
    }
    let dock_border = if state.is_busy {
        theme.warning.as_str()
    } else {
        theme.border.as_str()
    };
    let dock_lines = editor.render_with_options(inner_dock_w, theme, dock_inner_max);
    let dock = BorderedBox::new(Box::new(mehh_tui::RawLines { lines: dock_lines }))
        .with_style(BorderStyle::Single)
        .with_border_color(dock_border)
        .with_title_color(theme.text.as_str())
        .with_title(dock_title);
    let dock_box: Vec<RenderedLine> = dock
        .render(width)
        .into_iter()
        .map(RenderedLine::plain)
        .collect();

    let mut rem = non_pill_budget.saturating_sub(dock_box.len());
    let mut ac_box: Vec<RenderedLine> = Vec::new();
    if rem >= 3 {
        if let Some(ref ac) = editor.autocomplete {
            let ac_max_vis = ac.max_visible.min((rem - 2).min(7));
            let filtered = ac.filtered_indices();
            let ac_total = filtered.len();
            let (ac_lines, vis_start, vis_end) =
                ac.render_with_filtered(inner_dock_w, theme, ac_max_vis, &filtered);
            if !ac_lines.is_empty() {
                let pos = if ac_total == 0 {
                    0
                } else {
                    ac.selected.min(ac_total - 1) + 1
                };
                let ac_title = if width >= 56 && ac_total > 0 {
                    format!("Suggestions ({pos}/{ac_total}) · ↑↓ Move · Tab/Enter Accept")
                } else if width >= 26 && ac_total > 0 {
                    format!("Suggestions ({pos}/{ac_total})")
                } else {
                    "Suggestions".to_string()
                };
                let panel = BorderedBox::new(Box::new(mehh_tui::RawLines { lines: ac_lines }))
                    .with_title(ac_title)
                    .with_style(BorderStyle::Single)
                    .with_border_color(theme.border_accent.as_str())
                    .with_title_color(theme.text.as_str());
                ac_box = panel
                    .render(width)
                    .into_iter()
                    .map(RenderedLine::plain)
                    .collect();
                let col_end = width.saturating_sub(1);
                for (i, pos) in (vis_start..vis_end).enumerate() {
                    let rel_row = 1 + i;
                    if rel_row + 1 < ac_box.len() && col_end > 1 {
                        ac_box[rel_row]
                            .regions
                            .push((1, col_end, ClickAction::SelectAutocompleteRow(pos)));
                    }
                }
                rem = rem.saturating_sub(ac_box.len());
            }
        } else if let Some(ref status) = editor.autocomplete_status {
            let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
            ac_box.push(RenderedLine::plain(truncate_to_width(
                &format!("  {}", theme.fg(&theme.dim, &clean_status)),
                width,
                "...",
                false,
            )));
            rem = rem.saturating_sub(1);
        }
    }

    let mut fitted_busy = Vec::new();
    for bl in busy_lines {
        if rem == 0 {
            break;
        }
        fitted_busy.push(bl);
        rem -= 1;
    }
    let fitted_queue = queue_line.filter(|_| rem > 0);

    let mut bottom_lines = Vec::new();
    bottom_lines.extend(fitted_busy);
    if let Some(q_line) = fitted_queue {
        bottom_lines.push(q_line);
    }
    bottom_lines.extend(ac_box);
    bottom_lines.extend(dock_box);
    bottom_lines
}

fn render_bottom_modal_or_dock(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
    fixed_chrome: usize,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    // 3. Bottom controls — allocate height budgets before rendering so borders and primary actions never tear.
    let (busy_lines, queue_line) = render_busy_and_queue_lines(state, session, width);

    let has_tool_approval_early = state.has_tool_approval();
    let min_transcript = if !state.items.is_empty() && height >= fixed_chrome + 4 {
        1
    } else {
        0
    };
    let max_bottom = height.saturating_sub(fixed_chrome + min_transcript);
    let scroll_pill_reserve = usize::from(
        state.scroll_offset > 0 && !state.items.is_empty() && max_bottom > 3,
    );
    let non_pill_budget = max_bottom.saturating_sub(scroll_pill_reserve).max(1);

    if let Some(ref selector) = state.selector {
        let mut bottom_lines: Vec<RenderedLine> = Vec::new();
        let mut preview_lines: Vec<String> = Vec::new();
        let choices_floor = if selector.kind == SelectorKind::ToolApproval {
            selector.list.filtered_indices().len().clamp(1, 2) + 2
        } else {
            0
        };
        if selector.kind == SelectorKind::ToolApproval {
            if let Some(ref pending) = state.pending_approval {
                preview_lines = render_tool_approval_preview(
                    pending,
                    width,
                    non_pill_budget,
                    choices_floor,
                    theme,
                );
            }
        }

        let optional_status_rows = if has_tool_approval_early {
            0
        } else {
            busy_lines.len() + usize::from(queue_line.is_some())
        };
        let modal_budget = if !has_tool_approval_early
            && non_pill_budget >= optional_status_rows + 5
        {
            non_pill_budget - optional_status_rows
        } else if selector.kind == SelectorKind::ToolApproval {
            non_pill_budget.saturating_sub(preview_lines.len()).max(1)
        } else {
            non_pill_budget
        };
        let inner_modal_budget = modal_budget.saturating_sub(2).max(1);
        bottom_lines.extend(preview_lines.into_iter().map(RenderedLine::plain));

        if selector.kind == SelectorKind::ConnectInput {
            bottom_lines.extend(render_connect_input_modal(
                state,
                width,
                inner_modal_budget,
                theme,
            ));
        } else {
            bottom_lines.extend(render_selector_modal(
                selector,
                width,
                inner_modal_budget,
                theme,
            ));
        }

        for bl in busy_lines {
            if bottom_lines.len() >= non_pill_budget {
                break;
            }
            bottom_lines.push(bl);
        }
        if let Some(q_line) = queue_line {
            if bottom_lines.len() < non_pill_budget {
                bottom_lines.push(q_line);
            }
        }
        bottom_lines
    } else {
        render_prompt_dock(
            state,
            editor,
            width,
            height,
            non_pill_budget,
            busy_lines,
            queue_line,
        )
    }
}

fn push_entry_segments(
    entry: &super::state::CachedTranscriptEntry,
    blank_sep: &Arc<[String]>,
    segments: &mut Vec<Arc<[String]>>,
) -> usize {
    let mut count = 0usize;
    if !entry.lines.is_empty() {
        count += entry.lines.len();
        segments.push(Arc::clone(&entry.lines));
        return count;
    }
    if !entry.thinking_lines.is_empty() {
        count += entry.thinking_lines.len();
        segments.push(Arc::clone(&entry.thinking_lines));
    }
    if !entry.text_prefix_lines.is_empty() {
        count += entry.text_prefix_lines.len();
        segments.push(Arc::clone(&entry.text_prefix_lines));
    }
    if entry.text_needs_sep {
        count += 1;
        segments.push(Arc::clone(blank_sep));
    }
    if !entry.text_tail_lines.is_empty() {
        count += entry.text_tail_lines.len();
        segments.push(Arc::clone(&entry.text_tail_lines));
    }
    count
}

fn render_tool_call_diff_lines(
    diff_str: &str,
    transcript_width: usize,
    theme: &Theme,
    item_lines: &mut Vec<String>,
) {
    let clean_diff = mehh_tui::sanitize_terminal_text_cow(diff_str, true);
    let (visible, hidden) = diff_visible_lines(&clean_diff);
    let diff_inner_w = transcript_width.saturating_sub(4).max(1);
    for line in visible {
        let line_expanded = expand_tabs_cow(line);
        let (color, bg): (&str, &str) =
            if line_expanded.starts_with('+') && !line_expanded.starts_with("+++") {
                (theme.tool_success.as_str(), theme.diff_add_bg.as_str())
            } else if line_expanded.starts_with('-') && !line_expanded.starts_with("---") {
                (theme.tool_error.as_str(), theme.diff_del_bg.as_str())
            } else if line_expanded.starts_with("@@") {
                (theme.accent.as_str(), "")
            } else {
                (theme.dim.as_str(), "")
            };
        let colorized = format!("{color}{bg}{line_expanded}");
        for wrapped in wrap_text_with_ansi(&colorized, diff_inner_w) {
            if bg.is_empty() {
                item_lines.push(format!("    {wrapped}{}", theme.reset()));
            } else {
                let body_w = mehh_tui::visible_width(&wrapped);
                let pad = transcript_width.saturating_sub(4 + body_w);
                let mut row = String::with_capacity(
                    4 + bg.len() * 2 + wrapped.len() + pad + 8,
                );
                row.push_str(bg);
                row.push_str("    ");
                row.push_str(&wrapped);
                if pad > 0 {
                    row.push_str(bg);
                    row.extend(std::iter::repeat_n(' ', pad));
                }
                row.push_str(theme.reset());
                item_lines.push(row);
            }
        }
    }
    if hidden > 0 {
        item_lines.push(format!(
            "    {}",
            theme.fg(&theme.dim, &format!("… (+{hidden} more lines)"))
        ));
    }
}

fn render_transcript_segments(
    state: &InteractiveState,
    transcript_width: usize,
    hide_thinking: bool,
) -> (Vec<Arc<[String]>>, usize) {
    let theme = &state.theme;
    // 4. Transcript — store cached Arc<[String]> segments and materialize only
    //    visible viewport lines so off-screen history does not clone strings every tick.
    let mut segments: Vec<Arc<[String]>> = Vec::with_capacity(state.items.len().saturating_mul(2));
    let mut total_transcript_lines = 0usize;
    let blank_sep: Arc<[String]> = Arc::from([String::new()]);
    let thinking_elapsed_map = mehh_ai::lock_recover(&state.thinking_elapsed);
    let turn_started = *mehh_ai::lock_recover(&state.turn_started_at);
    let turn_completed = *mehh_ai::lock_recover(&state.turn_completed_at);
    let live_elapsed_ms = match (turn_started, turn_completed) {
        (Some(s), None) => Some(s.elapsed().as_millis() as u64),
        (Some(s), Some(c)) => Some(c.saturating_duration_since(s).as_millis() as u64),
        (None, _) => None,
    };
    let mut cache = mehh_ai::lock_recover(&state.transcript_cache);
    if cache.len() > state.items.len() {
        cache.truncate(state.items.len());
    } else if cache.len() < state.items.len() {
        cache.resize_with(state.items.len(), || None);
    }
    let theme_name_hash = hash_theme_name(&theme.name);
    let is_animating_status = |s: &str, err: bool| !err && !is_terminal_tool_status(s);
    let last_user_idx = state
        .items
        .iter()
        .rposition(|i| matches!(i, TranscriptItem::User(_)));
    let last_assistant_idx = state
        .items
        .iter()
        .rposition(|i| matches!(i, TranscriptItem::Assistant { .. }))
        .filter(|&a_idx| last_user_idx.is_none_or(|u_idx| a_idx > u_idx));

    for (item_idx, item) in state.items.iter().enumerate() {
        // Breathing room between turns; the transcript is a timeline, not a log dump.
        if item_idx > 0 {
            segments.push(Arc::clone(&blank_sep));
            total_transcript_lines += 1;
        }
        let is_current_item = state.is_busy && item_idx + 1 == state.items.len();
        let allow_live_elapsed = Some(item_idx) == last_assistant_idx;
        let thinking_elapsed_opt = thinking_elapsed_map.get(&item_idx).copied();
        let is_thinking_active = matches!(
            item,
            TranscriptItem::Assistant { text, .. }
            if is_current_item && text.is_empty() && thinking_elapsed_opt.is_none()
        );
        let needs_frame = match item {
            TranscriptItem::Assistant { thinking, .. } => {
                is_thinking_active && !thinking.is_empty() && !hide_thinking && !state.thinking_expanded
            }
            TranscriptItem::ToolCall {
                status, is_error, ..
            } => is_animating_status(status, *is_error),
            TranscriptItem::Subagent {
                status,
                is_error,
                children,
                ..
            } => {
                is_animating_status(status, *is_error)
                    || children
                        .iter()
                        .any(|r| is_animating_status(&r.status, false))
            }
            _ => false,
        };
        let shows_collapsed_elapsed = matches!(
            item,
            TranscriptItem::Assistant { thinking, .. }
            if !thinking.is_empty() && !hide_thinking && !state.thinking_expanded && !is_thinking_active
        );
        let raw_elapsed_ms = if shows_collapsed_elapsed {
            thinking_elapsed_opt
                .or_else(|| allow_live_elapsed.then_some(live_elapsed_ms).flatten())
        } else {
            None
        };
        let effective_elapsed_tenths = raw_elapsed_ms
            .map_or(0, |ms| ((ms as f64 / 1000.0) * 10.0).round() as u64);
        let flags = (hide_thinking as u8)
            | ((state.thinking_expanded as u8) << 1)
            | ((is_thinking_active as u8) << 2)
            | ((is_current_item as u8) << 3);
        let frame_key = if needs_frame { state.loader.frame } else { 0 };
        let item_rev = state.items.revision_of(item_idx);
        if let Some(rev) = item_rev {
            if let Some(ref entry) = cache[item_idx] {
                if entry.width == transcript_width
                    && entry.flags == flags
                    && entry.frame == frame_key
                    && entry.thinking_elapsed == effective_elapsed_tenths
                    && entry.theme_name_hash == theme_name_hash
                    && entry.theme_generation == state.theme_generation
                    && entry.item_rev == Some(rev)
                {
                    total_transcript_lines += push_entry_segments(entry, &blank_sep, &mut segments);
                    continue;
                }
            }
        }
        let skip_text_hash = is_current_item
            && item_rev.is_some()
            && cache[item_idx].as_ref().is_none_or(|e| e.item_rev != item_rev);
        let (pre_thinking_hash, pre_text_hash, item_hash) = match item {
            TranscriptItem::Assistant { thinking, text } => {
                let th = if thinking.is_empty() {
                    [0u8; 16]
                } else {
                    hash_str_128(thinking)
                };
                if text.is_empty() {
                    let tx = [0u8; 16];
                    (th, Some(tx), Some(hash_assistant_item_from_parts(&th, &tx)))
                } else if skip_text_hash {
                    (th, None, None)
                } else {
                    let tx = hash_str_128(text);
                    (th, Some(tx), Some(hash_assistant_item_from_parts(&th, &tx)))
                }
            }
            _ => ([0u8; 16], None, Some(hash_transcript_item(item))),
        };
        if let Some(ref entry) = cache[item_idx] {
            if entry.width == transcript_width
                && entry.flags == flags
                && entry.frame == frame_key
                && entry.thinking_elapsed == effective_elapsed_tenths
                && entry.theme_name_hash == theme_name_hash
                && entry.theme_generation == state.theme_generation
                && matches!((entry.item_hash, item_hash), (Some(a), Some(b)) if a == b)
            {
                total_transcript_lines += push_entry_segments(entry, &blank_sep, &mut segments);
                continue;
            }
        }
        let mut thinking_hash = [0u8; 16];
        let mut thinking_lines: Arc<[String]> = Arc::from([]);
        let mut text_hash: Option<[u8; 16]> = None;
        let mut text_prefix_lines: Arc<[String]> = Arc::from([]);
        let mut text_needs_sep = false;
        let mut text_tail_lines: Arc<[String]> = Arc::from([]);
        let mut streaming_md: Option<super::state::StreamingMarkdownPrefix> = None;
        let mut item_lines = Vec::new();
        match item {
            TranscriptItem::User(text) => {
                item_lines.extend(render_user_turn(text, transcript_width, theme));
            }
            TranscriptItem::Assistant { thinking, text } => {
                let prev_entry = cache[item_idx].as_ref();
                if !thinking.is_empty() && !hide_thinking {
                    thinking_hash = pre_thinking_hash;
                    let reuse_thinking = prev_entry.is_some_and(|prev| {
                        prev.width == transcript_width
                            && prev.flags == flags
                            && prev.frame == frame_key
                            && prev.thinking_elapsed == effective_elapsed_tenths
                            && prev.theme_name_hash == theme_name_hash
                            && prev.theme_generation == state.theme_generation
                            && prev.thinking_hash == thinking_hash
                    });
                    if reuse_thinking {
                        if let Some(prev) = prev_entry {
                            thinking_lines = Arc::clone(&prev.thinking_lines);
                        }
                    } else {
                        let clean_thinking = mehh_tui::sanitize_terminal_text_cow(thinking, true);
                        let preview = thinking_preview_frame(
                            &clean_thinking,
                            state.thinking_expanded,
                            is_thinking_active,
                            raw_elapsed_ms,
                            state.loader.frame,
                        );
                        let formatted = theme.fg(&theme.thinking_text, &preview);
                        let rendered_thinking = wrap_text_with_ansi(&formatted, transcript_width);
                        thinking_lines = Arc::from(rendered_thinking);
                    }
                }
                if !text.is_empty() {
                    text_hash = pre_text_hash;
                    let reuse_text = prev_entry.is_some_and(|prev| {
                        prev.width == transcript_width
                            && prev.theme_name_hash == theme_name_hash
                            && prev.theme_generation == state.theme_generation
                            && (matches!(
                                (prev.text_hash, text_hash),
                                (Some(a), Some(b)) if a == b
                            ) || (prev.item_rev.is_some() && prev.item_rev == item_rev))
                    });
                    if reuse_text {
                        if let Some(prev) = prev_entry {
                            text_prefix_lines = Arc::clone(&prev.text_prefix_lines);
                            text_needs_sep = prev.text_needs_sep;
                            text_tail_lines = Arc::clone(&prev.text_tail_lines);
                            streaming_md = prev.streaming_md.clone();
                        }
                    } else {
                        let clean_text = mehh_tui::sanitize_terminal_text_cow(text, true);
                        let trusted_append_only = item_rev.is_some_and(|rev| {
                            state.streaming_append_only == Some((item_idx, rev))
                        });
                        let (pfx, sep, tail, md_cache) = render_markdown_incremental_parts(
                            clean_text,
                            theme,
                            transcript_width,
                            prev_entry.and_then(|prev| prev.streaming_md.as_ref()),
                            state.theme_generation,
                            trusted_append_only,
                        );
                        text_prefix_lines = pfx;
                        text_needs_sep = sep;
                        text_tail_lines = tail;
                        streaming_md = md_cache;
                    }
                }
            }
            TranscriptItem::ToolCall {
                id: _id,
                name,
                status,
                is_error,
                args_summary,
                output_preview,
                diff,
                duration_ms,
            } => {
                let clean_name = mehh_tui::sanitize_terminal_text_cow(name, false);
                let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
                let clean_args = mehh_tui::sanitize_terminal_text_cow(args_summary, false);
                let sym = status_icon(status, *is_error, state.loader.frame, theme);
                let summary_part = if !clean_args.is_empty() {
                    format!(" {}", theme.fg(&theme.accent, &clean_args))
                } else {
                    String::new()
                };
                let status_part = if status == "completed" {
                    String::new()
                } else {
                    format!(" {}", theme.fg(&theme.dim, &clean_status))
                };
                let duration_part = tool_duration_label(*duration_ms);
                let formatted = format!(
                    "  {sym} {}{summary_part}{status_part}{duration_part}",
                    theme.fg(&theme.text, &clean_name)
                );
                item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));

                for line in output_preview {
                    let clean_line = mehh_tui::sanitize_terminal_text_cow(line, false);
                    let preview_line = format!("    {}", theme.fg(&theme.dim, &clean_line));
                    item_lines.extend(wrap_text_with_ansi(&preview_line, transcript_width));
                }

                if let Some(diff_str) = diff {
                    render_tool_call_diff_lines(diff_str, transcript_width, theme, &mut item_lines);
                }
            }
            TranscriptItem::Subagent {
                id: _id,
                mode,
                status,
                is_error,
                children,
            } => {
                let clean_mode = mehh_tui::sanitize_terminal_text_cow(mode, false);
                let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
                let sym = status_icon(status, *is_error, state.loader.frame, theme);
                let formatted = format!(
                    "  {sym} subagent {} {}",
                    theme.fg(&theme.accent, &clean_mode),
                    theme.fg(&theme.dim, &clean_status)
                );
                item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));

                for row in children {
                    let clean_label = mehh_tui::sanitize_terminal_text_cow(&row.label, false);
                    let clean_row_status =
                        mehh_tui::sanitize_terminal_text_cow(&row.status, false);
                    let clean_detail = mehh_tui::sanitize_terminal_text_cow(&row.detail, false);
                    let row_sym =
                        status_icon(&row.status, false, state.loader.frame, theme);
                    let mut row_line =
                        format!("    {row_sym} {}", theme.fg(&theme.text, &clean_label));
                    if row.label != row.status && !clean_row_status.is_empty() {
                        row_line.push_str(&format!(": {}", theme.fg(&theme.dim, &clean_row_status)));
                    }
                    // A finished tool row has detail == status ("completed");
                    // omit the redundant suffix instead of printing it twice.
                    if !clean_detail.is_empty() && row.detail != row.status {
                        row_line.push_str(&format!(" {}", theme.fg(&theme.dim, &clean_detail)));
                    }
                    item_lines.extend(wrap_text_with_ansi(&row_line, transcript_width));
                }
            }
            TranscriptItem::System(text) => {
                let severity = classify_system_severity(text);
                let color = match severity {
                    SystemSeverity::Error => &theme.error,
                    SystemSeverity::Warning => &theme.warning,
                    SystemSeverity::Success => &theme.success,
                    SystemSeverity::Info => &theme.dim,
                };
                let enriched = enrich_system_recovery_hint(text);
                let clean_text = mehh_tui::sanitize_terminal_text_cow(&enriched, true);
                for sub in clean_text.split('\n') {
                    let formatted = theme.fg(color, &format!("• {sub}"));
                    item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));
                }
            }
        }
        let entry = super::state::CachedTranscriptEntry {
            width: transcript_width,
            flags,
            frame: frame_key,
            thinking_elapsed: effective_elapsed_tenths,
            theme_name_hash,
            theme_generation: state.theme_generation,
            item_rev,
            item_hash,
            thinking_hash,
            thinking_lines,
            text_hash,
            text_prefix_lines,
            text_needs_sep,
            text_tail_lines,
            streaming_md,
            lines: Arc::from(item_lines),
        };
        total_transcript_lines += push_entry_segments(&entry, &blank_sep, &mut segments);
        cache[item_idx] = Some(entry);
    }

    (segments, total_transcript_lines)
}

struct FrameCompositionInput<'a> {
    state: &'a InteractiveState,
    width: usize,
    height: usize,
    transcript_width: usize,
    hide_thinking: bool,
    header_lines: Vec<RenderedLine>,
    bottom_lines: Vec<RenderedLine>,
    footer_lines: Vec<RenderedLine>,
    segments: &'a [Arc<[String]>],
    total_transcript_lines: usize,
}

fn push_chrome_lines(
    lines: Vec<RenderedLine>,
    frame: &mut Vec<String>,
    regions: &mut Vec<ClickRegion>,
    width: usize,
    has_modal: bool,
    has_dismissable_modal: bool,
) {
    for line in lines {
        let row = frame.len();
        if !has_modal {
            for (col_start, col_end, action) in line.regions {
                regions.push(ClickRegion {
                    row,
                    col_start,
                    col_end,
                    action,
                });
            }
        } else if has_dismissable_modal {
            regions.push(ClickRegion {
                row,
                col_start: 0,
                col_end: width,
                action: ClickAction::CloseModal,
            });
        }
        frame.push(line.text);
    }
}

fn compose_frame_with_regions(input: FrameCompositionInput<'_>) -> Vec<String> {
    let FrameCompositionInput {
        state,
        width,
        height,
        transcript_width,
        hide_thinking,
        header_lines,
        mut bottom_lines,
        footer_lines,
        segments,
        total_transcript_lines,
    } = input;
    let theme = &state.theme;

    let layout_sig = (width << 2)
        | (usize::from(state.thinking_expanded) << 1)
        | usize::from(hide_thinking);
    let prev_layout = state.last_render_layout.swap(layout_sig, Ordering::Relaxed);
    let prev_len = state.prev_transcript_len.load(Ordering::Relaxed);
    let growth = if prev_layout == usize::MAX || prev_layout != layout_sig {
        0
    } else {
        total_transcript_lines.saturating_sub(prev_len)
    };
    state
        .prev_transcript_len
        .store(total_transcript_lines, Ordering::Relaxed);
    let mut anchor = anchored_scroll_offset(
        state.scroll_anchor.load(Ordering::Relaxed),
        growth,
        state.scroll_offset,
    );
    let mut anchored = state.scroll_offset.saturating_add(anchor);

    let has_tool_approval = state.has_tool_approval();
    let has_modal = state.selector.is_some() || has_tool_approval;
    let has_dismissable_modal = state.selector.is_some() && !has_tool_approval;

    // 5. Fit transcript into remaining vertical space and compute scroll pill against exact available height.
    let avail_no_pill =
        height.saturating_sub(header_lines.len() + footer_lines.len() + bottom_lines.len());
    let show_scroll_pill = state.scroll_offset > 0
        && avail_no_pill >= 2
        && total_transcript_lines > avail_no_pill;
    let available_height = if show_scroll_pill {
        avail_no_pill - 1
    } else {
        avail_no_pill
    };

    if available_height > 0 {
        let max_scroll = total_transcript_lines.saturating_sub(available_height);
        if anchor > max_scroll {
            anchor = max_scroll;
            anchored = state.scroll_offset.saturating_add(anchor).min(max_scroll);
        }
    }
    state.scroll_anchor.store(anchor, Ordering::Relaxed);

    let scroll_pill_line: Option<RenderedLine> = if show_scroll_pill {
        let max_scroll = total_transcript_lines.saturating_sub(available_height);
        let pill = scroll_pill_text(anchored.min(max_scroll), max_scroll, anchor);
        let pill_line = truncate_to_width(
            &theme.fg(&theme.warning, &pill),
            width,
            "...",
            false,
        );
        let mut line = RenderedLine::plain(pill_line);
        if !has_modal {
            line = line.with_action(0, width, ClickAction::ScrollToBottom);
        } else if has_dismissable_modal {
            line = line.with_action(0, width, ClickAction::CloseModal);
        }
        Some(line)
    } else {
        None
    };

    let mut visible_transcript = if available_height == 0 {
        state.last_max_scroll.store(0, Ordering::Relaxed);
        Vec::new()
    } else if total_transcript_lines > available_height {
        let max_scroll = total_transcript_lines - available_height;
        state.last_max_scroll.store(max_scroll, Ordering::Relaxed);
        let offset = anchored.min(max_scroll);
        let end = total_transcript_lines - offset;
        let start = end.saturating_sub(available_height);
        slice_transcript_segments(segments, start, end)
    } else {
        state.last_max_scroll.store(0, Ordering::Relaxed);
        slice_transcript_segments(segments, 0, total_transcript_lines)
    };

    if total_transcript_lines > available_height && available_height > 0 && width > 1 {
        let shown = visible_transcript.len();
        let thumb_marker = theme.fg(&theme.accent, "┃");
        let track_marker = theme.fg(&theme.border_muted, "│");
        for (row, line) in visible_transcript.iter_mut().enumerate() {
            let marker = scrollbar_char(row, shown, total_transcript_lines, anchored);
            let colored = if marker == '┃' {
                &thumb_marker
            } else {
                &track_marker
            };
            let line_w = mehh_tui::visible_width(line);
            if line_w <= transcript_width {
                let pad = transcript_width - line_w;
                let reset = theme.reset();
                let needs_reset = !reset.is_empty()
                    && line.as_bytes().contains(&0x1b)
                    && !line.ends_with(reset);
                let mut out = String::with_capacity(
                    line.len() + usize::from(needs_reset) * 4 + pad + colored.len(),
                );
                out.push_str(line);
                if needs_reset {
                    out.push_str(reset);
                }
                out.extend(std::iter::repeat_n(' ', pad));
                out.push_str(colored);
                *line = out;
            } else {
                let base = mehh_tui::truncate_to_width_known(
                    line,
                    line_w,
                    transcript_width,
                    "...",
                    true,
                );
                let mut out = String::with_capacity(base.len() + colored.len());
                out.push_str(&base);
                out.push_str(colored);
                *line = out;
            }
        }
    }

    // Anchor the prompt dock and footer to the bottom row. Without this pad the
    // editor sits directly under the header and drifts down with every message.
    visible_transcript.resize_with(available_height, String::new);

    let mut frame = Vec::with_capacity(height);
    let mut regions = Vec::new();

    push_chrome_lines(
        header_lines,
        &mut frame,
        &mut regions,
        width,
        has_modal,
        has_dismissable_modal,
    );

    for line in visible_transcript {
        let row = frame.len();
        if has_dismissable_modal {
            regions.push(ClickRegion {
                row,
                col_start: 0,
                col_end: width,
                action: ClickAction::CloseModal,
            });
        }
        frame.push(line);
    }

    if let Some(pill) = scroll_pill_line {
        let row = frame.len();
        for (col_start, col_end, action) in pill.regions {
            regions.push(ClickRegion {
                row,
                col_start,
                col_end,
                action,
            });
        }
        frame.push(pill.text);
    }

    let max_bottom_rows = height.saturating_sub(frame.len() + footer_lines.len());
    if bottom_lines.len() > max_bottom_rows {
        bottom_lines.truncate(max_bottom_rows);
    }
    for bl in bottom_lines {
        let row = frame.len();
        for (col_start, col_end, action) in bl.regions {
            regions.push(ClickRegion {
                row,
                col_start,
                col_end,
                action,
            });
        }
        frame.push(bl.text);
    }

    push_chrome_lines(
        footer_lines,
        &mut frame,
        &mut regions,
        width,
        has_modal,
        has_dismissable_modal,
    );

    frame.truncate(height);
    regions.retain(|r| r.row < frame.len());
    *state.click_regions.lock().unwrap_or_else(|e| e.into_inner()) = regions;
    state
        .rendered_modal_generation
        .store(state.modal_generation, Ordering::Relaxed);
    state
        .rendered_autocomplete_generation
        .store(state.autocomplete_generation, Ordering::Relaxed);

    frame
}

/// Renders a full-screen frame with header, scrollable transcript tail, bottom controls/editor, and footer.
pub fn render_interactive_frame(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
) -> Vec<String> {
    let width = width.max(1);
    let height = height.max(1);
    let is_faux = session.model.provider.eq_ignore_ascii_case("faux");
    let no_provider = state.connected_provider_count == 0 && !is_faux;

    let header_lines = render_header(state, editor, session, width, height, no_provider);
    let footer_lines = render_footer(state, session, width);
    let fixed_chrome = header_lines.len() + footer_lines.len();
    let bottom_lines = render_bottom_modal_or_dock(state, editor, session, width, height, fixed_chrome);

    let transcript_width = if width > 1 { width - 1 } else { width.max(1) };
    let hide_thinking = session.settings.hide_thinking_block.unwrap_or(false);
    let (segments, total_transcript_lines) =
        render_transcript_segments(state, transcript_width, hide_thinking);

    compose_frame_with_regions(FrameCompositionInput {
        state,
        width,
        height,
        transcript_width,
        hide_thinking,
        header_lines,
        bottom_lines,
        footer_lines,
        segments: &segments,
        total_transcript_lines,
    })
}


/// Flushes queued terminal escape sequences (such as OSC 52 clipboard writes)
/// synchronously through the active `Terminal` between frames.
pub fn flush_pending_terminal_sequences(
    state: &mut InteractiveState,
    terminal: &mut dyn Terminal,
) -> std::io::Result<()> {
    if state.pending_terminal_sequences.is_empty() {
        return Ok(());
    }
    while let Some(seq) = state.pending_terminal_sequences.front() {
        terminal.write(seq)?;
        state.pending_terminal_sequences.pop_front();
    }
    terminal.flush()
}

/// Renders the current frame to the terminal.
///
/// `TuiRenderer` positions changed rows absolutely, so only changed rows are
/// rewritten. `reset()` is reserved for a resize, where the previous frame's
/// geometry is no longer a valid baseline.
pub(super) fn render_now(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    terminal: &mut dyn Terminal,
    renderer: &mut TuiRenderer,
) {
    let (c, r) = terminal.size();
    let lines = render_interactive_frame(state, editor, session, c as usize, r as usize);

    // The renderer positions changed rows absolutely, so no homing or reset is
    // needed here. A software cursor marks the input position.
    let _ = renderer.render_frame(&mut *terminal, lines, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionManager;
    use crate::settings::Settings;
    use mehh_ai::{FauxProvider, Model, ModelCost};

    fn make_render_test_session() -> (PathBuf, AgentSession) {
        let cwd = std::env::temp_dir().join(format!("mehh_render_unit_{}", uuid::Uuid::now_v7()));
        let _ = std::fs::create_dir_all(&cwd);
        let session_mgr = SessionManager::in_memory(&cwd);
        let faux = FauxProvider::new();
        let model = Model {
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            base_url: "http://localhost".to_string(),
            reasoning: true,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 100_000,
            max_tokens: 4096,
            headers: None,
            ..Default::default()
        };
        let session = AgentSession::new(
            cwd.clone(),
            model,
            Arc::new(faux),
            session_mgr,
            Settings::default(),
        );
        (cwd, session)
    }

    #[test]
    fn decomposed_frame_helpers_compose_identically_to_render_interactive_frame() {
        let (cwd, session) = make_render_test_session();
        let mut state = InteractiveState::new(Vec::new(), &Settings::default());
        state.items.push(TranscriptItem::User("hello".into()));
        state.items.push(TranscriptItem::Assistant {
            thinking: "pondering".into(),
            text: "world\n\nmore text".into(),
        });
        let mut editor = Editor::new();
        editor.set_text("draft");

        let width = 80usize;
        let height = 24usize;
        let header_lines = render_header(&state, &editor, &session, width, height, false);
        let footer_lines = render_footer(&state, &session, width);
        let fixed_chrome = header_lines.len() + footer_lines.len();
        let bottom_lines =
            render_bottom_modal_or_dock(&state, &editor, &session, width, height, fixed_chrome);
        let transcript_width = width - 1;
        let (segments, total_transcript_lines) =
            render_transcript_segments(&state, transcript_width, false);

        let composed = compose_frame_with_regions(FrameCompositionInput {
            state: &state,
            width,
            height,
            transcript_width,
            hide_thinking: false,
            header_lines,
            bottom_lines,
            footer_lines,
            segments: &segments,
            total_transcript_lines,
        });
        let expected = render_interactive_frame(&state, &editor, &session, width, height);
        assert_eq!(composed, expected);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}


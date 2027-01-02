use super::*;
use std::borrow::Cow;

mod dock;
pub(crate) mod inspector;
mod markdown;
pub(crate) mod mehhcat;
pub(crate) mod rail;
mod transcript;

use dock::render_bottom_modal_or_dock;
pub(crate) use markdown::{
    hash_assistant_item_from_parts, hash_str_128, hash_theme_name, hash_transcript_item,
    render_markdown_incremental_parts, IncrementalHasher128,
};
#[cfg(test)]
pub(crate) use markdown::{
    find_safe_markdown_split, find_safe_markdown_split_from, find_safe_markdown_split_with_html,
    render_markdown_incremental, render_markdown_incremental_streaming, SplitScanResult,
};
#[cfg(test)]
pub(crate) use rail::{collect_changed_files, render_side_rail, RAIL_WIDTH};
#[cfg(test)]
pub(crate) use transcript::{emphasize_change, render_tool_call_diff_lines};
use transcript::render_transcript_segments;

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

fn contains_http_status_token(text: &str, code: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == code)
}

fn enrich_system_recovery_hint(text: &str) -> Cow<'_, str> {
    if text.contains("/retry") {
        return Cow::Borrowed(text);
    }
    let lower = text.to_ascii_lowercase();
    if contains_http_status_token(text, "401")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("authentication failed")
    {
        return Cow::Owned(format!("{text}\nRun /connect or /login, then /retry"));
    }
    if contains_http_status_token(text, "429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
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

pub(super) fn parse_diff_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    if !line.starts_with("@@") {
        return None;
    }
    let mut parts = line.split_whitespace().skip(1);
    let parse_range = |tok: &str, prefix: char| -> Option<(usize, usize)> {
        let rest = tok.strip_prefix(prefix)?;
        match rest.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((rest.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = parse_range(parts.next()?, '-')?;
    let (new_start, new_count) = parse_range(parts.next()?, '+')?;
    Some((old_start, old_count, new_start, new_count))
}

pub(crate) fn diff_counts(diff: &str) -> (usize, usize) {
    let mut counts = (0, 0);
    let mut hunk: Option<(usize, usize)> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            hunk = None;
            continue;
        }
        if line.starts_with("@@") {
            hunk = parse_diff_hunk_header(line).map(|(_, old_rem, _, new_rem)| (old_rem, new_rem));
            continue;
        }
        if let Some((old_rem, new_rem)) = &mut hunk {
            if *old_rem > 0 || *new_rem > 0 {
                if line.starts_with('+') {
                    counts.0 += 1;
                    *new_rem = new_rem.saturating_sub(1);
                } else if line.starts_with('-') {
                    counts.1 += 1;
                    *old_rem = old_rem.saturating_sub(1);
                } else if line.starts_with(' ') {
                    *old_rem = old_rem.saturating_sub(1);
                    *new_rem = new_rem.saturating_sub(1);
                }
                continue;
            }
        }
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            hunk = None;
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++ ") {
            counts.0 += 1;
        }
        if line.starts_with('-') && !line.starts_with("--- ") {
            counts.1 += 1;
        }
    }
    counts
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
        let unit = if count == 1 { "line" } else { "lines" };
        format!("▸ Thought for {secs:.1}s ({count} {unit} · Ctrl+T to expand)")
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
    let Some(home) = mehh_ai::user_home_dir() else {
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

fn permission_badge(mode: mehh_coding_agent::tool_inspection::PermissionMode, theme: &Theme) -> String {
    use mehh_coding_agent::tool_inspection::PermissionMode;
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

pub(super) fn surface_bg(theme: &Theme) -> &str {
    // On `Ansi16`, dark RGB surfaces collapse to SGR 40 (solid black); keep chrome transparent there.
    if matches!(
        theme.color_profile,
        mehh_tui::ColorProfile::None | mehh_tui::ColorProfile::Ansi16
    ) {
        ""
    } else {
        theme.surface_elevated.as_str()
    }
}

#[derive(Clone, Copy)]
enum SgrBg {
    Unchanged,
    Surface,
    Inner,
    Cleared,
}

fn classify_sgr_bg(seq: &str, surface_bg: &str) -> SgrBg {
    if seq == surface_bg {
        return SgrBg::Surface;
    }
    let Some(params) = seq.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) else {
        return SgrBg::Unchanged;
    };
    if params.is_empty() {
        return SgrBg::Cleared;
    }
    let mut state = SgrBg::Unchanged;
    let mut parts = params.split(';');
    while let Some(part) = parts.next() {
        if part.is_empty() {
            state = SgrBg::Cleared;
            continue;
        }
        if part.starts_with("48:") {
            state = SgrBg::Inner;
            continue;
        }
        match part.parse::<u16>() {
            Ok(0) | Ok(49) => state = SgrBg::Cleared,
            Ok(38) | Ok(58) => match parts.next() {
                Some("5") => {
                    let _ = parts.next();
                }
                Some("2") => {
                    let _ = parts.next();
                    let _ = parts.next();
                    let _ = parts.next();
                }
                _ => {}
            },
            Ok(48) => {
                match parts.next() {
                    Some("5") => {
                        let _ = parts.next();
                    }
                    Some("2") => {
                        let _ = parts.next();
                        let _ = parts.next();
                        let _ = parts.next();
                    }
                    _ => {}
                }
                state = SgrBg::Inner;
            }
            Ok(40..=47) | Ok(100..=107) => state = SgrBg::Inner,
            _ => {}
        }
    }
    state
}

pub(super) fn paint_surface_row(line: &str, width: usize, bg: &str, reset: &str) -> String {
    let raw_w = mehh_tui::visible_width(line);
    let (fitted, body_w): (Cow<'_, str>, usize) = if raw_w > width
        || (raw_w == width && line.contains(mehh_tui::CURSOR_MARKER))
    {
        let clamped = mehh_tui::clamp_eol_cursor_marker(line, width);
        let w = mehh_tui::visible_width(&clamped);
        (clamped, w)
    } else {
        (Cow::Borrowed(line), raw_w)
    };
    if bg.is_empty() {
        return fitted.into_owned();
    }
    let pad = width.saturating_sub(body_w);
    let mut out = String::with_capacity(bg.len() * 2 + fitted.len() + pad + reset.len());
    out.push_str(bg);
    let mut surface_bg_active = true;
    let mut inner_bg_active = false;
    if !fitted.contains('\x1b') {
        out.push_str(&fitted);
    } else {
        let mut i = 0;
        while i < fitted.len() {
            let Some(rel_esc) = fitted[i..].find('\x1b') else {
                let rest = &fitted[i..];
                if !rest.is_empty() && !surface_bg_active && !inner_bg_active {
                    out.push_str(bg);
                    surface_bg_active = true;
                }
                out.push_str(rest);
                break;
            };
            if rel_esc > 0 {
                if !surface_bg_active && !inner_bg_active {
                    out.push_str(bg);
                    surface_bg_active = true;
                }
                out.push_str(&fitted[i..i + rel_esc]);
                i += rel_esc;
            }
            let code_len = mehh_tui::ansi_code_len(&fitted, i);
            if code_len == 0 {
                out.push('\x1b');
                i += 1;
                continue;
            }
            let seq = &fitted[i..i + code_len];
            out.push_str(seq);
            i += code_len;
            if seq.starts_with("\x1b[") && seq.ends_with('m') {
                match classify_sgr_bg(seq, bg) {
                    SgrBg::Unchanged => {}
                    SgrBg::Surface => {
                        surface_bg_active = true;
                        inner_bg_active = false;
                    }
                    SgrBg::Inner => {
                        surface_bg_active = false;
                        inner_bg_active = true;
                    }
                    SgrBg::Cleared => {
                        surface_bg_active = false;
                        inner_bg_active = false;
                    }
                }
            }
        }
    }
    if pad > 0 {
        if !surface_bg_active {
            out.push_str(bg);
        }
        out.extend(std::iter::repeat_n(' ', pad));
    }
    out.push_str(reset);
    out
}

pub(super) fn sandbox_badge<'a>(
    session: &AgentSession,
    theme: &'a Theme,
) -> Option<(&'static str, &'a str)> {
    let sb = session.try_sandbox_config()?;
    Some(match (sb.policy, sb.network) {
        (mehh_sandbox::SandboxPolicy::ReadOnly, mehh_sandbox::NetworkMode::Off) => {
            ("[sb:ro]", theme.accent.as_str())
        }
        (mehh_sandbox::SandboxPolicy::ReadOnly, _) => ("[sb:ro+net]", theme.warning.as_str()),
        (mehh_sandbox::SandboxPolicy::WorkspaceWrite, mehh_sandbox::NetworkMode::Off) => {
            ("[sb:ws]", theme.dim.as_str())
        }
        (mehh_sandbox::SandboxPolicy::WorkspaceWrite, _) => {
            ("[sb:ws+net]", theme.warning.as_str())
        }
        (mehh_sandbox::SandboxPolicy::DangerFullAccess, _) => {
            ("[sb:full]", theme.warning.as_str())
        }
    })
}

pub(super) struct ContextMetrics {
    pub ctx_tokens: u64,
    pub ctx_pct: u64,
    pub cost_label: String,
    pub turn_tps: Option<f64>,
}

pub(super) fn compute_context_metrics(
    state: &InteractiveState,
    session: &AgentSession,
) -> ContextMetrics {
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
    let cost_label = match session.cost_snapshot() {
        Some(cost) if cost.unpriced_calls > 0 || cost.incomplete_calls > 0 => {
            if cost.known_usd == 0.0 {
                "cost unknown".to_string()
            } else {
                format!("~${:.4}+", cost.known_usd)
            }
        }
        Some(cost) => format!("${:.4}", cost.known_usd),
        None => format!("${:.4}", state.total_cost),
    };
    let tokens = state
        .total_output_tokens
        .saturating_sub(state.turn_output_start);
    let turn_tps = if tokens > 0 {
        let start = *mehh_ai::lock_recover(&state.turn_started_at);
        let end = *mehh_ai::lock_recover(&state.turn_completed_at);
        match (start, end) {
            (Some(s), Some(e)) => {
                let secs = e.saturating_duration_since(s).as_secs_f64();
                (secs > 0.0).then_some(tokens as f64 / secs)
            }
            _ => None,
        }
    } else {
        None
    };
    ContextMetrics {
        ctx_tokens,
        ctx_pct,
        cost_label,
        turn_tps,
    }
}

struct PrioritySeg<'a> {
    priority: u8,
    color: &'a str,
    text: String,
    action: Option<ClickAction>,
}

/// Drops whole lower-priority segments instead of clipping mid-metric, emitting into `SpanLineBuilder`.
fn fit_priority_segments(
    segs: Vec<PrioritySeg<'_>>,
    sep: &str,
    sep_color: &str,
    max_width: usize,
) -> SpanLineBuilder {
    let sep_w = mehh_tui::visible_width(sep);
    let widths: Vec<usize> = segs.iter().map(|s| mehh_tui::visible_width(&s.text)).collect();
    let mut keep = vec![true; segs.len()];
    let total_width = |keep: &[bool]| -> usize {
        let mut w = 0usize;
        let mut any = false;
        for (idx, &on) in keep.iter().enumerate() {
            if !on {
                continue;
            }
            if any {
                w += sep_w;
            }
            w += widths[idx];
            any = true;
        }
        w
    };
    while total_width(&keep) > max_width {
        let Some((drop_idx, _)) = segs
            .iter()
            .enumerate()
            .filter(|(i, _)| keep[*i])
            .min_by_key(|(i, s)| (s.priority, std::cmp::Reverse(*i)))
        else {
            break;
        };
        keep[drop_idx] = false;
    }
    let mut builder = SpanLineBuilder::new();
    let mut first = true;
    for (idx, seg) in segs.into_iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        if !first && !sep.is_empty() {
            builder.push_styled(sep_color, sep);
        }
        if let Some(action) = seg.action {
            builder.push_clickable(seg.color, &seg.text, action);
        } else {
            builder.push_styled(seg.color, &seg.text);
        }
        first = false;
    }
    builder
}

pub(super) fn render_user_turn(text: &str, width: usize, theme: &Theme) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    if width == 1 {
        return vec![theme.fg(&theme.user_prefix, "▎")];
    }
    let clean = mehh_tui::sanitize_terminal_text_cow(text, true);
    let expanded = expand_tabs_cow(&clean);
    let inner = width.saturating_sub(4).max(1);
    let max_body_w = width.saturating_sub(2);
    wrap_text_with_ansi(&expanded, inner)
        .into_iter()
        .map(|line| {
            let line = if mehh_tui::visible_width(&line) > max_body_w {
                truncate_to_width(&line, max_body_w, "", false)
            } else {
                line
            };
            let body_w = mehh_tui::visible_width(&line);
            let pad = width.saturating_sub(2 + body_w);
            let mut row = String::with_capacity(
                theme.user_prefix.len()
                    + theme.user_bg.len()
                    + theme.text.len()
                    + line.len()
                    + pad
                    + 20,
            );
            row.push_str(&theme.user_prefix);
            row.push('▎');
            row.push_str(theme.reset());
            row.push_str(&theme.user_bg);
            row.push(' ');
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

pub(super) fn scroll_pill_text(offset: usize, max_scroll: usize, new_lines: usize) -> String {
    let pct = offset
        .min(max_scroll)
        .saturating_mul(100)
        .checked_div(max_scroll)
        .unwrap_or(100);
    format!("↑ Paused at {pct}% · +{new_lines} new lines · Ctrl+End to jump")
}

fn render_header(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
    no_provider: bool,
    rail_visible: bool,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    let onboarding = no_provider && state.items.is_empty() && !state.is_busy
        && state.selector.as_ref().is_some_and(|s| s.kind == SelectorKind::Login)
        && height >= 23;
    if width >= 52 && height >= 17 && (mehhcat::show_welcome(state, editor) || onboarding) {
        mehhcat::welcome(state, session, width, height, no_provider)
    } else {
        let sess_label = session
            .session()
            .session_name()
            .map(|n| {
                let clean_name = mehh_tui::sanitize_terminal_text_cow(&n, false);
                let truncated = mehh_tui::truncate_to_width(&clean_name, 16, "…", false);
                format!("{truncated} ▾")
            })
            .unwrap_or_else(|| "Sessions ▾".to_string());

        let mut left = SpanLineBuilder::new();
        let model_name = mehh_tui::sanitize_terminal_text_cow(&session.model.name, false);
        let model_provider = mehh_tui::sanitize_terminal_text_cow(&session.model.provider, false);
        if width >= 24 {
            let (face, color) = mehhcat::face(state);
            left.push_styled(color, face);
            left.push_plain(" ");
        }
        if width >= 36 {
            left.push_styled(&theme.accent, "mehh ");
        }
        let badge = permission_badge(effective_permission_mode(session), theme);
        let model_budget = width.saturating_sub(left.col + mehh_tui::visible_width(&badge) + 1);
        if no_provider {
            left.push_clickable(
                &theme.warning,
                if model_budget >= 21 { "No provider connected" } else { "/connect" },
                ClickAction::OpenConnectProvider,
            );
        } else {
            left.push_clickable(
                &theme.text,
                &truncate_to_width(&model_name, model_budget.min(32), "…", false),
                ClickAction::OpenModelPicker,
            );
            if width >= 98 && left.col + mehh_tui::visible_width(&model_provider) + 62 <= width {
                left.push_styled(&theme.dim, &format!(" ({model_provider})"));
            }
        }
        left.push_plain(" ");
        left.push_clickable_prestyled(&badge, ClickAction::OpenModePicker);

        let mut right = SpanLineBuilder::new();
        right.push_clickable(
            &theme.muted,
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
        if !rail_visible && left.col + right.col + 5 + mehh_tui::visible_width(&cwd_compact) <= width {
            right.push_styled(&theme.dim, &format!(" · {cwd_compact}"));
        }
        if left.col + 2 + right.col > width {
            right = SpanLineBuilder::new();
            if left.col + 12 <= width {
                right.push_clickable(&theme.muted, "/sessions", ClickAction::OpenSessionSwitcher);
            }
        }
        if !rail_visible {
            let active_count = crate::jobs::active_job_rows(state, session).len();
            if active_count > 0 && left.col + right.col + 12 <= width {
                let job_label = if active_count == 1 {
                    "[1 job]".to_string()
                } else {
                    format!("[{active_count} jobs]")
                };
                left.push_plain(" ");
                left.push_clickable(&theme.warning, &job_label, ClickAction::OpenJobs);
            }
        }

        let bg = surface_bg(theme);
        let paint_hdr = |mut built: RenderedLine| {
            if !bg.is_empty() {
                built.text = paint_surface_row(&built.text, width, bg, theme.reset());
            }
            built
        };

        if height <= 6 {
            vec![paint_hdr(left_right_rendered(left, right, width))]
        } else {
            let sep_line = if rail_visible {
                theme.fg(&theme.border_muted, &horizontal_rule(width))
            } else {
                let mut info = Vec::new();
                if let Some(branch) = &state.branch_label {
                    info.push(theme.fg(
                        &theme.muted,
                        &format!("git {}", truncate_to_width(branch, 24, "…", false)),
                    ));
                }
                let (add, del) = {
                    let summary = rail::analyze_turn_changes_cached(state, Some(&session.cwd));
                    if summary.has_undo {
                        (summary.active_add, summary.active_del)
                    } else {
                        state.turn_edits
                    }
                };
                if add + del > 0 {
                    info.push(format!(
                        "edits {} {}",
                        theme.fg(&theme.tool_success, &format!("+{add}")),
                        theme.fg(&theme.tool_error, &format!("−{del}"))
                    ));
                }
                if state.is_busy {
                    let n = session.subagent_control().list().len();
                    if n > 0 {
                        let unit = if n == 1 { "agent" } else { "agents" };
                        info.push(theme.fg(&theme.success, &format!("{n} {unit}")));
                    }
                }
                let tokens = state
                    .total_output_tokens
                    .saturating_sub(state.turn_output_start);
                if tokens > 0 {
                    let start = *mehh_ai::lock_recover(&state.turn_started_at);
                    let end = *mehh_ai::lock_recover(&state.turn_completed_at);
                    if let (Some(start), Some(end)) = (start, end) {
                        let seconds = end.saturating_duration_since(start).as_secs_f64();
                        if seconds > 0.0 {
                            info.push(theme.fg(
                                &theme.dim,
                                &format!("turn avg {:.1} tok/s", tokens as f64 / seconds),
                            ));
                        }
                    }
                }
                if info.is_empty() {
                    theme.fg(&theme.border_muted, &horizontal_rule(width))
                } else {
                    info.join("  ·  ")
                }
            };
            vec![
                paint_hdr(left_right_rendered(left, right, width)),
                RenderedLine::plain(truncate_to_width(&sep_line, width, "", false)),
            ]
        }
    }
}

fn render_footer(
    state: &InteractiveState,
    session: &AgentSession,
    width: usize,
    rail_visible: bool,
    metrics: &ContextMetrics,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    // 2. Footer with a live context-window meter and priority-collapsing segments
    //    so narrow terminals drop whole low-priority segments instead of clipping mid-metric.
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
    let ctx_pct = metrics.ctx_pct;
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

    let badge = if rail_visible { None } else { sandbox_badge(session, theme) };
    let reserve = badge.map_or(0, |(s, _)| mehh_tui::visible_width(s) + 3);
    let right_budget = width.saturating_sub(f_left.col + 2);
    let right_budget = if right_budget >= reserve + 5 { right_budget - reserve } else { right_budget };
    let mut r_segs: Vec<PrioritySeg<'_>> = Vec::new();
    if rail_visible {
        // When the Side Rail is visible, omit duplicated tokens/cost/sandbox metrics
        // and surface compact hotkey hints instead.
        r_segs.push(PrioritySeg {
            priority: 1,
            color: &theme.dim,
            text: "Alt+O tools".into(),
            action: None,
        });
        r_segs.push(PrioritySeg {
            priority: 2,
            color: &theme.dim,
            text: "Alt+J jobs".into(),
            action: Some(ClickAction::OpenJobs),
        });
        r_segs.push(PrioritySeg {
            priority: 3,
            color: &theme.dim,
            text: "Alt+L rail".into(),
            action: None,
        });
        r_segs.push(PrioritySeg {
            priority: 255,
            color: &theme.accent,
            text: "/help".into(),
            action: Some(ClickAction::OpenHelp),
        });
    } else {
        let usage_label = if state.total_cache_read_tokens > 0 && state.total_input_tokens > 0 {
            let hit_pct =
                (state.total_cache_read_tokens as f64 / state.total_input_tokens as f64) * 100.0;
            format!(
                "{} in ({hit_pct:.0}% cache) / {} out",
                compact_count(state.total_input_tokens),
                compact_count(state.total_output_tokens),
            )
        } else {
            format!(
                "{} in / {} out",
                compact_count(state.total_input_tokens),
                compact_count(state.total_output_tokens),
            )
        };
        if state.total_input_tokens > 0 || state.total_output_tokens > 0 {
            r_segs.push(PrioritySeg {
                priority: 1,
                color: &theme.dim,
                text: usage_label,
                action: None,
            });
        }
        r_segs.push(PrioritySeg {
            priority: 2,
            color: &theme.dim,
            text: metrics.cost_label.clone(),
            action: None,
        });
        r_segs.push(PrioritySeg {
            priority: 255,
            color: &theme.accent,
            text: "/help".into(),
            action: Some(ClickAction::OpenHelp),
        });
    }
    if state.selector.is_none() && state.inspector.tab.is_none() {
        r_segs.insert(0, PrioritySeg {
            priority: 4,
            color: &theme.muted,
            text: "Alt+I inspect".into(),
            action: Some(ClickAction::Inspect(InspectorTab::Agents, None)),
        });
    }
    let f_right = fit_priority_segments(r_segs, " · ", &theme.dim, right_budget);

    if let Some((sb_label, sb_color)) = badge {
        if f_left.col + reserve + f_right.col + 2 <= width {
            f_left.push_styled(&theme.dim, " · ");
            f_left.push_clickable(sb_color, sb_label, ClickAction::OpenSandboxStatus);
        }
    }

    let mut built = left_right_rendered(f_left, f_right, width);
    let bg = surface_bg(theme);
    if !bg.is_empty() {
        built.text = paint_surface_row(&built.text, width, bg, theme.reset());
    }
    vec![built]
}

// Only decode the fixed PNG signature and IHDR prefix, even for multi-MiB images.
fn png_dimensions(img: &mehh_ai::ImageContent) -> Option<(u32, u32)> {
    let header = mehh_coding_agent::clipboard::base64_decode(img.data.get(..32)?).ok()?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return None;
    }
    Some((
        u32::from_be_bytes(header.get(16..20)?.try_into().ok()?),
        u32::from_be_bytes(header.get(20..24)?.try_into().ok()?),
    ))
}

fn render_busy_and_queue_lines(
    state: &InteractiveState,
    editor: &Editor,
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
        let cancel = if state.inspector.tab.is_some()
            && state.selector.is_none()
            && !state.has_tool_approval()
        {
            ""
        } else {
            " · Esc to cancel"
        };
        let loader_line = format!(
            "{} {} {}{cancel}",
            theme.fg(if state.loader.frame % 8 < 4 { &theme.accent } else { &theme.success }, spinner),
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
        let preview = state.pending_images.last().and_then(png_dimensions)
            .map(|(w,h)| format!(" · {}PNG {w}×{h}", if count > 1 { "last " } else { "" }))
            .unwrap_or_default();
        let label = format!("{count} image{plural} attached ({kb} KB){preview} · Backspace/Ctrl+U on empty to remove");
        busy_lines.push(RenderedLine::plain(truncate_to_width(
            &format!("  {}", theme.fg(&theme.accent, &label)),
            width,
            "...",
            false,
        )));
    }

    // A mention is a reference, not proof that the file exists. Never read files from a render pass.
    if let Some(line) = editor.lines.get(editor.cursor_row).filter(|l| l.len() <= 4096 && l.contains('@')) {
        let line = line.trim_end();
        if let Some(reference) = mehh_coding_agent::file_complete::extract_at_query(line, line.chars().count())
            .filter(|r| !r.query.is_empty())
        {
            let path = mehh_tui::sanitize_terminal_text(&reference.query, false);
            let label = format!("  {}  {path}", theme.fg(&theme.accent, "File ref"));
            busy_lines.push(RenderedLine::plain(truncate_to_width(&label, width, "…", false)));
        }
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

struct FrameCompositionInput<'a> {
    state: &'a InteractiveState,
    width: usize,
    height: usize,
    transcript_width: usize,
    hide_thinking: bool,
    header_lines: Vec<RenderedLine>,
    bottom_lines: Vec<RenderedLine>,
    footer_lines: Vec<RenderedLine>,
    rail_lines: Option<Vec<RenderedLine>>,
    segments: &'a [Arc<[String]>],
    total_transcript_lines: usize,
}

fn stitch_left_sep_and_rail(
    line: &str,
    left_w: usize,
    sep: Option<&str>,
    rail: Option<&str>,
    reset: &str,
) -> String {
    let line_w = mehh_tui::visible_width(line);
    let mut out = if line_w <= left_w {
        let pad = left_w - line_w;
        let needs_reset =
            !reset.is_empty() && line.as_bytes().contains(&0x1b) && !line.ends_with(reset);
        let mut s = String::with_capacity(
            line.len()
                + usize::from(needs_reset) * reset.len()
                + pad
                + sep.map_or(0, str::len)
                + rail.map_or(0, str::len),
        );
        s.push_str(line);
        if needs_reset {
            s.push_str(reset);
        }
        s.extend(std::iter::repeat_n(' ', pad));
        s
    } else {
        mehh_tui::truncate_to_width_known(line, line_w, left_w, "...", true)
    };
    if let Some(marker) = sep {
        out.push_str(marker);
    }
    if let Some(rail_text) = rail {
        out.push_str(rail_text);
    }
    out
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
        mut rail_lines,
        segments,
        total_transcript_lines,
    } = input;
    let theme = &state.theme;
    let rail_visible = rail_lines.is_some();
    let left_w = if rail_visible {
        width.saturating_sub(rail::RAIL_WIDTH + 1)
    } else {
        width
    };

    let layout_sig = transcript_width.wrapping_shl(4)
        | (usize::from(rail_visible) * super::state::RAIL_LAYOUT_BIT)
        | (usize::from(state.tools_expanded) << 2)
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
            left_w,
            "...",
            false,
        );
        let mut line = RenderedLine::plain(pill_line);
        if !has_modal {
            line = line.with_action(0, left_w, ClickAction::ScrollToBottom);
        } else if has_dismissable_modal {
            line = line.with_action(0, left_w, ClickAction::CloseModal);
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
        slice_transcript_segments(segments, total_transcript_lines, start, end)
    } else {
        state.last_max_scroll.store(0, Ordering::Relaxed);
        slice_transcript_segments(segments, total_transcript_lines, 0, total_transcript_lines)
    };

    let scrollable = total_transcript_lines > available_height && available_height > 0 && left_w > 0;
    let shown_transcript = visible_transcript.len();
    let thumb_marker = theme.fg(&theme.accent, "┃");
    let track_marker = theme.fg(&theme.border_muted, "│");
    let rail_sep_color = if !theme.border.is_empty() {
        theme.border.as_str()
    } else {
        theme.border_muted.as_str()
    };
    let rail_sep_marker = theme.fg(rail_sep_color, "│");

    // Anchor the prompt dock and footer to the bottom row. Without this pad the
    // editor sits directly under the header and drifts down with every message.
    visible_transcript.resize_with(available_height, String::new);

    let mut frame = Vec::with_capacity(height);
    let mut regions = Vec::new();
    let reset = theme.reset();

    push_chrome_lines(
        header_lines,
        &mut frame,
        &mut regions,
        width,
        has_modal,
        has_dismissable_modal,
    );

    let mut mid_idx = 0usize;
    let mut rail_iter = rail_lines.take().map(IntoIterator::into_iter);
    let rail_col_offset = left_w + 1;
    let max_bottom_rows = height.saturating_sub(
        frame.len()
            + visible_transcript.len()
            + usize::from(scroll_pill_line.is_some())
            + footer_lines.len(),
    );
    let mut push_row_with_rail = |line: String,
                                  sep: Option<&str>,
                                  line_w: usize,
                                  row_regions: Vec<(usize, usize, ClickAction)>,
                                  dismiss_bg: bool| {
        let row = frame.len();
        if dismiss_bg {
            regions.push(ClickRegion {
                row,
                col_start: 0,
                col_end: width,
                action: ClickAction::CloseModal,
            });
        }
        for (col_start, col_end, action) in row_regions {
            regions.push(ClickRegion {
                row,
                col_start,
                col_end,
                action,
            });
        }
        let rl = rail_iter.as_mut().and_then(Iterator::next);
        let row_text = if sep.is_some() || rl.is_some() {
            stitch_left_sep_and_rail(
                &line,
                line_w,
                sep,
                rl.as_ref().map(|r| r.text.as_str()),
                reset,
            )
        } else {
            line
        };
        if let Some(r) = &rl {
            for (s, e, action) in &r.regions {
                let ns = s.saturating_add(rail_col_offset);
                let ne = e.saturating_add(rail_col_offset).min(width);
                if ns < width && ne > ns {
                    regions.push(ClickRegion {
                        row,
                        col_start: ns,
                        col_end: ne,
                        action: action.clone(),
                    });
                }
            }
        }
        frame.push(row_text);
    };

    for line in visible_transcript {
        let sep = if scrollable && mid_idx < shown_transcript && (rail_visible || width > 1) {
            if scrollbar_char(mid_idx, shown_transcript, total_transcript_lines, anchored) == '┃' {
                Some(thumb_marker.as_str())
            } else {
                Some(track_marker.as_str())
            }
        } else if rail_visible {
            Some(rail_sep_marker.as_str())
        } else {
            None
        };
        push_row_with_rail(
            line,
            sep,
            if rail_visible { left_w } else { transcript_width },
            Vec::new(),
            has_dismissable_modal,
        );
        mid_idx += 1;
    }

    if let Some(pill) = scroll_pill_line {
        push_row_with_rail(
            pill.text,
            rail_visible.then_some(rail_sep_marker.as_str()),
            left_w,
            pill.regions,
            false,
        );
    }

    if bottom_lines.len() > max_bottom_rows {
        bottom_lines.truncate(max_bottom_rows);
    }
    for bl in bottom_lines {
        push_row_with_rail(
            bl.text,
            rail_visible.then_some(rail_sep_marker.as_str()),
            left_w,
            bl.regions,
            false,
        );
    }
    drop(push_row_with_rail);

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
    if state.inspector.tab.is_some() && state.selector.is_none() && !state.has_tool_approval() {
        return inspector::render(state, editor, session, width, height);
    }
    let rail_visible = rail::is_rail_visible(state, editor, session, width);
    chat_frame(state, editor, session, width, height, rail_visible, no_provider)
}

fn chat_frame(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
    rail_visible: bool,
    no_provider: bool,
) -> Vec<String> {
    let left_w = if rail_visible {
        width.saturating_sub(rail::RAIL_WIDTH + 1)
    } else {
        width
    };
    let metrics = compute_context_metrics(state, session);

    let header_lines = render_header(
        state,
        editor,
        session,
        width,
        height,
        no_provider,
        rail_visible,
    );
    let footer_lines = render_footer(state, session, width, rail_visible, &metrics);
    let fixed_chrome = header_lines.len() + footer_lines.len();
    let bottom_lines =
        render_bottom_modal_or_dock(state, editor, session, left_w, height, fixed_chrome);
    let content_height = height.saturating_sub(fixed_chrome);
    let rail_lines = rail_visible
        .then(|| rail::render_side_rail(state, session, content_height, &metrics));

    let transcript_width = if rail_visible {
        left_w
    } else if width > 1 {
        width - 1
    } else {
        width.max(1)
    };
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
        rail_lines,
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
) -> std::io::Result<()> {
    let (c, r) = terminal.size();
    let lines = render_interactive_frame(state, editor, session, c as usize, r as usize);

    // The renderer positions changed rows absolutely, so no homing or reset is
    // needed here. A software cursor marks the input position.
    renderer.render_frame(&mut *terminal, lines, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_coding_agent::session::SessionManager;
    use mehh_coding_agent::settings::Settings;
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

        for width in [80usize, 120usize] {
            let height = 24usize;
            let rail_visible = rail::is_rail_visible(&state, &editor, &session, width);
            let left_w = if rail_visible {
                width.saturating_sub(rail::RAIL_WIDTH + 1)
            } else {
                width
            };
            let metrics = compute_context_metrics(&state, &session);
            let header_lines =
                render_header(&state, &editor, &session, width, height, false, rail_visible);
            let footer_lines = render_footer(&state, &session, width, rail_visible, &metrics);
            let fixed_chrome = header_lines.len() + footer_lines.len();
            let bottom_lines =
                render_bottom_modal_or_dock(&state, &editor, &session, left_w, height, fixed_chrome);
            let rail_lines = rail_visible.then(|| {
                rail::render_side_rail(&state, &session, height.saturating_sub(fixed_chrome), &metrics)
            });
            let transcript_width = if rail_visible { left_w } else { width - 1 };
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
                rail_lines,
                segments: &segments,
                total_transcript_lines,
            });
            let expected = render_interactive_frame(&state, &editor, &session, width, height);
            assert_eq!(composed, expected, "mismatch at width={width}");
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn render_now_propagates_terminal_io_error() {
        struct FailingTerminal;
        impl Terminal for FailingTerminal {
            fn size(&self) -> (u16, u16) {
                (80, 24)
            }
            fn write(&mut self, _data: &str) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdout closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (cwd, session) = make_render_test_session();
        let state = InteractiveState::new(Vec::new(), &Settings::default());
        let editor = Editor::new();
        let mut term = FailingTerminal;
        let mut renderer = TuiRenderer::new();

        let err = render_now(&state, &editor, &session, &mut term, &mut renderer)
            .expect_err("BrokenPipe from Terminal::write must propagate from render_now");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}


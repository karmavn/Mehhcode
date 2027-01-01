use std::borrow::Cow;
use std::fmt::Write as _;

use crate::ansi::{
    ansi_code_len, process_ansi_in_str, slice_by_column_with_width, truncate_to_width_known,
    visible_width, AnsiCodeTracker,
};
use unicode_segmentation::UnicodeSegmentation;

pub const CURSOR_MARKER: &str = "\x1b_mehh:c\x07";

fn insert_cursor_before_last_visible_grapheme(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut last_idx: Option<usize> = None;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let len = ansi_code_len(s, i);
            if len > 0 {
                i += len;
                continue;
            }
        }
        let chunk_end = crate::ansi::next_ansi_pos(s, i);
        for (rel_s, g) in s[i..chunk_end].grapheme_indices(true) {
            if visible_width(g) > 0 {
                last_idx = Some(i + rel_s);
            }
        }
        i = chunk_end;
    }
    let mut out = String::with_capacity(s.len() + CURSOR_MARKER.len());
    if let Some(idx) = last_idx {
        out.push_str(&s[..idx]);
        out.push_str(CURSOR_MARKER);
        out.push_str(&s[idx..]);
    } else {
        out.push_str(s);
        out.push_str(CURSOR_MARKER);
    }
    out
}

/// Truncate `line` to `max_width` display columns while keeping `CURSOR_MARKER` strictly
/// inside `[0, max_width)` so the fake cursor never inverts an adjacent border or rail bar.
/// Only the first `CURSOR_MARKER` is checked/clamped (matching `TuiRenderer::render_frame`,
/// which renders only the first marker and strips any duplicates).
pub fn clamp_eol_cursor_marker(line: &str, max_width: usize) -> Cow<'_, str> {
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    let line_w = visible_width(line);
    if line_w > max_width {
        let has_cursor = line.contains(CURSOR_MARKER);
        let mut truncated = crate::ansi::truncate_to_width(line, max_width, "", false);
        let w = visible_width(&truncated);
        if has_cursor {
            if w >= max_width {
                let needs_reposition = match truncated.find(CURSOR_MARKER) {
                    None => true,
                    Some(pos) => visible_width(&truncated[pos + CURSOR_MARKER.len()..]) == 0,
                };
                if needs_reposition {
                    let stripped = truncated.replace(CURSOR_MARKER, "");
                    truncated = insert_cursor_before_last_visible_grapheme(&stripped);
                }
            } else if !truncated.contains(CURSOR_MARKER) {
                truncated.push_str(CURSOR_MARKER);
            }
        }
        Cow::Owned(truncated)
    } else if line_w == max_width {
        if let Some(pos) = line.find(CURSOR_MARKER) {
            if visible_width(&line[pos + CURSOR_MARKER.len()..]) == 0 {
                let stripped = line.replace(CURSOR_MARKER, "");
                return Cow::Owned(insert_cursor_before_last_visible_grapheme(&stripped));
            }
        }
        Cow::Borrowed(line)
    } else {
        Cow::Borrowed(line)
    }
}

/// Trait implemented by interactive visual elements.
pub trait Component: Send + Sync {
    fn render(&self, width: usize) -> Vec<String>;
    fn handle_key(&mut self, _key: &str) -> bool {
        false
    }
    fn invalidate(&mut self) {}
}

/// Abstract terminal interface for rendering and testing.
pub trait Terminal: Send {
    fn size(&self) -> (u16, u16);
    fn write(&mut self, data: &str) -> std::io::Result<()>;
    fn flush(&mut self) -> std::io::Result<()>;
}

/// Real crossterm-based terminal that manages raw mode and writes to stdout.
pub struct CrosstermTerminal {
    raw_mode_enabled: bool,
    #[cfg_attr(windows, allow(dead_code))]
    keyboard_enhancement_pushed: bool,
}

impl CrosstermTerminal {
    pub fn new() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let mut term = Self {
            raw_mode_enabled: true,
            keyboard_enhancement_pushed: false,
        };
        // crossterm 0.28 reads Win32 ReadConsoleInput on Windows and never emits Event::Paste;
        // sending ?2004h causes Windows terminal modifier interference (crossterm #962),
        // so Windows relies on PasteBurst coalescing instead.
        #[cfg(not(windows))]
        {
            crossterm::execute!(
                std::io::stdout(),
                crossterm::terminal::EnterAlternateScreen,
                crossterm::cursor::Hide,
                crossterm::event::EnableBracketedPaste,
                crossterm::event::EnableFocusChange,
                crossterm::event::EnableMouseCapture
            )?;
            let is_dumb = std::env::var("TERM")
                .ok()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("dumb"));
            if !is_dumb
                && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
                && crossterm::execute!(
                    std::io::stdout(),
                    crossterm::event::PushKeyboardEnhancementFlags(
                        crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    )
                )
                .is_ok()
            {
                term.keyboard_enhancement_pushed = true;
            }
        }
        #[cfg(windows)]
        {
            let _ = &mut term;
            crossterm::execute!(
                std::io::stdout(),
                crossterm::terminal::EnterAlternateScreen,
                crossterm::cursor::Hide,
                crossterm::event::EnableMouseCapture
            )?;
        }
        Ok(term)
    }
}

impl Drop for CrosstermTerminal {
    fn drop(&mut self) {
        if self.raw_mode_enabled {
            #[cfg(not(windows))]
            {
                if self.keyboard_enhancement_pushed {
                    let _ = crossterm::execute!(
                        std::io::stdout(),
                        crossterm::event::PopKeyboardEnhancementFlags
                    );
                }
                let _ = crossterm::execute!(
                    std::io::stdout(),
                    crossterm::event::DisableMouseCapture,
                    crossterm::event::DisableBracketedPaste,
                    crossterm::event::DisableFocusChange,
                    crossterm::cursor::Show,
                    crossterm::terminal::LeaveAlternateScreen
                );
            }
            #[cfg(windows)]
            let _ = crossterm::execute!(
                std::io::stdout(),
                crossterm::event::DisableMouseCapture,
                crossterm::cursor::Show,
                crossterm::terminal::LeaveAlternateScreen
            );
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

impl Terminal for CrosstermTerminal {
    fn size(&self) -> (u16, u16) {
        crossterm::terminal::size().unwrap_or((80, 24))
    }

    fn write(&mut self, data: &str) -> std::io::Result<()> {
        use std::io::Write;
        std::io::stdout().write_all(data.as_bytes())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        use std::io::Write;
        std::io::stdout().flush()
    }
}

/// Headless terminal implementation with configurable dimensions and an output buffer.
#[derive(Debug, Clone)]
pub struct MockTerminal {
    pub cols: u16,
    pub rows: u16,
    pub output: Vec<String>,
}

impl MockTerminal {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            output: Vec::new(),
        }
    }

    pub fn full_output(&self) -> String {
        self.output.join("")
    }

    pub fn clear_output(&mut self) {
        self.output.clear();
    }
}

impl Terminal for MockTerminal {
    fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    fn write(&mut self, data: &str) -> std::io::Result<()> {
        self.output.push(data.to_string());
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Composite an overlay line onto a base line at column `col`, preserving styling.
pub fn composite_tui_line(
    base_line: &str,
    overlay_line: &str,
    col: usize,
    total_width: usize,
) -> String {
    let overlay_width = visible_width(overlay_line);
    let start_col = col.min(total_width);
    let after_start = start_col.saturating_add(overlay_width).min(total_width);

    let (before, before_w) = slice_by_column_with_width(base_line, 0, start_col);
    let before_pad = start_col.saturating_sub(before_w);

    let (overlay_slice, overlay_w): (Cow<'_, str>, usize) =
        if start_col.saturating_add(overlay_width) > total_width {
            let (s, w) =
                slice_by_column_with_width(overlay_line, 0, total_width.saturating_sub(start_col));
            (Cow::Owned(s), w)
        } else {
            (Cow::Borrowed(overlay_line), overlay_width)
        };
    let overlay_pad = total_width
        .saturating_sub(start_col)
        .min(overlay_width)
        .saturating_sub(overlay_w);

    let after = if after_start < total_width {
        slice_by_column_with_width(base_line, after_start, total_width).0
    } else {
        String::new()
    };

    let mut res = String::with_capacity(
        before.len() + before_pad + overlay_slice.len() + overlay_pad + 4 + after.len(),
    );
    res.push_str(&before);
    res.extend(std::iter::repeat_n(' ', before_pad));
    res.push_str(&overlay_slice);
    crate::ansi::close_trailing_hyperlink(&overlay_slice, &mut res);
    res.extend(std::iter::repeat_n(' ', overlay_pad));
    res.push_str("\x1b[0m");
    res.push_str(&after);

    res
}

fn find_last_visible_grapheme(prefix: &str) -> Option<(usize, usize, bool)> {
    let bytes = prefix.as_bytes();
    let mut tracker = AnsiCodeTracker::default();
    let mut i = 0;
    let mut last: Option<(usize, usize, bool)> = None;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let len = ansi_code_len(prefix, i);
            if len > 0 {
                tracker.process(&prefix[i..i + len]);
                i += len;
                continue;
            }
        }
        let chunk_end = crate::ansi::next_ansi_pos(prefix, i);
        for (rel_s, g) in prefix[i..chunk_end].grapheme_indices(true) {
            if visible_width(g) > 0 {
                last = Some((i + rel_s, i + rel_s + g.len(), tracker.inverse));
            }
        }
        i = chunk_end;
    }
    last
}

fn byte_pos_for_col(line: &str, target_col: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut col = 0;
    while i < bytes.len() {
        if col >= target_col {
            return i;
        }
        if bytes[i] == 0x1b {
            let len = ansi_code_len(line, i);
            if len > 0 {
                i += len;
                continue;
            }
        }
        let chunk_end = crate::ansi::next_ansi_pos(line, i);
        for (rel_s, g) in line[i..chunk_end].grapheme_indices(true) {
            let w = visible_width(g);
            if w > 0 && col + w > target_col {
                return i + rel_s;
            }
            col += w;
            if col >= target_col {
                return i + rel_s + g.len();
            }
        }
        i = chunk_end;
    }
    line.len()
}

/// Differential terminal renderer.
#[derive(Debug, Default)]
pub struct TuiRenderer {
    pub previous_lines: Vec<String>,
    pub previous_width: usize,
    pub previous_height: usize,
    frame_buf: String,
    initialized: bool,
    hardware_cursor_visible: bool,
    previous_cursor_pos: Option<(usize, usize)>,
}

impl TuiRenderer {
    pub fn new() -> Self {
        Self {
            previous_lines: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            frame_buf: String::new(),
            initialized: false,
            hardware_cursor_visible: false,
            previous_cursor_pos: None,
        }
    }

    pub fn reset(&mut self) {
        self.previous_lines.clear();
        self.previous_width = 0;
        self.previous_height = 0;
        self.initialized = false;
        self.hardware_cursor_visible = false;
        self.previous_cursor_pos = None;
    }

    pub fn render_frame(
        &mut self,
        terminal: &mut dyn Terminal,
        mut lines: Vec<String>,
        show_hardware_cursor: bool,
    ) -> std::io::Result<()> {
        let (cols, rows) = terminal.size();
        let width = cols as usize;
        let height = rows as usize;
        if width == 0 || height == 0 {
            return Ok(());
        }
        lines.truncate(height);
        let width_changed = self.previous_width != 0 && self.previous_width != width;
        let height_changed = self.previous_height != 0 && self.previous_height != height;

        // Extract first CURSOR_MARKER position and strip ALL CURSOR_MARKER occurrences across all lines.
        let mut cursor_pos: Option<(usize, usize)> = None;
        let mut cursor_byte: Option<(usize, usize)> = None;
        for (row_idx, line) in lines.iter_mut().enumerate() {
            while let Some(pos) = line.find(CURSOR_MARKER) {
                if cursor_pos.is_none() {
                    let col = visible_width(&line[..pos]);
                    cursor_pos = Some((row_idx, col));
                    cursor_byte = Some((row_idx, pos));
                }
                line.replace_range(pos..pos + CURSOR_MARKER.len(), "");
            }
        }

        // Clamp every line to terminal width to prevent soft-wrap desync.
        let can_skip_unchanged = self.initialized && !width_changed;
        let cursor_row = cursor_byte.map(|(r, _)| r);
        for (row_idx, line) in lines.iter_mut().enumerate() {
            if can_skip_unchanged
                && cursor_row != Some(row_idx)
                && self
                    .previous_lines
                    .get(row_idx)
                    .map(String::as_str)
                    == Some(line.as_str())
            {
                continue;
            }
            let line_w = visible_width(line);
            if line_w > width {
                *line = truncate_to_width_known(line, line_w, width, "", false);
                if let Some((c_row, c_col)) = cursor_pos {
                    if c_row == row_idx {
                        let clamped_col = c_col.min(width);
                        cursor_pos = Some((row_idx, clamped_col));
                        cursor_byte = Some((row_idx, byte_pos_for_col(line, clamped_col)));
                    }
                }
            }
        }

        // Fake reverse-video cursor when hardware cursor is disabled
        if !show_hardware_cursor {
            if let Some((row, byte_pos)) = cursor_byte {
                if let Some(line) = lines.get_mut(row) {
                    let byte_pos = byte_pos.min(line.len());
                    // Keep ANSI codes at the cursor attached to the prefix.
                    let mut style_end = byte_pos;
                    while style_end < line.len() {
                        let code_len = ansi_code_len(line, style_end);
                        if code_len == 0 {
                            break;
                        }
                        style_end += code_len;
                    }
                    let style = &line[byte_pos..style_end];
                    let rest = &line[style_end..];
                    let mut zw_len = 0usize;
                    let mut target_g = "";
                    while zw_len < rest.len() {
                        if rest.as_bytes()[zw_len] == 0x1b {
                            let code_len = ansi_code_len(rest, zw_len);
                            if code_len > 0 {
                                zw_len += code_len;
                                continue;
                            }
                        }
                        let chunk_end = crate::ansi::next_ansi_pos(rest, zw_len);
                        let mut found = false;
                        for (rel_s, g) in rest[zw_len..chunk_end].grapheme_indices(true) {
                            if visible_width(g) > 0 {
                                zw_len += rel_s;
                                target_g = g;
                                found = true;
                                break;
                            }
                        }
                        if found {
                            break;
                        }
                        zw_len = chunk_end;
                    }
                    if target_g.is_empty() && visible_width(line) >= width {
                        // Line is already full-width with cursor at EOL: invert the last visible grapheme
                        // instead of appending an extra space that would overflow `width`.
                        if let Some((last_idx, last_end, is_inverse)) =
                            find_last_visible_grapheme(&line[..byte_pos])
                        {
                            let (on_inv, off_inv) = if is_inverse {
                                ("\x1b[27m", "\x1b[7m")
                            } else {
                                ("\x1b[7m", "\x1b[27m")
                            };
                            let mut rebuilt = String::with_capacity(line.len() + 12);
                            rebuilt.push_str(&line[..last_idx]);
                            rebuilt.push_str(on_inv);
                            rebuilt.push_str(&line[last_idx..last_end]);
                            rebuilt.push_str(off_inv);
                            rebuilt.push_str(&line[last_end..]);
                            *line = rebuilt;
                        }
                    } else {
                        let mut tracker = AnsiCodeTracker::default();
                        process_ansi_in_str(&line[..style_end + zw_len], &mut tracker);
                        let (on_inv, off_inv) = if tracker.inverse {
                            ("\x1b[27m", "\x1b[7m")
                        } else {
                            ("\x1b[7m", "\x1b[27m")
                        };
                        let zw_prefix = &rest[..zw_len];
                        let after = &rest[zw_len + target_g.len()..];
                        let cursor_char = if target_g.is_empty() { " " } else { target_g };
                        let mut rebuilt = String::with_capacity(line.len() + 12);
                        rebuilt.push_str(&line[..byte_pos]);
                        rebuilt.push_str(style);
                        rebuilt.push_str(zw_prefix);
                        rebuilt.push_str(on_inv);
                        rebuilt.push_str(cursor_char);
                        rebuilt.push_str(off_inv);
                        rebuilt.push_str(after);
                        *line = rebuilt;
                    }
                }
            }
        }

        let is_first = !self.initialized;
        let full_redraw = is_first || width_changed || height_changed;
        let has_shrunk = self.previous_lines.len() > lines.len();

        let mut out = std::mem::take(&mut self.frame_buf);
        out.clear();
        let needed = if full_redraw {
            lines.len().saturating_mul(64) + 32
        } else {
            512
        };
        out.reserve(needed);
        out.push_str("\x1b[?2026h"); // Synchronized output begin
        let mut hid_cursor_during_frame = false;
        let hw_cursor_visible = self.hardware_cursor_visible;
        let mut hide_cursor = |buf: &mut String| {
            if hw_cursor_visible && !hid_cursor_during_frame {
                buf.push_str("\x1b[?25l");
                hid_cursor_during_frame = true;
            }
        };
        let mut wrote_diff = full_redraw || has_shrunk;

        if full_redraw {
            hide_cursor(&mut out);
            out.push_str("\x1b[H\r");
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    let _ = write!(out, "\x1b[{};1H", i + 1);
                }
                out.push_str("\x1b[0m\x1b[2K");
                out.push_str(line);
                crate::ansi::close_trailing_hyperlink(line, &mut out);
                out.push_str("\x1b[0m");
            }
            if lines.len() < rows as usize {
                let _ = write!(out, "\x1b[0m\x1b[{};1H\x1b[J", lines.len() + 1);
            }
        } else {
            for (i, line) in lines.iter().enumerate() {
                let old_l = self.previous_lines.get(i).map(|s| s.as_str()).unwrap_or("");
                if old_l != line.as_str() {
                    hide_cursor(&mut out);
                    let _ = write!(out, "\x1b[0m\x1b[{};1H\x1b[2K", i + 1);
                    out.push_str(line);
                    crate::ansi::close_trailing_hyperlink(line, &mut out);
                    out.push_str("\x1b[0m");
                    wrote_diff = true;
                }
            }
            if has_shrunk && lines.len() < rows as usize {
                hide_cursor(&mut out);
                let _ = write!(out, "\x1b[0m\x1b[{};1H\x1b[J", lines.len() + 1);
            }
        }

        // Position and sync hardware cursor visibility (hide cleanly when leaving hardware-cursor mode
        // or when no cursor marker exists).
        let mut next_cursor_visible = self.hardware_cursor_visible;
        let next_cursor_pos;
        if let (true, Some((target_row, target_col))) = (show_hardware_cursor, cursor_pos) {
            let target_row = target_row
                .min(height.saturating_sub(1))
                .min(lines.len().saturating_sub(1));
            let target_col = target_col.min(width.saturating_sub(1));
            next_cursor_pos = Some((target_row, target_col));
            if full_redraw
                || wrote_diff
                || hid_cursor_during_frame
                || !self.hardware_cursor_visible
                || self.previous_cursor_pos != next_cursor_pos
            {
                let _ = write!(out, "\x1b[{};{}H\x1b[?25h", target_row + 1, target_col + 1);
                wrote_diff = true;
            }
            next_cursor_visible = true;
        } else {
            next_cursor_pos = None;
            if self.hardware_cursor_visible {
                hide_cursor(&mut out);
                next_cursor_visible = false;
                wrote_diff = true;
            }
        }

        if !wrote_diff {
            self.frame_buf = out;
            self.previous_lines = lines;
            self.previous_width = width;
            self.previous_height = height;
            self.initialized = true;
            self.hardware_cursor_visible = next_cursor_visible;
            self.previous_cursor_pos = next_cursor_pos;
            return Ok(());
        }

        out.push_str("\x1b[?2026l"); // Synchronized output end

        let write_res = terminal.write(&out).and_then(|()| terminal.flush());
        self.frame_buf = out;
        write_res?;

        self.previous_lines = lines;
        self.previous_width = width;
        self.previous_height = height;
        self.initialized = true;
        self.hardware_cursor_visible = next_cursor_visible;
        self.previous_cursor_pos = next_cursor_pos;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_redraw_erases_stale_rows() {
        let mut term = MockTerminal::new(40, 6);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(
                &mut term,
                (0..6).map(|i| format!("old {i}")).collect(),
                false,
            )
            .unwrap();
        renderer.reset();
        term.clear_output();
        renderer
            .render_frame(&mut term, vec!["new".into()], false)
            .unwrap();
        assert!(
            term.full_output().contains("\x1b[J"),
            "full redraw must clear stale rows: {:?}",
            term.full_output()
        );
    }

    #[test]
    fn full_redraw_homes_cursor() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(&mut term, vec!["a".into()], false)
            .unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[?2026h\x1b[H"),
            "full redraw must home before writing rows: {out:?}"
        );
    }

    #[test]
    fn differential_render_uses_absolute_rows() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(
                &mut term,
                vec!["a".into(), "b".into(), "c".into()],
                false,
            )
            .unwrap();
        term.clear_output();
        renderer
            .render_frame(
                &mut term,
                vec!["a".into(), "B".into(), "c".into()],
                false,
            )
            .unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[2;1H\x1b[2KB"),
            "absolute row positioning: {out:?}"
        );
        assert!(!out.contains("\x1b[1A"), "no relative up move: {out:?}");
        assert!(!out.contains("\x1b[1B"), "no relative down move: {out:?}");
    }

    #[test]
    fn shorter_frame_erases_stale_rows() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(
                &mut term,
                vec!["a".into(), "b".into(), "c".into()],
                false,
            )
            .unwrap();
        term.clear_output();
        renderer
            .render_frame(&mut term, vec!["x".into()], false)
            .unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[2;1H\x1b[J"),
            "erase stale rows: {out:?}"
        );
    }

    #[test]
    fn test_differential_render_cursor_position_when_partial_lines_change() {
        let mut term = MockTerminal::new(40, 10);
        let mut renderer = TuiRenderer::new();

        // Initial 4 lines
        let frame1 = vec![
            "line0".to_string(),
            "line1".to_string(),
            "line2".to_string(),
            "line3".to_string(),
        ];
        renderer.render_frame(&mut term, frame1, false).unwrap();
        term.clear_output();

        // Frame 2: only line0 changes, with cursor at line0
        let frame2 = vec![
            format!("line0_new{CURSOR_MARKER}"),
            "line1".to_string(),
            "line2".to_string(),
            "line3".to_string(),
        ];
        renderer.render_frame(&mut term, frame2, true).unwrap();
        let out = term.full_output();

        // With absolute row positioning the renderer writes the changed row directly
        // and then places the hardware cursor at the marker; no relative 3A overshoot.
        assert!(out.contains("line0_new"));
        assert!(out.contains("\x1b[1;1H\x1b[2Kline0_new"), "changed row must use absolute positioning: {out:?}");
        assert!(!out.contains("\x1b[3A"), "no relative overshoot: {out:?}");
    }

    #[test]
    fn fake_cursor_preserves_wide_character_after_marker() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        let line = format!(
            "> {CURSOR_MARKER}\u{4E16}\u{754C}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}!"
        );
        renderer.render_frame(&mut term, vec![line], false).unwrap();
        let out = term.full_output();
        assert!(out.contains('\u{4E16}'), "wide character dropped: {out:?}");
        assert!(out.contains('\u{754C}'), "wide character dropped: {out:?}");
        assert!(
            out.contains('\u{1F468}')
                && out.contains('\u{1F469}')
                && out.contains('\u{1F467}')
                && out.contains('\u{1F466}'),
            "emoji sequence dropped: {out:?}"
        );
        assert!(out.contains('!'), "trailing character dropped: {out:?}");
    }

    #[test]
    fn full_redraw_at_exact_terminal_height_does_not_emit_erase_to_end_of_display() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        let frame = vec![
            "line 1".to_string(),
            "line 2".to_string(),
            "/help".to_string(),
        ];
        renderer.render_frame(&mut term, frame, false).unwrap();
        let out = term.full_output();
        assert!(
            !out.contains("\x1b[J"),
            "full redraw with lines.len() == rows must not emit \\x1b[J: {out:?}"
        );
        assert!(out.contains("/help"), "{out:?}");
    }

    #[test]
    fn unchanged_frame_skips_terminal_write() {
        let mut term = MockTerminal::new(40, 3);
        let mut renderer = TuiRenderer::new();
        let frame = vec!["a".into(), "b".into()];
        renderer.render_frame(&mut term, frame.clone(), false).unwrap();
        term.clear_output();
        renderer.render_frame(&mut term, frame, false).unwrap();
        assert!(term.output.is_empty(), "identical frame must skip terminal I/O");
    }

    #[test]
    fn render_frame_resets_sgr_before_erase_and_at_line_ends() {
        let mut term = MockTerminal::new(40, 5);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(&mut term, vec!["\x1b[41ma".into(), "b".into()], false)
            .unwrap();
        let out = term.full_output();
        assert!(out.contains("\x1b[0m\x1b[2K\x1b[41ma\x1b[0m"), "{out:?}");
        assert!(out.contains("\x1b[0m\x1b[2Kb\x1b[0m"), "{out:?}");
        assert!(out.contains("\x1b[0m\x1b[3;1H\x1b[J"), "{out:?}");

        term.clear_output();
        renderer
            .render_frame(&mut term, vec!["\x1b[41ma".into(), "B".into()], false)
            .unwrap();
        let diff = term.full_output();
        assert!(diff.contains("\x1b[0m\x1b[2;1H\x1b[2KB\x1b[0m"), "{diff:?}");
    }

    #[test]
    fn render_frame_forces_full_redraw_when_height_changes() {
        let mut term = MockTerminal::new(40, 6);
        let mut renderer = TuiRenderer::new();
        let frame = vec!["line 1".into(), "line 2".into()];
        renderer.render_frame(&mut term, frame.clone(), false).unwrap();
        term.clear_output();

        term.rows = 4;
        renderer.render_frame(&mut term, frame, false).unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[H"),
            "height change must trigger full redraw: {out:?}"
        );
    }

    #[test]
    fn render_frame_emits_show_cursor_when_enabled() {
        let mut term = MockTerminal::new(40, 4);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(&mut term, vec![format!("hi{CURSOR_MARKER}")], true)
            .unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[?25h"),
            "hardware cursor mode must emit DECTCEM show cursor: {out:?}"
        );

        // Switching back to software cursor must re-hide hardware cursor, and absent marker must not emit ?25h.
        term.clear_output();
        renderer
            .render_frame(&mut term, vec!["hi".to_string()], false)
            .unwrap();
        let off_out = term.full_output();
        assert!(
            off_out.contains("\x1b[?25l"),
            "switching show_hardware_cursor=false must emit DECTCEM hide cursor: {off_out:?}"
        );

        term.clear_output();
        renderer
            .render_frame(&mut term, vec!["changed".to_string()], true)
            .unwrap();
        assert!(
            !term.full_output().contains("\x1b[?25h"),
            "must not emit DECTCEM show cursor when CURSOR_MARKER is absent"
        );
    }

    #[test]
    fn render_frame_clamps_height_skips_idle_hw_cursor_write_and_caps_fake_eol_cursor() {
        let mut term = MockTerminal::new(5, 2);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(
                &mut term,
                vec![format!("12345{CURSOR_MARKER}"), "row2".into(), "row3".into()],
                false,
            )
            .unwrap();
        assert_eq!(renderer.previous_lines.len(), 2, "must clamp lines to height");
        assert!(
            visible_width(&renderer.previous_lines[0]) <= 5,
            "fake EOL cursor must not overflow width 5: {:?}",
            renderer.previous_lines[0]
        );

        // Unchanged frame with hardware cursor at same position skips terminal flush.
        let hw_frame = vec![format!("hi{CURSOR_MARKER}")];
        renderer.render_frame(&mut term, hw_frame.clone(), true).unwrap();
        term.clear_output();
        renderer.render_frame(&mut term, hw_frame, true).unwrap();
        assert!(
            term.output.is_empty(),
            "identical hardware-cursor frame must skip redundant I/O: {:?}",
            term.full_output()
        );
    }

    #[test]
    fn fake_eol_cursor_preserves_trailing_ansi_and_handles_inverse_text() {
        let mut term = MockTerminal::new(5, 2);
        let mut renderer = TuiRenderer::new();
        let line = format!("\x1b[32m12345\x1b[0m{CURSOR_MARKER}");
        renderer.render_frame(&mut term, vec![line], false).unwrap();
        let out = term.full_output();
        assert!(
            out.contains("\x1b[32m1234\x1b[7m5\x1b[27m\x1b[0m"),
            "fake EOL cursor corrupted trailing ANSI sequence: {out:?}"
        );

        let mut term2 = MockTerminal::new(10, 2);
        let mut renderer2 = TuiRenderer::new();
        renderer2
            .render_frame(&mut term2, vec![format!("\x1b[7mh{CURSOR_MARKER}i\x1b[0m")], false)
            .unwrap();
        let out2 = term2.full_output();
        assert!(
            out2.contains("\x1b[7mh\x1b[27mi\x1b[7m\x1b[0m"),
            "fake cursor on inverse text must toggle off then back on: {out2:?}"
        );
    }

    #[test]
    fn strips_all_cursor_markers_clamps_width_skips_zero_size_and_hides_hw_cursor_during_diff() {
        let mut term = MockTerminal::new(6, 3);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(
                &mut term,
                vec![
                    format!("1234567890{CURSOR_MARKER}"),
                    format!("ab{CURSOR_MARKER}cd{CURSOR_MARKER}"),
                ],
                true,
            )
            .unwrap();
        let out1 = term.full_output();
        assert!(!out1.contains(CURSOR_MARKER), "extra CURSOR_MARKER leaked: {out1:?}");
        assert!(
            renderer.previous_lines.iter().all(|l| visible_width(l) <= 6),
            "line overflowed terminal width: {:?}",
            renderer.previous_lines
        );

        // Zero-sized terminal must be a no-op without wiping previous_lines
        term.cols = 0;
        term.rows = 0;
        term.clear_output();
        renderer.render_frame(&mut term, vec!["ignored".into()], true).unwrap();
        assert!(term.output.is_empty());
        assert_eq!(renderer.previous_lines.len(), 2);

        // Differential frame when hardware cursor is visible must hide ?25l before writing diff, then show ?25h
        term.cols = 6;
        term.rows = 3;
        term.clear_output();
        renderer
            .render_frame(
                &mut term,
                vec!["123456".to_string(), format!("xy{CURSOR_MARKER}")],
                true,
            )
            .unwrap();
        let diff_out = term.full_output();
        let hide_pos = diff_out.find("\x1b[?25l").expect("must hide cursor before diff");
        let row_pos = diff_out.find("\x1b[2;1H").expect("diff row write expected");
        let show_pos = diff_out.rfind("\x1b[?25h").expect("must re-show cursor after diff");
        assert!(hide_pos < row_pos && row_pos < show_pos, "{diff_out:?}");
    }

    #[test]
    fn composite_and_render_frame_close_open_osc8_hyperlinks() {
        let overlay = "\x1b]8;;https://example.com\x07hi";
        let comp = composite_tui_line("abcdef", overlay, 1, 6);
        let osc_open = comp.find("\x1b]8;;https://example.com\x07").unwrap();
        let osc_close = comp[osc_open..].find("\x1b]8;;\x07").unwrap() + osc_open;
        let def_pos = comp.rfind("def").unwrap();
        assert!(osc_close < def_pos, "OSC 8 leaked past overlay: {comp:?}");

        let mut term = MockTerminal::new(10, 2);
        let mut renderer = TuiRenderer::new();
        renderer
            .render_frame(&mut term, vec![overlay.to_string()], false)
            .unwrap();
        let out = term.full_output();
        assert!(out.contains("\x1b]8;;\x07\x1b[0m"), "{out:?}");

        // Fake cursor skips zero-width grapheme instead of wrapping it in inverse.
        let mut zw_term = MockTerminal::new(10, 2);
        let mut zw_renderer = TuiRenderer::new();
        zw_renderer
            .render_frame(
                &mut zw_term,
                vec![format!("a{CURSOR_MARKER}\u{200b}b")],
                false,
            )
            .unwrap();
        let zw_out = zw_term.full_output();
        assert!(!zw_out.contains("\x1b[7m\u{200b}\x1b[27m"), "{zw_out:?}");
        assert!(zw_out.contains("\x1b[7mb\x1b[27m"), "{zw_out:?}");

        // Zero-width grapheme followed by ANSI escape must not split ESC from `[`.
        let mut zw_ansi_term = MockTerminal::new(10, 2);
        let mut zw_ansi_renderer = TuiRenderer::new();
        zw_ansi_renderer
            .render_frame(
                &mut zw_ansi_term,
                vec![format!("a{CURSOR_MARKER}\u{200b}\x1b[31mb\x1b[0m")],
                false,
            )
            .unwrap();
        let zw_ansi_out = zw_ansi_term.full_output();
        assert!(
            zw_ansi_out.contains("\u{200b}\x1b[31m\x1b[7mb\x1b[27m\x1b[0m"),
            "ANSI split after zero-width grapheme: {zw_ansi_out:?}"
        );
    }

    #[test]
    fn clamp_eol_cursor_marker_handles_zero_empty_cjk_and_ansi() {
        // max_width == 0 must return empty without CURSOR_MARKER
        assert_eq!(clamp_eol_cursor_marker(&format!("abc{CURSOR_MARKER}"), 0), "");
        assert_eq!(clamp_eol_cursor_marker(CURSOR_MARKER, 0), "");

        // Empty input stays empty
        assert_eq!(clamp_eol_cursor_marker("", 10), "");
        assert_eq!(clamp_eol_cursor_marker("", 0), "");

        // Exact max_width with CJK + trailing ANSI moves cursor strictly before last grapheme
        let cjk_exact = format!("\x1b[32m你好\x1b[0m{CURSOR_MARKER}");
        let clamped_cjk = clamp_eol_cursor_marker(&cjk_exact, 4);
        assert_eq!(visible_width(&clamped_cjk), 4);
        let pos = clamped_cjk.find(CURSOR_MARKER).expect("marker preserved");
        assert!(
            visible_width(&clamped_cjk[pos + CURSOR_MARKER.len()..]) > 0,
            "marker must stay strictly inside [0, 4): {clamped_cjk:?}"
        );
        assert!(clamped_cjk.ends_with("\x1b[0m"), "trailing ANSI lost: {clamped_cjk:?}");

        // Exact max_width with BMP VS16 emoji (width 2) and ANSI
        let emoji_exact = format!("\x1b[33mab\u{2764}\u{FE0F}\x1b[0m{CURSOR_MARKER}");
        let clamped_emoji = clamp_eol_cursor_marker(&emoji_exact, 4);
        assert_eq!(visible_width(&clamped_emoji), 4);
        let epos = clamped_emoji.find(CURSOR_MARKER).expect("marker preserved");
        assert!(
            visible_width(&clamped_emoji[epos + CURSOR_MARKER.len()..]) > 0,
            "marker must stay strictly inside [0, 4): {clamped_emoji:?}"
        );

        // Overflowing line with CJK + marker clamps width and keeps marker strictly inside
        let overflow = format!("你好世界{CURSOR_MARKER}");
        let clamped_over = clamp_eol_cursor_marker(&overflow, 4);
        assert!(visible_width(&clamped_over) <= 4);
        let opos = clamped_over.find(CURSOR_MARKER).expect("marker preserved");
        assert!(
            visible_width(&clamped_over[opos + CURSOR_MARKER.len()..]) > 0,
            "marker leaked to EOL on overflow: {clamped_over:?}"
        );
    }

    #[test]
    fn clamp_eol_cursor_marker_handles_multiple_markers_narrow_cjk_and_exact_borrowed() {
        // Exact max_width with marker already strictly inside uses the Cow::Borrowed fast-path.
        let inside_exact = format!("a{CURSOR_MARKER}b");
        assert!(matches!(
            clamp_eol_cursor_marker(&inside_exact, 2),
            Cow::Borrowed(_)
        ));
        assert!(matches!(clamp_eol_cursor_marker("ab", 2), Cow::Borrowed(_)));

        // Multiple markers at exact width: only the first marker is checked/clamped.
        let multi_inside = format!("a{CURSOR_MARKER}b{CURSOR_MARKER}");
        let res_inside = clamp_eol_cursor_marker(&multi_inside, 2);
        assert!(matches!(res_inside, Cow::Borrowed(_)));
        assert_eq!(res_inside.as_ref(), multi_inside);

        // Multiple markers at EOL (exact width) strips all duplicates and moves before last grapheme.
        let multi_eol = format!("ab{CURSOR_MARKER}{CURSOR_MARKER}");
        let res_eol = clamp_eol_cursor_marker(&multi_eol, 2);
        assert_eq!(res_eol.as_ref(), format!("a{CURSOR_MARKER}b"));

        // Multiple markers on overflow keeps only the repositioned marker strictly inside.
        let multi_over = format!("ab{CURSOR_MARKER}c{CURSOR_MARKER}");
        let res_over = clamp_eol_cursor_marker(&multi_over, 2);
        assert_eq!(res_over.as_ref(), format!("a{CURSOR_MARKER}b"));

        // max_width == 1 with width-2 CJK char drops the wide glyph and keeps width <= 1.
        let cjk_narrow = format!("你{CURSOR_MARKER}");
        let res_narrow = clamp_eol_cursor_marker(&cjk_narrow, 1);
        assert!(visible_width(&res_narrow) <= 1);
        assert_eq!(res_narrow.as_ref(), CURSOR_MARKER);
    }
}


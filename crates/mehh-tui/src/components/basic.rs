use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;

use crate::ansi::{
    ansi_code_len, sanitize_terminal_text_cow, truncate_to_width, visible_width,
    wrap_text_with_ansi,
};
use super::filter_cache::ListFilterCache;
use crate::theme::Theme;
use crate::tui::{Component, CURSOR_MARKER};

/// Plain or padded text component with ANSI-safe word wrapping.
#[derive(Debug, Clone)]
pub struct Text {
    pub content: String,
    pub padding_x: usize,
}

impl Text {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            padding_x: 0,
        }
    }

    pub fn with_padding(mut self, padding_x: usize) -> Self {
        self.padding_x = padding_x;
        self
    }
}

fn close_trailing_styles(line: &str, out: &mut String) {
    if !line.as_bytes().contains(&0x1b) {
        return;
    }
    let mut tracker = crate::ansi::AnsiCodeTracker::default();
    crate::ansi::process_ansi_in_str(line, &mut tracker);
    if let Some((_, _, ref term)) = tracker.active_hyperlink {
        out.push_str("\x1b]8;;");
        out.push_str(term);
    }
    let has_sgr = tracker.bold
        || tracker.dim
        || tracker.italic
        || tracker.underline
        || tracker.blink
        || tracker.inverse
        || tracker.hidden
        || tracker.strikethrough
        || tracker.fg_color.is_some()
        || tracker.bg_color.is_some();
    if has_sgr {
        out.push_str("\x1b[0m");
    }
}

impl Component for Text {
    fn render(&self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        let pad_x = self.padding_x.min(width.saturating_sub(1) / 2);
        let inner_width = width.saturating_sub(pad_x.saturating_mul(2));
        let wrapped = wrap_text_with_ansi(&self.content, inner_width);
        if pad_x == 0 {
            wrapped
        } else {
            wrapped
                .into_iter()
                .map(|line| {
                    let mut out = String::with_capacity(line.len().saturating_add(pad_x.saturating_mul(2) + 8));
                    out.extend(std::iter::repeat_n(' ', pad_x));
                    out.push_str(&line);
                    close_trailing_styles(&line, &mut out);
                    out.extend(std::iter::repeat_n(' ', pad_x));
                    out
                })
                .collect()
        }
    }
}

/// Spacer component emitting empty lines for vertical layout.
#[derive(Debug, Clone)]
pub struct Spacer {
    pub lines: usize,
}

impl Spacer {
    pub fn new(lines: usize) -> Self {
        Self { lines }
    }
}

impl Component for Spacer {
    fn render(&self, _width: usize) -> Vec<String> {
        vec![String::new(); self.lines]
    }
}

/// Border styling options for `BorderedBox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderStyle {
    Single,
    Double,
    Rounded,
    Heavy,
}

impl BorderStyle {
    pub fn chars(&self) -> (char, char, char, char, char, char) {
        match self {
            BorderStyle::Single => ('┌', '─', '┐', '│', '└', '┘'),
            BorderStyle::Double => ('╔', '═', '╗', '║', '╚', '╝'),
            BorderStyle::Rounded => ('╭', '─', '╮', '│', '╰', '╯'),
            BorderStyle::Heavy => ('┏', '━', '┓', '┃', '┗', '┛'),
        }
    }
}

/// Box container rendering border outlines around a child component.
pub struct BorderedBox {
    pub title: Option<String>,
    pub style: BorderStyle,
    pub child: Box<dyn Component>,
    pub border_color: String,
    pub title_color: String,
}

fn paint(code: &str, text: &str) -> String {
    if code.is_empty() {
        text.to_string()
    } else {
        format!("{code}{text}\x1b[0m")
    }
}

impl BorderedBox {
    pub fn new(child: Box<dyn Component>) -> Self {
        Self {
            title: None,
            style: BorderStyle::Rounded,
            child,
            border_color: String::new(),
            title_color: String::new(),
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_style(mut self, style: BorderStyle) -> Self {
        self.style = style;
        self
    }

    pub fn with_border_color(mut self, color: impl Into<String>) -> Self {
        self.border_color = color.into();
        self
    }

    pub fn with_title_color(mut self, color: impl Into<String>) -> Self {
        self.title_color = color.into();
        self
    }
}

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
        let mut chunk_end = i;
        while chunk_end < bytes.len() {
            if bytes[chunk_end] == 0x1b && ansi_code_len(s, chunk_end) > 0 {
                break;
            }
            chunk_end += 1;
        }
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

impl Component for BorderedBox {
    fn render(&self, width: usize) -> Vec<String> {
        if width < 3 {
            return self.child.render(width);
        }

        let (tl, h, tr, v, bl, br) = self.style.chars();
        let inner_width = width - 2;
        let child_lines = self.child.render(inner_width);
        let mut lines = Vec::with_capacity(child_lines.len() + 2);
        let mut v_buf = [0u8; 4];
        let v_str = v.encode_utf8(&mut v_buf);
        let border_edge = paint(&self.border_color, v_str);

        let build_plain_border = |left_ch: char, right_ch: char| -> String {
            let mut s = String::with_capacity(
                self.border_color.len() + inner_width * h.len_utf8() + 12,
            );
            s.push_str(&self.border_color);
            s.push(left_ch);
            s.extend(std::iter::repeat_n(h, inner_width));
            s.push(right_ch);
            if !self.border_color.is_empty() {
                s.push_str("\x1b[0m");
            }
            s
        };

        // Top line with optional non-empty title
        let top_line = if let Some(ref title) = self.title {
            let sanitized_title = sanitize_terminal_text_cow(title, false);
            let title_w = visible_width(&sanitized_title);
            if sanitized_title.is_empty() || title_w == 0 {
                build_plain_border(tl, tr)
            } else {
                let fitted = if title_w + 4 <= inner_width {
                    Some((Cow::Borrowed(sanitized_title.as_ref()), title_w))
                } else if inner_width >= 6 {
                    let truncated =
                        truncate_to_width(&sanitized_title, inner_width.saturating_sub(4), "…", false);
                    let trunc_w = visible_width(&truncated);
                    Some((Cow::Owned(truncated), trunc_w))
                } else {
                    None
                };
                if let Some((display_title, display_w)) = fitted {
                    let right_pad = inner_width.saturating_sub(display_w + 3);
                    let mut top_out = String::with_capacity(
                        self.border_color.len() * 2 + self.title_color.len() + inner_width + 24,
                    );
                    top_out.push_str(&self.border_color);
                    top_out.push(tl);
                    top_out.push(h);
                    top_out.push(' ');
                    if !self.title_color.is_empty() {
                        top_out.push_str("\x1b[0m");
                        top_out.push_str(&self.title_color);
                        top_out.push_str(&display_title);
                        top_out.push_str("\x1b[0m");
                        top_out.push_str(&self.border_color);
                    } else {
                        top_out.push_str(&display_title);
                    }
                    top_out.push(' ');
                    top_out.extend(std::iter::repeat_n(h, right_pad));
                    top_out.push(tr);
                    if !self.border_color.is_empty() {
                        top_out.push_str("\x1b[0m");
                    }
                    top_out
                } else {
                    build_plain_border(tl, tr)
                }
            }
        } else {
            build_plain_border(tl, tr)
        };
        lines.push(top_line);

        // Child lines with vertical borders. Paint only the border glyphs:
        // wrapping the whole line would tint plain child text (e.g. the prompt
        // input) with the border color, which is nearly invisible in dark themes.
        for child_line in child_lines {
            for raw_line in child_line.split('\n').map(|s| s.trim_end_matches('\r')) {
                let cleaned_line: Cow<'_, str> = if raw_line.contains('\r') {
                    Cow::Owned(raw_line.replace('\r', ""))
                } else {
                    Cow::Borrowed(raw_line)
                };
                let line = cleaned_line.as_ref();
                let line_w = visible_width(line);
                let (fitted, fitted_w) = if line_w > inner_width {
                    let has_cursor = line.contains(CURSOR_MARKER);
                    let mut truncated = truncate_to_width(line, inner_width, "", false);
                    let mut w = visible_width(&truncated);
                    if has_cursor {
                        if w >= inner_width {
                            let needs_reposition = match truncated.find(CURSOR_MARKER) {
                                None => true,
                                Some(pos) => {
                                    visible_width(&truncated[pos + CURSOR_MARKER.len()..]) == 0
                                }
                            };
                            if needs_reposition {
                                let stripped = truncated.replace(CURSOR_MARKER, "");
                                truncated = insert_cursor_before_last_visible_grapheme(&stripped);
                                w = visible_width(&truncated);
                            }
                        } else if !truncated.contains(CURSOR_MARKER) {
                            truncated.push_str(CURSOR_MARKER);
                        }
                    }
                    (Cow::Owned(truncated), w)
                } else if line_w == inner_width {
                    if let Some(pos) = line.find(CURSOR_MARKER) {
                        if visible_width(&line[pos + CURSOR_MARKER.len()..]) == 0 {
                            let stripped = line.replace(CURSOR_MARKER, "");
                            let adjusted = insert_cursor_before_last_visible_grapheme(&stripped);
                            (Cow::Owned(adjusted), line_w)
                        } else {
                            (Cow::Borrowed(line), line_w)
                        }
                    } else {
                        (Cow::Borrowed(line), line_w)
                    }
                } else {
                    (Cow::Borrowed(line), line_w)
                };
                let pad = inner_width.saturating_sub(fitted_w);
                let mut row = String::with_capacity(
                    border_edge.len() * 2 + fitted.len() + pad + 16,
                );
                row.push_str(&border_edge);
                row.push_str(&fitted);
                close_trailing_styles(&fitted, &mut row);
                row.extend(std::iter::repeat_n(' ', pad));
                row.push_str(&border_edge);
                lines.push(row);
            }
        }

        // Bottom line
        lines.push(build_plain_border(bl, br));

        lines
    }

    fn handle_key(&mut self, key: &str) -> bool {
        self.child.handle_key(key)
    }

    fn invalidate(&mut self) {
        self.child.invalidate();
    }
}

/// A pre-rendered set of lines, used for panels whose content is already width-fitted.
#[derive(Debug, Clone)]
pub struct RawLines {
    pub lines: Vec<String>,
}

impl Component for RawLines {
    fn render(&self, _width: usize) -> Vec<String> {
        self.lines.clone()
    }
}

/// Animated Braille spinner frames.
pub const BRAILLE_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Animated loader spinner with status message.
#[derive(Debug, Clone)]
pub struct Loader {
    pub label: String,
    pub frame: usize,
    pub theme: Theme,
}

impl Loader {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            frame: 0,
            theme: Theme::default(),
        }
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    pub fn tick(&mut self) {
        self.frame = (self.frame + 1) % BRAILLE_FRAMES.len();
    }
}

impl Component for Loader {
    fn render(&self, width: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        let spinner = BRAILLE_FRAMES[self.frame % BRAILLE_FRAMES.len()];
        let clean_label = sanitize_terminal_text_cow(&self.label, false);
        let line = format!(
            "{} {}",
            self.theme.fg(&self.theme.accent, spinner),
            clean_label
        );
        wrap_text_with_ansi(&line, width)
    }
}

/// Selectable item for `SelectList`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectItem {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    #[serde(default)]
    pub label_color: Option<String>,
}

impl SelectItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            label_color: None,
        }
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub fn with_label_color(mut self, color: impl Into<String>) -> Self {
        self.label_color = Some(color.into());
        self
    }
}

/// Interactive scrollable selection list with filtering.
#[derive(Debug, Clone)]
pub struct SelectList {
    /// The selectable items. Mutating this directly (for example with `push`)
    /// requires calling [`Self::invalidate_filter_cache`] so cached filtered
    /// indices are recomputed.
    pub items: Vec<SelectItem>,
    pub filter: String,
    pub selected: usize,
    pub max_visible: usize,
    pub theme: Theme,
    items_version: u64,
    filter_cache: ListFilterCache,
}

impl SelectList {
    pub fn new(items: Vec<SelectItem>, max_visible: usize) -> Self {
        Self::new_with_theme(items, max_visible, Theme::default())
    }

    pub fn new_with_theme(items: Vec<SelectItem>, max_visible: usize, theme: Theme) -> Self {
        Self {
            items,
            filter: String::new(),
            selected: 0,
            max_visible: max_visible.max(1),
            theme,
            items_version: 0,
            filter_cache: ListFilterCache::default(),
        }
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Clears the cached filtered indices so the next query recomputes them.
    pub fn invalidate_filter_cache(&self) {
        self.filter_cache.invalidate();
    }

    pub fn set_items(&mut self, items: Vec<SelectItem>) {
        self.items = items;
        self.selected = 0;
        self.items_version = self.items_version.wrapping_add(1);
        self.invalidate_filter_cache();
    }

    pub fn set_filter(&mut self, filter: &str) {
        self.filter = filter.to_string();
        self.selected = 0;
        self.invalidate_filter_cache();
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        self.with_filtered_indices(<[usize]>::to_vec)
    }

    fn compute_filtered_indices(&self) -> Vec<usize> {
        crate::fuzzy::fuzzy_filter_indexed(&self.items, &self.filter, |item| {
            if let Some(desc) = &item.description {
                format!("{} {} {}", item.label, item.id, desc)
            } else {
                format!("{} {}", item.label, item.id)
            }
        })
        .into_iter()
        .map(|(idx, _)| idx)
        .collect()
    }

    fn with_filtered_indices<R>(&self, f: impl FnOnce(&[usize]) -> R) -> R {
        let filter_is_empty = self.filter.trim().is_empty();
        self.filter_cache.with_indices(
            &self.filter,
            self.items_version,
            self.items.len(),
            || {
                if filter_is_empty {
                    (0..self.items.len()).collect()
                } else {
                    self.compute_filtered_indices()
                }
            },
            f,
        )
    }

    fn filtered_len(&self) -> usize {
        self.with_filtered_indices(<[usize]>::len)
    }

    pub fn move_up(&mut self) {
        let len = self.filtered_len();
        if len > 0 {
            let cur = self.selected.min(len - 1);
            if cur == 0 {
                self.selected = len - 1;
            } else {
                self.selected = cur - 1;
            }
        }
    }

    pub fn move_down(&mut self) {
        let len = self.filtered_len();
        if len > 0 {
            let cur = self.selected.min(len - 1);
            self.selected = (cur + 1) % len;
        }
    }

    pub fn page_up(&mut self) {
        let len = self.filtered_len();
        if len == 0 {
            return;
        }
        let cur = self.selected.min(len - 1);
        self.selected = cur.saturating_sub(self.max_visible);
    }

    pub fn page_down(&mut self) {
        let len = self.filtered_len();
        if len == 0 {
            return;
        }
        let cur = self.selected.min(len - 1);
        self.selected = (cur + self.max_visible).min(len - 1);
    }

    pub fn selected_item(&self) -> Option<&SelectItem> {
        self.with_filtered_indices(|filtered| {
            if filtered.is_empty() {
                return None;
            }
            let sel = self.selected.min(filtered.len() - 1);
            self.items.get(filtered[sel])
        })
    }

    /// Returns `(start, end, filtered_indices)` for the currently visible viewport rows.
    pub fn visible_range(&self) -> (usize, usize, Vec<usize>) {
        let filtered = self.filtered_indices();
        let (start, end) = Self::visible_bounds(self.selected, self.max_visible, filtered.len());
        (start, end, filtered)
    }

    fn visible_bounds(selected: usize, max_visible: usize, total: usize) -> (usize, usize) {
        if total == 0 {
            return (0, 0);
        }
        let clamped_sel = selected.min(total - 1);
        let max_vis = max_visible.max(1).min(total);
        let start = clamped_sel
            .saturating_sub(max_vis / 2)
            .min(total.saturating_sub(max_vis));
        let end = (start + max_vis).min(total);
        (start, end)
    }

    /// Renders pre-filtered rows using the provided `theme` and `max_visible` cap without cloning the list.
    pub fn render_with_filtered(
        &self,
        width: usize,
        theme: &Theme,
        max_visible: usize,
        filtered: &[usize],
    ) -> (Vec<String>, usize, usize) {
        if width == 0 {
            return (Vec::new(), 0, 0);
        }
        let valid_filtered: Cow<'_, [usize]> = if filtered.iter().all(|&idx| idx < self.items.len())
        {
            Cow::Borrowed(filtered)
        } else {
            Cow::Owned(
                filtered
                    .iter()
                    .copied()
                    .filter(|&idx| idx < self.items.len())
                    .collect(),
            )
        };
        let (start, end) = Self::visible_bounds(self.selected, max_visible, valid_filtered.len());
        if valid_filtered.is_empty() {
            if self.filter.trim().is_empty() {
                return (
                    vec![truncate_to_width(
                        &format!("  {}", theme.fg(&theme.dim, "No matching items")),
                        width,
                        "...",
                        false,
                    )],
                    0,
                    0,
                );
            }
            let clean_filter = sanitize_terminal_text_cow(self.filter.trim(), false);
            let msg = format!(
                "No match for '{clean_filter}' · Backspace or Esc to clear"
            );
            let wrap_w = width.saturating_sub(4).max(1);
            let lines = wrap_text_with_ansi(&msg, wrap_w)
                .into_iter()
                .map(|w| {
                    truncate_to_width(
                        &format!("  {}", theme.fg(&theme.dim, &w)),
                        width,
                        "...",
                        false,
                    )
                })
                .collect();
            return (lines, 0, 0);
        }

        let selected = self.selected.min(valid_filtered.len() - 1);

        let label_cap = width.saturating_sub(2).clamp(1, 36);
        let max_label_width = valid_filtered
            .iter()
            .filter_map(|&idx| self.items.get(idx))
            .map(|item| {
                let clean = sanitize_terminal_text_cow(&item.label, false);
                visible_width(&clean)
            })
            .max()
            .unwrap_or(12)
            .clamp(10.min(label_cap), label_cap);

        let mut lines = Vec::with_capacity(end.saturating_sub(start));
        let reset = theme.reset();
        let bg = theme.selected_bg.as_str();
        for (vis_idx, &item_idx) in valid_filtered[start..end].iter().enumerate() {
            let actual_idx = start + vis_idx;
            let item = &self.items[item_idx];
            let is_selected = actual_idx == selected;

            let raw_clean_label = sanitize_terminal_text_cow(&item.label, false);
            let raw_label_len = visible_width(&raw_clean_label);
            let (clean_label, label_len) = if raw_label_len > max_label_width {
                let truncated = truncate_to_width(&raw_clean_label, max_label_width, "...", false);
                let w = visible_width(&truncated);
                (Cow::Owned(truncated), w)
            } else {
                (raw_clean_label, raw_label_len)
            };
            let label_pad_len = max_label_width.saturating_sub(label_len);
            let raw_clean_desc =
                sanitize_terminal_text_cow(item.description.as_deref().unwrap_or(""), false);
            let desc_budget = width.saturating_sub(2 + max_label_width + 2);
            let (clean_desc, desc_len) = if desc_budget == 0 || raw_clean_desc.is_empty() {
                (Cow::Borrowed(""), 0)
            } else {
                let raw_desc_w = visible_width(&raw_clean_desc);
                if raw_desc_w > desc_budget {
                    let truncated = truncate_to_width(&raw_clean_desc, desc_budget, "...", false);
                    let w = visible_width(&truncated);
                    (Cow::Owned(truncated), w)
                } else {
                    (raw_clean_desc, raw_desc_w)
                }
            };
            let has_desc = !clean_desc.is_empty();
            let sep_w = if has_desc { 2 } else { 0 };
            let used = 2 + label_len + label_pad_len + sep_w + desc_len;
            let tail_pad_len = width.saturating_sub(used);
            let label_color = if theme.color_profile == crate::ColorProfile::None {
                ""
            } else {
                item.label_color.as_deref().unwrap_or(&theme.text)
            };

            let mut line = String::with_capacity(width + 64);
            if is_selected {
                line.push_str(bg);
                line.push_str(&theme.accent);
                line.push_str("▎ ");
                line.push_str(reset);
                line.push_str(bg);
                line.push_str(theme.bold_open());
                line.push_str(label_color);
                line.push_str(&clean_label);
                line.extend(std::iter::repeat_n(' ', label_pad_len));
                if has_desc {
                    line.push_str("  ");
                    line.push_str(reset);
                    line.push_str(bg);
                    line.push_str(&theme.dim);
                    line.push_str(&clean_desc);
                } else {
                    line.push_str(reset);
                    line.push_str(bg);
                }
                line.extend(std::iter::repeat_n(' ', tail_pad_len));
                line.push_str(reset);
            } else {
                line.push_str("  ");
                line.push_str(label_color);
                line.push_str(&clean_label);
                line.extend(std::iter::repeat_n(' ', label_pad_len));
                if has_desc {
                    line.push_str("  ");
                    line.push_str(reset);
                    line.push_str(&theme.dim);
                    line.push_str(&clean_desc);
                    line.extend(std::iter::repeat_n(' ', tail_pad_len));
                    line.push_str(reset);
                } else {
                    line.push_str(reset);
                    line.extend(std::iter::repeat_n(' ', tail_pad_len));
                }
            }

            if used > width {
                lines.push(truncate_to_width(&line, width, "...", false));
            } else {
                lines.push(line);
            }
        }

        (lines, start, end)
    }
}

impl Component for SelectList {
    fn render(&self, width: usize) -> Vec<String> {
        self.with_filtered_indices(|filtered| {
            self.render_with_filtered(width, &self.theme, self.max_visible, filtered)
                .0
        })
    }

    fn handle_key(&mut self, key: &str) -> bool {
        match key {
            "up" => {
                self.move_up();
                true
            }
            "down" => {
                self.move_down();
                true
            }
            "pageup" => {
                self.page_up();
                true
            }
            "pagedown" => {
                self.page_down();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bordered_box_child_text_does_not_inherit_border_color() {
        let boxed = BorderedBox::new(Box::new(Text::new("hi")))
            .with_border_color("\x1b[38;2;1;2;3m")
            .with_title("T");
        let lines = boxed.render(20);
        let content = lines.iter().find(|l| l.contains("hi")).unwrap();
        assert!(
            content.contains("\x1b[0mhi"),
            "child text must be painted with its own/default color, not the border color: {content:?}"
        );
    }

    #[test]
    fn bordered_box_uses_theme_colors_without_changing_width() {
        let boxed = BorderedBox::new(Box::new(Text::new("hi")))
            .with_border_color("\x1b[38;2;1;2;3m")
            .with_title_color("\x1b[38;2;4;5;6m")
            .with_title("T");
        let lines = boxed.render(20);
        let joined = lines.join("\n");
        assert!(joined.contains("\x1b[38;2;1;2;3m"));
        assert!(joined.contains("\x1b[38;2;4;5;6m"));
        assert!(lines.iter().all(|l| crate::ansi::visible_width(l) == 20), "{lines:?}");
    }

    #[test]
    fn bordered_box_truncates_long_title_instead_of_dropping_it() {
        let boxed = BorderedBox::new(Box::new(Text::new("body")))
            .with_title("VeryLongSectionTitle");
        // width = 14 => inner_width = 12 (>= 6); max title width = 8 ("VeryLon…")
        let lines = boxed.render(14);
        assert_eq!(crate::ansi::visible_width(&lines[0]), 14, "{lines:?}");
        assert!(lines[0].contains("VeryLon\u{2026}"), "{lines:?}");

        // width = 7 => inner_width = 5 (< 6); drops title cleanly without panic or overflow
        let narrow = boxed.render(7);
        assert_eq!(crate::ansi::visible_width(&narrow[0]), 7, "{narrow:?}");
        assert!(!narrow[0].contains("Very"), "{narrow:?}");
    }

    #[test]
    fn select_list_selected_row_uses_selected_bg_and_full_width() {
        let mut list = SelectList::new(
            vec![SelectItem::new("a", "Alpha").with_description("first")],
            5,
        );
        list.theme.selected_bg = "\x1b[48;2;9;9;9m".to_string();
        let lines = list.render(30);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\x1b[48;2;9;9;9m"), "{:?}", lines[0]);
        assert!(lines[0].contains('▎'), "{:?}", lines[0]);
        assert_eq!(crate::ansi::visible_width(&lines[0]), 30);
    }

    #[test]
    fn raw_lines_returns_input_verbatim() {
        let raw = RawLines {
            lines: vec!["a".into(), "b".into()],
        };
        assert_eq!(raw.render(10), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn test_select_list_out_of_bounds_highlights_clamped_item() {
        let items = vec![
            SelectItem::new("1", "Apple"),
            SelectItem::new("2", "Banana"),
        ];
        let mut list = SelectList::new(items, 5);
        list.selected = 10;
        let lines = list.render(30);
        assert!(lines[1].contains('▎'));
        assert!(lines[1].contains("Banana"));
        assert_eq!(
            list.selected_item().map(|it| it.label.as_str()),
            Some("Banana")
        );
    }

    #[test]
    fn test_select_list_viewport_centering() {
        let items: Vec<SelectItem> = (0..10)
            .map(|i| SelectItem::new(i.to_string(), format!("Item {i}")))
            .collect();
        let mut list = SelectList::new(items, 5);
        list.selected = 3;
        let lines = list.render(30);
        assert_eq!(lines.len(), 5);
        // Centered window for selected=3 with max_visible=5 should start at 1 (3 - 5/2 = 1) -> Items 1, 2, 3, 4, 5
        assert!(lines[0].contains("Item 1"));
        assert!(lines[2].contains("Item 3"));
        assert!(lines[2].contains('▎'));
        assert!(lines[4].contains("Item 5"));
    }

    #[test]
    fn test_select_list_page_up_page_down() {
        let items: Vec<SelectItem> = (0..12)
            .map(|i| SelectItem::new(i.to_string(), format!("Item {i}")))
            .collect();
        let mut list = SelectList::new(items, 5);
        assert_eq!(list.selected, 0);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 5);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 10);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 11); // clamped to total - 1

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 6);

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 1);

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 0); // clamped to 0
    }

    #[test]
    fn test_select_list_visible_range_tracks_scroll_and_filter() {
        let items: Vec<SelectItem> = (0..8)
            .map(|i| SelectItem::new(format!("id{i}"), format!("Option {i}")))
            .collect();
        let mut list = SelectList::new(items, 4);
        list.selected = 5;
        let (start, end, filtered) = list.visible_range();
        assert_eq!((start, end), (3, 7));
        let rendered = list.render(40);
        assert_eq!(rendered.len(), 4);
        for (row_idx, pos) in (start..end).enumerate() {
            let expected = &list.items[filtered[pos]].label;
            assert!(rendered[row_idx].contains(expected));
        }

        list.set_filter("Option 6");
        let (fstart, fend, ffiltered) = list.visible_range();
        assert_eq!((fstart, fend), (0, 1));
        assert_eq!(ffiltered, vec![6]);
    }

    #[test]
    fn select_list_sanitizes_ansi_osc_and_bidi_in_label_and_description() {
        let item = SelectItem::new("id1", "\x1b]0;pwn\x07\x1b[31mModel\u{202E}X\x1b[0m")
            .with_description("\x1b]52;c;AAAA\x07desc\u{2066}hidden\u{2069}");
        let list = SelectList::new(vec![item], 4);
        let lines = list.render(50);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains("\x1b]0;"), "OSC title must be stripped: {:?}", lines[0]);
        assert!(!lines[0].contains("\x1b]52;"), "OSC 52 must be stripped: {:?}", lines[0]);
        assert!(!lines[0].contains('\u{202E}'), "Bidi override must be stripped: {:?}", lines[0]);
        assert!(!lines[0].contains('\u{2066}'), "Bidi isolate must be stripped: {:?}", lines[0]);
        let plain = crate::ansi::strip_ansi(&lines[0]);
        assert!(plain.contains("ModelX"), "{plain:?}");
        assert!(plain.contains("deschidden"), "{plain:?}");
    }

    #[test]
    fn select_list_empty_filter_sanitizes_escape_and_bidi_in_no_match_message() {
        let mut list = SelectList::new(vec![SelectItem::new("id1", "Alpha")], 4);
        list.set_filter("\x1b]0;pwn\x07\x1b[31mbad\u{202E}");
        let lines = list.render(60);
        let joined = lines.join("\n");
        assert!(!joined.contains("\x1b]0;"), "OSC leaked: {joined:?}");
        assert!(!joined.contains("\x1b[31m"), "CSI leaked: {joined:?}");
        assert!(!joined.contains('\u{202E}'), "Bidi leaked: {joined:?}");
        let plain = crate::ansi::strip_ansi(&joined);
        assert!(plain.contains("No match for 'bad'"), "{plain:?}");
    }

    #[test]
    fn text_render_handles_zero_width_and_zero_inner_width() {
        assert!(Text::new("hello").render(0).is_empty());
        let lines = Text::new("line1\nline2").with_padding(2).render(4);
        for l in &lines {
            assert!(!l.contains('\n'), "raw newline leaked: {l:?}");
            assert!(crate::ansi::visible_width(l) <= 4, "overflow: {l:?}");
        }
    }

    #[test]
    fn bordered_box_truncates_overflow_preserving_cursor_and_pads_before_border_color() {
        struct FixedLines(Vec<String>);
        impl Component for FixedLines {
            fn render(&self, _width: usize) -> Vec<String> {
                self.0.clone()
            }
        }

        let boxed = BorderedBox::new(Box::new(FixedLines(vec![format!(
            "abcdef{}",
            crate::tui::CURSOR_MARKER
        )])));
        let lines = boxed.render(7); // inner_width = 5
        assert_eq!(crate::ansi::visible_width(&lines[1]), 7, "{lines:?}");
        assert!(
            lines[1].contains(crate::tui::CURSOR_MARKER),
            "cursor marker dropped during truncation: {:?}",
            lines[1]
        );

        let boxed_cursor = BorderedBox::new(Box::new(FixedLines(vec![format!(
            "> hi{}",
            crate::tui::CURSOR_MARKER
        )])))
        .with_border_color("\x1b[38;2;1;2;3m");
        let rendered = boxed_cursor.render(20);
        let mut term = crate::tui::MockTerminal::new(20, 5);
        let mut tui = crate::tui::TuiRenderer::new();
        tui.render_frame(&mut term, rendered, false).unwrap();
        let out = term.full_output();
        assert!(
            out.contains("> hi\x1b[7m \x1b[27m"),
            "fake cursor must sit on uncolored pad space before border_color: {out:?}"
        );
        assert!(
            !out.contains("\x1b[7m│\x1b[27m"),
            "fake cursor must not invert right border: {out:?}"
        );

        // Background/inverse child styling must reset before padding & right border; title resets border attrs.
        let bg_box = BorderedBox::new(Box::new(FixedLines(vec!["\x1b[41mhi".to_string()])))
            .with_border_color("\x1b[2;37m")
            .with_title_color("\x1b[33m")
            .with_title("T");
        let bg_lines = bg_box.render(10);
        assert!(
            bg_lines[0].contains("\x1b[0m\x1b[33mT"),
            "title must reset border attributes first: {:?}",
            bg_lines[0]
        );
        assert!(
            bg_lines[1].contains("\x1b[41mhi\x1b[0m"),
            "child bg must reset before pad and right border: {:?}",
            bg_lines[1]
        );

        // SelectList must ignore out-of-bounds filtered indices and clamp labels > 36 cols.
        let sl = SelectList::new(
            vec![SelectItem::new("id", "x".repeat(50)).with_description("desc")],
            5,
        );
        let (sl_lines, sl_start, sl_end) = sl.render_with_filtered(60, &Theme::dark(), 5, &[0, 99]);
        assert_eq!((sl_start, sl_end), (0, 1));
        let plain_row = crate::ansi::strip_ansi(&sl_lines[0]);
        assert!(
            plain_row.contains("desc"),
            "long label must truncate to max_label_width so description aligns: {plain_row:?}"
        );
    }

    #[test]
    fn loader_sanitization_text_narrow_bordered_empty_title_newlines_and_select_list_edge_cases() {
        // 1. Loader::render sanitizes label
        let loader = Loader::new("\x1b]52;c;AAAA\x07\x1b[31mRunning\u{202E}...");
        let loader_out = loader.render(40).join("\n");
        assert!(!loader_out.contains("\x1b]52;"));
        assert!(!loader_out.contains("\x1b[31m"));
        assert!(!loader_out.contains('\u{202E}'));

        // 2. Text::render does not vanish when width <= padding_x * 2
        let text_lines = Text::new("hi").with_padding(2).render(4);
        assert!(text_lines.join("").contains("hi"), "{text_lines:?}");

        // 3. BorderedBox: empty title omits blank gap; embedded '\n' splits; overflow cursor does not hit right border
        struct RawChild(Vec<String>);
        impl Component for RawChild {
            fn render(&self, _width: usize) -> Vec<String> {
                self.0.clone()
            }
        }
        let empty_title = BorderedBox::new(Box::new(RawChild(vec!["a\nb".into()]))).with_title("");
        let et_lines = empty_title.render(10);
        assert!(!et_lines[0].contains(' '), "empty title added spaces: {:?}", et_lines[0]);
        assert_eq!(et_lines.len(), 4);

        let overflow_cursor = BorderedBox::new(Box::new(RawChild(vec![format!(
            "abcdef{CURSOR_MARKER}"
        )])));
        let oc_lines = overflow_cursor.render(7);
        let mut term = crate::tui::MockTerminal::new(7, 3);
        let mut tui = crate::tui::TuiRenderer::new();
        tui.render_frame(&mut term, oc_lines, false).unwrap();
        assert!(!term.full_output().contains("\x1b[7m│\x1b[27m"));

        // Exact inner_width line ending in CURSOR_MARKER must not invert right border │
        let exact_cursor = BorderedBox::new(Box::new(RawChild(vec![format!(
            "> 123{CURSOR_MARKER}"
        )])));
        let ec_lines = exact_cursor.render(7);
        let mut term2 = crate::tui::MockTerminal::new(7, 3);
        let mut tui2 = crate::tui::TuiRenderer::new();
        tui2.render_frame(&mut term2, ec_lines, false).unwrap();
        let ec_out = term2.full_output();
        assert!(!ec_out.contains("\x1b[7m│\x1b[27m"), "{ec_out:?}");
        assert!(ec_out.contains("\x1b[7m3\x1b[27m"), "{ec_out:?}");

        // 4. SelectList: width==0 empty; no-desc tight width keeps label intact; desc_budget==0 drops desc
        let sl_empty_desc = SelectList::new(vec![SelectItem::new("id", "1234567890")], 4);
        assert!(sl_empty_desc.render(0).is_empty());
        let plain13 = crate::ansi::strip_ansi(&sl_empty_desc.render(13)[0]);
        assert!(plain13.contains("1234567890"), "label truncated unnecessarily: {plain13:?}");

        let sl_drop_desc = SelectList::new(
            vec![SelectItem::new("id", "1234567890").with_description("long description")],
            4,
        );
        let plain14 = crate::ansi::strip_ansi(&sl_drop_desc.render(14)[0]);
        assert!(!plain14.contains("long"), "desc_budget==0 leaked description: {plain14:?}");

        // 5. BorderedBox: mid-line '\r' stripped, zero-width title omits gaps, wide-char truncation keeps EOL cursor on pad, OSC8-only avoids \x1b[0m
        let cr_box = BorderedBox::new(Box::new(RawChild(vec!["foo\rbar".into()]))).with_title("\u{200B}");
        let cr_lines = cr_box.render(12);
        assert!(!cr_lines[0].contains(' '), "zero-width title added spaces: {:?}", cr_lines[0]);
        assert!(!cr_lines[1].contains('\r'), "mid-line CR leaked: {:?}", cr_lines[1]);

        let wide_trunc = BorderedBox::new(Box::new(RawChild(vec![format!("a\u{4E16}{CURSOR_MARKER}")])));
        let wt_lines = wide_trunc.render(4); // inner_width = 2; 'a' (1) fits, '\u{4E16}' (2) doesn't -> w=1 < inner_width=2 -> pad=1
        assert!(
            wt_lines[1].contains(CURSOR_MARKER),
            "wide-char truncation must preserve CURSOR_MARKER: {:?}",
            wt_lines[1]
        );
        let mut term3 = crate::tui::MockTerminal::new(4, 3);
        let mut tui3 = crate::tui::TuiRenderer::new();
        tui3.render_frame(&mut term3, wt_lines, false).unwrap();
        let wt_out = term3.full_output();
        assert!(!wt_out.contains("\x1b[7ma\x1b[27m"), "cursor moved off pad onto 'a': {wt_out:?}");

        let mut osc_only_out = String::new();
        close_trailing_styles("\x1b]8;;https://example.com\x07link", &mut osc_only_out);
        assert_eq!(osc_only_out, "\x1b]8;;\x07");
    }

    #[test]
    fn filter_cache_serves_navigation_without_recomputing_and_invalidates_on_set_items_or_direct_len_change()
    {
        let mut list = SelectList::new(
            vec![
                SelectItem::new("item-a", "item-a"),
                SelectItem::new("alpha", "alpha"),
            ],
            5,
        );
        list.set_filter("item");
        assert_eq!(list.filtered_len(), 1);
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-a"));
        // Repeated navigation/queries reuse cached indices.
        list.move_down();
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-a"));
        assert_eq!(list.render(30).len(), 1);

        // set_items with same length must invalidate via items_version.
        list.set_items(vec![
            SelectItem::new("alpha", "alpha"),
            SelectItem::new("item-b", "item-b"),
        ]);
        assert_eq!(list.filtered_len(), 1);
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-b"));
        let rendered = list.render(30);
        assert!(crate::ansi::strip_ansi(&rendered[0]).contains("item-b"));

        // Direct items.push changes items_len, detecting stale indices without set_items.
        list.items.push(SelectItem::new("item-c", "item-c"));
        assert_eq!(list.filtered_len(), 2);
        list.move_down();
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-c"));
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-c"));
    }
}

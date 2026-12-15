//! Two-column settings list with description pane and value cycling,
//! ported from TypeScript `packages/tui/src/components/settings-list.ts`.

use std::borrow::Cow;

use super::filter_cache::ListFilterCache;
use crate::ansi::{
    sanitize_terminal_text_cow, truncate_to_width, visible_width, wrap_text_with_ansi,
};
use crate::fuzzy::fuzzy_filter_indexed;
use crate::theme::Theme;
use crate::tui::Component;

/// Row-to-item mapping for clickable settings rows: `(row_index -> (filtered_pos, setting_id))`.
pub type SettingsListRowMap = Vec<Option<(usize, String)>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingItem {
    pub id: String,
    pub label: String,
    pub category: Option<String>,
    pub description: Option<String>,
    pub current_value: String,
    pub values: Vec<String>,
    pub value_descriptions: Vec<(String, String)>,
}

impl SettingItem {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        current_value: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            category: None,
            description: None,
            current_value: current_value.into(),
            values: Vec::new(),
            value_descriptions: Vec::new(),
        }
    }

    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub fn with_values(mut self, values: Vec<String>) -> Self {
        self.values = values;
        self
    }

    pub fn with_value_descriptions(mut self, descriptions: Vec<(String, String)>) -> Self {
        self.value_descriptions = descriptions;
        self
    }

    /// Returns the per-value explanation for the active value, when defined.
    pub fn current_value_description(&self) -> Option<&str> {
        self.value_descriptions
            .iter()
            .find(|(val, _)| val == &self.current_value)
            .map(|(_, desc)| desc.as_str())
    }
}

/// Two-column interactive settings list.
#[derive(Debug, Clone)]
pub struct SettingsList {
    /// The settings shown by the list. Mutating this directly requires calling
    /// [`Self::invalidate_filter_cache`] so cached filtered indices are recomputed.
    pub items: Vec<SettingItem>,
    pub selected: usize,
    pub max_visible: usize,
    pub max_height: Option<usize>,
    pub filter: String,
    pub theme: Theme,
    pub status_message: Option<(String, bool)>,
    items_version: u64,
    filter_cache: ListFilterCache,
}

impl SettingsList {
    pub fn new(items: Vec<SettingItem>, max_visible: usize) -> Self {
        Self {
            items,
            selected: 0,
            max_visible: max_visible.max(1),
            max_height: None,
            filter: String::new(),
            theme: Theme::default(),
            status_message: None,
            items_version: 0,
            filter_cache: ListFilterCache::default(),
        }
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Sets an inline feedback banner (`is_error = true` renders with error styling).
    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    /// Clears the inline feedback banner.
    pub fn clear_status(&mut self) {
        self.status_message = None;
    }

    /// Clears the cached filtered indices so the next query recomputes them.
    pub fn invalidate_filter_cache(&self) {
        self.filter_cache.invalidate();
    }

    pub fn set_items(&mut self, items: Vec<SettingItem>) {
        self.items = items;
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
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
        fuzzy_filter_indexed(&self.items, &self.filter, |item| {
            let extra_cap = item.category.as_ref().map_or(0, |s| s.len() + 1)
                + item.description.as_ref().map_or(0, |s| s.len() + 1)
                + item.values.iter().map(|v| v.len() + 1).sum::<usize>()
                + item.current_value.len()
                + 2;
            let mut buf = String::with_capacity(item.label.len() + item.id.len() + extra_cap);
            buf.push_str(&item.label);
            buf.push(' ');
            buf.push_str(&item.id);
            if let Some(cat) = &item.category {
                buf.push(' ');
                buf.push_str(cat);
            }
            if let Some(desc) = &item.description {
                buf.push(' ');
                buf.push_str(desc);
            }
            for v in &item.values {
                buf.push(' ');
                buf.push_str(v);
            }
            if !item.values.contains(&item.current_value) {
                buf.push(' ');
                buf.push_str(&item.current_value);
            }
            buf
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

    pub fn selected_item(&self) -> Option<&SettingItem> {
        self.with_filtered_indices(|filtered| {
            if filtered.is_empty() {
                return None;
            }
            let sel = self.selected.min(filtered.len() - 1);
            self.items.get(filtered[sel])
        })
    }

    fn cycle_with_delta(&mut self, forward: bool) -> Option<(String, String)> {
        let idx = self.with_filtered_indices(|filtered| {
            if filtered.is_empty() {
                return None;
            }
            let sel = self.selected.min(filtered.len() - 1);
            Some(filtered[sel])
        })?;
        let item = self.items.get_mut(idx)?;

        if item.values.is_empty() {
            return None;
        }

        let next_idx = match item
            .values
            .iter()
            .position(|v| v == &item.current_value)
        {
            Some(curr_idx) => {
                if forward {
                    (curr_idx + 1) % item.values.len()
                } else if curr_idx == 0 {
                    item.values.len() - 1
                } else {
                    curr_idx - 1
                }
            }
            None => {
                if forward {
                    0
                } else {
                    item.values.len() - 1
                }
            }
        };
        let new_val = item.values[next_idx].clone();
        item.current_value = new_val.clone();
        self.items_version = self.items_version.wrapping_add(1);
        Some((item.id.clone(), new_val))
    }

    /// Cycle the currently selected item's value forward to the next in `values`.
    /// Returns `Some((id, new_value))` if a cycle occurred.
    pub fn cycle_current(&mut self) -> Option<(String, String)> {
        self.cycle_with_delta(true)
    }

    /// Cycle the currently selected item's value backward to the previous in `values`.
    /// Returns `Some((id, new_value))` if a cycle occurred.
    pub fn cycle_prev(&mut self) -> Option<(String, String)> {
        self.cycle_with_delta(false)
    }
    fn render_option_chips(&self, item: &SettingItem, width: usize, theme: &Theme) -> Vec<String> {
        let label_prefix = format!("  {} ", theme.fg(&theme.muted, "Options:"));
        let mut active_cont_prefix = "           ";
        let mut active_cont_width = 11usize;
        let mut lines = Vec::new();
        let mut current = label_prefix;
        let mut cur_width = active_cont_width;
        let mut has_chip_on_line = false;

        for v in &item.values {
            let is_active = v == &item.current_value;
            let clean_v = sanitize_terminal_text_cow(v, false);
            let plain_len = visible_width(&clean_v) + if is_active { 2 } else { 0 };
            let styled = if is_active {
                format!(
                    "{}{}[{}]{}",
                    theme.bold_open(),
                    theme.accent,
                    clean_v,
                    theme.reset()
                )
            } else {
                theme.fg(&theme.dim, &clean_v)
            };
            let gap = if has_chip_on_line { 2 } else { 0 };
            if !has_chip_on_line && cur_width + plain_len > width && width > 4 {
                let header = format!("  {}", theme.fg(&theme.muted, "Options:"));
                lines.push(if width < 10 {
                    truncate_to_width(&header, width, "...", false)
                } else {
                    header
                });
                active_cont_prefix = "    ";
                active_cont_width = 4;
                current = format!("{active_cont_prefix}{styled}");
                cur_width = active_cont_width + plain_len;
                has_chip_on_line = true;
            } else if has_chip_on_line && cur_width + gap + plain_len > width {
                lines.push(if cur_width > width {
                    truncate_to_width(&current, width, "...", false)
                } else {
                    current
                });
                current = format!("{active_cont_prefix}{styled}");
                cur_width = active_cont_width + plain_len;
            } else {
                if has_chip_on_line {
                    current.push_str("  ");
                    cur_width += 2;
                }
                current.push_str(&styled);
                cur_width += plain_len;
                has_chip_on_line = true;
            }
        }
        if has_chip_on_line {
            lines.push(if cur_width > width {
                truncate_to_width(&current, width, "...", false)
            } else {
                current
            });
        }
        lines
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

    fn precompute_inspector(
        &self,
        item: &SettingItem,
        width: usize,
        theme: &Theme,
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let chip_lines = if item.values.is_empty() {
            Vec::new()
        } else {
            self.render_option_chips(item, width, theme)
        };
        let desc_lines = item
            .description
            .as_deref()
            .map(|desc| {
                let clean_desc = sanitize_terminal_text_cow(desc, false);
                let wrap_w = width.saturating_sub(4).clamp(1, width.saturating_sub(2).max(1));
                wrap_text_with_ansi(&clean_desc, wrap_w)
                    .into_iter()
                    .map(|w| {
                        let row = format!("  {}", theme.fg(&theme.muted, &w));
                        if 2 + visible_width(&w) > width {
                            truncate_to_width(&row, width, "...", false)
                        } else {
                            row
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let val_desc_lines = item
            .current_value_description()
            .map(|val_desc| {
                let clean_val_desc = sanitize_terminal_text_cow(val_desc, false);
                let wrap_w = width.saturating_sub(6).clamp(1, width.saturating_sub(4).max(1));
                wrap_text_with_ansi(&clean_val_desc, wrap_w)
                    .into_iter()
                    .enumerate()
                    .map(|(idx, w)| {
                        let prefix = if idx == 0 { "  ▸ " } else { "    " };
                        let row = format!("{prefix}{}", theme.fg(&theme.dim, &w));
                        if 4 + visible_width(&w) > width {
                            truncate_to_width(&row, width, "...", false)
                        } else {
                            row
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        (chip_lines, desc_lines, val_desc_lines)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_with_layout_and_map(
        &self,
        width: usize,
        max_visible: usize,
        include_categories: bool,
        include_description: bool,
        filtered: &[usize],
        max_label_width: usize,
        theme: &Theme,
        precomputed: Option<(Vec<String>, Vec<String>, Vec<String>)>,
    ) -> (Vec<String>, Vec<Option<(usize, String)>>) {
        let filter_active = !self.filter.trim().is_empty();
        if filtered.is_empty() {
            if !filter_active {
                return (
                    vec![truncate_to_width(
                        "  No matching settings",
                        width,
                        "...",
                        false,
                    )],
                    vec![None],
                );
            }
            let clean_filter = sanitize_terminal_text_cow(self.filter.trim(), false);
            let msg = format!(
                "No match for '{}' · Backspace or Esc to clear",
                clean_filter
            );
            let wrap_w = width.saturating_sub(4).max(1);
            let mut lines: Vec<String> = wrap_text_with_ansi(&msg, wrap_w)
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
            lines.push(String::new());
            lines.push(truncate_to_width(
                &format!(
                    "  {}",
                    theme.fg(
                        &theme.dim,
                        "↑↓ Move · ←→/Enter Change · Backspace · Esc Clear filter",
                    )
                ),
                width,
                "...",
                false,
            ));
            let row_map = vec![None; lines.len()];
            return (lines, row_map);
        }

        let total = filtered.len();
        let selected = self.selected.min(total - 1);
        let max_vis = max_visible.max(1).min(total);
        let (start, end) = Self::visible_bounds(selected, max_vis, total);

        let show_categories = include_categories && !filter_active;
        let mut last_category: Option<&str> = None;
        let mut lines = Vec::new();
        let mut row_map: Vec<Option<(usize, String)>> = Vec::new();
        let mut row = String::with_capacity(width + 128);
        for (vis_idx, &item_idx) in filtered[start..end].iter().enumerate() {
            let actual_idx = start + vis_idx;
            let item = &self.items[item_idx];
            if show_categories {
                if let Some(cat) = item.category.as_deref() {
                    if last_category != Some(cat) {
                        let clean_cat = sanitize_terminal_text_cow(cat, false);
                        lines.push(truncate_to_width(
                            &format!("  {}", theme.fg(&theme.muted, &clean_cat)),
                            width,
                            "...",
                            false,
                        ));
                        row_map.push(None);
                        last_category = Some(cat);
                    }
                }
            }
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
            let clean_val = sanitize_terminal_text_cow(&item.current_value, false);
            let has_cycle = is_selected && item.values.len() > 1;
            let label_pad_len = max_label_width.saturating_sub(label_len);
            let value_len = visible_width(&clean_val) + if has_cycle { 4 } else { 0 };
            let used = 2 + label_len + label_pad_len + 2 + value_len;
            let tail_pad_len = width.saturating_sub(used);
            let reset = theme.reset();
            let bg = theme.selected_bg.as_str();

            row.clear();
            if is_selected {
                row.push_str(bg);
                row.push_str(&theme.accent);
                row.push_str("▎ ");
                row.push_str(reset);
                row.push_str(bg);
                row.push_str(theme.bold_open());
                row.push_str(&theme.text);
                row.push_str(&clean_label);
                row.extend(std::iter::repeat_n(' ', label_pad_len));
                row.push_str("  ");
                row.push_str(reset);
                row.push_str(bg);
                row.push_str(&theme.accent);
                if has_cycle {
                    row.push_str("‹ ");
                    row.push_str(&clean_val);
                    row.push_str(" ›");
                } else {
                    row.push_str(&clean_val);
                }
                row.extend(std::iter::repeat_n(' ', tail_pad_len));
                row.push_str(reset);
            } else {
                let val_color = match item.current_value.as_str() {
                    "auto" => &theme.warning,
                    "off" | "hide" | "false" => &theme.dim,
                    _ => &theme.text,
                };
                row.push_str("  ");
                row.push_str(&theme.text);
                row.push_str(&clean_label);
                row.extend(std::iter::repeat_n(' ', label_pad_len));
                row.push_str("  ");
                row.push_str(reset);
                row.push_str(val_color);
                row.push_str(&clean_val);
                row.extend(std::iter::repeat_n(' ', tail_pad_len));
                row.push_str(reset);
            }
            if used > width {
                lines.push(truncate_to_width(&row, width, "...", false));
            } else {
                lines.push(row.clone());
            }
            row_map.push(Some((actual_idx, item.id.clone())));
        }

        if total > max_vis {
            lines.push(truncate_to_width(
                &format!(
                    "  {}",
                    theme.fg(&theme.dim, &format!("({}/{}) · ↑↓ scroll", selected + 1, total))
                ),
                width,
                "...",
                false,
            ));
            row_map.push(None);
        }

        let selected_item = &self.items[filtered[selected]];
        let (chip_lines, desc_lines, val_desc_lines) = match precomputed {
            Some(p) => p,
            None => self.precompute_inspector(selected_item, width, theme),
        };

        let has_inspector = !chip_lines.is_empty()
            || (include_description && !desc_lines.is_empty())
            || !val_desc_lines.is_empty()
            || self.status_message.is_some();

        if has_inspector {
            let sep_len = width.saturating_sub(4).clamp(1, 60);
            lines.push(truncate_to_width(
                &format!(
                    "  {}",
                    theme.fg(&theme.border_muted, &"─".repeat(sep_len))
                ),
                width,
                "...",
                false,
            ));
            row_map.push(None);
        }

        if !chip_lines.is_empty() {
            row_map.extend(std::iter::repeat_n(None, chip_lines.len()));
            lines.extend(chip_lines);
        }

        if include_description && !desc_lines.is_empty() {
            row_map.extend(std::iter::repeat_n(None, desc_lines.len()));
            lines.extend(desc_lines);
        }

        if !val_desc_lines.is_empty() {
            row_map.extend(std::iter::repeat_n(None, val_desc_lines.len()));
            lines.extend(val_desc_lines);
        }

        if let Some((ref msg, is_err)) = self.status_message {
            let (icon, color) = if is_err {
                ("✗", &theme.error)
            } else {
                ("✓", &theme.success)
            };
            let clean_msg = sanitize_terminal_text_cow(msg, false);
            lines.push(truncate_to_width(
                &format!("  {}", theme.fg(color, &format!("{icon} {clean_msg}"))),
                width,
                "...",
                false,
            ));
            row_map.push(None);
        }

        let controls = if filter_active {
            "↑↓ Move · ←→/Enter Change · Backspace · Esc Clear filter"
        } else {
            "↑↓ Move · ←→ / Enter Change · Type to filter · Esc Close"
        };
        lines.push(truncate_to_width(
            &format!("  {}", theme.fg(&theme.dim, controls)),
            width,
            "...",
            false,
        ));
        row_map.push(None);

        (lines, row_map)
    }

    fn layout_line_count(
        &self,
        _width: usize,
        max_visible: usize,
        include_categories: bool,
        filtered: &[usize],
        footer_base: usize,
        desc_rows: usize,
    ) -> usize {
        let total = filtered.len();
        let selected = self.selected.min(total.saturating_sub(1));
        let max_vis = max_visible.max(1).min(total);
        let (start, end) = Self::visible_bounds(selected, max_vis, total);

        let show_categories = include_categories && self.filter.trim().is_empty();
        let mut count = end - start;
        if show_categories {
            let mut last_category: Option<&str> = None;
            for &item_idx in &filtered[start..end] {
                if let Some(cat) = self.items[item_idx].category.as_deref() {
                    if last_category != Some(cat) {
                        count += 1;
                        last_category = Some(cat);
                    }
                }
            }
        }
        if total > max_vis {
            count += 1;
        }
        count + footer_base + desc_rows
    }

    /// Renders the settings list with an explicit `theme` and `max_height` override without cloning `SettingsList`,
    /// computing `filtered_indices()` once and returning `(lines, row_map, shown_count)`.
    pub fn render_with_row_map_themed(
        &self,
        width: usize,
        theme: &Theme,
        max_height: Option<usize>,
    ) -> (Vec<String>, SettingsListRowMap, usize) {
        if width == 0 {
            return (Vec::new(), Vec::new(), 0);
        }
        self.with_filtered_indices(|filtered| {
            self.render_with_row_map_themed_filtered(width, theme, max_height, filtered)
        })
    }

    fn render_with_row_map_themed_filtered(
        &self,
        width: usize,
        theme: &Theme,
        max_height: Option<usize>,
        filtered: &[usize],
    ) -> (Vec<String>, SettingsListRowMap, usize) {
        let total = filtered.len();
        let label_cap = width.saturating_sub(2).clamp(1, 36);
        let max_label_width = self
            .items
            .iter()
            .map(|it| visible_width(&sanitize_terminal_text_cow(&it.label, false)))
            .max()
            .unwrap_or(12)
            .clamp(10.min(label_cap), label_cap);

        let Some(budget) = max_height else {
            let (lines, row_map) = self.render_with_layout_and_map(
                width,
                self.max_visible,
                true,
                true,
                filtered,
                max_label_width,
                theme,
                None,
            );
            return (lines, row_map, total);
        };
        if budget == 0 {
            return (Vec::new(), Vec::new(), total);
        }
        if total == 0 {
            let (mut lines, mut row_map) = self.render_with_layout_and_map(
                width,
                self.max_visible,
                true,
                true,
                filtered,
                max_label_width,
                theme,
                None,
            );
            if lines.len() > budget {
                if budget == 1 {
                    lines.truncate(1);
                    row_map.truncate(1);
                } else {
                    let last_line = lines.pop();
                    let last_map = row_map.pop();
                    let keep = budget.saturating_sub(usize::from(last_line.is_some()));
                    lines.truncate(keep);
                    row_map.truncate(keep);
                    if let (Some(c), Some(m)) = (last_line, last_map) {
                        lines.push(c);
                        row_map.push(m);
                    }
                }
            }
            return (lines, row_map, total);
        }

        let selected = self.selected.min(total - 1);
        let selected_item = &self.items[filtered[selected]];
        let precomputed = self.precompute_inspector(selected_item, width, theme);
        let chips_count = precomputed.0.len();
        let desc_count = precomputed.1.len();
        let val_desc_count = precomputed.2.len();
        let status_count = usize::from(self.status_message.is_some());
        let sep_no_desc = usize::from(
            chips_count > 0 || val_desc_count > 0 || self.status_message.is_some(),
        );
        let sep_with_desc = usize::from(
            chips_count > 0
                || desc_count > 0
                || val_desc_count > 0
                || self.status_message.is_some(),
        );
        let footer_no_desc = sep_no_desc + chips_count + val_desc_count + status_count + 1;
        let footer_with_desc = sep_with_desc + chips_count + val_desc_count + status_count + 1;

        let start_vis = self.max_visible.min(total);
        for (cats, desc) in [(true, true), (true, false), (false, false)] {
            let (f_base, d_rows) = if desc {
                (footer_with_desc, desc_count)
            } else {
                (footer_no_desc, 0)
            };
            for vis in (1..=start_vis).rev() {
                if self.layout_line_count(width, vis, cats, filtered, f_base, d_rows) <= budget {
                    let (lines, row_map) = self.render_with_layout_and_map(
                        width,
                        vis,
                        cats,
                        desc,
                        filtered,
                        max_label_width,
                        theme,
                        Some(precomputed),
                    );
                    return (lines, row_map, total);
                }
            }
        }
        let (mut lines, mut row_map) = self.render_with_layout_and_map(
            width,
            1,
            false,
            false,
            filtered,
            max_label_width,
            theme,
            Some(precomputed),
        );
        if lines.len() > budget {
            if budget == 1 {
                lines.truncate(1);
                row_map.truncate(1);
            } else {
                let last_line = lines.pop();
                let last_map = row_map.pop();
                let keep = budget.saturating_sub(usize::from(last_line.is_some()));
                lines.truncate(keep);
                row_map.truncate(keep);
                if let (Some(c), Some(m)) = (last_line, last_map) {
                    lines.push(c);
                    row_map.push(m);
                }
            }
        }
        (lines, row_map, total)
    }

    /// Renders the settings list together with a 1-to-1 line map of `(filtered_pos, setting_id)`
    /// for clickable setting rows (headers, chips, descriptions, and status lines map to `None`).
    pub fn render_with_row_map(&self, width: usize) -> (Vec<String>, Vec<Option<(usize, String)>>) {
        let (lines, row_map, _) =
            self.render_with_row_map_themed(width, &self.theme, self.max_height);
        (lines, row_map)
    }
}

impl Component for SettingsList {
    fn render(&self, width: usize) -> Vec<String> {
        self.render_with_row_map(width).0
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
            "left" => self.cycle_prev().is_some(),
            "right" | "enter" | " " | "return" => self.cycle_current().is_some(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_list_selected_row_uses_selected_bg_and_full_width() {
        let items = vec![SettingItem::new("x", "Label", "value").with_description("desc")];
        let mut list = SettingsList::new(items, 5);
        list.theme.selected_bg = "\x1b[48;2;9;9;9m".to_string();
        let lines = list.render(30);
        assert!(lines[0].contains("\x1b[48;2;9;9;9m"), "{:?}", lines[0]);
        assert!(lines[0].contains('▎'), "{:?}", lines[0]);
        assert_eq!(crate::ansi::visible_width(&lines[0]), 30);
    }

    #[test]
    fn test_settings_list_render_and_cycle() {
        let items = vec![
            SettingItem::new("theme", "Color theme", "dark")
                .with_values(vec!["dark".into(), "light".into()])
                .with_description("Active color theme for the TUI"),
            SettingItem::new("mode", "Queue mode", "none").with_values(vec![
                "none".into(),
                "all".into(),
                "one_at_a_time".into(),
            ]),
        ];
        let mut list = SettingsList::new(items, 5);

        let lines = list.render(60);
        assert!(lines[0].contains('▎'));
        assert!(lines[0].contains("Color theme"));
        assert!(lines[0].contains("dark"));
        assert!(lines
            .iter()
            .any(|l| l.contains("Active color theme for the TUI")));

        // Cycle theme
        let cycled = list.cycle_current();
        assert_eq!(cycled, Some(("theme".to_string(), "light".to_string())));
        assert_eq!(list.items[0].current_value, "light");

        // Move down and cycle queue mode
        list.move_down();
        assert_eq!(list.selected, 1);
        let cycled2 = list.cycle_current();
        assert_eq!(cycled2, Some(("mode".to_string(), "all".to_string())));
        assert_eq!(list.items[1].current_value, "all");
    }

    #[test]
    fn test_settings_list_fuzzy_filter() {
        let items = vec![
            SettingItem::new("theme", "Color theme", "dark"),
            SettingItem::new("steering", "Steering mode", "none"),
        ];
        let mut list = SettingsList::new(items, 5);
        list.set_filter("steer");
        assert_eq!(list.filtered_indices(), vec![1]);
        assert_eq!(list.selected_item().unwrap().id, "steering");
    }

    #[test]
    fn test_settings_list_out_of_bounds_selected_render_does_not_panic() {
        let items = vec![SettingItem::new("theme", "Color theme", "dark")
            .with_values(vec!["dark".into(), "light".into()])];
        let mut list = SettingsList::new(items, 5);
        list.selected = 100;
        let lines = list.render(60);
        assert!(!lines.is_empty());
        assert!(lines[0].contains('▎'));
        assert!(lines[0].contains("Color theme"));
        assert_eq!(list.selected_item().map(|it| it.id.as_str()), Some("theme"));
        let cycled = list.cycle_current();
        assert_eq!(cycled, Some(("theme".to_string(), "light".to_string())));
    }

    #[test]
    fn test_settings_list_viewport_centering() {
        let items: Vec<SettingItem> = (0..10)
            .map(|i| SettingItem::new(format!("id_{i}"), format!("Setting {i}"), "val"))
            .collect();
        let mut list = SettingsList::new(items, 5);
        list.selected = 3;
        let lines = list.render(60);
        // Centered window for selected=3 with max_visible=5 should start at Setting 1
        assert!(lines[0].contains("Setting 1"));
        assert!(lines[2].contains("Setting 3"));
        assert!(lines[2].contains('▎'));
    }

    #[test]
    fn test_settings_list_page_up_page_down() {
        let items: Vec<SettingItem> = (0..12)
            .map(|i| SettingItem::new(format!("id_{i}"), format!("Setting {i}"), "val"))
            .collect();
        let mut list = SettingsList::new(items, 5);
        assert_eq!(list.selected, 0);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 5);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 10);

        assert!(list.handle_key("pagedown"));
        assert_eq!(list.selected, 11);

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 6);

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 1);

        assert!(list.handle_key("pageup"));
        assert_eq!(list.selected, 0);
    }

    #[test]
    fn test_settings_list_left_right_cycle_and_wrap() {
        let items = vec![SettingItem::new("mode", "Permission mode", "smart_approve")
            .with_values(vec![
                "smart_approve".into(),
                "approve".into(),
                "auto".into(),
                "chat".into(),
            ])];
        let mut list = SettingsList::new(items, 5);
        assert!(list.handle_key("left"));
        assert_eq!(list.items[0].current_value, "chat");
        assert!(list.handle_key("right"));
        assert_eq!(list.items[0].current_value, "smart_approve");
        assert_eq!(
            list.cycle_prev(),
            Some(("mode".to_string(), "chat".to_string()))
        );
    }

    #[test]
    fn test_settings_list_categories_options_value_desc_and_status() {
        let items = vec![
            SettingItem::new("permission_mode", "Permission mode", "smart_approve")
                .with_category("SAFETY & AGENT")
                .with_description("Controls tool approval prompts")
                .with_values(vec!["smart_approve".into(), "chat".into()])
                .with_value_descriptions(vec![
                    ("smart_approve".into(), "Asks before edits".into()),
                    ("chat".into(), "Read-only exploration".into()),
                ]),
            SettingItem::new("theme", "Color theme", "dark")
                .with_category("APPEARANCE")
                .with_values(vec!["dark".into(), "light".into()]),
        ];
        let mut list = SettingsList::new(items, 8);
        list.set_status("Saved: Permission mode -> smart_approve", false);
        let plain = crate::ansi::strip_ansi(&list.render(76).join("\n"));
        assert!(plain.contains("SAFETY & AGENT"), "{plain}");
        assert!(plain.contains("APPEARANCE"), "{plain}");
        assert!(plain.contains("‹ smart_approve ›"), "{plain}");
        assert!(plain.contains("Options: [smart_approve]  chat"), "{plain}");
        assert!(plain.contains("▸ Asks before edits"), "{plain}");
        assert!(plain.contains("✓ Saved: Permission mode -> smart_approve"), "{plain}");

        // Active filter hides category headers and shows clear-filter hint
        list.set_filter("chat");
        let filtered_plain = crate::ansi::strip_ansi(&list.render(76).join("\n"));
        assert!(!filtered_plain.contains("SAFETY & AGENT"), "{filtered_plain}");
        assert!(filtered_plain.contains("Permission mode"), "{filtered_plain}");
        assert!(filtered_plain.contains("Esc Clear filter"), "{filtered_plain}");

        // Empty filter result shows helpful recovery prompt without clipping at narrow widths
        list.set_filter("zzzzz");
        let empty_plain = crate::ansi::strip_ansi(&list.render(58).join("\n"));
        assert!(
            empty_plain.contains("No match for 'zzzzz'"),
            "{empty_plain}"
        );
        assert!(
            empty_plain.contains("Esc to clear"),
            "empty filter hint must not clip at 58 cols: {empty_plain}"
        );
        assert!(
            empty_plain.contains("Esc Clear filter"),
            "controls hint must stay visible on empty filter: {empty_plain}"
        );
    }

    #[test]
    fn test_settings_list_option_chips_wrap_cleanly_and_respect_max_height() {
        let items = vec![
            SettingItem::new("permission_mode", "Permission mode", "smart_approve")
                .with_category("SAFETY & AGENT")
                .with_description("Controls when the agent asks before running tools or shell commands")
                .with_values(vec![
                    "chat".into(),
                    "approve".into(),
                    "smart_approve".into(),
                    "auto".into(),
                ])
                .with_value_descriptions(vec![
                    ("smart_approve".into(), "Asks before edits or risky commands".into()),
                ]),
            SettingItem::new("theme", "Color theme", "dark")
                .with_category("APPEARANCE")
                .with_values(vec!["dark".into(), "light".into()]),
        ];
        let mut list = SettingsList::new(items, 8);
        list.set_status("Saved: Permission mode -> smart_approve", false);

        // Narrow width forces Options chips onto two lines without truncating any chip
        let chip_lines = list.render(38);
        let chip_plain = crate::ansi::strip_ansi(&chip_lines.join("\n"));
        assert!(chip_plain.contains("[smart_approve]"), "{chip_plain}");
        assert!(chip_plain.contains("auto"), "{chip_plain}");
        let chip_text_lines: Vec<&str> = chip_plain.lines().collect();
        let options_idx = chip_text_lines
            .iter()
            .position(|line| line.contains("Options:"))
            .expect("Options line should render");
        for line in chip_text_lines[options_idx..]
            .iter()
            .take_while(|line| line.contains("Options:") || line.starts_with("           "))
        {
            assert!(!line.contains("..."), "chips must wrap, not truncate: {line}");
        }
        for line in &chip_lines {
            assert!(
                visible_width(line) <= 38,
                "option line exceeded width 38: {:?}",
                crate::ansi::strip_ansi(line)
            );
        }

        // max_height tightly bounds output even with categories, descriptions, and status
        list.max_height = Some(10);
        let bounded = list.render(58);
        assert!(
            bounded.len() <= 10,
            "max_height=10 exceeded ({}): {:?}",
            bounded.len(),
            bounded
        );
        let bounded_plain = crate::ansi::strip_ansi(&bounded.join("\n"));
        assert!(bounded_plain.contains("Esc Close"), "{bounded_plain}");
    }

    #[test]
    fn test_settings_list_render_with_row_map_tracks_exact_clickable_rows() {
        let items = vec![
            SettingItem::new("mode", "Permission mode", "smart_approve")
                .with_category("SAFETY")
                .with_description("Control tool approvals"),
            SettingItem::new("theme", "Color theme", "dark")
                .with_category("APPEARANCE"),
            SettingItem::new("compact", "Auto compact", "on")
                .with_category("APPEARANCE"),
        ];
        let mut list = SettingsList::new(items, 8);
        let (lines, map) = list.render_with_row_map(60);
        assert_eq!(lines.len(), map.len());
        // Line 0: SAFETY header -> None
        assert_eq!(map[0], None);
        // Line 1: mode -> Some((0, "mode"))
        assert_eq!(map[1], Some((0, "mode".to_string())));
        // Line 2: APPEARANCE header -> None
        assert_eq!(map[2], None);
        // Line 3: theme -> Some((1, "theme"))
        assert_eq!(map[3], Some((1, "theme".to_string())));
        // Line 4: compact -> Some((2, "compact"))
        assert_eq!(map[4], Some((2, "compact".to_string())));

        // With filter active, category headers disappear and filtered_pos resets cleanly
        list.set_filter("APPEARANCE");
        let (flines, fmap) = list.render_with_row_map(60);
        assert_eq!(flines.len(), fmap.len());
        assert_eq!(fmap[0], Some((0, "theme".to_string())));
        assert_eq!(fmap[1], Some((1, "compact".to_string())));

        // With tight max_height, map length stays aligned with lines
        list.set_filter("");
        list.max_height = Some(6);
        let (blines, bmap) = list.render_with_row_map(60);
        assert_eq!(blines.len(), bmap.len());
        assert!(blines.len() <= 6);
        assert!(bmap.iter().flatten().any(|(idx, id)| *idx == 0 && id == "mode"));
    }

    #[test]
    fn settings_list_sanitizes_all_rendered_fields() {
        let items = vec![SettingItem::new(
            "s1",
            "\x1b]0;pwn\x07\x1b[31mLab\u{202E}el",
            "\x1b]52;c;AA\x07val\u{2066}1",
        )
        .with_category("\x1b[33mCAT\u{202E}1")
        .with_description("\x1b]0;bad\x07desc\u{202E}ription")
        .with_values(vec![
            "\x1b]52;c;AA\x07val\u{2066}1".into(),
            "\x1b[32mval\u{202E}2".into(),
        ])
        .with_value_descriptions(vec![(
            "\x1b]52;c;AA\x07val\u{2066}1".into(),
            "\x1b]0;vd\x07val_desc\u{202E}".into(),
        )])];
        let mut list = SettingsList::new(items, 5);
        list.set_status("\x1b]0;st\x07\x1b[31mstatus_err\u{202E}\nline2", true);
        let joined = list.render(60).join("\n");
        for forbidden in ["\x1b]0;", "\x1b]52;", "\x1b[31m", "\x1b[32m", "\x1b[33m", "\u{202E}", "\u{2066}"] {
            assert!(!joined.contains(forbidden), "unsanitized {forbidden:?} in {joined:?}");
        }
        let plain = crate::ansi::strip_ansi(&joined);
        assert!(plain.contains("CAT1"), "{plain}");
        assert!(plain.contains("Label"), "{plain}");
        assert!(plain.contains("val1"), "{plain}");
        assert!(plain.contains("val2"), "{plain}");
        assert!(plain.contains("description"), "{plain}");
        assert!(plain.contains("val_desc"), "{plain}");
        assert!(plain.contains("status_err"), "{plain}");

        list.set_filter("\x1b]0;pwn\x07\x1b[31mnomatch\u{202E}");
        let empty_joined = list.render(60).join("\n");
        for forbidden in ["\x1b]0;", "\x1b[31m", "\u{202E}"] {
            assert!(!empty_joined.contains(forbidden), "unsanitized {forbidden:?} in {empty_joined:?}");
        }
        let empty_plain = crate::ansi::strip_ansi(&empty_joined);
        assert!(empty_plain.contains("No match for 'nomatch'"), "{empty_plain}");

        let mut custom = SettingsList::new(
            vec![SettingItem::new("theme", "Theme", "my-custom").with_values(vec![
                "dark".into(),
                "light".into(),
            ])],
            5,
        );
        assert_eq!(
            custom.cycle_current(),
            Some(("theme".into(), "dark".into())),
            "cycling forward from unknown current_value must land on values[0]"
        );
    }

    #[test]
    fn settings_list_truncates_long_label_keeps_budget_1_row_and_handles_whitespace_filter() {
        let items = vec![
            SettingItem::new(
                "long_id",
                "ExtremelyLongSettingLabelThatExceedsThirtySixColumns",
                "val",
            )
            .with_description("Description"),
            SettingItem::new("short_id", "Short", "other"),
        ];
        let mut list = SettingsList::new(items, 5);
        assert!(list.render(0).is_empty());

        // Long label must truncate to <= 36 cols so values align
        let lines = list.render(60);
        let plain0 = crate::ansi::strip_ansi(&lines[0]);
        let plain1 = crate::ansi::strip_ansi(&lines[1]);
        assert!(plain0.contains("..."), "{plain0:?}");
        assert_eq!(
            plain0[..plain0.find("val").unwrap()].chars().count(),
            plain1[..plain1.find("other").unwrap()].chars().count(),
            "value columns misaligned:\n{plain0}\n{plain1}"
        );
        assert!(lines[0].contains(&list.theme.text), "missing theme.text on label");

        // max_height = Some(1) must keep the selected setting row, not the controls bar
        list.max_height = Some(1);
        let (b1_lines, b1_map) = list.render_with_row_map(60);
        assert_eq!(b1_lines.len(), 1);
        assert_eq!(b1_map, vec![Some((0, "long_id".to_string()))]);

        // Whitespace-only filter must not show "Esc Clear filter"
        list.max_height = None;
        list.set_filter("   ");
        let ws_plain = crate::ansi::strip_ansi(&list.render(60).join("\n"));
        assert!(!ws_plain.contains("Esc Clear filter"), "{ws_plain}");

        // Narrow width=8/10/11 Options: header and wrapped multi-chips must fit and remain visible
        let narrow_item =
            SettingItem::new("opt", "Opt", "on").with_values(vec!["on".into(), "off".into()]);
        let narrow_list = SettingsList::new(vec![narrow_item], 4);
        for w in [8usize, 10, 11] {
            let narrow_lines = narrow_list.render(w);
            assert!(
                narrow_lines.iter().all(|l| visible_width(l) <= w),
                "narrow line exceeded width {w}: {narrow_lines:?}"
            );
            let plain_narrow = crate::ansi::strip_ansi(&narrow_lines.join("\n"));
            assert!(
                plain_narrow.contains("off"),
                "wrapped option chip vanished at width {w}: {plain_narrow:?}"
            );
        }
    }

    #[test]
    fn filter_cache_serves_navigation_without_recomputing_and_invalidates_on_set_items_or_direct_len_change()
    {
        let mut list = SettingsList::new(
            vec![
                SettingItem::new("item-a", "item-a", "off"),
                SettingItem::new("alpha", "alpha", "off"),
            ],
            5,
        );
        list.set_filter("item");
        assert_eq!(list.filtered_len(), 1);
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-a"));
        list.move_down();
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-a"));
        assert!(crate::ansi::strip_ansi(&list.render(50).join("\n")).contains("item-a"));

        // set_items with same length must invalidate via items_version.
        list.set_items(vec![
            SettingItem::new("alpha", "alpha", "off"),
            SettingItem::new("item-b", "item-b", "off"),
        ]);
        assert_eq!(list.filtered_len(), 1);
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-b"));
        assert!(crate::ansi::strip_ansi(&list.render(50).join("\n")).contains("item-b"));

        // Direct items.push changes items_len, detecting stale indices without set_items.
        list.items.push(SettingItem::new("item-c", "item-c", "off"));
        assert_eq!(list.filtered_len(), 2);
        list.move_down();
        assert_eq!(list.selected_item().map(|i| i.id.as_str()), Some("item-c"));

        // cycle_with_delta bumps items_version so changed current_value no longer matches stale cache.
        let mut cycle_list = SettingsList::new(
            vec![SettingItem::new("target", "Target", "needle")
                .with_values(vec!["alpha".into(), "beta".into()])],
            5,
        );
        cycle_list.set_filter("needle");
        assert_eq!(cycle_list.filtered_len(), 1);
        assert_eq!(
            cycle_list.cycle_current(),
            Some(("target".to_string(), "alpha".to_string()))
        );
        assert_eq!(
            cycle_list.filtered_len(),
            0,
            "cycle_with_delta must invalidate cached filtered indices"
        );
    }
}

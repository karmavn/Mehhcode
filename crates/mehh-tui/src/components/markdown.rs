use std::borrow::Cow;
use std::fmt::Write as _;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::ansi::{visible_width, wrap_text_with_ansi, AnsiCodeTracker};
use crate::theme::Theme;
use crate::tui::Component;

/// Formatted markdown viewer component using `pulldown_cmark`.
#[derive(Debug, Clone)]
pub struct MarkdownView {
    pub source: String,
    pub theme: Theme,
}

impl MarkdownView {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            theme: Theme::dark(),
        }
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }
}

fn sanitize_markdown_text(s: &str, allow_newlines: bool) -> Cow<'_, str> {
    if crate::ansi::is_clean_terminal_text(s, allow_newlines, false) {
        return Cow::Borrowed(s);
    }
    let clean = crate::ansi::sanitize_terminal_text_cow(s, allow_newlines);
    if clean.contains('\t') {
        Cow::Owned(clean.replace('\t', "   "))
    } else {
        clean
    }
}

fn sanitize_osc8_url(raw: &str) -> Option<String> {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() || raw_trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let clean = sanitize_markdown_text(raw_trimmed, false);
    let trimmed = clean.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn close_cell_ansi(fitted: &str, out: &mut String, force_sgr_reset: bool, reset: &str) {
    let mut closed_sgr = false;
    if fitted.as_bytes().contains(&0x1b) {
        let mut tr = AnsiCodeTracker::default();
        crate::ansi::process_ansi_in_str(fitted, &mut tr);
        if tr.has_active_codes() {
            if let Some((_, _, ref term)) = tr.active_hyperlink {
                out.push_str("\x1b]8;;");
                out.push_str(term);
            }
            out.push_str(reset);
            closed_sgr = true;
        }
    }
    if force_sgr_reset && !closed_sgr {
        out.push_str(reset);
    }
}

#[cfg(test)]
fn format_markdown_table(
    rows: &[Vec<String>],
    alignments: &[Alignment],
    has_header: bool,
    max_width: usize,
    border_color: &str,
) -> Vec<String> {
    format_markdown_table_with_styles(
        rows,
        alignments,
        has_header,
        max_width,
        border_color,
        "\x1b[0m",
        "\x1b[1m",
    )
}

fn format_markdown_table_with_styles(
    rows: &[Vec<String>],
    alignments: &[Alignment],
    has_header: bool,
    max_width: usize,
    border_color: &str,
    reset: &str,
    bold_open: &str,
) -> Vec<String> {
    if rows.is_empty() || max_width == 0 {
        return Vec::new();
    }
    let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if col_count == 0 {
        return Vec::new();
    }

    if max_width < 3 {
        return rows
            .iter()
            .map(|row| {
                let mut fitted = crate::ansi::truncate_to_width(
                    &row.join(" "),
                    max_width,
                    "…",
                    false,
                );
                let mut suffix = String::new();
                close_cell_ansi(&fitted, &mut suffix, false, reset);
                fitted.push_str(&suffix);
                fitted
            })
            .collect();
    }

    let overhead = col_count * 3 + 1;
    let min_normal_width = col_count * 4 + 1;
    if max_width < min_normal_width {
        let cols = col_count.min(max_width.saturating_sub(1) / 2).max(1);
        let compact_border = |left: char, mid: char, right: char| {
            let mut s = format!("{border_color}{left}");
            for i in 0..cols {
                s.push('─');
                s.push(if i + 1 == cols { right } else { mid });
            }
            if !border_color.is_empty() {
                s.push_str(reset);
            }
            s
        };
        let edge_border = if border_color.is_empty() {
            "│".to_string()
        } else {
            format!("{border_color}│{reset}")
        };
        let mut out = vec![compact_border('┌', '┬', '┐')];
        for (r_idx, row) in rows.iter().enumerate() {
            let mut line = edge_border.clone();
            for c in 0..cols {
                if cols < col_count && cols >= 2 && c + 1 == cols {
                    line.push('…');
                } else {
                    let cell = row.get(c).map(String::as_str).unwrap_or("");
                    let fitted =
                        crate::ansi::truncate_to_width(&crate::ansi::strip_ansi(cell), 1, "", true);
                    line.push_str(&fitted);
                }
                line.push_str(&edge_border);
            }
            out.push(line);
            if has_header && r_idx == 0 && rows.len() > 1 {
                out.push(compact_border('├', '┼', '┤'));
            }
        }
        out.push(compact_border('└', '┴', '┘'));
        return out;
    }

    let mut col_widths = vec![3usize; col_count];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            col_widths[c] = col_widths[c].max(visible_width(cell));
        }
    }

    let avail_cells = max_width - overhead;
    let total_w: usize = col_widths.iter().sum();
    if total_w > avail_cells {
        if avail_cells <= col_count {
            col_widths.fill(1);
        } else {
            let mut lo = 1usize;
            let mut hi = *col_widths.iter().max().unwrap_or(&1);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let sum: usize = col_widths.iter().map(|&w| w.min(mid)).sum();
                if sum <= avail_cells {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let mut rem = avail_cells - col_widths.iter().map(|&w| w.min(lo)).sum::<usize>();
            for w in &mut col_widths {
                if *w > lo {
                    if rem > 0 {
                        *w = lo + 1;
                        rem -= 1;
                    } else {
                        *w = lo;
                    }
                }
            }
        }
    }

    let border = |left: char, mid: char, right: char| {
        let mut s = format!("{border_color}{left}");
        for (i, &w) in col_widths.iter().enumerate() {
            s.extend(std::iter::repeat_n('─', w + 2));
            s.push(if i + 1 == col_widths.len() { right } else { mid });
        }
        if !border_color.is_empty() {
            s.push_str(reset);
        }
        s
    };

    let edge_border = if border_color.is_empty() {
        "│".to_string()
    } else {
        format!("{border_color}│{reset}")
    };
    let cell_sep = format!(" {edge_border}");
    let mut lines = vec![border('┌', '┬', '┐')];
    for (r_idx, row) in rows.iter().enumerate() {
        let mut line = edge_border.clone();
        for (c_idx, &col_w) in col_widths.iter().enumerate() {
            let cell = row.get(c_idx).map(String::as_str).unwrap_or("");
            let align = alignments.get(c_idx).copied().unwrap_or(Alignment::None);
            let (fitted, fitted_w) =
                crate::ansi::truncate_to_width_with_width(cell, col_w, "…", false);
            let pad = col_w.saturating_sub(fitted_w);
            let (left_pad, right_pad) = match align {
                Alignment::Right => (pad, 0),
                Alignment::Center => (pad / 2, pad - pad / 2),
                Alignment::Left | Alignment::None => (0, pad),
            };
            line.push(' ');
            if has_header && r_idx == 0 {
                line.push_str(bold_open);
                line.extend(std::iter::repeat_n(' ', left_pad));
                line.push_str(&fitted);
                close_cell_ansi(&fitted, &mut line, true, reset);
                line.extend(std::iter::repeat_n(' ', right_pad));
            } else {
                line.extend(std::iter::repeat_n(' ', left_pad));
                line.push_str(&fitted);
                close_cell_ansi(&fitted, &mut line, false, reset);
                line.extend(std::iter::repeat_n(' ', right_pad));
            }
            line.push_str(&cell_sep);
        }
        lines.push(line);

        if has_header && r_idx == 0 && rows.len() > 1 {
            lines.push(border('├', '┼', '┤'));
        }
    }
    lines.push(border('└', '┴', '┘'));
    lines
}

struct BlockquotePrefixCache<'a> {
    quote_color: &'a str,
    reset: &'a str,
    unit_len: usize,
    max_depth: usize,
    prefix: String,
}

impl<'a> BlockquotePrefixCache<'a> {
    fn new(quote_color: &'a str, reset: &'a str) -> Self {
        let unit_len = quote_color.len() + '│'.len_utf8() + reset.len() + 1;
        Self {
            quote_color,
            reset,
            unit_len,
            max_depth: 0,
            prefix: String::new(),
        }
    }

    fn ensure_depth(&mut self, quote_depth: usize) {
        if quote_depth > self.max_depth {
            self.prefix
                .reserve((quote_depth - self.max_depth) * self.unit_len);
            for _ in self.max_depth..quote_depth {
                self.prefix.push_str(self.quote_color);
                self.prefix.push('│');
                self.prefix.push_str(self.reset);
                self.prefix.push(' ');
            }
            self.max_depth = quote_depth;
        }
    }

    fn slice(&self, quote_depth: usize) -> &str {
        let end = quote_depth.min(self.max_depth) * self.unit_len;
        &self.prefix[..end]
    }

    fn get(&mut self, quote_depth: usize) -> &str {
        self.ensure_depth(quote_depth);
        self.slice(quote_depth)
    }

    fn get_pair(&mut self, d1: usize, d2: usize) -> (&str, &str) {
        self.ensure_depth(d1.max(d2));
        (self.slice(d1), self.slice(d2))
    }
}

fn effective_quote_depth(quote_depth: usize, width: usize) -> usize {
    if width < 3 {
        0
    } else {
        quote_depth.min((width - 1) / 2)
    }
}

#[derive(Clone)]
struct PendingListPrefix {
    prefix: String,
    outer_qd: usize,
    inner_qd: usize,
}

/// Returns `(outer_depth, inner_depth, total_prefix_width)` without double-counting
/// quote bars already embedded inside `list_entry.prefix`.
fn blockquote_prefix_layout(
    eff_depth: usize,
    list_entry: Option<&PendingListPrefix>,
) -> (usize, usize, usize) {
    let outer_depth = list_entry.map_or(0, |p| p.outer_qd.min(eff_depth));
    let inner_depth = list_entry.map_or(eff_depth, |p| {
        eff_depth.saturating_sub(p.inner_qd.min(eff_depth))
    });
    let list_w = list_entry.map_or(0, |p| visible_width(&p.prefix));
    let total_prefix_w = (outer_depth + inner_depth) * 2 + list_w;
    (outer_depth, inner_depth, total_prefix_w)
}

fn push_blockquote_lines_with_list(
    target: &mut Vec<(String, bool)>,
    lines: Vec<String>,
    quote_depth: usize,
    quote_cache: &mut BlockquotePrefixCache<'_>,
    width: usize,
    pending_list_prefix: &mut Option<PendingListPrefix>,
) {
    let eff_depth = effective_quote_depth(quote_depth, width);
    let list_entry = pending_list_prefix.take();
    if eff_depth == 0 && list_entry.is_none() {
        target.extend(lines.into_iter().map(|l| (l, true)));
        return;
    }
    let (outer_depth, inner_depth, total_prefix_w) =
        blockquote_prefix_layout(eff_depth, list_entry.as_ref());
    let list_pfx = list_entry.map(|p| p.prefix);
    let list_w = list_pfx.as_deref().map_or(0, visible_width);
    let (outer_quote_prefix, inner_quote_prefix) = quote_cache.get_pair(outer_depth, inner_depth);
    let pre_fitted = width > total_prefix_w;
    let cont_pad = if list_w > 0 {
        " ".repeat(list_w)
    } else {
        String::new()
    };
    for (idx, l) in lines.into_iter().enumerate() {
        let lp = if idx == 0 {
            list_pfx.as_deref().unwrap_or("")
        } else {
            cont_pad.as_str()
        };
        target.push((
            format!("{outer_quote_prefix}{lp}{inner_quote_prefix}{l}"),
            pre_fitted,
        ));
    }
}

fn push_blockquote_line_with_list(
    target: &mut Vec<(String, bool)>,
    line: String,
    quote_depth: usize,
    quote_cache: &mut BlockquotePrefixCache<'_>,
    width: usize,
    pre_fitted: bool,
    pending_list_prefix: &mut Option<PendingListPrefix>,
) {
    let eff_depth = effective_quote_depth(quote_depth, width);
    if eff_depth == 0 && pending_list_prefix.is_none() {
        target.push((line, pre_fitted));
        return;
    }
    let (_, _, total_prefix_w) =
        blockquote_prefix_layout(eff_depth, pending_list_prefix.as_ref());
    let inner_width = width.saturating_sub(total_prefix_w).max(1);
    let wrapped = if pre_fitted
        || (!line.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r')
            && visible_width(&line) <= inner_width)
    {
        vec![line]
    } else {
        wrap_text_with_ansi(&line, inner_width)
    };
    push_blockquote_lines_with_list(
        target,
        wrapped,
        quote_depth,
        quote_cache,
        width,
        pending_list_prefix,
    );
}

struct MarkdownRenderState<'a> {
    theme: &'a Theme,
    width: usize,
    reset: &'static str,
    border_color: &'a str,
    code_color: &'a str,
    output_lines: Vec<(String, bool)>,
    current_line: String,
    in_code_block: bool,
    code_block_lang: String,
    code_block_buf: String,
    in_table: bool,
    in_table_head: bool,
    table_has_header: bool,
    table_alignments: Vec<Alignment>,
    table_rows: Vec<Vec<String>>,
    table_current_row: Vec<String>,
    blockquote_depth: usize,
    list_stack: Vec<Option<u64>>,
    pending_list_marker: bool,
    pending_list_prefix: Option<PendingListPrefix>,
    link_style_stack: Vec<(Option<String>, String)>,
    image_start_lens: Vec<(usize, Option<String>)>,
    active_heading_style: Option<String>,
    strong_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    active_heading_is_h1: bool,
    quote_cache: BlockquotePrefixCache<'a>,
}

impl<'a> MarkdownRenderState<'a> {
    fn new(theme: &'a Theme, width: usize) -> Self {
        let reset = theme.reset();
        let quote_color = if !theme.md_quote.is_empty() {
            theme.md_quote.as_str()
        } else {
            theme.dim_open()
        };
        let border_color = if !theme.border_muted.is_empty() {
            theme.border_muted.as_str()
        } else {
            theme.dim_open()
        };
        let code_color = if !theme.md_code.is_empty() {
            theme.md_code.as_str()
        } else {
            theme.text.as_str()
        };
        Self {
            theme,
            width,
            reset,
            border_color,
            code_color,
            output_lines: Vec::new(),
            current_line: String::new(),
            in_code_block: false,
            code_block_lang: String::new(),
            code_block_buf: String::new(),
            in_table: false,
            in_table_head: false,
            table_has_header: false,
            table_alignments: Vec::new(),
            table_rows: Vec::new(),
            table_current_row: Vec::new(),
            blockquote_depth: 0,
            list_stack: Vec::new(),
            pending_list_marker: false,
            pending_list_prefix: None,
            link_style_stack: Vec::new(),
            image_start_lens: Vec::new(),
            active_heading_style: None,
            strong_depth: 0,
            italic_depth: 0,
            strike_depth: 0,
            active_heading_is_h1: false,
            quote_cache: BlockquotePrefixCache::new(quote_color, reset),
        }
    }

    fn flush_current_line(&mut self) {
        self.pending_list_marker = false;
        if !self.current_line.is_empty() {
            let line_content = std::mem::take(&mut self.current_line);
            if visible_width(&line_content) == 0 {
                return;
            }
            push_blockquote_line_with_list(
                &mut self.output_lines,
                line_content,
                self.blockquote_depth,
                &mut self.quote_cache,
                self.width,
                false,
                &mut self.pending_list_prefix,
            );
        }
    }

    fn flush_or_capture_list_prefix(&mut self) {
        if self.pending_list_marker {
            let cur = std::mem::take(&mut self.current_line);
            self.pending_list_prefix = match self.pending_list_prefix.take() {
                Some(outer) if outer.inner_qd < self.blockquote_depth => {
                    let eff_depth = effective_quote_depth(self.blockquote_depth, self.width);
                    let mid_depth = eff_depth.saturating_sub(outer.inner_qd.min(eff_depth));
                    let inner_q = self.quote_cache.get(mid_depth);
                    Some(PendingListPrefix {
                        prefix: format!("{}{inner_q}{cur}", outer.prefix),
                        outer_qd: outer.outer_qd,
                        inner_qd: self.blockquote_depth,
                    })
                }
                _ => Some(PendingListPrefix {
                    prefix: cur,
                    outer_qd: self.blockquote_depth,
                    inner_qd: self.blockquote_depth,
                }),
            };
            self.pending_list_marker = false;
        } else {
            self.flush_current_line();
        }
    }

    fn effective_block_width(&self) -> usize {
        let eff_depth = effective_quote_depth(self.blockquote_depth, self.width);
        let (_, _, total_prefix_w) =
            blockquote_prefix_layout(eff_depth, self.pending_list_prefix.as_ref());
        self.width.saturating_sub(total_prefix_w).max(1)
    }

    fn reapply_active_styles(&mut self, reopen_osc8: bool) {
        if let Some(ref h_style) = self.active_heading_style {
            self.current_line.push_str(h_style);
        }
        if self.in_table_head || self.strong_depth > 0 {
            self.current_line.push_str(self.theme.bold_open());
        }
        if self.italic_depth > 0 {
            self.current_line.push_str(self.theme.italic_open());
        }
        if self.strike_depth > 0 {
            self.current_line.push_str(self.theme.strike_open());
        }
        if let Some((ref outer_url, ref outer_style)) = self.link_style_stack.last() {
            if reopen_osc8 {
                if let Some(url) = outer_url {
                    let _ = write!(self.current_line, "\x1b]8;;{url}\x07");
                }
            }
            self.current_line.push_str(outer_style);
        }
    }

    fn resolve_link_style_and_url(&self, dest_url: &str) -> (&'a str, Option<String>) {
        let link_style = if !self.theme.md_link.is_empty() {
            self.theme.md_link.as_str()
        } else {
            self.theme.link_fallback()
        };
        let safe_url = if self.theme.color_profile == crate::ColorProfile::None {
            None
        } else {
            sanitize_osc8_url(dest_url)
        };
        (link_style, safe_url)
    }

    fn close_link_or_image(&mut self) {
        let popped = self.link_style_stack.pop();
        if popped.as_ref().and_then(|(u, _)| u.as_ref()).is_some() {
            self.current_line.push_str("\x1b]8;;\x07");
        }
        self.current_line.push_str(self.reset);
        self.reapply_active_styles(true);
    }

    fn handle_code_block_event<'e>(&mut self, event: Event<'e>) -> Option<Event<'e>> {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                self.flush_or_capture_list_prefix();
                self.in_code_block = true;
                self.code_block_lang = match kind {
                    CodeBlockKind::Fenced(lang) => sanitize_markdown_text(&lang, false).into_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code_block_buf.clear();
                None
            }
            Event::End(TagEnd::CodeBlock) => {
                self.in_code_block = false;
                let clean_code = sanitize_markdown_text(&self.code_block_buf, true);
                let effective_w = self.effective_block_width();
                let lang = self.code_block_lang.trim();
                let use_bg = !matches!(
                    self.theme.color_profile,
                    crate::theme::ColorProfile::None | crate::theme::ColorProfile::Ansi16
                );
                let bg = if use_bg {
                    self.theme.surface_elevated.as_str()
                } else {
                    ""
                };
                let highlighted =
                    crate::syntax::highlight_code_lines(&clean_code, lang, self.theme, bg);
                let mut block_lines = Vec::with_capacity(highlighted.len() + 1);

                if effective_w < 3 {
                    for line in highlighted {
                        for wrapped in wrap_text_with_ansi(&line, effective_w) {
                            block_lines.push(format!("{wrapped}{}", self.reset));
                        }
                    }
                } else {
                    let inner_w = effective_w - 2;
                    let bar_color = if !self.theme.border_accent.is_empty() {
                        self.theme.border_accent.as_str()
                    } else {
                        self.border_color
                    };
                    if !lang.is_empty() {
                        let lang_label =
                            crate::ansi::truncate_to_width(lang, inner_w, "…", false);
                        let label_color = if !self.theme.dim.is_empty() {
                            self.theme.dim.as_str()
                        } else {
                            self.code_color
                        };
                        block_lines.push(format!(
                            "{bar_color}│{} {bg}{label_color}{lang_label}{}",
                            self.reset, self.reset
                        ));
                    }
                    // Borderless left-gutter code block: no trailing right border, no right-edge
                    // space padding, and no `\x1b[K` so mouse drag-copy stays clean and Side Rail
                    // columns to the right are never cleared. Terminate every wrapped physical line
                    // with `self.reset` so syntax fg/italic styles cannot bleed into adjacent rails.
                    // Note: at `effective_w == 3` (`inner_w == 1`), an indivisible width-2 glyph
                    // cannot be split by `wrap_text_with_ansi` and is emitted intact.
                    for line in highlighted {
                        for wrapped in wrap_text_with_ansi(&line, inner_w) {
                            block_lines.push(format!(
                                "{bar_color}│{} {wrapped}{}",
                                self.reset, self.reset
                            ));
                        }
                    }
                }

                drop(clean_code);
                self.code_block_buf.clear();

                push_blockquote_lines_with_list(
                    &mut self.output_lines,
                    block_lines,
                    self.blockquote_depth,
                    &mut self.quote_cache,
                    self.width,
                    &mut self.pending_list_prefix,
                );
                self.output_lines.push((String::new(), true));
                None
            }
            Event::Code(text) | Event::Text(text) | Event::Html(text) | Event::InlineHtml(text)
                if self.in_code_block =>
            {
                self.code_block_buf.push_str(&text);
                None
            }
            Event::SoftBreak | Event::HardBreak if self.in_code_block => None,
            other => Some(other),
        }
    }

    fn handle_table_event<'e>(&mut self, event: Event<'e>) -> Option<Event<'e>> {
        match event {
            Event::Start(Tag::Table(alignments)) => {
                self.flush_or_capture_list_prefix();
                self.in_table = true;
                self.in_table_head = false;
                self.table_has_header = false;
                self.table_alignments = alignments;
                self.table_rows.clear();
                self.table_current_row.clear();
                None
            }
            Event::End(TagEnd::Table) => {
                self.in_table = false;
                self.in_table_head = false;
                let effective_w = self.effective_block_width();
                let table_lines = format_markdown_table_with_styles(
                    &self.table_rows,
                    &self.table_alignments,
                    self.table_has_header,
                    effective_w,
                    self.border_color,
                    self.reset,
                    self.theme.bold_open(),
                );
                push_blockquote_lines_with_list(
                    &mut self.output_lines,
                    table_lines,
                    self.blockquote_depth,
                    &mut self.quote_cache,
                    self.width,
                    &mut self.pending_list_prefix,
                );
                self.output_lines.push((String::new(), true));
                self.table_rows.clear();
                self.table_current_row.clear();
                self.table_alignments.clear();
                None
            }
            Event::Start(Tag::TableHead) => {
                self.in_table_head = true;
                self.table_current_row.clear();
                None
            }
            Event::End(TagEnd::TableHead) => {
                self.in_table_head = false;
                self.table_has_header = true;
                self.table_rows
                    .push(std::mem::take(&mut self.table_current_row));
                None
            }
            Event::Start(Tag::TableRow) => {
                self.table_current_row.clear();
                None
            }
            Event::End(TagEnd::TableRow) => {
                self.table_rows
                    .push(std::mem::take(&mut self.table_current_row));
                None
            }
            Event::Start(Tag::TableCell) => {
                self.current_line.clear();
                None
            }
            Event::End(TagEnd::TableCell) => {
                self.table_current_row
                    .push(std::mem::take(&mut self.current_line).trim().to_string());
                None
            }
            other => Some(other),
        }
    }

    fn open_link_or_image(&mut self, dest_url: &str) -> Option<String> {
        let (link_style, safe_url) = self.resolve_link_style_and_url(dest_url);
        if let Some(ref url) = safe_url {
            let _ = write!(self.current_line, "\x1b]8;;{url}\x07{link_style}");
        } else {
            self.current_line.push_str(link_style);
        }
        self.link_style_stack
            .push((safe_url.clone(), link_style.to_string()));
        safe_url
    }

    fn handle_link_or_image_event<'e>(&mut self, event: Event<'e>) -> Option<Event<'e>> {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                self.open_link_or_image(&dest_url);
                None
            }
            Event::End(TagEnd::Link) => {
                self.close_link_or_image();
                None
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                self.current_line.push_str("![");
                let safe_url = self.open_link_or_image(&dest_url);
                self.image_start_lens
                    .push((self.current_line.len(), safe_url));
                None
            }
            Event::End(TagEnd::Image) => {
                if let Some((start_len, fallback_url)) = self.image_start_lens.pop() {
                    if self.current_line.len() == start_len {
                        self.current_line
                            .push_str(fallback_url.as_deref().unwrap_or("image"));
                    }
                }
                self.close_link_or_image();
                self.current_line.push(']');
                None
            }
            other => Some(other),
        }
    }

    fn handle_list_event<'e>(&mut self, event: Event<'e>) -> Option<Event<'e>> {
        match event {
            Event::Start(Tag::List(first_num)) => {
                self.flush_or_capture_list_prefix();
                self.list_stack.push(first_num);
                None
            }
            Event::End(TagEnd::List(_)) => {
                self.flush_current_line();
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.output_lines.push((String::new(), true));
                }
                None
            }
            Event::Start(Tag::Item) => {
                self.flush_current_line();
                if let Some(outer) = self.pending_list_prefix.take() {
                    if outer.outer_qd < self.blockquote_depth {
                        // Preserve outer prefix at its own quote depth so `- > - item`
                        // renders `- │ - item` and `- > - - sub` renders `- │ - - sub`.
                        self.pending_list_prefix = Some(outer);
                    } else {
                        self.current_line.push_str(&outer.prefix);
                    }
                } else {
                    let depth = self.list_stack.len().saturating_sub(1);
                    for _ in 0..depth {
                        self.current_line.push_str("  ");
                    }
                }
                if let Some(Some(ref mut n)) = self.list_stack.last_mut() {
                    let _ = write!(self.current_line, "{n}. ");
                    *n += 1;
                } else {
                    self.current_line.push_str("- ");
                }
                self.pending_list_marker = true;
                None
            }
            Event::End(TagEnd::Item) => {
                self.flush_current_line();
                if let Some(outer) = self.pending_list_prefix.take() {
                    push_blockquote_line_with_list(
                        &mut self.output_lines,
                        outer.prefix,
                        outer.outer_qd,
                        &mut self.quote_cache,
                        self.width,
                        false,
                        &mut self.pending_list_prefix,
                    );
                }
                None
            }
            Event::TaskListMarker(checked) => {
                let (color, marker) = if checked {
                    (&self.theme.success, "[x]")
                } else {
                    (&self.theme.dim, "[ ]")
                };
                let _ = write!(self.current_line, "{color}{marker}{} ", self.reset);
                None
            }
            other => Some(other),
        }
    }

    fn handle_other_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if !self.pending_list_marker {
                    self.flush_current_line();
                }
                self.pending_list_marker = false;
                let prefix = match level {
                    HeadingLevel::H1 => "# ",
                    HeadingLevel::H2 => "## ",
                    HeadingLevel::H3 => "### ",
                    HeadingLevel::H4 => "#### ",
                    HeadingLevel::H5 => "##### ",
                    HeadingLevel::H6 => "###### ",
                };
                self.active_heading_is_h1 = matches!(level, HeadingLevel::H1);
                let heading_style = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => {
                        if !self.theme.md_heading.is_empty() {
                            self.theme.md_heading.clone()
                        } else {
                            self.theme.heading_primary_fallback().to_string()
                        }
                    }
                    _ => format!("{}{}", self.theme.bold_open(), self.theme.text),
                };
                self.current_line.push_str(&heading_style);
                self.current_line.push_str(prefix);
                self.active_heading_style = Some(heading_style);
            }
            Event::End(TagEnd::Heading(_)) => {
                self.active_heading_style = None;
                self.current_line.push_str(self.reset);
                self.flush_current_line();
                if self.active_heading_is_h1 {
                    let eff_depth = effective_quote_depth(self.blockquote_depth, self.width);
                    let hline_w = self.width.saturating_sub(eff_depth * 2).clamp(1, 40);
                    let mut hline =
                        String::with_capacity(self.border_color.len() + hline_w * 3 + 4);
                    hline.push_str(self.border_color);
                    hline.extend(std::iter::repeat_n('─', hline_w));
                    hline.push_str(self.reset);
                    push_blockquote_line_with_list(
                        &mut self.output_lines,
                        hline,
                        self.blockquote_depth,
                        &mut self.quote_cache,
                        self.width,
                        true,
                        &mut self.pending_list_prefix,
                    );
                    self.active_heading_is_h1 = false;
                }
                self.output_lines.push((String::new(), true));
            }
            Event::Start(Tag::Paragraph) => {
                if !self.pending_list_marker {
                    self.flush_current_line();
                }
                self.pending_list_marker = false;
            }
            Event::End(TagEnd::Paragraph) => {
                self.flush_current_line();
                self.output_lines.push((String::new(), true));
            }
            Event::Start(Tag::BlockQuote(_)) => {
                self.flush_or_capture_list_prefix();
                self.blockquote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.flush_current_line();
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                self.output_lines.push((String::new(), true));
            }
            Event::Start(Tag::Emphasis) => {
                if self.italic_depth == 0 {
                    self.current_line.push_str(self.theme.italic_open());
                }
                self.italic_depth += 1;
            }
            Event::End(TagEnd::Emphasis) => {
                self.italic_depth = self.italic_depth.saturating_sub(1);
                if self.italic_depth == 0 {
                    self.current_line.push_str(self.theme.italic_close());
                }
            }
            Event::Start(Tag::Strong) => {
                if self.strong_depth == 0 {
                    self.current_line.push_str(self.theme.bold_open());
                }
                self.strong_depth += 1;
            }
            Event::End(TagEnd::Strong) => {
                self.strong_depth = self.strong_depth.saturating_sub(1);
                if self.strong_depth == 0 {
                    self.current_line.push_str(self.theme.bold_close());
                    if let Some(ref h_style) = self.active_heading_style {
                        self.current_line.push_str(h_style);
                    }
                    if self.in_table_head {
                        self.current_line.push_str(self.theme.bold_open());
                    }
                    if let Some((_, ref link_style)) = self.link_style_stack.last() {
                        self.current_line.push_str(link_style);
                    }
                }
            }
            Event::Start(Tag::Strikethrough) => {
                if self.strike_depth == 0 {
                    self.current_line.push_str(self.theme.strike_open());
                }
                self.strike_depth += 1;
            }
            Event::End(TagEnd::Strikethrough) => {
                self.strike_depth = self.strike_depth.saturating_sub(1);
                if self.strike_depth == 0 {
                    self.current_line.push_str(self.theme.strike_close());
                }
            }
            Event::Code(text) if !self.in_code_block => {
                let clean = sanitize_markdown_text(&text, false);
                let _ = write!(
                    self.current_line,
                    "{}{}{clean}{}",
                    self.theme.surface_elevated, self.code_color, self.reset
                );
                self.reapply_active_styles(false);
            }
            Event::Text(text) if !self.in_code_block => {
                self.current_line
                    .push_str(&sanitize_markdown_text(&text, false));
            }
            Event::Html(html) if !self.in_code_block => {
                self.flush_or_capture_list_prefix();
                let clean = sanitize_markdown_text(&html, true);
                let trimmed = clean.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    for line in trimmed.split('\n') {
                        let line = line.trim_end_matches('\r');
                        push_blockquote_line_with_list(
                            &mut self.output_lines,
                            line.to_string(),
                            self.blockquote_depth,
                            &mut self.quote_cache,
                            self.width,
                            false,
                            &mut self.pending_list_prefix,
                        );
                    }
                }
            }
            Event::InlineHtml(html) if !self.in_code_block => {
                if self.in_table
                    && matches!(
                        html.trim().to_ascii_lowercase().as_str(),
                        "<br>" | "<br/>" | "<br />"
                    )
                {
                    if !self.current_line.is_empty() && !self.current_line.ends_with(' ') {
                        self.current_line.push(' ');
                    }
                } else {
                    self.current_line
                        .push_str(&sanitize_markdown_text(&html, false));
                }
            }
            Event::Rule => {
                self.flush_or_capture_list_prefix();
                let rule_w = self.effective_block_width().min(40);
                let mut rule = String::with_capacity(self.border_color.len() + rule_w * 3 + 4);
                rule.push_str(self.border_color);
                rule.extend(std::iter::repeat_n('─', rule_w));
                rule.push_str(self.reset);
                push_blockquote_line_with_list(
                    &mut self.output_lines,
                    rule,
                    self.blockquote_depth,
                    &mut self.quote_cache,
                    self.width,
                    true,
                    &mut self.pending_list_prefix,
                );
                self.output_lines.push((String::new(), true));
            }
            Event::SoftBreak if !self.in_code_block => {
                self.current_line.push(' ');
            }
            Event::HardBreak if !self.in_code_block && self.in_table => {
                self.current_line.push(' ');
            }
            Event::HardBreak if !self.in_code_block && !self.in_table => {
                let has_osc8 = self.link_style_stack.iter().any(|(u, _)| u.is_some());
                let has_styles = self.active_heading_style.is_some()
                    || self.strong_depth > 0
                    || self.italic_depth > 0
                    || self.strike_depth > 0
                    || !self.link_style_stack.is_empty();
                if has_osc8 {
                    self.current_line.push_str("\x1b]8;;\x07");
                }
                if has_styles {
                    self.current_line.push_str(self.reset);
                }
                self.flush_current_line();
                self.reapply_active_styles(true);
            }
            _ => {}
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        let Some(event) = self.handle_code_block_event(event) else {
            return;
        };
        let Some(event) = self.handle_table_event(event) else {
            return;
        };
        let Some(event) = self.handle_link_or_image_event(event) else {
            return;
        };
        let Some(event) = self.handle_list_event(event) else {
            return;
        };
        self.handle_other_event(event);
    }

    fn finish(mut self) -> Vec<String> {
        self.flush_current_line();

        // Strip trailing empty lines
        while self
            .output_lines
            .last()
            .map(|(l, _)| l.is_empty())
            .unwrap_or(false)
        {
            self.output_lines.pop();
        }

        // Clean wrap to target terminal width
        let mut final_lines = Vec::with_capacity(self.output_lines.len());
        for (line, pre_fitted) in self.output_lines {
            if line.is_empty() {
                final_lines.push(String::new());
            } else if pre_fitted
                || (!line.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r')
                    && visible_width(&line) <= self.width)
            {
                final_lines.push(line);
            } else {
                for wrapped in wrap_text_with_ansi(&line, self.width) {
                    final_lines.push(wrapped);
                }
            }
        }

        final_lines
    }
}

/// Renders Markdown directly with borrowed `source` and `theme` without constructing an intermediate `MarkdownView`.
pub fn render_markdown(source: &str, theme: &Theme, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }

    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);

    let clean_source: Cow<'_, str> = if source.as_bytes().contains(&0x1b) {
        Cow::Owned(crate::ansi::strip_ansi(source))
    } else {
        Cow::Borrowed(source)
    };
    let parser = Parser::new_ext(&clean_source, options);

    let mut state = MarkdownRenderState::new(theme, width);
    for event in parser {
        state.handle_event(event);
    }
    state.finish()
}

impl Component for MarkdownView {
    fn render(&self, width: usize) -> Vec<String> {
        render_markdown(&self.source, &self.theme, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::strip_ansi;

    #[test]
    fn narrow_table_stays_within_width() {
        let md = "| Name | Status | Owner |\n|---|---|---|\n| Auth | OK | team |";
        let lines = MarkdownView::new(md)
            .with_theme(Theme::dark())
            .render(10);
        assert!(!lines.is_empty());
        assert!(
            lines.iter().all(|l| crate::ansi::visible_width(l) <= 10),
            "{lines:?}"
        );
    }

    #[test]
    fn table_uses_unicode_box_drawing() {
        let md = "| A | B |\n|---|---|\n| 1 | 2 |";
        let lines = MarkdownView::new(md)
            .with_theme(Theme::dark())
            .render(40);
        let joined = lines.join("\n");
        assert!(joined.contains('┌') && joined.contains('┬') && joined.contains('┐'));
        assert!(joined.contains('├') && joined.contains('┼') && joined.contains('┤'));
        assert!(joined.contains('└') && joined.contains('┴') && joined.contains('┘'));
        assert!(!joined.contains('|'), "{joined}");
    }

    #[test]
    fn task_markers_come_from_theme() {
        let t = Theme::dark();
        let lines = MarkdownView::new("- [x] done\n- [ ] todo")
            .with_theme(t.clone())
            .render(40);
        let joined = lines.join("\n");
        assert!(joined.contains(&t.success), "{joined}");
        assert!(!joined.contains("\x1b[32m"), "{joined}");
    }

    #[test]
    fn headings_have_distinct_hierarchy() {
        let lines = MarkdownView::new("# One\n\n### Three")
            .with_theme(Theme::dark())
            .render(40);
        let h1 = lines.iter().find(|l| l.contains("One")).unwrap();
        let h3 = lines.iter().find(|l| l.contains("Three")).unwrap();
        assert_ne!(h1, h3);
        assert!(lines.iter().any(|l| l.contains('─')), "{lines:?}");
    }

    #[test]
    fn test_markdown_renders_tables_and_tasklists() {
        let src = "\
| Name | Status |
| --- | --- |
| Auth | OK |

- [x] Done task
- [ ] Pending task";
        let lines = MarkdownView::new(src).render(50);
        let plain = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(plain.contains("Name"));
        assert!(plain.contains("Auth"));
        assert!(plain.contains("──"));
        assert!(plain.contains("[x] Done task"));
        assert!(plain.contains("[ ] Pending task"));
    }

    #[test]
    fn test_markdown_strips_terminal_control_sequences() {
        let src = "Hello \x1b[31mRED\x1b[0m and \x1b]2;pwned\x07world\n\n```rust\nlet s = \"\x1b[2Jclear\";\n```";
        let lines = MarkdownView::new(src).render(60);
        let joined = lines.join("\n");
        assert!(!joined.contains("\x1b[31m"));
        assert!(!joined.contains("\x1b]2;pwned"));
        assert!(!joined.contains("\x1b[2J"));
        let plain: String = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Hello RED and world"));
    }

    #[test]
    fn test_markdown_code_block_fits_narrow_width() {
        let src = "```rust\nlet very_long_identifier = \"abcdefghijklmnopqrstuvwxyz\";\n```";
        for w in [10usize, 24, 40] {
            let lines = MarkdownView::new(src).render(w);
            for line in &lines {
                assert!(
                    visible_width(line) <= w,
                    "Line width {} exceeded box width {w}: {line:?}",
                    visible_width(line)
                );
            }
        }
    }

    #[test]
    fn test_markdown_heading_preserves_styling_after_inline_code() {
        let src = "### Why `sourceInfo` should not be optional";
        let theme = Theme::dark();
        let lines = MarkdownView::new(src).render(80);
        let joined = lines.join("\n");
        assert!(
            joined.contains(&theme.md_code),
            "inline code must use theme token"
        );
        let code_marker = "sourceInfo\x1b[0m";
        let code_end = joined.find(code_marker).unwrap() + code_marker.len();
        let after_idx = joined.find("should not be optional").unwrap();
        let between = &joined[code_end..after_idx];
        assert!(
            between.contains(&theme.md_heading)
                || between.contains(&theme.accent)
                || between.contains(&theme.text),
            "Heading style must be re-applied immediately after inline code: {between:?}"
        );
    }

    #[test]
    fn test_markdown_table_narrow_width_does_not_overflow() {
        let src = "| ColumnOne | ColumnTwo |\n| --- | --- |\n| very_long_value_one | very_long_value_two |";
        // Narrow width smaller than overhead
        let lines = MarkdownView::new(src).render(6);
        for line in &lines {
            // Should not produce an unconstrained 100-character line
            assert!(
                crate::ansi::visible_width(line) <= 12,
                "Table line exceeded expected bounds: {:?}",
                line
            );
        }
    }

    #[test]
    fn test_markdown_softbreak_preserves_space() {
        let src = "Hello\nworld";
        let lines = MarkdownView::new(src).render(40);
        let plain = lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plain.contains("Hello world"),
            "Paragraph softbreak must have space between lines: {plain}"
        );
    }

    #[test]
    fn sanitize_osc8_url_enforces_strict_scheme_allowlist() {
        assert_eq!(
            sanitize_osc8_url("https://example.com/path"),
            Some("https://example.com/path".to_string())
        );
        assert_eq!(
            sanitize_osc8_url("HTTP://EXAMPLE.COM"),
            Some("HTTP://EXAMPLE.COM".to_string())
        );
        assert_eq!(
            sanitize_osc8_url("MailTo:user@example.com"),
            Some("MailTo:user@example.com".to_string())
        );
        assert_eq!(sanitize_osc8_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_osc8_url("data:text/html,<script>"), None);
        assert_eq!(sanitize_osc8_url("file:///etc/passwd"), None);
        assert_eq!(sanitize_osc8_url("vbscript:msgbox(1)"), None);
        assert_eq!(sanitize_osc8_url("ftp://example.com"), None);
        assert_eq!(sanitize_osc8_url("/relative/path"), None);

        let lines = render_markdown("[click](file:///etc/passwd)", &Theme::dark(), 60);
        let joined = lines.join("\n");
        assert!(!joined.contains("\x1b]8;"), "disallowed scheme must not emit OSC 8: {joined:?}");
    }

    #[test]
    fn narrow_table_fallback_strips_ansi_from_styled_cells() {
        let rows = vec![
            vec!["\x1b[31mHeader\x1b[0m".to_string(), "\x1b[32mCol2\x1b[0m".to_string()],
            vec!["\x1b[1mVal\x1b[0m".to_string(), "\u{4E16}\u{754C}".to_string()],
        ];
        // col_count = 2 => overhead = 7; max_width = 6 triggers narrow fallback
        let lines = format_markdown_table(&rows, &[], true, 6, "");
        for line in &lines {
            // No bare '\x1b' followed by '[' or non-reset remnants from cell slicing
            assert!(!line.contains('\x1b'), "unexpected escape in narrow fallback: {line:?}");
        }
        assert!(lines.iter().any(|l| l.contains('H') && l.contains('C')));
        assert!(lines.iter().any(|l| l.contains('V')));
    }

    #[test]
    fn sanitize_markdown_text_strips_bidi_overrides_and_escapes() {
        let payload = "safe\u{202E}reversed\u{2066}iso\u{2069}\x1b]0;title\x07\t\x00ok";
        let sanitized = sanitize_markdown_text(payload, false);
        assert_eq!(sanitized, "safereversediso   ok");
        assert!(!sanitized.contains('\u{202E}'));
        assert!(!sanitized.contains('\u{2066}'));
        assert!(!sanitized.contains('\x1b'));
    }

    #[test]
    fn loose_list_does_not_flush_lone_marker() {
        let md = "- first item\n\n- second item\n\n1. ordered one\n\n2. ordered two\n";
        let lines = MarkdownView::new(md).render(60);
        let plain: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(
            plain.iter().any(|l| l == "- first item"),
            "lone marker flushed before paragraph: {plain:?}"
        );
        assert!(
            plain.iter().any(|l| l == "1. ordered one"),
            "lone ordered marker flushed before paragraph: {plain:?}"
        );
    }

    #[test]
    fn html_and_inline_html_are_rendered_sanitized() {
        let md = "<div>block\x1b[31m\u{202E}</div>\n\nInline <span>hi\u{202E}</span>!";
        let lines = MarkdownView::new(md).render(60);
        let joined = lines.join("\n");
        assert!(!joined.contains("\x1b[31m"), "{joined:?}");
        assert!(!joined.contains('\u{202E}'), "{joined:?}");
        let plain = strip_ansi(&joined);
        assert!(plain.contains("<div>block</div>"), "{plain:?}");
        assert!(plain.contains("Inline <span>hi</span>!"), "{plain:?}");
    }

    #[test]
    fn narrow_table_between_overhead_and_min_normal_does_not_overflow() {
        let rows = vec![
            vec!["A".to_string(), "B".to_string(), "C".to_string()],
            vec!["1".to_string(), "2".to_string(), "3".to_string()],
        ];
        // col_count = 3 -> overhead = 10, min normal = 13; test w = 11 and w = 12
        for w in [11usize, 12] {
            let lines = format_markdown_table(&rows, &[], true, w, "");
            assert!(!lines.is_empty());
            for l in &lines {
                assert!(
                    visible_width(l) <= w,
                    "table line overflowed width {w}: {} ({l:?})",
                    visible_width(l)
                );
            }
        }
    }

    #[test]
    fn blockquote_wrapped_lines_keep_prefix() {
        let md = "> This is a long quoted sentence that must wrap cleanly across multiple lines";
        let lines = MarkdownView::new(md).render(25);
        assert!(lines.len() >= 3, "expected wrapped lines: {lines:?}");
        for l in &lines {
            let plain = strip_ansi(l);
            assert!(
                plain.starts_with("│ "),
                "wrapped blockquote line missing prefix: {plain:?}"
            );
            assert!(visible_width(l) <= 25, "overflow: {plain:?}");
        }
    }

    #[test]
    fn markdown_preserves_inline_styles_blockquote_rules_and_hardbreak_links() {
        let lines = MarkdownView::new("**bold `code` tail**").render(60);
        let line = &lines[0];
        let tail_idx = line.find("tail").unwrap();
        assert!(
            line[..tail_idx].rfind("\x1b[1m").is_some_and(|b| {
                line[b..tail_idx]
                    .rfind("\x1b[0m")
                    .is_none_or(|r| b > r)
            }),
            "bold must be restored after inline code reset: {line:?}"
        );

        let bq = MarkdownView::new("> # Heading\n>\n> ---\n>\n> [a  \nb](https://example.com)").render(30);
        assert!(bq.iter().all(|l| l.is_empty() || strip_ansi(l).starts_with("│ ")), "{bq:?}");
        let link_lines: Vec<_> = bq
            .iter()
            .filter(|l| {
                let plain = strip_ansi(l);
                plain == "│ a" || plain == "│ b"
            })
            .collect();
        assert_eq!(link_lines.len(), 2, "{bq:?}");
        assert!(link_lines[0].contains("\x1b]8;;\x07"), "HardBreak must close OSC8 before prefix: {link_lines:?}");
        assert!(link_lines[1].contains("\x1b]8;;https://example.com\x07"), "HardBreak must reopen OSC8 after prefix: {link_lines:?}");
    }

    #[test]
    fn markdown_table_header_only_alignment_hardbreak_image_and_deep_blockquote() {
        // 1. Header-only table must not emit middle ├─┼─┤ separator
        let header_only = format_markdown_table(
            &[vec!["H1".into(), "H2".into()]],
            &[],
            true,
            20,
            "",
        );
        assert!(!header_only.join("\n").contains('├'), "{header_only:?}");

        // 2. Inline code in table header preserves bold for trailing text & HardBreak in cell adds space
        let md_tbl = "| H `c` tail | B |\n| :---: | ---: |\n| x<br>y | 42 |";
        let tbl_lines = render_markdown(md_tbl, &Theme::dark(), 50);
        let hdr = &tbl_lines[1];
        let tail_idx = hdr.find("tail").unwrap();
        assert!(hdr[..tail_idx].contains("\x1b[1m"), "header bold lost after code: {hdr:?}");
        let body_plain = strip_ansi(&tbl_lines[3]);
        assert!(body_plain.contains("x y"), "table HardBreak joined words: {body_plain:?}");
        assert!(body_plain.contains("  42 "), "Right alignment failed: {body_plain:?}");

        // 3. Large 50KB cell table water-fills quickly and fits width
        let big_cell = "x".repeat(50_000);
        let big_rows = vec![
            vec!["Short".into(), big_cell],
            vec!["A".into(), "B".into()],
        ];
        let big_lines = format_markdown_table(&big_rows, &[], true, 40, "");
        assert!(big_lines.iter().all(|l| visible_width(l) <= 40));

        // 4. Deep blockquote at narrow width never exceeds width or splits "│ "
        let deep = render_markdown("> > > > > hello world", &Theme::dark(), 6);
        assert!(deep.iter().all(|l| visible_width(l) <= 6), "{deep:?}");

        // 5. Image tag renders alt text (preserving outer bold on `]`); URL with tab/space is rejected
        assert_eq!(sanitize_osc8_url("https://example.com/a\tb"), None);
        assert_eq!(sanitize_osc8_url("https://example.com/a b"), None);
        let img = render_markdown("**![logo](https://example.com/logo.png)**", &Theme::dark(), 60);
        let img_joined = img.join("\n");
        assert!(strip_ansi(&img_joined).contains("![logo]"), "{img:?}");
        assert!(img_joined.contains("\x1b[1m]"), "closing ']' lost outer bold: {img_joined:?}");

        // 6. Bold inside link inside heading keeps link style after **bold**
        let h_link = render_markdown("# [a **b** c](https://example.com)", &Theme::dark(), 60);
        let h_joined = h_link.join("\n");
        let c_pos = h_joined.find(" c").unwrap();
        let theme = Theme::dark();
        assert!(
            h_joined[..c_pos].ends_with(&theme.md_link)
                || h_joined[h_joined.find("b").unwrap()..c_pos].contains(&theme.md_link),
            "link style lost after End(Strong): {h_joined:?}"
        );

        // 7. Compact table puts '…' on body rows as well as header
        let compact = format_markdown_table(
            &[
                vec!["A".into(), "B".into(), "C".into()],
                vec!["1".into(), "2".into(), "3".into()],
            ],
            &[],
            true,
            5,
            "",
        );
        assert_eq!(strip_ansi(&compact[1]), "│A│…│");
        assert_eq!(strip_ansi(&compact[3]), "│1│…│");

        // 8. Empty alt-text image renders fallback text; sanitize_osc8_url trims whitespace
        assert_eq!(
            sanitize_osc8_url("  https://example.com  "),
            Some("https://example.com".to_string())
        );
        let empty_alt = render_markdown("![](https://example.com/a.png)", &Theme::dark(), 60);
        assert!(strip_ansi(&empty_alt.join("\n")).contains("![https://example.com/a.png]"));

        // 9. List items starting with blockquote, codeblock, table, or nested list keep marker inline
        let list_blocks = render_markdown(
            "- > quoted\n\n- ```\n  code\n  ```\n\n- | H |\n  | - |\n  | x |\n\n- - sub",
            &Theme::dark(),
            30,
        );
        let list_plain: Vec<String> = list_blocks.iter().map(|l| strip_ansi(l)).collect();
        assert!(list_plain.iter().any(|l| l == "- │ quoted"), "{list_plain:?}");
        assert!(list_plain.iter().any(|l| l.starts_with("- │ code")), "{list_plain:?}");
        assert!(list_plain.iter().any(|l| l == "- - sub"), "{list_plain:?}");
        assert!(list_blocks.iter().all(|l| visible_width(l) <= 30), "{list_blocks:?}");

        // 10. Blockquote enclosing a list item starting with a codeblock places outer quote bar before list marker
        let quoted_list_code = render_markdown("> - ```\n>   code\n>   ```", &Theme::dark(), 30);
        let qlc_plain: Vec<String> = quoted_list_code.iter().map(|l| strip_ansi(l)).collect();
        assert!(qlc_plain.iter().any(|l| l.starts_with("│ - │")), "{qlc_plain:?}");
    }

    #[test]
    fn blockquote_prefix_cache_slices_nested_depths_identically() {
        let qc = "\x1b[90m";
        let rst = "\x1b[0m";
        let unit = format!("{qc}\u{2502}{rst} ");
        let mut cache = BlockquotePrefixCache::new(qc, rst);

        for depth in [0usize, 1, 3, 2, 1] {
            let expected = unit.repeat(depth);
            assert_eq!(cache.get(depth), expected, "depth {depth}");
        }

        let (outer, inner) = cache.get_pair(2, 1);
        assert_eq!(outer, unit.repeat(2));
        assert_eq!(inner, unit);
    }

    #[test]
    fn markdown_render_state_handles_code_table_link_and_list_events() {
        let theme = Theme::dark();
        let md = "- [x] task with [link](https://example.com) and ![img](https://example.com/a.png)\n\n```rust\nlet x = 1;\n```\n\n| A | B |\n| - | - |\n| 1 | 2 |\n";
        let mut options = Options::empty();
        options.insert(Options::ENABLE_STRIKETHROUGH);
        options.insert(Options::ENABLE_TABLES);
        options.insert(Options::ENABLE_TASKLISTS);

        let mut st = MarkdownRenderState::new(&theme, 40);
        for ev in Parser::new_ext(md, options) {
            if let Some(ev) = st.handle_code_block_event(ev) {
                if let Some(ev) = st.handle_table_event(ev) {
                    if let Some(ev) = st.handle_link_or_image_event(ev) {
                        if let Some(ev) = st.handle_list_event(ev) {
                            st.handle_other_event(ev);
                        }
                    }
                }
            }
        }
        assert_eq!(st.finish(), render_markdown(md, &theme, 40));
    }

    #[test]
    fn nested_list_inside_blockquote_inside_list_preserves_outer_depth() {
        let lines = render_markdown("- > - item", &Theme::dark(), 30);
        let plain: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain.iter().any(|l| l == "- │ - item"), "{plain:?}");

        let nested = render_markdown("- > - - sub", &Theme::dark(), 30);
        let nested_plain: Vec<String> = nested.iter().map(|l| strip_ansi(l)).collect();
        assert!(nested_plain.iter().any(|l| l == "- │ - - sub"), "{nested_plain:?}");
    }

    #[test]
    fn narrow_table_closes_trailing_ansi() {
        let rows = vec![vec!["\x1b[31mhi".to_string()]];
        let out = format_markdown_table_with_styles(
            &rows,
            &[],
            false,
            2,
            "\x1b[90m",
            "\x1b[0m",
            "\x1b[1m",
        );
        assert_eq!(out.len(), 1);
        assert!(out[0].ends_with("\x1b[0m"), "{out:?}");
    }

    #[test]
    fn borderless_code_block_has_no_right_border_or_padding_and_terminates_wrapped_lines() {
        let theme = Theme::dark();
        let src = "```rust\nlet x = \"abcdefghij klmnop qrstuv\";\n```";
        let lines = render_markdown(src, &theme, 20);
        assert!(lines.len() >= 3, "expected lang header and wrapped lines: {lines:?}");
        for line in &lines {
            let plain = strip_ansi(line);
            assert!(plain.starts_with("│ "), "missing left gutter: {plain:?}");
            assert!(!plain.ends_with('│'), "unexpected trailing right border: {plain:?}");
            assert!(!plain.ends_with(' '), "unexpected right-edge padding space: {plain:?}");
            assert!(line.ends_with("\x1b[0m"), "wrapped line missing reset: {line:?}");
            assert!(!line.contains("\x1b[K"), "must not emit EL erase: {line:?}");
        }
    }

    #[test]
    fn code_block_narrow_widths_1_2_3_stay_bounded_and_truncate_lang() {
        let theme = Theme::dark();
        let src = "```rust\nlet a = 1;\n```";
        for w in [1usize, 2, 3] {
            let lines = render_markdown(src, &theme, w);
            assert!(!lines.is_empty(), "w={w}");
            for line in &lines {
                assert!(
                    visible_width(line) <= w,
                    "w={w} overflowed ({}): {line:?}",
                    visible_width(line)
                );
                assert!(line.ends_with("\x1b[0m"), "w={w} missing reset: {line:?}");
            }
            if w == 3 {
                assert_eq!(strip_ansi(&lines[0]), "│ …", "lang must truncate to ellipsis at w=3");
            }
        }
    }

    #[test]
    fn code_block_ansi16_omits_surface_elevated_bg() {
        let ansi16 = Theme::dark().with_color_profile(crate::theme::ColorProfile::Ansi16);
        assert!(!ansi16.surface_elevated.is_empty());
        let src = "```rust\nlet x = 1;\n```";
        let lines = render_markdown(src, &ansi16, 40);
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                !line.contains(&ansi16.surface_elevated),
                "Ansi16 code block must omit surface_elevated bg: {line:?}"
            );
            assert!(
                !line.contains("\x1b[48;") && !line.contains("\x1b[100m") && !line.contains("\x1b[40m"),
                "Ansi16 code block leaked bg escape: {line:?}"
            );
        }
    }

    #[test]
    fn code_block_surface_elevated_bg_persists_onto_wrapped_continuation_lines() {
        let theme = Theme::dark();
        let mut expected_tracker = crate::ansi::AnsiCodeTracker::default();
        expected_tracker.process(&theme.surface_elevated);
        let expected_bg = expected_tracker
            .bg_color
            .expect("dark theme has surface_elevated bg");

        let src = "```rust\nlet x = \"abcdefghij klmnop qrstuv\";\n```";
        let lines = render_markdown(src, &theme, 20);
        assert!(lines.len() >= 3, "expected wrapped continuation lines: {lines:?}");
        for (idx, line) in lines.iter().enumerate().skip(2) {
            let gutter_end = line.find('│').expect("missing left gutter");
            let after_gutter = &line[gutter_end + '│'.len_utf8()..];
            let mut tracker = crate::ansi::AnsiCodeTracker::default();
            let mut i = 0;
            let mut saw_code_char = false;
            while i < after_gutter.len() {
                if after_gutter.as_bytes()[i] == 0x1b {
                    let len = crate::ansi::ansi_code_len(after_gutter, i);
                    if len > 0 {
                        tracker.process(&after_gutter[i..i + len]);
                        i += len;
                        continue;
                    }
                }
                let ch = after_gutter[i..].chars().next().unwrap();
                if ch != ' ' {
                    saw_code_char = true;
                    break;
                }
                i += ch.len_utf8();
            }
            assert!(saw_code_char, "continuation line {idx} has no code text: {line:?}");
            assert_eq!(
                tracker.bg_color.as_ref(),
                Some(&expected_bg),
                "continuation line {idx} lost surface_elevated bg: {line:?}"
            );
        }
    }

    #[test]
    fn code_block_lang_header_strips_ansi_osc_and_bidi_escapes() {
        let theme = Theme::dark();
        let mut st = MarkdownRenderState::new(&theme, 40);
        let dirty_lang = "rust\x1b[31m\x1b]0;pwned\x07\u{202E}X";
        st.handle_event(Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(
            dirty_lang.into(),
        ))));
        st.handle_event(Event::Text("let x = 1;".into()));
        st.handle_event(Event::End(TagEnd::CodeBlock));
        let lines = st.finish();
        assert!(!lines.is_empty());
        let header = &lines[0];
        assert!(!header.contains("\x1b[31m"), "{header:?}");
        assert!(!header.contains("pwned"), "{header:?}");
        assert!(!header.contains('\u{202E}'), "{header:?}");
        assert_eq!(strip_ansi(header), "│ rustX");
    }
}

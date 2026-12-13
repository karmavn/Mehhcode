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
                crate::ansi::truncate_to_width(
                    &row.join(" "),
                    max_width,
                    "…",
                    false,
                )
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

    if max_width > overhead {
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
    } else {
        col_widths.fill(1);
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

    #[cfg(test)]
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

fn push_blockquote_line_with_list(
    target: &mut Vec<(String, bool)>,
    line: String,
    quote_depth: usize,
    quote_cache: &mut BlockquotePrefixCache<'_>,
    width: usize,
    pre_fitted: bool,
    pending_list_prefix: &mut Option<(String, usize)>,
) {
    let eff_depth = effective_quote_depth(quote_depth, width);
    let list_entry = pending_list_prefix.take();
    if eff_depth == 0 && list_entry.is_none() {
        target.push((line, pre_fitted));
        return;
    }
    let outer_depth = list_entry
        .as_ref()
        .map_or(0, |&(_, list_qd)| list_qd.min(eff_depth));
    let inner_depth = eff_depth.saturating_sub(outer_depth);
    let list_pfx = list_entry.map(|(s, _)| s);
    let list_w = list_pfx.as_deref().map_or(0, visible_width);
    let inner_width = width.saturating_sub(eff_depth * 2 + list_w).max(1);
    let wrapped = if pre_fitted
        || (!line.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r')
            && visible_width(&line) <= inner_width)
    {
        vec![line]
    } else {
        wrap_text_with_ansi(&line, inner_width)
    };
    let (outer_quote_prefix, inner_quote_prefix) = quote_cache.get_pair(outer_depth, inner_depth);
    let out_pre_fitted = width > eff_depth * 2 + list_w;
    let cont_pad = if list_w > 0 {
        " ".repeat(list_w)
    } else {
        String::new()
    };
    for (idx, l) in wrapped.into_iter().enumerate() {
        let lp = if idx == 0 {
            list_pfx.as_deref().unwrap_or("")
        } else {
            cont_pad.as_str()
        };
        target.push((
            format!("{outer_quote_prefix}{lp}{inner_quote_prefix}{l}"),
            out_pre_fitted,
        ));
    }
}

fn push_blockquote_lines_with_list(
    target: &mut Vec<(String, bool)>,
    lines: Vec<String>,
    quote_depth: usize,
    quote_cache: &mut BlockquotePrefixCache<'_>,
    width: usize,
    pending_list_prefix: &mut Option<(String, usize)>,
) {
    let eff_depth = effective_quote_depth(quote_depth, width);
    let list_entry = pending_list_prefix.take();
    if eff_depth == 0 && list_entry.is_none() {
        target.extend(lines.into_iter().map(|l| (l, true)));
        return;
    }
    let outer_depth = list_entry
        .as_ref()
        .map_or(0, |&(_, list_qd)| list_qd.min(eff_depth));
    let inner_depth = eff_depth.saturating_sub(outer_depth);
    let list_pfx = list_entry.map(|(s, _)| s);
    let list_w = list_pfx.as_deref().map_or(0, visible_width);
    let (outer_quote_prefix, inner_quote_prefix) = quote_cache.get_pair(outer_depth, inner_depth);
    let pre_fitted = width > eff_depth * 2 + list_w;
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

#[allow(clippy::too_many_arguments)]
fn reapply_active_styles(
    out: &mut String,
    theme: &Theme,
    active_heading_style: Option<&str>,
    in_table_head: bool,
    strong_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    link_style_stack: &[(Option<String>, String)],
    reopen_osc8: bool,
) {
    if let Some(h_style) = active_heading_style {
        out.push_str(h_style);
    }
    if in_table_head || strong_depth > 0 {
        out.push_str(theme.bold_open());
    }
    if italic_depth > 0 {
        out.push_str(theme.italic_open());
    }
    if strike_depth > 0 {
        out.push_str(theme.strike_open());
    }
    if let Some((ref outer_url, ref outer_style)) = link_style_stack.last() {
        if reopen_osc8 {
            if let Some(url) = outer_url {
                let _ = write!(out, "\x1b]8;;{url}\x07");
            }
        }
        out.push_str(outer_style);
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

    let mut output_lines: Vec<(String, bool)> = Vec::new();
    let mut current_line = String::new();

    let mut in_code_block = false;
    let mut code_block_lang = String::new();
    let mut code_block_buf = String::new();

    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_has_header = false;
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut table_current_row: Vec<String> = Vec::new();

    let mut blockquote_depth = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_list_marker = false;
    let mut pending_list_prefix: Option<(String, usize)> = None;
    let mut link_style_stack: Vec<(Option<String>, String)> = Vec::new();
    let mut image_start_lens: Vec<(usize, Option<String>)> = Vec::new();
    let mut active_heading_style: Option<String> = None;
    let mut strong_depth = 0usize;
    let mut italic_depth = 0usize;
    let mut strike_depth = 0usize;
    let mut active_heading_is_h1 = false;

    let reset = theme.reset();
    let quote_color = if !theme.md_quote.is_empty() {
        &theme.md_quote
    } else {
        theme.dim_open()
    };
    let border_color = if !theme.border_muted.is_empty() {
        &theme.border_muted
    } else {
        theme.dim_open()
    };
    let code_color = if !theme.md_code.is_empty() {
        &theme.md_code
    } else {
        &theme.text
    };
    let mut quote_cache = BlockquotePrefixCache::new(quote_color, reset);

    let flush_current_line =
        |current: &mut String,
         lines: &mut Vec<(String, bool)>,
         quote_depth: usize,
         quote_cache: &mut BlockquotePrefixCache<'_>,
         pending_marker: &mut bool,
         pending_prefix: &mut Option<(String, usize)>| {
            *pending_marker = false;
            if !current.is_empty() {
                let line_content = std::mem::take(current);
                if visible_width(&line_content) == 0 {
                    return;
                }
                push_blockquote_line_with_list(
                    lines,
                    line_content,
                    quote_depth,
                    quote_cache,
                    width,
                    false,
                    pending_prefix,
                );
            }
        };

    for event in parser {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if !pending_list_marker {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                pending_list_marker = false;
                let prefix = match level {
                    HeadingLevel::H1 => "# ",
                    HeadingLevel::H2 => "## ",
                    HeadingLevel::H3 => "### ",
                    HeadingLevel::H4 => "#### ",
                    HeadingLevel::H5 => "##### ",
                    HeadingLevel::H6 => "###### ",
                };
                active_heading_is_h1 = matches!(level, HeadingLevel::H1);
                let heading_style = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => {
                        if !theme.md_heading.is_empty() {
                            theme.md_heading.clone()
                        } else {
                            theme.heading_primary_fallback().to_string()
                        }
                    }
                    _ => format!("{}{}", theme.bold_open(), theme.text),
                };
                current_line.push_str(&heading_style);
                current_line.push_str(prefix);
                active_heading_style = Some(heading_style);
            }
            Event::End(TagEnd::Heading(_)) => {
                active_heading_style = None;
                current_line.push_str(reset);
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                if active_heading_is_h1 {
                    let eff_depth = effective_quote_depth(blockquote_depth, width);
                    let hline_w = width.saturating_sub(eff_depth * 2).clamp(1, 40);
                    let mut hline = String::with_capacity(border_color.len() + hline_w * 3 + 4);
                    hline.push_str(border_color);
                    hline.extend(std::iter::repeat_n('─', hline_w));
                    hline.push_str(reset);
                    push_blockquote_line_with_list(
                        &mut output_lines,
                        hline,
                        blockquote_depth,
                        &mut quote_cache,
                        width,
                        true,
                        &mut pending_list_prefix,
                    );
                    active_heading_is_h1 = false;
                }
                output_lines.push((String::new(), true));
            }
            Event::Start(Tag::Paragraph) => {
                if !pending_list_marker {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                pending_list_marker = false;
            }
            Event::End(TagEnd::Paragraph) => {
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                output_lines.push((String::new(), true));
            }
            Event::Start(Tag::BlockQuote(_)) => {
                if pending_list_marker {
                    pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                    pending_list_marker = false;
                } else {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                blockquote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                blockquote_depth = blockquote_depth.saturating_sub(1);
                output_lines.push((String::new(), true));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                if pending_list_marker {
                    pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                    pending_list_marker = false;
                } else {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                in_code_block = true;
                code_block_lang = match kind {
                    CodeBlockKind::Fenced(lang) => sanitize_markdown_text(&lang, false).into_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                code_block_buf.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                let clean_code = sanitize_markdown_text(&code_block_buf, true);

                let eff_depth = effective_quote_depth(blockquote_depth, width);
                let list_indent = pending_list_prefix
                    .as_ref()
                    .map_or(0, |(s, _)| visible_width(s));
                let effective_w = width.saturating_sub(eff_depth * 2 + list_indent).max(1);
                let mut block_lines = Vec::new();
                let mut raw_iter = clean_code.lines();
                let mut first_or_empty = raw_iter.next().or(Some(""));

                if effective_w < 5 {
                    while let Some(line) = first_or_empty {
                        for wrapped in wrap_text_with_ansi(line, effective_w) {
                            block_lines.push(format!("{code_color}{wrapped}{reset}"));
                        }
                        first_or_empty = raw_iter.next();
                    }
                } else {
                    let middle_w = effective_w - 2;
                    let inner_w = effective_w - 4;
                    let (lang_tag, lang_w) = if code_block_lang.trim().is_empty() {
                        (String::new(), 0)
                    } else {
                        crate::ansi::truncate_to_width_with_width(
                            &format!(" {} ", code_block_lang.trim()),
                            middle_w.saturating_sub(1),
                            "…",
                            false,
                        )
                    };
                    let right_dashes = middle_w.saturating_sub(1 + lang_w);
                    let mut top = String::with_capacity(border_color.len() + lang_tag.len() + right_dashes * 3 + 12);
                    top.push_str(border_color);
                    top.push_str("┌─");
                    top.push_str(&lang_tag);
                    top.extend(std::iter::repeat_n('─', right_dashes));
                    top.push('┐');
                    top.push_str(reset);
                    block_lines.push(top);

                    while let Some(line) = first_or_empty {
                        let line_w = visible_width(line);
                        if line_w <= inner_w && !line.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r') {
                            let pad = inner_w - line_w;
                            let mut row = String::with_capacity(
                                border_color.len() * 2 + code_color.len() + line.len() + pad + 24,
                            );
                            row.push_str(border_color);
                            row.push('│');
                            row.push_str(reset);
                            row.push(' ');
                            row.push_str(code_color);
                            row.push_str(line);
                            row.extend(std::iter::repeat_n(' ', pad));
                            row.push_str(reset);
                            row.push(' ');
                            row.push_str(border_color);
                            row.push('│');
                            row.push_str(reset);
                            block_lines.push(row);
                        } else {
                            let wrapped = wrap_text_with_ansi(line, inner_w);
                            for wline in wrapped {
                                let fitted =
                                    crate::ansi::truncate_to_width(&wline, inner_w, "", true);
                                block_lines.push(format!(
                                    "{border_color}│{reset} {code_color}{fitted}{reset} {border_color}│{reset}"
                                ));
                            }
                        }
                        first_or_empty = raw_iter.next();
                    }

                    let mut bottom = String::with_capacity(border_color.len() + middle_w * 3 + 12);
                    bottom.push_str(border_color);
                    bottom.push('└');
                    bottom.extend(std::iter::repeat_n('─', middle_w));
                    bottom.push('┘');
                    bottom.push_str(reset);
                    block_lines.push(bottom);
                }

                drop(clean_code);
                code_block_buf.clear();

                push_blockquote_lines_with_list(
                    &mut output_lines,
                    block_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    width,
                    &mut pending_list_prefix,
                );
                output_lines.push((String::new(), true));
            }
            Event::Start(Tag::Table(alignments)) => {
                if pending_list_marker {
                    pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                    pending_list_marker = false;
                } else {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                in_table = true;
                in_table_head = false;
                table_has_header = false;
                table_alignments = alignments;
                table_rows.clear();
                table_current_row.clear();
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                in_table_head = false;
                let eff_depth = effective_quote_depth(blockquote_depth, width);
                let list_indent = pending_list_prefix
                    .as_ref()
                    .map_or(0, |(s, _)| visible_width(s));
                let effective_w = width.saturating_sub(eff_depth * 2 + list_indent).max(1);
                let table_lines = format_markdown_table_with_styles(
                    &table_rows,
                    &table_alignments,
                    table_has_header,
                    effective_w,
                    border_color,
                    reset,
                    theme.bold_open(),
                );
                push_blockquote_lines_with_list(
                    &mut output_lines,
                    table_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    width,
                    &mut pending_list_prefix,
                );
                output_lines.push((String::new(), true));
                table_rows.clear();
                table_current_row.clear();
                table_alignments.clear();
            }
            Event::Start(Tag::TableHead) => {
                in_table_head = true;
                table_current_row.clear();
            }
            Event::End(TagEnd::TableHead) => {
                in_table_head = false;
                table_has_header = true;
                table_rows.push(std::mem::take(&mut table_current_row));
            }
            Event::Start(Tag::TableRow) => {
                table_current_row.clear();
            }
            Event::End(TagEnd::TableRow) => {
                table_rows.push(std::mem::take(&mut table_current_row));
            }
            Event::Start(Tag::TableCell) => {
                current_line.clear();
            }
            Event::End(TagEnd::TableCell) => {
                table_current_row.push(std::mem::take(&mut current_line).trim().to_string());
            }
            Event::Start(Tag::List(first_num)) => {
                if pending_list_marker {
                    pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                    pending_list_marker = false;
                } else {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                list_stack.push(first_num);
            }
            Event::End(TagEnd::List(_)) => {
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                list_stack.pop();
                if list_stack.is_empty() {
                    output_lines.push((String::new(), true));
                }
            }
            Event::Start(Tag::Item) => {
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                if let Some((outer_pfx, _)) = pending_list_prefix.take() {
                    current_line.push_str(&outer_pfx);
                } else {
                    let depth = list_stack.len().saturating_sub(1);
                    for _ in 0..depth {
                        current_line.push_str("  ");
                    }
                }
                if let Some(Some(ref mut n)) = list_stack.last_mut() {
                    let _ = write!(current_line, "{n}. ");
                    *n += 1;
                } else {
                    current_line.push_str("- ");
                }
                pending_list_marker = true;
            }
            Event::End(TagEnd::Item) => {
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                if let Some((pfx, list_qd)) = pending_list_prefix.take() {
                    push_blockquote_line_with_list(
                        &mut output_lines,
                        pfx,
                        list_qd,
                        &mut quote_cache,
                        width,
                        false,
                        &mut pending_list_prefix,
                    );
                }
            }
            Event::TaskListMarker(checked) => {
                let (color, marker) = if checked {
                    (&theme.success, "[x]")
                } else {
                    (&theme.dim, "[ ]")
                };
                let _ = write!(current_line, "{color}{marker}{reset} ");
            }
            Event::Start(Tag::Emphasis) => {
                if italic_depth == 0 {
                    current_line.push_str(theme.italic_open());
                }
                italic_depth += 1;
            }
            Event::End(TagEnd::Emphasis) => {
                italic_depth = italic_depth.saturating_sub(1);
                if italic_depth == 0 {
                    current_line.push_str(theme.italic_close());
                }
            }
            Event::Start(Tag::Strong) => {
                if strong_depth == 0 {
                    current_line.push_str(theme.bold_open());
                }
                strong_depth += 1;
            }
            Event::End(TagEnd::Strong) => {
                strong_depth = strong_depth.saturating_sub(1);
                if strong_depth == 0 {
                    current_line.push_str(theme.bold_close());
                    if let Some(ref h_style) = active_heading_style {
                        current_line.push_str(h_style);
                    }
                    if in_table_head {
                        current_line.push_str(theme.bold_open());
                    }
                    if let Some((_, ref link_style)) = link_style_stack.last() {
                        current_line.push_str(link_style);
                    }
                }
            }
            Event::Start(Tag::Strikethrough) => {
                if strike_depth == 0 {
                    current_line.push_str(theme.strike_open());
                }
                strike_depth += 1;
            }
            Event::End(TagEnd::Strikethrough) => {
                strike_depth = strike_depth.saturating_sub(1);
                if strike_depth == 0 {
                    current_line.push_str(theme.strike_close());
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                let link_style = if !theme.md_link.is_empty() {
                    &theme.md_link
                } else {
                    theme.link_fallback()
                };
                let safe_url = if theme.color_profile == crate::ColorProfile::None {
                    None
                } else {
                    sanitize_osc8_url(&dest_url)
                };
                if let Some(ref url) = safe_url {
                    let _ = write!(current_line, "\x1b]8;;{url}\x07{link_style}");
                } else {
                    current_line.push_str(link_style);
                }
                link_style_stack.push((safe_url, link_style.to_string()));
            }
            Event::End(TagEnd::Link) => {
                let popped = link_style_stack.pop();
                if popped.as_ref().and_then(|(u, _)| u.as_ref()).is_some() {
                    current_line.push_str("\x1b]8;;\x07");
                }
                current_line.push_str(reset);
                reapply_active_styles(
                    &mut current_line,
                    theme,
                    active_heading_style.as_deref(),
                    in_table_head,
                    strong_depth,
                    italic_depth,
                    strike_depth,
                    &link_style_stack,
                    true,
                );
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                let link_style = if !theme.md_link.is_empty() {
                    &theme.md_link
                } else {
                    theme.link_fallback()
                };
                let safe_url = if theme.color_profile == crate::ColorProfile::None {
                    None
                } else {
                    sanitize_osc8_url(&dest_url)
                };
                current_line.push_str("![");
                if let Some(ref url) = safe_url {
                    let _ = write!(current_line, "\x1b]8;;{url}\x07{link_style}");
                } else {
                    current_line.push_str(link_style);
                }
                image_start_lens.push((current_line.len(), safe_url.clone()));
                link_style_stack.push((safe_url, link_style.to_string()));
            }
            Event::End(TagEnd::Image) => {
                if let Some((start_len, fallback_url)) = image_start_lens.pop() {
                    if current_line.len() == start_len {
                        current_line.push_str(fallback_url.as_deref().unwrap_or("image"));
                    }
                }
                let popped = link_style_stack.pop();
                if popped.as_ref().and_then(|(u, _)| u.as_ref()).is_some() {
                    current_line.push_str("\x1b]8;;\x07");
                }
                current_line.push_str(reset);
                reapply_active_styles(
                    &mut current_line,
                    theme,
                    active_heading_style.as_deref(),
                    in_table_head,
                    strong_depth,
                    italic_depth,
                    strike_depth,
                    &link_style_stack,
                    true,
                );
                current_line.push(']');
            }
            Event::Code(text) => {
                if in_code_block {
                    code_block_buf.push_str(&text);
                } else {
                    let clean = sanitize_markdown_text(&text, false);
                    let _ = write!(
                        current_line,
                        "{}{}{clean}{reset}",
                        theme.surface_elevated, code_color
                    );
                    reapply_active_styles(
                        &mut current_line,
                        theme,
                        active_heading_style.as_deref(),
                        in_table_head,
                        strong_depth,
                        italic_depth,
                        strike_depth,
                        &link_style_stack,
                        false,
                    );
                }
            }
            Event::Text(text) => {
                if in_code_block {
                    code_block_buf.push_str(&text);
                } else {
                    current_line.push_str(&sanitize_markdown_text(&text, false));
                }
            }
            Event::Html(html) => {
                if in_code_block {
                    code_block_buf.push_str(&html);
                } else {
                    if pending_list_marker {
                        pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                        pending_list_marker = false;
                    } else {
                        flush_current_line(
                            &mut current_line,
                            &mut output_lines,
                            blockquote_depth,
                            &mut quote_cache,
                            &mut pending_list_marker,
                            &mut pending_list_prefix,
                        );
                    }
                    let clean = sanitize_markdown_text(&html, true);
                    let trimmed = clean.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        for line in trimmed.split('\n') {
                            let line = line.trim_end_matches('\r');
                            push_blockquote_line_with_list(
                                &mut output_lines,
                                line.to_string(),
                                blockquote_depth,
                                &mut quote_cache,
                                width,
                                false,
                                &mut pending_list_prefix,
                            );
                        }
                    }
                }
            }
            Event::InlineHtml(html) => {
                if in_code_block {
                    code_block_buf.push_str(&html);
                } else if in_table
                    && matches!(
                        html.trim().to_ascii_lowercase().as_str(),
                        "<br>" | "<br/>" | "<br />"
                    )
                {
                    if !current_line.is_empty() && !current_line.ends_with(' ') {
                        current_line.push(' ');
                    }
                } else {
                    current_line.push_str(&sanitize_markdown_text(&html, false));
                }
            }
            Event::Rule => {
                if pending_list_marker {
                    pending_list_prefix = Some((std::mem::take(&mut current_line), blockquote_depth));
                    pending_list_marker = false;
                } else {
                    flush_current_line(
                        &mut current_line,
                        &mut output_lines,
                        blockquote_depth,
                        &mut quote_cache,
                        &mut pending_list_marker,
                        &mut pending_list_prefix,
                    );
                }
                let eff_depth = effective_quote_depth(blockquote_depth, width);
                let list_indent = pending_list_prefix
                    .as_ref()
                    .map_or(0, |(s, _)| visible_width(s));
                let rule_w = width
                    .saturating_sub(eff_depth * 2 + list_indent)
                    .clamp(1, 40);
                let mut rule = String::with_capacity(border_color.len() + rule_w * 3 + 4);
                rule.push_str(border_color);
                rule.extend(std::iter::repeat_n('─', rule_w));
                rule.push_str(reset);
                push_blockquote_line_with_list(
                    &mut output_lines,
                    rule,
                    blockquote_depth,
                    &mut quote_cache,
                    width,
                    true,
                    &mut pending_list_prefix,
                );
                output_lines.push((String::new(), true));
            }
            Event::SoftBreak if !in_code_block => {
                current_line.push(' ');
            }
            Event::HardBreak if !in_code_block && in_table => {
                current_line.push(' ');
            }
            Event::HardBreak if !in_code_block && !in_table => {
                let has_osc8 = link_style_stack.iter().any(|(u, _)| u.is_some());
                let has_styles = active_heading_style.is_some()
                    || strong_depth > 0
                    || italic_depth > 0
                    || strike_depth > 0
                    || !link_style_stack.is_empty();
                if has_osc8 {
                    current_line.push_str("\x1b]8;;\x07");
                }
                if has_styles {
                    current_line.push_str(reset);
                }
                flush_current_line(
                    &mut current_line,
                    &mut output_lines,
                    blockquote_depth,
                    &mut quote_cache,
                    &mut pending_list_marker,
                    &mut pending_list_prefix,
                );
                reapply_active_styles(
                    &mut current_line,
                    theme,
                    active_heading_style.as_deref(),
                    in_table_head,
                    strong_depth,
                    italic_depth,
                    strike_depth,
                    &link_style_stack,
                    true,
                );
            }
            _ => {}
        }
    }

    flush_current_line(
        &mut current_line,
        &mut output_lines,
        blockquote_depth,
        &mut quote_cache,
        &mut pending_list_marker,
        &mut pending_list_prefix,
    );

    // Strip trailing empty lines
    while output_lines.last().map(|(l, _)| l.is_empty()).unwrap_or(false) {
        output_lines.pop();
    }

    // Clean wrap to target terminal width
    let mut final_lines = Vec::with_capacity(output_lines.len());
    for (line, pre_fitted) in output_lines {
        if line.is_empty() {
            final_lines.push(String::new());
        } else if pre_fitted
            || (!line.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r')
                && visible_width(&line) <= width)
        {
            final_lines.push(line);
        } else {
            for wrapped in wrap_text_with_ansi(&line, width) {
                final_lines.push(wrapped);
            }
        }
    }

    final_lines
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
        assert!(list_plain.iter().any(|l| l.starts_with("- ┌")), "{list_plain:?}");
        assert!(list_plain.iter().any(|l| l == "- - sub"), "{list_plain:?}");
        assert!(list_blocks.iter().all(|l| visible_width(l) <= 30), "{list_blocks:?}");

        // 10. Blockquote enclosing a list item starting with a codeblock places outer quote bar before list marker
        let quoted_list_code = render_markdown("> - ```\n>   code\n>   ```", &Theme::dark(), 30);
        let qlc_plain: Vec<String> = quoted_list_code.iter().map(|l| strip_ansi(l)).collect();
        assert!(qlc_plain.iter().any(|l| l.starts_with("│ - ┌")), "{qlc_plain:?}");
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
}

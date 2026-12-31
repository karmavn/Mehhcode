use super::*;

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
pub(crate) struct IncrementalHasher128 {
    h1: u64,
    h2: u64,
    rem: [u8; 8],
    rem_len: u8,
    total_len: u64,
}

impl IncrementalHasher128 {
    pub(crate) fn new() -> Self {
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
    pub(crate) fn absorb(&mut self, mut data: &[u8]) {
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

    pub(crate) fn finish(&self) -> [u8; 16] {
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

pub(crate) fn hash_str_128(s: &str) -> [u8; 16] {
    let mut h = FastHasher128::new();
    h.write_str(s);
    h.finish()
}

pub(crate) fn hash_assistant_item_from_parts(thinking_hash: &[u8; 16], text_hash: &[u8; 16]) -> [u8; 16] {
    let mut h = FastHasher128::new();
    h.write_u8(1);
    h.absorb(thinking_hash);
    h.absorb(text_hash);
    h.finish()
}

pub(crate) fn hash_transcript_item(item: &TranscriptItem) -> [u8; 16] {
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

pub(crate) fn hash_theme_name(name: &str) -> u64 {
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

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    find_ascii_case_insensitive(haystack, needle).is_some()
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
pub(crate) enum SplitScanResult {
    Clean(Option<(usize, bool)>),
    SawRefLinkDef,
}

/// Scans `src[start_byte..]` for top-level block split boundaries and reference link
/// definitions, returning **absolute** byte offsets into `src` (`split_byte > start_byte`).
///
/// The `src.len() < 256` threshold bailout applies ONLY when `start_byte == 0`; for
/// `start_byte > 0`, the tail is always scanned for `SawRefLinkDef` and new splits.
pub(crate) fn find_safe_markdown_split_from(src: &str, start_byte: usize) -> SplitScanResult {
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

        if !in_html_comment && leading < 4 {
            // Check raw HTML blocks (`<pre>`, `<script>`, `<style>`, `<textarea>`)
            // before HTML comment tracking so lines like `<script><!--` enter
            // raw-HTML mode instead of skipping the open tag.
            if let Some(close_tag) = match_raw_html_block_open(trimmed) {
                if let Some(close_pos) = find_ascii_case_insensitive(line, close_tag) {
                    let after_close = &line[close_pos + close_tag.len()..];
                    let _ = update_html_comment_state(after_close, &mut in_html_comment);
                    prev_non_blank_safe = !in_html_comment;
                    prev_was_html = !in_html_comment;
                } else {
                    html_raw_close = Some(close_tag);
                    prev_non_blank_safe = false;
                    prev_was_html = false;
                }
                continue;
            }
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

        if leading < 4 && is_commonmark_html_block_start(trimmed) {
            in_html_blank_term = true;
            prev_non_blank_safe = true;
            prev_was_html = true;
            continue;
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
pub(crate) fn find_safe_markdown_split_with_html(src: &str) -> Option<(usize, bool)> {
    match find_safe_markdown_split_from(src, 0) {
        SplitScanResult::Clean(split) => split,
        SplitScanResult::SawRefLinkDef => None,
    }
}

/// Finds the byte index (at the start of a trailing blank-line separator) of the last
/// top-level block boundary safe to cache independently of subsequent streamed text.
#[cfg(test)]
pub(crate) fn find_safe_markdown_split(src: &str) -> Option<usize> {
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

pub(crate) fn render_markdown_incremental_parts(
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
pub(crate) fn render_markdown_incremental(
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
pub(crate) fn render_markdown_incremental_streaming(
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

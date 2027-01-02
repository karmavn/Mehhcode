use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation;

const MAX_UNDO_SNAPSHOTS: usize = 100;
const MAX_HISTORY_ENTRIES: usize = 500;
const HISTORY_SEARCH_MAX_BYTES: usize = 1024;
const TYPING_COALESCE_WINDOW: Duration = Duration::from_millis(500);

type VisualWrapChunk = (usize, usize, usize);

use crate::ansi::{sanitize_terminal_text_cow, visible_width, wrap_text_with_ansi};
use crate::components::basic::{SelectItem, SelectList};
use crate::keys::{Keybindings, TuiAction};
use crate::theme::Theme;
use crate::tui::{Component, CURSOR_MARKER};

mod navigation;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOutput {
    None,
    Submit(String),
    Changed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorKeyAction {
    Unhandled,
    Handled,
    Changed,
    Submit(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorKeyResult {
    Unhandled,
    HandledNoChange,
    Changed,
    Submit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorLastAction {
    Kill,
    Yank,
    Other,
}

/// Ring buffer for Emacs-style kill/yank operations (max 60 entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillRing {
    ring: VecDeque<String>,
    yank_cursor: usize,
    max_entries: usize,
}

impl Default for KillRing {
    fn default() -> Self {
        Self::new(60)
    }
}

impl KillRing {
    pub fn new(max_entries: usize) -> Self {
        Self {
            ring: VecDeque::new(),
            yank_cursor: 0,
            max_entries: max_entries.max(1),
        }
    }

    pub fn push(&mut self, text: &str, prepend: bool, accumulate: bool) {
        if text.is_empty() {
            return;
        }

        if accumulate {
            if let Some(last) = self.ring.back_mut() {
                if prepend {
                    last.insert_str(0, text);
                } else {
                    last.push_str(text);
                }
                self.yank_cursor = self.ring.len() - 1;
                return;
            }
        }
        self.ring.push_back(text.to_string());
        if self.ring.len() > self.max_entries {
            self.ring.pop_front();
        }
        self.yank_cursor = self.ring.len() - 1;
    }

    pub fn peek(&self) -> Option<&str> {
        self.ring.get(self.yank_cursor).map(|s| s.as_str())
    }

    pub fn rotate(&mut self) {
        if self.ring.len() > 1 {
            if self.yank_cursor == 0 {
                self.yank_cursor = self.ring.len() - 1;
            } else {
                self.yank_cursor -= 1;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

pub fn is_punctuation_char(c: char) -> bool {
    matches!(
        c,
        '(' | ')'
            | '{'
            | '}'
            | '['
            | ']'
            | '<'
            | '>'
            | '.'
            | ','
            | ';'
            | ':'
            | '\''
            | '"'
            | '!'
            | '?'
            | '+'
            | '-'
            | '='
            | '*'
            | '/'
            | '\\'
            | '|'
            | '&'
            | '%'
            | '^'
            | '$'
            | '#'
            | '@'
            | '~'
            | '`'
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteMarkerSpan {
    pub start_col: usize,
    pub end_col: usize,
}

fn parse_paste_marker_at(
    s: &str,
    start: usize,
    allow_cursor_marker: bool,
) -> Option<(usize, usize)> {
    const PREFIX: &str = "[paste #";
    if !s.get(start..)?.starts_with(PREFIX) {
        return None;
    }
    let body_start = start + PREFIX.len();
    let bytes = s.as_bytes();
    let mut j = body_start;
    let mut end_byte = None;
    while j < bytes.len() {
        match bytes[j] {
            b']' => {
                end_byte = Some(j + 1);
                break;
            }
            b'\n' | b'\r' | b'[' => return None,
            _ => j += 1,
        }
    }
    let abs_end = end_byte?;
    let raw_body = &s[body_start..abs_end - 1];
    let body: Cow<'_, str> = if allow_cursor_marker && raw_body.contains(CURSOR_MARKER) {
        Cow::Owned(raw_body.replace(CURSOR_MARKER, ""))
    } else {
        Cow::Borrowed(raw_body)
    };
    let id_len = body.bytes().take_while(|b| b.is_ascii_digit()).count();
    if id_len == 0 {
        return None;
    }
    let id = body[..id_len].parse::<usize>().ok()?;
    let rest = &body[id_len..];
    let after_sep = rest
        .strip_prefix(" +")
        .or_else(|| rest.strip_prefix(": "))?;
    let count_len = after_sep.bytes().take_while(|b| b.is_ascii_digit()).count();
    if count_len == 0 {
        return None;
    }
    let unit = &after_sep[count_len..];
    if unit == " line" || unit == " lines" {
        Some((abs_end, id))
    } else {
        None
    }
}

pub fn find_paste_markers(line: &str) -> Vec<PasteMarkerSpan> {
    let mut markers = Vec::new();
    let mut offset = 0usize;
    let mut char_offset = 0usize;
    while let Some(rel) = line[offset..].find("[paste #") {
        let abs_start = offset + rel;
        char_offset += line[offset..abs_start].chars().count();
        if let Some((abs_end, _)) = parse_paste_marker_at(line, abs_start, false) {
            let marker_len = line[abs_start..abs_end].chars().count();
            markers.push(PasteMarkerSpan {
                start_col: char_offset,
                end_col: char_offset + marker_len,
            });
            char_offset += marker_len;
            offset = abs_end;
        } else {
            char_offset += "[paste #".chars().count();
            offset = abs_start + "[paste #".len();
        }
    }
    markers
}

fn char_to_byte_idx(text: &str, char_pos: usize) -> (usize, usize) {
    let mut count = 0usize;
    for (byte_idx, _) in text.char_indices() {
        if count == char_pos {
            return (byte_idx, count);
        }
        count += 1;
    }
    (text.len(), count)
}

pub fn find_word_backward(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let (cursor_byte, actual_col) = char_to_byte_idx(text, cursor);
    let markers = find_paste_markers(text);

    for m in &markers {
        if actual_col > m.start_col && actual_col <= m.end_col {
            return m.start_col;
        }
    }

    let mut pos = actual_col;
    let mut rev_iter = text[..cursor_byte].chars().rev().peekable();

    // Step 1: Skip trailing whitespace
    while pos > 0 {
        if markers.iter().any(|m| m.end_col == pos) {
            break;
        }
        if rev_iter.peek().is_some_and(|c| c.is_whitespace()) {
            rev_iter.next();
            pos -= 1;
        } else {
            break;
        }
    }

    if pos == 0 {
        return 0;
    }

    // Check if we hit an atomic marker boundary
    for m in &markers {
        if pos > m.start_col && pos <= m.end_col {
            return m.start_col;
        }
    }

    // Step 2: Skip punctuation run or word-like run
    if rev_iter.peek().is_some_and(|&c| is_punctuation_char(c)) {
        while pos > 0 {
            if markers.iter().any(|m| m.end_col == pos) {
                break;
            }
            if rev_iter.peek().is_some_and(|&c| is_punctuation_char(c)) {
                rev_iter.next();
                pos -= 1;
            } else {
                break;
            }
        }
    } else {
        while pos > 0 {
            if markers.iter().any(|m| m.end_col == pos) {
                break;
            }
            if rev_iter
                .peek()
                .is_some_and(|&c| !c.is_whitespace() && !is_punctuation_char(c))
            {
                rev_iter.next();
                pos -= 1;
            } else {
                break;
            }
        }
    }

    pos
}

pub fn find_word_forward(text: &str, cursor: usize) -> usize {
    let (cursor_byte, actual_col) = char_to_byte_idx(text, cursor);
    if cursor_byte >= text.len() {
        return actual_col;
    }
    let total_len = actual_col + text[cursor_byte..].chars().count();
    let markers = find_paste_markers(text);

    for m in &markers {
        if cursor >= m.start_col && cursor < m.end_col {
            return m.end_col;
        }
    }

    let mut pos = cursor;
    let mut fwd_iter = text[cursor_byte..].chars().peekable();

    // Step 1: Skip leading whitespace
    while pos < total_len {
        if markers.iter().any(|m| m.start_col == pos) {
            break;
        }
        if fwd_iter.peek().is_some_and(|c| c.is_whitespace()) {
            fwd_iter.next();
            pos += 1;
        } else {
            break;
        }
    }

    if pos >= total_len {
        return total_len;
    }

    // Check if we hit an atomic marker boundary
    for m in &markers {
        if pos >= m.start_col && pos < m.end_col {
            return m.end_col;
        }
    }

    // Step 2: Skip punctuation run or word-like run
    if fwd_iter.peek().is_some_and(|&c| is_punctuation_char(c)) {
        while pos < total_len {
            if markers.iter().any(|m| m.start_col == pos) {
                break;
            }
            if fwd_iter.peek().is_some_and(|&c| is_punctuation_char(c)) {
                fwd_iter.next();
                pos += 1;
            } else {
                break;
            }
        }
    } else {
        while pos < total_len {
            if markers.iter().any(|m| m.start_col == pos) {
                break;
            }
            if fwd_iter
                .peek()
                .is_some_and(|&c| !c.is_whitespace() && !is_punctuation_char(c))
            {
                fwd_iter.next();
                pos += 1;
            } else {
                break;
            }
        }
    }

    pos
}

fn slice_visible_rows_around_cursor(rows: Vec<String>, max_lines: usize) -> Vec<String> {
    if max_lines != usize::MAX && rows.len() > max_lines {
        let marker_row = rows
            .iter()
            .position(|line| line.contains(CURSOR_MARKER))
            .unwrap_or(0);
        let start = marker_row.saturating_sub(max_lines / 2);
        let end = (start + max_lines).min(rows.len());
        let start = end.saturating_sub(max_lines);
        return rows.into_iter().skip(start).take(end - start).collect();
    }
    rows
}

fn split_char_at(s: &str, char_idx: usize) -> (&str, &str) {
    match s.char_indices().nth(char_idx) {
        Some((byte_idx, _)) => (&s[..byte_idx], &s[byte_idx..]),
        None => (s, ""),
    }
}

fn normalize_line_endings(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    }
}

#[derive(Debug, Default)]
struct AtomicWidth(AtomicUsize);

impl Clone for AtomicWidth {
    fn clone(&self) -> Self {
        Self(AtomicUsize::new(self.0.load(Ordering::Relaxed)))
    }
}

#[derive(Debug, Clone)]
struct HistorySearchState {
    query: String,
    match_offset: usize,
    saved_draft: (Vec<String>, usize, usize),
}

/// Multiline interactive text editor supporting undo, kill ring, history,
/// paste collapsing, and autocomplete.
#[derive(Debug, Clone)]
pub struct Editor {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    history_draft: Option<(Vec<String>, usize, usize)>,
    pub undo_stack: VecDeque<(Vec<String>, usize, usize)>,
    last_typing_undo: Option<(Instant, usize, usize)>,
    pub kill_ring: KillRing,
    pub last_action: Option<EditorLastAction>,
    pub autocomplete: Option<SelectList>,
    pub autocomplete_replace_start: Option<usize>,
    autocomplete_row: Option<usize>,
    /// Non-interactive status notice shown when autocomplete has no selectable list yet (e.g. indexing).
    pub autocomplete_status: Option<String>,
    last_render_width: AtomicWidth,
    preferred_display_col: Option<usize>,
    history_search: Option<HistorySearchState>,
    pub prompt_prefix: String,
    pub placeholder: String,
    pub theme: Theme,
    pub max_lines: usize,
    pastes: HashMap<usize, String>,
    paste_counter: usize,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_row: 0,
            cursor_col: 0,
            history: Vec::new(),
            history_idx: None,
            history_draft: None,
            undo_stack: VecDeque::new(),
            last_typing_undo: None,
            kill_ring: KillRing::default(),
            last_action: None,
            autocomplete: None,
            autocomplete_replace_start: None,
            autocomplete_row: None,
            autocomplete_status: None,
            last_render_width: AtomicWidth::default(),
            preferred_display_col: None,
            history_search: None,
            prompt_prefix: "> ".to_string(),
            placeholder: String::new(),
            theme: Theme::default(),
            max_lines: usize::MAX,
            pastes: HashMap::new(),
            paste_counter: 0,
        }
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prompt_prefix = prefix.into();
        self
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Render only autocomplete rows; the host places them above the prompt dock.
    pub fn render_autocomplete(&self, width: usize) -> Vec<String> {
        self.render_autocomplete_with_theme(width, &self.theme).0
    }

    /// Render autocomplete rows with an explicit `theme` without cloning the `Editor` or `SelectList`,
    /// returning `(lines, vis_start, vis_end, total_filtered)`.
    pub fn render_autocomplete_with_theme(
        &self,
        width: usize,
        theme: &Theme,
    ) -> (Vec<String>, usize, usize, usize) {
        let Some(ac) = self.autocomplete.as_ref() else {
            return (Vec::new(), 0, 0, 0);
        };
        let filtered = ac.filtered_indices();
        let total = filtered.len();
        let (lines, vis_start, vis_end) = ac.render_with_filtered(width, theme, ac.max_visible, &filtered);
        (lines, vis_start, vis_end, total)
    }

    /// Colorize collapsed paste tokens so they read as one atomic chip.
    fn colorize_paste_markers_with_theme(&self, line: &str, theme: &Theme) -> String {
        if !line.contains("[paste #") {
            return line.to_string();
        }
        let mut out = String::with_capacity(line.len() + 16);
        let mut offset = 0usize;
        while let Some(rel) = line[offset..].find("[paste #") {
            let abs_start = offset + rel;
            out.push_str(&line[offset..abs_start]);
            if let Some((abs_end, _)) = parse_paste_marker_at(line, abs_start, true) {
                let candidate = &line[abs_start..abs_end];
                out.push_str(&theme.fg(&theme.accent, candidate));
                offset = abs_end;
            } else {
                let adv = abs_start + "[paste #".len();
                out.push_str(&line[abs_start..adv]);
                offset = adv;
            }
        }
        out.push_str(&line[offset..]);
        out
    }

    /// Renders editor lines with an explicit `theme` and `max_lines` without cloning `Editor` (history, undo stack, or paste payloads).
    pub fn render_with_options(&self, width: usize, theme: &Theme, max_lines: usize) -> Vec<String> {
        if width == 0 {
            return Vec::new();
        }
        self.last_render_width.0.store(width, Ordering::Relaxed);
        let max_lines = max_lines.max(1);
        let clean_prefix = sanitize_terminal_text_cow(&self.prompt_prefix, false);
        let cont_prefix = " ".repeat(visible_width(&clean_prefix));
        if let Some(ref hs) = self.history_search {
            let matched = self.matching_history_entry(&hs.query, hs.match_offset);
            let clean_q = sanitize_terminal_text_cow(&hs.query, false);
            let search_line = match matched {
                Some(entry) => {
                    let first_line = entry.lines().next().unwrap_or("");
                    let clean_entry = sanitize_terminal_text_cow(first_line, false);
                    format!(
                        "{}`{clean_q}{CURSOR_MARKER}': {clean_entry}",
                        theme.fg(&theme.accent, "(reverse-i-search)")
                    )
                }
                None => format!(
                    "{}`{clean_q}{CURSOR_MARKER}': {}",
                    theme.fg(&theme.accent, "(reverse-i-search)"),
                    theme.fg(&theme.dim, "no match")
                ),
            };
            let rows = wrap_text_with_ansi(&search_line, width);
            return slice_visible_rows_around_cursor(rows, max_lines);
        }
        let mut result = Vec::new();

        if self.is_empty() && !self.placeholder.is_empty() {
            let clean_placeholder = sanitize_terminal_text_cow(&self.placeholder, false);
            let line = format!(
                "{}{CURSOR_MARKER}{}",
                clean_prefix,
                theme.fg(&theme.dim, &clean_placeholder)
            );
            for w in wrap_text_with_ansi(&line, width) {
                result.push(w);
            }
        } else {
            let clamped_cursor_row = self.cursor_row.min(self.lines.len().saturating_sub(1));
            let (row_start, row_end) = if max_lines != usize::MAX && self.lines.len() > max_lines {
                (
                    clamped_cursor_row.saturating_sub(max_lines),
                    clamped_cursor_row
                        .saturating_add(max_lines)
                        .saturating_add(1)
                        .min(self.lines.len()),
                )
            } else {
                (0, self.lines.len())
            };

            for (row, line_str) in self.lines[row_start..row_end]
                .iter()
                .enumerate()
                .map(|(off, s)| (row_start + off, s))
            {
                let pref = if row == 0 {
                    clean_prefix.as_ref()
                } else {
                    cont_prefix.as_str()
                };
                let formatted = if row == clamped_cursor_row {
                    let (b, a) = split_char_at(line_str, self.cursor_col);
                    let b = sanitize_terminal_text_cow(b, false);
                    let a = sanitize_terminal_text_cow(a, false);
                    format!("{pref}{b}{CURSOR_MARKER}{a}")
                } else {
                    let clean_line = sanitize_terminal_text_cow(line_str, false);
                    format!("{pref}{clean_line}")
                };
                let formatted = self.colorize_paste_markers_with_theme(&formatted, theme);

                for w in wrap_text_with_ansi(&formatted, width) {
                    result.push(w);
                }
            }
        }

        slice_visible_rows_around_cursor(result, max_lines)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() <= 1 && self.lines.first().map(|l| l.is_empty()).unwrap_or(true)
    }

    pub fn set_text(&mut self, text: &str) {
        self.push_undo();
        self.last_action = None;
        self.history_idx = None;
        self.history_draft = None;
        self.clear_autocomplete();
        let normalized = normalize_line_endings(text);
        self.lines = normalized.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.lines[self.cursor_row].chars().count();
        self.preferred_display_col = None;
        self.history_search = None;
    }

    /// Return buffer content with collapsed paste tokens expanded to their full payloads.
    pub fn text(&self) -> String {
        let raw = self.lines.join("\n");
        self.expand_pastes(&raw)
    }

    fn expand_pastes(&self, input: &str) -> String {
        if !input.contains("[paste #") || self.pastes.is_empty() {
            return input.to_string();
        }

        let mut output = String::with_capacity(input.len());
        let mut offset = 0usize;

        while let Some(rel) = input[offset..].find("[paste #") {
            let abs_start = offset + rel;
            output.push_str(&input[offset..abs_start]);
            if let Some((abs_end, id)) = parse_paste_marker_at(input, abs_start, false) {
                if let Some(payload) = self.pastes.get(&id) {
                    output.push_str(payload);
                } else {
                    output.push_str(&input[abs_start..abs_end]);
                }
                offset = abs_end;
            } else {
                let adv = abs_start + "[paste #".len();
                output.push_str(&input[abs_start..adv]);
                offset = adv;
            }
        }
        output.push_str(&input[offset..]);
        output
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.pastes.clear();
        self.history_idx = None;
        self.history_draft = None;
        self.undo_stack.clear();
        self.clear_autocomplete();
        self.preferred_display_col = None;
        self.history_search = None;
        self.last_action = None;
        self.last_typing_undo = None;
    }

    /// Clears the editor buffer while pushing any non-empty draft onto the undo stack (`Ctrl+Z` recoverable).
    pub fn clear_preserving_undo(&mut self) {
        if !self.is_empty() {
            self.push_undo();
        }
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.history_idx = None;
        self.history_draft = None;
        self.clear_autocomplete();
        self.preferred_display_col = None;
        self.history_search = None;
        self.last_action = None;
        self.last_typing_undo = None;
    }

    /// Returns `true` when inline reverse history search (`Ctrl+R`) is active.
    pub fn in_history_search(&self) -> bool {
        self.history_search.is_some()
    }

    /// Replaces editor history (retaining at most the newest [`MAX_HISTORY_ENTRIES`]).
    pub fn set_history(&mut self, mut history: Vec<String>) {
        if history.len() > MAX_HISTORY_ENTRIES {
            history.drain(..history.len() - MAX_HISTORY_ENTRIES);
        }
        self.history = history;
        self.history_idx = None;
        self.history_draft = None;
    }

    fn matching_history_entry(&self, query: &str, match_offset: usize) -> Option<&str> {
        if self.history.is_empty() {
            return None;
        }
        let trimmed = query;
        if trimmed.is_empty() {
            let idx = self.history.len() - 1 - (match_offset % self.history.len());
            return Some(self.history[idx].as_str());
        }

        let q_bytes = trimmed.as_bytes();
        let q_unicode_lower = (!trimmed.is_ascii()).then(|| trimmed.to_lowercase());
        let matches_entry = |entry: &str| -> bool {
            match &q_unicode_lower {
                Some(ql) => entry.to_lowercase().contains(ql),
                None => entry
                    .as_bytes()
                    .windows(q_bytes.len())
                    .any(|w| w.eq_ignore_ascii_case(q_bytes)),
            }
        };

        let mut count = 0usize;
        for entry in self.history.iter().rev() {
            if matches_entry(entry) {
                if count == match_offset {
                    return Some(entry.as_str());
                }
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let target = match_offset % count;
        let mut seen = 0usize;
        for entry in self.history.iter().rev() {
            if matches_entry(entry) {
                if seen == target {
                    return Some(entry.as_str());
                }
                seen += 1;
            }
        }
        None
    }

    fn visual_wrap_params(&self) -> (usize, usize) {
        let render_w = self.last_render_width.0.load(Ordering::Relaxed);
        if render_w == 0 {
            return (0, 0);
        }
        let clean_prefix = sanitize_terminal_text_cow(&self.prompt_prefix, false);
        (visible_width(&clean_prefix), render_w)
    }

    /// Pop the most recent history entry if `pred` returns `true` for it.
    pub fn scrub_last_history_if<F: FnOnce(&str) -> bool>(&mut self, pred: F) {
        if let Some(last) = self.history.last() {
            if pred(last) {
                self.history.pop();
                if self.history_idx.is_some_and(|idx| idx >= self.history.len()) {
                    self.history_idx = None;
                    self.history_draft = None;
                }
            }
        }
    }

    fn prune_unused_pastes(&mut self) {
        if self.pastes.is_empty() {
            return;
        }
        let mut live = std::collections::HashSet::new();
        let collect = |lines: &[String], live: &mut std::collections::HashSet<usize>| {
            for line in lines {
                let mut offset = 0usize;
                while let Some(rel) = line[offset..].find("[paste #") {
                    let abs_start = offset + rel;
                    if let Some((abs_end, id)) = parse_paste_marker_at(line, abs_start, false) {
                        live.insert(id);
                        offset = abs_end;
                    } else {
                        offset = abs_start + "[paste #".len();
                    }
                }
            }
        };
        collect(&self.lines, &mut live);
        for (lines, _, _) in &self.undo_stack {
            collect(lines, &mut live);
        }
        for killed in &self.kill_ring.ring {
            collect(std::slice::from_ref(killed), &mut live);
        }
        if let Some((lines, _, _)) = &self.history_draft {
            collect(lines, &mut live);
        }
        if let Some(hs) = &self.history_search {
            collect(&hs.saved_draft.0, &mut live);
        }
        self.pastes.retain(|id, _| live.contains(id));
    }

    fn push_undo_snapshot(&mut self, snapshot: (Vec<String>, usize, usize)) {
        self.last_typing_undo = None;
        self.undo_stack.push_back(snapshot);
        if self.undo_stack.len() > MAX_UNDO_SNAPSHOTS {
            self.undo_stack.pop_front();
            self.prune_unused_pastes();
        }
    }

    fn push_undo_preserving_history(&mut self) {
        self.push_undo_snapshot((self.lines.clone(), self.cursor_row, self.cursor_col));
    }

    pub fn push_undo(&mut self) {
        self.push_undo_preserving_history();
        self.history_idx = None;
        self.history_draft = None;
    }

    pub fn undo(&mut self) -> bool {
        if let Some((lines, row, col)) = self.undo_stack.pop_back() {
            self.lines = lines;
            self.cursor_row = row.min(self.lines.len().saturating_sub(1));
            self.cursor_col = col.min(self.lines[self.cursor_row].chars().count());
            self.last_action = None;
            self.last_typing_undo = None;
            self.history_idx = None;
            self.history_draft = None;
            self.preferred_display_col = None;
            self.history_search = None;
            self.clear_autocomplete();
            true
        } else {
            false
        }
    }

    /// Inserts a single typed grapheme, coalescing consecutive word characters
    /// within [`TYPING_COALESCE_WINDOW`] so typing does not deep-clone the buffer on every key.
    fn insert_typed_char(&mut self, key: &str) {
        let Some(ch) = key.chars().next() else {
            return;
        };
        let is_word_char = !ch.is_whitespace() && !is_punctuation_char(ch);
        let can_coalesce = is_word_char
            && self.last_typing_undo.is_some_and(|(ts, row, col)| {
                row == self.cursor_row
                    && col == self.cursor_col
                    && ts.elapsed() <= TYPING_COALESCE_WINDOW
            });
        if !can_coalesce {
            self.push_undo();
        } else {
            self.history_idx = None;
            self.history_draft = None;
        }
        self.insert_text_internal(key);
        self.last_typing_undo = if is_word_char {
            Some((Instant::now(), self.cursor_row, self.cursor_col))
        } else {
            None
        };
    }

    /// Insert text at cursor, collapsing multi-line pastes > 10 lines into `[paste #N +L lines]`.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.push_undo();
        self.last_action = None;
        let normalized = normalize_line_endings(text);
        let pasted_line_count = normalized.split('\n').count();

        if pasted_line_count > 10 || normalized.len() > 1000 {
            self.paste_counter += 1;
            let paste_id = self.paste_counter;
            self.pastes.insert(paste_id, normalized.into_owned());
            let unit = if pasted_line_count == 1 { "line" } else { "lines" };
            let marker = format!("[paste #{paste_id} +{pasted_line_count} {unit}]");
            self.insert_text_internal(&marker);
        } else {
            self.insert_text_internal(&normalized);
        }
    }

    fn insert_text_internal(&mut self, text: &str) {
        let normalized = normalize_line_endings(text);
        let input_lines: Vec<&str> = normalized.split('\n').collect();

        if input_lines.len() <= 1 {
            let single = input_lines.first().copied().unwrap_or("");
            if !single.is_empty() {
                let (byte_pos, _) = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
                self.lines[self.cursor_row].insert_str(byte_pos, single);
                self.cursor_col += single.chars().count();
            }
        } else {
            let last_idx = input_lines.len() - 1;
            let last_line = input_lines[last_idx];
            let (byte_pos, _) = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
            let tail = &self.lines[self.cursor_row][byte_pos..];
            let mut last = String::with_capacity(last_line.len() + tail.len());
            last.push_str(last_line);
            last.push_str(tail);
            self.lines[self.cursor_row].truncate(byte_pos);
            self.lines[self.cursor_row].push_str(input_lines[0]);

            for line in &input_lines[1..last_idx] {
                self.cursor_row += 1;
                self.lines.insert(self.cursor_row, line.to_string());
            }

            self.cursor_row += 1;
            self.lines.insert(self.cursor_row, last);
            self.cursor_col = last_line.chars().count();
        }
    }

    pub fn set_autocomplete(&mut self, items: Vec<SelectItem>) {
        self.autocomplete = Some(SelectList::new_with_theme(items, 5, self.theme.clone()));
        self.autocomplete_replace_start = None;
        self.autocomplete_row = Some(self.cursor_row);
        self.autocomplete_status = None;
    }

    /// Sets autocomplete items that replace `[replace_start..cursor_col]` on the active line.
    pub fn set_autocomplete_replacing(&mut self, items: Vec<SelectItem>, replace_start: usize) {
        self.autocomplete = Some(SelectList::new_with_theme(items, 5, self.theme.clone()));
        self.autocomplete_replace_start = Some(replace_start);
        self.autocomplete_row = Some(self.cursor_row);
        self.autocomplete_status = None;
    }

    pub fn clear_autocomplete(&mut self) {
        self.autocomplete = None;
        self.autocomplete_replace_start = None;
        self.autocomplete_row = None;
        self.autocomplete_status = None;
    }

    fn replace_current_line_range(&mut self, start_col: usize, replacement: &str) {
        self.push_undo();
        self.last_action = None;
        let line = &mut self.lines[self.cursor_row];
        let char_len = line.chars().count();
        let start = start_col.min(self.cursor_col).min(char_len);
        let end = self.cursor_col.min(char_len);
        let (start_byte, _) = char_to_byte_idx(line, start);
        let (end_byte, _) = char_to_byte_idx(line, end);
        line.replace_range(start_byte..end_byte, replacement);
        self.cursor_col = start + replacement.chars().count();
    }

    fn move_word_left(&mut self) {
        self.last_action = Some(EditorLastAction::Other);
        let cur = &self.lines[self.cursor_row];
        if self.cursor_col == 0 {
            if self.cursor_row > 0 {
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].chars().count();
            }
        } else {
            self.cursor_col = find_word_backward(cur, self.cursor_col);
        }
    }

    fn move_word_right(&mut self) {
        self.last_action = Some(EditorLastAction::Other);
        let cur = &self.lines[self.cursor_row];
        let len = cur.chars().count();
        if self.cursor_col >= len {
            if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                self.cursor_col = 0;
            }
        } else {
            self.cursor_col = find_word_forward(cur, self.cursor_col);
        }
    }

    fn delete_word_backward(&mut self) -> bool {
        let was_kill = self.last_action == Some(EditorLastAction::Kill);
        if self.cursor_col == 0 {
            if self.cursor_row > 0 {
                self.push_undo();
                self.kill_ring.push("\n", true, was_kill);
                let current_line = self.lines.remove(self.cursor_row);
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].chars().count();
                self.lines[self.cursor_row].push_str(&current_line);
                self.last_action = Some(EditorLastAction::Kill);
                return true;
            }
            return false;
        }

        self.push_undo();
        let target = {
            let cur = &self.lines[self.cursor_row];
            let target = find_word_backward(cur, self.cursor_col);
            let (del_start, _) = char_to_byte_idx(cur, target);
            let (del_end, _) = char_to_byte_idx(cur, self.cursor_col);
            self.kill_ring.push(&cur[del_start..del_end], true, was_kill);
            (del_start, del_end, target)
        };
        self.lines[self.cursor_row].replace_range(target.0..target.1, "");
        self.cursor_col = target.2;
        self.last_action = Some(EditorLastAction::Kill);
        true
    }

    fn delete_word_forward(&mut self) -> bool {
        let len = self.lines[self.cursor_row].chars().count();
        let was_kill = self.last_action == Some(EditorLastAction::Kill);
        if self.cursor_col >= len {
            if self.cursor_row + 1 < self.lines.len() {
                self.push_undo();
                self.kill_ring.push("\n", false, was_kill);
                let next_line = self.lines.remove(self.cursor_row + 1);
                self.lines[self.cursor_row].push_str(&next_line);
                self.last_action = Some(EditorLastAction::Kill);
                return true;
            }
            return false;
        }

        self.push_undo();
        let (del_start, del_end) = {
            let cur = &self.lines[self.cursor_row];
            let target = find_word_forward(cur, self.cursor_col);
            let (del_start, _) = char_to_byte_idx(cur, self.cursor_col);
            let (del_end, _) = char_to_byte_idx(cur, target);
            self.kill_ring.push(&cur[del_start..del_end], false, was_kill);
            (del_start, del_end)
        };
        self.lines[self.cursor_row].replace_range(del_start..del_end, "");
        self.last_action = Some(EditorLastAction::Kill);
        true
    }

    fn kill_to_end(&mut self) -> bool {
        let was_kill = self.last_action == Some(EditorLastAction::Kill);
        let cur = &self.lines[self.cursor_row];
        let (before, after) = split_char_at(cur, self.cursor_col);
        if after.is_empty() && self.cursor_row + 1 >= self.lines.len() {
            return false;
        }
        let after_owned = (!after.is_empty()).then(|| after.to_string());
        let keep_len = before.len();
        self.push_undo();
        if let Some(killed) = after_owned {
            self.kill_ring.push(&killed, false, was_kill);
            self.lines[self.cursor_row].truncate(keep_len);
        } else {
            self.kill_ring.push("\n", false, was_kill);
            let next_line = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next_line);
        }
        self.last_action = Some(EditorLastAction::Kill);
        true
    }

    fn kill_to_start(&mut self) -> bool {
        let was_kill = self.last_action == Some(EditorLastAction::Kill);
        let cur = &self.lines[self.cursor_row];
        let (before, _) = split_char_at(cur, self.cursor_col);
        if before.is_empty() && self.cursor_row == 0 {
            return false;
        }
        let before_owned = (!before.is_empty()).then(|| before.to_string());
        let drop_len = before.len();
        self.push_undo();
        if let Some(killed) = before_owned {
            self.kill_ring.push(&killed, true, was_kill);
            self.lines[self.cursor_row].replace_range(..drop_len, "");
            self.cursor_col = 0;
        } else {
            self.kill_ring.push("\n", true, was_kill);
            let current_line = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&current_line);
        }
        self.last_action = Some(EditorLastAction::Kill);
        true
    }

    fn delete_yanked_text(&mut self) {
        let yanked_text = match self.kill_ring.peek() {
            Some(t) => t.to_string(),
            None => return,
        };

        let normalized = normalize_line_endings(&yanked_text);
        let yank_lines: Vec<&str> = normalized.split('\n').collect();
        if yank_lines.is_empty() {
            return;
        }

        if yank_lines.len() == 1 {
            let delete_len = yank_lines[0].chars().count();
            if self.cursor_col >= delete_len {
                let line = &mut self.lines[self.cursor_row];
                let (del_start, _) = char_to_byte_idx(line, self.cursor_col - delete_len);
                let (del_end, _) = char_to_byte_idx(line, self.cursor_col);
                line.replace_range(del_start..del_end, "");
                self.cursor_col -= delete_len;
            }
        } else {
            let start_line = self.cursor_row.saturating_sub(yank_lines.len() - 1);
            let first_line_chars = yank_lines[0].chars().count();
            let start_line_str = &self.lines[start_line];
            let start_col = start_line_str
                .chars()
                .count()
                .saturating_sub(first_line_chars);

            let current_line_str = &self.lines[self.cursor_row];
            let (_, after_cursor) = split_char_at(current_line_str, self.cursor_col);
            let (before_yank, _) = split_char_at(&self.lines[start_line], start_col);

            let splice_end = (self.cursor_row + 1).min(self.lines.len());
            let merged = format!("{before_yank}{after_cursor}");
            self.lines.splice(
                start_line..splice_end,
                std::iter::once(merged),
            );
            self.cursor_row = start_line;
            self.cursor_col = start_col;
        }
    }

    pub fn yank(&mut self) -> bool {
        if let Some(text) = self.kill_ring.peek().map(|s| s.to_string()) {
            self.push_undo();
            self.insert_text_internal(&text);
            self.last_action = Some(EditorLastAction::Yank);
            true
        } else {
            false
        }
    }

    pub fn yank_pop(&mut self) -> bool {
        if self.last_action != Some(EditorLastAction::Yank) || self.kill_ring.len() <= 1 {
            return false;
        }

        self.push_undo();
        self.delete_yanked_text();
        self.kill_ring.rotate();
        if let Some(text) = self.kill_ring.peek().map(|s| s.to_string()) {
            self.insert_text_internal(&text);
            self.last_action = Some(EditorLastAction::Yank);
            true
        } else {
            false
        }
    }

    fn history_prev(&mut self) -> bool {
        self.last_action = None;
        if self.history.is_empty() || self.history_idx == Some(0) {
            return false;
        }
        self.push_undo_preserving_history();
        self.clear_autocomplete();
        if self.history_idx.is_none() {
            self.history_draft = Some((self.lines.clone(), self.cursor_row, self.cursor_col));
        }
        let new_idx = match self.history_idx {
            None => self.history.len() - 1,
            Some(i) => i - 1,
        };
        self.history_idx = Some(new_idx);
        let hist_text = self.history[new_idx].clone();
        self.lines = normalize_line_endings(&hist_text)
            .split('\n')
            .map(str::to_string)
            .collect();
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.lines[self.cursor_row].chars().count();
        true
    }

    fn history_next(&mut self) -> bool {
        self.last_action = None;
        if let Some(i) = self.history_idx {
            self.push_undo_preserving_history();
            self.clear_autocomplete();
            if i + 1 < self.history.len() {
                let new_idx = i + 1;
                self.history_idx = Some(new_idx);
                let hist_text = self.history[new_idx].clone();
                self.lines = normalize_line_endings(&hist_text)
                    .split('\n')
                    .map(str::to_string)
                    .collect();
                self.cursor_row = self.lines.len() - 1;
                self.cursor_col = self.lines[self.cursor_row].chars().count();
            } else {
                self.history_idx = None;
                if let Some((lines, row, col)) = self.history_draft.take() {
                    self.lines = lines;
                    self.cursor_row = row;
                    self.cursor_col = col;
                } else {
                    self.lines = vec![String::new()];
                    self.cursor_row = 0;
                    self.cursor_col = 0;
                }
            }
            true
        } else {
            false
        }
    }

    fn sync_autocomplete_after_cursor_move(&mut self) {
        if self.autocomplete.is_some()
            && (self.autocomplete_row != Some(self.cursor_row)
                || self
                    .autocomplete_replace_start
                    .is_some_and(|start| self.cursor_col < start))
        {
            self.clear_autocomplete();
        }
    }

    /// Accept the currently selected autocomplete suggestion, if any.
    /// Returns `true` if text was modified.
    pub fn accept_autocomplete(&mut self) -> bool {
        let Some(ac) = self.autocomplete.as_ref() else {
            return false;
        };
        if let Some(item) = ac.selected_item().cloned() {
            let replace_start = self.autocomplete_replace_start;
            self.clear_autocomplete();
            self.last_action = None;
            if let Some(start) = replace_start {
                self.replace_current_line_range(start, &item.id);
            } else {
                self.insert_text(&item.label);
            }
            true
        } else {
            self.clear_autocomplete();
            false
        }
    }

    fn remove_paste_marker_span(&mut self, start_col: usize, end_col: usize) {
        self.push_undo();
        let (del_start, del_end) = {
            let line = &self.lines[self.cursor_row];
            let (before, rest) = split_char_at(line, start_col);
            let (_, after) = split_char_at(rest, end_col - start_col);
            (before.len(), line.len() - after.len())
        };
        self.lines[self.cursor_row].replace_range(del_start..del_end, "");
    }

    fn handle_history_search_key(
        &mut self,
        key: &str,
        mask: u64,
    ) -> Option<(EditorKeyResult, Option<String>)> {
        let has = |action: TuiAction| (mask & action.bit()) != 0;
        if let Some(mut hs) = self.history_search.take() {
            if has(TuiAction::HistorySearch) {
                hs.match_offset = hs.match_offset.wrapping_add(1);
                self.history_search = Some(hs);
                return Some((EditorKeyResult::HandledNoChange, None));
            }
            if has(TuiAction::Interrupt) || matches!(key, "escape" | "esc" | "ctrl+c") {
                let (lines, row, col) = hs.saved_draft;
                self.lines = lines;
                self.cursor_row = row.min(self.lines.len().saturating_sub(1));
                self.cursor_col = col.min(self.lines[self.cursor_row].chars().count());
                return Some((EditorKeyResult::Changed, None));
            }
            if has(TuiAction::Submit)
                || has(TuiAction::TabComplete)
                || has(TuiAction::CursorLeft)
                || has(TuiAction::CursorRight)
                || matches!(key, "enter" | "return" | "tab")
            {
                if let Some(entry) = self
                    .matching_history_entry(&hs.query, hs.match_offset)
                    .map(str::to_string)
                {
                    self.push_undo_snapshot(hs.saved_draft);
                    let normalized = normalize_line_endings(&entry);
                    self.lines = normalized.split('\n').map(str::to_string).collect();
                    if self.lines.is_empty() {
                        self.lines.push(String::new());
                    }
                    self.cursor_row = self.lines.len() - 1;
                    self.cursor_col = self.lines[self.cursor_row].chars().count();
                    self.history_idx = None;
                    self.history_draft = None;
                } else {
                    let (lines, row, col) = hs.saved_draft;
                    self.lines = lines;
                    self.cursor_row = row.min(self.lines.len().saturating_sub(1));
                    self.cursor_col = col.min(self.lines[self.cursor_row].chars().count());
                }
                return Some((EditorKeyResult::Changed, None));
            }
            if has(TuiAction::Backspace) || key == "backspace" {
                crate::ansi::pop_last_grapheme(&mut hs.query);
                hs.match_offset = 0;
                self.history_search = Some(hs);
                return Some((EditorKeyResult::HandledNoChange, None));
            }
            if is_insertable_key_text(key) {
                if hs.query.len().saturating_add(key.len()) <= HISTORY_SEARCH_MAX_BYTES {
                    hs.query.push_str(key);
                    hs.match_offset = 0;
                }
                self.history_search = Some(hs);
                return Some((EditorKeyResult::HandledNoChange, None));
            }
            self.history_search = Some(hs);
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::HistorySearch) {
            self.last_action = None;
            self.clear_autocomplete();
            self.history_search = Some(HistorySearchState {
                query: String::new(),
                match_offset: 0,
                saved_draft: (self.lines.clone(), self.cursor_row, self.cursor_col),
            });
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        None
    }

    fn handle_autocomplete_key(
        &mut self,
        key: &str,
        mask: u64,
    ) -> Option<(EditorKeyResult, Option<String>)> {
        let has = |action: TuiAction| (mask & action.bit()) != 0;
        let ac = self.autocomplete.as_mut()?;
        match key {
            _ if has(TuiAction::CursorUp) => {
                ac.move_up();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            _ if has(TuiAction::CursorDown) => {
                ac.move_down();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            "pageup" => {
                ac.page_up();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            "pagedown" => {
                ac.page_down();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            _ if has(TuiAction::Submit)
                || has(TuiAction::TabComplete)
                || matches!(key, "enter" | "return" | "tab") =>
            {
                let already_exact = has(TuiAction::Submit)
                    && self.autocomplete_replace_start.is_some_and(|start| {
                        let line = &self.lines[self.cursor_row];
                        let (byte_start, _) = char_to_byte_idx(line, start);
                        let (byte_end, _) = char_to_byte_idx(line, self.cursor_col);
                        byte_start <= byte_end
                            && ac
                                .selected_item()
                                .is_some_and(|item| line[byte_start..byte_end] == item.id)
                    });
                if already_exact {
                    self.clear_autocomplete();
                    None
                } else if self.accept_autocomplete() {
                    Some((EditorKeyResult::Changed, None))
                } else {
                    Some((EditorKeyResult::HandledNoChange, None))
                }
            }
            _ if has(TuiAction::Interrupt) || matches!(key, "escape" | "esc") => {
                self.clear_autocomplete();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            _ => None,
        }
    }

    fn handle_edit_and_kill_ring_key(
        &mut self,
        mask: u64,
    ) -> Option<(EditorKeyResult, Option<String>)> {
        let has = |action: TuiAction| (mask & action.bit()) != 0;

        if has(TuiAction::Backspace) {
            self.last_action = Some(EditorLastAction::Other);
            let line_chars = self.lines[self.cursor_row].chars().count();
            if self.cursor_col > line_chars {
                self.cursor_col = line_chars;
            }
            if self.cursor_col > 0 {
                let markers = find_paste_markers(&self.lines[self.cursor_row]);
                if let Some(m) = markers.iter().find(|m| m.end_col == self.cursor_col) {
                    self.remove_paste_marker_span(m.start_col, m.end_col);
                    self.cursor_col = m.start_col;
                    self.sync_autocomplete_after_cursor_move();
                    return Some((EditorKeyResult::Changed, None));
                }
                let prev_col =
                    prev_grapheme_char_col(&self.lines[self.cursor_row], self.cursor_col);
                let (byte_start, _) = char_to_byte_idx(&self.lines[self.cursor_row], prev_col);
                let (byte_end, _) =
                    char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
                if byte_start < byte_end {
                    self.push_undo();
                    self.lines[self.cursor_row].replace_range(byte_start..byte_end, "");
                    self.cursor_col = prev_col;
                    self.sync_autocomplete_after_cursor_move();
                    return Some((EditorKeyResult::Changed, None));
                }
                self.cursor_col = prev_col;
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row > 0 {
                self.push_undo();
                let current_line = self.lines.remove(self.cursor_row);
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].chars().count();
                self.lines[self.cursor_row].push_str(&current_line);
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::Changed, None));
            }
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::Delete) {
            self.last_action = Some(EditorLastAction::Other);
            let len = self.lines[self.cursor_row].chars().count();
            if self.cursor_col < len {
                let markers = find_paste_markers(&self.lines[self.cursor_row]);
                if let Some(m) = markers.iter().find(|m| m.start_col == self.cursor_col) {
                    self.remove_paste_marker_span(m.start_col, m.end_col);
                    return Some((EditorKeyResult::Changed, None));
                }
                let next_col =
                    next_grapheme_char_col(&self.lines[self.cursor_row], self.cursor_col);
                let (byte_start, _) =
                    char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
                let (byte_end, _) = char_to_byte_idx(&self.lines[self.cursor_row], next_col);
                if byte_start < byte_end {
                    self.push_undo();
                    self.lines[self.cursor_row].replace_range(byte_start..byte_end, "");
                    return Some((EditorKeyResult::Changed, None));
                }
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row + 1 < self.lines.len() {
                self.push_undo();
                let next_line = self.lines.remove(self.cursor_row + 1);
                self.lines[self.cursor_row].push_str(&next_line);
                return Some((EditorKeyResult::Changed, None));
            }
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::DeleteWordBackward) {
            return Some((
                if self.delete_word_backward() {
                    self.sync_autocomplete_after_cursor_move();
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::DeleteWordForward) {
            return Some((
                if self.delete_word_forward() {
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::KillToEnd) {
            return Some((
                if self.kill_to_end() {
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::KillToStart) {
            return Some((
                if self.kill_to_start() {
                    self.sync_autocomplete_after_cursor_move();
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::Yank) {
            return Some((
                if self.yank() {
                    self.sync_autocomplete_after_cursor_move();
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::YankPop) {
            return Some((
                if self.yank_pop() {
                    self.sync_autocomplete_after_cursor_move();
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        if has(TuiAction::Undo) {
            self.last_action = Some(EditorLastAction::Other);
            return Some((
                if self.undo() {
                    EditorKeyResult::Changed
                } else {
                    EditorKeyResult::HandledNoChange
                },
                None,
            ));
        }

        None
    }

    fn handle_editor_key_inner(
        &mut self,
        key: &str,
        bindings: &Keybindings,
    ) -> (EditorKeyResult, Option<String>) {
        let mask = bindings.action_mask(key);
        let has = |action: TuiAction| (mask & action.bit()) != 0;

        if !has(TuiAction::CursorUp) && !has(TuiAction::CursorDown) {
            self.preferred_display_col = None;
        }

        if let Some(res) = self.handle_history_search_key(key, mask) {
            return res;
        }

        if let Some(res) = self.handle_autocomplete_key(key, mask) {
            return res;
        }

        if has(TuiAction::Submit) {
            let submitted = self.text();
            if !submitted.trim().is_empty()
                && self.history.last().map(String::as_str) != Some(submitted.as_str())
            {
                if self.history.len() >= MAX_HISTORY_ENTRIES {
                    let drain_n = self.history.len() + 1 - MAX_HISTORY_ENTRIES;
                    self.history.drain(..drain_n);
                }
                self.history.push(submitted.clone());
            }
            if submitted.trim().is_empty() {
                self.clear_preserving_undo();
            } else {
                self.clear();
            }
            return (EditorKeyResult::Submit, Some(submitted));
        }

        if has(TuiAction::Newline) {
            self.push_undo();
            self.last_action = None;
            let (before_len, after_owned) = {
                let cur = &self.lines[self.cursor_row];
                let (before, after) = split_char_at(cur, self.cursor_col);
                (before.len(), after.to_string())
            };
            self.lines[self.cursor_row].truncate(before_len);
            self.lines.insert(self.cursor_row + 1, after_owned);
            self.cursor_row += 1;
            self.cursor_col = 0;
            self.sync_autocomplete_after_cursor_move();
            return (EditorKeyResult::Changed, None);
        }

        if let Some(res) = self.handle_cursor_navigation_key(mask) {
            return res;
        }

        if let Some(res) = self.handle_edit_and_kill_ring_key(mask) {
            return res;
        }

        if has(TuiAction::HistoryPrev) {
            self.last_action = Some(EditorLastAction::Other);
            if self.history_prev() {
                self.sync_autocomplete_after_cursor_move();
                return (EditorKeyResult::Changed, None);
            }
            return (EditorKeyResult::HandledNoChange, None);
        }

        if has(TuiAction::HistoryNext) {
            self.last_action = Some(EditorLastAction::Other);
            if self.history_next() {
                self.sync_autocomplete_after_cursor_move();
                return (EditorKeyResult::Changed, None);
            }
            return (EditorKeyResult::HandledNoChange, None);
        }

        if has(TuiAction::Interrupt) {
            self.last_action = Some(EditorLastAction::Other);
            if !self.is_empty() {
                self.clear_preserving_undo();
                return (EditorKeyResult::Changed, None);
            }
            return (EditorKeyResult::HandledNoChange, None);
        }

        // Single printable grapheme input (rejects control chars while allowing multi-codepoint emoji / NFD text)
        if is_insertable_key_text(key) {
            self.last_action = Some(EditorLastAction::Other);
            self.insert_typed_char(key);
            return (EditorKeyResult::Changed, None);
        }

        (EditorKeyResult::Unhandled, None)
    }

    /// Process a key event and return `EditorOutput`.
    pub fn handle_editor_key(&mut self, key: &str, bindings: &Keybindings) -> EditorOutput {
        match self.handle_editor_key_inner(key, bindings) {
            (EditorKeyResult::Submit, Some(submitted)) => EditorOutput::Submit(submitted),
            (EditorKeyResult::Changed, _) => EditorOutput::Changed(self.text()),
            _ => EditorOutput::None,
        }
    }

    /// Process a key event without expanding pastes or allocating buffer text on `Changed`.
    pub fn handle_editor_key_action(
        &mut self,
        key: &str,
        bindings: &Keybindings,
    ) -> EditorKeyAction {
        match self.handle_editor_key_inner(key, bindings) {
            (EditorKeyResult::Submit, Some(submitted)) => EditorKeyAction::Submit(submitted),
            (EditorKeyResult::Changed, _) => EditorKeyAction::Changed,
            (EditorKeyResult::HandledNoChange, _) => EditorKeyAction::Handled,
            (EditorKeyResult::Unhandled, _) => EditorKeyAction::Unhandled,
            (EditorKeyResult::Submit, None) => EditorKeyAction::Handled,
        }
    }
}

fn prev_grapheme_char_col(line: &str, cursor_col: usize) -> usize {
    if cursor_col == 0 {
        return 0;
    }
    if line.is_ascii() {
        return cursor_col.min(line.len()).saturating_sub(1);
    }
    let mut char_pos = 0usize;
    for g in line.graphemes(true) {
        let g_chars = g.chars().count();
        let next_pos = char_pos + g_chars;
        if next_pos >= cursor_col {
            return char_pos;
        }
        char_pos = next_pos;
    }
    char_pos
}

fn next_grapheme_char_col(line: &str, cursor_col: usize) -> usize {
    if line.is_ascii() {
        return (cursor_col + 1).min(line.len());
    }
    let mut char_pos = 0usize;
    for g in line.graphemes(true) {
        let g_chars = g.chars().count();
        let next_pos = char_pos + g_chars;
        if next_pos > cursor_col {
            return next_pos;
        }
        char_pos = next_pos;
    }
    char_pos
}

fn visual_wrap_chunks(
    line: &str,
    prefix_w: usize,
    total_width: usize,
) -> Vec<(usize, usize, usize)> {
    if line.is_empty() {
        return vec![(0, 0, prefix_w.min(total_width))];
    }
    if total_width == 0 {
        return vec![(0, line.chars().count(), 0)];
    }

    // Tokenize into alternating whitespace / non-whitespace spans matching
    // `wrap_text_with_ansi`, splitting CJK graphemes into individual tokens.
    // Chunks stay contiguous across char indices `[0..total_chars]` and carry
    // the rendered `row_indent` for each visual row.
    let mut tokens: Vec<(usize, usize, usize, usize, usize, bool)> = Vec::new();
    let mut total_chars = 0usize;
    let mut iter = line.grapheme_indices(true).peekable();
    while let Some((start_byte, first_g)) = iter.next() {
        let first_chars = first_g.chars().count();
        let tok_start = total_chars;
        let is_space = first_g == " " || first_g == "\t";
        let is_cjk_grapheme =
            !is_space && first_g.chars().next().is_some_and(crate::ansi::is_cjk);
        let mut tok_end = tok_start + first_chars;
        let mut end_byte = start_byte + first_g.len();
        let mut tok_w = visible_width(first_g);
        total_chars = tok_end;
        if is_cjk_grapheme {
            tokens.push((tok_start, tok_end, start_byte, end_byte, tok_w, false));
            continue;
        }
        while let Some(&(next_byte, next_g)) = iter.peek() {
            let next_is_space = next_g == " " || next_g == "\t";
            let next_is_cjk =
                !next_is_space && next_g.chars().next().is_some_and(crate::ansi::is_cjk);
            if next_is_space != is_space || next_is_cjk {
                break;
            }
            iter.next();
            let next_chars = next_g.chars().count();
            tok_end += next_chars;
            end_byte = next_byte + next_g.len();
            tok_w += visible_width(next_g);
            total_chars = tok_end;
        }
        tokens.push((tok_start, tok_end, start_byte, end_byte, tok_w, is_space));
    }

    let mut chunks = Vec::new();
    let mut chunk_start = 0usize;
    let mut row_indent = prefix_w.min(total_width);
    let mut cur_w = row_indent;
    let mut row_min_w = cur_w;
    let mut has_content = false;

    for (tok_start, tok_end, tok_byte_start, tok_byte_end, tok_w, is_space) in tokens {
        if tok_w > total_width {
            if has_content {
                chunks.push((chunk_start, tok_start, row_indent));
                chunk_start = tok_start;
                row_indent = 0;
                cur_w = 0;
                row_min_w = 0;
                has_content = false;
            } else if cur_w > 0 {
                // `wrap_text_with_ansi` trims a prefix-only row away; drop it
                // rather than emitting an empty `(0, 0, _)` chunk that traps
                // cursor movement on chunk 0.
                row_indent = 0;
                cur_w = 0;
                row_min_w = 0;
            }
            if is_space {
                chunks.push((chunk_start, tok_end, row_indent));
                chunk_start = tok_end;
                row_indent = 0;
                cur_w = 0;
                row_min_w = 0;
                continue;
            }
            // Long non-space word > total_width: wrap by grapheme cluster.
            let mut g_char = tok_start;
            for g in line[tok_byte_start..tok_byte_end].graphemes(true) {
                let g_chars = g.chars().count();
                let gw = visible_width(g);
                if cur_w > row_min_w && cur_w + gw > total_width {
                    chunks.push((chunk_start, g_char, row_indent));
                    chunk_start = g_char;
                    row_indent = 0;
                    cur_w = 0;
                    row_min_w = 0;
                }
                cur_w += gw;
                g_char += g_chars;
                has_content = true;
            }
            continue;
        }

        if !is_space && cur_w + tok_w > total_width {
            if has_content {
                chunks.push((chunk_start, tok_start, row_indent));
                chunk_start = tok_start;
                row_indent = 0;
                cur_w = tok_w;
                row_min_w = 0;
                has_content = true;
            } else {
                // Token fits total_width, but prefix + token overflows: start on
                // a fresh row at indent 0 without emitting an empty prefix chunk.
                row_indent = 0;
                cur_w = tok_w;
                row_min_w = 0;
                has_content = true;
            }
        } else if has_content && cur_w + tok_w > total_width {
            chunks.push((chunk_start, tok_end, row_indent));
            chunk_start = tok_end;
            row_indent = 0;
            cur_w = 0;
            row_min_w = 0;
            has_content = false;
        } else {
            cur_w += tok_w;
            has_content = true;
        }
    }

    if chunk_start < total_chars || chunks.is_empty() {
        chunks.push((chunk_start, total_chars.max(chunk_start), row_indent));
    }
    chunks
}

fn chunk_index_for_char_col(chunks: &[(usize, usize, usize)], cursor_col: usize) -> usize {
    for (idx, &(start, end, _)) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        if cursor_col >= start && (cursor_col < end || (is_last && cursor_col <= end)) {
            return idx;
        }
    }
    chunks.len().saturating_sub(1)
}

fn display_col_in_chunk(line: &str, chunk_start_char: usize, cursor_col: usize) -> usize {
    if cursor_col <= chunk_start_char {
        return 0;
    }
    let mut w = 0usize;
    let mut pos = 0usize;
    for g in line.graphemes(true) {
        let g_chars = g.chars().count();
        let next = pos + g_chars;
        if pos >= chunk_start_char && next <= cursor_col {
            w += visible_width(g);
        } else if next > cursor_col {
            break;
        }
        pos = next;
    }
    w
}

fn char_col_for_display_col(
    line: &str,
    chunk_start_char: usize,
    chunk_end_char: usize,
    target_disp: usize,
) -> usize {
    let mut w = 0usize;
    let mut pos = 0usize;
    for g in line.graphemes(true) {
        let g_chars = g.chars().count();
        let next = pos + g_chars;
        if next <= chunk_start_char {
            pos = next;
            continue;
        }
        if pos >= chunk_end_char {
            return chunk_end_char;
        }
        if w >= target_disp {
            return pos;
        }
        let gw = visible_width(g);
        if w + gw > target_disp {
            return if target_disp - w <= (w + gw) - target_disp {
                pos
            } else {
                next.min(chunk_end_char)
            };
        }
        w += gw;
        pos = next;
    }
    chunk_end_char
}

#[inline]
pub fn is_insertable_key_text(key: &str) -> bool {
    !key.is_empty() && !key.chars().any(char::is_control) && key.graphemes(true).count() == 1
}

impl Component for Editor {
    fn render(&self, width: usize) -> Vec<String> {
        self.render_with_options(width, &self.theme, self.max_lines)
    }

    fn handle_key(&mut self, key: &str) -> bool {
        static DEFAULT_BINDINGS: std::sync::LazyLock<Keybindings> =
            std::sync::LazyLock::new(Keybindings::default_bindings);
        !matches!(
            self.handle_editor_key_inner(key, &DEFAULT_BINDINGS).0,
            EditorKeyResult::Unhandled
        )
    }
}

#[cfg(test)]
mod tests;

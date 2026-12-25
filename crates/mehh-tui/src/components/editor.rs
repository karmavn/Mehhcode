use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation;

const MAX_UNDO_SNAPSHOTS: usize = 100;
const MAX_HISTORY_ENTRIES: usize = 500;
const TYPING_COALESCE_WINDOW: Duration = Duration::from_millis(500);

type VisualWrapChunk = (usize, usize, usize);

use crate::ansi::{sanitize_terminal_text_cow, visible_width, wrap_text_with_ansi};
use crate::components::basic::{SelectItem, SelectList};
use crate::keys::{Keybindings, TuiAction};
use crate::theme::Theme;
use crate::tui::{Component, CURSOR_MARKER};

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

    pub fn push_undo(&mut self) {
        self.last_typing_undo = None;
        self.undo_stack
            .push_back((self.lines.clone(), self.cursor_row, self.cursor_col));
        if self.undo_stack.len() > MAX_UNDO_SNAPSHOTS {
            self.undo_stack.pop_front();
        }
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
        self.push_undo();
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
            self.push_undo();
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

    fn vertical_cursor_context(&mut self) -> (usize, usize, Vec<VisualWrapChunk>, usize, usize) {
        let (prefix_w, total_w) = self.visual_wrap_params();
        let line = &self.lines[self.cursor_row];
        let clamped_col = self.cursor_col.min(line.chars().count());
        let chunks = visual_wrap_chunks(line, prefix_w, total_w);
        let cur_chunk_idx = chunk_index_for_char_col(&chunks, clamped_col);
        let (cur_start, _, cur_indent) = chunks[cur_chunk_idx];
        let target_screen_x = *self.preferred_display_col.get_or_insert_with(|| {
            cur_indent + display_col_in_chunk(line, cur_start, clamped_col)
        });
        (prefix_w, total_w, chunks, cur_chunk_idx, target_screen_x)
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
                    let (draft_lines, draft_row, draft_col) = hs.saved_draft;
                    self.undo_stack.push_back((draft_lines, draft_row, draft_col));
                    if self.undo_stack.len() > MAX_UNDO_SNAPSHOTS {
                        self.undo_stack.pop_front();
                    }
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
                hs.query.pop();
                hs.match_offset = 0;
                self.history_search = Some(hs);
                return Some((EditorKeyResult::HandledNoChange, None));
            }
            if is_insertable_key_text(key) {
                hs.query.push_str(key);
                hs.match_offset = 0;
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
            "up" => {
                ac.move_up();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            "down" => {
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
            "escape" | "esc" => {
                self.clear_autocomplete();
                Some((EditorKeyResult::HandledNoChange, None))
            }
            _ => None,
        }
    }

    fn handle_cursor_navigation_key(
        &mut self,
        mask: u64,
    ) -> Option<(EditorKeyResult, Option<String>)> {
        let has = |action: TuiAction| (mask & action.bit()) != 0;

        if has(TuiAction::CursorLeft) {
            self.last_action = Some(EditorLastAction::Other);
            self.cursor_col = self.cursor_col.min(self.lines[self.cursor_row].chars().count());
            if self.cursor_col > 0 {
                let markers = find_paste_markers(&self.lines[self.cursor_row]);
                if let Some(m) = markers
                    .iter()
                    .find(|m| self.cursor_col > m.start_col && self.cursor_col <= m.end_col)
                {
                    self.cursor_col = m.start_col;
                } else {
                    self.cursor_col =
                        prev_grapheme_char_col(&self.lines[self.cursor_row], self.cursor_col);
                }
            } else if self.cursor_row > 0 {
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].chars().count();
            }
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::CursorRight) {
            self.last_action = Some(EditorLastAction::Other);
            let len = self.lines[self.cursor_row].chars().count();
            if self.cursor_col < len {
                let markers = find_paste_markers(&self.lines[self.cursor_row]);
                if let Some(m) = markers
                    .iter()
                    .find(|m| self.cursor_col >= m.start_col && self.cursor_col < m.end_col)
                {
                    self.cursor_col = m.end_col;
                } else {
                    self.cursor_col =
                        next_grapheme_char_col(&self.lines[self.cursor_row], self.cursor_col);
                }
            } else if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                self.cursor_col = 0;
            }
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::CursorUp) {
            self.last_action = Some(EditorLastAction::Other);
            let (prefix_w, total_w, chunks, cur_chunk_idx, target_screen_x) =
                self.vertical_cursor_context();
            if cur_chunk_idx > 0 {
                let line = &self.lines[self.cursor_row];
                let prev_chunk_idx = cur_chunk_idx - 1;
                let (prev_start, prev_end, prev_indent) = chunks[prev_chunk_idx];
                let target_local = target_screen_x.saturating_sub(prev_indent);
                let raw_target =
                    char_col_for_display_col(line, prev_start, prev_end, target_local);
                self.cursor_col = if raw_target >= prev_end && prev_end > prev_start {
                    prev_grapheme_char_col(line, prev_end)
                } else {
                    raw_target
                };
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row > 0 {
                self.cursor_row -= 1;
                let prev_line = &self.lines[self.cursor_row];
                let prev_chunks = visual_wrap_chunks(prev_line, prefix_w, total_w);
                let (last_start, last_end, last_indent) =
                    prev_chunks.last().copied().unwrap_or((0, 0, 0));
                let target_local = target_screen_x.saturating_sub(last_indent);
                self.cursor_col =
                    char_col_for_display_col(prev_line, last_start, last_end, target_local);
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.history_prev() {
                self.preferred_display_col = None;
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::Changed, None));
            } else {
                return Some((EditorKeyResult::HandledNoChange, None));
            }
        }

        if has(TuiAction::CursorDown) {
            self.last_action = Some(EditorLastAction::Other);
            let (prefix_w, total_w, chunks, cur_chunk_idx, target_screen_x) =
                self.vertical_cursor_context();
            if cur_chunk_idx + 1 < chunks.len() {
                let line = &self.lines[self.cursor_row];
                let next_idx = cur_chunk_idx + 1;
                let (next_start, next_end, next_indent) = chunks[next_idx];
                let target_local = target_screen_x.saturating_sub(next_indent);
                let raw_target =
                    char_col_for_display_col(line, next_start, next_end, target_local);
                let is_last = next_idx + 1 == chunks.len();
                self.cursor_col = if !is_last && raw_target >= next_end && next_end > next_start {
                    prev_grapheme_char_col(line, next_end)
                } else {
                    raw_target
                };
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                let next_line = &self.lines[self.cursor_row];
                let next_chunks = visual_wrap_chunks(next_line, prefix_w, total_w);
                let (first_start, first_end, first_indent) =
                    next_chunks.first().copied().unwrap_or((0, 0, 0));
                let target_local = target_screen_x.saturating_sub(first_indent);
                let raw_target =
                    char_col_for_display_col(next_line, first_start, first_end, target_local);
                let is_last = next_chunks.len() <= 1;
                self.cursor_col =
                    if !is_last && raw_target >= first_end && first_end > first_start {
                        prev_grapheme_char_col(next_line, first_end)
                    } else {
                        raw_target
                    };
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.history_next() {
                self.preferred_display_col = None;
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::Changed, None));
            } else {
                return Some((EditorKeyResult::HandledNoChange, None));
            }
        }

        if has(TuiAction::LineStart) {
            self.last_action = Some(EditorLastAction::Other);
            self.cursor_col = 0;
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::LineEnd) {
            self.last_action = Some(EditorLastAction::Other);
            self.cursor_col = self.lines[self.cursor_row].chars().count();
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::WordLeft) {
            self.move_word_left();
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        if has(TuiAction::WordRight) {
            self.move_word_right();
            self.sync_autocomplete_after_cursor_move();
            return Some((EditorKeyResult::HandledNoChange, None));
        }

        None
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
            self.clear();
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
fn is_insertable_key_text(key: &str) -> bool {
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
mod tests {
    use super::*;

    #[test]
    fn editor_render_excludes_autocomplete() {
        let mut e = Editor::new();
        e.set_autocomplete(vec![SelectItem::new("x", "extra")]);
        let lines = e.render(40);
        assert!(lines.iter().all(|l| !l.contains("extra")), "{lines:?}");
        assert!(e.render_autocomplete(40).iter().any(|l| l.contains("extra")));
    }

    #[test]
    fn visible_window_keeps_cursor_marker_on_long_wrapped_line() {
        let mut e = Editor::new();
        e.lines = vec!["x".repeat(116)];
        e.cursor_row = 0;
        e.cursor_col = 116;
        e.max_lines = 2;
        let lines = e.render(58);
        assert!(
            lines.iter().any(|l| l.contains(CURSOR_MARKER)),
            "cursor marker clipped: {lines:?}"
        );
    }

    #[test]
    fn test_set_autocomplete_replacing_replaces_range_on_accept() {
        let mut editor = Editor::new();
        editor.set_text("check @src/ma");
        assert_eq!(editor.cursor_col, 13);

        editor.set_autocomplete_replacing(vec![SelectItem::new("@src/main.rs ", "src/main.rs")], 6);
        let kb = Keybindings::default_bindings();
        let out = editor.handle_editor_key("tab", &kb);
        assert!(matches!(out, EditorOutput::Changed(_)));
        assert_eq!(editor.text(), "check @src/main.rs ");
        assert_eq!(editor.cursor_col, 19);
        assert!(editor.autocomplete.is_none());
        assert!(editor.autocomplete_replace_start.is_none());
    }

    #[test]
    fn test_set_autocomplete_replacing_handles_multibyte_chars() {
        let mut editor = Editor::new();
        editor.set_text("xem @tệp");
        // Chars: 'x','e','m',' ','@','t','ệ','p' -> '@' at char index 4, cursor at 8
        assert_eq!(editor.cursor_col, 8);
        editor.set_autocomplete_replacing(vec![SelectItem::new("@test.rs", "test.rs")], 4);
        let kb = Keybindings::default_bindings();
        let _ = editor.handle_editor_key("enter", &kb);
        assert_eq!(editor.text(), "xem @test.rs");
    }

    #[test]
    fn test_kill_ring_push_peek_rotate() {
        let mut kr = KillRing::new(3);
        assert_eq!(kr.peek(), None);
        assert_eq!(kr.len(), 0);

        kr.push("entry1", false, false);
        kr.push("entry2", false, false);
        assert_eq!(kr.peek(), Some("entry2"));
        assert_eq!(kr.len(), 2);

        kr.rotate();
        assert_eq!(kr.peek(), Some("entry1"));

        kr.rotate();
        assert_eq!(kr.peek(), Some("entry2"));

        kr.push("entry3", false, false);
        kr.push("entry4", false, false);
        // Exceeds max_entries (3) -> entry1 was oldest and dropped
        assert_eq!(kr.len(), 3);
        assert_eq!(kr.peek(), Some("entry4"));
    }

    #[test]
    fn test_kill_ring_accumulation() {
        let mut kr = KillRing::new(10);
        kr.push("world", true, false);
        // Prepend accumulation (e.g. backward delete)
        kr.push("hello ", true, true);
        assert_eq!(kr.peek(), Some("hello world"));
        assert_eq!(kr.len(), 1);

        // Append accumulation (e.g. forward kill)
        kr.push("!", false, true);
        assert_eq!(kr.peek(), Some("hello world!"));
        assert_eq!(kr.len(), 1);
    }

    #[test]
    fn test_yank_and_yank_pop_cycle() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();

        editor.set_text("line1\nline2\nline3");
        editor.cursor_row = 0;
        editor.cursor_col = 0;

        // Kill line1 to end
        let _ = editor.handle_editor_key("ctrl+k", &kb);
        assert_eq!(editor.kill_ring.peek(), Some("line1"));

        // Move to line2 (resets last_action)
        let _ = editor.handle_editor_key("down", &kb);
        editor.cursor_col = 0;

        // Kill line2 to end
        let _ = editor.handle_editor_key("ctrl+k", &kb);
        assert_eq!(editor.kill_ring.peek(), Some("line2"));
        assert_eq!(editor.kill_ring.len(), 2);

        // Clear editor and test yank
        editor.clear();
        assert_eq!(editor.text(), "");

        // Yank pastes most recent: "line2"
        let _ = editor.handle_editor_key("ctrl+y", &kb);
        assert_eq!(editor.text(), "line2");

        // YankPop cycles to "line1"
        let _ = editor.handle_editor_key("alt+y", &kb);
        assert_eq!(editor.text(), "line1");

        // YankPop cycles back to "line2"
        let _ = editor.handle_editor_key("alt+y", &kb);
        assert_eq!(editor.text(), "line2");
    }

    #[test]
    fn test_word_navigation_punctuation() {
        let text = "foo.bar(baz)";
        // Forward navigation
        let p1 = find_word_forward(text, 0); // "foo"
        assert_eq!(p1, 3);
        let p2 = find_word_forward(text, p1); // "."
        assert_eq!(p2, 4);
        let p3 = find_word_forward(text, p2); // "bar"
        assert_eq!(p3, 7);
        let p4 = find_word_forward(text, p3); // "("
        assert_eq!(p4, 8);
        let p5 = find_word_forward(text, p4); // "baz"
        assert_eq!(p5, 11);
        let p6 = find_word_forward(text, p5); // ")"
        assert_eq!(p6, 12);

        // Backward navigation
        let b1 = find_word_backward(text, 12); // skips ")"
        assert_eq!(b1, 11);
        let b2 = find_word_backward(text, b1); // skips "baz"
        assert_eq!(b2, 8);
        let b3 = find_word_backward(text, b2); // skips "("
        assert_eq!(b3, 7);
        let b4 = find_word_backward(text, b3); // skips "bar"
        assert_eq!(b4, 4);
        let b5 = find_word_backward(text, b4); // skips "."
        assert_eq!(b5, 3);
        let b6 = find_word_backward(text, b5); // skips "foo"
        assert_eq!(b6, 0);
    }

    #[test]
    fn test_word_navigation_atomic_paste() {
        let text = "alpha [paste #1 +12 lines] omega";
        // From end of text (32), word backward lands on start of "omega" (27)
        let b1 = find_word_backward(text, 32);
        assert_eq!(b1, 27);
        // From start of "omega" (27), skips space (26), hits paste marker -> jumps to start (6)
        let b2 = find_word_backward(text, 27);
        assert_eq!(b2, 6);

        // Forward from 6 jumps past entire paste marker to 26
        let f1 = find_word_forward(text, 6);
        assert_eq!(f1, 26);

        // Test atomic backspace in editor
        let mut editor = Editor::new();
        editor.set_text(text);
        editor.cursor_col = 26; // right after paste marker
        let kb = Keybindings::default_bindings();
        let _ = editor.handle_editor_key("backspace", &kb);
        assert_eq!(editor.text(), "alpha  omega");
        assert_eq!(editor.cursor_col, 6);
    }

    #[test]
    fn test_consecutive_backward_word_kills_accumulate_in_reading_order() {
        let mut editor = Editor::new();
        editor.set_text("one two");
        editor.cursor_col = 7;
        let kb = Keybindings::default_bindings();

        // Delete "two"
        let _ = editor.handle_editor_key("ctrl+w", &kb);
        assert_eq!(editor.kill_ring.peek(), Some("two"));

        // Delete " " then "one" without moving cursor in between
        let _ = editor.handle_editor_key("ctrl+w", &kb);
        // Accumulated in reading order: "one " + "two" = "one two"
        assert_eq!(editor.kill_ring.peek(), Some("one two"));

        editor.clear();
        let _ = editor.handle_editor_key("ctrl+y", &kb);
        assert_eq!(editor.text(), "one two");
    }

    #[test]
    fn test_delete_word_forward_keybinding() {
        let mut editor = Editor::new();
        editor.set_text("first second");
        editor.cursor_col = 0;
        let kb = Keybindings::default_bindings();

        // alt+d deletes "first" forward
        let _ = editor.handle_editor_key("alt+d", &kb);
        assert_eq!(editor.text(), " second");
        assert_eq!(editor.kill_ring.peek(), Some("first"));
    }

    #[test]
    fn test_autocomplete_page_up_page_down() {
        let mut editor = Editor::new();
        let items: Vec<SelectItem> = (0..10)
            .map(|i| SelectItem::new(format!("item_{i}"), format!("Item {i}")))
            .collect();
        editor.set_autocomplete(items);
        let kb = Keybindings::default_bindings();

        assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 0);

        let _ = editor.handle_editor_key("pagedown", &kb);
        assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 5);

        let _ = editor.handle_editor_key("pageup", &kb);
        assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 0);
    }

    #[test]
    fn plus_key_inserts_plus_character() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        let out = editor.handle_editor_key("+", &kb);
        assert!(matches!(out, EditorOutput::Changed(_)), "output: {out:?}");
        assert_eq!(editor.text(), "+");
    }

    #[test]
    fn enter_with_empty_autocomplete_does_not_submit() {
        let mut editor = Editor::new();
        editor.set_text("draft");
        editor.set_autocomplete(Vec::new());
        let kb = Keybindings::default_bindings();

        let out = editor.handle_editor_key("enter", &kb);
        assert!(!matches!(out, EditorOutput::Submit(_)), "output: {out:?}");
        assert!(editor.autocomplete.is_none());
    }

    #[test]
    fn history_recall_restores_in_progress_draft() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        editor.history.push("old entry".to_string());
        for c in "draft".chars() {
            editor.handle_editor_key(&c.to_string(), &kb);
        }
        assert_eq!(editor.text(), "draft");

        let _ = editor.handle_editor_key("up", &kb);
        assert_eq!(editor.text(), "old entry");

        let _ = editor.handle_editor_key("down", &kb);
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn typing_coalesces_word_chars_into_single_undo_and_caps_stack() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();

        for ch in "hello".chars() {
            editor.handle_editor_key(&ch.to_string(), &kb);
        }
        assert_eq!(editor.text(), "hello");
        assert_eq!(editor.undo_stack.len(), 1);

        editor.handle_editor_key(" ", &kb);
        for ch in "world".chars() {
            editor.handle_editor_key(&ch.to_string(), &kb);
        }
        assert_eq!(editor.text(), "hello world");
        assert_eq!(editor.undo_stack.len(), 3);

        assert!(editor.undo());
        assert_eq!(editor.text(), "hello ");

        for i in 0..(MAX_UNDO_SNAPSHOTS + 25) {
            editor.set_text(&format!("v{i}"));
        }
        assert_eq!(editor.undo_stack.len(), MAX_UNDO_SNAPSHOTS);
    }

    #[test]
    fn cr_and_crlf_line_endings_normalize_to_newlines() {
        let mut editor = Editor::new();
        editor.set_text("a\rb\r\nc");
        assert_eq!(editor.lines, vec!["a", "b", "c"]);
        assert_eq!(editor.text(), "a\nb\nc");

        editor.clear();
        editor.insert_text("one\rtwo\r\nthree");
        assert_eq!(editor.lines, vec!["one", "two", "three"]);
        assert_eq!(editor.text(), "one\ntwo\nthree");

        // Large CR-delimited paste collapses properly (>10 lines)
        editor.clear();
        let big_cr = (1..=12).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\r");
        editor.insert_text(&big_cr);
        assert!(editor.lines[0].contains("[paste #1 +12 lines]"));
        assert!(!editor.text().contains('\r'));

        // Yank with CR normalizes across lines
        editor.clear();
        editor.kill_ring.push("x\ry\r\nz", false, false);
        assert!(editor.yank());
        assert_eq!(editor.lines, vec!["x", "y", "z"]);
    }

    #[test]
    fn clear_wipes_undo_stack_so_secrets_cannot_be_resurrected() {
        let mut editor = Editor::new();
        editor.insert_text("/login openai sk-secret-token");
        assert!(!editor.undo_stack.is_empty());

        editor.clear();
        assert!(editor.undo_stack.is_empty());
        assert!(!editor.undo());
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn scrub_last_history_if_pops_only_when_predicate_matches() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();

        editor.set_text("normal prompt");
        let _ = editor.handle_editor_key("enter", &kb);
        editor.set_text("/login openai sk-secret");
        let _ = editor.handle_editor_key("enter", &kb);
        assert_eq!(editor.history.len(), 2);

        editor.scrub_last_history_if(|entry| entry.starts_with("/login "));
        assert_eq!(editor.history, vec!["normal prompt".to_string()]);

        // Predicate false -> preserves remaining entry
        editor.scrub_last_history_if(|entry| entry.starts_with("/login "));
        assert_eq!(editor.history, vec!["normal prompt".to_string()]);
    }

    #[test]
    fn render_with_options_strips_escape_and_bidi_sequences_preserving_cursor_and_paste_chip() {
        let theme = Theme::dark();
        let mut editor = Editor::new().with_prefix("> ");
        let big_paste = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        editor.insert_text(&big_paste);
        editor.insert_text(" \x1b]52;c;ZHVtbXk=\x07\x1b[31mred\x1b_Gevil\x1b\\\u{202e}tail");
        // Insert a second line (non-cursor row when cursor moves back to row 0, or keep row 0 non-cursor)
        editor.insert_text("\n\x1b]0;title\x07\x1b[32mnext\u{202e}line");
        // Place cursor on row 1 between "next" and "line"
        editor.cursor_row = 1;
        editor.cursor_col = editor.lines[1].chars().count() - 4;

        let rendered = editor.render_with_options(120, &theme, 10);
        let joined = rendered.join("\n");

        assert!(!joined.contains("\x1b]52;"), "OSC 52 leaked: {joined:?}");
        assert!(!joined.contains("\x1b]0;"), "OSC 0 leaked: {joined:?}");
        assert!(!joined.contains("\x1b[31m"), "CSI color leaked: {joined:?}");
        assert!(!joined.contains("\x1b[32m"), "CSI color leaked: {joined:?}");
        assert!(!joined.contains("\x1b_Gevil"), "APC leaked: {joined:?}");
        assert!(!joined.contains('\u{202e}'), "Bidi override leaked: {joined:?}");

        assert!(joined.contains(CURSOR_MARKER), "CURSOR_MARKER missing: {joined:?}");
        let expected_chip = theme.fg(&theme.accent, "[paste #1 +12 lines]");
        assert!(joined.contains(&expected_chip),
            "colorized paste chip missing: {joined:?}"
        );
        assert!(joined.contains("redtail"), "sanitized text missing: {joined:?}");
    }

    #[test]
    fn c1_ctrl_y_up_alt_y_three_line_yank_one_line_history_does_not_panic() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        editor.kill_ring.push("older", false, false);
        editor.kill_ring.push("line1\nline2\nline3", false, false);
        editor.history.push("single line history".to_string());

        // Ctrl+Y -> yanks 3 lines
        let out = editor.handle_editor_key("ctrl+y", &kb);
        assert!(matches!(out, EditorOutput::Changed(_)));
        assert_eq!(editor.lines.len(), 3);

        // Ctrl+P (HistoryPrev) jumps straight to 1-line history; Alt+Y must not panic or yank_pop
        let _ = editor.handle_editor_key("ctrl+p", &kb);
        assert_eq!(editor.text(), "single line history");
        let pop_out = editor.handle_editor_key("alt+y", &kb);
        assert_eq!(pop_out, EditorOutput::None);
        assert_eq!(editor.text(), "single line history");

        // Also test Ctrl+Y -> Up -> Up -> Up -> Alt+Y
        editor.clear();
        let _ = editor.handle_editor_key("ctrl+y", &kb);
        assert_eq!(editor.cursor_row, 2);
        let _ = editor.handle_editor_key("up", &kb);
        let _ = editor.handle_editor_key("up", &kb);
        let _ = editor.handle_editor_key("up", &kb);
        assert_eq!(editor.text(), "single line history");
        let pop_out2 = editor.handle_editor_key("alt+y", &kb);
        assert_eq!(pop_out2, EditorOutput::None);
        assert_eq!(editor.text(), "single line history");

        // Direct delete_yanked_text clamp when buffer has fewer lines than yank
        editor.clear();
        assert!(editor.yank());
        editor.lines = vec!["only".to_string()];
        editor.cursor_row = 0;
        editor.cursor_col = 4;
        assert!(editor.yank_pop());
    }

    #[test]
    fn c1_clear_keeps_paste_counter_monotonic() {
        let mut editor = Editor::new();
        let big1 = (1..=12).map(|i| format!("a{i}")).collect::<Vec<_>>().join("\n");
        let big2 = (1..=12).map(|i| format!("b{i}")).collect::<Vec<_>>().join("\n");
        editor.insert_text(&big1);
        assert!(editor.lines[0].contains("[paste #1 +12 lines]"));

        editor.clear();
        editor.insert_text(&big2);
        assert!(
            editor.lines[0].contains("[paste #2 +12 lines]"),
            "paste_counter must remain monotonic across clear(): {:?}",
            editor.lines
        );
    }

    #[test]
    fn c1_history_next_pushes_undo_and_preserves_undo_and_pastes() {
        let mut editor = Editor::new();
        let big = (1..=12).map(|i| format!("p{i}")).collect::<Vec<_>>().join("\n");
        editor.insert_text(&big);
        editor.history.push("hist1".to_string());

        editor.history_prev();
        assert_eq!(editor.text(), "hist1");
        let undo_before_next = editor.undo_stack.len();

        // Clear history_draft to exercise the fallback branch of history_next()
        editor.history_draft = None;
        editor.history_next();
        assert_eq!(editor.text(), "");
        assert_eq!(
            editor.undo_stack.len(),
            undo_before_next + 1,
            "history_next must push undo instead of clearing undo_stack"
        );
        assert!(editor.undo());
        assert_eq!(editor.text(), "hist1");
        assert!(editor.undo());
        assert_eq!(editor.text(), big, "pastes map must survive history_next");
    }

    #[test]
    fn c1_last_action_reset_on_edits_and_navigation() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        editor.kill_ring.push("a", false, false);
        editor.kill_ring.push("b", false, false);
        editor.history.push("h".to_string());

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.set_text("x");
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.insert_text("y");
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.replace_current_line_range(0, "z");
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.history_prev();
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.history_next();
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        let _ = editor.handle_editor_key("shift+enter", &kb);
        assert_eq!(editor.last_action, None);

        editor.yank();
        assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
        editor.set_autocomplete(vec![SelectItem::new("id", "label")]);
        let _ = editor.handle_editor_key("enter", &kb);
        assert_eq!(editor.last_action, None);
    }

    #[test]
    fn editor_noop_keys_skip_undo_and_changed_and_paste_marker_keeps_color() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        editor.set_text("abc");
        let undo_before = editor.undo_stack.len();
        assert_eq!(editor.handle_editor_key("up", &kb), EditorOutput::None);
        assert_eq!(editor.handle_editor_key("down", &kb), EditorOutput::None);
        assert_eq!(editor.handle_editor_key("ctrl+k", &kb), EditorOutput::None);
        editor.cursor_col = 0;
        assert_eq!(editor.handle_editor_key("ctrl+u", &kb), EditorOutput::None);
        assert_eq!(editor.undo_stack.len(), undo_before);

        // Non-numeric literal `[paste #foo]` stays uncolored; valid marker with cursor inside keeps accent color.
        let theme = Theme::dark();
        let lit = editor.colorize_paste_markers_with_theme("say [paste #foo]", &theme);
        assert_eq!(lit, "say [paste #foo]");
        let cur_in_marker = format!("[paste #1{}: 3 lines]", crate::tui::CURSOR_MARKER);
        let colored = editor.colorize_paste_markers_with_theme(&cur_in_marker, &theme);
        assert!(
            colored.contains(&theme.accent),
            "valid paste marker with cursor inside must remain colored: {colored:?}"
        );
    }

    #[test]
    fn submit_caps_history_at_max_entries() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();
        let total = MAX_HISTORY_ENTRIES + 25;
        for i in 0..total {
            editor.set_text(&format!("prompt-{i}"));
            let out = editor.handle_editor_key("enter", &kb);
            assert!(matches!(out, EditorOutput::Submit(_)));
        }
        assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(editor.history.first().map(String::as_str), Some("prompt-25"));
        assert_eq!(
            editor.history.last().map(String::as_str),
            Some(&*format!("prompt-{}", total - 1))
        );
        assert!(editor.history_idx.is_none());

        assert_eq!(
            editor.handle_editor_key("up", &kb),
            EditorOutput::Changed(format!("prompt-{}", total - 1))
        );
        assert_eq!(editor.text(), format!("prompt-{}", total - 1));
        assert_eq!(
            editor.handle_editor_key("down", &kb),
            EditorOutput::Changed(String::new())
        );
        assert_eq!(editor.text(), "");
        assert!(editor.history_idx.is_none());

        assert_eq!(
            editor.handle_editor_key("up", &kb),
            EditorOutput::Changed(format!("prompt-{}", total - 1))
        );
        let resubmitted = editor.handle_editor_key("enter", &kb);
        assert!(matches!(resubmitted, EditorOutput::Submit(_)));
        assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
        assert!(editor.history_idx.is_none());
    }

    #[test]
    fn strict_paste_marker_parser_and_delete_yanked_text_and_kill_ring_fifo() {
        // 1. Unclosed "[paste #x" before valid "[paste #1 +12 lines]" must not swallow real paste
        let mut editor = Editor::new();
        let big = (1..=12).map(|i| format!("row{i}")).collect::<Vec<_>>().join("\n");
        editor.insert_text("prefix [paste #x ");
        editor.insert_text(&big);
        assert!(editor.text().contains("row12"), "real paste skipped: {}", editor.text());

        // Arbitrary "[paste #1 note\nline2 arr[0]]" must NOT expand or delete atomically
        editor.set_text("prefix [paste #1 note\nline2 arr[0]]");
        assert!(editor.text().contains("[paste #1 note"), "{}", editor.text());
        assert!(find_paste_markers("a [paste #1 random] b").is_empty());

        // 2. delete_yanked_text when buffer has fewer lines than yank must NOT delete below cursor_row
        let mut e2 = Editor::new();
        e2.kill_ring.push("a\nb\nc", false, false);
        e2.lines = vec!["only".to_string(), "keep_below".to_string()];
        e2.cursor_row = 0;
        e2.cursor_col = 4;
        e2.delete_yanked_text();
        assert_eq!(e2.lines, vec!["onl".to_string(), "keep_below".to_string()]);

        // 3. KillRing rotate() then push() over max_entries evicts oldest, not newest
        let mut kr = KillRing::new(3);
        kr.push("oldest", false, false);
        kr.push("middle", false, false);
        kr.push("newest", false, false);
        kr.rotate();
        assert_eq!(kr.peek(), Some("middle"));
        kr.push("brand_new", false, false);
        assert_eq!(kr.peek(), Some("brand_new"));
        kr.rotate();
        assert_eq!(kr.peek(), Some("newest"), "newest must not have been evicted");
    }

    #[test]
    fn editor_input_controls_graphemes_atomic_cursor_autocomplete_and_render_edge_cases() {
        let mut editor = Editor::new();
        let kb = Keybindings::default_bindings();

        // Reject raw control chars; accept multi-codepoint graphemes (VS16, ZWJ, NFD)
        for ctrl in ["\x1b", "\x00", "\r", "\x7f"] {
            assert_eq!(editor.handle_editor_key(ctrl, &kb), EditorOutput::None);
        }
        assert_eq!(editor.text(), "");
        for g in ["❤️", "e\u{0301}", "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"] {
            assert!(matches!(editor.handle_editor_key(g, &kb), EditorOutput::Changed(_)));
        }
        assert_eq!(editor.text(), "❤️e\u{0301}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");

        // CursorLeft / CursorRight jump over atomic paste markers
        editor.clear();
        let big = (1..=12).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
        editor.insert_text("a ");
        editor.insert_text(&big);
        editor.insert_text(" b");
        let end_col = editor.cursor_col;
        let _ = editor.handle_editor_key("left", &kb); // before 'b'
        let _ = editor.handle_editor_key("left", &kb); // before ' ' -> at end of marker
        let _ = editor.handle_editor_key("left", &kb); // jumps to start of marker (col 2)
        assert_eq!(editor.cursor_col, 2);
        let _ = editor.handle_editor_key("right", &kb); // jumps back past entire marker
        assert_eq!(editor.cursor_col, end_col - 2);

        // Component::handle_key returns true for navigation/autocomplete and "return" accepts autocomplete
        assert!(editor.handle_key("left"));
        editor.set_text("check @ma");
        editor.set_autocomplete_replacing(vec![SelectItem::new("@main.rs", "main.rs")], 6);
        assert!(editor.handle_key("down"));
        let ac_out = editor.handle_editor_key("return", &kb);
        assert_eq!(ac_out, EditorOutput::Changed("check @main.rs".to_string()));
        assert!(editor.autocomplete.is_none());

        // Moving cursor before replace_start clears autocomplete
        editor.set_autocomplete_replacing(vec![SelectItem::new("@main.rs", "main.rs")], 6);
        let _ = editor.handle_editor_key("home", &kb);
        assert!(editor.autocomplete.is_none());

        // undo() resets history_idx; render_with_options handles width==0 and sanitizes prefix
        editor.history.push("hist1".to_string());
        let _ = editor.handle_editor_key("up", &kb);
        assert!(editor.history_idx.is_some());
        assert!(editor.undo());
        assert!(editor.history_idx.is_none());

        let dirty_ed = Editor::new().with_prefix("\x1b]0;pwn\x07mehh> ");
        assert!(dirty_ed.render_with_options(0, &Theme::dark(), 5).is_empty());
        let lines = dirty_ed.render_with_options(40, &Theme::dark(), 5);
        assert!(!lines.join("\n").contains("\x1b]0;"));

        // OOB cursor_row and max_lines = usize::MAX - 1 must not overflow or panic
        let mut oob_ed = Editor::new();
        oob_ed.lines = vec!["a".into(), "b".into(), "c".into()];
        oob_ed.cursor_row = 99;
        assert!(!oob_ed.render_with_options(20, &Theme::dark(), usize::MAX - 1).is_empty());
        assert!(!oob_ed.render_with_options(20, &Theme::dark(), 2).is_empty());

        // Ctrl+P (HistoryPrev) clears open autocomplete on row 0
        let mut ac_hist_ed = Editor::new();
        ac_hist_ed.history.push("recalled".to_string());
        ac_hist_ed.set_text("@fi");
        ac_hist_ed.set_autocomplete_replacing(vec![SelectItem::new("@file.rs", "file.rs")], 0);
        let _ = ac_hist_ed.handle_editor_key("ctrl+p", &kb);
        assert_eq!(ac_hist_ed.text(), "recalled");
        assert!(ac_hist_ed.autocomplete.is_none());

        // Enter submits on the first press when selected autocomplete id already matches buffer
        let mut exact_ed = Editor::new();
        exact_ed.set_text("/connect openai");
        exact_ed.set_autocomplete_replacing(
            vec![
                SelectItem::new("openai", "openai"),
                SelectItem::new("openai-codex", "openai-codex"),
            ],
            9,
        );
        let first_enter = exact_ed.handle_editor_key("enter", &kb);
        assert_eq!(first_enter, EditorOutput::Submit("/connect openai".to_string()));
        assert!(exact_ed.autocomplete.is_none());

        // Grapheme-aware Left/Right/Backspace/Delete for ZWJ emoji, variation selector, and NFD
        let mut g_ed = Editor::new();
        assert_eq!(g_ed.handle_editor_key_action("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", &kb), EditorKeyAction::Changed);
        assert_eq!(g_ed.handle_editor_key_action("❤️", &kb), EditorKeyAction::Changed);
        assert_eq!(g_ed.handle_editor_key_action("e\u{0301}", &kb), EditorKeyAction::Changed);
        let end_c = g_ed.cursor_col;
        let _ = g_ed.handle_editor_key_action("left", &kb); // skips whole NFD e\u{0301}
        assert_eq!(g_ed.cursor_col, end_c - 2);
        let _ = g_ed.handle_editor_key_action("left", &kb); // skips whole ❤️
        assert_eq!(g_ed.cursor_col, end_c - 4);
        let rendered_mid = g_ed.render_with_options(40, &Theme::dark(), 5).join("\n");
        assert!(
            rendered_mid.contains(&format!("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}{CURSOR_MARKER}❤️")),
            "cursor split multi-codepoint grapheme: {rendered_mid:?}"
        );
        let _ = g_ed.handle_editor_key_action("right", &kb);
        assert_eq!(g_ed.cursor_col, end_c - 2);
        assert_eq!(g_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
        assert_eq!(g_ed.text(), "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}e\u{0301}");
        assert_eq!(g_ed.handle_editor_key_action("delete", &kb), EditorKeyAction::Changed);
        assert_eq!(g_ed.text(), "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
        assert_eq!(g_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
        assert_eq!(g_ed.text(), "");
        // Backspace/Delete with OOB cursor_col or empty buffer
        let mut noop_ed = Editor::new();
        noop_ed.lines = vec!["hi".into()];
        noop_ed.cursor_col = 99;
        assert_eq!(noop_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
        assert_eq!(noop_ed.text(), "h");

        // OOB cursor_row still renders CURSOR_MARKER on clamped row
        let mut oob_cursor = Editor::new();
        oob_cursor.lines = vec!["a".into(), "b".into()];
        oob_cursor.cursor_row = 99;
        let oob_rendered = oob_cursor.render_with_options(20, &Theme::dark(), 5);
        assert!(
            oob_rendered.iter().any(|l| l.contains(CURSOR_MARKER)),
            "OOB cursor_row dropped CURSOR_MARKER: {oob_rendered:?}"
        );

        // Rebound Submit with already_exact submits via custom Submit binding & ignores rebound "enter"
        let mut custom_kb = Keybindings::default_bindings();
        custom_kb.apply_overrides([
            (TuiAction::Submit, vec!["ctrl+enter".into()]),
            (TuiAction::Newline, vec!["enter".into()]),
        ]);
        let mut rebind_ed = Editor::new();
        rebind_ed.set_text("/connect openai");
        rebind_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
        assert_eq!(
            rebind_ed.handle_editor_key_action("ctrl+enter", &custom_kb),
            EditorKeyAction::Submit("/connect openai".to_string())
        );
        rebind_ed.set_text("/connect op");
        rebind_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
        assert_eq!(
            rebind_ed.handle_editor_key_action("enter", &custom_kb),
            EditorKeyAction::Changed
        );
        assert_eq!(rebind_ed.text(), "/connect openai");

        // OOB cursor_col on non-ASCII line clamps before CursorLeft (matching ASCII)
        let mut oob_left = Editor::new();
        oob_left.lines = vec!["éé".into()];
        oob_left.cursor_col = 99;
        let _ = oob_left.handle_editor_key_action("left", &kb);
        assert_eq!(oob_left.cursor_col, 1);
    }

    #[test]
    fn cursor_up_down_respects_vietnamese_nfd_graphemes_and_cjk_display_columns() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new();
        // NFD Vietnamese: "tie\u{0302}\u{0301}ng" = t + i + e\u{0302}\u{0301} + n + g
        // Line 0: wide CJK "日本語abc" (display widths: 日(2) 本(2) 語(2) a(1) b(1) c(1))
        // Line 1: "x"
        // Line 2: "tie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t"
        ed.set_text("日本語abc\nx\ntie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t");
        ed.cursor_row = 0;
        // Start right after "日本語" (char_col = 3, display col = 6)
        ed.cursor_col = 3;

        // Down into short line "x" clamps to end (1), preserving preferred_display_col (6)
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!(ed.cursor_row, 1);
        assert_eq!(ed.cursor_col, 1);

        // Down into NFD Vietnamese line restores display col 6 -> "tie\u{0302}\u{0301}ng " -> grapheme boundary!
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!(ed.cursor_row, 2);
        let line2 = &ed.lines[2];
        // Must NEVER land inside combining marks e+\u{0302}+\u{0301}
        let is_boundary = unicode_segmentation::UnicodeSegmentation::grapheme_indices(line2.as_str(), true)
            .map(|(byte_idx, _)| line2[..byte_idx].chars().count())
            .chain(std::iter::once(line2.chars().count()))
            .any(|c| c == ed.cursor_col);
        assert!(
            is_boundary,
            "cursor_col {} landed mid-grapheme on {:?}",
            ed.cursor_col,
            line2
        );
        // "t"(1) "i"(1) "e\u{0302}\u{0301}"(1) "n"(1) "g"(1) " "(1) => 6 columns => char_col 8
        assert_eq!(ed.cursor_col, 8);

        // Up twice back to line 0 restores char_col 3 (display col 6 after "日本語")
        let _ = ed.handle_editor_key_action("up", &kb);
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.cursor_row, 0);
        assert_eq!(ed.cursor_col, 3);
    }

    #[test]
    fn cursor_up_down_navigates_soft_wrapped_rows_within_long_line() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new().with_prefix("> ");
        ed.history.push("older-history".to_string());
        ed.set_text("abcdefghij1234567890");
        // Render at width 12 (prefix "> " takes 2 cols => 10 cols per row => 2 visual rows)
        let _ = ed.render_with_options(12, &Theme::dark(), 5);
        assert_eq!(ed.cursor_row, 0);
        assert_eq!(ed.cursor_col, 20);

        // Up must move from row 1 col 10 -> row 0 col 10 inside the SAME logical line (NOT history)
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.text(), "abcdefghij1234567890");
        assert_eq!(ed.cursor_row, 0);
        assert!(
            ed.cursor_col <= 10,
            "expected Up to move onto first visual wrapped row, got col {}",
            ed.cursor_col
        );

        // Down must move back to the second visual wrapped row of logical row 0
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!(ed.cursor_row, 0);
        assert!(
            ed.cursor_col >= 10,
            "expected Down to move back onto second visual wrapped row, got col {}",
            ed.cursor_col
        );
    }

    #[test]
    fn interrupt_clear_preserves_undo_snapshot_for_ctrl_z_recovery() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new();
        for ch in "important draft".chars() {
            let s = ch.to_string();
            let _ = ed.handle_editor_key_action(&s, &kb);
        }
        assert_eq!(ed.text(), "important draft");

        // Esc / Interrupt clears the draft...
        let _ = ed.handle_editor_key_action("escape", &kb);
        assert_eq!(ed.text(), "");

        // ...and Ctrl+Z must recover it cleanly.
        let _ = ed.handle_editor_key_action("ctrl+z", &kb);
        assert_eq!(ed.text(), "important draft");
    }

    #[test]
    fn ctrl_r_history_search_filters_and_accepts_previous_prompt() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new();
        ed.set_history(vec![
            "cargo test -p mehh-tui".to_string(),
            "git diff main".to_string(),
            "cargo clippy --no-deps".to_string(),
        ]);
        ed.set_text("current draft");

        let _ = ed.handle_editor_key_action("ctrl+r", &kb);
        for ch in "diff".chars() {
            let s = ch.to_string();
            let _ = ed.handle_editor_key_action(&s, &kb);
        }
        let rendered = ed.render_with_options(80, &Theme::dark(), 5).join("\n");
        assert!(rendered.contains("reverse-i-search"), "{rendered}");
        assert!(rendered.contains("git diff main"), "{rendered}");

        // Esc cancels reverse search and restores original draft
        let _ = ed.handle_editor_key_action("escape", &kb);
        assert_eq!(ed.text(), "current draft");

        // Ctrl+R + filter + Enter accepts matched command into buffer
        let _ = ed.handle_editor_key_action("ctrl+r", &kb);
        for ch in "clippy".chars() {
            let s = ch.to_string();
            let _ = ed.handle_editor_key_action(&s, &kb);
        }
        let _ = ed.handle_editor_key_action("enter", &kb);
        assert_eq!(ed.text(), "cargo clippy --no-deps");
    }

    #[test]
    fn word_wrapped_cursor_up_down_and_paste_undo_after_interrupt() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new().with_prefix("> ");
        ed.history.push("older-history".to_string());
        // At width 12 with "> " (2 cols), wrap_text_with_ansi renders row 0 as "> hello"
        // and continuation row 1 as "world foo" (width 12).
        ed.set_text("hello world foo");
        let rendered = ed.render_with_options(12, &Theme::dark(), 5);
        assert_eq!(rendered.len(), 2, "expected 2 rendered rows: {rendered:?}");
        // Cursor is at end of "world foo" (col 15); pressing Up must stay on logical row 0, visual row 0 ("hello")!
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.text(), "hello world foo");
        assert_eq!(ed.cursor_row, 0);
        assert!(
            ed.cursor_col <= 6,
            "expected Up from 'world foo' to land on first wrapped row 'hello', got col {}",
            ed.cursor_col
        );

        // Long paste > 10 lines creates collapsed marker; Esc clears; Ctrl+Z must keep paste payload intact!
        let mut paste_ed = Editor::new();
        let long_paste = (0..12).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        paste_ed.insert_text(&long_paste);
        assert!(paste_ed.lines[0].contains("[paste #"));
        let _ = paste_ed.handle_editor_key_action("escape", &kb);
        assert_eq!(paste_ed.text(), "");
        let _ = paste_ed.handle_editor_key_action("ctrl+z", &kb);
        assert_eq!(
            paste_ed.handle_editor_key_action("enter", &kb),
            EditorKeyAction::Submit(long_paste)
        );
    }

    #[test]
    fn matching_history_entry_case_insensitive_offset_and_unicode() {
        let mut ed = Editor::new();
        assert_eq!(ed.matching_history_entry("", 0), None);
        assert_eq!(ed.matching_history_entry("cargo", 0), None);

        ed.set_history(vec![
            "cargo test -p mehh-tui".to_string(),
            "git diff main".to_string(),
            "cargo clippy --no-deps".to_string(),
            "g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t".to_string(),
        ]);

        // Empty query cycles newest-to-oldest modulo history len
        assert_eq!(
            ed.matching_history_entry("", 0),
            Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
        );
        assert_eq!(
            ed.matching_history_entry("", 1),
            Some("cargo clippy --no-deps")
        );
        assert_eq!(ed.matching_history_entry("", 3), Some("cargo test -p mehh-tui"));
        assert_eq!(
            ed.matching_history_entry("", 4),
            Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
        );

        // ASCII case-insensitive match with cyclic match_offset
        assert_eq!(
            ed.matching_history_entry("CARGO", 0),
            Some("cargo clippy --no-deps")
        );
        assert_eq!(
            ed.matching_history_entry("CARGO", 1),
            Some("cargo test -p mehh-tui")
        );
        assert_eq!(
            ed.matching_history_entry("CARGO", 2),
            Some("cargo clippy --no-deps")
        );
        assert_eq!(
            ed.matching_history_entry("CLIPPY", 0),
            Some("cargo clippy --no-deps")
        );
        assert_eq!(ed.matching_history_entry("missing-cmd", 0), None);

        // Non-ASCII Unicode case-insensitive match
        assert_eq!(
            ed.matching_history_entry("TI\u{1EBE}NG", 0),
            Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
        );
    }

    #[test]
    fn visual_wrap_chunks_handles_vietnamese_nfd_and_wide_cjk() {
        let nfd = "tie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t";
        assert_eq!(visual_wrap_chunks(nfd, 2, 10), vec![(0, 8, 2), (8, 14, 0)]);

        let mixed_long = "tie\u{0302}\u{0301}ng\u{65e5}\u{672c}\u{8a9e}";
        assert_eq!(visual_wrap_chunks(mixed_long, 0, 8), vec![(0, 8, 0), (8, 10, 0)]);
    }

    #[test]
    fn visual_wrap_chunks_matches_wrap_text_with_ansi_for_cjk_and_long_word_after_prefix() {
        let slice_chunks = |text: &str, chunks: &[(usize, usize, usize)]| -> Vec<String> {
            chunks
                .iter()
                .map(|&(start, end, _)| text.chars().skip(start).take(end - start).collect())
                .collect()
        };

        // Prefix width 2, total width 10: overflowing a prefix-only row must drop that row
        // instead of emitting an empty (0, 0, _) chunk, matching wrap_text_with_ansi.
        for line in ["https://example.com/path", "abcdefghi"] {
            let chunks = visual_wrap_chunks(line, 2, 10);
            assert!(!chunks.is_empty(), "no chunks for {line:?}");
            assert_eq!(chunks[0].2, 0, "prefix-only row must be dropped: {chunks:?}");
            assert!(
                chunks.iter().all(|&(start, end, _)| end > start),
                "non-empty line emitted an empty chunk: {chunks:?}"
            );
            let prefixed = format!("  {line}");
            assert_eq!(
                slice_chunks(line, &chunks),
                wrap_text_with_ansi(&prefixed, 10),
                "chunks for {line:?} must match wrap_text_with_ansi"
            );
        }

        // ASCII + CJK tokenization must split CJK graphemes identically to ANSI wrapping.
        let mixed = "abc日本語テストdef";
        let chunks = visual_wrap_chunks(mixed, 0, 8);
        assert!(
            chunks.iter().all(|&(start, end, _)| end > start),
            "non-empty line emitted an empty chunk: {chunks:?}"
        );
        assert_eq!(
            slice_chunks(mixed, &chunks),
            wrap_text_with_ansi(mixed, 8),
            "CJK chunks must match wrap_text_with_ansi: {chunks:?}"
        );

        // Long first token after a prefix at width 12: the prefix-only row is
        // dropped and the word breaks at full width.
        let alphabet = "abcdefghijklmnopqrstuvwxyz";
        let chunks = visual_wrap_chunks(alphabet, 2, 12);
        assert_eq!(chunks, vec![(0, 12, 0), (12, 24, 0), (24, 26, 0)]);
        assert_eq!(
            slice_chunks(alphabet, &chunks),
            wrap_text_with_ansi(&format!("  {alphabet}"), 12),
            "long-first-token chunks must match wrap_text_with_ansi: {chunks:?}"
        );
    }

    #[test]
    fn up_key_from_wrapped_long_url_after_prefix_escapes_to_previous_line_and_history() {
        let kb = Keybindings::default_bindings();
        let url = "https://example.com/very/long/path";
        let mut ed = Editor::new().with_prefix("> ");
        ed.set_history(vec!["from-history".to_string()]);
        ed.lines = vec!["first".to_string(), url.to_string()];
        ed.cursor_row = 1;
        ed.cursor_col = 12;
        let _ = ed.render_with_options(12, &Theme::dark(), 5);
        assert_eq!(
            visual_wrap_chunks(url, 2, 12),
            vec![(0, 12, 0), (12, 24, 0), (24, 34, 0)]
        );

        // Visual row 1 (second wrapped row) -> row 0 char 0 -> previous logical line.
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.cursor_row, 1);
        assert_eq!(ed.cursor_col, 0);
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.cursor_row, 0, "wrapped URL row must escape to previous line");
        assert_eq!(ed.cursor_col, 0);

        // Up from the first line continues into history.
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!(ed.history_idx, Some(0));
        assert_eq!(ed.text(), "from-history");
    }

    #[test]
    fn down_key_walks_wrapped_url_rows_and_clamps_at_last_row() {
        let kb = Keybindings::default_bindings();
        let url = "https://example.com/very/long/path";
        let mut ed = Editor::new().with_prefix("> ");
        ed.lines = vec![url.to_string()];
        ed.cursor_row = 0;
        ed.cursor_col = 0;
        let _ = ed.render_with_options(12, &Theme::dark(), 5);
        assert_eq!(
            visual_wrap_chunks(url, 2, 12),
            vec![(0, 12, 0), (12, 24, 0), (24, 34, 0)]
        );

        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 12));
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 24));
        // Already on the last visual row with no next line: Down stays put.
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 24));

        // Up is the exact inverse of the walk down.
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 12));
        let _ = ed.handle_editor_key_action("up", &kb);
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 0));
    }

    #[test]
    fn ctrl_r_accept_resets_history_idx_and_history_draft() {
        let kb = Keybindings::default_bindings();
        let mut ed = Editor::new();
        ed.set_history(vec!["older".to_string(), "newer".to_string()]);
        let _ = ed.handle_editor_key_action("up", &kb);
        assert!(ed.history_idx.is_some());
        assert!(ed.history_draft.is_some());
        assert_eq!(ed.text(), "newer");

        let _ = ed.handle_editor_key_action("ctrl+r", &kb);
        assert!(ed.in_history_search());
        let _ = ed.handle_editor_key_action("enter", &kb);
        assert!(!ed.in_history_search());
        assert_eq!(ed.text(), "newer");
        assert!(
            ed.history_idx.is_none(),
            "accepting Ctrl+R must clear history_idx"
        );
        assert!(
            ed.history_draft.is_none(),
            "accepting Ctrl+R must clear history_draft"
        );

        // Down must not resurrect the stale pre-history-search draft.
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!(ed.text(), "newer");

        // Tab acceptance follows the same cleanup path.
        let _ = ed.handle_editor_key_action("up", &kb);
        let _ = ed.handle_editor_key_action("ctrl+r", &kb);
        let _ = ed.handle_editor_key_action("tab", &kb);
        assert!(ed.history_idx.is_none());
        assert!(ed.history_draft.is_none());
        let _ = ed.handle_editor_key_action("down", &kb);
        assert_eq!(ed.text(), "newer");
    }

    #[test]
    fn decomposed_editor_key_helpers_preserve_contract() {
        let kb = Keybindings::default_bindings();

        // 1. handle_history_search_key: None when inactive + non-trigger, Some when active
        let mut hs_ed = Editor::new();
        hs_ed.set_history(vec!["cargo test".to_string()]);
        assert_eq!(
            hs_ed.handle_history_search_key("a", kb.action_mask("a")),
            None
        );
        assert_eq!(
            hs_ed.handle_history_search_key("ctrl+r", kb.action_mask("ctrl+r")),
            Some((EditorKeyResult::HandledNoChange, None))
        );
        assert!(hs_ed.in_history_search());
        assert_eq!(
            hs_ed.handle_history_search_key("enter", kb.action_mask("enter")),
            Some((EditorKeyResult::Changed, None))
        );
        assert_eq!(hs_ed.text(), "cargo test");

        // 2. handle_autocomplete_key: returns None on already_exact after clearing autocomplete
        let mut ac_ed = Editor::new();
        ac_ed.set_text("/connect openai");
        ac_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
        assert_eq!(
            ac_ed.handle_autocomplete_key("enter", kb.action_mask("enter")),
            None
        );
        assert!(ac_ed.autocomplete.is_none());

        // Non-exact autocomplete returns Some(Changed) on accept, Some(HandledNoChange) on move/esc
        ac_ed.set_text("/connect op");
        ac_ed.set_autocomplete_replacing(
            vec![
                SelectItem::new("openai", "openai"),
                SelectItem::new("openai-codex", "openai-codex"),
            ],
            9,
        );
        assert_eq!(
            ac_ed.handle_autocomplete_key("down", kb.action_mask("down")),
            Some((EditorKeyResult::HandledNoChange, None))
        );
        assert_eq!(
            ac_ed.handle_autocomplete_key("tab", kb.action_mask("tab")),
            Some((EditorKeyResult::Changed, None))
        );
        assert_eq!(ac_ed.text(), "/connect openai-codex");
        assert_eq!(
            ac_ed.handle_autocomplete_key("down", kb.action_mask("down")),
            None
        );

        // 3. handle_cursor_navigation_key
        let mut nav_ed = Editor::new();
        nav_ed.set_text("hello world");
        assert_eq!(
            nav_ed.handle_cursor_navigation_key(kb.action_mask("a")),
            None
        );
        assert_eq!(
            nav_ed.handle_cursor_navigation_key(kb.action_mask("home")),
            Some((EditorKeyResult::HandledNoChange, None))
        );
        assert_eq!(nav_ed.cursor_col, 0);

        // 4. handle_edit_and_kill_ring_key
        let mut edit_ed = Editor::new();
        edit_ed.set_text("hello world");
        assert_eq!(
            edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("a")),
            None
        );
        assert_eq!(
            edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("ctrl+u")),
            Some((EditorKeyResult::Changed, None))
        );
        assert_eq!(edit_ed.text(), "");
        assert_eq!(
            edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("ctrl+y")),
            Some((EditorKeyResult::Changed, None))
        );
        assert_eq!(edit_ed.text(), "hello world");
    }

    #[test]
    #[ignore]
    fn cleanup_measure_editor_render() {
        use std::hint::black_box;
        use std::time::Instant;

        let unit = "Vie\u{0323}\u{0302}t \u{6F22}\u{5B57} \u{1F469}\u{200D}\u{1F4BB} cafe\u{0301} ";
        let mut text = String::new();
        while text.chars().count() < 10_000 {
            text.push_str(unit);
        }
        let text: String = text.chars().take(10_000).collect();

        let mut editor = Editor::new().with_prefix("> ");
        editor.set_text(&text);
        let theme = Theme::dark();

        for _ in 0..3 {
            let rows = editor.render_with_options(black_box(80), &theme, 40);
            black_box(rows.len());
        }
        let mut samples = Vec::with_capacity(20);
        let mut row_count = 0usize;
        for _ in 0..20 {
            let start = Instant::now();
            let rows = editor.render_with_options(black_box(80), &theme, 40);
            let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
            row_count = black_box(rows.len());
            samples.push(elapsed);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = (samples[9] + samples[10]) / 2.0;
        let p95 = samples[18];
        println!(
            "CLEANUP_MEASURE editor case=10k_mixed_w80 chars={} rows={row_count} median_us={median:.2} p95_us={p95:.2} samples={samples:?}",
            text.chars().count()
        );
    }

    #[test]
    fn cleanup_history_cursor_visible() {
        let theme = Theme::dark();
        let kb = Keybindings::default_bindings();
        let query = "Vie\u{0323}\u{0302}t_cafe\u{0301}_history_query_long_nfd";
        for with_match in [false, true] {
            let mut ed = Editor::new().with_prefix("> ");
            if with_match {
                ed.set_history(vec![format!("{query} matched entry")]);
            }
            let _ = ed.handle_editor_key_action("ctrl+r", &kb);
            for ch in query.chars() {
                let s = ch.to_string();
                let _ = ed.handle_editor_key_action(&s, &kb);
            }
            assert!(
                ed.render_with_options(0, &theme, 1).is_empty(),
                "width 0 must return empty"
            );
            for max_lines in [1usize, 2usize] {
                let rows = ed.render_with_options(8, &theme, max_lines);
                assert!(rows.len() <= max_lines);
                assert_eq!(
                    rows.concat().matches(CURSOR_MARKER).count(),
                    1,
                    "with_match={with_match} max_lines={max_lines}: cursor marker must appear once"
                );
            }
        }
    }
}

use super::{
    char_col_for_display_col, chunk_index_for_char_col, display_col_in_chunk, find_paste_markers,
    next_grapheme_char_col, prev_grapheme_char_col, visual_wrap_chunks, Editor, EditorKeyResult,
    EditorLastAction, VisualWrapChunk,
};
use crate::keys::TuiAction;

fn cursor_col_for_chunk(
    line: &str,
    chunk: VisualWrapChunk,
    target_screen_x: usize,
    is_last: bool,
) -> usize {
    let (start, end, indent) = chunk;
    let target_local = target_screen_x.saturating_sub(indent);
    let raw_target = char_col_for_display_col(line, start, end, target_local);
    let mut col = if !is_last && raw_target >= end && end > start {
        prev_grapheme_char_col(line, end)
    } else {
        raw_target
    };
    // Keep paste markers `[paste #N +L lines]` atomic on vertical moves.
    if let Some(m) = find_paste_markers(line)
        .into_iter()
        .find(|m| col > m.start_col && col < m.end_col)
    {
        let start_in = m.start_col >= start;
        let end_in = m.end_col <= end && (is_last || m.end_col < end);
        col = match (start_in, end_in) {
            (true, true) => {
                if col - m.start_col <= m.end_col - col {
                    m.start_col
                } else {
                    m.end_col
                }
            }
            (true, false) => m.start_col,
            (false, true) => m.end_col,
            (false, false) => m.start_col,
        };
    }
    col
}

impl Editor {
    pub(super) fn vertical_cursor_context(
        &mut self,
    ) -> (usize, usize, Vec<VisualWrapChunk>, usize, usize) {
        let (prefix_w, total_w) = self.visual_wrap_params();
        self.cursor_row = self.cursor_row.min(self.lines.len().saturating_sub(1));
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

    pub(super) fn handle_cursor_navigation_key(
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
                self.cursor_col = cursor_col_for_chunk(
                    line,
                    chunks[cur_chunk_idx - 1],
                    target_screen_x,
                    false,
                );
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row > 0 {
                self.cursor_row -= 1;
                let prev_line = &self.lines[self.cursor_row];
                let prev_chunks = visual_wrap_chunks(prev_line, prefix_w, total_w);
                let last_chunk = prev_chunks.last().copied().unwrap_or((0, 0, 0));
                self.cursor_col =
                    cursor_col_for_chunk(prev_line, last_chunk, target_screen_x, true);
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
                let is_last = next_idx + 1 == chunks.len();
                self.cursor_col =
                    cursor_col_for_chunk(line, chunks[next_idx], target_screen_x, is_last);
                self.sync_autocomplete_after_cursor_move();
                return Some((EditorKeyResult::HandledNoChange, None));
            } else if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                let next_line = &self.lines[self.cursor_row];
                let next_chunks = visual_wrap_chunks(next_line, prefix_w, total_w);
                let first_chunk = next_chunks.first().copied().unwrap_or((0, 0, 0));
                let is_last = next_chunks.len() <= 1;
                self.cursor_col =
                    cursor_col_for_chunk(next_line, first_chunk, target_screen_x, is_last);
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
}

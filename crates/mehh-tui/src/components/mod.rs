mod filter_cache;
pub mod basic;
pub mod editor;
pub mod markdown;
pub mod settings_list;

pub use basic::{
    BorderStyle, BorderedBox, Loader, RawLines, SelectItem, SelectList, Spacer, Text,
    BRAILLE_FRAMES,
};
pub use editor::{
    find_paste_markers, find_word_backward, find_word_forward, is_insertable_key_text,
    is_punctuation_char, Editor, EditorKeyAction, EditorLastAction, EditorOutput, KillRing,
    PasteMarkerSpan,
};
pub use markdown::{render_markdown, MarkdownView};
pub use settings_list::{SettingItem, SettingsList, SettingsListRowMap};

/// Computes centered viewport `(start, end)` bounds for `selected` within `total` items.
pub(crate) fn visible_bounds(selected: usize, max_visible: usize, total: usize) -> (usize, usize) {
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

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Map a crossterm `KeyEvent` into a canonical lowercase key identifier string.
/// E.g. `"ctrl+c"`, `"shift+enter"`, `"alt+left"`, `"enter"`, `"escape"`,
/// `"backspace"`, `"delete"`, `"tab"`, `"backtab"`, `"up"`, `"down"`,
/// `"left"`, `"right"`, `"home"`, `"end"`, `"pageup"`, `"pagedown"`.
pub fn normalize_crossterm_key(event: KeyEvent) -> Option<String> {
    if event.kind == KeyEventKind::Release {
        return None;
    }

    let has_ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let has_alt = event.modifiers.contains(KeyModifiers::ALT);
    let has_shift = event.modifiers.contains(KeyModifiers::SHIFT);
    let has_super = event.modifiers.contains(KeyModifiers::SUPER);

    let make_mod_str = |base: &str, emit_shift: bool| -> String {
        if !has_ctrl && !has_alt && !emit_shift && !has_super {
            return base.to_string();
        }
        let mut out = String::with_capacity(16 + base.len());
        if has_ctrl {
            out.push_str("ctrl+");
        }
        if has_alt {
            out.push_str("alt+");
        }
        if emit_shift {
            out.push_str("shift+");
        }
        if has_super {
            out.push_str("super+");
        }
        out.push_str(base);
        out
    };

    match event.code {
        KeyCode::Char(c) => {
            if cfg!(windows)
                && has_ctrl
                && has_alt
                && !has_super
                && !c.is_control()
                && !c.is_ascii_alphabetic()
                && c != ' '
            {
                Some(c.to_string())
            } else if has_ctrl || has_alt || has_super {
                if c == ' ' {
                    Some(make_mod_str("space", has_shift))
                } else {
                    let mut buf = [0u8; 4];
                    let lower = c.to_ascii_lowercase().encode_utf8(&mut buf);
                    Some(make_mod_str(lower, has_shift || c.is_ascii_uppercase()))
                }
            } else {
                Some(c.to_string())
            }
        }
        KeyCode::Enter => Some(make_mod_str("enter", has_shift)),
        KeyCode::Tab => Some(if has_shift {
            make_mod_str("backtab", false)
        } else {
            make_mod_str("tab", false)
        }),
        KeyCode::BackTab => Some(make_mod_str("backtab", false)),
        KeyCode::Esc => Some(make_mod_str("escape", has_shift)),
        KeyCode::Backspace => Some(make_mod_str("backspace", has_shift)),
        KeyCode::Delete => Some(make_mod_str("delete", has_shift)),
        KeyCode::Insert => Some(make_mod_str("insert", has_shift)),
        KeyCode::Left => Some(make_mod_str("left", has_shift)),
        KeyCode::Right => Some(make_mod_str("right", has_shift)),
        KeyCode::Up => Some(make_mod_str("up", has_shift)),
        KeyCode::Down => Some(make_mod_str("down", has_shift)),
        KeyCode::Home => Some(make_mod_str("home", has_shift)),
        KeyCode::End => Some(make_mod_str("end", has_shift)),
        KeyCode::PageUp => Some(make_mod_str("pageup", has_shift)),
        KeyCode::PageDown => Some(make_mod_str("pagedown", has_shift)),
        KeyCode::F(n) => {
            let f = format!("f{n}");
            Some(make_mod_str(&f, has_shift))
        }
        _ => None,
    }
}

const MOD_CTRL: u8 = 1 << 0;
const MOD_ALT: u8 = 1 << 1;
const MOD_SHIFT: u8 = 1 << 2;
const MOD_SUPER: u8 = 1 << 3;

fn canonicalize_key_spec(spec: &str) -> (u8, Option<BTreeSet<String>>, Cow<'_, str>) {
    if spec == " " {
        return (0, None, Cow::Borrowed(" "));
    }
    let trimmed_start = spec.trim_start();
    let trimmed = if trimmed_start.ends_with("+ ") && !spec.ends_with("  ") {
        trimmed_start
    } else {
        trimmed_start.trim_end()
    };
    if trimmed.is_empty() {
        return (0, None, Cow::Borrowed(""));
    }

    let (mod_prefix, raw_base) = if trimmed == "+" {
        ("", "+")
    } else if let Some(prefix) = trimmed
        .strip_suffix("++")
        .filter(|p| !p.is_empty() && !p.ends_with('+'))
    {
        (prefix, "+")
    } else if let Some(idx) = trimmed.rfind('+') {
        (&trimmed[..idx], &trimmed[idx + 1..])
    } else {
        ("", trimmed)
    };

    let malformed = raw_base.is_empty()
        || (!mod_prefix.is_empty() && mod_prefix.split('+').any(str::is_empty))
        || (trimmed.starts_with('+') && trimmed != "+");
    if malformed {
        return (0, None, Cow::Borrowed(trimmed));
    }

    let mut mod_mask = 0u8;
    let mut extra_mods: Option<BTreeSet<String>> = None;
    if !mod_prefix.is_empty() {
        for m in mod_prefix.split('+') {
            if m.is_empty() {
                continue;
            }
            if m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("control") {
                mod_mask |= MOD_CTRL;
            } else if m.eq_ignore_ascii_case("alt")
                || m.eq_ignore_ascii_case("opt")
                || m.eq_ignore_ascii_case("option")
                || m.eq_ignore_ascii_case("meta")
            {
                mod_mask |= MOD_ALT;
            } else if m.eq_ignore_ascii_case("shift") {
                mod_mask |= MOD_SHIFT;
            } else if m.eq_ignore_ascii_case("super")
                || m.eq_ignore_ascii_case("cmd")
                || m.eq_ignore_ascii_case("command")
                || m.eq_ignore_ascii_case("win")
            {
                mod_mask |= MOD_SUPER;
            } else {
                extra_mods
                    .get_or_insert_with(BTreeSet::new)
                    .insert(m.to_ascii_lowercase());
            }
        }
    }

    let base = if raw_base.eq_ignore_ascii_case("esc") {
        Cow::Borrowed("escape")
    } else if raw_base.eq_ignore_ascii_case("return") {
        Cow::Borrowed("enter")
    } else if raw_base.eq_ignore_ascii_case("space") || raw_base == " " {
        Cow::Borrowed(" ")
    } else if raw_base.eq_ignore_ascii_case("plus") {
        Cow::Borrowed("+")
    } else if raw_base.eq_ignore_ascii_case("backtab") {
        mod_mask |= MOD_SHIFT;
        Cow::Borrowed("tab")
    } else if raw_base.eq_ignore_ascii_case("page_up") {
        Cow::Borrowed("pageup")
    } else if raw_base.eq_ignore_ascii_case("page_down") {
        Cow::Borrowed("pagedown")
    } else if mod_mask != 0 || extra_mods.is_some() || raw_base.len() > 1 {
        if raw_base.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(raw_base.to_ascii_lowercase())
        } else {
            Cow::Borrowed(raw_base)
        }
    } else {
        Cow::Borrowed(raw_base)
    };

    (mod_mask, extra_mods, base)
}

/// Check if a key string matches a binding pattern, accounting for aliases
/// and modifier ordering.
pub fn matches_key(key: &str, pattern: &str) -> bool {
    if key == pattern {
        return true;
    }

    let (k_mask, k_extra, k_base) = canonicalize_key_spec(key);
    let (p_mask, p_extra, p_base) = canonicalize_key_spec(pattern);

    k_mask == p_mask && k_extra == p_extra && k_base == p_base
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiAction {
    CursorLeft,
    CursorRight,
    CursorUp,
    CursorDown,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    Submit,
    Newline,
    Backspace,
    Delete,
    DeleteWordBackward,
    DeleteWordForward,
    KillToEnd,
    KillToStart,
    Yank,
    YankPop,
    Undo,
    HistoryPrev,
    HistoryNext,
    TabComplete,
    Interrupt,
    ClearOrExit,
    ScrollUp,
    ScrollDown,
    ScrollBottom,
    ToggleThinking,
    HistorySearch,
    CycleModel,
    OpenJobs,
    ToggleToolOutput,
    ToggleSideRail,
    OpenInspector,
}

const ALL_TUI_ACTIONS: [TuiAction; 34] = [
    TuiAction::CursorLeft,
    TuiAction::CursorRight,
    TuiAction::CursorUp,
    TuiAction::CursorDown,
    TuiAction::WordLeft,
    TuiAction::WordRight,
    TuiAction::LineStart,
    TuiAction::LineEnd,
    TuiAction::Submit,
    TuiAction::Newline,
    TuiAction::Backspace,
    TuiAction::Delete,
    TuiAction::DeleteWordBackward,
    TuiAction::DeleteWordForward,
    TuiAction::KillToEnd,
    TuiAction::KillToStart,
    TuiAction::Yank,
    TuiAction::YankPop,
    TuiAction::Undo,
    TuiAction::HistoryPrev,
    TuiAction::HistoryNext,
    TuiAction::TabComplete,
    TuiAction::Interrupt,
    TuiAction::ClearOrExit,
    TuiAction::ScrollUp,
    TuiAction::ScrollDown,
    TuiAction::ScrollBottom,
    TuiAction::ToggleThinking,
    TuiAction::HistorySearch,
    TuiAction::CycleModel,
    TuiAction::OpenJobs,
    TuiAction::ToggleToolOutput,
    TuiAction::ToggleSideRail,
    TuiAction::OpenInspector,
];

const _: () = assert!((TuiAction::OpenInspector as u32) < 64);

impl TuiAction {
    #[inline]
    pub const fn bit(self) -> u64 {
        1u64 << (self as u32)
    }
}

#[derive(Debug, Clone)]
struct CompiledKey {
    mod_mask: u8,
    extra_mods: Option<BTreeSet<String>>,
    base: String,
}

impl CompiledKey {
    fn from_raw(raw: &str) -> Self {
        let (mod_mask, extra_mods, base) = canonicalize_key_spec(raw);
        Self {
            mod_mask,
            extra_mods,
            base: base.into_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct KeybindingsInner {
    raw: [Vec<String>; ALL_TUI_ACTIONS.len()],
    compiled: [Vec<CompiledKey>; ALL_TUI_ACTIONS.len()],
    ascii_fast: [u64; 128],
    exact_fast: HashMap<String, u64>,
}

/// Shareable keybinding table using copy-on-write (`Arc`) so cloning default bindings is O(1).
#[derive(Debug, Clone)]
pub struct Keybindings {
    inner: Arc<KeybindingsInner>,
}

static DEFAULT_KEYBINDINGS: LazyLock<Keybindings> = LazyLock::new(|| Keybindings {
    inner: Arc::new(KeybindingsInner::build_default()),
});

impl Default for Keybindings {
    fn default() -> Self {
        Self::default_bindings()
    }
}

impl KeybindingsInner {
    fn build_default() -> Self {
        let mut raw: [Vec<String>; ALL_TUI_ACTIONS.len()] = std::array::from_fn(|_| Vec::new());
        let mut set = |action: TuiAction, list: Vec<String>| {
            raw[action as usize] = list;
        };
        set(TuiAction::CursorLeft, vec!["left".into(), "ctrl+b".into()]);
        set(TuiAction::CursorRight, vec!["right".into(), "ctrl+f".into()]);
        set(TuiAction::CursorUp, vec!["up".into()]);
        set(TuiAction::CursorDown, vec!["down".into()]);
        set(
            TuiAction::WordLeft,
            vec!["alt+left".into(), "ctrl+left".into(), "alt+b".into()],
        );
        set(
            TuiAction::WordRight,
            vec!["alt+right".into(), "ctrl+right".into(), "alt+f".into()],
        );
        set(TuiAction::LineStart, vec!["home".into(), "ctrl+a".into()]);
        set(TuiAction::LineEnd, vec!["end".into(), "ctrl+e".into()]);
        set(TuiAction::Submit, vec!["enter".into()]);
        set(
            TuiAction::Newline,
            vec!["shift+enter".into(), "ctrl+j".into(), "alt+enter".into()],
        );
        set(TuiAction::Backspace, vec!["backspace".into()]);
        set(TuiAction::Delete, vec!["delete".into(), "ctrl+d".into()]);
        set(
            TuiAction::DeleteWordBackward,
            vec!["ctrl+w".into(), "alt+backspace".into()],
        );
        set(
            TuiAction::DeleteWordForward,
            vec!["alt+d".into(), "alt+delete".into()],
        );
        set(TuiAction::KillToEnd, vec!["ctrl+k".into()]);
        set(TuiAction::KillToStart, vec!["ctrl+u".into()]);
        set(TuiAction::Yank, vec!["ctrl+y".into()]);
        set(TuiAction::YankPop, vec!["alt+y".into()]);
        set(TuiAction::Undo, vec!["ctrl+z".into(), "ctrl+-".into()]);
        set(
            TuiAction::HistoryPrev,
            vec!["up".into(), "alt+p".into(), "ctrl+p".into()],
        );
        set(
            TuiAction::HistoryNext,
            vec!["down".into(), "alt+n".into(), "ctrl+n".into()],
        );
        set(TuiAction::TabComplete, vec!["tab".into()]);
        set(
            TuiAction::Interrupt,
            vec!["escape".into(), "ctrl+c".into()],
        );
        set(
            TuiAction::ClearOrExit,
            vec!["ctrl+c".into(), "ctrl+d".into()],
        );
        set(
            TuiAction::ScrollUp,
            vec!["pageup".into(), "shift+up".into()],
        );
        set(
            TuiAction::ScrollDown,
            vec!["pagedown".into(), "shift+down".into()],
        );
        set(
            TuiAction::ScrollBottom,
            vec!["ctrl+end".into(), "shift+end".into()],
        );
        set(TuiAction::ToggleThinking, vec!["ctrl+t".into()]);
        set(TuiAction::HistorySearch, vec!["ctrl+r".into()]);
        set(TuiAction::CycleModel, vec!["alt+m".into()]);
        set(TuiAction::OpenJobs, vec!["alt+j".into()]);
        set(TuiAction::ToggleToolOutput, vec!["alt+o".into()]);
        set(TuiAction::OpenInspector, vec!["alt+i".into()]);
        set(TuiAction::ToggleSideRail, vec!["alt+l".into()]);

        let compiled = std::array::from_fn(|idx| {
            raw[idx].iter().map(|p| CompiledKey::from_raw(p)).collect()
        });

        let mut kb = Self {
            raw,
            compiled,
            ascii_fast: [0u64; 128],
            exact_fast: HashMap::new(),
        };
        kb.rebuild_fast_cache();
        kb
    }

    fn matches_slow(&self, key: &str, action: TuiAction) -> bool {
        let idx = action as usize;
        if self.raw[idx].iter().any(|r| key == r) {
            return true;
        }
        let (k_mask, k_extra, k_base) = canonicalize_key_spec(key);
        self.compiled[idx]
            .iter()
            .any(|b| k_mask == b.mod_mask && k_extra == b.extra_mods && k_base == b.base)
    }

    fn compute_mask_slow(&self, key: &str) -> u64 {
        let (k_mask, k_extra, k_base) = canonicalize_key_spec(key);
        let mut mask = 0u64;
        for action in ALL_TUI_ACTIONS {
            let idx = action as usize;
            let hit = self.raw[idx].iter().any(|r| key == r)
                || self.compiled[idx]
                    .iter()
                    .any(|b| k_mask == b.mod_mask && k_extra == b.extra_mods && k_base == b.base);
            if hit {
                mask |= action.bit();
            }
        }
        mask
    }

    fn rebuild_fast_cache(&mut self) {
        for b in 0u8..128 {
            let buf = [b];
            if let Ok(s) = std::str::from_utf8(&buf) {
                self.ascii_fast[b as usize] = self.compute_mask_slow(s);
            }
        }

        let mut keys_to_index: Vec<String> = Vec::with_capacity(128);
        for spec in [
            "enter", "tab", "backtab", "escape", "backspace", "delete", "insert", "left", "right",
            "up", "down", "home", "end", "pageup", "pagedown",
        ] {
            keys_to_index.push(spec.to_string());
        }
        for ch in 'a'..='z' {
            keys_to_index.push(format!("ctrl+{ch}"));
            keys_to_index.push(format!("alt+{ch}"));
        }
        for (raw_list, comp_list) in self.raw.iter().zip(self.compiled.iter()) {
            for (raw_pat, b) in raw_list.iter().zip(comp_list.iter()) {
                keys_to_index.push(raw_pat.clone());
                keys_to_index.push(raw_pat.to_ascii_lowercase());
                if b.extra_mods.is_none() {
                    let mut canon = String::new();
                    if (b.mod_mask & MOD_CTRL) != 0 {
                        canon.push_str("ctrl+");
                    }
                    if (b.mod_mask & MOD_ALT) != 0 {
                        canon.push_str("alt+");
                    }
                    if (b.mod_mask & MOD_SHIFT) != 0 {
                        canon.push_str("shift+");
                    }
                    if (b.mod_mask & MOD_SUPER) != 0 {
                        canon.push_str("super+");
                    }
                    if b.base == " " {
                        canon.push_str("space");
                    } else {
                        canon.push_str(&b.base);
                    }
                    keys_to_index.push(canon);
                }
            }
        }

        self.exact_fast.clear();
        for key in keys_to_index {
            if !self.exact_fast.contains_key(&key) {
                let mask = self.compute_mask_slow(&key);
                self.exact_fast.insert(key, mask);
            }
        }
    }
}

impl Keybindings {
    pub fn default_bindings() -> Self {
        DEFAULT_KEYBINDINGS.clone()
    }

    #[cfg(test)]
    fn matches_slow(&self, key: &str, action: TuiAction) -> bool {
        self.inner.matches_slow(key, action)
    }

    /// Return the bitmask of all `TuiAction`s matching `key` in a single lookup.
    #[inline]
    pub fn action_mask(&self, key: &str) -> u64 {
        if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b < 128 {
                return self.inner.ascii_fast[b as usize];
            }
        }
        if let Some(&mask) = self.inner.exact_fast.get(key) {
            return mask;
        }
        self.inner.compute_mask_slow(key)
    }

    #[inline]
    pub fn matches(&self, key: &str, action: TuiAction) -> bool {
        if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b < 128 {
                return (self.inner.ascii_fast[b as usize] & action.bit()) != 0;
            }
        }
        if let Some(&mask) = self.inner.exact_fast.get(key) {
            return (mask & action.bit()) != 0;
        }
        self.inner.matches_slow(key, action)
    }

    pub fn bind(&mut self, action: TuiAction, pattern: impl Into<String>) {
        let p = pattern.into();
        let inner = Arc::make_mut(&mut self.inner);
        let idx = action as usize;
        inner.compiled[idx].push(CompiledKey::from_raw(&p));
        inner.raw[idx].push(p);
        inner.rebuild_fast_cache();
    }

    pub fn set_bindings(&mut self, action: TuiAction, patterns: Vec<String>) {
        let compiled = patterns.iter().map(|p| CompiledKey::from_raw(p)).collect();
        let inner = Arc::make_mut(&mut self.inner);
        let idx = action as usize;
        inner.compiled[idx] = compiled;
        inner.raw[idx] = patterns;
        inner.rebuild_fast_cache();
    }

    /// Apply multiple action binding overrides and rebuild the fast lookup cache once.
    pub fn apply_overrides<I>(&mut self, overrides: I)
    where
        I: IntoIterator<Item = (TuiAction, Vec<String>)>,
    {
        let inner = Arc::make_mut(&mut self.inner);
        let mut changed = false;
        for (action, patterns) in overrides {
            let idx = action as usize;
            inner.compiled[idx] = patterns.iter().map(|p| CompiledKey::from_raw(p)).collect();
            inner.raw[idx] = patterns;
            changed = true;
        }
        if changed {
            inner.rebuild_fast_cache();
        }
    }

    pub fn get_bindings(&self, action: TuiAction) -> Option<&[String]> {
        let v = &self.inner.raw[action as usize];
        (!v.is_empty()).then_some(v.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_crossterm_key_ctrl_shift_lowercase_char() {
        // When user presses Ctrl+Shift+P, crossterm may deliver KeyCode::Char('p') with CONTROL | SHIFT.
        let ev = KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(
            normalize_crossterm_key(ev),
            Some("ctrl+shift+p".to_string())
        );
    }

    #[test]
    fn test_canonicalize_plus_key_spec() {
        assert!(matches_key("+", "+"));
        assert!(matches_key("ctrl++", "ctrl++"));
        assert!(matches_key("ctrl+shift++", "ctrl+shift++"));
    }

    #[test]
    fn test_matches_key_space_alias() {
        assert!(matches_key(" ", "space"));
        assert!(matches_key("space", " "));
    }

    #[test]
    fn test_matches_key_case_insensitive_base_with_modifiers() {
        assert!(matches_key("shift+ctrl+P", "ctrl+shift+p"));
        assert!(matches_key("ctrl+shift+p", "shift+ctrl+P"));
    }

    #[test]
    fn test_normalize_crossterm_key_windows_altgr() {
        let ev_at = KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let ev_euro = KeyEvent::new(
            KeyCode::Char('\u{20AC}'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let ev_alpha = KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let ev_super = KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
        );
        if cfg!(windows) {
            assert_eq!(normalize_crossterm_key(ev_at), Some("@".to_string()));
            assert_eq!(
                normalize_crossterm_key(ev_euro),
                Some("\u{20AC}".to_string())
            );
        } else {
            assert_eq!(
                normalize_crossterm_key(ev_at),
                Some("ctrl+alt+@".to_string())
            );
        }
        assert_eq!(
            normalize_crossterm_key(ev_alpha),
            Some("ctrl+alt+a".to_string())
        );
        assert_eq!(
            normalize_crossterm_key(ev_super),
            Some("ctrl+alt+super+@".to_string())
        );
    }

    #[test]
    fn test_normalize_crossterm_key_modified_space() {
        let ev_ctrl = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(
            normalize_crossterm_key(ev_ctrl),
            Some("ctrl+space".to_string())
        );
        assert!(matches_key(
            &normalize_crossterm_key(ev_ctrl).unwrap(),
            "ctrl+space"
        ));

        let ev_alt = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::ALT);
        assert_eq!(
            normalize_crossterm_key(ev_alt),
            Some("alt+space".to_string())
        );
        assert!(matches_key(
            &normalize_crossterm_key(ev_alt).unwrap(),
            "alt+space"
        ));

        let ev_ctrl_alt =
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL | KeyModifiers::ALT);
        assert_eq!(
            normalize_crossterm_key(ev_ctrl_alt),
            Some("ctrl+alt+space".to_string())
        );

        let ev_plain = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        assert_eq!(normalize_crossterm_key(ev_plain), Some(" ".to_string()));
    }

    #[test]
    fn test_keybindings_fast_cache_matches_slow_across_ascii_aliases_and_mutations() {
        let mut kb = Keybindings::default_bindings();
        let assert_parity = |bindings: &Keybindings| {
            let mut probe_keys: Vec<String> = (0u8..128)
                .filter_map(|b| std::str::from_utf8(&[b]).ok().map(str::to_string))
                .collect();
            for extra in [
                "enter",
                "return",
                "esc",
                "escape",
                "space",
                "tab",
                "backtab",
                "shift+tab",
                "ctrl+c",
                "shift+ctrl+P",
                "ctrl++",
                "ctrl+x",
                "alt+left",
                "up",
                "down",
                "page_up",
                "page_down",
                "é",
            ] {
                probe_keys.push(extra.to_string());
            }
            for key in &probe_keys {
                for action in ALL_TUI_ACTIONS {
                    assert_eq!(
                        bindings.matches(key, action),
                        bindings.matches_slow(key, action),
                        "fast cache diverged for key={key:?} action={action:?}"
                    );
                }
            }
        };

        assert_parity(&kb);
        kb.bind(TuiAction::Submit, "ctrl+x");
        kb.set_bindings(TuiAction::Interrupt, vec!["k".into(), "ctrl+shift+q".into()]);
        assert_parity(&kb);

        // Single-char case sensitivity, BackTab modifiers, and trailing space in `ctrl+ `
        assert!(!matches_key("A", "a"));
        assert!(!kb.matches("K", TuiAction::Interrupt));
        assert!(matches_key("ctrl+ ", "ctrl+space"));
        let ctrl_shift_tab = KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(
            normalize_crossterm_key(ctrl_shift_tab),
            Some("ctrl+backtab".to_string())
        );
        let alt_backtab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::ALT);
        assert_eq!(
            normalize_crossterm_key(alt_backtab),
            Some("alt+backtab".to_string())
        );
    }

    #[test]
    fn toggle_thinking_action_has_default_and_rebind() {
        let mut kb = Keybindings::default_bindings();
        assert!(kb.matches("ctrl+t", TuiAction::ToggleThinking));
        assert!(ALL_TUI_ACTIONS.contains(&TuiAction::ToggleThinking));
        kb.set_bindings(TuiAction::ToggleThinking, vec!["alt+t".into()]);
        assert!(!kb.matches("ctrl+t", TuiAction::ToggleThinking));
        assert!(kb.matches("alt+t", TuiAction::ToggleThinking));

        let mut kb2 = Keybindings::default_bindings();
        let snapshot = kb2.clone();
        kb2.bind(TuiAction::Submit, "ctrl+x");
        assert!(!snapshot.matches("ctrl+x", TuiAction::Submit));
        assert!(!Keybindings::default_bindings().matches("alt+t", TuiAction::ToggleThinking));
    }

    #[test]
    fn uppercase_ctrl_char_insert_key_and_plus_canonicalize_regressions() {
        // Uppercase Char('P') with CONTROL (without SHIFT flag) must emit ctrl+shift+p
        let ev_ctrl_upper = KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL);
        assert_eq!(
            normalize_crossterm_key(ev_ctrl_upper),
            Some("ctrl+shift+p".to_string())
        );

        // KeyCode::Insert and Shift+Insert
        assert_eq!(
            normalize_crossterm_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::NONE)),
            Some("insert".to_string())
        );
        assert_eq!(
            normalize_crossterm_key(KeyEvent::new(KeyCode::Insert, KeyModifiers::SHIFT)),
            Some("shift+insert".to_string())
        );

        // "++" and "ctrl+++" must not alias "+" and "ctrl++", nor match empty or valid keys
        assert!(!matches_key("++", "+"));
        assert!(!matches_key("ctrl+++", "ctrl++"));
        assert!(!matches_key("++", ""));
        assert!(!matches_key("+++", ""));
        assert!(!matches_key("++", "+++"));
        assert!(!matches_key("+a", "a"));
        assert!(!matches_key("ctrl++a", "ctrl+a"));
        assert!(!matches_key("ctrl+++", "ctrl+"));
        assert!(matches_key("ctrl++", "ctrl+plus"));

        // action_mask and apply_overrides parity
        let mut kb = Keybindings::default_bindings();
        kb.apply_overrides([
            (TuiAction::Submit, vec!["ctrl+enter".into()]),
            (TuiAction::Undo, vec!["u".into()]),
        ]);
        let mask = kb.action_mask("ctrl+enter");
        assert_ne!(mask & TuiAction::Submit.bit(), 0);
        assert_eq!(mask & TuiAction::Undo.bit(), 0);
        assert!(kb.matches("u", TuiAction::Undo));
    }

    #[test]
    fn cycle_model_action_binds_alt_m_and_not_ctrl_p() {
        let kb = Keybindings::default_bindings();
        assert!(kb.matches("alt+m", TuiAction::CycleModel));
        assert!(kb.matches("ctrl+p", TuiAction::HistoryPrev));
        assert!(!kb.matches("ctrl+p", TuiAction::CycleModel));
        assert!(ALL_TUI_ACTIONS.contains(&TuiAction::CycleModel));
    }

    #[test]
    fn toggle_side_rail_action_binds_alt_l() {
        let kb = Keybindings::default_bindings();
        assert!(kb.matches("alt+l", TuiAction::ToggleSideRail));
        assert_ne!(kb.action_mask("alt+l") & TuiAction::ToggleSideRail.bit(), 0);
        assert!(!kb.matches("ctrl+l", TuiAction::ToggleSideRail));
        assert!(ALL_TUI_ACTIONS.contains(&TuiAction::ToggleSideRail));
    }
}


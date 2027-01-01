//! Theme definition, parsing, and color utilities for mehh TUI.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Terminal color capability level detected from environment or configured explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorProfile {
    /// Disable all ANSI SGR escape sequences (`NO_COLOR` / `TERM=dumb`).
    None,
    /// Basic 16-color ANSI palette.
    Ansi16,
    /// Extended 256-color xterm palette.
    Ansi256,
    /// 24-bit RGB truecolor palette.
    #[default]
    TrueColor,
}

impl ColorProfile {
    /// Resolve color capability from explicit `NO_COLOR`, `TERM`, and `COLORTERM` values.
    pub fn from_env_vars(
        no_color: Option<&str>,
        term: Option<&str>,
        colorterm: Option<&str>,
    ) -> Self {
        Self::from_env_vars_opt(no_color, term, colorterm).unwrap_or(Self::TrueColor)
    }

    /// Detect color capability from explicit env values, returning `None` when
    /// `NO_COLOR`, `TERM`, and `COLORTERM` are all unset/empty.
    fn from_env_vars_opt(
        no_color: Option<&str>,
        term: Option<&str>,
        colorterm: Option<&str>,
    ) -> Option<Self> {
        if no_color.is_some_and(|v| !v.trim().is_empty()) {
            return Some(Self::None);
        }
        if term.is_some_and(|v| v.trim().eq_ignore_ascii_case("dumb")) {
            return Some(Self::None);
        }
        if let Some(ct) = colorterm {
            let lower = ct.to_ascii_lowercase();
            if lower.contains("truecolor") || lower.contains("24bit") {
                return Some(Self::TrueColor);
            }
        }
        if let Some(t) = term {
            let lower = t.to_ascii_lowercase();
            if lower.contains("truecolor") || lower.contains("24bit") || lower.contains("kitty") {
                return Some(Self::TrueColor);
            }
            if lower.contains("256color") {
                return Some(Self::Ansi256);
            }
            if !lower.trim().is_empty() {
                return Some(Self::Ansi16);
            }
        }
        None
    }

    /// Detect the current terminal color capability from process environment variables.
    pub fn from_env() -> Self {
        let no_color = std::env::var("NO_COLOR").ok();
        let term = std::env::var("TERM").ok();
        let colorterm = std::env::var("COLORTERM").ok();
        let base =
            Self::from_env_vars_opt(no_color.as_deref(), term.as_deref(), colorterm.as_deref());
        if let Some(p @ (Self::None | Self::TrueColor)) = base {
            return p;
        }
        if std::env::var_os("WT_SESSION").is_some_and(|v| !v.is_empty()) {
            return Self::TrueColor;
        }
        if let Ok(prog) = std::env::var("TERM_PROGRAM") {
            let lower = prog.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "iterm.app" | "wezterm" | "ghostty" | "vscode" | "alacritty"
            ) {
                return Self::TrueColor;
            }
        }
        base.unwrap_or(if cfg!(windows) {
            Self::Ansi16
        } else {
            Self::TrueColor
        })
    }
}

/// Theme color tokens and styling configuration for TUI components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Theme {
    pub name: String,
    pub accent: String,
    pub border: String,
    pub border_accent: String,
    pub border_muted: String,
    pub success: String,
    pub error: String,
    pub warning: String,
    pub muted: String,
    pub dim: String,
    pub text: String,
    pub thinking_text: String,
    pub user_prefix: String,
    /// Soft background block behind a completed user turn.
    #[serde(default)]
    pub user_bg: String,
    /// Raised surface for modals, code blocks, and inline code.
    #[serde(default)]
    pub surface_elevated: String,
    /// Full-width background for added/removed diff lines.
    #[serde(default)]
    pub diff_add_bg: String,
    #[serde(default)]
    pub diff_del_bg: String,
    /// Inline emphasis background for changed spans inside added/removed diff lines.
    #[serde(default)]
    pub diff_add_hi_bg: String,
    #[serde(default)]
    pub diff_del_hi_bg: String,
    /// Syntax highlighting tokens for fenced code blocks.
    #[serde(default)]
    pub syn_keyword: String,
    #[serde(default)]
    pub syn_function: String,
    #[serde(default)]
    pub syn_string: String,
    #[serde(default)]
    pub syn_type: String,
    #[serde(default)]
    pub syn_number: String,
    #[serde(default)]
    pub syn_comment: String,
    pub tool_pending: String,
    pub tool_success: String,
    pub tool_error: String,
    pub selected_bg: String,
    pub md_heading: String,
    pub md_code: String,
    pub md_quote: String,
    pub md_link: String,
    /// Active terminal color capability governing emitted SGR escapes.
    #[serde(skip)]
    pub color_profile: ColorProfile,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

/// Parse a 3- or 6-digit hex string into (r, g, b) bytes.
fn parse_hex_color(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if !clean.is_ascii() {
        return None;
    }
    if clean.len() == 6 {
        let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
        let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
        let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
        Some((r, g, b))
    } else if clean.len() == 3 {
        let r = u8::from_str_radix(&clean[0..1], 16).ok()?;
        let g = u8::from_str_radix(&clean[1..2], 16).ok()?;
        let b = u8::from_str_radix(&clean[2..3], 16).ok()?;
        Some((r * 17, g * 17, b * 17))
    } else {
        None
    }
}

/// Convert a `#rrggbb` or `#rgb` hex string to an ANSI truecolor 24-bit foreground escape code.
pub fn hex_to_fg_ansi(hex: &str) -> Option<String> {
    let (r, g, b) = parse_hex_color(hex)?;
    Some(format!("\x1b[38;2;{r};{g};{b}m"))
}

/// Convert a `#rrggbb` or `#rgb` hex string to an ANSI truecolor 24-bit background escape code.
pub fn hex_to_bg_ansi(hex: &str) -> Option<String> {
    let (r, g, b) = parse_hex_color(hex)?;
    Some(format!("\x1b[48;2;{r};{g};{b}m"))
}

pub(crate) fn is_valid_sgr(s: &str) -> bool {
    if !s.starts_with("\x1b[") || !s.ends_with('m') {
        return false;
    }
    let mut rest = s;
    while !rest.is_empty() {
        let Some(after_esc) = rest.strip_prefix("\x1b[") else {
            return false;
        };
        let Some(m_idx) = after_esc.find('m') else {
            return false;
        };
        let params = &after_esc[..m_idx];
        if !params
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
        {
            return false;
        }
        rest = &after_esc[m_idx + 1..];
    }
    true
}

/// Resolve a color value string: converts hex/named/SGR colors to ANSI SGR escapes,
/// returns `Some("")` when explicitly empty (color disabled), or `None` when invalid
/// so callers preserve the default theme token.
fn resolve_color_value(val: &str, is_bg: bool) -> Option<String> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }

    // If it's a valid hex code, convert it
    if let Some(ansi) = if is_bg {
        hex_to_bg_ansi(trimmed)
    } else {
        hex_to_fg_ansi(trimmed)
    } {
        return Some(ansi);
    }

    // Common standard color name mapping
    match trimmed.to_ascii_lowercase().as_str() {
        "black" => Some((if is_bg { "\x1b[40m" } else { "\x1b[30m" }).to_string()),
        "red" => Some((if is_bg { "\x1b[41m" } else { "\x1b[31m" }).to_string()),
        "green" => Some((if is_bg { "\x1b[42m" } else { "\x1b[32m" }).to_string()),
        "yellow" => Some((if is_bg { "\x1b[43m" } else { "\x1b[33m" }).to_string()),
        "blue" => Some((if is_bg { "\x1b[44m" } else { "\x1b[34m" }).to_string()),
        "magenta" | "violet" | "purple" => {
            Some((if is_bg { "\x1b[45m" } else { "\x1b[35m" }).to_string())
        }
        "cyan" => Some((if is_bg { "\x1b[46m" } else { "\x1b[36m" }).to_string()),
        "white" => Some((if is_bg { "\x1b[47m" } else { "\x1b[37m" }).to_string()),
        "gray" | "grey" | "muted" => {
            Some((if is_bg { "\x1b[100m" } else { "\x1b[90m" }).to_string())
        }
        // Valid raw SGR escapes only; reject unrecognized strings and non-SGR sequences
        _ if is_valid_sgr(trimmed) => Some(trimmed.to_string()),
        _ => None,
    }
}

fn downsample_sgr_token(token: &str, profile: ColorProfile) -> String {
    match profile {
        ColorProfile::TrueColor => token.to_string(),
        ColorProfile::None => String::new(),
        ColorProfile::Ansi256 | ColorProfile::Ansi16 => {
            if token.is_empty() {
                return String::new();
            }
            let mut out = String::with_capacity(token.len());
            let mut rest = token;
            while let Some(esc_pos) = rest.find("\x1b[") {
                out.push_str(&rest[..esc_pos]);
                let after = &rest[esc_pos + 2..];
                if let Some(m_pos) = after.find('m') {
                    let params = &after[..m_pos];
                    let converted = convert_sgr_params(params, profile);
                    if !converted.is_empty() {
                        out.push_str("\x1b[");
                        out.push_str(&converted);
                        out.push('m');
                    }
                    rest = &after[m_pos + 1..];
                } else {
                    out.push_str(&rest[esc_pos..]);
                    rest = "";
                    break;
                }
            }
            out.push_str(rest);
            out
        }
    }
}

fn push_converted_rgb(out: &mut Vec<String>, bg: bool, r: u8, g: u8, b: u8, profile: ColorProfile) {
    match profile {
        ColorProfile::Ansi256 => {
            out.push(if bg { "48" } else { "38" }.to_string());
            out.push("5".to_string());
            out.push(rgb_to_ansi256(r, g, b).to_string());
        }
        ColorProfile::Ansi16 => {
            out.push(rgb_to_ansi16(r, g, b, bg).to_string());
        }
        ColorProfile::None | ColorProfile::TrueColor => {}
    }
}

fn push_converted_256(out: &mut Vec<String>, bg: bool, idx: u8, profile: ColorProfile) {
    match profile {
        ColorProfile::Ansi256 => {
            out.push(if bg { "48" } else { "38" }.to_string());
            out.push("5".to_string());
            out.push(idx.to_string());
        }
        ColorProfile::Ansi16 => {
            let (r, g, b) = ansi256_to_rgb(idx);
            out.push(rgb_to_ansi16(r, g, b, bg).to_string());
        }
        ColorProfile::None | ColorProfile::TrueColor => {}
    }
}

fn ansi256_to_rgb(idx: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if idx < 16 {
        ANSI16[idx as usize]
    } else if idx < 232 {
        let n = idx - 16;
        (
            CUBE[(n / 36) as usize],
            CUBE[((n / 6) % 6) as usize],
            CUBE[(n % 6) as usize],
        )
    } else {
        let v = 8 + (idx - 232) * 10;
        (v, v, v)
    }
}

fn convert_sgr_params(params: &str, profile: ColorProfile) -> String {
    let parts: Vec<&str> = params.split(';').collect();
    let mut out: Vec<String> = Vec::with_capacity(parts.len());
    let mut i = 0;
    while i < parts.len() {
        let part = parts[i];
        if part.contains(':') {
            let sub: Vec<&str> = part.split(':').collect();
            let bg = match sub[0] {
                "38" => Some(false),
                "48" => Some(true),
                _ => None,
            };
            if let Some(bg) = bg {
                match sub.get(1).copied() {
                    Some("2") => {
                        // Support both `38:2::R:G:B` (colorspace id slot) and `38:2:R:G:B`.
                        let (r_i, g_i, b_i) = if sub.len() >= 6 {
                            (3, 4, 5)
                        } else {
                            (2, 3, 4)
                        };
                        if let (Ok(r), Ok(g), Ok(b)) = (
                            sub.get(r_i).copied().unwrap_or("").parse::<u8>(),
                            sub.get(g_i).copied().unwrap_or("").parse::<u8>(),
                            sub.get(b_i).copied().unwrap_or("").parse::<u8>(),
                        ) {
                            push_converted_rgb(&mut out, bg, r, g, b, profile);
                            i += 1;
                            continue;
                        }
                    }
                    Some("5") => {
                        if let Ok(idx) = sub.get(2).copied().unwrap_or("").parse::<u8>() {
                            push_converted_256(&mut out, bg, idx, profile);
                            i += 1;
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            out.push(part.to_string());
            i += 1;
            continue;
        }
        let is_bg = match part {
            "38" => Some(false),
            "48" => Some(true),
            _ => None,
        };
        if let Some(bg) = is_bg {
            match parts.get(i + 1).copied() {
                Some("2") => {
                    if let (Ok(r), Ok(g), Ok(b)) = (
                        parts.get(i + 2).copied().unwrap_or("").parse::<u8>(),
                        parts.get(i + 3).copied().unwrap_or("").parse::<u8>(),
                        parts.get(i + 4).copied().unwrap_or("").parse::<u8>(),
                    ) {
                        push_converted_rgb(&mut out, bg, r, g, b, profile);
                        i += 5;
                        continue;
                    }
                }
                Some("5") => {
                    if let Ok(idx) = parts.get(i + 2).copied().unwrap_or("").parse::<u8>() {
                        push_converted_256(&mut out, bg, idx, profile);
                        i += 3;
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(part.to_string());
        i += 1;
    }
    out.join(";")
}

fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest_cube_idx = |v: u8| -> usize {
        CUBE.iter()
            .enumerate()
            .min_by_key(|(_, &c)| i32::from(c).abs_diff(i32::from(v)))
            .map_or(0, |(idx, _)| idx)
    };
    let ri = nearest_cube_idx(r);
    let gi = nearest_cube_idx(g);
    let bi = nearest_cube_idx(b);
    let cr = CUBE[ri];
    let cg = CUBE[gi];
    let cb = CUBE[bi];
    let cube_dist = (i32::from(r) - i32::from(cr)).pow(2)
        + (i32::from(g) - i32::from(cg)).pow(2)
        + (i32::from(b) - i32::from(cb)).pow(2);

    let avg = ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8;
    let gray_idx = if avg < 8 {
        0
    } else if avg > 238 {
        23
    } else {
        (avg - 8) / 10
    };
    let gv = 8 + gray_idx * 10;
    let gray_dist = (i32::from(r) - i32::from(gv)).pow(2)
        + (i32::from(g) - i32::from(gv)).pow(2)
        + (i32::from(b) - i32::from(gv)).pow(2);

    if gray_dist < cube_dist {
        232 + gray_idx
    } else {
        (16 + 36 * ri + 6 * gi + bi) as u8
    }
}

fn rgb_to_ansi16(r: u8, g: u8, b: u8, is_bg: bool) -> u8 {
    const PALETTE: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    let best = PALETTE
        .iter()
        .enumerate()
        .min_by_key(|(_, &(pr, pg, pb))| {
            (i32::from(r) - i32::from(pr)).pow(2)
                + (i32::from(g) - i32::from(pg)).pow(2)
                + (i32::from(b) - i32::from(pb)).pow(2)
        })
        .map_or(7, |(idx, _)| idx as u8);
    if best < 8 {
        (if is_bg { 40 } else { 30 }) + best
    } else {
        (if is_bg { 100 } else { 90 }) + (best - 8)
    }
}

impl Theme {
    /// Built-in dark theme with MehhCat lavender and mint accents.
    /// Each token is a complete SGR prefix so components never hardcode colors.
    pub fn dark() -> Self {
        Self {
            name: "dark".to_string(),
            accent: "\x1b[38;2;180;161;255m".to_string(),
            border: "\x1b[38;2;58;61;69m".to_string(),
            border_accent: "\x1b[38;2;180;161;255m".to_string(),
            border_muted: "\x1b[38;2;42;45;53m".to_string(),
            success: "\x1b[38;2;120;230;195m".to_string(),
            error: "\x1b[38;2;248;113;113m".to_string(),
            warning: "\x1b[38;2;251;191;36m".to_string(),
            muted: "\x1b[38;2;161;161;170m".to_string(),
            dim: "\x1b[38;2;142;142;152m".to_string(),
            text: "\x1b[38;2;228;228;231m".to_string(),
            thinking_text: "\x1b[3;38;2;113;113;122m".to_string(),
            user_prefix: "\x1b[1;38;2;180;161;255m".to_string(),
            user_bg: "\x1b[48;2;35;38;46m".to_string(),
            surface_elevated: "\x1b[48;2;30;32;40m".to_string(),
            diff_add_bg: "\x1b[48;2;22;43;32m".to_string(),
            diff_del_bg: "\x1b[48;2;45;24;28m".to_string(),
            diff_add_hi_bg: "\x1b[48;2;36;82;52m".to_string(),
            diff_del_hi_bg: "\x1b[48;2;88;38;44m".to_string(),
            syn_keyword: "\x1b[38;2;198;120;221m".to_string(),
            syn_function: "\x1b[38;2;121;192;255m".to_string(),
            syn_string: "\x1b[38;2;165;214;255m".to_string(),
            syn_type: "\x1b[38;2;255;166;87m".to_string(),
            syn_number: "\x1b[38;2;126;231;135m".to_string(),
            syn_comment: "\x1b[3;38;2;130;137;146m".to_string(),
            tool_pending: "\x1b[38;2;251;191;36m".to_string(),
            tool_success: "\x1b[38;2;120;230;195m".to_string(),
            tool_error: "\x1b[38;2;248;113;113m".to_string(),
            selected_bg: "\x1b[48;2;49;53;64m".to_string(),
            md_heading: "\x1b[1;38;2;180;161;255m".to_string(),
            md_code: "\x1b[38;2;167;178;181m".to_string(),
            md_quote: "\x1b[38;2;113;113;122m".to_string(),
            md_link: "\x1b[4;38;2;122;162;247m".to_string(),
            color_profile: ColorProfile::TrueColor,
        }
    }

    /// Built-in light theme: matching palette tuned for bright terminals.
    pub fn light() -> Self {
        Self {
            name: "light".to_string(),
            accent: "\x1b[38;2;104;66;189m".to_string(),
            border: "\x1b[38;2;212;212;216m".to_string(),
            border_accent: "\x1b[38;2;104;66;189m".to_string(),
            border_muted: "\x1b[38;2;228;228;231m".to_string(),
            success: "\x1b[38;2;9;113;88m".to_string(),
            error: "\x1b[38;2;185;28;28m".to_string(),
            warning: "\x1b[38;2;161;98;7m".to_string(),
            muted: "\x1b[38;2;113;113;122m".to_string(),
            dim: "\x1b[38;2;100;100;110m".to_string(),
            text: "\x1b[38;2;24;24;27m".to_string(),
            thinking_text: "\x1b[3;38;2;82;82;91m".to_string(),
            user_prefix: "\x1b[1;38;2;104;66;189m".to_string(),
            user_bg: "\x1b[48;2;244;244;245m".to_string(),
            surface_elevated: "\x1b[48;2;244;244;245m".to_string(),
            diff_add_bg: "\x1b[48;2;220;252;231m".to_string(),
            diff_del_bg: "\x1b[48;2;254;226;226m".to_string(),
            diff_add_hi_bg: "\x1b[48;2;167;243;208m".to_string(),
            diff_del_hi_bg: "\x1b[48;2;254;202;202m".to_string(),
            syn_keyword: "\x1b[38;2;130;80;223m".to_string(),
            syn_function: "\x1b[38;2;5;80;174m".to_string(),
            syn_string: "\x1b[38;2;10;48;105m".to_string(),
            syn_type: "\x1b[38;2;149;56;0m".to_string(),
            syn_number: "\x1b[38;2;17;99;41m".to_string(),
            syn_comment: "\x1b[3;38;2;104;112;122m".to_string(),
            tool_pending: "\x1b[38;2;161;98;7m".to_string(),
            tool_success: "\x1b[38;2;9;113;88m".to_string(),
            tool_error: "\x1b[38;2;185;28;28m".to_string(),
            selected_bg: "\x1b[48;2;228;228;231m".to_string(),
            md_heading: "\x1b[1;38;2;104;66;189m".to_string(),
            md_code: "\x1b[38;2;63;63;70m".to_string(),
            md_quote: "\x1b[38;2;113;113;122m".to_string(),
            md_link: "\x1b[4;38;2;29;78;216m".to_string(),
            color_profile: ColorProfile::TrueColor,
        }
    }

    pub const PRESETS: &'static [&'static str] = &[
        "dark", "light", "catppuccin-mocha", "tokyo-night", "dracula", "nord", "gruvbox", "oled-black",
    ];

    /// The terminal owns the canvas. Tint the foreground, selection and raised surfaces.
    pub fn from_name(name: &str) -> Self {
        let name = name.to_ascii_lowercase();
        let (base, diff_pair, syn) = match name.as_str() {
            "light" => return Self::light(),
            "catppuccin-mocha" => (
                ["cba6f7", "cdd6f4", "a6adc8", "a6e3a1", "f9e2af", "f38ba8", "1e1e2e", "45475a"],
                ["24342d", "36232c", "335442", "5e3341"],
                ["cba6f7", "89b4fa", "a6e3a1", "f9e2af", "fab387", "838699"],
            ),
            "tokyo-night" => (
                ["7aa2f7", "c0caf5", "9aa5ce", "9ece6a", "e0af68", "f7768e", "1a1b26", "283457"],
                ["22322b", "35222c", "31503c", "5b3242"],
                ["bb9af7", "7aa2f7", "9ece6a", "2ac3de", "ff9e64", "7c83a3"],
            ),
            "dracula" => (
                ["ff79c6", "f8f8f2", "bd93f9", "50fa7b", "f1fa8c", "ff5555", "282a36", "44475a"],
                ["20372b", "3d2329", "2e5c40", "6b303a"],
                ["ff79c6", "50fa7b", "f1fa8c", "8be9fd", "bd93f9", "8491b8"],
            ),
            "nord" => (
                ["88c0d0", "eceff4", "a4b4cd", "a3be8c", "ebcb8b", "bf616a", "2e3440", "434c5e"],
                ["2b3933", "3d2c31", "3f5946", "633d46"],
                ["81a1c1", "88c0d0", "a3be8c", "8fbcbb", "b691af", "949dae"],
            ),
            "gruvbox" => (
                ["fabd2f", "ebdbb2", "bdae93", "b8bb26", "fe8019", "fb4934", "282828", "504945"],
                ["2d3522", "3d2322", "44532a", "68302c"],
                ["fb5642", "b8bb26", "fabd2f", "8ec07c", "d3869b", "9b8d7f"],
            ),
            "oled-black" => (
                ["57e7ff", "ffffff", "a1a1aa", "6af5b0", "ffcf65", "ff6464", "000000", "193443"],
                ["0d2a20", "321417", "1b503a", "5e2128"],
                ["c084fc", "57e7ff", "6af5b0", "ffcf65", "f472b6", "75757e"],
            ),
            _ => return Self::dark(),
        };
        let [accent, text, muted, ok, warn, error, surface, selected] = base;
        let [d_add, d_del, d_add_hi, d_del_hi] = diff_pair;
        let [s_kw, s_fn, s_str, s_ty, s_num, s_com] = syn;
        let fg = |hex: &str| hex_to_fg_ansi(&format!("#{hex}")).unwrap_or_default();
        let bg = |hex: &str| hex_to_bg_ansi(&format!("#{hex}")).unwrap_or_default();
        let mut t = Self::dark();
        t.name = name;
        t.accent = fg(accent);
        t.border_accent = fg(accent);
        t.user_prefix = fg(accent);
        t.md_heading = fg(accent);
        t.md_link = fg(accent);
        t.md_code = fg(ok);
        t.text = fg(text);
        t.dim = fg(muted);
        t.muted = fg(muted);
        t.thinking_text = fg(muted);
        t.success = fg(ok);
        t.tool_success = fg(ok);
        t.warning = fg(warn);
        t.tool_pending = fg(warn);
        t.error = fg(error);
        t.tool_error = fg(error);
        t.border = fg(selected);
        t.user_bg = bg(surface);
        t.surface_elevated = bg(surface);
        t.selected_bg = bg(selected);
        t.diff_add_bg = bg(d_add);
        t.diff_del_bg = bg(d_del);
        t.diff_add_hi_bg = bg(d_add_hi);
        t.diff_del_hi_bg = bg(d_del_hi);
        t.syn_keyword = fg(s_kw);
        t.syn_function = fg(s_fn);
        t.syn_string = fg(s_str);
        t.syn_type = fg(s_ty);
        t.syn_number = fg(s_num);
        t.syn_comment = fg(s_com)
            .strip_prefix("\x1b[")
            .map(|r| format!("\x1b[3;{r}"))
            .unwrap_or_default();
        t
    }

    fn is_explicit_path(name_or_path: &str) -> bool {
        name_or_path.contains('/')
            || name_or_path.contains('\\')
            || name_or_path.starts_with('.')
            || name_or_path.to_ascii_lowercase().ends_with(".json")
            || Path::new(name_or_path).is_absolute()
    }

    /// Try to load a theme by built-in preset name, `~/.mehh/agent/themes/<name>.json`,
    /// or an explicit file path. Distinguishes missing named presets from IO/parse errors
    /// on explicit paths or existing theme files, and strips any leading UTF-8 BOM.
    pub fn try_load(name_or_path: &str) -> Result<Theme, String> {
        let name_str = name_or_path.trim();
        if name_str.is_empty() {
            return Err("Theme name or path is empty".to_string());
        }

        let mut theme = Self::from_name(name_str);
        let direct_path = Path::new(name_str);
        let explicit = Self::is_explicit_path(name_str);

        let file_path = if explicit {
            direct_path.to_path_buf()
        } else {
            match Self::theme_file_path(name_str) {
                Some(p) => p,
                None => {
                    return if Self::PRESETS.contains(&name_str.to_ascii_lowercase().as_str()) {
                        Ok(theme)
                    } else {
                        Err(format!("Theme '{name_str}' not found"))
                    };
                }
            }
        };

        let content = match std::fs::read_to_string(&file_path) {
            Ok(c) => c,
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => {
                return if Self::PRESETS.contains(&name_str.to_ascii_lowercase().as_str()) {
                    Ok(theme)
                } else {
                    Err(format!("Theme '{name_str}' not found"))
                };
            }
            Err(e) => {
                return Err(format!(
                    "Failed to read theme '{}': {e}",
                    file_path.display()
                ));
            }
        };

        let clean = content.strip_prefix('\u{feff}').unwrap_or(&content);
        let val: serde_json::Value = serde_json::from_str(clean)
            .map_err(|e| format!("Failed to parse theme '{}': {e}", file_path.display()))?;
        if !val.is_object() {
            return Err(format!(
                "Invalid theme '{}': expected JSON object",
                file_path.display()
            ));
        }

        Self::apply_json_value(&mut theme, &val);
        Ok(theme)
    }

    fn load_raw(name: Option<&str>) -> Self {
        match name {
            Some(n) if !n.trim().is_empty() => {
                let n = n.trim();
                Self::try_load(n).unwrap_or_else(|_| Self::from_name(n))
            }
            _ => Self::dark(),
        }
    }

    /// Load a theme by name: checks `~/.mehh/agent/themes/<name>.json` (or a direct path),
    /// supporting `#rrggbb` hex colors converted to `\x1b[38;2;r;g;bm` or valid SGR escapes,
    /// falling back to `Theme::from_name(...)` / `Theme::dark()`.
    /// Honors `NO_COLOR` and `TERM=dumb` automatically by downgrading to `ColorProfile::None`.
    pub fn load(name: Option<&str>) -> Self {
        let base = Self::load_raw(name);
        if ColorProfile::from_env() == ColorProfile::None {
            base.with_color_profile(ColorProfile::None)
        } else {
            base
        }
    }

    /// Load a theme configured for the active terminal environment (`ColorProfile::from_env()`).
    pub fn load_for_terminal(name: Option<&str>) -> Self {
        Self::load_raw(name).with_color_profile(ColorProfile::from_env())
    }

    /// Try to load a theme and adapt it for the active terminal environment (`ColorProfile::from_env()`).
    pub fn try_load_for_terminal(name_or_path: &str) -> Result<Self, String> {
        Self::try_load(name_or_path).map(|t| t.with_color_profile(ColorProfile::from_env()))
    }

    /// Return a copy of this theme adapted to `profile` (downsampling RGB SGR sequences or
    /// stripping all SGR tokens when `ColorProfile::None`).
    fn for_each_token_mut(&mut self, mut f: impl FnMut(&mut String)) {
        // Exhaustive destructure guarantees newly added Theme color fields never miss downsampling or NO_COLOR stripping.
        let Self {
            name: _,
            accent,
            border,
            border_accent,
            border_muted,
            success,
            error,
            warning,
            muted,
            dim,
            text,
            thinking_text,
            user_prefix,
            user_bg,
            surface_elevated,
            diff_add_bg,
            diff_del_bg,
            diff_add_hi_bg,
            diff_del_hi_bg,
            syn_keyword,
            syn_function,
            syn_string,
            syn_type,
            syn_number,
            syn_comment,
            tool_pending,
            tool_success,
            tool_error,
            selected_bg,
            md_heading,
            md_code,
            md_quote,
            md_link,
            color_profile: _,
        } = self;
        for tok in [
            accent,
            border,
            border_accent,
            border_muted,
            success,
            error,
            warning,
            muted,
            dim,
            text,
            thinking_text,
            user_prefix,
            user_bg,
            surface_elevated,
            diff_add_bg,
            diff_del_bg,
            diff_add_hi_bg,
            diff_del_hi_bg,
            syn_keyword,
            syn_function,
            syn_string,
            syn_type,
            syn_number,
            syn_comment,
            tool_pending,
            tool_success,
            tool_error,
            selected_bg,
            md_heading,
            md_code,
            md_quote,
            md_link,
        ] {
            f(tok);
        }
    }

    pub fn with_color_profile(mut self, profile: ColorProfile) -> Self {
        self.color_profile = profile;
        if profile == ColorProfile::TrueColor {
            return self;
        }
        self.for_each_token_mut(|tok| {
            *tok = downsample_sgr_token(tok, profile);
        });
        self
    }

    /// SGR reset sequence for the active color profile (`""` when `ColorProfile::None`).
    pub fn reset(&self) -> &'static str {
        self.sgr("\x1b[0m")
    }

    /// SGR bold enable sequence (`""` when `ColorProfile::None`).
    pub fn bold_open(&self) -> &'static str {
        self.sgr("\x1b[1m")
    }

    /// SGR bold reset sequence (`""` when `ColorProfile::None`).
    pub fn bold_close(&self) -> &'static str {
        self.sgr("\x1b[22m")
    }

    /// SGR dim enable sequence (`""` when `ColorProfile::None`).
    pub fn dim_open(&self) -> &'static str {
        self.sgr("\x1b[2m")
    }

    /// SGR italic enable sequence (`""` when `ColorProfile::None`).
    pub fn italic_open(&self) -> &'static str {
        self.sgr("\x1b[3m")
    }

    /// SGR italic reset sequence (`""` when `ColorProfile::None`).
    pub fn italic_close(&self) -> &'static str {
        self.sgr("\x1b[23m")
    }

    /// SGR strikethrough enable sequence (`""` when `ColorProfile::None`).
    pub fn strike_open(&self) -> &'static str {
        self.sgr("\x1b[9m")
    }

    /// SGR strikethrough reset sequence (`""` when `ColorProfile::None`).
    pub fn strike_close(&self) -> &'static str {
        self.sgr("\x1b[29m")
    }

    /// Fallback heading SGR when `md_heading` is unset (`""` when `ColorProfile::None`).
    pub fn heading_primary_fallback(&self) -> &'static str {
        self.sgr("\x1b[1;36m")
    }

    /// Fallback link SGR when `md_link` is unset (`""` when `ColorProfile::None`).
    pub fn link_fallback(&self) -> &'static str {
        self.sgr("\x1b[4;34m")
    }

    /// Return `code` if color/SGR output is enabled, or `""` under `ColorProfile::None`.
    pub fn sgr(&self, code: &'static str) -> &'static str {
        if self.color_profile == ColorProfile::None {
            ""
        } else {
            code
        }
    }

    #[cfg(test)]
    fn theme_file_path_for_os(
        name: &str,
        is_windows: bool,
        home: Option<&std::ffi::OsStr>,
        userprofile: Option<&std::ffi::OsStr>,
    ) -> Option<PathBuf> {
        Self::theme_file_path_for_os_with_drive(name, is_windows, home, userprofile, None, None)
    }

    fn theme_file_path_for_os_with_drive(
        name: &str,
        is_windows: bool,
        home: Option<&std::ffi::OsStr>,
        userprofile: Option<&std::ffi::OsStr>,
        homedrive: Option<&std::ffi::OsStr>,
        homepath: Option<&std::ffi::OsStr>,
    ) -> Option<PathBuf> {
        let non_empty = |v: Option<&std::ffi::OsStr>| {
            v.and_then(|s| match s.to_str() {
                Some(t) => {
                    let t = t.trim();
                    (!t.is_empty()).then(|| PathBuf::from(t))
                }
                None => (!s.is_empty()).then(|| PathBuf::from(s)),
            })
        };
        let drive_home = || -> Option<PathBuf> {
            let clean_part = |val: Option<&std::ffi::OsStr>| -> Option<std::ffi::OsString> {
                let s = val?;
                match s.to_str() {
                    Some(t) => {
                        let t = t.trim();
                        (!t.is_empty()).then(|| std::ffi::OsString::from(t))
                    }
                    None => (!s.is_empty()).then(|| s.to_os_string()),
                }
            };
            let mut combined = clean_part(homedrive)?;
            let p = clean_part(homepath)?;
            combined.push(p);
            Some(PathBuf::from(combined))
        };
        let dir = if is_windows {
            non_empty(userprofile)
                .or_else(|| non_empty(home))
                .or_else(drive_home)?
        } else {
            non_empty(home).or_else(|| non_empty(userprofile))?
        };
        let filename = if name.ends_with(".json") {
            name.to_string()
        } else {
            format!("{name}.json")
        };
        Some(dir.join(".mehh").join("agent").join("themes").join(filename))
    }

    fn theme_file_path(name: &str) -> Option<PathBuf> {
        let home = std::env::var_os("HOME");
        let userprofile = std::env::var_os("USERPROFILE");
        let homedrive = std::env::var_os("HOMEDRIVE");
        let homepath = std::env::var_os("HOMEPATH");
        Self::theme_file_path_for_os_with_drive(
            name,
            cfg!(windows),
            home.as_deref(),
            userprofile.as_deref(),
            homedrive.as_deref(),
            homepath.as_deref(),
        )
    }

    fn apply_json_value(theme: &mut Theme, val: &serde_json::Value) {
        let obj = match val.as_object() {
            Some(o) => o,
            None => return,
        };

        if let Some(n) = obj.get("name").and_then(|v| v.as_str()) {
            let clean_name = crate::ansi::sanitize_terminal_text(n, false);
            if !clean_name.trim().is_empty() {
                theme.name = clean_name;
            }
        }

        let vars = obj.get("vars").and_then(|v| v.as_object());
        let colors = obj.get("colors").and_then(|v| v.as_object()).unwrap_or(obj);

        let get_color = |camel: &str, snake: &str, is_bg: bool| -> Option<String> {
            let mut raw = colors
                .get(camel)
                .or_else(|| colors.get(snake))
                .and_then(|v| v.as_str())?;

            // Resolve variable references up to 8 hops with cycle detection
            if let Some(v_obj) = vars {
                for step in 0..8 {
                    match v_obj.get(raw).and_then(|v| v.as_str()) {
                        Some(resolved) if resolved == raw => return None,
                        Some(resolved) => {
                            raw = resolved;
                            if step == 7 && v_obj.contains_key(raw) {
                                return None;
                            }
                        }
                        None => break,
                    }
                }
            }

            resolve_color_value(raw, is_bg)
        };

        macro_rules! apply_color {
            ($field:ident, $camel:expr, $snake:expr, $is_bg:expr) => {
                if let Some(c) = get_color($camel, $snake, $is_bg) {
                    theme.$field = c;
                }
            };
        }

        apply_color!(accent, "accent", "accent", false);
        apply_color!(border, "border", "border", false);
        apply_color!(border_accent, "borderAccent", "border_accent", false);
        apply_color!(border_muted, "borderMuted", "border_muted", false);
        apply_color!(success, "success", "success", false);
        apply_color!(error, "error", "error", false);
        apply_color!(warning, "warning", "warning", false);
        apply_color!(muted, "muted", "muted", false);
        apply_color!(dim, "dim", "dim", false);
        apply_color!(text, "text", "text", false);
        apply_color!(thinking_text, "thinkingText", "thinking_text", false);
        apply_color!(user_prefix, "userPrefix", "user_prefix", false);
        apply_color!(user_bg, "userBg", "user_bg", true);
        apply_color!(diff_add_bg, "diffAddBg", "diff_add_bg", true);
        apply_color!(diff_del_bg, "diffDelBg", "diff_del_bg", true);
        apply_color!(diff_add_hi_bg, "diffAddHiBg", "diff_add_hi_bg", true);
        apply_color!(diff_del_hi_bg, "diffDelHiBg", "diff_del_hi_bg", true);
        apply_color!(syn_keyword, "synKeyword", "syn_keyword", false);
        apply_color!(syn_function, "synFunction", "syn_function", false);
        apply_color!(syn_string, "synString", "syn_string", false);
        apply_color!(syn_type, "synType", "syn_type", false);
        apply_color!(syn_number, "synNumber", "syn_number", false);
        apply_color!(syn_comment, "synComment", "syn_comment", false);
        apply_color!(tool_pending, "toolPending", "tool_pending", false);
        apply_color!(tool_success, "toolSuccess", "tool_success", false);
        apply_color!(tool_error, "toolError", "tool_error", false);
        apply_color!(selected_bg, "selectedBg", "selected_bg", true);
        apply_color!(surface_elevated, "surfaceElevated", "surface_elevated", true);
        apply_color!(md_heading, "mdHeading", "md_heading", false);
        apply_color!(md_code, "mdCode", "md_code", false);
        apply_color!(md_quote, "mdQuote", "md_quote", false);
        apply_color!(md_link, "mdLink", "md_link", false);
    }

    /// Wrap `text` with `color_code` and `self.reset()` if colored output is active.
    pub fn fg(&self, color_code: &str, text: &str) -> String {
        if self.color_profile == ColorProfile::None || color_code.is_empty() {
            return text.to_string();
        }
        let reset = self.reset();
        let mut out = String::with_capacity(color_code.len() + text.len() + reset.len());
        out.push_str(color_code);
        out.push_str(text);
        out.push_str(reset);
        out
    }

    /// Wrap `text` with `color_code` (background) and reset `\x1b[0m` if `color_code` is non-empty.
    pub fn bg(&self, color_code: &str, text: &str) -> String {
        self.fg(color_code, text)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn mehhcat_palette_uses_theme_tokens() {
        let dark = Theme::dark();
        assert_eq!(dark.accent, hex_to_fg_ansi("#B4A1FF").unwrap());
        assert_eq!(dark.success, hex_to_fg_ansi("#78E6C3").unwrap());
        assert_eq!(dark.border_accent, dark.accent);
        assert_eq!(dark.tool_success, dark.success);
        assert_ne!(Theme::light().accent, dark.accent);
        let plain = dark.with_color_profile(ColorProfile::None);
        assert!(plain.accent.is_empty() && plain.success.is_empty());
    }

    #[test]
    fn contrast_tokens_match_spec() {
        assert_eq!(Theme::dark().dim, "\x1b[38;2;142;142;152m");
        assert_eq!(Theme::dark().muted, "\x1b[38;2;161;161;170m");
        assert_eq!(Theme::light().dim, "\x1b[38;2;100;100;110m");
        assert_eq!(Theme::dark().surface_elevated, "\x1b[48;2;30;32;40m");
        assert_eq!(Theme::light().surface_elevated, "\x1b[48;2;244;244;245m");
    }

    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) struct TempFileGuard(pub(crate) std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn custom_theme_without_surface_elevated_loads() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempFileGuard(
            std::env::temp_dir().join(format!("mehh-theme-test-{}.json", std::process::id())),
        );
        std::fs::write(&tmp.0, r##"{"name":"custom","colors":{"dim":"#123456"}}"##).unwrap();
        let t = Theme::try_load(tmp.0.to_str().unwrap()).unwrap();
        assert_eq!(t.name, "custom");
        assert_eq!(t.dim, "\x1b[38;2;18;52;86m");
        assert_eq!(t.surface_elevated, Theme::dark().surface_elevated);
    }

    #[test]
    fn theme_load_strips_utf8_bom() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempFileGuard(
            std::env::temp_dir().join(format!("mehh-theme-bom-{}.json", std::process::id())),
        );
        std::fs::write(&tmp.0, "\u{feff}{\"name\":\"bommed\",\"accent\":\"#112233\"}").unwrap();
        let t = Theme::try_load(tmp.0.to_str().unwrap()).unwrap();
        assert_eq!(t.name, "bommed");
        assert_eq!(t.accent, "\x1b[38;2;17;34;51m");
    }

    #[test]
    fn try_load_distinguishes_presets_from_explicit_path_and_parse_errors() {
        // Built-in named presets succeed without an explicit file unless overridden on disk
        assert!(Theme::try_load("dark").is_ok());
        assert!(Theme::try_load("light").is_ok());

        // Missing explicit path returns Err
        let missing = std::env::temp_dir().join(format!("mehh-missing-theme-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        let err = Theme::try_load(missing.to_str().unwrap()).unwrap_err();
        assert!(err.contains("Failed to read theme"), "{err}");

        // Invalid JSON at explicit path returns Err
        let bad_json = TempFileGuard(
            std::env::temp_dir().join(format!("mehh-bad-theme-{}.json", std::process::id())),
        );
        std::fs::write(&bad_json.0, "{not valid json").unwrap();
        let parse_err = Theme::try_load(bad_json.0.to_str().unwrap()).unwrap_err();
        assert!(parse_err.contains("Failed to parse theme"), "{parse_err}");

        // Unknown non-path name returns Err
        assert!(Theme::try_load("definitely_missing_preset_98765").is_err());
    }

    #[test]
    fn resolve_color_value_rejects_non_sgr_and_arbitrary_strings() {
        assert_eq!(
            resolve_color_value("\x1b[38;2;10;20;30m", false).as_deref(),
            Some("\x1b[38;2;10;20;30m")
        );
        assert_eq!(
            resolve_color_value("\x1b[1m\x1b[35m", false).as_deref(),
            Some("\x1b[1m\x1b[35m")
        );
        assert_eq!(
            resolve_color_value("\x1b[38:2::10:20:30m", false).as_deref(),
            Some("\x1b[38:2::10:20:30m")
        );
        assert_eq!(resolve_color_value("", false).as_deref(), Some(""));
        assert_eq!(resolve_color_value("\x1b[2J", false), None);
        assert_eq!(resolve_color_value("\x1b]0;pwned\x07", false), None);
        assert_eq!(resolve_color_value("arbitrary-text", false), None);
    }

    #[test]
    fn invalid_color_preserves_default_and_vars_resolve_multi_hop_with_cycle_guard() {
        let mut theme = Theme::dark();
        let default_accent = theme.accent.clone();
        let val: serde_json::Value = serde_json::from_str(
            r##"{
                "vars": {
                    "a": "b",
                    "b": "#112233",
                    "loop1": "loop2",
                    "loop2": "loop1",
                    "red": "blue",
                    "blue": "red"
                },
                "colors": {
                    "accent": "#gggggg",
                    "success": "a",
                    "warning": "loop1",
                    "error": "red",
                    "muted": ""
                }
            }"##,
        )
        .unwrap();
        Theme::apply_json_value(&mut theme, &val);
        assert_eq!(theme.accent, default_accent, "invalid color must keep default");
        assert_eq!(theme.success, "\x1b[38;2;17;34;51m");
        assert_eq!(theme.warning, Theme::dark().warning, "cyclic var must keep default");
        assert_eq!(theme.error, Theme::dark().error, "named-color cyclic var must keep default");
        assert_eq!(theme.muted, "", "explicit empty string must disable color");
    }

    #[test]
    fn try_load_ignores_bare_cwd_file_but_allows_explicit_relative_path() {
        static CWD_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct CwdGuard {
            orig: PathBuf,
            dir: PathBuf,
        }
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.orig);
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let _lock = CWD_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let orig = std::env::current_dir().unwrap();
        let dir = std::env::temp_dir().join(format!("mehh-theme-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("dark"),
            r##"{"name":"shadowed","accent":"#112233"}"##,
        )
        .unwrap();

        let _guard = CwdGuard {
            orig,
            dir: dir.clone(),
        };
        std::env::set_current_dir(&dir).unwrap();

        let bare = Theme::try_load("dark").expect("bare dark preset should load");
        assert_ne!(bare.name, "shadowed");
        assert_ne!(bare.accent, "\x1b[38;2;17;34;51m");

        let explicit = Theme::try_load("./dark").expect("explicit ./dark path should load");
        assert_eq!(explicit.name, "shadowed");
        assert_eq!(explicit.accent, "\x1b[38;2;17;34;51m");
    }

    #[test]
    fn try_load_sanitizes_theme_name_control_and_escape_sequences() {
        let p1 = TempFileGuard(
            std::env::temp_dir().join(format!("mehh-theme-name-1-{}.json", std::process::id())),
        );
        std::fs::write(
            &p1.0,
            "{\"name\":\"Evil\\u001b]0;pwn\\u0007\\u001b[31mTheme\\u202e\",\"accent\":\"#112233\"}",
        )
        .unwrap();
        let t1 = Theme::try_load(p1.0.to_str().unwrap()).unwrap();
        assert_eq!(t1.name, "EvilTheme");

        let p2 = TempFileGuard(
            std::env::temp_dir().join(format!("mehh-theme-name-2-{}.json", std::process::id())),
        );
        std::fs::write(
            &p2.0,
            "{\"name\":\"\\u001b]0;only-osc\\u0007\",\"accent\":\"#112233\"}",
        )
        .unwrap();
        let t2 = Theme::try_load(p2.0.to_str().unwrap()).unwrap();
        assert!(!t2.name.trim().is_empty());
        assert!(!t2.name.contains("only-osc"));
    }

    #[test]
    fn theme_file_path_for_os_prefers_home_on_unix_and_userprofile_on_windows() {
        use std::ffi::OsStr;
        let unix_path = Theme::theme_file_path_for_os(
            "custom",
            false,
            Some(OsStr::new("/home/alice")),
            Some(OsStr::new("C:\\Users\\bob")),
        );
        assert_eq!(
            unix_path,
            Some(
                PathBuf::from("/home/alice")
                    .join(".mehh")
                    .join("agent")
                    .join("themes")
                    .join("custom.json")
            )
        );
        let win_path = Theme::theme_file_path_for_os(
            "custom.json",
            true,
            Some(OsStr::new("/home/alice")),
            Some(OsStr::new("C:\\Users\\bob")),
        );
        assert_eq!(
            win_path,
            Some(
                PathBuf::from("C:\\Users\\bob")
                    .join(".mehh")
                    .join("agent")
                    .join("themes")
                    .join("custom.json")
            )
        );
        assert_eq!(
            Theme::theme_file_path_for_os("custom", true, None, Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn color_profile_respects_no_color_and_term_dumb() {
        assert_eq!(
            ColorProfile::from_env_vars(Some("1"), Some("xterm-256color"), Some("truecolor")),
            ColorProfile::None
        );
        // Empty NO_COLOR= does NOT disable colors per no-color.org.
        assert_eq!(
            ColorProfile::from_env_vars(Some(""), Some("xterm-256color"), Some("truecolor")),
            ColorProfile::TrueColor
        );
        assert_eq!(
            ColorProfile::from_env_vars(None, Some("dumb"), Some("truecolor")),
            ColorProfile::None
        );
        assert_eq!(
            ColorProfile::from_env_vars(None, Some("xterm-256color"), None),
            ColorProfile::Ansi256
        );
        assert_eq!(
            ColorProfile::from_env_vars(None, Some("vt100"), None),
            ColorProfile::Ansi16
        );
    }

    #[test]
    fn theme_with_color_profile_none_emits_zero_sgr_across_select_list_and_markdown() {
        let mut plain_theme = Theme::dark().with_color_profile(ColorProfile::None);
        assert_eq!(plain_theme.color_profile, ColorProfile::None);
        assert_eq!(plain_theme.reset(), "");
        assert_eq!(plain_theme.bold_open(), "");
        plain_theme.for_each_token_mut(|tok| {
            assert!(tok.is_empty(), "NO_COLOR theme token leaked SGR: {tok:?}");
        });

        let md = crate::render_markdown(
            "# Title\n\n- **bold** _italic_ ~~strike~~ `code` [link](https://example.com)\n\n```rust\npub fn hi() { let x = 1; }\n```\n\n> quote\n\n| a | b |\n| - | - |\n| 1 | 2 |\n",
            &plain_theme,
            60,
        );
        for line in &md {
            assert!(
                !line.contains("\x1b["),
                "NO_COLOR markdown leaked SGR escape: {line:?}"
            );
        }

        let list = crate::SelectList::new(
            vec![crate::SelectItem::new("a", "Alpha").with_description("First")],
            5,
        );
        let list_lines = list.render_with_filtered(40, &plain_theme, 5, &[0]).0;
        for line in &list_lines {
            assert!(
                !line.contains("\x1b["),
                "NO_COLOR SelectList leaked SGR escape: {line:?}"
            );
            assert_eq!(crate::visible_width(line), 40);
        }

        let ansi256 = Theme::dark().with_color_profile(ColorProfile::Ansi256);
        assert!(ansi256.accent.contains("38;5;"), "{}", ansi256.accent);
        let ansi16 = Theme::dark().with_color_profile(ColorProfile::Ansi16);
        assert!(!ansi16.accent.contains("38;2;"), "{}", ansi16.accent);
        assert!(!ansi16.accent.contains("38;5;"), "{}", ansi16.accent);
    }

    #[test]
    fn light_theme_thinking_text_differs_from_dark_mode_for_bright_terminal_contrast() {
        assert_ne!(
            Theme::light().thinking_text,
            Theme::dark().thinking_text,
            "light theme thinking_text must not reuse dark mode RGB"
        );
    }

    #[test]
    fn settings_list_and_try_load_for_terminal_respect_no_color() {
        let plain = Theme::dark().with_color_profile(ColorProfile::None);
        let sl = crate::SettingsList::new(
            vec![
                crate::SettingItem::new("thinking", "Thinking", "off")
                    .with_values(vec!["off".into(), "high".into()]),
            ],
            5,
        );
        let (lines, _, _) = sl.render_with_row_map_themed(50, &plain, None);
        for line in &lines {
            assert!(!line.contains("\x1b["), "SettingsList leaked SGR under NO_COLOR: {line:?}");
        }

        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct NoColorGuard(Option<String>);
        impl Drop for NoColorGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var("NO_COLOR", v),
                    None => std::env::remove_var("NO_COLOR"),
                }
            }
        }
        let guard = NoColorGuard(std::env::var("NO_COLOR").ok());
        std::env::set_var("NO_COLOR", "1");
        let loaded = Theme::try_load_for_terminal("light").unwrap();
        assert_eq!(loaded.color_profile, ColorProfile::None);
        assert_eq!(loaded.accent, "");
        drop(guard);
    }

    #[test]
    fn theme_fg_respects_color_profile_none_even_with_non_empty_code() {
        let plain = Theme::dark().with_color_profile(ColorProfile::None);
        assert_eq!(plain.fg("\x1b[31m", "hello"), "hello");
        assert_eq!(plain.bg("\x1b[41m", "world"), "world");
    }

    #[test]
    fn convert_sgr_params_downgrades_colon_rgb_and_256_color() {
        assert_eq!(convert_sgr_params("38:2::255:0:0", ColorProfile::Ansi256), "38;5;196");
        assert_eq!(convert_sgr_params("48:2:0:255:0", ColorProfile::Ansi256), "48;5;46");
        assert_eq!(convert_sgr_params("38:5:196", ColorProfile::Ansi16), "91");
        assert_eq!(convert_sgr_params("38;5;196", ColorProfile::Ansi16), "91");
        assert_eq!(convert_sgr_params("48;5;21", ColorProfile::Ansi16), "104");
        assert_eq!(convert_sgr_params("38:2::255:0:0", ColorProfile::Ansi16), "91");
    }

    #[test]
    fn json_override_supports_diff_hi_and_syntax_tokens_in_camel_and_snake_case() {
        let mut camel = Theme::dark();
        let val_camel: serde_json::Value = serde_json::from_str(
            r##"{
                "colors": {
                    "diffAddHiBg": "#010203",
                    "diffDelHiBg": "#040506",
                    "synKeyword": "#111213",
                    "synFunction": "#141516",
                    "synString": "#171819",
                    "synType": "#1a1b1c",
                    "synNumber": "#1d1e1f",
                    "synComment": ""
                }
            }"##,
        )
        .unwrap();
        Theme::apply_json_value(&mut camel, &val_camel);
        assert_eq!(camel.diff_add_hi_bg, "\x1b[48;2;1;2;3m");
        assert_eq!(camel.diff_del_hi_bg, "\x1b[48;2;4;5;6m");
        assert_eq!(camel.syn_keyword, "\x1b[38;2;17;18;19m");
        assert_eq!(camel.syn_function, "\x1b[38;2;20;21;22m");
        assert_eq!(camel.syn_string, "\x1b[38;2;23;24;25m");
        assert_eq!(camel.syn_type, "\x1b[38;2;26;27;28m");
        assert_eq!(camel.syn_number, "\x1b[38;2;29;30;31m");
        assert_eq!(camel.syn_comment, "");

        let mut snake = Theme::dark();
        let val_snake: serde_json::Value = serde_json::from_str(
            r##"{
                "colors": {
                    "diff_add_hi_bg": "#0a0b0c",
                    "diff_del_hi_bg": "#0d0e0f",
                    "syn_keyword": "#212223",
                    "syn_function": "#242526",
                    "syn_string": "#272829",
                    "syn_type": "#2a2b2c",
                    "syn_number": "#2d2e2f",
                    "syn_comment": "#313233"
                }
            }"##,
        )
        .unwrap();
        Theme::apply_json_value(&mut snake, &val_snake);
        assert_eq!(snake.diff_add_hi_bg, "\x1b[48;2;10;11;12m");
        assert_eq!(snake.diff_del_hi_bg, "\x1b[48;2;13;14;15m");
        assert_eq!(snake.syn_keyword, "\x1b[38;2;33;34;35m");
        assert_eq!(snake.syn_function, "\x1b[38;2;36;37;38m");
        assert_eq!(snake.syn_string, "\x1b[38;2;39;40;41m");
        assert_eq!(snake.syn_type, "\x1b[38;2;42;43;44m");
        assert_eq!(snake.syn_number, "\x1b[38;2;45;46;47m");
        assert_eq!(snake.syn_comment, "\x1b[38;2;49;50;51m");
    }

    #[test]
    fn all_presets_downsample_cleanly_and_meet_wcag_contrast_on_surface_elevated() {
        fn parse_sgr_rgb(sgr: &str) -> (u8, u8, u8) {
            let inner = sgr
                .strip_prefix("\x1b[")
                .and_then(|s| s.strip_suffix('m'))
                .unwrap_or_else(|| panic!("invalid SGR: {sgr:?}"));
            let parts: Vec<&str> = inner.split(';').collect();
            for w in parts.windows(5) {
                if (w[0] == "38" || w[0] == "48") && w[1] == "2" {
                    return (
                        w[2].parse().unwrap(),
                        w[3].parse().unwrap(),
                        w[4].parse().unwrap(),
                    );
                }
            }
            panic!("missing RGB tuple in SGR: {sgr:?}");
        }
        fn rel_lum((r, g, b): (u8, u8, u8)) -> f64 {
            let ch = |v: u8| {
                let s = f64::from(v) / 255.0;
                if s <= 0.04045 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
        }
        fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
            let la = rel_lum(a);
            let lb = rel_lum(b);
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        }

        for &preset in Theme::PRESETS {
            let t = Theme::from_name(preset);
            assert!(
                t.syn_comment.starts_with("\x1b[3;"),
                "{preset} syn_comment must be italic: {:?}",
                t.syn_comment
            );
            let bg = parse_sgr_rgb(&t.surface_elevated);
            for (label, tok) in [
                ("syn_keyword", &t.syn_keyword),
                ("syn_function", &t.syn_function),
                ("syn_string", &t.syn_string),
                ("syn_type", &t.syn_type),
                ("syn_number", &t.syn_number),
                ("syn_comment", &t.syn_comment),
                ("md_code", &t.md_code),
            ] {
                let ratio = contrast(parse_sgr_rgb(tok), bg);
                assert!(
                    ratio >= 4.5,
                    "{preset}.{label} contrast {ratio:.2}:1 < 4.5 ({tok:?} on {:?})",
                    t.surface_elevated
                );
            }

            let mut none = t.clone().with_color_profile(ColorProfile::None);
            none.for_each_token_mut(|tok| {
                assert!(tok.is_empty(), "{preset} None leaked SGR: {tok:?}");
            });

            let mut p256 = t.clone().with_color_profile(ColorProfile::Ansi256);
            p256.for_each_token_mut(|tok| {
                assert!(!tok.contains(";2;"), "{preset} Ansi256 leaked RGB: {tok:?}");
            });
            assert!(
                p256.syn_comment.starts_with("\x1b[3;38;5;"),
                "{preset} Ansi256 lost italic: {:?}",
                p256.syn_comment
            );

            let mut p16 = t.clone().with_color_profile(ColorProfile::Ansi16);
            p16.for_each_token_mut(|tok| {
                assert!(!tok.contains(";2;") && !tok.contains(";5;"), "{preset} Ansi16 leaked extended SGR: {tok:?}");
            });
            assert!(
                p16.syn_comment.starts_with("\x1b[3;"),
                "{preset} Ansi16 lost italic: {:?}",
                p16.syn_comment
            );
        }

        // Distinct syn_function vs syn_number on dark and light
        assert_ne!(Theme::dark().syn_function, Theme::dark().syn_number);
        assert_ne!(Theme::light().syn_function, Theme::light().syn_number);
    }
}

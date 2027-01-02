use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellParseMode {
    Posix,
    WindowsPowerShell,
    Cmd,
}

impl ShellParseMode {
    pub(super) fn modes_for_tool(tool_name: &str) -> &'static [Self] {
        if cfg!(windows) && mehh_execpolicy::executable_key(tool_name) == "bash" {
            return &[Self::WindowsPowerShell, Self::Posix];
        }
        match mehh_execpolicy::ShellDialect::for_tool(tool_name) {
            mehh_execpolicy::ShellDialect::Posix => &[Self::Posix],
            mehh_execpolicy::ShellDialect::PowerShell => &[Self::WindowsPowerShell],
            mehh_execpolicy::ShellDialect::Cmd => &[Self::Cmd],
        }
    }
}

use mehh_execpolicy::PosixCaseTracker;

enum SubshellKind {
    DollarParen {
        paren_depth: usize,
        case_tracker: PosixCaseTracker,
    },
    Backtick,
}

struct SavedShellFrame {
    seg: Vec<String>,
    word: String,
    in_double: bool,
    kind: SubshellKind,
}

fn is_ps_single_quote_char(c: char) -> bool {
    c == '\'' || matches!(c, '\u{2018}'..='\u{201B}')
}

fn is_ps_double_quote_char(c: char) -> bool {
    c == '"' || matches!(c, '\u{201C}'..='\u{201E}')
}

pub(super) struct ShellParseOverflow;

fn extract_paren_subshell_str(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    mode: ShellParseMode,
    parse_depth: usize,
    overflowed: &mut bool,
) -> String {
    if parse_depth >= MAX_SHELL_PARSER_DEPTH {
        *overflowed = true;
        return String::new();
    }
    let mut inner = String::new();
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut at_word_start = true;
    let mut case_tracker = PosixCaseTracker::new();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                inner.push(c);
                let is_close = if mode == ShellParseMode::WindowsPowerShell {
                    is_ps_single_quote_char(c)
                } else {
                    c == '\''
                };
                if is_close {
                    if mode == ShellParseMode::WindowsPowerShell
                        && chars.peek().is_some_and(|&n| is_ps_single_quote_char(n))
                    {
                        if let Some(nq) = chars.next() {
                            inner.push(nq);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                }
            }
            Some('"') => {
                inner.push(c);
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') {
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    if parse_depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, parse_depth + 1, overflowed);
                        inner.push_str(&nested);
                        inner.push(')');
                        if *overflowed {
                            return inner;
                        }
                    } else {
                        *overflowed = true;
                        return inner;
                    }
                    continue;
                }
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') {
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    let mut dummy_scripts = Vec::new();
                    extract_braced_param_scripts(
                        chars,
                        mode,
                        true,
                        &mut inner,
                        &mut dummy_scripts,
                        parse_depth + 1,
                        overflowed,
                    );
                    if *overflowed {
                        return inner;
                    }
                    continue;
                }
                if c == '`' && mode == ShellParseMode::Posix {
                    let nested = extract_backtick_subshell_str(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    continue;
                }
                let is_close = if mode == ShellParseMode::WindowsPowerShell {
                    is_ps_double_quote_char(c)
                } else {
                    c == '"'
                };
                if is_close {
                    if mode == ShellParseMode::WindowsPowerShell
                        && chars.peek().is_some_and(|&n| is_ps_double_quote_char(n))
                    {
                        if let Some(nq) = chars.next() {
                            inner.push(nq);
                        }
                    } else {
                        quote = None;
                        at_word_start = false;
                    }
                } else if (c == '`' && mode == ShellParseMode::WindowsPowerShell)
                    || (c == '\\' && mode == ShellParseMode::Posix)
                {
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                }
            }
            _ => match c {
                '<' if mode == ShellParseMode::WindowsPowerShell && chars.peek() == Some(&'#') => {
                    inner.push(c);
                    if let Some(hash) = chars.next() {
                        inner.push(hash);
                    }
                    while let Some(comment_ch) = chars.next() {
                        inner.push(comment_ch);
                        if comment_ch == '#' && chars.peek() == Some(&'>') {
                            if let Some(gt) = chars.next() {
                                inner.push(gt);
                            }
                            break;
                        }
                    }
                    at_word_start = true;
                }
                '#' if mode != ShellParseMode::Cmd && at_word_start => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                    }
                    inner.push(c);
                    for comment_ch in chars.by_ref() {
                        inner.push(comment_ch);
                        if comment_ch == '\n' || comment_ch == '\r' {
                            break;
                        }
                    }
                    at_word_start = true;
                    case_tracker.set_at_cmd_pos(true);
                }
                '\'' if mode != ShellParseMode::Cmd => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if mode != ShellParseMode::WindowsPowerShell || at_word_start {
                        quote = Some('\'');
                    }
                    at_word_start = false;
                }
                c if mode == ShellParseMode::WindowsPowerShell && is_ps_single_quote_char(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some('\'');
                    }
                    at_word_start = false;
                }
                c if mode == ShellParseMode::WindowsPowerShell && is_ps_double_quote_char(c) => {
                    inner.push(c);
                    if at_word_start {
                        quote = Some('"');
                    }
                    at_word_start = false;
                }
                '"' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if mode != ShellParseMode::WindowsPowerShell || at_word_start {
                        quote = Some('"');
                    }
                    at_word_start = false;
                }
                ';' if mode == ShellParseMode::Posix
                    && case_tracker.in_body()
                    && matches!(chars.peek(), Some(';' | '&')) =>
                {
                    case_tracker.flush_word();
                    inner.push(c);
                    if let Some(next) = chars.next() {
                        inner.push(next);
                    }
                    case_tracker.next_pattern();
                    at_word_start = true;
                }
                '(' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            inner.push(c);
                            at_word_start = false;
                            continue;
                        }
                        case_tracker.set_at_cmd_pos(true);
                    }
                    depth += 1;
                    inner.push(c);
                    at_word_start = true;
                }
                ')' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            inner.push(c);
                            case_tracker.enter_body();
                            at_word_start = true;
                            continue;
                        }
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    inner.push(c);
                    at_word_start = false;
                }
                '\\' if mode == ShellParseMode::Posix => {
                    case_tracker.mark_non_keyword();
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '`' if mode == ShellParseMode::WindowsPowerShell => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '`' if mode == ShellParseMode::Posix => {
                    case_tracker.mark_non_keyword();
                    inner.push(c);
                    let nested = extract_backtick_subshell_str(chars);
                    inner.push_str(&nested);
                    inner.push('`');
                    at_word_start = false;
                }
                '^' if mode == ShellParseMode::Cmd => {
                    inner.push(c);
                    if let Some(esc) = chars.next() {
                        inner.push(esc);
                    }
                    at_word_start = false;
                }
                '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.mark_non_keyword();
                    }
                    inner.push(c);
                    if let Some(open) = chars.next() {
                        inner.push(open);
                    }
                    let mut dummy_scripts = Vec::new();
                    extract_braced_param_scripts(
                        chars,
                        mode,
                        false,
                        &mut inner,
                        &mut dummy_scripts,
                        parse_depth + 1,
                        overflowed,
                    );
                    if *overflowed {
                        return inner;
                    }
                    at_word_start = false;
                }
                c if c.is_whitespace() => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                    }
                    inner.push(c);
                    at_word_start = true;
                }
                ';' | '&' | '|' | '\n' | '\r' | '{' | '}' | '<' | '>' => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.flush_word();
                        if matches!(c, ';' | '&' | '|' | '\n' | '\r' | '{') {
                            case_tracker.set_at_cmd_pos(true);
                        }
                    }
                    inner.push(c);
                    at_word_start = true;
                }
                _ => {
                    if mode == ShellParseMode::Posix {
                        case_tracker.push_char(c);
                    }
                    inner.push(c);
                    at_word_start = false;
                }
            },
        }
    }
    inner
}

fn extract_backtick_subshell_str(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut inner = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c == '\\' {
            if let Some(esc) = chars.next() {
                inner.push(esc);
            }
        } else {
            inner.push(c);
        }
    }
    inner
}

fn extract_braced_param_scripts(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    mode: ShellParseMode,
    in_double_quotes: bool,
    out_word: &mut String,
    extra_scripts: &mut Vec<String>,
    depth: usize,
    overflowed: &mut bool,
) {
    if depth >= MAX_SHELL_PARSER_DEPTH {
        *overflowed = true;
        return;
    }
    let mut brace_depth = 1usize;
    if mode == ShellParseMode::WindowsPowerShell {
        // In PowerShell, `${...}` is a variable-name literal, so quotes do not delimit.
        while let Some(c) = chars.next() {
            out_word.push(c);
            match c {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                '`' => {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                }
                _ => {}
            }
        }
        return;
    }
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        out_word.push(c);
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if c == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') {
                    if let Some(open) = chars.next() {
                        out_word.push(open);
                    }
                    if depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, depth + 1, overflowed);
                        out_word.push_str(&nested);
                        out_word.push(')');
                        extra_scripts.push(nested);
                        if *overflowed {
                            return;
                        }
                    } else {
                        *overflowed = true;
                        return;
                    }
                } else if c == '`' && mode == ShellParseMode::Posix {
                    let nested = extract_backtick_subshell_str(chars);
                    out_word.push_str(&nested);
                    out_word.push('`');
                    extra_scripts.push(nested);
                } else if c == '\\' && mode == ShellParseMode::Posix {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                } else if c == '"' {
                    quote = None;
                }
            }
            _ => match c {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        break;
                    }
                }
                '\'' if mode != ShellParseMode::Cmd && !in_double_quotes => quote = Some('\''),
                '"' => quote = Some('"'),
                '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'(') => {
                    if let Some(open) = chars.next() {
                        out_word.push(open);
                    }
                    if depth < MAX_SHELL_PARSER_DEPTH {
                        let nested =
                            extract_paren_subshell_str(chars, mode, depth + 1, overflowed);
                        out_word.push_str(&nested);
                        out_word.push(')');
                        extra_scripts.push(nested);
                        if *overflowed {
                            return;
                        }
                    } else {
                        *overflowed = true;
                        return;
                    }
                }
                '`' if mode == ShellParseMode::Posix => {
                    let nested = extract_backtick_subshell_str(chars);
                    out_word.push_str(&nested);
                    out_word.push('`');
                    extra_scripts.push(nested);
                }
                '\\' if mode == ShellParseMode::Posix => {
                    if let Some(esc) = chars.next() {
                        out_word.push(esc);
                    }
                }
                _ => {}
            },
        }
    }
}

pub(super) fn split_shell_segments_checked(
    cmd: &str,
    mode: ShellParseMode,
    depth: usize,
) -> Result<Vec<Vec<String>>, ShellParseOverflow> {
    if depth > MAX_SHELL_PARSER_DEPTH {
        return Err(ShellParseOverflow);
    }
    let mut overflowed = false;
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut extra_scripts: Vec<String> = Vec::new();
    let mut current_seg: Vec<String> = Vec::new();
    let mut current_word = String::new();
    let mut has_word = false;
    let mut at_word_start = true;
    let mut in_single = false;
    let mut in_double = false;
    let mut brace_word_depth: usize = 0;
    let mut stack: Vec<SavedShellFrame> = Vec::new();
    let mut chars = cmd.chars().peekable();

    let flush_word = |word: &mut String, has_word: &mut bool, seg: &mut Vec<String>| {
        if *has_word || !word.is_empty() {
            seg.push(std::mem::take(word));
            *has_word = false;
        }
    };
    let flush_seg = |seg: &mut Vec<String>, segs: &mut Vec<Vec<String>>| {
        if !seg.is_empty() {
            segs.push(std::mem::take(seg));
        }
    };
    let pop_subshell = |frame: SavedShellFrame,
                        seg: &mut Vec<String>,
                        word: &mut String,
                        has_word: &mut bool,
                        double: &mut bool,
                        at_start: &mut bool| {
        *seg = frame.seg;
        *word = if frame.word.is_empty() {
            "__sub__".to_string()
        } else {
            frame.word
        };
        *has_word = true;
        *double = frame.in_double;
        *at_start = false;
        if !*double {
            flush_word(word, has_word, seg);
            *at_start = true;
        }
    };

    while let Some(ch) = chars.next() {
        if in_single {
            let is_close = if mode == ShellParseMode::WindowsPowerShell {
                is_ps_single_quote_char(ch)
            } else {
                ch == '\''
            };
            if is_close {
                if mode == ShellParseMode::WindowsPowerShell
                    && chars.peek().is_some_and(|&n| is_ps_single_quote_char(n))
                {
                    chars.next();
                    current_word.push('\'');
                } else {
                    in_single = false;
                }
            } else {
                current_word.push(ch);
            }
            at_word_start = false;
            continue;
        }
        if in_double {
            let is_close = if mode == ShellParseMode::WindowsPowerShell {
                is_ps_double_quote_char(ch)
            } else {
                ch == '"'
            };
            if is_close {
                if mode == ShellParseMode::WindowsPowerShell
                    && chars.peek().is_some_and(|&n| is_ps_double_quote_char(n))
                {
                    chars.next();
                    current_word.push('"');
                } else {
                    in_double = false;
                }
            } else if ch == '\\' {
                if mode != ShellParseMode::Posix {
                    // In PowerShell and cmd double quotes, `\` is ALWAYS literal.
                    current_word.push('\\');
                } else if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else if matches!(next_ch, '$' | '`' | '"' | '\\') {
                        current_word.push(next_ch);
                    } else {
                        current_word.push('\\');
                        current_word.push(next_ch);
                    }
                }
            } else if ch == '$' && mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') {
                current_word.push('$');
                if let Some(open) = chars.next() {
                    current_word.push(open);
                }
                extract_braced_param_scripts(
                    &mut chars,
                    mode,
                    true,
                    &mut current_word,
                    &mut extra_scripts,
                    depth + 1,
                    &mut overflowed,
                );
                if overflowed {
                    return Err(ShellParseOverflow);
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: true,
                    kind: SubshellKind::DollarParen {
                        paren_depth: 0,
                        case_tracker: PosixCaseTracker::new(),
                    },
                });
                in_double = false;
            } else if ch == '`' && mode == ShellParseMode::Posix {
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: true,
                    kind: SubshellKind::Backtick,
                });
                in_double = false;
            } else if ch == '`' && mode == ShellParseMode::WindowsPowerShell {
                if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else {
                        current_word.push(next_ch);
                    }
                }
            } else {
                current_word.push(ch);
            }
            if !matches!(ch, '$') || in_double {
                at_word_start = false;
            }
            continue;
        }
        match ch {
            '<' if mode == ShellParseMode::WindowsPowerShell && chars.peek() == Some(&'#') => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '#' && chars.peek() == Some(&'>') {
                        chars.next();
                        break;
                    }
                }
                at_word_start = true;
            }
            '#' if mode != ShellParseMode::Cmd && at_word_start => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                for comment_ch in chars.by_ref() {
                    if comment_ch == '\n' || comment_ch == '\r' {
                        break;
                    }
                }
                at_word_start = true;
            }
            '\\' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                if mode != ShellParseMode::Posix {
                    current_word.push('\\');
                    has_word = true;
                } else if matches!(chars.peek(), Some('\n' | '\r')) {
                    if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                } else if let Some(next_ch) = chars.next() {
                    current_word.push(next_ch);
                    has_word = true;
                }
                at_word_start = false;
            }
            '^' if mode == ShellParseMode::Cmd => {
                if let Some(next_ch) = chars.next() {
                    if matches!(next_ch, '\r' | '\n') {
                        if next_ch == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                    } else {
                        current_word.push(next_ch);
                        has_word = true;
                    }
                }
                at_word_start = false;
            }
            ',' | '=' | ';' if mode == ShellParseMode::Cmd => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            '`' if mode == ShellParseMode::Cmd => {
                current_word.push('`');
                has_word = true;
                at_word_start = false;
            }
            '`' => {
                if matches!(chars.peek(), Some('\n' | '\r')) {
                    if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    at_word_start = false;
                } else if mode == ShellParseMode::WindowsPowerShell {
                    if let Some(next_ch) = chars.next() {
                        current_word.push(next_ch);
                        has_word = true;
                    }
                    at_word_start = false;
                } else if matches!(
                    stack.last(),
                    Some(SavedShellFrame {
                        kind: SubshellKind::Backtick,
                        ..
                    })
                ) {
                    flush_word(&mut current_word, &mut has_word, &mut current_seg);
                    flush_seg(&mut current_seg, &mut segments);
                    if let Some(frame) = stack.pop() {
                        pop_subshell(
                            frame,
                            &mut current_seg,
                            &mut current_word,
                            &mut has_word,
                            &mut in_double,
                            &mut at_word_start,
                        );
                    }
                } else {
                    if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                        return Err(ShellParseOverflow);
                    }
                    has_word = false;
                    at_word_start = true;
                    stack.push(SavedShellFrame {
                        seg: std::mem::take(&mut current_seg),
                        word: std::mem::take(&mut current_word),
                        in_double: false,
                        kind: SubshellKind::Backtick,
                    });
                }
            }
            '$' if mode != ShellParseMode::Cmd && chars.peek() == Some(&'{') => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                current_word.push('$');
                if let Some(open) = chars.next() {
                    current_word.push(open);
                }
                extract_braced_param_scripts(
                    &mut chars,
                    mode,
                    false,
                    &mut current_word,
                    &mut extra_scripts,
                    depth + 1,
                    &mut overflowed,
                );
                if overflowed {
                    return Err(ShellParseOverflow);
                }
                has_word = true;
                at_word_start = false;
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                if stack.len() >= MAX_SHELL_PARSER_DEPTH {
                    return Err(ShellParseOverflow);
                }
                has_word = false;
                at_word_start = true;
                stack.push(SavedShellFrame {
                    seg: std::mem::take(&mut current_seg),
                    word: std::mem::take(&mut current_word),
                    in_double: false,
                    kind: SubshellKind::DollarParen {
                        paren_depth: 0,
                        case_tracker: PosixCaseTracker::new(),
                    },
                });
            }
            '\'' if mode == ShellParseMode::Cmd => {
                current_word.push('\'');
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell && is_ps_single_quote_char(c) => {
                if !has_word {
                    in_single = true;
                } else {
                    current_word.push(c);
                }
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell && is_ps_double_quote_char(c) => {
                if !has_word {
                    in_double = true;
                } else {
                    current_word.push(c);
                }
                has_word = true;
                at_word_start = false;
            }
            c if mode == ShellParseMode::WindowsPowerShell
                && matches!(c, '\u{2013}'..='\u{2015}') =>
            {
                current_word.push('-');
                has_word = true;
                at_word_start = false;
            }
            '\'' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                in_single = true;
                has_word = true;
                at_word_start = false;
            }
            '"' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.mark_non_keyword();
                    }
                }
                in_double = true;
                has_word = true;
                at_word_start = false;
            }
            '<' | '>' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                    }
                }
                brace_word_depth = 0;
                if !current_word.is_empty()
                    && !current_word.bytes().all(|b| b.is_ascii_digit())
                {
                    flush_word(&mut current_word, &mut has_word, &mut current_seg);
                }
                current_word.push(ch);
                let mut saw_amp = false;
                while let Some(&next) = chars.peek() {
                    if matches!(next, '<' | '>' | '|') && !(saw_amp && next == '|') {
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    } else if next == '&' {
                        saw_amp = true;
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    } else {
                        break;
                    }
                }
                if saw_amp {
                    while chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        if let Some(c) = chars.next() {
                            current_word.push(c);
                        }
                    }
                }
                has_word = true;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            ';' if mode == ShellParseMode::Posix
                && matches!(
                    stack.last(),
                    Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) if case_tracker.in_body()
                )
                && matches!(chars.peek(), Some(';' | '&')) =>
            {
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { case_tracker, .. },
                    ..
                }) = stack.last_mut()
                {
                    case_tracker.flush_word();
                    case_tracker.next_pattern();
                }
                chars.next();
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            '(' => {
                brace_word_depth = 0;
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            at_word_start = false;
                            continue;
                        }
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { paren_depth, .. },
                    ..
                }) = stack.last_mut()
                {
                    *paren_depth += 1;
                }
                at_word_start = true;
            }
            ')' => {
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if case_tracker.in_pattern() {
                            case_tracker.enter_body();
                            at_word_start = true;
                            continue;
                        }
                    }
                }
                if let Some(SavedShellFrame {
                    kind: SubshellKind::DollarParen { paren_depth, .. },
                    ..
                }) = stack.last_mut()
                {
                    if *paren_depth > 0 {
                        *paren_depth -= 1;
                    } else if let Some(frame) = stack.pop() {
                        pop_subshell(
                            frame,
                            &mut current_seg,
                            &mut current_word,
                            &mut has_word,
                            &mut in_double,
                            &mut at_word_start,
                        );
                        continue;
                    }
                }
                at_word_start = false;
            }
            '{' if mode == ShellParseMode::Posix
                && (has_word || chars.peek().is_some_and(|c| !c.is_whitespace())) =>
            {
                brace_word_depth += 1;
                current_word.push('{');
                has_word = true;
                at_word_start = false;
            }
            '}' if brace_word_depth > 0 => {
                brace_word_depth -= 1;
                current_word.push('}');
                has_word = true;
                at_word_start = false;
            }
            '{' | '}' | '\n' | '\r' | ';' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        if ch != '}' {
                            case_tracker.set_at_cmd_pos(true);
                        }
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            c if c.is_whitespace() => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                    }
                }
                brace_word_depth = 0;
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                at_word_start = true;
            }
            '&' | '|' => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.flush_word();
                        case_tracker.set_at_cmd_pos(true);
                    }
                }
                brace_word_depth = 0;
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                flush_word(&mut current_word, &mut has_word, &mut current_seg);
                flush_seg(&mut current_seg, &mut segments);
                at_word_start = true;
            }
            _ => {
                if mode == ShellParseMode::Posix {
                    if let Some(SavedShellFrame {
                        kind: SubshellKind::DollarParen { case_tracker, .. },
                        ..
                    }) = stack.last_mut()
                    {
                        case_tracker.push_char(ch);
                    }
                }
                current_word.push(ch);
                has_word = true;
                at_word_start = false;
            }
        }
    }
    flush_word(&mut current_word, &mut has_word, &mut current_seg);
    flush_seg(&mut current_seg, &mut segments);
    while let Some(mut frame) = stack.pop() {
        if !frame.word.is_empty() {
            frame.seg.push(std::mem::take(&mut frame.word));
        }
        flush_seg(&mut frame.seg, &mut segments);
    }
    for script in extra_scripts {
        segments.extend(split_shell_segments_checked(&script, mode, depth + 1)?);
    }
    Ok(segments)
}

pub(super) fn is_env_assignment_word(word: &str) -> bool {
    let Some((lhs, _)) = word.split_once('=') else {
        return false;
    };
    !lhs.is_empty()
        && !lhs.starts_with('-')
        && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_redirection_only(tok: &str) -> bool {
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    matches!(
        rest,
        ">" | ">>" | "<" | "<<" | "<<<" | "&>" | "&>>" | ">|" | "<>"
    )
}

fn is_attached_redirection(tok: &str) -> bool {
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.strip_prefix('&').unwrap_or(rest);
    rest.starts_with('>') || rest.starts_with('<')
}

fn slice_starts_with_c_script_flag(
    tokens: &[String],
    has_value_flags: &[&str],
    max_positional: usize,
) -> bool {
    let mut i = 1usize;
    let mut positionals = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return false;
        }
        if t == "-c"
            || t == "--command"
            || t.starts_with("--command=")
            || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('c'))
        {
            return true;
        }
        if has_value_flags.contains(&t) {
            i += 2.min(tokens.len() - i);
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        if positionals < max_positional {
            positionals += 1;
            i += 1;
            continue;
        }
        return false;
    }
    false
}

fn flock_uses_c_script_flag(tokens: &[String]) -> bool {
    let mut i = 1usize;
    let mut consumed_lockfile = false;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return false;
        }
        if t == "-c" || t == "--command" || t.starts_with("--command=") {
            return true;
        }
        if matches!(t, "-w" | "--timeout" | "-E" | "--conflict-exit-code") {
            i += 2.min(tokens.len() - i);
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        if !consumed_lockfile {
            consumed_lockfile = true;
            i += 1;
            continue;
        }
        return false;
    }
    false
}

pub(super) fn extract_env_split_string_script(tokens: &[String]) -> Option<String> {
    let join_split_and_rest = |rhs: &str, rest_slice: &[String]| -> Option<String> {
        let rest = rest_slice.join(" ");
        let combined = if rhs.is_empty() {
            rest
        } else if rest.is_empty() {
            rhs.to_string()
        } else {
            format!("{rhs} {rest}")
        };
        (!combined.trim().is_empty()).then(|| format!("env {combined}"))
    };
    let mut i = 1usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            return None;
        }
        if let Some(rhs) = t.strip_prefix("--split-string=") {
            let rest = tokens.get(i + 1..).unwrap_or(&[]);
            return join_split_and_rest(rhs, rest);
        }
        if t == "--split-string" {
            let rhs = tokens.get(i + 1).map(String::as_str).unwrap_or("");
            let rest = tokens.get(i + 2..).unwrap_or(&[]);
            return join_split_and_rest(rhs, rest);
        }
        if matches!(t, "--ignore-environment" | "--null" | "--debug")
            || t.starts_with("--unset=")
            || t.starts_with("--chdir=")
            || is_env_assignment_word(t)
        {
            i += 1;
            continue;
        }
        if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
            i += 2;
            continue;
        }
        if t.starts_with('-') && !t.starts_with("--") && t.len() > 1 {
            let rest_flags = &t[1..];
            for (byte_idx, c) in rest_flags.char_indices() {
                match c {
                    'S' => {
                        let inline = &rest_flags[byte_idx + c.len_utf8()..];
                        let (rhs, after_idx) = if !inline.is_empty() {
                            (inline, i + 1)
                        } else {
                            (
                                tokens.get(i + 1).map(String::as_str).unwrap_or(""),
                                i + 2,
                            )
                        };
                        let rest = tokens.get(after_idx..).unwrap_or(&[]);
                        return join_split_and_rest(rhs, rest);
                    }
                    'u' | 'C' => {
                        if rest_flags[byte_idx + c.len_utf8()..].is_empty() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            i += 1;
            continue;
        }
        break;
    }
    None
}

pub(super) fn normalize_segment_tokens(seg: &[String], mode: ShellParseMode) -> (Vec<String>, Vec<String>) {
    let mut clean: Vec<String> = Vec::with_capacity(seg.len());
    let mut skipped: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < seg.len() {
        let tok = &seg[i];
        if is_redirection_only(tok) {
            skipped.push(tok.clone());
            if let Some(target) = seg.get(i + 1) {
                skipped.push(target.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if is_attached_redirection(tok) {
            skipped.push(tok.clone());
            i += 1;
            continue;
        }
        clean.push(tok.clone());
        i += 1;
    }

    let mut idx = 0usize;
    loop {
        if idx >= clean.len() {
            return (Vec::new(), skipped);
        }
        if is_env_assignment_word(&clean[idx]) {
            idx += 1;
            continue;
        }
        if mode == ShellParseMode::Cmd && clean[idx].starts_with('@') {
            let stripped = clean[idx].trim_start_matches('@');
            if stripped.is_empty() {
                idx += 1;
                continue;
            }
            clean[idx] = stripped.to_string();
        }
        let head_word = clean[idx].trim_start_matches(['(', '{']);
        let head_key = mehh_execpolicy::executable_key(head_word);
        let head = head_key.as_str();
        if mode == ShellParseMode::WindowsPowerShell && head == "." {
            idx += 1;
            continue;
        }
        let tokens = &clean[idx..];
        match head {
            "!" | "if" | "then" | "elif" | "else" | "fi" | "while" | "until" | "do" | "done"
            | "coproc" => {
                idx += 1;
            }
            "time" => {
                let mut skip = 1usize;
                while skip < tokens.len() && matches!(tokens[skip].as_str(), "-p" | "--") {
                    let stop = tokens[skip] == "--";
                    skip += 1;
                    if stop {
                        break;
                    }
                }
                idx += skip;
            }
            "command" | "exec" | "nohup" | "setsid" | "busybox" => {
                let mut skip = 1usize;
                if head == "command" {
                    while skip < tokens.len()
                        && matches!(tokens[skip].as_str(), "-p" | "-v" | "-V" | "--")
                    {
                        let stop = tokens[skip] == "--";
                        skip += 1;
                        if stop {
                            break;
                        }
                    }
                }
                idx += skip;
            }
            "sudo" | "doas" | "runuser" | "su" => {
                if matches!(head, "runuser" | "su")
                    && slice_starts_with_c_script_flag(
                        tokens,
                        &["-u", "-g", "-s", "-C", "-h", "-r", "-t", "-U"],
                        1,
                    )
                {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "wsl" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if matches!(t, "-e" | "--exec" | "--") {
                        skip += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "timeout" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-k" | "-s" | "--kill-after" | "--signal") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                if skip < tokens.len() {
                    skip += 1;
                }
                idx += skip;
            }
            "nice" | "chrt" | "taskset" | "flock" => {
                if head == "flock" && flock_uses_c_script_flag(tokens) {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                let mut has_cpu_list = false;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if head == "taskset"
                        && (matches!(t, "-c" | "--cpu-list")
                            || t.starts_with("--cpu-list=")
                            || (t.starts_with("-c") && t.len() > 2))
                    {
                        has_cpu_list = true;
                        let takes_next = matches!(t, "-c" | "--cpu-list");
                        skip += if takes_next { 2 } else { 1 }.min(tokens.len() - skip);
                        continue;
                    }
                    if matches!(
                        t,
                        "-n" | "--adjustment"
                            | "-c"
                            | "--cpu-list"
                            | "-p"
                            | "--pid"
                            | "-w"
                            | "--timeout"
                            | "-E"
                            | "--conflict-exit-code"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    if head != "nice" && !(head == "taskset" && has_cpu_list) {
                        skip += 1;
                    }
                    break;
                }
                idx += skip;
            }
            "stdbuf" | "ionice" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(t, "-i" | "-o" | "-e" | "-c" | "-n" | "-p" | "-t") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "xargs" => {
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if matches!(
                        t,
                        "-a" | "--arg-file"
                            | "-n"
                            | "--max-args"
                            | "-L"
                            | "--max-lines"
                            | "-P"
                            | "--max-procs"
                            | "-I"
                            | "--replace"
                            | "-J"
                            | "-d"
                            | "--delimiter"
                            | "-s"
                            | "--max-chars"
                            | "-E"
                            | "--eof"
                    ) {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with('-') {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            "env" => {
                if extract_env_split_string_script(tokens).is_some() {
                    return (clean.split_off(idx), skipped);
                }
                let mut skip = 1usize;
                while skip < tokens.len() {
                    let t = tokens[skip].as_str();
                    if t == "--" {
                        skip += 1;
                        break;
                    }
                    if t == "-i" || t == "--ignore-environment" || t == "-0" {
                        skip += 1;
                        continue;
                    }
                    if matches!(t, "-u" | "--unset" | "-C" | "--chdir") {
                        skip += 2.min(tokens.len() - skip);
                        continue;
                    }
                    if t.starts_with("--unset=")
                        || t.starts_with("--chdir=")
                        || is_env_assignment_word(t)
                    {
                        skip += 1;
                        continue;
                    }
                    break;
                }
                idx += skip;
            }
            _ => return (clean.split_off(idx), skipped),
        }
    }
}

fn ps_param_matches_prefix(flag_name: &str, min_prefix: &str, full_name: &str) -> bool {
    flag_name.len() >= min_prefix.len()
        && flag_name.starts_with(min_prefix)
        && full_name.starts_with(flag_name)
}

fn detect_ps_web_transfer_params(tokens: &[String], allow_short_b: bool) -> Option<&'static str> {
    let body_min = if allow_short_b { "b" } else { "bo" };
    for (i, tok) in tokens.iter().enumerate() {
        let lower = tok.to_ascii_lowercase();
        let Some(after_dash) = lower.strip_prefix('-') else {
            continue;
        };
        let (name, inline_val) = match after_dash.split_once([':', '=']) {
            Some((n, v)) => (n, Some(v)),
            None => (after_dash, None),
        };
        if ps_param_matches_prefix(name, "in", "infile")
            || ps_param_matches_prefix(name, body_min, "body")
        {
            return Some("PowerShell web transfer");
        }
        if ps_param_matches_prefix(name, "me", "method") {
            let method_val = inline_val.or_else(|| tokens.get(i + 1).map(String::as_str));
            if method_val.is_some_and(|m| {
                matches!(
                    m.to_ascii_lowercase().as_str(),
                    "post" | "put" | "patch" | "delete"
                )
            }) {
                return Some("PowerShell HTTP write method");
            }
        }
    }
    None
}

fn detect_outbound_egress_in_segments(
    segments: &[Vec<String>],
    mode: ShellParseMode,
    depth: usize,
) -> Option<&'static str> {
    for seg in segments {
        let (owned_tokens, _) = normalize_segment_tokens(seg, mode);
        let tokens = owned_tokens.as_slice();
        if tokens.is_empty() {
            continue;
        }
        let cmd_word = tokens[0].trim_start_matches(['(', '{']);
        let cmd_key = mehh_execpolicy::executable_key(cmd_word);
        let cmd_lower = cmd_key.as_str();

        if depth < MAX_SHELL_RECURSION {
            for (nested_mode, script) in extract_nested_shell_scripts(cmd_lower, tokens, mode) {
                if let Some(kind) =
                    detect_outbound_egress_with_depth(&script, &[nested_mode], depth + 1)
                {
                    return Some(kind);
                }
            }
        }

        if cmd_lower == "curl" {
            let mut i = 1usize;
            while i < tokens.len() {
                let tok = &tokens[i];
                let lower = tok.to_ascii_lowercase();
                if lower == "--data"
                    || lower.starts_with("--data=")
                    || lower.starts_with("--data-")
                    || lower == "--form"
                    || lower.starts_with("--form=")
                    || lower == "--form-string"
                    || lower.starts_with("--form-string=")
                    || lower == "--upload-file"
                    || lower.starts_with("--upload-file=")
                    || lower == "--json"
                    || lower.starts_with("--json=")
                    || lower == "--mail-from"
                    || lower.starts_with("--mail-from=")
                    || lower == "--mail-rcpt"
                    || lower.starts_with("--mail-rcpt=")
                    || lower
                        .strip_prefix("--request=")
                        .is_some_and(|m| matches!(m, "post" | "put" | "patch" | "delete"))
                {
                    return Some("curl upload/request");
                }
                if lower == "--config" || lower.starts_with("--config=") {
                    return Some("curl config file");
                }
                if lower == "--request" {
                    if tokens.get(i + 1).is_some_and(|next| {
                        matches!(
                            next.to_ascii_uppercase().as_str(),
                            "POST" | "PUT" | "PATCH" | "DELETE"
                        )
                    }) {
                        return Some("curl HTTP write request");
                    }
                    i += 2;
                    continue;
                }
                if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 {
                    let rest = &tok[1..];
                    for (byte_idx, c) in rest.char_indices() {
                        match c {
                            'd' | 'F' | 'T' => return Some("curl upload/request"),
                            'K' => return Some("curl config file"),
                            'X' => {
                                let inline = &rest[byte_idx + 1..];
                                let method = if !inline.is_empty() {
                                    Some(inline)
                                } else {
                                    tokens.get(i + 1).map(String::as_str)
                                };
                                if method.is_some_and(|m| {
                                    matches!(
                                        m.to_ascii_uppercase().as_str(),
                                        "POST" | "PUT" | "PATCH" | "DELETE"
                                    )
                                }) {
                                    return Some("curl HTTP write request");
                                }
                                if inline.is_empty() {
                                    i += 1;
                                }
                                break;
                            }
                            'o' | 'u' | 'A' | 'H' | 'e' | 'b' | 'c' | 'w' | 'm' | 'r' | 'x'
                            | 'E' => {
                                if rest[byte_idx + c.len_utf8()..].is_empty() {
                                    i += 1;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                i += 1;
            }
            if mode == ShellParseMode::WindowsPowerShell {
                if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], false) {
                    return Some(ps_hit);
                }
            }
        }

        if cmd_lower == "wget" {
            for (i, t) in tokens.iter().enumerate().skip(1) {
                let lower = t.to_ascii_lowercase();
                if lower == "--post-data"
                    || lower.starts_with("--post-data=")
                    || lower == "--post-file"
                    || lower.starts_with("--post-file=")
                    || lower == "--body-data"
                    || lower.starts_with("--body-data=")
                    || lower == "--body-file"
                    || lower.starts_with("--body-file=")
                    || lower
                        .strip_prefix("--method=")
                        .is_some_and(|m| matches!(m, "post" | "put" | "patch" | "delete"))
                {
                    return Some("wget POST");
                }
                if lower == "--method"
                    && tokens.get(i + 1).is_some_and(|next| {
                        matches!(
                            next.to_ascii_lowercase().as_str(),
                            "post" | "put" | "patch" | "delete"
                        )
                    })
                {
                    return Some("wget POST");
                }
            }
            if mode == ShellParseMode::WindowsPowerShell {
                if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], false) {
                    return Some(ps_hit);
                }
            }
        }

        if matches!(
            cmd_lower,
            "invoke-restmethod" | "invoke-webrequest" | "irm" | "iwr"
        ) {
            if let Some(ps_hit) = detect_ps_web_transfer_params(&tokens[1..], true) {
                return Some(ps_hit);
            }
        }

        if matches!(
            cmd_lower,
            "scp"
                | "rsync"
                | "nc"
                | "ncat"
                | "netcat"
                | "socat"
                | "ssh"
                | "sftp"
                | "ftp"
                | "tftp"
                | "rclone"
                | "croc"
                | "wormhole"
                | "magic-wormhole"
        ) {
            return Some("remote network transfer");
        }

        if cmd_lower == "git" {
            let mut gi = 1usize;
            while gi < tokens.len() {
                let t = tokens[gi].as_str();
                if matches!(
                    t,
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
                        | "--exec-path"
                ) {
                    gi += 2.min(tokens.len() - gi);
                    continue;
                }
                if t.starts_with('-') {
                    gi += 1;
                    continue;
                }
                if t.eq_ignore_ascii_case("push") {
                    return Some("git push");
                }
                break;
            }
        }

        if cmd_lower == "gh" {
            if tokens.get(1).is_some_and(|s| s.eq_ignore_ascii_case("gist"))
                && tokens
                    .get(2)
                    .is_some_and(|s| s.eq_ignore_ascii_case("create"))
            {
                return Some("gh gist upload");
            }
            if tokens.get(1).is_some_and(|s| s.eq_ignore_ascii_case("api")) {
                return Some("gh api");
            }
        }

        if cmd_lower == "aws" {
            let mut ai = 1usize;
            while ai < tokens.len() {
                let t = tokens[ai].as_str();
                if matches!(
                    t,
                    "--profile"
                        | "--region"
                        | "--endpoint-url"
                        | "--output"
                        | "--ca-bundle"
                        | "--cli-read-timeout"
                        | "--cli-connect-timeout"
                        | "--cli-input-json"
                        | "--cli-input-yaml"
                        | "--color"
                        | "--query"
                ) {
                    ai += 2.min(tokens.len() - ai);
                    continue;
                }
                if t.starts_with('-') {
                    ai += 1;
                    continue;
                }
                break;
            }
            let service = tokens.get(ai).map(|s| s.to_ascii_lowercase());
            let mut op_idx = ai + 1;
            while op_idx < tokens.len() {
                let t = tokens[op_idx].as_str();
                if matches!(
                    t,
                    "--profile"
                        | "--region"
                        | "--endpoint-url"
                        | "--output"
                        | "--ca-bundle"
                        | "--cli-read-timeout"
                        | "--cli-connect-timeout"
                        | "--cli-input-json"
                        | "--cli-input-yaml"
                        | "--color"
                        | "--query"
                ) {
                    op_idx += 2.min(tokens.len() - op_idx);
                    continue;
                }
                if t.starts_with('-') {
                    op_idx += 1;
                    continue;
                }
                break;
            }
            let op = tokens.get(op_idx).map(|s| s.to_ascii_lowercase());
            if matches!(
                (service.as_deref(), op.as_deref()),
                (Some("s3"), Some("cp" | "mv" | "sync"))
                    | (Some("s3api"), Some("put-object"))
            ) {
                return Some("cloud storage upload");
            }
        }

        if cmd_lower == "gsutil"
            && tokens
                .iter()
                .skip(1)
                .any(|s| matches!(s.to_ascii_lowercase().as_str(), "cp" | "mv" | "rsync"))
        {
            return Some("cloud storage upload");
        }

        if cmd_lower == "azcopy" {
            return Some("cloud storage upload");
        }
    }

    None
}

fn detect_outbound_egress_with_depth(
    cmd: &str,
    modes: &[ShellParseMode],
    depth: usize,
) -> Option<&'static str> {
    for &mode in modes {
        let Ok(segments) = split_shell_segments_checked(cmd, mode, 0) else {
            return Some("Shell command nesting exceeded parser depth limit");
        };
        if let Some(hit) = detect_outbound_egress_in_segments(&segments, mode, depth) {
            return Some(hit);
        }
    }
    None
}

/// Detects shell commands attempting outbound uploads or remote data transfer for a specific shell tool.
pub fn detect_outbound_egress_for_tool(tool_name: &str, cmd: &str) -> Option<&'static str> {
    detect_outbound_egress_with_depth(cmd, ShellParseMode::modes_for_tool(tool_name), 0)
}

/// Detects shell commands attempting outbound uploads or remote data transfer.
#[cfg(test)]
pub(crate) fn detect_outbound_egress_command(cmd: &str) -> Option<&'static str> {
    detect_outbound_egress_with_depth(
        cmd,
        &[ShellParseMode::Posix, ShellParseMode::WindowsPowerShell],
        0,
    )
}

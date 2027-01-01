//! Lightweight, zero-dependency, linear-time syntax highlighter for fenced code blocks.
//!
//! Lexer state is strictly per code block so incremental streaming markdown splits
//! between blocks always stay identical to full-document rendering.
//! Emits foreground/italic-only SGR sequences (never `\x1b[0m` or `\x1b[49m`) so a
//! caller-provided background tint (e.g. `theme.surface_elevated`) stays intact.

use crate::theme::{ColorProfile, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    JsTs,
    Python,
    Go,
    Shell,
    Json,
    TomlYaml,
    Sql,
    C,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Plain,
    Keyword,
    Function,
    StringLit,
    Type,
    Number,
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockState {
    Normal,
    BlockComment(usize), // nesting depth (Rust supports nested /* */)
    TripleString(u8),    // b'"' or b'\''
    TemplateString,      // JS/TS multi-line backtick template literal
    RawBacktick,         // Go multi-line raw backtick string (no backslash escapes)
    RustRawString(usize), // Rust multi-line raw string (r#"... "#) storing `#` count
}

const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;

fn parse_lang(raw: &str) -> Option<Lang> {
    let token = raw
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{' || c == ':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match token.as_str() {
        "rs" | "rust" => Some(Lang::Rust),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "javascript"
        | "typescript" => Some(Lang::JsTs),
        "py" | "python" | "python3" | "pyi" => Some(Lang::Python),
        "go" | "golang" => Some(Lang::Go),
        "sh" | "bash" | "zsh" | "shell" | "console" | "ps1" | "pwsh" | "powershell" => {
            Some(Lang::Shell)
        }
        "json" | "jsonc" | "jsonl" => Some(Lang::Json),
        "toml" | "yaml" | "yml" => Some(Lang::TomlYaml),
        "sql" | "postgres" | "postgresql" | "sqlite" | "mysql" => Some(Lang::Sql),
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" | "c++" => Some(Lang::C),
        _ => None,
    }
}

fn is_keyword(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "Self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Lang::JsTs => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "undefined"
                | "var"
                | "void"
                | "while"
                | "yield"
        ),
        Lang::Python => matches!(
            word,
            "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "False"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "None"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "True"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Lang::Go => matches!(
            word,
            "break"
                | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "fallthrough"
                | "false"
                | "for"
                | "func"
                | "go"
                | "goto"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "nil"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "true"
                | "type"
                | "var"
        ),
        Lang::Shell => matches!(
            word,
            "case"
                | "do"
                | "done"
                | "elif"
                | "else"
                | "esac"
                | "exit"
                | "export"
                | "false"
                | "fi"
                | "for"
                | "function"
                | "if"
                | "in"
                | "local"
                | "param"
                | "return"
                | "then"
                | "true"
                | "unset"
                | "while"
        ),
        Lang::Json => matches!(word, "true" | "false" | "null"),
        Lang::TomlYaml => matches!(word, "true" | "false" | "null" | "yes" | "no" | "True" | "False" | "None"),
        Lang::Sql => {
            const SQL_KEYWORDS: &[&str] = &[
                "ADD", "ALL", "ALTER", "AND", "AS", "ASC", "BEGIN", "BY", "CASE", "COMMIT",
                "CREATE", "DEFAULT", "DELETE", "DESC", "DISTINCT", "DROP", "ELSE", "END",
                "EXISTS", "FALSE", "FROM", "GROUP", "HAVING", "IN", "INDEX", "INNER", "INSERT",
                "INTO", "IS", "JOIN", "KEY", "LEFT", "LIMIT", "NOT", "NULL", "OFFSET", "ON",
                "OR", "ORDER", "OUTER", "PRIMARY", "RETURNING", "RIGHT", "ROLLBACK", "SELECT",
                "SET", "TABLE", "THEN", "TRUE", "UNION", "UNIQUE", "UPDATE", "VALUES", "WHEN",
                "WHERE", "WITH",
            ];
            SQL_KEYWORDS
                .iter()
                .any(|kw| word.eq_ignore_ascii_case(kw))
        }
        Lang::C => matches!(
            word,
            "auto"
                | "break"
                | "case"
                | "class"
                | "const"
                | "constexpr"
                | "continue"
                | "default"
                | "do"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "for"
                | "if"
                | "inline"
                | "namespace"
                | "new"
                | "nullptr"
                | "NULL"
                | "private"
                | "public"
                | "return"
                | "sizeof"
                | "static"
                | "struct"
                | "switch"
                | "template"
                | "this"
                | "true"
                | "typedef"
                | "typename"
                | "using"
                | "virtual"
                | "while"
        ),
    }
}

fn is_primitive_type(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "bool"
                | "char"
                | "f32"
                | "f64"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
        ),
        Lang::JsTs => matches!(word, "any" | "boolean" | "never" | "number" | "object" | "string" | "unknown"),
        Lang::Python => matches!(word, "bool" | "bytes" | "dict" | "float" | "int" | "list" | "set" | "str" | "tuple"),
        Lang::Go => matches!(
            word,
            "any"
                | "bool"
                | "byte"
                | "error"
                | "float32"
                | "float64"
                | "int"
                | "int8"
                | "int16"
                | "int32"
                | "int64"
                | "rune"
                | "string"
                | "uint"
                | "uint8"
                | "uint16"
                | "uint32"
                | "uint64"
                | "uintptr"
        ),
        Lang::C => matches!(
            word,
            "bool"
                | "char"
                | "double"
                | "float"
                | "int"
                | "int8_t"
                | "int16_t"
                | "int32_t"
                | "int64_t"
                | "long"
                | "short"
                | "signed"
                | "size_t"
                | "uint8_t"
                | "uint16_t"
                | "uint32_t"
                | "uint64_t"
                | "unsigned"
                | "void"
        ),
        Lang::Sql => {
            const SQL_TYPES: &[&str] = &[
                "BIGINT", "BLOB", "BOOL", "BOOLEAN", "CHAR", "DATE", "FLOAT", "INT", "INTEGER",
                "JSON", "JSONB", "NUMERIC", "REAL", "TEXT", "TIMESTAMP", "UUID", "VARCHAR",
            ];
            SQL_TYPES.iter().any(|ty| word.eq_ignore_ascii_case(ty))
        }
        _ => false,
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn supports_slash_comments(lang: Lang) -> bool {
    matches!(lang, Lang::Rust | Lang::JsTs | Lang::Go | Lang::C | Lang::Json)
}

fn supports_block_comments(lang: Lang) -> bool {
    matches!(lang, Lang::Rust | Lang::JsTs | Lang::Go | Lang::C | Lang::Sql)
}

fn supports_hash_comments(lang: Lang) -> bool {
    matches!(lang, Lang::Python | Lang::Shell | Lang::TomlYaml)
}

fn is_pascal_type(lang: Lang, word: &str) -> bool {
    if !matches!(lang, Lang::Rust | Lang::JsTs | Lang::Python | Lang::Go | Lang::C) {
        return false;
    }
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.any(|c| c.is_ascii_lowercase())
}

fn scan_rust_raw_end(bytes: &[u8], mut i: usize, hashes: usize) -> (usize, bool) {
    let len = bytes.len();
    while i < len {
        if bytes[i] == b'"' {
            i += 1;
            let mut matched = 0usize;
            while matched < hashes && i < len && bytes[i] == b'#' {
                matched += 1;
                i += 1;
            }
            if matched == hashes {
                return (i, true);
            }
        } else {
            i += 1;
        }
    }
    (i, false)
}

fn push_span(out: &mut String, text: &str, kind: TokenKind, theme: &Theme, base_fg: &str) {
    if text.is_empty() {
        return;
    }
    let style = match kind {
        TokenKind::Plain => "",
        TokenKind::Keyword => theme.syn_keyword.as_str(),
        TokenKind::Function => theme.syn_function.as_str(),
        TokenKind::StringLit => theme.syn_string.as_str(),
        TokenKind::Type => theme.syn_type.as_str(),
        TokenKind::Number => theme.syn_number.as_str(),
        TokenKind::Comment => theme.syn_comment.as_str(),
    };
    if style.is_empty() {
        out.push_str(text);
        return;
    }
    out.push_str(style);
    out.push_str(text);
    // Reset bold/italic/fg only — never `\x1b[0m` or `\x1b[49m`, so bg tint persists.
    out.push_str("\x1b[22;23;39m");
    if !base_fg.is_empty() {
        out.push_str(base_fg);
    }
}

fn highlight_line(
    line: &str,
    lang: Lang,
    state: &mut BlockState,
    theme: &Theme,
    base_fg: &str,
    bg: &str,
) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if len > MAX_HIGHLIGHT_LINE_BYTES {
        let mut out = String::with_capacity(bg.len() + base_fg.len() + len);
        out.push_str(bg);
        out.push_str(base_fg);
        out.push_str(line);
        return out;
    }
    let first_non_ws = bytes.iter().position(|b| !b.is_ascii_whitespace());
    let mut out = String::with_capacity(len + bg.len() + base_fg.len() + 32);
    if !bg.is_empty() {
        out.push_str(bg);
    }
    if !base_fg.is_empty() {
        out.push_str(base_fg);
    }

    let mut i = 0usize;
    let mut plain_start = 0usize;
    let mut js_allows_regex = true;
    let mut js_regex_failed = false;

    let flush_plain = |out: &mut String, start: &mut usize, end: usize| {
        if *start < end {
            out.push_str(&line[*start..end]);
            *start = end;
        }
    };

    while i < len {
        match *state {
            BlockState::BlockComment(mut depth) => {
                let start = i;
                while i < len {
                    if lang == Lang::Rust
                        && i + 1 < len
                        && bytes[i] == b'/'
                        && bytes[i + 1] == b'*'
                    {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth = depth.saturating_sub(1);
                        i += 2;
                        if depth == 0 {
                            *state = BlockState::Normal;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                if depth > 0 {
                    *state = BlockState::BlockComment(depth);
                }
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::Comment, theme, base_fg);
                plain_start = i;
                continue;
            }
            BlockState::TripleString(q) => {
                let start = i;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
                    } else if i + 2 < len
                        && bytes[i] == q
                        && bytes[i + 1] == q
                        && bytes[i + 2] == q
                    {
                        i += 3;
                        *state = BlockState::Normal;
                        break;
                    } else {
                        i += 1;
                    }
                }
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                plain_start = i;
                continue;
            }
            BlockState::TemplateString => {
                let start = i;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
                    } else if bytes[i] == b'`' {
                        i += 1;
                        *state = BlockState::Normal;
                        js_allows_regex = false;
                        break;
                    } else {
                        i += 1;
                    }
                }
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                plain_start = i;
                continue;
            }
            BlockState::RawBacktick => {
                let start = i;
                while i < len {
                    if bytes[i] == b'`' {
                        i += 1;
                        *state = BlockState::Normal;
                        break;
                    }
                    i += 1;
                }
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                plain_start = i;
                continue;
            }
            BlockState::RustRawString(hashes) => {
                let start = i;
                let (end, closed) = scan_rust_raw_end(bytes, i, hashes);
                i = end;
                if closed {
                    *state = BlockState::Normal;
                }
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                plain_start = i;
                continue;
            }
            BlockState::Normal => {}
        }

        let b = bytes[i];

        // Single-line comments
        if (supports_slash_comments(lang) && i + 1 < len && b == b'/' && bytes[i + 1] == b'/')
            || (lang == Lang::Sql && i + 1 < len && b == b'-' && bytes[i + 1] == b'-')
            || (supports_hash_comments(lang)
                && b == b'#'
                && match lang {
                    Lang::TomlYaml => i == 0 || bytes[i - 1].is_ascii_whitespace(),
                    Lang::Shell => {
                        i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b';' | b'|' | b'&' | b'(')
                    }
                    _ => true,
                })
        {
            flush_plain(&mut out, &mut plain_start, i);
            push_span(&mut out, &line[i..], TokenKind::Comment, theme, base_fg);
            plain_start = len;
            break;
        }

        // Block comments
        if supports_block_comments(lang) && i + 1 < len && b == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < len {
                if lang == Lang::Rust && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth = depth.saturating_sub(1);
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                *state = BlockState::BlockComment(depth);
            }
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::Comment, theme, base_fg);
            plain_start = i;
            continue;
        }

        // JS/TS regex literals (bounded scan; avoids `//` or quotes inside `/.../` opening comments/strings).
        if lang == Lang::JsTs
            && b == b'/'
            && js_allows_regex
            && !js_regex_failed
            && i + 1 < len
            && bytes[i + 1] != b'/'
            && bytes[i + 1] != b'*'
        {
            let start = i;
            let mut j = i + 1;
            let mut in_class = false;
            let mut closed = false;
            while j < len {
                if bytes[j] == b'\\' && j + 1 < len {
                    j += 1 + line[j + 1..].chars().next().map_or(1, char::len_utf8);
                } else if bytes[j] == b'[' {
                    in_class = true;
                    j += 1;
                } else if bytes[j] == b']' && in_class {
                    in_class = false;
                    j += 1;
                } else if bytes[j] == b'/' && !in_class {
                    j += 1;
                    closed = true;
                    break;
                } else {
                    j += 1;
                }
            }
            if closed {
                while j < len
                    && matches!(
                        bytes[j],
                        b'd' | b'g' | b'i' | b'm' | b's' | b'u' | b'v' | b'y'
                    )
                {
                    j += 1;
                }
                i = j;
                js_allows_regex = false;
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                plain_start = i;
                continue;
            }
            js_regex_failed = true;
        }

        // Python triple-quoted strings
        if lang == Lang::Python
            && (b == b'"' || b == b'\'')
            && i + 2 < len
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let start = i;
            let q = b;
            i += 3;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
                } else if i + 2 < len && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    i += 3;
                    closed = true;
                    break;
                } else {
                    i += 1;
                }
            }
            if !closed {
                *state = BlockState::TripleString(q);
            }
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
            plain_start = i;
            continue;
        }

        // Rust raw strings: r"...", r#"..."#, br"...", br#"..."#
        if lang == Lang::Rust && (i == 0 || !is_ident_continue(bytes[i - 1])) {
            let r_pos = if b == b'r' {
                Some(i)
            } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
                Some(i + 1)
            } else {
                None
            };
            if let Some(rp) = r_pos {
                let mut k = rp + 1;
                while k < len && bytes[k] == b'#' {
                    k += 1;
                }
                if k < len && bytes[k] == b'"' {
                    let hashes = k - (rp + 1);
                    let start = i;
                    let (end, closed) = scan_rust_raw_end(bytes, k + 1, hashes);
                    i = end;
                    if !closed {
                        *state = BlockState::RustRawString(hashes);
                    }
                    flush_plain(&mut out, &mut plain_start, start);
                    push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
                    plain_start = i;
                    continue;
                }
            }
        }

        // Rust lifetimes like `'a` / `'static` should not open a string literal.
        if lang == Lang::Rust
            && b == b'\''
            && i + 1 < len
            && is_ident_start(bytes[i + 1])
        {
            let mut j = i + 2;
            while j < len && is_ident_continue(bytes[j]) {
                j += 1;
            }
            if j == len || bytes[j] != b'\'' {
                flush_plain(&mut out, &mut plain_start, i);
                push_span(&mut out, &line[i..j], TokenKind::Type, theme, base_fg);
                i = j;
                plain_start = i;
                continue;
            }
        }

        // Quoted strings and template/raw backtick literals
        if b == b'"' || b == b'\'' || (matches!(lang, Lang::JsTs | Lang::Go) && b == b'`') {
            let start = i;
            let q = b;
            let is_go_raw = lang == Lang::Go && q == b'`';
            let literal_backslash =
                is_go_raw || (q == b'\'' && matches!(lang, Lang::Sql | Lang::Shell));
            let doubled_quote_escape = q == b'\'' && lang == Lang::Sql;
            let mut closed = false;
            i += 1;
            while i < len {
                if !literal_backslash && bytes[i] == b'\\' && i + 1 < len {
                    i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
                } else if doubled_quote_escape
                    && bytes[i] == q
                    && i + 1 < len
                    && bytes[i + 1] == q
                {
                    i += 2;
                } else if bytes[i] == q {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    i += 1;
                }
            }
            if !closed {
                if lang == Lang::JsTs && q == b'`' {
                    *state = BlockState::TemplateString;
                } else if is_go_raw {
                    *state = BlockState::RawBacktick;
                }
            }
            js_allows_regex = false;
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::StringLit, theme, base_fg);
            plain_start = i;
            continue;
        }

        // Rust attributes (#[...]) / Python decorators (@...) / C preprocessor (#include)
        if (lang == Lang::Python && b == b'@')
            || (lang == Lang::C && b == b'#' && first_non_ws == Some(i))
        {
            let start = i;
            i += 1;
            while i < len && (is_ident_continue(bytes[i]) || bytes[i] == b'.') {
                i += 1;
            }
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::Type, theme, base_fg);
            plain_start = i;
            continue;
        }
        if lang == Lang::Rust
            && b == b'#'
            && i + 1 < len
            && (bytes[i + 1] == b'['
                || (bytes[i + 1] == b'!' && i + 2 < len && bytes[i + 2] == b'['))
        {
            let start = i;
            i += 1;
            let mut bracket_depth = 0usize;
            while i < len {
                match bytes[i] {
                    b'"' => {
                        i += 1;
                        while i < len {
                            if bytes[i] == b'\\' && i + 1 < len {
                                i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
                            } else if bytes[i] == b'"' {
                                i += 1;
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    }
                    b'[' => {
                        bracket_depth += 1;
                        i += 1;
                    }
                    b']' => {
                        i += 1;
                        bracket_depth = bracket_depth.saturating_sub(1);
                        if bracket_depth == 0 {
                            break;
                        }
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::Type, theme, base_fg);
            plain_start = i;
            continue;
        }

        // Numeric literals
        if b.is_ascii_digit() && (i == 0 || !is_ident_continue(bytes[i - 1])) {
            let start = i;
            let mut seen_dot = false;
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' {
                    i += 1;
                } else if c == b'.'
                    && !seen_dot
                    && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
                {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            js_allows_regex = false;
            flush_plain(&mut out, &mut plain_start, start);
            push_span(&mut out, &line[start..i], TokenKind::Number, theme, base_fg);
            plain_start = i;
            continue;
        }

        // Identifiers, keywords, types, functions
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && (is_ident_continue(bytes[i]) || (lang == Lang::Shell && bytes[i] == b'-')) {
                i += 1;
            }
            let word = &line[start..i];
            if lang == Lang::JsTs {
                js_allows_regex = matches!(
                    word,
                    "return"
                        | "throw"
                        | "case"
                        | "in"
                        | "instanceof"
                        | "typeof"
                        | "void"
                        | "delete"
                        | "new"
                        | "of"
                        | "await"
                        | "yield"
                        | "else"
                        | "do"
                );
            }
            let mut look = i;
            while look < len && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            let kind = if is_keyword(lang, word) {
                TokenKind::Keyword
            } else if is_primitive_type(lang, word) {
                TokenKind::Type
            } else if look < len
                && (bytes[look] == b'(' || (lang == Lang::Rust && bytes[look] == b'!'))
                && !matches!(lang, Lang::Json | Lang::TomlYaml)
            {
                TokenKind::Function
            } else if is_pascal_type(lang, word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            };
            if kind != TokenKind::Plain {
                flush_plain(&mut out, &mut plain_start, start);
                push_span(&mut out, word, kind, theme, base_fg);
                plain_start = i;
            }
            continue;
        }

        if lang == Lang::JsTs && !b.is_ascii_whitespace() {
            js_allows_regex = matches!(
                b,
                b'(' | b'='
                    | b':'
                    | b','
                    | b'['
                    | b'!'
                    | b'?'
                    | b';'
                    | b'{'
                    | b'}'
                    | b'&'
                    | b'|'
                    | b'^'
                    | b'~'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'<'
                    | b'>'
            );
        }

        // Advance safely by one UTF-8 character boundary.
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    flush_plain(&mut out, &mut plain_start, len);
    out
}

/// Highlight a single fenced code block into styled lines without trailing `\x1b[0m`.
///
/// Callers must pass pre-sanitized input (stripped of raw terminal control/escape sequences)
/// and terminate each physical (possibly wrapped) output line with `theme.reset()`.
/// Lines exceeding 16 KiB bypass per-token highlighting and are emitted with `bg` + `base_fg`.
pub fn highlight_code_lines(code: &str, lang: &str, theme: &Theme, bg: &str) -> Vec<String> {
    let mut lines: Vec<&str> = code.lines().collect();
    if lines.is_empty() {
        lines.push("");
    }
    if theme.color_profile == ColorProfile::None {
        return lines.into_iter().map(str::to_string).collect();
    }
    let base_fg = if !theme.md_code.is_empty() {
        theme.md_code.as_str()
    } else {
        theme.text.as_str()
    };
    let Some(parsed) = parse_lang(lang) else {
        return lines
            .into_iter()
            .map(|line| {
                let mut out = String::with_capacity(bg.len() + base_fg.len() + line.len());
                out.push_str(bg);
                out.push_str(base_fg);
                out.push_str(line);
                out
            })
            .collect();
    };
    let mut state = BlockState::Normal;
    lines
        .into_iter()
        .map(|line| highlight_line(line, parsed, &mut state, theme, base_fg, bg))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::strip_ansi;

    #[test]
    fn highlights_supported_languages_without_full_reset_and_preserves_text() {
        let theme = Theme::dark();
        let bg = theme.surface_elevated.as_str();
        let samples = [
            ("rs", "pub fn main() { /* a /* b */\n end */ let x = 42; let s = \"hi\"; }\n"),
            ("ts", "export const greet = (name: string): string => `hi ${name}`;\n"),
            ("py", "@dec\ndef f(x: int):\n    \"\"\"doc\n    line\"\"\"\n    return True\n"),
            ("go", "func add(a int, b int) int { return a + b }\n"),
            ("bash", "# comment\nif true; then echo \"ok\"; fi\n"),
            ("json", "{\"ok\": true, \"n\": 12, \"s\": \"v\"}\n"),
            ("toml", "# hdr\nenabled = true\ncount = 3\n"),
            ("sql", "-- query\nSELECT id, name FROM users WHERE id = 1;\n"),
            ("cpp", "#include <stdio.h>\nint main() { return 0; }\n"),
        ];
        for (lang, src) in samples {
            let lines = highlight_code_lines(src, lang, &theme, bg);
            let joined_plain: String = lines.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n");
            let expected_plain: String = src.lines().collect::<Vec<_>>().join("\n");
            assert_eq!(joined_plain, expected_plain, "lang={lang} altered text");
            assert!(
                lines.iter().all(|l| !l.contains("\x1b[0m") && !l.contains("\x1b[49m")),
                "lang={lang} must not emit full reset or bg reset: {lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("\x1b[22;23;39m")),
                "lang={lang} produced no syntax tokens: {lines:?}"
            );
        }
    }

    #[test]
    fn unknown_language_and_no_color_and_utf8_stay_safe() {
        let dark = Theme::dark();
        let unknown = highlight_code_lines("xin chào thế giới", "brainfuck", &dark, &dark.surface_elevated);
        assert_eq!(unknown.len(), 1);
        assert_eq!(strip_ansi(&unknown[0]), "xin chào thế giới");
        assert!(unknown[0].starts_with(&dark.surface_elevated));

        let plain_theme = Theme::dark().with_color_profile(ColorProfile::None);
        let plain = highlight_code_lines("fn foo() { let s = \"mèo\"; }", "rs", &plain_theme, "");
        assert_eq!(plain, vec!["fn foo() { let s = \"mèo\"; }"]);

        let empty = highlight_code_lines("", "rs", &dark, "");
        assert_eq!(empty.len(), 1);
        assert_eq!(strip_ansi(&empty[0]), "");

        // Unclosed string and nested comment must not panic.
        let unclosed = highlight_code_lines("let s = \"abc\n/* open", "rs", &dark, "");
        assert_eq!(unclosed.len(), 2);
        assert_eq!(strip_ansi(&unclosed[0]), "let s = \"abc");
        assert_eq!(strip_ansi(&unclosed[1]), "/* open");
    }

    #[test]
    fn rust_lifetime_does_not_swallow_following_tokens() {
        let dark = Theme::dark();
        let out = highlight_code_lines("fn f<'a>(x: &'a str) -> usize { 1 }", "rs", &dark, "");
        assert_eq!(strip_ansi(&out[0]), "fn f<'a>(x: &'a str) -> usize { 1 }");
        assert!(out[0].contains(&dark.syn_keyword));
        assert!(out[0].contains(&dark.syn_number));
        assert!(!out[0].contains(&dark.syn_string));
    }

    #[test]
    fn escaped_multibyte_utf8_in_quotes_does_not_panic() {
        let dark = Theme::dark();
        let samples = [
            ("rs", "\"\\é\" let n = 1;"),
            ("py", "\"\"\"\\é\"\"\"\nreturn 1"),
            ("js", "`\\é\nline2\\ü` const x = 2;"),
        ];
        for (lang, src) in samples {
            let out = highlight_code_lines(src, lang, &dark, "");
            let joined = out.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n");
            assert_eq!(joined, src, "lang={lang}");
            assert!(joined.contains("1") || joined.contains("2"));
        }
    }

    #[test]
    fn shell_hash_and_single_quote_backslash_do_not_swallow_line() {
        let dark = Theme::dark();
        let src = "echo $# ${#arr[@]} foo#bar 'C:\\' if true";
        let out = highlight_code_lines(src, "sh", &dark, "");
        assert_eq!(strip_ansi(&out[0]), src);
        assert!(!out[0].contains(&dark.syn_comment), "unexpected comment: {:?}", out[0]);
        assert!(out[0].contains(&format!("{}'C:\\'", dark.syn_string)), "missing string span: {:?}", out[0]);
        assert!(out[0].contains(&format!("{}if", dark.syn_keyword)), "trailing keyword swallowed: {:?}", out[0]);

        let with_comment = highlight_code_lines("echo ok # note\ncmd;#tail", "bash", &dark, "");
        assert!(with_comment[0].contains(&format!("{}# note", dark.syn_comment)));
        assert!(with_comment[1].contains(&format!("{}#tail", dark.syn_comment)));
    }

    #[test]
    fn sql_single_quote_treats_backslash_literally_and_handles_doubled_quotes() {
        let dark = Theme::dark();
        let src = "SELECT 'C:\\path\\' AS p, 'it''s' AS q FROM t WHERE id = 7;";
        let out = highlight_code_lines(src, "sql", &dark, "");
        assert_eq!(strip_ansi(&out[0]), src);
        assert!(out[0].contains(&format!("{}'C:\\path\\'", dark.syn_string)), "{:?}", out[0]);
        assert!(out[0].contains(&format!("{}'it''s'", dark.syn_string)), "{:?}", out[0]);
        assert!(out[0].contains(&format!("{}SELECT", dark.syn_keyword)), "{:?}", out[0]);
        assert!(out[0].contains(&format!("{}WHERE", dark.syn_keyword)), "{:?}", out[0]);
        assert!(out[0].contains(&format!("{}7", dark.syn_number)), "number after quotes swallowed: {:?}", out[0]);
    }

    #[test]
    fn rust_chars_raw_strings_and_attributes_with_brackets_stay_balanced() {
        let dark = Theme::dark();
        let src = concat!(
            "#[doc = \"array [0]\"]\n",
            "fn f() { let a = b'x'; let b = '\\''; let r = r#\"say \"hi\"\"#; let br = br#\"ok\"#; let n = 42; }",
        );
        let out = highlight_code_lines(src, "rs", &dark, "");
        assert_eq!(strip_ansi(&out[0]), "#[doc = \"array [0]\"]");
        assert!(out[0].contains(&format!("{}#[doc = \"array [0]\"]", dark.syn_type)), "attr lost Type style: {:?}", out[0]);
        assert_eq!(strip_ansi(&out[1]), src.lines().nth(1).unwrap());
        assert!(out[1].contains(&format!("{}'x'", dark.syn_string)), "{:?}", out[1]);
        assert!(out[1].contains(&format!("{}'\\''", dark.syn_string)), "{:?}", out[1]);
        assert!(out[1].contains(&format!("{}r#\"say \"hi\"\"#", dark.syn_string)), "{:?}", out[1]);
        assert!(out[1].contains(&format!("{}br#\"ok\"#", dark.syn_string)), "{:?}", out[1]);
        let after_raw = out[1].find("br#").unwrap();
        assert!(
            out[1][after_raw..].contains(&format!("{}let", dark.syn_keyword)),
            "keyword after raw string swallowed: {:?}",
            &out[1][after_raw..]
        );
        assert!(out[1].contains(&format!("{}42", dark.syn_number)), "{:?}", out[1]);
    }

    #[test]
    fn js_regex_literal_and_multiline_template_literal_work() {
        let dark = Theme::dark();
        let src = "const re = /https?:\\/\\//g; const x = 1;\nconst s = `line1\nline2`; const y = 2;";
        let out = highlight_code_lines(src, "js", &dark, "");
        assert_eq!(strip_ansi(&out[0]), "const re = /https?:\\/\\//g; const x = 1;");
        assert!(
            !out[0].contains(&dark.syn_comment),
            "regex // falsely started comment: {:?}",
            out[0]
        );
        assert!(out[0].contains(&format!("{}/https?:\\/\\//g", dark.syn_string)), "{:?}", out[0]);
        assert!(out[0].contains(&format!("{}1", dark.syn_number)), "{:?}", out[0]);

        let re_quote = highlight_code_lines("return /a\"b/; const z = 3;", "ts", &dark, "");
        assert!(re_quote[0].contains(&format!("{}/a\"b/", dark.syn_string)), "{:?}", re_quote[0]);
        assert!(re_quote[0].contains(&format!("{}3", dark.syn_number)), "{:?}", re_quote[0]);

        assert!(out[1].contains(&format!("{}`line1", dark.syn_string)), "{:?}", out[1]);
        assert!(
            out[2].contains(&format!("{}line2`", dark.syn_string)),
            "line2 inside multiline template literal lost StringLit: {:?}",
            out[2]
        );
        let after_tpl = out[2].find("line2`").unwrap();
        assert!(
            out[2][after_tpl..].contains(&format!("{}const", dark.syn_keyword)),
            "token after closing backtick swallowed: {:?}",
            &out[2][after_tpl..]
        );
        assert!(out[2].contains(&format!("{}2", dark.syn_number)), "{:?}", out[2]);
    }

    #[test]
    fn c_preprocessor_and_line_byte_guard_exact_boundary() {
        let dark = Theme::dark();
        let medium = format!("{}{}", " ".repeat(7_500), "#".repeat(7_500));
        let out_med = highlight_code_lines(&medium, "c", &dark, "");
        assert_eq!(strip_ansi(&out_med[0]), medium);
        assert!(out_med[0].contains(&format!("{}#", dark.syn_type)));

        let prefix = "let x = 1;";
        let at_limit = format!("{prefix}{}", " ".repeat(MAX_HIGHLIGHT_LINE_BYTES - prefix.len()));
        assert_eq!(at_limit.len(), 16_384);
        let out_at = highlight_code_lines(&at_limit, "rs", &dark, &dark.surface_elevated);
        assert_eq!(strip_ansi(&out_at[0]), at_limit);
        assert!(out_at[0].contains(&format!("{}let", dark.syn_keyword)));
        assert!(out_at[0].contains(&format!("{}1", dark.syn_number)));

        let over_limit = format!("{prefix}{}", " ".repeat(MAX_HIGHLIGHT_LINE_BYTES + 1 - prefix.len()));
        assert_eq!(over_limit.len(), 16_385);
        let out_over = highlight_code_lines(&over_limit, "rs", &dark, &dark.surface_elevated);
        assert_eq!(out_over.len(), 1);
        assert_eq!(strip_ansi(&out_over[0]), over_limit);
        assert!(out_over[0].starts_with(&dark.surface_elevated));
        assert!(!out_over[0].contains(&dark.syn_keyword));
        assert!(!out_over[0].contains(&dark.syn_number));

        let huge = format!("{}{}", " ".repeat(50_000), "#".repeat(50_000));
        let out_huge = highlight_code_lines(&huge, "c", &dark, &dark.surface_elevated);
        assert_eq!(out_huge.len(), 1);
        assert_eq!(strip_ansi(&out_huge[0]), huge);
        assert!(!out_huge[0].contains(&dark.syn_type), "expected 16KB guard bypass");
    }

    #[test]
    fn go_raw_backtick_and_multiline_streaming_isolation_work() {
        let dark = Theme::dark();
        let single = "re := regexp.MustCompile(`\"foo\" // bar`) // ok";
        let out_single = highlight_code_lines(single, "go", &dark, "");
        assert_eq!(strip_ansi(&out_single[0]), single);
        assert!(
            out_single[0].contains(&format!("{}`\"foo\" // bar`", dark.syn_string)),
            "{:?}",
            out_single[0]
        );
        assert!(
            out_single[0].contains(&format!("{}// ok", dark.syn_comment)),
            "{:?}",
            out_single[0]
        );

        let bs = "s := `a\\`; n := 1";
        let out_bs = highlight_code_lines(bs, "go", &dark, "");
        assert!(out_bs[0].contains(&format!("{}`a\\`", dark.syn_string)), "{:?}", out_bs[0]);
        assert!(out_bs[0].contains(&format!("{}1", dark.syn_number)), "{:?}", out_bs[0]);

        let multi = "s := `line1\n\"hi\" // nope\nxin chào`; return 7";
        let out = highlight_code_lines(multi, "go", &dark, "");
        assert_eq!(out.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n"), multi);
        assert!(out[0].contains(&format!("{}`line1", dark.syn_string)), "{:?}", out[0]);
        assert!(out[1].contains(&format!("{}\"hi\" // nope", dark.syn_string)), "{:?}", out[1]);
        assert!(!out[1].contains(&dark.syn_comment), "{:?}", out[1]);
        assert!(out[2].contains(&format!("{}xin chào`", dark.syn_string)), "{:?}", out[2]);
        assert!(out[2].contains(&format!("{}return", dark.syn_keyword)), "{:?}", out[2]);
        assert!(out[2].contains(&format!("{}7", dark.syn_number)), "{:?}", out[2]);

        // Unclosed raw backtick in one block must not leak BlockState into the next call.
        let unclosed = highlight_code_lines("s := `open", "go", &dark, "");
        assert_eq!(strip_ansi(&unclosed[0]), "s := `open");
        let next = highlight_code_lines("return 9", "go", &dark, "");
        assert!(next[0].contains(&format!("{}return", dark.syn_keyword)), "{:?}", next[0]);
        assert!(!next[0].contains(&dark.syn_string), "{:?}", next[0]);

        // Streaming line-by-line state matches highlight_code_lines output.
        let base_fg = dark.md_code.as_str();
        let mut st = BlockState::Normal;
        let streamed: Vec<String> = multi
            .lines()
            .map(|l| highlight_line(l, Lang::Go, &mut st, &dark, base_fg, ""))
            .collect();
        assert_eq!(st, BlockState::Normal);
        assert_eq!(streamed, out);
    }

    #[test]
    fn rust_multiline_raw_string_and_streaming_isolation_work() {
        let dark = Theme::dark();
        let src = "let s = r#\"\n\"hi\" // nope\n\"#; let x = 1;";
        let out = highlight_code_lines(src, "rs", &dark, "");
        assert_eq!(out.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n"), src);
        assert!(out[0].contains(&format!("{}r#\"", dark.syn_string)), "{:?}", out[0]);
        assert!(out[1].contains(&format!("{}\"hi\" // nope", dark.syn_string)), "{:?}", out[1]);
        assert!(!out[1].contains(&dark.syn_comment), "{:?}", out[1]);
        assert!(out[2].contains(&format!("{}\"#", dark.syn_string)), "{:?}", out[2]);
        let after_close = out[2].find("\"#").unwrap();
        assert!(
            out[2][after_close..].contains(&format!("{}let", dark.syn_keyword)),
            "{:?}",
            &out[2][after_close..]
        );
        assert!(out[2].contains(&format!("{}1", dark.syn_number)), "{:?}", out[2]);

        // Byte raw string with 2 hashes ignores single-hash terminator.
        let br_src = "let b = br##\"\n\"# stay\n\"##; let y = 2;";
        let br_out = highlight_code_lines(br_src, "rs", &dark, "");
        assert!(br_out[1].contains(&format!("{}\"# stay", dark.syn_string)), "{:?}", br_out[1]);
        assert!(br_out[2].contains(&format!("{}\"##", dark.syn_string)), "{:?}", br_out[2]);
        assert!(br_out[2].contains(&format!("{}2", dark.syn_number)), "{:?}", br_out[2]);

        // Unclosed Rust raw string in block 1 does not poison block 2.
        let _ = highlight_code_lines("let u = r#\"open", "rs", &dark, "");
        let next = highlight_code_lines("let z = 3;", "rs", &dark, "");
        assert!(next[0].contains(&format!("{}let", dark.syn_keyword)), "{:?}", next[0]);
        assert!(!next[0].contains(&dark.syn_string), "{:?}", next[0]);

        // Streaming line-by-line state matches highlight_code_lines output.
        let base_fg = dark.md_code.as_str();
        let mut st = BlockState::Normal;
        let streamed: Vec<String> = src
            .lines()
            .map(|l| highlight_line(l, Lang::Rust, &mut st, &dark, base_fg, ""))
            .collect();
        assert_eq!(st, BlockState::Normal);
        assert_eq!(streamed, out);
    }

    #[test]
    fn numeric_literals_stop_before_range_and_method_dot() {
        let dark = Theme::dark();
        let range = highlight_code_lines("0..len", "rs", &dark, "");
        assert_eq!(strip_ansi(&range[0]), "0..len");
        assert!(range[0].contains(&format!("{}0\x1b[22;23;39m", dark.syn_number)), "{:?}", range[0]);

        let method = highlight_code_lines("42.to_string()", "rs", &dark, "");
        assert_eq!(strip_ansi(&method[0]), "42.to_string()");
        assert!(method[0].contains(&format!("{}42\x1b[22;23;39m", dark.syn_number)), "{:?}", method[0]);
        assert!(method[0].contains(&format!("{}to_string", dark.syn_function)), "{:?}", method[0]);

        let float = highlight_code_lines("3.14", "rs", &dark, "");
        assert_eq!(strip_ansi(&float[0]), "3.14");
        assert!(float[0].contains(&format!("{}3.14\x1b[22;23;39m", dark.syn_number)), "{:?}", float[0]);

        let dotted = highlight_code_lines("1.2.3", "rs", &dark, "");
        assert_eq!(strip_ansi(&dotted[0]), "1.2.3");
        assert!(dotted[0].contains(&format!("{}1.2\x1b[22;23;39m", dark.syn_number)), "{:?}", dotted[0]);
    }

    #[test]
    fn parse_lang_trims_leading_whitespace_and_token_specific_aliases() {
        assert_eq!(parse_lang("  rust"), Some(Lang::Rust));
        assert_eq!(parse_lang("\t tsx, linenums"), Some(Lang::JsTs));
        assert_eq!(parse_lang("yaml"), Some(Lang::TomlYaml));
        assert_eq!(parse_lang("pwsh"), Some(Lang::Shell));
        assert_eq!(parse_lang("c"), Some(Lang::C));

        let dark = Theme::dark();
        let c_out = highlight_code_lines("#include <stdio.h>\nint main() { return 0; }", "c", &dark, "");
        assert!(c_out[0].contains(&format!("{}#include", dark.syn_type)), "{:?}", c_out[0]);
        assert!(c_out[1].contains(&format!("{}int", dark.syn_type)), "{:?}", c_out[1]);
        assert!(c_out[1].contains(&format!("{}return", dark.syn_keyword)), "{:?}", c_out[1]);

        let py_out = highlight_code_lines("@dec\ndef f(): return True", "py", &dark, "");
        assert!(py_out[0].contains(&format!("{}@dec", dark.syn_type)), "{:?}", py_out[0]);

        let sql_out = highlight_code_lines("-- comment\nSELECT 1;", "sql", &dark, "");
        assert!(sql_out[0].contains(&format!("{}-- comment", dark.syn_comment)), "{:?}", sql_out[0]);
        assert!(sql_out[1].contains(&format!("{}SELECT", dark.syn_keyword)), "{:?}", sql_out[1]);

        let yaml_out = highlight_code_lines("# hdr\nenabled: true", "yaml", &dark, "");
        assert!(yaml_out[0].contains(&format!("{}# hdr", dark.syn_comment)), "{:?}", yaml_out[0]);
        assert!(yaml_out[1].contains(&format!("{}true", dark.syn_keyword)), "{:?}", yaml_out[1]);

        let pwsh_out = highlight_code_lines("if true; then echo ok; fi", "pwsh", &dark, "");
        assert!(pwsh_out[0].contains(&format!("{}if", dark.syn_keyword)), "{:?}", pwsh_out[0]);

        let tsx_out = highlight_code_lines("const n: number = 1;", "tsx", &dark, "");
        assert!(tsx_out[0].contains(&format!("{}const", dark.syn_keyword)), "{:?}", tsx_out[0]);
        assert!(tsx_out[0].contains(&format!("{}number", dark.syn_type)), "{:?}", tsx_out[0]);
        assert!(tsx_out[0].contains(&format!("{}1", dark.syn_number)), "{:?}", tsx_out[0]);
    }
}

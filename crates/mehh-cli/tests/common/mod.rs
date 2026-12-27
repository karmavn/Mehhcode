#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub struct StrippedProd {
    pub comment_free: String,
    pub code_only: String,
}

pub fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub fn blank_range_preserving_newlines(buf: &mut [u8], start: usize, end: usize) {
    for b in &mut buf[start..end] {
        if *b != b'\n' {
            *b = b' ';
        }
    }
}

/// Produces two 1:1 byte-aligned views of `src`:
/// - `comment_free`: comments replaced by spaces (preserves newlines and literals)
/// - `code_only`: both comments and string/char literals replaced by spaces
pub fn blank_comments_and_literals_paired(src: &str) -> (Vec<u8>, Vec<u8>) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut comment_free = bytes.to_vec();
    let mut code_only = bytes.to_vec();
    let mut i = 0usize;

    while i < n {
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            blank_range_preserving_newlines(&mut comment_free, start, i);
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            blank_range_preserving_newlines(&mut comment_free, start, i);
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        // Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        let is_raw_lit = bytes[i] == b'r'
            || (i + 1 < n && (bytes[i] == b'b' || bytes[i] == b'c') && bytes[i + 1] == b'r');
        if !prev_is_ident && is_raw_lit {
            let lit_start = i;
            let r_pos = if bytes[lit_start] == b'r' {
                lit_start
            } else {
                lit_start + 1
            };
            let mut j = r_pos + 1;
            while j < n && bytes[j] == b'#' {
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                let hashes = j - (r_pos + 1);
                j += 1;
                while j < n {
                    if bytes[j] == b'"'
                        && j + hashes < n
                        && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                blank_range_preserving_newlines(&mut code_only, lit_start, j);
                i = j;
                continue;
            }
        }
        // Normal / byte / c-string literal
        if bytes[i] == b'"'
            || (!prev_is_ident
                && i + 1 < n
                && (bytes[i] == b'b' || bytes[i] == b'c')
                && bytes[i + 1] == b'"')
        {
            let start = i;
            i += if bytes[i] == b'"' { 1 } else { 2 };
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        // Character / byte literal ('x', '\'', '\u{...}', b'x') without consuming lifetimes ('a)
        let char_quote = if bytes[i] == b'\'' {
            Some(i)
        } else if !prev_is_ident && bytes[i] == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = char_quote {
            if q + 3 < n && bytes[q + 1] == b'\\' {
                let limit = (q + 16).min(n);
                let mut close = None;
                let mut k = q + 3;
                while k < limit && bytes[k] != b'\n' {
                    if bytes[k] == b'\'' {
                        close = Some(k);
                        break;
                    }
                    k += 1;
                }
                if let Some(end_q) = close {
                    blank_range_preserving_newlines(&mut code_only, i, end_q + 1);
                    i = end_q + 1;
                    continue;
                }
            } else if q + 1 < n && bytes[q + 1] != b'\'' && bytes[q + 1] != b'\n' {
                if let Some(ch) = src[q + 1..].chars().next() {
                    let after_ch = q + 1 + ch.len_utf8();
                    if after_ch < n && bytes[after_ch] == b'\'' {
                        blank_range_preserving_newlines(&mut code_only, i, after_ch + 1);
                        i = after_ch + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    (comment_free, code_only)
}

pub fn read_word(buf: &[u8], pos: usize) -> (&str, usize) {
    let mut end = pos;
    while end < buf.len() && is_ident_byte(buf[end]) {
        end += 1;
    }
    let s = std::str::from_utf8(&buf[pos..end]).unwrap_or("");
    (s, end)
}

pub fn skip_ws(buf: &[u8], mut pos: usize) -> usize {
    while pos < buf.len() && buf[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

pub fn parse_attr_end_with_kind(buf: &[u8], start: usize) -> Option<(usize, bool, String)> {
    let n = buf.len();
    if start >= n || buf[start] != b'#' {
        return None;
    }
    let mut i = start + 1;
    while i < n && buf[i].is_ascii_whitespace() {
        i += 1;
    }
    let is_inner = i < n && buf[i] == b'!';
    if is_inner {
        i += 1;
        while i < n && buf[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    if i >= n || buf[i] != b'[' {
        return None;
    }
    let inner_start = i + 1;
    let mut depth = 1usize;
    i += 1;
    while i < n && depth > 0 {
        match buf[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    if depth != 0 {
        return None;
    }
    let inner_end = i - 1;
    let compact: String = buf[inner_start..inner_end]
        .iter()
        .filter(|b| !b.is_ascii_whitespace())
        .map(|&b| b as char)
        .collect();
    Some((i, is_inner, compact))
}

pub fn parse_outer_attr_end(buf: &[u8], start: usize) -> Option<(usize, String)> {
    let (end, is_inner, compact) = parse_attr_end_with_kind(buf, start)?;
    (!is_inner).then_some((end, compact))
}

pub fn is_cfg_all_body_test(inner: &str) -> bool {
    let matches_test = |item: &str| {
        item == "test"
            || item
                .strip_prefix("all(")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(is_cfg_all_body_test)
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, b) in inner.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if matches_test(&inner[start..idx]) {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    matches_test(&inner[start..])
}

pub fn is_cfg_test_attr(compact: &str) -> bool {
    compact == "cfg(test)"
        || compact
            .strip_prefix("cfg(all(")
            .and_then(|s| s.strip_suffix("))"))
            .is_some_and(is_cfg_all_body_test)
}

pub fn peek_annotated_item_keyword(buf: &[u8], cursor: usize) -> &str {
    let n = buf.len();
    let mut peek = skip_ws(buf, cursor);
    loop {
        peek = skip_ws(buf, peek);
        if peek >= n || !is_ident_byte(buf[peek]) {
            return "";
        }
        let (word, next) = read_word(buf, peek);
        match word {
            "pub" => {
                peek = skip_ws(buf, next);
                if peek < n && buf[peek] == b'(' {
                    let mut p = 1usize;
                    peek += 1;
                    while peek < n && p > 0 {
                        match buf[peek] {
                            b'(' => p += 1,
                            b')' => p -= 1,
                            _ => {}
                        }
                        peek += 1;
                    }
                }
            }
            "default" | "async" | "unsafe" => {
                let after = skip_ws(buf, next);
                if after < n && buf[after] == b'{' {
                    return "";
                }
                peek = after;
            }
            "extern" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "crate") || (after < n && buf[after] == b'{') {
                    peek = after;
                } else {
                    return "extern";
                }
            }
            "const" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "unsafe" | "extern") {
                    peek = after;
                } else {
                    return "const";
                }
            }
            other => return other,
        }
    }
}

pub fn find_annotated_node_end(buf: &[u8], cursor: usize) -> usize {
    let n = buf.len();
    let mut peek = skip_ws(buf, cursor);

    let first_kw = loop {
        peek = skip_ws(buf, peek);
        if peek >= n || !is_ident_byte(buf[peek]) {
            break "";
        }
        let (word, next) = read_word(buf, peek);
        match word {
            "pub" => {
                peek = skip_ws(buf, next);
                if peek < n && buf[peek] == b'(' {
                    let mut p = 1usize;
                    peek += 1;
                    while peek < n && p > 0 {
                        match buf[peek] {
                            b'(' => p += 1,
                            b')' => p -= 1,
                            _ => {}
                        }
                        peek += 1;
                    }
                }
            }
            "default" | "async" | "unsafe" => {
                let after = skip_ws(buf, next);
                if after < n && buf[after] == b'{' {
                    peek = after;
                    break "";
                }
                peek = after;
            }
            "extern" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "crate") || (after < n && buf[after] == b'{') {
                    peek = after;
                } else {
                    break "extern";
                }
            }
            "const" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "unsafe" | "extern") {
                    peek = after;
                } else {
                    break "const";
                }
            }
            other => break other,
        }
    };

    let mut p = 0i32;
    let mut b = 0i32;
    let mut c = 0i32;

    if matches!(first_kw, "use" | "type" | "static" | "const" | "crate" | "let") {
        let mut k = cursor;
        while k < n {
            match buf[k] {
                b'(' => p += 1,
                b')' if p == 0 && b == 0 && c == 0 => return k,
                b')' => p -= 1,
                b'[' => b += 1,
                b']' if p == 0 && b == 0 && c == 0 => return k,
                b']' => b -= 1,
                b'{' => c += 1,
                b'}' if p == 0 && b == 0 && c == 0 => return k,
                b'}' => c -= 1,
                b';' if p == 0 && b == 0 && c == 0 => return k + 1,
                _ => {}
            }
            k += 1;
        }
        return n;
    }

    if (peek < n && buf[peek] == b'{')
        || matches!(
            first_kw,
            "mod"
                | "fn"
                | "struct"
                | "enum"
                | "union"
                | "trait"
                | "impl"
                | "extern"
                | "macro_rules"
                | "if"
                | "while"
                | "for"
                | "loop"
                | "match"
        )
    {
        let mut entered_body = false;
        let mut k = cursor;
        while k < n {
            match buf[k] {
                b'(' => p += 1,
                b')' if p == 0 && b == 0 && c == 0 => return k,
                b')' => p -= 1,
                b'[' => b += 1,
                b']' if p == 0 && b == 0 && c == 0 => return k,
                b']' => b -= 1,
                b'{' => {
                    if p == 0 && b == 0 && c == 0 {
                        entered_body = true;
                    }
                    c += 1;
                }
                b'}' if p == 0 && b == 0 && c == 0 => return k,
                b'}' => {
                    c -= 1;
                    if entered_body && p == 0 && b == 0 && c == 0 {
                        let after = skip_ws(buf, k + 1);
                        let (next_kw, _) = read_word(buf, after);
                        if first_kw == "if" && next_kw == "else" {
                            entered_body = false;
                        } else {
                            return k + 1;
                        }
                    }
                }
                b';' if !entered_body && p == 0 && b == 0 && c == 0 => return k + 1,
                _ => {}
            }
            k += 1;
        }
        return n;
    }

    let mut entered_brace = false;
    let mut k = cursor;
    while k < n {
        match buf[k] {
            b'(' => p += 1,
            b')' if p == 0 && b == 0 && c == 0 => return k,
            b')' => p -= 1,
            b'[' => b += 1,
            b']' if p == 0 && b == 0 && c == 0 => return k,
            b']' => b -= 1,
            b'{' => {
                if p == 0 && b == 0 && c == 0 {
                    entered_brace = true;
                }
                c += 1;
            }
            b'}' if p == 0 && b == 0 && c == 0 => return k,
            b'}' => {
                c -= 1;
                if entered_brace && p == 0 && b == 0 && c == 0 {
                    return k + 1;
                }
            }
            b',' | b';' if p == 0 && b == 0 && c == 0 => return k + 1,
            _ => {}
        }
        k += 1;
    }
    n
}

pub fn extract_production_views(src: &str) -> StrippedProd {
    let (mut comment_free, mut code_only) = blank_comments_and_literals_paired(src);
    let n = code_only.len();
    let mut i = 0usize;
    while i < n {
        if code_only[i] == b'#' {
            if let Some((mut cursor, compact)) = parse_outer_attr_end(&code_only, i) {
                if is_cfg_test_attr(&compact) {
                    loop {
                        let ws = skip_ws(&code_only, cursor);
                        if let Some((next_end, _)) = parse_outer_attr_end(&code_only, ws) {
                            cursor = next_end;
                        } else {
                            cursor = ws;
                            break;
                        }
                    }
                    let node_end = find_annotated_node_end(&code_only, cursor);
                    blank_range_preserving_newlines(&mut comment_free, i, node_end);
                    blank_range_preserving_newlines(&mut code_only, i, node_end);
                    i = node_end;
                    continue;
                }
                i = cursor;
                continue;
            }
        }
        i += 1;
    }
    StrippedProd {
        comment_free: String::from_utf8(comment_free).expect("valid UTF-8"),
        code_only: String::from_utf8(code_only).expect("valid UTF-8"),
    }
}

pub fn blank_comments_and_literals(src: &str) -> Vec<u8> {
    blank_comments_and_literals_paired(src).1
}

pub fn strip_non_code_and_cfg_test(src: &str) -> String {
    extract_production_views(src).code_only
}

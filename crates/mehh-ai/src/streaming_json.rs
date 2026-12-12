//! Streaming incremental JSON parser, JSON repair helper, and tool call arguments streaming.

use serde_json::{Map, Value};

/// Repairs malformed JSON string literals by:
/// - escaping raw control characters inside strings
/// - doubling backslashes before invalid escape characters
pub fn repair_json(json: &str) -> String {
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chars = json.char_indices().peekable();

    while let Some((_, ch)) = chars.next() {
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            continue;
        }

        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            continue;
        }

        if ch == '\\' {
            match chars.peek().copied() {
                None => {
                    repaired.push_str("\\\\");
                    continue;
                }
                Some((next_byte_idx, 'u')) => {
                    let remaining = &json[next_byte_idx..];
                    if remaining.len() >= 5
                        && remaining.as_bytes()[1..5].iter().all(|b| b.is_ascii_hexdigit())
                    {
                        repaired.push('\\');
                        repaired.push_str(&remaining[..5]);
                        for _ in 0..5 {
                            chars.next();
                        }
                        continue;
                    }
                    repaired.push_str("\\\\");
                    continue;
                }
                Some((_, next_ch))
                    if matches!(next_ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') =>
                {
                    repaired.push('\\');
                    repaired.push(next_ch);
                    chars.next();
                    continue;
                }
                Some(_) => {
                    repaired.push_str("\\\\");
                    continue;
                }
            }
        }

        if (ch as u32) <= 0x1f {
            match ch {
                '\x08' => repaired.push_str("\\b"),
                '\x0c' => repaired.push_str("\\f"),
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                _ => repaired.push_str(&format!("\\u{:04x}", ch as u32)),
            }
        } else {
            repaired.push(ch);
        }
    }

    repaired
}

/// Parses the model's complete arguments text of a finished tool call.
/// Returns (arguments, arguments_error).
pub fn parse_tool_call_arguments(
    json: Option<&str>,
) -> (Map<String, Value>, Option<String>) {
    let Some(text) = json else {
        return (Map::new(), None);
    };
    if text.trim().is_empty() {
        return (Map::new(), None);
    }

    let parsed_val: Result<Value, _> = serde_json::from_str(text).or_else(|orig_err| {
        let repaired = repair_json(text);
        if repaired != text {
            serde_json::from_str(&repaired).map_err(|_| orig_err)
        } else {
            Err(orig_err)
        }
    });

    match parsed_val {
        Ok(Value::Object(map)) => (map, None),
        Ok(_) => (
            Map::new(),
            Some(format!(
                "Tool arguments must be a JSON object\n\nReceived arguments:\n{}",
                text
            )),
        ),
        Err(err) => (
            Map::new(),
            Some(format!("{}\n\nReceived arguments:\n{}", err, text)),
        ),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Slot {
    Root,
    Member(String),
    Element(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Key,
    Colon,
    Value,
    Comma,
}

#[derive(Debug, Clone)]
enum Container {
    Object(Map<String, Value>),
    Array(Vec<Value>),
}

#[derive(Debug, Clone)]
struct Frame {
    container: Container,
    slot: Option<Slot>,
    size: usize,
    byte_weight: usize,
    key: Option<String>,
    phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringTarget {
    Key,
    Value,
}

#[derive(Debug, Clone)]
struct OpenString {
    target: StringTarget,
    slot: Option<Slot>,
    text: String,
    value_len: usize,
    escape: String,
    pending_surrogate: Option<u16>,
}

const CREDIT_PER_APPEND: usize = 256;
const CREDIT_PER_CHARACTER: usize = 8;
const MAX_PENDING_SCALAR_LENGTH: usize = 64;
const MAX_SCALAR_BYTES: usize = 256;
const MAX_NESTING_DEPTH: usize = 128;

fn simple_escape(ch: char) -> Option<&'static str> {
    match ch {
        '"' => Some("\""),
        '\\' => Some("\\"),
        '/' => Some("/"),
        'b' => Some("\x08"),
        'f' => Some("\x0c"),
        'n' => Some("\n"),
        'r' => Some("\r"),
        't' => Some("\t"),
        _ => None,
    }
}

fn is_delimiter(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | '\r' | ',' | ':' | '{' | '}' | '[' | ']' | '"'
    )
}

fn scalar_value(token: &str) -> Option<Value> {
    match token {
        "true" => Some(Value::Bool(true)),
        "false" => Some(Value::Bool(false)),
        "null" => Some(Value::Null),
        _ => {
            if let Ok(val) = serde_json::from_str::<Value>(token) {
                if val.is_number() {
                    return Some(val);
                }
            }
            None
        }
    }
}

fn pending_scalar_value(token: &str) -> Option<Value> {
    if !token.is_empty() {
        if "true".starts_with(token) {
            return Some(Value::Bool(true));
        }
        if "false".starts_with(token) {
            return Some(Value::Bool(false));
        }
        if "null".starts_with(token) {
            return Some(Value::Null);
        }
    }

    if let Ok(val) = serde_json::from_str::<Value>(token) {
        if val.is_number() {
            return Some(val);
        }
    }

    if let Some(pos) = token.rfind(['e', 'E']) {
        let suffix = &token[pos + 1..];
        if suffix.is_empty() || suffix == "+" || suffix == "-" {
            let mantissa = &token[..pos];
            if let Ok(val) = serde_json::from_str::<Value>(mantissa) {
                if val.is_number() {
                    return Some(val);
                }
            }
        }
    }

    None
}

fn set_slot(container: &mut Container, slot: &Slot, value: Value) {
    match (container, slot) {
        (Container::Array(elements), Slot::Element(index)) => {
            if *index == elements.len() {
                elements.push(value);
            } else if *index < elements.len() {
                elements[*index] = value;
            }
        }
        (Container::Object(members), Slot::Member(key)) => {
            members.insert(key.clone(), value);
        }
        _ => {}
    }
}

/// Incremental, tolerant streaming JSON parser.
#[derive(Debug, Default)]
pub struct StreamingJsonParser {
    root: Option<Value>,
    done: bool,
    stack: Vec<Frame>,
    open_string: Option<OpenString>,
    scalar: String,
    scalar_slot: Option<Slot>,
    path_cost: usize,
    credit: usize,
    dirty: bool,
    snapshot_cache: Option<Value>,
    snapshot_rev: u64,
}

impl StreamingJsonParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, text: &str) {
        self.credit = self.credit.saturating_add(
            CREDIT_PER_APPEND.saturating_add(CREDIT_PER_CHARACTER.saturating_mul(text.len())),
        );
        let mut index = 0;
        while index < text.len() && !self.done {
            if self.open_string.is_some() {
                index = self.read_string(text, index);
            } else if !self.scalar.is_empty() {
                index = self.read_scalar(text, index);
            } else {
                let Some(ch) = text[index..].chars().next() else {
                    break;
                };
                index += ch.len_utf8();
                self.structural(ch);
            }
        }
    }

    fn refresh_snapshot(&mut self) -> bool {
        if !self.dirty {
            return false;
        }
        let pending = self.pending_scalar();
        let open_text_cost = self.open_string.as_ref().map_or(0, |open| {
            let open_len = match open.target {
                StringTarget::Key => open.text.len(),
                StringTarget::Value => open.value_len,
            };
            open_len / 64
        });
        let cost = self.path_cost + open_text_cost + if pending.is_some() { 1 } else { 0 };
        if cost > self.credit {
            return false;
        }
        self.credit -= cost;
        self.dirty = false;
        let next = self.copy_open_path(pending);
        if next != self.snapshot_cache {
            self.snapshot_cache = next;
            self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
            true
        } else {
            false
        }
    }

    pub fn snapshot(&mut self) -> Option<Value> {
        self.refresh_snapshot();
        self.snapshot_cache.clone()
    }

    pub(crate) fn snapshot_if_changed(&mut self, last_rev: &mut u64) -> Option<Option<&Value>> {
        self.refresh_snapshot();
        if self.snapshot_rev == *last_rev {
            return None;
        }
        *last_rev = self.snapshot_rev;
        Some(self.snapshot_cache.as_ref())
    }

    fn read_string(&mut self, text: &str, start: usize) -> usize {
        let mut run_start = start;

        for (offset, ch) in text[start..].char_indices() {
            let abs_index = start + offset;

            if self
                .open_string
                .as_ref()
                .is_some_and(|open| !open.escape.is_empty())
            {
                if self.continue_escape(ch) {
                    run_start = abs_index + ch.len_utf8();
                    continue;
                }
                run_start = abs_index;
            }

            if ch == '"' {
                if abs_index > run_start {
                    self.append_string(&text[run_start..abs_index]);
                }
                self.end_string();
                return abs_index + 1;
            }

            if ch == '\\' {
                if abs_index > run_start {
                    self.append_string(&text[run_start..abs_index]);
                }
                if let Some(open) = self.open_string.as_mut() {
                    open.escape.push('\\');
                }
                run_start = abs_index + 1;
            }
        }

        if text.len() > run_start {
            self.append_string(&text[run_start..]);
        }

        text.len()
    }

    fn continue_escape(&mut self, ch: char) -> bool {
        let Some(escape_state) = self.open_string.as_ref().map(|o| o.escape.clone()) else {
            return false;
        };
        if escape_state == "\\" {
            if let Some(decoded) = simple_escape(ch) {
                if let Some(open) = self.open_string.as_mut() {
                    open.escape.clear();
                }
                self.append_string(decoded);
                return true;
            }
            if ch == 'u' {
                if let Some(open) = self.open_string.as_mut() {
                    open.escape.push('u');
                }
                return true;
            }
            if let Some(open) = self.open_string.as_mut() {
                open.escape.clear();
            }
            self.append_string("\\");
            return false;
        }

        if ch.is_ascii_hexdigit() {
            let hex_str = {
                let Some(open) = self.open_string.as_mut() else {
                    return false;
                };
                open.escape.push(ch);
                if open.escape.len() < 6 {
                    return true;
                }
                let hex = open.escape[2..6].to_string();
                open.escape.clear();
                hex
            };

            if let Ok(code) = u32::from_str_radix(&hex_str, 16) {
                if let Some(c) = char::from_u32(code) {
                    let mut buf = [0u8; 4];
                    let s: &str = c.encode_utf8(&mut buf);
                    self.append_string(s);
                } else if (0xd800..=0xdbff).contains(&code) {
                    if let Some(open) = self.open_string.as_mut() {
                        open.pending_surrogate = Some(code as u16);
                    }
                } else if (0xdc00..=0xdfff).contains(&code) {
                    let high = self
                        .open_string
                        .as_mut()
                        .and_then(|open| open.pending_surrogate.take());
                    if let Some(h) = high {
                        let combined = 0x10000 + (((h as u32) - 0xd800) << 10) + (code - 0xdc00);
                        if let Some(c) = char::from_u32(combined) {
                            let mut buf = [0u8; 4];
                            let s: &str = c.encode_utf8(&mut buf);
                            self.append_string(s);
                        }
                    }
                }
            }
            return true;
        }

        let literal = self
            .open_string
            .as_mut()
            .map(|open| std::mem::take(&mut open.escape))
            .unwrap_or_default();
        self.append_string(&literal);
        false
    }

    fn append_string(&mut self, text: &str) {
        {
            let Some(open) = self.open_string.as_mut() else {
                return;
            };
            open.pending_surrogate = None;
            if open.target == StringTarget::Key {
                open.text.push_str(text);
                return;
            }
            open.value_len += text.len();
        }
        let Some(slot) = self.open_string.as_ref().and_then(|o| o.slot.as_ref()) else {
            return;
        };
        self.dirty = true;
        match slot {
            Slot::Root => {
                if let Some(Value::String(s)) = self.root.as_mut() {
                    s.push_str(text);
                }
            }
            Slot::Element(index) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Array(elements) = &mut frame.container {
                        if let Some(Value::String(s)) = elements.get_mut(*index) {
                            s.push_str(text);
                        }
                    }
                }
            }
            Slot::Member(key) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Object(members) = &mut frame.container {
                        if let Some(Value::String(s)) = members.get_mut(key) {
                            s.push_str(text);
                        }
                    }
                }
            }
        }
    }

    fn end_string(&mut self) {
        let Some(open) = self.open_string.take() else {
            return;
        };
        if open.target == StringTarget::Key {
            if let Some(frame) = self.stack.last_mut() {
                frame.key = Some(open.text);
                frame.phase = Phase::Colon;
            }
            return;
        }
        if open.target == StringTarget::Value && open.slot.is_some() {
            if let Some(frame) = self.stack.last_mut() {
                let w = open.value_len / 64;
                frame.byte_weight += w;
                self.path_cost += w;
            }
        }
        self.value_ended();
    }

    fn read_scalar(&mut self, text: &str, start: usize) -> usize {
        let mut end = start;
        for (offset, ch) in text[start..].char_indices() {
            if is_delimiter(ch) {
                end = start + offset;
                break;
            }
            end = start + offset + ch.len_utf8();
        }
        if end > start {
            let remaining = MAX_SCALAR_BYTES.saturating_sub(self.scalar.len());
            if remaining > 0 {
                let slice = &text[start..end];
                let take = slice.floor_char_boundary(remaining);
                self.scalar.push_str(&slice[..take]);
            }
            if self.scalar_slot.is_some() {
                self.dirty = true;
            }
        }
        if end < text.len() {
            self.end_scalar();
        }
        end
    }

    fn end_scalar(&mut self) {
        let token = std::mem::take(&mut self.scalar);
        let slot = self.scalar_slot.take();
        if let Some(val) = scalar_value(&token) {
            self.place(slot, val);
        }
        self.value_ended();
    }

    fn pending_scalar(&self) -> Option<(Slot, Value)> {
        let slot = self.scalar_slot.as_ref()?;
        if self.scalar.is_empty() || self.scalar.len() > MAX_PENDING_SCALAR_LENGTH {
            return None;
        }
        let val = pending_scalar_value(&self.scalar)?;
        Some((slot.clone(), val))
    }

    fn structural(&mut self, ch: char) {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {}
            '"' => self.start_string(),
            '{' => self.open_container(Container::Object(Map::new())),
            '[' => self.open_container(Container::Array(Vec::new())),
            '}' | ']' => self.close_container(),
            ':' => {
                if let Some(frame) = self.stack.last_mut() {
                    if matches!(frame.container, Container::Object(_)) && frame.phase == Phase::Colon {
                        frame.phase = Phase::Value;
                    }
                }
            }
            ',' => {
                if let Some(frame) = self.stack.last_mut() {
                    frame.phase = if matches!(frame.container, Container::Array(_)) {
                        Phase::Value
                    } else {
                        Phase::Key
                    };
                }
            }
            _ => {
                self.scalar.push(ch);
                self.scalar_slot = self.value_slot();
                if self.scalar_slot.is_some() {
                    self.dirty = true;
                }
            }
        }
    }

    fn value_slot(&self) -> Option<Slot> {
        let Some(frame) = self.stack.last() else {
            return if self.root.is_none() {
                Some(Slot::Root)
            } else {
                None
            };
        };

        match &frame.container {
            Container::Array(elements) => Some(Slot::Element(elements.len())),
            Container::Object(_) => {
                if frame.phase == Phase::Value || frame.phase == Phase::Colon {
                    frame.key.clone().map(Slot::Member)
                } else {
                    None
                }
            }
        }
    }

    fn start_string(&mut self) {
        if let Some(frame) = self.stack.last() {
            if matches!(frame.container, Container::Object(_))
                && (frame.phase == Phase::Key || frame.phase == Phase::Comma)
            {
                self.open_string = Some(OpenString {
                    target: StringTarget::Key,
                    slot: None,
                    text: String::new(),
                    value_len: 0,
                    escape: String::new(),
                    pending_surrogate: None,
                });
                return;
            }
        }

        let slot = self.value_slot();
        self.open_string = Some(OpenString {
            target: StringTarget::Value,
            slot: slot.clone(),
            text: String::new(),
            value_len: 0,
            escape: String::new(),
            pending_surrogate: None,
        });
        self.place(slot, Value::String(String::new()));
    }

    fn open_container(&mut self, container: Container) {
        if self.stack.len() >= MAX_NESTING_DEPTH {
            self.done = true;
            return;
        }
        let slot = self.value_slot();
        let counted = slot.is_some();
        let is_array = matches!(container, Container::Array(_));
        self.stack.push(Frame {
            container,
            slot,
            size: 0,
            byte_weight: 0,
            key: None,
            phase: if is_array { Phase::Value } else { Phase::Key },
        });
        if counted {
            self.path_cost += 1;
        }
        self.dirty = true;
    }

    fn close_container(&mut self) {
        let Some(frame) = self.stack.pop() else { return; };
        let counted = frame.slot.is_some();
        self.path_cost = self
            .path_cost
            .saturating_sub(frame.size + frame.byte_weight + usize::from(counted));
        self.dirty = true;
        let closed_weight = (frame.size + frame.byte_weight) / 4;
        let val = match frame.container {
            Container::Object(m) => Value::Object(m),
            Container::Array(a) => Value::Array(a),
        };
        if counted {
            if let Some(parent) = self.stack.last_mut() {
                parent.byte_weight += closed_weight;
                self.path_cost += closed_weight;
            }
        }
        self.place(frame.slot, val);
        self.value_ended();
    }

    fn value_ended(&mut self) {
        let Some(frame) = self.stack.last_mut() else {
            if self.root.is_some() {
                self.done = true;
            }
            return;
        };
        frame.phase = Phase::Comma;
    }

    fn place(&mut self, slot: Option<Slot>, value: Value) {
        let Some(slot) = slot else { return; };
        self.dirty = true;
        match slot {
            Slot::Root => {
                self.root = Some(value);
            }
            Slot::Element(index) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Array(elements) = &mut frame.container {
                        if index == elements.len() {
                            frame.size += 1;
                            self.path_cost += 1;
                            elements.push(value);
                        } else if index < elements.len() {
                            elements[index] = value;
                        }
                    }
                }
            }
            Slot::Member(key) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Object(members) = &mut frame.container {
                        if !members.contains_key(&key) {
                            frame.size += 1;
                            self.path_cost += 1;
                        }
                        members.insert(key, value);
                    }
                }
            }
        }
    }

    fn copy_open_path(&self, pending: Option<(Slot, Value)>) -> Option<Value> {
        if self.stack.is_empty() {
            return match pending {
                Some((Slot::Root, val)) => Some(val),
                _ => self.root.clone(),
            };
        }

        let mut child: Option<Value> = None;
        let mut child_slot: Option<Slot> = None;

        for depth in (0..self.stack.len()).rev() {
            let frame = &self.stack[depth];
            let mut copy = frame.container.clone();

            if depth == self.stack.len() - 1 {
                if let Some((ref slot, ref val)) = pending {
                    set_slot(&mut copy, slot, val.clone());
                }
            }

            if let (Some(c), Some(ref cs)) = (child, child_slot) {
                set_slot(&mut copy, cs, c);
            }

            child = Some(match copy {
                Container::Object(m) => Value::Object(m),
                Container::Array(a) => Value::Array(a),
            });
            child_slot = frame.slot.clone();
        }

        match child_slot {
            Some(Slot::Root) => child,
            _ => self.root.clone(),
        }
    }
}

const MAX_TOOL_ARGS_BYTES: usize = 16 * 1024 * 1024;

/// Helper tracking streaming tool call argument chunks.
#[derive(Debug)]
pub struct ToolCallArgumentsStream {
    text: String,
    parser: Option<StreamingJsonParser>,
    snapshot_rev: u64,
    arguments: Map<String, Value>,
    overflowed: bool,
}

impl Default for ToolCallArgumentsStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCallArgumentsStream {
    /// Creates an incremental argument stream that parses partial snapshots mid-stream.
    pub fn new() -> Self {
        Self {
            text: String::new(),
            parser: Some(StreamingJsonParser::new()),
            snapshot_rev: 0,
            arguments: Map::new(),
            overflowed: false,
        }
    }

    /// Creates a deferred argument stream that buffers raw chunks without mid-stream parsing,
    /// parsing once in [`Self::finish`].
    pub fn new_deferred() -> Self {
        Self {
            text: String::new(),
            parser: None,
            snapshot_rev: 0,
            arguments: Map::new(),
            overflowed: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn append(&mut self, delta: &str) -> Map<String, Value> {
        let _ = self.append_if_changed(delta);
        self.arguments.clone()
    }

    pub fn append_if_changed(&mut self, delta: &str) -> Option<&Map<String, Value>> {
        if self.overflowed {
            return None;
        }
        if self.text.len().saturating_add(delta.len()) > MAX_TOOL_ARGS_BYTES {
            self.overflowed = true;
            return None;
        }
        self.text.push_str(delta);
        if let Some(parser) = self.parser.as_mut() {
            parser.append(delta);
            self.update_partial_if_changed()
        } else {
            None
        }
    }

    pub fn replace(&mut self, text: &str) -> Map<String, Value> {
        let _ = self.replace_if_changed(text);
        self.arguments.clone()
    }

    pub fn replace_if_changed(&mut self, text: &str) -> Option<&Map<String, Value>> {
        if !self.overflowed && text.starts_with(&self.text) {
            let delta = &text[self.text.len()..];
            if delta.is_empty() {
                None
            } else {
                self.append_if_changed(delta)
            }
        } else {
            let had_args = !self.arguments.is_empty();
            self.text.clear();
            if let Some(parser) = self.parser.as_mut() {
                *parser = StreamingJsonParser::new();
            }
            self.snapshot_rev = 0;
            self.arguments.clear();
            self.overflowed = false;
            if let Some(updated) = self.append_if_changed(text) {
                let _ = updated;
                Some(&self.arguments)
            } else if had_args {
                Some(&self.arguments)
            } else {
                None
            }
        }
    }

    pub fn finish(self) -> (Map<String, Value>, Option<String>) {
        if self.overflowed {
            return (
                Map::new(),
                Some(format!(
                    "Tool arguments exceeded maximum size of {MAX_TOOL_ARGS_BYTES} bytes"
                )),
            );
        }
        parse_tool_call_arguments(Some(&self.text))
    }

    fn update_partial_if_changed(&mut self) -> Option<&Map<String, Value>> {
        let parser = self.parser.as_mut()?;
        let snapshot = parser.snapshot_if_changed(&mut self.snapshot_rev)?;
        self.arguments = match snapshot {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        Some(&self.arguments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_json_fixes_raw_newlines_and_invalid_escapes() {
        // Raw newline and tab in string
        let raw = "{\"text\":\"line1\nline2\twith\x01ctrl\"}";
        let repaired = repair_json(raw);
        assert_eq!(repaired, "{\"text\":\"line1\\nline2\\twith\\u0001ctrl\"}");

        // Invalid escape \d and \url doubled without breaking valid \u0041
        let invalid = r#"{"num":"\d","link":"\url","valid":"\u0041"}"#;
        let repaired2 = repair_json(invalid);
        assert_eq!(
            repaired2,
            r#"{"num":"\\d","link":"\\url","valid":"\u0041"}"#
        );
    }

    #[test]
    fn parse_tool_call_arguments_rejects_non_object_with_ts_message() {
        let (args, err) = parse_tool_call_arguments(Some("[1,2]"));
        assert_eq!(args, Map::new());
        assert_eq!(
            err,
            Some("Tool arguments must be a JSON object\n\nReceived arguments:\n[1,2]".to_string())
        );
    }

    #[test]
    fn streaming_parser_emits_partial_objects_across_chunks() {
        let mut stream = ToolCallArgumentsStream::new();
        let step1 = stream.append(r#"{"path":"src/"#);
        assert_eq!(
            step1.get("path").and_then(|v| v.as_str()),
            Some("src/")
        );

        let step2 = stream.append(r#"main.rs","line":"#);
        assert_eq!(
            step2.get("path").and_then(|v| v.as_str()),
            Some("src/main.rs")
        );
        assert!(!step2.contains_key("line"));

        let step3 = stream.append("10}");
        assert_eq!(
            step3.get("path").and_then(|v| v.as_str()),
            Some("src/main.rs")
        );
        assert_eq!(
            step3.get("line").and_then(|v| v.as_i64()),
            Some(10)
        );
    }

    #[test]
    fn parse_tool_call_arguments_handles_empty_and_valid() {
        let (empty_args, empty_err) = parse_tool_call_arguments(None);
        assert_eq!(empty_args, Map::new());
        assert!(empty_err.is_none());

        let (empty_args2, empty_err2) = parse_tool_call_arguments(Some("   "));
        assert_eq!(empty_args2, Map::new());
        assert!(empty_err2.is_none());

        let (args, err) = parse_tool_call_arguments(Some(r#"{"key":"val\ue"}"#));
        assert!(err.is_none());
        assert_eq!(args.get("key").and_then(|v| v.as_str()), Some("val\\ue"));
    }

    #[test]
    fn parse_tool_call_arguments_reports_malformed_syntax() {
        let raw = r#"{"kind":"seek","time":.5}"#;
        let (args, err) = parse_tool_call_arguments(Some(raw));
        assert_eq!(args, Map::new());
        assert!(err.is_some());
        assert!(err.unwrap().ends_with(&format!("\n\nReceived arguments:\n{}", raw)));
    }

    #[test]
    fn streaming_parser_vectors() {
        let mut parser = StreamingJsonParser::new();
        parser.append("\"");
        assert_eq!(parser.snapshot(), Some(Value::String("".to_string())));

        let mut parser = StreamingJsonParser::new();
        parser.append("[\"");
        assert_eq!(parser.snapshot(), Some(serde_json::json!([""])));

        let mut parser = StreamingJsonParser::new();
        parser.append("t");
        assert_eq!(parser.snapshot(), Some(Value::Bool(true)));

        let mut parser = StreamingJsonParser::new();
        parser.append("fals");
        assert_eq!(parser.snapshot(), Some(Value::Bool(false)));

        let mut parser = StreamingJsonParser::new();
        parser.append("nul");
        assert_eq!(parser.snapshot(), Some(Value::Null));

        let mut parser = StreamingJsonParser::new();
        parser.append("12.2");
        assert_eq!(parser.snapshot(), Some(serde_json::json!(12.2)));

        let mut parser = StreamingJsonParser::new();
        parser.append("12.");
        assert_eq!(parser.snapshot(), None);

        let mut parser = StreamingJsonParser::new();
        parser.append("2.5e");
        assert_eq!(parser.snapshot(), Some(serde_json::json!(2.5)));
    }

    #[test]
    fn tool_call_arguments_stream_replace_and_finish() {
        let mut stream = ToolCallArgumentsStream::new();
        stream.append(r#"{"a":"x"#);
        let replaced = stream.replace(r#"{"a":"xyz"}"#);
        assert_eq!(replaced.get("a").and_then(|v| v.as_str()), Some("xyz"));

        let replaced2 = stream.replace(r#"{"b":2}"#);
        assert_eq!(replaced2.get("b").and_then(|v| v.as_i64()), Some(2));
        assert_eq!(stream.text(), r#"{"b":2}"#);

        let (final_args, err) = stream.finish();
        assert!(err.is_none());
        assert_eq!(final_args.get("b").and_then(|v| v.as_i64()), Some(2));
    }

    #[test]
    fn streaming_parser_caps_deep_nesting_without_stack_overflow() {
        let mut parser = StreamingJsonParser::new();
        let deep = format!("{}1{}", "[".repeat(500), "]".repeat(500));
        parser.append(&deep);
        assert!(parser.done);
        let snap = parser.snapshot();
        assert!(snap.is_some());
        drop(snap);
        drop(parser);

        let mut obj_parser = StreamingJsonParser::new();
        let deep_obj = format!("{}{}", r#"{"a":"#.repeat(500), "}".repeat(500));
        obj_parser.append(&deep_obj);
        assert!(obj_parser.done);
        let _ = obj_parser.snapshot();
    }

    #[test]
    fn streaming_parser_clears_pending_surrogate_on_intervening_content() {
        for (input, expected) in [
            (r#""\ud800hello\udc00""#, "hello"),
            (r#""\ud800\n\udc00""#, "\n"),
            (r#""\ud800\u0041\udc00""#, "A"),
            (r#""\ud800\x\udc00""#, "\\x"),
            (r#""\ud800\u12z\udc00""#, "\\u12z"),
            (r#""\ud83d\ude00""#, "\u{1f600}"),
        ] {
            let mut parser = StreamingJsonParser::new();
            parser.append(input);
            assert_eq!(
                parser.snapshot(),
                Some(Value::String(expected.to_string())),
                "failed for input {input}"
            );
        }
    }

    #[test]
    fn streaming_json_caps_delimiterless_scalar_and_enforces_bracket_matching() {
        let mut scalar_parser = StreamingJsonParser::new();
        let huge = "9".repeat(500);
        scalar_parser.append(&huge);
        assert!(scalar_parser.scalar.len() <= 256);

        let mut mismatch = StreamingJsonParser::new();
        mismatch.append(r#"{"a": [1}"#);
        let snap = mismatch.snapshot().unwrap();
        assert!(snap["a"].is_array(), "mismatched closing brace must not close array cleanly: {snap}");
    }

    #[test]
    fn replace_if_changed_reports_clearing_non_empty_arguments() {
        let mut acc = ToolCallArgumentsStream::new();
        assert_eq!(acc.replace_if_changed(r#"{"a":1}"#).unwrap().get("a"), Some(&serde_json::json!(1)));
        let cleared = acc.replace_if_changed("").expect("clearing non-empty arguments must signal change");
        assert!(cleared.is_empty());
    }

    #[test]
    fn uncounted_container_close_does_not_leak_path_cost() {
        let mut p = StreamingJsonParser::new();
        p.append(r#"{"a": 1, {"b": 2, "c": 3}}"#);
        assert_eq!(p.path_cost, 0);
        let mut p2 = StreamingJsonParser::new();
        p2.append(r#"{"a": 1, {"b": 2, "c": 3}"#);
        // Root object (1) + "a":1 (1) = 2; nested uncounted object elements must not leak.
        assert_eq!(p2.path_cost, 2);
    }

    #[test]
    fn tool_call_arguments_stream_deferred_skips_midstream_parse_and_parses_at_finish() {
        let content = "x".repeat(50 * 1024);
        let full_json = format!(r#"{{"path":"a.rs","content":"{content}"}}"#);
        let mut stream = ToolCallArgumentsStream::new_deferred();

        let split = full_json.len() - 16;
        for start in (0..split).step_by(16) {
            let end = (start + 16).min(split);
            assert!(
                stream.append_if_changed(&full_json[start..end]).is_none(),
                "deferred mode must not parse mid-stream on append_if_changed"
            );
            if start == 16 {
                let buffered = stream.text().to_string();
                assert!(
                    stream.replace_if_changed(&buffered).is_none(),
                    "deferred mode must not parse on idempotent replace_if_changed"
                );
            }
        }

        // Prefix-extending replace_if_changed must also stay deferred and return None.
        assert!(stream.replace_if_changed(&full_json).is_none());
        assert_eq!(stream.text(), full_json);

        let (args, err) = stream.finish();
        assert!(err.is_none(), "expected no parse error, got {err:?}");
        assert_eq!(args.get("path").and_then(|v| v.as_str()), Some("a.rs"));
        assert_eq!(
            args.get("content").and_then(|v| v.as_str()),
            Some(content.as_str())
        );
    }

    #[test]
    fn tool_call_arguments_stream_deferred_handles_non_prefix_replace_and_enforces_max_bytes() {
        let mut stream = ToolCallArgumentsStream::new_deferred();
        assert!(stream.append_if_changed(r#"{"a":1}"#).is_none());
        assert!(stream.replace_if_changed(r#"{"b":2}"#).is_none());
        assert_eq!(stream.text(), r#"{"b":2}"#);
        let (args, err) = stream.finish();
        assert!(err.is_none());
        assert_eq!(args.get("b").and_then(|v| v.as_i64()), Some(2));
        assert!(!args.contains_key("a"));

        // Exceeding MAX_TOOL_ARGS_BYTES across chunks must flip overflowed, cap text, and error on finish.
        let mut overflow_stream = ToolCallArgumentsStream::new_deferred();
        let one_mib = "z".repeat(1024 * 1024);
        for _ in 0..16 {
            assert!(overflow_stream.append_if_changed(&one_mib).is_none());
        }
        assert_eq!(overflow_stream.text().len(), MAX_TOOL_ARGS_BYTES);
        assert!(overflow_stream.append_if_changed("overflow").is_none());
        assert!(overflow_stream.text().len() <= MAX_TOOL_ARGS_BYTES);
        assert!(overflow_stream.append_if_changed("more").is_none());
        assert!(overflow_stream.text().len() <= MAX_TOOL_ARGS_BYTES);

        let (err_args, overflow_err) = overflow_stream.finish();
        assert!(err_args.is_empty());
        assert!(
            overflow_err
                .as_deref()
                .is_some_and(|e| e.contains("exceeded maximum size")),
            "expected overflow error, got {overflow_err:?}"
        );

        // Non-prefix replace after overflow must reset overflowed and keep deferred mode active.
        let mut reset_stream = ToolCallArgumentsStream::new_deferred();
        let over_limit = "q".repeat(MAX_TOOL_ARGS_BYTES + 1);
        assert!(reset_stream.append_if_changed(&over_limit).is_none());
        assert!(reset_stream.text().is_empty());
        assert!(reset_stream.replace_if_changed(r#"{"c":3"#).is_none());
        assert!(reset_stream.append_if_changed("}").is_none());
        let (reset_args, reset_err) = reset_stream.finish();
        assert!(reset_err.is_none());
        assert_eq!(reset_args.get("c").and_then(|v| v.as_i64()), Some(3));
    }

    #[test]
    fn streaming_parser_value_string_does_not_duplicate_open_text_and_tracks_closed_weight() {
        let big = "a".repeat(64 * 1024);
        let full_json = format!(r#"{{"content":"{big}","path":"a.rs"}}"#);

        let mut stream = ToolCallArgumentsStream::new();
        let mut saw_partial = false;
        for start in (0..full_json.len()).step_by(256) {
            let end = (start + 256).min(full_json.len());
            if let Some(map) = stream.append_if_changed(&full_json[start..end]) {
                saw_partial = true;
                if let Some(v) = map.get("content").and_then(|v| v.as_str()) {
                    assert!(big.starts_with(v));
                }
                if let Some(v) = map.get("path").and_then(|v| v.as_str()) {
                    assert!("a.rs".starts_with(v));
                }
            }
        }
        assert!(saw_partial);
        let (args, err) = stream.finish();
        assert!(err.is_none());
        assert_eq!(args.get("content").and_then(|v| v.as_str()), Some(big.as_str()));
        assert_eq!(args.get("path").and_then(|v| v.as_str()), Some("a.rs"));

        let mut parser = StreamingJsonParser::new();
        parser.append(r#"{"content":""#);
        parser.append(&big[..32 * 1024]);
        parser.append(&big[32 * 1024..]);
        {
            let open = parser.open_string.as_ref().expect("open string active");
            assert_eq!(open.target, StringTarget::Value);
            assert!(
                open.text.is_empty(),
                "StringTarget::Value must not duplicate content into open.text"
            );
            assert_eq!(open.value_len, 64 * 1024);
        }
        parser.append(r#"","#);
        assert!(parser.open_string.is_none());
        assert_eq!(parser.stack[0].byte_weight, (64 * 1024) / 64);
        assert_eq!(parser.path_cost, 2 + (64 * 1024) / 64);

        parser.append(r#""path":"a.rs"}"#);
        assert_eq!(parser.path_cost, 0);
        assert!(parser.done);
        let snap = parser.snapshot().expect("final snapshot");
        assert_eq!(snap["content"].as_str(), Some(big.as_str()));
        assert_eq!(snap["path"].as_str(), Some("a.rs"));
    }
}

use crate::http_safety::percent_decode_ascii;
use crate::retry::{redact_error_body_with_limit, MAX_ERROR_BODY_BYTES};
use crate::types::{ToolCall, ToolDefinition};
use serde_json::{Map, Number, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

const MAX_CACHED_PATTERN_BYTES: usize = 2048;
const MAX_PATTERN_CACHE_ENTRIES: usize = 256;
const REGEX_SIZE_LIMIT: usize = 1 << 20;
const MAX_SCHEMA_DEPTH: usize = 16;
const MAX_SCHEMA_STEPS: usize = 16_384;
const ERROR_SNIPPET_CHARS: usize = 160;

enum ValidationError {
    Fatal(String),
    Mismatch(String),
}

impl ValidationError {
    fn into_message(self) -> String {
        match self {
            Self::Fatal(m) | Self::Mismatch(m) => m,
        }
    }
}

fn consume_step(
    steps_remaining: &mut usize,
    path: &str,
    tool_name: &str,
) -> Result<(), ValidationError> {
    if *steps_remaining == 0 {
        return Err(ValidationError::Fatal(format!(
            "Schema validation step budget exceeded maximum {MAX_SCHEMA_STEPS} at \"{path}\" in tool \"{tool_name}\""
        )));
    }
    *steps_remaining -= 1;
    Ok(())
}

fn format_redacted_snippet(raw: &str, snippet_cap: usize) -> String {
    let bounded = if raw.len() > MAX_ERROR_BODY_BYTES {
        let mut end = MAX_ERROR_BODY_BYTES;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        &raw[..end]
    } else {
        raw
    };
    redact_error_body_with_limit(bounded, &[], snippet_cap)
}

fn format_value_snippet(val: &Value) -> String {
    format_redacted_snippet(&val.to_string(), ERROR_SNIPPET_CHARS)
}

static PATTERN_REGEX_CACHE: LazyLock<Mutex<HashMap<String, Result<regex::Regex, String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn compile_pattern_regex(pat: &str) -> Result<regex::Regex, String> {
    regex::RegexBuilder::new(pat)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("Invalid or unsupported pattern regex: {e}"))
}

fn get_or_compile_pattern_regex(pat: &str) -> Result<regex::Regex, String> {
    if pat.len() > MAX_CACHED_PATTERN_BYTES {
        return compile_pattern_regex(pat);
    }
    {
        let cache = crate::lock_recover(&PATTERN_REGEX_CACHE);
        if let Some(cached) = cache.get(pat) {
            return cached.clone();
        }
    }
    // Compile outside the global cache mutex so slow/adversarial patterns never block other validations.
    let compiled = compile_pattern_regex(pat);
    let mut cache = crate::lock_recover(&PATTERN_REGEX_CACHE);
    if cache.len() >= MAX_PATTERN_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(pat.to_string(), compiled.clone());
    compiled
}

fn unescape_json_pointer_segment(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next() {
                Some('1') => out.push('/'),
                Some('0') => out.push('~'),
                Some(other) => {
                    return Err(format!(
                        "Invalid JSON Pointer escape '~{other}' in $ref segment"
                    ));
                }
                None => {
                    return Err("Trailing '~' in $ref JSON Pointer segment".to_string());
                }
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn resolve_json_pointer<'a>(root_schema: &'a Value, ref_str: &str) -> Result<&'a Value, String> {
    if ref_str == "#" {
        return Ok(root_schema);
    }
    let Some(pointer) = ref_str.strip_prefix("#/") else {
        return Err(format!("Unsupported or non-local $ref \"{ref_str}\""));
    };
    let mut cur = root_schema;
    // RFC 6901 §6: split on '/' before percent-decoding, so an encoded
    // "%2F" stays inside its segment instead of becoming a separator.
    for raw_seg in pointer.split('/') {
        let decoded_seg = percent_decode_ascii(raw_seg);
        let seg = unescape_json_pointer_segment(&decoded_seg)?;
        cur = match cur {
            Value::Object(map) => map
                .get(&seg)
                .ok_or_else(|| format!("Unresolved $ref target \"{ref_str}\""))?,
            Value::Array(arr) => {
                let valid_index = seg == "0"
                    || (!seg.is_empty()
                        && !seg.starts_with('0')
                        && seg.bytes().all(|b| b.is_ascii_digit()));
                if !valid_index {
                    return Err(format!(
                        "Invalid array index \"{seg}\" in $ref \"{ref_str}\""
                    ));
                }
                let idx = seg
                    .parse::<usize>()
                    .map_err(|_| format!("Invalid array index \"{seg}\" in $ref \"{ref_str}\""))?;
                arr.get(idx)
                    .ok_or_else(|| format!("Unresolved $ref target \"{ref_str}\""))?
            }
            _ => return Err(format!("Unresolved $ref target \"{ref_str}\"")),
        };
    }
    Ok(cur)
}

/// Resolves a schema object and any Draft 2020-12 `$ref` chain into the ordered list of
/// schemas to evaluate (original referencing node first, then each resolved target).
fn resolve_local_ref_chain<'a>(
    root_schema: &'a Value,
    schema: &'a Value,
) -> Result<Vec<&'a Value>, String> {
    let mut chain = vec![schema];
    let mut visited: Vec<*const Value> = vec![std::ptr::from_ref(schema)];
    let mut cur = schema;
    for _ in 0..=MAX_SCHEMA_DEPTH {
        let Some(ref_val) = cur.get("$ref") else {
            return Ok(chain);
        };
        let Some(ref_str) = ref_val.as_str() else {
            return Err("Schema $ref must be a string".to_string());
        };
        let target = resolve_json_pointer(root_schema, ref_str)?;
        let ptr = std::ptr::from_ref(target);
        if visited.contains(&ptr) {
            return Err(format!("Cyclic $ref detected for \"{ref_str}\""));
        }
        visited.push(ptr);
        chain.push(target);
        cur = target;
    }
    Err(format!(
        "Schema $ref resolution exceeded maximum depth {MAX_SCHEMA_DEPTH}"
    ))
}

fn schema_allows_null(
    root_schema: &Value,
    schema: &Value,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<bool, ValidationError> {
    match validate_schema_depth(
        "$",
        root_schema,
        schema,
        &Value::Null,
        "",
        // Cap at MAX so a nullable-required check at exactly MAX depth
        // validates the leaf instead of spuriously failing Fatal.
        depth.saturating_add(1).min(MAX_SCHEMA_DEPTH),
        steps_remaining,
    ) {
        Ok(()) => Ok(true),
        Err(ValidationError::Mismatch(_)) => Ok(false),
        Err(fatal @ ValidationError::Fatal(_)) => Err(fatal),
    }
}

/// Validates and coerces tool call arguments against a tool's JSON Schema definition.
pub fn validate_tool_arguments(
    tool: &ToolDefinition,
    tool_call: &ToolCall,
) -> Result<Map<String, Value>, String> {
    if let Some(ref err) = tool_call.arguments_error {
        return Err(err.clone());
    }

    let mut steps_remaining = MAX_SCHEMA_STEPS;
    let mut root_val = Value::Object(tool_call.arguments.clone());
    coerce_value_depth(
        &tool.parameters,
        &tool.parameters,
        &mut root_val,
        0,
        &mut steps_remaining,
    )
    .map_err(ValidationError::into_message)?;

    validate_schema_depth(
        "$",
        &tool.parameters,
        &tool.parameters,
        &root_val,
        &tool.name,
        0,
        &mut steps_remaining,
    )
    .map_err(ValidationError::into_message)?;

    match root_val {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

fn pattern_property_regexes(schema: &Value) -> Result<Vec<(regex::Regex, &Value)>, ValidationError> {
    let Some(map) = schema.get("patternProperties").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(map.len());
    for (pat, sub) in map {
        let re = get_or_compile_pattern_regex(pat).map_err(ValidationError::Fatal)?;
        out.push((re, sub));
    }
    Ok(out)
}

/// Rejects undeclared properties when a schema sets `additionalProperties: false`,
/// and validates them against a schema object when one is supplied.
#[expect(
    clippy::too_many_arguments,
    reason = "internal schema validator forwarding recursion and budget state"
)]
fn check_additional_properties(
    parent_path: Option<&str>,
    root_schema: &Value,
    schema: &Value,
    properties: Option<&Map<String, Value>>,
    pattern_props: &[(regex::Regex, &Value)],
    map: &Map<String, Value>,
    tool_name: &str,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    let format_path = |name: &str| match parent_path {
        Some(prefix) => format!("{prefix}.{name}"),
        None => name.to_string(),
    };
    let is_declared = |name: &str| {
        properties.is_some_and(|p| p.contains_key(name))
            || pattern_props.iter().any(|(re, _)| re.is_match(name))
    };
    let additional = match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            if let Some(name) = map.keys().find(|name| !is_declared(name)) {
                let prop_path = format_path(name);
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{prop_path}\" in tool \"{tool_name}\" is not allowed (additionalProperties: false)"
                )));
            }
            return Ok(());
        }
        Some(schema @ Value::Object(_)) => schema,
        _ => return Ok(()),
    };
    for (name, val) in map {
        if !is_declared(name) {
            let prop_path = format_path(name);
            validate_schema_depth(
                &prop_path,
                root_schema,
                additional,
                val,
                tool_name,
                depth + 1,
                steps_remaining,
            )?;
        }
    }
    Ok(())
}

fn number_to_i128(n: &Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        Some(i128::from(i))
    } else {
        n.as_u64().map(i128::from)
    }
}

fn cmp_json_numbers(a: &Number, b: &Number) -> Option<Ordering> {
    if let (Some(ai), Some(bi)) = (number_to_i128(a), number_to_i128(b)) {
        return Some(ai.cmp(&bi));
    }
    let cmp_int_f64 = |i: i128, f: f64| -> Option<Ordering> {
        if !f.is_finite() {
            return None;
        }
        if f < -9_223_372_036_854_775_808.0 {
            return Some(Ordering::Greater);
        }
        if f >= 18_446_744_073_709_551_616.0 {
            return Some(Ordering::Less);
        }
        if f.fract() == 0.0 {
            let fi = f as i128;
            return Some(i.cmp(&fi));
        }
        let fl = f.floor() as i128;
        if i <= fl {
            Some(Ordering::Less)
        } else {
            Some(Ordering::Greater)
        }
    };
    if let (Some(ai), Some(bf)) = (number_to_i128(a), b.as_f64()) {
        return cmp_int_f64(ai, bf);
    }
    if let (Some(af), Some(bi)) = (a.as_f64(), number_to_i128(b)) {
        return cmp_int_f64(bi, af).map(Ordering::reverse);
    }
    match (a.as_f64(), b.as_f64()) {
        (Some(af), Some(bf)) if af.is_finite() && bf.is_finite() => af.partial_cmp(&bf),
        _ => None,
    }
}

fn json_enum_matches(allowed: &Value, val: &Value) -> bool {
    match (allowed, val) {
        (Value::Number(a), Value::Number(b)) => cmp_json_numbers(a, b) == Some(Ordering::Equal),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| json_enum_matches(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| json_enum_matches(v, bv)))
        }
        _ => allowed == val,
    }
}

fn canonical_json_key(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if let Some(i) = number_to_i128(n) {
                format!("i:{i}")
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                if f == 0.0 {
                    "i:0".to_string()
                } else if f.fract() == 0.0
                    && (-9_223_372_036_854_775_808.0..18_446_744_073_709_551_616.0).contains(&f)
                {
                    format!("i:{}", f as i128)
                } else {
                    format!("f:{:x}", f.to_bits())
                }
            } else {
                format!("n:{n}")
            }
        }
        Value::String(s) => format!("s:{}", serde_json::to_string(s).unwrap_or_default()),
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_key(item));
            }
            out.push(']');
            out
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            let mut out = String::from("{");
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json_key(&map[*k]));
            }
            out.push('}');
            out
        }
    }
}

fn non_negative_u64_bound(val: &Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 18_446_744_073_709_551_616.0 {
        Some(f as u64)
    } else {
        None
    }
}

fn json_number_to_exact_i128(n: &Number) -> Option<i128> {
    if let Some(i) = number_to_i128(n) {
        return Some(i);
    }
    let f = n.as_f64()?;
    if f.is_finite()
        && f.fract() == 0.0
        && f >= i128::MIN as f64
        && f < 170_141_183_460_469_231_731_687_303_715_884_105_728.0_f64
    {
        Some(f as i128)
    } else {
        None
    }
}

fn is_multiple_of(val: &Number, divisor: &Value) -> bool {
    let Some(div_num) = divisor.as_number() else {
        return false;
    };
    if let (Some(vi), Some(di)) = (
        json_number_to_exact_i128(val),
        json_number_to_exact_i128(div_num),
    ) {
        return di > 0 && vi % di == 0;
    }
    let (Some(vf), Some(df)) = (val.as_f64(), div_num.as_f64()) else {
        return false;
    };
    if !vf.is_finite() || !df.is_finite() || df <= 0.0 {
        return false;
    }
    let q = vf / df;
    if !q.is_finite() {
        return false;
    }
    let diff = (q - q.round()).abs();
    let tol = (1e-12 * q.abs()).clamp(1e-12, 1e-6);
    diff <= tol
}

fn validate_schema_depth(
    path: &str,
    root_schema: &Value,
    schema: &Value,
    val: &Value,
    tool_name: &str,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    consume_step(steps_remaining, path, tool_name)?;
    if depth > MAX_SCHEMA_DEPTH {
        return Err(ValidationError::Fatal(format!(
            "Schema validation depth exceeded maximum {MAX_SCHEMA_DEPTH} at \"{path}\" in tool \"{tool_name}\""
        )));
    }
    let chain = resolve_local_ref_chain(root_schema, schema).map_err(ValidationError::Fatal)?;
    for node in chain {
        validate_schema_node(path, root_schema, node, val, tool_name, depth, steps_remaining)?;
    }
    Ok(())
}

fn evaluate_combinators(
    path: &str,
    root_schema: &Value,
    schema: &Value,
    val: &Value,
    tool_name: &str,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    if let Some(variants) = schema.get("allOf").and_then(Value::as_array) {
        for sub in variants {
            validate_schema_depth(
                path,
                root_schema,
                sub,
                val,
                tool_name,
                depth + 1,
                steps_remaining,
            )?;
        }
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        let mut matched = false;
        for sub in variants {
            match validate_schema_depth(
                path,
                root_schema,
                sub,
                val,
                tool_name,
                depth + 1,
                steps_remaining,
            ) {
                Ok(()) => {
                    matched = true;
                    break;
                }
                Err(fatal @ ValidationError::Fatal(_)) => return Err(fatal),
                Err(ValidationError::Mismatch(_)) => {}
            }
        }
        if !matched {
            return Err(ValidationError::Mismatch(format!(
                "Property \"{path}\" in tool \"{tool_name}\" did not match anyOf variants"
            )));
        }
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let mut match_count = 0usize;
        for sub in variants {
            match validate_schema_depth(
                path,
                root_schema,
                sub,
                val,
                tool_name,
                depth + 1,
                steps_remaining,
            ) {
                Ok(()) => {
                    match_count += 1;
                    if match_count >= 2 {
                        break;
                    }
                }
                Err(fatal @ ValidationError::Fatal(_)) => return Err(fatal),
                Err(ValidationError::Mismatch(_)) => {}
            }
        }
        if match_count != 1 {
            return Err(ValidationError::Mismatch(format!(
                "Property \"{path}\" in tool \"{tool_name}\" matched {match_count} oneOf variants (expected 1)"
            )));
        }
    }
    if let Some(not_schema) = schema.get("not") {
        match validate_schema_depth(
            path,
            root_schema,
            not_schema,
            val,
            tool_name,
            depth + 1,
            steps_remaining,
        ) {
            Ok(()) => {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" matched forbidden 'not' schema"
                )));
            }
            Err(fatal @ ValidationError::Fatal(_)) => return Err(fatal),
            Err(ValidationError::Mismatch(_)) => {}
        }
    }
    Ok(())
}

fn validate_schema_node(
    path: &str,
    root_schema: &Value,
    schema: &Value,
    val: &Value,
    tool_name: &str,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    if let Some(allowed) = schema.as_bool() {
        return if allowed {
            Ok(())
        } else {
            Err(ValidationError::Mismatch(format!(
                "Property \"{path}\" in tool \"{tool_name}\" is disallowed by boolean schema false"
            )))
        };
    }

    evaluate_combinators(path, root_schema, schema, val, tool_name, depth, steps_remaining)?;
    validate_type(path, schema, val, tool_name)?;

    if let Some(const_val) = schema.get("const") {
        if !json_enum_matches(const_val, val) {
            let got = format_value_snippet(val);
            let want = format_value_snippet(const_val);
            return Err(ValidationError::Mismatch(format!(
                "Property \"{path}\" in tool \"{tool_name}\" has value {got} != const {want}"
            )));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|v| json_enum_matches(v, val)) {
            let got = format_value_snippet(val);
            let allowed_json = serde_json::to_string(allowed).unwrap_or_else(|_| "[]".to_string());
            let allowed_snip = format_redacted_snippet(&allowed_json, ERROR_SNIPPET_CHARS);
            return Err(ValidationError::Mismatch(format!(
                "Property \"{path}\" in tool \"{tool_name}\" has value {got} not in enum {allowed_snip}"
            )));
        }
    }

    if let Some(s) = val.as_str() {
        let char_len = s.chars().count() as u64;
        if let Some(min_len) = schema.get("minLength").and_then(non_negative_u64_bound) {
            if char_len < min_len {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has length {char_len}, below minLength {min_len}"
                )));
            }
        }
        if let Some(max_len) = schema.get("maxLength").and_then(non_negative_u64_bound) {
            if char_len > max_len {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has length {char_len}, exceeding maxLength {max_len}"
                )));
            }
        }
        if let Some(pat) = schema.get("pattern").and_then(Value::as_str) {
            let re = get_or_compile_pattern_regex(pat).map_err(ValidationError::Fatal)?;
            if !re.is_match(s) {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" did not match pattern \"{pat}\""
                )));
            }
        }
    }

    if let Some(number) = val.as_number() {
        if let Some(mult) = schema.get("multipleOf") {
            if !is_multiple_of(number, mult) {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is not a multipleOf {mult}: {number}"
                )));
            }
        }
        if let Some(min) = schema.get("minimum").and_then(Value::as_number) {
            let ex_bool = schema
                .get("exclusiveMinimum")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ord = cmp_json_numbers(number, min);
            if matches!(ord, None | Some(Ordering::Less))
                || (ex_bool && ord == Some(Ordering::Equal))
            {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is below minimum {min}: {number}"
                )));
            }
        }
        if let Some(ex_min) = schema.get("exclusiveMinimum").and_then(Value::as_number) {
            if !matches!(cmp_json_numbers(number, ex_min), Some(Ordering::Greater)) {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is not greater than exclusiveMinimum {ex_min}: {number}"
                )));
            }
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_number) {
            let ex_bool = schema
                .get("exclusiveMaximum")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ord = cmp_json_numbers(number, max);
            if matches!(ord, None | Some(Ordering::Greater))
                || (ex_bool && ord == Some(Ordering::Equal))
            {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is above maximum {max}: {number}"
                )));
            }
        }
        if let Some(ex_max) = schema.get("exclusiveMaximum").and_then(Value::as_number) {
            if !matches!(cmp_json_numbers(number, ex_max), Some(Ordering::Less)) {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is not less than exclusiveMaximum {ex_max}: {number}"
                )));
            }
        }
    }

    if let Some(obj) = val.as_object() {
        if let Some(min_props) = schema.get("minProperties").and_then(non_negative_u64_bound) {
            if (obj.len() as u64) < min_props {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} properties, below minProperties {min_props}",
                    obj.len()
                )));
            }
        }
        if let Some(max_props) = schema.get("maxProperties").and_then(non_negative_u64_bound) {
            if obj.len() as u64 > max_props {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} properties, exceeding maxProperties {max_props}",
                    obj.len()
                )));
            }
        }
        let nested_props = schema.get("properties").and_then(Value::as_object);
        let pattern_props = pattern_property_regexes(schema)?;
        let required = schema.get("required").and_then(Value::as_array);
        let is_root = path == "$";
        if let Some(required) = required {
            for req in required {
                if let Some(req_name) = req.as_str() {
                    let present = match obj.get(req_name) {
                        None => false,
                        Some(Value::Null) => {
                            // Fall back to the root object's properties at
                            // the root path: `required` inside an
                            // anyOf/oneOf branch has no local `properties`,
                            // but the property schema lives on the root.
                            let prop_schema = nested_props
                                .and_then(|props| props.get(req_name))
                                .or_else(|| {
                                    if is_root {
                                        root_schema
                                            .get("properties")
                                            .and_then(Value::as_object)
                                            .and_then(|props| props.get(req_name))
                                    } else {
                                        None
                                    }
                                });
                            match prop_schema {
                                Some(s) => {
                                    schema_allows_null(root_schema, s, depth, steps_remaining)?
                                }
                                None => false,
                            }
                        }
                        Some(_) => true,
                    };
                    if !present {
                        return Err(ValidationError::Mismatch(if is_root {
                            format!(
                                "Missing required property \"{req_name}\" for tool \"{tool_name}\""
                            )
                        } else {
                            format!(
                                "Missing required property \"{req_name}\" in \"{path}\" for tool \"{tool_name}\""
                            )
                        }));
                    }
                }
            }
        }
        if let Some(nested_props) = nested_props {
            for (name, child) in obj {
                if let Some(child_schema) = nested_props.get(name) {
                    let is_required = required
                        .is_some_and(|req| req.iter().any(|r| r.as_str() == Some(name)));
                    if child.is_null() && !is_required {
                        continue;
                    }
                    let child_path = if is_root {
                        name.clone()
                    } else {
                        format!("{path}.{name}")
                    };
                    validate_schema_depth(
                        &child_path,
                        root_schema,
                        child_schema,
                        child,
                        tool_name,
                        depth + 1,
                        steps_remaining,
                    )?;
                }
            }
        }
        if !pattern_props.is_empty() {
            for (name, child) in obj {
                for (re, pat_schema) in &pattern_props {
                    if re.is_match(name) {
                        let child_path = if is_root {
                            name.clone()
                        } else {
                            format!("{path}.{name}")
                        };
                        validate_schema_depth(
                            &child_path,
                            root_schema,
                            pat_schema,
                            child,
                            tool_name,
                            depth + 1,
                            steps_remaining,
                        )?;
                    }
                }
            }
        }
        check_additional_properties(
            (!is_root).then_some(path),
            root_schema,
            schema,
            nested_props,
            &pattern_props,
            obj,
            tool_name,
            depth,
            steps_remaining,
        )?;
    }

    if let Some(arr) = val.as_array() {
        if let Some(min_items) = schema.get("minItems").and_then(non_negative_u64_bound) {
            if (arr.len() as u64) < min_items {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} items, below minItems {min_items}",
                    arr.len()
                )));
            }
        }
        if let Some(max_items) = schema.get("maxItems").and_then(non_negative_u64_bound) {
            if arr.len() as u64 > max_items {
                return Err(ValidationError::Mismatch(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} items, exceeding maxItems {max_items}",
                    arr.len()
                )));
            }
        }
        if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            let mut seen = HashSet::with_capacity(arr.len());
            for item in arr {
                consume_step(steps_remaining, path, tool_name)?;
                if !seen.insert(canonical_json_key(item)) {
                    return Err(ValidationError::Mismatch(format!(
                        "Property \"{path}\" in tool \"{tool_name}\" must contain unique items"
                    )));
                }
            }
        }
        if let Some(prefix_schemas) = schema.get("prefixItems").and_then(Value::as_array) {
            let rest_schema = schema.get("items");
            for (index, item) in arr.iter().enumerate() {
                let item_path = format!("{path}[{index}]");
                if let Some(item_schema) = prefix_schemas.get(index) {
                    validate_schema_depth(
                        &item_path,
                        root_schema,
                        item_schema,
                        item,
                        tool_name,
                        depth + 1,
                        steps_remaining,
                    )?;
                } else if let Some(items_schema) = rest_schema {
                    validate_schema_depth(
                        &item_path,
                        root_schema,
                        items_schema,
                        item,
                        tool_name,
                        depth + 1,
                        steps_remaining,
                    )?;
                }
            }
        } else {
            match schema.get("items") {
                Some(Value::Array(tuple_schemas)) => {
                    for (index, item) in arr.iter().enumerate() {
                        let item_path = format!("{path}[{index}]");
                        if let Some(item_schema) = tuple_schemas.get(index) {
                            validate_schema_depth(
                                &item_path,
                                root_schema,
                                item_schema,
                                item,
                                tool_name,
                                depth + 1,
                                steps_remaining,
                            )?;
                        } else if let Some(add_items) = schema.get("additionalItems") {
                            validate_schema_depth(
                                &item_path,
                                root_schema,
                                add_items,
                                item,
                                tool_name,
                                depth + 1,
                                steps_remaining,
                            )?;
                        }
                    }
                }
                Some(items) => {
                    for (index, item) in arr.iter().enumerate() {
                        let item_path = format!("{path}[{index}]");
                        validate_schema_depth(
                            &item_path,
                            root_schema,
                            items,
                            item,
                            tool_name,
                            depth + 1,
                            steps_remaining,
                        )?;
                    }
                }
                None => {}
            }
        }
    }

    Ok(())
}

fn coerce_value_depth(
    root_schema: &Value,
    schema: &Value,
    val: &mut Value,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    consume_step(steps_remaining, "$", "")?;
    if depth > MAX_SCHEMA_DEPTH {
        return Err(ValidationError::Fatal(format!(
            "Schema validation depth exceeded maximum {MAX_SCHEMA_DEPTH} during coercion"
        )));
    }
    let chain = resolve_local_ref_chain(root_schema, schema).map_err(ValidationError::Fatal)?;
    for node in chain {
        coerce_value_node(root_schema, node, val, depth, steps_remaining)?;
    }
    Ok(())
}

fn coerce_value_node(
    root_schema: &Value,
    schema: &Value,
    val: &mut Value,
    depth: usize,
    steps_remaining: &mut usize,
) -> Result<(), ValidationError> {
    if !schema.is_object() {
        return Ok(());
    }
    if let Some(all_of) = schema.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            coerce_value_depth(root_schema, sub, val, depth + 1, steps_remaining)?;
        }
    }

    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(key).and_then(Value::as_array) {
            let mut already_matches = false;
            for sub in variants {
                match validate_schema_depth("$", root_schema, sub, val, "", depth + 1, steps_remaining)
                {
                    Ok(()) => {
                        already_matches = true;
                        break;
                    }
                    Err(fatal @ ValidationError::Fatal(_)) => return Err(fatal),
                    Err(ValidationError::Mismatch(_)) => {}
                }
            }
            if already_matches {
                continue;
            }
            for sub in variants {
                let mut candidate = val.clone();
                coerce_value_depth(root_schema, sub, &mut candidate, depth + 1, steps_remaining)?;
                match validate_schema_depth(
                    "$",
                    root_schema,
                    sub,
                    &candidate,
                    "",
                    depth + 1,
                    steps_remaining,
                ) {
                    Ok(()) => {
                        *val = candidate;
                        break;
                    }
                    Err(fatal @ ValidationError::Fatal(_)) => return Err(fatal),
                    Err(ValidationError::Mismatch(_)) => {}
                }
            }
        }
    }

    let type_val = schema.get("type");
    let matches_type = |expected: &str| -> bool {
        match type_val {
            Some(Value::String(s)) => s == expected,
            Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected)),
            _ => false,
        }
    };

    if !matches_type("string") {
        if matches_type("integer") {
            if let Value::String(s) = val {
                let trimmed = s.trim();
                if let Ok(i) = trimmed.parse::<i64>() {
                    *val = Value::Number(i.into());
                    return Ok(());
                }
                // Positive integers above i64::MAX are valid JSON integers.
                if let Ok(u) = trimmed.parse::<u64>() {
                    *val = Value::Number(u.into());
                    return Ok(());
                }
            }
        }

        if matches_type("number") {
            if let Value::String(s) = val {
                if let Ok(f) = s.trim().parse::<f64>() {
                    if let Some(num) = Number::from_f64(f) {
                        *val = Value::Number(num);
                        return Ok(());
                    }
                }
            }
        }

        if matches_type("boolean") {
            if let Value::String(s) = val {
                let lower = s.trim().to_lowercase();
                if lower == "true" {
                    *val = Value::Bool(true);
                    return Ok(());
                } else if lower == "false" {
                    *val = Value::Bool(false);
                    return Ok(());
                }
            }
        }

        if matches_type("array") {
            if let Value::String(s) = val {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
                    *val = Value::Array(arr);
                }
            }
        }

        if matches_type("object") {
            if let Value::String(s) = val {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s) {
                    *val = Value::Object(map);
                }
            }
        }
    }

    match val {
        Value::Object(map) => {
            let props = schema.get("properties").and_then(Value::as_object);
            let pattern_props = pattern_property_regexes(schema)?;
            let additional = schema.get("additionalProperties").filter(|v| v.is_object());
            for (name, child) in map {
                let mut matched_declared_or_pattern = false;
                if let Some(child_schema) = props.and_then(|p| p.get(name)) {
                    matched_declared_or_pattern = true;
                    coerce_value_depth(root_schema, child_schema, child, depth + 1, steps_remaining)?;
                }
                for (re, pat_schema) in &pattern_props {
                    if re.is_match(name) {
                        matched_declared_or_pattern = true;
                        coerce_value_depth(root_schema, pat_schema, child, depth + 1, steps_remaining)?;
                    }
                }
                if !matched_declared_or_pattern {
                    if let Some(add_schema) = additional {
                        coerce_value_depth(root_schema, add_schema, child, depth + 1, steps_remaining)?;
                    }
                }
            }
        }
        Value::Array(arr) => {
            if let Some(prefix_schemas) = schema.get("prefixItems").and_then(Value::as_array) {
                let rest_schema = schema.get("items");
                for (index, item) in arr.iter_mut().enumerate() {
                    if let Some(item_schema) = prefix_schemas.get(index) {
                        coerce_value_depth(root_schema, item_schema, item, depth + 1, steps_remaining)?;
                    } else if let Some(items_schema) = rest_schema {
                        coerce_value_depth(root_schema, items_schema, item, depth + 1, steps_remaining)?;
                    }
                }
            } else {
                match schema.get("items") {
                    Some(Value::Array(tuple_schemas)) => {
                        for (index, item) in arr.iter_mut().enumerate() {
                            if let Some(item_schema) = tuple_schemas.get(index) {
                                coerce_value_depth(root_schema, item_schema, item, depth + 1, steps_remaining)?;
                            } else if let Some(add_schema) = schema.get("additionalItems") {
                                coerce_value_depth(root_schema, add_schema, item, depth + 1, steps_remaining)?;
                            }
                        }
                    }
                    Some(items) => {
                        for item in arr {
                            coerce_value_depth(root_schema, items, item, depth + 1, steps_remaining)?;
                        }
                    }
                    None => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_type(
    prop_name: &str,
    schema: &Value,
    val: &Value,
    tool_name: &str,
) -> Result<(), ValidationError> {
    let type_val = match schema.get("type") {
        Some(t) => t,
        None => return Ok(()),
    };

    let check_single = |expected: &str| -> bool {
        match expected {
            "string" => val.is_string(),
            "number" => val.is_number(),
            "integer" => {
                if val.as_i64().is_some() || val.as_u64().is_some() {
                    true
                } else if let Some(f) = val.as_f64() {
                    f.fract() == 0.0
                } else {
                    false
                }
            }
            "boolean" => val.is_boolean(),
            "array" => val.is_array(),
            "object" => val.is_object(),
            "null" => val.is_null(),
            _ => false,
        }
    };

    let ok = match type_val {
        Value::String(s) => check_single(s.as_str()),
        Value::Array(arr) => arr
            .iter()
            .any(|item| item.as_str().is_some_and(check_single)),
        _ => false,
    };

    if !ok {
        let got = format_value_snippet(val);
        let want = format_redacted_snippet(&format!("{type_val:?}"), ERROR_SNIPPET_CHARS);
        return Err(ValidationError::Mismatch(format!(
            "Property \"{}\" in tool \"{}\" expected type {want}, got {got}",
            prop_name, tool_name
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_tool() -> ToolDefinition {
        ToolDefinition {
            name: "test_tool".to_string(),
            description: "A tool for testing".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "count": { "type": "integer" },
                    "ratio": { "type": "number" },
                    "enabled": { "type": "boolean" },
                    "tags": { "type": "array" },
                    "meta": { "type": "object" },
                    "name": { "type": "string" }
                },
                "required": ["name", "count"]
            }),
            input_examples: Vec::new(),
        }
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn test_valid_args_and_coercion() {
        let tool = create_test_tool();
        let mut raw_args = Map::new();
        raw_args.insert("name".to_string(), Value::String("Alice".to_string()));
        raw_args.insert("count".to_string(), Value::String("42".to_string()));
        raw_args.insert("ratio".to_string(), Value::String("3.14".to_string()));
        raw_args.insert("enabled".to_string(), Value::String("true".to_string()));
        raw_args.insert("tags".to_string(), Value::String("[\"a\", \"b\"]".to_string()));
        raw_args.insert("meta".to_string(), Value::String("{\"k\": \"v\"}".to_string()));

        let call = ToolCall {
            id: "call_1".to_string(),
            name: "test_tool".to_string(),
            arguments: raw_args,
            arguments_error: None,
            thought_signature: None,
        };

        let result = validate_tool_arguments(&tool, &call).unwrap();
        assert_eq!(result.get("count"), Some(&Value::Number(42.into())));
        assert_eq!(result.get("ratio"), Some(&serde_json::json!(3.14)));
        assert_eq!(result.get("enabled"), Some(&Value::Bool(true)));
        assert_eq!(
            result.get("tags"),
            Some(&serde_json::json!(["a", "b"]))
        );
        assert_eq!(
            result.get("meta"),
            Some(&serde_json::json!({ "k": "v" }))
        );
    }

    #[test]
    fn test_missing_required() {
        let tool = create_test_tool();
        let mut raw_args = Map::new();
        raw_args.insert("name".to_string(), Value::String("Alice".to_string()));
        // "count" is missing

        let call = ToolCall {
            id: "call_2".to_string(),
            name: "test_tool".to_string(),
            arguments: raw_args,
            arguments_error: None,
            thought_signature: None,
        };

        let err = validate_tool_arguments(&tool, &call).unwrap_err();
        assert!(err.contains("Missing required property \"count\""));
    }

    #[test]
    fn test_arguments_error_forwarded() {
        let tool = create_test_tool();
        let call = ToolCall {
            id: "call_3".to_string(),
            name: "test_tool".to_string(),
            arguments: Map::new(),
            arguments_error: Some("Syntax error in JSON arguments".to_string()),
            thought_signature: None,
        };

        let err = validate_tool_arguments(&tool, &call).unwrap_err();
        assert_eq!(err, "Syntax error in JSON arguments");
    }

    #[test]
    fn test_type_mismatch() {
        let tool = create_test_tool();
        let mut raw_args = Map::new();
        raw_args.insert("name".to_string(), Value::Number(123.into())); // expected string
        raw_args.insert("count".to_string(), Value::Number(42.into()));

        let call = ToolCall {
            id: "call_4".to_string(),
            name: "test_tool".to_string(),
            arguments: raw_args,
            arguments_error: None,
            thought_signature: None,
        };

        let err = validate_tool_arguments(&tool, &call).unwrap_err();
        assert!(err.contains("expected type"));
    }

    fn call_with(
        name: &str,
        parameters: serde_json::Value,
        args: serde_json::Value,
    ) -> Result<Map<String, Value>, String> {
        let tool = ToolDefinition {
            name: name.to_string(),
            description: "test tool".to_string(),
            parameters,
            input_examples: Vec::new(),
        };
        let call = ToolCall {
            id: "call_constraints".to_string(),
            name: name.to_string(),
            arguments: match args {
                Value::Object(map) => map,
                _ => Map::new(),
            },
            arguments_error: None,
            thought_signature: None,
        };
        validate_tool_arguments(&tool, &call)
    }

    #[test]
    fn validation_rejects_minimum_and_unknown_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "n": { "type": "integer", "minimum": 1 } },
            "additionalProperties": false
        });
        let err = call_with("t", schema, serde_json::json!({ "n": 0, "extra": "x" })).unwrap_err();
        assert!(
            err.contains("minimum") || err.contains("additional"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validation_rejects_enum_mismatch() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "mode": { "type": "string", "enum": ["a", "b"] } }
        });
        let err = call_with("t", schema, serde_json::json!({ "mode": "c" })).unwrap_err();
        assert!(err.contains("enum"), "unexpected error: {err}");
    }

    #[test]
    fn validation_rejects_nested_array_item_type_mismatch() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "items": { "type": "array", "items": { "type": "integer" } }
            }
        });
        let err = call_with("t", schema, serde_json::json!({ "items": [1, "bad"] })).unwrap_err();
        assert!(err.contains("expected type"), "unexpected error: {err}");
    }

    #[test]
    fn validation_treats_null_as_absent_for_optional_fields() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "id": { "type": "integer" }
            },
            "required": ["id"]
        });
        let ok = call_with("t", schema.clone(), serde_json::json!({ "name": null, "id": 1 }))
            .unwrap();
        assert!(ok.contains_key("name"), "optional null must stay present");

        let err = call_with("t", schema, serde_json::json!({ "name": null, "id": null }))
            .unwrap_err();
        assert!(
            err.contains("Missing required property"),
            "required null must still be rejected: {err}"
        );
    }

    #[test]
    fn validation_coerces_nested_object_and_array_values() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": "object",
                    "properties": { "retries": { "type": "integer" } }
                },
                "ids": { "type": "array", "items": { "type": "integer" } }
            }
        });
        let args = call_with(
            "t",
            schema,
            serde_json::json!({ "config": { "retries": "3" }, "ids": ["1", "2"] }),
        )
        .unwrap();
        assert_eq!(args["config"]["retries"], serde_json::json!(3));
        assert_eq!(args["ids"], serde_json::json!([1, 2]));
    }

    #[test]
    fn validation_coerces_stringified_array_and_its_items() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "integer" } }
            }
        });
        let args = call_with(
            "t",
            schema,
            serde_json::json!({ "ids": "[\"1\", \"2\"]" }),
        )
        .unwrap();
        assert_eq!(args["ids"], serde_json::json!([1, 2]));
    }

    #[test]
    fn validation_rejects_array_exceeding_max_items() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "tasks": { "type": "array", "items": { "type": "string" }, "maxItems": 2 }
            }
        });
        let err = call_with(
            "subagent",
            schema,
            serde_json::json!({ "tasks": ["a", "b", "c"] }),
        )
        .unwrap_err();
        assert!(err.contains("maxItems"), "unexpected error: {err}");
    }

    #[test]
    fn validation_rejects_nested_required_without_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "config": { "type": "object", "required": ["token"] }
            }
        });
        let err = call_with("t", schema, serde_json::json!({ "config": {} })).unwrap_err();
        assert!(
            err.contains("Missing required property \"token\""),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validation_allows_nullable_required_fields_for_openai_strict_mode() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "cursor": { "type": ["string", "null"] },
                "reason": { "type": "null" },
                "nested": {
                    "type": "object",
                    "properties": {
                        "tag": { "type": ["string", "null"] },
                        "required_str": { "type": "string" }
                    },
                    "required": ["tag", "required_str"]
                }
            },
            "required": ["cursor", "reason", "nested"]
        });

        let ok = call_with(
            "t",
            schema.clone(),
            serde_json::json!({
                "cursor": null,
                "reason": null,
                "nested": { "tag": null, "required_str": "ok" }
            }),
        )
        .unwrap();
        assert_eq!(ok["cursor"], Value::Null);
        assert_eq!(ok["nested"]["tag"], Value::Null);

        let err = call_with(
            "t",
            schema,
            serde_json::json!({
                "cursor": null,
                "reason": null,
                "nested": { "tag": null, "required_str": null }
            }),
        )
        .unwrap_err();
        assert!(
            err.contains("Missing required property \"required_str\""),
            "non-nullable nested required null must fail: {err}"
        );
    }

    #[test]
    fn validation_rejects_null_inside_non_nullable_items_and_additional_properties() {
        let arr_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "integer" } }
            }
        });
        let err = call_with("t", arr_schema, serde_json::json!({ "ids": [1, null] })).unwrap_err();
        assert!(err.contains("expected type"), "unexpected error: {err}");

        let add_schema = serde_json::json!({
            "type": "object",
            "additionalProperties": { "type": "string" }
        });
        let err_add =
            call_with("t", add_schema, serde_json::json!({ "extra": null })).unwrap_err();
        assert!(err_add.contains("expected type"), "unexpected error: {err_add}");
    }

    #[test]
    fn validation_preserves_strings_in_string_integer_unions() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "code": { "type": ["string", "integer"] },
                "flag": { "type": ["string", "boolean"] }
            }
        });
        let args = call_with(
            "t",
            schema,
            serde_json::json!({ "code": "007", "flag": "true" }),
        )
        .unwrap();
        assert_eq!(args["code"], Value::String("007".to_string()));
        assert_eq!(args["flag"], Value::String("true".to_string()));
    }

    #[test]
    fn validation_coerces_additional_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "additionalProperties": { "type": "integer" }
                }
            },
            "additionalProperties": { "type": "integer" }
        });
        let args = call_with(
            "t",
            schema,
            serde_json::json!({
                "top_extra": "42",
                "nested": { "inner_extra": "7" }
            }),
        )
        .unwrap();
        assert_eq!(args["top_extra"], Value::Number(42.into()));
        assert_eq!(args["nested"]["inner_extra"], Value::Number(7.into()));
    }

    #[test]
    fn validation_reports_qualified_path_for_nested_additional_properties() {
        let strict_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "properties": { "ok": { "type": "string" } },
                    "additionalProperties": false
                }
            }
        });
        let err = call_with(
            "t",
            strict_schema,
            serde_json::json!({ "nested": { "ok": "yes", "extra": 1 } }),
        )
        .unwrap_err();
        assert!(
            err.contains("Property \"nested.extra\""),
            "expected qualified path in error: {err}"
        );

        let typed_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "additionalProperties": { "type": "integer" }
                }
            }
        });
        let err_typed = call_with(
            "t",
            typed_schema,
            serde_json::json!({ "nested": { "bad": "not_an_int" } }),
        )
        .unwrap_err();
        assert!(
            err_typed.contains("Property \"nested.bad\""),
            "expected qualified path in error: {err_typed}"
        );
    }

    #[test]
    fn required_nullable_any_of_and_one_of_accepts_null() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "a": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
                "b": { "oneOf": [{ "type": "integer" }, { "type": "null" }] },
                "nested": {
                    "type": "object",
                    "properties": {
                        "c": { "anyOf": [{ "type": "boolean" }, { "type": "null" }] }
                    },
                    "required": ["c"]
                }
            },
            "required": ["a", "b", "nested"]
        });
        let args = call_with(
            "t",
            schema,
            serde_json::json!({ "a": null, "b": null, "nested": { "c": null } }),
        )
        .expect("nullable anyOf/oneOf required fields must accept null");
        assert_eq!(args.get("a"), Some(&Value::Null));
        assert_eq!(args.get("b"), Some(&Value::Null));
    }

    #[test]
    fn validates_and_coerces_any_of_one_of_numeric_enum_and_depth() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "val": { "anyOf": [{ "type": "integer" }, { "type": "string", "enum": ["auto"] }] },
                "num_enum": { "type": "number", "enum": [1, 2] }
            },
            "required": ["val", "num_enum"]
        });
        let args = call_with(
            "t",
            schema.clone(),
            serde_json::json!({ "val": "42", "num_enum": 1.0 }),
        )
        .expect("anyOf coercion and numeric enum 1 == 1.0 should succeed");
        assert_eq!(args.get("val"), Some(&serde_json::json!(42)));

        assert!(call_with("t", schema, serde_json::json!({ "val": true, "num_enum": 1.0 })).is_err());
    }

    #[test]
    fn validates_draft_2020_12_keywords_and_local_refs() {
        let schema = serde_json::json!({
            "$defs": {
                "tag": { "type": "string", "minLength": 2, "maxLength": 5, "pattern": "^[a-z]+$" }
            },
            "type": "object",
            "properties": {
                "mode": { "const": "strict" },
                "score": { "type": "number", "exclusiveMinimum": 0.0, "exclusiveMaximum": 1.0 },
                "tags": { "type": "array", "minItems": 1, "items": { "$ref": "#/$defs/tag" } },
                "bounded": { "allOf": [{ "type": "integer", "minimum": 1 }, { "maximum": 3 }] }
            },
            "required": ["mode", "score", "tags", "bounded"]
        });
        assert!(call_with(
            "t",
            schema.clone(),
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": ["ok"], "bounded": 2 })
        )
        .is_ok());

        for bad in [
            serde_json::json!({ "mode": "loose", "score": 0.5, "tags": ["ok"], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 0.0, "tags": ["ok"], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 1.0, "tags": ["ok"], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": [], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": ["a"], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": ["BAD"], "bounded": 2 }),
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": ["ok"], "bounded": 4 }),
        ] {
            assert!(call_with("t", schema.clone(), bad.clone()).is_err(), "expected err for {bad}");
        }

        // `allOf` coercion converts stringified integer to integer before constraint check.
        let coerced_all_of = call_with(
            "t",
            schema,
            serde_json::json!({ "mode": "strict", "score": 0.5, "tags": ["ok"], "bounded": "2" }),
        )
        .expect("allOf should coerce stringified integer");
        assert_eq!(coerced_all_of.get("bounded"), Some(&serde_json::json!(2)));

        // Recursive `additionalProperties` `$ref` enforces MAX_SCHEMA_DEPTH instead of resetting depth to 0.
        let deep_schema = serde_json::json!({
            "$defs": {
                "node": {
                    "type": "object",
                    "additionalProperties": { "$ref": "#/$defs/node" }
                }
            },
            "type": "object",
            "additionalProperties": { "$ref": "#/$defs/node" }
        });
        let mut nested = serde_json::json!({});
        for _ in 0..20 {
            nested = serde_json::json!({ "k": nested });
        }
        let err = call_with("t", deep_schema, nested)
            .expect_err("recursive additionalProperties must trip depth limit");
        assert!(
            err.contains("Schema validation depth exceeded maximum"),
            "unexpected err: {err}"
        );

        // `anyOf: null` still allows `oneOf` coercion fallback.
        let one_of_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "count": {
                    "anyOf": null,
                    "oneOf": [{ "type": "integer", "minimum": 1 }]
                }
            }
        });
        let coerced_null_any = call_with("t", one_of_schema, serde_json::json!({ "count": "7" }))
            .expect("anyOf: null should fall through to oneOf coercion");
        assert_eq!(coerced_null_any.get("count"), Some(&serde_json::json!(7)));
    }

    #[test]
    fn validation_preserves_matching_any_of_string_handles_bool_tuple_and_draft04() {
        // String "007" already matches string variant so it must not be coerced to 7.
        let union_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "code": { "anyOf": [{ "type": "integer" }, { "type": "string" }] },
                "pair": {
                    "type": "array",
                    "items": [{ "type": "integer" }, { "type": "string" }],
                    "additionalItems": false
                },
                "strict_min": { "type": "number", "minimum": 1, "exclusiveMinimum": true }
            }
        });
        let args = call_with(
            "t",
            union_schema.clone(),
            serde_json::json!({ "code": "007", "pair": [1, "ok"], "strict_min": 1.5 }),
        )
        .expect("exact matching variants must pass without lossy coercion");
        assert_eq!(args.get("code"), Some(&serde_json::json!("007")));

        assert!(call_with("t", union_schema.clone(), serde_json::json!({ "pair": [1, "ok", 9] })).is_err());
        assert!(call_with("t", union_schema, serde_json::json!({ "strict_min": 1 })).is_err());

        let sibling_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "filter": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "string" },
                        "b": { "type": "string" },
                        "limit": { "type": "integer" }
                    },
                    "anyOf": [
                        { "required": ["a"] },
                        { "required": ["b"] }
                    ]
                },
                "strict_all": {
                    "allOf": [
                        { "type": ["string", "null"] },
                        { "type": "string" }
                    ]
                }
            },
            "required": ["filter", "strict_all"]
        });
        let sibling_args = call_with(
            "t",
            sibling_schema.clone(),
            serde_json::json!({ "filter": { "a": "x", "limit": "10" }, "strict_all": "ok" }),
        )
        .expect("matching anyOf required branch inside nested property must still coerce sibling properties");
        assert_eq!(sibling_args["filter"]["limit"], serde_json::json!(10));
        assert!(call_with(
            "t",
            sibling_schema.clone(),
            serde_json::json!({ "filter": { "limit": "10" }, "strict_all": "ok" }),
        )
        .is_err());
        assert!(call_with(
            "t",
            sibling_schema,
            serde_json::json!({ "filter": { "a": "x", "limit": 1 }, "strict_all": null }),
        )
        .is_err());
    }

    #[test]
    fn validate_tool_arguments_enforces_root_one_of_any_of_all_of_and_ref() {
        let one_of = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": { "a": { "type": "integer" } },
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": { "b": { "type": "integer" } },
                    "required": ["b"]
                }
            ]
        });
        assert!(call_with("t", one_of.clone(), serde_json::json!({})).is_err());
        assert!(call_with("t", one_of.clone(), serde_json::json!({ "a": 1, "b": 2 })).is_err());
        let ok = call_with("t", one_of.clone(), serde_json::json!({ "a": 1 })).unwrap();
        assert_eq!(ok.get("a"), Some(&serde_json::json!(1)));
        let coerced = call_with("t", one_of, serde_json::json!({ "a": "42" })).unwrap();
        assert_eq!(coerced.get("a"), Some(&serde_json::json!(42)));

        let any_of = serde_json::json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": { "a": { "type": "integer" } },
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": { "b": { "type": "string" } },
                    "required": ["b"]
                }
            ]
        });
        assert!(call_with("t", any_of.clone(), serde_json::json!({ "a": 1 })).is_ok());
        assert!(call_with("t", any_of.clone(), serde_json::json!({ "b": "ok" })).is_ok());
        assert!(call_with("t", any_of, serde_json::json!({})).is_err());

        let all_of = serde_json::json!({
            "allOf": [
                {
                    "type": "object",
                    "properties": { "a": { "type": "integer" } },
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": { "b": { "type": "string" } },
                    "required": ["b"]
                }
            ]
        });
        assert!(call_with("t", all_of.clone(), serde_json::json!({ "a": 1, "b": "ok" })).is_ok());
        assert!(call_with("t", all_of.clone(), serde_json::json!({ "a": 1 })).is_err());
        assert!(call_with("t", all_of, serde_json::json!({ "b": "ok" })).is_err());

        let root_ref = serde_json::json!({
            "$ref": "#/$defs/Root",
            "$defs": {
                "Root": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["x"],
                    "properties": { "x": { "type": "integer" } }
                }
            }
        });
        let coerced = call_with("t", root_ref.clone(), serde_json::json!({ "x": "42" })).unwrap();
        assert_eq!(coerced.get("x"), Some(&serde_json::json!(42)));
        assert!(call_with("t", root_ref.clone(), serde_json::json!({})).is_err());
        let extra = call_with(
            "t",
            root_ref,
            serde_json::json!({ "x": 1, "extra": 2 }),
        )
        .unwrap_err();
        assert!(
            extra.contains("additionalProperties") || extra.contains("extra"),
            "unexpected error: {extra}"
        );
    }

    #[test]
    fn validate_tool_arguments_handles_oversized_pattern_regex_safely() {
        let oversized_pattern = "a{1000000}".to_string();
        let long_pattern = "a".repeat(4096);
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "oversized": { "type": "string", "pattern": oversized_pattern },
                "long": { "type": "string", "pattern": long_pattern.clone() }
            }
        });
        let result = call_with(
            "t",
            schema,
            serde_json::json!({ "oversized": "a", "long": long_pattern }),
        );
        assert!(
            result.is_err(),
            "oversized pattern regex must fail closed without panicking: {result:?}"
        );

        let _ = get_or_compile_pattern_regex(&long_pattern);
        {
            let cache = crate::lock_recover(&PATTERN_REGEX_CACHE);
            assert!(
                !cache.contains_key(&long_pattern),
                "patterns longer than 2048 bytes must not enter the cache"
            );
            assert!(cache.len() <= 256, "pattern cache must stay bounded");
        }
        for i in 0..300 {
            let pattern = format!("cap_test_{i}");
            let _ = get_or_compile_pattern_regex(&pattern);
        }
        let cache = crate::lock_recover(&PATTERN_REGEX_CACHE);
        assert!(cache.len() <= 256, "pattern cache must stay bounded: {}", cache.len());
    }

    #[test]
    fn validation_audit_fixes_dos_refs_keywords_precision_and_redaction() {
        // 1. Exponential combinator DAG bounded by MAX_SCHEMA_STEPS.
        let mut defs = Map::new();
        for i in 0..16 {
            let next = if i == 15 {
                serde_json::json!({ "type": "object" })
            } else {
                let r = format!("#/$defs/n{}", i + 1);
                serde_json::json!({ "oneOf": [{ "$ref": r }, { "$ref": r }, { "$ref": r }, { "$ref": r }] })
            };
            defs.insert(format!("n{i}"), next);
        }
        let dag_schema = serde_json::json!({ "$defs": defs, "$ref": "#/$defs/n0" });
        let dag_err = call_with("t", dag_schema, serde_json::json!({ "x": 1 })).unwrap_err();
        assert!(dag_err.contains("step budget"), "{dag_err}");

        // 2. RFC 6901 escaped/nested/root/invalid/cyclic $ref + Draft 2020-12 sibling keywords.
        let esc = serde_json::json!({
            "$defs": { "a/b": { "type": "integer", "minimum": 1 } },
            "type": "object",
            "properties": { "x": { "$ref": "#/$defs/a~1b", "maximum": 10 } }
        });
        assert!(call_with("t", esc.clone(), serde_json::json!({ "x": 5 })).is_ok());
        assert!(call_with("t", esc.clone(), serde_json::json!({ "x": "bad" })).is_err());
        assert!(call_with("t", esc, serde_json::json!({ "x": 99 })).is_err());

        for bad_ref in [
            serde_json::json!("#/$defs/missing"),
            serde_json::json!("#foo"),
            serde_json::json!("https://evil.example/schema"),
            serde_json::json!(123),
            serde_json::json!("#/$defs/a~2b"),
            serde_json::json!("#/$defs/a~"),
        ] {
            let s = serde_json::json!({ "type": "object", "properties": { "x": { "$ref": bad_ref } } });
            assert!(call_with("t", s, serde_json::json!({ "x": 1 })).is_err());
        }
        let cyc = serde_json::json!({
            "$defs": { "a": { "$ref": "#/$defs/b" }, "b": { "$ref": "#/$defs/a" } },
            "type": "object",
            "properties": { "x": { "$ref": "#/$defs/a" } }
        });
        assert!(call_with("t", cyc, serde_json::json!({ "x": 1 })).is_err());
        let root_ref = serde_json::json!({ "$ref": "#/$defs/base", "required": ["extra"], "$defs": { "base": { "type": "object" } } });
        assert!(call_with("t", root_ref, serde_json::json!({})).is_err());

        // 3. Root type/const/enum, empty anyOf/oneOf, prefixItems + items: false, patternProperties + additionalProperties: false.
        assert!(call_with("t", serde_json::json!({ "const": { "mode": "safe" } }), serde_json::json!({ "mode": "unsafe" })).is_err());
        assert!(call_with("t", serde_json::json!({ "enum": [{ "mode": "safe" }] }), serde_json::json!({ "mode": "unsafe" })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "x": { "anyOf": [] } } }), serde_json::json!({ "x": 1 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "x": { "oneOf": [] } } }), serde_json::json!({ "x": 1 })).is_err());
        let tuple = serde_json::json!({
            "type": "object",
            "properties": { "pair": { "type": "array", "prefixItems": [{ "type": "integer" }, { "type": "string" }], "items": false } }
        });
        assert!(call_with("t", tuple.clone(), serde_json::json!({ "pair": [1, "ok"] })).is_ok());
        assert!(call_with("t", tuple.clone(), serde_json::json!({ "pair": ["1", "ok"] })).is_ok());
        assert!(call_with("t", tuple, serde_json::json!({ "pair": [1, "ok", true] })).is_err());

        let pat_obj = serde_json::json!({
            "type": "object",
            "patternProperties": { "^x-": { "type": "integer" } },
            "additionalProperties": false
        });
        assert!(call_with("t", pat_obj.clone(), serde_json::json!({ "x-n": "42" })).is_ok());
        assert!(call_with("t", pat_obj.clone(), serde_json::json!({ "x-n": "bad" })).is_err());
        assert!(call_with("t", pat_obj, serde_json::json!({ "other": 1 })).is_err());

        // 4. not, uniqueItems, multipleOf, minProperties, maxProperties.
        assert!(call_with("t", serde_json::json!({ "not": { "required": ["bad"] } }), serde_json::json!({ "bad": 1 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "ids": { "type": "array", "uniqueItems": true } } }), serde_json::json!({ "ids": [1, 1.0] })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "s": { "type": "number", "multipleOf": 0.1 } } }), serde_json::json!({ "s": 0.3 })).is_ok());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "s": { "type": "number", "multipleOf": 0.1 } } }), serde_json::json!({ "s": 1e308 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "s": { "type": "number", "multipleOf": 0 } } }), serde_json::json!({ "s": 0 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "minProperties": 1, "maxProperties": 1 }), serde_json::json!({})).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "minProperties": 1, "maxProperties": 1 }), serde_json::json!({ "a": 1, "b": 2 })).is_err());

        // 5. Exact >2^53 integer comparison and nested [1] vs [1.0].
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "id": { "const": 9007199254740992_u64 } } }), serde_json::json!({ "id": 9007199254740993_u64 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "n": { "type": "integer", "minimum": 9007199254740994_u64 } } }), serde_json::json!({ "n": 9007199254740993_u64 })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "n": { "type": "integer", "exclusiveMinimum": 9007199254740992_u64 } } }), serde_json::json!({ "n": 9007199254740993_u64 })).is_ok());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "v": { "const": [1] } } }), serde_json::json!({ "v": [1.0] })).is_ok());

        // 6. Error redaction & bounding (truncate-last protects token prefixes).
        let huge_secret = format!("sk-live-secret1234567890 {}", "x".repeat(500));
        let red_err = call_with(
            "t",
            serde_json::json!({ "type": "object", "properties": { "api_key": { "type": "string", "enum": ["a", "b"] } } }),
            serde_json::json!({ "api_key": huge_secret }),
        )
        .unwrap_err();
        assert!(red_err.contains("api_key"), "{red_err}");
        assert!(!red_err.contains("sk-live-secret1234567890"), "{red_err}");

        // 7. schema_allows_null, float bounds, unknown type, and misleading depth property name.
        assert!(call_with("t", serde_json::json!({ "type": "object", "required": ["c"], "properties": { "c": { "enum": ["a", null] } } }), serde_json::json!({ "c": null })).is_ok());
        assert!(call_with("t", serde_json::json!({ "type": "object", "required": ["c"], "properties": { "c": true } }), serde_json::json!({ "c": null })).is_ok());
        assert!(call_with("t", serde_json::json!({ "type": "object", "required": ["c"], "properties": { "c": { "allOf": [] } } }), serde_json::json!({ "c": null })).is_ok());
        assert!(call_with("t", serde_json::json!({ "type": "object", "required": ["c"], "properties": { "c": { "type": "string", "allOf": [] } } }), serde_json::json!({ "c": null })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "s": { "type": "string", "minLength": 2.0 } } }), serde_json::json!({ "s": "a" })).is_err());
        assert!(call_with("t", serde_json::json!({ "type": "object", "properties": { "n": { "type": "int" } } }), serde_json::json!({ "n": "x" })).is_err());
        let tricky = serde_json::json!({
            "type": "object",
            "properties": {
                "x": { "anyOf": [{ "type": "object", "additionalProperties": { "type": "integer" } }, { "type": "object" }] }
            }
        });
        assert!(call_with("t", tricky, serde_json::json!({ "x": { "Schema validation depth exceeded maximum": "nope" } })).is_ok());

        // 8. schema_allows_null propagates Fatal inside `not` (must NOT fail-open),
        //    is_multiple_of rejects large half-integers & >2^53 odd integers with float divisor,
        //    and oneOf fails closed on sibling uncompilable pattern.
        let fatal_in_not = serde_json::json!({
            "not": {
                "type": "object",
                "required": ["x"],
                "properties": {
                    "x": { "$ref": "#/$defs/missing" }
                }
            }
        });
        assert!(
            call_with("t", fatal_in_not, serde_json::json!({ "x": null })).is_err(),
            "Fatal error in schema_allows_null inside `not` must not fail open"
        );
        assert!(
            call_with(
                "t",
                serde_json::json!({ "type": "object", "properties": { "n": { "type": "number", "multipleOf": 1.0 } } }),
                serde_json::json!({ "n": 500_000_000.5 })
            )
            .is_err()
        );
        assert!(
            call_with(
                "t",
                serde_json::json!({ "type": "object", "properties": { "n": { "type": "integer", "multipleOf": 2.0 } } }),
                serde_json::json!({ "n": 9007199254740993_u64 })
            )
            .is_err()
        );
        let one_of_fatal = serde_json::json!({
            "oneOf": [
                { "type": "object" },
                { "type": "object", "properties": { "s": { "type": "string", "pattern": "[" } } }
            ]
        });
        let one_of_err = call_with("t", one_of_fatal, serde_json::json!({ "s": "ok" }))
            .expect_err("oneOf with valid branch + uncompilable sibling pattern must fail closed");
        assert!(
            one_of_err.to_ascii_lowercase().contains("pattern"),
            "expected fatal pattern error, got: {one_of_err}"
        );

        // 9. Exact >2^53 integer divisor float and JSON-formatted enum mismatch.
        assert!(
            call_with(
                "t",
                serde_json::json!({ "type": "object", "properties": { "n": { "type": "integer", "multipleOf": 18_014_398_509_481_984.0 } } }),
                serde_json::json!({ "n": 18_014_398_509_481_985_u64 })
            )
            .is_err()
        );
        let enum_err = call_with(
            "t",
            serde_json::json!({ "type": "object", "properties": { "k": { "type": "string", "enum": ["a", "b"] } } }),
            serde_json::json!({ "k": "z" }),
        )
        .unwrap_err();
        assert!(enum_err.contains("[\"a\",\"b\"]"), "{enum_err}");
    }

    #[test]
    fn json_pointer_percent_encoded_slash_stays_in_segment() {
        // RFC 6901 §6: %2F is data inside one segment ("foo/bar"), not a separator.
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "v": { "$ref": "#/$defs/foo%2Fbar" } },
            "$defs": { "foo/bar": { "type": "integer" } }
        });
        let ok = call_with("t", schema.clone(), serde_json::json!({ "v": 7 }))
            .expect("ref to key containing '/' must resolve");
        assert_eq!(ok.get("v").and_then(Value::as_i64), Some(7));
        assert!(
            call_with("t", schema, serde_json::json!({ "v": "text" })).is_err(),
            "resolved integer schema must still reject strings"
        );
    }

    #[test]
    fn integer_coercion_accepts_u64_above_i64_max() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "n": { "type": "integer" } }
        });
        let coerced = call_with(
            "t",
            schema,
            serde_json::json!({ "n": "18446744073709551615" }),
        )
        .expect("u64::MAX string must coerce to integer");
        assert_eq!(
            coerced.get("n").and_then(Value::as_u64),
            Some(u64::MAX)
        );
    }
}

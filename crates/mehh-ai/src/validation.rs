use crate::types::{ToolCall, ToolDefinition};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

const MAX_CACHED_PATTERN_BYTES: usize = 2048;
const MAX_PATTERN_CACHE_ENTRIES: usize = 256;
const REGEX_SIZE_LIMIT: usize = 1 << 20;

static PATTERN_REGEX_CACHE: LazyLock<Mutex<HashMap<String, Option<regex::Regex>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn compile_pattern_regex(pat: &str) -> Option<regex::Regex> {
    regex::RegexBuilder::new(pat)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .ok()
}

fn get_or_compile_pattern_regex(pat: &str) -> Option<regex::Regex> {
    if pat.len() > MAX_CACHED_PATTERN_BYTES {
        return compile_pattern_regex(pat);
    }
    let mut cache = crate::lock_recover(&PATTERN_REGEX_CACHE);
    if let Some(cached) = cache.get(pat) {
        return cached.clone();
    }
    let compiled = compile_pattern_regex(pat);
    if cache.len() >= MAX_PATTERN_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(pat.to_string(), compiled.clone());
    compiled
}

fn resolve_local_ref<'a>(root_schema: &'a Value, schema: &'a Value) -> &'a Value {
    let mut cur = schema;
    for _ in 0..=MAX_SCHEMA_DEPTH {
        let Some(ref_str) = cur.get("$ref").and_then(|v| v.as_str()) else {
            return cur;
        };
        let target = ref_str
            .strip_prefix("#/$defs/")
            .and_then(|k| root_schema.get("$defs").and_then(|d| d.get(k)))
            .or_else(|| {
                ref_str
                    .strip_prefix("#/definitions/")
                    .and_then(|k| root_schema.get("definitions").and_then(|d| d.get(k)))
            });
        match target {
            Some(next) if !std::ptr::eq(next, cur) => cur = next,
            _ => return cur,
        }
    }
    cur
}

fn schema_allows_null(root_schema: &Value, schema: &Value) -> bool {
    fn check(root_schema: &Value, schema: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let schema = resolve_local_ref(root_schema, schema);
        match schema.get("type") {
            Some(Value::String(s)) if s == "null" => return true,
            Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => {
                return true;
            }
            _ => {}
        }
        if schema.get("const").is_some_and(Value::is_null) {
            return true;
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(variants)) = schema.get(key) {
                if variants.iter().any(|sub| check(root_schema, sub, depth + 1)) {
                    return true;
                }
            }
        }
        if let Some(Value::Array(variants)) = schema.get("allOf") {
            if !variants.is_empty() && variants.iter().all(|sub| check(root_schema, sub, depth + 1)) {
                return true;
            }
        }
        false
    }
    check(root_schema, schema, 0)
}

/// Validates and coerces tool call arguments against a tool's JSON Schema definition.
pub fn validate_tool_arguments(
    tool: &ToolDefinition,
    tool_call: &ToolCall,
) -> Result<Map<String, Value>, String> {
    if let Some(ref err) = tool_call.arguments_error {
        return Err(err.clone());
    }

    let root = resolve_local_ref(&tool.parameters, &tool.parameters);
    let args = tool_call.arguments.clone();
    if let Some(allowed) = root.as_bool() {
        return if allowed {
            Ok(args)
        } else {
            Err(format!(
                "Tool \"{}\" arguments are disallowed by boolean schema false",
                tool.name
            ))
        };
    }

    // 0. Coerce root-level arguments before reading properties for validation.
    let mut root_val = Value::Object(args);
    coerce_value(&tool.parameters, root, &mut root_val);
    let args = match root_val {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    let properties = root.get("properties").and_then(|p| p.as_object());

    // 2. Check required properties
    let required = root.get("required").and_then(|r| r.as_array());
    if let Some(required) = required {
        for req in required {
            if let Some(req_name) = req.as_str() {
                let allows_null = properties
                    .and_then(|props| props.get(req_name))
                    .is_some_and(|s| schema_allows_null(&tool.parameters, s));
                match args.get(req_name) {
                    None => {
                        return Err(format!(
                            "Missing required property \"{}\" for tool \"{}\"",
                            req_name, tool.name
                        ));
                    }
                    Some(Value::Null) if !allows_null => {
                        return Err(format!(
                            "Missing required property \"{}\" for tool \"{}\"",
                            req_name, tool.name
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    // 3. Validate types, constraints and nested schemas of all present properties.
    if let Some(props) = properties {
        for (prop_name, val) in &args {
            if let Some(prop_schema) = props.get(prop_name) {
                let is_required = required
                    .is_some_and(|req| req.iter().any(|r| r.as_str() == Some(prop_name)));
                if val.is_null() && !is_required {
                    continue;
                }
                validate_schema(prop_name, &tool.parameters, prop_schema, val, &tool.name)?;
            }
        }
    }
    check_additional_properties(
        None,
        &tool.parameters,
        root,
        properties,
        &args,
        &tool.name,
        0,
    )?;

    // 4. Enforce root-level schema combinators without duplicating property checks.
    let root_value = Value::Object(args.clone());
    if let Some(variants) = root.get("allOf").and_then(|v| v.as_array()) {
        for sub in variants {
            validate_schema_depth("$", &tool.parameters, sub, &root_value, &tool.name, 0)?;
        }
    }
    if let Some(variants) = root.get("anyOf").and_then(|v| v.as_array()) {
        if !variants.is_empty() {
            let mut matched = false;
            for sub in variants {
                match validate_schema_depth("$", &tool.parameters, sub, &root_value, &tool.name, 0) {
                    Ok(()) => {
                        matched = true;
                        break;
                    }
                    Err(e) if e.contains("Schema validation depth exceeded maximum") => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            if !matched {
                return Err(format!(
                    "Tool \"{}\" arguments did not match any anyOf variant",
                    tool.name
                ));
            }
        }
    }
    if let Some(variants) = root.get("oneOf").and_then(|v| v.as_array()) {
        if !variants.is_empty() {
            let mut match_count = 0usize;
            for sub in variants {
                match validate_schema_depth("$", &tool.parameters, sub, &root_value, &tool.name, 0) {
                    Ok(()) => match_count += 1,
                    Err(e) if e.contains("Schema validation depth exceeded maximum") => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            if match_count != 1 {
                return Err(format!(
                    "Tool \"{}\" arguments matched {match_count} oneOf variants (expected 1)",
                    tool.name
                ));
            }
        }
    }

    Ok(args)
}

/// Rejects undeclared properties when a schema sets `additionalProperties: false`,
/// and validates them against a schema object when one is supplied.
fn check_additional_properties(
    parent_path: Option<&str>,
    root_schema: &Value,
    schema: &Value,
    properties: Option<&Map<String, Value>>,
    map: &Map<String, Value>,
    tool_name: &str,
    depth: usize,
) -> Result<(), String> {
    let format_path = |name: &str| match parent_path {
        Some(prefix) => format!("{prefix}.{name}"),
        None => name.to_string(),
    };
    let additional = match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            if let Some(name) = map.keys().find(|name| {
                !properties
                    .map(|p| p.contains_key(*name))
                    .unwrap_or(false)
            }) {
                let prop_path = format_path(name);
                return Err(format!(
                    "Property \"{prop_path}\" in tool \"{tool_name}\" is not allowed (additionalProperties: false)"
                ));
            }
            return Ok(());
        }
        Some(schema @ Value::Object(_)) => schema,
        _ => return Ok(()),
    };
    for (name, val) in map {
        let declared = properties
            .map(|p| p.contains_key(name))
            .unwrap_or(false);
        if !declared {
            let prop_path = format_path(name);
            validate_schema_depth(&prop_path, root_schema, additional, val, tool_name, depth + 1)?;
        }
    }
    Ok(())
}

const MAX_SCHEMA_DEPTH: usize = 16;

fn json_enum_matches(allowed: &Value, val: &Value) -> bool {
    if allowed == val {
        return true;
    }
    match (allowed.as_f64(), val.as_f64()) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => a == b,
        _ => false,
    }
}

/// Validates a value against every supported JSON Schema keyword used by tools.
fn validate_schema(
    path: &str,
    root_schema: &Value,
    schema: &Value,
    val: &Value,
    tool_name: &str,
) -> Result<(), String> {
    validate_schema_depth(path, root_schema, schema, val, tool_name, 0)
}

fn validate_schema_depth(
    path: &str,
    root_schema: &Value,
    schema: &Value,
    val: &Value,
    tool_name: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "Schema validation depth exceeded maximum {MAX_SCHEMA_DEPTH} at \"{path}\" in tool \"{tool_name}\""
        ));
    }

    let schema = resolve_local_ref(root_schema, schema);
    if let Some(allowed) = schema.as_bool() {
        return if allowed {
            Ok(())
        } else {
            Err(format!(
                "Property \"{path}\" in tool \"{tool_name}\" is disallowed by boolean schema false"
            ))
        };
    }

    if let Some(variants) = schema.get("allOf").and_then(|v| v.as_array()) {
        for sub in variants {
            validate_schema_depth(path, root_schema, sub, val, tool_name, depth + 1)?;
        }
    }

    if let Some(variants) = schema.get("anyOf").and_then(|v| v.as_array()) {
        if !variants.is_empty() {
            let mut matched = false;
            for sub in variants {
                match validate_schema_depth(path, root_schema, sub, val, tool_name, depth + 1) {
                    Ok(()) => {
                        matched = true;
                        break;
                    }
                    Err(e) if e.contains("Schema validation depth exceeded maximum") => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            if !matched {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" did not match anyOf variants"
                ));
            }
        }
    }

    if let Some(variants) = schema.get("oneOf").and_then(|v| v.as_array()) {
        if !variants.is_empty() {
            let mut match_count = 0usize;
            for sub in variants {
                match validate_schema_depth(path, root_schema, sub, val, tool_name, depth + 1) {
                    Ok(()) => match_count += 1,
                    Err(e) if e.contains("Schema validation depth exceeded maximum") => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
            if match_count != 1 {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" matched {match_count} oneOf variants (expected 1)"
                ));
            }
        }
    }

    validate_type(path, schema, val, tool_name)?;

    if let Some(const_val) = schema.get("const") {
        if !json_enum_matches(const_val, val) {
            return Err(format!(
                "Property \"{path}\" in tool \"{tool_name}\" has value {val} != const {const_val}"
            ));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(|e| e.as_array()) {
        if !allowed.iter().any(|v| json_enum_matches(v, val)) {
            return Err(format!(
                "Property \"{path}\" in tool \"{tool_name}\" has value {val} not in enum {allowed:?}"
            ));
        }
    }

    if let Some(s) = val.as_str() {
        let char_len = s.chars().count() as u64;
        if let Some(min_len) = schema.get("minLength").and_then(|m| m.as_u64()) {
            if char_len < min_len {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has length {char_len}, below minLength {min_len}"
                ));
            }
        }
        if let Some(max_len) = schema.get("maxLength").and_then(|m| m.as_u64()) {
            if char_len > max_len {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has length {char_len}, exceeding maxLength {max_len}"
                ));
            }
        }
        if let Some(pat) = schema.get("pattern").and_then(|p| p.as_str()) {
            if let Some(re) = get_or_compile_pattern_regex(pat) {
                if !re.is_match(s) {
                    return Err(format!(
                        "Property \"{path}\" in tool \"{tool_name}\" did not match pattern \"{pat}\""
                    ));
                }
            }
        }
    }

    if let Some(number) = val.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(|m| m.as_f64()) {
            let ex_bool = schema
                .get("exclusiveMinimum")
                .and_then(|m| m.as_bool())
                .unwrap_or(false);
            if number < min || (ex_bool && number <= min) {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is below minimum {min}: {number}"
                ));
            }
        }
        if let Some(ex_min) = schema.get("exclusiveMinimum").and_then(|m| m.as_f64()) {
            if number <= ex_min {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is not greater than exclusiveMinimum {ex_min}: {number}"
                ));
            }
        }
        if let Some(max) = schema.get("maximum").and_then(|m| m.as_f64()) {
            let ex_bool = schema
                .get("exclusiveMaximum")
                .and_then(|m| m.as_bool())
                .unwrap_or(false);
            if number > max || (ex_bool && number >= max) {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is above maximum {max}: {number}"
                ));
            }
        }
        if let Some(ex_max) = schema.get("exclusiveMaximum").and_then(|m| m.as_f64()) {
            if number >= ex_max {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" is not less than exclusiveMaximum {ex_max}: {number}"
                ));
            }
        }
    }

    if let Some(obj) = val.as_object() {
        let nested_props = schema.get("properties").and_then(|p| p.as_object());
        let required = schema.get("required").and_then(|r| r.as_array());
        // `required` applies to an object schema even when it declares no
        // `properties` (e.g. `{"type":"object","required":["x"]}`).
        if let Some(required) = required {
            for req in required {
                if let Some(req_name) = req.as_str() {
                    let allows_null = nested_props
                        .and_then(|props| props.get(req_name))
                        .is_some_and(|s| schema_allows_null(root_schema, s));
                    let present = match obj.get(req_name) {
                        None => false,
                        Some(Value::Null) => allows_null,
                        Some(_) => true,
                    };
                    if !present {
                        return Err(format!(
                            "Missing required property \"{req_name}\" in \"{path}\" for tool \"{tool_name}\""
                        ));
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
                    let child_path = format!("{path}.{name}");
                    validate_schema_depth(
                        &child_path,
                        root_schema,
                        child_schema,
                        child,
                        tool_name,
                        depth + 1,
                    )?;
                }
            }
        }
        check_additional_properties(
            Some(path),
            root_schema,
            schema,
            nested_props,
            obj,
            tool_name,
            depth,
        )?;
    }

    if let Some(arr) = val.as_array() {
        if let Some(min_items) = schema.get("minItems").and_then(|m| m.as_u64()) {
            if (arr.len() as u64) < min_items {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} items, below minItems {min_items}",
                    arr.len()
                ));
            }
        }
        if let Some(max_items) = schema.get("maxItems").and_then(|m| m.as_u64()) {
            if arr.len() as u64 > max_items {
                return Err(format!(
                    "Property \"{path}\" in tool \"{tool_name}\" has {} items, exceeding maxItems {max_items}",
                    arr.len()
                ));
            }
        }
        match schema.get("items") {
            Some(Value::Array(tuple_schemas)) => {
                for (index, item) in arr.iter().enumerate() {
                    let item_path = format!("{path}[{index}]");
                    if let Some(item_schema) = tuple_schemas.get(index) {
                        validate_schema_depth(&item_path, root_schema, item_schema, item, tool_name, depth + 1)?;
                    } else if let Some(add_items) = schema.get("additionalItems") {
                        validate_schema_depth(&item_path, root_schema, add_items, item, tool_name, depth + 1)?;
                    }
                }
            }
            Some(items) => {
                for (index, item) in arr.iter().enumerate() {
                    let item_path = format!("{path}[{index}]");
                    validate_schema_depth(&item_path, root_schema, items, item, tool_name, depth + 1)?;
                }
            }
            None => {}
        }
    }

    Ok(())
}

fn coerce_value(root_schema: &Value, schema: &Value, val: &mut Value) {
    coerce_value_depth(root_schema, schema, val, 0);
}

fn coerce_value_depth(root_schema: &Value, schema: &Value, val: &mut Value, depth: usize) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }

    let schema = resolve_local_ref(root_schema, schema);

    if let Some(all_of) = schema.get("allOf").and_then(|v| v.as_array()) {
        for sub in all_of {
            coerce_value_depth(root_schema, sub, val, depth + 1);
        }
    }

    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(key).and_then(|v| v.as_array()) {
            if variants
                .iter()
                .any(|sub| validate_schema_depth("$", root_schema, sub, val, "", depth + 1).is_ok())
            {
                continue;
            }
            for sub in variants {
                let mut candidate = val.clone();
                coerce_value_depth(root_schema, sub, &mut candidate, depth + 1);
                if validate_schema_depth("$", root_schema, sub, &candidate, "", depth + 1).is_ok()
                {
                    *val = candidate;
                    break;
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
                if let Ok(i) = s.trim().parse::<i64>() {
                    *val = Value::Number(i.into());
                    return;
                }
            }
        }

        if matches_type("number") {
            if let Value::String(s) = val {
                if let Ok(f) = s.trim().parse::<f64>() {
                    if let Some(num) = serde_json::Number::from_f64(f) {
                        *val = Value::Number(num);
                        return;
                    }
                }
            }
        }

        if matches_type("boolean") {
            if let Value::String(s) = val {
                let lower = s.trim().to_lowercase();
                if lower == "true" {
                    *val = Value::Bool(true);
                    return;
                } else if lower == "false" {
                    *val = Value::Bool(false);
                    return;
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

    // Coerce nested values too: models routinely stringify nested numbers and
    // arrays, and the type check runs after this pass.
    match val {
        Value::Object(map) => {
            let props = schema.get("properties").and_then(|p| p.as_object());
            let additional = schema.get("additionalProperties").filter(|v| v.is_object());
            for (name, child) in map {
                if let Some(child_schema) = props.and_then(|p| p.get(name)) {
                    coerce_value_depth(root_schema, child_schema, child, depth + 1);
                } else if let Some(add_schema) = additional {
                    coerce_value_depth(root_schema, add_schema, child, depth + 1);
                }
            }
        }
        Value::Array(arr) => {
            match schema.get("items") {
                Some(Value::Array(tuple_schemas)) => {
                    for (index, item) in arr.iter_mut().enumerate() {
                        if let Some(item_schema) = tuple_schemas.get(index) {
                            coerce_value_depth(root_schema, item_schema, item, depth + 1);
                        } else if let Some(add_schema) = schema.get("additionalItems") {
                            coerce_value_depth(root_schema, add_schema, item, depth + 1);
                        }
                    }
                }
                Some(items) => {
                    for item in arr {
                        coerce_value_depth(root_schema, items, item, depth + 1);
                    }
                }
                None => {}
            }
        }
        _ => {}
    }
}

fn validate_type(
    prop_name: &str,
    schema: &Value,
    val: &Value,
    tool_name: &str,
) -> Result<(), String> {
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
            _ => true,
        }
    };

    let ok = match type_val {
        Value::String(s) => check_single(s.as_str()),
        Value::Array(arr) => arr
            .iter()
            .any(|item| item.as_str().is_some_and(check_single)),
        _ => true,
    };

    if !ok {
        return Err(format!(
            "Property \"{}\" in tool \"{}\" expected type {:?}, got {:?}",
            prop_name, tool_name, type_val, val
        ));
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
            result.is_ok(),
            "oversized/long pattern must return cleanly: {result:?}"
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
}

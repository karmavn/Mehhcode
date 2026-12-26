//! Shared typed accessors for engine-specific TOML `extra` tables.

pub(crate) fn opt_str<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(|value| value.as_str())
}

pub(crate) fn opt_bool(table: &toml::Table, key: &str) -> Option<bool> {
    table.get(key).and_then(|value| value.as_bool())
}

pub(crate) fn opt_i64(table: &toml::Table, key: &str) -> Option<i64> {
    table.get(key).and_then(|value| value.as_integer())
}

pub(crate) fn opt_f64(table: &toml::Table, key: &str) -> Option<f64> {
    table
        .get(key)
        .and_then(|value| value.as_float())
        .or_else(|| {
            table
                .get(key)
                .and_then(|value| value.as_integer())
                .map(|value| value as f64)
        })
}

pub(crate) fn opt_str_list(table: &toml::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

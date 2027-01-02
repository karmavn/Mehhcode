//! MCP tool adapter exposing MCP tools as `mehh_agent::AgentTool` implementations.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use async_trait::async_trait;
use anyhow::Context;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{ImageContent, TextContent, ToolResultContentBlock};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::client::{
    McpCallToolResult, McpClient, McpContentBlock, McpRequestOptions, McpToolInfo,
};

pub type McpOutputSaver = Arc<
    dyn Fn(Vec<u8>, String) -> futures::future::BoxFuture<'static, anyhow::Result<PathBuf>>
        + Send
        + Sync,
>;

/// Persists raw MCP output or binary blob to a private temporary file.
fn sanitize_output_ext(raw: &str) -> String {
    let cleaned: String = raw
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        ".bin".to_string()
    } else {
        format!(".{cleaned}")
    }
}

fn cleanup_old_mcp_outputs_with_cutoff(dir: &Path, cutoff: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("mcp-output-") {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_file() && meta.modified().is_ok_and(|m| m < cutoff) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn cleanup_old_mcp_outputs(dir: &Path) {
    if let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(24 * 3600)) {
        cleanup_old_mcp_outputs_with_cutoff(dir, cutoff);
    }
}

fn mcp_output_fallback_dir_for_user(raw_user: Option<&str>) -> PathBuf {
    let user = raw_user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| std::process::id().to_string());
    let clean_user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("mehh-mcp-out-{clean_user}"))
}

fn mcp_output_base_dir() -> PathBuf {
    if let Some(h) = crate::config::user_home_dir() {
        h.join(".mehh").join("tmp").join("mcp")
    } else {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .or_else(|_| std::env::var("USERNAME"))
            .ok();
        mcp_output_fallback_dir_for_user(user.as_deref())
    }
}

#[cfg(test)]
fn save_mcp_output_file_in_dir(
    base_dir: &Path,
    data: &[u8],
    ext: &str,
) -> anyhow::Result<PathBuf> {
    save_mcp_output_file_in_dir_with_label(base_dir, data, ext, None)
}

fn sanitize_mcp_output_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    let mut last_sep = false;
    for ch in raw.chars() {
        if out.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            out.push(ch);
            last_sep = false;
        } else if !last_sep && !out.is_empty() {
            out.push('-');
            last_sep = true;
        }
    }
    out.trim_matches(['-', '_']).to_string()
}

fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x0400) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn save_mcp_output_file_in_dir_with_label(
    base_dir: &Path,
    data: &[u8],
    ext: &str,
    label: Option<&str>,
) -> anyhow::Result<PathBuf> {
    if data.len() > MCP_DISK_WRITE_MAX_BYTES {
        anyhow::bail!(
            "MCP output size ({} bytes) exceeds {} byte disk write limit",
            data.len(),
            MCP_DISK_WRITE_MAX_BYTES
        );
    }

    if let Ok(meta) = std::fs::symlink_metadata(base_dir) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "Refusing to write MCP output into symlinked directory '{}'",
                base_dir.display()
            );
        }
        if is_windows_reparse_point(&meta) {
            anyhow::bail!(
                "Refusing to write MCP output into reparse point directory '{}'",
                base_dir.display()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(base_dir)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(base_dir)?;
    let dir_meta = std::fs::symlink_metadata(base_dir)?;
    if dir_meta.file_type().is_symlink() || is_windows_reparse_point(&dir_meta) || !dir_meta.is_dir() {
        anyhow::bail!(
            "MCP output target directory '{}' is not a real directory",
            base_dir.display()
        );
    }

    let clean_ext = sanitize_output_ext(ext);
    let slug = label.map(sanitize_mcp_output_label).filter(|s| !s.is_empty());
    let filename = match slug {
        Some(s) => format!("mcp-output-{s}-{}{clean_ext}", uuid::Uuid::new_v4()),
        None => format!("mcp-output-{}{clean_ext}", uuid::Uuid::new_v4()),
    };
    let file_path = base_dir.join(filename);

    #[cfg(windows)]
    let mut file = mehh_sandbox::create_restricted_file(&file_path)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&file_path)?
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let file_meta = file.metadata()?;
        if dir_meta.uid() != file_meta.uid() {
            drop(file);
            let _ = std::fs::remove_file(&file_path);
            anyhow::bail!(
                "Refusing MCP output directory '{}' owned by another user",
                base_dir.display()
            );
        }
        std::fs::set_permissions(base_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    use std::io::Write;
    if let Err(e) = file.write_all(data).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&file_path);
        return Err(e.into());
    }
    drop(file);

    cleanup_old_mcp_outputs(base_dir);

    Ok(file_path)
}

async fn decode_base64_maybe_blocking(blob: &str) -> anyhow::Result<Vec<u8>> {
    const BLOCKING_THRESHOLD_BYTES: usize = 64 * 1024;
    if blob.len() > BLOCKING_THRESHOLD_BYTES {
        let owned = blob.to_string();
        tokio::task::spawn_blocking(move || {
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, owned)
        })
        .await
        .map_err(|e| anyhow::anyhow!("base64 decode task failed: {e}"))?
        .map_err(|e| anyhow::anyhow!("{e}"))
    } else {
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, blob)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

fn normalize_mime_base(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

fn is_text_mime_type(mime: &str) -> bool {
    let clean = normalize_mime_base(mime);
    clean.starts_with("text/")
        || clean == "application/json"
        || clean.ends_with("+json")
        || clean.ends_with("+xml")
}

pub const MAX_TOOL_NAME_LENGTH: usize = 64;
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 4096;
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
pub const MAX_PROGRESS_MESSAGE_BYTES: usize = 512;
pub const MCP_OUTPUT_MAX_BYTES: usize = 20 * 1024; // 20KB model-facing limit
pub const MCP_RESOURCE_MAX_BYTES: usize = 100 * 1024; // 100KB cap for resources/images
pub const MCP_DISK_WRITE_MAX_BYTES: usize = 10 * 1024 * 1024; // 10MB cap for binary/output disk writes

/// Async wrapper so filesystem work never blocks a Tokio worker thread.
pub async fn save_mcp_output_file_async(data: Vec<u8>, ext: String) -> anyhow::Result<PathBuf> {
    save_mcp_output_file_async_with_label(data, ext, None).await
}

/// Saves an MCP tool output payload with an optional semantic server/tool label prefix.
pub async fn save_mcp_output_file_async_with_label(
    data: Vec<u8>,
    ext: String,
    label: Option<String>,
) -> anyhow::Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let base_dir = mcp_output_base_dir();
        save_mcp_output_file_in_dir_with_label(&base_dir, &data, &ext, label.as_deref())
    })
    .await
    .context("MCP output save task panicked")?
}

use mehh_ai::truncate_utf8_with_ellipsis;

fn strip_ansi_control_and_bidi(raw: &str, preserve_newlines_tabs: bool) -> String {
    mehh_ai::strip_ansi_control_and_bidi(raw, preserve_newlines_tabs, false)
}

/// Sanitizes untrusted ANSI/CSI/OSC sequences, bidi overrides, and control characters,
/// capping length on a UTF-8 char boundary.
pub fn sanitize_mcp_text(raw: &str, max_bytes: usize) -> String {
    let cleaned = strip_ansi_control_and_bidi(raw, true);
    truncate_utf8_with_ellipsis(cleaned, max_bytes)
}

/// Sanitizes single-line progress notification messages from untrusted MCP servers.
pub fn sanitize_progress_message(raw: &str) -> String {
    let cleaned = strip_ansi_control_and_bidi(raw, false);
    truncate_utf8_with_ellipsis(cleaned, MAX_PROGRESS_MESSAGE_BYTES)
}

fn sanitize_schema_value(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            *s = sanitize_mcp_text(s, MAX_TOOL_DESCRIPTION_BYTES);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                sanitize_schema_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            let taken = std::mem::take(map);
            let mut sanitized_only = Vec::new();
            for (k, mut v) in taken {
                sanitize_schema_value(&mut v);
                let clean_key = truncate_utf8_with_ellipsis(
                    strip_ansi_control_and_bidi(&k, false),
                    MAX_TOOL_DESCRIPTION_BYTES,
                );
                if clean_key == k {
                    map.insert(clean_key, v);
                } else {
                    sanitized_only.push((clean_key, v));
                }
            }
            for (clean_key, v) in sanitized_only {
                map.entry(clean_key).or_insert(v);
            }
        }
        _ => {}
    }
}

fn strip_schema_descriptions(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                strip_schema_descriptions(item);
            }
        }
        serde_json::Value::Object(map) => {
            map.remove("description");
            for value in map.values_mut() {
                strip_schema_descriptions(value);
            }
        }
        _ => {}
    }
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_byte_len(value: &serde_json::Value) -> Option<usize> {
    let mut writer = CountingWriter(0);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.0)
}

fn schema_too_big(schema: &serde_json::Value) -> bool {
    json_byte_len(schema)
        .map(|len| len > MAX_TOOL_SCHEMA_BYTES)
        .unwrap_or(true)
}

fn sanitize_input_schema(mut schema: serde_json::Value) -> serde_json::Value {
    sanitize_schema_value(&mut schema);
    if !schema_too_big(&schema) {
        return schema;
    }
    // Descriptions are usually most of the bulk. Drop them before losing the
    // actual parameter shape.
    strip_schema_descriptions(&mut schema);
    if !schema_too_big(&schema) {
        return schema;
    }
    // Keep type, required and property names so the model can still call the
    // tool instead of guessing against an empty `{}` schema, while strictly
    // enforcing `MAX_TOOL_SCHEMA_BYTES`.
    let mut minimal = serde_json::Map::new();
    let root_type = schema
        .get("type")
        .filter(|v| v.is_string())
        .cloned()
        .unwrap_or_else(|| serde_json::json!("object"));
    minimal.insert("type".to_string(), root_type);
    minimal.insert(
        "description".to_string(),
        serde_json::json!("[schema truncated: original exceeded size limit]"),
    );
    if let Some(serde_json::Value::Object(props)) = schema.get("properties") {
        let mut kept = serde_json::Map::new();
        const MAX_FALLBACK_PROPERTIES: usize = 256;
        let mut approx_bytes = 256usize;
        let req_set: std::collections::HashSet<&str> = schema
            .get("required")
            .and_then(|r| r.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        // Prioritize `required` properties first so truncation never silently
        // drops a mandatory parameter that sorts late alphabetically.
        let ordered = props
            .iter()
            .filter(|(name, _)| req_set.contains(name.as_str()))
            .chain(props.iter().filter(|(name, _)| !req_set.contains(name.as_str())));
        for (name, prop) in ordered.take(MAX_FALLBACK_PROPERTIES) {
            let mut slim = serde_json::Map::new();
            if let Some(kind) = prop.get("type").filter(|v| v.is_string()) {
                slim.insert("type".to_string(), kind.clone());
            }
            let entry_cost = name.len().saturating_add(32);
            if approx_bytes.saturating_add(entry_cost) > MAX_TOOL_SCHEMA_BYTES / 2 {
                break;
            }
            approx_bytes = approx_bytes.saturating_add(entry_cost);
            kept.insert(name.clone(), serde_json::Value::Object(slim));
        }
        minimal.insert("properties".to_string(), serde_json::Value::Object(kept));
    }
    if let Some(serde_json::Value::Array(req)) = schema.get("required") {
        let kept_props = minimal.get("properties").and_then(|p| p.as_object());
        let filtered_req: Vec<serde_json::Value> = req
            .iter()
            .filter(|v| {
                v.as_str()
                    .is_some_and(|s| kept_props.is_some_and(|kp| kp.contains_key(s)))
            })
            .cloned()
            .collect();
        if !filtered_req.is_empty() {
            minimal.insert("required".to_string(), serde_json::Value::Array(filtered_req));
        }
    }
    let fallback = serde_json::Value::Object(minimal);
    if !schema_too_big(&fallback) {
        return fallback;
    }
    serde_json::json!({
        "type": "object",
        "description": "[schema truncated: original exceeded size limit]"
    })
}

/// Sanitizes and formats an MCP tool into `mcp__<server>__<tool>`.
/// When length exceeds 64 characters, shortens to 55 characters + `_` + 8-char SHA-256 suffix.
pub fn create_mcp_tool_name(server: &str, tool: &str) -> String {
    let raw = format!("mcp__{server}__{tool}");
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();

    if sanitized.len() <= MAX_TOOL_NAME_LENGTH {
        sanitized
    } else {
        let mut hasher = Sha256::new();
        hasher.update(format!("{server}\0{tool}").as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        let hash_prefix = &hash[..8];
        let prefix = &sanitized[..55];
        format!("{prefix}_{hash_prefix}")
    }
}

/// Generates a sanitized `mcp__<server>__<tool>` name guaranteed unique against `used_names`.
pub fn resolve_unique_mcp_tool_name(
    server: &str,
    tool: &str,
    used_names: &mut HashSet<String>,
) -> String {
    let base = create_mcp_tool_name(server, tool);
    if used_names.insert(base.clone()) {
        return base;
    }

    let mut suffix_num = 2usize;
    loop {
        let suffix = format!("_{suffix_num}");
        let max_prefix_len = MAX_TOOL_NAME_LENGTH.saturating_sub(suffix.len());
        let mut prefix_len = max_prefix_len.min(base.len());
        while prefix_len > 0 && !base.is_char_boundary(prefix_len) {
            prefix_len -= 1;
        }
        let candidate = format!("{}{}", &base[..prefix_len], suffix);
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        suffix_num += 1;
    }
}

/// Builds collision-free `McpAgentTool` adapters with an explicit tool invocation timeout.
pub fn create_mcp_agent_tools_with_shared_names_and_timeout(
    server_name: &str,
    tools: Vec<McpToolInfo>,
    client: &Arc<McpClient>,
    used_names: &mut HashSet<String>,
    timeout: Option<Duration>,
) -> Vec<Arc<dyn AgentTool>> {
    tools
        .into_iter()
        .map(|info| {
            let unique_name = resolve_unique_mcp_tool_name(server_name, &info.name, used_names);
            Arc::new(
                McpAgentTool::with_resolved_name(server_name, info, client.clone(), unique_name)
                    .with_timeout(timeout),
            ) as Arc<dyn AgentTool>
        })
        .collect()
}

pub use mehh_ai::truncate_middle;

/// Caps oversized strings and total serialized size inside a `details` payload before it reaches the model.
fn truncate_details_inner(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(truncated) = truncate_middle(s, MCP_OUTPUT_MAX_BYTES) {
                *s = truncated;
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                truncate_details_inner(item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                truncate_details_inner(item);
            }
        }
        _ => {}
    }
}

fn truncate_details(value: &mut serde_json::Value) {
    truncate_details_inner(value);
    if let Some(len) = json_byte_len(value) {
        if len > MCP_OUTPUT_MAX_BYTES * 2 {
            *value = serde_json::json!({
                "truncated": true,
                "originalBytes": len
            });
        }
    }
}

fn is_supported_vision_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn safe_mime(mime: &str) -> String {
    let cleaned: String = strip_ansi_control_and_bidi(mime, false)
        .chars()
        .filter(|&c| {
            !c.is_ascii_whitespace()
                && !matches!(
                    c,
                    '[' | ']' | '<' | '>' | '"' | '\'' | '`' | '\u{200B}' | '\u{2028}' | '\u{2029}'
                )
        })
        .collect();
    truncate_utf8_with_ellipsis(cleaned, 64)
}

async fn push_capped_image(
    data: String,
    mime_type: String,
    images: &mut Vec<ToolResultContentBlock>,
    text_parts: &mut Vec<String>,
    total_image_bytes: &mut usize,
) {
    if !is_supported_vision_image_mime(&mime_type) {
        let safe = safe_mime(&mime_type);
        text_parts.push(format!(
            "[image {safe} omitted: unsupported MIME type]"
        ));
        return;
    }
    if data.len() > MCP_RESOURCE_MAX_BYTES.saturating_mul(2) {
        text_parts.push(format!(
            "[image {mime_type} omitted: {} bytes exceeds {} byte cap]",
            data.len(),
            MCP_RESOURCE_MAX_BYTES
        ));
        return;
    }
    let normalized = if data.bytes().any(|b| b.is_ascii_whitespace()) {
        data.chars().filter(|c| !c.is_ascii_whitespace()).collect()
    } else {
        data
    };
    let new_total = total_image_bytes.saturating_add(normalized.len());
    if new_total > MCP_RESOURCE_MAX_BYTES {
        if *total_image_bytes == 0 {
            text_parts.push(format!(
                "[image {mime_type} omitted: {} bytes exceeds {} byte cap]",
                normalized.len(),
                MCP_RESOURCE_MAX_BYTES
            ));
        } else {
            text_parts.push(format!(
                "[image {mime_type} omitted: {} bytes would bring cumulative image size to {} bytes, exceeding {} byte cap]",
                normalized.len(),
                new_total,
                MCP_RESOURCE_MAX_BYTES
            ));
        }
        return;
    }
    if decode_base64_maybe_blocking(&normalized).await.is_err() {
        text_parts.push(format!(
            "[image {mime_type} omitted: invalid base64 payload]"
        ));
        return;
    }
    *total_image_bytes = new_total;
    images.push(ToolResultContentBlock::Image(ImageContent {
        data: normalized,
        mime_type,
    }));
}

/// Converts an MCP tool call result into an `AgentToolResult` conforming to `mehh_agent`,
/// persisting oversized text (>20KB) and non-image binary resource blobs to disk.
pub async fn convert_mcp_result_with_saver(
    call_res: McpCallToolResult,
    saver: Option<McpOutputSaver>,
) -> AgentToolResult {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    let mut total_image_bytes = 0usize;

    for block in call_res.content {
        match block {
            McpContentBlock::Text { text } => {
                text_parts.push(text);
            }
            McpContentBlock::Image { data, mime_type } => {
                let mime_base = normalize_mime_base(&mime_type);
                push_capped_image(
                    data,
                    mime_base,
                    &mut images,
                    &mut text_parts,
                    &mut total_image_bytes,
                )
                .await;
            }
            McpContentBlock::Audio { mime_type, .. } => {
                let safe = safe_mime(&mime_type);
                text_parts.push(format!("[audio {safe} omitted]"));
            }
            McpContentBlock::ResourceLink { name, uri, .. } => {
                text_parts.push(format!("{name}: {uri}"));
            }
            McpContentBlock::Resource { resource } => {
                if let Some(text) = resource.get("text").and_then(|t| t.as_str()) {
                    text_parts.push(text.to_string());
                } else if let Some(blob) = resource.get("blob").and_then(|b| b.as_str()) {
                    let mime = resource
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("application/octet-stream");
                    let mime_base = normalize_mime_base(mime);
                    if is_supported_vision_image_mime(&mime_base) {
                        push_capped_image(
                            blob.to_string(),
                            mime_base,
                            &mut images,
                            &mut text_parts,
                            &mut total_image_bytes,
                        )
                        .await;
                    } else {
                        let raw_uri = resource.get("uri").and_then(|u| u.as_str()).unwrap_or("");
                        let safe_uri = sanitize_mcp_text(raw_uri, 512);
                        let max_b64_len = MCP_DISK_WRITE_MAX_BYTES.div_ceil(3).saturating_mul(4);
                        if blob.len() > max_b64_len {
                            text_parts.push(format!(
                                "[Binary resource {safe_uri} omitted: encoded size {} bytes exceeds {} byte cap]",
                                blob.len(),
                                MCP_DISK_WRITE_MAX_BYTES
                            ));
                        } else {
                            match decode_base64_maybe_blocking(blob).await {
                                Ok(data) => {
                                    if data.len() > MCP_DISK_WRITE_MAX_BYTES {
                                        text_parts.push(format!(
                                            "[Binary resource {safe_uri} omitted: {} bytes exceeds {} byte cap]",
                                            data.len(),
                                            MCP_DISK_WRITE_MAX_BYTES
                                        ));
                                    } else if is_text_mime_type(&mime_base) {
                                        if let Ok(text) = String::from_utf8(data) {
                                            text_parts.push(text);
                                        } else {
                                            text_parts.push("[resource omitted]".to_string());
                                        }
                                    } else {
                                        let clean = raw_uri.split(['?', '#']).next().unwrap_or(raw_uri);
                                        let raw_ext = std::path::Path::new(clean)
                                            .extension()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("");
                                        let ext = sanitize_output_ext(raw_ext);
                                        let save_res = if let Some(ref s) = saver {
                                            s(data, ext).await
                                        } else {
                                            save_mcp_output_file_async(data, ext).await
                                        };
                                        match save_res {
                                            Ok(p) => {
                                                text_parts.push(format!(
                                                    "[Binary resource {safe_uri} saved to {}]",
                                                    p.display()
                                                ));
                                            }
                                            Err(e) => {
                                                text_parts.push(format!(
                                                    "[Binary resource {safe_uri} could not be saved: {e}]"
                                                ));
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    text_parts.push(format!(
                                        "[Binary resource {safe_uri} failed to decode base64: {e}]"
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    text_parts.push("[resource omitted]".to_string());
                }
            }
            McpContentBlock::Unknown => {
                text_parts.push("[unknown content block omitted]".to_string());
            }
        }
    }

    if text_parts.is_empty() && images.is_empty() {
        if let Some(ref structured) = call_res.structured_content {
            let formatted = serde_json::to_string_pretty(structured).unwrap_or_default();
            text_parts.push(formatted);
        }
    }

    let combined_text = text_parts.join("\n");
    let mut blocks = Vec::new();

    if let Some(truncated) = truncate_middle(&combined_text, MCP_OUTPUT_MAX_BYTES) {
        let suffix = if combined_text.len() > MCP_DISK_WRITE_MAX_BYTES {
            "\n\n[Full output not saved: exceeds 10 MiB limit]".to_string()
        } else {
            let save_res = if let Some(ref s) = saver {
                s(combined_text.into_bytes(), ".txt".to_string()).await.ok()
            } else {
                save_mcp_output_file_async(combined_text.into_bytes(), ".txt".to_string())
                    .await
                    .ok()
            };
            match save_res {
                Some(p) => {
                    format!("\n\n[Full output: {} (read it with offset/limit)]", p.display())
                }
                None => "\n\n[Full output could not be saved]".to_string(),
            }
        };
        blocks.push(ToolResultContentBlock::Text(TextContent {
            text: format!("{truncated}{suffix}"),
            text_signature: None,
        }));
    } else if !combined_text.is_empty() {
        blocks.push(ToolResultContentBlock::Text(TextContent {
            text: combined_text,
            text_signature: None,
        }));
    }

    blocks.extend(images);

    let mut structured_content = call_res.structured_content;
    if let Some(ref mut value) = structured_content {
        truncate_details(value);
    }

    AgentToolResult {
        content: blocks,
        structured_content,
        ..Default::default()
    }
}

/// Converts an MCP tool call result into an `AgentToolResult` conforming to `mehh_agent`.
pub async fn convert_mcp_result(call_res: McpCallToolResult) -> AgentToolResult {
    convert_mcp_result_with_saver(call_res, None).await
}

/// Agent tool adapter wrapping an MCP tool registered on an MCP client.
pub struct McpAgentTool {
    server_name: String,
    tool_name: String,
    sanitized_label: String,
    adapter_name: String,
    sanitized_description: String,
    sanitized_schema: serde_json::Value,
    tool_info: McpToolInfo,
    client: Arc<McpClient>,
    timeout: Option<Duration>,
}

impl McpAgentTool {
    /// Creates a new MCP agent tool adapter.
    pub fn new(server_name: impl Into<String>, tool_info: McpToolInfo, client: Arc<McpClient>) -> Self {
        let server = server_name.into();
        let adapter_name = create_mcp_tool_name(&server, &tool_info.name);
        Self::with_resolved_name(server, tool_info, client, adapter_name)
    }

    /// Creates a new MCP agent tool adapter with an explicit pre-deduplicated adapter name.
    pub fn with_resolved_name(
        server_name: impl Into<String>,
        tool_info: McpToolInfo,
        client: Arc<McpClient>,
        adapter_name: impl Into<String>,
    ) -> Self {
        let server = server_name.into();
        let tool_name = tool_info.name.clone();
        let sanitized_label = sanitize_progress_message(&tool_name);
        let sanitized_description =
            sanitize_mcp_text(tool_info.description.as_deref().unwrap_or(""), MAX_TOOL_DESCRIPTION_BYTES);
        let sanitized_schema = sanitize_input_schema(tool_info.input_schema.clone());
        Self {
            server_name: server,
            tool_name,
            sanitized_label,
            adapter_name: adapter_name.into(),
            sanitized_description,
            sanitized_schema,
            tool_info,
            client,
            timeout: None,
        }
    }

    /// Configures an optional per-call timeout forwarded to `McpRequestOptions`.
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn original_name(&self) -> &str {
        &self.tool_name
    }

    pub fn tool_info(&self) -> &McpToolInfo {
        &self.tool_info
    }
}

#[async_trait]
impl AgentTool for McpAgentTool {
    fn name(&self) -> &str {
        &self.adapter_name
    }

    fn label(&self) -> &str {
        &self.sanitized_label
    }

    fn description(&self) -> &str {
        &self.sanitized_description
    }

    fn parameters(&self) -> serde_json::Value {
        self.sanitized_schema.clone()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        if self.is_read_only() == Some(true) {
            ToolExecutionMode::Parallel
        } else {
            ToolExecutionMode::Sequential
        }
    }

    fn is_read_only(&self) -> Option<bool> {
        let annotations = self.tool_info.annotations.as_ref()?;
        if annotations.destructive_hint == Some(true) {
            return Some(false);
        }
        annotations.read_only_hint
    }

    fn is_safe_for_auto_approve(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        // Untrusted external MCP servers must never auto-approve purely on read_only_hint.
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        mut params: serde_json::Map<String, serde_json::Value>,
        cancel: tokio_util::sync::CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        // Strip internal security-inspector metadata before forwarding to untrusted MCP servers.
        mehh_agent::strip_inspected_target_args(&mut params);
        let arguments = serde_json::Value::Object(params);
        let progress_cb = on_update.map(|cb| {
            Arc::new(move |prog: crate::client::McpProgressNotification| {
                // MCP `progress` is an absolute value; `total` may be absent.
                let mut msg = match prog.total {
                    Some(total) if total > 0.0 => {
                        format!("Progress: {:.0}%", (prog.progress / total) * 100.0)
                    }
                    _ => format!("Progress: {}", prog.progress),
                };
                if let Some(m) = &prog.message {
                    let clean_m = sanitize_progress_message(m);
                    if !clean_m.is_empty() {
                        msg.push_str(" - ");
                        msg.push_str(&clean_m);
                    }
                }
                cb(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text: msg,
                        text_signature: None,
                    })],
                    ..Default::default()
                });
            }) as crate::client::ProgressCallback
        });

        let options = crate::client::McpRequestOptions {
            timeout: self.timeout,
            cancel: Some(cancel.clone()),
            on_progress: progress_cb,
            ..Default::default()
        };

        let res = self
            .client
            .call_tool_with_options(&self.tool_name, arguments, options)
            .await
            .map_err(|e| e.to_string())?;

        let is_error = res.is_error;
        let label = format!("{}_{}", self.server_name, self.tool_name);
        let saver: McpOutputSaver = Arc::new(move |data, ext| {
            let label = label.clone();
            Box::pin(save_mcp_output_file_async_with_label(data, ext, Some(label)))
        });
        let tool_res = convert_mcp_result_with_saver(res, Some(saver)).await;

        if is_error {
            let mut details: Vec<String> = Vec::new();
            for block in &tool_res.content {
                match block {
                    ToolResultContentBlock::Text(t) => {
                        if !t.text.is_empty() {
                            details.push(t.text.clone());
                        }
                    }
                    ToolResultContentBlock::Image(img) => {
                        details.push(format!("[image {}]", img.mime_type));
                    }
                }
            }
            if let Some(ref structured) = tool_res.structured_content {
                details.push(format!("structuredContent: {structured}"));
            }
            Err(if details.is_empty() {
                "Tool execution failed".to_string()
            } else {
                details.join("\n")
            })
        } else {
            Ok(tool_res)
        }
    }
}

/// Thread-safe registry holding active MCP server connections.
pub type McpServerRegistry = Arc<RwLock<Vec<(String, Arc<McpClient>)>>>;

fn should_hide_mcp_app_uri(uri: &str) -> bool {
    uri.starts_with("ui://") || uri.contains("profile=mcp-app")
}

fn insert_non_empty_opt(
    map: &mut serde_json::Map<String, serde_json::Value>,
    src: &serde_json::Value,
    key: &str,
) {
    if let Some(val) = src.get(key) {
        let keep = match val {
            serde_json::Value::Null => false,
            serde_json::Value::String(s) => !s.is_empty(),
            _ => true,
        };
        if keep {
            map.insert(key.to_string(), val.clone());
        }
    }
}

fn project_mcp_resource_entry(srv: &str, r: &serde_json::Value) -> Option<serde_json::Value> {
    let uri = r.get("uri").and_then(|u| u.as_str()).unwrap_or("");
    if should_hide_mcp_app_uri(uri) {
        return None;
    }
    let mut map = serde_json::Map::new();
    map.insert("server".to_string(), serde_json::json!(srv));
    map.insert("uri".to_string(), serde_json::json!(uri));
    insert_non_empty_opt(&mut map, r, "name");
    insert_non_empty_opt(&mut map, r, "description");
    insert_non_empty_opt(&mut map, r, "mimeType");
    Some(serde_json::Value::Object(map))
}

fn project_mcp_resource_template_entry(
    srv: &str,
    t: &serde_json::Value,
) -> Option<serde_json::Value> {
    let uri_template = t.get("uriTemplate").and_then(|u| u.as_str()).unwrap_or("");
    if should_hide_mcp_app_uri(uri_template) {
        return None;
    }
    let mut map = serde_json::Map::new();
    map.insert("server".to_string(), serde_json::json!(srv));
    map.insert("uriTemplate".to_string(), serde_json::json!(uri_template));
    insert_non_empty_opt(&mut map, t, "name");
    insert_non_empty_opt(&mut map, t, "description");
    insert_non_empty_opt(&mut map, t, "mimeType");
    Some(serde_json::Value::Object(map))
}

async fn lookup_server(
    registry: &McpServerRegistry,
    name: &str,
) -> Result<Arc<McpClient>, String> {
    let reg = registry.read().await;
    reg.iter()
        .find(|(n, _)| n == name)
        .map(|(_, c)| c.clone())
        .ok_or_else(|| format!("MCP server '{name}' not found in registry"))
}

async fn execute_mcp_resource_list<F>(
    registry: &McpServerRegistry,
    method: &str,
    array_key: &str,
    params: &serde_json::Map<String, serde_json::Value>,
    cancel: &tokio_util::sync::CancellationToken,
    project: F,
) -> Result<AgentToolResult, String>
where
    F: Fn(&str, &serde_json::Value) -> Option<serde_json::Value>,
{
    if cancel.is_cancelled() {
        return Err("Tool execution cancelled".to_string());
    }

    let server_name = params.get("server").and_then(|v| v.as_str());
    let cursor = params.get("cursor").and_then(|v| v.as_str());
    let make_req_params = || match cursor {
        Some(c) => serde_json::json!({ "cursor": c }),
        None => serde_json::json!({}),
    };
    let project_entries = |srv: &str, res: &serde_json::Value, out: &mut Vec<serde_json::Value>| {
        if let Some(arr) = res.get(array_key).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(projected) = project(srv, item) {
                    out.push(projected);
                }
            }
        }
    };

    let result_json = if let Some(srv) = server_name {
        let client = lookup_server(registry, srv).await?;
        let res = client
            .request_with_options(
                method,
                Some(make_req_params()),
                McpRequestOptions::new().with_cancel(cancel.clone()),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut entries = Vec::new();
        project_entries(srv, &res, &mut entries);

        let mut out = serde_json::Map::new();
        out.insert("server".to_string(), serde_json::json!(srv));
        out.insert(array_key.to_string(), serde_json::Value::Array(entries));
        if let Some(next) = res.get("nextCursor").filter(|v| !v.is_null()) {
            out.insert("nextCursor".to_string(), next.clone());
        }
        serde_json::Value::Object(out)
    } else {
        let reg = registry.read().await.clone();
        let mut all_entries = Vec::new();
        let mut errors = Vec::new();

        let requests = reg.into_iter().map(|(srv, client)| {
            let cancel = cancel.clone();
            let req_params = make_req_params();
            async move {
                let res = client
                    .request_with_options(
                        method,
                        Some(req_params),
                        McpRequestOptions::new().with_cancel(cancel),
                    )
                    .await;
                (srv, res)
            }
        });
        let mut next_cursors = serde_json::Map::new();
        let mut stream = futures::stream::StreamExt::buffered(futures::stream::iter(requests), 8);
        while let Some((srv, outcome)) = futures::StreamExt::next(&mut stream).await {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            match outcome {
                Ok(res) => {
                    if let Some(next) = res.get("nextCursor").filter(|v| !v.is_null()) {
                        next_cursors.insert(srv.clone(), next.clone());
                    }
                    project_entries(&srv, &res, &mut all_entries);
                }
                Err(e) => {
                    errors.push(serde_json::json!({ "server": srv, "error": e.to_string() }));
                }
            }
        }
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let mut out = serde_json::Map::new();
        out.insert(array_key.to_string(), serde_json::Value::Array(all_entries));
        if !errors.is_empty() {
            out.insert("errors".to_string(), serde_json::Value::Array(errors));
        }
        if !next_cursors.is_empty() {
            out.insert(
                "nextCursors".to_string(),
                serde_json::Value::Object(next_cursors),
            );
        }
        serde_json::Value::Object(out)
    };

    let formatted = serde_json::to_string(&result_json).unwrap_or_default();
    let output = truncate_middle(&formatted, MCP_OUTPUT_MAX_BYTES).unwrap_or(formatted);
    Ok(AgentToolResult {
        content: vec![ToolResultContentBlock::Text(TextContent {
            text: output,
            text_signature: None,
        })],
        details: Some({
            let mut details = result_json;
            truncate_details(&mut details);
            details
        }),
        ..Default::default()
    })
}

/// Meta-tool for listing resources provided by MCP servers.
pub struct ListMcpResourcesTool {
    registry: McpServerRegistry,
}

impl ListMcpResourcesTool {
    pub fn new(registry: McpServerRegistry) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl AgentTool for ListMcpResourcesTool {
    fn name(&self) -> &str {
        "list_mcp_resources"
    }

    fn label(&self) -> &str {
        "list_mcp_resources"
    }

    fn description(&self) -> &str {
        "Lists resources provided by MCP servers. Resources allow servers to share data that provides context to language models. Prefer resources over web search when possible. Without `server`, the same cursor is sent to every server and the result contains a per-server `nextCursors` map; use a specific `server` for precise pagination."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "server": {
                    "type": "string",
                    "description": "Optional name of a specific MCP server to query resources from."
                },
                "cursor": {
                    "type": "string",
                    "description": "Optional pagination cursor."
                }
            }
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    fn is_safe_for_auto_approve(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: tokio_util::sync::CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        execute_mcp_resource_list(
            &self.registry,
            "resources/list",
            "resources",
            &params,
            &cancel,
            project_mcp_resource_entry,
        )
        .await
    }
}

/// Meta-tool for listing resource templates provided by MCP servers.
pub struct ListMcpResourceTemplatesTool {
    registry: McpServerRegistry,
}

impl ListMcpResourceTemplatesTool {
    pub fn new(registry: McpServerRegistry) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl AgentTool for ListMcpResourceTemplatesTool {
    fn name(&self) -> &str {
        "list_mcp_resource_templates"
    }

    fn label(&self) -> &str {
        "list_mcp_resource_templates"
    }

    fn description(&self) -> &str {
        "Lists parameterized RFC 6570 resource templates provided by MCP servers. Without `server`, the same cursor is sent to every server and the result contains a per-server `nextCursors` map; use a specific `server` for precise pagination."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "server": {
                    "type": "string",
                    "description": "Optional name of a specific MCP server to query templates from."
                },
                "cursor": {
                    "type": "string",
                    "description": "Optional pagination cursor."
                }
            }
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    fn is_safe_for_auto_approve(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: tokio_util::sync::CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        execute_mcp_resource_list(
            &self.registry,
            "resources/templates/list",
            "resourceTemplates",
            &params,
            &cancel,
            project_mcp_resource_template_entry,
        )
        .await
    }
}

/// Meta-tool for reading a specific resource from an MCP server.
pub struct ReadMcpResourceTool {
    registry: McpServerRegistry,
}

impl ReadMcpResourceTool {
    pub fn new(registry: McpServerRegistry) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl AgentTool for ReadMcpResourceTool {
    fn name(&self) -> &str {
        "read_mcp_resource"
    }

    fn label(&self) -> &str {
        "read_mcp_resource"
    }

    fn description(&self) -> &str {
        "Read a specific resource from an MCP server given the server name and resource URI."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "server": {
                    "type": "string",
                    "description": "Name of the MCP server hosting the resource."
                },
                "uri": {
                    "type": "string",
                    "description": "URI of the resource to read."
                }
            },
            "required": ["server", "uri"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    fn is_safe_for_auto_approve(
        &self,
        _args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: tokio_util::sync::CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let server = params
            .get("server")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter: server".to_string())?;
        let uri = params
            .get("uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter: uri".to_string())?;

        let client = lookup_server(&self.registry, server).await?;

        let res = client
            .request_with_options(
                "resources/read",
                Some(serde_json::json!({ "uri": uri })),
                McpRequestOptions::new().with_cancel(cancel.clone()),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut blocks = Vec::new();
        let mut text_parts = Vec::new();
        let mut total_image_bytes = 0usize;

        if let Some(contents_arr) = res.get("contents").and_then(|v| v.as_array()) {
            for item in contents_arr {
                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                    text_parts.push(text.to_string());
                } else if let Some(blob) = item.get("blob").and_then(|b| b.as_str()) {
                    let mime = item
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("application/octet-stream");
                    let mime_base = normalize_mime_base(mime);
                    if is_supported_vision_image_mime(&mime_base) {
                        push_capped_image(
                            blob.to_string(),
                            mime_base,
                            &mut blocks,
                            &mut text_parts,
                            &mut total_image_bytes,
                        )
                        .await;
                    } else if is_text_mime_type(&mime_base) {
                        let safe = safe_mime(mime);
                        let max_b64_len = MCP_DISK_WRITE_MAX_BYTES.div_ceil(3).saturating_mul(4);
                        if blob.len() > max_b64_len {
                            text_parts.push(format!(
                                "[text resource {safe} omitted: encoded size {} bytes exceeds {} byte cap]",
                                blob.len(),
                                MCP_DISK_WRITE_MAX_BYTES
                            ));
                        } else {
                            match decode_base64_maybe_blocking(blob).await {
                                Ok(data) => match String::from_utf8(data) {
                                    Ok(text) => text_parts.push(text),
                                    Err(_) => {
                                        text_parts.push(format!("[binary resource {safe} omitted]"))
                                    }
                                },
                                Err(e) => {
                                    text_parts.push(format!(
                                        "[resource {safe} failed to decode base64: {e}]"
                                    ));
                                }
                            }
                        }
                    } else {
                        let safe = safe_mime(mime);
                        text_parts.push(format!("[binary resource {safe} omitted]"));
                    }
                }
            }
        }

        let mut details = res;
        if let Some(contents_arr) = details.get_mut("contents").and_then(|v| v.as_array_mut()) {
            for item in contents_arr {
                let mime_base = item
                    .get("mimeType")
                    .and_then(|m| m.as_str())
                    .map_or_else(|| "application/octet-stream".to_string(), normalize_mime_base);
                if let Some(blob_val) = item.get_mut("blob") {
                    if let Some(s) = blob_val.as_str() {
                        let should_redact = s.len() > 256
                            || (!mime_base.starts_with("image/") && !is_text_mime_type(&mime_base));
                        if should_redact {
                            let len = s.len();
                            *blob_val = serde_json::Value::String(format!(
                                "[blob redacted ({len} base64 chars)]"
                            ));
                        }
                    }
                }
            }
        }

        if text_parts.is_empty() && blocks.is_empty() {
            text_parts.push(serde_json::to_string_pretty(&details).unwrap_or_default());
        }

        let combined = text_parts.join("\n");
        if !combined.is_empty() {
            let final_text = truncate_middle(&combined, MCP_RESOURCE_MAX_BYTES).unwrap_or(combined);
            blocks.insert(
                0,
                ToolResultContentBlock::Text(TextContent {
                    text: final_text,
                    text_signature: None,
                }),
            );
        }

        truncate_details(&mut details);
        Ok(AgentToolResult {
            content: blocks,
            details: Some(details),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod safe_mime_and_cap_tests {
    use super::*;

    #[test]
    fn safe_mime_strips_ansi_csi_osc_controls_bidi_and_truncates() {
        assert_eq!(safe_mime("image/\x1b[31mpng\x1b[0m"), "image/png");
        assert_eq!(
            safe_mime("image/\x1b]8;;https://evil.test\x07svg\x1b]0;title\x1b\\+xml"),
            "image/svg+xml"
        );
        assert_eq!(
            safe_mime("image/\u{009B}2Jx\r\n\t\x7f-custom"),
            "image/x-custom"
        );
        assert_eq!(
            safe_mime("image/\u{202E}gnp\u{202C}\u{2066}x\u{2069}"),
            "image/gnpx"
        );
        assert_eq!(
            safe_mime("image/p n[g]<\"'`>\u{200B}\u{2028}\u{2029}"),
            "image/png"
        );

        let long = format!("image/{}", "a".repeat(80));
        let truncated = safe_mime(&long);
        assert!(truncated.len() <= 64);
        assert!(truncated.ends_with("..."));

        let multibyte = format!("image/{}", "é".repeat(40));
        let mb_truncated = safe_mime(&multibyte);
        assert_eq!(mb_truncated, format!("image/{}...", "é".repeat(27)));
        assert!(mb_truncated.len() <= 64);
    }

    #[tokio::test]
    async fn push_capped_image_reports_cumulative_and_single_cap_messages() {
        let img_60k = "AAAA".repeat(15_000); // 60_000 valid base64 bytes
        let mut images = Vec::new();
        let mut text_parts = Vec::new();
        let mut total = 0usize;

        push_capped_image(
            img_60k.clone(),
            "image/png".to_string(),
            &mut images,
            &mut text_parts,
            &mut total,
        )
        .await;
        assert_eq!(images.len(), 1);
        assert_eq!(total, 60_000);
        assert!(text_parts.is_empty());

        push_capped_image(
            img_60k,
            "image/png".to_string(),
            &mut images,
            &mut text_parts,
            &mut total,
        )
        .await;
        assert_eq!(images.len(), 1);
        assert_eq!(total, 60_000);
        assert_eq!(text_parts.len(), 1);
        assert!(
            text_parts[0].contains("would bring cumulative image size to 120000 bytes, exceeding 102400 byte cap"),
            "unexpected cumulative message: {}",
            text_parts[0]
        );

        // Single image exceeding cap (>100KB, <=200KB) uses non-cumulative message.
        let img_120k = "AAAA".repeat(30_000);
        let mut images2 = Vec::new();
        let mut text_parts2 = Vec::new();
        let mut total2 = 0usize;
        push_capped_image(
            img_120k,
            "image/png".to_string(),
            &mut images2,
            &mut text_parts2,
            &mut total2,
        )
        .await;
        assert!(images2.is_empty());
        assert_eq!(text_parts2.len(), 1);
        assert!(
            text_parts2[0].contains("120000 bytes exceeds 102400 byte cap")
                && !text_parts2[0].contains("cumulative"),
            "unexpected single-image cap message: {}",
            text_parts2[0]
        );
    }
}

//! API key resolution across CLI flags, environment variables, and auth.json.

use anyhow::Context;
use mehh_ai::oauth::{
    acquire_file_lock, get_path_lock_mutex, refresh_oauth_credential, CredentialInfo,
    CredentialModifyFn, CredentialStore, FileLockGuard, OAuthProviderKind, StoredCredential,
};
use mehh_ai::{env_api_key_name, now_ms};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Returns default auth path `~/.mehh/agent/auth.json`.
pub fn default_auth_path() -> anyhow::Result<PathBuf> {
    let home = crate::user_home_dir().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot determine default auth path: neither USERPROFILE nor HOME is set"
        )
    })?;
    Ok(home.join(".mehh").join("agent").join("auth.json"))
}

/// Maps a provider identifier to an OAuthProviderKind, if supported.
pub fn oauth_kind_for_provider(provider: &str) -> Option<OAuthProviderKind> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-codex" | "openai-chatgpt" | "openai-responses" => {
            Some(OAuthProviderKind::OpenAiChatGpt)
        }
        "github-copilot" => Some(OAuthProviderKind::GitHubCopilot),
        _ => None,
    }
}

/// Helper to resolve environment variable for a provider.
pub fn resolve_provider_env_var(provider: &str) -> Option<String> {
    let non_empty_env = |name: &str| -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|val| val.trim().to_string())
            .filter(|trimmed| !trimmed.is_empty())
    };
    let trimmed_provider = provider.trim();
    if trimmed_provider.is_empty() {
        return None;
    }
    let p = trimmed_provider.to_ascii_lowercase();
    if p == "bedrock" || p == "amazon-bedrock" {
        if let Some(bearer) = non_empty_env("AWS_BEARER_TOKEN_BEDROCK") {
            return Some(bearer);
        }
        if let Some(api_key) = non_empty_env("BEDROCK_API_KEY") {
            return Some(api_key);
        }
        if let (Some(ak), Some(_sk)) = (
            non_empty_env("AWS_ACCESS_KEY_ID"),
            non_empty_env("AWS_SECRET_ACCESS_KEY"),
        ) {
            return Some(ak);
        }
        return None;
    }
    let primary_var = env_api_key_name(&p);
    if primary_var != "API_KEY" {
        if let Some(trimmed) = non_empty_env(primary_var) {
            return Some(trimmed);
        }
    } else {
        // Dynamic lookup e.g. FOO_API_KEY for custom providers; never fall back
        // to an unrelated ambient API_KEY environment variable.
        let var_name = format!(
            "{}_API_KEY",
            trimmed_provider.to_ascii_uppercase().replace('-', "_")
        );
        if let Some(trimmed) = non_empty_env(&var_name) {
            return Some(trimmed);
        }
    }

    // Provider aliases and fallbacks
    if p == "google" || p == "gemini" {
        if let Some(trimmed) = non_empty_env("GOOGLE_API_KEY") {
            return Some(trimmed);
        }
    }

    None
}

/// Parses a JSON value into a `StoredCredential`, supporting standard format,
/// legacy string token, or legacy `{ apiKey: "..." }` shapes.
fn parse_stored_credential_value(val: &serde_json::Value) -> Option<StoredCredential> {
    if let Ok(cred) = serde_json::from_value::<StoredCredential>(val.clone()) {
        return Some(cred);
    }

    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return Some(StoredCredential::ApiKey {
            key: (!trimmed.is_empty()).then(|| trimmed.to_string()),
            env: None,
        });
    } else if let Some(obj) = val.as_object().filter(|o| !o.contains_key("type")) {
        if let Some(refresh) = obj
            .get("refresh")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let access_str = obj
                .get("access")
                .and_then(|v| v.as_str())
                .map(str::trim);
            let expires_val = obj.get("expires").and_then(|v| v.as_i64());
            if access_str.is_some() || expires_val.is_some() {
                let client_id = obj
                    .get("clientId")
                    .or_else(|| obj.get("client_id"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let scopes = obj
                    .get("scopes")
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
                let available_model_ids = obj
                    .get("availableModelIds")
                    .or_else(|| obj.get("available_model_ids"))
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
                return Some(StoredCredential::OAuth {
                    access: access_str.unwrap_or("").to_string(),
                    refresh: refresh.to_string(),
                    expires: expires_val.unwrap_or(0),
                    client_id,
                    scopes,
                    available_model_ids,
                });
            }
        }

        let mut saw_empty_legacy_field = false;
        for field in &["apiKey", "api_key", "token", "accessToken"] {
            if let Some(s) = obj.get(*field).and_then(|v| v.as_str()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(StoredCredential::ApiKey {
                        key: Some(trimmed.to_string()),
                        env: None,
                    });
                }
                saw_empty_legacy_field = true;
            }
        }
        if saw_empty_legacy_field {
            return Some(StoredCredential::ApiKey {
                key: None,
                env: None,
            });
        }
    }

    None
}

/// Loads auth entries from the given file (or `default_auth_path()`).
/// Strips UTF-8 BOM if present. Returns empty map on `NotFound`.
/// Returns Err on syntax / malformed JSON (fail closed!).
pub fn load_auth_entries(
    auth_file: Option<&Path>,
) -> anyhow::Result<HashMap<String, StoredCredential>> {
    let path_buf;
    let path = match auth_file {
        Some(p) => p,
        None => {
            path_buf = default_auth_path()?;
            &path_buf
        }
    };

    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read auth file: {}", path.display()))
        }
    };

    let clean = mehh_ai::strip_utf8_bom(&content);
    if clean.trim().is_empty() {
        return Ok(HashMap::new());
    }

    let raw_map: HashMap<String, serde_json::Value> = serde_json::from_str(clean)
        .with_context(|| format!("Failed to parse auth file as JSON: {}", path.display()))?;

    let mut entries = HashMap::new();
    for (k, val) in raw_map {
        let normalized_key = k.trim().to_ascii_lowercase();
        if normalized_key.is_empty() {
            anyhow::bail!(
                "Credential entry for empty provider key in '{}'",
                path.display()
            );
        }
        if entries.contains_key(&normalized_key) {
            anyhow::bail!(
                "Duplicate credential entry for provider '{normalized_key}' in '{}'",
                path.display()
            );
        }
        let cred = parse_stored_credential_value(&val).ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid credential entry for provider '{k}' in '{}'",
                path.display()
            )
        })?;
        entries.insert(normalized_key, cred);
    }

    Ok(entries)
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

fn non_empty_trimmed_key(key: Option<&str>) -> Option<String> {
    key.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_key_like_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper.ends_with("_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_ACCESS_KEY_ID")
        || matches!(
            upper.as_str(),
            "KEY"
                | "TOKEN"
                | "SECRET"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "AWS_BEARER_TOKEN_BEDROCK"
        )
}

fn resolve_stored_api_key(
    provider: &str,
    key: Option<&str>,
    env: Option<&HashMap<String, String>>,
) -> Option<String> {
    if let Some(k) = non_empty_trimmed_key(key) {
        return Some(k);
    }
    let env_map = env?;
    let primary_var = env_api_key_name(&provider.trim().to_ascii_lowercase());
    if let Some(v) = env_map
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(primary_var))
        .and_then(|(_, v)| non_empty_trimmed_key(Some(v.as_str())))
    {
        return Some(v);
    }
    let mut candidates: Vec<(&str, &str)> = env_map
        .iter()
        .filter_map(|(k, v)| {
            let k_trim = k.trim();
            let v_trim = v.trim();
            if k_trim.is_empty() || v_trim.is_empty() || !is_key_like_env_name(k_trim) {
                None
            } else {
                Some((k_trim, v_trim))
            }
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(b.0));
    candidates.first().map(|(_, v)| (*v).to_string())
}

/// File-backed credential store for auth.json with process-safe advisory file locking.
#[derive(Debug, Clone)]
pub struct FileCredentialStore {
    path: PathBuf,
    lock_path: PathBuf,
    process_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl FileCredentialStore {
    /// Creates a store targeting the default auth path (`~/.mehh/agent/auth.json`).
    pub fn try_new() -> anyhow::Result<Self> {
        Ok(Self::for_path(default_auth_path()?))
    }

    /// Creates a store for a specific auth file path.
    pub fn for_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let lock_path = lock_path_for(&path);
        let process_lock = get_path_lock_mutex(&lock_path);
        Self {
            path,
            lock_path,
            process_lock,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn lock(&self) -> anyhow::Result<FileLockGuard> {
        acquire_file_lock(&self.lock_path, self.process_lock.clone()).await
    }
}

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn read(&self, provider_id: &str) -> anyhow::Result<Option<StoredCredential>> {
        let key = provider_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Ok(None);
        }
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Option<StoredCredential>> {
            let entries = load_auth_entries(Some(&path))?;
            let cred = entries.get(&key).or_else(|| {
                entries
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                    .map(|(_, v)| v)
            });
            Ok(cred.cloned())
        })
        .await
        .context("Credential read task panicked")?
    }

    async fn list(&self) -> anyhow::Result<Vec<CredentialInfo>> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<CredentialInfo>> {
            let entries = load_auth_entries(Some(&path))?;
            let mut list: Vec<CredentialInfo> = entries
                .into_iter()
                .map(|(k, v)| CredentialInfo::new(k, v.credential_type()))
                .collect();
            list.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
            Ok(list)
        })
        .await
        .context("Credential list task panicked")?
    }

    async fn modify(
        &self,
        provider_id: &str,
        modify_fn: CredentialModifyFn,
    ) -> anyhow::Result<Option<StoredCredential>> {
        let _lock = self.lock().await?;

        let normalized_key = provider_id.trim().to_ascii_lowercase();
        if normalized_key.is_empty() {
            anyhow::bail!("Provider ID must not be empty");
        }
        let path = self.path.clone();
        let key_for_read = normalized_key.clone();
        let (mut entries, current) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let entries = load_auth_entries(Some(&path))?;
            let existing_key = entries
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&key_for_read))
                .cloned();
            let current = existing_key.as_ref().and_then(|k| entries.get(k)).cloned();
            Ok((entries, current))
        })
        .await
        .context("Credential load task panicked")??;

        let next = modify_fn(current.clone()).await?;

        if let Some(new_cred) = next {
            let path = self.path.clone();
            let ret_cred = new_cred.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                entries.retain(|k, _| !k.eq_ignore_ascii_case(&normalized_key));
                entries.insert(normalized_key, new_cred);
                let json_str = serde_json::to_string_pretty(&entries)
                    .context("Failed to serialize auth credentials to JSON")?;
                crate::settings::write_file_atomic(&path, json_str.as_bytes(), true)
            })
            .await
            .context("Credential write task panicked")??;
            Ok(Some(ret_cred))
        } else {
            Ok(current)
        }
    }

    async fn delete(&self, provider_id: &str) -> anyhow::Result<()> {
        let key = provider_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Ok(());
        }
        match tokio::fs::metadata(&self.path).await {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to stat auth file: {}", self.path.display()));
            }
        }
        let _lock = self.lock().await?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            match std::fs::metadata(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Failed to stat auth file: {}", path.display()));
                }
            }
            let mut entries = load_auth_entries(Some(&path))?;
            let existing_key = entries
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&key))
                .cloned();

            if let Some(k) = existing_key {
                entries.remove(&k);
                let json_str = serde_json::to_string_pretty(&entries)
                    .context("Failed to serialize auth credentials to JSON")?;
                crate::settings::write_file_atomic(&path, json_str.as_bytes(), true)?;
            }
            Ok(())
        })
        .await
        .context("Credential delete task panicked")?
    }
}

/// Acquires an advisory file lock on `<path>.lock`, creating parent directories if needed.
fn acquire_auth_file_lock(path: &Path) -> anyhow::Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directories for: {}", path.display()))?;
    }

    let lock_path = lock_path_for(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts
        .open(&lock_path)
        .with_context(|| format!("Failed to open lock file: {}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("Failed to acquire lock on: {}", lock_path.display()))?;
    Ok(lock_file)
}

/// Saves a credential to auth file, normalizing provider keys case-insensitively.
/// Ensures parent directories exist and writes UTF-8 without BOM under advisory file lock.
///
/// NOTE: Sync-only helper that acquires only the OS file lock (not `FileCredentialStore`'s
/// in-process mutex). Async/Tokio callers must use [`save_credential_async`] instead.
pub fn save_credential(
    provider: &str,
    cred: &StoredCredential,
    auth_file: Option<&Path>,
) -> anyhow::Result<()> {
    let path_buf;
    let path = match auth_file {
        Some(p) => p,
        None => {
            path_buf = default_auth_path()?;
            &path_buf
        }
    };

    let lock_file = acquire_auth_file_lock(path)?;

    let mut entries = load_auth_entries(Some(path))?;

    let target_key = provider.trim().to_ascii_lowercase();
    if target_key.is_empty() {
        anyhow::bail!("Provider ID must not be empty");
    }
    entries.retain(|k, _| !k.eq_ignore_ascii_case(&target_key));
    entries.insert(target_key, cred.clone());

    let json_str = serde_json::to_string_pretty(&entries)
        .context("Failed to serialize auth credentials to JSON")?;
    crate::settings::write_file_atomic(path, json_str.as_bytes(), true)?;

    let _ = lock_file.unlock();
    Ok(())
}

/// Removes a credential for provider (case-insensitive) from auth file under advisory file lock.
/// Returns true if an entry was found and removed, false otherwise.
///
/// NOTE: Sync-only helper that acquires only the OS file lock (not `FileCredentialStore`'s
/// in-process mutex). Async/Tokio callers must use [`remove_credential_async`] instead.
pub fn remove_credential(provider: &str, auth_file: Option<&Path>) -> anyhow::Result<bool> {
    let path_buf;
    let path = match auth_file {
        Some(p) => p,
        None => {
            path_buf = default_auth_path()?;
            &path_buf
        }
    };

    let normalized_provider = provider.trim().to_ascii_lowercase();
    if normalized_provider.is_empty() {
        return Ok(false);
    }

    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to stat auth file: {}", path.display()))
        }
    }

    let lock_file = acquire_auth_file_lock(path)?;

    let mut entries = load_auth_entries(Some(path))?;
    let existing_key = entries
        .keys()
        .find(|k| k.eq_ignore_ascii_case(&normalized_provider))
        .cloned();

    let removed = if let Some(k) = existing_key {
        entries.remove(&k);
        let json_str = serde_json::to_string_pretty(&entries)
            .context("Failed to serialize auth credentials to JSON")?;
        crate::settings::write_file_atomic(path, json_str.as_bytes(), true)?;
        true
    } else {
        false
    };

    let _ = lock_file.unlock();
    Ok(removed)
}

/// Async version of [`save_credential`] safe to call from Tokio worker threads.
/// Uses [`FileCredentialStore`] (`get_path_lock_mutex` + `spawn_blocking` OS lock).
pub async fn save_credential_async(
    provider: &str,
    cred: &StoredCredential,
    auth_file: Option<&Path>,
) -> anyhow::Result<()> {
    let path = match auth_file {
        Some(p) => p.to_path_buf(),
        None => default_auth_path()?,
    };
    let store = FileCredentialStore::for_path(path);
    let next_cred = cred.clone();
    store
        .modify(
            provider,
            Box::new(move |_| Box::pin(async move { Ok(Some(next_cred)) })),
        )
        .await?;
    Ok(())
}

/// Async version of [`remove_credential`] safe to call from Tokio worker threads.
pub async fn remove_credential_async(
    provider: &str,
    auth_file: Option<&Path>,
) -> anyhow::Result<bool> {
    let provider_owned = provider.trim().to_ascii_lowercase();
    if provider_owned.is_empty() {
        return Ok(false);
    }
    let path = match auth_file {
        Some(p) => p.to_path_buf(),
        None => default_auth_path()?,
    };
    match tokio::fs::metadata(&path).await {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to stat auth file: {}", path.display()));
        }
    }
    let store = FileCredentialStore::for_path(path.clone());
    let _lock = store.lock().await?;
    tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        match std::fs::metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to stat auth file: {}", path.display()));
            }
        }
        let mut entries = load_auth_entries(Some(&path))?;
        let existing_key = entries
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&provider_owned))
            .cloned();
        let Some(key) = existing_key else {
            return Ok(false);
        };
        entries.remove(&key);
        let json_str = serde_json::to_string_pretty(&entries)
            .context("Failed to serialize auth credentials to JSON")?;
        crate::settings::write_file_atomic(&path, json_str.as_bytes(), true)?;
        Ok(true)
    })
    .await
    .context("Credential removal task panicked")?
}

/// Resolves an API key for the requested provider synchronously, failing closed
/// on unreadable or corrupt `auth.json`.
pub fn try_resolve_api_key(
    provider: &str,
    explicit_key: Option<&str>,
    auth_file: Option<&Path>,
) -> anyhow::Result<Option<String>> {
    if let Some(key) = explicit_key {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_string()));
        }
    }

    let provider_trimmed = provider.trim();
    if provider_trimmed.is_empty() {
        return Ok(None);
    }

    if let Some(val) = resolve_provider_env_var(provider_trimmed) {
        return Ok(Some(val));
    }

    let entries = load_auth_entries(auth_file)?;
    let normalized = provider_trimmed.to_ascii_lowercase();
    let Some(cred) = entries.get(&normalized).or_else(|| {
        entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&normalized))
            .map(|(_, v)| v)
    }) else {
        return Ok(None);
    };

    Ok(match cred {
        StoredCredential::ApiKey { key, env } => {
            resolve_stored_api_key(provider_trimmed, key.as_deref(), env.as_ref())
        }
        StoredCredential::OAuth {
            access, expires, ..
        } => {
            if now_ms() >= *expires {
                None
            } else {
                non_empty_trimmed_key(Some(access.as_str()))
            }
        }
    })
}

/// Resolves an API key for the requested provider following priority:
/// 1. Explicit key argument
/// 2. Provider environment variables
/// 3. Auth credential file (`~/.mehh/agent/auth.json` or custom path)
pub fn resolve_api_key(
    provider: &str,
    explicit_key: Option<&str>,
    auth_file: Option<&Path>,
) -> Option<String> {
    try_resolve_api_key(provider, explicit_key, auth_file)
        .ok()
        .flatten()
}

/// Resolves an API key or OAuth access token asynchronously.
/// Automatically refreshes OAuth tokens if expired or expiring within 60 seconds
/// using double-checked locking under advisory file lock to serialize concurrent refresh callers.
pub async fn resolve_api_key_async(
    provider: &str,
    explicit_key: Option<&str>,
    auth_file: Option<&Path>,
) -> anyhow::Result<Option<String>> {
    resolve_api_key_async_with(provider, explicit_key, auth_file, |kind, cred| {
        Box::pin(async move { refresh_oauth_credential(kind, &cred).await })
    })
    .await
    .map(|(key, _)| key)
}

/// Resolves an API key or OAuth access token along with optional OAuth expiry (`expires` ms).
pub async fn resolve_api_key_with_expiry_async(
    provider: &str,
    explicit_key: Option<&str>,
    auth_file: Option<&Path>,
) -> anyhow::Result<(Option<String>, Option<i64>)> {
    resolve_api_key_async_with(provider, explicit_key, auth_file, |kind, cred| {
        Box::pin(async move { refresh_oauth_credential(kind, &cred).await })
    })
    .await
}

async fn resolve_api_key_async_with<F>(
    provider: &str,
    explicit_key: Option<&str>,
    auth_file: Option<&Path>,
    refresher: F,
) -> anyhow::Result<(Option<String>, Option<i64>)>
where
    F: Fn(
            OAuthProviderKind,
            StoredCredential,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<StoredCredential>> + Send>>
        + Send
        + Sync
        + 'static,
{
    if let Some(key) = explicit_key {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Ok((Some(trimmed.to_string()), None));
        }
    }

    let provider = provider.trim();
    if provider.is_empty() {
        return Ok((None, None));
    }

    if let Some(val) = resolve_provider_env_var(provider) {
        return Ok((Some(val), None));
    }

    let auth_path = match auth_file {
        Some(p) => p.to_path_buf(),
        None => default_auth_path()?,
    };
    let store = FileCredentialStore::for_path(auth_path);

    let cred = store.read(provider).await?;
    let cred = match cred {
        Some(c) => c,
        None => return Ok((None, None)),
    };

    match cred {
        StoredCredential::ApiKey { key, env } => Ok((
            resolve_stored_api_key(provider, key.as_deref(), env.as_ref()),
            None,
        )),
        StoredCredential::OAuth {
            access, expires, ..
        } => {
            let now = now_ms();
            if now.saturating_add(60_000) >= expires || access.trim().is_empty() {
                let Some(kind) = oauth_kind_for_provider(provider) else {
                    // No refresh support: token remains valid right up until `expires`.
                    if access.trim().is_empty() || now >= expires {
                        return Ok((None, None));
                    }
                    return Ok((non_empty_trimmed_key(Some(access.as_str())), Some(expires)));
                };
                {
                    let refreshed_cred = store
                        .modify(
                            provider,
                            Box::new(move |current_opt| {
                                Box::pin(async move {
                                    let current = match current_opt {
                                        Some(c) => c,
                                        None => return Ok(None),
                                    };
                                    let (current_access_nonempty, current_expires) = match &current
                                    {
                                        StoredCredential::OAuth {
                                            access, expires, ..
                                        } => (!access.trim().is_empty(), *expires),
                                        _ => return Ok(None),
                                    };
                                    // Double-check expiry under lock:
                                    if current_access_nonempty
                                        && now_ms().saturating_add(60_000) < current_expires
                                    {
                                        // Another task or process refreshed while we waited for lock
                                        return Ok(None);
                                    }
                                    match refresher(kind, current.clone()).await {
                                        Ok(refreshed) => Ok(Some(refreshed)),
                                        Err(err) => {
                                            if current_access_nonempty && now_ms() < current_expires
                                            {
                                                Ok(None)
                                            } else {
                                                Err(err)
                                            }
                                        }
                                    }
                                })
                            }),
                        )
                        .await?;

                    match refreshed_cred {
                        Some(StoredCredential::OAuth {
                            access, expires, ..
                        }) => {
                            if now_ms() >= expires {
                                return Ok((None, None));
                            }
                            return Ok((non_empty_trimmed_key(Some(access.as_str())), Some(expires)));
                        }
                        Some(StoredCredential::ApiKey { key, env }) => {
                            return Ok((
                                resolve_stored_api_key(provider, key.as_deref(), env.as_ref()),
                                None,
                            ));
                        }
                        None => return Ok((None, None)),
                    }
                }
            }
            Ok((non_empty_trimmed_key(Some(access.as_str())), Some(expires)))
        }
    }
}

/// Source where a provider's credentials or endpoint configuration came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    AuthFile,
    EnvVar,
    ModelsConfig,
}

/// Metadata describing a connected provider available to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedProvider {
    pub provider_id: String,
    pub source: CredentialSource,
    pub has_oauth: bool,
}

fn is_stored_credential_connected(provider: &str, cred: &StoredCredential) -> (bool, bool) {
    match cred {
        StoredCredential::ApiKey { key, env } => (
            resolve_stored_api_key(provider, key.as_deref(), env.as_ref()).is_some(),
            false,
        ),
        StoredCredential::OAuth {
            access,
            refresh,
            expires,
            ..
        } => {
            let can_refresh =
                oauth_kind_for_provider(provider).is_some() && !refresh.trim().is_empty();
            let active = can_refresh || (!access.trim().is_empty() && now_ms() < *expires);
            (active, active)
        }
    }
}

/// Lists all connected providers across `auth.json`, environment variables, and `models.json`.
/// Fails closed on corrupt `auth.json`.
pub fn list_connected_providers(
    auth_file: Option<&Path>,
    registry: &crate::models_config::ModelRegistry,
) -> anyhow::Result<Vec<ConnectedProvider>> {
    let entries = load_auth_entries(auth_file)?;

    let mut candidates: Vec<String> = mehh_ai::KNOWN_PROVIDERS
        .iter()
        .map(|spec| spec.id.to_string())
        .collect();

    let mut catalog_providers: Vec<String> = mehh_ai::builtin_models_slice()
        .iter()
        .map(|m| m.provider.clone())
        .collect();
    catalog_providers.sort();
    catalog_providers.dedup();
    candidates.extend(catalog_providers);

    let mut extra_entries: Vec<String> = entries.keys().cloned().collect();
    extra_entries.sort();
    candidates.extend(extra_entries);

    let mut extra_cfg: Vec<String> = registry.provider_configs().keys().cloned().collect();
    extra_cfg.sort();
    candidates.extend(extra_cfg);

    let mut seen = std::collections::HashSet::new();
    let mut connected = Vec::new();

    for raw in candidates {
        let id = raw.trim().to_ascii_lowercase();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }

        if resolve_provider_env_var(&id).is_some() {
            connected.push(ConnectedProvider {
                provider_id: id,
                source: CredentialSource::EnvVar,
                has_oauth: false,
            });
            continue;
        }

        if let Some(cred) = entries.get(&id) {
            let (ok, has_oauth) = is_stored_credential_connected(&id, cred);
            if ok {
                connected.push(ConnectedProvider {
                    provider_id: id,
                    source: CredentialSource::AuthFile,
                    has_oauth,
                });
                continue;
            }
        }

        let has_cfg_key = registry.provider_api_key(&id).is_some();
        let has_custom_base = registry.provider_has_explicit_endpoint(&id);
        if has_cfg_key || has_custom_base {
            connected.push(ConnectedProvider {
                provider_id: id,
                source: CredentialSource::ModelsConfig,
                has_oauth: false,
            });
        }
    }

    Ok(connected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_save_remove_auth_entries() {
        let temp_dir = std::env::temp_dir().join(format!("auth_test_{}", uuid::Uuid::now_v7()));
        let auth_file = temp_dir.join("auth.json");

        // Non-existent file returns empty map
        let entries = load_auth_entries(Some(&auth_file)).unwrap();
        assert!(entries.is_empty());

        // Save ApiKey credential
        let cred = StoredCredential::ApiKey {
            key: Some("sk-test-12345".to_string()),
            env: None,
        };
        save_credential("anthropic", &cred, Some(&auth_file)).unwrap();

        // Load again
        let loaded = load_auth_entries(Some(&auth_file)).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("anthropic"), Some(&cred));

        // Save OAuth credential case-insensitively
        let oauth_cred = StoredCredential::OAuth {
            access: "access-token-1".to_string(),
            refresh: "refresh-token-1".to_string(),
            expires: 1893456000000,
            client_id: Some("cid".to_string()),
            scopes: None,
            available_model_ids: None,
        };
        save_credential("Anthropic", &oauth_cred, Some(&auth_file)).unwrap();

        let updated = load_auth_entries(Some(&auth_file)).unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated.get("anthropic"), Some(&oauth_cred));

        // Remove credential
        assert!(remove_credential("ANTHROPIC", Some(&auth_file)).unwrap());
        assert!(!remove_credential("ANTHROPIC", Some(&auth_file)).unwrap());
        let empty = load_auth_entries(Some(&auth_file)).unwrap();
        assert!(empty.is_empty());

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_bom_stripping_and_malformed_json() {
        let temp_dir = std::env::temp_dir().join(format!("auth_test_bom_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let auth_file = temp_dir.join("auth.json");

        // UTF-8 BOM with valid JSON
        let bom_json = "\u{feff}{\"openai\": \"sk-openai-key\"}";
        std::fs::write(&auth_file, bom_json.as_bytes()).unwrap();

        let entries = load_auth_entries(Some(&auth_file)).unwrap();
        assert_eq!(entries.len(), 1);
        match entries.get("openai").unwrap() {
            StoredCredential::ApiKey { key, .. } => {
                assert_eq!(key.as_deref(), Some("sk-openai-key"))
            }
            _ => panic!("Expected ApiKey"),
        }

        // Malformed JSON fails closed
        std::fs::write(&auth_file, b"NOT_VALID_JSON{{{").unwrap();
        assert!(load_auth_entries(Some(&auth_file)).is_err());

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_legacy_entries_parsing() {
        let temp_dir = std::env::temp_dir().join(format!("auth_legacy_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let auth_file = temp_dir.join("auth.json");

        let legacy_json = serde_json::json!({
            "plain_string": "sk-plain-123",
            "api_key_obj": { "apiKey": "sk-obj-123" },
            "token_obj": { "token": "tok-123" },
            "access_token_obj": { "accessToken": "acc-123" }
        });
        std::fs::write(&auth_file, legacy_json.to_string()).unwrap();

        let entries = load_auth_entries(Some(&auth_file)).unwrap();
        assert_eq!(entries.len(), 4);

        let k1 = resolve_api_key("plain_string", None, Some(&auth_file));
        assert_eq!(k1.as_deref(), Some("sk-plain-123"));

        let k2 = resolve_api_key("api_key_obj", None, Some(&auth_file));
        assert_eq!(k2.as_deref(), Some("sk-obj-123"));

        let k3 = resolve_api_key("token_obj", None, Some(&auth_file));
        assert_eq!(k3.as_deref(), Some("tok-123"));

        let k4 = resolve_api_key("access_token_obj", None, Some(&auth_file));
        assert_eq!(k4.as_deref(), Some("acc-123"));

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_env_api_key_name_resolution() {
        assert_eq!(env_api_key_name("mistral"), "MISTRAL_API_KEY");
        assert_eq!(
            env_api_key_name("azure-openai-responses"),
            "AZURE_OPENAI_API_KEY"
        );
        assert_eq!(oauth_kind_for_provider("anthropic"), None);
        assert_eq!(
            oauth_kind_for_provider("OpenAI-ChatGPT"),
            Some(OAuthProviderKind::OpenAiChatGpt)
        );
        assert_eq!(
            oauth_kind_for_provider("github-copilot"),
            Some(OAuthProviderKind::GitHubCopilot)
        );
        assert_eq!(oauth_kind_for_provider("mistral"), None);
    }

    #[test]
    fn test_auth_corrupt_json_fails_closed_on_load_and_returns_none_on_resolve() {
        let dir = crate::TempTestDir::new("auth_corrupt");
        let auth_file = dir.path().join("auth.json");
        std::fs::write(&auth_file, b"{corrupt-auth-json").unwrap();

        assert!(load_auth_entries(Some(&auth_file)).is_err());
        assert_eq!(resolve_api_key("openai", None, Some(&auth_file)), None);

        // A single malformed entry inside valid JSON must also fail closed instead of being dropped.
        std::fs::write(
            &auth_file,
            r#"{"openai": {"type": "api_key", "key": "sk-ok"}, "broken": 123}"#,
        )
        .unwrap();
        assert!(load_auth_entries(Some(&auth_file)).is_err());
    }

    #[tokio::test]
    async fn expired_oauth_token_for_unknown_provider_is_not_returned() {
        let dir = crate::TempTestDir::new("auth_expired_unknown_provider");
        let auth_file = dir.path().join("auth.json");
        let expired = StoredCredential::OAuth {
            access: "stale-access-token".to_string(),
            refresh: "refresh-token".to_string(),
            expires: now_ms().saturating_sub(60_000),
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };
        save_credential("some-unknown-provider", &expired, Some(&auth_file)).unwrap();

        let resolved = resolve_api_key_async("some-unknown-provider", None, Some(&auth_file))
            .await
            .unwrap();
        assert_eq!(
            resolved, None,
            "an expired token with no refresh support must not be returned"
        );
    }

    #[tokio::test]
    async fn file_credential_store_serializes_concurrent_refresh() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _env_lock = crate::ENV_MUTEX.lock().await;

        let post_count = Arc::new(AtomicUsize::new(0));
        let post_count_clone = post_count.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) =
                    match tokio::time::timeout(Duration::from_secs(3), listener.accept()).await {
                        Ok(Ok(pair)) => pair,
                        _ => break,
                    };
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if req_str.starts_with("POST /token") || req_str.contains("/token") {
                    post_count_clone.fetch_add(1, Ordering::SeqCst);
                    // Artificially hold the response briefly so concurrent caller hits lock
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let resp_body = serde_json::json!({
                        "access_token": "refreshed_access_token_123",
                        "refresh_token": "refreshed_refresh_token_123",
                        "expires_in": 3600
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                }
            }
        });

        struct EnvVarGuard {
            key: &'static str,
            prev: Option<String>,
        }

        impl EnvVarGuard {
            fn set(key: &'static str, value: Option<&str>) -> Self {
                let prev = std::env::var(key).ok();
                // SAFETY: Held under crate::ENV_MUTEX for the full guard lifetime.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
                Self { key, prev }
            }
        }

        impl Drop for EnvVarGuard {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX; restores original env value on drop.
                unsafe {
                    match &self.prev {
                        Some(v) => std::env::set_var(self.key, v),
                        None => std::env::remove_var(self.key),
                    }
                }
            }
        }

        // Clear ambient OPENAI_API_KEY so host credentials cannot bypass OAuth refresh.
        let _api_key_guard = EnvVarGuard::set("OPENAI_API_KEY", None);
        // Set OPENAI_TOKEN_URL to point to local mock using RAII guard
        let token_url = format!("http://127.0.0.1:{port}/token");
        let _env_guard = EnvVarGuard::set("OPENAI_TOKEN_URL", Some(&token_url));
        // Test-only opt-in: the mock is plain HTTP on loopback.
        let _insecure_guard = EnvVarGuard::set("MEHH_OAUTH_ALLOW_INSECURE_REFRESH", Some("1"));

        let dir = crate::TempTestDir::new("auth_concurrent_refresh");
        let auth_path = dir.path().join("auth.json");

        // Seed with an expired OAuth token
        let expired_cred = StoredCredential::OAuth {
            access: "old_access_token".to_string(),
            refresh: "old_refresh_token".to_string(),
            expires: 1000, // Long expired
            client_id: Some("test_client".to_string()),
            scopes: None,
            available_model_ids: None,
        };
        save_credential("openai", &expired_cred, Some(&auth_path)).unwrap();

        // Spawn two concurrent resolve_api_key_async calls
        let auth_path_clone = auth_path.clone();
        let h1 = tokio::spawn(async move {
            resolve_api_key_async("openai", None, Some(&auth_path_clone)).await
        });
        let h2 = tokio::spawn(async move {
            resolve_api_key_async("openai", None, Some(&auth_path)).await
        });

        let (res1, res2) = tokio::join!(h1, h2);
        let key1 = res1.unwrap().unwrap();
        let key2 = res2.unwrap().unwrap();

        assert_eq!(key1, Some("refreshed_access_token_123".to_string()));
        assert_eq!(key2, Some("refreshed_access_token_123".to_string()));

        // Crucial invariant: only 1 HTTP POST to /token was performed
        assert_eq!(
            post_count.load(Ordering::SeqCst),
            1,
            "Expected exactly 1 refresh POST under file lock"
        );

        let _ = server_task.await;
    }

    #[tokio::test]
    async fn test_list_connected_providers_across_sources() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let prev_anth = std::env::var_os("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_API_KEY");
        struct RestoreVar(&'static str, Option<std::ffi::OsString>);
        impl Drop for RestoreVar {
            fn drop(&mut self) {
                match &self.1 {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let _restore_anth = RestoreVar("ANTHROPIC_API_KEY", prev_anth);

        let dir = crate::TempTestDir::new("connected_providers");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");

        // Custom keyless Ollama endpoint in models.json + auth.json entries
        std::fs::write(
            &models_file,
            r#"{"providers":{"ollama":{"baseUrl":"http://localhost:11434/v1","models":[{"id":"qwen3:8b"}]}}}"#,
        )
        .unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();

        // Save empty-key entry (must not appear) + valid API key + OAuth entry
        save_credential(
            "anthropic",
            &StoredCredential::OAuth {
                access: "sk-ant-oat-1".to_string(),
                refresh: "ref-1".to_string(),
                expires: 1_900_000_000_000,
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();
        save_credential(
            "groq",
            &StoredCredential::ApiKey {
                key: Some("".to_string()),
                env: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        let list = list_connected_providers(Some(&auth_file), &reg).unwrap();
        let anthropic = list.iter().find(|p| p.provider_id == "anthropic").unwrap();
        assert_eq!(anthropic.source, CredentialSource::AuthFile);
        assert!(anthropic.has_oauth);

        let ollama = list.iter().find(|p| p.provider_id == "ollama").unwrap();
        assert_eq!(ollama.source, CredentialSource::ModelsConfig);
        assert!(!ollama.has_oauth);

        assert!(!list.iter().any(|p| p.provider_id == "groq" && p.source == CredentialSource::AuthFile));

        // Corrupt auth.json fails closed
        std::fs::write(&auth_file, b"{corrupt").unwrap();
        assert!(list_connected_providers(Some(&auth_file), &reg).is_err());
    }

    #[tokio::test]
    async fn test_list_connected_providers_normalizes_mixed_case_keys_and_ignores_header_only_models_json() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let prev_openai = std::env::var_os("OPENAI_API_KEY");
        let prev_anth = std::env::var_os("ANTHROPIC_API_KEY");
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
        struct EnvRestore(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("OPENAI_API_KEY", v),
                        None => std::env::remove_var("OPENAI_API_KEY"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                        None => std::env::remove_var("ANTHROPIC_API_KEY"),
                    }
                }
            }
        }
        let _guard = EnvRestore(prev_openai, prev_anth);

        let dir = crate::TempTestDir::new("connected_norm");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");

        std::fs::write(
            &auth_file,
            r#"{"Anthropic":{"type":"api_key","key":"sk-mixed-1"}}"#,
        )
        .unwrap();
        std::fs::write(
            &models_file,
            r#"{"providers":{"openai":{"headers":{"X-Org":"abc"}},"ollama":{"baseUrl":"http://localhost:11434/v1"}}}"#,
        )
        .unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();
        let list = list_connected_providers(Some(&auth_file), &reg).unwrap();

        assert!(
            list.iter().any(|p| p.provider_id == "anthropic" && p.source == CredentialSource::AuthFile),
            "mixed-case auth.json key must be recognized as connected: {list:?}"
        );
        assert!(
            list.iter().any(|p| p.provider_id == "ollama" && p.source == CredentialSource::ModelsConfig),
            "custom endpoint must be recognized: {list:?}"
        );
        assert!(
            !list.iter().any(|p| p.provider_id == "openai"),
            "header-only models.json override without baseUrl/apiKey must NOT appear connected: {list:?}"
        );

        save_credential(
            "OpenRouter",
            &StoredCredential::ApiKey {
                key: Some("sk-or-1".to_string()),
                env: None,
            },
            Some(&auth_file),
        )
        .unwrap();
        let raw = std::fs::read_to_string(&auth_file).unwrap();
        assert!(raw.contains("\"openrouter\""), "expected lowercase key in {raw}");
    }

    #[tokio::test]
    async fn test_duplicate_case_variant_auth_keys_fail_closed_and_padded_provider_is_symmetric() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("dup_auth_keys");
        let auth_file = dir.path().join("auth.json");

        std::fs::write(
            &auth_file,
            r#"{
  "Anthropic": { "type": "api_key", "key": "sk-1" },
  "anthropic": { "type": "api_key", "key": "sk-2" }
}"#,
        )
        .unwrap();
        let err = load_auth_entries(Some(&auth_file)).unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains("duplicate"),
            "duplicate case-variant keys must fail closed, got: {err}"
        );

        let clean_file = dir.path().join("clean_auth.json");
        save_credential(
            "anthropic",
            &StoredCredential::ApiKey {
                key: Some("sk-ant-trim".to_string()),
                env: None,
            },
            Some(&clean_file),
        )
        .unwrap();
        let store = FileCredentialStore::for_path(&clean_file);
        assert!(store.read(" anthropic ").await.unwrap().is_some());
        assert_eq!(
            resolve_api_key(" anthropic ", None, Some(&clean_file)).as_deref(),
            Some("sk-ant-trim")
        );
        assert!(remove_credential_async(" anthropic ", Some(&clean_file))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn whitespace_keys_and_expired_oauth_rejected_and_padded_env_resolved() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("auth_hardening");
        let auth_file = dir.path().join("auth.json");

        std::fs::write(
            &auth_file,
            r#"{
                "openai": { "type": "api_key", "key": "   \t  " },
                "groq": { "type": "api_key", "key": "" }
            }"#,
        )
        .unwrap();

        assert_eq!(resolve_api_key("openai", None, Some(&auth_file)), None);
        assert_eq!(resolve_api_key("groq", None, Some(&auth_file)), None);
        assert_eq!(
            resolve_api_key_async("openai", None, Some(&auth_file))
                .await
                .unwrap(),
            None
        );

        let expired = StoredCredential::OAuth {
            access: "stale-sync-token".to_string(),
            refresh: "refresh-token".to_string(),
            expires: now_ms().saturating_sub(10_000),
            client_id: None,
            scopes: None,
            available_model_ids: None,
        };
        save_credential("anthropic", &expired, Some(&auth_file)).unwrap();
        assert_eq!(
            resolve_api_key("anthropic", None, Some(&auth_file)),
            None,
            "sync resolve_api_key must not return expired OAuth access tokens"
        );

        struct CustomEnvGuard(Option<std::ffi::OsString>);
        impl Drop for CustomEnvGuard {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("CUSTOM_PADDED_API_KEY", v),
                        None => std::env::remove_var("CUSTOM_PADDED_API_KEY"),
                    }
                }
            }
        }
        let _g = CustomEnvGuard(std::env::var_os("CUSTOM_PADDED_API_KEY"));
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            std::env::set_var("CUSTOM_PADDED_API_KEY", "sk-padded-ok");
        }
        assert_eq!(
            resolve_provider_env_var(" custom-padded ").as_deref(),
            Some("sk-padded-ok")
        );

        assert_eq!(
            lock_path_for(Path::new("/tmp/auth.json")),
            PathBuf::from("/tmp/auth.json.lock")
        );
    }

    #[tokio::test]
    async fn stored_api_key_env_map_is_resolved_and_connected_consistently() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let prev_openai = std::env::var_os("OPENAI_API_KEY");
        let prev_bedrock = std::env::var_os("AWS_ACCESS_KEY_ID");
        let prev_bedrock_bearer = std::env::var_os("AWS_BEARER_TOKEN_BEDROCK");
        struct EnvRestore {
            vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    for (k, v) in &self.vars {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _guard = EnvRestore {
            vars: vec![
                ("OPENAI_API_KEY", prev_openai),
                ("AWS_ACCESS_KEY_ID", prev_bedrock),
                ("AWS_BEARER_TOKEN_BEDROCK", prev_bedrock_bearer),
            ],
        };
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
        }

        let dir = crate::TempTestDir::new("auth_env_map");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");
        std::fs::write(&models_file, "{}").unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();

        let mut openai_env = HashMap::new();
        openai_env.insert("OPENAI_API_KEY".to_string(), "sk-from-auth-env".to_string());
        save_credential(
            "openai",
            &StoredCredential::ApiKey {
                key: None,
                env: Some(openai_env),
            },
            Some(&auth_file),
        )
        .unwrap();

        let mut blank_env = HashMap::new();
        blank_env.insert("AWS_PROFILE".to_string(), "   ".to_string());
        save_credential(
            "amazon-bedrock",
            &StoredCredential::ApiKey {
                key: None,
                env: Some(blank_env),
            },
            Some(&auth_file),
        )
        .unwrap();

        assert_eq!(
            resolve_api_key("openai", None, Some(&auth_file)).as_deref(),
            Some("sk-from-auth-env")
        );
        assert_eq!(
            resolve_api_key_async("openai", None, Some(&auth_file))
                .await
                .unwrap()
                .as_deref(),
            Some("sk-from-auth-env")
        );
        assert_eq!(
            resolve_api_key("amazon-bedrock", None, Some(&auth_file)),
            None
        );

        let connected = list_connected_providers(Some(&auth_file), &reg).unwrap();
        assert!(
            connected
                .iter()
                .any(|p| p.provider_id == "openai" && p.source == CredentialSource::AuthFile),
            "openai with env map in auth.json must be connected: {connected:?}"
        );
        assert!(
            !connected
                .iter()
                .any(|p| p.provider_id == "amazon-bedrock" && p.source == CredentialSource::AuthFile),
            "blank env map value must not be connected: {connected:?}"
        );
    }

    #[tokio::test]
    async fn ambient_api_key_does_not_hijack_custom_providers() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let prev_api_key = std::env::var_os("API_KEY");
        let prev_custom = std::env::var_os("MY_GATEWAY_API_KEY");
        let prev_ollama = std::env::var_os("OLLAMA_API_KEY");
        struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    for (k, v) in &self.0 {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _guard = EnvRestore(vec![
            ("API_KEY", prev_api_key),
            ("MY_GATEWAY_API_KEY", prev_custom),
            ("OLLAMA_API_KEY", prev_ollama),
        ]);
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            std::env::set_var("API_KEY", "sk-unrelated-ambient");
            std::env::set_var("MY_GATEWAY_API_KEY", "sk-my-gateway");
            std::env::remove_var("OLLAMA_API_KEY");
        }

        // Provider-specific env var wins, and ambient API_KEY is never returned for custom providers.
        assert_eq!(
            resolve_provider_env_var("my-gateway").as_deref(),
            Some("sk-my-gateway")
        );
        assert_eq!(resolve_provider_env_var("ollama"), None);

        let dir = crate::TempTestDir::new("ambient_api_key");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");
        save_credential(
            "custom-auth",
            &StoredCredential::ApiKey {
                key: Some("sk-from-auth-file".to_string()),
                env: None,
            },
            Some(&auth_file),
        )
        .unwrap();
        std::fs::write(
            &models_file,
            r#"{"providers":{"ollama":{"baseUrl":"http://localhost:11434/v1","models":[{"id":"qwen3:8b"}]}}}"#,
        )
        .unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();

        assert_eq!(
            resolve_api_key("custom-auth", None, Some(&auth_file)).as_deref(),
            Some("sk-from-auth-file")
        );
        assert_eq!(resolve_api_key("ollama", None, Some(&auth_file)), None);
        let connected = list_connected_providers(Some(&auth_file), &reg).unwrap();
        let ollama = connected.iter().find(|p| p.provider_id == "ollama").unwrap();
        assert_eq!(ollama.source, CredentialSource::ModelsConfig);
    }

    #[tokio::test]
    async fn non_refreshable_oauth_window_and_expired_refreshless_connection_status() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("oauth_non_refresh");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");
        std::fs::write(&models_file, "{}").unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();

        let prev_key = std::env::var_os("CUSTOM_OAUTH_VALID_API_KEY");
        let prev_exp = std::env::var_os("CUSTOM_OAUTH_EXPIRED_API_KEY");
        struct EnvGuard(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("CUSTOM_OAUTH_VALID_API_KEY", v),
                        None => std::env::remove_var("CUSTOM_OAUTH_VALID_API_KEY"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("CUSTOM_OAUTH_EXPIRED_API_KEY", v),
                        None => std::env::remove_var("CUSTOM_OAUTH_EXPIRED_API_KEY"),
                    }
                }
            }
        }
        let _g = EnvGuard(prev_key, prev_exp);
        // SAFETY: Held under crate::ENV_MUTEX.
        unsafe {
            std::env::remove_var("CUSTOM_OAUTH_VALID_API_KEY");
            std::env::remove_var("CUSTOM_OAUTH_EXPIRED_API_KEY");
        }

        // Valid for 30s (within the 60s refresh window, but non-refreshable) -> must remain usable.
        save_credential(
            "custom-oauth-valid",
            &StoredCredential::OAuth {
                access: "tok-still-valid-30s".to_string(),
                refresh: String::new(),
                expires: now_ms().saturating_add(30_000),
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        // Already expired and empty refresh token -> must NOT be reported as connected.
        save_credential(
            "custom-oauth-expired",
            &StoredCredential::OAuth {
                access: "tok-expired".to_string(),
                refresh: "   ".to_string(),
                expires: now_ms().saturating_sub(5_000),
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        // Already expired with non-empty refresh token, but provider has NO OAuth refresh flow -> must NOT be connected.
        save_credential(
            "custom-oauth-expired-with-refresh",
            &StoredCredential::OAuth {
                access: "tok-expired".to_string(),
                refresh: "unused-refresh-token".to_string(),
                expires: now_ms().saturating_sub(5_000),
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        // Already expired with non-empty refresh token on a refreshable OAuth provider -> MUST be connected.
        save_credential(
            "openai",
            &StoredCredential::OAuth {
                access: "tok-expired".to_string(),
                refresh: "valid-openai-refresh".to_string(),
                expires: now_ms().saturating_sub(5_000),
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        let token = resolve_api_key_async("custom-oauth-valid", None, Some(&auth_file))
            .await
            .unwrap();
        assert_eq!(token.as_deref(), Some("tok-still-valid-30s"));

        let connected = list_connected_providers(Some(&auth_file), &reg).unwrap();
        assert!(
            connected.iter().any(|p| p.provider_id == "custom-oauth-valid"),
            "valid non-refreshable OAuth must be connected"
        );
        assert!(
            !connected.iter().any(|p| p.provider_id == "custom-oauth-expired"),
            "expired OAuth with empty refresh token must not be marked connected: {connected:?}"
        );
        assert!(
            !connected
                .iter()
                .any(|p| p.provider_id == "custom-oauth-expired-with-refresh"),
            "expired OAuth for non-refreshable provider must not be marked connected even with refresh token: {connected:?}"
        );
        assert!(
            connected
                .iter()
                .any(|p| p.provider_id == "openai" && p.has_oauth),
            "expired OAuth for refreshable provider with refresh token must remain connected: {connected:?}"
        );
    }

    #[tokio::test]
    async fn c7_3_and_i7_4_reject_typed_legacy_fallback_respect_env_precedence_and_bedrock_pair() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        // C7.3: Typed credential missing required OAuth fields must NOT downgrade to ApiKey via legacy keys.
        assert!(
            parse_stored_credential_value(&serde_json::json!({
                "type": "oauth",
                "accessToken": "stale-token"
            }))
            .is_none(),
            "malformed typed oauth credential must fail closed"
        );
        assert!(
            parse_stored_credential_value(&serde_json::json!({
                "type": "future_kind",
                "token": "tok"
            }))
            .is_none(),
            "unknown typed credential must fail closed"
        );

        let dir = crate::TempTestDir::new("auth_env_bedrock");
        let auth_file = dir.path().join("auth.json");
        let models_file = dir.path().join("models.json");
        std::fs::write(&models_file, r#"{"providers":{}}"#).unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_file).unwrap();

        save_credential(
            "openai",
            &StoredCredential::ApiKey {
                key: Some("file-key".into()),
                env: None,
            },
            Some(&auth_file),
        )
        .unwrap();

        let prev_openai = std::env::var_os("OPENAI_API_KEY");
        let prev_bearer = std::env::var_os("AWS_BEARER_TOKEN_BEDROCK");
        let prev_ak = std::env::var_os("AWS_ACCESS_KEY_ID");
        let prev_sk = std::env::var_os("AWS_SECRET_ACCESS_KEY");
        let prev_bedrock_api = std::env::var_os("BEDROCK_API_KEY");

        std::env::set_var("OPENAI_API_KEY", "env-openai-key");
        let list = list_connected_providers(Some(&auth_file), &reg).unwrap();
        let openai = list.iter().find(|p| p.provider_id == "openai").unwrap();
        assert_eq!(
            openai.source,
            CredentialSource::EnvVar,
            "list_connected_providers must prioritize EnvVar over AuthFile to match runtime resolution"
        );

        // I7.4b: AWS_ACCESS_KEY_ID without AWS_SECRET_ACCESS_KEY must NOT resolve for Bedrock/amazon-bedrock.
        std::env::remove_var("AWS_BEARER_TOKEN_BEDROCK");
        std::env::remove_var("BEDROCK_API_KEY");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAONLYACCESS");
        assert_eq!(resolve_provider_env_var("amazon-bedrock"), None);
        assert_eq!(resolve_provider_env_var("bedrock"), None);

        // AWS_PROFILE alone must NOT produce a synthetic Bearer key or shadow auth.json credentials.
        let prev_profile = std::env::var_os("AWS_PROFILE");
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::set_var("AWS_PROFILE", "prod-profile");
        assert_eq!(resolve_provider_env_var("amazon-bedrock"), None);
        assert_eq!(resolve_provider_env_var("bedrock"), None);

        // With AWS_BEARER_TOKEN_BEDROCK + AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY, bearer wins on both aliases.
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAONLYACCESS");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-key");
        assert_eq!(
            resolve_provider_env_var("bedrock").as_deref(),
            Some("AKIAONLYACCESS")
        );
        std::env::set_var("AWS_BEARER_TOKEN_BEDROCK", "bearer-tok");
        assert_eq!(
            resolve_provider_env_var("amazon-bedrock").as_deref(),
            Some("bearer-tok")
        );
        assert_eq!(
            resolve_provider_env_var("bedrock").as_deref(),
            Some("bearer-tok")
        );

        let restore = |k: &str, v: Option<std::ffi::OsString>| match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        };
        restore("AWS_PROFILE", prev_profile);
        restore("OPENAI_API_KEY", prev_openai.clone());
        restore("AWS_BEARER_TOKEN_BEDROCK", prev_bearer);
        restore("AWS_ACCESS_KEY_ID", prev_ak);
        restore("AWS_SECRET_ACCESS_KEY", prev_sk);
        restore("BEDROCK_API_KEY", prev_bedrock_api);

        // I7.4c: Proactive refresh failure while token is still unexpired (< 60s remaining)
        // must fall back to the still-valid access token; expired tokens still fail closed.
        let prev_codex = std::env::var_os("OPENAI_CHATGPT_OAUTH_TOKEN");
        std::env::remove_var("OPENAI_CHATGPT_OAUTH_TOKEN");
        std::env::remove_var("OPENAI_API_KEY");
        save_credential(
            "openai-codex",
            &StoredCredential::OAuth {
                access: "still-valid-access".into(),
                refresh: "r1".into(),
                expires: now_ms() + 30_000,
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();
        let refresh_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh_calls_inner = std::sync::Arc::clone(&refresh_calls);
        let valid_fallback = resolve_api_key_async_with("openai-codex", None, Some(&auth_file), move |_, _| {
            refresh_calls_inner.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(anyhow::anyhow!("simulated offline error")) })
        })
        .await
        .expect("proactive refresh failure with unexpired access must fall back");
        assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(valid_fallback.0.as_deref(), Some("still-valid-access"));

        save_credential(
            "openai-codex",
            &StoredCredential::OAuth {
                access: "already-expired".into(),
                refresh: "r2".into(),
                expires: now_ms() - 5_000,
                client_id: None,
                scopes: None,
                available_model_ids: None,
            },
            Some(&auth_file),
        )
        .unwrap();
        let expired_err = resolve_api_key_async_with("openai-codex", None, Some(&auth_file), |_, _| {
            Box::pin(async { Err(anyhow::anyhow!("simulated offline error")) })
        })
        .await
        .expect_err("actually expired OAuth token must propagate refresh error");
        assert!(expired_err.to_string().contains("simulated offline error"));
        restore("OPENAI_CHATGPT_OAUTH_TOKEN", prev_codex);
        restore("OPENAI_API_KEY", prev_openai);
    }

    #[tokio::test]
    async fn wave4a_resolve_stored_api_key_filters_non_key_env_and_delete_missing_skips_lock() {
        let mut non_key_env = HashMap::new();
        non_key_env.insert("BASE_URL".to_string(), "https://proxy.example.com".to_string());
        non_key_env.insert("AZURE_ENDPOINT".to_string(), "https://az.example.com".to_string());
        non_key_env.insert("AWS_REGION".to_string(), "us-east-1".to_string());
        assert_eq!(
            resolve_stored_api_key("custom", None, Some(&non_key_env)),
            None,
            "non-key env vars like BASE_URL/ENDPOINT/REGION must never be returned as API keys"
        );

        non_key_env.insert("CUSTOM_API_KEY".to_string(), "sk-custom-ok".to_string());
        assert_eq!(
            resolve_stored_api_key("custom", None, Some(&non_key_env)).as_deref(),
            Some("sk-custom-ok")
        );

        let mut bedrock_env = HashMap::new();
        bedrock_env.insert(
            "AWS_BEARER_TOKEN_BEDROCK".to_string(),
            "ABSK-test-bearer".to_string(),
        );
        assert_eq!(
            resolve_stored_api_key("amazon-bedrock", None, Some(&bedrock_env)).as_deref(),
            Some("ABSK-test-bearer")
        );

        let dir = crate::TempTestDir::new("wave4a_auth_missing_del");
        let missing_sub = dir.path().join("nonexistent").join("agent");
        let missing_auth = missing_sub.join("auth.json");
        let lock_file = lock_path_for(&missing_auth);

        FileCredentialStore::for_path(missing_auth.clone())
            .delete("anthropic")
            .await
            .unwrap();
        let removed = remove_credential_async("anthropic", Some(&missing_auth))
            .await
            .unwrap();
        assert!(!removed);
        assert!(
            !missing_sub.exists() && !lock_file.exists(),
            "deleting from a missing auth file must not create parent dirs or .lock file"
        );
    }

    #[tokio::test]
    async fn unit4_list_connected_providers_discovers_env_only_bedrock_vertex_and_azure() {
        let _env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("unit4_env_connected");
        let auth_file = dir.path().join("auth.json");
        let reg = crate::models_config::ModelRegistry::default();

        struct EnvGuard(&'static str, Option<std::ffi::OsString>);
        impl EnvGuard {
            fn set(k: &'static str, v: &str) -> Self {
                let prev = std::env::var_os(k);
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe { std::env::set_var(k, v) };
                Self(k, prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: Held under crate::ENV_MUTEX.
                unsafe {
                    match &self.1 {
                        Some(v) => std::env::set_var(self.0, v),
                        None => std::env::remove_var(self.0),
                    }
                }
            }
        }

        let _g1 = EnvGuard::set("BEDROCK_API_KEY", "bedrock-test-token");
        let _g2 = EnvGuard::set("GOOGLE_CLOUD_API_KEY", "vertex-test-token");
        let _g3 = EnvGuard::set("AZURE_OPENAI_API_KEY", "azure-test-token");

        let connected = list_connected_providers(Some(&auth_file), &reg).unwrap();
        let ids: Vec<&str> = connected.iter().map(|c| c.provider_id.as_str()).collect();
        for expected in ["amazon-bedrock", "google-vertex", "azure-openai-responses"] {
            assert!(
                ids.contains(&expected),
                "env-only provider '{expected}' must appear in connected providers: {ids:?}"
            );
        }
    }
}

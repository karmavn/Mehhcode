//! Optional per-trial headless benchmark summary sidecar (schema v1).
//!
//! Never writes to stdout; creates the target file exclusively without
//! overwriting existing files or following symlinks.

#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use mehh_ai::Model;
use mehh_cli::CliArgs;
use mehh_coding_agent::usage_ledger::SessionUsageLedger;
use mehh_coding_agent::Settings;
use serde_json::{json, Map, Value};

fn linux_peak_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024.0);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(crate) fn build_summary(
    args: &CliArgs,
    session: &mehh_coding_agent::agent_session::AgentSession,
    ledger: &SessionUsageLedger,
    exit_status: i32,
    started_at: Instant,
) -> Value {
    let mut row = base_summary(
        args,
        &session.model,
        &session.settings,
        session.session_policy().profile,
        ledger,
        exit_status,
        started_at,
    );
    if let Some(name) = &args.workflow {
        // Hash only the effective resolved typed workflow snapshot. Never serialize session settings into evidence.
        // Explicit default follows the ordinary bootstrap path without installing an override.
        let config = session.effective_workflow_config().or_else(|| {
            (name == "default").then(|| mehh_coding_agent::workflow::WorkflowConfig {
                lead: Some(format!("{}/{}", session.model.provider, session.model.id)),
                worker: mehh_ai::lock_recover(&session.lead_worker)
                    .worker_model
                    .as_ref()
                    .map(|w| format!("{}/{}", w.provider, w.id)),
                ..Default::default()
            })
        });
        let digest = config
            .as_ref()
            .and_then(|config| serde_json::to_vec(config).ok())
            .map(|bytes| format!("sha256:{}", mehh_ai::sha256_hex(&bytes)));
        let (extra_calls, skip_reason) = session.workflow_metrics();
        row["workflow"] = json!({
            "name": name,
            "config_digest": digest,
            "extra_calls": extra_calls,
            "skip_reason": skip_reason,
            "unpriced_calls": ledger.cost_snapshot().unpriced_calls,
        });
    }
    row
}

pub(crate) fn base_summary(
    args: &CliArgs,
    model: &Model,
    settings: &Settings,
    effective_profile: mehh_coding_agent::HarnessProfile,
    ledger: &SessionUsageLedger,
    exit_status: i32,
    started_at: Instant,
) -> Value {
    let task_id = std::env::var("MEHH_BENCH_TASK_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string());
    let trial = match std::env::var("MEHH_BENCH_TRIAL") {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u64>() {
            Ok(n) if n >= 1 => n,
            _ => 0, // Invalid value surfaced to runner validator instead of silently coercing to 1
        },
        _ => 1,
    };

    let mut usage_map = Map::new();
    for (kind, u) in ledger.snapshot() {
        usage_map.insert(
            kind.as_str().to_string(),
            json!({
                "input": u.input,
                "cached": u.cache_read,
                "cache_write": u.cache_write,
                "output": u.output,
                "cost_usd": u.cost.total,
            }),
        );
    }

    let raw_profile = args
        .harness_profile
        .or(settings.harness_profile)
        .map(|p| p.as_str());
    let build_variant = option_env!("MEHH_BENCH_VARIANT");
    let bundle_mechanisms = option_env!("MEHH_BENCH_BUNDLE_MECHANISMS");

    json!({
        "schema_version": 1,
        "task_id": task_id,
        "trial": trial,
        "model": model.id,
        "provider": model.provider,
        "tier": model.tier,
        "solved": Value::Null,
        "exit_status": exit_status,
        "raw_harness_profile": raw_profile,
        "effective_harness_profile": effective_profile.as_str(),
        "turns": ledger.turns(),
        "usage": usage_map,
        "compactions": ledger.compactions(),
        "repetition_loop_events": ledger.repetition_loop_events(),
        "semantic_loop_events": ledger.semantic_loop_events(),
        "wall_ms": started_at.elapsed().as_millis() as u64,
        "peak_rss_mb": linux_peak_rss_mb(),
        "incomplete_calls": ledger.incomplete_calls(),
        "build_variant": build_variant,
        "bundle_mechanisms": bundle_mechanisms,
    })
}

/// Writes `value` as JSON to a newly created file at `path`.
/// Refuses to overwrite existing files or follow a symlink at the target.
///
/// The parent directory is canonicalized first: walking ancestors with
/// `symlink_metadata` rejects legitimate system symlinks (macOS
/// `/var -> private/var`, `/tmp -> private/tmp`) and made every write
/// fail there. The target itself is protected atomically by
/// `create_new` (+ `O_NOFOLLOW` on Unix / restricted create on Windows),
/// which also refuses dangling symlinks without a racy pre-check.
pub(crate) fn write_summary(path: &Path, value: &Value) -> std::io::Result<()> {
    let owned_parent_target: Option<std::path::PathBuf> =
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let file_name = path.file_name().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "benchmark summary path must name a file",
                )
            })?;
            Some(parent.canonicalize()?.join(file_name))
        } else {
            None
        };
    let path: &Path = owned_parent_target.as_deref().unwrap_or(path);
    #[cfg(windows)]
    let mut file = mehh_tools::create_restricted_file(path)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(mehh_tools::o_nofollow_flag());
        }
        opts.open(path)?
    };
    let mut bytes = serde_json::to_vec(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

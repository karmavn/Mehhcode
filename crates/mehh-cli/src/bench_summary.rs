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

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Writes `value` as JSON to a newly created file at `path`.
/// Refuses to overwrite existing files or follow symlinks/reparse points.
pub(crate) fn write_summary(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        for ancestor in parent.ancestors() {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            match std::fs::symlink_metadata(ancestor) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "refusing to write benchmark summary through symlink/reparse parent",
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
    }
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "refusing to overwrite existing benchmark summary path",
        ));
    }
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

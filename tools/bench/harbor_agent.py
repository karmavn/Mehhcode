#!/usr/bin/env python3
"""Harbor-compatible agent invocation and trial scoring contract helpers."""

from __future__ import annotations

import ctypes
import hashlib
import math
import json
import os
import re
import shlex
import stat
import sys
import tempfile
from importlib.metadata import distribution
from pathlib import Path
from typing import Any, Mapping, Sequence


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return f"sha256:{digest.hexdigest()}"


def clean_build_env(
    base_env: Mapping[str, str] | None = None,
    build_variant: str | None = None,
    bundle_mechanisms: Sequence[str] | None = None,
) -> dict[str, str]:
    """Removes inherited selector env vars and sets only explicitly approved build config.

    MEHH_BENCH_VARIANT and MEHH_BENCH_BUNDLE_MECHANISMS are build-time selectors
    read via option_env! in Rust. They must only ever be set for `cargo build`,
    never at trial runtime.
    """
    env = dict(os.environ if base_env is None else base_env)
    env.pop("MEHH_BENCH_VARIANT", None)
    env.pop("MEHH_BENCH_BUNDLE_MECHANISMS", None)
    if build_variant == "bundle":
        if bundle_mechanisms is None or isinstance(bundle_mechanisms, (str, bytes)):
            raise ValueError("build_variant='bundle' requires finalized bundle_mechanisms sequence")
        mechs = [str(m).strip() for m in bundle_mechanisms if str(m).strip()]
        if not mechs:
            raise ValueError("build_variant='bundle' requires at least one approved mechanism")
        env["MEHH_BENCH_BUNDLE_MECHANISMS"] = ",".join(mechs)
    elif bundle_mechanisms is not None:
        raise ValueError(f"bundle_mechanisms is only valid for build_variant='bundle', got {build_variant!r}")
    if build_variant is not None:
        env["MEHH_BENCH_VARIANT"] = build_variant
    return env


def clean_runtime_env(env: Mapping[str, Any] | None) -> dict[str, Any]:
    """Strips build-time variant selectors from any runtime environment.

    The compiled binary's variant is fixed at build time; a runtime value
    must never be able to masquerade as a different build.
    """
    out = dict(env) if env else {}
    out.pop("MEHH_BENCH_VARIANT", None)
    out.pop("MEHH_BENCH_BUNDLE_MECHANISMS", None)
    return out


def build_mehh_argv(
    executable: str,
    *,
    profile: str,
    provider: str,
    model: str,
    summary_path: str,
    thinking: str | None = None,
    extra_argv: Sequence[str] = (),
    no_mcp: bool = False,
) -> list[str]:
    """Constructs fixed argv for headless Mehhcode execution; instruction goes over stdin."""
    argv = [
        executable,
        "-p",
        "--mode",
        "json",
        "--harness-profile",
        profile,
        "--provider",
        provider,
        "--model",
        model,
        "--bench-summary",
        summary_path,
    ]
    if thinking:
        argv.extend(["--thinking", thinking])
    if no_mcp:
        argv.append("--no-mcp")
    argv.extend(extra_argv)
    return argv


def build_external_argv(
    *,
    provider: str,
    model: str,
    summary_path: str,
    thinking: str | None = None,
) -> list[str]:
    """Constructs adapter argv without Mehh-specific flags or positional slicing."""
    argv = [
        "--provider",
        provider,
        "--model",
        model,
        "--bench-summary",
        summary_path,
    ]
    if thinking:
        argv.extend(["--thinking", thinking])
    return argv


def extract_behavioral_argv(argv: Sequence[str], *, strip_argv0: bool = True) -> list[str]:
    """Drops executable path (argv[0] when strip_argv0=True), per-trial sidecar path, and trial ID flags."""
    tokens = list(argv)
    if strip_argv0 and tokens and not tokens[0].startswith("-"):
        tokens = tokens[1:]
    out: list[str] = []
    skip_next = False
    for token in tokens:
        if skip_next:
            skip_next = False
            continue
        if token in ("--bench-summary", "--session-id"):
            skip_next = True
            continue
        if token.startswith("--bench-summary=") or token.startswith("--session-id="):
            continue
        if token.startswith("--") and "=" in token:
            # Canonicalize `--flag=value` to the two-token form so argv
            # comparison does not depend on which spelling was recorded.
            flag, value = token.split("=", 1)
            out.append(flag)
            out.append(value)
            continue
        out.append(token)
    return out


VALID_CALL_KINDS = ("main", "worker", "subagent", "compaction", "auxiliary")
REQUIRED_TOKEN_KEYS = ("input", "cached", "cache_write", "output")


def _is_nonneg_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def _is_nonneg_finite_number(val: Any) -> bool:
    return (
        isinstance(val, (int, float))
        and not isinstance(val, bool)
        and math.isfinite(float(val))
        and float(val) >= 0.0
    )


def validate_usage_map(usage: Mapping[str, Any] | None) -> dict[str, dict[str, Any]]:
    """Single source of truth for CallKind names, token counts, and cost_usd."""
    if not isinstance(usage, Mapping) or not usage:
        raise ValueError("Trial sidecar missing non-empty 'usage' object")
    out: dict[str, dict[str, Any]] = {}
    for kind, entry in usage.items():
        if kind not in VALID_CALL_KINDS:
            raise ValueError(f"Unsupported usage call kind: {kind!r}")
        if not isinstance(entry, Mapping):
            raise ValueError(f"Usage entry for {kind!r} must be a JSON object")
        parsed: dict[str, Any] = {}
        for key in REQUIRED_TOKEN_KEYS:
            if key not in entry:
                raise ValueError(f"Usage entry {kind!r} missing required key {key!r}")
            val = entry[key]
            if not _is_nonneg_int(val):
                raise ValueError(f"Usage entry {kind!r}[{key!r}] invalid token count: {val!r}")
            parsed[key] = val
        if "cost_usd" not in entry or not _is_nonneg_finite_number(entry["cost_usd"]):
            raise ValueError(f"Usage entry {kind!r} missing valid non-negative finite 'cost_usd'")
        parsed["cost_usd"] = float(entry["cost_usd"])
        out[kind] = parsed
    return out


def total_cost_from_usage(usage: Mapping[str, Any] | None) -> float | None:
    if not isinstance(usage, Mapping) or not usage:
        return None
    total = 0.0
    for entry in usage.values():
        if not isinstance(entry, Mapping):
            return None
        cost = entry.get("cost_usd")
        if not _is_nonneg_finite_number(cost):
            return None
        total += float(cost)
    return total


def validate_workflow_lock(lock):
    if (not isinstance(lock, dict) or set(lock) != {'name', 'config_digest'}
            or not isinstance(lock['name'], str) or not re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}', lock['name'])
            or not isinstance(lock['config_digest'], str)
            or not re.fullmatch(r'sha256:[0-9a-f]{64}', lock['config_digest'])):
        raise ValueError('Invalid workflow lock')


ALLOWED_WORKFLOW_SKIP_REASONS = (
    None,
    'profile_or_trust',
    'no_worker',
    'no_eligible_review',
    'pair_disallowed',
    'unsafe_content',
    'incomplete_diff',
    'unattributed_change',
    'undo_invalidated',
    'missing_edit_evidence',
)


def _safe_workflow_key(key):
    if isinstance(key, str):
        cleaned = _ANSI_ESCAPE_RE.sub('', key)
        cleaned = ''.join(ch for ch in cleaned if ord(ch) >= 0x20 and ord(ch) != 0x7F)
        if cleaned != key:
            return f'<invalid_key len={len(key)}>'
        redacted = _SECRET_PREFIX_RE.sub('[REDACTED]', cleaned)
        if len(redacted) <= 40 and re.fullmatch(r'(?:\[REDACTED\]|[A-Za-z0-9_.-])+', redacted):
            return redacted
        return f'<invalid_key len={len(key)}>'
    return f'<type={type(key).__name__}>'


def _safe_workflow_value(val, *, allow_enum=False):
    if type(val) is int:
        return str(val)
    if allow_enum and isinstance(val, str) and re.fullmatch(r'[a-z_]{1,40}', val):
        redacted = _SECRET_PREFIX_RE.sub('[REDACTED]', val)
        return repr(redacted)
    return f'type={type(val).__name__}'


def validate_workflow(marker):
    expected_keys = {'name', 'config_digest', 'extra_calls', 'skip_reason', 'unpriced_calls'}
    if not isinstance(marker, dict):
        raise ValueError(f'Invalid workflow metrics: expected dict, got {type(marker).__name__}')
    if set(marker) != expected_keys:
        extra = [_safe_workflow_key(k) for k in sorted(set(marker) - expected_keys, key=str)]
        missing = sorted(expected_keys - set(marker))
        raise ValueError(f'Invalid workflow metrics: unexpected keys {extra!r}, missing keys {missing!r}')
    if not _is_nonneg_int(marker['extra_calls']):
        raise ValueError(f"Invalid workflow metrics: extra_calls={_safe_workflow_value(marker['extra_calls'])}")
    if not _is_nonneg_int(marker['unpriced_calls']):
        raise ValueError(f"Invalid workflow metrics: unpriced_calls={_safe_workflow_value(marker['unpriced_calls'])}")
    if marker['skip_reason'] not in ALLOWED_WORKFLOW_SKIP_REASONS:
        raise ValueError(
            f"Invalid workflow metrics: skip_reason={_safe_workflow_value(marker['skip_reason'], allow_enum=True)}"
        )
    validate_workflow_lock({key: marker[key] for key in ('name', 'config_digest')})


def validate_sidecar(sidecar: Mapping[str, Any]) -> dict[str, Any]:
    """Validates a schema-v1 trial sidecar; rejects missing or non-zero incomplete_calls."""
    if not isinstance(sidecar, Mapping):
        raise ValueError("Trial sidecar must be a JSON object")
    if "schema_version" not in sidecar:
        raise ValueError("Trial sidecar missing required 'schema_version' field")
    sv = sidecar["schema_version"]
    if type(sv) is not int or sv != 1:
        raise ValueError(f"Unsupported sidecar schema_version: {sv!r}")
    if "semantic_loop_events" in sidecar and sidecar["semantic_loop_events"] is not None:
        sle = sidecar["semantic_loop_events"]
        if not _is_nonneg_int(sle):
            raise ValueError(f"Invalid semantic_loop_events value: {sle!r}")
    if "incomplete_calls" not in sidecar:
        raise ValueError("Trial sidecar missing required 'incomplete_calls' field")
    incomplete = sidecar["incomplete_calls"]
    if not _is_nonneg_int(incomplete):
        raise ValueError(f"Invalid incomplete_calls value: {incomplete!r}")
    if incomplete != 0:
        raise ValueError(f"Trial has {incomplete} incomplete provider call(s); ineligible for freeze")
    if 'workflow' in sidecar:
        validate_workflow(sidecar['workflow'])
    validate_usage_map(sidecar.get("usage"))
    if "peak_rss_mb" in sidecar:
        rss = sidecar["peak_rss_mb"]
        if rss is not None and not _is_nonneg_finite_number(rss):
            raise ValueError("Trial sidecar peak_rss_mb must be null or a non-negative finite number")
    return dict(sidecar)


def score_harbor_trial(
    *,
    sidecar: Mapping[str, Any] | None,
    reward: float | None,
    verifier_ok: bool,
    timed_out: bool = False,
) -> dict[str, Any]:
    """Joins an external verifier reward with a trial sidecar without inferring solved from exit 0."""
    missing_data = False
    cost_usd: float | None = None
    incomplete_calls: int | None = None
    peak_rss_mb: float | None = None

    if sidecar is None:
        missing_data = True
    else:
        sv = sidecar.get("schema_version")
        if "schema_version" not in sidecar or type(sv) is not int or sv != 1:
            missing_data = True
        incomplete_val = sidecar.get("incomplete_calls")
        if not _is_nonneg_int(incomplete_val):
            missing_data = True
        else:
            incomplete_calls = incomplete_val
            if incomplete_val != 0:
                missing_data = True
        try:
            validated_usage = validate_usage_map(sidecar.get("usage"))
            cost_usd = sum(entry["cost_usd"] for entry in validated_usage.values())
            if 'workflow' in sidecar:
                validate_workflow(sidecar['workflow'])
                if sidecar['workflow']['unpriced_calls']:
                    cost_usd = None
        except ValueError:
            cost_usd = None
            missing_data = True
        if "semantic_loop_events" in sidecar and sidecar["semantic_loop_events"] is not None:
            if not _is_nonneg_int(sidecar["semantic_loop_events"]):
                missing_data = True
        rss = sidecar.get("peak_rss_mb")
        if rss is None:
            peak_rss_mb = None
        elif _is_nonneg_finite_number(rss):
            peak_rss_mb = float(rss)
        else:
            missing_data = True

    reward_valid = (
        isinstance(reward, (int, float))
        and not isinstance(reward, bool)
        and math.isfinite(float(reward))
    )
    if not verifier_ok or not reward_valid:
        missing_data = True
        solved = False
    elif timed_out:
        solved = False
    else:
        solved = float(reward) > 0.0

    return {
        "solved": solved,
        "reward": reward,
        "verifier_ok": verifier_ok,
        "timed_out": timed_out,
        "cost_usd": cost_usd,
        "incomplete_calls": incomplete_calls,
        "peak_rss_mb": peak_rss_mb,
        "missing_data": missing_data,
    }


HARBOR_REVISION = '36742e1723f8266add9a302756ebaa9bfff97a02'


_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
_SECRET_PREFIX_RE = re.compile(
    r"(?<![A-Za-z0-9])(?:"
    r"(?i:Bearer)\s+[\"']?(?=[A-Za-z0-9._~+/:=-]*(?:[0-9._~+/:=-]|[a-z][A-Z]))[A-Za-z0-9._~+/:=-]{8,}"
    r"|eyJ[A-Za-z0-9_-]{4,}\.ey[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}"
    r"|sk-[A-Za-z0-9_-]{8,}"
    r"|(?:sk|rk)_live_[A-Za-z0-9_-]{12,}"
    r"|whsec_[A-Za-z0-9_-]{12,}"
    r"|AIza[A-Za-z0-9_-]{12,}"
    r"|gh[pousr]_[A-Za-z0-9]{8,}"
    r"|github_pat_[A-Za-z0-9_]{8,}"
    r"|gl(?:pat|oas|rt)-[A-Za-z0-9_-]{12,}"
    r"|xox[bpsa]-[A-Za-z0-9_-]{12,}"
    r"|xai-[A-Za-z0-9_-]{8,}"
    r"|fw_[A-Za-z0-9_-]{8,}"
    r"|csk-[A-Za-z0-9_-]{8,}"
    r"|pplx-[A-Za-z0-9_-]{8,}"
    r"|(?:hf|gsk)_[A-Za-z0-9_-]{16,}"
    r"|npm_[A-Za-z0-9_-]{16,}"
    r"|pypi-[A-Za-z0-9_-]{16,}"
    r"|do[po]_v1_[A-Za-z0-9_-]{16,}"
    r"|ABSK[A-Za-z0-9_+/=-]{16,}"
    r"|bedrock-api-key-[A-Za-z0-9_+/=-]{12,}"
    r"|ya29\.[A-Za-z0-9_.-]{20,}"
    r"|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}"
    r"|(?:AKIA|ASIA)[0-9A-Z]{16}(?![A-Za-z0-9])"
    r")"
)


def _sanitize_stderr(raw: object, env: Mapping[str, Any] | None = None) -> str:
    if isinstance(raw, bytes):
        text = raw.decode("utf-8", errors="replace")
    else:
        text = str(raw or "")
    text = _ANSI_ESCAPE_RE.sub("", text)
    text = "".join(ch for ch in text if ch in ("\n", "\t") or ord(ch) >= 0x20 and ord(ch) != 0x7F)
    if isinstance(env, Mapping):
        for key, val in env.items():
            if any(tok in str(key).upper() for tok in ("KEY", "TOKEN", "SECRET")) and isinstance(val, str) and len(val) >= 6:
                text = text.replace(val, "[REDACTED]")
    return _SECRET_PREFIX_RE.sub("[REDACTED]", text)


def _read_sidecar_json(path: Path) -> dict[str, Any] | None:
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, ValueError):
        return None
    return data if isinstance(data, dict) else None


async def invoke(environment, instruction, *, binary, digest, argv, env, destination, timeout):
    """Run only in the disposable Harbor task environment, never on the host."""
    env = clean_runtime_env(env)
    if sha256_file(binary) != digest:
        raise ValueError('Local artifact digest mismatch')
    await environment.upload_file(binary, '/tmp/bench-agent')
    check = await environment.exec('chmod 700 /tmp/bench-agent && sha256sum /tmp/bench-agent')
    if check.return_code or (check.stdout or '').split()[:1] != [digest.removeprefix('sha256:')]:
        raise ValueError('Remote artifact digest mismatch')
    with tempfile.TemporaryDirectory() as tmp:
        prompt = Path(tmp) / 'instruction'
        prompt.write_bytes(instruction.encode('utf-8'))
        await environment.upload_file(prompt, '/tmp/bench-instruction')
    command = (
        'rm -f /tmp/bench-summary.json /tmp/bench-stderr && '
        + shlex.join(['/tmp/bench-agent', *argv])
        + ' < /tmp/bench-instruction >/dev/null 2>/tmp/bench-stderr'
    )
    result = await environment.exec(command, env=env, timeout_sec=timeout)
    try:
        await environment.download_file('/tmp/bench-summary.json', destination)
    except Exception:
        # Missing sidecar (crash, timeout, or early exit); caller records missing_data=True.
        dest_path = Path(destination)
        if dest_path.exists():
            dest_path.unlink()
    if result.return_code:
        err = await environment.exec('tail -c 2048 /tmp/bench-stderr 2>/dev/null || true')
        if err.stdout:
            safe_err = _sanitize_stderr(err.stdout, env)
            sys.stderr.write(f'bench-agent stderr (exit {result.return_code}): {safe_err}\n')
    return result.return_code


class HarborTrialError(ValueError):
    """Non-timeout Harbor failure that may still carry a downloaded sidecar."""

    def __init__(self, message: str, *, raw: dict[str, Any] | None = None, reward: Any = None, timeout: bool = False):
        super().__init__(message)
        self.raw = raw
        self.reward = reward
        self.timeout = timeout


async def run_trial(task, spec):
    from harbor.models.trial.config import TrialConfig
    from harbor.trial.trial import Trial

    origin = json.loads(distribution('harbor').read_text('direct_url.json') or '{}')
    if origin.get('vcs_info', {}).get('commit_id') != HARBOR_REVISION:
        raise ValueError('Install Harbor from the pinned Git revision')
    with tempfile.TemporaryDirectory() as tmp:
        destination = Path(tmp) / 'raw.json'
        config = TrialConfig(task={'path': task}, trials_dir=Path(tmp) / 'trials',
            environment={'type': 'docker', 'delete': True},
            agent={'import_path': 'bench_harbor_plugin:BenchAgent',
                   'override_timeout_sec': spec['timeout_s'],
                   'kwargs': {'spec': spec, 'destination': str(destination)}})
        trial = await Trial.create(config)
        result = await trial.run()
        error = result.exception_info
        timeout = error is not None and error.exception_type == 'AgentTimeoutError'
        rewards = result.verifier_result.rewards if result.verifier_result else None
        reward = rewards.get('reward') if rewards else None
        raw = _read_sidecar_json(destination)
        if error and not timeout:
            if raw is not None:
                raise HarborTrialError(
                    f'Harbor trial failed: {error.exception_type}',
                    raw=raw,
                    reward=reward,
                    timeout=False,
                )
            raise ValueError(f'Harbor trial failed: {error.exception_type}')
        return raw, reward, timeout


def windows_peak_rss_mb(pid: int) -> float | None:
    """Reads PeakWorkingSetSize (MB) for a Windows PID before closing its process handle."""
    if sys.platform != "win32" or type(pid) is not int or pid <= 0 or pid > 0xFFFFFFFF:
        # c_ulong is 32-bit on Windows: a wider PID would silently truncate.
        return None

    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", ctypes.c_ulong),
            ("PageFaultCount", ctypes.c_ulong),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel32.OpenProcess.argtypes = [ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
    kernel32.OpenProcess.restype = ctypes.c_void_p
    psapi.GetProcessMemoryInfo.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
    psapi.GetProcessMemoryInfo.restype = ctypes.c_int
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.restype = ctypes.c_int
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
    if not handle:
        return None
    try:
        counters = PROCESS_MEMORY_COUNTERS()
        counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
        if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            return None
        return float(counters.PeakWorkingSetSize) / (1024.0 * 1024.0)
    finally:
        kernel32.CloseHandle(handle)


_FILE_ATTRIBUTE_REPARSE_POINT = 0x400


def is_symlink_or_reparse(path: Path) -> bool:
    if path.is_symlink():
        return True
    try:
        st = path.lstat()
    except FileNotFoundError:
        return False
    if stat.S_ISLNK(st.st_mode):
        return True
    attrs = getattr(st, "st_file_attributes", 0)
    return bool(attrs & _FILE_ATTRIBUTE_REPARSE_POINT)


def assert_not_symlink_or_reparse(path: Path, label: str) -> None:
    if is_symlink_or_reparse(path):
        raise ValueError(f"Symlink or reparse point not allowed in {label} path: {path}")

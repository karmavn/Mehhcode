#!/usr/bin/env python3
"""Harbor-compatible agent invocation and trial scoring contract helpers."""

from __future__ import annotations

import ctypes
import hashlib
import math
import os
import sys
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
) -> dict[str, str]:
    """Removes inherited MEHH_BENCH_VARIANT and sets it only when explicitly requested."""
    env = dict(os.environ if base_env is None else base_env)
    env.pop("MEHH_BENCH_VARIANT", None)
    if build_variant is not None:
        env["MEHH_BENCH_VARIANT"] = build_variant
    return env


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


def extract_behavioral_argv(argv: Sequence[str]) -> list[str]:
    """Drops executable path (argv[0]), per-trial sidecar path, and trial ID flags."""
    tokens = list(argv)
    if tokens and not tokens[0].startswith("-"):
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
        out.append(token)
    return out


def _is_nonneg_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def _is_nonneg_finite_number(val: Any) -> bool:
    return (
        isinstance(val, (int, float))
        and not isinstance(val, bool)
        and math.isfinite(float(val))
        and float(val) >= 0.0
    )


def total_cost_from_usage(usage: Mapping[str, Any] | None) -> float | None:
    if not isinstance(usage, Mapping):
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


def validate_sidecar(sidecar: Mapping[str, Any]) -> dict[str, Any]:
    """Validates a schema-v1 trial sidecar; rejects missing or non-zero incomplete_calls."""
    if not isinstance(sidecar, Mapping):
        raise ValueError("Trial sidecar must be a JSON object")
    if "schema_version" in sidecar:
        sv = sidecar["schema_version"]
        if isinstance(sv, bool) or sv != 1:
            raise ValueError(f"Unsupported sidecar schema_version: {sv!r}")
    if "incomplete_calls" not in sidecar:
        raise ValueError("Trial sidecar missing required 'incomplete_calls' field")
    incomplete = sidecar["incomplete_calls"]
    if not _is_nonneg_int(incomplete):
        raise ValueError(f"Invalid incomplete_calls value: {incomplete!r}")
    if incomplete != 0:
        raise ValueError(f"Trial has {incomplete} incomplete provider call(s); ineligible for freeze")
    usage = sidecar.get("usage")
    if not isinstance(usage, Mapping):
        raise ValueError("Trial sidecar missing 'usage' object")
    if total_cost_from_usage(usage) is None:
        raise ValueError("Trial sidecar usage entries missing valid non-negative finite 'cost_usd'")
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

    if sidecar is None:
        missing_data = True
    else:
        incomplete_val = sidecar.get("incomplete_calls")
        if not isinstance(incomplete_val, int) or isinstance(incomplete_val, bool):
            missing_data = True
        else:
            incomplete_calls = incomplete_val
            if incomplete_val != 0:
                missing_data = True
        cost_usd = total_cost_from_usage(sidecar.get("usage"))
        if cost_usd is None:
            missing_data = True

    if not verifier_ok or reward is None:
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
        "missing_data": missing_data,
    }


def windows_peak_rss_mb(pid: int) -> float | None:
    """Reads PeakWorkingSetSize (MB) for a Windows PID before closing its process handle."""
    if sys.platform != "win32":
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

    kernel32 = ctypes.windll.kernel32
    psapi = ctypes.windll.psapi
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

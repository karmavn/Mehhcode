#!/usr/bin/env python3
"""Offline borrowed multi-turn harness microbenchmark runner and validator."""

from __future__ import annotations

import argparse
import json
import math
import subprocess
import sys
from pathlib import Path
from typing import Any

REQUIRED_SIZES = (10, 50, 100, 200)
SAMPLES_PER_SIZE = 7
REQUIRED_SOURCES = ("session", "loop")
REQUIRED_STAT_KEYS = ("cow_clones", "explicit_clones", "growths", "allocations")
REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def _is_nonneg_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def _is_nonneg_finite_number(val: Any) -> bool:
    return (
        isinstance(val, (int, float))
        and not isinstance(val, bool)
        and math.isfinite(float(val))
        and float(val) >= 0.0
    )


def _percentile(values: list[float], pct: float) -> float:
    ordered = sorted(values)
    if not ordered:
        raise ValueError("Cannot compute percentile of empty sample list")
    idx = math.ceil((pct / 100.0) * len(ordered)) - 1
    idx = max(0, min(len(ordered) - 1, idx))
    return ordered[idx]


def validate_micro(rows: list[dict[str, Any]]) -> None:
    if not isinstance(rows, list) or not rows:
        raise ValueError("Microbench rows must be a non-empty list")

    by_size: dict[int, list[dict[str, Any]]] = {}
    ref_points: list[str] | None = None

    for row in rows:
        if not isinstance(row, dict):
            raise ValueError(f"Invalid microbench row: {row!r}")
        turns = row.get("turns")
        if not _is_nonneg_int(turns) or turns not in REQUIRED_SIZES:
            raise ValueError(f"Unexpected turns count: {turns!r}")
        if not _is_nonneg_int(row.get("provider_calls")) or row.get("provider_calls") != turns:
            raise ValueError(
                f"provider_calls {row.get('provider_calls')!r} != turns {turns!r}"
            )
        if not _is_nonneg_int(row.get("owned_calls")) or row.get("owned_calls") != 0:
            raise ValueError(f"Expected owned_calls == 0, got {row.get('owned_calls')!r}")
        if not _is_nonneg_int(row.get("retained_requests")) or row.get("retained_requests") != 0:
            raise ValueError(
                f"Expected retained_requests == 0, got {row.get('retained_requests')!r}"
            )
        wall = row.get("wall_ms")
        if not _is_nonneg_finite_number(wall):
            raise ValueError(f"Invalid wall_ms: {wall!r}")
        for src in REQUIRED_SOURCES:
            stats = row.get(src)
            if not isinstance(stats, dict):
                raise ValueError(f"Missing measurement source '{src}' in row for turns={turns}")
            for key in REQUIRED_STAT_KEYS:
                val = stats.get(key)
                if not _is_nonneg_int(val):
                    raise ValueError(f"Invalid {src}.{key}: {val!r}")
        points = row.get("measurement_points")
        if (
            not isinstance(points, list)
            or not points
            or not all(isinstance(p, str) and p.strip() for p in points)
            or len(set(points)) != len(points)
        ):
            raise ValueError("Row missing unique non-empty string measurement_points")
        if not any(p.startswith("session.") for p in points) or not any(
            p.startswith("loop.") for p in points
        ):
            raise ValueError("measurement_points must include both 'session.' and 'loop.' scopes")
        if ref_points is None:
            ref_points = list(points)
        elif list(points) != ref_points:
            raise ValueError(
                f"Inconsistent measurement_points across samples: {points!r} != {ref_points!r}"
            )
        by_size.setdefault(turns, []).append(row)

    for size in REQUIRED_SIZES:
        count = len(by_size.get(size, []))
        if count != SAMPLES_PER_SIZE:
            raise ValueError(
                f"Expected {SAMPLES_PER_SIZE} samples for turns={size}, got {count}"
            )


def validate_micro_scope_match(
    ref_rows: list[dict[str, Any]], cand_rows: list[dict[str, Any]]
) -> None:
    validate_micro(ref_rows)
    validate_micro(cand_rows)
    ref_points = list(ref_rows[0]["measurement_points"])
    cand_points = list(cand_rows[0]["measurement_points"])
    if ref_points != cand_points:
        raise ValueError(
            f"Measurement scope mismatch between reference and candidate: {ref_points!r} != {cand_points!r}"
        )


def summarize_micro(rows: list[dict[str, Any]]) -> dict[str, Any]:
    validate_micro(rows)
    by_size: dict[str, Any] = {}
    for size in REQUIRED_SIZES:
        group = [r for r in rows if r["turns"] == size]
        walls = [float(r["wall_ms"]) for r in group]
        summary_entry: dict[str, Any] = {
            "samples": len(group),
            "median_wall_ms": _percentile(walls, 50),
            "p50_wall_ms": _percentile(walls, 50),
            "p95_wall_ms": _percentile(walls, 95),
        }
        for src in REQUIRED_SOURCES:
            summary_entry[src] = {
                key: _percentile([float(r[src][key]) for r in group], 50)
                for key in REQUIRED_STAT_KEYS
            }
        by_size[str(size)] = summary_entry
    return {
        "schema_version": 1,
        "measurement_points": list(rows[0]["measurement_points"]),
        "summary": by_size,
        "raw": rows,
    }


def run_micro(out_dir: Path) -> Path:
    cmd = [
        "cargo",
        "test",
        "-p",
        "mehh-coding-agent",
        "--features",
        "bench-history",
        "--lib",
        "dc_micro_measure",
        "--",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]
    proc = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        sys.stderr.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        raise SystemExit(proc.returncode)

    rows: list[dict[str, Any]] = []
    for line in proc.stdout.splitlines():
        if line.startswith("MICRO_JSON:"):
            rows.append(json.loads(line[len("MICRO_JSON:") :]))

    payload = summarize_micro(rows)
    out_dir.mkdir(parents=True, exist_ok=True)
    out_path = out_dir / "micro.json"
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return out_path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="Output directory for micro.json")
    args = parser.parse_args(argv)
    out_path = run_micro(args.out)
    print(str(out_path))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

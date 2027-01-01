#!/usr/bin/env python3
"""Paired benchmark runner, variant matrix lock, bootstrap uncertainty, and freeze gate."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import re
import tomllib
import json
import math
import os
import random
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent.parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import harbor_agent
from harbor_agent import (
    HarborTrialError,
    REQUIRED_TOKEN_KEYS,
    VALID_CALL_KINDS,
    assert_not_symlink_or_reparse as _assert_not_symlink_or_reparse,
    build_external_argv,
    build_mehh_argv,
    extract_behavioral_argv,
    is_symlink_or_reparse as _is_symlink_or_reparse,
    sha256_file,
    total_cost_from_usage,
    validate_sidecar,
    validate_usage_map,
)
from micro import summarize_micro, validate_micro_scope_match

VALID_PHASE3_IDS = ("verify", "loop", "map", "handoff", "bundle")
PHASE3_MECHANISMS = ("verify", "loop", "map", "handoff")
REQUIRED_FINAL_MATRIX = (
    ("dev", "standard"),
    ("dev", "compact"),
    ("harbor", "standard"),
    ("harbor", "compact"),
)
_SHA256_RE = re.compile(r"^sha256:[a-f0-9]{64}$")
PAIR_KEY_FIELDS = (
    "suite",
    "task_id",
    "trial",
    "provider",
    "model",
    "reasoning",
    "sandbox_digest",
)
INVARIANT_FIELDS = ("revision", "pricing_digest", "rounds", "timeout_s")


def load_manifest(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Manifest must be a JSON object: {path}")
    return data


def resolve_variant(
    stage: str,
    variant: str,
    tier: str,
    *,
    cohort: str = "default",
) -> dict[str, Any]:
    """Resolves the locked variant matrix from the implementation plan (§3a)."""
    t = tier.strip().lower()
    if t not in ("frontier", "standard", "compact"):
        raise ValueError(f"Unsupported tier: {tier!r}")
    if cohort not in ("default", "guided"):
        raise ValueError(f"Unsupported cohort: {cohort!r}")

    if stage in ("A", "B", "C"):
        if variant in ("pi", "freehand"):
            if stage != "A":
                raise ValueError(f"External baseline {variant!r} is only defined for stage 'A'")
            if cohort != "default":
                raise ValueError(f"External baseline {variant!r} only allows cohort='default'")
            return {
                "agent": variant,
                "profile": None,
                "extra_argv": [],
                "build_variant": None,
                "no_mcp": False,
                "artifact_id": f"{stage}-{variant}-{t}",
            }
        if variant == "mehh":
            if cohort == "guided":
                if stage != "B" or t != "standard":
                    raise ValueError("cohort='guided' with variant 'mehh' is only allowed for stage B standard")
                return {
                    "agent": "mehh",
                    "profile": "guided",
                    "extra_argv": [],
                    "build_variant": None,
                    "no_mcp": False,
                    "artifact_id": f"{stage}-mehh-{t}-guided",
                }
            return {
                "agent": "mehh",
                "profile": "auto",
                "extra_argv": [],
                "build_variant": None,
                "no_mcp": False,
                "artifact_id": f"{stage}-mehh-{t}",
            }
        if stage == "C" and variant == "minimal-core4":
            if t != "frontier" or cohort != "default":
                raise ValueError("variant 'minimal-core4' is only allowed on frontier tier with cohort='default' in stage C")
            return {
                "agent": "mehh",
                "profile": "minimal",
                "extra_argv": [],
                "build_variant": None,
                "no_mcp": True,
                "artifact_id": "C-minimal-core4-frontier",
            }
        if stage == "C" and variant == "minimal-bash":
            if t != "frontier" or cohort != "default":
                raise ValueError("variant 'minimal-bash' is only allowed on frontier tier with cohort='default' in stage C")
            return {
                "agent": "mehh",
                "profile": "minimal",
                "extra_argv": ["--tools", "bash"],
                "build_variant": None,
                "no_mcp": True,
                "artifact_id": "C-minimal-bash-frontier",
            }
        raise ValueError(f"Unsupported variant {variant!r} for stage {stage!r}, tier {t!r}")

    if stage == "1A":
        if variant != "mehh" or t != "standard" or cohort != "guided":
            raise ValueError("Stage 1A only allows mehh/standard/cohort='guided'")
        return {
            "agent": "mehh",
            "profile": "guided",
            "extra_argv": [],
            "build_variant": None,
            "artifact_id": "1A-mehh-standard-guided",
        }

    if stage.startswith("3-") and stage != "3-final":
        pid = stage[2:]
        if pid not in VALID_PHASE3_IDS:
            raise ValueError(f"Unknown Phase 3 stage: {stage!r}")
        if variant != pid:
            raise ValueError(f"Stage {stage!r} only accepts variant {pid!r}, got {variant!r}")
        if t not in ("standard", "compact"):
            raise ValueError(f"Stage {stage!r} only accepts standard/compact tier, got {t!r}")
        if cohort != "default":
            raise ValueError(f"Stage {stage!r} only allows cohort='default'")
        return {
            "agent": "mehh",
            "profile": "auto",
            "extra_argv": [],
            "build_variant": pid,
            "artifact_id": f"{stage}-{t}",
        }

    if stage == "3-final":
        if variant != "bundle":
            raise ValueError("Stage '3-final' only accepts variant 'bundle'")
        if t not in ("standard", "compact"):
            raise ValueError(f"Stage '3-final' only accepts standard/compact tier, got {t!r}")
        if cohort != "default":
            raise ValueError("Stage '3-final' only allows cohort='default'")
        return {
            "agent": "mehh",
            "profile": "auto",
            "extra_argv": [],
            "build_variant": "bundle",
            "artifact_id": f"3-bundle-{t}",
        }

    raise ValueError(f"Unknown stage: {stage!r}")


def verify_build_selector(expected: str | None, actual: str | None) -> None:
    if expected != actual:
        raise ValueError(
            f"Build selector mismatch: expected MEHH_BENCH_VARIANT={expected!r}, got {actual!r}"
        )


def check_holdout_access(stage: str, reader: Callable[[], Any]) -> Any:
    """Blocks access to the sealed holdout package before stage '3-final'."""
    if stage != "3-final":
        raise PermissionError(
            f"Holdout package is sealed and cannot be read during stage {stage!r}"
        )
    return reader()


def _extract_phase3_mechanism_entries(
    verdicts: Mapping[str, Any],
) -> Mapping[str, Any]:
    if not isinstance(verdicts, Mapping):
        raise PermissionError("Phase 3 verdicts must be a mapping")
    raw_mechs = verdicts.get("mechanisms")
    if isinstance(raw_mechs, Mapping):
        return raw_mechs
    return verdicts


def _mechanism_cell_passed(cell: Any) -> bool:
    if not isinstance(cell, Mapping):
        raise PermissionError(f"Malformed mechanism cohort verdict: {cell!r}")
    status = cell.get("status")
    if status == "inconclusive":
        return False
    return bool(cell.get("pass")) and status in (None, "pass")


def select_bundle_mechanisms(verdicts: Mapping[str, Any]) -> list[str]:
    """Selects Phase 3 mechanisms that strictly passed dev & harbor on standard & compact tiers.

    Missing mechanisms or missing suite/tier pairs raise PermissionError (incomplete evidence).
    Inconclusive or failing verdicts exclude that mechanism from the bundle.
    """
    mechs = _extract_phase3_mechanism_entries(verdicts)
    accepted: list[str] = []
    for mech in PHASE3_MECHANISMS:
        if mech not in mechs or not isinstance(mechs[mech], Mapping):
            raise PermissionError(f"Incomplete Phase 3 verdicts: missing mechanism {mech!r}")
        entry = mechs[mech]
        mech_ok = True
        for suite, tier in REQUIRED_FINAL_MATRIX:
            suite_block = entry.get(suite)
            if not isinstance(suite_block, Mapping) or tier not in suite_block:
                raise PermissionError(
                    f"Incomplete Phase 3 evidence for {mech!r}: missing {suite}/{tier}"
                )
            if not _mechanism_cell_passed(suite_block[tier]):
                mech_ok = False
        if mech_ok:
            accepted.append(mech)
    return accepted


def authorize_final(verdicts: Mapping[str, Any], seal_digest: str, receipt: Path) -> None:
    """Authorizes single-shot opening of the sealed holdout package for stage `3-final`.

    Verifies that all Phase 3 mechanisms have complete dev+harbor standard+compact verdicts,
    at least one mechanism passed for the bundle, `3-bundle` dev/harbor binary digests match,
    the seal digest matches, and atomically claims `receipt` outside the repo checkout.
    Raises PermissionError on incomplete/mismatched evidence and FileExistsError on replay.
    """
    if not isinstance(seal_digest, str) or not _SHA256_RE.fullmatch(seal_digest):
        raise PermissionError(f"Invalid holdout seal digest: {seal_digest!r}")
    recorded_seal = verdicts.get("seal_digest") if isinstance(verdicts, Mapping) else None
    if recorded_seal is not None and recorded_seal != seal_digest:
        raise PermissionError(
            f"Holdout seal digest mismatch: expected {seal_digest!r}, got {recorded_seal!r}"
        )
    if recorded_seal is None:
        raise PermissionError("Missing 'seal_digest' in Phase 3 verdicts")

    accepted = select_bundle_mechanisms(verdicts)
    if not accepted:
        raise PermissionError("No Phase 3 mechanisms qualified for final holdout bundle")

    if "bundle_mechanisms" not in verdicts or isinstance(verdicts["bundle_mechanisms"], (str, bytes)) or not isinstance(verdicts["bundle_mechanisms"], Sequence):
        raise PermissionError("Missing or malformed 'bundle_mechanisms' in Phase 3 verdicts")
    built_list = list(verdicts["bundle_mechanisms"])
    if built_list != accepted:
        raise PermissionError(
            f"Pre-built bundle mechanisms {built_list!r} do not match accepted {accepted!r}"
        )

    bundle_artifacts = verdicts.get("bundle_artifacts")
    if not isinstance(bundle_artifacts, Mapping):
        raise PermissionError("Missing 'bundle_artifacts' digests for dev and harbor 3-bundle")
    seen_digests: dict[str, dict[str, str]] = {}
    for suite in ("dev", "harbor"):
        suite_arts = bundle_artifacts.get(suite)
        if not isinstance(suite_arts, Mapping):
            raise PermissionError(f"Missing 3-bundle artifact digest for suite {suite!r}")
        for tier in ("standard", "compact"):
            d = suite_arts.get(tier)
            if not isinstance(d, str) or not _SHA256_RE.fullmatch(d):
                raise PermissionError(f"Invalid 3-bundle binary digest for {suite}/{tier}: {d!r}")
            seen_digests.setdefault(tier, {})[suite] = d
    for tier, suite_map in seen_digests.items():
        if len(set(suite_map.values())) != 1:
            raise PermissionError(
                f"3-bundle binary digest mismatch between dev and harbor for {tier}: {suite_map!r}"
            )
    expected_holdout = verdicts.get("holdout_artifacts")
    if isinstance(expected_holdout, Mapping):
        for tier in ("standard", "compact"):
            hd = expected_holdout.get(tier)
            if hd != seen_digests[tier]["dev"]:
                raise PermissionError(
                    f"Holdout 3-bundle binary digest mismatch for {tier}: expected {seen_digests[tier]['dev']!r}, got {hd!r}"
                )

    resolved_receipt = receipt.resolve()
    repo_resolved = REPO_ROOT.resolve()
    if resolved_receipt == repo_resolved or resolved_receipt.is_relative_to(repo_resolved):
        raise PermissionError(
            f"Final holdout receipt must reside outside repository checkout: {receipt}"
        )
    try:
        for ancestor in (receipt, *receipt.parents):
            if ancestor.parent == ancestor:
                break
            if ancestor in (Path("/var"), Path("/tmp"), Path("/private")):
                continue
            _assert_not_symlink_or_reparse(ancestor, "receipt")
    except ValueError as err:
        raise PermissionError(str(err)) from err
    receipt.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "schema_version": 1,
        "stage": "3-final",
        "seal_digest": seal_digest,
        "accepted_mechanisms": accepted,
        "bundle_digests": {tier: m["dev"] for tier, m in seen_digests.items()},
        "status": "authorized",
        "authorized_at_epoch_s": int(time.time()),
    }
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    fd = os.open(receipt, flags, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as stream:
        stream.write(json.dumps(payload, indent=2, sort_keys=True) + "\n")
        stream.flush()


def profile_decision(
    failures: Sequence[Mapping[str, Any]],
    traces: Mapping[str, Any],
) -> dict[str, Any]:
    """Evaluates Phase 4 profiling thresholds strictly from attributed failure and trace data."""
    tb_failures: list[Mapping[str, Any]] = []
    unattributed_tb = 0
    exclusive_pty = 0
    for row in failures:
        if not isinstance(row, Mapping):
            raise ValueError(f"Failure taxonomy entry must be a JSON object, got {type(row).__name__}")
        suite = str(row.get("suite") or "").strip().lower().replace("-", "_")
        phase = str(row.get("phase") or "").strip().upper()
        if suite != "terminal_bench" or phase not in ("0", "1", "1A", "1B", "2", "A", "B", "C"):
            continue
        tb_failures.append(row)
        raw_causes = row.get("causes")
        if raw_causes is None and row.get("cause") is not None:
            raw_causes = [row.get("cause")]
        if (
            row.get("attributed") is False
            or not isinstance(raw_causes, Sequence)
            or isinstance(raw_causes, (str, bytes))
        ):
            unattributed_tb += 1
            continue
        causes = {str(c).strip() for c in raw_causes if str(c).strip()}
        if not causes:
            unattributed_tb += 1
            continue
        if len(causes) == 1 and next(iter(causes)) in ("detached_stdin", "daemon_killed"):
            exclusive_pty += 1

    denom = len(tb_failures)
    if denom == 0 or unattributed_tb > 0:
        evaluate_pty = False
        pty_status = "insufficient_evidence"
        pty_ratio: float | None = None
        pty_reason = (
            "zero Terminal-Bench Phase 0-2 failures"
            if denom == 0
            else f"{unattributed_tb} failure(s) missing cause attribution"
        )
    else:
        pty_ratio = exclusive_pty / denom
        evaluate_pty = pty_ratio > 0.05
        pty_status = "decided"
        pty_reason = (
            f"exclusive_pty {exclusive_pty}/{denom} ({pty_ratio:.4f}) > 0.05"
            if evaluate_pty
            else f"exclusive_pty {exclusive_pty}/{denom} ({pty_ratio:.4f}) <= 0.05"
        )

    cache_info = traces.get("cache_warmer") if isinstance(traces, Mapping) else None
    if not isinstance(cache_info, Mapping):
        evaluate_cache_warmer = False
        cache_status = "insufficient_evidence"
        net_benefit: float | None = None
        cache_reason = "missing measured cache miss vs idle warm-up trace"
    else:
        avoided = cache_info.get("avoided_miss_cost")
        warmup = cache_info.get("idle_warmup_cost")
        valid_nums = all(
            type(v) in (int, float) and math.isfinite(float(v)) and float(v) >= 0.0
            for v in (avoided, warmup)
        )
        if not valid_nums:
            evaluate_cache_warmer = False
            cache_status = "insufficient_evidence"
            net_benefit = None
            cache_reason = "missing or invalid cache miss / idle warm-up cost"
        else:
            net_benefit = float(avoided) - float(warmup)
            evaluate_cache_warmer = net_benefit > 0.0
            cache_status = "decided"
            cache_reason = (
                f"net_benefit={net_benefit:.6f} > 0"
                if evaluate_cache_warmer
                else f"net_benefit={net_benefit:.6f} <= 0"
            )

    sources = traces.get("sources") if isinstance(traces, Mapping) else None
    trace_sources = list(sources) if isinstance(sources, list) else []
    overall_status = (
        "decided"
        if (pty_status == "decided" and cache_status == "decided")
        else "insufficient_evidence"
    )
    return {
        "status": overall_status,
        "evaluate_pty": evaluate_pty,
        "evaluate_cache_warmer": evaluate_cache_warmer,
        "denominator": denom,
        "numerator_exclusive_pty": exclusive_pty,
        "pty_ratio": pty_ratio,
        "trace_sources": trace_sources,
        "pty": {
            "status": pty_status,
            "numerator": exclusive_pty,
            "denominator": denom,
            "ratio": pty_ratio,
            "threshold": 0.05,
            "reason": pty_reason,
        },
        "cache_warmer": {
            "status": cache_status,
            "net_benefit": net_benefit,
            "reason": cache_reason,
        },
    }


def _require_non_empty(row: Mapping[str, Any], field: str, label: str) -> Any:
    if field not in row:
        raise ValueError(f"{label} trial missing required field {field!r}")
    val = row[field]
    if val is None or (isinstance(val, str) and not val.strip()):
        raise ValueError(f"{label} trial has empty/null required field {field!r}")
    if type(val) is bool or (isinstance(val, float) and not math.isfinite(val)):
        raise ValueError(f"{label} trial has invalid required field {field!r}: {val!r}")
    return val


def _pair_key(row: Mapping[str, Any]) -> tuple[Any, ...]:
    return tuple(_require_non_empty(row, f, "pair") for f in PAIR_KEY_FIELDS)


def _index_rows(rows: Sequence[Mapping[str, Any]], label: str) -> dict[tuple[Any, ...], dict[str, Any]]:
    if not rows:
        raise ValueError(f"Empty {label} trial set")
    indexed: dict[tuple[Any, ...], dict[str, Any]] = {}
    counts: dict[tuple[Any, ...], int] = {}
    for row in rows:
        if row.get("missing_data"):
            raise ValueError(f"{label} trial {row.get('task_id')} has missing_data=True")
        validate_sidecar(row)
        for inv in INVARIANT_FIELDS:
            _require_non_empty(row, inv, label)
        key = _pair_key(row)
        if key in indexed:
            raise ValueError(f"Duplicate {label} trial key: {key!r}")
        trial, rounds = row['trial'], row['rounds']
        if type(trial) is not int or type(rounds) is not int or not 1 <= trial <= rounds:
            raise ValueError(f"Invalid trial number or rounds for {key!r}")
        timeout_s = row['timeout_s']
        if type(timeout_s) not in (int, float) or not math.isfinite(timeout_s) or timeout_s <= 0:
            raise ValueError(f"Invalid timeout_s for {key!r}: {timeout_s!r}")
        if not isinstance(row.get('solved'), bool):
            raise ValueError(f"Missing verifier verdict for {key!r}")
        task = tuple(row[f] for f in PAIR_KEY_FIELDS if f != 'trial') + (rounds,)
        counts[task] = counts.get(task, 0) + 1
        indexed[key] = dict(row)
    for task, count in counts.items():
        if count != task[-1]:
            raise ValueError(f"Incomplete {label} rounds for {task!r}: got {count}")
    return indexed


def pair_trials(
    reference: Sequence[Mapping[str, Any]],
    candidate: Sequence[Mapping[str, Any]],
) -> list[tuple[dict[str, Any], dict[str, Any]]]:
    """Pairs reference and candidate trials strictly on task/model/sandbox invariants."""
    ref_idx = _index_rows(reference, "reference")
    cand_idx = _index_rows(candidate, "candidate")
    if set(ref_idx.keys()) != set(cand_idx.keys()):
        missing_in_cand = set(ref_idx.keys()) - set(cand_idx.keys())
        missing_in_ref = set(cand_idx.keys()) - set(ref_idx.keys())
        raise ValueError(
            f"Pairing mismatch: missing_in_candidate={len(missing_in_cand)}, missing_in_reference={len(missing_in_ref)}"
        )

    pairs: list[tuple[dict[str, Any], dict[str, Any]]] = []
    for key in sorted(ref_idx.keys()):
        r = ref_idx[key]
        c = cand_idx[key]
        for inv in INVARIANT_FIELDS:
            if r.get(inv) != c.get(inv):
                raise ValueError(
                    f"Invariant drift for {key!r} on '{inv}': {r.get(inv)!r} != {c.get(inv)!r}"
                )
        pairs.append((r, c))
    return pairs


def check_distinct_artifacts(
    pairs: Sequence[tuple[Mapping[str, Any], Mapping[str, Any]]],
) -> None:
    """Rejects Mehh-vs-Mehh pairs with missing digest or identical binary digest and behavioral argv."""
    for ref, cand in pairs:
        if ref.get("agent") == "mehh" and cand.get("agent") == "mehh":
            ref_bin = ref.get("binary_digest")
            cand_bin = cand.get("binary_digest")
            if not isinstance(ref_bin, str) or not ref_bin.strip():
                raise ValueError(
                    f"Missing binary_digest on reference Mehh trial for task {ref.get('task_id')!r}"
                )
            if not isinstance(cand_bin, str) or not cand_bin.strip():
                raise ValueError(
                    f"Missing binary_digest on candidate Mehh trial for task {cand.get('task_id')!r}"
                )
            same_bin = ref_bin == cand_bin
            if "behavior_argv" not in ref or "behavior_argv" not in cand:
                raise ValueError(
                    f"Missing behavior_argv on Mehh trial for task {ref.get('task_id')!r}"
                )
            ref_argv = ref.get("behavior_argv", ())
            cand_argv = cand.get("behavior_argv", ())
            for side_name, argv in (("reference", ref_argv), ("candidate", cand_argv)):
                if isinstance(argv, (str, bytes)) or not isinstance(argv, Sequence) or not all(isinstance(x, str) for x in argv):
                    raise ValueError(f"Invalid behavior_argv on {side_name} Mehh trial for task {ref.get('task_id')!r}")
            same_argv = extract_behavioral_argv(ref_argv) == extract_behavioral_argv(cand_argv)
            if same_bin and same_argv:
                raise ValueError(
                    f"Non-distinct Mehh artifacts for task {ref.get('task_id')!r}: same binary digest and behavioral argv"
                )


def summarize_workflow_pairs(reference: list[dict], candidate: list[dict]) -> dict:
    """Summarizes paired workflow trials and sets pricing_asymmetry when only one arm has unpriced calls."""
    pairs = pair_trials(reference, candidate)
    check_distinct_artifacts(pairs)
    for ref, cand in pairs:
        for key in ('tier', 'effective_harness_profile', 'raw_harness_profile', 'image_digest', 'manifest_digest'):
            if _require_non_empty(ref, key, 'reference') != _require_non_empty(cand, key, 'candidate'):
                raise ValueError(f'Workflow drift on {key}')
        if type(ref.get('no_mcp')) is not bool or type(cand.get('no_mcp')) is not bool:
            raise ValueError('Workflow trial missing boolean no_mcp')
        if ref['no_mcp'] != cand['no_mcp']:
            raise ValueError('Workflow drift on no_mcp')
        for key in ('build_variant', 'bundle_mechanisms'):
            if ref.get(key) is not None or cand.get(key) is not None:
                raise ValueError(f'Workflow trials require {key}=None')

    ref_lock = pairs[0][0].get('workflow_lock')
    cand_lock = pairs[0][1].get('workflow_lock')
    harbor_agent.validate_workflow_lock(ref_lock)
    harbor_agent.validate_workflow_lock(cand_lock)
    if ref_lock['name'] != 'default' or cand_lock['name'] == 'default':
        raise ValueError('Expected default control and distinct workflow')

    def metrics(rows, lock):
        walls = []
        solved = cached = inputs = unpriced = total_extra_calls = trials_with_extra_calls = 0
        skip_reasons: dict[str, int] = {}
        for row in rows:
            if row['agent'] != 'mehh' or row.get('workflow_lock') != lock:
                raise ValueError('Mixed workflow trials')
            _check_workflow(row, lock, spec=True)
            _check_workflow(row, lock)
            reward = row.get('reward')
            if (row.get('verifier_ok') is not True or type(reward) not in (int, float)
                    or not math.isfinite(reward) or type(row.get('timed_out')) is not bool
                    or row['solved'] != (reward > 0 and not row['timed_out'])):
                raise ValueError('Missing or inconsistent verifier result')
            if type(row.get('wall_ms')) is not int or row['wall_ms'] < 0:
                raise ValueError('Missing or invalid wall time')
            walls.append(row['wall_ms'])
            solved += row['solved']
            tokens = _trial_tokens(row)
            cached += tokens['cached']
            inputs += tokens['input'] + tokens['cached'] + tokens['cache_write']
            wf = row['workflow']
            unpriced += wf['unpriced_calls']
            extra = wf['extra_calls']
            total_extra_calls += extra
            if extra > 0:
                trials_with_extra_calls += 1
            reason = wf['skip_reason']
            if reason is not None:
                skip_reasons[reason] = skip_reasons.get(reason, 0) + 1
        walls.sort()
        total = None if unpriced else math.fsum(_trial_cost(row) for row in rows)
        return dict(**lock, solved=solved, solve_rate=solved / len(rows),
                    p50_ms=_quantile(walls, .5), p95_ms=_quantile(walls, .95),
                    cache_rate=cached / inputs if inputs else None, unpriced_calls=unpriced,
                    total_extra_calls=total_extra_calls,
                    trials_with_extra_calls=trials_with_extra_calls,
                    skip_reasons=dict(sorted(skip_reasons.items())),
                    total_cost_usd=total, cost_per_solved=total / solved if solved and not unpriced else None)

    def summarize_group(group_pairs):
        ref_stats = metrics([r for r, _ in group_pairs], ref_lock)
        cand_stats = metrics([c for _, c in group_pairs], cand_lock)
        wins = sum(c['solved'] and not r['solved'] for r, c in group_pairs)
        losses = sum(r['solved'] and not c['solved'] for r, c in group_pairs)
        return dict(pairs=len(group_pairs), wins=wins, losses=losses, ties=len(group_pairs) - wins - losses,
                    solve_rate_delta=(wins - losses) / len(group_pairs),
                    pricing_asymmetry=bool(ref_stats['unpriced_calls']) != bool(cand_stats['unpriced_calls']),
                    reference=ref_stats, candidate=cand_stats)

    overall = summarize_group(pairs)
    for ref, cand in pairs:
        if list(ref['behavior_argv'])[:-2] != list(cand['behavior_argv'])[:-2]:
            raise ValueError('Non-workflow arguments differ')
    by_suite: dict[str, list[tuple[dict, dict]]] = {}
    for pair in pairs:
        by_suite.setdefault(pair[0]['suite'], []).append(pair)
    overall['suites'] = {suite: summarize_group(by_suite[suite]) for suite in sorted(by_suite)}
    return overall


def _trial_cost(row: Mapping[str, Any]) -> float:
    cost = total_cost_from_usage(row.get("usage"))
    if cost is None:
        raise ValueError(f"Trial {row.get('task_id')} missing numeric usage cost")
    return cost


def _quantile(sorted_vals: list[float], q: float) -> float:
    idx = max(0, min(len(sorted_vals) - 1, int(math.floor(q * (len(sorted_vals) - 1)))))
    return sorted_vals[idx]


def bootstrap_paired(
    pairs: Sequence[tuple[Mapping[str, Any], Mapping[str, Any]]],
    *,
    seed: int = 0,
    resamples: int = 10_000,
    ci_level: float = 0.95,
) -> dict[str, Any]:
    """Task-level paired bootstrap keeping all rounds for each task together."""
    groups: set[tuple[Any, Any]] = set()
    by_task: dict[str, list[tuple[Mapping[str, Any], Mapping[str, Any]]]] = {}
    for pair in pairs:
        r = pair[0]
        groups.add((r.get("suite"), r.get("model")))
        tid = str(r["task_id"])
        by_task.setdefault(tid, []).append(pair)

    if len(groups) > 1:
        raise ValueError(
            f"bootstrap_paired requires a single (suite, model) cohort, got {sorted(groups)!r}"
        )

    if not by_task:
        raise ValueError("Cannot bootstrap empty pairs")

    round_counts = {len(v) for v in by_task.values()}
    if len(round_counts) != 1 or any(row.get('rounds') not in round_counts for pair in pairs for row in pair):
        raise ValueError(f"Incomplete or uneven round counts across tasks: {sorted(round_counts)}")

    task_ids = sorted(by_task.keys())
    rng = random.Random(seed)
    score_diffs: list[float] = []
    cost_diffs: list[float] = []
    undefined_cost = 0

    for _ in range(resamples):
        chosen = [task_ids[rng.randrange(len(task_ids))] for _ in task_ids]
        ref_solved = 0
        cand_solved = 0
        ref_cost = 0.0
        cand_cost = 0.0
        total_trials = 0
        for tid in chosen:
            for r, c in by_task[tid]:
                total_trials += 1
                ref_solved += int(bool(r.get("solved")))
                cand_solved += int(bool(c.get("solved")))
                ref_cost += _trial_cost(r)
                cand_cost += _trial_cost(c)
        score_diffs.append((cand_solved - ref_solved) / total_trials)
        if ref_solved == 0 or cand_solved == 0:
            undefined_cost += 1
        else:
            cost_diffs.append((cand_cost / cand_solved) - (ref_cost / ref_solved))

    score_diffs.sort()
    alpha = (1.0 - ci_level) / 2.0
    score_ci = [_quantile(score_diffs, alpha), _quantile(score_diffs, 1.0 - alpha)]
    if undefined_cost > 0 or not cost_diffs:
        cost_ci: list[float] | None = None
    else:
        cost_diffs.sort()
        cost_ci = [_quantile(cost_diffs, alpha), _quantile(cost_diffs, 1.0 - alpha)]

    return {
        "task_units": len(task_ids),
        "rounds_per_task": next(iter(round_counts)),
        "seed": seed,
        "resamples": resamples,
        "ci_level": ci_level,
        "score_ci_95": score_ci if abs(ci_level - 0.95) < 1e-9 else None,
        "cost_ci_95": cost_ci if abs(ci_level - 0.95) < 1e-9 else None,
        "score_ci": score_ci,
        "cost_ci": cost_ci,
        "undefined_cost_samples": undefined_cost,
    }


_SAFE_STAGE_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]*$")
_WINDOWS_RESERVED_STEMS = (
    {"CON", "PRN", "AUX", "NUL"}
    | {f"COM{i}" for i in range(1, 10)}
    | {f"LPT{i}" for i in range(1, 10)}
)


def _is_windows_reserved_name(part: str) -> bool:
    # Windows strips trailing dots/spaces and treats CON.txt as the CON
    # device; an NTFS ADS hides behind ':stream' in a component.
    if ":" in part:
        return True
    stem = part.rstrip(" .").split(".", 1)[0].upper()
    return stem in _WINDOWS_RESERVED_STEMS
_RAW_FIELDS = (
    "schema_version",
    "task_id",
    "trial",
    "model",
    "provider",
    "tier",
    "build_variant",
    "bundle_mechanisms",
    "raw_harness_profile",
    "effective_harness_profile",
    "solved",
    "exit_status",
    "incomplete_calls",
    "wall_ms",
    "peak_rss_mb",
    "turns",
    "compactions",
    "repetition_loop_events",
    "semantic_loop_events",
    "usage",
)
_REQUIRED_USAGE_KEYS = (*REQUIRED_TOKEN_KEYS, "cost_usd")


def _safe_bench_dir(stage: str) -> Path:
    if not isinstance(stage, str) or not _SAFE_STAGE_RE.fullmatch(stage):
        raise ValueError(f"Invalid benchmark stage name: {stage!r}")
    if _is_windows_reserved_name(stage):
        raise ValueError(f"Invalid benchmark stage name: {stage!r}")
    bench_root = REPO_ROOT / "target" / "bench"
    target = bench_root / stage
    cur = REPO_ROOT
    for part in ("target", "bench", stage):
        cur = cur / part
        _assert_not_symlink_or_reparse(cur, "benchmark")
    if not target.resolve().is_relative_to(bench_root.resolve()):
        raise ValueError(f"Benchmark stage path escapes {bench_root}: {stage!r}")
    return target


def _resolve_contained_path(base: Path, raw_path: str, label: str) -> Path:
    if not isinstance(raw_path, str) or not raw_path.strip() or "\x00" in raw_path:
        raise ValueError(f"Invalid {label} path: {raw_path!r}")
    candidate = Path(raw_path)
    if candidate.is_absolute():
        try:
            rel = candidate.relative_to(base)
        except ValueError as err:
            raise ValueError(f"{label} path escapes {base}: {raw_path!r}") from err
        if ".." in rel.parts:
            raise ValueError(f"{label} path must not contain '..': {raw_path!r}")
    else:
        if candidate.drive or candidate.root:
            raise ValueError(f"{label} path must not be drive-relative or rooted: {raw_path!r}")
        if ".." in candidate.parts:
            raise ValueError(f"{label} path must not contain '..': {raw_path!r}")
        rel = candidate
    for part in rel.parts:
        if _is_windows_reserved_name(part):
            raise ValueError(f"{label} path contains a reserved or ADS component: {raw_path!r}")
    cur = base
    for part in rel.parts:
        cur = cur / part
        _assert_not_symlink_or_reparse(cur, label)
    resolved_base = base.resolve()
    resolved = (base / rel).resolve()
    if not resolved.is_relative_to(resolved_base):
        raise ValueError(f"{label} path escapes {resolved_base}: {raw_path!r}")
    return resolved


def _json_safe(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, Mapping):
        return {str(k): _json_safe(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_json_safe(v) for v in value]
    return str(value)


_RAW_INT_KEYS = (
    "schema_version",
    "trial",
    "exit_status",
    "incomplete_calls",
    "wall_ms",
    "turns",
    "compactions",
    "repetition_loop_events",
    "semantic_loop_events",
)
_RAW_STR_KEYS = (
    "task_id",
    "model",
    "provider",
    "tier",
    "build_variant",
    "bundle_mechanisms",
    "raw_harness_profile",
    "effective_harness_profile",
)


def _sanitize_raw_evidence(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, Mapping):
        return None
    out: dict[str, Any] = {}
    for key in _RAW_INT_KEYS:
        if key in raw:
            val = raw[key]
            out[key] = val if (val is None or type(val) is int) else None
    for key in _RAW_STR_KEYS:
        if key in raw:
            val = raw[key]
            out[key] = val if (val is None or (isinstance(val, str) and len(val) <= 256)) else None
    if "solved" in raw:
        val = raw["solved"]
        out["solved"] = val if (val is None or type(val) is bool) else None
    if "peak_rss_mb" in raw:
        val = raw["peak_rss_mb"]
        out["peak_rss_mb"] = (
            float(val)
            if (type(val) in (int, float) and math.isfinite(float(val)) and float(val) >= 0.0)
            else None
        )
    if "usage" in raw and isinstance(raw["usage"], Mapping):
        clean_usage: dict[str, dict[str, Any]] = {}
        for kind in VALID_CALL_KINDS:
            entry = raw["usage"].get(kind)
            if not isinstance(entry, Mapping):
                continue
            clean_entry: dict[str, Any] = {}
            for key in REQUIRED_TOKEN_KEYS:
                val = entry.get(key)
                clean_entry[key] = val if type(val) is int else None
            cost = entry.get("cost_usd")
            clean_entry["cost_usd"] = (
                float(cost)
                if (type(cost) in (int, float) and math.isfinite(float(cost)) and float(cost) >= 0.0)
                else None
            )
            clean_usage[kind] = clean_entry
        out["usage"] = clean_usage
    if "workflow" in raw:
        try:
            harbor_agent.validate_workflow(raw["workflow"])
        except ValueError as err:
            out["workflow_error"] = harbor_agent._sanitize_stderr(str(err))[:256]
        else:
            out["workflow"] = dict(raw["workflow"])
    return out


def _trial_tokens(row: Mapping[str, Any]) -> dict[str, int]:
    validated = validate_usage_map(row.get("usage"))
    totals = {k: 0 for k in REQUIRED_TOKEN_KEYS}
    for entry in validated.values():
        for key in REQUIRED_TOKEN_KEYS:
            totals[key] += entry[key]
    return totals


def _trial_failure_reason(row: Mapping[str, Any]) -> str:
    if row.get("timed_out"):
        return "timeout"
    if row.get("missing_data"):
        return "missing_data"
    inc = row.get("incomplete_calls")
    if type(inc) is int and inc > 0:
        return "incomplete_calls"
    exit_status = row.get("exit_status")
    if type(exit_status) is int and exit_status != 0:
        return "nonzero_exit"
    return "verifier_failed"


def _side_stats(rows: Sequence[Mapping[str, Any]]) -> tuple[dict[str, int], float | None, dict[str, int]]:
    tokens = {"input": 0, "cached": 0, "cache_write": 0, "output": 0}
    peak_rss: float | None = None
    reasons: dict[str, int] = {}
    for row in rows:
        t = _trial_tokens(row)
        for key in tokens:
            tokens[key] += t[key]
        rss = row.get("peak_rss_mb")
        if type(rss) in (int, float) and math.isfinite(rss) and rss >= 0:
            peak_rss = rss if peak_rss is None else max(peak_rss, float(rss))
        if not row.get("solved"):
            reason = _trial_failure_reason(row)
            reasons[reason] = reasons.get(reason, 0) + 1
    return tokens, peak_rss, reasons


def gate(
    stage: str,
    pairs: Sequence[tuple[Mapping[str, Any], Mapping[str, Any]]],
    *,
    regression_thresholds: Mapping[str, Any] | None = None,
    seed: int = 0,
    resamples: int = 10_000,
) -> dict[str, Any]:
    """Evaluates paired promotion gate; zero solved denominator never passes."""
    if not pairs:
        return {"stage": stage, "pass": False, "reason": "no pairs"}

    tiers = {row.get("tier") for pair in pairs for row in pair}
    if len(tiers) > 1:
        raise ValueError(
            f"gate() requires all paired rows to share a single tier, got {sorted(tiers, key=str)!r}"
        )
    # Direct validation: tier must be a non-empty string and every row must
    # be a well-formed sidecar-shaped trial (valid usage, zero incomplete).
    tier_val = _require_non_empty(pairs[0][0], "tier", stage)
    if not isinstance(tier_val, str):
        raise ValueError(f"{stage} trial has non-string tier: {tier_val!r}")
    for pair in pairs:
        for row in pair:
            validate_sidecar(row)

    check_distinct_artifacts(pairs)
    ref_rows = [r for r, _ in pairs]
    cand_rows = [c for _, c in pairs]
    ref_solved = sum(1 for r in ref_rows if r.get("solved"))
    cand_solved = sum(1 for c in cand_rows if c.get("solved"))
    ref_cost = sum(_trial_cost(r) for r in ref_rows)
    cand_cost = sum(_trial_cost(c) for c in cand_rows)
    wins = sum(1 for r, c in pairs if bool(c.get("solved")) and not bool(r.get("solved")))
    losses = sum(1 for r, c in pairs if bool(r.get("solved")) and not bool(c.get("solved")))
    ties_solved = sum(1 for r, c in pairs if bool(r.get("solved")) and bool(c.get("solved")))
    ties_unsolved = sum(1 for r, c in pairs if not bool(r.get("solved")) and not bool(c.get("solved")))
    ref_tokens, ref_rss, ref_reasons = _side_stats(ref_rows)
    cand_tokens, cand_rss, cand_reasons = _side_stats(cand_rows)
    diagnostics: dict[str, Any] = {
        "win_loss": {
            "wins": wins,
            "losses": losses,
            "ties_solved": ties_solved,
            "ties_unsolved": ties_unsolved,
        },
        "tokens": {"ref": ref_tokens, "cand": cand_tokens},
        "peak_rss_mb": {"ref": ref_rss, "cand": cand_rss},
        "failure_reasons": {"ref": ref_reasons, "cand": cand_reasons},
    }

    if ref_solved == 0 or cand_solved == 0:
        return {
            "stage": stage,
            "pass": False,
            "reason": "zero solved trials",
            "ref_solved": ref_solved,
            "cand_solved": cand_solved,
            **diagnostics,
        }

    ref_cps = ref_cost / ref_solved
    cand_cps = cand_cost / cand_solved
    score_ok = cand_solved >= ref_solved
    cost_ok = cand_cps <= ref_cps
    if stage == "C" and pairs[0][0].get('tier') == 'frontier':
        cost_ok = cand_cps < ref_cps

    verdict: dict[str, Any] = {
        "stage": stage,
        "pass": bool(score_ok and cost_ok),
        "ref_solved": ref_solved,
        "cand_solved": cand_solved,
        "ref_cost_per_solved": ref_cps,
        "cand_cost_per_solved": cand_cps,
        "pairs": len(pairs),
        "status": "pass" if (score_ok and cost_ok) else "fail",
        **diagnostics,
    }
    thresholds = regression_thresholds or {}
    score_thr = thresholds.get('score_pp')
    cost_thr = thresholds.get('cost_per_solved_pct')
    if not all(type(v) in (int, float) and math.isfinite(v) and v > 0 for v in (score_thr, cost_thr)):
        return {**verdict, 'pass': False, 'status': 'inconclusive' if verdict['pass'] else 'fail',
                'reason': 'missing or invalid regression thresholds'}
    ci = verdict['bootstrap_95'] = bootstrap_paired(pairs, seed=seed, resamples=resamples)
    if stage.startswith('3-') and stage not in ('3-bundle', '3-final'):
        ci = verdict['bootstrap_9875'] = bootstrap_paired(
            pairs, seed=seed, resamples=resamples, ci_level=0.9875
        )
    if verdict['pass'] and (
        ci['score_ci'][0] <= -score_thr / 100
        or ci['cost_ci'] is None
        or (ref_cps > 0 and ci['cost_ci'][1] >= ref_cps * cost_thr / 100)
        or (ref_cps == 0 and ci['cost_ci'][1] > 0)
    ):
        verdict.update({'status': 'inconclusive', 'pass': False})
    return verdict


_KNOWN_BEHAVIOR_FLAGS = {
    "-p",
    "--mode",
    "--harness-profile",
    "--provider",
    "--model",
    "--bench-summary",
    "--session-id",
    "--thinking",
    "--no-mcp",
}
_VALUE_TAKING_BEHAVIOR_FLAGS = {
    "--mode",
    "--harness-profile",
    "--provider",
    "--model",
    "--bench-summary",
    "--session-id",
    "--thinking",
    "--tools",
}
_SINGLE_VALUE_BEHAVIOR_FLAGS = (
    "--tools",
    "--harness-profile",
    "--provider",
    "--model",
    "--thinking",
    "--mode",
)


def _verify_behavioral_flags(row: Mapping[str, Any], resolved: Mapping[str, Any], label: str) -> None:
    if "raw_harness_profile" not in row:
        raise ValueError(f"{label} missing required raw_harness_profile")
    if row["raw_harness_profile"] != resolved["profile"]:
        raise ValueError(
            f"{label} raw_harness_profile mismatch: expected {resolved['profile']!r}, got {row['raw_harness_profile']!r}"
        )
    if "behavior_argv" not in row:
        raise ValueError(f"{label} missing required behavior_argv")
    argv = row.get("behavior_argv")
    if argv is None:
        raise ValueError(f"{label} missing required behavior_argv")
    if isinstance(argv, (str, bytes)) or not isinstance(argv, Sequence) or not all(isinstance(x, str) for x in argv):
        raise ValueError(f"{label} has invalid behavior_argv")
    # Strict flag parser: every flag token must be a known Mehh flag or a
    # flag the resolved variant itself requires via extra_argv. Consume the
    # value token of value-taking flags so values like "--no-mcp" cannot be
    # misparsed as standalone flags.
    if any(tok.startswith("--no-mcp=") for tok in argv):
        raise ValueError(f"{label} '--no-mcp' must not carry a value")
    norm_argv = extract_behavioral_argv(list(argv), strip_argv0=False)
    extra = resolved.get("extra_argv") or []
    norm_extra = extract_behavioral_argv([tok for tok in extra if isinstance(tok, str)], strip_argv0=False)
    allowed_flags = _KNOWN_BEHAVIOR_FLAGS | {
        tok.split("=", 1)[0]
        for tok in norm_extra
        if tok.startswith("-")
    }
    extra_value_flags = {
        norm_extra[i]
        for i in range(len(norm_extra) - 1)
        if norm_extra[i].startswith("-") and not norm_extra[i + 1].startswith("-")
    }
    value_flags = _VALUE_TAKING_BEHAVIOR_FLAGS | extra_value_flags
    flag_values: dict[str, list[str]] = {}
    bool_flags: set[str] = set()
    has_no_mcp = False
    i_tok = 0
    while i_tok < len(norm_argv):
        token = norm_argv[i_tok]
        if token.startswith("-") and token not in ("-", "--"):
            if "=" in token:
                flag_name, flag_val = token.split("=", 1)
                if flag_name not in allowed_flags:
                    raise ValueError(f"{label} has unknown behavioral flag {token!r}")
                flag_values.setdefault(flag_name, []).append(flag_val)
            else:
                if token not in allowed_flags:
                    raise ValueError(f"{label} has unknown behavioral flag {token!r}")
                if token == "--no-mcp":
                    has_no_mcp = True
                elif token in value_flags:
                    if i_tok + 1 >= len(norm_argv):
                        raise ValueError(f"{label} has dangling {token!r} flag")
                    flag_values.setdefault(token, []).append(norm_argv[i_tok + 1])
                    i_tok += 1
                else:
                    bool_flags.add(token)
        else:
            raise ValueError(f"{label} has unexpected positional behavioral argument {token!r}")
        i_tok += 1
    for single_flag in _SINGLE_VALUE_BEHAVIOR_FLAGS:
        vals = flag_values.get(single_flag, [])
        if len(vals) > 1:
            raise ValueError(f"{label} has duplicate {single_flag!r} flags: {vals!r}")
    tools_vals = flag_values.get("--tools", [])
    profile_vals = flag_values.get("--harness-profile", [])
    if len(profile_vals) != 1 or profile_vals[0] != resolved["profile"]:
        raise ValueError(
            f"{label} '--harness-profile' mismatch: expected {resolved['profile']!r}, got {profile_vals!r}"
        )
    if resolved.get("no_mcp") and not has_no_mcp:
        raise ValueError(f"{label} missing required '--no-mcp' flag")
    if not resolved.get("no_mcp") and has_no_mcp:
        raise ValueError(f"{label} has unexpected '--no-mcp' flag")
    expected_tools: list[str] = []
    i_ex = 0
    while i_ex < len(norm_extra):
        flag = norm_extra[i_ex]
        if flag == "--tools" and i_ex + 1 < len(norm_extra):
            expected_tools.append(norm_extra[i_ex + 1])
            i_ex += 2
            continue
        if flag.startswith("-") and i_ex + 1 < len(norm_extra) and not norm_extra[i_ex + 1].startswith("-"):
            val = norm_extra[i_ex + 1]
            if val not in flag_values.get(flag, []):
                raise ValueError(f"{label} missing required behavioral flag {flag} {val}")
            i_ex += 2
        elif flag == "--no-mcp":
            if not has_no_mcp:
                raise ValueError(f"{label} missing required behavioral flag {flag}")
            i_ex += 1
        else:
            if flag not in bool_flags and flag not in flag_values:
                raise ValueError(f"{label} missing required behavioral flag {flag}")
            i_ex += 1
    if tools_vals != expected_tools:
        raise ValueError(
            f"{label} '--tools' mismatch: expected {expected_tools!r}, got {tools_vals!r}"
        )


def _partition_rows_by_cohort(
    rows: Sequence[Mapping[str, Any]], stage: str, cohort: str, guided_tiers: bool,
) -> dict[tuple[str, ...], list[dict[str, Any]]]:
    groups: dict[tuple[str, ...], list[dict[str, Any]]] = {}
    variant = 'bundle' if stage == '3-final' else stage[2:] if stage.startswith('3-') else 'mehh'
    for row in rows:
        if row.get('agent') != 'mehh' or row.get('variant') != variant or row.get('cohort', 'default') != cohort:
            continue
        tier = _require_non_empty(row, 'tier', stage)
        if guided_tiers and tier == 'frontier' and stage == 'C':
            continue
        resolved = resolve_variant(stage, variant, tier, cohort=cohort)
        verify_build_selector(resolved['build_variant'], row.get('build_variant'))
        _verify_behavioral_flags(row, resolved, f"{stage}/{variant}/{tier}")
        key = (cohort, tier, row['suite'], row['provider'], row['model'])
        groups.setdefault(key, []).append(dict(row))
    return groups


def _partition_frontier_ablation(
    rows: Sequence[Mapping[str, Any]], variant: str,
) -> dict[tuple[str, ...], list[dict[str, Any]]]:
    groups: dict[tuple[str, ...], list[dict[str, Any]]] = {}
    for row in rows:
        if row.get('agent') != 'mehh' or row.get('variant') != variant:
            continue
        if row.get('cohort', 'default') != 'default':
            continue
        tier = _require_non_empty(row, 'tier', 'C')
        if tier != 'frontier':
            raise ValueError(f"Variant {variant!r} is only allowed on frontier tier, got {tier!r}")
        resolved = resolve_variant('C', variant, tier, cohort='default')
        verify_build_selector(resolved['build_variant'], row.get('build_variant'))
        _verify_behavioral_flags(row, resolved, f"C/{variant}/{tier}")
        key = ('default', tier, row['suite'], row['provider'], row['model'])
        groups.setdefault(key, []).append(dict(row))
    return groups


def _baseline_inputs(manifest, path):
    if manifest.get('status') != 'READY' or manifest.get('blocked_reasons'):
        raise ValueError('Manifest is not approved for execution')
    if manifest['harbor_revision'] != harbor_agent.HARBOR_REVISION:
        raise ValueError('Unsupported Harbor revision')
    if manifest['holdout']['count'] != 10 or type(manifest['timeout_s']) is not int or manifest['timeout_s'] <= 0:
        raise ValueError('Invalid holdout count or timeout')
    for key in ('score_pp', 'cost_per_solved_pct'):
        v = manifest['regression_thresholds'][key]
        if type(v) not in (float, int) or not math.isfinite(v) or v <= 0:
            raise ValueError('Unapproved regression thresholds')
    for digest in (manifest['holdout']['digest'], manifest['sandbox_digest'], manifest['pricing_digest']):
        if not re.fullmatch('sha256:[a-f0-9]{64}', digest):
            raise ValueError('Missing pinned digest')
    dev = manifest['dev']
    dev_path = _resolve_contained_path(path.parent, dev['path'], 'dev manifest')
    fixtures = [json.loads(line) for line in dev_path.read_text(encoding='utf-8').splitlines()]
    if dev['count'] != 20 or dev['rounds'] != 3 or len(fixtures) != 20 or any(
            sum(f['group'] == group for f in fixtures) != 5
            for group in ('bugfix', 'retrieval', 'shell', 'multifile')):
        raise ValueError('Expected 4 groups of 5 dev tasks with 3 rounds')
    dev_digest = sha256_file(dev_path)
    tasks = [
        ('dev', f['task_id'],
         _resolve_contained_path(dev_path.parent, f['path'], f"dev task {f['task_id']}"),
         f['image_digest'], dev_digest, 3)
        for f in fixtures
    ]
    for suite in ('terminal_bench', 'swe_bench_verified'):
        cfg = manifest['official_suites'][suite]
        ids = cfg['task_ids']
        if len(ids) != 50 or cfg['count'] != 50 or type(cfg['rounds']) is not int or cfg['rounds'] < 2:
            raise ValueError('Expected 50 pinned tasks and multiple rounds per official suite')
        revision = _require_non_empty(cfg, 'dataset_revision', suite)
        suite_dir = _resolve_contained_path(path.parent, cfg['path'], f'official suite {suite}')
        for tid in ids:
            if not re.fullmatch(r'[A-Za-z0-9_][A-Za-z0-9_.-]*', tid):
                raise ValueError('Invalid task ID or image digest')
            folder = _resolve_contained_path(suite_dir, tid, f'task {tid}')
            tasks.append((suite, tid, folder, cfg['image_digests'][tid], revision, cfg['rounds']))
    if len({(suite, tid) for suite, tid, *_ in tasks}) != len(tasks):
        raise ValueError('Duplicate task ID')
    for _, tid, folder, digest, _, _ in tasks:
        if not re.fullmatch(r'[A-Za-z0-9_][A-Za-z0-9_.-]*', tid) or not re.fullmatch('sha256:[a-f0-9]{64}', digest):
            raise ValueError('Invalid task ID or image digest')
        task_toml = folder / 'task.toml'
        tests_dir = folder / 'tests'
        test_sh = tests_dir / 'test.sh'
        if _is_symlink_or_reparse(task_toml) or _is_symlink_or_reparse(tests_dir) or _is_symlink_or_reparse(test_sh):
            raise ValueError(f'Symlink or reparse point not allowed in task {tid}')
        config = tomllib.loads(task_toml.read_text(encoding='utf-8'))
        if not config['environment']['docker_image'].endswith('@' + digest) or not test_sh.is_file():
            raise ValueError(f'Unpinned image or missing verifier: {tid}')
    return tasks


def _baseline_matrix(manifest, path, suite_filter=None, variant=None, tier_filter=None):
    tasks = _baseline_inputs(manifest, path)
    manifest_hash = sha256_file(path)
    for tier in ('frontier', 'standard', 'compact'):
        if tier_filter and tier_filter != tier:
            continue
        model = manifest['models'].get(tier)
        if not model and tier == 'compact':
            continue
        provider, name, reasoning = (_require_non_empty(model, k, tier) for k in ('provider', 'model', 'reasoning'))
        for agent in ([variant] if variant else ['mehh', 'pi', 'freehand']):
            resolved = resolve_variant('A', agent, tier)
            artifact = manifest['artifacts'][agent]
            binary = _resolve_contained_path(path.parent, artifact['path'], f'artifact {agent}')
            if (sha256_file(binary) != artifact['binary_digest'] or not re.fullmatch('[0-9a-f]{40}', artifact['commit'])
                    or not re.fullmatch('sha256:[a-f0-9]{64}', artifact['diff_digest'])):
                raise ValueError(f'Invalid pinned artifact: {agent}')
            if agent == 'mehh':
                argv = build_mehh_argv('/tmp/bench-agent', profile='auto', provider=provider, model=name,
                                       thinking=reasoning, summary_path='/tmp/bench-summary.json')[1:]
            else:
                # External adapters implement the same stdin/summary contract, without Mehh profile flags.
                argv = build_external_argv(provider=provider, model=name,
                                           thinking=reasoning, summary_path='/tmp/bench-summary.json')
            for suite, tid, folder, image, revision, rounds in tasks:
                if suite == 'dev' and agent != 'mehh':
                    continue
                if suite_filter and suite_filter != ('dev' if suite == 'dev' else 'harbor'):
                    continue
                for trial in range(1, rounds + 1):
                    yield folder, dict(**resolved, variant=agent, tier=tier, suite=suite, task_id=tid,
                        trial=trial, rounds=rounds, model=name, provider=provider, reasoning=reasoning,
                        revision=revision, image_digest=image, sandbox_digest=manifest['sandbox_digest'],
                        pricing_digest=manifest['pricing_digest'], timeout_s=manifest['timeout_s'],
                        manifest_digest=manifest_hash, binary=str(binary), binary_digest=artifact['binary_digest'],
                        behavior_argv=argv)


def _check_workflow(row, lock=None, *, spec=False):
    for field in ('behavior_argv', 'extra_argv', 'argv'):
        argv = row.get(field, [])
        if isinstance(argv, (str, bytes)) or not isinstance(argv, Sequence) or not all(isinstance(arg, str) for arg in argv):
            raise ValueError(
                f'Invalid workflow argv in {field}: expected sequence of str, got {type(argv).__name__}'
            )
        argv = list(argv)
        flags = [i for i, arg in enumerate(argv) if arg.split('=', 1)[0] == '--workflow']
        if flags or (spec and lock and field == 'behavior_argv'):
            if not lock or flags != [len(argv) - 2] or argv[-2:] != ['--workflow', lock['name']]:
                raise ValueError('Unexpected workflow argv')
    if lock is None:
        if 'workflow' in row or 'workflow_lock' in row:
            raise ValueError('Workflow evidence outside workflow experiment')
        return
    harbor_agent.validate_workflow_lock(lock)
    if not spec:
        marker = row.get('workflow')
        harbor_agent.validate_workflow(marker)
        if any(marker[k] != lock[k] for k in lock):
            raise ValueError('Workflow lock mismatch')


def _raw_metrics(raw, workflow_lock=None):
    if raw is None:
        return None
    if not isinstance(raw, Mapping):
        raise ValueError('Invalid raw trial object')
    _check_workflow(raw, workflow_lock)
    fields = ('workflow', 'schema_version', 'task_id', 'trial', 'model', 'provider', 'tier', 'build_variant',
              'bundle_mechanisms', 'raw_harness_profile', 'effective_harness_profile', 'solved', 'exit_status',
              'incomplete_calls', 'wall_ms', 'peak_rss_mb', 'turns', 'compactions',
              'repetition_loop_events', 'semantic_loop_events')
    data = {k: raw[k] for k in fields if k in raw}
    data['usage'] = validate_usage_map(raw.get('usage'))
    if 'incomplete_calls' not in data or type(data['incomplete_calls']) is not int or data['incomplete_calls'] < 0:
        raise ValueError('Invalid trial counter: incomplete_calls')
    for k in ('trial', 'exit_status', 'wall_ms', 'turns', 'compactions', 'repetition_loop_events'):
        if k in data and (type(data[k]) is not int or data[k] < 0):
            raise ValueError(f'Invalid trial counter: {k}')
    if 'trial' in data and data['trial'] < 1:
        raise ValueError('Invalid trial counter: trial must be >= 1')
    if 'semantic_loop_events' in data and data['semantic_loop_events'] is not None:
        if type(data['semantic_loop_events']) is not int or data['semantic_loop_events'] < 0:
            raise ValueError('Invalid semantic_loop_events counter')
    if 'schema_version' in data and (type(data['schema_version']) is not int or data['schema_version'] != 1):
        raise ValueError('Invalid schema_version')
    if 'solved' in data and data['solved'] is not None and type(data['solved']) is not bool:
        raise ValueError('Invalid solved flag')
    for k in ('task_id', 'model', 'provider', 'tier', 'build_variant', 'bundle_mechanisms',
              'raw_harness_profile', 'effective_harness_profile'):
        if k in data and data[k] is not None and (
                not isinstance(data[k], str) or not data[k].strip() or len(data[k]) > 256):
            raise ValueError(f'Invalid {k}')
    if data.get('tier') is not None and data['tier'] not in ('frontier', 'standard', 'compact'):
        raise ValueError(f"Invalid tier: {data['tier']!r}")
    if data.get('raw_harness_profile') is not None and data['raw_harness_profile'] not in ('auto', 'minimal', 'guided'):
        raise ValueError(f"Invalid raw_harness_profile: {data['raw_harness_profile']!r}")
    if data.get('effective_harness_profile') is not None and data['effective_harness_profile'] not in ('auto', 'minimal', 'guided'):
        raise ValueError(f"Invalid effective_harness_profile: {data['effective_harness_profile']!r}")
    rss = data.get('peak_rss_mb')
    if rss is not None and (type(rss) not in (float, int) or not math.isfinite(rss) or rss < 0):
        raise ValueError('Invalid peak RSS')
    return data


_JOIN_REQUIRED_SIDECAR_KEYS = (
    'schema_version',
    'task_id',
    'trial',
    'model',
    'provider',
    'build_variant',
    'raw_harness_profile',
    'solved',
    'usage',
    'exit_status',
    'wall_ms',
    'peak_rss_mb',
)


def _join_trial(spec, raw, reward, timeout):
    lock = spec.get('workflow_lock')
    _check_workflow(spec, lock, spec=True)
    if raw is not None:
        _check_workflow(raw, lock)
    if type(timeout) is not bool:
        raise ValueError('Invalid timeout flag')
    if reward is not None and (type(reward) not in (int, float) or not math.isfinite(reward)):
        raise ValueError('Invalid verifier reward')
    score = harbor_agent.score_harbor_trial(sidecar=raw, reward=reward, verifier_ok=reward is not None, timed_out=timeout)
    row = {k: v for k, v in spec.items() if k != 'binary'}
    if raw is not None:
        validate_sidecar(raw)
        missing = [k for k in _JOIN_REQUIRED_SIDECAR_KEYS if k not in raw]
        if missing:
            raise ValueError(f'Sidecar missing required fields: {missing}')
        if raw['schema_version'] != 1 or raw['solved'] is not None or raw['raw_harness_profile'] != spec['profile']:
            raise ValueError('Invalid raw trial schema or profile')
        for key in ('task_id', 'trial', 'model', 'provider', 'build_variant'):
            if raw[key] != spec[key]:
                raise ValueError(f'Sidecar mismatch: {key}')
        if raw.get('tier') is not None and raw['tier'] != spec['tier']:
            raise ValueError('Sidecar mismatch: tier')
        validate_usage_map(raw['usage'])
        row.update({k: raw[k] for k in ('schema_version', 'raw_harness_profile', 'usage', 'exit_status', 'wall_ms', 'peak_rss_mb')})
        for key in ('workflow', 'effective_harness_profile', 'semantic_loop_events', 'turns', 'compactions', 'repetition_loop_events'):
            if key in raw:
                row[key] = raw[key]
    return {**row, **score}


def _pilot_output_dir(args: argparse.Namespace) -> Path:
    if args.tier not in (None, "frontier", "standard", "compact"):
        raise ValueError(f"Invalid pilot tier: {args.tier!r}")
    if type(args.trial) is not int or args.trial < 1:
        raise ValueError(f"Invalid pilot trial: {args.trial!r}")
    tier_seg = args.tier or "all"
    for name, val in (("stage", args.stage), ("variant", args.variant), ("task_id", args.task_id)):
        s = str(val)
        if (
            not s
            or "/" in s
            or "\\" in s
            or ".." in s
            or s.endswith((".", " "))
            or _is_windows_reserved_name(s)
        ):
            raise ValueError(f"Invalid pilot {name}: {val!r}")
    seg = f"{args.stage}-{args.variant}-{tier_seg}-{args.task_id}-{args.trial}"
    if _is_windows_reserved_name(seg) or seg.endswith('.'):
        raise ValueError(f"Invalid pilot directory name: {seg!r}")
    cur = REPO_ROOT
    for part in ("target", "bench", "pilots", seg):
        cur = cur / part
        _assert_not_symlink_or_reparse(cur, "pilot output")
    pilots_root = (REPO_ROOT / "target" / "bench" / "pilots").resolve()
    if not cur.resolve().is_relative_to(pilots_root):
        raise ValueError(f"Pilot output escapes pilots root: {cur}")
    return cur


def _write_text_atomic(target: Path, content: str, label: str) -> None:
    _assert_not_symlink_or_reparse(target.parent, f"{label} dir")
    _assert_not_symlink_or_reparse(target, label)
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=target.parent,
            prefix=f".{target.name}.",
            suffix=".tmp",
            delete=False,
        ) as handle:
            tmp_path = Path(handle.name)
            handle.write(content)
            handle.flush()
        _assert_not_symlink_or_reparse(tmp_path, f"{label} temp")
        for attempt in range(12):
            try:
                os.replace(tmp_path, target)
                tmp_path = None
                return
            except PermissionError:
                if attempt == 11:
                    raise
                time.sleep(min(0.05, 0.005 * (attempt + 1)))
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)


def _workflow_jobs(manifest, path, suite, tier, lock):
    for folder, spec in _baseline_matrix(manifest, path, suite, 'mehh', tier):
        spec['profile'] = 'guided'
        spec['workflow_lock'] = lock
        spec['extra_argv'] = ['--workflow', lock['name']]
        spec['behavior_argv'] = build_mehh_argv(
            '/tmp/bench-agent', profile='guided', provider=spec['provider'], model=spec['model'],
            thinking=spec['reasoning'], summary_path='/tmp/bench-summary.json', extra_argv=spec['extra_argv'])[1:]
        yield folder, spec


def _cmd_workflow(args):
    _assert_not_symlink_or_reparse(args.config, 'workflow config')
    config = json.loads(args.config.read_text(encoding='utf-8'))
    if not isinstance(config, dict) or set(config) != {'reference', 'candidate'}:
        raise ValueError("Workflow config must be a JSON object with exact keys 'reference' and 'candidate'")
    for side in ('reference', 'candidate'):
        harbor_agent.validate_workflow_lock(config[side])
    if config['reference']['name'] != 'default' or config['candidate']['name'] == 'default':
        raise ValueError('Expected explicit default control and distinct workflow')
    manifest = load_manifest(args.manifest)
    if args.execute and (manifest.get("status") != "READY" or manifest.get("blocked_reasons")):
        sys.stderr.write(
            f"BLOCKED: cannot execute workflow {args.execute}: status={manifest.get('status')!r} reasons={manifest.get('blocked_reasons')}\n"
        )
        return 2
    experiment = hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest()[:16]
    results = []
    for side in ('reference', 'candidate'):
        if args.execute and args.execute != side:
            continue
        out = _safe_bench_dir(f'workflow-{experiment}-{args.suite}-{args.tier}-{side}')
        jobs = list(_workflow_jobs(manifest, args.manifest, args.suite, args.tier, config[side]))
        if args.execute:
            return asyncio.run(_execute_jobs(jobs, out, config[side]))
        if not out.is_dir():
            sys.stderr.write(
                f"Missing workflow evidence directory for side {side!r}: {out}\n"
                f"Run with --execute reference and --execute candidate first (missing {side!r}).\n"
            )
            return 2
        for name in ('trials.json', 'raw.jsonl'):
            _assert_not_symlink_or_reparse(out / name, name)
        if os.path.lexists(out / 'running.lock'):
            raise ValueError('Trial execution still active')
        rows = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
        lines = (out / 'raw.jsonl').read_text(encoding='utf-8').splitlines()
        for (_, spec), row, line in zip(jobs, rows, lines, strict=True):
            record = json.loads(line)
            if not isinstance(record, dict) or set(record) != {'raw', 'reward', 'timeout'}:
                raise ValueError('Invalid or modified workflow evidence')
            if (record['raw'] != _raw_metrics(record['raw'], config[side])
                    or row != _join_trial(spec, **record)):
                raise ValueError('Invalid or modified workflow evidence')
        results.append(rows)
    print(json.dumps(summarize_workflow_pairs(*results), allow_nan=False))
    return 0


async def _execute_a(args, manifest):
    if args.stage != 'A' or args.suite == 'holdout' or args.cohort != 'default':
        raise ValueError('Only Baseline-A dev and Harbor trials are enabled')
    jobs = list(_baseline_matrix(manifest, args.manifest, args.suite, args.variant, args.tier))
    pilot = args.task_id is not None
    if pilot:
        jobs = [(f, s) for f, s in jobs if s['task_id'] == args.task_id and s['trial'] == args.trial]
        if len(jobs) != 1:
            raise ValueError(f'Pilot selector must match exactly 1 trial, matched {len(jobs)}')
        out = _pilot_output_dir(args)
    else:
        out = _safe_bench_dir('A')
    return await _execute_jobs(jobs, out)


async def _execute_jobs(jobs, out, workflow_lock=None):
    if not jobs:
        raise ValueError('No eligible trials')
    out.mkdir(parents=True, exist_ok=True)
    journal = out / 'raw.jsonl'
    trials = out / 'trials.json'
    _assert_not_symlink_or_reparse(journal, 'raw journal')
    _assert_not_symlink_or_reparse(trials, 'trials')
    _assert_not_symlink_or_reparse(out / 'running.lock', 'running lock')
    with (out / 'running.lock').open('x') as lock:
        rows: list[dict[str, Any]] = []
        trials_dirty = False
        try:
            rows = json.loads(trials.read_text(encoding='utf-8')) if trials.exists() else []
            if rows and not journal.exists():
                raise ValueError('Missing raw journal for existing trials; refusing to continue')
            if journal.exists() and len(journal.read_bytes().splitlines()) != len(rows):
                raise ValueError('Interrupted run: reconcile raw evidence before retrying')
            if rows:
                for row, line in zip(rows, journal.read_text(encoding='utf-8').splitlines(), strict=True):
                    _check_workflow(row, workflow_lock)
                    raw = json.loads(line)['raw']
                    if raw is not None:
                        _check_workflow(raw, workflow_lock)
            seen = {(r['agent'], r['tier'], *_pair_key(r)) for r in rows}
            if any((s['agent'], s['tier'], *_pair_key(s)) in seen for _, s in jobs):
                raise ValueError('Refusing to rerun existing trials')
            if any(r['manifest_digest'] != jobs[0][1]['manifest_digest'] for r in rows):
                raise ValueError('Manifest changed between runs')
            last_flush = time.monotonic()
            pending_flush_rows = 0
            with journal.open('a', encoding='utf-8') as stream:
                for folder, spec in jobs:
                    harbor_err: ValueError | None = None
                    try:
                        raw_orig, reward, timeout = await harbor_agent.run_trial(folder, spec)
                    except HarborTrialError as err:
                        harbor_err = err
                        raw_orig, reward, timeout = err.raw, err.reward, err.timeout
                    raw_err: ValueError | None = None
                    try:
                        raw_clean = _raw_metrics(raw_orig, workflow_lock)
                    except ValueError as err:
                        raw_err = err
                        raw_clean = _sanitize_raw_evidence(raw_orig)
                    evidence = dict(
                        raw=raw_clean,
                        reward=_json_safe(reward),
                        timeout=timeout if type(timeout) is bool else bool(timeout),
                    )
                    if harbor_err is not None:
                        evidence['harbor_error'] = str(harbor_err)
                    if harbor_err is not None:
                        join_err: ValueError | None = harbor_err
                        row = None
                    elif raw_err is not None:
                        join_err = raw_err
                        row = None
                    else:
                        try:
                            row = _join_trial(spec, raw_clean, reward, timeout)
                            join_err = None
                        except ValueError as err:
                            join_err = err
                            row = None
                    if row is None:
                        reward_ok = (
                            reward is not None
                            and type(reward) in (int, float)
                            and math.isfinite(reward)
                        )
                        score = harbor_agent.score_harbor_trial(
                            sidecar=raw_clean if isinstance(raw_clean, Mapping) else None,
                            reward=reward if reward_ok else None,
                            verifier_ok=reward_ok,
                            timed_out=timeout if type(timeout) is bool else False,
                        )
                        score['missing_data'] = True
                        score['validation_error'] = str(join_err)
                        row = {k: v for k, v in spec.items() if k != 'binary'}
                        if isinstance(raw_clean, Mapping):
                            for key in (
                                'schema_version',
                                'raw_harness_profile',
                                'usage',
                                'exit_status',
                                'wall_ms',
                                'peak_rss_mb',
                                'effective_harness_profile',
                                'semantic_loop_events',
                                'turns',
                                'compactions',
                                'repetition_loop_events',
                                'workflow',
                            ):
                                if key in raw_clean:
                                    row[key] = raw_clean[key]
                        row = {**row, **score}
                    stream.write(json.dumps(evidence, allow_nan=False) + '\n')
                    stream.flush()
                    rows.append(row)
                    trials_dirty = True
                    pending_flush_rows += 1
                    now_mono = time.monotonic()
                    if row['missing_data'] or pending_flush_rows >= 50 or (now_mono - last_flush) >= 1.0:
                        _write_text_atomic(trials, json.dumps(rows, allow_nan=False), 'trials')
                        trials_dirty = False
                        pending_flush_rows = 0
                        last_flush = now_mono
                    if row['missing_data']:
                        break
            if trials_dirty:
                _write_text_atomic(trials, json.dumps(rows, allow_nan=False), 'trials')
                trials_dirty = False
            return 2 if rows[-1]['missing_data'] else 0
        finally:
            try:
                if trials_dirty:
                    _write_text_atomic(trials, json.dumps(rows, allow_nan=False), 'trials')
            finally:
                lock.close()
                (out / 'running.lock').unlink(missing_ok=True)


def _cmd_run(args: argparse.Namespace) -> int:
    if (args.task_id is None) != (args.trial is None):
        raise ValueError('--task-id and --trial must be provided together')
    if args.trial is not None and args.trial < 1:
        raise ValueError('--trial must be >= 1')
    manifest = load_manifest(args.manifest)
    if args.tier:
        tiers = [args.tier]
    else:
        tiers = ["frontier", "standard"]
        if isinstance(manifest.get("models"), Mapping) and manifest["models"].get("compact"):
            tiers.append("compact")
    if args.suite == "holdout":
        check_holdout_access(args.stage, lambda: None)
    if args.execute and (args.stage != "A" or args.suite == "holdout" or args.cohort != "default"):
        raise ValueError("Only Baseline-A dev and Harbor trials are enabled")

    plan = []
    for tier in tiers:
        try:
            resolved = resolve_variant(args.stage, args.variant, tier, cohort=args.cohort)
            plan.append({"tier": tier, **resolved})
        except ValueError as err:
            if args.tier:
                raise
            plan.append({"tier": tier, "skipped": str(err)})

    payload: dict[str, Any] = {
        "mode": "execute" if args.execute else "dry-run",
        "stage": args.stage,
        "suite": args.suite,
        "manifest_status": manifest.get("status"),
        "variants": plan,
    }
    if args.task_id is not None:
        if not re.fullmatch(r'[A-Za-z0-9_][A-Za-z0-9_.-]*', args.task_id):
            raise ValueError('Invalid --task-id')
        payload["pilot"] = {"task_id": args.task_id, "trial": args.trial}
        if any("skipped" not in entry for entry in plan):
            payload["output_dir"] = str(_pilot_output_dir(args))

    if args.execute and (manifest.get("status") != "READY" or manifest.get("blocked_reasons")):
        sys.stderr.write(
            f"BLOCKED: cannot execute stage {args.stage}: status={manifest.get('status')!r} reasons={manifest.get('blocked_reasons')}\n"
        )
        return 2
    if args.stage == "3-final" and args.suite == "holdout":
        if manifest.get("status") != "READY" or manifest.get("blocked_reasons"):
            sys.stderr.write(
                f"BLOCKED: cannot authorize stage 3-final holdout: status={manifest.get('status')!r} reasons={manifest.get('blocked_reasons')}\n"
            )
            return 2
        if args.receipt is None or args.verdicts is None:
            raise ValueError("Stage '3-final' holdout requires --verdicts and external --receipt")
        # Dry-run must never consume the one-time custodian receipt: claiming
        # it is reserved for the real execute path. A dry-run only validates
        # that --verdicts/--receipt were supplied (checks above).
        if args.execute:
            _assert_not_symlink_or_reparse(args.verdicts, "verdicts")
            verdicts_data = json.loads(args.verdicts.read_text(encoding="utf-8"))
            seal_digest = str(((manifest.get("holdout") or {}).get("digest")) or "")
            authorize_final(verdicts_data, seal_digest, args.receipt)
    print(json.dumps(payload, indent=2))
    if args.execute:
        return asyncio.run(_execute_a(args, manifest))
    return 0


def perf_gate(
    ref_payload: Mapping[str, Any],
    cand_payload: Mapping[str, Any],
) -> dict[str, Any]:
    """Evaluates Phase 1A offline microbench thresholds against Baseline-A.

    At 200 turns: median wall <= 0.80x ref, total clones <= 0.50x ref,
    total allocations <= 0.50x ref, and no per-source counter regression.
    At 10 turns: no metric (wall or counter) may exceed ref.
    """
    validate_micro_scope_match(ref_payload["raw"], cand_payload["raw"])

    def _recomputed_summary(payload: Mapping[str, Any]) -> Mapping[str, Any]:
        # Never trust the recorded summary: recompute it from raw rows and
        # require the recorded summary to match exactly.
        raw = payload.get("raw")
        if not isinstance(raw, list) or not raw:
            raise ValueError("perf_gate payload missing raw micro rows")
        try:
            recomputed = summarize_micro(raw)["summary"]
        except (KeyError, IndexError, TypeError, ValueError) as err:
            raise ValueError(f"perf_gate cannot recompute summary from raw: {err}") from err
        if payload.get("summary") != recomputed:
            raise ValueError("perf_gate summary does not match recomputed raw summary")
        return recomputed

    ref_sum = _recomputed_summary(ref_payload)
    cand_sum = _recomputed_summary(cand_payload)
    reasons: list[str] = []

    ref_200 = ref_sum["200"]
    cand_200 = cand_sum["200"]
    if float(cand_200["median_wall_ms"]) > 0.80 * float(ref_200["median_wall_ms"]):
        reasons.append(
            f"200-turn median_wall_ms {cand_200['median_wall_ms']} > 0.80x {ref_200['median_wall_ms']}"
        )

    def _totals(entry: Mapping[str, Any]) -> tuple[float, float]:
        clones = sum(
            float(entry[src]["cow_clones"]) + float(entry[src]["explicit_clones"])
            for src in ("session", "loop")
        )
        allocs = sum(float(entry[src]["allocations"]) for src in ("session", "loop"))
        return clones, allocs

    ref_clones, ref_allocs = _totals(ref_200)
    cand_clones, cand_allocs = _totals(cand_200)
    if ref_clones == 0:
        if cand_clones > 0:
            reasons.append(f"200-turn clones regressed from 0 to {cand_clones}")
    elif cand_clones > 0.50 * ref_clones:
        reasons.append(f"200-turn clones {cand_clones} > 0.50x {ref_clones}")
    if ref_allocs == 0:
        if cand_allocs > 0:
            reasons.append(f"200-turn allocations regressed from 0 to {cand_allocs}")
    elif cand_allocs > 0.50 * ref_allocs:
        reasons.append(f"200-turn allocations {cand_allocs} > 0.50x {ref_allocs}")

    for key in ("cow_clones", "explicit_clones", "allocations"):
        ref_v = float(ref_200["session"][key])
        cand_v = float(cand_200["session"][key])
        if ref_v == 0:
            if cand_v > 0:
                reasons.append(f"200-turn session.{key} regressed from 0 to {cand_v}")
        elif cand_v > 0.50 * ref_v:
            reasons.append(f"200-turn session.{key} {cand_v} > 0.50x {ref_v}")

    for key in ("cow_clones", "explicit_clones", "allocations"):
        ref_v = float(ref_200["loop"][key])
        cand_v = float(cand_200["loop"][key])
        if ref_v == 0:
            if cand_v > 0:
                reasons.append(f"200-turn loop.{key} regressed from 0 to {cand_v}")
        elif cand_v > 0.50 * ref_v:
            reasons.append(f"200-turn loop.{key} {cand_v} > 0.50x {ref_v}")

    for src in ("session", "loop"):
        for key in ("cow_clones", "explicit_clones", "growths", "allocations"):
            if float(cand_200[src][key]) > float(ref_200[src][key]):
                reasons.append(
                    f"200-turn {src}.{key} regressed: {cand_200[src][key]} > {ref_200[src][key]}"
                )

    ref_10 = ref_sum["10"]
    cand_10 = cand_sum["10"]
    if float(cand_10["median_wall_ms"]) > float(ref_10["median_wall_ms"]):
        reasons.append(
            f"10-turn median_wall_ms regressed: {cand_10['median_wall_ms']} > {ref_10['median_wall_ms']}"
        )
    for src in ("session", "loop"):
        for key in ("cow_clones", "explicit_clones", "growths", "allocations"):
            if float(cand_10[src][key]) > float(ref_10[src][key]):
                reasons.append(
                    f"10-turn {src}.{key} regressed: {cand_10[src][key]} > {ref_10[src][key]}"
                )

    return {
        "pass": not reasons,
        "reasons": reasons,
        "wall_ratio_200": float(cand_200["median_wall_ms"]) / float(ref_200["median_wall_ms"])
        if float(ref_200["median_wall_ms"]) > 0
        else None,
        "clones_ratio_200": (cand_clones / ref_clones) if ref_clones > 0 else None,
        "allocations_ratio_200": (cand_allocs / ref_allocs) if ref_allocs > 0 else None,
    }


def _validate_suite_manifest(
    pairs: Sequence[tuple[Mapping[str, Any], Mapping[str, Any]]],
    manifest: Mapping[str, Any],
) -> None:
    suite = pairs[0][0]['suite']
    config = manifest.get('official_suites', {}).get(suite, manifest.get(suite, {}))
    if 'rounds' in config and any(r['rounds'] != config['rounds'] for r, _ in pairs):
        raise ValueError(f'Round count differs from manifest for {suite}')
    tasks = {r['task_id'] for r, _ in pairs}
    if 'count' in config and len(tasks) != config['count']:
        raise ValueError(f'Task count differs from manifest for {suite}')
    if 'task_ids' in config and tasks != set(config['task_ids']):
        raise ValueError(f'Task IDs differ from manifest for {suite}')


def _cmd_compare(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    against_dir = _safe_bench_dir(args.against)
    stage_dir = _safe_bench_dir(args.stage)
    is_1a_vs_a = args.stage == "1A" and args.against == "A"
    ref_path = against_dir / "trials.json"
    cand_path = stage_dir / "trials.json"
    all_pass = True
    perf_result: dict[str, Any] | None = None

    if is_1a_vs_a:
        ref_micro_path = against_dir / "micro.json"
        cand_micro_path = stage_dir / "micro.json"
        _assert_not_symlink_or_reparse(ref_micro_path, "micro")
        _assert_not_symlink_or_reparse(cand_micro_path, "micro")
        if not ref_micro_path.is_file() or not cand_micro_path.is_file():
            sys.stderr.write(
                f"Missing micro files for Stage 1A compare: {ref_micro_path} vs {cand_micro_path}\n"
            )
            return 2
        ref_micro = json.loads(ref_micro_path.read_text(encoding="utf-8"))
        cand_micro = json.loads(cand_micro_path.read_text(encoding="utf-8"))
        perf_result = perf_gate(ref_micro, cand_micro)
        all_pass = all_pass and bool(perf_result["pass"])

    _assert_not_symlink_or_reparse(ref_path, "trials")
    _assert_not_symlink_or_reparse(cand_path, "trials")
    has_ref = ref_path.is_file()
    has_cand = cand_path.is_file()
    verdicts: list[dict[str, Any]] = []
    frontier_ablation: list[dict[str, Any]] = []
    if is_1a_vs_a:
        # Stage A has no cohort='guided'; Phase 1A vs A compares offline microbench
        # perf_gate regardless of whether Baseline-A default trials already exist.
        # Standard/Guided trial pairing runs at Stage B vs 1A (`args.against == '1A'`).
        pass
    else:
        if not has_ref or not has_cand:
            sys.stderr.write(f"Missing trial files for compare: {ref_path} vs {cand_path}\n")
            return 2
        ref_rows = json.loads(ref_path.read_text(encoding="utf-8"))
        cand_rows = json.loads(cand_path.read_text(encoding="utf-8"))
        if not isinstance(ref_rows, list) or not all(isinstance(r, dict) for r in ref_rows):
            raise ValueError(f"Reference trials must be a JSON list of objects: {ref_path}")
        if not isinstance(cand_rows, list) or not all(isinstance(r, dict) for r in cand_rows):
            raise ValueError(f"Candidate trials must be a JSON list of objects: {cand_path}")
        for row in ref_rows + cand_rows:
            _check_workflow(row)
        if args.stage == "3-final":
            if args.against != "C":
                raise ValueError("Stage '3-final' must compare against stage 'C'")
            bundle_dir = _safe_bench_dir("3-bundle")
            bundle_trials_path = bundle_dir / "trials.json"
            _assert_not_symlink_or_reparse(bundle_trials_path, "3-bundle trials")
            if not bundle_trials_path.is_file():
                sys.stderr.write(f"Missing locked 3-bundle trials for stage 3-final compare: {bundle_trials_path}\n")
                return 2
            bundle_rows = json.loads(bundle_trials_path.read_text(encoding="utf-8"))
            if not isinstance(bundle_rows, list) or not all(isinstance(r, dict) for r in bundle_rows):
                raise ValueError(f"3-bundle trials must be a JSON list of objects: {bundle_trials_path}")
            for row in bundle_rows:
                _check_workflow(row)
            # Require strict suite segregation and uniform matching binary digests per tier across ALL rows.
            allowed_bundle_suites = {"dev", "terminal_bench", "swe_bench_verified"}
            if not cand_rows or any(r.get("suite") != "holdout" for r in cand_rows):
                bad_suites = sorted({str(r.get("suite")) for r in cand_rows if r.get("suite") != "holdout"})
                sys.stderr.write(f"Stage 3-final trials must contain only 'holdout' rows, got {bad_suites!r}\n")
                return 2
            if not bundle_rows or any(r.get("suite") not in allowed_bundle_suites for r in bundle_rows):
                bad_suites = sorted({str(r.get("suite")) for r in bundle_rows if r.get("suite") not in allowed_bundle_suites})
                sys.stderr.write(f"Stage 3-bundle trials must contain only dev/harbor suites, got {bad_suites!r}\n")
                return 2

            def _collect_tier_digests(rows: Sequence[Mapping[str, Any]], variant_name: str, suites: set[str] | None = None) -> dict[str, set[str]]:
                out_map: dict[str, set[str]] = {}
                for row in rows:
                    if row.get("agent") != "mehh" or row.get("variant") != variant_name:
                        continue
                    if suites is not None and row.get("suite") not in suites:
                        continue
                    tier_val = row.get("tier")
                    digest_val = row.get("binary_digest")
                    if not isinstance(tier_val, str) or not tier_val.strip():
                        raise ValueError(f"Missing tier on {variant_name} row")
                    if not isinstance(digest_val, str) or not digest_val.strip():
                        raise ValueError(f"Missing binary_digest on {variant_name}/{tier_val} row")
                    out_map.setdefault(tier_val, set()).add(digest_val)
                return out_map

            final_digests = _collect_tier_digests(cand_rows, "bundle", {"holdout"})
            bundle_digests = _collect_tier_digests(bundle_rows, "bundle", allowed_bundle_suites)
            if (
                not final_digests
                or set(final_digests.keys()) != set(bundle_digests.keys())
                or any(len(dset) != 1 for dset in final_digests.values())
                or any(len(dset) != 1 for dset in bundle_digests.values())
                or final_digests != bundle_digests
            ):
                sys.stderr.write(
                    f"Binary digest mismatch between 3-bundle {bundle_digests!r} and 3-final {final_digests!r}\n"
                )
                return 2

            # Verify Baseline-C uses a single identical binary digest across holdout and dev/harbor per tier.
            c_dev_harbor_digests = _collect_tier_digests(ref_rows, "mehh", allowed_bundle_suites)
            c_holdout_digests = _collect_tier_digests(ref_rows, "mehh", {"holdout"})
            for tier_key in final_digests:
                dh_set = c_dev_harbor_digests.get(tier_key, set())
                ho_set = c_holdout_digests.get(tier_key, set())
                if len(dh_set) != 1 or len(ho_set) != 1 or dh_set != ho_set:
                    sys.stderr.write(
                        f"Baseline-C binary digest mismatch for tier {tier_key!r}: dev/harbor={dh_set!r} holdout={ho_set!r}\n"
                    )
                    return 2

            for tier_key in final_digests:
                tier_bundle_suites = {
                    r.get("suite")
                    for r in bundle_rows
                    if r.get("agent") == "mehh" and r.get("variant") == "bundle" and r.get("tier") == tier_key
                }
                if tier_bundle_suites != allowed_bundle_suites:
                    sys.stderr.write(
                        f"Incomplete 3-bundle suites for tier {tier_key!r}: got {sorted(tier_bundle_suites)!r}\n"
                    )
                    return 2

            ref_rows = [r for r in ref_rows if r.get("suite") in ({"holdout"} | allowed_bundle_suites)]
            cand_rows = list(cand_rows) + list(bundle_rows)
        cohort = 'guided' if args.against == '1A' else 'default'
        guided_tiers = args.stage.startswith('3-')
        ref_groups = _partition_rows_by_cohort(ref_rows, args.against, cohort, guided_tiers)
        cand_groups = _partition_rows_by_cohort(cand_rows, args.stage, cohort, guided_tiers)
        if args.stage == "3-final":
            req_suites = {"holdout", "dev", "terminal_bench", "swe_bench_verified"}
            cand_tiers = {k[1] for k in cand_groups}
            if not cand_tiers:
                sys.stderr.write("No eligible candidate cohorts for 3-final compare\n")
                return 2
            for tier_key in sorted(cand_tiers):
                tier_suites = {k[2] for k in cand_groups if k[1] == tier_key}
                if tier_suites != req_suites:
                    sys.stderr.write(
                        f"Stage 3-final compare tier {tier_key!r} requires all 4 suites, got {sorted(tier_suites)!r}\n"
                    )
                    return 2
        if args.stage == "C":
            core4_groups = _partition_frontier_ablation(cand_rows, "minimal-core4")
            bash_groups = _partition_frontier_ablation(cand_rows, "minimal-bash")
            if core4_groups or bash_groups:
                ablation_keys = sorted(set(core4_groups.keys()) | set(bash_groups.keys()))
                if set(core4_groups.keys()) != set(bash_groups.keys()):
                    sys.stderr.write(f"Frontier ablation mismatch in compare: {ablation_keys!r}\n")
                    return 2
                for gkey in ablation_keys:
                    pairs = pair_trials(core4_groups[gkey], bash_groups[gkey])
                    _validate_suite_manifest(pairs, manifest)
                    av = gate(
                        "C-ablation",
                        pairs,
                        regression_thresholds=manifest.get("regression_thresholds"),
                        seed=int(manifest.get("seed", 0)),
                    )
                    av["cohort_key"] = list(gkey)
                    av["comparison"] = "minimal-bash-vs-minimal-core4"
                    frontier_ablation.append(av)
        all_keys = sorted(set(ref_groups.keys()) | set(cand_groups.keys()))
        if not all_keys:
            sys.stderr.write('No eligible trial pairs for compare\n')
            return 2
        if set(ref_groups.keys()) != set(cand_groups.keys()):
            sys.stderr.write(f"Cohort mismatch in compare: {all_keys!r}\n")
            return 2
        for gkey in all_keys:
            pairs = pair_trials(ref_groups[gkey], cand_groups[gkey])
            _validate_suite_manifest(pairs, manifest)
            v = gate(
                args.stage,
                pairs,
                regression_thresholds=manifest.get("regression_thresholds"),
                seed=int(manifest.get("seed", 0)),
            )
            v["cohort_key"] = list(gkey)
            verdicts.append(v)
            all_pass = all_pass and bool(v["pass"])

    payload: dict[str, Any] = {"stage": args.stage, "against": args.against, "pass": all_pass, "cohorts": verdicts}
    if frontier_ablation:
        payload["frontier_ablation"] = frontier_ablation
    if perf_result is not None:
        payload["perf_gate"] = perf_result
    print(json.dumps(payload, indent=2))
    return 0 if all_pass else 1


def _cmd_freeze(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    if manifest.get("status") != "READY" or manifest.get("blocked_reasons"):
        sys.stderr.write(
            f"BLOCKED: cannot freeze baseline {args.stage}: {manifest.get('blocked_reasons')}\n"
        )
        return 2
    if args.stage != 'A':
        raise ValueError('Only Baseline-A freeze is enabled')
    out_path = BENCH_DIR / 'baselines/A.json'
    _assert_not_symlink_or_reparse(out_path.parent, 'baseline')
    _assert_not_symlink_or_reparse(out_path, 'baseline')
    if out_path.exists():
        sys.stderr.write(f"Refusing to overwrite existing baseline: {out_path}\n")
        return 2
    out = _safe_bench_dir('A')
    if os.path.lexists(out / 'running.lock'):
        raise ValueError('Trial execution still active')
    for name in ('micro.json', 'trials.json', 'raw.jsonl'):
        _assert_not_symlink_or_reparse(out / name, name)
    micro = summarize_micro(json.loads((out / 'micro.json').read_text(encoding='utf-8'))['raw'])
    rows = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
    evidence = (out / 'raw.jsonl').read_text(encoding='utf-8').splitlines()
    expected = {(s['agent'], s['tier'], *_pair_key(s)): s for _, s in _baseline_matrix(manifest, args.manifest)}
    groups = {}
    for row, line in zip(rows, evidence, strict=True):
        _check_workflow(row)
        spec = expected.pop((row['agent'], row['tier'], *_pair_key(row)))
        record = json.loads(line)
        if record['raw'] != _raw_metrics(record['raw']) or row != _join_trial(spec, **record) or row['missing_data']:
            raise ValueError('Invalid or modified trial evidence')
        groups.setdefault((row['tier'], row['suite'], row['agent']), []).append(row)
    if expected:
        raise ValueError(f'Missing {len(expected)} required trials')
    metrics = {}
    pairs = 0
    for (tier, suite, agent), group in groups.items():
        if agent != 'mehh':
            pairs += len(pair_trials(groups[tier, suite, 'mehh'], group))
        solved = sum(r['solved'] for r in group)
        if not solved:
            raise ValueError('Undefined cost per solved trial')
        walls = sorted(r['wall_ms'] for r in group)
        metrics[f'{tier}/{suite}/{agent}'] = dict(trials=len(group), solved=solved,
            score=solved / len(group), cost_per_solved=sum(_trial_cost(r) for r in group) / solved,
            p50_ms=_quantile(walls, .5), p95_ms=_quantile(walls, .95))
    baseline = dict(stage='A', manifest_digest=sha256_file(args.manifest), pairs=pairs,
                    harbor_revision=manifest['harbor_revision'], metrics=metrics, micro=micro['summary'],
                    artifacts={k: v['binary_digest'] for k, v in manifest['artifacts'].items()},
                    evidence={name: sha256_file(out / name) for name in ('micro.json', 'trials.json', 'raw.jsonl')})
    payload = json.dumps(baseline, allow_nan=False, indent=2) + '\n'
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open('x', encoding='utf-8') as stream:
        stream.write(payload)
    return 0


def _cmd_profile(args: argparse.Namespace) -> int:
    if args.stage != "4":
        raise ValueError(f"Unsupported profile stage: {args.stage!r}")
    explicit_baseline = args.baseline is not None
    baseline_path = args.baseline if explicit_baseline else (BENCH_DIR / "baselines/4-profile.json")
    _assert_not_symlink_or_reparse(baseline_path, "profile baseline")
    if explicit_baseline and not baseline_path.is_file():
        raise FileNotFoundError(f"Missing profile baseline file: {baseline_path}")
    baseline_data: dict[str, Any] = {}
    if baseline_path.is_file():
        loaded = json.loads(baseline_path.read_text(encoding="utf-8"))
        if not isinstance(loaded, dict):
            raise ValueError(f"Profile baseline must be a JSON object: {baseline_path}")
        baseline_data = loaded

    if args.traces is not None:
        _assert_not_symlink_or_reparse(args.traces, "traces")
        traces = json.loads(args.traces.read_text(encoding="utf-8"))
    else:
        traces = baseline_data.get("traces", {})
    if not isinstance(traces, Mapping):
        raise ValueError("Traces payload must be a JSON object")

    if args.failures is not None:
        _assert_not_symlink_or_reparse(args.failures, "failures")
        failures = json.loads(args.failures.read_text(encoding="utf-8"))
    else:
        failures = baseline_data.get("failures", [])
    if not isinstance(failures, list):
        raise ValueError("Failures taxonomy payload must be a JSON list")

    decision = profile_decision(failures, traces)
    report = {
        "schema_version": 1,
        "stage": "4",
        **decision,
        "measurements": baseline_data.get("measurements", {}),
    }
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run")
    p_run.add_argument("--stage", required=True)
    p_run.add_argument("--suite", choices=("dev", "harbor", "holdout"), required=True)
    p_run.add_argument("--variant", required=True)
    p_run.add_argument("--tier", choices=("frontier", "standard", "compact"))
    p_run.add_argument("--cohort", choices=("default", "guided"), default="default")
    p_run.add_argument("--task-id")
    p_run.add_argument("--trial", type=int)
    p_run.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")
    p_run.add_argument("--verdicts", type=Path)
    p_run.add_argument("--receipt", type=Path)
    p_run.add_argument("--execute", action="store_true")

    p_workflow = sub.add_parser("workflow")
    p_workflow.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")
    p_workflow.add_argument("--config", type=Path, required=True)
    p_workflow.add_argument("--suite", choices=("dev", "harbor"), required=True)
    p_workflow.add_argument("--tier", choices=("frontier", "standard", "compact"), required=True)
    p_workflow.add_argument("--execute", choices=("reference", "candidate"))

    p_cmp = sub.add_parser("compare")
    p_cmp.add_argument("--stage", required=True)
    p_cmp.add_argument("--against", required=True)
    p_cmp.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")

    p_frz = sub.add_parser("freeze")
    p_frz.add_argument("--stage", required=True)
    p_frz.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")

    p_prof = sub.add_parser("profile")
    p_prof.add_argument("--stage", required=True)
    p_prof.add_argument("--baseline", type=Path)
    p_prof.add_argument("--traces", type=Path)
    p_prof.add_argument("--failures", type=Path)

    args = parser.parse_args(argv)
    try:
        return {
            "run": _cmd_run,
            "workflow": _cmd_workflow,
            "compare": _cmd_compare,
            "freeze": _cmd_freeze,
            "profile": _cmd_profile,
        }[args.command](args)
    except (ValueError, KeyError, TypeError, OSError, ImportError) as err:
        sys.stderr.write(f'Invalid {args.command}: {err}\n')
        return 2


if __name__ == "__main__":
    raise SystemExit(main())

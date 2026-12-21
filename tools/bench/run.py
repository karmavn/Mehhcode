#!/usr/bin/env python3
"""Paired benchmark runner, variant matrix lock, bootstrap uncertainty, and freeze gate."""

from __future__ import annotations

import argparse
import json
import math
import random
import sys
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent.parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

from harbor_agent import extract_behavioral_argv, total_cost_from_usage, validate_sidecar  # noqa: E402

VALID_PHASE3_IDS = ("verify", "loop", "map", "handoff", "bundle")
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
            if t != "frontier":
                raise ValueError("variant 'minimal-core4' is only allowed on frontier tier in stage C")
            return {
                "agent": "mehh",
                "profile": "minimal",
                "extra_argv": [],
                "build_variant": None,
                "no_mcp": True,
                "artifact_id": "C-minimal-core4-frontier",
            }
        if stage == "C" and variant == "minimal-bash":
            if t != "frontier":
                raise ValueError("variant 'minimal-bash' is only allowed on frontier tier in stage C")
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


def _require_non_empty(row: Mapping[str, Any], field: str, label: str) -> Any:
    if field not in row:
        raise ValueError(f"{label} trial missing required field {field!r}")
    val = row[field]
    if val is None or (isinstance(val, str) and not val.strip()):
        raise ValueError(f"{label} trial has empty/null required field {field!r}")
    return val


def _pair_key(row: Mapping[str, Any]) -> tuple[Any, ...]:
    return tuple(_require_non_empty(row, f, "pair") for f in PAIR_KEY_FIELDS)


def _index_rows(rows: Sequence[Mapping[str, Any]], label: str) -> dict[tuple[Any, ...], dict[str, Any]]:
    indexed: dict[tuple[Any, ...], dict[str, Any]] = {}
    for row in rows:
        if row.get("missing_data"):
            raise ValueError(f"{label} trial {row.get('task_id')} has missing_data=True")
        validate_sidecar(row)
        for inv in INVARIANT_FIELDS:
            _require_non_empty(row, inv, label)
        key = _pair_key(row)
        if key in indexed:
            raise ValueError(f"Duplicate {label} trial key: {key!r}")
        indexed[key] = dict(row)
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
            same_argv = extract_behavioral_argv(ref.get("behavior_argv", ())) == extract_behavioral_argv(
                cand.get("behavior_argv", ())
            )
            if same_bin and same_argv:
                raise ValueError(
                    f"Non-distinct Mehh artifacts for task {ref.get('task_id')!r}: same binary digest and behavioral argv"
                )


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
    if len(round_counts) != 1:
        raise ValueError(f"Uneven round counts across tasks: {sorted(round_counts)}")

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

    check_distinct_artifacts(pairs)
    ref_solved = sum(1 for r, _ in pairs if r.get("solved"))
    cand_solved = sum(1 for _, c in pairs if c.get("solved"))
    ref_cost = sum(_trial_cost(r) for r, _ in pairs)
    cand_cost = sum(_trial_cost(c) for _, c in pairs)

    if ref_solved == 0 or cand_solved == 0:
        return {
            "stage": stage,
            "pass": False,
            "reason": "zero solved trials",
            "ref_solved": ref_solved,
            "cand_solved": cand_solved,
        }

    ref_cps = ref_cost / ref_solved
    cand_cps = cand_cost / cand_solved
    score_ok = cand_solved >= ref_solved
    cost_ok = cand_cps <= ref_cps
    if stage == "C":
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
    }
    if regression_thresholds is not None:
        score_thr = regression_thresholds.get("score_pp")
        cost_thr = regression_thresholds.get("cost_per_solved_pct")
        ci_95 = bootstrap_paired(pairs, seed=seed, resamples=resamples, ci_level=0.95)
        verdict["bootstrap_95"] = ci_95
        if stage.startswith("3-") and stage not in ("3-bundle", "3-final"):
            verdict["bootstrap_9875"] = bootstrap_paired(
                pairs, seed=seed, resamples=resamples, ci_level=0.9875
            )
        if score_thr is not None and ci_95["score_ci"][0] < -abs(float(score_thr)):
            verdict["status"] = "inconclusive"
            verdict["pass"] = False
        if cost_thr is not None and (
            ci_95["cost_ci"] is None or ci_95["cost_ci"][1] > abs(float(cost_thr)) * ref_cps
        ):
            verdict["status"] = "inconclusive"
            verdict["pass"] = False
    return verdict


def _partition_rows_by_cohort(
    rows: Sequence[Mapping[str, Any]],
) -> dict[tuple[Any, Any, Any], list[dict[str, Any]]]:
    groups: dict[tuple[Any, Any, Any], list[dict[str, Any]]] = {}
    for row in rows:
        key = (row.get("agent"), row.get("variant"), row.get("cohort", "default"))
        groups.setdefault(key, []).append(dict(row))
    return groups


def _cmd_run(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    if args.tier:
        tiers = [args.tier]
    else:
        tiers = ["frontier", "standard"]
        if isinstance(manifest.get("models"), Mapping) and manifest["models"].get("compact"):
            tiers.append("compact")
    if args.suite == "holdout":
        check_holdout_access(args.stage, lambda: None)

    plan = []
    for tier in tiers:
        try:
            resolved = resolve_variant(args.stage, args.variant, tier, cohort=args.cohort)
            plan.append({"tier": tier, **resolved})
        except ValueError as err:
            if args.tier:
                raise
            plan.append({"tier": tier, "skipped": str(err)})

    payload = {
        "mode": "execute" if args.execute else "dry-run",
        "stage": args.stage,
        "suite": args.suite,
        "manifest_status": manifest.get("status"),
        "variants": plan,
    }
    print(json.dumps(payload, indent=2))
    if args.execute:
        if manifest.get("status") == "BLOCKED":
            sys.stderr.write(
                f"BLOCKED: cannot execute stage {args.stage}: {manifest.get('blocked_reasons')}\n"
            )
            return 2
        sys.stderr.write("BLOCKED: live Harbor/suite execution requires pinned environment setup\n")
        return 2
    return 0


def _cmd_compare(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    ref_path = REPO_ROOT / "target" / "bench" / args.against / "trials.json"
    cand_path = REPO_ROOT / "target" / "bench" / args.stage / "trials.json"
    if not ref_path.is_file() or not cand_path.is_file():
        sys.stderr.write(f"Missing trial files for compare: {ref_path} vs {cand_path}\n")
        return 2
    ref_rows = json.loads(ref_path.read_text(encoding="utf-8"))
    cand_rows = json.loads(cand_path.read_text(encoding="utf-8"))
    ref_groups = _partition_rows_by_cohort(ref_rows)
    cand_groups = _partition_rows_by_cohort(cand_rows)
    all_keys = sorted(set(ref_groups.keys()) | set(cand_groups.keys()))
    if set(ref_groups.keys()) != set(cand_groups.keys()):
        sys.stderr.write(f"Cohort mismatch in compare: {all_keys!r}\n")
        return 2
    verdicts = []
    all_pass = True
    for gkey in all_keys:
        pairs = pair_trials(ref_groups[gkey], cand_groups[gkey])
        v = gate(
            args.stage,
            pairs,
            regression_thresholds=manifest.get("regression_thresholds"),
            seed=int(manifest.get("seed", 0)),
        )
        v["cohort_key"] = list(gkey)
        verdicts.append(v)
        all_pass = all_pass and bool(v["pass"])
    print(json.dumps({"stage": args.stage, "against": args.against, "pass": all_pass, "cohorts": verdicts}, indent=2))
    return 0 if all_pass else 1


def _cmd_freeze(args: argparse.Namespace) -> int:
    manifest = load_manifest(args.manifest)
    if manifest.get("status") == "BLOCKED":
        sys.stderr.write(
            f"BLOCKED: cannot freeze baseline {args.stage}: {manifest.get('blocked_reasons')}\n"
        )
        return 2
    out_path = BENCH_DIR / "baselines" / f"{args.stage}.json"
    if out_path.exists():
        sys.stderr.write(f"Refusing to overwrite existing baseline: {out_path}\n")
        return 2
    sys.stderr.write(f"BLOCKED: missing verified dev + Harbor trial artifacts for {args.stage}\n")
    return 2


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run")
    p_run.add_argument("--stage", required=True)
    p_run.add_argument("--suite", choices=("dev", "harbor", "holdout"), required=True)
    p_run.add_argument("--variant", required=True)
    p_run.add_argument("--tier", choices=("frontier", "standard", "compact"))
    p_run.add_argument("--cohort", choices=("default", "guided"), default="default")
    p_run.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")
    p_run.add_argument("--execute", action="store_true")

    p_cmp = sub.add_parser("compare")
    p_cmp.add_argument("--stage", required=True)
    p_cmp.add_argument("--against", required=True)
    p_cmp.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")

    p_frz = sub.add_parser("freeze")
    p_frz.add_argument("--stage", required=True)
    p_frz.add_argument("--manifest", type=Path, default=BENCH_DIR / "manifest.json")

    args = parser.parse_args(argv)
    if args.command == "run":
        return _cmd_run(args)
    if args.command == "compare":
        return _cmd_compare(args)
    if args.command == "freeze":
        return _cmd_freeze(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())

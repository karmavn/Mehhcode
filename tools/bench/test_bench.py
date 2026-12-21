import sys
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))


class MicroBenchTests(unittest.TestCase):
    def _sample(self, turns: int, *, include_loop: bool = True, points=None):
        row = {
            "turns": turns,
            "provider_calls": turns,
            "owned_calls": 0,
            "retained_requests": 0,
            "wall_ms": 1.5,
            "session": {
                "cow_clones": 1,
                "explicit_clones": 0,
                "growths": 0,
                "allocations": 1,
            },
            "measurement_points": list(
                points
                if points is not None
                else [
                    "session.prepare_request.prune_make_mut",
                    "session.prepare_request.user_fallback_make_mut",
                    "session.prepare_request.meter_make_mut",
                    "loop.current_messages.make_mut",
                    "loop.current_messages.push",
                    "loop.new_messages.push",
                    "loop.agent_end.clone",
                ]
            ),
        }
        if include_loop:
            row["loop"] = {
                "cow_clones": 0,
                "explicit_clones": 1,
                "growths": 1,
                "allocations": 2,
            }
        return row

    def test_micro_missing_size(self):
        from micro import validate_micro

        rows_without_200 = [
            self._sample(turns) for turns in (10, 50, 100) for _ in range(7)
        ]
        self.assertRaises(ValueError, validate_micro, rows_without_200)

    def test_micro_scope(self):
        from micro import validate_micro, validate_micro_scope_match

        rows_missing_loop = [
            self._sample(turns, include_loop=False)
            for turns in (10, 50, 100, 200)
            for _ in range(7)
        ]
        self.assertRaises(ValueError, validate_micro, rows_missing_loop)

        ref_rows = [
            self._sample(turns, points=["a", "b"])
            for turns in (10, 50, 100, 200)
            for _ in range(7)
        ]
        cand_rows = [
            self._sample(turns, points=["a", "c"])
            for turns in (10, 50, 100, 200)
            for _ in range(7)
        ]
        self.assertRaises(ValueError, validate_micro_scope_match, ref_rows, cand_rows)


class RunnerTests(unittest.TestCase):
    def _trial(
        self,
        *,
        task_id="t1",
        trial=1,
        suite="harbor",
        agent="mehh",
        variant="mehh",
        model="claude-sonnet-5-5",
        provider="anthropic",
        tier="standard",
        reasoning="medium",
        sandbox_digest="sha256:sb",
        revision="rev1",
        pricing_digest="sha256:price",
        rounds=3,
        timeout_s=300,
        solved=True,
        exit_status=0,
        cost_usd=1.0,
        incomplete_calls=0,
        binary_digest="sha256:binA",
        behavior_argv=None,
        build_variant=None,
        missing_data=False,
    ):
        return {
            "suite": suite,
            "task_id": task_id,
            "trial": trial,
            "agent": agent,
            "variant": variant,
            "provider": provider,
            "model": model,
            "tier": tier,
            "reasoning": reasoning,
            "sandbox_digest": sandbox_digest,
            "revision": revision,
            "pricing_digest": pricing_digest,
            "rounds": rounds,
            "timeout_s": timeout_s,
            "solved": solved,
            "exit_status": exit_status,
            "usage": {"main": {"input": 100, "cached": 0, "cache_write": 0, "output": 50, "cost_usd": cost_usd}},
            "incomplete_calls": incomplete_calls,
            "binary_digest": binary_digest,
            "behavior_argv": list(behavior_argv if behavior_argv is not None else ["--harness-profile", "auto"]),
            "build_variant": build_variant,
            "missing_data": missing_data,
        }

    def test_pairing_rejects_drift(self):
        from run import gate, pair_trials

        ref = [self._trial(task_id="t1", trial=1)]
        duplicate = [self._trial(task_id="t1", trial=1), self._trial(task_id="t1", trial=1)]
        cheaper_model = [self._trial(task_id="t1", trial=1, model="cheaper")]
        self.assertRaises(ValueError, pair_trials, ref, duplicate)
        self.assertRaises(ValueError, pair_trials, ref, cheaper_model)

        zero_solved = [
            (
                self._trial(solved=False, binary_digest="sha256:ref"),
                self._trial(solved=False, binary_digest="sha256:cand", build_variant="verify"),
            )
        ]
        self.assertFalse(gate("3", zero_solved)["pass"])

    def test_pairing_uncertainty(self):
        from run import bootstrap_paired

        pairs = [
            (
                self._trial(task_id=f"t{i}", trial=r, solved=(i % 2 == 0), cost_usd=1.0, binary_digest="sha256:ref"),
                self._trial(task_id=f"t{i}", trial=r, solved=(i % 2 == 0), cost_usd=0.8, binary_digest="sha256:cand", build_variant="verify"),
            )
            for i in range(50)
            for r in (1, 2, 3)
        ]
        res1 = bootstrap_paired(pairs, seed=42, resamples=200)
        res2 = bootstrap_paired(pairs, seed=42, resamples=200)
        self.assertEqual(res1["task_units"], 50)
        self.assertEqual(res1["score_ci_95"], res2["score_ci_95"])
        self.assertEqual(res1["cost_ci_95"], res2["cost_ci_95"])
        # Missing one round must fail
        self.assertRaises(ValueError, bootstrap_paired, pairs[:-1], seed=42, resamples=200)

    def test_seal(self):
        from unittest.mock import MagicMock
        from run import check_holdout_access, load_manifest

        manifest = load_manifest(BENCH_DIR / "manifest.json")
        self.assertEqual(manifest["holdout"]["count"], 10)
        sealed_reader = MagicMock()
        for stage in ("A", "1A", "B", "C", "3-verify", "3-loop", "3-map", "3-handoff", "3-bundle"):
            self.assertRaises(PermissionError, check_holdout_access, stage, sealed_reader)
        sealed_reader.assert_not_called()

    def test_harbor_contract(self):
        from harbor_agent import score_harbor_trial

        scored = score_harbor_trial(
            sidecar=self._trial(exit_status=0, solved=None),
            reward=0.0,
            verifier_ok=True,
        )
        self.assertFalse(scored["solved"])

        # Missing usage or missing verifier blocks freeze
        no_verifier = score_harbor_trial(sidecar=self._trial(exit_status=0), reward=None, verifier_ok=False)
        self.assertTrue(no_verifier["missing_data"])

    def test_harbor_incomplete(self):
        from harbor_agent import score_harbor_trial, validate_sidecar

        missing_incomplete = self._trial(cost_usd=1.0)
        del missing_incomplete["incomplete_calls"]
        self.assertRaises(ValueError, validate_sidecar, missing_incomplete)

        nonzero_incomplete = self._trial(cost_usd=1.0, incomplete_calls=1)
        self.assertRaises(ValueError, validate_sidecar, nonzero_incomplete)

        timed_out = score_harbor_trial(sidecar=None, reward=0.0, verifier_ok=True, timed_out=True)
        self.assertFalse(timed_out["solved"])
        self.assertTrue(timed_out["missing_data"])
        self.assertIsNone(timed_out["cost_usd"])

    def test_variant_matrix(self):
        from run import check_distinct_artifacts, resolve_variant

        self.assertEqual(
            resolve_variant("C", "minimal-bash", "frontier")["extra_argv"],
            ["--tools", "bash"],
        )
        self.assertEqual(
            resolve_variant("C", "minimal-core4", "frontier")["extra_argv"],
            [],
        )
        self.assertEqual(
            resolve_variant("3-loop", "loop", "standard")["build_variant"],
            "loop",
        )
        self.assertRaises(ValueError, resolve_variant, "C", "minimal-bash", "standard")
        self.assertRaises(ValueError, resolve_variant, "3-loop", "verify", "standard")

        # Same binary + same behavioral argv must be rejected; same binary + different --tools allowed
        a = self._trial(binary_digest="sha256:same", behavior_argv=["--harness-profile", "minimal"])
        b = self._trial(binary_digest="sha256:same", behavior_argv=["--harness-profile", "minimal"])
        c = self._trial(binary_digest="sha256:same", behavior_argv=["--harness-profile", "minimal", "--tools", "bash"])
        self.assertRaises(ValueError, check_distinct_artifacts, [(a, b)])
        check_distinct_artifacts([(a, c)])

        # Mismatched selector label vs compiled build_variant rejected
        from run import verify_build_selector

        self.assertRaises(ValueError, verify_build_selector, "loop", "verify")
        verify_build_selector("loop", "loop")

        # Stage C minimal variants must disable MCP
        self.assertTrue(resolve_variant("C", "minimal-core4", "frontier")["no_mcp"])
        self.assertTrue(resolve_variant("C", "minimal-bash", "frontier")["no_mcp"])

        # argv[0] executable path difference must not bypass distinct artifact check
        p1 = self._trial(
            binary_digest="sha256:same",
            behavior_argv=["/tmp/a/mehh", "--harness-profile", "minimal"],
        )
        p2 = self._trial(
            binary_digest="sha256:same",
            behavior_argv=["/tmp/b/mehh", "--harness-profile", "minimal"],
        )
        self.assertRaises(ValueError, check_distinct_artifacts, [(p1, p2)])

        # Single-sided missing binary_digest must fail closed
        missing_bin = self._trial(binary_digest=None)
        self.assertRaises(ValueError, check_distinct_artifacts, [(p1, missing_bin)])

    def test_pairing_rejects_none_and_bad_types(self):
        from harbor_agent import total_cost_from_usage, validate_sidecar
        from micro import validate_micro
        from run import bootstrap_paired, pair_trials

        # None invariant or key must fail
        r_none = self._trial(pricing_digest=None)
        c_none = self._trial(pricing_digest=None)
        self.assertRaises(ValueError, pair_trials, [r_none], [c_none])

        # bool / NaN / inf / negative cost must fail
        self.assertIsNone(total_cost_from_usage({"main": {"cost_usd": True}}))
        self.assertIsNone(total_cost_from_usage({"main": {"cost_usd": float("nan")}}))
        self.assertIsNone(total_cost_from_usage({"main": {"cost_usd": float("inf")}}))
        self.assertIsNone(total_cost_from_usage({"main": {"cost_usd": -0.1}}))
        bad_schema = self._trial()
        bad_schema["schema_version"] = 2
        self.assertRaises(ValueError, validate_sidecar, bad_schema)

        # micro validator rejects bool and inf
        micro_rows = [
            {
                "turns": t,
                "provider_calls": t,
                "owned_calls": False,
                "retained_requests": 0,
                "wall_ms": float("inf"),
                "session": {"cow_clones": 0, "explicit_clones": 0, "growths": 0, "allocations": 0},
                "loop": {"cow_clones": 0, "explicit_clones": 0, "growths": 0, "allocations": 0},
                "measurement_points": ["a"],
            }
            for t in (10, 50, 100, 200)
            for _ in range(7)
        ]
        self.assertRaises(ValueError, validate_micro, micro_rows)

        # bootstrap_paired rejects mixed suites/models
        mixed_pairs = [
            (self._trial(suite="swe", task_id="t1"), self._trial(suite="swe", task_id="t1", binary_digest="sha256:b")),
            (self._trial(suite="tb", task_id="t1"), self._trial(suite="tb", task_id="t1", binary_digest="sha256:b")),
        ]
        self.assertRaises(ValueError, bootstrap_paired, mixed_pairs, seed=1, resamples=10)


if __name__ == "__main__":
    unittest.main()

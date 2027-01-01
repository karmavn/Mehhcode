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
            self._sample(turns, points=["session.a", "loop.b"])
            for turns in (10, 50, 100, 200)
            for _ in range(7)
        ]
        cand_rows = [
            self._sample(turns, points=["session.a", "loop.c"])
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
        raw_harness_profile="auto",
    ):
        return {
            "schema_version": 1,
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
            "raw_harness_profile": raw_harness_profile,
            "build_variant": build_variant,
            "missing_data": missing_data,
        }

    def test_workflow_pairs_require_verifier_and_pricing(self):
        from run import summarize_workflow_pairs as compare

        def trials(name, rewards):
            lock = dict(name=name, config_digest='sha256:' + ('a' if name == 'default' else 'b') * 64)
            return [dict(self._trial(task_id=str(i), rounds=1, cost_usd=0.3, solved=bool(reward),
                                     behavior_argv=['--workflow', name]),
                         image_digest='sha256:' + '0' * 64, manifest_digest='sha256:' + '1' * 64,
                         no_mcp=False,
                         workflow_lock=lock, workflow=dict(lock, unpriced_calls=0, extra_calls=0, skip_reason=None),
                         effective_harness_profile='guided', wall_ms=30, timed_out=False,
                         reward=reward, verifier_ok=True) for i, reward in enumerate(rewards)]

        ref, cand = trials('default', [0, 0]), trials('adaptive', [1, 0])
        result = compare(ref, cand)
        self.assertAlmostEqual(result['candidate']['cost_per_solved'], 0.60)
        self.assertIsNone(result['reference']['cost_per_solved'])
        self.assertEqual((result['wins'], result['ties'], result['solve_rate_delta']), (1, 1, .5))
        for change in (dict(solved=None), dict(reward=None), dict(verifier_ok=False), dict(model='other'),
                       dict(tier='compact'), dict(incomplete_calls=1), dict(rounds=3),
                       dict(effective_harness_profile='minimal'), dict(timed_out=True),
                       dict(image_digest=''), dict(image_digest=None),
                       dict(manifest_digest=''), dict(manifest_digest=None),
                       dict(no_mcp=None), dict(no_mcp=0), dict(no_mcp=True),
                       dict(build_variant='verify'), dict(bundle_mechanisms='verify')):
            self.assertRaises(ValueError, compare, ref, [dict(cand[0], **change), cand[1]])
        for drop_key in ('image_digest', 'manifest_digest', 'no_mcp'):
            dropped = {k: v for k, v in cand[0].items() if k != drop_key}
            self.assertRaises(ValueError, compare, ref, [dropped, cand[1]])
        self.assertRaises(ValueError, compare, ref, cand[:1])
        self.assertRaises(ValueError, compare, ref, cand + cand[:1])
        cand[0]['workflow']['unpriced_calls'] = 1
        asymmetric_cand = compare(ref, cand)
        self.assertIsNone(asymmetric_cand['candidate']['cost_per_solved'])
        self.assertTrue(asymmetric_cand['pricing_asymmetry'])
        self.assertFalse(result['pricing_asymmetry'])
        ref[0]['workflow']['unpriced_calls'] = 1
        self.assertFalse(compare(ref, cand)['pricing_asymmetry'])
        cand[0]['workflow']['unpriced_calls'] = 0
        self.assertTrue(compare(ref, cand)['pricing_asymmetry'])

    def test_workflow_skip_reasons_allowlist_and_rust_drift(self):
        import re
        import harbor_agent

        lock = dict(name='adaptive', config_digest='sha256:' + 'b' * 64)
        expected_non_null = {
            'profile_or_trust',
            'no_worker',
            'no_eligible_review',
            'pair_disallowed',
            'unsafe_content',
            'incomplete_diff',
            'unattributed_change',
            'undo_invalidated',
            'missing_edit_evidence',
        }
        self.assertEqual(set(harbor_agent.ALLOWED_WORKFLOW_SKIP_REASONS), {None} | expected_non_null)
        for reason in harbor_agent.ALLOWED_WORKFLOW_SKIP_REASONS:
            wf = dict(lock, extra_calls=0, unpriced_calls=0, skip_reason=reason)
            sidecar = dict(
                schema_version=1,
                incomplete_calls=0,
                usage={'main': dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.0)},
                workflow=wf,
            )
            harbor_agent.validate_workflow(wf)
            harbor_agent.validate_sidecar(sidecar)

        with self.assertRaises(ValueError) as bad_skip:
            harbor_agent.validate_workflow(dict(lock, extra_calls=0, unpriced_calls=0, skip_reason='bogus_skip_reason'))
        self.assertIn('skip_reason', str(bad_skip.exception))
        self.assertIn('bogus_skip_reason', str(bad_skip.exception))

        with self.assertRaises(ValueError) as bad_extra:
            harbor_agent.validate_workflow(dict(lock, extra_calls=-1, unpriced_calls=0, skip_reason=None))
        self.assertIn('extra_calls', str(bad_extra.exception))
        self.assertIn('-1', str(bad_extra.exception))

        with self.assertRaises(ValueError) as bad_key:
            harbor_agent.validate_workflow(dict(lock, extra_calls=0, unpriced_calls=0, skip_reason=None, unexpected_field=1))
        self.assertIn('unexpected_field', str(bad_key.exception))

        # Drift check against literals emitted by Rust workflow modules.
        root = BENCH_DIR.parent.parent
        wf_src = (root / 'crates/mehh-coding-agent/src/workflow.rs').read_text(encoding='utf-8')
        rev_src = (root / 'crates/mehh-coding-agent/src/workflow/review.rs').read_text(encoding='utf-8')
        prompt_src = (root / 'crates/mehh-coding-agent/src/agent_session/prompt.rs').read_text(encoding='utf-8')
        found = set()
        for src in (wf_src, rev_src, prompt_src):
            found.update(re.findall(r'skip_reason\s*=\s*Some\("([^"]+)"\)', src))
            found.update(re.findall(r'mark_incomplete\("([^"]+)"\)', src))
        wf_metrics_match = re.search(r'pub fn workflow_metrics.*?\n    \}', wf_src, re.DOTALL)
        self.assertIsNotNone(wf_metrics_match)
        found.update(re.findall(r'Some\("([^"]+)"\)', wf_metrics_match.group(0)))
        def strip_rust_tests(src: str) -> str:
            out = []
            i = 0
            n = len(src)
            attr_re = re.compile(r'#\[(?:(?:tokio::)?test(?:\([^)]*\))?|cfg\(test\))\]')
            while i < n:
                m = attr_re.search(src, i)
                if not m:
                    out.append(src[i:])
                    break
                out.append(src[i:m.start()])
                j = m.end()
                depth = 0
                entered = False
                while j < n:
                    ch = src[j]
                    if ch == '/' and j + 1 < n and src[j + 1] == '/':
                        nl = src.find('\n', j)
                        j = n if nl == -1 else nl + 1
                        continue
                    if ch == '/' and j + 1 < n and src[j + 1] == '*':
                        end = src.find('*/', j + 2)
                        j = n if end == -1 else end + 2
                        continue
                    if ch == '"':
                        j += 1
                        while j < n:
                            if src[j] == '\\':
                                j += 2
                                continue
                            if src[j] == '"':
                                j += 1
                                break
                            j += 1
                        continue
                    if ch == '{':
                        depth += 1
                        entered = True
                    elif ch == '}' and entered:
                        depth -= 1
                        if depth == 0:
                            j += 1
                            break
                    j += 1
                i = j
            return ''.join(out)

        rev_non_test = strip_rust_tests(rev_src)
        found.update(re.findall(r'(?:ok_or|Err|map_err\(\|_\|)\("([^"]+)"\)', rev_non_test))
        self.assertEqual(found, expected_non_null)
        all_skip_match = re.search(
            r'pub const ALL_SKIP_REASONS:\s*&\[&str\]\s*=\s*&\[(.*?)\];',
            wf_src,
            re.DOTALL,
        )
        self.assertIsNotNone(all_skip_match)
        self.assertEqual(
            set(re.findall(r'"([^"]+)"', all_skip_match.group(1))),
            expected_non_null,
        )

    def test_workflow_pairs_partition_harbor_suites_and_rollups(self):
        from run import summarize_workflow_pairs as compare

        def make_row(suite, task_id, name, reward, extra_calls, skip_reason):
            lock = dict(name=name, config_digest='sha256:' + ('a' if name == 'default' else 'b') * 64)
            return dict(
                self._trial(suite=suite, task_id=task_id, rounds=1, cost_usd=0.25, solved=bool(reward),
                            behavior_argv=['--workflow', name]),
                image_digest='sha256:' + '0' * 64,
                manifest_digest='sha256:' + '1' * 64,
                no_mcp=False,
                workflow_lock=lock,
                workflow=dict(lock, unpriced_calls=0, extra_calls=extra_calls, skip_reason=skip_reason),
                effective_harness_profile='guided',
                wall_ms=20,
                timed_out=False,
                reward=reward,
                verifier_ok=True,
            )

        ref = [
            make_row('terminal_bench', 'tb-1', 'default', 0, 0, None),
            make_row('terminal_bench', 'tb-2', 'default', 1, 0, None),
            make_row('swe_bench_verified', 'sw-1', 'default', 0, 0, None),
        ]
        cand = [
            make_row('terminal_bench', 'tb-1', 'adaptive', 1, 1, None),
            make_row('terminal_bench', 'tb-2', 'adaptive', 1, 0, 'no_worker'),
            make_row('swe_bench_verified', 'sw-1', 'adaptive', 0, 2, 'incomplete_diff'),
        ]
        result = compare(ref, cand)
        self.assertEqual(result['pairs'], 3)
        self.assertEqual((result['wins'], result['losses'], result['ties']), (1, 0, 2))
        self.assertEqual(result['candidate']['total_extra_calls'], 3)
        self.assertEqual(result['candidate']['trials_with_extra_calls'], 2)
        self.assertEqual(result['candidate']['skip_reasons'], {'incomplete_diff': 1, 'no_worker': 1})
        self.assertEqual(result['reference']['total_extra_calls'], 0)
        self.assertEqual(result['reference']['trials_with_extra_calls'], 0)
        self.assertEqual(result['reference']['skip_reasons'], {})
        self.assertEqual(set(result['suites'].keys()), {'swe_bench_verified', 'terminal_bench'})
        tb = result['suites']['terminal_bench']
        self.assertEqual((tb['pairs'], tb['wins'], tb['ties'], tb['solve_rate_delta']), (2, 1, 1, 0.5))
        self.assertEqual(tb['candidate']['total_extra_calls'], 1)
        self.assertEqual(tb['candidate']['trials_with_extra_calls'], 1)
        self.assertEqual(tb['candidate']['skip_reasons'], {'no_worker': 1})
        sw = result['suites']['swe_bench_verified']
        self.assertEqual((sw['pairs'], sw['wins'], sw['ties'], sw['solve_rate_delta']), (1, 0, 1, 0.0))
        self.assertEqual(sw['candidate']['total_extra_calls'], 2)
        self.assertEqual(sw['candidate']['trials_with_extra_calls'], 1)
        self.assertEqual(sw['candidate']['skip_reasons'], {'incomplete_diff': 1})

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

    def test_compare_rejects_incomplete_evidence(self):
        from run import pair_trials
        from harbor_agent import score_harbor_trial

        rows = [self._trial(trial=i) for i in (1, 2, 3)]
        for bad in ([], rows[:1], [*rows[:2], self._trial(trial=4)],
                    [dict(r, usage={}) for r in rows], [dict(r, solved='false') for r in rows]):
            with self.subTest(rows=bad):
                self.assertRaises(ValueError, pair_trials, bad, bad)
        result = score_harbor_trial(sidecar=dict(rows[0], usage={}), verifier_ok=True, reward=1)
        self.assertTrue(result['missing_data'])
        self.assertIsNone(result['cost_usd'])

    def test_compare_cli_groups_by_model_and_pairs_loop_with_auto(self):
        import io
        import json
        import tempfile
        from contextlib import redirect_stdout, redirect_stderr
        from unittest.mock import patch
        import run

        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)):
            root = Path(tmp) / 'target' / 'bench'
            manifest = Path(tmp) / 'manifest.json'
            manifest.write_text(json.dumps({'regression_thresholds': {
                'score_pp': 1, 'cost_per_solved_pct': 5}}), encoding='utf-8')
            for stage in ('C', '3-loop'):
                (root / stage).mkdir(parents=True)
                (root / stage / 'trials.json').write_text('[]', encoding='utf-8')
            args = ['compare', '--stage', '3-loop', '--against', 'C', '--manifest', str(manifest)]
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()), self.subTest('empty'):
                self.assertNotEqual(run.main(args), 0)
            rows = [self._trial(model=model, tier=tier, trial=i)
                    for model, tier in [('a', 'standard'), ('b', 'compact')] for i in (1, 2, 3)]
            candidate = [dict(r, variant='loop', binary_digest='b', build_variant='loop') for r in rows]
            for stage, data in [('C', rows), ('3-loop', candidate)]:
                (root / stage / 'trials.json').write_text(json.dumps(data), encoding='utf-8')
            with redirect_stdout(io.StringIO()) as output:
                self.assertEqual(run.main(args), 0)
            self.assertEqual([g['pairs'] for g in json.loads(output.getvalue())['cohorts']], [3, 3])
            for stage, data in [('C', rows), ('3-loop', candidate)]:
                shortened = [dict(r, suite='dev', rounds=1) for r in data if r['trial'] == 1]
                (root / stage / 'trials.json').write_text(json.dumps(shortened), encoding='utf-8')
            manifest.write_text(json.dumps({'dev': {'rounds': 3}, 'regression_thresholds': {
                'score_pp': 1, 'cost_per_solved_pct': 5}}), encoding='utf-8')
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                self.assertNotEqual(run.main(args), 0)

    def test_gate_requires_thresholds_and_corrected_interval(self):
        from run import gate

        pairs = [(self._trial(task_id=str(i), solved=i != 0, rounds=1),
                  self._trial(task_id=str(i), solved=i != 1, rounds=1, binary_digest='b'))
                 for i in range(12)]
        for thresholds in (None, {'score_pp': None, 'cost_per_solved_pct': None}):
            with self.subTest(thresholds=thresholds):
                result = gate('3-loop', pairs, regression_thresholds=thresholds, resamples=100)
                self.assertEqual(result['status'], 'inconclusive')
                self.assertFalse(result['pass'])
        result = gate('3-loop', pairs, regression_thresholds={'score_pp': 27, 'cost_per_solved_pct': 100})
        self.assertGreater(result['bootstrap_95']['score_ci'][0], -0.27)
        self.assertLess(result['bootstrap_9875']['score_ci'][0], -0.27)
        self.assertEqual(result['status'], 'inconclusive')
        self.assertFalse(result['pass'])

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
        # cohort='guided' must be rejected on all non-guided stages/variants.
        self.assertRaises(ValueError, resolve_variant, "A", "pi", "standard", cohort="guided")
        self.assertRaises(ValueError, resolve_variant, "C", "minimal-core4", "frontier", cohort="guided")
        self.assertRaises(ValueError, resolve_variant, "C", "minimal-bash", "frontier", cohort="guided")
        self.assertRaises(ValueError, resolve_variant, "3-loop", "loop", "standard", cohort="guided")
        self.assertRaises(ValueError, resolve_variant, "3-final", "bundle", "standard", cohort="guided")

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
        float_schema = self._trial()
        float_schema["schema_version"] = 1.0
        self.assertRaises(ValueError, validate_sidecar, float_schema)

        from harbor_agent import score_harbor_trial
        neg_inc = score_harbor_trial(sidecar=self._trial(incomplete_calls=-1), reward=1.0, verifier_ok=True)
        self.assertTrue(neg_inc["missing_data"])
        nan_rew = score_harbor_trial(sidecar=self._trial(), reward=float("nan"), verifier_ok=True)
        self.assertTrue(nan_rew["missing_data"])
        self.assertFalse(nan_rew["solved"])

        from run import check_distinct_artifacts
        bad_argv = self._trial()
        bad_argv["behavior_argv"] = "bare-string"
        self.assertRaises(ValueError, check_distinct_artifacts, [(self._trial(), bad_argv)])
        self.assertRaises(ValueError, pair_trials, [self._trial(timeout_s=0)], [self._trial(timeout_s=0)])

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

    def test_perf_gate(self):
        from micro import summarize_micro
        from run import perf_gate

        def _make_payload(wall_10, wall_200, s_cow_200, s_alloc_200, l_alloc_200, s_cow_10=0):
            rows = []
            for t in (10, 50, 100, 200):
                wall = wall_10 if t == 10 else (wall_200 if t == 200 else 100.0)
                s_cow = s_cow_10 if t == 10 else (s_cow_200 if t == 200 else 0)
                s_alloc = 1 if t != 200 else s_alloc_200
                l_alloc = 10 if t != 200 else l_alloc_200
                for _ in range(7):
                    rows.append(
                        {
                            "turns": t,
                            "provider_calls": t,
                            "owned_calls": 0,
                            "retained_requests": 0,
                            "wall_ms": wall,
                            "session": {
                                "cow_clones": s_cow,
                                "explicit_clones": 0,
                                "growths": 1,
                                "allocations": s_alloc,
                            },
                            "loop": {
                                "cow_clones": 0,
                                "explicit_clones": 0,
                                "growths": 1,
                                "allocations": l_alloc,
                            },
                            "measurement_points": ["session.cow", "loop.alloc"],
                        }
                    )
            return summarize_micro(rows)

        ref = _make_payload(20.0, 1000.0, 200, 200, 0, s_cow_10=10)
        boundary = _make_payload(20.0, 800.0, 100, 100, 0, s_cow_10=10)
        regressed_10 = _make_payload(20.1, 700.0, 0, 1, 0, s_cow_10=0)

        at_boundary = perf_gate(ref, boundary)
        regressed_at_10 = perf_gate(ref, regressed_10)
        self.assertTrue(at_boundary["pass"], at_boundary)
        self.assertFalse(regressed_at_10["pass"], regressed_at_10)

        # Per-kind check: session.cow_clones passes, session.explicit_clones regresses above 0.5x
        ref_exp = _make_payload(20.0, 1000.0, 200, 200, 0, s_cow_10=10)
        for row in ref_exp["raw"]:
            if row["turns"] == 200:
                row["session"]["explicit_clones"] = 10
        cand_exp = _make_payload(20.0, 700.0, 0, 10, 0, s_cow_10=0)
        for row in cand_exp["raw"]:
            if row["turns"] == 200:
                row["session"]["explicit_clones"] = 10
        self.assertFalse(
            perf_gate(summarize_micro(ref_exp["raw"]), summarize_micro(cand_exp["raw"]))["pass"]
        )

    def test_validate_sidecar_requires_schema_version_and_valid_semantic_loop_events(self):
        from harbor_agent import score_harbor_trial, validate_sidecar

        missing_sv = self._trial()
        del missing_sv["schema_version"]
        self.assertRaises(ValueError, validate_sidecar, missing_sv)
        self.assertTrue(score_harbor_trial(sidecar=missing_sv, reward=1.0, verifier_ok=True)["missing_data"])

        for bad_sv in (True, False, 2, 1.0, "1", None):
            with self.subTest(schema_version=bad_sv):
                row = self._trial()
                row["schema_version"] = bad_sv
                self.assertRaises(ValueError, validate_sidecar, row)
                self.assertTrue(score_harbor_trial(sidecar=row, reward=1.0, verifier_ok=True)["missing_data"])

        for bad_sle in (True, False, -1, 1.5, "0"):
            with self.subTest(semantic_loop_events=bad_sle):
                row = self._trial()
                row["semantic_loop_events"] = bad_sle
                self.assertRaises(ValueError, validate_sidecar, row)
                self.assertTrue(score_harbor_trial(sidecar=row, reward=1.0, verifier_ok=True)["missing_data"])

        # Invalid CallKind and missing/bool/negative tokens must fail validate_sidecar directly.
        bad_kind = self._trial()
        bad_kind["usage"] = {"bogus": {"input": 1, "cached": 0, "cache_write": 0, "output": 1, "cost_usd": 0.01}}
        self.assertRaises(ValueError, validate_sidecar, bad_kind)
        for bad_entry in (
            {"input": 1, "cached": 0, "output": 1, "cost_usd": 0.01},
            {"input": True, "cached": 0, "cache_write": 0, "output": 1, "cost_usd": 0.01},
            {"input": 1, "cached": -1, "cache_write": 0, "output": 1, "cost_usd": 0.01},
        ):
            with self.subTest(bad_usage_entry=bad_entry):
                row = self._trial()
                row["usage"] = {"main": bad_entry}
                self.assertRaises(ValueError, validate_sidecar, row)

        ok_null = self._trial()
        ok_null["semantic_loop_events"] = None
        validate_sidecar(ok_null)
        ok_zero = self._trial()
        ok_zero["semantic_loop_events"] = 0
        validate_sidecar(ok_zero)

    def test_gate_rejects_mixed_tiers(self):
        from run import gate

        p1 = (self._trial(task_id="t1", tier="standard", rounds=1), self._trial(task_id="t1", tier="standard", rounds=1, binary_digest="sha256:b"))
        p2 = (self._trial(task_id="t2", tier="compact", rounds=1), self._trial(task_id="t2", tier="compact", rounds=1, binary_digest="sha256:b"))
        self.assertRaises(ValueError, gate, "3-loop", [p1, p2], regression_thresholds={"score_pp": 1, "cost_per_solved_pct": 5})

    def test_manifest_dev_jsonl_path_resolves_without_double_prefix(self):
        from run import load_manifest

        manifest_path = BENCH_DIR / "manifest.json"
        manifest = load_manifest(manifest_path)
        self.assertEqual(manifest["dev"]["path"], "dev.jsonl")
        self.assertEqual((manifest_path.parent / manifest["dev"]["path"]).resolve(), (BENCH_DIR / "dev.jsonl").resolve())

    def _micro_payload(self, wall_200, loop_alloc_200, session_alloc_200=0):
        from micro import summarize_micro

        rows = []
        for t in (10, 50, 100, 200):
            for _ in range(7):
                rows.append({
                    "turns": t,
                    "provider_calls": t,
                    "owned_calls": 0,
                    "retained_requests": 0,
                    "wall_ms": wall_200 if t == 200 else 100.0,
                    "session": {
                        "cow_clones": 0,
                        "explicit_clones": 0,
                        "growths": 1,
                        "allocations": session_alloc_200 if t == 200 else 0,
                    },
                    "loop": {
                        "cow_clones": 0,
                        "explicit_clones": 0,
                        "growths": 1,
                        "allocations": loop_alloc_200 if t == 200 else 0,
                    },
                    "measurement_points": ["session.cow", "loop.alloc"],
                })
        return summarize_micro(rows)

    def test_dc_wave5_perf_gate_recomputes_summary_from_raw(self):
        from run import perf_gate

        ref = self._micro_payload(1000.0, 200)
        tampered = self._micro_payload(1000.0, 200)
        tampered["summary"]["200"]["median_wall_ms"] = 1.0
        with self.assertRaises(ValueError):
            perf_gate(ref, tampered)

    def test_dc_wave5_perf_gate_loop_half_ratio(self):
        from run import perf_gate

        ref = self._micro_payload(1000.0, 200)
        cand = self._micro_payload(700.0, 150)
        result = perf_gate(ref, cand)
        self.assertFalse(result["pass"], result)
        self.assertTrue(any("loop.allocations" in r and "0.50x" in r for r in result["reasons"]), result)

    def test_dc_wave5_score_trial_validates_usage_map(self):
        from harbor_agent import score_harbor_trial

        sidecar = {
            "schema_version": 1,
            "incomplete_calls": 0,
            "usage": {"evil": {"input": 1, "cached": 0, "cache_write": 0, "output": 1, "cost_usd": 1.0}},
        }
        scored = score_harbor_trial(sidecar=sidecar, reward=1.0, verifier_ok=True)
        self.assertTrue(scored["missing_data"])
        sidecar["usage"] = {"main": {"input": 1, "cached": 0, "cache_write": 0, "output": 1, "cost_usd": 1.0}}
        scored_ok = score_harbor_trial(sidecar=sidecar, reward=1.0, verifier_ok=True)
        self.assertFalse(scored_ok["missing_data"])

    def test_dc_wave5_gate_requires_nonempty_tier_and_valid_sidecar(self):
        from run import gate

        bad_tier = [(self._trial(task_id="t1", tier="", rounds=1),
                     self._trial(task_id="t1", tier="", rounds=1, binary_digest="sha256:b"))]
        with self.assertRaises(ValueError):
            gate("3", bad_tier, regression_thresholds={"score_pp": 1, "cost_per_solved_pct": 5}, resamples=10)
        bad_usage = self._trial(task_id="t1", rounds=1)
        bad_usage["usage"] = {"evil": {"input": 1, "cached": 0, "cache_write": 0, "output": 1, "cost_usd": 1.0}}
        with self.assertRaises(ValueError):
            gate("3", [(bad_usage, self._trial(task_id="t1", rounds=1, binary_digest="sha256:b"))],
                 regression_thresholds={"score_pp": 1, "cost_per_solved_pct": 5}, resamples=10)

    def test_dc_wave5_mandatory_behavioral_fields_and_strict_flags(self):
        from run import _verify_behavioral_flags

        resolved = {"profile": "minimal", "no_mcp": True, "extra_argv": []}
        base = {"raw_harness_profile": "minimal",
                "behavior_argv": ["-p", "--harness-profile", "minimal", "--no-mcp"]}
        _verify_behavioral_flags(base, resolved, "test")
        with self.assertRaises(ValueError):
            _verify_behavioral_flags({"behavior_argv": base["behavior_argv"]}, resolved, "test")
        with self.assertRaises(ValueError):
            _verify_behavioral_flags({"raw_harness_profile": "minimal"}, resolved, "test")
        with self.assertRaises(ValueError):
            _verify_behavioral_flags(
                {**base, "behavior_argv": [*base["behavior_argv"], "--bogus-flag", "x"]},
                resolved, "test")

    def test_dc_wave5_extract_behavioral_argv_canonicalizes_equals(self):
        from harbor_agent import extract_behavioral_argv
        from run import check_distinct_artifacts

        self.assertEqual(
            extract_behavioral_argv(["mehh", "--tools=bash", "--mode", "json"]),
            ["--tools", "bash", "--mode", "json"],
        )
        a = self._trial(task_id="t1", binary_digest="sha256:same", behavior_argv=["--tools=bash"])
        b = self._trial(task_id="t1", binary_digest="sha256:same", behavior_argv=["--tools", "bash"])
        with self.assertRaises(ValueError):
            check_distinct_artifacts([(a, b)])

    def test_dc_wave5_reserved_names_and_ads_rejected(self):
        import tempfile

        import run

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            for bad in ("CON", "con.txt", "dir/NUL", "file.txt:stream", "a:b"):
                with self.subTest(path=bad):
                    with self.assertRaises(ValueError):
                        run._resolve_contained_path(base, bad, "test")
            with self.assertRaises(ValueError):
                run._safe_bench_dir("CON")
            with self.assertRaises(ValueError):
                run._safe_bench_dir("aux")

    def test_dc_wave5_raw_metrics_type_tightening(self):
        import run

        raw = dict(schema_version=1, task_id="t1", trial=1, model="m", provider="p",
                   tier="standard", build_variant=None, raw_harness_profile="auto",
                   effective_harness_profile="guided", solved=None, exit_status=0,
                   incomplete_calls=0, wall_ms=10, peak_rss_mb=24.0, turns=2,
                   compactions=1, repetition_loop_events=0, semantic_loop_events=3,
                   usage={"main": dict(input=100, cached=20, cache_write=5, output=40, cost_usd=0.25)})
        run._raw_metrics(raw)
        for mutate in (
            lambda r: r.update(schema_version=2),
            lambda r: r.update(solved="yes"),
            lambda r: r.update(model=""),
            lambda r: r.update(model=123),
            lambda r: r.update(task_id=""),
        ):
            bad = dict(raw)
            mutate(bad)
            with self.assertRaises(ValueError):
                run._raw_metrics(bad)

    def test_dc_wave5_windows_peak_rss_pid_guard(self):
        from harbor_agent import windows_peak_rss_mb

        self.assertIsNone(windows_peak_rss_mb(0x1_0000_0000))
        self.assertIsNone(windows_peak_rss_mb(0))

    def test_dc_wave5_micro_strips_bench_variant_env(self):
        import os
        import tempfile
        from types import SimpleNamespace
        from unittest.mock import patch

        import micro

        captured = {}

        def fake_run(cmd, **kwargs):
            captured.update(kwargs)
            return SimpleNamespace(returncode=3, stdout="", stderr="")

        with patch.dict(os.environ, {"MEHH_BENCH_VARIANT": "verify", "PATH": "/bin"}), \
                patch.object(micro.subprocess, "run", fake_run):
            with self.assertRaises(SystemExit):
                micro.run_micro(Path(tempfile.gettempdir()))
        self.assertIsNotNone(captured.get("env"))
        self.assertNotIn("MEHH_BENCH_VARIANT", captured["env"])
        self.assertEqual(captured["env"].get("PATH"), "/bin")

    def test_verify_behavioral_flags_strict_profile_values_and_duplicates(self):
        import run

        resolved = {"profile": "minimal", "no_mcp": True, "extra_argv": []}
        good = {
            "raw_harness_profile": "minimal",
            "behavior_argv": ["--harness-profile", "minimal", "--no-mcp", "--model", "claude-sonnet-5-5"],
        }
        run._verify_behavioral_flags(good, resolved, "good")

        for bad_argv in (
            ["unexpected-positional", "--harness-profile", "minimal", "--no-mcp"],
            ["--no-mcp", "--model", "claude-sonnet-5-5"],
            ["--harness-profile", "minimal", "--model", "--no-mcp"],
            ["--harness-profile", "minimal", "--no-mcp", "--model", "a", "--model", "b"],
        ):
            with self.assertRaises(ValueError, msg=f"should reject {bad_argv!r}"):
                run._verify_behavioral_flags(
                    {"raw_harness_profile": "minimal", "behavior_argv": bad_argv},
                    resolved,
                    "bad",
                )

        # Transient PermissionError (Windows WinError 5) during atomic replace must retry cleanly.
        import os
        import tempfile
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "trials.json"
            real_replace = os.replace
            attempts = 0

            def flaky_replace(src, dst):
                nonlocal attempts
                attempts += 1
                if attempts <= 2:
                    raise PermissionError("simulated WinError 5")
                return real_replace(src, dst)

            with patch.object(run.os, "replace", side_effect=flaky_replace), \
                    patch.object(run.time, "sleep"):
                run._write_text_atomic(target, '{"ok": true}', "trials")
            self.assertEqual(attempts, 3)
            self.assertEqual(target.read_text(encoding="utf-8"), '{"ok": true}')
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["trials.json"])

    def test_raw_metrics_rejects_unknown_raw_harness_profile_and_pilot_traversal(self):
        import argparse
        import run

        bad = dict(
            schema_version=1, task_id="t1", trial=1, model="m", provider="p",
            tier="standard", build_variant="A", raw_harness_profile="bogus",
            effective_harness_profile="minimal", solved=None, exit_status=0,
            wall_ms=10, peak_rss_mb=1.0, turns=1, compactions=0,
            repetition_loop_events=0, semantic_loop_events=0,
            usage={"main": dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.0)},
        )
        with self.assertRaises(ValueError):
            run._raw_metrics(bad)

        for bad_task in ("../escape", "a/b", "a\\b", "CON", "task "):
            with self.assertRaises(ValueError, msg=f"should reject {bad_task!r}"):
                run._pilot_output_dir(
                    argparse.Namespace(stage="A", variant="mehh", tier="standard", task_id=bad_task, trial=1)
                )

    def test_cmd_freeze_blocks_non_ready_manifest(self):
        import argparse
        import json
        import tempfile
        import run

        with tempfile.TemporaryDirectory() as td:
            mpath = Path(td) / "manifest.json"
            mpath.write_text(json.dumps({"status": "PENDING", "blocked_reasons": []}), encoding="utf-8")
            rc = run._cmd_freeze(argparse.Namespace(manifest=mpath, stage="A"))
            self.assertEqual(rc, 2)

    def test_verify_behavioral_flags_no_mcp_equals_extra_value_and_tools_equals(self):
        import run

        resolved = {"profile": "minimal", "no_mcp": True, "extra_argv": ["--tools=bash", "--custom-flag"]}
        with self.assertRaises(ValueError):
            run._verify_behavioral_flags(
                {
                    "raw_harness_profile": "minimal",
                    "behavior_argv": ["--harness-profile", "minimal", "--no-mcp=false", "--tools", "bash", "--custom-flag"],
                },
                resolved,
                "no_mcp_false",
            )
        with self.assertRaises(ValueError):
            run._verify_behavioral_flags(
                {
                    "raw_harness_profile": "minimal",
                    "behavior_argv": ["--harness-profile", "minimal", "--no-mcp", "--tools", "bash", "--model", "--custom-flag"],
                },
                resolved,
                "smuggled_extra",
            )
        run._verify_behavioral_flags(
            {
                "raw_harness_profile": "minimal",
                "behavior_argv": ["--harness-profile", "minimal", "--no-mcp", "--tools", "bash", "--custom-flag"],
            },
            resolved,
            "tools_eq_good",
        )

    def test_pilot_output_dir_validates_tier_and_trial_and_micro_checks_before_spawn(self):
        import argparse
        import tempfile
        from unittest.mock import patch
        import micro
        import run

        for bad_tier in ("a/b", "CON", "unknown"):
            with self.assertRaises(ValueError):
                run._pilot_output_dir(
                    argparse.Namespace(stage="A", variant="mehh", tier=bad_tier, task_id="t1", trial=1)
                )
        for bad_trial in (0, -1, True, "1"):
            with self.assertRaises(ValueError):
                run._pilot_output_dir(
                    argparse.Namespace(stage="A", variant="mehh", tier="standard", task_id="t1", trial=bad_trial)
                )

        # Verify micro.run_micro rejects symlink/reparse out_dir BEFORE spawning cargo test.
        with tempfile.TemporaryDirectory() as td:
            link_path = Path(td) / "out_link"
            called = False

            def fake_run(*_a, **_kw):
                nonlocal called
                called = True
                raise AssertionError("cargo test must not run for unsafe out_dir")

            with patch.object(micro, "assert_not_symlink_or_reparse", side_effect=ValueError("unsafe")), \
                    patch.object(micro.subprocess, "run", fake_run):
                with self.assertRaises(ValueError):
                    micro.run_micro(link_path)
            self.assertFalse(called)

    def test_final_once(self):
        import tempfile
        from run import PHASE3_MECHANISMS, authorize_final, select_bundle_mechanisms

        digest = "sha256:" + "d" * 64
        bin_dev = "sha256:" + "1" * 64
        bin_other = "sha256:" + "2" * 64

        def make_verdicts(*, loop_status="pass", loop_pass=True, drop_compact=False, harbor_digest=bin_dev):
            mechs = {}
            for m in PHASE3_MECHANISMS:
                is_loop = m == "loop"
                cell_ok = {"pass": True, "status": "pass"}
                cell = {"pass": loop_pass, "status": loop_status} if is_loop else cell_ok
                dev_tiers = {"standard": dict(cell_ok)}
                harbor_tiers = {"standard": dict(cell_ok)}
                if not (is_loop and drop_compact):
                    dev_tiers["compact"] = dict(cell)
                    harbor_tiers["compact"] = dict(cell)
                mechs[m] = {"dev": dev_tiers, "harbor": harbor_tiers}
            return {
                "seal_digest": digest,
                "bundle_mechanisms": list(PHASE3_MECHANISMS),
                "mechanisms": mechs,
                "bundle_artifacts": {
                    "dev": {"standard": bin_dev, "compact": bin_dev},
                    "harbor": {"standard": harbor_digest, "compact": bin_dev},
                },
            }

        passed = make_verdicts()
        incomplete = make_verdicts()
        del incomplete["mechanisms"]["handoff"]
        missing_tier = make_verdicts(drop_compact=True)
        bad_harbor_digest = make_verdicts(harbor_digest=bin_other)
        inconclusive_loop = make_verdicts(loop_status="inconclusive", loop_pass=False)

        rejected_bundle = select_bundle_mechanisms(inconclusive_loop)
        self.assertNotIn("loop", rejected_bundle)
        self.assertEqual(rejected_bundle, ["verify", "map", "handoff"])

        with tempfile.TemporaryDirectory() as tmp:
            receipt = Path(tmp) / "holdout.receipt.json"
            self.assertRaises(PermissionError, authorize_final, incomplete, digest, receipt)
            self.assertFalse(receipt.exists())

            self.assertRaises(PermissionError, authorize_final, missing_tier, digest, receipt)
            self.assertRaises(PermissionError, authorize_final, bad_harbor_digest, digest, receipt)
            self.assertRaises(
                PermissionError,
                authorize_final,
                make_verdicts(),
                "sha256:" + "e" * 64,
                receipt,
            )

            # Inconclusive/failed mechanism must not be bundled if pre-built bundle disagrees,
            # and missing bundle_mechanisms must never silently authorize.
            mismatched_bundle = {
                **inconclusive_loop,
                "bundle_mechanisms": ["verify", "loop", "map", "handoff"],
            }
            self.assertRaises(PermissionError, authorize_final, mismatched_bundle, digest, receipt)
            no_mechs = dict(passed)
            del no_mechs["bundle_mechanisms"]
            self.assertRaises(PermissionError, authorize_final, no_mechs, digest, receipt)
            self.assertFalse(receipt.exists())

            # Symlink ancestor under custodian dir must raise PermissionError before mkdir.
            bad_cust_link = Path(tmp) / "cust_link"
            nested_receipt = bad_cust_link / "sub" / "holdout.receipt.json"
            from unittest.mock import patch
            real_lstat = Path.lstat
            def fake_lstat(p_self):
                if p_self == bad_cust_link:
                    from types import SimpleNamespace
                    return SimpleNamespace(st_mode=0o120000, st_file_attributes=0)
                return real_lstat(p_self)
            with patch.object(Path, "is_symlink", autospec=True, side_effect=lambda s: s == bad_cust_link), \
                    patch.object(Path, "lstat", autospec=True, side_effect=fake_lstat):
                self.assertRaises(PermissionError, authorize_final, passed, digest, nested_receipt)
            self.assertFalse(bad_cust_link.exists())

            # Receipt inside repo checkout must be rejected.
            repo_receipt = BENCH_DIR / "receipt_inside_repo.json"
            self.assertRaises(PermissionError, authorize_final, passed, digest, repo_receipt)

            # Single-shot open succeeds once, preserves receipt even across partial/used replays.
            used_receipt = Path(tmp) / "used.receipt.json"
            authorize_final(passed, digest, used_receipt)
            self.assertTrue(used_receipt.is_file())
            self.assertRaises(FileExistsError, authorize_final, passed, digest, used_receipt)

        # Verify harbor_agent env helpers require & isolate MEHH_BENCH_BUNDLE_MECHANISMS for bundle builds.
        import harbor_agent
        with self.assertRaises(ValueError):
            harbor_agent.clean_build_env({}, build_variant="bundle")
        with self.assertRaises(ValueError):
            harbor_agent.clean_build_env({}, build_variant="verify", bundle_mechanisms=["verify"])
        b_env = harbor_agent.clean_build_env(
            {"MEHH_BENCH_VARIANT": "loop", "MEHH_BENCH_BUNDLE_MECHANISMS": "loop"},
            build_variant="bundle",
            bundle_mechanisms=["verify", "map", "handoff"],
        )
        self.assertEqual(b_env["MEHH_BENCH_VARIANT"], "bundle")
        self.assertEqual(b_env["MEHH_BENCH_BUNDLE_MECHANISMS"], "verify,map,handoff")
        r_env = harbor_agent.clean_runtime_env(b_env)
        self.assertNotIn("MEHH_BENCH_VARIANT", r_env)
        self.assertNotIn("MEHH_BENCH_BUNDLE_MECHANISMS", r_env)

        # Verify all 5 Phase 3 Rust selectors explicitly whitelist ("bundle") AND check bundle_mechanism_selected.
        root = BENCH_DIR.parent.parent
        expected_selectors = [
            ("crates/mehh-coding-agent/src/verification_state.rs", "verify"),
            ("crates/mehh-coding-agent/src/tool_inspection.rs", "loop"),
            ("crates/mehh-tools/src/analyze.rs", "map"),
            ("crates/mehh-coding-agent/src/verification_state.rs", "handoff"),
            ("crates/mehh-cli/src/bench_summary.rs", "MEHH_BENCH_VARIANT"),
        ]
        for rel_path, needle in expected_selectors:
            src = (root / rel_path).read_text(encoding="utf-8")
            self.assertIn(needle, src, f"{rel_path} missing selector {needle!r}")
            if needle != "MEHH_BENCH_VARIANT":
                self.assertIn(f'Some("{needle}" | "bundle")', src, f"{rel_path} must gate explicitly")
                self.assertIn(f'bundle_mechanism_selected("{needle}")', src, f"{rel_path} must enforce allowlist")
        lib_src = (root / "crates/mehh-tools/src/lib.rs").read_text(encoding="utf-8")
        self.assertIn("MEHH_BENCH_BUNDLE_MECHANISMS", lib_src)
        self.assertIn("None => false", lib_src)
        sum_src = (root / "crates/mehh-cli/src/bench_summary.rs").read_text(encoding="utf-8")
        self.assertIn("MEHH_BENCH_BUNDLE_MECHANISMS", sum_src)

    def test_profile_threshold(self):
        from run import profile_decision

        def make_tb_failures(total: int, exclusive: int, *, mixed: int = 0):
            rows = []
            for i in range(total):
                if i < exclusive:
                    causes = ["detached_stdin"] if i % 2 == 0 else ["daemon_killed"]
                elif i < exclusive + mixed:
                    causes = ["detached_stdin", "verifier_failed"]
                else:
                    causes = ["verifier_failed"]
                rows.append({"suite": "terminal_bench", "phase": "2", "causes": causes, "attributed": True})
            return rows

        good_trace = {"cache_warmer": {"avoided_miss_cost": 1.5, "idle_warmup_cost": 0.4}, "sources": ["trace.json"]}
        at_5_percent = profile_decision(make_tb_failures(100, 5), good_trace)
        at_6_percent = profile_decision(make_tb_failures(100, 6), good_trace)
        mixed_cause = profile_decision(make_tb_failures(100, 4, mixed=6), good_trace)
        no_evidence = profile_decision([], {})

        self.assertFalse(at_5_percent["evaluate_pty"])
        self.assertTrue(at_6_percent["evaluate_pty"])
        self.assertFalse(mixed_cause["evaluate_pty"])
        self.assertFalse(no_evidence["evaluate_cache_warmer"])
        self.assertEqual(no_evidence["status"], "insufficient_evidence")

        # Additional edge cases: missing attribution, wrong suite/phase, zero net cache benefit.
        missing_attr = profile_decision(
            [{"suite": "terminal_bench", "phase": "1", "causes": []}],
            good_trace,
        )
        self.assertFalse(missing_attr["evaluate_pty"])
        self.assertEqual(missing_attr["pty"]["status"], "insufficient_evidence")

        wrong_suite_phase = profile_decision(
            [
                {"suite": "swe_bench_verified", "phase": "2", "causes": ["detached_stdin"]},
                {"suite": "terminal_bench", "phase": "3", "causes": ["detached_stdin"]},
            ],
            good_trace,
        )
        self.assertEqual(wrong_suite_phase["denominator"], 0)
        self.assertFalse(wrong_suite_phase["evaluate_pty"])

        zero_benefit = profile_decision(
            make_tb_failures(100, 10),
            {"cache_warmer": {"avoided_miss_cost": 0.5, "idle_warmup_cost": 0.5}},
        )
        self.assertFalse(zero_benefit["evaluate_cache_warmer"])
        self.assertEqual(zero_benefit["cache_warmer"]["net_benefit"], 0.0)
        with self.assertRaises(ValueError):
            profile_decision(["corrupted_row"], good_trace)

    def test_workflow_error_and_sanitize_stderr_redact_secret_patterns(self):
        import harbor_agent
        import run

        secrets = [
            "ghp_1234567890abcdef1234",
            "github_pat_11ABCDEFG_0123456789",
            "xai-abcdefghijklmnop1234",
            "fw_abcdefghijkl",
            "csk-abcdefghijkl",
            "pplx-abcdefghijkl",
            "AKIAIOSFODNN7EXAMPLE",
            "AKIAIOSFODNN7EXAMPLE_extra",
            "Bearer top_secret_bearer_token_99",
            'Bearer "opaque_token_1234"',
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ]
        # Direct _sanitize_stderr redacts every pattern without mangling ordinary error tokens.
        for tok in secrets:
            cleaned = harbor_agent._sanitize_stderr(f"ERR_CODE_42 failed near {tok} sha256:" + "a" * 64)
            # For AKIAIOSFODNN7EXAMPLE_extra, ensure the key prefix itself is gone.
            core = tok.removesuffix("_extra")
            self.assertNotIn(core, cleaned)
            self.assertIn("[REDACTED]", cleaned)
            self.assertIn("ERR_CODE_42", cleaned)
            self.assertIn("sha256:" + "a" * 64, cleaned)

        for benign in ("task-12345678", "disk-partition", "bearer validation"):
            self.assertEqual(harbor_agent._sanitize_stderr(benign), benign)

        lock = dict(name="adaptive", config_digest="sha256:" + "b" * 64)
        base_wf = dict(lock, unpriced_calls=0, extra_calls=1, skip_reason=None)
        for tok in secrets:
            core = tok.removesuffix("_extra")
            for field in ("skip_reason", "extra_calls", "unpriced_calls"):
                ev = run._sanitize_raw_evidence(
                    {"schema_version": 1, "workflow": dict(base_wf, **{field: tok})}
                )
                self.assertNotIn("workflow", ev)
                self.assertNotIn(core, ev["workflow_error"])
            # Also cover unexpected key names carrying secret tokens.
            ev_key = run._sanitize_raw_evidence(
                {"schema_version": 1, "workflow": dict(base_wf, **{tok: 1})}
            )
            self.assertNotIn("workflow", ev_key)
            self.assertNotIn(core, ev_key["workflow_error"])

        # _safe_workflow_key rejects long, space/opaque, control, and ANSI keys.
        long_key = "k" * 41
        self.assertEqual(harbor_agent._safe_workflow_key(long_key), "<invalid_key len=41>")
        self.assertEqual(harbor_agent._safe_workflow_key("bad key"), "<invalid_key len=7>")
        self.assertEqual(harbor_agent._safe_workflow_key("bad\x00key"), "<invalid_key len=7>")
        ansi_key = "\x1b[31msecret\x1b[0m"
        self.assertEqual(harbor_agent._safe_workflow_key(ansi_key), f"<invalid_key len={len(ansi_key)}>")
        # _safe_workflow_value blocks non-prefix digit-bearing opaque strings under allow_enum=True.
        self.assertEqual(
            harbor_agent._safe_workflow_value("a1b2c3d4e5f6g7h8", allow_enum=True),
            "type=str",
        )
        # _check_workflow must not interpolate raw argv in ValueError.
        with self.assertRaises(ValueError) as bad_argv:
            run._check_workflow({"argv": "sk-supersecret123456"})
        self.assertNotIn("sk-supersecret123456", str(bad_argv.exception))
        self.assertIn("expected sequence of str, got str", str(bad_argv.exception))


if __name__ == "__main__":
    unittest.main()

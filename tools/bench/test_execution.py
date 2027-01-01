import asyncio
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import harbor_agent
import run
from micro import summarize_micro
import test_bench


class ExecutionTests(unittest.TestCase):
    def test_workflow_roundtrip_and_baseline_isolation(self):
        lock = dict(name='adaptive', config_digest='sha256:' + 'a' * 64)
        spec = dict(agent='mehh', profile='auto', tier='standard', task_id='t1', trial=1,
                    model='m', provider='p', build_variant=None)
        raw = dict(schema_version=1, task_id='t1', trial=1, model='m', provider='p',
                   build_variant=None, raw_harness_profile='auto', effective_harness_profile='guided',
                   solved=None, exit_status=0, incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
                   usage={'main': dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.01)},
                   workflow=dict(lock, unpriced_calls=1, extra_calls=1, skip_reason=None))
        self.assertRaises(ValueError, run._raw_metrics, raw)
        self.assertRaises(ValueError, run._join_trial, spec, raw, 1, False)
        ordinary = {k: v for k, v in raw.items() if k != 'workflow'}
        self.assertRaises(ValueError, run._raw_metrics, dict(ordinary, behavior_argv=['--workflow=default']))
        spec.update(workflow_lock=lock, behavior_argv=['--workflow', 'adaptive'])
        for invalid in (ordinary, dict(raw, workflow=dict(raw['workflow'], name='deep')),
                        dict(raw, workflow=dict(raw['workflow'], config_digest='sha256:' + 'b'*64))):
            self.assertRaises(ValueError, run._join_trial, spec, invalid, 1, False)
        with tempfile.TemporaryDirectory() as tmp:
            journal = Path(tmp) / 'raw.jsonl'
            journal.write_text(json.dumps(run._raw_metrics(raw, lock)), encoding='utf-8')
            clean = json.loads(journal.read_text(encoding='utf-8'))
            for reward, timeout, solved, missing in [(1, False, True, False), (0, False, False, False),
                                                     (None, False, False, True), (1, True, False, False)]:
                row = run._join_trial(spec, clean, reward, timeout)
                self.assertEqual(row['workflow'], raw['workflow'])
                self.assertEqual((row['solved'], row['missing_data']), (solved, missing))
                self.assertIsNone(row['cost_usd'])

    def test_adapter_keeps_instruction_off_shell_and_checks_remote_hash(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / 'mehh'
            binary.write_bytes(b'fixture')
            digest = harbor_agent.sha256_file(binary)
            commands = []
            uploads = []

            class Environment:
                async def upload_file(self, source, target):
                    uploads.append(Path(source).read_bytes())

                async def exec(self, command, **kwargs):
                    commands.append(command)
                    return SimpleNamespace(return_code=0, stdout=digest[7:] + '  mehh')

                async def download_file(self, source, target):
                    Path(target).write_text('{"schema_version":1}', encoding='utf-8')

            dest = Path(tmp) / 'raw.json'
            instruction = '$(echo unsafe)\nquote\' and "'
            seen_envs = []
            orig_exec = Environment.exec

            async def recording_exec(self_env, command, **kwargs):
                if 'env' in kwargs:
                    seen_envs.append(dict(kwargs['env']))
                return await orig_exec(self_env, command, **kwargs)

            Environment.exec = recording_exec
            options = dict(binary=binary, digest=digest, argv=['-p', '--model', 'a b'],
                           env={'MEHH_BENCH_VARIANT': 'loop'}, destination=dest, timeout=30)
            asyncio.run(harbor_agent.invoke(Environment(), instruction, **options))
            self.assertTrue(seen_envs and 'MEHH_BENCH_VARIANT' not in seen_envs[-1])
            self.assertIn(instruction.encode(), uploads)
            self.assertNotIn(instruction, ' '.join(commands))
            self.assertIn('<', commands[-1])
            self.assertIn("'a b'", commands[-1])
            self.assertTrue(dest.is_file())
            binary.write_bytes(b'changed')
            options['digest'] = harbor_agent.sha256_file(binary)
            with self.assertRaises(ValueError):
                asyncio.run(harbor_agent.invoke(Environment(), instruction, **options))

    def test_missing_sidecar_timeout_keeps_cost_unknown(self):
        result = run._join_trial({'binary': 'agent'}, None, None, True)
        self.assertFalse(result['solved'])
        self.assertTrue(result['missing_data'])
        self.assertIsNone(result['cost_usd'])

    def test_baseline_requires_complete_unmodified_evidence(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                patch.object(run, 'BENCH_DIR', Path(tmp)), redirect_stdout(io.StringIO()), \
                redirect_stderr(io.StringIO()) as errors:
            root = Path(tmp)
            out = root / 'target/bench/A'
            out.mkdir(parents=True)
            rows = [test_bench.MicroBenchTests()._sample(n) for n in (10, 50, 100, 200) for _ in range(7)]
            (out / 'micro.json').write_text(json.dumps(summarize_micro(rows)), encoding='utf-8')
            digest = 'sha256:' + 'a' * 64
            agents = {}
            for name in ('mehh', 'pi', 'freehand'):
                binary = root / name
                binary.write_bytes(name.encode())
                agents[name] = dict(path=str(binary), binary_digest=harbor_agent.sha256_file(binary),
                                    commit='b'*40, diff_digest=digest)
            manifest = dict(status='READY', harbor_revision='36742e1723f8266add9a302756ebaa9bfff97a02',
                            pricing_digest=digest, sandbox_digest=digest, timeout_s=30, seed=1,
                            regression_thresholds=dict(score_pp=1, cost_per_solved_pct=5),
                            models={t: dict(provider='faux', model=t, reasoning='medium')
                                    for t in ('frontier', 'standard')}, artifacts=agents,
                            dev=dict(path='dev.jsonl', count=20, rounds=3),
                            holdout=dict(count=10, digest=digest), official_suites={})
            dev = []
            for suite in ('dev', 'terminal_bench', 'swe_bench_verified'):
                ids = [f'{suite}-{n}' for n in range(20 if suite == 'dev' else 50)]
                if suite != 'dev':
                    manifest['official_suites'][suite] = dict(task_ids=ids, count=50, rounds=3,
                        dataset_revision='rev', path=suite, image_digests=dict.fromkeys(ids, digest))
                for i, task in enumerate(ids):
                    folder = root / suite / task
                    folder.mkdir(parents=True)
                    (folder / 'task.toml').write_text(f'[environment]\ndocker_image="example@{digest}"')
                    (folder / 'tests').mkdir()
                    (folder / 'tests/test.sh').write_text('exit 0')
                    if suite == 'dev':
                        dev.append(json.dumps(dict(task_id=task, path=f'dev/{task}', image_digest=digest,
                            group=['bugfix', 'retrieval', 'shell', 'multifile'][i % 4])))
            (root / 'dev.jsonl').write_text('\n'.join(dev), encoding='utf-8')
            path = root / 'manifest.json'
            path.write_text(json.dumps(manifest), encoding='utf-8')
            flags = ['--stage', 'A', '--manifest', str(path)]

            async def trial(task, spec):
                raw = dict(schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                           provider='faux', model=spec['model'], build_variant=None,
                           raw_harness_profile=spec['profile'], solved=None, exit_status=0,
                           incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
                           usage={'main': dict(input=1, output=1, cached=0, cache_write=0, cost_usd=0.1)})
                raw['unexpected_debug'] = 'private content'
                return raw, 1.0, False

            def execute(suite, variant):
                return run.main(['run', *flags, '--suite', suite, '--variant', variant, '--execute'])

            with patch.object(harbor_agent, 'run_trial', trial, create=True):
                self.assertEqual(execute('dev', 'mehh'), 0, errors.getvalue())
                self.assertNotEqual(run.main(['freeze', *flags]), 0)
                for agent in agents:
                    self.assertEqual(execute('harbor', agent), 0, errors.getvalue())
            self.assertNotIn(b'private content', (out / 'raw.jsonl').read_bytes())
            baseline = root / 'baselines/A.json'
            self.assertFalse(baseline.exists())
            trials = out / 'trials.json'
            original = trials.read_bytes()
            data = json.loads(original)
            self.assertEqual(len(data), 1920)
            data[0]['usage']['main']['cost_usd'] = 0
            trials.write_text(json.dumps(data), encoding='utf-8')
            self.assertNotEqual(run.main(['freeze', *flags]), 0)
            trials.write_bytes(original)
            self.assertEqual(run.main(['freeze', *flags]), 0, errors.getvalue())
            frozen = baseline.read_bytes()
            self.assertEqual(json.loads(frozen)['pairs'], 1200)
            self.assertNotEqual(run.main(['freeze', *flags]), 0)
            self.assertEqual(baseline.read_bytes(), frozen)

    def test_pilot_uses_isolated_output_dir_and_filters_single_trial(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                patch.object(run, 'BENCH_DIR', Path(tmp)), redirect_stdout(io.StringIO()) as out_buf, \
                redirect_stderr(io.StringIO()) as err_buf:
            root = Path(tmp)
            digest = 'sha256:' + 'a' * 64
            agents = {}
            for name in ('mehh', 'pi', 'freehand'):
                binary = root / name
                binary.write_bytes(name.encode())
                agents[name] = dict(path=str(binary), binary_digest=harbor_agent.sha256_file(binary),
                                    commit='b' * 40, diff_digest=digest)
            manifest = dict(status='READY', harbor_revision='36742e1723f8266add9a302756ebaa9bfff97a02',
                            pricing_digest=digest, sandbox_digest=digest, timeout_s=30, seed=1,
                            regression_thresholds=dict(score_pp=1, cost_per_solved_pct=5),
                            models={'frontier': dict(provider='faux', model='f', reasoning='medium'),
                                    'standard': dict(provider='faux', model='s', reasoning='medium')},
                            artifacts=agents, dev=dict(path='dev.jsonl', count=20, rounds=3),
                            holdout=dict(count=10, digest=digest), official_suites={})
            dev = []
            for suite in ('dev', 'terminal_bench', 'swe_bench_verified'):
                ids = [f'{suite}-{n}' for n in range(20 if suite == 'dev' else 50)]
                if suite != 'dev':
                    manifest['official_suites'][suite] = dict(task_ids=ids, count=50, rounds=3,
                        dataset_revision='rev', path=suite, image_digests=dict.fromkeys(ids, digest))
                for i, task in enumerate(ids):
                    folder = root / suite / task
                    folder.mkdir(parents=True)
                    (folder / 'task.toml').write_text(f'[environment]\ndocker_image="example@{digest}"')
                    (folder / 'tests').mkdir()
                    (folder / 'tests/test.sh').write_text('exit 0')
                    if suite == 'dev':
                        dev.append(json.dumps(dict(task_id=task, path=f'dev/{task}', image_digest=digest,
                            group=['bugfix', 'retrieval', 'shell', 'multifile'][i % 4])))
            (root / 'dev.jsonl').write_text('\n'.join(dev), encoding='utf-8')
            path = root / 'manifest.json'
            path.write_text(json.dumps(manifest), encoding='utf-8')

            seen = []
            async def trial(task, spec):
                seen.append((spec['task_id'], spec['trial']))
                raw = dict(schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                           provider='faux', model=spec['model'], tier=None, build_variant=None,
                           raw_harness_profile=spec['profile'], effective_harness_profile='minimal',
                           solved=None, exit_status=0, incomplete_calls=0, wall_ms=10,
                           peak_rss_mb=12.5, semantic_loop_events=0,
                           usage={'main': dict(input=10, output=5, cached=2, cache_write=1, cost_usd=0.1)})
                return raw, 1.0, False

            self.assertNotEqual(run.main(['run', '--stage', 'A', '--manifest', str(path),
                '--suite', 'dev', '--variant', 'mehh', '--tier', 'frontier', '--trial', '2']), 0)
            with patch.object(harbor_agent, 'run_trial', trial, create=True):
                rc = run.main(['run', '--stage', 'A', '--manifest', str(path), '--suite', 'dev',
                    '--variant', 'mehh', '--tier', 'frontier', '--task-id', 'dev-0', '--trial', '2',
                    '--execute'])
            self.assertEqual(rc, 0, err_buf.getvalue())
            self.assertEqual(seen, [('dev-0', 2)])
            self.assertFalse((root / 'target/bench/A/trials.json').exists())
            pilot_dir = root / 'target/bench/pilots/A-mehh-frontier-dev-0-2'
            self.assertTrue((pilot_dir / 'trials.json').is_file())
            payload = json.loads(out_buf.getvalue())
            self.assertEqual(payload['pilot'], {'task_id': 'dev-0', 'trial': 2})

    def test_raw_metrics_preserves_provenance_and_gate_reports_stats(self):
        raw = dict(schema_version=1, task_id='t1', trial=1, model='m', provider='p',
                   tier='standard', build_variant=None, raw_harness_profile='auto',
                   effective_harness_profile='guided', solved=None, exit_status=0,
                   incomplete_calls=0, wall_ms=10, peak_rss_mb=24.0, turns=2,
                   compactions=1, repetition_loop_events=0, semantic_loop_events=3,
                   usage={'main': dict(input=100, cached=20, cache_write=5, output=40, cost_usd=0.25)})
        kept = run._raw_metrics(raw)
        self.assertEqual(kept['tier'], 'standard')
        self.assertEqual(kept['effective_harness_profile'], 'guided')
        self.assertEqual(kept['semantic_loop_events'], 3)
        bad = dict(raw, semantic_loop_events=True)
        self.assertRaises(ValueError, run._raw_metrics, bad)
        bad_neg = dict(raw, semantic_loop_events=-1)
        self.assertRaises(ValueError, run._raw_metrics, bad_neg)

        base_trial = test_bench.RunnerTests()._trial
        r1 = {**base_trial(task_id='t1', solved=True), 'rounds': 1, 'exit_status': 0, 'peak_rss_mb': 10.0}
        c1 = {**base_trial(task_id='t1', solved=False, binary_digest='sha256:b'), 'rounds': 1, 'exit_status': 1, 'peak_rss_mb': 30.0,
              'usage': {'main': dict(input=50, cached=10, cache_write=0, output=20, cost_usd=0.5)}}
        r2 = {**base_trial(task_id='t2', solved=False), 'rounds': 1, 'exit_status': 1, 'peak_rss_mb': 20.0, 'timed_out': True}
        c2 = {**base_trial(task_id='t2', solved=True, binary_digest='sha256:b'), 'rounds': 1, 'exit_status': 0, 'peak_rss_mb': 15.0,
              'usage': {'main': dict(input=40, cached=5, cache_write=2, output=15, cost_usd=0.2)}}
        v = run.gate('3-verify', [(r1, c1), (r2, c2)], regression_thresholds={'score_pp': 1, 'cost_per_solved_pct': 5}, seed=1, resamples=50)
        self.assertEqual(v['win_loss'], {'wins': 1, 'losses': 1, 'ties_solved': 0, 'ties_unsolved': 0})
        self.assertEqual(v['tokens']['cand'], {'input': 90, 'cached': 15, 'cache_write': 2, 'output': 35})
        self.assertEqual(v['peak_rss_mb'], {'ref': 20.0, 'cand': 30.0})
        self.assertEqual(v['failure_reasons']['ref'], {'timeout': 1})
        self.assertEqual(v['failure_reasons']['cand'], {'nonzero_exit': 1})

    def test_frontier_gate(self):
        base_trial = test_bench.RunnerTests()._trial
        thresholds = {'score_pp': 1, 'cost_per_solved_pct': 5}
        # Stage C frontier requires strictly lower cost per solved.
        equal = [(base_trial(task_id=f't{i}', tier='frontier', cost_usd=1.0, rounds=1),
                  base_trial(task_id=f't{i}', tier='frontier', cost_usd=1.0, rounds=1,
                             binary_digest='sha256:c')) for i in range(3)]
        self.assertFalse(run.gate('C', equal, regression_thresholds=thresholds,
                                  seed=1, resamples=50)['pass'])
        cheaper = [(base_trial(task_id=f't{i}', tier='frontier', cost_usd=1.0, rounds=1),
                    base_trial(task_id=f't{i}', tier='frontier', cost_usd=0.5, rounds=1,
                               binary_digest='sha256:c')) for i in range(3)]
        self.assertTrue(run.gate('C', cheaper, regression_thresholds=thresholds,
                                 seed=1, resamples=50)['pass'])

    def test_compare_1a_requires_micro_independent_of_trials(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                patch.object(run, 'BENCH_DIR', Path(tmp)), redirect_stdout(io.StringIO()) as out_buf, \
                redirect_stderr(io.StringIO()):
            root = Path(tmp)
            manifest = dict(status='READY', seed=1, regression_thresholds=dict(score_pp=1, cost_per_solved_pct=5))
            mpath = root / 'manifest.json'
            mpath.write_text(json.dumps(manifest), encoding='utf-8')
            (root / 'target/bench/A').mkdir(parents=True)
            (root / 'target/bench/1A').mkdir(parents=True)
            # Missing micro must fail even with no trials (or with trials).
            self.assertEqual(run.main(['compare', '--stage', '1A', '--against', 'A', '--manifest', str(mpath)]), 2)

            def micro_rows(wall_200, cows_200, allocs_200, loop_allocs_200=1):
                rows = []
                for t in (10, 50, 100, 200):
                    for _ in range(7):
                        rows.append({
                            'turns': t, 'provider_calls': t, 'owned_calls': 0, 'retained_requests': 0,
                            'wall_ms': wall_200 if t == 200 else 10.0,
                            'session': {'cow_clones': cows_200 if t == 200 else 0, 'explicit_clones': 0, 'growths': 1, 'allocations': allocs_200 if t == 200 else 1},
                            'loop': {'cow_clones': 0, 'explicit_clones': 0, 'growths': 1, 'allocations': loop_allocs_200 if t == 200 else 1},
                            'measurement_points': ['session.cow', 'loop.alloc'],
                        })
                return summarize_micro(rows)

            (root / 'target/bench/A/micro.json').write_text(json.dumps(micro_rows(100.0, 20, 20, 20)), encoding='utf-8')
            (root / 'target/bench/1A/micro.json').write_text(json.dumps(micro_rows(50.0, 0, 1, 1)), encoding='utf-8')
            rc = run.main(['compare', '--stage', '1A', '--against', 'A', '--manifest', str(mpath)])
            self.assertEqual(rc, 0)
            payload = json.loads(out_buf.getvalue())
            self.assertTrue(payload['perf_gate']['pass'])
            self.assertEqual(payload['cohorts'], [])

            # Even when Baseline-A default trials exist and 1A has no trials yet,
            # compare --stage 1A --against A evaluates micro perf_gate cleanly.
            base_trial = test_bench.RunnerTests()._trial
            ref_default = [{**base_trial(task_id='t1'), 'cohort': 'default', 'tier': 'standard', 'variant': 'mehh', 'agent': 'mehh', 'build_variant': None}]
            (root / 'target/bench/A/trials.json').write_text(json.dumps(ref_default), encoding='utf-8')
            out_buf2 = io.StringIO()
            with redirect_stdout(out_buf2):
                rc2 = run.main(['compare', '--stage', '1A', '--against', 'A', '--manifest', str(mpath)])
            self.assertEqual(rc2, 0)
            payload2 = json.loads(out_buf2.getvalue())
            self.assertTrue(payload2['perf_gate']['pass'])
            self.assertEqual(payload2['cohorts'], [])

            # Guided cohort pairing runs on Stage B vs 1A (rejecting default-only rows).
            (root / 'target/bench/B').mkdir(parents=True)
            cand_default = [{**base_trial(task_id='t1', binary_digest='sha256:b'), 'cohort': 'default', 'tier': 'standard', 'variant': 'mehh', 'agent': 'mehh', 'build_variant': None}]
            (root / 'target/bench/1A/trials.json').write_text(json.dumps(ref_default), encoding='utf-8')
            (root / 'target/bench/B/trials.json').write_text(json.dumps(cand_default), encoding='utf-8')
            self.assertEqual(run.main(['compare', '--stage', 'B', '--against', '1A', '--manifest', str(mpath)]), 2)

    def test_raw_metrics_rejects_non_mapping_usage(self):
        with self.assertRaises(ValueError):
            run._raw_metrics({'schema_version': 1, 'usage': ['bad']})

    def test_build_external_argv_explicit_without_mehh_flags(self):
        argv = harbor_agent.build_external_argv(
            provider='openai',
            model='gpt-x',
            summary_path='/tmp/s.json',
            thinking='high',
        )
        self.assertEqual(
            argv,
            ['--provider', 'openai', '--model', 'gpt-x', '--bench-summary', '/tmp/s.json', '--thinking', 'high'],
        )
        self.assertNotIn('--harness-profile', argv)

    def test_harbor_plugin_supports_gemini_provider(self):
        import asyncio
        import os
        import sys
        import types
        from unittest import mock

        fake_harbor = types.ModuleType('harbor')
        fake_agents = types.ModuleType('harbor.agents')
        fake_base = types.ModuleType('harbor.agents.base')

        class _BaseAgent:
            def __init__(self, **kwargs):
                pass

        fake_base.BaseAgent = _BaseAgent
        captured = {}

        async def _fake_invoke(*args, **kwargs):
            captured['env'] = dict(kwargs['env'])
            return 0

        with mock.patch.dict(
            sys.modules,
            {
                'harbor': fake_harbor,
                'harbor.agents': fake_agents,
                'harbor.agents.base': fake_base,
            },
        ):
            prev_plugin = sys.modules.pop('bench_harbor_plugin', None)
            try:
                import bench_harbor_plugin

                agent = bench_harbor_plugin.BenchAgent(
                    spec={
                        'task_id': 't1',
                        'trial': 1,
                        'provider': 'gemini',
                        'binary': '/tmp/mehh',
                        'binary_digest': 'sha256:' + 'a' * 64,
                        'behavior_argv': [],
                        'timeout_s': 10,
                    },
                    destination='/tmp/out.json',
                )
                with mock.patch.object(bench_harbor_plugin, 'invoke', _fake_invoke), \
                        mock.patch.object(bench_harbor_plugin, '_read_sidecar_json', return_value=None), \
                        mock.patch.dict(os.environ, {'GEMINI_API_KEY': 'test-gemini-val'}):
                    asyncio.run(agent.run('hi', None, None))
            finally:
                if prev_plugin is None:
                    sys.modules.pop('bench_harbor_plugin', None)
                else:
                    sys.modules['bench_harbor_plugin'] = prev_plugin
        self.assertEqual(captured['env']['GEMINI_API_KEY'], 'test-gemini-val')

    def test_compare_rejects_path_traversal_stage_names(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            manifest = Path(tmp) / 'manifest.json'
            manifest.write_text(json.dumps({'regression_thresholds': {'score_pp': 1, 'cost_per_solved_pct': 5}}), encoding='utf-8')
            for bad in ('../etc', 'a/b', 'a\\b', '.', '..', '-stage', ''):
                with self.subTest(stage=bad):
                    with self.assertRaises(ValueError):
                        run._safe_bench_dir(bad)
                    self.assertEqual(
                        run.main(['compare', f'--stage={bad}', '--against=A', '--manifest', str(manifest)]),
                        2,
                    )
                    self.assertEqual(
                        run.main(['compare', '--stage=B', f'--against={bad}', '--manifest', str(manifest)]),
                        2,
                    )

    def test_baseline_inputs_rejects_traversal_and_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            digest = 'sha256:' + 'a' * 64
            outside = root.parent / 'outside.jsonl'
            manifest = dict(
                status='READY',
                harbor_revision=harbor_agent.HARBOR_REVISION,
                pricing_digest=digest,
                sandbox_digest=digest,
                timeout_s=30,
                regression_thresholds=dict(score_pp=1, cost_per_solved_pct=5),
                models={'standard': dict(provider='faux', model='s', reasoning='medium')},
                artifacts={'mehh': dict(path=str(outside), binary_digest=digest, commit='b' * 40, diff_digest=digest)},
                dev=dict(path='../outside.jsonl', count=20, rounds=3),
                holdout=dict(count=10, digest=digest),
                official_suites={},
            )
            mpath = root / 'manifest.json'
            mpath.write_text(json.dumps(manifest), encoding='utf-8')
            with self.assertRaises(ValueError):
                run._baseline_inputs(manifest, mpath)
            with self.assertRaises(ValueError):
                run._resolve_contained_path(root, str(outside), 'artifact mehh')
            with self.assertRaises(ValueError):
                run._resolve_contained_path(root, 'sub/../escape', 'dev task')

            linked = root / 'link.jsonl'
            orig_is_symlink = Path.is_symlink

            def fake_is_symlink(p):
                if p == linked:
                    return True
                return orig_is_symlink(p)

            with patch.object(Path, 'is_symlink', fake_is_symlink):
                with self.assertRaises(ValueError):
                    run._resolve_contained_path(root, 'link.jsonl', 'dev manifest')

    def _make_ready_manifest(self, root: Path):
        digest = 'sha256:' + 'a' * 64
        agents = {}
        for name in ('mehh', 'pi', 'freehand'):
            binary = root / name
            binary.write_bytes(name.encode())
            agents[name] = dict(
                path=str(binary),
                binary_digest=harbor_agent.sha256_file(binary),
                commit='b' * 40,
                diff_digest=digest,
            )
        manifest = dict(
            status='READY',
            harbor_revision=harbor_agent.HARBOR_REVISION,
            pricing_digest=digest,
            sandbox_digest=digest,
            timeout_s=30,
            seed=1,
            regression_thresholds=dict(score_pp=1, cost_per_solved_pct=5),
            models={
                'frontier': dict(provider='faux', model='f', reasoning='medium'),
                'standard': dict(provider='faux', model='s', reasoning='medium'),
            },
            artifacts=agents,
            dev=dict(path='dev.jsonl', count=20, rounds=3),
            holdout=dict(count=10, digest=digest),
            official_suites={},
        )
        dev = []
        for suite in ('dev', 'terminal_bench', 'swe_bench_verified'):
            ids = [f'{suite}-{n}' for n in range(20 if suite == 'dev' else 50)]
            if suite != 'dev':
                manifest['official_suites'][suite] = dict(
                    task_ids=ids,
                    count=50,
                    rounds=3,
                    dataset_revision='rev',
                    path=suite,
                    image_digests=dict.fromkeys(ids, digest),
                )
            for i, task in enumerate(ids):
                folder = root / suite / task
                folder.mkdir(parents=True)
                (folder / 'task.toml').write_text(f'[environment]\ndocker_image="example@{digest}"')
                (folder / 'tests').mkdir()
                (folder / 'tests/test.sh').write_text('exit 0')
                if suite == 'dev':
                    dev.append(json.dumps(dict(
                        task_id=task,
                        path=f'dev/{task}',
                        image_digest=digest,
                        group=['bugfix', 'retrieval', 'shell', 'multifile'][i % 4],
                    )))
        (root / 'dev.jsonl').write_text('\n'.join(dev), encoding='utf-8')
        mpath = root / 'manifest.json'
        mpath.write_text(json.dumps(manifest), encoding='utf-8')
        return mpath

    def test_workflow_command_replays_pinned_evidence(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)):
            root = Path(tmp)
            manifest = self._make_ready_manifest(root)
            config = root / 'experiment.json'
            config.write_text(json.dumps({
                'reference': dict(name='default', config_digest='sha256:' + 'a' * 64),
                'candidate': dict(name='adaptive', config_digest='sha256:' + 'b' * 64),
            }), encoding='utf-8')
            args = ['workflow', '--config', str(config), '--suite', 'dev', '--tier', 'standard',
                    '--manifest', str(manifest)]

            async def fake_trial(task, spec):
                lock = spec['workflow_lock']
                self.assertEqual(spec['behavior_argv'][-2:], ['--workflow', lock['name']])
                raw = dict(schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                           provider='faux', model=spec['model'], build_variant=None,
                           raw_harness_profile=spec['profile'], effective_harness_profile='guided',
                           solved=None, exit_status=0, incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
                           usage={'main': dict(input=2, output=1, cached=1, cache_write=1, cost_usd=.2)},
                           workflow=dict(lock, unpriced_calls=0, extra_calls=0, skip_reason=None))
                return raw, 1.0, False

            with patch.object(harbor_agent, 'run_trial', fake_trial):
                for side in ('reference', 'candidate'):
                    self.assertEqual(run.main(args + ['--execute', side]), 0)
            self.assertFalse((root / 'target/bench/A').exists())
            with redirect_stdout(io.StringIO()) as output:
                self.assertEqual(run.main(args), 0)
            report = json.loads(output.getvalue())
            self.assertEqual(report['pairs'], 60)
            self.assertEqual(report['candidate']['cache_rate'], .25)
            journal = next(root.glob('target/bench/workflow-*-candidate/raw.jsonl'))
            journal.write_text(journal.read_text(encoding='utf-8').replace('adaptive', 'default'), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                self.assertEqual(run.main(args), 2)

    def test_workflow_blocks_non_ready_manifest_and_validates_config_and_replay(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)):
            root = Path(tmp)
            manifest = self._make_ready_manifest(root)
            ref_lock = dict(name='default', config_digest='sha256:' + 'a' * 64)
            cand_lock = dict(name='adaptive', config_digest='sha256:' + 'b' * 64)
            config = root / 'experiment.json'
            config.write_text(json.dumps({
                'reference': ref_lock,
                'candidate': cand_lock,
            }), encoding='utf-8')

            # 1. --execute must return 2 with BLOCKED message on non-READY manifest.
            blocked_manifest = root / 'blocked.json'
            blocked_manifest.write_text(json.dumps({
                'status': 'BLOCKED',
                'blocked_reasons': ['missing approval'],
            }), encoding='utf-8')
            for side in ('reference', 'candidate'):
                err = io.StringIO()
                with redirect_stderr(err), patch.object(harbor_agent, 'run_trial', side_effect=AssertionError('must not run')):
                    rc = run.main([
                        'workflow', '--config', str(config), '--suite', 'dev', '--tier', 'frontier',
                        '--manifest', str(blocked_manifest), '--execute', side,
                    ])
                self.assertEqual(rc, 2)
                self.assertIn('BLOCKED:', err.getvalue())

            # 2. _workflow_jobs forces profile='guided' on both arms even for tier='frontier'.
            manifest_data = run.load_manifest(manifest)
            for lock in (ref_lock, cand_lock):
                _, spec = next(run._workflow_jobs(manifest_data, manifest, 'dev', 'frontier', lock))
                self.assertEqual(spec['profile'], 'guided')
                idx = spec['behavior_argv'].index('--harness-profile')
                self.assertEqual(spec['behavior_argv'][idx + 1], 'guided')
                self.assertEqual(spec['behavior_argv'][-2:], ['--workflow', lock['name']])

            # 3. Symlink/reparse check on --config runs before reading it.
            orig_is_symlink = Path.is_symlink

            def fake_is_symlink(p):
                if p == config:
                    return True
                return orig_is_symlink(p)

            with patch.object(Path, 'is_symlink', fake_is_symlink):
                with self.assertRaisesRegex(ValueError, 'Symlink or reparse'):
                    run._cmd_workflow(SimpleNamespace(
                        config=config, manifest=manifest, suite='dev', tier='standard', execute=None,
                    ))

            # 4. Extra/missing keys or non-dict workflow config are rejected.
            for bad_cfg in (
                {'reference': ref_lock, 'candidate': cand_lock, 'extra': {}},
                {'reference': ref_lock},
                [ref_lock, cand_lock],
            ):
                bad_path = root / 'bad_experiment.json'
                bad_path.write_text(json.dumps(bad_cfg), encoding='utf-8')
                with self.assertRaises(ValueError):
                    run._cmd_workflow(SimpleNamespace(
                        config=bad_path, manifest=manifest, suite='dev', tier='standard', execute=None,
                    ))

            # 4b. _check_workflow accepts non-str/bytes Sequence (tuple) and rejects str/bytes.
            run._check_workflow({'behavior_argv': ('--harness-profile', 'guided', '--workflow', 'adaptive')}, cand_lock, spec=True)
            for bad_argv in ('--workflow adaptive', b'--workflow adaptive'):
                with self.assertRaises(ValueError):
                    run._check_workflow({'behavior_argv': bad_argv}, cand_lock, spec=True)

            # 4c. _cmd_workflow emits a clear error when output directory does not exist yet.
            missing_err = io.StringIO()
            with redirect_stderr(missing_err):
                rc_missing = run._cmd_workflow(SimpleNamespace(
                    config=config, manifest=manifest, suite='dev', tier='standard', execute=None,
                ))
            self.assertEqual(rc_missing, 2)
            self.assertIn('--execute reference', missing_err.getvalue())

            # 5. Replay rejects unexpected keys (including 'harbor_error'), missing keys, and non-dict lines with ValueError (never TypeError).
            async def fake_trial(task, spec):
                lock = spec['workflow_lock']
                raw = dict(schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                           provider='faux', model=spec['model'], build_variant=None,
                           raw_harness_profile=spec['profile'], effective_harness_profile='guided',
                           solved=None, exit_status=0, incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
                           usage={'main': dict(input=2, output=1, cached=1, cache_write=1, cost_usd=.2)},
                           workflow=dict(lock, unpriced_calls=0, extra_calls=0, skip_reason=None))
                return raw, 1.0, False

            base_args = SimpleNamespace(
                config=config, manifest=manifest, suite='dev', tier='standard', execute=None,
            )
            with patch.object(harbor_agent, 'run_trial', fake_trial):
                for side in ('reference', 'candidate'):
                    self.assertEqual(run._cmd_workflow(SimpleNamespace(
                        config=config, manifest=manifest, suite='dev', tier='standard', execute=side,
                    )), 0)
            journal = next(root.glob('target/bench/workflow-*-candidate/raw.jsonl'))
            original_lines = journal.read_text(encoding='utf-8').splitlines()
            first_rec = json.loads(original_lines[0])
            for bad_rec in (
                {**first_rec, 'harbor_error': 'boom'},
                {**first_rec, 'unexpected': 1},
                {'raw': first_rec['raw'], 'reward': first_rec['reward']},
                ['not-a-dict'],
            ):
                journal.write_text('\n'.join([json.dumps(bad_rec), *original_lines[1:]]) + '\n', encoding='utf-8')
                with self.assertRaises(ValueError):
                    run._cmd_workflow(base_args)

    def test_execute_jobs_preserves_validated_workflow_on_errors_and_resumes(self):
        lock = dict(name='adaptive', config_digest='sha256:' + 'b' * 64)
        valid_wf = dict(lock, unpriced_calls=0, extra_calls=1, skip_reason=None)
        invalid_wf = dict(lock, unpriced_calls=0, extra_calls=1, skip_reason=None, leak='sk-secret')

        # _sanitize_raw_evidence preserves validated workflow (as a copy), drops invalid workflow, and records workflow_error.
        kept = run._sanitize_raw_evidence({'schema_version': 1, 'workflow': valid_wf})
        self.assertEqual(kept['workflow'], valid_wf)
        self.assertIsNot(kept['workflow'], valid_wf)
        self.assertNotIn('workflow_error', kept)
        dropped = run._sanitize_raw_evidence({'schema_version': 1, 'workflow': invalid_wf})
        self.assertNotIn('workflow', dropped)
        self.assertIn('leak', dropped['workflow_error'])
        self.assertNotIn('sk-secret', dropped['workflow_error'])
        bad_skip = run._sanitize_raw_evidence({
            'schema_version': 1,
            'workflow': dict(valid_wf, skip_reason='mystery_skip'),
        })
        self.assertNotIn('workflow', bad_skip)
        self.assertIn('skip_reason', bad_skip['workflow_error'])
        self.assertIn('mystery_skip', bad_skip['workflow_error'])

        def make_spec(task_id: str):
            return dict(
                agent='mehh', profile='guided', build_variant=None, tier='standard',
                suite='dev', task_id=task_id, trial=1, rounds=1, model='m', provider='faux',
                reasoning='medium', revision='r1', image_digest='sha256:' + '0' * 64,
                sandbox_digest='sha256:' + '1' * 64, pricing_digest='sha256:' + '2' * 64,
                timeout_s=30, manifest_digest='sha256:' + '3' * 64,
                binary='/tmp/mehh', binary_digest='sha256:' + '4' * 64,
                workflow_lock=lock, extra_argv=['--workflow', lock['name']],
                behavior_argv=['-p', '--harness-profile', 'guided', '--workflow', lock['name']],
            )

        def make_raw(spec, *, usage=None, raw_profile='guided', workflow=valid_wf):
            return dict(
                schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                model=spec['model'], provider=spec['provider'], tier=spec['tier'],
                build_variant=None, raw_harness_profile=raw_profile,
                effective_harness_profile='guided', solved=None, exit_status=0,
                incomplete_calls=0, wall_ms=10, peak_rss_mb=12.0,
                usage=usage if usage is not None else {
                    'main': dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.1),
                },
                workflow=workflow,
            )

        for case in ('harbor_err', 'raw_err', 'join_err'):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / 'wf'
                spec1 = make_spec('t1')
                spec2 = make_spec('t2')

                async def fail_trial(folder, spec):
                    if case == 'harbor_err':
                        raise harbor_agent.HarborTrialError(
                            'Harbor trial failed: RuntimeError',
                            raw=make_raw(spec),
                            reward=None,
                            timeout=False,
                        )
                    if case == 'raw_err':
                        return make_raw(spec, usage=['bad']), 1.0, False
                    return make_raw(spec, raw_profile='minimal'), 1.0, False

                async def ok_trial(folder, spec):
                    return make_raw(spec), 1.0, False

                with patch.object(harbor_agent, 'run_trial', side_effect=fail_trial):
                    rc1 = asyncio.run(run._execute_jobs([(Path(tmp), spec1)], out, lock))
                self.assertEqual(rc1, 2)
                rows = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
                journal_rec = json.loads((out / 'raw.jsonl').read_text(encoding='utf-8').splitlines()[0])
                self.assertEqual(rows[0]['workflow'], valid_wf)
                self.assertEqual(journal_rec['raw']['workflow'], valid_wf)
                self.assertTrue(rows[0]['missing_data'])

                # Resume with a remaining job passes _check_workflow consistency checks cleanly.
                with patch.object(harbor_agent, 'run_trial', side_effect=ok_trial):
                    rc2 = asyncio.run(run._execute_jobs([(Path(tmp), spec2)], out, lock))
                self.assertEqual(rc2, 0)
                rows_after = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
                self.assertEqual(len(rows_after), 2)
                self.assertEqual(rows_after[0]['workflow'], valid_wf)
                self.assertEqual(rows_after[1]['workflow'], valid_wf)

    def test_execute_a_journals_incomplete_and_malformed_evidence_before_failing(self):
        # Case 1: incomplete_calls > 0 preserves known cost_usd and journals raw.jsonl.
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            root = Path(tmp)
            mpath = self._make_ready_manifest(root)

            async def incomplete_trial(task, spec):
                raw = dict(
                    schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                    provider='faux', model=spec['model'], tier=spec['tier'], build_variant=None,
                    raw_harness_profile=spec['profile'], solved=None, exit_status=0,
                    incomplete_calls=2, wall_ms=10, peak_rss_mb=None,
                    usage={'main': dict(input=10, output=5, cached=0, cache_write=0, cost_usd=0.42)},
                    unexpected_debug='should-not-leak',
                )
                return raw, 1.0, False

            with patch.object(harbor_agent, 'run_trial', incomplete_trial, create=True):
                rc = run.main([
                    'run', '--stage', 'A', '--manifest', str(mpath), '--suite', 'dev',
                    '--variant', 'mehh', '--tier', 'frontier', '--task-id', 'dev-0', '--trial', '1',
                    '--execute',
                ])
            self.assertEqual(rc, 2)
            out = root / 'target/bench/pilots/A-mehh-frontier-dev-0-1'
            journal_bytes = (out / 'raw.jsonl').read_bytes()
            self.assertNotIn(b'should-not-leak', journal_bytes)
            journal_lines = journal_bytes.decode('utf-8').splitlines()
            self.assertEqual(len(journal_lines), 1)
            saved_raw = json.loads(journal_lines[0])['raw']
            self.assertEqual(saved_raw['incomplete_calls'], 2)
            trials = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
            self.assertEqual(len(trials), 1)
            self.assertTrue(trials[0]['missing_data'])
            self.assertAlmostEqual(trials[0]['cost_usd'], 0.42)

        # Case 2: malformed usage still journals sanitized raw.jsonl and records cost_usd=None.
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            root = Path(tmp)
            mpath = self._make_ready_manifest(root)

            async def malformed_trial(task, spec):
                raw = dict(
                    schema_version=1, task_id=spec['task_id'], trial=spec['trial'],
                    provider='faux', model=spec['model'], tier=spec['tier'], build_variant=None,
                    raw_harness_profile=spec['profile'], solved=None, exit_status=0,
                    incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
                    usage=['bad'],
                    unexpected_debug='should-not-leak',
                )
                return raw, 1.0, False

            with patch.object(harbor_agent, 'run_trial', malformed_trial, create=True):
                rc = run.main([
                    'run', '--stage', 'A', '--manifest', str(mpath), '--suite', 'dev',
                    '--variant', 'mehh', '--tier', 'frontier', '--task-id', 'dev-0', '--trial', '1',
                    '--execute',
                ])
            self.assertEqual(rc, 2)
            out = root / 'target/bench/pilots/A-mehh-frontier-dev-0-1'
            journal_bytes = (out / 'raw.jsonl').read_bytes()
            self.assertNotIn(b'should-not-leak', journal_bytes)
            trials = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
            self.assertEqual(len(trials), 1)
            self.assertTrue(trials[0]['missing_data'])
            self.assertIsNone(trials[0]['cost_usd'])

    def test_join_trial_rejects_tier_mismatch(self):
        spec = dict(
            agent='mehh', profile='auto', build_variant=None, tier='standard',
            task_id='t1', trial=1, model='m', provider='p', binary='/tmp/mehh',
        )
        raw = dict(
            schema_version=1, task_id='t1', trial=1, model='m', provider='p',
            tier='compact', build_variant=None, raw_harness_profile='auto',
            solved=None, exit_status=0, incomplete_calls=0, wall_ms=10, peak_rss_mb=None,
            usage={'main': dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.01)},
        )
        with self.assertRaises(ValueError):
            run._join_trial(spec, raw, 1.0, False)

    def test_raw_metrics_hardening_and_trial_tokens_validation(self):
        base = dict(
            schema_version=1, task_id='t1', trial=1, model='m', provider='p',
            incomplete_calls=0,
            usage={'main': dict(input=1, cached=0, cache_write=0, output=1, cost_usd=0.01)},
        )
        # Non-mapping usage entry raises ValueError (not TypeError).
        with self.assertRaises(ValueError):
            run._raw_metrics({**base, 'usage': {'main': 'not-a-dict'}})
        # Missing required usage key raises ValueError.
        with self.assertRaises(ValueError):
            run._raw_metrics({**base, 'usage': {'main': dict(input=1, cached=0, output=1, cost_usd=0.01)}})
        # Missing / bool / negative / string incomplete_calls raises ValueError.
        missing_inc = dict(base)
        del missing_inc['incomplete_calls']
        for bad in (missing_inc, {**base, 'incomplete_calls': True}, {**base, 'incomplete_calls': -1}, {**base, 'incomplete_calls': '0'}):
            with self.subTest(bad_inc=bad.get('incomplete_calls', '<missing>')):
                with self.assertRaises(ValueError):
                    run._raw_metrics(bad)

        # _trial_tokens validation.
        with self.assertRaises(ValueError):
            run._trial_tokens({'task_id': 't1', 'usage': None})
        with self.assertRaises(ValueError):
            run._trial_tokens({'task_id': 't1', 'usage': {'main': 'bad'}})
        for bad_entry in (
            {'input': 1, 'cached': 0, 'output': 1},  # missing cache_write
            {'input': True, 'cached': 0, 'cache_write': 0, 'output': 1},  # bool
            {'input': -1, 'cached': 0, 'cache_write': 0, 'output': 1},  # negative
        ):
            with self.subTest(bad_entry=bad_entry):
                with self.assertRaises(ValueError):
                    run._trial_tokens({'task_id': 't1', 'usage': {'main': bad_entry}})

    def test_cmd_run_guards_execute_before_printing_mode_execute(self):
        with tempfile.TemporaryDirectory() as tmp:
            mpath = Path(tmp) / 'manifest.json'
            mpath.write_text(json.dumps({'status': 'READY', 'models': {'standard': {'provider': 'faux', 'model': 's', 'reasoning': 'medium'}}}), encoding='utf-8')
            for args in (
                ['run', '--stage', '3-final', '--suite', 'holdout', '--variant', 'bundle', '--tier', 'standard', '--manifest', str(mpath), '--execute'],
                ['run', '--stage', 'A', '--suite', 'holdout', '--variant', 'mehh', '--manifest', str(mpath), '--execute'],
                ['run', '--stage', 'B', '--suite', 'dev', '--variant', 'mehh', '--tier', 'standard', '--cohort', 'guided', '--manifest', str(mpath), '--execute'],
            ):
                with self.subTest(args=args):
                    out_buf = io.StringIO()
                    err_buf = io.StringIO()
                    with redirect_stdout(out_buf), redirect_stderr(err_buf):
                        rc = run.main(args)
                    self.assertNotEqual(rc, 0)
                    self.assertNotIn('"mode": "execute"', out_buf.getvalue())

    def test_compare_stage_c_reports_frontier_ablation_separately(self):
        base_trial = test_bench.RunnerTests()._trial
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)):
            root = Path(tmp) / 'target' / 'bench'
            (root / 'B').mkdir(parents=True)
            (root / 'C').mkdir(parents=True)
            mpath = Path(tmp) / 'manifest.json'
            mpath.write_text(json.dumps({
                'seed': 1,
                'regression_thresholds': {'score_pp': 1, 'cost_per_solved_pct': 5},
            }), encoding='utf-8')
            b_auto = [base_trial(task_id='t1', tier='frontier', model='f', trial=i, cost_usd=1.0, binary_digest='sha256:b') for i in (1, 2, 3)]
            c_auto = [base_trial(task_id='t1', tier='frontier', model='f', trial=i, cost_usd=0.8, binary_digest='sha256:c') for i in (1, 2, 3)]
            c_core4 = [
                base_trial(
                    task_id='t1', tier='frontier', model='f', trial=i, cost_usd=0.8,
                    variant='minimal-core4', binary_digest='sha256:c',
                    raw_harness_profile='minimal',
                    behavior_argv=['--harness-profile', 'minimal', '--no-mcp'],
                )
                for i in (1, 2, 3)
            ]
            c_bash = [
                base_trial(
                    task_id='t1', tier='frontier', model='f', trial=i, cost_usd=0.7,
                    variant='minimal-bash', binary_digest='sha256:c',
                    raw_harness_profile='minimal',
                    behavior_argv=['--harness-profile', 'minimal', '--no-mcp', '--tools', 'bash'],
                )
                for i in (1, 2, 3)
            ]
            (root / 'B' / 'trials.json').write_text(json.dumps(b_auto), encoding='utf-8')
            (root / 'C' / 'trials.json').write_text(json.dumps(c_auto + c_core4 + c_bash), encoding='utf-8')
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with redirect_stdout(out_buf), redirect_stderr(err_buf):
                rc = run.main(['compare', '--stage', 'C', '--against', 'B', '--manifest', str(mpath)])
            self.assertEqual(rc, 0, err_buf.getvalue())
            payload = json.loads(out_buf.getvalue())
            self.assertEqual(len(payload['cohorts']), 1)
            self.assertEqual(payload['cohorts'][0]['pairs'], 3)
            self.assertEqual(len(payload['frontier_ablation']), 1)
            self.assertEqual(payload['frontier_ablation'][0]['comparison'], 'minimal-bash-vs-minimal-core4')
            self.assertEqual(payload['frontier_ablation'][0]['pairs'], 3)

            # Empty mehh Auto cohort must fail even when frontier_ablation is present.
            (root / 'B' / 'trials.json').write_text(json.dumps([]), encoding='utf-8')
            (root / 'C' / 'trials.json').write_text(json.dumps(c_core4 + c_bash), encoding='utf-8')
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with redirect_stdout(out_buf), redirect_stderr(err_buf):
                rc = run.main(['compare', '--stage', 'C', '--against', 'B', '--manifest', str(mpath)])
            self.assertEqual(rc, 2)

    def test_join_trial_missing_keys_and_sanitize_raw_evidence(self):
        base_trial = test_bench.RunnerTests()._trial()
        spec = {**base_trial, 'binary': 'agent', 'profile': 'auto'}
        # Missing required sidecar field raises ValueError (never KeyError).
        for missing_key in ('wall_ms', 'exit_status', 'raw_harness_profile', 'peak_rss_mb', 'solved'):
            raw = {k: v for k, v in base_trial.items() if k != missing_key}
            if missing_key != 'solved':
                raw['solved'] = None
            with self.subTest(missing_key=missing_key):
                with self.assertRaises(ValueError):
                    run._join_trial(spec, raw, 1.0, False)

        # Non-finite cost_usd rejected by _raw_metrics and dropped by _sanitize_raw_evidence.
        bad_raw = {
            **base_trial,
            'solved': None,
            'usage': {
                'main': {'input': 1, 'cached': 0, 'cache_write': 0, 'output': 1, 'cost_usd': float('nan')},
                'unexpected_secret_key': {'leak': 'sk-secret-value'},
            },
        }
        with self.assertRaises(ValueError):
            run._raw_metrics(bad_raw)
        sanitized = run._sanitize_raw_evidence(bad_raw)
        self.assertNotIn('unexpected_secret_key', sanitized['usage'])
        self.assertIsNone(sanitized['usage']['main']['cost_usd'])
        self.assertTrue(json.dumps(sanitized, allow_nan=False))

    def test_resolve_contained_path_rejects_drive_relative_and_reparse(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            if sys.platform == 'win32':
                with self.assertRaises(ValueError):
                    run._resolve_contained_path(base, r'\rooted\escape', 'test')
                with self.assertRaises(ValueError):
                    run._resolve_contained_path(base, 'C:relative\\escape', 'test')
            target = base / 'reparse_dir'
            target.mkdir()
            fake_stat = SimpleNamespace(st_mode=0, st_file_attributes=0x400)
            with patch.object(Path, 'lstat', return_value=fake_stat):
                self.assertTrue(run._is_symlink_or_reparse(target))
                with self.assertRaises(ValueError):
                    run._resolve_contained_path(base, 'reparse_dir', 'test')

    def test_execute_a_journals_harbor_trial_error_sidecar(self):
        base_trial = test_bench.RunnerTests()._trial(
            task_id='t1', trial=1, rounds=1, tier='standard', model='s', suite='dev',
            provider='faux', build_variant=None,
        )
        base_trial['raw_harness_profile'] = 'auto'
        raw_sidecar = {
            **{k: base_trial[k] for k in (
                'schema_version', 'task_id', 'trial', 'model', 'provider', 'tier',
                'build_variant', 'raw_harness_profile', 'usage', 'incomplete_calls',
            )},
            'exit_status': 0,
            'wall_ms': 10,
            'peak_rss_mb': 12.5,
            'solved': None,
        }
        with tempfile.TemporaryDirectory() as tmp, patch.object(run, 'REPO_ROOT', Path(tmp)):
            mpath = Path(tmp) / 'manifest.json'
            mpath.write_text('{}', encoding='utf-8')
            spec = {**base_trial, 'binary': str(Path(tmp) / 'mehh'), 'profile': 'auto'}
            args = SimpleNamespace(
                stage='A', suite='dev', variant='mehh', tier='standard', cohort='default',
                task_id='t1', trial=1, manifest=mpath,
            )

            async def fake_run_trial(folder, s):
                raise harbor_agent.HarborTrialError(
                    'Harbor trial failed: ValueError',
                    raw=raw_sidecar,
                    reward=None,
                    timeout=False,
                )

            with patch.object(run, '_baseline_matrix', return_value=[(Path(tmp), spec)]), \
                    patch.object(harbor_agent, 'run_trial', side_effect=fake_run_trial):
                rc = asyncio.run(run._execute_a(args, {}))
            self.assertEqual(rc, 2)
            out = run._pilot_output_dir(args)
            journal_lines = (out / 'raw.jsonl').read_text(encoding='utf-8').splitlines()
            self.assertEqual(len(journal_lines), 1)
            rec = json.loads(journal_lines[0])
            self.assertEqual(rec['raw']['task_id'], 't1')
            self.assertIn('Harbor trial failed', rec['harbor_error'])
            rows = json.loads((out / 'trials.json').read_text(encoding='utf-8'))
            self.assertEqual(len(rows), 1)
            self.assertTrue(rows[0]['missing_data'])

    def test_final_holdout_replay_compare_and_profile_cli(self):
        base_trial = test_bench.RunnerTests()._trial
        digest = 'sha256:' + 'f' * 64
        bin_c = 'sha256:' + 'c' * 64
        bin_b = 'sha256:' + 'b' * 64

        def make_verdicts():
            cell_ok = {'pass': True, 'status': 'pass'}
            mechs = {
                m: {
                    'dev': {'standard': dict(cell_ok), 'compact': dict(cell_ok)},
                    'harbor': {'standard': dict(cell_ok), 'compact': dict(cell_ok)},
                }
                for m in run.PHASE3_MECHANISMS
            }
            return {
                'seal_digest': digest,
                'bundle_mechanisms': list(run.PHASE3_MECHANISMS),
                'mechanisms': mechs,
                'bundle_artifacts': {
                    'dev': {'standard': bin_b, 'compact': bin_b},
                    'harbor': {'standard': bin_b, 'compact': bin_b},
                },
            }

        with tempfile.TemporaryDirectory() as tmp_checkout, \
                tempfile.TemporaryDirectory() as tmp_custodian, \
                patch.object(run, 'REPO_ROOT', Path(tmp_checkout)):
            root = Path(tmp_checkout) / 'target' / 'bench'
            for d in ('C', '3-bundle', '3-final'):
                (root / d).mkdir(parents=True)
            mpath = Path(tmp_checkout) / 'manifest.json'
            vpath = Path(tmp_checkout) / 'verdicts.json'
            vpath.write_text(json.dumps(make_verdicts()), encoding='utf-8')
            receipt = Path(tmp_custodian) / 'final.receipt.json'

            # 0. BLOCKED manifest or invalid tier must NOT burn the custodian receipt.
            mpath.write_text(json.dumps({
                'status': 'BLOCKED',
                'blocked_reasons': ['missing live baseline'],
                'seed': 1,
                'regression_thresholds': {'score_pp': 1, 'cost_per_solved_pct': 5},
                'holdout': {'count': 2, 'rounds': 3, 'digest': digest},
            }), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_blocked = run.main([
                    'run', '--stage', '3-final', '--suite', 'holdout', '--variant', 'bundle',
                    '--tier', 'standard', '--manifest', str(mpath),
                    '--verdicts', str(vpath), '--receipt', str(receipt),
                ])
            self.assertEqual(rc_blocked, 2)
            self.assertFalse(receipt.exists())

            mpath.write_text(json.dumps({
                'status': 'READY',
                'seed': 1,
                'regression_thresholds': {'score_pp': 1, 'cost_per_solved_pct': 5},
                'holdout': {'count': 2, 'rounds': 3, 'digest': digest},
            }), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_bad_tier = run.main([
                    'run', '--stage', '3-final', '--suite', 'holdout', '--variant', 'bundle',
                    '--tier', 'frontier', '--manifest', str(mpath),
                    '--verdicts', str(vpath), '--receipt', str(receipt),
                ])
            self.assertEqual(rc_bad_tier, 2)
            self.assertFalse(receipt.exists())

            # 1. Dry-run holdout must NOT consume the custodian receipt; only
            # the real execute path may claim it. Re-running dry-run with a
            # different pilot output dir stays harmless and leaves the
            # receipt unclaimed.
            out_buf = io.StringIO()
            with redirect_stdout(out_buf):
                rc = run.main([
                    'run', '--stage', '3-final', '--suite', 'holdout', '--variant', 'bundle',
                    '--tier', 'standard', '--manifest', str(mpath),
                    '--verdicts', str(vpath), '--receipt', str(receipt),
                    '--task-id', 'h1', '--trial', '1',
                ])
            self.assertEqual(rc, 0)
            self.assertFalse(receipt.exists())
            out_buf2 = io.StringIO()
            with redirect_stdout(out_buf2):
                rc_replay_dry = run.main([
                    'run', '--stage', '3-final', '--suite', 'holdout', '--variant', 'bundle',
                    '--tier', 'standard', '--manifest', str(mpath),
                    '--verdicts', str(vpath), '--receipt', str(receipt),
                    '--task-id', 'h1_replay_dir', '--trial', '1',
                ])
            self.assertEqual(rc_replay_dry, 0)
            self.assertFalse(receipt.exists())

            # 2. compare --stage 3-final --against C requires 3-bundle dev/harbor + matching digest + holdout.
            c_rows = []
            b_dev_harbor = []
            b_holdout = []
            for suite, tids in (('dev', ['d1']), ('terminal_bench', ['tb1']), ('swe_bench_verified', ['sw1']), ('holdout', ['h1', 'h2'])):
                for tid in tids:
                    for i in (1, 2, 3):
                        c_rows.append(base_trial(suite=suite, task_id=tid, trial=i, cost_usd=1.0, binary_digest=bin_c, build_variant=None))
                        row_b = base_trial(suite=suite, task_id=tid, trial=i, variant='bundle', cost_usd=0.8, binary_digest=bin_b, build_variant='bundle')
                        if suite == 'holdout':
                            b_holdout.append(row_b)
                        else:
                            b_dev_harbor.append(row_b)
            (root / 'C' / 'trials.json').write_text(json.dumps(c_rows), encoding='utf-8')
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(b_dev_harbor), encoding='utf-8')
            (root / '3-final' / 'trials.json').write_text(json.dumps(b_holdout), encoding='utf-8')

            out_cmp = io.StringIO()
            with redirect_stdout(out_cmp):
                rc_cmp = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_cmp, 0)
            cmp_payload = json.loads(out_cmp.getvalue())
            suites_compared = {c['cohort_key'][2] for c in cmp_payload['cohorts']}
            self.assertEqual(suites_compared, {'dev', 'terminal_bench', 'swe_bench_verified', 'holdout'})

            # Mismatched binary digest on ONLY the first row (not last) must fail.
            first_row_bad = [dict(b_dev_harbor[0], binary_digest='sha256:' + '9' * 64), *b_dev_harbor[1:]]
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(first_row_bad), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_bad = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_bad, 2)
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(b_dev_harbor), encoding='utf-8')

            # Workflow marker inside 3-bundle/trials.json must be rejected in compare --stage 3-final.
            wf_lock = {'name': 'adaptive', 'config_digest': 'sha256:' + 'e' * 64}
            wf_bundle = [
                dict(
                    b_dev_harbor[0],
                    workflow=dict(wf_lock, extra_calls=0, unpriced_calls=0, skip_reason='no_worker'),
                ),
                *b_dev_harbor[1:],
            ]
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(wf_bundle), encoding='utf-8')
            wf_err = io.StringIO()
            with redirect_stderr(wf_err):
                rc_wf = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_wf, 2)
            self.assertIn('Workflow', wf_err.getvalue())
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(b_dev_harbor), encoding='utf-8')

            # Swapped C holdout digest relative to C dev/harbor must fail.
            c_swapped_ho = [
                dict(r, binary_digest='sha256:' + '8' * 64) if r['suite'] == 'holdout' else r
                for r in c_rows
            ]
            (root / 'C' / 'trials.json').write_text(json.dumps(c_swapped_ho), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_cho = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_cho, 2)
            (root / 'C' / 'trials.json').write_text(json.dumps(c_rows), encoding='utf-8')

            # Unexpected suite inside 3-final/trials.json must fail.
            (root / '3-final' / 'trials.json').write_text(json.dumps(b_holdout + [b_dev_harbor[0]]), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_mix = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_mix, 2)
            (root / '3-final' / 'trials.json').write_text(json.dumps(b_holdout), encoding='utf-8')

            # Compact tier missing holdout while standard has all 4 suites must fail.
            compact_dev = [base_trial(tier='compact', suite=s, task_id='c1', trial=i, cost_usd=1.0, binary_digest=bin_c, build_variant=None)
                           for s in ('dev', 'terminal_bench', 'swe_bench_verified') for i in (1, 2, 3)]
            compact_b = [base_trial(tier='compact', suite=s, task_id='c1', trial=i, variant='bundle', cost_usd=0.8, binary_digest=bin_b, build_variant='bundle')
                         for s in ('dev', 'terminal_bench', 'swe_bench_verified') for i in (1, 2, 3)]
            (root / 'C' / 'trials.json').write_text(json.dumps(c_rows + compact_dev), encoding='utf-8')
            (root / '3-bundle' / 'trials.json').write_text(json.dumps(b_dev_harbor + compact_b), encoding='utf-8')
            with redirect_stderr(io.StringIO()):
                rc_pt = run.main(['compare', '--stage', '3-final', '--against', 'C', '--manifest', str(mpath)])
            self.assertEqual(rc_pt, 2)

            # 3. profile --stage 4 reports insufficient_evidence without Phase 0-2 taxonomy/cache trace,
            #    and rejects explicit missing --baseline path.
            with redirect_stderr(io.StringIO()):
                rc_missing_base = run.main(['profile', '--stage', '4', '--baseline', str(Path(tmp_checkout) / 'missing-profile.json')])
            self.assertEqual(rc_missing_base, 2)
            prof_file = Path(tmp_checkout) / '4-profile.json'
            prof_file.write_text(json.dumps({'failures': [], 'traces': {'sources': ['measure.ps1']}}), encoding='utf-8')
            out_prof = io.StringIO()
            with redirect_stdout(out_prof):
                rc_prof = run.main(['profile', '--stage', '4', '--baseline', str(prof_file)])
            self.assertEqual(rc_prof, 0)
            prof_report = json.loads(out_prof.getvalue())
            self.assertEqual(prof_report['status'], 'insufficient_evidence')
            self.assertFalse(prof_report['evaluate_pty'])
            self.assertFalse(prof_report['evaluate_cache_warmer'])
            self.assertEqual(prof_report['denominator'], 0)

    def test_bench_agent_sidecar_with_non_null_skip_reason(self):
        import types

        fake_base_mod = types.ModuleType('harbor.agents.base')

        class FakeBaseAgent:
            def __init__(self, **_kwargs):
                pass

        fake_base_mod.BaseAgent = FakeBaseAgent
        fake_agents_mod = types.ModuleType('harbor.agents')
        fake_harbor_mod = types.ModuleType('harbor')
        modules = {
            'harbor': fake_harbor_mod,
            'harbor.agents': fake_agents_mod,
            'harbor.agents.base': fake_base_mod,
        }
        with patch.dict(sys.modules, modules):
            sys.modules.pop('bench_harbor_plugin', None)
            import bench_harbor_plugin

            with tempfile.TemporaryDirectory() as tmp:
                dest = Path(tmp) / 'sidecar.json'
                lock = dict(name='adaptive', config_digest='sha256:' + 'b' * 64)
                sidecar = dict(
                    schema_version=1,
                    exit_status=0,
                    incomplete_calls=0,
                    usage={'main': dict(input=10, cached=2, cache_write=0, output=5, cost_usd=0.02)},
                    workflow=dict(lock, extra_calls=0, unpriced_calls=0, skip_reason='unattributed_change'),
                )
                spec = dict(
                    task_id='t1',
                    trial=1,
                    provider='faux',
                    binary='/tmp/mehh',
                    binary_digest='sha256:' + 'a' * 64,
                    behavior_argv=['-p', '--workflow', 'adaptive'],
                    timeout_s=30,
                )

                async def fake_invoke(environment, instruction, **kwargs):
                    Path(kwargs['destination']).write_text(json.dumps(sidecar), encoding='utf-8')
                    return 0

                with patch.object(bench_harbor_plugin, 'invoke', side_effect=fake_invoke):
                    agent = bench_harbor_plugin.BenchAgent(spec=spec, destination=dest)
                    asyncio.run(agent.run('fix bug', object(), object()))
                written = harbor_agent._read_sidecar_json(dest)
                harbor_agent.validate_sidecar(written)
                score = harbor_agent.score_harbor_trial(sidecar=written, reward=1.0, verifier_ok=True)
                self.assertTrue(score['solved'])
                self.assertFalse(score['missing_data'])
                self.assertEqual(written['workflow']['skip_reason'], 'unattributed_change')

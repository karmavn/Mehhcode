"""Loaded by Harbor only; offline commands do not require Harbor installed."""
import os
import re
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor_agent import _read_sidecar_json, invoke

_PROVIDER_KEY_ENV = {
    'anthropic': 'ANTHROPIC_API_KEY',
    'openai': 'OPENAI_API_KEY',
    'gemini': 'GEMINI_API_KEY',
}


class BenchAgent(BaseAgent):
    def __init__(self, *, spec, destination, **kwargs):
        super().__init__(**kwargs)
        self.spec = spec
        self.destination = Path(destination)

    @staticmethod
    def name():
        return 'mehh-bench'

    def version(self):
        return self.spec['binary_digest']

    async def setup(self, environment):
        pass

    async def run(self, instruction, environment, context):
        spec = self.spec
        env = {'MEHH_BENCH_TASK_ID': spec['task_id'], 'MEHH_BENCH_TRIAL': str(spec['trial'])}
        provider = spec['provider']
        key = spec.get('api_key_env') or _PROVIDER_KEY_ENV.get(provider)
        if key:
            if not isinstance(key, str) or not re.fullmatch(r'[A-Z][A-Z0-9_]*', key):
                raise ValueError('Invalid API key env name')
            env[key] = os.environ[key]
        elif provider != 'faux':
            raise ValueError(f'Unsupported benchmark provider: {provider}')
        code = await invoke(environment, instruction, binary=Path(spec['binary']),
                            digest=spec['binary_digest'], argv=spec['behavior_argv'], env=env,
                            destination=self.destination, timeout=spec['timeout_s'])
        raw = _read_sidecar_json(self.destination)
        if raw is None:
            return
        if type(raw.get('exit_status')) is not int or raw.get('exit_status') != code:
            raise ValueError('Sidecar exit status mismatch')

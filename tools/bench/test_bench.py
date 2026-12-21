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


if __name__ == "__main__":
    unittest.main()

"""Verify that the permission tests catch regressions in each verdict gate."""

import os
import pathlib
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
MUTATIONS = {
    "ignore-deny": ("if !action_allows && eval.matched {", "if false {"),
    "trust-incomplete-parse": ("if !eval.safe_parse {", "if false {"),
    "allow-partial-match": ("if eval.all_covered {", "if eval.matched {"),
}


def main():
    with tempfile.TemporaryDirectory() as tmp:
        src = shutil.copytree(ROOT / "crates/mehh-execpolicy/src", pathlib.Path(tmp) / "src")
        lib = src / "lib.rs"
        original = lib.read_text(encoding="utf-8")
        binary = src / ("policy-tests.exe" if os.name == "nt" else "policy-tests")

        def run_suite(source):
            lib.write_text(source, encoding="utf-8")
            subprocess.run(["rustc", "--edition=2021", "--test", lib, "-o", binary],
                           cwd=ROOT, timeout=60, check=True)
            return subprocess.run([binary], capture_output=True, text=True, timeout=30)

        baseline = run_suite(original)
        if baseline.returncode:
            raise RuntimeError(baseline.stdout + baseline.stderr)
        for name, (before, after) in MUTATIONS.items():
            if original.count(before) != 1:
                raise ValueError(f"Update mutation {name} for the current policy implementation")
            result = run_suite(original.replace(before, after))
            if result.returncode != 101 or "test result: FAILED" not in result.stdout:
                raise RuntimeError(f"Expected a test failure for {name}\n{result.stdout}{result.stderr}")
            print(f"Detected {name}")


if __name__ == "__main__":
    main()

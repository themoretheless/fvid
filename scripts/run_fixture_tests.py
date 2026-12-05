#!/usr/bin/env python3
"""Run the read-only fixture reproducibility tests in scripts/.

The generator modules are ordinary Python and do not need FFmpeg or network.
Tests that themselves write files or inspect reference-policy inputs are kept
out: they belong to explicit benchmark/qualification jobs.
"""
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"
SKIP = {
    "test_build_script_inputs.py",
    "test_fdk_reference_source.py",
    "test_gpu_reference_policy.py",
    "test_klite_reference_policy.py",
    "test_macos_camera_bridge.py",
    "test_media_reference_policy.py",
    "test_native_dependency_policy.py",
}
TIMEOUT = 120


def main():
    env = dict(
        os.environ,
        PYTHONDONTWRITEBYTECODE="1",
        PYTHONPATH=f"{ROOT}{os.pathsep}{SCRIPTS}",
    )
    paths = [
        path
        for path in sorted(SCRIPTS.glob("test_*.py"))
        if path.name not in SKIP
    ]
    failures = []
    for index, path in enumerate(paths, 1):
        try:
            result = subprocess.run(
                [sys.executable, str(path)],
                cwd=ROOT,
                capture_output=True,
                text=True,
                timeout=TIMEOUT,
                env=env,
            )
        except subprocess.TimeoutExpired:
            failures.append((path.name, f"timeout after {TIMEOUT}s"))
            continue
        if result.returncode != 0:
            tail = (result.stderr or result.stdout or "").strip().splitlines()[-8:]
            failures.append((path.name, "\n".join(tail)))
        if index % 50 == 0:
            print(f"{index}/{len(paths)} fixture tests", flush=True)
    if failures:
        for name, detail in failures:
            print(f"FAIL {name}\n{detail}\n", file=sys.stderr)
        raise SystemExit(f"{len(failures)} of {len(paths)} fixture tests failed")
    print(f"{len(paths)} fixture reproducibility tests passed")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Every tests/*.rs file must be reachable from a declared Cargo test target.

`autotests = false` keeps the 12 link shards manageable, but it also means a
new test file is silently skipped unless it is added to a suite or declared in
Cargo.toml. This check fails before that gap can become a false-green CI run.
"""
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TESTS = ROOT / "tests"


def main():
    cargo = (ROOT / "Cargo.toml").read_text()
    assert re.search(r"^autotests\s*=\s*false\s*$", cargo, re.M), (
        "this check assumes autotests = false"
    )
    declared = set(re.findall(r'^path\s*=\s*"(tests/[^"]+\.rs)"', cargo, re.M))
    suites = sorted(TESTS.glob("suite_*.rs"))
    included_list = [
        name
        for suite in suites
        for name in re.findall(r'#\[path\s*=\s*"([^"]+)"\]', suite.read_text())
    ]
    included = {f"tests/{name}" for name in included_list}
    all_tests = {p.relative_to(ROOT).as_posix() for p in TESTS.glob("*.rs")}
    suite_paths = {p.relative_to(ROOT).as_posix() for p in suites}
    missing = sorted(all_tests - included - declared - suite_paths)
    assert not missing, (
        "test files are not reachable from a test target:\n  " + "\n  ".join(missing)
    )
    duplicates = sorted({name for name in included_list if included_list.count(name) > 1})
    assert not duplicates, "test files included by more than one shard: " + ", ".join(duplicates)
    print(f"{len(suites)} shards, {len(included)} sharded tests, {len(declared)} declared targets: complete")


if __name__ == "__main__":
    main()

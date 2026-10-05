#!/usr/bin/env python3
"""Compare Python vs Rust shadow decision streams (DESIGN.md §6 Phase 2).

Both files are JSONL with one object per tick containing at least
`{"now", "temp", "observed", "desired", "external", "decision"}`. This script
reports the first divergent tick with full context and exits non-zero on any
mismatch, which is the Phase-2 acceptance gate ("影子期决策 100% 一致").
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

# Fields that must match exactly for a tick to count as equivalent.
COMPARE_KEYS = ("now", "temp", "observed", "desired", "external", "decision")


def load(path: str) -> list[dict]:
    return [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--limit", type=int, default=10)
    args = ap.parse_args()

    py = load(args.python)
    rs = load(args.rust)
    if len(py) != len(rs):
        print(f"FAIL: stream length differs: python={len(py)} rust={len(rs)}", file=sys.stderr)
        return 2

    mismatches = []
    for i, (a, b) in enumerate(zip(py, rs)):
        diffs = {k: (a.get(k), b.get(k)) for k in COMPARE_KEYS if a.get(k) != b.get(k)}
        if diffs:
            mismatches.append((i, diffs, a, b))

    if mismatches:
        print(f"FAIL: {len(mismatches)}/{len(py)} ticks disagree")
        for i, diffs, a, b in mismatches[: args.limit]:
            print(f"  tick {i}: {diffs}")
            print(f"    python: {a}")
            print(f"    rust  : {b}")
        return 1

    print(f"OK: {len(py)} ticks, 100% decision agreement")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

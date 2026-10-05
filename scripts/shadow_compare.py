#!/usr/bin/env python3
"""Compare Python vs Rust shadow decision streams (DESIGN.md §6 Phase 2).

Both files are JSONL with one object per tick containing at least
`{"now", "temp", "observed", "desired", "external", "decision"}`. This script
reports the first divergent tick with full context and exits non-zero on any
mismatch, which is the Phase-2 acceptance gate ("影子期决策 100% 一致").
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
from datetime import datetime, timezone
from pathlib import Path

# Fields that must match exactly for a tick to count as equivalent.
COMPARE_KEYS = ("now", "temp", "observed", "desired", "external", "decision")


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def norm_observed(value: object) -> object:
    """Normalise the `observed` representation.

    The Python oracle reports a manual override simply as "manual" (its
    `profile_of` returns the string `manual` and discards the speed), while the
    typed Rust side reports `manual:<n>`. That is representational, not
    behavioural: both classes lead to `yield`. Compare the class Python can
    express.
    """
    if isinstance(value, str) and value.startswith("manual"):
        return "manual"
    return value


def load(path: str) -> list[dict]:
    return [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]


def scenarios(stream: list[dict]) -> dict:
    """Classify the ticks actually observed, for the archived summary."""
    seen = {
        "yield_manual": 0,
        "force_boot": 0,
        "force_external": 0,
        "reconcile": 0,
        "noop": 0,
    }
    for t in stream:
        d = t.get("decision")
        if d == "yield" or d == "skip-boot":
            seen["yield_manual"] += 1
        elif d == "force-boot":
            seen["force_boot"] += 1
        elif d == "force-external":
            # Replay collapses resume and profile-change into force-external.
            seen["force_external"] += 1
        elif d == "reconcile":
            seen["reconcile"] += 1
        elif d == "noop":
            seen["noop"] += 1
    # Keep only non-zero buckets for a compact summary.
    return {k: v for k, v in seen.items() if v}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--limit", type=int, default=10)
    ap.add_argument(
        "--summary",
        help="append a JSON summary line (counts/hashes/timestamp) to this file",
    )
    ap.add_argument("--note", default="", help="free-text label for the summary")
    args = ap.parse_args()

    py = load(args.python)
    rs = load(args.rust)
    if len(py) != len(rs):
        print(f"FAIL: stream length differs: python={len(py)} rust={len(rs)}", file=sys.stderr)
        return 2

    mismatches = []
    for i, (a, b) in enumerate(zip(py, rs)):
        diffs = {}
        for k in COMPARE_KEYS:
            av, bv = a.get(k), b.get(k)
            if k == "observed":
                av, bv = norm_observed(av), norm_observed(bv)
            if av != bv:
                diffs[k] = (a.get(k), b.get(k))
        if diffs:
            mismatches.append((i, diffs, a, b))

    agreement = 0.0 if not py else (len(py) - len(mismatches)) / len(py)
    rust_bin = os.environ.get("NAGI_RUST_BIN", "")
    summary = {
        "at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "revision": os.environ.get("NAGI_REVISION", ""),
        # The artifact that actually produced the Rust decisions — unambiguous
        # even when the working tree is dirty.
        "rust_bin_sha256": sha256_file(rust_bin) if rust_bin and os.path.exists(rust_bin) else "",
        "note": args.note,
        "ticks": len(py),
        "agree": len(py) - len(mismatches),
        "agreement": round(agreement, 6),
        "scenarios": scenarios(py),
        "python_sha256": sha256_file(args.python),
        "rust_sha256": sha256_file(args.rust),
    }

    if mismatches:
        print(f"FAIL: {len(mismatches)}/{len(py)} ticks disagree")
        summary["result"] = "FAIL"
        summary["mismatches"] = len(mismatches)
        for i, diffs, a, b in mismatches[: args.limit]:
            print(f"  tick {i}: {diffs}")
            print(f"    python: {a}")
            print(f"    rust  : {b}")
        if args.summary:
            with open(args.summary, "a") as fh:
                fh.write(json.dumps(summary) + "\n")
        return 1

    print(f"OK: {len(py)} ticks, 100% decision agreement")
    summary["result"] = "OK"
    summary["mismatches"] = 0
    if args.summary:
        with open(args.summary, "a") as fh:
            fh.write(json.dumps(summary) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

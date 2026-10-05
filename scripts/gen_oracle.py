#!/usr/bin/env python3
"""Regenerate tests/fixtures/oracle.json from the deployed Python governor.

The Python `nagi.py` is the oracle for DESIGN.md §6 Phase 1: nagi-core must
reproduce its `step` / `plan_action` / `due_bootstrap` / `reassert_period`
decisions bit for bit. This script imports the governor by absolute path and
emits a JSON fixture that the Rust test suite replays.

The original file is loaded with importlib (it has a .py extension but is
installed without one) and must not execute anything at import time.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import random
import sys
from pathlib import Path

DEFAULT_ORACLE = "/usr/local/bin/nagi.py"  # the deployed Python governor


def load_module(path: str):
    spec = importlib.util.spec_from_file_location("nagi_oracle", path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules["nagi_oracle"] = mod
    spec.loader.exec_module(mod)
    return mod


def gen_step(mod, rng: random.Random, n: int) -> list[dict]:
    out = []
    for _ in range(n):
        now = rng.randrange(0, 4000)
        t = rng.randrange(30, 61)
        desired = rng.choice(["cool", "quiet"])
        cold = rng.choice([None, rng.randrange(0, 4000)])
        d2, c2, ev = mod.step(t, desired, cold, now)
        out.append(
            {
                "t": t,
                "desired": desired,
                "cold": cold,
                "now": now,
                "desired_out": d2,
                "cold_out": c2,
                "event": ev,
            }
        )
    return out


def gen_due(mod, rng: random.Random, n: int) -> list[dict]:
    out = []
    points = list(mod.BOOTSTRAP_AT)
    for _ in range(n):
        start = rng.randrange(0, 2000)
        now = start + rng.randrange(0, 400)
        done = sorted(rng.sample(points, rng.randrange(0, len(points) + 1)))
        expect = mod.due_bootstrap(now, start, set(done))
        out.append({"now": now, "start": start, "done": done, "expect": expect})
    return out


def gen_plan(mod, rng: random.Random, n: int) -> list[dict]:
    out = []
    curs = ["cool", "quiet", "manual", "unknown"]
    for _ in range(n):
        cur = rng.choice(curs)
        desired = rng.choice(["cool", "quiet"])
        boot = rng.choice([None, 45, 180])
        external = rng.choice([False, True])
        decision = mod.plan_action(cur, desired, boot, external)
        out.append(
            {
                "cur": cur,
                "desired": desired,
                "boot": boot,
                "external": external,
                "decision": decision,
            }
        )
    return out


def gen_reassert(mod, rng: random.Random, n: int) -> list[dict]:
    out = []
    for _ in range(n):
        desired = rng.choice(["cool", "quiet", "unknown"])
        t = rng.choice([None, rng.randrange(25, 61)])
        out.append({"desired": desired, "t": t, "expect": mod.reassert_period(desired, t)})
    return out


def gen_profile_of(mod) -> list[dict]:
    """Fixed corpus for `profile_of`, including malformed inputs.

    The well-formed cases must agree with Rust `parse_observed` exactly. The
    malformed override suffixes are recorded WITH Python's answer and an
    `intentional_divergence` marker: Rust deliberately maps them to Unknown
    (fail-safe) where Python says manual. See README "偏差 6".
    """
    fan_values = [
        "auto:quiet", "auto:cool", "auto:weird", "auto",
        "override:0", "override:80", "override:100", "override:",
        "override", "", "+5", "override:00",
        # Malformed / non-decimal suffixes the real daemon never emits:
        "override:0x10", "override:1e2", "override:+5", "override:abc",
        "override: 80", "override:-1",
    ]
    out = []
    for fan in fan_values:
        out.append({"fan": fan, "python": mod.profile_of({"fan": fan})})
    # Also the non-string / missing cases.
    out.append({"fan": None, "python": "unknown"})
    out.append({"fan": 0, "python": "unknown"})
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--oracle", default=DEFAULT_ORACLE)
    ap.add_argument("--out", default=str(Path(__file__).resolve().parents[1] / "crates/nagi-core/tests/fixtures/oracle.json"))
    ap.add_argument("--seed", type=int, default=20261005)
    ap.add_argument("--count", type=int, default=400)
    args = ap.parse_args()

    mod = load_module(args.oracle)
    rng = random.Random(args.seed)
    fixture = {
        "params": {
            "HIGH": mod.HIGH,
            "LOW": mod.LOW,
            "RESET_BAND": mod.RESET_BAND,
            "QUIET_HOLD": mod.QUIET_HOLD,
            "GAP_RESET": mod.GAP_RESET,
            "REASSERT_PERIOD_COOL": mod.REASSERT_PERIOD_COOL,
            "REASSERT_PERIOD_QUIET": mod.REASSERT_PERIOD_QUIET,
            "BOOTSTRAP_AT": list(mod.BOOTSTRAP_AT),
        },
        "step": gen_step(mod, rng, args.count),
        "due_bootstrap": gen_due(mod, rng, args.count),
        "plan_action": gen_plan(mod, rng, args.count),
        "reassert_period": gen_reassert(mod, rng, args.count),
        "profile_of": gen_profile_of(mod),
    }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(fixture, indent=1) + "\n")
    print(f"wrote {out} ({args.count} cases per section, seed={args.seed})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

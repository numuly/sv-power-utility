#!/usr/bin/env python3
"""Replay recorded temperature/status samples through the Python oracle.

Counterpart of `nagi replay` (Rust) for the shadow comparison (DESIGN.md §6
Phase 2, erratum B7). Both consume the SAME samples so edge noise cannot create
false positives.

Input : JSONL lines {"now": <boot_secs>, "temp_milli": <i>, "fan": "...", "spp": "..."}.
Output: JSONL lines {"now": ..., "temp": ..., "observed": ..., "desired": ...,
                     "external": <bool>, "decision": "..."}.

The decision stream mirrors the deployed loop closely enough for comparison:
temperature policy, resume-gap detection, periodic re-assert and the
profile-change trigger. It never writes anything.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import sys
from pathlib import Path

DEFAULT_ORACLE = "/usr/local/bin/nagi.py"  # the deployed Python governor


def load_module(path: str):
    spec = importlib.util.spec_from_file_location("nagi_oracle", path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules["nagi_oracle"] = mod
    spec.loader.exec_module(mod)
    return mod


def observed_of(fan: str) -> str:
    return {
        "auto:quiet": "quiet",
        "auto:cool": "cool",
        "auto": "unknown",
    }.get(fan, "manual" if fan.startswith("override:") and fan not in ("override:", "override:0") else "unknown")


def apply_config(mod, path: str) -> None:
    """Override the oracle's hard-coded tunables from an INI [governor] section.

    Keeps the Python oracle on the SAME parameters as `nagi replay --config`
    (F6), so a tuned /etc/nagi.conf does not silently invalidate the comparison.
    """
    import configparser

    parser = configparser.ConfigParser(inline_comment_prefixes=("#",))
    parser.read(path)
    if not parser.has_section("governor"):
        return
    int_keys = {
        "high": "HIGH",
        "low": "LOW",
        "reset_band": "RESET_BAND",
        "quiet_hold": "QUIET_HOLD",
        "interval": "INTERVAL",
        "gap_reset": "GAP_RESET",
        "reassert_cool": "REASSERT_PERIOD_COOL",
        "reassert_quiet": "REASSERT_PERIOD_QUIET",
    }
    for key, attr in int_keys.items():
        if parser.has_option("governor", key):
            setattr(mod, attr, parser.getint("governor", key))
    if parser.has_option("governor", "bootstrap_at"):
        raw = parser.get("governor", "bootstrap_at")
        points = [int(p) for p in raw.replace(",", " ").split() if p]
        if points:
            setattr(mod, "BOOTSTRAP_AT", tuple(points))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--oracle", default=DEFAULT_ORACLE)
    ap.add_argument("--samples", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--config", help="INI file with [governor] tunables to mirror nagi replay")
    args = ap.parse_args()

    mod = load_module(args.oracle)
    if args.config and Path(args.config).exists():
        apply_config(mod, args.config)
    samples = [json.loads(line) for line in Path(args.samples).read_text().splitlines() if line.strip()]

    desired = "cool"
    cold = None
    last_tick = None
    last_reassert = samples[0]["now"] if samples else 0
    pending_resume = False
    boot_done: set[int] = set()

    with Path(args.out).open("w") as fh:
        for s in samples:
            now = s["now"]
            temp = int(s["temp_milli"]) // 1000 if s.get("temp_milli") is not None else None
            if last_tick is not None and now - last_tick > mod.GAP_RESET:
                cold = None
                pending_resume = True
            last_tick = now

            event = None
            if temp is not None:
                desired, cold, event = mod.step(temp, desired, cold, now)

            cur = observed_of(s.get("fan", ""))
            boot = mod.due_bootstrap(now, samples[0]["now"], boot_done)
            periodic = now - last_reassert >= mod.reassert_period(desired, temp)
            external = pending_resume or periodic
            decision = mod.plan_action(cur, desired, boot, external)
            # Mirror the live loop: consume a bootstrap point once the round
            # that writes (or yields on) it is decided.
            if boot is not None and decision in ("force-boot", "skip-boot"):
                boot_done.add(boot)
            applied = decision in ("force-boot", "force-external", "reconcile")
            if applied:
                pending_resume = False
                last_reassert = now

            fh.write(json.dumps({
                "now": now,
                "temp": temp,
                "observed": cur,
                "desired": desired,
                "external": external,
                "decision": decision,
            }) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

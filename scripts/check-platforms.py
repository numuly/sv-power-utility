#!/usr/bin/env python3
"""check-platforms.py — validate data/platforms.toml WITHOUT any upstream copy.

Why this replaces the generator's --check in the gate (ROADMAP §21, debt D1):

  * the project's position is "no upstream dependency", yet the gate's check was
    "does our table still match upstream's Python" -- an upstream-drift alarm, not
    ownership of the data, and it needed an upstream BACKUP file to exist at all;
  * the table is ours now: this checks the invariants WE depend on, offline.

The spec values below are duplicated from the frozen sv1-spec on purpose: a check that
derives its expectation from the thing it checks cannot fail. sv1-spec.md is frozen, so
these are stable, and a change to either side should be a deliberate act.

Usage: check-platforms.py [--table PATH]   (exit 1 on any violation)
"""
from __future__ import annotations

import argparse
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_TABLE = ROOT / "data" / "platforms.toml"

REQUIRED_KEYS = (
    "skus",
    "experimental",
    "ec_path",
    "fsl_path",
    "fan_register",
    "default_power_mode",
    "power_modes",
    "fan_profiles",
    "default_profile_map",
)
HEX = "0123456789abcdefABCDEF"

# The frozen contract's values for THIS machine (sv1-spec v1 §10). Checked exactly,
# because getting any of them wrong writes the wrong register.
CFSV1_2 = {
    "ec_path": r"\_SB.PC00.LPCB.EC0",
    "fsl_path": r"\_SB.PC00.LPCB.EC0.TFN1._FSL",
    "fan_register": ["0xB5", "0x79"],
    "fan_profiles": {"quiet": "0x05", "cool": "0x00"},
    "power_modes": {
        "perf": {"sefm": "0x00", "sepl": "0x00"},
        "eco": {"sefm": "0x01", "sepl": "0x01"},
    },
}


def is_hex_byte(value: object) -> bool:
    return (
        isinstance(value, str)
        and value.startswith("0x")
        and len(value) == 4
        and all(c in HEX for c in value[2:])
    )


def check(table: Path) -> list[str]:
    problems: list[str] = []
    if not table.exists():
        return [f"{table} does not exist"]
    try:
        data = tomllib.loads(table.read_text())
    except tomllib.TOMLDecodeError as err:
        return [f"{table} does not parse: {err}"]

    spp = data.get("spp")
    if spp != {"performance": "performance", "balanced": "balanced", "power-saver": "power-saver"}:
        problems.append(f"[spp] must map the three system profiles to themselves, got {spp!r}")

    platforms = data.get("platform")
    if not isinstance(platforms, dict) or not platforms:
        return problems + ["no [platform.*] sections"]

    for name, entry in platforms.items():
        if not isinstance(entry, dict):
            problems.append(f"platform.{name} is not a table")
            continue
        for key in REQUIRED_KEYS:
            if key not in entry:
                problems.append(f"platform.{name} is missing {key!r}")
        if entry.get("ec_path") and not entry["ec_path"].startswith("\\_"):
            problems.append(f"platform.{name}.ec_path must be a root-scope AML path")
        if entry.get("fsl_path") and "_FSL" not in entry["fsl_path"]:
            problems.append(f"platform.{name}.fsl_path must name _FSL")
        regs = entry.get("fan_register")
        if regs != ["0xB5", "0x79"]:
            problems.append(f"platform.{name}.fan_register must be ['0xB5', '0x79'], got {regs!r}")
        profiles = entry.get("fan_profiles") or {}
        for curve, byte in profiles.items():
            if not is_hex_byte(byte):
                problems.append(f"platform.{name}.fan_profiles.{curve} is not a hex byte: {byte!r}")
        for mode, pair in (entry.get("power_modes") or {}).items():
            for field in ("sefm", "sepl"):
                if not is_hex_byte((pair or {}).get(field)):
                    problems.append(f"platform.{name}.power_modes.{mode}.{field} is not a hex byte")
        mapping = entry.get("default_profile_map") or {}
        for key in ("PERFORMANCE", "BALANCED", "POWER_SAVER"):
            if mapping.get(key) not in ("perf", "eco"):
                problems.append(f"platform.{name}.default_profile_map[{key!r}] must be perf or eco")

    ours = platforms.get("CFSV1-2")
    if not isinstance(ours, dict):
        problems.append("platform.CFSV1-2 is missing: this project is SV1-only")
    else:
        for key, want in CFSV1_2.items():
            if ours.get(key) != want:
                problems.append(f"platform.CFSV1-2.{key} is {ours.get(key)!r}, the frozen spec says {want!r}")
        if not ours.get("skus"):
            problems.append("platform.CFSV1-2.skus is empty; the machine reports CF-SV1RDLVS")
    return problems


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--table", default=str(DEFAULT_TABLE))
    args = ap.parse_args()
    problems = check(Path(args.table))
    if problems:
        print("platform table check FAILED:", file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1
    print("platform table OK (self-contained: no upstream copy consulted)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

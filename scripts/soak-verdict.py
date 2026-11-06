#!/usr/bin/env python3
"""soak-verdict.py — turn the soak's rows into a verdict, computed rather than eyeballed.

ROADMAP §23. "It ran for a day" is not a result; this states what was measured and whether
anything failed. The checks are the ones that would actually matter on this machine:

  * the executor answered EVERY sample (a reachable=false row is a real failure);
  * no journal errors accumulated;
  * no skin-trust false trips accumulated (a false trip is safe and silent in the journal, so
    the sampler counts them explicitly; TASKS §10.2);
  * no unit flapped (a unit that restarted mid-soak is a different soak);
  * the Python executor stayed inactive AND disabled -- the two-writer hole staying shut is
    the single most important thing a long run can confirm;
  * the executor stayed live and authoritative, and the governor kept working (its claim
    must MOVE between curves; a single claim value for 24 h would mean it was stuck);
  * the thermal band stayed sane.

Coverage is reported, not hidden: the timer is Persistent=false, so a suspend skips samples
(the machine is not running the load then either). A gap is cross-checked against the kernel's
suspend log rather than assumed benign.

Usage: soak-verdict.py [--jsonl PATH] [--since ISO] [--until ISO]   (exit 1 when a check fails)

--since / --until declare the WINDOW the verdict covers, and the verdict prints it. That is
not decoration: the raw evidence file keeps growing (a sampler appends every 5 minutes, and
a configuration change adds transition rows), so "the verdict on this file" is not
reproducible unless the window is part of the claim. Without this, a PASS measured at one
moment and re-run later reads as FAIL -- which happened, and was reported as reproducible.
"""
from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import sys
from datetime import datetime
from pathlib import Path

EVID = Path("/root/sv1/ec/evidence")
UNITS = ("sv-hw.service", "sv.service", "sv-sentinel.timer")
MIN_HOURS = 24.0


def suspends_since(since: str, until: str | None = None) -> int:
    """Count suspend entries in the journal for the window.

    `--until` is passed whenever the verdict has one (TASKS S9): a suspend AFTER the declared
    window must not "explain" a sampling gap INSIDE it.
    """
    cmd = ["journalctl", "--since", since, "--no-pager"]
    if until:
        cmd = ["journalctl", "--since", since, "--until", until, "--no-pager"]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    return out.count("PM: suspend entry")


def in_window(row: dict, since: datetime | None, until: datetime | None) -> bool:
    """Compare timestamps as INSTANTS, not strings (TASKS S9).

    The sampler writes `+00:00`; a local `--since 2026-01-01T08:00:00+08:00` sorts AFTER
    `2026-01-01T00:30:00+00:00` as text even though it is the earlier instant, so a string
    comparison silently picks the wrong rows.
    """
    at = datetime.fromisoformat(row["at"])
    return (since is None or at >= since) and (until is None or at <= until)


def load_rows(path: Path) -> tuple[list[dict], int]:
    """Parse the JSONL row by row, tolerating a malformed line.

    A sampler appends one line per sample and a single corrupted line (a NUL prefix, a partial
    write) must not take the whole verdict down: it is SKIPPED and COUNTED so the verdict is
    still computed and the omission is visible rather than silent. Coverage is unchanged -- a
    skipped line is simply not a sample.
    """
    rows: list[dict] = []
    malformed = 0
    for line in path.read_text().splitlines():
        if not line.strip():
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            malformed += 1
    return rows, malformed


def _self_test() -> int:
    """Regression: a malformed line is skipped (counted), never crashes the verdict.

    The real trigger is the live soak log (/root/sv1/ec/evidence/soak.jsonl:418) -- 99 NUL bytes in front of a valid JSON
    object, which `.strip()` cannot repair (the NULs are interior to the line).
    """
    import tempfile

    good = {"at": "2026-01-01T00:00:00+00:00", "reachable": True}
    with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as fh:
        fh.write(json.dumps(good) + "\n")
        fh.write("\x00" * 99 + json.dumps(good) + "\n")
        fh.write(json.dumps({"at": "2026-01-01T00:05:00+00:00", "reachable": True}) + "\n")
        path = Path(fh.name)
    try:
        rows, malformed = load_rows(path)
    finally:
        path.unlink()
    ok = len(rows) == 2 and malformed == 1

    # TASKS S9: window selection must compare instants. `--since` at 08:00+08:00 is 00:00Z,
    # so only the 00:30Z row belongs to the window; a string compare would pick none.
    utc_rows = [
        {"at": "2025-12-31T23:30:00+00:00"},
        {"at": "2026-01-01T00:30:00+00:00"},
    ]
    since = datetime.fromisoformat("2026-01-01T08:00:00+08:00")
    picked = [row for row in utc_rows if in_window(row, since, None)]
    window_ok = len(picked) == 1 and picked[0]["at"] == "2026-01-01T00:30:00+00:00"

    print(
        f"soak-verdict self-test: {'PASS' if ok and window_ok else 'FAIL'} "
        f"(rows={len(rows)} malformed={malformed} window_rows={len(picked)})"
    )
    return 0 if ok and window_ok else 1


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--jsonl", default=str(EVID / "soak.jsonl"))
    ap.add_argument("--since", default=None, help="ISO timestamp: first sample to include")
    ap.add_argument("--until", default=None, help="ISO timestamp: last sample to include")
    ap.add_argument(
        "--min-hours",
        type=float,
        default=MIN_HOURS,
        help="minimum window length in hours (default 24; lower it for an event-driven soak)",
    )
    ap.add_argument("--self-test", action="store_true", help="run the malformed-line regression")
    args = ap.parse_args()
    if args.self_test:
        return _self_test()
    if not args.since:
        print(
            "soak-verdict: no window declared (--since is required); refusing to verdict the "
            "whole file, which can PASS on stale data",
            file=sys.stderr,
        )
        return 2
    all_rows, malformed = load_rows(Path(args.jsonl))
    if malformed:
        print(f"{malformed} malformed line(s) skipped", file=sys.stderr)
    try:
        since = datetime.fromisoformat(args.since) if args.since else None
        until = datetime.fromisoformat(args.until) if args.until else None
    except ValueError as err:
        print(f"soak-verdict: bad --since/--until: {err}", file=sys.stderr)
        return 2
    rows = [row for row in all_rows if in_window(row, since, until)]
    if len(rows) < 2:
        print("not enough samples in the declared window", file=sys.stderr)
        return 1

    first, last = rows[0]["at"], rows[-1]["at"]
    span_h = (datetime.fromisoformat(last) - datetime.fromisoformat(first)).total_seconds() / 3600
    checks: list[tuple[str, bool, str]] = []

    def check(label: str, ok: bool, detail: str = "") -> None:
        checks.append((label, ok, detail))

    check(f"soak length >= {args.min_hours:g} h", span_h >= args.min_hours, f"{span_h:.2f} h")
    check("every sample reached the executor",
          all(r.get("reachable") for r in rows),
          f"{sum(1 for r in rows if r.get('reachable'))}/{len(rows)}")
    jerr = [r for r in rows if "journal_errors" in r]
    check(
        "no journal errors",
        bool(jerr) and all(str(r["journal_errors"]) == "0" for r in jerr),
        f"{len(jerr)}/{len(rows)} rows measured",
    )
    # TASKS §10.2: a skin-trust false trip is safe (the fan just blows more) and leaves no
    # journal error, so it must be counted explicitly or a window can PASS while carrying one.
    measured = [r for r in rows if "trust_lost" in r]
    check(
        "no skin-trust false trips",
        bool(measured) and all(str(r["trust_lost"]) == "0" for r in measured),
        f"{len(measured)}/{len(rows)} rows measured",
    )
    for unit in UNITS:
        check(f"{unit} active in every sample",
              all(r["units"].get(unit) == "active" for r in rows))
    # v2.0.0 retired the Python executor outright (the unit is REMOVED, not masked):
    # `is-active` still reports `inactive`, but `is-enabled` now reports `not-found`. Absent is
    # the same assurance as masked -- there is no second EC writer -- so accept it explicitly.
    check("python executor inactive (or absent) in every sample",
          all(r["units"].get("panafanpwrd-ppd.service") in ("inactive", "not-found", "", None) for r in rows))
    check("python executor DISABLED (or absent) in every sample",
          all(r["enabled"].get("panafanpwrd-ppd.service") in ("disabled", "masked", "not-found", "", None) for r in rows))
    check("live + authoritative in every sample",
          all(r.get("mode") == "live" and r.get("authoritative") is True for r in rows))
    # TASKS §7-0c: a window that crosses a boot -- or an `sv` restart -- is a DIFFERENT soak.
    # The old verdict had no such check, so a machine reboot mid-window could read as a PASS
    # (the 2026-10-10 window was voided for exactly this, and only by hand).
    boots = [r.get("boot_id") for r in rows]
    distinct_boots = {b for b in boots if b}
    check(
        "the window stays on one boot (no reboot)",
        len(distinct_boots) == 1 and all(boots),
        f"{len(distinct_boots)} boot id(s) across {len(boots)} rows"
        + ("" if all(boots) else f"; {sum(1 for b in boots if not b)} row(s) lack a boot id"),
    )
    starts = [r.get("sv_start") for r in rows]
    distinct_starts = {s for s in starts if s}
    check(
        "sv did not restart across the window",
        len(distinct_starts) == 1 and all(starts),
        f"{len(distinct_starts)} sv start time(s) across {len(starts)} rows"
        + ("" if all(starts) else f"; {sum(1 for s in starts if not s)} row(s) lack sv_start"),
    )

    claims = {r.get("claim") for r in rows}
    # With fan_continuous the claim is `override:<duty>` (or a steady `override:0` at idle),
    # which is the fan mode's legitimate steady state -- so a single claim is not a stuck
    # governor there, while the curve modes must still show movement.
    fan_mode = bool(claims) and all(str(c).startswith("override:") for c in claims)
    check("the governor actually moved the curve (claim changed)",
          len(claims) > 1 or fan_mode, f"claims seen: {sorted(claims)}")
    check("no claim outside the vocabulary",
          all(str(c).startswith("auto:") or str(c).startswith("override:") for c in claims),
          f"{sorted(claims)}")

    temps = [r["t_max_c"] for r in rows if r.get("t_max_c") is not None]
    # Compute the stats BEFORE the f-string: its arguments are evaluated eagerly, so an empty
    # window used to crash the verdict with a traceback instead of printing FAIL.
    t_mean = statistics.mean(temps) if temps else None
    t_peak = max(temps) if temps else None
    check("thermal band sane (max < 60 C)", t_peak is not None and t_peak < 60,
          f"mean {t_mean:.1f} max {t_peak:.1f}" if temps else "no temperature samples")

    # TASKS S9: `t_max_c` is the EC registers only. The die reflex and the fan's die term use
    # the kernel's coretemp, so a die-only hot spot could pass the EC check above. The sampler
    # records `die_c`; require it and hold it under the reflex threshold.
    dies = [r["die_c"] for r in rows if r.get("die_c") is not None]
    die_mean = statistics.mean(dies) if dies else None
    die_peak = max(dies) if dies else None
    check(
        "die band sane (max < 92 C, the reflex threshold)",
        die_peak is not None and die_peak < 92,
        (
            f"mean {die_mean:.1f} max {die_peak:.1f} over {len(dies)}/{len(rows)} rows"
            if dies
            else "no die samples (sampler predates die_c?)"
        ),
    )

    intervals = [
        (datetime.fromisoformat(rows[i + 1]["at"]) - datetime.fromisoformat(rows[i]["at"])).total_seconds() / 60
        for i in range(len(rows) - 1)
    ]
    big = [g for g in intervals if g > 6]
    # `first`/`last` are UTC timestamps (the sampler writes +00:00) and journalctl interprets
    # its arguments as LOCAL time, so passing them raw shifted the window by the UTC offset
    # (CST: 8 h) and counted suspends from before the soak -- masking real sampling gaps.
    def local_arg(stamp: str) -> str:
        try:
            return datetime.fromisoformat(stamp).astimezone().strftime("%Y-%m-%d %H:%M:%S")
        except ValueError:
            return stamp.replace("T", " ")[:19]

    suspends = suspends_since(local_arg(first), local_arg(last))
    check("every sampling gap is accounted for by a suspend",
          len(big) <= suspends, f"{len(big)} gap(s) > 6 min, {suspends} suspend(s) in the journal")

    print(f"samples {len(rows)}  span {span_h:.2f} h  ({first} .. {last})")
    print(f"window: since={args.since or '<file start>'} until={args.until or '<file end>'}"
          f"  (of {len(all_rows)} rows in the file, {malformed} malformed skipped)")
    # A single-sample window has no intervals and a zero span; print it rather than dividing by 0.
    largest_gap = max(intervals) if intervals else 0.0
    coverage = (len(rows) / (span_h * 12) * 100) if span_h > 0 else 0.0
    print(f"coverage {coverage:.0f}% of a 5-min schedule "
          f"(gaps = suspends; largest {largest_gap:.0f} min)")
    print(f"claims: {sorted(claims)}   t_max: "
          + (f"mean {t_mean:.1f} / max {t_peak:.1f}" if temps else "no samples"))
    print()
    for label, ok, detail in checks:
        print(f"  {'PASS' if ok else 'FAIL'}  {label}{'  -- ' + detail if detail else ''}")
    failed = [c for c in checks if not c[1]]
    print()
    print(f"SOAK VERDICT: {'PASS' if not failed else 'FAIL'} ({len(checks) - len(failed)}/{len(checks)})")
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main())

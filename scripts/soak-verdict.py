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


def ownership_conflicts(rows: list[dict]) -> tuple[list[dict], list[dict]]:
    """Rows whose published `fan_source` contradicts their claim (round 26 S15).

    `manual` + `auto:*` is the lie the round-26 fixes removed (a marker claiming a fan the
    EC curve owns); `continuous` without `override:<duty>` means the published source and
    the claim disagree. Both are evidence defects, not thermal ones.
    """
    # Round 27 S9: `manual + auto:*` is AMBIGUOUS, not a proven lie -- an executor restart
    # legitimately resets the claim to `auto` while the marker and `_FSL` survive. Only
    # `manual + override:0` (an explicit release claim) is a real contradiction.
    manual_auto = [
        r
        for r in rows
        if r.get("fan_source") == "manual"
        and str(r.get("claim", "")).startswith("auto:")
    ]
    manual_zero = [
        r
        for r in rows
        if r.get("fan_source") == "manual" and str(r.get("claim", "")) == "override:0"
    ]
    continuous_bad = [
        r
        for r in rows
        if r.get("fan_source") == "continuous"
        and not str(r.get("claim", "")).startswith("override:")
    ]
    return manual_auto, manual_zero, continuous_bad


def ownership_verdict(
    manual_auto: list[dict], manual_zero: list[dict], continuous_bad: list[dict]
) -> bool | None:
    """PASS / FAIL / unknown (`None`) for the source-vs-claim check (round 27 S9)."""
    if manual_zero or continuous_bad:
        return False
    if manual_auto:
        return None
    return True


def manual_log_false_positive(count: int, manual_rows: int) -> bool | None:
    """Round 26 S15/N1: `manual override active` must not appear when nobody owned the fan."""
    if count == 0:
        return True
    if manual_rows == 0:
        return False
    return None  # a real manual segment exists; the line may be legitimate


def manual_override_lines(since: str, until: str | None = None) -> int:
    """Count the old false-positive log line in the window's journal."""
    cmd = ["journalctl", "-u", "sv.service", "--since", since, "--no-pager"]
    if until:
        cmd = ["journalctl", "-u", "sv.service", "--since", since, "--until", until, "--no-pager"]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    return out.count("manual override active")


def in_window(row: dict, since: datetime | None, until: datetime | None) -> bool:
    """Compare timestamps as INSTANTS, not strings (TASKS S9).

    The sampler writes `+00:00`; a local `--since 2026-01-01T08:00:00+08:00` sorts AFTER
    `2026-01-01T00:30:00+00:00` as text even though it is the earlier instant, so a string
    comparison silently picks the wrong rows.
    """
    at = datetime.fromisoformat(row["at"])
    return (since is None or at >= since) and (until is None or at <= until)


def fan_limits(conf: Path = Path("/etc/sv.conf")) -> dict:
    """Read the fan action lines in force: `{target, balanced, performance, deadband, ...}`.

    The verdict must use the machine's real action line, not a hard-coded 34: the target has
    moved during tuning, and a stale constant would judge the wrong window (TASKS S2/S4). The
    die arm is `(die - die_target) * 100 / die_scale > deadband * 100`, i.e. the same line the
    governor's dead band uses; `die_target + deadband * die_scale` is the first value that is
    NOT a HOLD. Missing or unreadable values fall back to the shipped defaults.

    TASKS S8 (F4): there are now THREE targets -- the battery/power-saver one (`fan_target_c`,
    34) and the AC per-tier ones (`fan_target_c_balanced` / `_performance`, both 32 in the
    shipped config). Judging a 32-degree window against 34 made the "was the fan called upon"
    test silently blunter by a whole degree.
    """
    limits = {
        # TASKS S8: missing keys fall back to 34 (the shipped battery target), not the
        # program default 41 -- a stricter line, so a missing key cannot blunt the judgement.
        "target": 34,
        "balanced": 34,
        "performance": 34,
        "deadband": 1,
        "die_target": 88,
        "die_scale": 5,
    }
    keys = {
        "fan_target_c": "target",
        "fan_target_c_balanced": "balanced",
        "fan_target_c_performance": "performance",
        "fan_deadband_c": "deadband",
        "fan_die_target_c": "die_target",
        "fan_die_scale": "die_scale",
    }
    try:
        text = conf.read_text()
    except OSError:
        return limits
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].split(";", 1)[0].strip()
        if "=" not in line:
            continue
        key, value = (part.strip() for part in line.split("=", 1))
        try:
            number = int(value)
        except ValueError:
            continue
        field = keys.get(key.lower())
        if field:
            limits[field] = number
    return limits


def action_line(limits: dict, row: dict) -> int:
    """The fan ACTION line for THIS row, in °C: the target in force plus the dead band.

    The target follows the same rule the governor applies (TASKS S8/F4): on battery or in
    `power-saver` the global `fan_target_c` governs; `balanced`/`performance` on AC use their
    own target. A row from before round 33 has no `tier`/`on_ac`, and there the global target
    was the only one, so it falls back to it instead of guessing. The dead band is added here
    so the comparison is the governor's own "outside the band" test, unchanged.
    """
    if row.get("on_ac") is False:
        target = limits["target"]
    elif row.get("tier") == "balanced":
        target = limits["balanced"]
    elif row.get("tier") == "performance":
        target = limits["performance"]
    else:
        target = limits["target"]
    return target + limits["deadband"]


def _row_kind(row: dict) -> tuple[str, bool]:
    """(kind, legacy) for one row: an explicit fan_source wins, else infer from the claim."""
    source = row.get("fan_source")
    claim = row.get("claim")
    if isinstance(source, str) and source in ("continuous", "manual", "released", "ec"):
        return source, False
    if isinstance(claim, str) and claim.startswith("override:"):
        return "continuous", True
    if isinstance(claim, str) and claim.startswith("auto:"):
        return "ec", True
    return "unknown", True


def _segments(rows: list[dict], limits: dict) -> list[dict]:
    """Split the window into consecutive source/claim-prefix runs (2026-11-07 R1).

    Each segment carries the per-row action lines (`lines`): the tier can change without the
    claim prefix changing, and the target in force is per row (TASKS S8/F4).
    """
    segments: list[dict] = []
    current: dict | None = None
    for row in rows:
        claim = row.get("claim")
        if not isinstance(claim, str) or not claim:
            continue
        kind, legacy = _row_kind(row)
        prefix = claim.split(":", 1)[0]
        # Split on the claim prefix for every row, not only legacy ones: a `released`/`ec` run
        # can still carry an `override` tick, and the two must not be judged as one claim set
        # (2026-11-07 H2).
        key = (kind, prefix)
        if current is None or current["key"] != key:
            current = {
                "key": key,
                "kind": kind,
                "legacy": legacy,
                "claims": [],
                "skins": [],
                "dies": [],
                "lines": [],
            }
            segments.append(current)
        current["claims"].append(claim)
        current["lines"].append(action_line(limits, row))
        temps = row.get("temps_c") or {}
        for name in ("skin1", "skin2"):
            value = temps.get(name)
            if value is not None:
                current["skins"].append(float(value))
        if row.get("die_c") is not None:
            current["dies"].append(row["die_c"])
    return segments


def _reached(
    skins: list[float], dies: list[int], lines: list[int], die_near: int
) -> tuple[bool, float | None, int | None, int | None]:
    """Did the window reach its action line, with each skin judged against ITS OWN line?

    `lines` is one action line per row (the tier can change inside a segment), so this is a
    per-row comparison, not "the lowest target in the window" (TASKS S8/F4).
    """
    skin_peak = max(skins) if skins else None
    die_peak = max(dies) if dies else None
    breached = [line for skin, line in zip(skins, lines) if skin > line]
    reached = bool(breached) or (die_peak is not None and die_peak > die_near)
    # The line to quote: the tightest one actually breached, else the tightest in the segment.
    line = min(breached) if breached else (min(lines) if lines else None)
    return reached, skin_peak, die_peak, line


def _segment_status(
    segment: dict, die_near: int
) -> tuple[bool | None, str]:
    kind = segment["kind"]
    claims = segment["claims"]
    values = sorted(set(claims))
    reached, skin_peak, die_peak, action_skin = _reached(
        segment["skins"], segment["dies"], segment["lines"], die_near
    )
    if kind == "manual":
        return None, f"manual segment ({len(claims)} rows): user override, excluded"
    # H2: `released`/`ec` says only that the EC owns the fan, not that the governor's curve
    # choice was right. An `auto:*` claim in such a segment is still the curve and gets the
    # three-state judgement; only an explicit `manual` segment is excluded.
    if values and values[0].startswith("auto:"):
        # Curve claims keep the three states (R1).
        if len(values) > 1:
            return True, f"curve moved: {values}"
        if reached:
            return (
                False,
                f"stuck curve: one claim {values} but the window reached the action line "
                f"(skin {skin_peak} > {action_skin} or die {die_peak} > {die_near})",
            )
        return None, f"curve steady {values}; never called upon"
    if kind in ("released", "ec"):
        # A positive override under `released`/`ec` contradicts the published source. Do not
        # quietly call it idle: report it as unknown and judge nothing.
        return (
            None,
            f"{kind} segment ({len(claims)} rows) carries {values}: "
            "source and claim disagree, unknown",
        )
    # Continuous fan (or a legacy override run): fan-mode rules.
    duties = []
    for claim in values:
        try:
            duties.append(int(claim.split(":", 1)[1]))
        except (IndexError, ValueError):
            continue
    if len(values) > 1:
        return True, f"fan duty moved: {values}"
    duty = duties[0] if duties else None
    if duty is not None and duty >= 100:
        return True, f"saturated at {duty}% (fan already at max)"
    if reached:
        return (
            False,
            f"stuck fan: one duty {values} but the window reached the action line "
            f"(skin {skin_peak} > {action_skin} or die {die_peak} > {die_near})",
        )
    return None, f"fan steady {values}; never called upon"


def window_verdict(
    rows: list[dict], limits: dict, die_near: int
) -> tuple[bool | None, str]:
    """Judge every segment, not the whole window as one claim set (2026-11-07 R1/R2).

    Any FAIL wins; a PASS in any governor-controlled segment makes the window PASS (it was
    exercised and did not stick); otherwise it is NOT EXERCISED. Only explicit manual segments
    are excluded. A `released`/`ec` segment still judges its `auto:*` curve claims (H2), while
    a positive override under those sources is reported as an inconsistent/unknown segment.
    """
    segments = _segments(rows, limits)
    if not segments:
        return None, "no claim samples"
    statuses: list[bool | None] = []
    details: list[str] = []
    manual_rows = 0
    for segment in segments:
        status, detail = _segment_status(segment, die_near)
        statuses.append(status)
        details.append(detail)
        if segment["kind"] == "manual":
            manual_rows += len(segment["claims"])
    detail = "; ".join(details)
    if manual_rows:
        detail += f"; manual rows: {manual_rows} (excluded)"
    if any(status is False for status in statuses):
        return False, detail
    if any(status is True for status in statuses):
        return True, detail
    return None, detail


def verdict_label(statuses: list[str]) -> str:
    """PASS only when every check passed; a not-exercised window is INCONCLUSIVE, not PASS."""
    if any(status == "FAIL" for status in statuses):
        return "FAIL"
    if any(status == "NOT EXERCISED" for status in statuses):
        return "INCONCLUSIVE"
    return "PASS"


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

    # TASKS S2/S4/R1/R2: per-segment judgement. An idle window is NOT EXERCISED (not stuck),
    # one claim/duty while the window reached the action line is a real FAIL, and a moved
    # claim/duty is PASS. The action line is strict: 35.00 / die 93 are HOLD; 35.01 / die 94
    # are action.
    # TASKS S8 (F4): the shipped targets (battery/power-saver 34, AC balanced/perf 32) with
    # deadband 1, so the AC line is 33 and the battery line 35.
    limits = {
        "target": 34,
        "balanced": 32,
        "performance": 32,
        "deadband": 1,
        "die_target": 88,
        "die_scale": 5,
    }

    def row(claim, skin, die, source=None):
        return {
            "at": "2026-01-01T00:00:00+00:00",
            "claim": claim,
            "temps_c": {"skin1": skin, "skin2": skin},
            "die_c": die,
            "fan_source": source,
        }

    idle = window_verdict([row("auto:quiet", 31.0, 37)], limits, 93)
    skin_edge = window_verdict([row("auto:quiet", 35.0, 37)], limits, 93)
    die_edge = window_verdict([row("auto:quiet", 31, 93)], limits, 93)
    skin_hot = window_verdict([row("auto:quiet", 35.01, 37)], limits, 93)
    die_hot = window_verdict([row("auto:quiet", 31, 94)], limits, 93)
    moved = window_verdict(
        [row("auto:quiet", 31, 37), row("auto:cool", 31, 37)], limits, 93
    )
    # H2: continuous fan rules. 100% is saturation, 50% on a hot window is a real FAIL,
    # 50% on a cool window is steady, and a manual segment is excluded.
    sat = window_verdict([row("override:100", 36, 60, "continuous")], limits, 93)
    over_hot = window_verdict([row("override:50", 36, 60, "continuous")], limits, 93)
    over_cool = window_verdict([row("override:50", 31, 37, "continuous")], limits, 93)
    manual = window_verdict([row("override:50", 36, 60, "manual")], limits, 93)
    # H2: a released/ec segment still carries the governor's curve choice. Hot + one
    # `auto:quiet` is stuck even though the EC owns the fan; cold is honestly idle.
    released = window_verdict([row("auto:quiet", 36, 60, "released")], limits, 93)
    released_idle = window_verdict([row("auto:quiet", 31, 37, "released")], limits, 93)
    released_moved = window_verdict(
        [row("auto:quiet", 31, 37, "released"), row("auto:cool", 31, 37, "released")],
        limits,
        93,
    )
    ec_hot = window_verdict([row("auto:quiet", 36, 60, "ec")], limits, 93)
    # A positive override under `released`/`ec` is not idle and not silently ignored.
    released_override = window_verdict([row("override:50", 36, 60, "released")], limits, 93)
    # Same source, mixed prefixes: split by prefix, the auto run still fails.
    released_mixed = window_verdict(
        [
            row("auto:quiet", 36, 60, "released"),
            row("override:50", 36, 60, "released"),
        ],
        limits,
        93,
    )
    # R1: a single auto tick must not blanket-PASS a long stuck override run.
    mixed_hot = window_verdict(
        [
            row("auto:quiet", 31, 37),
            row("override:50", 36, 60),
            row("override:50", 36, 60),
        ],
        limits,
        93,
    )
    mixed_sat = window_verdict(
        [row("auto:quiet", 31, 37), row("override:100", 36, 60)], limits, 93
    )

    # TASKS S8 (F4): the target follows the row's own tier/AC state -- 33 is the AC line,
    # 35 the battery/power-saver one. Old rows (no tier) and a missing config fall back to
    # the global 34 target rather than crashing.
    def tiered(tier, on_ac, skin):
        tiered_row = row("auto:quiet", skin, 37)
        tiered_row["tier"] = tier
        tiered_row["on_ac"] = on_ac
        return tiered_row

    balanced_hot = window_verdict([tiered("balanced", True, 33.01)], limits, 93)
    balanced_edge = window_verdict([tiered("balanced", True, 33.0)], limits, 93)
    perf_hot = window_verdict([tiered("performance", True, 33.01)], limits, 93)
    battery_hot = window_verdict([tiered("performance", False, 35.01)], limits, 93)
    battery_edge = window_verdict([tiered("performance", False, 34.5)], limits, 93)
    saver_edge = window_verdict([tiered("power-saver", True, 34.5)], limits, 93)
    old_row_hot = window_verdict([row("auto:quiet", 35.01, 37)], limits, 93)
    missing_keys = fan_limits(Path("/nonexistent/sv.conf"))
    s8_ok = (
        balanced_hot[0] is False
        and balanced_edge[0] is None
        and perf_hot[0] is False
        and battery_hot[0] is False
        and battery_edge[0] is None
        and saver_edge[0] is None
        and old_row_hot[0] is False
        and missing_keys["target"] == 34
        and missing_keys["balanced"] == 34
        and missing_keys["performance"] == 34
        and action_line(limits, {"tier": "balanced", "on_ac": True}) == 33
        and action_line(limits, {"tier": "balanced", "on_ac": False}) == 35
        and action_line(limits, {}) == 35
    )
    tri_ok = (
        idle[0] is None
        and skin_edge[0] is None
        and die_edge[0] is None
        and skin_hot[0] is False
        and die_hot[0] is False
        and moved[0] is True
        and sat[0] is True
        and over_hot[0] is False
        and over_cool[0] is None
        and manual[0] is None
        and released[0] is False
        and released_idle[0] is None
        and released_moved[0] is True
        and ec_hot[0] is False
        and released_override[0] is None
        and released_mixed[0] is False
        and mixed_hot[0] is False
        and mixed_sat[0] is True
    )

    # Round 26 S15: ownership and N1 checks must FAIL on planted bad rows.
    planted_manual = [
        {"fan_source": "manual", "claim": "auto:quiet"},
    ]
    planted_zero = [
        {"fan_source": "manual", "claim": "override:0"},
    ]
    planted_continuous = [
        {"fan_source": "continuous", "claim": "auto:cool"},
    ]
    good_rows = [{"fan_source": "continuous", "claim": "override:35"}]
    manual_auto, manual_zero, cont_bad = ownership_conflicts(planted_manual)
    _, zero, _ = ownership_conflicts(planted_zero)
    _, _, cont_bad2 = ownership_conflicts(planted_continuous)
    good_auto, good_zero, good_cont = ownership_conflicts(good_rows)
    ownership_ok = (
        len(manual_auto) == 1
        and not manual_zero
        and len(cont_bad) == 0
        and len(zero) == 1
        and len(cont_bad2) == 1
        and not good_auto
        and not good_zero
        and not good_cont
        and ownership_verdict(manual_auto, manual_zero, cont_bad) is None
        and ownership_verdict([], zero, []) is False
        and ownership_verdict(good_auto, good_zero, good_cont) is True
    )
    fp_ok = (
        manual_log_false_positive(0, 0) is True
        and manual_log_false_positive(3, 0) is False
        and manual_log_false_positive(3, 2) is None
    )

    all_ok = ok and window_ok and tri_ok and ownership_ok and fp_ok and s8_ok
    label_ok = (
        verdict_label(["PASS", "PASS"]) == "PASS"
        and verdict_label(["PASS", "NOT EXERCISED"]) == "INCONCLUSIVE"
        and verdict_label(["NOT EXERCISED", "FAIL"]) == "FAIL"
    )
    all_ok = all_ok and label_ok
    print(
        f"soak-verdict self-test: {'PASS' if all_ok else 'FAIL'} "
        f"(rows={len(rows)} malformed={malformed} window_rows={len(picked)} "
        f"idle={idle[0]} skin_edge={skin_edge[0]} die_edge={die_edge[0]} "
        f"skin_hot={skin_hot[0]} die_hot={die_hot[0]} moved={moved[0]} "
        f"sat={sat[0]} over_hot={over_hot[0]} over_cool={over_cool[0]} "
        f"ownership={ownership_ok} manual_fp={fp_ok} "
        f"manual={manual[0]} released={released[0]} released_idle={released_idle[0]} "
        f"released_moved={released_moved[0]} ec_hot={ec_hot[0]} "
        f"released_override={released_override[0]} released_mixed={released_mixed[0]} "
        f"mixed_hot={mixed_hot[0]} mixed_sat={mixed_sat[0]} s8={s8_ok} "
        f"balanced_hot={balanced_hot[0]} battery_hot={battery_hot[0]} "
        f"perf_hot={perf_hot[0]})"
    )
    return 0 if all_ok else 1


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
    checks: list[tuple[str, str, str]] = []

    def check(label: str, ok: bool | None, detail: str = "") -> None:
        status = "PASS" if ok is True else ("NOT EXERCISED" if ok is None else "FAIL")
        checks.append((label, status, detail))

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

    claims = {
        str(claim)
        for claim in (r.get("claim") for r in rows)
        if isinstance(claim, str) and claim
    }
    # TASKS S2/R1/R2: judge every source/claim segment, not the whole window as one claim
    # set. A manual override is excluded; released/ec is idle; continuous uses fan rules;
    # legacy auto/override runs use the curve/fan rules by prefix.
    limits = fan_limits()
    # The governor HOLDS while the die error is inside the dead band: the first value that is
    # not a HOLD is die_target + deadband * die_scale (94 with the shipped 88/1/5), not 86.
    die_near = limits["die_target"] + limits["deadband"] * limits["die_scale"]
    claim_ok, claim_detail = window_verdict(rows, limits, die_near)
    check(
        "the governor moved the curve/fan when called upon",
        claim_ok,
        claim_detail,
    )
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

    manual_auto, manual_zero, continuous_bad = ownership_conflicts(rows)
    check(
        "fan source and claim agree",
        ownership_verdict(manual_auto, manual_zero, continuous_bad),
        f"{len(manual_auto)} manual+auto (unknown), {len(manual_zero)} manual+override:0, "
        f"{len(continuous_bad)} continuous without override",
    )

    manual_rows = sum(1 for r in rows if r.get("fan_source") == "manual")
    fp_lines = manual_override_lines(local_arg(first), local_arg(last))
    check(
        "no false 'manual override' while nobody owned the fan",
        manual_log_false_positive(fp_lines, manual_rows),
        f"{fp_lines} log line(s), {manual_rows} manual row(s)",
    )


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
    # TASKS S8 (F4): say the LIMIT out loud instead of hiding it behind the thresholds. A duty
    # held for less than a sampling interval is invisible here, so "stuck" means "not seen to
    # move at 5-min resolution", not "never moved".
    tiers = sorted({str(r.get("tier")) for r in rows if r.get("tier")})
    print(
        "action lines: "
        + ", ".join(
            f"{name}={action_line(limits, sample)}C"
            for name, sample in (
                ("battery/power-saver", {"on_ac": False}),
                ("balanced", {"tier": "balanced", "on_ac": True}),
                ("performance", {"tier": "performance", "on_ac": True}),
            )
        )
        + f"  (tiers seen: {', '.join(tiers) if tiers else 'none recorded'})"
    )
    print(
        "note: the fan-duty 'stuck' judgement is limited by the 5-min sampling resolution"
        " (a shorter hold is invisible here); the thresholds are unchanged."
    )
    print()
    for label, status, detail in checks:
        print(f"  {status}  {label}{'  -- ' + detail if detail else ''}")
    failures = [c for c in checks if c[1] == "FAIL"]
    not_exercised = [c for c in checks if c[1] == "NOT EXERCISED"]
    verdict = verdict_label([c[1] for c in checks])
    passed = len(checks) - len(failures) - len(not_exercised)
    print()
    print(
        f"SOAK VERDICT: {verdict} ({passed} pass, {len(failures)} fail, "
        f"{len(not_exercised)} not exercised)"
    )
    return 0 if verdict == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())

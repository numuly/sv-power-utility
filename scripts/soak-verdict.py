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
import os
import select
import statistics
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

# TASKS r118 T196: one vocabulary for both soak tools; the installed copies sit side by side
# in /usr/local/bin (`sv-soak-*` and `soak_common.py`).
sys.path.insert(0, str(Path(__file__).resolve().parent))
from soak_common import (  # noqa: E402
    CLAIM_AUTO,
    CLAIM_PREFIXES,
    claim_in_vocabulary,
    evidence_dir,
)

EVID = evidence_dir()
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


def journal_first_entry(sv_unit: bool = False) -> datetime | None:
    """The earliest RETAINED journal entry as a UTC instant, or None if unmeasurable.

    `sv_unit=True` asks for the `sv.service` domain (`--system -u sv.service`), otherwise the
    whole system domain. The two are measured SEPARATELY (TASKS r229 S2b): the post-hoc checks
    that use them read different journal queries, so a shared answer can PASS on coverage that
    the other domain does not have. A failed read is None -- never "the window start".
    """
    # `journalctl --reverse -n 1` gives the NEWEST entry (the -n tail is taken first, then
    # reversed), so do NOT use it here. Stream the journal in its default oldest-first order
    # and read ONE line, then stop: a 50 MB journal must not be buffered into memory.
    cmd = ["journalctl", "--system", "--no-pager"]
    if sv_unit:
        cmd += ["-u", "sv.service"]
    cmd += ["-o", "json", "--output-fields=__REALTIME_TIMESTAMP"]
    try:
        with subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
        ) as proc:
            ready = (
                select.select([proc.stdout], [], [], 20)[0]
                if proc.stdout is not None
                else []
            )
            line = proc.stdout.readline() if ready and proc.stdout else ""
            try:
                proc.terminate()
            except ProcessLookupError:
                pass
            proc.wait(timeout=5)
    except (OSError, subprocess.SubprocessError):
        return None
    if not line.strip():
        return None
    try:
        raw = json.loads(line).get("__REALTIME_TIMESTAMP")
        return datetime.fromtimestamp(int(raw) / 1_000_000, tz=timezone.utc)
    except (ValueError, TypeError, json.JSONDecodeError):
        return None


def journal_coverage(
    since: datetime,
    until: datetime | None = None,
    sv_unit: bool = False,
) -> tuple[bool, str]:
    """Whether one journal DOMAIN reaches back to `--since` (TASKS r228 S2 / r229 S2b).

    The verdict reads the journal AFTER the fact for manual-override lines (`-u sv.service`)
    and suspends (`--system`). Each domain must cover the window on its own; otherwise the
    corresponding count reads 0 for a check that was never measured. A failing domain is
    FAIL / NOT MEASURED and the detail names its own missing interval.
    """
    domain = "sv.service" if sv_unit else "system"
    if since.tzinfo is None:
        since = since.astimezone()
    if until is not None and until.tzinfo is None:
        until = until.astimezone()
    first = journal_first_entry(sv_unit)
    if first is None:
        return (
            False,
            f"{domain} journal start NOT MEASURED (journalctl could not report its earliest "
            "entry): manual-override and suspend checks cannot PASS",
        )
    if until is not None and until < since:
        return False, f"declared window ends before it starts ({since.isoformat()} .. {until.isoformat()})"
    if first <= since:
        return True, (
            f"{domain} journal starts {first.isoformat()} (<= --since {since.isoformat()}): "
            "its post-hoc journal checks can be measured"
        )
    end = until or datetime.now(tz=timezone.utc)
    if first > end:
        missing_h = (end - since).total_seconds() / 3600
    else:
        missing_h = (first - since).total_seconds() / 3600
    return (
        False,
        f"{domain} journal starts {first.isoformat()} AFTER --since {since.isoformat()}: "
        f"{missing_h:.2f} h of the window is NOT in the {domain} journal; "
        f"{'manual-override' if sv_unit else 'suspend'} check is NOT MEASURED (FAIL)",
    )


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
    # TASKS r119 T208: `released`/`ec` + a POSITIVE override is the same contradiction the
    # segment judge already reports; the summary check used to PASS it. `override:0` is the
    # normal released shape and stays clean.
    released_override = [
        r
        for r in rows
        if r.get("fan_source") in ("released", "ec")
        and str(r.get("claim", "")).startswith("override:")
        and str(r.get("claim")) != "override:0"
    ]
    return manual_auto, manual_zero, continuous_bad, released_override


def ownership_verdict(
    manual_auto: list[dict],
    manual_zero: list[dict],
    continuous_bad: list[dict],
    released_override: list[dict] | tuple = (),
) -> bool | None:
    """PASS / FAIL / unknown (`None`) for the source-vs-claim check (round 27 S9)."""
    if manual_zero or continuous_bad:
        return False
    if manual_auto or released_override:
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


def fan_duty_change_times(since: str, until: str | None = None) -> list[datetime]:
    """When the GOVERNOR moved the continuous fan duty, from the journal (TASKS r237 S2).

    The soak sampler sees one claim per 5 min, so a PI ramp between two samples looks like a
    constant duty. The journal's `fan duty: X% -> Y%` lines are the evidence that the fan was
    actually being moved; a segment with a change inside it must not be judged "stuck".
    A failed journal read returns an empty list (the caller then judges as before).
    """
    cmd = ["journalctl", "-u", "sv.service", "--since", since, "--no-pager", "-o", "short-iso"]
    if until:
        cmd += ["--until", until]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return []
    if proc.returncode != 0:
        return []
    times: list[datetime] = []
    for line in proc.stdout.splitlines():
        if "fan duty:" not in line:
            continue
        stamp = line.split(" ", 2)[0]
        try:
            times.append(datetime.fromisoformat(stamp))
        except ValueError:
            continue
    times.sort()
    return times


def _duty_ramping(segment: dict, duty_changes: list[datetime], tick_s: float = 5.0) -> bool:
    """Whether the journal moved the duty INSIDE a multi-row segment (TASKS r238 S1).

    The change that ENTERS the segment happened before its first sample and is not a ramp: it
    is how the segment began. Only changes after `first + one tick` and up to `last` count.
    A single-sample segment cannot prove a hold at all, so it is never "stuck" (the caller
    returns NOT EXERCISED before asking).
    """
    if not duty_changes:
        return False
    stamps: list[datetime] = []
    for sample in segment["samples"]:
        try:
            stamps.append(datetime.fromisoformat(sample["row"]["at"]))
        except (KeyError, ValueError):
            continue
    if len(stamps) < 2:
        return False
    lo = min(stamps) + timedelta(seconds=tick_s)
    hi = max(stamps)
    return any(lo <= at <= hi for at in duty_changes)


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
    claim = row.get("claim")
    if isinstance(claim, str) and claim == CLAIM_AUTO:
        # Observed::Unknown: nothing was claimed (executor mid-startup, partial write), so
        # there is no duty and no curve to judge (TASKS r118 T196).
        return "unknown", True
    source = row.get("fan_source")
    if isinstance(source, str) and source in ("continuous", "manual", "released", "ec"):
        return source, False
    if isinstance(claim, str) and claim.startswith("override:"):
        return "continuous", True
    if isinstance(claim, str) and claim.startswith("auto:"):
        return "ec", True
    return "unknown", True


def _sample(row: dict) -> dict:
    """One row as a judging sample: its own skin/die/power and its own config."""
    temps = row.get("temps_c") or {}
    skins = [
        float(value)
        for value in (temps.get("skin1"), temps.get("skin2"))
        if value is not None
    ]
    die = row.get("die_c")
    return {
        "skin": max(skins) if skins else None,
        "die": float(die) if die is not None else None,
        "power": row.get("power_w"),
        "row": row,
    }


def fan_line(row: dict) -> int | None:
    """The continuous fan's action line from the ROW's own config, `None` when it has none.

    TASKS r118 T195: never `today's` `/etc/sv.conf`. A row from before r118 carries no
    targets, so it cannot be judged and says so (`NOT EXERCISED`) instead of being measured
    against constants that were not in force when it was sampled.
    """
    if "fan_target_c" not in row or "fan_deadband_c" not in row:
        return None
    if row.get("on_ac") is False:
        target = row["fan_target_c"]
    elif row.get("tier") == "balanced":
        target = row.get("fan_target_c_balanced")
    elif row.get("tier") == "performance":
        target = row.get("fan_target_c_performance")
    else:
        target = row["fan_target_c"]
    if target is None:
        return None
    return int(round(float(target) + float(row["fan_deadband_c"])))


def fan_die_line(row: dict) -> int | None:
    """The fan's die arm from the row's own config (`die_target + deadband * scale`)."""
    if not all(key in row for key in ("fan_die_target_c", "fan_die_scale", "fan_deadband_c")):
        return None
    target, scale, deadband = (
        float(row["fan_die_target_c"]),
        float(row["fan_die_scale"]),
        float(row["fan_deadband_c"]),
    )
    return int(round(target + deadband * scale))


def fan_load(row: dict, sample: dict) -> bool | None:
    """Is this row a LOAD tick, so a positive fan duty must follow? `None` = cannot tell.

    The same rule the governor's `gate_step` applies: `power >= fan_load_power_w`, or a skin
    that climbed past `fan_target_idle_c + 2`. A missing power reading falls back to the skin
    test; with neither, the row cannot answer.
    """
    power, load_w = sample["power"], row.get("fan_load_power_w")
    skin, idle_c = sample["skin"], row.get("fan_target_idle_c")
    high_power = power is not None and load_w is not None and power >= float(load_w)
    # TASKS r119 T206: the hot-skin arm is OR'ed with the power arm, exactly like the
    # governor's `gate_step`. It used to be an `elif`, so "low power but the skin is hot"
    # (power 3 W, skin 40 C) was judged Idle and a stuck fan was missed.
    hot_skin = skin is not None and idle_c is not None and skin > float(idle_c) + 2
    if power is not None and load_w is not None:
        return high_power or hot_skin
    if skin is not None and idle_c is not None:
        return hot_skin
    return None


def _segments(rows: list[dict]) -> list[dict]:
    """Split the window into consecutive source/claim-prefix runs (2026-11-07 R1).

    Each row contributes ONE sample carrying its own skin, die, power and config, so a skin
    can never be paired with another row's action line (TASKS r118 T194).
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
                "samples": [],
            }
            segments.append(current)
        current["claims"].append(claim)
        current["samples"].append(_sample(row))
    return segments


def _curve_status(segment: dict) -> tuple[bool | None, str]:
    """Judge a two-state curve claim (`auto:quiet` / `auto:cool`) by the RED LINE.

    TASKS r118 T194: the curve's line is the skin gate (`skin_gate_c`, 42 C) and the die reflex
    (`die_reflex_c`, 92 C), NOT the continuous fan's target. `auto:cool` is the cooling curve:
    it cannot be a fault. `auto:quiet` is a fault only when a row OF THE SAME SEGMENT crossed
    the red line -- an idle machine at 30-34 C is exactly what `auto:quiet` is for.
    """
    values = sorted(set(segment["claims"]))
    if len(values) > 1:
        return True, f"curve moved: {values}"
    claim = values[0]
    curve = claim.split(":", 1)[1] if ":" in claim else ""

    judged = 0
    crossings: list[str] = []
    for sample in segment["samples"]:
        row = sample["row"]
        gate, reflex = row.get("skin_gate_c"), row.get("die_reflex_c")
        if gate is None and reflex is None:
            continue
        judged += 1
        if gate is not None and sample["skin"] is not None and sample["skin"] >= float(gate):
            crossings.append(f"skin {sample['skin']:g} >= {gate}")
        if reflex is not None and sample["die"] is not None and sample["die"] >= float(reflex):
            crossings.append(f"die {sample['die']:g} >= {reflex}")
    if not judged:
        return None, (
            "curve row carries no skin_gate_c/die_reflex_c (pre-r118): NOT EXERCISED"
        )
    # TASKS r119 T206: the three states, in this order. A single curve that never crossed the
    # red line was NOT EXERCISED -- calling it PASS made an idle window (skin 32 C, one
    # `auto:quiet` forever) read as "the governor moved the curve when called upon", which is
    # exactly what the old "never called upon" meant. A crossing is the call: `quiet` there is
    # a fault, `cool` is the correct answer.
    if crossings:
        if curve == "quiet":
            return (
                False,
                f"stuck curve: {claim} while the red line was crossed "
                f"({crossings[0]}; {len(crossings)} crossing(s))",
            )
        return (
            True,
            f"curve {claim} answered the red line ({crossings[0]}; "
            f"{len(crossings)} crossing(s))",
        )
    skins = [sample["skin"] for sample in segment["samples"] if sample["skin"] is not None]
    dies = [sample["die"] for sample in segment["samples"] if sample["die"] is not None]
    return (
        None,
        f"curve {claim} never crossed the red line and did not move "
        f"(skin peak {max(skins) if skins else '-'}, die peak {max(dies) if dies else '-'}): "
        "NOT EXERCISED",
    )


def _fan_status(
    segment: dict, duty_changes: list[datetime] | None = None
) -> tuple[bool | None, str]:
    """Judge a continuous-fan claim (`override:<n>`) by the fan action line, on LOAD only.

    TASKS r118 T194: duty 0 at idle is the CORRECT answer, so an Idle-gated segment is
    `NOT EXERCISED`, never a FAIL. Each row is compared with its own line (its own tier/AC
    target + dead band) and its own power gate; a pre-r118 row has neither and cannot be
    judged.
    """
    values = sorted(set(segment["claims"]))
    if len(values) > 1:
        return True, f"fan duty moved: {values}"
    claim = values[0]
    try:
        duty = int(claim.split(":", 1)[1])
    except (IndexError, ValueError):
        return None, f"{claim}: not a duty, not judged"
    if duty >= 100:
        return True, f"saturated at {duty}% (fan already at max)"
    # TASKS r238 S1: one 5 min sample cannot distinguish "held" from "moving"; a stuck claim
    # must be seen on at least two consecutive samples before it can FAIL.
    if len(segment["samples"]) < 2:
        return None, f"single-sample segment (duty {duty}%): one sample cannot prove a hold"

    judged = 0
    on_load = False
    breaches: list[str] = []
    for sample in segment["samples"]:
        row = sample["row"]
        line = fan_line(row)
        if line is None:
            continue
        load = fan_load(row, sample)
        if load is None:
            continue
        judged += 1
        if not load:
            continue
        on_load = True
        if sample["skin"] is not None and sample["skin"] > line:
            breaches.append(f"skin {sample['skin']:g} > {line}")
        die_line = fan_die_line(row)
        if die_line is not None and sample["die"] is not None and sample["die"] > die_line:
            breaches.append(f"die {sample['die']:g} > {die_line}")
    if not judged:
        return None, (
            "no power/gate or action line in the rows (pre-r118): NOT EXERCISED"
        )
    if breaches:
        # TASKS r237 S2: the 5 min sample shows the claim at the instant, not the ramp. If the
        # journal moved the duty inside this segment, the constant claim is a sampling
        # artifact -- NOT JUDGED, and never a FAIL. A genuinely stuck fan has no change.
        if _duty_ramping(segment, duty_changes or []):
            return (
                None,
                f"duty {duty}% held at the samples but the journal moved the fan inside the "
                "segment: ramp artifact, not judged",
            )
        return (
            False,
            f"stuck fan: duty {duty}% while the load crossed the action line "
            f"({breaches[0]}; {len(breaches)} crossing(s))",
        )
    if not on_load:
        # TASKS r119 T206: say the DUTY, not a hard-coded "0 %/steady" -- a 50 % duty at Idle
        # is not "steady is correct", it is simply not judged here.
        return None, f"duty {duty}% at the Idle gate in every row: not judged"
    return None, f"fan steady at {duty}% on load; never crossed the action line"


def _segment_status(
    segment: dict, duty_changes: list[datetime] | None = None
) -> tuple[bool | None, str]:
    kind = segment["kind"]
    claims = segment["claims"]
    values = sorted(set(claims))
    if kind == "manual":
        return None, f"manual segment ({len(claims)} rows): user override, excluded"
    if kind == "unknown":
        return (
            None,
            f"unknown claim/source segment ({len(claims)} rows: {values}): not judged",
        )
    prefix = segment["key"][1]
    if prefix == "auto":
        # A released/ec source says only that the EC owns the fan; the curve choice it carries
        # is still the governor's and is judged as a curve (2026-11-07 H2).
        return _curve_status(segment)
    if kind in ("released", "ec"):
        # TASKS r228 S4: `override:0` is the NORMAL released shape -- the summary's
        # `ownership_conflicts` already treats it as clean. A one-row transition segment must
        # not be labelled "source and claim disagree"; mark it as an excluded transition row
        # instead. A POSITIVE override under `released`/`ec` is still a contradiction: report
        # it as unknown and judge nothing.
        if values == ["override:0"]:
            return (
                None,
                f"{kind} segment ({len(claims)} rows) carries ['override:0']: "
                "released/idle transition row, excluded from judgement",
            )
        return (
            None,
            f"{kind} segment ({len(claims)} rows) carries {values}: "
            "source and claim disagree, unknown",
        )
    return _fan_status(segment, duty_changes)


def window_verdict(
    rows: list[dict], duty_changes: list[datetime] | None = None
) -> tuple[bool | None, str]:
    """Judge every segment, not the whole window as one claim set (2026-11-07 R1/R2).

    Any FAIL wins; a PASS in any judged segment makes the window PASS (it was exercised and
    did not stick); otherwise it is NOT EXERCISED. Only explicit manual segments are excluded.
    A `released`/`ec` segment still judges its `auto:*` curve claims (H2), while a positive
    override under those sources is reported as an inconsistent/unknown segment.
    """
    segments = _segments(rows)
    if not segments:
        return None, "no claim samples"
    statuses: list[bool | None] = []
    details: list[str] = []
    manual_rows = 0
    for segment in segments:
        status, detail = _segment_status(segment, duty_changes)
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


def measured_zero(rows: list[dict], key: str) -> tuple[bool | None, str]:
    """`key` measured AND zero in every row (TASKS r118 T196).

    A row where the sampler could not read the journal carries `"error"`, not `0`: a failed
    measurement is NOT a clean one. A row without the key at all (a pre-r118 sampler) cannot
    answer either -- both are reported, never silently turned into PASS.
    """
    present = [row[key] for row in rows if key in row]
    if not present:
        return None, f"no row measured `{key}` (pre-r118 sampler?)"
    unmeasured = [value for value in present if not str(value).isdigit()]
    if unmeasured:
        return False, (
            f"{len(unmeasured)}/{len(present)} row(s) could NOT measure `{key}` "
            f"(got {unmeasured[0]!r}): not measured"
        )
    nonzero = [value for value in present if int(str(value)) != 0]
    if nonzero:
        return False, f"{len(nonzero)}/{len(present)} row(s) counted `{key}` = {nonzero[0]}"
    return True, f"{len(present)}/{len(rows)} rows measured 0"


def vr_domain_coverage(rows: list[dict], limit_c: float = 42.0) -> tuple[bool | None, str]:
    """How much of the window the VR vote was actually IN its validity domain (r235 review).

    `trust_lost=0` does not prove the VR path ran: above `VR_VALID_MAX_C` the vote is NOT
    JUDGED. Report the valid/out-of-domain split (counts, fraction, the longest out-of-domain
    run) so a window that is always above the limit cannot read as a full PASS.
    """
    samples: list[tuple[datetime, float]] = []
    for row in rows:
        temps = row.get("temps_c") or {}
        value = temps.get("vr")
        if isinstance(value, (int, float)):
            try:
                samples.append((datetime.fromisoformat(row["at"]), float(value)))
            except (KeyError, ValueError):
                continue
    if not samples:
        return None, "no VR samples in the window (pre-r235 sampler?)"
    out = [(at, v) for at, v in samples if v > limit_c]
    valid = len(samples) - len(out)
    fraction = valid / len(samples)
    # Longest consecutive out-of-domain run, in minutes (rows are ~5 min apart).
    longest = 0.0
    run_start: datetime | None = None
    for at, v in samples:
        if v > limit_c:
            run_start = run_start or at
            longest = max(longest, (at - run_start).total_seconds() / 60)
        else:
            run_start = None
    detail = (
        f"valid(<= {limit_c:g}C) {valid}/{len(samples)} ({fraction:.0%}), "
        f"out {len(out)}, longest out run {longest:.0f} min"
    )
    # 20 % is a floor for "the path ran often enough to say something", not a thermal target.
    return (fraction >= 0.20), detail


def die_vote_coverage(rows: list[dict]) -> tuple[bool | None, str]:
    """Did the die-envelope vote actually RUN inside the window (TASKS r237 S1)?

    Uses the governor's cumulative `(eligible, skipped, judged)` counters recorded per row and
    takes the window DELTA (last - first). Coverage is `judged / (judged + skipped)`; a window
    where the die was almost always non-steady is NOT EXERCISED, never PASS. Missing fields
    (an old sampler) are NOT EXERCISED too.
    """
    def counters(row: dict) -> tuple[int, int, int] | None:
        vals = [row.get(k) for k in ("die_vote_eligible", "die_vote_skipped", "die_vote_judged")]
        if any(not isinstance(v, int) for v in vals):
            return None
        return (vals[0], vals[1], vals[2])

    first: tuple[int, int, int] | None = None
    last: tuple[int, int, int] | None = None
    for row in rows:
        now = counters(row)
        if now is None:
            continue
        if first is None:
            first = now
        last = now
    if first is None or last is None:
        return None, "no die-vote counters in the window (pre-r237 sampler?)"
    eligible = max(0, last[0] - first[0])
    skipped = max(0, last[1] - first[1])
    judged = max(0, last[2] - first[2])
    total = skipped + judged
    if total == 0:
        return None, f"eligible {eligible} but judged+skipped = 0: nothing to measure"
    fraction = judged / total
    detail = (
        f"judged {judged}/{total} ({fraction:.0%}), skipped {skipped}, "
        f"eligible ticks in window {eligible}"
    )
    # 20 % is the same floor as the VR check: "the path ran often enough to say something".
    return (fraction >= 0.20), detail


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
    """Regression self-test: the judging rules, on synthetic rows (no machine needed).

    Every row carries its OWN config (`fan_target_c`, `skin_gate_c`, ...) because the verdict
    must judge a row by the constants in force when it was sampled (TASKS r118 T195).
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

    # The shipped config as a row writes it (battery/power-saver 34, AC balanced/perf 28,
    # dead band 1 => AC lines 29, battery line 35; curve red line 42 / die reflex 92).
    cfg = {
        "fan_target_c": 34,
        "fan_target_c_balanced": 28,
        "fan_target_c_performance": 28,
        "fan_target_idle_c": 34,
        "fan_idle_power_w": 7,
        "fan_load_power_w": 10,
        "fan_deadband_c": 1,
        "fan_die_target_c": 88,
        "fan_die_scale": 5,
        "skin_gate_c": 42,
        "die_reflex_c": 92,
    }

    def row(
        claim,
        skin,
        die,
        source=None,
        skin2=None,
        tier="balanced",
        on_ac=True,
        power=12.0,
        **extra,
    ):
        sample = {
            "at": "2026-01-01T00:00:00+00:00",
            "claim": claim,
            "temps_c": {"skin1": skin, "skin2": skin if skin2 is None else skin2},
            "die_c": die,
            "fan_source": source,
            "tier": tier,
            "on_ac": on_ac,
            "power_w": power,
            "auto_load": power,
        }
        sample.update(cfg)
        sample.update(extra)
        return sample

    # TASKS r118 T194, case A (the pairing bug): eight calm rows and a LAST row whose skin2
    # crosses the continuous-fan line (29) under Load. The old `zip(skins, lines)` compared
    # that skin against an earlier row's line and printed "never called upon".
    case_a = window_verdict(
        [row("override:0", 26, 60, "continuous", power=3.0) for _ in range(8)]
        + [row("override:0", 26, 60, "continuous", skin2=40, power=12.0)]
    )
    # The same shape as a CURVE: 43 crosses the skin gate (42).
    case_a_curve = window_verdict(
        [row("auto:quiet", 26, 60) for _ in range(8)]
        + [row("auto:quiet", 26, 60, skin2=43)]
    )
    # TASKS r118 T194, case B: a battery row (its own line 35) and an AC row (line 29) used to
    # be cross-paired into a false FAIL. Neither crosses its own line, and both are Idle by
    # the skin gate, so the window is NOT EXERCISED -- never FAIL.
    case_b = window_verdict(
        [
            row("override:0", 30, 60, "continuous", on_ac=False, tier="performance"),
            row("override:0", 28, 60, "continuous", on_ac=True),
        ]
    )
    # Idle at 30 C with duty 0 is CORRECT, not a FAIL.
    idle30 = window_verdict([row("override:0", 30, 60, "continuous", power=3.0)])
    # The curve is judged by its own red line, in THREE states (TASKS r119 T206): 43 >= 42 is a
    # fault for `quiet`; below the line NOTHING happened, so it is NOT EXERCISED (not PASS).
    curve43 = window_verdict([row("auto:quiet", 43, 60)])
    curve41 = window_verdict([row("auto:quiet", 41.9, 60)])
    # `auto:cool` crossing the line is the correct answer; below it, nothing happened.
    curve_cool = window_verdict([row("auto:cool", 50, 60)])
    curve_cool_31 = window_verdict([row("auto:cool", 31, 60)])
    # TASKS r119 T206: low power + HOT skin is the governor's Load gate (skin > idle + 2).
    # A zero/steady duty there is a stuck fan, not an idle one.
    # TASKS r238 S1: a stuck judgement needs >= 2 consecutive samples.
    hot_low_power_duty0 = window_verdict(
        [row("override:0", 40, 60, "continuous", power=3.0) for _ in range(2)]
    )
    hot_low_power_duty50 = window_verdict(
        [row("override:50", 40, 60, "continuous", power=3.0) for _ in range(2)]
    )
    # A pre-r118 row (no in-row targets/gate/power) cannot be judged at all.
    legacy_row = {
        key: value
        for key, value in row("override:0", 40, 60, "continuous").items()
        if key not in {*cfg, "power_w", "auto_load"}
    }
    legacy = window_verdict([legacy_row])
    # A MOVE is still a PASS, on both claim kinds.
    moved = window_verdict([row("auto:quiet", 31, 37), row("auto:cool", 31, 37)])
    fan_moved = window_verdict(
        [row("override:20", 31, 37, "continuous"), row("override:30", 31, 37, "continuous")]
    )
    sat = window_verdict([row("override:100", 36, 60, "continuous")])
    over_hot = window_verdict(
        [row("override:50", 36, 60, "continuous") for _ in range(2)]
    )
    over_cool = window_verdict([row("override:50", 31, 37, "continuous", power=3.0)])
    manual = window_verdict([row("override:50", 36, 60, "manual")])
    # H2: a released/ec segment still carries the governor's curve choice.
    released = window_verdict([row("auto:quiet", 43, 60, "released")])
    released_idle = window_verdict([row("auto:quiet", 31, 37, "released")])
    released_moved = window_verdict(
        [row("auto:quiet", 31, 37, "released"), row("auto:cool", 31, 37, "released")]
    )
    ec_hot = window_verdict([row("auto:quiet", 43, 60, "ec")])
    released_override = window_verdict([row("override:50", 36, 60, "released")])
    # TASKS r228 S4: `released` + `override:0` is the normal release transition, not a
    # source/claim disagreement. It is excluded from judgement, consistently with the
    # summary's ownership_conflicts; a positive override stays unknown (case above).
    released_zero = window_verdict([row("override:0", 30, 60, "released", power=3.0)])
    released_transition = "transition row" in released_zero[1]
    released_mixed = window_verdict(
        [
            row("auto:quiet", 43, 60, "released"),
            row("override:50", 36, 60, "released"),
        ]
    )
    # R1: a single calm auto tick must not blanket-PASS a stuck override run.
    mixed_hot = window_verdict(
        [
            row("auto:quiet", 31, 37),
            row("override:50", 36, 60, "continuous"),
            row("override:50", 36, 60, "continuous"),
        ]
    )
    mixed_sat = window_verdict(
        [
            row("auto:quiet", 31, 37),
            row("override:100", 36, 60, "continuous"),
        ]
    )
    # TASKS r118 T196: a bare `auto` claim is Observed::Unknown -- not a continuous fan, not a
    # curve, and legal vocabulary; it must not FAIL.
    bare_auto = window_verdict([row("auto", 40, 60, "continuous")])
    bare_auto_kind = _row_kind({"claim": "auto"})[0]

    tri_ok = (
        case_a[0] is False
        and case_a_curve[0] is False
        and case_b[0] is None
        and idle30[0] is None
        and curve43[0] is False
        and curve41[0] is None
        and curve_cool[0] is True
        and curve_cool_31[0] is None
        and hot_low_power_duty0[0] is False
        and hot_low_power_duty50[0] is False
        and legacy[0] is None
        and moved[0] is True
        and fan_moved[0] is True
        and sat[0] is True
        and over_hot[0] is False
        and over_cool[0] is None
        and manual[0] is None
        and released[0] is False
        and released_idle[0] is None
        and released_moved[0] is True
        and ec_hot[0] is False
        and released_override[0] is None
        and released_zero[0] is None
        and released_transition
        and released_mixed[0] is False
        and mixed_hot[0] is False
        and mixed_sat[0] is True
        and bare_auto[0] is None
        and bare_auto_kind == "unknown"
        and claim_in_vocabulary("auto")
        and claim_in_vocabulary("auto:quiet")
        and claim_in_vocabulary("override:35")
        and not claim_in_vocabulary("manual:60")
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
    # TASKS r119 T208: released/ec + a POSITIVE override is a contradiction, not a PASS.
    planted_released = [{"fan_source": "released", "claim": "override:50"}]
    planted_released_zero = [{"fan_source": "released", "claim": "override:0"}]
    manual_auto, manual_zero, cont_bad, rel_bad = ownership_conflicts(planted_manual)
    _, zero, _, _ = ownership_conflicts(planted_zero)
    _, _, cont_bad2, _ = ownership_conflicts(planted_continuous)
    good_auto, good_zero, good_cont, good_rel = ownership_conflicts(good_rows)
    _, _, _, rel_bad2 = ownership_conflicts(planted_released)
    _, _, _, rel_zero = ownership_conflicts(planted_released_zero)
    ownership_ok = (
        len(manual_auto) == 1
        and not manual_zero
        and len(cont_bad) == 0
        and len(zero) == 1
        and len(cont_bad2) == 1
        and not good_auto
        and not good_zero
        and not good_cont
        and not good_rel
        and not rel_bad
        and len(rel_bad2) == 1
        and not rel_zero
        and ownership_verdict(manual_auto, manual_zero, cont_bad) is None
        and ownership_verdict([], zero, []) is False
        and ownership_verdict(good_auto, good_zero, good_cont, good_rel) is True
        and ownership_verdict([], [], [], rel_bad2) is None
    )
    fp_ok = (
        manual_log_false_positive(0, 0) is True
        and manual_log_false_positive(3, 0) is False
        and manual_log_false_positive(3, 2) is None
    )

    # TASKS r235 review: the VR coverage check must distinguish "never in validity" (NOT
    # EXERCISED, not PASS) from a mixed window.
    vr_hot = [
        {"at": f"2026-01-01T00:0{i}:00+00:00", "temps_c": {"vr": 50.0}} for i in range(5)
    ]
    vr_mixed = [
        {"at": f"2026-01-01T00:0{i}:00+00:00", "temps_c": {"vr": 30.0 if i % 2 else 50.0}}
        for i in range(10)
    ]
    vr_coverage_ok = (
        vr_domain_coverage([])[0] is None
        and vr_domain_coverage(vr_hot)[0] is False
        and vr_domain_coverage(vr_mixed)[0] is True
    )

    # TASKS r237 S2: a constant sampled claim over the action line is STUCK only when the
    # journal did not move the fan inside the segment. The same shape WITH a journal change is
    # a ramp artifact -> NOT JUDGED. Two consecutive rows behave the same way.
    ramp = row("override:15", 31, 60, "continuous", power=15.0, at="2026-01-01T00:10:00+00:00")
    ramp2 = row("override:15", 31, 60, "continuous", power=15.0, at="2026-01-01T00:15:00+00:00")
    change = [datetime.fromisoformat("2026-01-01T00:12:00+00:00")]
    ramp3 = row("override:15", 31, 60, "continuous", power=15.0, at="2026-01-01T00:20:00+00:00")
    ramp4 = row("override:15", 31, 60, "continuous", power=15.0, at="2026-01-01T00:25:00+00:00")
    # >= 15 min of an unchanged claim, no journal change -> a real stuck fan must FAIL.
    stuck_still = window_verdict([ramp, ramp2, ramp3, ramp4])
    # TASKS r238 S1: the ENTRY change (09:57, just before the first 10:00 sample) is not a
    # ramp; 15 min of an unchanged claim over the line is a real stuck fan.
    entry = [datetime.fromisoformat("2026-01-01T00:07:00+00:00")]
    stuck_entry = window_verdict([ramp, ramp2, ramp3, ramp4], entry)
    # ... while a change INSIDE the segment is a ramp and must not FAIL.
    inside = [datetime.fromisoformat("2026-01-01T00:17:00+00:00")]
    stuck_entry_and_inside = window_verdict([ramp, ramp2, ramp3, ramp4], entry + inside)
    # A single sample cannot prove a hold.
    stuck_one_row = window_verdict([ramp], inside)
    stuck_fan_v2_ok = (
        stuck_entry[0] is False
        and stuck_entry_and_inside[0] is None
        and stuck_one_row[0] is None
    )
    stuck_ramping = window_verdict([ramp, ramp2, ramp3, ramp4], change)
    stuck_fan_ok = stuck_still[0] is False and stuck_ramping[0] is None

    # TASKS r237 S1: the die coverage check must say NOT EXERCISED when the die path almost
    # never ran, PASS on a mixed window, and NOT EXERCISED without counters.
    die_rows = lambda seq: [
        {"at": f"2026-01-01T00:{i:02d}:00+00:00",
         "die_vote_eligible": e, "die_vote_skipped": sk, "die_vote_judged": j}
        for i, (e, sk, j) in enumerate(seq)
    ]
    die_skip_all = die_vote_coverage(die_rows([(0, 0, 0), (100, 99, 1)]))
    die_mixed = die_vote_coverage(die_rows([(0, 0, 0), (100, 40, 60)]))
    die_missing = die_vote_coverage([{"at": "2026-01-01T00:00:00+00:00"}])
    die_coverage_ok = (
        die_skip_all[0] is False
        and die_mixed[0] is True
        and die_missing[0] is None
    )

    # TASKS r228 S2: journal coverage guard, with a stub `journalctl` (no machine journal
    # needed). A journal that starts AFTER --since must be FAIL / NOT MEASURED, not a blind
    # PASS; a journalctl that cannot answer is NOT MEASURED too.
    import stat

    jsince = datetime.fromisoformat("2026-01-01T00:00:00+00:00")

    def with_stub_journal(system_us: str | None, sv_us: str | None, fn):
        tmp = Path(tempfile.mkdtemp())
        bindir = tmp / "bin"
        bindir.mkdir()
        script = bindir / "journalctl"
        body = ["#!/usr/bin/env python3", "import sys"]
        for arg, marker, us in (("-u", '"-u" in sys.argv', sv_us),
                                ("system", '"-u" not in sys.argv', system_us)):
            if us is None:
                body.append(f"if {marker}: sys.exit(1)")
            else:
                payload = json.dumps({"__REALTIME_TIMESTAMP": us})
                body.append(f"if {marker}: print(" + repr(payload) + ")")
        script.write_text("\n".join(body) + "\n")
        script.chmod(stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
        old_path = os.environ.get("PATH", "")
        os.environ["PATH"] = f"{bindir}{os.pathsep}{old_path}"
        try:
            return fn()
        finally:
            os.environ["PATH"] = old_path
            script.unlink()
            bindir.rmdir()
            tmp.rmdir()

    early_us = str(int((jsince.timestamp() - 3600) * 1_000_000))
    late_us = str(int((jsince.timestamp() + 3600) * 1_000_000))
    early = with_stub_journal(early_us, early_us, lambda: journal_coverage(jsince, None))
    late = with_stub_journal(late_us, late_us, lambda: journal_coverage(jsince, None))
    unmeasurable = with_stub_journal(None, None, lambda: journal_coverage(jsince, None))
    # TASKS r229 S2b: system covered but sv.service NOT -- the manual-override check must be
    # NOT MEASURED even though a shared-domain guard would have PASSed it. A failed sv query
    # is NOT MEASURED too.
    split = with_stub_journal(
        early_us, late_us, lambda: journal_coverage(jsince, None, sv_unit=True)
    )
    sv_failed = with_stub_journal(
        early_us, None, lambda: journal_coverage(jsince, None, sv_unit=True)
    )
    sv_early = with_stub_journal(
        early_us, early_us, lambda: journal_coverage(jsince, None, sv_unit=True)
    )
    journal_ok = (
        early[0] is True
        and late[0] is False
        and "NOT MEASURED" in late[1]
        and "1.00 h" in late[1]
        and unmeasurable[0] is False
        and "NOT MEASURED" in unmeasurable[1]
        and split[0] is False
        and "sv.service" in split[1]
        and "NOT MEASURED" in split[1]
        and "1.00 h" in split[1]
        and sv_failed[0] is False
        and "sv.service" in sv_failed[1]
        and "NOT MEASURED" in sv_failed[1]
        and sv_early[0] is True
    )

    # TASKS r118 T195: the action line comes from the ROW, not from `/etc/sv.conf` at verdict
    # time. The same window is judged identically whether today's config says 34 or 28.
    row34 = row(
        "override:0", 35, 60, "continuous", power=3.0, tier="power-saver", fan_target_c=34
    )
    row28 = row(
        "override:0", 35, 60, "continuous", power=3.0, tier="power-saver", fan_target_c=28
    )
    row_limits_ok = (
        fan_line(row34) == 35
        and fan_line(row28) == 29
        and fan_line({"fan_target_c": 34}) is None
        and fan_line(legacy_row) is None
    )

    all_ok = (
        ok
        and window_ok
        and tri_ok
        and ownership_ok
        and fp_ok
        and journal_ok
        and vr_coverage_ok
        and die_coverage_ok
        and stuck_fan_ok
        and stuck_fan_v2_ok
        and row_limits_ok
    )
    label_ok = (
        verdict_label(["PASS", "PASS"]) == "PASS"
        and verdict_label(["PASS", "NOT EXERCISED"]) == "INCONCLUSIVE"
        and verdict_label(["NOT EXERCISED", "FAIL"]) == "FAIL"
    )
    all_ok = all_ok and label_ok
    print(
        f"soak-verdict self-test: {'PASS' if all_ok else 'FAIL'} "
        f"(rows={len(rows)} malformed={malformed} window_rows={len(picked)} "
        f"A={case_a[0]} A_curve={case_a_curve[0]} B={case_b[0]} idle30={idle30[0]} "
        f"curve43={curve43[0]} curve41={curve41[0]} cool={curve_cool[0]} "
        f"curve_cool_31={curve_cool_31[0]} "
        f"hot_low_power_duty0={hot_low_power_duty0[0]} "
        f"hot_low_power_duty50={hot_low_power_duty50[0]} "
        f"legacy={legacy[0]} moved={moved[0]} fan_moved={fan_moved[0]} sat={sat[0]} "
        f"over_hot={over_hot[0]} over_cool={over_cool[0]} manual={manual[0]} "
        f"released={released[0]} released_idle={released_idle[0]} "
        f"released_moved={released_moved[0]} ec_hot={ec_hot[0]} "
        f"released_override={released_override[0]} released_zero={released_zero[0]} "
        f"released_transition={released_transition} released_mixed={released_mixed[0]} "
        f"mixed_hot={mixed_hot[0]} mixed_sat={mixed_sat[0]} bare_auto={bare_auto[0]} "
        f"ownership={ownership_ok} manual_fp={fp_ok} journal={journal_ok} "
        f"vr_coverage={vr_coverage_ok} die_coverage={die_coverage_ok} "
        f"stuck_fan={stuck_fan_ok} stuck_fan_v2={stuck_fan_v2_ok} "
        f"row_limits={row_limits_ok})"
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
    # journalctl interprets its arguments as LOCAL time; the rows carry UTC. One helper for
    # every journal query in this run (TASKS r237 S2 needs it before the claim judgement too).
    def local_arg(stamp: str) -> str:
        try:
            return datetime.fromisoformat(stamp).astimezone().strftime("%Y-%m-%d %H:%M:%S")
        except ValueError:
            return stamp.replace("T", " ")[:19]

    span_h = (datetime.fromisoformat(last) - datetime.fromisoformat(first)).total_seconds() / 3600
    checks: list[tuple[str, str, str]] = []

    def check(label: str, ok: bool | None, detail: str = "") -> None:
        status = "PASS" if ok is True else ("NOT EXERCISED" if ok is None else "FAIL")
        checks.append((label, status, detail))

    # TASKS r228 S2 / r229 S2b: measure coverage in EACH domain the post-hoc checks use.
    # A vacuumed journal makes those counts read 0; without this guard they PASS a check that
    # was never measured. The sv.service and system domains have different first entries.
    system_ok, system_detail = journal_coverage(since, until, sv_unit=False)
    sv_ok, sv_detail = journal_coverage(since, until, sv_unit=True)
    check("journal covers the window start (system)", system_ok, system_detail)
    check("journal covers the window start (sv.service)", sv_ok, sv_detail)

    check(f"soak length >= {args.min_hours:g} h", span_h >= args.min_hours, f"{span_h:.2f} h")
    check("every sample reached the executor",
          all(r.get("reachable") for r in rows),
          f"{sum(1 for r in rows if r.get('reachable'))}/{len(rows)}")
    # TASKS r118 T196: `"error"` is a FAILED measurement, never a zero.
    check("no journal errors", *measured_zero(rows, "journal_errors"))
    # TASKS §10.2: a skin-trust false trip is safe (the fan just blows more) and leaves no
    # journal error, so it must be counted explicitly or a window can PASS while carrying one.
    check("no skin-trust false trips", *measured_zero(rows, "trust_lost"))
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
    #
    # TASKS r118 T194/T195: every row brings its own skin/line pairing, its own power gate and
    # its own config, so this call takes no "today's limits". A row that carries none (pre-r118)
    # is NOT EXERCISED -- never measured against constants that were not in force then.
    duty_changes = fan_duty_change_times(local_arg(first), local_arg(last))
    claim_ok, claim_detail = window_verdict(rows, duty_changes)
    check(
        "the governor moved the curve/fan when called upon",
        claim_ok,
        claim_detail,
    )
    check(
        "no claim outside the vocabulary",
        all(claim_in_vocabulary(str(c)) for c in claims),
        f"{sorted(claims)}",
    )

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

    # TASKS r235 review: a window with trust_lost=0 is not proof that the VR vote ran; report
    # how often it was inside its validity domain (NOT EXERCISED if it rarely was).
    vr_ok, vr_detail = vr_domain_coverage(rows)
    check("VR vote domain coverage", vr_ok, vr_detail)
    # TASKS r237 S1: same idea for the die envelope -- a bursty die can skip it for a whole
    # window; trust_lost=0 must not be read as "the die path was exercised".
    die_ok, die_detail = die_vote_coverage(rows)
    check("die vote domain coverage", die_ok, die_detail)

    intervals = [
        (datetime.fromisoformat(rows[i + 1]["at"]) - datetime.fromisoformat(rows[i]["at"])).total_seconds() / 60
        for i in range(len(rows) - 1)
    ]
    big = [g for g in intervals if g > 6]
    # `first`/`last` are UTC timestamps (the sampler writes +00:00) and journalctl interprets
    # its arguments as LOCAL time, so passing them raw shifted the window by the UTC offset
    # (CST: 8 h) and counted suspends from before the soak -- masking real sampling gaps.

    suspends = suspends_since(local_arg(first), local_arg(last)) if system_ok else 0
    check(
        "every sampling gap is accounted for by a suspend",
        (len(big) <= suspends) if system_ok else False,
        f"{len(big)} gap(s) > 6 min, {suspends} suspend(s) in the journal"
        + ("" if system_ok else "; NOT MEASURED: " + system_detail),
    )

    manual_auto, manual_zero, continuous_bad, released_override = ownership_conflicts(rows)
    check(
        "fan source and claim agree",
        ownership_verdict(manual_auto, manual_zero, continuous_bad, released_override),
        f"{len(manual_auto)} manual+auto (unknown), {len(manual_zero)} manual+override:0, "
        f"{len(continuous_bad)} continuous without override, "
        f"{len(released_override)} released/ec+override",
    )

    manual_rows = sum(1 for r in rows if r.get("fan_source") == "manual")
    fp_lines = manual_override_lines(local_arg(first), local_arg(last)) if sv_ok else 0
    fp_status = manual_log_false_positive(fp_lines, manual_rows) if sv_ok else False
    check(
        "no false 'manual override' while nobody owned the fan",
        fp_status,
        f"{fp_lines} log line(s), {manual_rows} manual row(s)"
        + ("" if sv_ok else "; NOT MEASURED: " + sv_detail),
    )


    print(f"samples {len(rows)}  span {span_h:.2f} h  ({first} .. {last})")
    print(f"window: since={args.since or '<file start>'} until={args.until or '<file end>'}"
          f"  (of {len(all_rows)} rows in the file, {malformed} malformed skipped)")
    print(f"journal coverage (system): {system_detail}")
    print(f"journal coverage (sv.service): {sv_detail}")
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
    # TASKS r118 T195: this printout is TODAY's config, for reference only. The judgement
    # above used each row's own values (`--self-test` pins that).
    limits = fan_limits()
    print(
        "today's action lines (reference only; rows are judged by their own config): "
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

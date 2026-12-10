#!/usr/bin/env python3
"""soak-sample.py — one health sample of the taken-over stack, appended to a JSONL.

Why (ROADMAP §20): "the machine has been running for a day" is not evidence. A soak has to
say WHAT was measured, and whether anything regressed, or it is just a claim about the
passage of time.

Two rules this follows, both learned the hard way on this project:

  * it reads the EC **through the executor's socket**, never /proc/acpi/call directly. The
    mailbox is a two-step write-then-read and the whole design rests on exactly one
    serialized accessor (DESIGN §1.2-7); a sampler poking it would be a second one.
  * it records the CLAIM, not just the numbers: a temperature without the curve it was
    measured under cannot be compared with anything (ROADMAP §18.4).

Usage: soak-sample.py [--jsonl PATH]   (idempotent; one row per invocation)
"""
import argparse
import json
import os
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

# TASKS r176 S1/S2: the installed copy lives next to soak_common.py in SV_BINDIR.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from soak_common import evidence_dir, sv_bin  # noqa: E402

EVID = evidence_dir()
# TASKS C2: everything about the policy files comes from `sv policy --json`, the ONE reader.
# This used to parse /etc/sv.conf for the socket and /run/sv-sentinel/fan-source by hand.
# Overridable so a self-test can drive a fake `policy`/socket pair (round 27 S3).
SV_BIN = sv_bin()
# `panafanpwrd-ppd.service` is checked ON PURPOSE: the Python executor is retired, so the
# verdict's "no second EC writer" evidence is the assertion that it is inactive/absent. It is
# not a supported unit (TASKS D2).
UNITS = ["sv-hw.service", "sv.service", "sv-sentinel.timer", "panafanpwrd-ppd.service"]


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


# TASKS r41.1 S14: the stack reaches the journal through TWO different fields, so one
# filter cannot see all of it:
#   * `sv` / `sv-hw` write to stderr, and journald tags the line with the unit;
#   * `sv-epp` / `sv-sentinel` log through `logger -p warning -t <tag>`, which sets
#     SYSLOG_IDENTIFIER -- and a hand run / drill has no unit at all, so `-u` alone would
#     miss it.
# Count the union by `__CURSOR` (`sort -u` on `{"__CURSOR":...}` lines), so a line that
# carries both is counted exactly once and a bare `logger -t sv-epp` warning is visible.
# TASKS r118 T196: `-6min`, not `-5min`. The timer is 300 s and `AccuracySec=30` can delay a
# run, so two adjacent 5-min windows could leave a 30 s hole that hid an error. `-6min` overlaps
# by one minute; the union is de-duplicated by `__CURSOR`, so overlap cannot double-count.
JOURNAL_WINDOW = "-6min"
JOURNAL_UNITS = [
    "-u",
    "sv.service",
    "-u",
    "sv-hw.service",
    "-u",
    "sv-epp.service",
    "-u",
    "sv-sentinel.service",
]
JOURNAL_TAGS = ["SYSLOG_IDENTIFIER=sv-epp", "SYSLOG_IDENTIFIER=sv-sentinel"]


def journal_errors() -> int | str:
    """PRIORITY<=4 lines attributable to our stack inside the soak window (unique).

    TASKS r118 T196: a FAILED `journalctl` used to print nothing, `wc -l` said `0`, and the
    verdict read that as "no errors". A failure is now the string `"error"`, which the verdict
    reports as NOT MEASURED (a FAIL), never as a zero.
    """
    cursors: set[str] = set()
    for matches in (JOURNAL_UNITS, JOURNAL_TAGS):
        cmd = [
            "journalctl",
            *matches,
            "--since",
            JOURNAL_WINDOW,
            "-p",
            "warning",
            "--no-pager",
            "-o",
            "json",
            "--output-fields=__CURSOR",
        ]
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        except (OSError, subprocess.SubprocessError):
            return "error"
        if proc.returncode != 0:
            return "error"
        cursors.update(line for line in proc.stdout.splitlines() if line.strip())
    return len(cursors)


def trust_lost() -> int | str:
    """`skin trust lost` lines in the window; `"error"` when the journal cannot be read."""
    cmd = ["journalctl", "-u", "sv.service", "--since", JOURNAL_WINDOW, "--no-pager"]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.SubprocessError):
        return "error"
    if proc.returncode != 0:
        return "error"
    return sum(1 for line in proc.stdout.splitlines() if "skin trust lost" in line)


def policy() -> dict:
    """The shared policy snapshot; `{}` when the command fails (the row says so)."""
    try:
        out = subprocess.run(
            [SV_BIN, "policy", "--json"], capture_output=True, text=True, timeout=10
        ).stdout
        return json.loads(out)
    except (OSError, ValueError, subprocess.SubprocessError):
        return {}


def _number(raw: object) -> float | int | None:
    """A JSON string/number from `sv config` as a number, `None` when it is not one."""
    try:
        value = float(str(raw))
    except (TypeError, ValueError):
        return None
    return int(value) if value.is_integer() else value


def config_targets() -> dict:
    """The fan/curve constants in force, from `sv config --json` (TASKS r118 T195).

    The verdict must judge a row by the numbers that were in force WHEN IT WAS SAMPLED: the
    targets have been retuned (r33.1: 34 -> 28), so reading `/etc/sv.conf` at verdict time
    silently rewrites history. One read of the same reader the governor uses; `{}` when the
    command fails, which the verdict reports as NOT EXERCISED rather than guessing.
    """
    keys = (
        "fan_target_c",
        "fan_target_c_balanced",
        "fan_target_c_performance",
        "fan_target_idle_c",
        "fan_idle_power_w",
        "fan_load_power_w",
        "fan_deadband_c",
        "fan_die_target_c",
        "fan_die_scale",
        "skin_gate_c",
        "die_reflex_c",
    )
    try:
        out = subprocess.run(
            [SV_BIN, "config", "--json"], capture_output=True, text=True, timeout=10
        ).stdout
        raw = json.loads(out)
    except (OSError, ValueError, subprocess.SubprocessError):
        return {}
    row: dict = {}
    for key in keys:
        value = _number(raw.get(key))
        if value is not None:
            row[key] = value
    return row


def socket_of(snapshot: dict) -> str:
    return snapshot.get("socket") or "/run/sv/control.sock"


def ask(path: str, payload: str, timeout: float = 10.0) -> dict:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall(payload.encode() + b"\n")
        s.shutdown(socket.SHUT_WR)
        data = b""
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            data += chunk
    finally:
        s.close()
    return json.loads(data.decode())


DIE_VOTE_FILE = "/run/sv-sentinel/die-vote"


def die_vote(boot: str | None) -> dict:
    """The governor's die-envelope vote coverage counters (TASKS r237 S1).

    Returns `{eligible, skipped, judged, source}`. A missing/foreign-boot/unparsable record
    is `source != "file"` with `None` counters -- never a fabricated zero.
    """
    try:
        text = Path(DIE_VOTE_FILE).read_text()
    except OSError:
        return {"source": "missing", "eligible": None, "skipped": None, "judged": None}
    values: dict[str, int | None] = {"eligible": None, "skipped": None, "judged": None}
    boot_id = None
    for line in text.splitlines():
        if "=" not in line:
            continue
        key, _, raw = line.partition("=")
        key, raw = key.strip(), raw.strip()
        if key in values:
            try:
                values[key] = int(raw)
            except ValueError:
                values[key] = None
        elif key == "boot_id":
            boot_id = raw
    if boot and boot_id and boot_id != boot:
        return {"source": "foreign-boot", "eligible": None, "skipped": None, "judged": None}
    return {"source": "file", **values}


def cooling_cur_state() -> int | None:
    """The EC fan's effective control state (`cooling_device8`), NOT the claim or an RPM.

    TASKS r235 review: `claim=65` maps to `cur_state~32` on this machine; recording both lets
    the evidence separate "what sv asked for" from "what the EC actually holds". A missing
    file is `None`, never a guess.
    """
    try:
        return int(Path("/sys/class/thermal/cooling_device8/cur_state").read_text().strip())
    except (OSError, ValueError):
        return None


def die_c() -> int | None:
    """The kernel's package die temperature, in °C: max(coretemp, TCPU).

    TASKS S9/R5: the verdict used only the EC registers, but the die reflex and the fan's die
    term act on the governor's `read_temp_c`, which is the hottest of coretemp and TCPU. Use
    the same two sources so a die-only hot spot cannot pass unnoticed.
    """
    values: list[int] = []
    for hwmon in Path("/sys/class/hwmon").glob("hwmon*"):
        try:
            if (hwmon / "name").read_text().strip() != "coretemp":
                continue
            values.append(int((hwmon / "temp1_input").read_text().strip()) // 1000)
        except (OSError, ValueError):
            continue
    for zone in Path("/sys/class/thermal").glob("thermal_zone*"):
        try:
            if (zone / "type").read_text().strip() != "TCPU":
                continue
            values.append(int((zone / "temp").read_text().strip()) // 1000)
        except (OSError, ValueError):
            continue
    return max(values) if values else None


def ppd_local() -> str | None:
    """PPD's active profile, read LOCALLY (TASKS S6/F2): the executor no longer observes it.

    `None` on any failure -- never a remembered value. The profile must be one the governor's
    own classifier accepts, so a new/unknown PPD profile does not enter the evidence as fact.
    """
    try:
        out = subprocess.run(
            [
                "busctl",
                "--system",
                "--timeout=2",
                "get-property",
                "net.hadess.PowerProfiles",
                "/net/hadess/PowerProfiles",
                "net.hadess.PowerProfiles",
                "ActiveProfile",
            ],
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    if not out.startswith("s "):
        return None
    name = out[2:].strip().strip('"')
    return name if name in ("power-saver", "balanced", "performance") else None


def fan_source(snapshot: dict) -> str | None:
    """The governor's published fan source, from the shared snapshot (TASKS C2).

    `None` is "unknown": the snapshot already rejects another boot's file and an unrefreshed
    one (TASKS S9), which this function used to approximate with its own boottime check.
    """
    return snapshot.get("fan_source")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--jsonl", default=None)
    args = ap.parse_args()
    jsonl = Path(args.jsonl) if args.jsonl else EVID / "soak.jsonl"

    # Control mode (TASKS T5): while the firmware owns the fan/PL/EPP (`system`) the soak has
    # nothing SV-specific to watch, so sample nothing -- a row there would only blur the
    # window. Only `sv` is sampled.
    snapshot = policy()
    mode = snapshot.get("control") or "system"
    if mode != "sv":
        print(f"soak-sample: mode={mode}; not sampling (TASKS T5)")
        return 0

    sock = socket_of(snapshot)
    row: dict = {"at": datetime.now(timezone.utc).isoformat(timespec="seconds")}
    row["units"] = {u: sh(f"systemctl is-active {u}") for u in UNITS}
    row["enabled"] = {
        u: sh(f"systemctl is-enabled {u}") for u in ("panafanpwrd-ppd.service", "sv-hw.service")
    }
    # TASKS §7-0c: the boot id and the governor's start time, so a verdict can reject a window
    # that spans a reboot or an `sv` restart. The previous window carried no such evidence and
    # a mid-window reboot would have read as a PASS.
    row["boot_id"] = sh("cat /proc/sys/kernel/random/boot_id")
    row["sv_start"] = sh("systemctl show sv.service -p ExecMainStartTimestamp --value")
    row["die_c"] = die_c()
    row["on_ac"] = snapshot.get("on_ac")
    row["fan_source"] = fan_source(snapshot)
    # TASKS r118 T195: the LOAD GATE and the action line in force. Without these a verdict
    # cannot tell "idle, duty 0 is correct" from "load, the fan never followed".
    row["auto_load"] = snapshot.get("auto_load")
    row["auto_reason"] = snapshot.get("auto_reason")
    row.update(config_targets())
    try:
        # TASKS S15 (round 26): ONE `snapshot` request, so the status and the EC state in a
        # row describe the same instant. The fallback keeps an older executor (which has no
        # `snapshot`) usable; the row says which path was taken.
        # Round 29 E3: `snapshot-lean` is the same reply with the lean state (7 EC reads
        # instead of 11); the soak never uses PEN1/PEN2/PWRS/S0IX.
        try:
            snap = ask(sock, '{"command":"snapshot-lean"}')
            lean = True
            # An old executor answers the unknown command with a legal `{"reply":"refused"}`,
            # NOT an exception. Treating that as a snapshot wrote `reachable=true` with empty
            # temperatures (round 27 S3), so validate the reply shape and fall back.
            if (
                snap.get("reply") != "snapshot"
                or not isinstance(snap.get("status"), dict)
                or not isinstance(snap.get("state"), dict)
            ):
                snap = ask(sock, '{"command":"snapshot"}')
                lean = False
            if (
                snap.get("reply") != "snapshot"
                or not isinstance(snap.get("status"), dict)
                or not isinstance(snap.get("state"), dict)
            ):
                raise ValueError(f"snapshot unavailable: {snap.get('reply')!r}")
            status = snap["status"]
            # `Reply::Snapshot` carries the EC state DIRECTLY under "state"; `Reply::State`
            # (the fallback) nests it one level deeper.
            state = snap["state"]
            row["read"] = "snapshot-lean" if lean else "snapshot"
        except Exception:  # noqa: BLE001 -- fallback for an executor without Snapshot
            status = ask(sock, '{"command":"status"}')
            state = ask(sock, '{"command":"state"}').get("state") or {}
            row["read"] = "two-requests"
        row["mode"] = status.get("mode")
        row["authoritative"] = status.get("authoritative")
        row["claim"] = status.get("fan")
        # TASKS r235 review: record the EC's EFFECTIVE control state next to the governor's
        # CLAIM. The claim and `cur_state` are different quantities (measured mapping is about
        # claim x 0.5: claim 65 -> cur_state 32), and neither is fan RPM (no tach exists).
        row["fan_duty"] = status.get("fan_duty")
        row["fan_cur_state"] = cooling_cur_state()
        # TASKS r237 S1: the governor's die-vote coverage counters (None = not measured).
        vote = die_vote(row.get("boot_id"))
        row["die_vote_source"] = vote["source"]
        row["die_vote_eligible"] = vote["eligible"]
        row["die_vote_skipped"] = vote["skipped"]
        row["die_vote_judged"] = vote["judged"]
        # TASKS r118 T195: the measured package power, so the verdict can tell a Load row
        # (the fan MUST follow) from an Idle one (duty 0 is the right answer).
        row["power_w"] = status.get("power_watts")
        # TASKS S8 (F4): the tier and the AC state decide WHICH fan target was in force, so a
        # verdict can judge `stuck` against the right line (34 or 32). `ppd` is the local read
        # (TASKS S6): the executor's own field is a constant `null` now.
        row["tier"] = snapshot.get("effective_tier") or status.get("effective_tier")
        row["ppd"] = ppd_local()
        temps = state.get("temperatures_c", {})
        row["temps_c"] = temps
        row["t_max_c"] = max((v for v in temps.values() if v is not None), default=None)
        row["aml"] = state.get("aml", {})
        row["reachable"] = True
    except Exception as err:  # noqa: BLE001 -- a soak row must record the failure, not die
        row["reachable"] = False
        row["error"] = f"{type(err).__name__}: {err}"
    # TASKS r162 S3: the policy snapshot above and the executor snapshot below are two reads.
    # If `fan_source`/`manual`/`control` changed in between (e.g. `sv fan-speed 0`), pairing
    # them would invent `manual + override:0`. Re-read; a changed pair means discard the row,
    # not judge a transition.
    first_pair = (
        snapshot.get("control"),
        snapshot.get("fan_source"),
        snapshot.get("manual_fan"),
    )
    after_pair = policy()
    last_pair = (
        after_pair.get("control"),
        after_pair.get("fan_source"),
        after_pair.get("manual_fan"),
    )
    if last_pair != first_pair:
        print(
            "soak-sample: policy changed between reads; row dropped "
            f"({first_pair!r} -> {last_pair!r})",
            file=sys.stderr,
        )
        return 0
    row["mhz"] = sh("awk '/cpu MHz/{s+=$4; n++} END{if(n) printf \"%.0f\", s/n}' /proc/cpuinfo")
    # TASKS S15 (round 26): count by syslog PRIORITY (warning and worse), not by English
    # substrings. The old `grep -ciE 'error|panic|failed'` missed lowercase/translated
    # errors and counted a benign line containing "failed" as one.
    # TASKS r41.1 S14: `journal_errors` now covers the epp/sentinel units and their
    # `logger -t` tags (see `journal_errors()`), so their real warnings are no longer
    # invisible to the evidence.
    row["journal_errors"] = journal_errors()
    # A trust false trip is SAFE (it only makes the fan blow more) and so produces no journal
    # error -- the verdict would otherwise PASS while carrying them (TASKS §10.2).
    row["trust_lost"] = trust_lost()
    with jsonl.open("a") as fh:
        fh.write(json.dumps(row, ensure_ascii=False) + "\n")
    print(json.dumps(row, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())

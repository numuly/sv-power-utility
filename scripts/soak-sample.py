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
import re
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

CONF = Path("/etc/sv.conf")
EVID = Path("/root/sv1/ec/evidence")
FAN_SOURCE = Path("/run/sv-sentinel/fan-source")
UNITS = ["sv-hw.service", "sv.service", "sv-sentinel.timer", "panafanpwrd-ppd.service"]


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def socket_of() -> str:
    try:
        found = re.findall(r"^\s*socket\s*=\s*(\S+)", CONF.read_text(), re.M)
    except OSError:
        return "/run/sv/control.sock"
    return found[-1] if found else "/run/sv/control.sock"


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


def fan_source() -> str | None:
    """The governor's published fan source (2026-11-07 R2), or `None` when unknown."""
    try:
        text = FAN_SOURCE.read_text()
    except OSError:
        return None
    source = None
    boottime = None
    for line in text.splitlines():
        if line.startswith("source="):
            source = line.split("=", 1)[1].strip()
        elif line.startswith("boottime="):
            try:
                boottime = int(line.split("=", 1)[1])
            except ValueError:
                boottime = None
    if source not in ("continuous", "manual", "released", "ec"):
        return None
    if boottime is not None:
        try:
            uptime = int(float(Path("/proc/uptime").read_text().split()[0]))
        except (OSError, ValueError):
            uptime = None
        if uptime is not None and boottime > uptime + 2:
            return None
    return source


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--jsonl", default=None)
    args = ap.parse_args()
    jsonl = Path(args.jsonl) if args.jsonl else EVID / "soak.jsonl"

    # Control mode (TASKS T5): while the firmware owns the fan/PL/EPP (`system`) the soak has
    # nothing SV-specific to watch, so sample nothing -- a row there would only blur the
    # window. Only `sv` is sampled.
    mode = "system"
    try:
        mode = Path("/var/lib/sv/mode").read_text().strip() or "system"
    except OSError:
        pass
    if mode != "sv":
        print(f"soak-sample: mode={mode}; not sampling (TASKS T5)")
        return 0

    sock = socket_of()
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
    row["fan_source"] = fan_source()
    try:
        status = ask(sock, '{"command":"status"}')
        row["mode"] = status.get("mode")
        row["authoritative"] = status.get("authoritative")
        row["claim"] = status.get("fan")
        row["ppd"] = status.get("ppd")
        state = ask(sock, '{"command":"state"}')
        temps = (state.get("state") or {}).get("temperatures_c", {})
        row["temps_c"] = temps
        row["t_max_c"] = max((v for v in temps.values() if v is not None), default=None)
        row["aml"] = (state.get("state") or {}).get("aml", {})
        row["reachable"] = True
    except Exception as err:  # noqa: BLE001 -- a soak row must record the failure, not die
        row["reachable"] = False
        row["error"] = f"{type(err).__name__}: {err}"
    row["mhz"] = sh("awk '/cpu MHz/{s+=$4; n++} END{if(n) printf \"%.0f\", s/n}' /proc/cpuinfo")
    row["journal_errors"] = sh(
        "journalctl -u sv.service -u sv-hw.service --since '-5min' --no-pager "
        "| grep -ciE 'error|panic|failed' || true"
    )
    # A trust false trip is SAFE (it only makes the fan blow more) and so produces no journal
    # error -- the verdict would otherwise PASS while carrying them (TASKS §10.2).
    row["trust_lost"] = sh(
        "journalctl -u sv.service --since '-6min' --no-pager "
        "| grep -c 'skin trust lost' || true"
    )
    with jsonl.open("a") as fh:
        fh.write(json.dumps(row, ensure_ascii=False) + "\n")
    print(json.dumps(row, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())

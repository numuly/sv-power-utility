#!/usr/bin/env python3
"""fan-trace.py -- a READ-ONLY 10 Hz fan trace for the "#4 2-3 Hz breathing" investigation.

TASKS r209 S2. Every 100 ms it reads the EC fan cooling device's `cur_state`
(found by `type=TFN1`, 2 % granularity on the CF-SV1), and once per second it
reads `sv status --json` (the fan claim / duty / gate the governor publishes)
plus `sv sensors --json` (PEN1/PEN2, the 0x77 setpoint in percent). After the
run it dumps the matching journal with `short-precise`, so a `_FSL` write or a
claim change can be aligned to the trace to the second.

READ-ONLY by construction: the only `sv` invocation is `sv status --json` (a
read), plus `journalctl`. It never sends a control request, never writes an EC
register, and never restarts/stops a unit. It is safe to run while a soak
window is open.

Usage:
  sudo scripts/fan-trace.py --seconds 120
  scripts/fan-trace.py --seconds 120 --out /tmp/fan.jsonl --no-journal

Output: JSONL (one object per sample) plus `<out>.journal.txt`.
"""
from __future__ import annotations

import argparse
import json
import shutil
import signal
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
from soak_common import evidence_dir  # noqa: E402

# The EC fan cooling device on the CF-SV1; looked up by type because the index
# moved between kernels and the task book's "device8" is only today's value.
FAN_TYPE = "TFN1"
# The task asks for 100 ms cur_state and 1 s status.
TEMP_INTERVAL_S = 0.10
STATUS_INTERVAL_S = 1.0


def find_bin(name: str) -> str:
    found = shutil.which(name)
    if found:
        return found
    for candidate in (f"/usr/bin/{name}", f"/usr/local/bin/{name}"):
        if Path(candidate).is_file():
            return candidate
    raise SystemExit(f"fan-trace: cannot find `{name}` (tried PATH, /usr/bin, /usr/local/bin)")


def find_fan_device() -> Path:
    base = Path("/sys/class/thermal")
    devices = sorted(
        base.glob("cooling_device*"),
        key=lambda p: int(p.name.removeprefix("cooling_device") or -1),
    )
    for device in devices:
        try:
            if (device / "type").read_text().strip() == FAN_TYPE:
                return device
        except OSError:
            continue
    raise SystemExit(f"fan-trace: no cooling device with type={FAN_TYPE} under {base}")


def read_int(path: Path) -> int | None:
    try:
        return int(path.read_text().strip())
    except (OSError, ValueError):
        return None


def clocks() -> tuple[float, float]:
    return (
        time.clock_gettime(time.CLOCK_BOOTTIME),
        time.clock_gettime(time.CLOCK_MONOTONIC),
    )


def wall_iso() -> str:
    return datetime.now(tz=timezone.utc).astimezone().isoformat(timespec="milliseconds")


class Stopper:
    """SIGINT/SIGTERM stop the loop cleanly so the journal dump still happens."""

    def __init__(self) -> None:
        self.stop = False

    def install(self) -> None:
        for sig in (signal.SIGINT, signal.SIGTERM):
            signal.signal(sig, self._handle)

    def _handle(self, _signum: int, _frame: object) -> None:
        self.stop = True


def read_json(sv: str, *args: str) -> dict | None:
    try:
        done = subprocess.run(
            [sv, *args],
            capture_output=True,
            text=True,
            timeout=3,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if done.returncode != 0 or not done.stdout.strip():
        return None
    try:
        value = json.loads(done.stdout)
    except json.JSONDecodeError:
        return None
    return value if isinstance(value, dict) else None


def sample_status(sv: str) -> dict | None:
    value = read_json(sv, "status", "--json")
    if value is None:
        return None
    keep = (
        "fan",
        "fan_duty",
        "fan_gate",
        "fan_source",
        "fan_source_duty",
        "fan_target_c",
        "limits",
        "effective_tier",
        "mode",
        "cpu_c",
    )
    sample = {key: value.get(key) for key in keep if key in value}
    # PEN1 is the 0x77 setpoint in percent (0x22 = 34 %); cur_state is the EC cooling
    # device's own 2 %-granularity request. Recording both separates "sv asked for X"
    # from "the EC thermal layer set Y".
    sensors = read_json(sv, "sensors", "--json")
    if sensors is not None:
        aml = sensors.get("aml") or {}
        sample["pen1"] = aml.get("PEN1") if isinstance(aml, dict) else None
        sample["pen2"] = aml.get("PEN2") if isinstance(aml, dict) else None
        sample["cefm"] = aml.get("CEFM") if isinstance(aml, dict) else None
        sample["eple"] = aml.get("EPLE") if isinstance(aml, dict) else None
        sample["temps_c"] = sensors.get("temperatures_c")
    return sample


def dump_journal(since_epoch: float, out: Path) -> None:
    journalctl = shutil.which("journalctl") or "/usr/bin/journalctl"
    cmd = [
        journalctl,
        "-o",
        "short-precise",
        "-u",
        "sv",
        "-u",
        "sv-hw",
        "--since",
        f"@{since_epoch:.3f}",
        "--no-pager",
    ]
    try:
        done = subprocess.run(cmd, capture_output=True, text=True, timeout=20, check=False)
    except (OSError, subprocess.TimeoutExpired) as err:
        out.write_text(f"journalctl failed: {err}\n", encoding="utf-8")
        return
    out.write_text(done.stdout + done.stderr, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=float, default=120.0, help="trace length (default 120 s)")
    parser.add_argument("--out", type=Path, help="JSONL output path")
    parser.add_argument(
        "--no-journal",
        action="store_true",
        help="do not write the matching <out>.journal.txt",
    )
    args = parser.parse_args()

    if args.seconds <= 0:
        raise SystemExit("fan-trace: --seconds must be > 0")

    device = find_fan_device()
    cur_state = device / "cur_state"
    max_state = read_int(device / "max_state")
    sv = find_bin("sv")

    stamp = datetime.now(tz=timezone.utc).astimezone().strftime("%Y%m%d-%H%M%S")
    out = args.out or (evidence_dir() / f"fan-trace-{stamp}.jsonl")
    out.parent.mkdir(parents=True, exist_ok=True)

    start_boot, start_mono = clocks()
    start_wall = time.time()
    next_status = start_mono
    stopper = Stopper()
    stopper.install()

    meta = {
        "kind": "meta",
        "wall": wall_iso(),
        "boot": start_boot,
        "mono": start_mono,
        "device": str(device),
        "device_type": FAN_TYPE,
        "max_state": max_state,
        "seconds": args.seconds,
        "read_only": True,
    }

    print(
        f"fan-trace: {device} (type={FAN_TYPE}, max_state={max_state}) -> {out}\n"
        f"           {TEMP_INTERVAL_S * 1000:.0f} ms cur_state, "
        f"{STATUS_INTERVAL_S:.0f} s `sv status`+`sv sensors`; read-only; up to {args.seconds:.0f} s",
        file=sys.stderr,
    )

    samples = 0
    status_samples = 0
    with out.open("w", encoding="utf-8") as handle:
        handle.write(json.dumps(meta) + "\n")
        handle.flush()
        deadline = start_mono + args.seconds
        while not stopper.stop:
            boot, mono = clocks()
            if mono >= deadline:
                break
            raw = read_int(cur_state)
            handle.write(
                json.dumps(
                    {
                        "kind": "temp",
                        "wall": wall_iso(),
                        "boot": round(boot, 3),
                        "mono": round(mono, 3),
                        "raw": raw,
                        "pct": None if raw is None or not max_state else round(100.0 * raw / max_state, 1),
                    }
                )
                + "\n"
            )
            samples += 1
            if mono >= next_status:
                status = sample_status(sv)
                next_status += STATUS_INTERVAL_S
                if next_status <= mono:  # a slow spawn must not busy-loop the status read
                    next_status = mono + STATUS_INTERVAL_S
                if status is not None:
                    handle.write(
                        json.dumps(
                            {
                                "kind": "status",
                                "wall": wall_iso(),
                                "boot": round(boot, 3),
                                "mono": round(mono, 3),
                                **status,
                            }
                        )
                        + "\n"
                    )
                    status_samples += 1
            time.sleep(TEMP_INTERVAL_S)

    if not args.no_journal:
        journal_out = out.with_suffix(out.suffix + ".journal.txt")
        dump_journal(start_wall, journal_out)
        print(f"fan-trace: journal -> {journal_out}", file=sys.stderr)

    print(
        f"fan-trace: {samples} cur_state samples, {status_samples} status samples -> {out}",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

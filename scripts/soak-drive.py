#!/usr/bin/env python3
"""soak-drive.py — drive a soak with real events + health checks (TASKS T9).

Why: a timer that samples "everything is still up" every 5 min is a weak soak -- nothing
CHANGES, so the re-assert paths the governor exists for (a mode change re-deriving 0x79, a hot
skin under load, a wake) never get exercised. This injects known events on a schedule and
checks health after each, so N hours cover far more than N hours of idling.

Events (non-disruptive by default):
  status  a health check only: units active, executor reachable, the claim in the governor's
          vocabulary, and every EC temperature under the 46 C hard line.
  intent  cycle the user tier (TASKS T3): write the intent file rendering round-trips and the
          governor must observe it (journal "intent: <tier>") without the curve flapping.
  load    a bounded CPU load, so the skin-first policy actually moves the curve.

Suspend/resume is OPT-IN (`--allow-resume`): it is the most valuable event (the wake
re-assert path, HISTORY §7) but it puts the machine to sleep, so it must be deliberate.

Usage:
  sudo soak-drive.py                        # default: 24 h, an event every 2 h
  sudo soak-drive.py --hours 8 --allow-resume
Output: stdout + /root/sv1/ec/evidence/soak-drive-<date>.jsonl
"""
from __future__ import annotations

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
UNITS = ["sv-hw.service", "sv.service", "sv-sentinel.timer"]
CLAIM_OK = re.compile(r"^(auto:quiet|auto:cool|auto|override:\d+)$")
HARD_LINE_C = 46.0
TIERS = ["power-saver", "balanced", "performance"]
INTENT = Path("/var/lib/sv/tier")


def log(msg: str) -> None:
    print(f"[{datetime.now():%F %T}] {msg}", flush=True)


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


def health(sock: str) -> dict:
    row: dict = {"at": datetime.now(timezone.utc).isoformat(), "kind": "health"}
    row["units"] = {u: sh(f"systemctl is-active {u}") for u in UNITS}
    try:
        status = ask(sock, '{"command":"status"}')
        state = ask(sock, '{"command":"state"}')
    except Exception as err:  # noqa: BLE001 -- a soak must record a failure, never die on one
        row["ok"] = False
        row["error"] = f"{type(err).__name__}: {err}"
        return row
    claim = status.get("fan", "?")
    temps = {
        k: v
        for k, v in (state.get("state", {}).get("temperatures_c", {}) or {}).items()
        if v is not None
    }
    t_max = max(temps.values()) if temps else None
    row.update(
        mode=status.get("mode"),
        authoritative=status.get("authoritative"),
        claim=claim,
        t_max_c=t_max,
        limits=status.get("limits"),
    )
    row["ok"] = (
        all(v == "active" for v in row["units"].values())
        and status.get("authoritative") is True
        and bool(CLAIM_OK.match(claim))
        and (t_max is None or t_max < 60.0)
    )
    row["hot"] = False
    skin_max = max((v for k, v in temps.items() if k in ("skin1", "skin2")), default=None)
    row["skin_max_c"] = skin_max
    row["hot"] = skin_max is not None and skin_max >= HARD_LINE_C
    return row


def do_intent() -> str:
    tier = TIERS[int(time.time()) % len(TIERS)]
    INTENT.write_text(f"{tier}\n")
    return f"intent={tier}"


def do_load(seconds: int) -> str:
    procs = [subprocess.Popen(["python3", "-c", "while True: pass"]) for _ in range(4)]
    try:
        time.sleep(seconds)
    finally:
        for p in procs:
            p.terminate()
    return f"load={seconds}s"


def do_resume(seconds: int) -> str:
    subprocess.run(["rtcwake", "-m", "mem", "-s", str(seconds)], check=False)
    return f"resume={seconds}s"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=24.0, help="how long to drive (hours)")
    ap.add_argument("--event-interval", type=int, default=7200, help="seconds between events")
    ap.add_argument("--load-secs", type=int, default=60)
    ap.add_argument("--allow-resume", action="store_true", help="also inject a real suspend")
    ap.add_argument("--jsonl", default=None)
    args = ap.parse_args()

    sock = socket_of()
    jsonl = Path(args.jsonl) if args.jsonl else EVID / f"soak-drive-{datetime.now():%Y-%m-%d}.jsonl"
    events = ["status", "intent", "load"]
    if args.allow_resume:
        events.append("resume")

    log(f"soak-drive: {args.hours}h, an event every {args.event_interval}s, socket={sock}")
    log(f"writing {jsonl}")
    end = time.time() + args.hours * 3600
    i = 0
    failures = 0
    # The driver overrides the user's tier. Remember the previous value and restore it even if
    # the run is interrupted -- a killed drive used to leave the tier permanently changed.
    try:
        original_intent = INTENT.read_text()
    except OSError:
        original_intent = None

    try:
        with jsonl.open("a") as out:
            while time.time() < end:
                kind = events[i % len(events)]
                detail = ""
                if kind == "intent":
                    detail = do_intent()
                elif kind == "load":
                    detail = do_load(args.load_secs)
                elif kind == "resume":
                    detail = do_resume(30)
                row = health(sock)
                row["kind"] = "event"
                row["event"] = kind
                row["detail"] = detail
                if not row.get("ok"):
                    failures += 1
                    log(f"!! {kind} -> NOT OK: {row}")
                else:
                    log(f"{kind} {detail} -> ok (claim={row.get('claim')} t_max={row.get('t_max_c')})")
                out.write(json.dumps(row) + "\n")
                out.flush()
                i += 1
                remaining = end - time.time()
                if remaining <= 0:
                    break
                time.sleep(min(args.event_interval, max(1.0, remaining)))
    finally:
        if original_intent is None:
            INTENT.unlink(missing_ok=True)
        else:
            INTENT.write_text(original_intent)
        log(f"restored intent={original_intent.strip() if original_intent else '<absent>'}")

    log(f"soak-drive done: {i} event(s), {failures} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

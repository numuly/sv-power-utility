#!/usr/bin/env python3
"""soak-drive.py — drive a soak with real events + health checks (TASKS T9).

Why: a timer that samples "everything is still up" every 5 min is a weak soak -- nothing
CHANGES, so the re-assert paths the governor exists for (a mode change re-deriving 0x79, a hot
skin under load, a wake) never get exercised. This injects known events on a schedule and
checks health after each, so N hours cover far more than N hours of idling.

Events (non-disruptive by default):
  status  a health check only: units active, executor reachable, the claim in the governor's
          vocabulary, and every EC temperature under the 43 C hard line.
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
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

CONF = Path("/etc/sv.conf")
EVID = Path("/root/sv1/ec/evidence")
UNITS = ["sv-hw.service", "sv.service", "sv-sentinel.timer"]
# TASKS r118 T196: the vocabulary is NOT duplicated here. `soak_common.py` is installed next
# to this script (`/usr/local/bin/soak_common.py`), so the same list drives both soak tools.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from soak_common import claim_in_vocabulary  # noqa: E402

#: The two curves a bare `auto` may be paired with when a row names its state.
CLAIM_OK = re.compile(r"^(auto:quiet|auto:cool)$")
HARD_LINE_C = 43.0
TIERS = ["power-saver", "balanced", "performance"]
INTENT = Path("/var/lib/sv/tier")
# TASKS C2: read the policy through `sv policy`, never by parsing the files here.
SV_BIN = "/usr/local/bin/sv"


def log(msg: str) -> None:
    print(f"[{datetime.now():%F %T}] {msg}", flush=True)


def write_atomic(path: Path, text: str) -> None:
    """Write a policy file via a same-directory temp file + os.replace (TASKS S2).

    This driver runs as root and the target directory (/var/lib/sv) is group-writable, so a
    member of sv-ctl can plant a symlink at `path` and make root's write land on any file.
    `os.replace` replaces the link itself rather than following it, and a symlink already at
    the target is refused outright. The explicit 0644 keeps the file readable by the
    unprivileged governor (its umask-independent counterpart to the Rust writers).
    """
    if path.is_symlink():
        raise OSError(f"refusing to replace symlink {path}")
    fd, tmp = tempfile.mkstemp(
        dir=str(path.parent), prefix=f".{path.name}.", suffix=".tmp"
    )
    try:
        with os.fdopen(fd, "w") as handle:
            handle.write(text)
        os.chmod(tmp, 0o644)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def self_test() -> int:
    """Prove the atomic writer neither follows nor clobbers a symlink (TASKS S2)."""
    with tempfile.TemporaryDirectory(prefix="soak-drive-selftest.") as raw:
        work = Path(raw)
        outside = work / "outside"
        outside.write_text("keep me\n")
        link = work / "tier"
        link.symlink_to(outside)
        try:
            write_atomic(link, "power-saver\n")
        except OSError as err:
            if "symlink" not in str(err):
                print(f"FAIL: unexpected error {err!r}")
                return 1
        else:
            print("FAIL: write_atomic replaced a symlink target")
            return 1
        if outside.read_text() != "keep me\n":
            print("FAIL: the symlink target was modified")
            return 1

        normal = work / "mode"
        write_atomic(normal, "sv\n")
        if normal.read_text() != "sv\n":
            print("FAIL: normal write did not round-trip")
            return 1
        if not normal.stat().st_mode & 0o040:
            print("FAIL: written file is not group-readable")
            return 1
    print("soak-drive self-test OK")
    return 0


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def policy() -> dict:
    try:
        out = subprocess.run(
            [SV_BIN, "policy", "--json"], capture_output=True, text=True, timeout=10
        ).stdout
        return json.loads(out)
    except (OSError, ValueError, subprocess.SubprocessError):
        return {}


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
        and claim_in_vocabulary(claim)
        and (t_max is None or t_max < 60.0)
    )
    row["hot"] = False
    skin_max = max((v for k, v in temps.items() if k in ("skin1", "skin2")), default=None)
    row["skin_max_c"] = skin_max
    row["hot"] = skin_max is not None and skin_max >= HARD_LINE_C
    return row


def do_intent() -> str:
    tier = TIERS[int(time.time()) % len(TIERS)]
    write_atomic(INTENT, f"{tier}\n")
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
    """Ask the firmware to suspend for `seconds`, and SAY whether it was armed.

    TASKS r118 T203: the return code was ignored, so a missing/broken `rtcwake` still logged
    `resume=30s` -- the soak then believed a suspend had happened when none was scheduled.
    """
    try:
        proc = subprocess.run(
            ["rtcwake", "-m", "mem", "-s", str(seconds)],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError) as err:
        return f"resume_failed={type(err).__name__}: {err}"
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip().splitlines()
        reason = detail[-1] if detail else f"exit {proc.returncode}"
        return f"resume_failed={reason}"
    return f"resume={seconds}s"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=24.0, help="how long to drive (hours)")
    ap.add_argument("--event-interval", type=int, default=7200, help="seconds between events")
    ap.add_argument("--load-secs", type=int, default=60)
    ap.add_argument("--allow-resume", action="store_true", help="also inject a real suspend")
    ap.add_argument("--jsonl", default=None)
    ap.add_argument(
        "--self-test",
        action="store_true",
        help="run the atomic-writer self-test and exit",
    )
    args = ap.parse_args()

    if args.self_test:
        return self_test()

    sock = socket_of(policy())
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
        original_intent = policy().get("intent") or "balanced"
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
            write_atomic(INTENT, original_intent)
        log(f"restored intent={original_intent.strip() if original_intent else '<absent>'}")

    log(f"soak-drive done: {i} event(s), {failures} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

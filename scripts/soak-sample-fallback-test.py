#!/usr/bin/env python3
"""soak-sample fallback self-test (round 27 S3).

An executor built before `StateTelemetry`/`Snapshot` answers the unknown `snapshot` command
with a LEGAL `{"reply":"refused"}`. The sampler used to accept that as a snapshot and write
`reachable=true` with empty temperatures. This test drives the real sampler against a fake
socket that refuses `snapshot` but answers `status` + `state`, and asserts the row says
`read=two-requests` with all five temperatures.

Usage: python3 soak-sample-fallback-test.py   (exit 0 = pass)
"""
from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SAMPLER = ROOT / "soak-sample.py"


def serve_once(path: Path, replies: dict[str, dict]) -> threading.Thread:
    """Answer each accepted connection from `replies` keyed by the request's command."""

    def run() -> None:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
            server.bind(str(path))
            server.listen(8)
            # Two requests are expected (status + state); allow a couple of retries.
            for _ in range(8):
                conn, _ = server.accept()
                with conn:
                    data = b""
                    while True:
                        chunk = conn.recv(65536)
                        if not chunk:
                            break
                        data += chunk
                    try:
                        command = json.loads(data.decode()).get("command", "")
                    except ValueError:
                        command = ""
                    reply = replies.get(command, {"reply": "refused", "note": "unknown"})
                    conn.sendall(json.dumps(reply).encode() + b"\n")

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="soak-fallback-") as tmp:
        tmpdir = Path(tmp)
        sock = tmpdir / "control.sock"
        replies = {
            "snapshot": {"reply": "refused", "note": "unknown command"},
            "status": {
                "reply": "status",
                "mode": "live",
                "authoritative": True,
                "fan": "auto:quiet",
                "ppd": "balanced",
                "limits": None,
                "power_watts": None,
            },
            "state": {
                "reply": "state",
                "state": {
                    "temperatures_c": {
                        "memory": 35.5,
                        "skin1": 32.25,
                        "skin2": 31.0,
                        "vr": 38.5,
                        "charger1": 30.0,
                    },
                    "aml": {"CEFM": "0x0", "EPLE": "0x1"},
                    "platform": {},
                },
            },
        }
        serve_once(sock, replies)
        fake_sv = tmpdir / "sv"
        fake_sv.write_text(
            "#!/usr/bin/env bash\n"
            f"printf '%s\\n' '{{\"control\":\"sv\",\"socket\":\"{sock}\"}}'\n"
        )
        fake_sv.chmod(0o755)
        jsonl = tmpdir / "row.jsonl"
        env = dict(os.environ, SV_SOAK_SV_BIN=str(fake_sv))
        run = subprocess.run(
            [sys.executable, str(SAMPLER), "--jsonl", str(jsonl)],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if run.returncode != 0:
            print(f"FAIL: sampler exited {run.returncode}: {run.stderr}", file=sys.stderr)
            return 1
        row = json.loads(jsonl.read_text().splitlines()[-1])
        temps = row.get("temps_c") or {}
        problems = []
        if row.get("read") != "two-requests":
            problems.append(f"read={row.get('read')!r}")
        if row.get("reachable") is not True:
            problems.append(f"reachable={row.get('reachable')!r}")
        if row.get("t_max_c") is None:
            problems.append("t_max_c is null")
        if set(temps) != {"memory", "skin1", "skin2", "vr", "charger1"}:
            problems.append(f"temps={sorted(temps)}")
        if row.get("claim") != "auto:quiet":
            problems.append(f"claim={row.get('claim')!r}")
        if problems:
            print(f"FAIL: {', '.join(problems)}", file=sys.stderr)
            print(json.dumps(row), file=sys.stderr)
            return 1
        print(
            "soak-sample fallback OK: read=two-requests, "
            f"t_max={row['t_max_c']}, temps={len(temps)}"
        )
        return 0


if __name__ == "__main__":
    sys.exit(main())

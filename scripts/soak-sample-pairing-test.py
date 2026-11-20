#!/usr/bin/env python3
"""TASKS r162 S3: the soak sampler must not pair a policy snapshot with a later executor
claim across a transition (`sv fan-speed 0` between the two reads).

Runs the REAL sampler against a fake socket and a fake `sv` whose policy output can change
between the first and second call. Three cases:

* released on both reads -> a row is written with fan_source=released;
* manual on the first, released on the second -> the row is DROPPED (not manual_zero);
* manual on both -> a row is written with fan_source=manual (a real marker still judges).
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


def serve_once(path: Path, status: dict, state: dict) -> threading.Thread:
    def run() -> None:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
            server.bind(str(path))
            server.listen(4)
            conn, _ = server.accept()
            with conn:
                data = b""
                while True:
                    chunk = conn.recv(65536)
                    if not chunk:
                        break
                    data += chunk
                conn.sendall(
                    json.dumps(
                        {"reply": "snapshot", "status": status, "state": state}
                    ).encode()
                    + b"\n"
                )

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread


def run_case(tmp: Path, mode: str) -> tuple[subprocess.CompletedProcess, list[dict]]:
    sock = tmp / "control.sock"
    status = {
        "reply": "status",
        "mode": "live",
        "authoritative": True,
        "fan": "override:0",
        "ppd": None,
        "limits": None,
        "power_watts": 1.5,
        "effective_tier": "balanced",
    }
    state = {
        "temperatures_c": {
            "memory": 35.5,
            "skin1": 32.25,
            "skin2": 31.0,
            "vr": 38.5,
            "charger1": 30.0,
        },
        "aml": {"CEFM": "0x0", "EPLE": "0x1"},
        "platform": {},
    }
    serve_once(sock, status, state)

    fake = tmp / "sv"
    counter = tmp / "sv-count"
    fake.write_text(
        "#!/bin/sh\n"
        "case \"$1\" in\n"
        "  policy)\n"
        f"    n=$(cat {counter} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {counter}\n"
        f"    case {mode} in\n"
        "      change) if [ \"$n\" -ge 2 ]; then src=released; else src=manual; fi ;;\n"
        "      manual) src=manual ;;\n"
        "      *) src=released ;;\n"
        "    esac\n"
        f"    echo '{{\"control\":\"sv\",\"socket\":\"{sock}\",\"fan_source\":\"'$src'\",\"manual_fan\":\"inactive\"}}' ;;\n"
        "  *) echo '{}' ;;\n"
        "esac\n"
    )
    fake.chmod(0o755)
    jsonl = tmp / "row.jsonl"
    env = dict(os.environ, SV_SOAK_SV_BIN=str(fake))
    proc = subprocess.run(
        [sys.executable, str(SAMPLER), "--jsonl", str(jsonl)],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    rows = []
    if jsonl.exists():
        rows = [json.loads(line) for line in jsonl.read_text().splitlines() if line]
    return proc, rows


def main() -> int:
    failures = []
    with tempfile.TemporaryDirectory(prefix="soak-pair-") as tmpdir:
        base = Path(tmpdir)
        for mode, want_rows, want_source in [
            ("released", 1, "released"),
            ("change", 0, None),
            ("manual", 1, "manual"),
        ]:
            d = base / mode
            d.mkdir()
            proc, rows = run_case(d, mode)
            if proc.returncode != 0:
                failures.append(f"{mode}: sampler exit {proc.returncode}: {proc.stderr}")
                continue
            if len(rows) != want_rows:
                failures.append(f"{mode}: {len(rows)} rows, want {want_rows}: {proc.stderr}")
                continue
            if want_source is not None and rows[0].get("fan_source") != want_source:
                failures.append(f"{mode}: fan_source={rows[0].get('fan_source')!r}")
            if mode == "change" and "row dropped" not in proc.stderr:
                failures.append("change: no 'row dropped' message")
    if failures:
        print("SOAK PAIRING FAILED", file=sys.stderr)
        for line in failures:
            print(f"  {line}", file=sys.stderr)
        return 1
    print("SOAK PAIRING OK (released kept; changed dropped; manual kept)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

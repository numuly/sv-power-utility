#!/usr/bin/env python3
"""TASKS r162 S3 / r163 S3: the soak sampler must not pair a policy snapshot with a later
executor claim across a transition (`sv fan-speed 0` between the two reads).

Runs the REAL sampler against a fake socket and a fake `sv`. The fixture now matches the
field: a real manual marker is `manual_fan=active` with a positive `override:<duty>`, while
a release is `released`/`inactive` + `override:0`.
"""
from __future__ import annotations

import importlib.util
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
VERDICT = ROOT / "soak-verdict.py"


def load_verdict():
    spec = importlib.util.spec_from_file_location("soak_verdict", VERDICT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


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
                    json.dumps({"reply": "snapshot", "status": status, "state": state}).encode()
                    + b"\n"
                )

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread


def run_case(tmp: Path, case: dict) -> tuple[subprocess.CompletedProcess, list[dict]]:
    sock = tmp / "control.sock"
    status = {
        "reply": "status",
        "mode": "live",
        "authoritative": True,
        "fan": case["claim"],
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
        'case "$1" in\n'
        "  policy)\n"
        f'    n=$(cat {counter} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {counter}\n'
        '    if [ "$n" -ge 2 ]; then\n'
        f'      src={case["source2"]}; marker={case["marker2"]}\n'
        "    else\n"
        f'      src={case["source1"]}; marker={case["marker1"]}\n'
        "    fi\n"
        f'    echo \'{{"control":"sv","socket":"{sock}","fan_source":"\'$src\'","manual_fan":"\'$marker\'"}}\' ;;\n'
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
    cases = [
        {
            "name": "released",
            "source1": "released",
            "marker1": "inactive",
            "source2": "released",
            "marker2": "inactive",
            "claim": "override:0",
            "rows": 1,
            "want_source": "released",
            "want_claim": "override:0",
        },
        {
            "name": "manual",
            "source1": "manual",
            "marker1": "active",
            "source2": "manual",
            "marker2": "active",
            "claim": "override:40",
            "rows": 1,
            "want_source": "manual",
            "want_claim": "override:40",
        },
        {
            "name": "change",
            "source1": "manual",
            "marker1": "active",
            "source2": "released",
            "marker2": "inactive",
            "claim": "override:0",
            "rows": 0,
            "want_source": None,
            "want_claim": None,
        },
        {
            "name": "manual-move",
            "source1": "manual",
            "marker1": "active",
            "source2": "manual",
            "marker2": "active",
            "claim": "override:60",
            "rows": 1,
            "want_source": "manual",
            "want_claim": "override:60",
        },
    ]
    verdict = load_verdict()
    failures = []
    with tempfile.TemporaryDirectory(prefix="soak-pair-") as tmpdir:
        base = Path(tmpdir)
        for case in cases:
            d = base / case["name"]
            d.mkdir()
            proc, rows = run_case(d, case)
            name = case["name"]
            if proc.returncode != 0:
                failures.append(f"{name}: sampler exit {proc.returncode}: {proc.stderr}")
                continue
            if len(rows) != case["rows"]:
                failures.append(f"{name}: {len(rows)} rows, want {case['rows']}: {proc.stderr}")
                continue
            if not rows:
                if "row dropped" not in proc.stderr:
                    failures.append(f"{name}: no 'row dropped' message")
                continue
            row = rows[0]
            if row.get("fan_source") != case["want_source"]:
                failures.append(f"{name}: fan_source={row.get('fan_source')!r}")
            if row.get("claim") != case["want_claim"]:
                failures.append(f"{name}: claim={row.get('claim')!r}")
            # A real manual marker must NOT be judged as manual_zero.
            if name == "manual":
                manual_auto, manual_zero, _, _ = verdict.ownership_conflicts(rows)
                if manual_zero:
                    failures.append("manual: the fixture is manual_zero, not a real marker")
                if manual_auto:
                    failures.append("manual: unexpected manual_auto")
    if failures:
        print("SOAK PAIRING FAILED", file=sys.stderr)
        for line in failures:
            print(f"  {line}", file=sys.stderr)
        return 1
    print("SOAK PAIRING OK (released 0; manual 40 kept; changed dropped; manual 40->60 kept)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""double-write-compare.py — DESIGN §13.5 step 2 (双写对拍).

nagi-hw takes the EC write path while the Python executor stops writing but stays
installed, and the EC effect per command is compared against the Python baseline.

The single-writer invariant is the whole point, so the order is not incidental:

  1. stop nagi.service (during the comparison it would be a THIRD writer: it writes the
     curve through whatever socket it is pointed at);
  2. stop panafanpwrd-ppd.service -- which, via `Requires=`, also closes
     panafanpwrd-resume.service (ROADMAP §13.1). The sentinel timer is stopped too, so a
     fallback trip cannot bring a second writer up mid-measurement; with the governor
     inactive the sentinel would not trip anyway, but relying on that would be luck;
  3. start nagi-hw --live on a private socket (its startup guard re-checks that nobody
     else answers);
  4. WRITE PROOF: set-fan-speed 60 -> state.aml.PEN1. PEN1 is a READABLE AML mirror, so
     this proves the write landed -- the curve (0x79) is write-only and cannot prove it;
  5. EFFECT COMPARISON: set-power-limits 6/6 through each executor, measuring the
     delivered power under an 8-thread RAPL window (the C0 instrument);
  6. restore everything in a finally, with a receipt.

Usage: sudo python3 double-write-compare.py [--reps 2] [--secs 10]
Exit: 0 when the write proof holds and the effects agree within the pooled spread.
"""
import argparse
import json
import signal
import socket
import statistics
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SHADOW_BIN = ROOT / "target" / "debug" / "nagi-hw"
BENCH = ROOT / "scripts" / "bench-sv1.py"
EVID = Path("/root/sv1/ec/evidence")
PY_SOCK = "/run/panafanpwr.sock"
PY_UNIT = "panafanpwrd-ppd.service"
GOV_UNIT = "nagi.service"
SENTINEL_TIMER = "nagi-sentinel.timer"


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def ask(path: str, payload: str, timeout: float = 10.0) -> str:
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
    return data.decode().strip()


def measure(label: str, secs: int, settle: int, jsonl: Path) -> dict:
    sh(f"python3 {BENCH} measure --label {label} --secs {secs} --settle {settle} --cpu 8 "
       f"--jsonl {jsonl}")
    last = None
    for line in jsonl.read_text().splitlines():
        rec = json.loads(line)
        if rec["label"] == label:
            last = rec
    if last is None:
        raise RuntimeError(f"no measurement for {label}")
    return last


class Machine:
    """Owns the machine's writer arrangement and always puts it back.

    Exactly ONE writer process exists at any instant: nagi-hw live and the Python executor
    never run at the same time. That is the arrangement the invariant is about -- keeping
    both alive and merely not talking to one of them would leave the invariant resting on
    traffic discipline instead of on the setup.
    """

    def __init__(self) -> None:
        self.sock = Path("/tmp/n2-live.sock")
        self.log = Path("/tmp/n2-live.log")
        self.proc = None
        self.original_spp = sh("powerprofilesctl get") or "power-balance"

    def _spawn(self) -> None:
        for path in (self.sock, self.log):
            path.unlink(missing_ok=True)
        self.proc = subprocess.Popen(
            [str(SHADOW_BIN), "--live", "--socket", str(self.sock), "--log", str(self.log)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.sock.exists():
                return
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"nagi-hw --live refused to start: {self.proc.stderr.read().strip()}"
                )
            time.sleep(0.1)
        raise RuntimeError("nagi-hw --live did not create its socket")

    def stop_live(self) -> None:
        """Stop nagi-hw, so the Python arm runs with exactly one writer process."""
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None
        self.sock.unlink(missing_ok=True)

    def start_live(self) -> None:
        self._spawn()

    def __enter__(self):
        for unit in (SENTINEL_TIMER, GOV_UNIT, PY_UNIT):
            sh(f"systemctl stop {unit}")
        time.sleep(1)
        self._spawn()
        return self

    def __exit__(self, *exc) -> None:
        self.stop_live()
        # Never leave the machine without an executor: the Python unit comes back first,
        # then the governor, then the sentinel.
        for unit in (PY_UNIT, GOV_UNIT, SENTINEL_TIMER):
            sh(f"systemctl start {unit}")
        time.sleep(3)
        sh("/usr/local/bin/nagi fan-speed 0")
        sh("/usr/local/bin/nagi pl --reset")
        # Restarting the Python executor resets the system profile to its startup value,
        # so the operator's profile is restored explicitly.
        sh(f"powerprofilesctl set {self.original_spp}")
        self.log.unlink(missing_ok=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--reps", type=int, default=2)
    ap.add_argument("--secs", type=int, default=10)
    ap.add_argument("--settle", type=int, default=8)
    args = ap.parse_args()

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    jsonl = EVID / f"nagi-hw-double-write-{stamp}.jsonl"
    jsonl.unlink(missing_ok=True)
    results: dict = {"at": stamp, "reps": args.reps}

    with Machine() as m:
        print(f"writers stopped; nagi-hw --live on {m.sock}")

        # --- 4) write proof: PEN1 is readable, so this proves the write landed ---------
        ask(str(m.sock), '{"command":"set-fan-speed","value":60}')
        pen_over = json.loads(ask(str(m.sock), '{"command":"state"}'))["state"]["aml"]["PEN1"]
        ask(str(m.sock), '{"command":"release-fan-speed"}')
        pen_released = json.loads(ask(str(m.sock), '{"command":"state"}'))["state"]["aml"]["PEN1"]
        results["write_proof"] = {
            "pen1_after_set_60": pen_over,
            "pen1_after_release": pen_released,
            "pass": pen_over == "0x3c" and pen_released == "0x0",
        }
        print(f"write proof: PEN1 {pen_over} -> {pen_released}")

        # --- 5) effect comparison -----------------------------------------------------
        # The uncapped baseline comes FIRST: once either arm has written a custom PL, the
        # EC holds it until something resets it, so "uncapped" is only meaningful before
        # the first write.
        uncapped = [measure(f"uncapped-r{i}", args.secs, args.settle, jsonl)
                    for i in range(1, args.reps + 1)]

        # nagi-hw's arm: WRITE THE CAP FIRST, then measure. (Run 1 measured without ever
        # writing it through nagi-hw, so it measured the uncapped state -- the defect the
        # verdict exposed as "not below uncapped".)
        ask(str(m.sock), '{"command":"set-power-limits","pl1":6,"pl2":6}')
        nagi_hw = [measure(f"nagi-hw-pl6-r{i}", args.secs, args.settle, jsonl)
                   for i in range(1, args.reps + 1)]

        # Strict alternation: nagi-hw goes away before the Python executor comes back, so
        # exactly one writer process exists at every instant.
        m.stop_live()
        sh(f"systemctl start {PY_UNIT}")
        time.sleep(4)
        ask(PY_SOCK, '{"command":"set-power-limits","pl1":6,"pl2":6}')
        python_arm = [measure(f"python-pl6-r{i}", args.secs, args.settle, jsonl)
                      for i in range(1, args.reps + 1)]
        sh(f"systemctl stop {PY_UNIT}")
        time.sleep(1)

    def band(rows: list[dict]) -> tuple[float, float, float]:
        vals = [r["power_w"] for r in rows]
        return statistics.mean(vals), min(vals), max(vals)

    u = band(uncapped)
    p = band(python_arm)
    n = band(nagi_hw)
    spread = max(p[2] - p[1], n[2] - n[1])
    delta = abs(p[0] - n[0])
    both_capped = (p[0] < u[0] - spread) and (n[0] < u[0] - spread)
    results["power"] = {
        "uncapped": u, "python_pl6": p, "nagi_hw_pl6": n,
        "spread": round(spread, 2), "delta": round(delta, 2),
        "within_spread": delta <= spread, "both_below_uncapped": both_capped,
        "pass": delta <= spread and both_capped,
    }
    with jsonl.open("a") as fh:
        fh.write(json.dumps({"summary": results}, ensure_ascii=False) + "\n")

    print()
    print(f"uncapped      : {u[0]:.2f} W [{u[1]:.2f},{u[2]:.2f}]")
    print(f"python  PL=6  : {p[0]:.2f} W [{p[1]:.2f},{p[2]:.2f}]")
    print(f"nagi-hw PL=6  : {n[0]:.2f} W [{n[1]:.2f},{n[2]:.2f}]")
    print(f"delta {delta:.2f} W vs pooled spread {spread:.2f} W -> "
          f"{'within' if delta <= spread else 'OUTSIDE'}")
    print(f"both below uncapped: {both_capped}")
    print()
    print(f"WRITE PROOF : {'PASS' if results['write_proof']['pass'] else 'FAIL'}")
    print(f"EFFECT EQUIV: {'PASS' if results['power']['pass'] else 'FAIL'}")
    print(f"evidence: {jsonl}")
    return 0 if (results["write_proof"]["pass"] and results["power"]["pass"]) else 1


if __name__ == "__main__":
    sys.exit(main())

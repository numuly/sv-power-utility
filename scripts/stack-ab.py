#!/usr/bin/env python3
"""stack-ab.py — E6: an interleaved A/B across the two STACKS, not across policies.

Why this exists (ROADMAP §18.4): the first E6 attempt compared freshly-measured numbers
against C0's *recorded* ones. That cannot work on this machine, whose temperature at a
given power drifts run to run -- which is exactly why bench-ab.py interleaves its arms.
bench-ab.py interleaves *policies within one stack*; it has no stack dimension. This does:

  stack "old" = the pre-E1 governor (legacy protocol) + the deployed Python executor
  stack "new" = the current governor (typed protocol)     + sv-hw

Both run the SAME policy (no PL control: the firmware eco limit stays in force), so any
difference is the stack swap.

Controls this adds over the first attempt, each because its absence made that attempt
unusable:
  * arms are INTERLEAVED old,new,old,new -- not compared against a number from another day;
  * the CURVE is controlled and RECORDED per run: the governor's initial target comes from
    the executor's claim, so the curve is written before the governor starts, and the claim
    is captured at measurement time so the comparison can be checked for curve equality
    (pin_curve() pins the executor's claim, NOT the governor's desired -- that was defect 2);
  * the settle/window match C0's protocol (--secs 25 --settle 70), not the defaults.

The single-writer invariant holds throughout: every arm stops the other stack first, and
the Python units are left DISABLED afterwards (they are only enabled inside the old arm).

Usage: sudo python3 stack-ab.py [--reps 2] [--secs 25] [--settle 70]
Exit: 0 when the comparison completes; the verdict prints whether E6 holds.
"""
import argparse
import json
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH = ROOT / "scripts" / "bench-sv.py"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from soak_common import evidence_dir  # noqa: E402

EVID = evidence_dir()
CONF = Path("/etc/sv.conf")
BACKUP_BIN = Path("/root/sv-v2-backup/usr/local/bin")

HW_UNIT = "sv-hw.service"
PY_UNIT = "panafanpwrd-ppd.service"
PY_RESUME = "panafanpwrd-resume.service"
GOV_UNIT = "sv.service"
SENTINEL = "sv-sentinel.timer"
HW_SOCK = "/run/sv/control.sock"
PY_SOCK = "/run/panafanpwr.sock"


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def ask(path: str, payload: str, timeout: float = 15.0) -> dict:
    import socket as sk

    s = sk.socket(sk.AF_UNIX, sk.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(path)
        s.sendall(payload.encode() + b"\n")
        s.shutdown(sk.SHUT_WR)
        data = b""
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            data += chunk
    finally:
        s.close()
    return json.loads(data.decode())


def claim_of(sock: str) -> str:
    """The executor's claim, in whichever dialect that stack speaks."""
    reply = ask(sock, '{"command":"status"}')
    return reply.get("fan") or reply.get("value", {}).get("fan", "?")


def pre_e1_binary() -> Path:
    found = sorted(BACKUP_BIN.glob("sv.pre-e1-*"))
    if not found:
        sys.exit("no pre-E1 governor backup found (needed for the old stack)")
    return found[-1]


class Stacks:
    """Arranges one stack at a time and always puts the taken-over one back."""

    def __init__(self) -> None:
        # Copy the live binary ASIDE first. The old arm installs the pre-E1 binary over
        # /usr/local/bin/sv, so "restoring" from that path puts the OLD one back -- which
        # is exactly what the first run of this instrument did, leaving a legacy governor
        # that could not talk to sv-hw. Same class of mistake as deploy.sh's save(),
        # which skips an existing target and so never snapshots the binary it overwrites.
        self.new_bin = Path(tempfile.mkdtemp(prefix="stack-ab-")) / "sv"
        shutil.copy2("/usr/local/bin/sv", self.new_bin)
        self.old_bin = pre_e1_binary()
        self.installed = None

    def _point_governor_at(self, sock: str) -> None:
        """Rewrite EVERY socket line.

        Replacing only the first one silently leaves a stale override whenever the file
        has a duplicate key -- which it did, because takeover.sh used to append a second
        [governor] block. That is exactly how the first run of this instrument pointed the
        old stack's governor at the new socket and measured a blind governor.
        """
        lines = []
        seen = False
        for line in CONF.read_text().splitlines():
            if line.strip().startswith("socket") and "=" in line:
                lines.append(f"socket = {sock}" if not seen else "# duplicate removed")
                seen = True
            else:
                lines.append(line)
        if not seen:
            lines.append(f"socket = {sock}")
        CONF.write_text("\n".join(lines) + "\n")

    def arrange(self, stack: str) -> None:
        """Make exactly one writer exist, of the requested stack."""
        for unit in (SENTINEL, GOV_UNIT, HW_UNIT, PY_UNIT):
            sh(f"systemctl stop {unit}")
        sh(f"systemctl disable {PY_UNIT} {PY_RESUME}")
        time.sleep(1)
        if stack == "old":
            sh(f"systemctl enable {PY_UNIT} >/dev/null 2>&1")
            sh(f"systemctl start {PY_UNIT}")
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and not Path(PY_SOCK).exists():
                time.sleep(0.2)
            if not Path(PY_SOCK).exists():
                raise RuntimeError("the Python executor did not come up")
            self.installed = self.old_bin
            sh(f"install -m 0755 {self.old_bin} /usr/local/bin/sv")
            self._point_governor_at(PY_SOCK)
        else:
            self.installed = self.new_bin
            sh(f"install -m 0755 {self.new_bin} /usr/local/bin/sv")
            self._point_governor_at(HW_SOCK)
            sh(f"systemctl start {HW_UNIT}")
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and not Path(HW_SOCK).exists():
                time.sleep(0.2)
            if not Path(HW_SOCK).exists():
                raise RuntimeError("sv-hw did not come up")
        # The curve is a CONTROLLED variable: write it before the governor starts, because
        # the governor seeds its target from the executor's claim.
        sock = PY_SOCK if stack == "old" else HW_SOCK
        if stack == "old":
            ask(sock, '{"command":"fan-speed","value":0}')
            ask(sock, '{"command":"fan-profile","name":"cool"}')
        else:
            ask(sock, '{"command":"release-fan-speed"}')
            ask(sock, '{"command":"set-fan-profile","name":"cool"}')
        sh(f"systemctl start {GOV_UNIT}")
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            log = sh(f"journalctl -u {GOV_UNIT} --since '-1min' --no-pager | tail -3")
            if "reachable again" in log or "reconcile" in log:
                break
            time.sleep(1)

    def restore(self) -> None:
        """Back to the taken-over stack, with the Python units disabled again."""
        sh(f"systemctl stop {PY_UNIT} {GOV_UNIT} {HW_UNIT}")
        sh(f"systemctl disable {PY_UNIT} {PY_RESUME}")
        sh(f"install -m 0755 {self.new_bin} /usr/local/bin/sv")
        self._point_governor_at(HW_SOCK)
        sh(f"systemctl start {HW_UNIT} {GOV_UNIT} {SENTINEL}")
        time.sleep(2)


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


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--reps", type=int, default=2)
    ap.add_argument("--secs", type=int, default=25)
    ap.add_argument("--settle", type=int, default=70)
    ap.add_argument("--jsonl", default=None, help="output jsonl (default: $SV_EVIDENCE_DIR)")
    args = ap.parse_args()

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    jsonl = Path(args.jsonl) if args.jsonl else EVID / f"stack-ab-{stamp}.jsonl"
    jsonl.unlink(missing_ok=True)
    rows: dict = {"at": stamp, "secs": args.secs, "settle": args.settle, "runs": []}
    stacks = Stacks()

    schedule = ["old", "new"] * args.reps
    try:
        for i, stack in enumerate(schedule, 1):
            print(f"[{i}/{len(schedule)}] stack={stack}")
            stacks.arrange(stack)
            sock = PY_SOCK if stack == "old" else HW_SOCK
            m = measure(f"{stack}-r{i}", args.secs, args.settle, jsonl)
            claim = claim_of(sock)
            rows["runs"].append(
                {"stack": stack, "power_w": m["power_w"], "temp_c": m["t_pkg"]["mean"],
                 "mhz": m.get("mhz", {}).get("mean") if isinstance(m.get("mhz"), dict) else m.get("mhz"),
                 "claim": claim}
            )
            print(f"    power={m['power_w']} t_pkg={m['t_pkg']['mean']} claim={claim}")
    finally:
        stacks.restore()
        jsonl.open("a").write(json.dumps(rows, ensure_ascii=False) + "\n")

    old = [r for r in rows["runs"] if r["stack"] == "old"]
    new = [r for r in rows["runs"] if r["stack"] == "new"]
    if not old or not new:
        print("incomplete: need at least one run per stack")
        return 1

    def band(rs):
        p = [r["power_w"] for r in rs]
        t = [r["temp_c"] for r in rs]
        return statistics.mean(p), min(p), max(p), statistics.mean(t), min(t), max(t)

    op, opmin, opmax, ot, otmin, otmax = band(old)
    np_, npmin, npmax, nt, ntmin, ntmax = band(new)
    spread = max(opmax - opmin, npmax - npmin, otmax - otmin, ntmax - ntmin)
    dp, dt = abs(op - np_), abs(ot - nt)
    claims_old = {r["claim"] for r in old}
    claims_new = {r["claim"] for r in new}
    curve_controlled = len(claims_old) == 1 and claims_old == claims_new

    print()
    print(f"old stack : {op:.2f} W [{opmin:.2f},{opmax:.2f}]   {ot:.2f} C [{otmin:.2f},{otmax:.2f}]")
    print(f"new stack : {np_:.2f} W [{npmin:.2f},{npmax:.2f}]   {nt:.2f} C [{ntmin:.2f},{ntmax:.2f}]")
    print(f"delta     : {dp:.2f} W / {dt:.2f} C   vs pooled spread {spread:.2f}")
    print(f"curve     : old={sorted(claims_old)} new={sorted(claims_new)} -> "
          f"{'controlled' if curve_controlled else 'NOT controlled (comparison invalid)'}")
    verdict = curve_controlled and dp <= spread and dt <= spread
    print()
    print(f"E6 (no regression): {'HOLDS' if verdict else 'NOT SHOWN'}")
    print(f"evidence: {jsonl}")
    return 0 if verdict else 1


if __name__ == "__main__":
    sys.exit(main())

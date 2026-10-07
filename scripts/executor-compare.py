#!/usr/bin/env python3
"""shadow-compare.py — the DESIGN §13.5 step-1 acceptance instrument.

Runs the Rust shadow executor beside the deployed Python executor and compares what
each reports for the SAME request, so "影子期决策/输入 100% 一致" has a computed,
re-runnable verdict instead of a claim.

WHY THE SAMPLING IS SEQUENTIAL, NOT CONCURRENT
  /proc/acpi/call is a two-step write-expression-then-read. Two processes reading it at
  the same instant can read each other's result, which is exactly why the EC must keep
  ONE serialized accessor (DESIGN §1.2-7). "并行" in §13.5 therefore means both running
  side by side over time, never both reading at the same instant. This harness enforces
  that, RECORDS it (max_concurrency must be 1), and --race-probe exists to show what the
  rule protects against.

WHAT IS COMPARED (and what deliberately is not) is printed by --mapping; the short form:
  comparable      : state temperatures_c / aml / platform  (same EC reads, same meaning)
  not comparable  : the legacy {"ok","item","value"} envelope vs the typed {"reply",...}
                    envelope (criterion E1 IS that difference, not a defect), the
                    executor's PPD/DPTF view, and nagi-hw's authoritative flag (it is
                    shadow: it must say false)
  checked as pairs: the deployed fan CLAIM ("auto:*" / "override:N") vs the EC-side PEN1

Usage:
  sudo python3 shadow-compare.py [--samples 20] [--socket PATH] [--log PATH]
                                 [--jsonl PATH] [--mapping] [--race-probe SECS]
                                 [--from-log PATH]
Exit: 0 when every comparable field agrees in 100% of paired samples, 1 otherwise.
"""
import argparse
import json
import signal
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SHADOW_BIN = ROOT / "target" / "debug" / "nagi-hw"
DEPLOYED_SOCK = "/run/panafanpwr.sock"
EVID = Path("/root/sv1/ec/evidence")
TEMP_TOLERANCE_C = 0.5
COMPARABLE_STATE_FIELDS = ("aml", "platform")   # must match exactly
TEMPERATURE_FIELD = "temperatures_c"            # must match within tolerance


def ask(path: str, payload: str, timeout: float = 10.0) -> tuple:
    """One request on one socket. Returns (reply, elapsed_ms)."""
    started = time.monotonic()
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
    return data.decode().strip(), (time.monotonic() - started) * 1000.0


class Concurrency:
    """Records how many EC requests were in flight at once.

    The harness is sequential by construction, so this is the PROOF of that rather than
    a hope: it must read 1.
    """

    def __init__(self) -> None:
        self.in_flight = 0
        self.max_seen = 0

    def enter(self) -> None:
        self.in_flight += 1
        self.max_seen = max(self.max_seen, self.in_flight)

    def exit(self) -> None:
        self.in_flight -= 1


class ShadowServer:
    def __init__(self, sock: Path, log: Path) -> None:
        self.sock, self.log, self.proc = sock, log, None

    def __enter__(self):
        for path in (self.sock, self.log):
            path.unlink(missing_ok=True)
        self.proc = subprocess.Popen(
            [str(SHADOW_BIN), "--socket", str(self.sock), "--log", str(self.log)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            if self.sock.exists():
                return self
            if self.proc.poll() is not None:
                raise RuntimeError(f"nagi-hw exited early with {self.proc.returncode}")
            time.sleep(0.1)
        raise RuntimeError("nagi-hw did not create its socket within 10 s")

    def __exit__(self, *exc) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.sock.unlink(missing_ok=True)


def sample_once(conc: Concurrency, shadow_sock: Path) -> dict:
    """One paired sample: deployed first, then shadow, strictly one at a time."""
    conc.enter()
    deployed_state, t_dep = ask(DEPLOYED_SOCK, '{"command":"state"}')
    conc.exit()
    conc.enter()
    shadow_state, t_sha = ask(str(shadow_sock), '{"command":"state"}')
    conc.exit()
    conc.enter()
    deployed_status, _ = ask(DEPLOYED_SOCK, '{"command":"status"}')
    conc.exit()
    conc.enter()
    shadow_status, _ = ask(str(shadow_sock), '{"command":"status"}')
    conc.exit()
    return {
        "at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "deployed_state": deployed_state,
        "shadow_state": shadow_state,
        "deployed_status": deployed_status,
        "shadow_status": shadow_status,
        "deployed_ms": round(t_dep, 2),
        "shadow_ms": round(t_sha, 2),
    }


def unwrap_state(reply: str, side: str) -> dict:
    obj = json.loads(reply)
    return obj["value"] if side == "deployed" else obj["state"]


def unwrap_fan(reply: str) -> str:
    return json.loads(reply)["value"]["fan"]


def pen1(state_reply: str) -> str:
    """The EC-side override, read from the shadow's STATE reply.

    Note the trap this function exists to avoid: the shadow's `status` reply carries
    only {reply, mode, authoritative} -- the AML block is in `state`. Reading PEN1
    from `status` raises KeyError (found by running the harness, not by reading it).
    """
    return unwrap_state(state_reply, "shadow")["aml"]["PEN1"]


def compare(samples: list) -> dict:
    n = len(samples)
    exact = {f: 0 for f in COMPARABLE_STATE_FIELDS}
    temp_ok = 0
    max_delta = 0.0
    worst = None
    diverging = []
    claim_ok = 0
    claim_diverging = []
    for i, s in enumerate(samples):
        dep = unwrap_state(s["deployed_state"], "deployed")
        sha = unwrap_state(s["shadow_state"], "shadow")
        for f in COMPARABLE_STATE_FIELDS:
            if dep.get(f) == sha.get(f):
                exact[f] += 1
            else:
                diverging.append({"sample": i, "field": f,
                                  "deployed": dep.get(f), "shadow": sha.get(f)})
        td, ts = dep[TEMPERATURE_FIELD], sha[TEMPERATURE_FIELD]
        if set(td) == set(ts) and all(
            (td[k] is None and ts[k] is None)
            or (td[k] is not None and ts[k] is not None and abs(td[k] - ts[k]) <= TEMP_TOLERANCE_C)
            for k in td
        ):
            temp_ok += 1
        deltas = {k: abs(td[k] - ts[k]) for k in td
                  if k in ts and td[k] is not None and ts[k] is not None}
        if deltas:
            k = max(deltas, key=deltas.get)
            if deltas[k] > max_delta:
                max_delta, worst = deltas[k], {"sample": i, "key": k,
                                               "deployed": td[k], "shadow": ts[k]}
        fan = unwrap_fan(s["deployed_status"])
        p1 = pen1(s["shadow_state"])
        expected = "0x0" if fan.startswith("auto") else hex(int(fan.split(":")[1]))
        if p1 == expected:
            claim_ok += 1
        else:
            claim_diverging.append({"sample": i, "fan": fan, "PEN1": p1, "expected": expected})
    return {
        "samples": n,
        "exact_agreement": {f: f"{exact[f]}/{n}" for f in COMPARABLE_STATE_FIELDS},
        "temperature_agreement": f"{temp_ok}/{n}",
        "max_temperature_delta_c": round(max_delta, 2),
        "worst_temperature": worst,
        "claim_pen1_agreement": f"{claim_ok}/{n}",
        "diverging_fields": diverging,
        "diverging_claims": claim_diverging,
        "pass": (n > 0 and temp_ok == n and claim_ok == n
                 and all(exact[f] == n for f in COMPARABLE_STATE_FIELDS)),
    }


def print_mapping() -> None:
    print("FIELD MAPPING (what is compared, and what deliberately is not)")
    print("  comparable, must match EXACTLY : state aml, state platform")
    print("  comparable, within 0.5 C       : state temperatures_c (5 EC50 registers)")
    print("  checked as a consistent PAIR   : deployed status.value.fan claim  <=>")
    print("                                   shadow state.aml.PEN1 (auto:* <=> 0x0)")
    print("  NOT comparable, by design:")
    print('    * envelope: deployed {"ok","item","value"} vs typed {"reply",...}')
    print("      -- that difference IS criterion E1 (one contract), not a defect.")
    print("    * deployed status mode/system_power_profile/profile_config: the Python")
    print("      executor's PPD/DPTF view; nagi-hw has no PPD backend in this slice.")
    print("    * shadow status.authoritative: must be false while the Python executor")
    print("      is still the writer; comparing it to anything would be meaningless.")
    print()


def print_summary(v: dict, conc: Concurrency) -> None:
    print(f"paired samples: {v['samples']}   max_concurrency: {conc.max_seen} (must be 1)")
    for f, a in v["exact_agreement"].items():
        print(f"  {f:<14} exact agreement: {a}")
    print(f"  temperatures   within {TEMP_TOLERANCE_C} C: {v['temperature_agreement']}"
          f"   max delta {v['max_temperature_delta_c']} C")
    print(f"  claim <=> PEN1 agreement: {v['claim_pen1_agreement']}")
    if v["diverging_fields"]:
        print(f"  DIVERGING FIELDS ({len(v['diverging_fields'])}):")
        for d in v["diverging_fields"][:5]:
            print(f"    {d}")
    if v["diverging_claims"]:
        print(f"  DIVERGING CLAIMS ({len(v['diverging_claims'])}):")
        for d in v["diverging_claims"][:5]:
            print(f"    {d}")
    print(f"VERDICT: {'AGREEMENT 100% -- PASS' if v['pass'] else 'DISAGREEMENT -- FAIL'}")


def race_probe(shadow_sock: Path, secs: float) -> dict:
    """Both executors read the EC simultaneously for secs, to show what serializing
    protects against. Records every reply verbatim; flags only what is objectively
    wrong (a parse failure or two physically distinct registers reading identically
    inside one reply).
    """
    import threading

    stop = time.monotonic() + secs
    replies = {"deployed": [], "shadow": []}
    errors = []

    def loop(path: str, side: str) -> None:
        while time.monotonic() < stop:
            try:
                reply, _ = ask(path, '{"command":"state"}', timeout=5.0)
                replies[side].append(reply)
            except Exception as exc:  # noqa: BLE001 - recorded verbatim, never hidden
                errors.append({"side": side, "error": f"{type(exc).__name__}: {exc}"})

    threads = [threading.Thread(target=loop, args=(DEPLOYED_SOCK, "deployed")),
               threading.Thread(target=loop, args=(str(shadow_sock), "shadow"))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    crossed, unparsable = [], []
    for side, rs in replies.items():
        for r in rs:
            try:
                st = unwrap_state(r, side)
            except Exception:  # noqa: BLE001
                unparsable.append({"side": side, "reply": r})
                continue
            t = st.get(TEMPERATURE_FIELD, {})
            if t.get("memory") is not None and t.get("memory") == t.get("skin1"):
                crossed.append({"side": side, "memory": t.get("memory"), "skin1": t.get("skin1")})
    return {
        "seconds": secs,
        "counts": {k: len(v) for k, v in replies.items()},
        "errors": errors,
        "unparsable": unparsable,
        "crossed_read_signatures": crossed,
        "note": "recorded verbatim either way: this probe shows why the harness samples "
                "sequentially; it does not have to find corruption to be valid",
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--samples", type=int, default=20)
    ap.add_argument("--socket", default="/tmp/shadow-compare.sock")
    ap.add_argument("--log", default=None, help="default: <jsonl>.shadow.log, archived with the run")
    ap.add_argument("--jsonl", default=None)
    ap.add_argument("--mapping", action="store_true", help="print the mapping and exit")
    ap.add_argument("--race-probe", type=float, default=0.0, metavar="SECS")
    ap.add_argument("--from-log", default=None, help="re-judge an existing JSONL, no sampling")
    args = ap.parse_args()

    if args.mapping:
        print_mapping()
        return 0

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    jsonl = Path(args.jsonl) if args.jsonl else EVID / f"nagi-hw-shadow-compare-{stamp}.jsonl"
    # The shadow server's own log is evidence, not scratch: default it NEXT TO the
    # JSONL so it is archived with the run. Leaving it at a fixed /tmp path would
    # make every run litter the same file (and the first version of this script did).
    log = Path(args.log) if args.log else jsonl.with_suffix(".shadow.log")
    sock = Path(args.socket)

    if args.from_log:
        rows = [json.loads(l) for l in Path(args.from_log).read_text().splitlines() if l.strip()]
        samples = [r for r in rows if "deployed_state" in r]
        v = compare(samples)
        conc = Concurrency()
        conc.max_seen = max((r.get("max_concurrency", 1) for r in samples), default=1)
        print_mapping()
        print_summary(v, conc)
        return 0 if v["pass"] else 1

    if not SHADOW_BIN.exists():
        sys.exit(f"{SHADOW_BIN} not built (cargo build -p nagi-hw)")

    conc = Concurrency()
    samples = []
    probe = None
    with ShadowServer(sock, log) as shadow:
        for _ in range(args.samples):
            samples.append(sample_once(conc, sock))
        if args.race_probe > 0:
            probe = race_probe(sock, args.race_probe)
        for s in samples:
            s["max_concurrency"] = conc.max_seen

    v = compare(samples)
    jsonl.parent.mkdir(parents=True, exist_ok=True)
    with jsonl.open("w") as fh:
        for s in samples:
            fh.write(json.dumps(s, ensure_ascii=False) + "\n")
        fh.write(json.dumps({"verdict": v, "max_concurrency": conc.max_seen,
                             "race_probe": probe, "at": stamp}, ensure_ascii=False) + "\n")

    print_mapping()
    print_summary(v, conc)
    if probe is not None:
        print("\nRACE PROBE (both executors reading the EC simultaneously):")
        print(json.dumps(probe, indent=2, ensure_ascii=False))
    print(f"\nevidence: {jsonl}\nshadow log: {log}")
    return 0 if v["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())

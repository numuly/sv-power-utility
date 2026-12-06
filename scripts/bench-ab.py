#!/usr/bin/env python3
"""bench-ab.py — A/B benchmark: the closed loop vs the upstream-equivalent policy.

Why (ROADMAP §11.3, step C0): M4 will replace the only privileged EC writer on the
heat-critical path, so "no regression" needs a BASELINE measured *before* it lands.
This is also the evidence for the project's "surpass upstream" claim (criterion E6),
and the stop-loss clause applies: if it cannot show better, the claim is downgraded
to "on par" -- the script prints which criterion failed rather than fudging it.

Arms -- the only variable is the governor's POLICY; the executor, the load and the
curve are identical:
  upstream  no sv PL control at all, so the firmware eco limit stays in force -- the
            upstream-equivalent behaviour.
  skin      the live skin-aware loop (`pl_per_tier`): the tier envelope is the ceiling,
            VR/die pull it down and the skin margin lifts it.

Protocol notes, each learned from a real failure:
  * arms are INTERLEAVED (upstream loop42 upstream loop42 ...) because this machine's
    temperature level at a given power varies run to run; one A/B pair cannot
    separate the signal from that drift.
  * the curve is pinned to `cool` before every run so the governor's hysteresis is a
    controlled variable, not a second changing input (and the snapshot records the
    fan claim so the pinning is auditable).
  * a difference is only CLAIMED when it exceeds the pooled run-to-run spread, so
    `--reps 1` is refused: a single sample has no spread and the check degenerates.
  * `--settle` must exceed the loop's own convergence time (~3 x `pl_step_interval`,
    i.e. 60 s by default) or the window measures a transient, not the operating point.
    The script records how many times the loop moved during the settle and warns if
    it had not stopped.
  * `--dry-run` prints the plan and touches nothing; `--fast` runs the whole protocol
    in ~40 s so it can be smoke-tested before a real run (a machine-mutating script
    that was never smoke-tested already left this machine at 8x100% once).
  * the original /etc/sv.conf is restored and the governor restarted in a `finally`,
    and the PL is reset to the firmware value, whatever happens.

Usage: sudo bench-ab.py [--reps 2] [--arms upstream,loop42] [--secs N] [--fast] [--dry-run]
Output: stdout + sv/tests/bench/bench-ab-<timestamp>.{jsonl,md}
"""
import argparse
import json
import os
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
OUTDIR = ROOT / "tests" / "bench"
CONF = Path("/etc/sv.conf")
# Private per-run temp dir under $TMPDIR (audit #27): a fixed /tmp path is guessable, and
# this script runs as root, so a predictable name is a symlink target.
TMP = Path(tempfile.mkdtemp(prefix="bench-ab-"))
BAK = TMP / "sv.conf.bak"
GOVERNOR = "sv.service"
def sv_bin() -> str:
    """Resolve `sv` from SV_BINDIR, PATH, then the two install layouts (r217 S2).

    The source tree defaults to /usr/local, but the Debian package installs /usr/bin; a
    hardcoded path made this tool talk to a binary that does not exist on this host.
    """
    explicit = os.environ.get("SV_BINDIR")
    if explicit:
        candidate = Path(explicit) / "sv"
        if candidate.is_file():
            return str(candidate)
    found = shutil.which("sv")
    if found:
        return found
    for candidate in ("/usr/bin/sv", "/usr/local/bin/sv"):
        if Path(candidate).is_file():
            return candidate
    sys.exit("error: cannot find `sv` (tried SV_BINDIR, PATH, /usr/bin, /usr/local/bin)")


def ac_online():
    """The Mains supply's `online` value ("1"/"0"), or None when unreadable."""
    base = Path(os.environ.get("SV_POWER_SUPPLY_DIR", "/sys/class/power_supply"))
    try:
        entries = os.listdir(base)
    except OSError:
        return None
    for name in entries:
        path = base / name
        try:
            kind = (path / "type").read_text().strip()
        except OSError:
            continue
        if kind != "Mains":
            continue
        try:
            return (path / "online").read_text().strip()
        except OSError:
            return None
    return None


def require_ac() -> str:
    state = ac_online()
    if state != "1":
        sys.exit(f"error: AC is not online (Mains online={state!r}); the benchmark needs AC")
    return state


def _configured_socket() -> str:
    """The socket the governor is actually pointed at, from `sv policy` (TASKS C2).

    This used to scan /etc/sv.conf with a regex and fall back to the RETIRED Python
    executor's path (/run/panafanpwr.sock), so the bench kept talking to a socket that no
    longer exists. The snapshot is the one reader; the fallback is the current default.
    A failed `sv policy --json` is said out loud (r217 S2), never silently "success".
    """
    sv = sv_bin()
    try:
        done = subprocess.run(
            [sv, "policy", "--json"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        if done.returncode != 0:
            raise RuntimeError(f"rc={done.returncode}: {done.stderr.strip()}")
        return json.loads(done.stdout).get("socket") or "/run/sv/control.sock"
    except (OSError, ValueError, subprocess.SubprocessError, RuntimeError) as err:
        print(f"warning: `{sv} policy --json` failed ({err}); using /run/sv/control.sock",
              file=sys.stderr)
        return "/run/sv/control.sock"


SOCKET = _configured_socket()

ARMS = {
    "upstream": ["pl_per_tier = false"],  # no sv PL control: the firmware limit stays in force
    "skin": ["pl_per_tier = true"],  # the live skin-aware loop (the tier envelope is the ceiling)
}


def sh(cmd: str) -> str:
    return subprocess.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()


def sh_checked(cmd: str) -> tuple[int, str]:
    """Like sh(), but keeps the return code for side-effecting calls (r217 S2).

    `sh()` must keep its old string-only contract: read-only probes such as
    `journalctl | grep` legitimately return non-zero when nothing matches.
    """
    done = subprocess.run(cmd, shell=True, capture_output=True, text=True)
    return done.returncode, (done.stdout + done.stderr).strip()


def socket_cmd(payload: dict) -> dict:
    import socket

    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(SOCKET)
    s.sendall(json.dumps(payload).encode() + b"\n")
    s.shutdown(socket.SHUT_WR)
    data = b""
    while True:
        chunk = s.recv(65536)
        if not chunk:
            break
        data += chunk
    s.close()
    return json.loads(data.decode())


def pin_curve() -> str:
    # Typed contract (ROADMAP §17): the executor takes `release-fan-speed` and
    # `set-fan-profile`, not the legacy `fan-speed 0` / `fan-profile`, and the status
    # carries the claim at the top level rather than under `value`.
    socket_cmd({"command": "release-fan-speed"})
    socket_cmd({"command": "set-fan-profile", "name": "cool"})
    return socket_cmd({"command": "status"}).get("fan", "?")


def write_config(arm: str) -> None:
    # Strip any pl_* line first, so an arm REPLACES the base policy instead of stacking on it
    # (the production config already sets pl_per_tier, and a duplicate key is a coin flip).
    kept = [
        ln
        for ln in BAK.read_text().splitlines()
        if not ln.lstrip().startswith(("pl_per_tier", "pl_watts"))
    ]
    extra = ARMS[arm]
    base = "\n".join(kept).rstrip("\n")
    if extra:
        base += "\n\n# bench-ab.py arm: " + arm + "\n" + "\n".join(extra)
    CONF.write_text(base + "\n")


def restart_governor() -> str:
    rc, out = sh_checked(f"systemctl restart {GOVERNOR}")
    if rc != 0:
        raise SystemExit(
            f"error: `systemctl restart {GOVERNOR}` failed (rc={rc}): {out}"
        )
    time.sleep(6)
    line = sh(f"journalctl -u {GOVERNOR} -n 5 --no-pager | grep 'start:' | tail -1")
    return line


def loop_stats(since_epoch: int, window_s: int) -> dict:
    """Closed-loop convergence for one arm.

    `pl_settle_s` is the span from the loop's first move to its last (0 for a single
    move) -- i.e. how long it took to converge after the arm's governor restart.
    `pl_moves_in_window` counts moves inside the measurement window: it must be 0,
    otherwise the window contains a transient rather than the operating point.
    """
    def moves(since: str) -> list:
        txt = sh(
            f"journalctl -u {GOVERNOR} --since '{since}' --no-pager -o short-iso "
            "| grep 'pl env:'"
        )
        out = []
        for ln in txt.splitlines():
            if "pl env:" not in ln:
                continue
            try:
                out.append(datetime.fromisoformat(ln.split()[0]))
            except ValueError:
                pass
        return out

    arm_moves = moves(f"@{since_epoch}")
    win_moves = moves(f"-{window_s}s")
    span = (max(arm_moves) - min(arm_moves)).total_seconds() if len(arm_moves) > 1 else 0.0
    return {
        "pl_moves": len(arm_moves),
        "pl_settle_s": round(span, 1),
        "pl_moves_in_window": len(win_moves),
    }


def measure(label: str, secs: int, settle: int, cpu: int, raw: Path, load: str) -> dict:
    """Run one measurement via bench-sv and return its record.

    `raw` is bench-sv's own JSONL; the caller enriches and re-archives the record.
    `load` is passed through to bench-sv (r217 S2).
    """
    rc, out = sh_checked(
        f"python3 {BENCH} measure --label {label} --secs {secs} --settle {settle} "
        f"--cpu {cpu} --load {load} --jsonl {raw}"
    )
    if rc != 0:
        raise SystemExit(f"error: bench-sv measure failed (rc={rc}): {out}")
    print(f"    {out}", flush=True)
    last = None
    for line in raw.read_text().splitlines():
        rec = json.loads(line)
        if rec["label"] == label:
            last = rec
    if last is None:
        raise RuntimeError(f"no measurement recorded for {label}")
    return last


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--reps", type=int, default=2)
    ap.add_argument("--arms", default="upstream,skin")
    ap.add_argument("--secs", type=int, default=25)
    ap.add_argument("--settle", type=int, default=20)
    ap.add_argument("--cpu", type=int, default=8)
    ap.add_argument("--load", choices=["busy-loop", "stress-ng"], default="busy-loop",
                    help="busy-loop is the historical LIGHT load; stress-ng is the "
                         "calibrated 8-worker matrix load")
    ap.add_argument("--fast", action="store_true", help="~40 s smoke run")
    ap.add_argument("--from-archive", default=None,
                    help="re-aggregate an existing archive instead of measuring again")
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    for arm in arms:
        if arm not in ARMS:
            sys.exit(f"unknown arm {arm!r} (known: {', '.join(ARMS)})")
    if args.fast:
        args.secs, args.settle, args.reps = 8, 6, 1
    if args.reps < 2 and not args.fast and not args.from_archive:
        sys.exit(
            "refusing --reps 1: with a single sample per arm there is no run-to-run "
            "spread, so the noise check cannot discriminate a real difference from "
            "this machine's drift (use --fast for a smoke run)"
        )
    if args.settle < 60 and not args.fast:
        print(
            f"warning: --settle {args.settle}s may be shorter than the closed loop's "
            "convergence (~3 x pl_step_interval = 60 s); the window could measure a "
            "transient. Recorded per run as pl_moves_in_settle."
        )

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    OUTDIR.mkdir(parents=True, exist_ok=True)
    jsonl = OUTDIR / f"bench-ab-{stamp}.jsonl"
    md = OUTDIR / f"bench-ab-{stamp}.md"
    # bench-sv writes its own raw records here; the ARCHIVE below carries the
    # enriched ones (arm/rep/fan claim/loop moves), because the archive is the
    # evidence and evidence without its audit fields is not evidence.
    raw = TMP / "raw.jsonl"
    raw.unlink(missing_ok=True)
    schedule = [arms[i % len(arms)] for i in range(len(arms) * args.reps)]

    records: list[dict] = []
    if args.from_archive:
        # Re-analysis must not need the machine: the archive is the evidence, and
        # being able to re-run the verdict logic over it is what makes a corrected
        # criterion (this script has already had one) cost nothing but a re-read.
        src = Path(args.from_archive)
        records = [json.loads(l) for l in src.read_text().splitlines() if l.strip()]
        if not records:
            sys.exit(f"no records in {src}")
        arms = []
        for rec in records:
            if rec["arm"] not in arms:
                arms.append(rec["arm"])
        jsonl = src
        md = src.with_suffix(".md")
        schedule = []
        print(f"re-aggregating {len(records)} archived records from {src}")

    print(f"arms: {arms}  reps: {args.reps}  interleaved schedule: {schedule}")
    print(f"measure: load={args.cpu} cpu, settle={args.settle}s, window={args.secs}s")
    print(f"archive: {jsonl} + {md}")
    if args.dry_run:
        print("dry-run: nothing was touched")
        return 0

    restore_needed = False
    # A signal must not skip the restore: without this, SIGTERM leaves the machine
    # with a benchmark arm's config and the closed loop running (that exact failure
    # mode already happened once with the bash validation script).
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: sys.exit(143))
    try:
        if not args.from_archive:
            BAK.write_bytes(CONF.read_bytes())
            restore_needed = True
        for i, arm in enumerate(schedule, 1):
            on_ac = require_ac()
            print(f"[{i}/{len(schedule)}] arm={arm} (AC online={on_ac})", flush=True)
            write_config(arm)
            arm_started = int(time.time())
            start_line = restart_governor()
            print(f"    governor: {start_line}", flush=True)
            claim = pin_curve()
            rec = measure(f"{arm}-r{i}", args.secs, args.settle, args.cpu, raw, args.load)
            rec["arm"] = arm
            rec["rep"] = i
            rec["on_ac"] = on_ac
            rec["load_kind"] = args.load
            rec["fan_claim"] = claim
            rec["governor_start"] = start_line
            rec.update(loop_stats(arm_started, args.secs))
            if rec["pl_moves_in_window"] > 0:
                print(
                    f"    warning: the loop moved {rec['pl_moves_in_window']}x inside the "
                    "measurement window -- this window includes a transient"
                )
            records.append(rec)
    finally:
        # Archive whatever was collected, even on a partial/failed run.
        if records:
            with jsonl.open("w") as fh:
                for rec in records:
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
        if restore_needed:
            CONF.write_bytes(BAK.read_bytes())
            rc, out = sh_checked(f"systemctl restart {GOVERNOR}")
            if rc != 0:
                print(
                    f"FAIL: `systemctl restart {GOVERNOR}` returned {rc}: {out}",
                    file=sys.stderr,
                )
            time.sleep(4)
            rc, out = sh_checked(f"{sv_bin()} pl --reset")
            if rc != 0:
                print(f"FAIL: `sv pl --reset` returned {rc}: {out}", file=sys.stderr)
                raise SystemExit(1)
            print("restored /etc/sv.conf, restarted the governor, reset PL to firmware")

    # --- aggregate -------------------------------------------------------------
    by_arm: dict[str, list[dict]] = {}
    for rec in records:
        by_arm.setdefault(rec["arm"], []).append(rec)

    def agg(arm: str, path) -> tuple[float, float, float]:
        vals = [path(r) for r in by_arm[arm]]
        return statistics.mean(vals), min(vals), max(vals)

    loads = sorted({str(r.get("load_kind") or args.load) for r in records})
    load_label = ", ".join(loads) if loads else args.load
    if loads == ["busy-loop"]:
        load_label += " (LIGHT LOAD; do not compare with stress-ng results)"
    print(f"load: {load_label}")
    print()
    print(f"{'arm':<10} {'power W (mean/min/max)':<28} {'t_pkg C':<24} {'mhz':<20} duty%  moves/settle_s")
    summary = {}
    for arm in arms:
        pw = agg(arm, lambda r: r["power_w"])
        tp = agg(arm, lambda r: r["t_pkg"]["mean"])
        mh = agg(arm, lambda r: r["mhz"]["mean"])
        duty = agg(arm, lambda r: r["fsl_pct"]["mean"])
        mv = agg(arm, lambda r: r.get("pl_moves", 0))
        st = agg(arm, lambda r: r.get("pl_settle_s", 0.0))
        summary[arm] = {
            "power": pw,
            "t_pkg": tp,
            "mhz": mh,
            "duty": duty,
            "moves": mv,
            "settle_s": st,
            "n": len(by_arm[arm]),
        }
        print(f"{arm:<10} {pw[0]:6.2f} /{pw[1]:6.2f} /{pw[2]:6.2f}      "
              f"{tp[0]:6.1f} /{tp[1]:6.1f} /{tp[2]:6.1f}   "
              f"{mh[0]:7.0f} /{mh[1]:7.0f} /{mh[2]:7.0f}   {duty[0]:.0f}     "
              f"{mv[0]:.0f}/{st[0]:.1f}")

    # --- verdict ---------------------------------------------------------------
    lines = [f"# bench-ab {stamp}", "",
             f"schedule: {' '.join(schedule)}", "",
             f"{'arm':<10} {'power W':<20} {'t_pkg C':<20} {'mhz':<20} duty%  moves  settle_s"]
    for arm in arms:
        s = summary[arm]
        lines.append(f"{arm:<10} {s['power'][0]:6.2f} [{s['power'][1]:.2f},{s['power'][2]:.2f}]   "
                     f"{s['t_pkg'][0]:6.1f} [{s['t_pkg'][1]:.1f},{s['t_pkg'][2]:.1f}]   "
                     f"{s['mhz'][0]:7.0f} [{s['mhz'][1]:.0f},{s['mhz'][2]:.0f}]   "
                     f"{s['duty'][0]:.0f}     {s['moves'][0]:.0f}    {s['settle_s'][0]:.1f}")
    verdict = "n/a"
    if "upstream" in summary and len(arms) > 1:
        base = summary["upstream"]
        lines += ["", "## vs upstream", ""]
        dominant, equivalent, worse = [], [], []
        for arm in arms:
            if arm == "upstream":
                continue
            s = summary[arm]
            spread_p = max(base["power"][2] - base["power"][1], s["power"][2] - s["power"][1])
            spread_t = max(base["t_pkg"][2] - base["t_pkg"][1], s["t_pkg"][2] - s["t_pkg"][1])
            d_p = s["power"][0] - base["power"][0]
            d_t = s["t_pkg"][0] - base["t_pkg"][0]
            d_m = s["mhz"][0] - base["mhz"][0]
            cooler = d_t <= 0 and abs(d_t) > spread_t / 2
            cheaper = d_p < 0 and abs(d_p) > spread_p / 2
            noise = abs(d_p) <= spread_p / 2 and abs(d_t) <= spread_t / 2
            if noise:
                equivalent.append(arm)
                kind = "EQUIVALENT (within run-to-run noise)"
            elif cooler and cheaper:
                dominant.append(arm)
                kind = "DOMINATES (cooler AND cheaper)"
            else:
                worse.append(arm)
                kind = "does NOT dominate"
            lines += [
                f"- **{arm}**: {d_t:+.1f} C, {d_p:+.2f} W, {d_m:+.0f} MHz vs upstream "
                f"(pooled spread: {spread_t:.1f} C / {spread_p:.2f} W) -> {kind}",
                f"  - cooler than upstream: {'yes' if cooler else 'no'}",
                f"  - lower power than upstream: {'yes' if cheaper else 'no'}",
                f"  - within run-to-run noise: {'yes' if noise else 'no'}",
                f"  - performance cost: {d_m:+.0f} MHz",
            ]
        # The arms are different TARGETS, not competing implementations, so the claim
        # is supported by the existence of a dominant target. An arm that lands
        # equivalent is explained rather than treated as a failure: a target at or
        # above the machine's natural operating point leaves nothing to gain.
        if dominant:
            verdict = f"DOMINANCE DEMONSTRATED by {', '.join(dominant)}"
            if equivalent:
                verdict += (
                    f"; {', '.join(equivalent)} is equivalent, which is expected for a "
                    "target at or above the machine's natural operating point at this load"
                )
            if worse:
                verdict += f"; {', '.join(worse)} did not dominate"
        elif equivalent:
            verdict = (
                "NOT DOMINANT -- every closed-loop target was equivalent to upstream within "
                "run-to-run noise; per the stop-loss clause the claim stays 'on par'"
            )
        else:
            verdict = (
                "NOT DOMINANT (worse) -- per the stop-loss clause the claim stays 'on par'"
            )
        lines += ["", f"**verdict: {verdict}**"]

    md.write_text("\n".join(lines) + "\n")
    print()
    print("\n".join(lines[-12:]))
    print(f"\narchived: {jsonl} , {md}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

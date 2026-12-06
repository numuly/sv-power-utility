#!/usr/bin/env python3
"""bench-sv.py — CF-SV1 基准测量工具（ROADMAP Stage A1）。

设计原则：**只测不写**。测量与施动分离——本工具从不在测量过程中改变 EC 状态；
状态施加由调用方用 `apply` 子命令显式完成，以便每次施动都能被审计与回滚。

诚实口径（见 docs/archive/capability-matrix.md §5）：本机 RPM/噪声不可观测，"更安静"只能用
代理指标表达 —— 同温度下更低的占空比设定（PEN1）+ 更低的稳态封装功率 + 更短的收敛时间。

用法：
  sudo bench-sv.py apply eco|perf              # 固件功率档（SEFM/SEPL）
  sudo bench-sv.py apply pl <watt> [--eplt N]  # 自定义 PL（直写 0xCA/0xCB）
  sudo bench-sv.py apply curve <hex>           # 直写 0x79（先自动 _FSL 0）
  sudo bench-sv.py apply fsl <step>            # 转速覆盖 TFN1._FSL（step: 0..50, ×2=%）
  sudo bench-sv.py apply release               # 恢复 eco + 释放 FSL

  sudo bench-sv.py measure --label "eco+quiet" [--secs 60] [--cpu 8] [--jsonl FILE]
  python3 bench-sv.py snapshot                 # 只看当前状态（需 root 读 EC 温度）

`measure` 会拉起 CPU 负载、等待稳态、按 1s 采样 RAPL/温度/频率/占空比，打印统计行。
"""
import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from datetime import datetime

ACPI = "/proc/acpi/call"
EC = r"\_SB.PC00.LPCB.EC0"
RAPL = "/sys/class/powercap/intel-rapl:0"
ENERGY = f"{RAPL}/energy_uj"
MAXRANGE = f"{RAPL}/max_energy_range_uj"
def find_tfn1() -> str:
    """The EC fan cooling device (type TFN1), found dynamically (r217 S2).

    The old hardcoded index (`cooling_device2`) is wrong on kernels where the TFN1
    zone moved (this host: cooling_device8), so `fsl_pct` silently read another
    device. The old index stays only as a last-resort fallback.
    """
    base = "/sys/class/thermal"
    try:
        for name in sorted(os.listdir(base)):
            if not name.startswith("cooling_device"):
                continue
            path = f"{base}/{name}"
            try:
                if open(f"{path}/type").read().strip() == "TFN1":
                    return path
            except OSError:
                continue
    except OSError:
        pass
    return "/sys/class/thermal/cooling_device2"


COOLING = find_tfn1()


def is_root():
    return os.geteuid() == 0


def acpi(expr):
    if not is_root():
        raise PermissionError("需要 root 才能读写 /proc/acpi/call")
    with open(ACPI, "w") as f:
        f.write(expr)
    with open(ACPI, "rb") as f:
        return f.read().decode(errors="replace").replace("\0", "").strip()


def ev(expr, default=None):
    try:
        return int(acpi(expr), 0)
    except (ValueError, PermissionError, OSError):
        return default


def ec_temp(reg):
    v = ev(f"{EC}.EC50 {hex(reg)}", 0xFFFF)
    return None if v in (None, 0xFFFF) else round(v / 10 - 273.15, 2)


def coretemp_pkg():
    for h in sorted(os.listdir("/sys/class/hwmon")):
        p = f"/sys/class/hwmon/{h}"
        try:
            if open(f"{p}/name").read().strip() != "coretemp":
                continue
        except OSError:
            continue
        for lab in os.listdir(p):
            if lab.endswith("_label"):
                try:
                    if "Package id 0" in open(f"{p}/{lab}").read():
                        return int(open(f"{p}/{lab[:-6]}_input").read()) / 1000
                except OSError:
                    pass
    return None


def mean_mhz():
    tot = n = 0
    for c in os.listdir("/sys/devices/system/cpu"):
        f = f"/sys/devices/system/cpu/{c}/cpufreq/scaling_cur_freq"
        try:
            tot += int(open(f).read()); n += 1
        except OSError:
            pass
    return round(tot / n / 1000) if n else None


def fsl_pct():
    try:
        return int(open(f"{COOLING}/cur_state").read()) * 2
    except OSError:
        return None


def power_w(secs):
    """RAPL package energy delta over `secs` (wraps on 32-bit overflow)."""
    a = int(open(ENERGY).read())
    time.sleep(secs)
    b = int(open(ENERGY).read())
    d = b - a
    if d < 0:
        d += int(open(MAXRANGE).read())
    return d / 1e6 / secs


def snapshot():
    st = {k: acpi(f"{EC}.{k}") for k in ("CEFM", "EPLE", "PEN1", "PEN2")} if is_root() else {}
    return {
        "aml": st,
        "pwrs": acpi(r"\PWRS") if is_root() else None,
        "s0ix": acpi(r"\S0IX") if is_root() else None,
        "coretemp": coretemp_pkg(),
        "ec_temps": {n: ec_temp(r) for n, r in
                     (("mem", 0x66), ("skin1", 0x60), ("skin2", 0x61), ("vr", 0x70), ("chg1", 0xA1))},
        "fsl_pct": fsl_pct(),
        "no_turbo": open("/sys/devices/system/cpu/intel_pstate/no_turbo").read().strip(),
        "governor": open("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").read().strip(),
        "ac_online": (open("/sys/class/power_supply/AC/online").read().strip()
                      if os.path.exists("/sys/class/power_supply/AC/online") else None),
        "uptime": round(float(open("/proc/uptime").read().split()[0]), 1),
    }


def ac_online():
    """The Mains supply's `online` value ("1"/"0"), or None when unreadable.

    r217 S2: the benchmark needs AC; scanning by `type=Mains` avoids hardcoding this
    machine's `AC` directory name.
    """
    base = os.environ.get("SV_POWER_SUPPLY_DIR", "/sys/class/power_supply")
    try:
        entries = os.listdir(base)
    except OSError:
        return None
    for name in entries:
        path = f"{base}/{name}"
        try:
            kind = open(f"{path}/type").read().strip()
        except OSError:
            continue
        if kind != "Mains":
            continue
        try:
            return open(f"{path}/online").read().strip()
        except OSError:
            return None
    return None


def spawn_load(n, kind="busy-loop", timeout_s=3600):
    """Start the load. `busy-loop` is the historical (LIGHT) load; `stress-ng` is the
    calibrated 8-worker matrix load (r217 S2)."""
    if kind == "stress-ng":
        return [
            subprocess.Popen(
                [
                    "stress-ng",
                    "--matrix",
                    str(n),
                    "--matrix-method",
                    "prod",
                    "--timeout",
                    f"{timeout_s}s",
                    "--metrics-brief",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        ]
    return [subprocess.Popen(["bash", "-c", "while :; do :; done"]) for _ in range(n)]


def kill_load(pids):
    for p in pids:
        p.terminate()
    for p in pids:
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def sv_hw_active() -> bool:
    try:
        return subprocess.run(["systemctl", "is-active", "--quiet", "sv-hw.service"]).returncode == 0
    except OSError:
        return False


def cmd_apply(a):
    # This path writes /proc/acpi/call directly, i.e. a SECOND EC writer beside sv-hw
    # (DESIGN §1.2-7: exactly one serialized writer). Refuse while the executor is up
    # (audit #6); stop sv-hw first, or drive the executor socket instead.
    if sv_hw_active():
        sys.exit("refusing: sv-hw.service is active (the single EC writer); "
                 "run `systemctl stop sv-hw.service` first, or use the executor socket")
    if a.what == "eco":
        acpi(f"{EC}.SEFM 1"); acpi(f"{EC}.SEPL 1")
    elif a.what == "perf":
        acpi(f"{EC}.SEFM 0"); acpi(f"{EC}.SEPL 0")
    elif a.what == "pl":
        if not 3 <= a.value <= 20:
            sys.exit("refusing: PL outside [3,20] W (sv-spec safety envelope)")
        acpi(f"{EC}.EC88 0xB5 0xCA {hex(a.value)} {hex(a.eplt)}")
        acpi(f"{EC}.EC88 0xB5 0xCB {hex(a.value)} 0")
    elif a.what == "curve":
        acpi(f"{EC}.TFN1._FSL 0")            # EC ignores 0x79 while FSL != 0
        acpi(f"{EC}.EC88 0xB5 0x79 {hex(a.value)} 0")
    elif a.what == "fsl":
        if not 0 <= a.value <= 50:
            sys.exit("refusing: FSL step outside [0,50]")
        acpi(f"{EC}.TFN1._FSL {a.value}")
    elif a.what == "release":
        acpi(f"{EC}.TFN1._FSL 0")
        acpi(f"{EC}.SEFM 1"); acpi(f"{EC}.SEPL 1")
    print(json.dumps({"applied": a.what, "value": a.value, "state": snapshot()}, indent=2))


def cmd_snapshot(_a):
    print(json.dumps(snapshot(), indent=2))


def cmd_measure(a):
    online = ac_online()
    if online != "1":
        sys.exit(
            f"error: AC is not online (Mains online={online!r}); the benchmark needs AC"
        )
    pids = spawn_load(a.cpu, a.load, a.settle + a.secs + 30)
    try:
        time.sleep(a.settle)
        e0 = int(open(ENERGY).read())
        t = int(time.time())
        samples = []
        for _ in range(a.secs):
            samples.append({"mhz": mean_mhz(), "t_pkg": coretemp_pkg(),
                            "fsl_pct": fsl_pct(), "t_ec_mem": ec_temp(0x66)})
            time.sleep(1)
        e1 = int(open(ENERGY).read())
        d = e1 - e0
        if d < 0:
            d += int(open(MAXRANGE).read())
        def agg(k):
            v = [s[k] for s in samples if s[k] is not None]
            return None if not v else {"mean": round(statistics.mean(v), 2),
                                       "median": round(statistics.median(v), 2),
                                       "min": min(v), "max": max(v)}
        rec = {"label": a.label, "at": datetime.now().isoformat(timespec="seconds"),
               "wall_secs": int(time.time()) - t, "cpu": a.cpu,
               "load_kind": a.load, "on_ac": online,
               "power_w": round(d / 1e6 / (int(time.time()) - t), 2),
               "mhz": agg("mhz"), "t_pkg": agg("t_pkg"),
               "fsl_pct": agg("fsl_pct"), "t_ec_mem": agg("t_ec_mem"),
               "state": snapshot()}
        print("power_w=%(power_w)s  t_pkg=%(t_pkg)s  fsl_pct=%(fsl_pct)s" % rec)
        if a.jsonl:
            with open(a.jsonl, "a") as f:
                f.write(json.dumps(rec, ensure_ascii=False) + "\n")
            print(f"→ appended to {a.jsonl}")
    finally:
        kill_load(pids)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    ap_m = sub.add_parser("measure", help="固定负载下测稳态（只测不写）")
    ap_m.add_argument("--label", required=True)
    ap_m.add_argument("--secs", type=int, default=60)
    ap_m.add_argument("--settle", type=int, default=20, help="加载后等待稳态的秒数")
    ap_m.add_argument("--cpu", type=int, default=8)
    ap_m.add_argument("--load", choices=["busy-loop", "stress-ng"], default="busy-loop",
                      help="busy-loop is the historical LIGHT load; stress-ng is the "
                           "calibrated 8-worker matrix load")
    ap_m.add_argument("--jsonl", default=None)
    ap_m.set_defaults(func=cmd_measure)

    ap_a = sub.add_parser("apply", help="显式施加状态（会写 EC）")
    ap_a.add_argument("what", choices=["eco", "perf", "pl", "curve", "fsl", "release"])
    ap_a.add_argument("value", nargs="?", type=lambda s: int(s, 0), default=None)
    ap_a.add_argument("--eplt", type=lambda s: int(s, 0), default=10)
    ap_a.set_defaults(func=cmd_apply)

    ap_s = sub.add_parser("snapshot", help="只读当前状态")
    ap_s.set_defaults(func=cmd_snapshot)

    a = ap.parse_args()
    if a.cmd == "apply" and a.what in ("pl", "curve", "fsl") and a.value is None:
        ap.error(f"'apply {a.what}' needs a value")
    if os.path.exists(ENERGY) is False:
        sys.exit(f"error: {ENERGY} not found (intel-rapl?)")
    a.func(a)


if __name__ == "__main__":
    main()

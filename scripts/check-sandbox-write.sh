#!/usr/bin/env bash
# Runtime sandbox write-permission regression (SV-TASKS §7.2, v2.0.3).
#
# Static `systemd-analyze verify` passed while an EMPTY CapabilityBoundingSet silently EACCES'd
# every state write sv-sentinel.service and sv-epp.service make into /run/sv-sentinel (owned
# sv:sv-ctl 0755, no group/other write since r114 T168) -- so the sustained-overheat trip
# could never fire. This
# test does what a static check cannot: it REPLAYS each unit's real sandbox through `systemd-run`
# and asserts the sandbox can still create a file in the directory the unit actually writes.
#
# Self-proving: set the unit's `CapabilityBoundingSet=` empty (the v2.0.3 bug) and it FAILS.
set -euo pipefail

# SBS_ROOT lets --self-test replay the units from a modified copy (negative self-proof).
ROOT="${SBS_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
SYSTEMD_DIR="$ROOT/systemd"
TMPFILES="$SYSTEMD_DIR/sv-sentinel.tmpfiles.conf"

# unit : a throwaway probe file inside the unit's real state directory.
CASES=(
  "sv-sentinel.service:/run/sv-sentinel/.sandbox-probe-sentinel"
  "sv-epp.service:/run/sv-sentinel/.sandbox-probe-epp"
  # TASKS r147 S1: the executor records its platform decision here before it drops
  # privileges; every other writer reads it. Same /run exemption as the governor's files.
  "sv-hw.service:/run/sv-platform/.sandbox-probe-hw"
  # 2026-11-07 R2: the governor publishes its fan source here. `/run` is exempt from
  # ProtectSystem=strict, and the governor already writes the heartbeat in this directory;
  # this probe proves the real `User=sv`/`Group=sv-ctl` identity can create the file.
  "sv.service:/run/sv-sentinel/.sandbox-probe-sv-fan-source"
  # r188 S1: AC-edge defaults are written to /var/lib/sv; ProtectSystem=strict alone makes
  # this read-only for the unprivileged governor (owner's 2026-11-25 EROFS evidence).
  "sv.service:/var/lib/sv/.sandbox-probe-ac-defaults"
  # 2026-11-04: the acpi_call guard writes the restored source tree; under
  # ProtectSystem=strict that write only lands because of its ReadWritePaths.
  "sv-acpi-guard.service:/usr/src/.sandbox-probe-guard"
  # TASKS r66 T78: the soak sampler appends its row here. It is also the unit that proves
  # ProtectHome=yes + ReadWritePaths under /root does NOT work (measured 2026-11-14), which is
  # why the unit says `ProtectHome=read-only`; replaying the wrong one fails this probe.
  "sv-soak.service:/root/sv1/ec/evidence/.sandbox-probe-soak"
)
# The sandbox properties that decide whether the write can land (the same set the units set).
# ReadWritePaths belongs here: the acpi_call guard (2026-11-04) is exactly a unit that MUST
# punch a hole through ProtectSystem=strict to restore /usr/src, so replaying strict without
# its ReadWritePaths would "fail" a unit that works. User/Group are here too: replaying a
# `sv:sv-ctl 0755` directory as root would hide an identity mismatch (2026-11-07 R2).
SANDBOX_KEYS=(
  User Group CapabilityBoundingSet ProtectSystem ProtectHome ReadWritePaths NoNewPrivileges
  ProtectKernelModules ProtectControlGroups RestrictAddressFamilies
)

[ "$(id -u)" -eq 0 ] || { echo "FAIL: must run as root (systemd-run --system)" >&2; exit 1; }
command -v systemd-run >/dev/null 2>&1 || { echo "FAIL: systemd-run not available" >&2; exit 1; }

# Make the shared state dir match its declared tmpfiles perms (sv:sv-ctl 0755) so the probe
# runs against the real directory, not one this test happened to create as root.
if [ -f "$TMPFILES" ]; then
  systemd-tmpfiles --create "$TMPFILES" >/dev/null 2>&1 || true
fi

fail=0
for case in "${CASES[@]}"; do
  unit="${case%%:*}"; probe="${case#*:}"
  props=()
  for key in "${SANDBOX_KEYS[@]}"; do
    present=0; value=""
    for f in "$SYSTEMD_DIR/$unit" "$SYSTEMD_DIR/$unit.d"/*.conf; do
      [ -f "$f" ] || continue
      if grep -qE "^$key=" "$f"; then
        present=1
        value="$(grep -E "^$key=" "$f" | tail -1)"
        value="${value#*=}"
      fi
    done
    # A present-but-empty value (e.g. `CapabilityBoundingSet=`) is carried through AS EMPTY --
    # dropping it here would let systemd-run default to the full capability set and hide the bug.
    if [ "$present" -eq 1 ]; then props+=(--property="$key=$value"); fi
  done

  if [ "${#props[@]}" -eq 0 ]; then
    echo "FAIL: $unit declares no sandbox properties to replay" >&2
    fail=1
    continue
  fi

  out="$(systemd-run --wait --pipe --collect --quiet \
        --unit="sv-sandbox-probe-$$-${unit%%.service}" \
        "${props[@]}" \
        /bin/sh -c "rm -f '$probe' 2>/dev/null; if echo t > '$probe'; then echo WRITE_OK; else echo WRITE_FAIL; fi" \
        2>&1 || true)"
  rm -f "$probe" 2>/dev/null || true

  if printf '%s' "$out" | grep -q WRITE_OK; then
    echo "PASS: $unit sandbox can write $probe"
  else
    echo "FAIL: $unit sandbox CANNOT write $probe" >&2
    printf '%s\n' "$out" | sed 's/^/    /' >&2
    fail=1
  fi
done

if [ "$fail" -ne 0 ]; then
  echo "SANDBOX WRITE CHECK FAILED" >&2
  exit 1
fi

# sv-hw cannot be probed by writing: /proc/acpi/call is the EC mailbox, and a stray write from a
# test would interleave with the live executor's write-then-read (AGENTS §1.2-7). Assert the two
# load-bearing properties instead:
#   * the mailbox hole exists WITH the `-` prefix -- a bare ReadWritePaths entry makes systemd
#     bind-mount the path, so a missing module aborts the start with 226/NAMESPACE before
#     ExecStart ever runs (2026-11-04: 4291 restarts);
#   * ProtectKernelTunables is why the hole is needed (it makes /proc read-only; /proc is
#     exempt from ProtectSystem=strict, so the hole is NOT about that).
if grep -qE '^ReadWritePaths=-/proc/acpi/call -/run/sv-platform$' "$SYSTEMD_DIR/sv-hw.service"; then
  echo "PASS: sv-hw.service exposes /proc/acpi/call with the tolerant '-' prefix"
else
  echo "FAIL: sv-hw.service must set ReadWritePaths=-/proc/acpi/call (the '-': a missing" >&2
  echo "      module must be a runtime error, not a 226/NAMESPACE start failure)" >&2
  fail=1
fi
if grep -qE '^ProtectKernelTunables=yes$' "$SYSTEMD_DIR/sv-hw.service"; then
  echo "PASS: sv-hw.service keeps ProtectKernelTunables=yes (the reason the hole exists)"
else
  echo "FAIL: sv-hw.service lost ProtectKernelTunables=yes -- re-verify the EC write path" >&2
  fail=1
fi
# 2026-11-06: an `ExecStartPre=modprobe acpi_call` here can only ever fail -- with
# ProtectKernelModules=yes the unit cannot see /usr/lib/modules, so it logged
# "modprobe: FATAL: Module acpi_call not found" on every start while the module was loaded.
# sv-acpi-guard is the loader; the binary reports a genuinely missing mailbox.
if grep -qE '^ExecStartPre=.*modprobe' "$SYSTEMD_DIR/sv-hw.service"; then
  echo "FAIL: sv-hw.service must not call modprobe: ProtectKernelModules=yes hides the module" >&2
  echo "      tree, so it only logs 'Module acpi_call not found' (leave loading to sv-acpi-guard)" >&2
  fail=1
else
  echo "PASS: sv-hw.service leaves module loading to sv-acpi-guard"
fi

if [ "$fail" -ne 0 ]; then
  echo "SANDBOX WRITE CHECK FAILED" >&2
  exit 1
fi

# r188 S1 self-proof: remove ONLY sv.service's /var/lib/sv hole and the new probe must fail.
if [ "${1:-}" = "--self-test" ]; then
  TMP="$(mktemp -d /tmp/opencode/sbs-selftest.XXXXXX)"
  trap 'rm -rf "$TMP"' EXIT
  mkdir -p "$TMP/systemd"
  cp -r "$ROOT/systemd/." "$TMP/systemd/"
  sed -i '/^ReadWritePaths=\/var\/lib\/sv$/d' "$TMP/systemd/sv.service.d/10-hardening.conf"
  if SBS_ROOT="$TMP" bash "$0" >/dev/null 2>&1; then
    echo "SANDBOX WRITE SELF-TEST FAILED: removing ReadWritePaths still passed" >&2
    exit 1
  fi
  echo "SANDBOX WRITE SELF-TEST OK"
  exit 0
fi

echo "SANDBOX WRITE CHECK OK"

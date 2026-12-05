#!/usr/bin/env bash
# Deploy sv v2 over the running stack, with rollback safety.
#
# Safe by design: before installing anything, the COMPLETE running v2 stack is
# snapshotted into $BACKUP/releases/<UTC>/ (binaries, units, drop-ins, scripts,
# tmpfiles, udev, configs, manifest). `rollback.sh --v2` restores that generation
# in seconds. The legacy Python governor is retired: `rollback.sh --python` works
# only from a verified `sv.py` snapshot, and refuses (changing nothing) without one.
#
#   ./deploy.sh --build              build and install, then reload/restart
#   ./deploy.sh --build --dry-run    build + install, but leave the OLD unit running
#   ./deploy.sh --uninstall          restore the verified Python snapshot, then remove v2
#                                    (refused, zero changes, when no sv.py snapshot exists)
#
# What it touches:
#   /usr/local/bin/sv                       (new Rust governor + CLI)
#   /etc/systemd/system/sv.service          (replaced; original saved)
#   /etc/systemd/system/sv.service.d/*.conf (replaced; originals saved)
#   /etc/sv.conf                            (only if absent)
#   /etc/sv-hw.conf                         (only if absent)
#   /etc/sv-profiles.conf                   (only if absent; three-profile safety map)
#   /usr/local/lib/sv/sv-sentinel.sh      (thermal sentinel)
#   /etc/systemd/system/sv-sentinel.{service,timer}
#   /usr/local/lib/sv/sv-acpi-guard.sh     (acpi_call repair; ordered Before=sv-hw)
#   /usr/local/lib/sv/manifest.sha256      (installed hashes; read by `sv doctor`)
#   /etc/systemd/system/sv-acpi-guard.service
#   /etc/udev/rules.d/64-sv-epp-power.rules (power-state -> sv-epp.service)
#   /etc/tmpfiles.d/sv-sentinel.conf        (heartbeat dir)
#   (retired) /usr/local/bin/panafanpwrd-{state,pl}-patch and the ppd drop-in -- removed (A8)
#
# The sentinel is installed AND enabled here (F2): without it a fresh deploy
# would silently lack the §11.5 safety net. `rollback.sh` reverses it.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BACKUP="${SV_BACKUP:-/root/sv-v2-backup}"
DRY=0
BUILD=0
UNINSTALL=0
PRUNE=0
YES=0

for arg in "$@"; do
  case "$arg" in
    --build) BUILD=1 ;;
    --dry-run) DRY=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --prune-backups) PRUNE=1 ;;
    --yes) YES=1 ;;
    *) echo "unknown flag: $arg" >&2; exit 2 ;;
  esac
done

require_root() { [ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }; }

# TASKS r114 T166: one wrapper for every destructive command, so `--dry-run` really is inert.
# The uninstall branch used to call systemctl/rm directly and executed for real under --dry-run.
run() {
  if [ "$DRY" -eq 1 ]; then
    echo "would run: $*"
  else
    "$@"
  fi
}

remove() {
  if [ "$DRY" -eq 1 ]; then
    echo "would remove: $*"
  else
    rm -rf -- "$@"
  fi
}

# Everything that makes up the running v2 stack. deploy.sh snapshots these BEFORE installing
# anything; rollback.sh --v2 restores exactly this list (not just the three binaries).
V2_FILES=(
  /usr/local/bin/sv /usr/local/bin/sv-hw /usr/local/bin/sv-tray
  /usr/local/bin/sv-soak-sample /usr/local/bin/sv-soak-verdict /usr/local/bin/sv-soak-drive \
  /usr/local/bin/soak_common.py
  /usr/local/lib/sv/sv-epp.sh /usr/local/lib/sv/sv-sentinel.sh
  /usr/local/lib/sv/sv-acpi-guard.sh /usr/local/lib/sv/manifest.sha256
  /usr/local/share/man/man1/sv.1
  /etc/systemd/system/sv.service /etc/systemd/system/sv-hw.service
  /etc/systemd/system/sv-acpi-guard.service
  /etc/systemd/system/sv-epp.service /etc/systemd/system/sv-epp.timer
  /etc/systemd/system/sv-epp.path
  /etc/systemd/system/sv-sentinel.service /etc/systemd/system/sv-sentinel.timer
  /etc/systemd/system/sv-soak.service /etc/systemd/system/sv-soak.timer
  /etc/systemd/system/sv-soak-window-verdict.service
  /etc/systemd/system/sv-soak-window-verdict.timer
  /etc/tmpfiles.d/sv-sentinel.conf
  /etc/udev/rules.d/64-sv-epp-power.rules
  /etc/sv.conf /etc/sv-hw.conf /etc/sv-profiles.conf /etc/sv-soak-window.conf
)

# Snapshot the CURRENT stack into a versioned release before the install starts.
#   releases/<UTC>/{files.list,release.sha256,<mirrored paths>}
# Keeps the newest three generations; older ones are deleted whole (no per-file `.bak` pile).
snapshot_release() {
  local when dir rel f entry
  when="$(date -u +%Y%m%dT%H%M%SZ)"
  dir="$BACKUP/releases/$when"
  # Same-second deploys (tests) must not share a release directory.
  if [ -e "$dir" ]; then dir="$dir-$$"; fi
  mkdir -p "$dir"
  : > "$dir/files.list"

  local files=("${V2_FILES[@]}")
  for entry in /etc/systemd/system/sv.service.d/*.conf                /etc/systemd/system/sv-sentinel.service.d/*.conf; do
    [ -e "$entry" ] && files+=("$entry")
  done
  for f in "${files[@]}"; do
    [ -e "$f" ] || continue
    rel="${f#/}"
    mkdir -p "$dir/$(dirname "$rel")"
    cp -a "$f" "$dir/$rel"
    printf '%s\n' "$f" >> "$dir/files.list"
  done
  ( cd "$dir" && while IFS= read -r f; do rel="${f#/}"; sha256sum "$rel"; done       < files.list > release.sha256 )
  echo "saved the running v2 stack -> $dir"

  # Keep the newest three generations.
  local old
  while [ "$(find "$BACKUP/releases" -mindepth 1 -maxdepth 1 -type d | wc -l)" -gt 3 ]; do
    old="$(find "$BACKUP/releases" -mindepth 1 -maxdepth 1 -type d | sort | head -1)"
    rm -rf -- "$old"
    echo "pruned old release: $old"
  done
}

# TASKS r115 T183: clean the LEGACY per-file `.bak` rotations from the old save().
# Only `<name>.YYYYMMDD-HHMMSS.bak`; never `releases/*` and never a flat current file.
# The plan is printed unless `--yes` is given; `--dry-run` never deletes even with `--yes`.
prune_backups() {
  [ -d "$BACKUP" ] || { echo "no backup directory: $BACKUP"; exit 0; }
  local files=() dirs=() f n bytes human
  while IFS= read -r -d '' f; do files+=("$f"); done < <(
    find "$BACKUP" -path "$BACKUP/releases" -prune -o -type f \
      -regextype posix-extended -regex '.*\.[0-9]{8}-[0-9]{6}\.bak$' -print0
  )
  while IFS= read -r -d '' f; do dirs+=("$f"); done < <(
    find /tmp -maxdepth 1 -type d -name 'sv-restore-*' -mmin +10 -print0 2>/dev/null
  )
  n=${#files[@]}
  bytes=0
  if [ "$n" -gt 0 ]; then
    bytes="$(find "$BACKUP" -path "$BACKUP/releases" -prune -o -type f \
      -regextype posix-extended -regex '.*\.[0-9]{8}-[0-9]{6}\.bak$' -printf '%s\n' \
      | awk '{s+=$1} END {printf "%d", s+0}')"
  fi
  human="$(numfmt --to=iec --suffix=B "$bytes" 2>/dev/null || printf '%s bytes' "$bytes")"
  echo "prune plan: $n legacy .bak file(s), $human, under $BACKUP"
  echo "            ${#dirs[@]} stale /tmp/sv-restore-* director(ies) older than 10 min"
  echo "            kept: $BACKUP/releases/* (all generations) and the flat current files"
  if [ "$DRY" -eq 1 ] || [ "$YES" -ne 1 ]; then
    echo "no changes (pass --yes to delete; --dry-run never deletes)"
    exit 0
  fi
  if [ "$n" -gt 0 ]; then
    printf '%s\0' "${files[@]}" | xargs -0 rm -f --
  fi
  if [ "${#dirs[@]}" -gt 0 ]; then
    printf '%s\0' "${dirs[@]}" | xargs -0 rm -rf --
  fi
  echo "pruned $n legacy .bak file(s) ($human) and ${#dirs[@]} stale temp director(ies)"
  echo "releases untouched: $(find "$BACKUP/releases" -mindepth 1 -maxdepth 1 -type d | wc -l) generation(s)"
}

save() {
  local from="$1" to="$BACKUP$1"
  [ -e "$from" ] || return 0
  mkdir -p "$(dirname "$to")"
  # TASKS r114 T166: the versioned release above is the real history. Keep ONE flat copy too
  # (old scripts/tests read it), but stop rotating `.<timestamp>.bak` per file forever --
  # that is what grew /root/sv-v2-backup to 618 MB.
  cp -a "$from" "$to"
  echo "saved $from -> $to"
}

if [ "$PRUNE" -eq 1 ]; then
  require_root
  prune_backups
  exit 0
fi

if [ "$UNINSTALL" -eq 1 ]; then
  require_root
  # TASKS r114 T166: PROVE the Python snapshot is restorable BEFORE the first stop/rm. The
  # old code deleted the sentinel and the heartbeat dir and only then ran a rollback that was
  # guaranteed to fail (`set -e` left the box half uninstalled).
  if ! "$ROOT/scripts/rollback.sh" --python --check; then
    echo "Refusing --uninstall: no verified Python snapshot; NOTHING was changed." >&2
    exit 1
  fi
  if [ "$DRY" -eq 1 ]; then
    echo "dry-run: would stop/disable the v2 units, roll back to the Python governor, then remove:"
    echo "  /usr/local/bin/{sv,sv-hw,sv-tray,sv-soak-*}, /usr/local/lib/sv/*"
    echo "  /etc/systemd/system/{sv-hw,sv-epp.*,sv-sentinel.*,sv-soak.*,sv-acpi-guard,*}"
    echo "  /etc/udev/rules.d/64-sv-epp-power.rules, /etc/tmpfiles.d/sv-sentinel.conf"
    echo "  (kept: /var/lib/sv policy files and /etc/sv.conf)"
    run systemctl disable --now sv-sentinel.timer sv-sentinel.service sv-hw.service \
        sv-epp.timer sv-epp.path sv-soak.timer sv-soak.service
    "$ROOT/scripts/rollback.sh" --python --dry-run
    exit 0
  fi

  # Disable the v2-only writers BEFORE the Python rollback (rollback.sh repeats this
  # idempotently). All commands go through run()/remove(); under --dry-run nothing runs.
  run systemctl disable --now sv-sentinel.timer sv-sentinel.service sv-hw.service \
      sv-epp.timer sv-epp.path sv-soak.timer sv-soak.service 2>/dev/null || true
  "$ROOT/scripts/rollback.sh" --python

  # The Python-era executor patches are retired (A8): drop any deployed copy.
  remove /usr/local/bin/panafanpwrd-state-patch
  remove /usr/local/bin/panafanpwrd-pl-patch
  remove /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf
  remove /etc/systemd/system/sv-sentinel.service
  remove /etc/systemd/system/sv-sentinel.timer
  remove /etc/systemd/system/sv-sentinel.service.d
  remove /etc/tmpfiles.d/sv-sentinel.conf
  remove /usr/local/lib/sv/sv-sentinel.sh
  remove /run/sv-sentinel
  # The Rust executor, EPP applier and soak trio are part of the v2 stack too.
  remove /usr/local/bin/sv
  remove /usr/local/bin/sv-hw
  remove /usr/local/bin/sv-tray
  remove /usr/local/bin/sv-soak-sample
  remove /usr/local/bin/sv-soak-verdict
  remove /usr/local/bin/sv-soak-drive
  remove /usr/local/bin/soak_common.py
  remove /usr/local/lib/sv/sv-epp.sh
  remove /usr/local/lib/sv/sv-acpi-guard.sh
  remove /usr/local/lib/sv/manifest.sha256
  remove /usr/local/share/man/man1/sv.1
  remove /etc/systemd/system/sv-acpi-guard.service
  remove /etc/systemd/system/sv-hw.service
  remove /etc/systemd/system/sv-epp.service
  remove /etc/systemd/system/sv-epp.timer
  remove /etc/systemd/system/sv-epp.path
  remove /etc/systemd/system/sv-soak.service
  remove /etc/systemd/system/sv-soak.timer
  remove /etc/systemd/system/sv-soak-window-verdict.service
  remove /etc/systemd/system/sv-soak-window-verdict.timer
  remove /etc/sv-hw.conf
  remove /etc/sv-soak-window.conf
  remove /etc/udev/rules.d/64-sv-epp-power.rules
  run udevadm control --reload-rules 2>/dev/null || true
  run systemctl daemon-reload || true
  echo "uninstalled sv v2 (sentinel disabled, Python governor restored, binary removed)"
  exit 0
fi

if [ "$BUILD" -eq 1 ]; then
  # TASKS S6: the executor no longer carries a PPD observer (no zbus/tokio in the
  # privileged process), so the build is plain --all-features.
  ( cd "$ROOT" && cargo build --release --offline --locked --all-features )
fi

[ -x "$ROOT/target/release/sv" ] || { echo "no binary; pass --build" >&2; exit 1; }
# Check every binary BEFORE installing the first one: a missing sv-hw/sv-tray used to abort the
# deploy half-way through (`set -e`), leaving new governor + old executor on disk.
for bin in sv sv-hw sv-tray; do
  [ -x "$ROOT/target/release/$bin" ] || { echo "missing $bin; pass --build" >&2; exit 1; }
done

require_root
mkdir -p "$BACKUP"
snapshot_release

# 1) Binary.
save /usr/local/bin/sv
install -m 0755 "$ROOT/target/release/sv" /usr/local/bin/sv
install -m 0755 "$ROOT/target/release/sv-hw" /usr/local/bin/sv-hw
# The tray was installed by hand before (TASKS T7); install it here so a deploy keeps it in
# sync with the source it shares -- the tray reads /etc/sv.conf and writes the intent files.
save /usr/local/bin/sv-tray
install -m 0755 "$ROOT/target/release/sv-tray" /usr/local/bin/sv-tray
# Round 28 S1: record what was just installed, world-readable, so `sv doctor` can verify the
# deployed set even when the caller has no build checkout (fedora/root both read this).
# Only hashes and the version: no paths, no host names.
# TASKS r98 T135: the turbo policy file. Create it once as `auto`; never overwrite the
# owner's choice on a redeploy. The directory is group-writable by sv-ctl, so the menu and
# `sv turbo` can rewrite it without root.
install -d -m 2775 -o sv -g sv-ctl /var/lib/sv
if [ ! -e /var/lib/sv/turbo ]; then
  printf 'auto\n' > /var/lib/sv/turbo
  chown root:sv-ctl /var/lib/sv/turbo 2>/dev/null || true
  chmod 0664 /var/lib/sv/turbo
fi

install -d -m 0755 /usr/local/lib/sv
manifest_tmp="$(mktemp /usr/local/lib/sv/.manifest.XXXXXX)"
{
  echo "# written by scripts/deploy.sh"
  echo "version=$(awk -F'"' '/^version = /{print $2; exit}' "$ROOT/Cargo.toml")"
  ( cd /usr/local/bin && sha256sum sv sv-hw sv-tray )
} > "$manifest_tmp"
chmod 0644 "$manifest_tmp"
mv -f "$manifest_tmp" /usr/local/lib/sv/manifest.sha256
# The unit files point at this copy (TASKS D4: no development-machine paths in unit files).
install -d -m 0755 /usr/local/share/doc/sv
install -m 0644 "$ROOT/DESIGN.md" "$ROOT/README.md" /usr/local/share/doc/sv/
# TASKS r66 T80: every unit says `Documentation=man:sv(1)`; without this install,
# `systemd-analyze verify` fails with "Can't show sv(1)" and `man sv` finds nothing.
install -d -m 0755 /usr/local/share/man/man1
install -m 0644 "$ROOT/docs/man/sv.1" /usr/local/share/man/man1/sv.1

# 2) Governor unit + drop-ins.
save /etc/systemd/system/sv.service
install -m 0644 "$ROOT/systemd/sv.service" /etc/systemd/system/sv.service
install -m 0644 "$ROOT/systemd/sv-hw.service" /etc/systemd/system/sv-hw.service
# 2a) acpi_call repair unit. sv-hw binds /proc/acpi/call, so a missing module is a 226/NAMESPACE
#     crash loop (2026-11-04: 4291 restarts, killed only by hand). The guard is ordered before
#     sv-hw and repairs the dkms source from the cached package, with no network.
save /etc/systemd/system/sv-acpi-guard.service
install -m 0644 "$ROOT/systemd/sv-acpi-guard.service" /etc/systemd/system/sv-acpi-guard.service
install -D -m 0755 "$ROOT/scripts/sv-acpi-guard.sh" /usr/local/lib/sv/sv-acpi-guard.sh
for conf in "$ROOT"/systemd/sv.service.d/*.conf; do
  save "/etc/systemd/system/sv.service.d/$(basename "$conf")"
  install -D -m 0644 "$conf" "/etc/systemd/system/sv.service.d/$(basename "$conf")"
done

# 3) Governor tunables (only if absent, so an operator edit is never clobbered).
if [ ! -e /etc/sv.conf ]; then
  install -m 0644 "$ROOT/systemd/sv.conf.example" /etc/sv.conf
  echo "installed /etc/sv.conf (defaults; edit [governor] to tune)"
# TASKS r118 T201: an EXISTING file is never overwritten, but a silent divergence left this
# machine on wording that described deleted keys and a live `vendor_perf=true` that the
# example has commented out. One NOTE, no failure, no write.
elif ! cmp -s /etc/sv.conf "$ROOT/systemd/sv.conf.example"; then
  echo "NOTE: /etc/sv.conf differs from the shipped example (kept; review it)"
fi

# 3b) Executor tunables. The executor reads /etc/sv-hw.conf for `run_as`; without it
#     sv-hw STAYS ROOT (Uid 0), so this is a privilege-drop precondition, not decoration.
if [ ! -e /etc/sv-hw.conf ]; then
  install -m 0644 "$ROOT/systemd/sv-hw.conf.example" /etc/sv-hw.conf
  echo "installed /etc/sv-hw.conf (run_as drops the executor's privileges)"
fi

# 3c) Three-profile safety baseline. `sv-hw` reads it (--profile-config); without
#     it the governor only warns and a REFM switch can unpin EC 0x79.
if [ ! -e /etc/sv-profiles.conf ]; then
  install -m 0644 "$ROOT/systemd/sv-profiles.conf.example" /etc/sv-profiles.conf
  echo "installed /etc/sv-profiles.conf (three-profile fan_profile=cool baseline)"
fi

# 4) Thermal sentinel (script + units + heartbeat dir), installed AND enabled.
install -D -m 0755 "$ROOT/sentinel/sv-sentinel.sh" /usr/local/lib/sv/sv-sentinel.sh
install -m 0644 "$ROOT/systemd/sv-sentinel.service" /etc/systemd/system/sv-sentinel.service
install -m 0644 "$ROOT/systemd/sv-sentinel.timer" /etc/systemd/system/sv-sentinel.timer
install -m 0644 "$ROOT/systemd/sv-sentinel.tmpfiles.conf" /etc/tmpfiles.d/sv-sentinel.conf
install -D -m 0644 "$ROOT/systemd/sv-sentinel.service.d/40-fallback.conf" \
  /etc/systemd/system/sv-sentinel.service.d/40-fallback.conf
if [ "$DRY" -eq 0 ]; then
  systemd-tmpfiles --create /etc/tmpfiles.d/sv-sentinel.conf 2>/dev/null || true
  # TASKS r114 T168: tmpfiles only sets modes on entries it CREATES. An existing directory
  # from an older deploy may still be 0775 (now tightened), so re-assert the modes.
  [ -d /run/sv-sentinel ] && chmod 0755 /run/sv-sentinel 2>/dev/null || true
  [ -f /run/sv-sentinel/governor.lock ] && chmod 0644 /run/sv-sentinel/governor.lock 2>/dev/null || true
fi

# 4b) EPP/turbo applier (SKIN-THERMAL section 12.1-6): the unprivileged governor cannot write
#     the intel_pstate nodes, so this small root oneshot does -- on a timer, reading the same
#     intent file. Idempotent, so a steady intent writes nothing.
install -D -m 0755 "$ROOT/scripts/sv-epp.sh" /usr/local/lib/sv/sv-epp.sh
# r176 S1: the shared shell path reader, sourced by both helper scripts from this directory.
install -m 0644 "$ROOT/scripts/sv-paths.sh" /usr/local/lib/sv/sv-paths.sh
install -m 0644 "$ROOT/systemd/sv-epp.service" /etc/systemd/system/sv-epp.service
install -m 0644 "$ROOT/systemd/sv-epp.timer" /etc/systemd/system/sv-epp.timer
# Round 33.2 S2 / r143 S1: the event trigger on the governor's lever (+ mode/tier/turbo).
# Additive: the timer above stays the 5 min backstop, and the path is only a trigger for
# the same oneshot.
install -m 0644 "$ROOT/systemd/sv-epp.path" /etc/systemd/system/sv-epp.path

# 4b-2) Power-state trigger (SV-TASKS section 7.2, "method B"): a udev rule re-runs the EPP
#       applier the instant the AC adapter changes state, so a plug/unplug switches the OS
#       lever in well under the 5 min timer period. Additive: the timer stays the backstop.
install -m 0644 "$ROOT/systemd/64-sv-epp-power.rules" /etc/udev/rules.d/64-sv-epp-power.rules
# `systemd-tmpfiles` + `udevadm` are the side effects a --dry-run must NOT trigger (audit #4).
if [ "$DRY" -eq 0 ]; then
  udevadm control --reload-rules 2>/dev/null || true
fi

# 4c) Soak tooling: installed here so a deploy keeps the trio in sync with the source the
#     timer runs (sv-soak.service -> /usr/local/bin/sv-soak-sample). It was installed by hand
#     before, which let the sampler drift from the source.
install -m 0755 "$ROOT/scripts/soak-sample.py" /usr/local/bin/sv-soak-sample
install -m 0755 "$ROOT/scripts/soak-verdict.py" /usr/local/bin/sv-soak-verdict
install -m 0755 "$ROOT/scripts/soak-drive.py" /usr/local/bin/sv-soak-drive
# TASKS r118 T196: the shared claim vocabulary, imported by both soak tools. It must sit in
# the SAME directory as the installed scripts (sys.path[0]); a missing copy makes them fail
# loudly at startup instead of silently judging with a stale list.
install -m 0644 "$ROOT/scripts/soak_common.py" /usr/local/bin/soak_common.py
# The sampler UNITS were never installed before, so a fresh deploy had no 5-min sampler at all
# (SV-TASKS §7.3 audit).
install -m 0644 "$ROOT/systemd/sv-soak.service" /etc/systemd/system/sv-soak.service
install -m 0644 "$ROOT/systemd/sv-soak.timer" /etc/systemd/system/sv-soak.timer

# 4d) The soak-window verdict watch was removed (2026-11-07 C3): the verdict is now a
#     manual `sv-soak-verdict --since`. Any legacy install is cleaned up by --uninstall;
#     nothing is installed here, and no 24h window is armed.

# 5) Executor patches: RETIRED (A8). The `panafanpwrd-{state,pl}-patch` scripts patched the
#    Python executor; `sv-hw` serves `state`/`set-power-limits` natively. Their SOURCES are
#    archived under `docs/archive/legacy-scripts/` (r212); the removal below stays because a
#    machine that ran an old deploy still has the installed copies. Running the pl-patch
#    unconditionally used to abort the whole deploy under `set -e`.
# TASKS r118 T203: every destructive command goes through `remove()`, so `--dry-run` really is
# inert (these two bare `rm -f` calls deleted for real while the run said "dry-run").
remove /usr/local/bin/panafanpwrd-state-patch /usr/local/bin/panafanpwrd-pl-patch
remove /etc/systemd/system/panafanpwrd-ppd.service.d/40-state-patch-reassert.conf \
       /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf

systemctl daemon-reload

if [ "$DRY" -eq 1 ]; then
  echo "dry-run: installed, but services NOT (re)started."
  echo "start them explicitly with: systemctl restart sv.service && systemctl enable --now sv-sentinel.timer"
  exit 0
fi

# Restart the executor FIRST, then the governor, so the governor reconnects to the freshly
# installed binary (a redeploy used to leave the old sv-hw running).
#
# A failed start must NOT abort the script (`set -e` used to stop here): the units below still
# have to be ENABLED, otherwise one bad start leaves the whole stack disabled after the next
# boot. Record the failure and report it at the end.
restart_ok=1
if ! systemctl restart sv-hw.service; then
  restart_ok=0
  echo "ERROR: sv-hw.service failed to start (the EC is not being written); see journalctl -u sv-hw.service" >&2
fi
if ! systemctl restart sv.service; then
  restart_ok=0
  echo "ERROR: sv.service failed to start; see journalctl -u sv.service" >&2
fi
# Enable, not just restart: a fresh install left the v2 units dead after the first reboot
# (SV-TASKS §7.3 audit). The soak sampler is part of the v2 stack too.
systemctl enable sv-hw.service sv.service
systemctl enable --now sv-sentinel.timer || restart_ok=0
systemctl enable --now sv-epp.timer || restart_ok=0
systemctl enable --now sv-epp.path || restart_ok=0
# TASKS r144 S1: `sv` writes the lever on its first tick, but the path unit is started
# AFTER that, so its inotify watch misses the change and the machine can disagree for up to
# the 5 min backstop. Apply the lever once here so a deploy lands consistent immediately.
systemctl start sv-epp.service || restart_ok=0
systemctl enable --now sv-soak.timer || restart_ok=0
sleep 1
systemctl --no-pager --lines=8 status sv.service || true
systemctl --no-pager status sv-sentinel.timer 2>/dev/null | head -4 || true

# A "successful deploy" that leaves the governor dormant is a trap: every unit is active but
# nothing governs, because /var/lib/sv/mode decides and its default is `system`.
# TASKS C2: ask the policy reader instead of parsing the file here (a fifth dialect).
# TASKS r118 T203: this ran under `set -euo pipefail`, and a failing `sv policy` (an executor
# or socket problem -- exactly when the warning matters) aborted the deploy BEFORE the acpi
# cache warning and the DEPLOY FAILED summary below. A failure now reads as an empty mode.
ctrl_mode="$(/usr/local/bin/sv policy --kv 2>/dev/null | sed -n 's/^control=//p' || true)"
if [ "$ctrl_mode" != "sv" ]; then
  echo
  echo "NOTE: control mode is '${ctrl_mode:-<missing>}' -> the governor is DORMANT and the"
  echo "      sentinel is disarmed. Enable the closed loop with: sudo sv mode sv"
fi

# The acpi_call repair unit can only restore a deleted source tree from this local rpm copy.
# Nothing else installs it, so a missing/stale cache silently disables the self-heal and the
# 2026-11-04 failure (dkms source deleted by an upgrade) would come back. Warn loudly; do not
# fail the deploy, because the module may already be loaded and the cache is only the repair path.
ACPI_CACHE=/var/lib/sv/packages/acpi_call-dkms.rpm
acpi_cache_state=ok
if [ ! -f "$ACPI_CACHE" ]; then
  acpi_cache_state="missing"
else
  cached_ver="$(rpm -qp --qf '%{VERSION}' "$ACPI_CACHE" 2>/dev/null || true)"
  installed_ver="$(rpm -q --qf '%{VERSION}' acpi_call-dkms 2>/dev/null || true)"
  if [ -n "$installed_ver" ] && [ "$cached_ver" != "$installed_ver" ]; then
    acpi_cache_state="stale (cache $cached_ver, installed $installed_ver)"
  fi
fi
if [ "$acpi_cache_state" != "ok" ]; then
  echo
  echo "WARN: the acpi_call repair cache is $acpi_cache_state: $ACPI_CACHE"
  echo "      sv-acpi-guard can rebuild /proc/acpi/call only from this copy. Refresh it with:"
  echo "        sudo dnf download --destdir /tmp acpi_call-dkms"
  echo "        sudo install -D -m0644 /tmp/acpi_call-dkms-*.rpm $ACPI_CACHE"
fi

if [ "$restart_ok" -eq 0 ]; then
  echo
  echo "DEPLOY FAILED: at least one unit did not start (files are installed)." >&2
  echo "Fix the cause above and re-run, or roll back with: $ROOT/scripts/rollback.sh" >&2
  exit 1
fi

echo
# TASKS r114 T167: root cannot (and must not) guess the desktop user's systemd bus. Say the
# exact command instead of silently leaving the old tray process on the new file.
echo "note: the desktop user's sv-tray is not restarted by root; run:"
echo "      systemctl --user restart sv-tray"
echo "roll back with: $ROOT/scripts/rollback.sh"

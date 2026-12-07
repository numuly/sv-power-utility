#!/usr/bin/env bash
# Doc-truth gate (TASKS r116 T189): known STALE sentences must not creep back into the
# documents and comments that describe the CURRENT system.
#
# What is "live": README/AGENTS/DEPLOYMENT/REPRODUCIBLE, docs/README, the man page, the
# systemd units, the sentinel script, scripts/*.sh and every crate's src/*.rs.
# What is "history": docs/archive/** (never scanned), plus docs/ROADMAP.md, DESIGN.md,
# docs/sv-spec.md and docs/FINDINGS.md, which carry their own "历史/证据" banner. Historical
# files may keep old numbers; live files may only keep a hit when the line itself says it is
# historical (历史/当时/收紧/used to/...).
#
# Read-only. `--self-test` injects one stale sentence into a temp tree and requires a failure.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SELF="$ROOT/scripts/check-doc-truth.sh"

# The stale phrases from the r116 task book. Keep this list literal: it is the contract.
STALE_RE='MSRV 1\.85|14 步|14-step|菜单里只有|五步计划|five steps|秒级回到 Python|Python sv\.py stays|roll back to Python|at most nine|第三十二轮|项目完结|(^|[^-])-C remap-path-prefix|八项|entry 30 s|nothing but the four lines|deployed Python executor does|Python executor is still the only writer|0775'

# A live-line exemption: it must NAME the history/exception in the same line.
ALLOW_RE='历史|当时|收紧|tightened|/var/lib/sv|used to|History:|写作时|已解决|阶段完结|历史规格|历史审计'

LIVE_FILES=(
  README.md AGENTS.md DEPLOYMENT.md REPRODUCIBLE.md
  docs/README.md docs/man/sv.1 docs/GLOSSARY.md docs/PLATFORMS.md
  docs/GATES.md docs/OWNERSHIP.md
  systemd/README.md
  sentinel/sv-sentinel.sh
)

scan_root() { # <root>; returns 1 on any unexplained stale hit
  local root="$1" fail=0 f line no
  local files=()
  for f in "${LIVE_FILES[@]}"; do
    [ -f "$root/$f" ] && files+=("$root/$f")
  done
  # Unit files and shell scripts: current operational text.
  while IFS= read -r -d '' f; do files+=("$f"); done < <(
    find "$root/systemd" -maxdepth 2 -type f \( -name '*.service' -o -name '*.timer' \
      -o -name '*.path' -o -name '*.conf' \) -print0 2>/dev/null
  )
  while IFS= read -r -d '' f; do
    [ "$f" = "$SELF" ] && continue
    files+=("$f")
  done < <(find "$root/scripts" -maxdepth 1 -type f -name '*.sh' -print0 2>/dev/null)
  while IFS= read -r -d '' f; do files+=("$f"); done < <(
    find "$root/crates" -maxdepth 3 -path '*/src/*.rs' -type f -print0 2>/dev/null
  )

  for f in "${files[@]}"; do
    # `grep -n` keeps the line number for the report; -E is POSIX ERE (no PCRE-only syntax).
    while IFS=: read -r no line; do
      [ -n "$no" ] || continue
      if [[ "$line" =~ $ALLOW_RE ]]; then
        continue
      fi
      echo "STALE $f:$no: $line" >&2
      fail=1
    done < <(grep -nE "$STALE_RE" "$f" 2>/dev/null || true)
  done
  return "$fail"
}

# TASKS r118 T202: COMPUTABLE gates, not a blacklist. Two numbers that drifted:
#   * README's "N 个场景" must equal the CASES length in the trace test AND the number of
#     files in `crates/sv-sim/traces` (7 vs 11 was the r118 finding);
#   * every `crates/<crate>/tests/<file>.rs` path README quotes must exist.
check_counts() { # <root>; returns 1 on any mismatch
  local root="$1" fail=0 n files claimed path
  local trace="$root/crates/sv-sim/tests/refactor_trace.rs"
  local traces="$root/crates/sv-sim/traces"
  if [ -f "$trace" ]; then
    n=$(sed -nE 's/^const CASES: \[&str; ([0-9]+)\] = \[.*$/\1/p' "$trace" | head -1)
    if [ -z "$n" ]; then
      echo "DOC TRUTH FAILED: cannot read the CASES length from $trace" >&2
      fail=1
    else
      if [ -d "$traces" ]; then
        files=$(find "$traces" -maxdepth 1 -type f | wc -l | tr -d ' ')
        if [ "$files" -ne "$n" ]; then
          echo "DOC TRUTH FAILED: CASES=$n but $traces holds $files file(s)" >&2
          fail=1
        fi
      fi
      if [ -f "$root/README.md" ]; then
        claimed=$(grep -oE '[0-9]+ 个场景' "$root/README.md" 2>/dev/null | head -1 \
          | grep -oE '^[0-9]+' || true)
        if [ "$claimed" != "$n" ]; then
          echo "DOC TRUTH FAILED: README says '${claimed:-?} 个场景', the trace test has $n" >&2
          fail=1
        fi
      fi
    fi
  fi
  if [ -f "$root/README.md" ]; then
    while IFS= read -r path; do
      [ -n "$path" ] || continue
      if [ ! -f "$root/$path" ]; then
        echo "DOC TRUTH FAILED: README references a path that does not exist: $path" >&2
        fail=1
      fi
    done < <(grep -oE 'crates/[a-z-]+/tests/[a-z_]+\.rs' "$root/README.md" 2>/dev/null | sort -u)
  fi
  return "$fail"
}

# TASKS r142 S1: COMPUTABLE facts. Each was a hand-maintained prose number that could drift
# from the code without any gate noticing (r141's "14 steps" survived a new step; the r138
# doctor count, the command table, the unit list and the envelopes had the same exposure).
check_live_facts() { # <root>; returns 1 on any mismatch
  local root="$1" fail=0 readme claimed checks commands cmd units_n want got steps
  local f n man cver mver
  readme="$root/README.md"

  # README "N 项只读自检" == the number of check_* items in doctor::diagnose().
  claimed=$(grep -oE '[0-9]+ 项只读自检' "$readme" 2>/dev/null | head -1 | grep -oE '^[0-9]+' || true)
  checks=$(sed -n '/^pub fn diagnose/,/^}/p' "$root/crates/sv/src/doctor.rs" 2>/dev/null \
    | grep -cE '^[[:space:]]+check_[a-z0-9_]+\(snap\),' || true)
  if [ -z "$claimed" ] || [ "$claimed" != "$checks" ]; then
    echo "DOC TRUTH FAILED: README says '${claimed:-?} 项只读自检', doctor has ${checks:-?}" >&2
    fail=1
  fi

  # Every `sv <command>` example in README must be a real command.
  commands=$(grep -oE 'name: "[a-z-]+"' "$root/crates/sv/src/cli.rs" 2>/dev/null \
    | sed -E 's/name: "([a-z-]+)"/\1/' | sort -u)
  while IFS= read -r cmd; do
    [ -n "$cmd" ] || continue
    case "$cmd" in -*) continue ;; esac
    if ! printf '%s\n' "$commands" | grep -Fqx -- "$cmd"; then
      echo "DOC TRUTH FAILED: README uses 'sv $cmd', which is not in the command table" >&2
      fail=1
    fi
  done < <(grep -E '^sv [a-z-]+' "$readme" 2>/dev/null | awk '{print $2}' | sort -u)

  # "六个系统单元" == START_UNITS.
  if grep -q '六个系统单元' "$readme" 2>/dev/null; then
    units_n=$(sed -n '/pub const START_UNITS/,/];/p' "$root/crates/sv/src/service.rs" 2>/dev/null \
      | grep -c '"')
    if [ "${units_n:-0}" -ne 6 ]; then
      echo "DOC TRUTH FAILED: README says 六个系统单元, START_UNITS has ${units_n:-0}" >&2
      fail=1
    fi
  fi

  # The envelope triple in README == Spp::pl_envelope_w().
  want=$(grep -oE '10/17/20 W' "$readme" 2>/dev/null | head -1 | sed 's/ W$//' || true)
  got=$(sed -n '/pub const fn pl_envelope_w/,/^    }/p' "$root/crates/sv-core/src/model.rs" 2>/dev/null \
    | grep -oE '=> [0-9]+' | grep -oE '[0-9]+' | paste -sd/ -)
  if [ -z "$want" ] || [ "$want" != "$got" ]; then
    echo "DOC TRUTH FAILED: README envelope is '${want:-?}', model.rs has '${got:-?}'" >&2
    fail=1
  fi

  # engine::STEPS == the number quoted in AGENTS/docs/README/curve.rs.
  steps=$(grep -oE 'pub const STEPS: usize = [0-9]+' "$root/crates/sv-core/src/engine.rs" 2>/dev/null \
    | grep -oE '[0-9]+$' || true)
  for f in AGENTS.md docs/README.md crates/sv-core/src/curve.rs; do
    [ -f "$root/$f" ] || continue
    n=$(grep -oE 'STEPS[^0-9]{0,30}[0-9]+' "$root/$f" 2>/dev/null | head -1 | grep -oE '[0-9]+$' || true)
    if [ -z "$steps" ] || [ "$n" != "$steps" ]; then
      echo "DOC TRUTH FAILED: $f quotes step count '${n:-?}', engine::STEPS is '${steps:-?}'" >&2
      fail=1
    fi
  done

  # r224 S6: the man page's .TH version must equal Cargo.toml. "sv 2.0.0" survived two
  # releases because nothing compared the two.
  man="$root/docs/man/sv.1"
  if [ ! -f "$man" ]; then
    # r226 S1: a comparison that did not happen is not OK. The packaged builds would fail
    # in dh_install/PKGBUILD, but the gate must not silently pass a missing man page.
    echo "DOC TRUTH FAILED: $man is missing (cannot compare the .TH version)" >&2
    fail=1
  else
    cver=$(grep -m1 '^version = "' "$root/Cargo.toml" | awk -F'"' '{print $2}')
    mver=$(grep -m1 '^\.TH SV 1 ' "$man" | awk -F'"' '{print $4}' | sed 's/^sv //')
    if [ -z "$cver" ] || [ -z "$mver" ] || [ "$mver" != "$cver" ]; then
      echo "DOC TRUTH FAILED: man .TH version '${mver:-?}' != Cargo.toml '${cver:-?}'" >&2
      fail=1
    fi
  fi
  return "$fail"
}

# TASKS r147 S3: the platform truth is COMPUTABLE. The code allowlist, the live docs and the
# `--help` text must name the same range, `docs/PLATFORMS.md` must exist, and the live tree
# must not contain a "just add a config section/table entry" promise.
check_platform_truth() { # <root>; returns 1 on any mismatch
  local root="$1" fail=0 prefix doc
  prefix=$(sed -nE 's/^pub const SUPPORTED_PREFIX: &str = "([^"]+)";.*$/\1/p' \
    "$root/crates/sv-core/src/platform.rs" 2>/dev/null | head -1)
  if [ -z "$prefix" ]; then
    echo "DOC TRUTH FAILED: cannot read SUPPORTED_PREFIX from sv-core/src/platform.rs" >&2
    return 1
  fi
  doc="$root/docs/PLATFORMS.md"
  if [ ! -f "$doc" ]; then
    echo "DOC TRUTH FAILED: docs/PLATFORMS.md is missing" >&2
    fail=1
  else
    if ! grep -qE "(只支持|只有|only) .?${prefix}\\*" "$doc"; then
      echo "DOC TRUTH FAILED: PLATFORMS.md does not say only ${prefix}*" >&2
      fail=1
    fi
    if ! grep -q "${prefix}\\*" "$doc"; then
      echo "DOC TRUTH FAILED: PLATFORMS.md does not name ${prefix}*" >&2
      fail=1
    fi
  fi
  # Every surface that could be read as "supported range" must name the code prefix.
  local f
  for f in README.md AGENTS.md docs/GLOSSARY.md \
    systemd/sv-profiles.conf.example crates/sv-hw/src/main.rs docs/PLATFORMS.md; do
    [ -f "$root/$f" ] || continue
    if ! grep -q "${prefix}\\*" "$root/$f"; then
      echo "DOC TRUTH FAILED: $f does not name the code prefix ${prefix}*" >&2
      fail=1
    fi
    if [ "$f" != "docs/PLATFORMS.md" ] && ! grep -q "PLATFORMS.md" "$root/$f"; then
      echo "DOC TRUTH FAILED: $f does not point at docs/PLATFORMS.md" >&2
      fail=1
    fi
  done
  # Live blacklist: a promise that a config/table addition supports new models. A line that
  # says "not / 不是 / 不能" is the truthful warning, not a promise.
  local bad='支持 ?SV[1-9]|支持所有 ?SV|加.{0,20}(配置段|表项).{0,30}(就能|即可|可以).{0,20}(机型|支持)|add (a )?(config|table).{0,30}(to )?(add|support)|未来起点|将来做时|以后支持|future start|will support'
  local line no
  for f in README.md AGENTS.md docs/GLOSSARY.md docs/PLATFORMS.md \
    systemd/sv-profiles.conf.example crates/sv-hw/src/main.rs; do
    [ -f "$root/$f" ] || continue
    while IFS=: read -r no line; do
      [ -n "$no" ] || continue
      if [[ "$line" =~ (不是|不能|not|Not|needs|需要) ]]; then
        continue
      fi
      echo "DOC TRUTH FAILED: $f:$no promises multi-model support: $line" >&2
      fail=1
    done < <(grep -nE "$bad" "$root/$f" 2>/dev/null || true)
  done
  return "$fail"
}

# r199 C6: `intent`/`mode` are hidden compatibility aliases. Live docs may mention them only
# with an explicit alias/hidden marker; the primary entry must be `sv tier`/`sv firmware`.
check_primary_commands() { # <root>; returns 1 when a hidden alias is taught as a main command
  local root="$1" fail=0 f line no
  for f in README.md DEPLOYMENT.md docs/man/sv.1; do
    [ -f "$root/$f" ] || continue
    while IFS=: read -r no line; do
      if [[ "$line" =~ sv\ (intent|mode) ]] \
        && [[ ! "$line" =~ (alias|hidden|兼容|legacy|旧别名) ]]; then
        echo "DOC TRUTH FAILED: hidden alias as primary command: $f:$no: $line" >&2
        fail=1
      fi
    done < <(grep -nE 'sv (intent|mode)' "$root/$f" 2>/dev/null || true)
  done
  return "$fail"
}

# r204 D1: eight retired SKIN-THERMAL phrasings are not in the r116 STALE_RE, so the
# ordinary scan cannot catch a regression. Check them explicitly; a line marked 历史/当时
# is allowed (the document keeps a historical design section on purpose).
SKIN_STALE_RE='只用封装温度|一路没用|（不用）风扇转速 0x77|已实现、默认关|v1（现状）|待拍板|high = 硬线 46|skin < 48'
check_skin_thermal_truth() { # <root>; returns 1 on an unmarked retired phrase
  local root="$1" fail=0 no line f
  f="$root/docs/SKIN-THERMAL.md"
  [ -f "$f" ] || return 0
  while IFS=: read -r no line; do
    if [[ "$line" =~ 历史 ]] || [[ "$line" =~ 当时 ]]; then
      continue
    fi
    echo "DOC TRUTH FAILED: docs/SKIN-THERMAL.md:$no retired wording: $line" >&2
    fail=1
  done < <(grep -nE "$SKIN_STALE_RE" "$f" 2>/dev/null || true)
  return "$fail"
}

if [ "${1:-}" = "--self-test" ]; then
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/sv-doc-truth.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  mkdir -p "$tmp/docs" "$tmp/scripts" "$tmp/systemd" "$tmp/crates/sv/src" "$tmp/sentinel"
  printf '菜单里只有 Quit tray\n' > "$tmp/README.md"
  if scan_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: an injected stale sentence passed" >&2
    exit 1
  fi
  printf '菜单包含档位、固件、turbo、详情和退出。\n' > "$tmp/README.md"
  if ! scan_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: the cleaned tree still fails" >&2
    exit 1
  fi

  printf 'sv intent balanced\n' >> "$tmp/README.md"
  if check_primary_commands "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a hidden alias taught as primary passed" >&2
    exit 1
  fi
  printf '菜单包含档位、固件、turbo、详情和退出。\n' > "$tmp/README.md"

  printf '只用封装温度，Skin1/Skin2 一路没用。\n' > "$tmp/docs/SKIN-THERMAL.md"
  if check_skin_thermal_truth "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a retired skin-thermal phrase passed" >&2
    exit 1
  fi
  printf '（历史）只用封装温度，Skin1/Skin2 一路没用。\n' > "$tmp/docs/SKIN-THERMAL.md"
  if ! check_skin_thermal_truth "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a marked historical phrase was rejected" >&2
    exit 1
  fi

  # TASKS r118 T202: the computable gates must accept a correct tree and reject a drifted one.
  mkdir -p "$tmp/crates/sv-sim/tests" "$tmp/crates/sv-sim/traces"
  printf 'const CASES: [&str; 2] = [\n    "a",\n    "b",\n];\n' \
    > "$tmp/crates/sv-sim/tests/refactor_trace.rs"
  : > "$tmp/crates/sv-sim/traces/a"
  : > "$tmp/crates/sv-sim/traces/b"
  : > "$tmp/crates/sv-sim/tests/loop_integration.rs"
  printf '2 个场景，见 `crates/sv-sim/tests/loop_integration.rs`。\n' > "$tmp/README.md"
  if ! check_counts "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a correct scenario count/path was rejected" >&2
    exit 1
  fi
  printf '7 个场景，见 `crates/sv-sim/tests/loop_integration.rs`。\n' > "$tmp/README.md"
  if check_counts "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a wrong scenario count passed" >&2
    exit 1
  fi
  printf '2 个场景，见 `crates/sv-sim/tests/no_such_test.rs`。\n' > "$tmp/README.md"
  if check_counts "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a missing test path passed" >&2
    exit 1
  fi
  # TASKS r142 S1: the computable facts must accept a correct tree and reject EACH drift.
  mkdir -p "$tmp/crates/sv/src" "$tmp/crates/sv-core/src" "$tmp/systemd"
  printf 'sv doctor  # 13 项只读自检\n```sh\nsv status\nsv policy --kv\n```\n六个系统单元\n包络 10/17/20 W\n' \
    > "$tmp/README.md"
  {
    for i in $(seq 1 13); do printf '        check_thing%s(snap),\n' "$i"; done
  } > /tmp/.sv-doc-checks.$$
  {
    printf 'pub fn diagnose(snap: &Snapshot) -> Vec<Check> {\n    vec![\n'
    cat /tmp/.sv-doc-checks.$$
    printf '    ]\n}\n'
  } > "$tmp/crates/sv/src/doctor.rs"
  rm -f /tmp/.sv-doc-checks.$$
  printf 'const COMMANDS: &[Command] = &[\n    Command { name: "status", .. },\n    Command { name: "policy", .. },\n    Command { name: "doctor", .. },\n];\n' \
    > "$tmp/crates/sv/src/cli.rs"
  printf 'pub const START_UNITS: &[&str] = &[\n    "a",\n    "b",\n    "c",\n    "d",\n    "e",\n    "f",\n];\n' \
    > "$tmp/crates/sv/src/service.rs"
  printf 'pub const fn pl_envelope_w(self) -> u8 {\n    match self {\n        A => 10,\n        B => 17,\n        C => 20,\n    }\n}\n' \
    > "$tmp/crates/sv-core/src/model.rs"
  printf 'pub const STEPS: usize = 15;\n' > "$tmp/crates/sv-core/src/engine.rs"
  printf '`STEPS`（15）步编排\n' > "$tmp/AGENTS.md"
  printf '`STEPS`（15）步编排器\n' > "$tmp/docs/README.md"
  printf '//! [`crate::engine::STEPS`], 15) order\n' > "$tmp/crates/sv-core/src/curve.rs"
  mkdir -p "$tmp/docs/man"
  printf 'version = "1.2.3"\n' > "$tmp/Cargo.toml"
  printf '.TH SV 1 "2026-12-07" "sv 1.2.3" "User Commands"\n' > "$tmp/docs/man/sv.1"
  if ! check_live_facts "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a correct live-facts tree was rejected" >&2
    exit 1
  fi
  mkdir -p "$tmp/keep"
  cp "$tmp/README.md" "$tmp/keep/README.md"
  # doctor count
  printf 'sv doctor  # 12 项只读自检\n```sh\nsv status\nsv policy --kv\n```\n六个系统单元\n包络 10/17/20 W\n' \
    > "$tmp/README.md"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a wrong doctor count passed" >&2; exit 1; }
  cp "$tmp/keep/README.md" "$tmp/README.md"
  # command table
  printf 'sv doctor  # 13 项只读自检\n```sh\nsv nosuch\nsv policy --kv\n```\n六个系统单元\n包络 10/17/20 W\n' \
    > "$tmp/README.md"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: an unknown README command passed" >&2; exit 1; }
  cp "$tmp/keep/README.md" "$tmp/README.md"
  # units
  printf 'pub const START_UNITS: &[&str] = &[\n    "a",\n    "b",\n    "c",\n    "d",\n    "e",\n    "f",\n    "g",\n];\n' \
    > "$tmp/crates/sv/src/service.rs"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: seven units passed as 六个" >&2; exit 1; }
  printf 'pub const START_UNITS: &[&str] = &[\n    "a",\n    "b",\n    "c",\n    "d",\n    "e",\n    "f",\n];\n' \
    > "$tmp/crates/sv/src/service.rs"
  # envelopes
  printf 'pub const fn pl_envelope_w(self) -> u8 {\n    match self {\n        A => 10,\n        B => 16,\n        C => 20,\n    }\n}\n' \
    > "$tmp/crates/sv-core/src/model.rs"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a drifted envelope passed" >&2; exit 1; }
  printf 'pub const fn pl_envelope_w(self) -> u8 {\n    match self {\n        A => 10,\n        B => 17,\n        C => 20,\n    }\n}\n' \
    > "$tmp/crates/sv-core/src/model.rs"
  # steps
  printf '`STEPS`（14）步编排\n' > "$tmp/AGENTS.md"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a stale step count passed" >&2; exit 1; }
  printf '`STEPS`（15）步编排\n' > "$tmp/AGENTS.md"
  # man .TH version
  printf '.TH SV 1 "2026-12-07" "sv 9.9.9" "User Commands"\n' > "$tmp/docs/man/sv.1"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a drifted man version passed" >&2; exit 1; }
  printf '.TH SV 1 "2026-12-07" "sv 1.2.3" "User Commands"\n' > "$tmp/docs/man/sv.1"
  # missing man page: an unperformed comparison must fail, not be skipped
  rm -f "$tmp/docs/man/sv.1"
  check_live_facts "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a missing man page passed" >&2; exit 1; }
  printf '.TH SV 1 "2026-12-07" "sv 1.2.3" "User Commands"\n' > "$tmp/docs/man/sv.1"

  # TASKS r147 S3: the platform truth must accept a correct tree and reject EACH drift.
  mkdir -p "$tmp/crates/sv-core/src" "$tmp/crates/sv-hw/src" "$tmp/systemd" "$tmp/docs"
  printf 'pub const SUPPORTED_PREFIX: &str = "CFSV1";\n' \
    > "$tmp/crates/sv-core/src/platform.rs"
  printf '结论：只有 CFSV1*。\n' > "$tmp/docs/PLATFORMS.md"
  printf '平台只有 CFSV1*，见 docs/PLATFORMS.md。\n' > "$tmp/README.md"
  printf '平台只有 CFSV1*，见 docs/PLATFORMS.md。\n' > "$tmp/AGENTS.md"
  printf '平台只有 CFSV1*，见 docs/PLATFORMS.md。\n' > "$tmp/docs/GLOSSARY.md"
  printf '# 平台只有 CFSV1*，见 docs/PLATFORMS.md。\n' \
    > "$tmp/systemd/sv-profiles.conf.example"
  printf '//! CFSV1* only; docs/PLATFORMS.md\n' > "$tmp/crates/sv-hw/src/main.rs"
  if ! check_platform_truth "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a correct platform tree was rejected" >&2
    exit 1
  fi
  cp "$tmp/crates/sv-core/src/platform.rs" "$tmp/keep/platform.rs"
  printf 'pub const SUPPORTED_PREFIX: &str = "CFSV2";\n' \
    > "$tmp/crates/sv-core/src/platform.rs"
  check_platform_truth "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a drifted code prefix passed" >&2; exit 1; }
  cp "$tmp/keep/platform.rs" "$tmp/crates/sv-core/src/platform.rs"
  mv "$tmp/docs/PLATFORMS.md" "$tmp/keep/PLATFORMS.md"
  check_platform_truth "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a missing PLATFORMS.md passed" >&2; exit 1; }
  mv "$tmp/keep/PLATFORMS.md" "$tmp/docs/PLATFORMS.md"
  cp "$tmp/README.md" "$tmp/keep/README.platform"
  printf '支持所有 SV 机型。\n' >> "$tmp/README.md"
  check_platform_truth "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a multi-model promise passed" >&2; exit 1; }
  cp "$tmp/keep/README.platform" "$tmp/README.md"
  printf '将来做时再加平台表。\n' >> "$tmp/README.md"
  check_platform_truth "$tmp" >/dev/null 2>&1 && {
    echo "SELF-TEST FAILED: a roadmap-style sentence passed" >&2; exit 1; }
  cp "$tmp/keep/README.platform" "$tmp/README.md"

  echo "SELF-TEST PASSED: inject -> fail, clean -> pass, counts/paths -> checked, live facts (incl. man version) -> checked, platform -> checked"
  exit 0
fi

failed=0
if ! scan_root "$ROOT"; then
  echo "DOC TRUTH FAILED: update the line, or mark it 历史/当时 in the same line." >&2
  failed=1
fi
if ! check_counts "$ROOT"; then
  failed=1
fi
if ! check_live_facts "$ROOT"; then
  failed=1
fi
if ! check_platform_truth "$ROOT"; then
  failed=1
fi
if ! check_primary_commands "$ROOT"; then
  failed=1
fi
if ! check_skin_thermal_truth "$ROOT"; then
  failed=1
fi
[ "$failed" -eq 0 ] || exit 1
echo "DOC TRUTH PASSED"

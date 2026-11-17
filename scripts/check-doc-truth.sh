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
STALE_RE='MSRV 1\.85|菜单里只有|五步计划|five steps|秒级回到 Python|Python sv\.py stays|roll back to Python|at most nine|第三十二轮|项目完结|(^|[^-])-C remap-path-prefix|八项|entry 30 s|nothing but the four lines|deployed Python executor does|Python executor is still the only writer|0775'

# A live-line exemption: it must NAME the history/exception in the same line.
ALLOW_RE='历史|当时|收紧|tightened|/var/lib/sv|used to|History:|写作时|已解决|阶段完结|历史规格|历史审计'

LIVE_FILES=(
  README.md AGENTS.md DEPLOYMENT.md REPRODUCIBLE.md
  docs/README.md docs/man/sv.1 docs/GLOSSARY.md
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
  echo "SELF-TEST PASSED: inject -> fail, clean -> pass, counts/paths -> checked"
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
[ "$failed" -eq 0 ] || exit 1
echo "DOC TRUTH PASSED"

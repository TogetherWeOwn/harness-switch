#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
SPEC="$DIR/ProcessLifecycle.tla"
JAVA_BIN="${JAVA:-java}"

find_tlc() {
  if [[ -n "${TLA2TOOLS:-}" && -f "$TLA2TOOLS" ]]; then
    echo "$TLA2TOOLS"
    return 0
  fi
  local candidate
  for candidate in "$HOME"/.cache/tla2tools*.jar /usr/share/java/tla2tools.jar /opt/tla/tla2tools.jar; do
    if [[ -f "$candidate" ]]; then
      echo "$candidate"
      return 0
    fi
  done
  return 1
}

JAR="$(find_tlc || true)"
if [[ -z "$JAR" ]] && ! command -v tlc >/dev/null 2>&1; then
  printf 'TLC not found. Set TLA2TOOLS=/path/to/tla2tools.jar (with JAVA=java) or put tlc on PATH.\n' >&2
  exit 2
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

run_case() {
  local name="$1"
  local expect="$2"
  local cfg="$DIR/configs/${name}.cfg"
  local out="$WORK/${name}.out"
  local meta="$WORK/meta-${name}"
  mkdir -p "$meta"

  local rc=0
  if [[ -n "$JAR" ]]; then
    "$JAVA_BIN" -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers 1 -cleanup -metadir "$meta" -config "$cfg" "$SPEC" >"$out" 2>&1 || rc=$?
  else
    tlc -workers 1 -cleanup -metadir "$meta" -config "$cfg" "$SPEC" >"$out" 2>&1 || rc=$?
  fi

  local states
  states="$(awk '/states generated,/ { s = $4 } END { print (s == "" ? "?" : s) }' "$out")"

  if [[ "$expect" == "PASS" ]]; then
    if [[ "$rc" -eq 0 ]] && grep -q "Model checking completed. No error has been found." "$out"; then
      printf 'OK   %-38s PASS (%s distinct states)\n' "$name" "$states"
      return 0
    fi
    printf 'FAIL %-38s expected PASS, got exit %d\n' "$name" "$rc" >&2
    tail -n 30 "$out" >&2
    return 1
  fi

  if [[ "$expect" == "PROPERTY" ]]; then
    if [[ "$rc" -ne 0 ]] && grep -q "Temporal properties were violated." "$out"; then
      local steps
      steps="$(awk '/^State [0-9]+:/ { n = $2 } END { gsub(/:/, "", n); print (n == "" ? "?" : n - 1) }' "$out")"
      printf 'OK   %-38s caught temporal property (%s steps, %s distinct states)\n' "$name" "$steps" "$states"
      return 0
    fi
    printf 'FAIL %-38s expected temporal property violation, got exit %d\n' "$name" "$rc" >&2
    tail -n 30 "$out" >&2
    return 1
  fi

  if [[ "$rc" -ne 0 ]] && grep -q "Invariant ${expect} is violated." "$out"; then
    local steps
    steps="$(awk '/^State [0-9]+:/ { n = $2 } END { gsub(/:/, "", n); print (n == "" ? "?" : n - 1) }' "$out")"
    printf 'OK   %-38s caught %s (%s steps, %s distinct states)\n' "$name" "$expect" "$steps" "$states"
    return 0
  fi

  printf 'FAIL %-38s expected violation of %s, got exit %d\n' "$name" "$expect" "$rc" >&2
  tail -n 30 "$out" >&2
  return 1
}

fail=0

echo "== Past bugs (removing each fix must fail) =="
run_case bug-57-observed-no-standin          NoOrphan                || fail=1
run_case bug-96-reap-before-release          NoReapWhileWatcherArmed || fail=1
run_case bug-103-check-no-pdeathsig          NoOrphan                || fail=1
run_case bug-105-switched-reap-without-clear NoForeignSignal         || fail=1
run_case bug-106-sigchld-ignored             NoForeignSignal         || fail=1
run_case bug-106-watcher-stdout-held         PROPERTY                || fail=1

echo "== Signal witness (reaping the CLI before it ends must fail) =="
run_case bug-witness-reap-before-end         NoWitnessForeignSignal  || fail=1
run_case bug-witness-stop-news-reaps         NoWitnessForeignSignal  || fail=1

echo "== Historical main (397c9ee) and PR #108 (19c9cc7) gaps =="
run_case before-main-linux-observed          NoForeignSignal || fail=1
run_case before-main-linux-switched          NoOrphan        || fail=1
run_case before-pr108-linux-switched         NoOrphan        || fail=1
run_case before-pr108-linux-check            NoForeignSignal || fail=1
run_case before-pr108-linux-foreground       NoOrphan        || fail=1

echo "== New single-owner design: Linux (all 4 modes must pass) =="
run_case linux-observed                      PASS            || fail=1
run_case linux-switched                      PASS            || fail=1
run_case linux-check                         PASS            || fail=1
run_case linux-foreground                    PASS            || fail=1

echo "== New single-owner design: macOS =="
run_case macos-observed-wrapper              PASS            || fail=1
run_case macos-observed-follow               PASS            || fail=1
run_case macos-observed-watcher-foreign      NoForeignSignal || fail=1
run_case macos-observed-full                 NoOrphan        || fail=1
run_case macos-switched-foreign              PASS            || fail=1
run_case macos-switched                      NoOrphan        || fail=1
run_case macos-moved                         PASS            || fail=1

echo "== New single-owner design: Windows =="
run_case windows-observed-foreign            PASS            || fail=1
run_case windows-observed                    NoOrphan        || fail=1
run_case windows-switched-foreign            PASS            || fail=1
run_case windows-switched                    NoOrphan        || fail=1

exit "$fail"

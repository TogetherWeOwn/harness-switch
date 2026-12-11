#!/usr/bin/env bash
# T3 runs setup in the background, so agents can start before it ends.
# `setup-running` holds this PID until setup ends with `setup-done` or
# `setup-failed`, so agents wait instead of racing it with their own install.
set -euo pipefail

worktree=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
marker_dir="$worktree/.t3"
log="$marker_dir/setup.log"
mkdir -p "$marker_dir"
rm -f "$marker_dir/setup-done" "$marker_dir/setup-failed"
echo "$$" >"$marker_dir/setup-running"

finish() {
  local code=$?
  trap - EXIT
  if [ "$code" -eq 0 ]; then
    : >"$marker_dir/setup-done"
  else
    {
      echo "Setup exited with code $code."
      tail -n 30 "$log" 2>/dev/null || true
    } >"$marker_dir/setup-failed"
  fi
  rm -f "$marker_dir/setup-running"
}
trap finish EXIT
trap 'exit 1' INT TERM HUP

cd "$worktree"
git config core.hooksPath .githooks
cargo fetch --locked 2>&1 | tee "$log"


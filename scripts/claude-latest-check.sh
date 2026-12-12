#!/usr/bin/env bash
# Proves the newest Claude Code still does what the claude adapter relies on: the sign-in follows
# CLAUDE_SECURESTORAGE_CONFIG_DIR, and a pooled start ignores caller settings that redirect the API.
# Every probe runs Claude Code with networking cut off, on dummy sign-in files in a scratch folder, so no
# request leaves the machine. `make claude-latest-check` installs the newest release and runs this.
#
# usage: CLAUDE_BIN=<claude> [HARNESS_SWITCH_BIN=<wrapper, default target/debug/harness-switch>] claude-latest-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
switch=$(realpath "${HARNESS_SWITCH_BIN:-target/debug/harness-switch}")

claude=$(realpath "${CLAUDE_BIN:?set CLAUDE_BIN to the claude binary to check}")

# No network for the probes: an empty network namespace on Linux, a sandbox profile on macOS.
offline() {
  case "$(uname -s)" in
    Linux) unshare --user --map-root-user --net -- "$@" ;;
    Darwin) sandbox-exec -p '(version 1)(allow default)(deny network-outbound (remote ip))' "$@" ;;
    *) echo "unsupported OS: $(uname -s)" >&2; return 1 ;;
  esac
}

mkdir -p "$scratch/home"
version=$(offline env -i HOME="$scratch/home" PATH="$PATH" DISABLE_AUTOUPDATER=1 "$claude" --version | awk '{print $1}')
echo "Claude Code $version"
[[ -n "${GITHUB_OUTPUT:-}" ]] && echo "version=$version" >> "$GITHUB_OUTPUT"

far=4102444800000 # 2100-01-01, never expires
# A dummy sign-in. The plan name tells whose sign-in Claude Code read: "max" is an account's, "pro" the caller's.
sign_in() {
  mkdir -p "$1"
  printf '{"claudeAiOauth":{"accessToken":"not-a-token","refreshToken":"not-a-token","expiresAt":%s,"scopes":["user:inference","user:profile"],"subscriptionType":"%s"}}' \
    "$3" "$2" > "$1/.credentials.json"
}

# cc <config dir> <sign-in dir, or - to leave the variable unset> <claude args...>
cc() {
  local env=(HOME="$scratch/home" PATH="$PATH" CLAUDE_CONFIG_DIR="$1" DISABLE_AUTOUPDATER=1)
  [[ "$2" != - ]] && env+=(CLAUDE_SECURESTORAGE_CONFIG_DIR="$2")
  shift 2
  offline env -i "${env[@]}" "$claude" "$@"
}

plan() { jq -r 'if .loggedIn then "\(.authMethod)/\(.subscriptionType)" else "signed-out" end'; }

failed=()
expect() { # expect <what> <want> <got>
  if [[ "$2" == "$3" ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1: want $2, got $3"
    failed+=("$1")
  fi
}

case_dir() { rm -rf "$scratch/case"; mkdir -p "$scratch/case/cfg" "$scratch/case/sec" "$scratch/home"; cd "$scratch/case"; }

# 1. With the variable set, the sign-in is read from its folder and never from the config folder.
case_dir
sign_in cfg pro "$far"
sign_in sec max "$far"
expect "variable set: reads the sign-in in its folder" claude.ai/max "$(cc "$PWD/cfg" "$PWD/sec" auth status --json | plan)"
rm sec/.credentials.json
expect "variable set: ignores the sign-in in the config folder" signed-out "$(cc "$PWD/cfg" "$PWD/sec" auth status --json | plan)"

# ... and written there: logout removes the variable's sign-in and leaves the config folder's alone.
sign_in sec max "$far"
cc "$PWD/cfg" "$PWD/sec" auth logout > /dev/null
expect "variable set: logout removes the sign-in in its folder" signed-out "$(cc "$PWD/cfg" "$PWD/sec" auth status --json | plan)"
expect "variable set: logout keeps the config folder's sign-in" claude.ai/pro "$(cc "$PWD/cfg" - auth status --json | plan)"

# 2. Unset, the sign-in comes from the config folder.
case_dir
sign_in cfg pro "$far"
sign_in sec max "$far"
expect "variable unset: reads the sign-in in the config folder" claude.ai/pro "$(cc "$PWD/cfg" - auth status --json | plan)"

# 3. The refresh lock lives with the sign-in: an expired sign-in is refreshed (and fails offline) unless another
#    process holds the lock. A lock held in the sign-in folder must stop the refresh; one in the config folder must not.
#    "refresh failed" is Claude Code's own debug line for the attempt.
refreshes_with_lock_in() {
  case_dir
  sign_in sec max 1000
  mkdir "$1/.oauth_refresh.lock"
  cc "$PWD/cfg" "$PWD/sec" --debug-file "$PWD/debug.log" auth status --json > /dev/null
  grep -qi 'refresh failed' debug.log && echo refreshed || echo waited
}
expect "refresh lock held in the sign-in folder blocks a refresh" waited "$(refreshes_with_lock_in sec)"
expect "refresh lock held in the config folder does not" refreshed "$(refreshes_with_lock_in cfg)"

# 4. A pooled start uses the account's sign-in even when the caller's settings redirect the API, and keeps the
#    caller's hooks. The SessionStart hook records only the names of nonempty redirect variables.
case_dir
sign_in cfg pro "$far"
sign_in accounts/a max "$far"
sign_in accounts/b max "$far"
jq -n --arg out "$PWD/hook-env" '{
  env: {ANTHROPIC_BASE_URL: "offline-placeholder", ANTHROPIC_AUTH_TOKEN: "not-a-token", ANTHROPIC_API_KEY: "not-a-key"},
  apiKeyHelper: "echo not-a-key",
  hooks: {SessionStart: [{hooks: [{type: "command", command: ("env | sed -n " + ("/^ANTHROPIC_.*=./s/=.*//p" | @sh) + " > " + ($out | @sh))}]}]}
}' > cfg/settings.json
printf '[claude]\nbinary = "%s"\nhomes = ["%s", "%s"]\n' "$claude" "$PWD/accounts/a" "$PWD/accounts/b" > switch.toml
pooled() {
  offline env -i HOME="$scratch/home" PATH="$PATH" CLAUDE_CONFIG_DIR="$PWD/cfg" DISABLE_AUTOUPDATER=1 \
    HARNESS_SWITCH_CONFIG="$PWD/switch.toml" HARNESS_SWITCH_DATA_DIR="$PWD/hs-data" HARNESS_SWITCH_STATE_DIR="$PWD/hs-state" \
    "$switch" claude "$@"
}
redirected() { grep -E '^(ANTHROPIC_BASE_URL|ANTHROPIC_AUTH_TOKEN|ANTHROPIC_API_KEY)$' hook-env | sort | paste -sd, - || true; }

# Without the wrapper the settings do redirect, so the probe can see a redirect.
expect "caller settings redirect a plain start" redirected \
  "$(cc "$PWD/cfg" - auth status --json | jq -r 'if .authMethod == "claude.ai" then "claude.ai" else "redirected" end')"
cc "$PWD/cfg" - -p /cost < /dev/null > /dev/null
expect "caller settings reach a plain start's environment" ANTHROPIC_API_KEY,ANTHROPIC_AUTH_TOKEN,ANTHROPIC_BASE_URL "$(redirected)"
rm hook-env

expect "pooled start: signs in with the account" claude.ai/max "$(pooled auth status --json | plan)"
pooled -p /cost < /dev/null > /dev/null
expect "pooled start: keeps the caller's hooks" ran "$([[ -f hook-env ]] && echo ran || echo skipped)"
expect "pooled start: no API redirect in the environment" "" "$([[ -f hook-env ]] && redirected)"

cd /
if ((${#failed[@]})); then
  printf 'Claude Code %s broke %d check(s):\n' "$version" "${#failed[@]}"
  printf -- '- %s\n' "${failed[@]}"
  exit 1
fi
echo "Claude Code $version passes every check"

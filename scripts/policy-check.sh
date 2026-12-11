#!/usr/bin/env bash
# Enforces the maintainer's no-vendor-API, no-token rule (top of AGENTS.md) on every CI run.
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

# 1. No vendor hostname or credential file name may appear in product code or tests.
pattern='anthropic\.com|claude\.ai|openai\.com|chatgpt\.com|googleapis\.com|cloudcode-pa|generativelanguage|oauth2\.google|devin\.ai|windsurf\.com|codeium\.com|meta\.ai|wham/usage|api/oauth|\.credentials\.json|auth\.json|oauth_creds|oauth-token|credentials\.toml'
shopt -s nullglob
dirs=(crates/*/src crates/*/tests)
if ((${#dirs[@]})) && hits=$(grep -rnIE "$pattern" "${dirs[@]}"); then
  printf 'Vendor hostname or credential file name in src/ or tests/:\n%s\n' "$hits" >&2
  fail=1
fi

# 2. No HTTP client, TLS or async-network crate in any dependency tree. Only the usage API
#    crate may link a local HTTP server, and only the ones listed here.
client='reqwest|ureq|curl|curl-sys|isahc|attohttpc|surf|hyper|hyper-util|h2|h3|quinn|rustls|native-tls|openssl|openssl-sys|tokio|mio|socket2|async-std|tungstenite|tokio-tungstenite|websocket'
server='tiny_http'
for manifest in crates/*/Cargo.toml; do
  crate=$(basename "$(dirname "$manifest")")
  banned="$client"
  [[ "$crate" == harness-switch-api ]] || banned="$client|$server"
  if found=$(cargo tree --locked -p "$crate" -e normal,build --prefix none --format '{p}' \
      | awk '{print $1}' | sort -u | grep -xE "$banned"); then
    printf 'Network crate in the dependency tree of %s:\n%s\n' "$crate" "$found" >&2
    fail=1
  fi
done

# 3. The wrapper crate's own code never names a socket type.
if hits=$(grep -rnE 'std::net|TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener|UnixDatagram|socketpair|socket\(' crates/harness-switch/src 2>/dev/null); then
  printf 'Socket use in the wrapper:\n%s\n' "$hits" >&2
  fail=1
fi

exit "$fail"

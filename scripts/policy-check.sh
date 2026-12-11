#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

pattern='anthropic\.com|claude\.ai|openai\.com|chatgpt\.com|googleapis\.com|cloudcode-pa|generativelanguage|oauth2\.google|devin\.ai|windsurf\.com|codeium\.com|meta\.ai|wham/usage|api/oauth|\.credentials\.json|auth\.json|oauth_creds|oauth-token|credentials\.toml'
shopt -s nullglob
dirs=(crates/*/src crates/*/tests)
if ((${#dirs[@]})) && hits=$(grep -rnIE "$pattern" "${dirs[@]}"); then
  printf 'Vendor hostname or credential file name in src/ or tests/:\n%s\n' "$hits" >&2
  fail=1
fi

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

if hits=$(grep -rnE 'std::net|TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener|UnixDatagram|socketpair|socket\(' crates/harness-switch/src 2>/dev/null); then
  printf 'Socket use in the wrapper:\n%s\n' "$hits" >&2
  fail=1
fi

hits=$(awk '
  /^[[:space:]]*\[\[[a-z.-]*(ignore|exceptions|skip|skip-tree)\]\]/ { entry = 1 }
  /^[[:space:]]*(ignore|exceptions|skip|skip-tree)[[:space:]]*=/ { open = 1; depth = 0 }
  open && (/^[[:space:]]*["{]/ || /=[[:space:]]*\[[[:space:]]*["{]/) { entry = 1 }
  entry && !/#|reason[[:space:]]*=/ && prev !~ /^[[:space:]]*#/ { print "deny.toml:" FNR ": " $0 }
  open { depth += gsub(/\[/, "[") - gsub(/\]/, "]"); if (depth <= 0) open = 0 }
  { entry = 0; prev = $0 }
' deny.toml)
if [[ -n "$hits" ]]; then
  printf 'deny.toml exception without a comment saying why:\n%s\n' "$hits" >&2
  fail=1
fi

retry='--retries|NEXTEST_RETRIES|^[[:space:]]*retries[[:space:]]*=|uses:[^#]*retry|(until|while)[[:space:]]+(![[:space:]]*)?cargo|cargo[[:space:]]+(test|nextest)[^#]*(\|\|[[:space:]]*(cargo|make)|&&[[:space:]]*break)'
hits=$(grep -rnsE -- "$retry" Makefile .githooks .github/workflows .github/actions .config || true)
if [[ -n "$hits" ]]; then
  printf 'A test is retried; fix or delete a flaky test instead:\n%s\n' "$hits" >&2
  fail=1
fi

exit "$fail"

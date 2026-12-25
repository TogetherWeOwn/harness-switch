# Scripts

Rules for repository scripts in `scripts/`:

- Plain `bash` with `set -euo pipefail`. No other interpreter. The one exception is `codex-handoff-probe.py`, a JSON-RPC client and a stub model server at once, which `bash` cannot be. It is run by hand, with a real Codex, and is no part of CI.
- A script does one job and names it. Prefer a `make` target that calls it.
- A script never touches a user's CLI home folders, never prints a secret, and never needs network access to run its check.
- The release logic in `.github/scripts/` is Node and has tests next to it. Run them with `node --test .github/scripts/*.test.cjs`.

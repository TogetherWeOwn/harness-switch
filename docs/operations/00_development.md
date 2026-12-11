# Development

## First checkout

```sh
git clone https://github.com/TogetherWeOwn/harness-switch.git
cd harness-switch
make setup
```

`rust-toolchain.toml` pins the compiler, so `rustup` installs the right one on first use. `make setup` fetches dependencies and points git at `.githooks/`, whose pre-commit hook runs the fast checks.

## Commands

| Command | What it runs |
| --- | --- |
| `make check` | Everything CI runs on one machine, plus `cargo deny check` |
| `make check-changed` | Checks scoped to what you changed |
| `make fmt` | `cargo fmt --all` |
| `make lint` | `cargo clippy --workspace --all-targets -- -D warnings` |
| `make test` | `cargo test --workspace` (narrow with `TEST_ARGS=<filter>`) |
| `make build` | Release build of the workspace |
| `make claude-latest-check` | Installs the newest Claude Code and checks offline that it still keeps the sign-in where the wrapper points it (Linux, macOS) |

CI runs the tests on Ubuntu, macOS and Windows.

## Running the wrapper

```sh
cargo run -p harness-switch
```

Use a scratch account directory and a stub CLI, never your real CLI homes.

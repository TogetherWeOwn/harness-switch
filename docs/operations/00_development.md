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
| `make check` | Format, clippy, typecheck, tests, `cargo deny check` and `scripts/policy-check.sh` |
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

## Actions event policies

GitHub [blocks `pull_request_target` in public repositories](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target#default-policy-for-pull_request_target) unless an Actions policy allows it. The policies are repository settings, so a checkout does not show them. This repository needs one active policy for each workflow file that uses the event:

| Workflow file | Allowed events |
| --- | --- |
| `.github/workflows/pr-vouch.yml` | `pull_request_target`, `issue_comment`, `push` |
| `.github/workflows/pr-limits.yml` | `pull_request_target`, `schedule`, `workflow_dispatch` |

A policy is an allowlist, so it lists every key under `on:` in its file, not only `pull_request_target`. Before you merge a change that renames one of these files, adds an event to one, or adds another `pull_request_target` workflow, a repository admin adds the new path or event under **Settings > Actions > Policies**. Never allow `pull_request_target` for all workflows. It can give a workflow secrets and a write token on a pull request from a fork.

List the live policies and compare them with the table:

```sh
repo=repos/TogetherWeOwn/harness-switch
for id in $(gh api "$repo/actions/policies" --jq '.policies[].id'); do
	gh api "$repo/actions/policies/$id" --jq '[.enforcement, .conditions.workflow_path.include[], (.rules[].parameters.allowed_events | join(","))] | @tsv'
done
```

### When a run fails with zero jobs

A blocked run ends as `startup_failure` with no jobs and no logs. It adds no check run to the pull request, so `gh pr checks` does not list it. Find blocked runs with:

```sh
gh run list --event pull_request_target --status startup_failure
```

Open the run in the browser. If the error is "GitHub restricts `pull_request_target` on public repositories by default", no policy covers that file. If the error is "Event '...' is not allowed to trigger Actions workflows", a policy covers the file but omits the event. Any other error has another cause, such as invalid YAML.

### Verify a policy fix

GitHub refuses to re-run a run that failed at startup, so only a new event tests the fix. A push to an open pull request starts PR Vouch but not PR Limits. Opening a pull request starts both.

1. Open the next pull request you have ready.
2. List its runs with `gh run list --event pull_request_target --branch <branch>`.
3. Check the jobs of each run with `gh run view <run-id>`. In PR Vouch, **Collect PR targets** and **Label PR** pass. In PR Limits, **Open PR limit** passes and **Conflict and close windows** is skipped.

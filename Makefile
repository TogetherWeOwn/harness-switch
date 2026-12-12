# Task names match every repo built from this blueprint (fmt, lint, typecheck, test, check,
# check-changed, staged), so CI and AGENTS.md commands do not depend on the language.
SHELL := bash
.DEFAULT_GOAL := check
TEST_ARGS ?=

# sccache shares compiled crates between worktrees; the variable stays empty when it is not installed.
export RUSTC_WRAPPER ?= $(shell command -v sccache 2>/dev/null)

.PHONY: setup fmt fmt-check lint typecheck test deny policy build check check-changed staged

setup:
	cargo fetch --locked
	git config core.hooksPath .githooks

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all --check

# -D warnings turns every lint into an error; a warning nobody fixes is noise.
lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings

typecheck:
	cargo check --workspace --all-targets --locked

# Cargo never retries a test. A flaky test is fixed, not rerun.
test:
	cargo test --workspace --locked $(TEST_ARGS)

# Licenses, banned crates, sources and advisories (see deny.toml).
deny:
	cargo deny check

# The no-vendor-API, no-token rule at the top of AGENTS.md.
policy:
	bash scripts/policy-check.sh

build:
	cargo build --workspace --release --locked

check: fmt-check lint typecheck test deny policy

check-changed:
	bash scripts/check-changed.sh

# What the pre-commit hook runs: fast checks only.
staged: fmt-check lint

# The newest Claude Code release still keeps the sign-in where the claude adapter points it. Installs it from npm,
# then probes it offline (scripts/claude-latest-check.sh). Linux and macOS.
.PHONY: claude-latest-check
claude-latest-check:
	cargo build -p harness-switch --locked
	npm install --prefix target/claude-latest --no-save --no-audit --no-fund @anthropic-ai/claude-code@latest
	CLAUDE_BIN=target/claude-latest/node_modules/.bin/claude bash scripts/claude-latest-check.sh

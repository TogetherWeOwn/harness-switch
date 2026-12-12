SHELL := bash
.DEFAULT_GOAL := check
TEST_ARGS ?=

export RUSTC_WRAPPER ?= $(shell command -v sccache 2>/dev/null)

.PHONY: setup fmt fmt-check lint typecheck test deny policy build check staged

setup:
	cargo fetch --locked
	git config core.hooksPath .githooks

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all --check

lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings

typecheck:
	cargo check --workspace --all-targets --locked

test:
	cargo test --workspace --locked $(TEST_ARGS)

deny:
	cargo deny check

policy:
	bash scripts/policy-check.sh

build:
	cargo build --workspace --release --locked

check: fmt-check lint typecheck test deny policy

staged: fmt-check lint

# The newest Claude Code release still keeps the sign-in where the claude adapter points it. Installs it from npm,
# then probes it offline (scripts/claude-latest-check.sh). Linux and macOS.
.PHONY: claude-latest-check
claude-latest-check:
	cargo build -p harness-switch --locked
	npm install --prefix target/claude-latest --no-save --no-audit --no-fund @anthropic-ai/claude-code@latest
	CLAUDE_BIN=target/claude-latest/node_modules/.bin/claude bash scripts/claude-latest-check.sh

# Testing

## What to test

A new test earns its cost when it catches a regression that the compiler and clippy cannot, in logic a person would notice failing: which account is picked, what a limit does, how the environment and arguments reach the child, and anything that handles a path. Keep the bar high. Zero new tests is a valid answer for a small fix.

Not worth a test: logging text, struct field wiring, and code that only calls a library.

## How

- Put decisions in pure functions and test them directly with plain inputs.
- Tests run on Linux, macOS and Windows in CI. Build paths with `Path` and avoid shell-specific commands.
- Never start a real harness CLI or reach the network. Use a stub program that prints what it was given.
- Fixtures use placeholders only. No real token, account name, or path of a real machine.
- A flaky test is fixed or deleted, never retried.

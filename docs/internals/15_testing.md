# Testing

## What to test

"Assert what the code's users can observe, so that the test fails when that behavior breaks and keeps passing when only the internals change." ([pstack](https://github.com/backnotprop/pstack/blob/main/skills/principle-test-behavior-not-implementation/SKILL.md))

- CI runs the tests on Linux, macOS and Windows.
- Never start a real harness CLI or reach the network. Use a stub program that prints what it was given.
- Fixtures use placeholders only. No real token, account name, or path of a real machine.

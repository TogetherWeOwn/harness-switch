# Glossary

- **Harness**: an AI coding CLI that Harness Switch starts, such as Claude Code.
- **Account**: one subscription login of a harness. Each account has its own CLI home folder.
- **CLI home**: the per-account folder the official CLI keeps its own sign-in and state in. Harness Switch picks one and never looks inside it.
- **Wrapper**: the `harness-switch` binary that picks an account and starts the harness CLI.
- **Switch**: starting on another account because the current one hit its limit.
- **Usage API**: the `harness-switch-api` binary. It serves the usage the wrapper recorded, read-only and on loopback, in the shape CLIProxyAPI management clients expect.

# Install

## From a release

1. Download the archive for your platform from the [releases page](https://github.com/TogetherWeOwn/harness-switch/releases). Stable releases are the latest non-prerelease. Nightlies are prereleases.
2. Check it against `SHA256SUMS` from the same release: `sha256sum --check --ignore-missing SHA256SUMS`.
3. Unpack it and put the `harness-switch` binary on your `PATH`.

Release archives are built for `x86_64-unknown-linux-musl` (one static binary), `aarch64-apple-darwin` and `x86_64-pc-windows-msvc`.

## From source

```sh
git clone https://github.com/TogetherWeOwn/harness-switch.git
cd harness-switch
cargo install --path crates/harness-switch --locked
```

The pinned Rust toolchain installs itself through `rust-toolchain.toml` when you have `rustup`.

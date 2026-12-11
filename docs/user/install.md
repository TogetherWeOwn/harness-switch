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
cargo install --path crates/harness-switch --locked --bin harness-switch
```

`--bin harness-switch` leaves out `hs-fake-cli`, the test stub built from the same crate. For the usage API, also run `cargo install --path crates/harness-switch-api --locked`.

The pinned Rust toolchain installs itself through `rust-toolchain.toml` when you have `rustup`.

## Update without stopping running sessions

Copy the new binary next to the old one, then rename it over the old one. A rename is atomic. A session that is already running keeps the file it started from, and every start after the rename gets the whole new file, never a missing or half-written one.

```sh
cp harness-switch ~/.local/bin/.harness-switch.new
mv -f ~/.local/bin/.harness-switch.new ~/.local/bin/harness-switch
```

Keep the temporary file in the same folder, since a rename across file systems is a copy. Do not `cp` onto the old file. It fails with `Text file busy` while a stream-json session runs through it, because harness-switch stays in front of each such session to read its usage lines. `install` is not atomic either. It deletes the old file before it writes the new one. Links such as `harness-switch-claude` point at the name, so they follow the new file. `cargo install` already stages the new binary in the same folder and renames it over the old one.

On Windows a running `.exe` cannot be replaced but can be renamed. Rename the old `harness-switch.exe` aside, then put the new one in its place.

Update Claude Code with `claude update` as usual. A tool's update button reaches it through `harness-switch-claude update`. Its native installer puts each version in its own folder and moves the `claude` link, so running sessions keep their version and the next start runs the new one.

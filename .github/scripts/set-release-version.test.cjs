const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { releaseVersionFiles, setReleaseVersion } = require("./set-release-version.cjs");

test("every crate's manifest and lockfile entry gets the release version", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "release-files-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const crate = (dir, manifest) => {
    fs.mkdirSync(path.join(root, "crates", dir), { recursive: true });
    fs.writeFileSync(path.join(root, "crates", dir, "Cargo.toml"), manifest);
  };
  crate("tool", '[lib]\nname = "tool_lib"\n\n[package]\nname = "tool"\nversion = "0.1.0"\n');
  crate("tool-api", '[package]\nversion = "0.1.0"\nname = "api"\n');
  fs.writeFileSync(path.join(root, "crates", "README.md"), "");
  assert.deepEqual(releaseVersionFiles(root), [
    { path: "crates/tool/Cargo.toml", kind: "cargo-toml" },
    { path: "crates/tool-api/Cargo.toml", kind: "cargo-toml" },
    { path: "Cargo.lock", kind: "lock-package", name: "tool" },
    { path: "Cargo.lock", kind: "lock-package", name: "api" },
  ]);
});

test("rewrites the [package] version of a Cargo.toml and leaves dependencies alone", () => {
  const source = '[package]\nname = "app"\nversion = "0.1.0"\n\n[dependencies]\nserde = { version = "1.0.0" }\nversion = "7.7.7"\n';
  const next = setReleaseVersion(source, "0.2.0", { kind: "cargo-toml" });
  assert.equal(next, source.replace('version = "0.1.0"', 'version = "0.2.0"'));
});

test("rewrites the named package in a lockfile", () => {
  const source = '[[package]]\nname = "other"\nversion = "1.0.0"\n\n[[package]]\nname = "app"\nversion = "0.1.0"\n';
  const next = setReleaseVersion(source, "0.2.0", { kind: "lock-package", name: "app" });
  assert.equal(next, '[[package]]\nname = "other"\nversion = "1.0.0"\n\n[[package]]\nname = "app"\nversion = "0.2.0"\n');
});

test("rejects an invalid version and a file without exactly one version", () => {
  assert.throws(() => setReleaseVersion("", "latest", { kind: "cargo-toml" }), /Invalid release version/);
  assert.throws(() => setReleaseVersion("", "1.0.0", { kind: "lock-package", name: "app" }), /exactly one/);
  assert.throws(() => setReleaseVersion("[package]\nname = 'x'\n", "1.0.0", { kind: "cargo-toml" }), /Expected a version/);
  assert.throws(() => setReleaseVersion("", "1.0.0", { kind: "nope" }), /Unknown version file kind/);
});

test("is idempotent", () => {
  const source = '[package]\nname = "app"\nversion = "1.0.0"\n';
  assert.equal(setReleaseVersion(source, "1.0.0", { kind: "cargo-toml" }), source);
});

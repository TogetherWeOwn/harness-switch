const assert = require("node:assert/strict");
const test = require("node:test");
const {
  resolveBaseVersion,
  resolvePreviousTag,
  resolveReleaseMetadata,
  resolveStableMetadata,
} = require("./resolve-release.cjs");

const sha = "0123456789abcdef0123";
const tags = [
  "v0.9.0",
  "v1.0.0",
  "v1.1.0",
  "v1.2.0-nightly.20260901.5",
  "v1.2.0-nightly.20260902.7",
  "v1.2.0-nightly.20260902.12",
  "v1.2.0-preview.20260903.9",
  "other-v9.9.9",
];

test("the next version is the newest stable tag plus one patch", () => {
  assert.equal(resolveBaseVersion(tags), "1.1.1");
  assert.equal(resolveBaseVersion([]), "0.0.1");
});

test("a nightly carries date and run number, and previews use their own identifier", () => {
  const nightly = resolveReleaseMetadata({ baseVersion: "1.1.1", channel: "nightly", date: "20260905", runNumber: 123, sha });
  assert.equal(nightly.version, "1.1.1-nightly.20260905.123");
  assert.equal(nightly.package_version, "1.1.1-nightly.20260905.123");
  assert.equal(nightly.tag, "v1.1.1-nightly.20260905.123");
  assert.equal(nightly.short_sha, "0123456789ab");
  const preview = resolveReleaseMetadata({ baseVersion: "1.1.1", channel: "preview", date: "20260905", runNumber: 4, sha });
  assert.equal(preview.tag, "v1.1.1-preview.20260905.4");
  assert.match(preview.name, /do not install/);
});

test("stable ships the version the nightly previewed, or the pushed tag", () => {
  assert.deepEqual(resolveStableMetadata("1.2.0"), {
    version: "1.2.0",
    package_version: "1.2.0",
    tag: "v1.2.0",
    name: "Harness Switch v1.2.0",
    is_prerelease: "false",
    make_latest: "true",
  });
  assert.equal(resolveStableMetadata("v1.2.1-rc.1").is_prerelease, "true");
  assert.throws(() => resolveStableMetadata("1.2"), /Invalid release version/);
});

test("release notes diff against the previous build of the same channel", () => {
  assert.equal(resolvePreviousTag(tags, "stable", "v1.2.0"), "v1.1.0");
  assert.equal(resolvePreviousTag(tags, "stable", "v0.9.0"), "");
  assert.equal(resolvePreviousTag(tags, "stable", "v1.10.0"), "v1.1.0");
  assert.equal(resolvePreviousTag(tags, "nightly", "v1.2.0-nightly.20260903.20"), "v1.2.0-nightly.20260902.12");
  assert.equal(resolvePreviousTag(tags, "preview", "v1.2.0-preview.20260904.1"), "v1.2.0-preview.20260903.9");
  assert.equal(resolvePreviousTag([], "nightly", "v0.0.1-nightly.20260905.1"), "");
});

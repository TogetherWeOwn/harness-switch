const fs = require("node:fs");
const path = require("node:path");

const VERSION_PATTERN = /^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$/;
const PACKAGE_NAME = /^\[package\]\n(?:(?!\[).*\n)*?name\s*=\s*"([^"]+)"/m;

function releaseVersionFiles(root) {
  const manifests = fs
    .readdirSync(path.join(root, "crates"), { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .sort()
    .map((dir) => `crates/${dir}/Cargo.toml`);
  return [
    ...manifests.map((manifest) => ({ path: manifest, kind: "cargo-toml" })),
    ...manifests.map((manifest) => ({
      path: "Cargo.lock",
      kind: "lock-package",
      name: PACKAGE_NAME.exec(fs.readFileSync(path.join(root, manifest), "utf8"))?.[1],
    })),
  ];
}

function replaceTomlVersion(source, version) {
  const lines = source.split("\n");
  let inPackage = false;
  let replaced = 0;
  const next = lines.map((line) => {
    if (/^\s*\[/.test(line)) inPackage = line.trim() === "[package]";
    if (inPackage && replaced === 0 && /^version\s*=\s*"[^"]*"/.test(line)) {
      replaced += 1;
      return line.replace(/^(version\s*=\s*")[^"]*(")/, `$1${version}$2`);
    }
    return line;
  });
  if (replaced !== 1) throw new Error("Expected a version in [package]");
  return next.join("\n");
}

function replaceLockVersion(source, version, { name }) {
  const block = new RegExp(`(\\[\\[package\\]\\]\\nname = "${name}"\\nversion = ")[^"]*(")`, "g");
  const matches = source.match(block);
  if (matches?.length !== 1) {
    throw new Error(`Expected exactly one lockfile entry for ${name}, found ${matches?.length ?? 0}`);
  }
  return source.replace(block, `$1${version}$2`);
}

const REWRITERS = {
  "cargo-toml": replaceTomlVersion,
  "lock-package": replaceLockVersion,
};

function setReleaseVersion(source, version, entry) {
  if (!VERSION_PATTERN.test(version)) {
    throw new Error(`Invalid release version: '${version}'.`);
  }
  const rewrite = REWRITERS[entry.kind];
  if (!rewrite) throw new Error(`Unknown version file kind: '${entry.kind}'.`);
  return rewrite(source, version, entry);
}

if (require.main === module) {
  for (const entry of releaseVersionFiles(".")) {
    const source = fs.readFileSync(entry.path, "utf8");
    const next = setReleaseVersion(source, process.argv[2] ?? "", entry);
    if (next !== source) fs.writeFileSync(entry.path, next);
  }
}

module.exports = { releaseVersionFiles, setReleaseVersion };

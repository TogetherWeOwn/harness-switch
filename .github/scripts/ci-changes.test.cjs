const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const script = path.join(__dirname, "ci-changes.cjs");
const action = fs.readFileSync(path.join(__dirname, "..", "actions", "ci-changes", "action.yml"), "utf8");
const everything = { typecheck: "true", build: "true", test: "true" };
const nothing = { typecheck: "false", build: "false", test: "false" };

const parse = (text) => Object.fromEntries(text.trim().split("\n").map((line) => line.split("=")));

function scratch(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ci-changes-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function gates(t, files, ...flags) {
  const args = [script, ...flags];
  if (files) {
    const list = path.join(scratch(t), "paths");
    fs.writeFileSync(list, files.join("\n"));
    args.push("--paths", list);
  }
  return parse(execFileSync(process.execPath, args, { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }));
}

test("a path the detector does not know runs every job", (t) => {
  assert.deepEqual(gates(t, ["docs/guide.md"]), nothing);
  assert.deepEqual(gates(t, ["docs/guide.md", "somewhere/new.txt"]), everything);
});

test("a manifest, lockfile or toolchain pin at any depth runs every job", (t) => {
  assert.deepEqual(gates(t, ["tests/case.rs"]), { typecheck: "true", build: "false", test: "true" });
  for (const file of ["tests/fixture/Cargo.toml", "tests/fixture/Cargo.lock", "tests/fixture/rust-toolchain.toml"]) {
    assert.deepEqual(gates(t, [file]), everything, file);
  }
});

test("no change list, or a full run, runs every job", (t) => {
  assert.deepEqual(gates(t, null), everything);
  assert.deepEqual(gates(t, ["docs/guide.md"], "--full"), everything);
});

test("the action runs every job on a push and when the diff cannot be resolved", (t) => {
  const dir = scratch(t);
  const git = (cwd, ...args) => execFileSync("git", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
  const origin = path.join(dir, "origin");
  fs.mkdirSync(path.join(origin, ".github", "scripts"), { recursive: true });
  fs.copyFileSync(script, path.join(origin, ".github", "scripts", "ci-changes.cjs"));
  git(origin, "init", "-q");
  const commit = (message) =>
    git(origin, "-c", "user.name=ci", "-c", "user.email=ci@example.invalid", "-c", "commit.gpgsign=false", "commit", "-qm", message);
  git(origin, "add", ".");
  commit("base");
  const base = git(origin, "rev-parse", "HEAD");
  fs.mkdirSync(path.join(origin, "docs"));
  fs.writeFileSync(path.join(origin, "docs", "guide.md"), "docs only\n");
  git(origin, "add", ".");
  commit("docs");

  const run = /^ {6}run: \|\n((?: {8}.*\n|\s*\n)*)/m.exec(action)[1].replace(/^ {8}/gm, "");
  const detect = (clone, env) => {
    const output = path.join(dir, `output-${clone}-${env.EVENT_NAME}`);
    const result = spawnSync("bash", ["--noprofile", "--norc", "-eo", "pipefail", "-c", run], {
      cwd: path.join(dir, clone),
      env: { ...process.env, ...env, GITHUB_OUTPUT: output, RUNNER_TEMP: dir },
      encoding: "utf8",
    });
    assert.equal(result.status, 0, result.stderr);
    return parse(fs.readFileSync(output, "utf8"));
  };
  git(dir, "clone", "-q", "--depth=2", `file://${origin}`, "deep");
  git(dir, "clone", "-q", "--depth=1", `file://${origin}`, "shallow");

  assert.deepEqual(detect("deep", { EVENT_NAME: "pull_request" }), nothing);
  assert.deepEqual(detect("deep", { EVENT_NAME: "push", BEFORE_SHA: base }), everything);
  assert.deepEqual(detect("shallow", { EVENT_NAME: "pull_request" }), everything);
});

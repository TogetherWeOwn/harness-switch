const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const script = path.join(__dirname, "..", "..", "scripts", "setup-worktree.sh");

function setup(t, cargo) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "setup-worktree-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const worktree = path.join(root, "worktree");
  const bin = path.join(root, "bin");
  fs.mkdirSync(path.join(worktree, "scripts"), { recursive: true });
  fs.mkdirSync(bin);
  fs.copyFileSync(script, path.join(worktree, "scripts", "setup-worktree.sh"));
  execFileSync("git", ["init", "-q"], { cwd: worktree });
  fs.writeFileSync(path.join(bin, "cargo"), `#!/usr/bin/env bash\necho "$*" >> "${root}/cargo.log"\n${cargo}\n`, { mode: 0o755 });
  spawnSync("bash", ["scripts/setup-worktree.sh"], {
    cwd: worktree,
    env: { ...process.env, PATH: `${bin}${path.delimiter}${process.env.PATH}` },
  });
  return {
    markers: fs.readdirSync(path.join(worktree, ".t3")).filter((name) => name.startsWith("setup-")).sort(),
    cargo: fs.readFileSync(path.join(root, "cargo.log"), "utf8"),
  };
}

test("a crashed or cancelled setup still ends with the setup-failed marker", (t) => {
  assert.deepEqual(setup(t, "exit 0").markers, ["setup-done"]);
  assert.deepEqual(setup(t, "exit 101").markers, ["setup-failed"]);
  assert.deepEqual(setup(t, 'kill -TERM "$PPID"').markers, ["setup-failed"]);
});

test("setup fetches with --locked, so a stale lockfile fails instead of being rewritten", (t) => {
  assert.match(setup(t, "exit 0").cargo, /^fetch\b.*--locked/m);
});

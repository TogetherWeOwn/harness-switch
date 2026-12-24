const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const { tmpdir } = require("node:os");
const { delimiter, dirname, join } = require("node:path");
const { test } = require("node:test");

const ROOT = join(__dirname, "..", "..");
const SCRIPT = join(__dirname, "open-version-pr.cjs");
const TAG = "v987.6.5";
const VERSION = "987.6.5";
const BRANCH = `release/record-${TAG}`;
// A git hook exports GIT_DIR and friends, which would point these tests at the real checkout.
const CLEAN_ENV = Object.fromEntries(
  Object.entries(process.env).filter(([name]) => !name.startsWith("GIT_")),
);
const IDENTITY = {
  GIT_AUTHOR_NAME: "Test",
  GIT_AUTHOR_EMAIL: "test@example.test",
  GIT_COMMITTER_NAME: "Test",
  GIT_COMMITTER_EMAIL: "test@example.test",
  GIT_CONFIG_GLOBAL: "/dev/null",
  GIT_CONFIG_NOSYSTEM: "1",
};

// Stands in for GitHub: pull requests live in a JSON file. `failCreates` rejects that many
// creates, and `loseReply` opens the pull request but reports a failure.
const FAKE_GH = `#!${process.execPath}
const fs = require("node:fs");
const [group, command, ...rest] = process.argv.slice(2);
const flag = (name) => rest[rest.indexOf(name) + 1];
const state = JSON.parse(fs.readFileSync(process.env.FAKE_GH_STATE, "utf8"));
const save = () => fs.writeFileSync(process.env.FAKE_GH_STATE, JSON.stringify(state));
const fail = (message) => { save(); console.error(message); process.exit(1); };
if (group !== "pr") fail("unexpected gh " + group);
if (command === "list") {
  const open = state.prs.filter((pr) => pr.head === flag("--head") && pr.base === flag("--base"));
  console.log(JSON.stringify(open));
} else if (command === "create") {
  if (state.failCreates > 0) { state.failCreates -= 1; fail("HTTP 502"); }
  const url = "https://github.test/pull/" + (state.prs.length + 1);
  const pr = { url, isCrossRepository: false };
  for (const name of ["head", "base", "title", "body"]) pr[name] = flag("--" + name);
  state.prs.push(pr);
  if (state.loseReply) { state.loseReply = false; fail("connection reset"); }
  save();
  console.log(url);
} else fail("unexpected gh pr " + command);
`;

function setup(t, gh = {}) {
  const dir = fs.mkdtempSync(join(tmpdir(), "open-version-pr-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const work = join(dir, "work");
  const git = (...args) =>
    execFileSync("git", args, {
      cwd: work,
      encoding: "utf8",
      env: { ...CLEAN_ENV, ...IDENTITY },
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();

  // The fixture is this repository's own version files and version script.
  const patterns = ["*package.json", "*Cargo.toml", "*Cargo.lock", "*set-release-version.cjs"];
  const files = execFileSync("git", ["ls-files", "-z", "--", ...patterns], {
    cwd: ROOT,
    env: CLEAN_ENV,
  });
  for (const file of files.toString().split("\0").filter(Boolean)) {
    fs.mkdirSync(join(work, dirname(file)), { recursive: true });
    fs.copyFileSync(join(ROOT, file), join(work, file));
  }
  execFileSync("git", ["init", "--quiet", "--bare", join(dir, "origin.git")], { env: CLEAN_ENV });
  git("init", "--quiet", "--initial-branch", "main");
  git("remote", "add", "origin", join(dir, "origin.git"));
  git("add", "--all", "--force");
  git("commit", "--quiet", "--message", "base");
  git("push", "--quiet", "origin", "main");

  const statePath = join(dir, "gh.json");
  fs.writeFileSync(statePath, JSON.stringify({ prs: [], failCreates: 0, ...gh }));
  fs.mkdirSync(join(dir, "bin"));
  fs.writeFileSync(join(dir, "bin", "gh"), FAKE_GH, { mode: 0o755 });

  const remote = (branch) => git("ls-remote", "origin", `refs/heads/${branch}`).split("\t")[0];
  const commit = (file, text) => {
    fs.writeFileSync(join(work, file), text);
    git("add", "--force", file);
    git("commit", "--quiet", "--message", `change ${file}`);
  };
  const run = () =>
    spawnSync(process.execPath, [SCRIPT], {
      cwd: work,
      encoding: "utf8",
      env: {
        ...CLEAN_ENV,
        // The script must bring its own commit identity, as on a runner.
        GIT_CONFIG_GLOBAL: "/dev/null",
        GIT_CONFIG_NOSYSTEM: "1",
        PATH: `${join(dir, "bin")}${delimiter}${process.env.PATH}`,
        FAKE_GH_STATE: statePath,
        PR_RETRY_MS: "1",
        RELEASE_TAG: TAG,
        RELEASE_VERSION: VERSION,
        GITHUB_SERVER_URL: "https://github.test",
        GITHUB_REPOSITORY: "owner/repo",
        GITHUB_RUN_ID: "42",
      },
    });
  const pulls = () => JSON.parse(fs.readFileSync(statePath, "utf8")).prs;
  const applyVersion = () =>
    execFileSync(process.execPath, [".github/scripts/set-release-version.cjs", VERSION], {
      cwd: work,
    });
  return { applyVersion, commit, git, pulls, remote, run, work };
}

function assertSucceeded(result) {
  assert.equal(result.status, 0, result.stderr);
}

test("puts the version on its own branch, opens one pull request and leaves main alone", (t) => {
  const repo = setup(t);
  const main = repo.remote("main");
  assertSucceeded(repo.run());

  assert.equal(repo.remote("main"), main);
  const tip = repo.remote(BRANCH);
  assert.equal(repo.git("rev-parse", `${tip}^`), main);
  assert.equal(
    repo.git("log", "-1", "--format=%an|%s", tip),
    `github-actions[bot]|chore(release): prepare ${TAG}`,
  );
  repo.applyVersion();
  assert.equal(
    repo.git("diff", tip),
    "",
    "the branch holds exactly what the version script writes",
  );

  const [pr, ...others] = repo.pulls();
  assert.deepEqual(others, []);
  assert.deepEqual(
    [pr.base, pr.head, pr.title],
    ["main", BRANCH, `chore(release): prepare ${TAG}`],
  );
  assert.match(pr.body, /Approve workflows to run/);
});

test("does nothing when main already records the version", (t) => {
  const repo = setup(t);
  repo.applyVersion();
  repo.git("commit", "--quiet", "--all", "--message", "record");
  repo.git("push", "--quiet", "origin", "main");
  assertSucceeded(repo.run());
  assert.equal(repo.remote(BRANCH), "");
  assert.deepEqual(repo.pulls(), []);
});

test("a second run keeps the branch and pull request, even after main moved", (t) => {
  const repo = setup(t);
  assertSucceeded(repo.run());
  const tip = repo.remote(BRANCH);
  repo.commit("later.txt", "later\n");
  repo.git("push", "--quiet", "origin", "main");
  assertSucceeded(repo.run());
  assert.equal(repo.remote(BRANCH), tip);
  assert.equal(repo.pulls().length, 1);
});

test("keeps a branch that was brought up to date with main", (t) => {
  const repo = setup(t);
  assertSucceeded(repo.run());
  repo.commit("later.txt", "later\n");
  repo.git("push", "--quiet", "origin", "main");
  repo.git("checkout", "--quiet", "--detach", repo.remote(BRANCH));
  repo.git("merge", "--quiet", "--no-edit", "main");
  repo.git("push", "--quiet", "origin", `HEAD:refs/heads/${BRANCH}`);
  const tip = repo.remote(BRANCH);
  assertSucceeded(repo.run());
  assert.equal(repo.remote(BRANCH), tip);
  assert.equal(repo.pulls().length, 1);
});

test("retries a failed create", (t) => {
  const repo = setup(t, { failCreates: 2 });
  assertSucceeded(repo.run());
  assert.equal(repo.pulls().length, 1);
});

test("does not open a second pull request when GitHub's reply is lost", (t) => {
  const repo = setup(t, { loseReply: true });
  assertSucceeded(repo.run());
  assert.equal(repo.pulls().length, 1);
});

test("a run that pushed but could not open the pull request fails, and a re-run finishes it", (t) => {
  const repo = setup(t, { failCreates: 3 });
  const failed = repo.run();
  assert.equal(failed.status, 1);
  assert.match(failed.stderr, /Re-run this job/);
  const tip = repo.remote(BRANCH);
  assert.notEqual(tip, "");
  assert.deepEqual(repo.pulls(), []);

  assertSucceeded(repo.run());
  assert.equal(repo.remote(BRANCH), tip);
  assert.equal(repo.pulls().length, 1);
});

test("refuses a branch that holds anything else and leaves it as it was", (t) => {
  const repo = setup(t);
  assertSucceeded(repo.run());
  repo.git("checkout", "--quiet", "--detach", repo.remote(BRANCH));
  repo.commit("extra.txt", "someone's work\n");
  repo.git("push", "--quiet", "origin", `HEAD:refs/heads/${BRANCH}`);
  const tip = repo.remote(BRANCH);
  const result = repo.run();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /holds changes other than version/);
  assert.equal(repo.remote(BRANCH), tip);
});

test("a fork's pull request from the same branch name does not count", (t) => {
  const fork = { url: "https://github.test/pull/1", isCrossRepository: true };
  const repo = setup(t, { prs: [{ ...fork, head: BRANCH, base: "main" }] });
  assertSucceeded(repo.run());
  assert.equal(repo.pulls().filter((pr) => !pr.isCrossRepository).length, 1);
});

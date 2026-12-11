const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { decide, enforceOpenLimit, parseExemptions, sweep } = require("./pr-limits.cjs");

const HOUR = 60 * 60 * 1000;
const ago = (ms) => new Date(Date.now() - ms).toISOString();
const core = { info() {}, notice() {}, warning() {} };
const repo = { owner: "example", repo: "app" };

function inRepo(t, files) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "pr-limits-"));
  fs.mkdirSync(path.join(root, ".github"));
  for (const [name, text] of Object.entries(files)) fs.writeFileSync(path.join(root, ".github", name), text);
  const previous = process.cwd();
  process.chdir(root);
  t.after(() => {
    process.chdir(previous);
    fs.rmSync(root, { recursive: true, force: true });
  });
}

const lists = {
  "TRIAGE_EXEMPTIONS.td": "github:exempt-one\n",
  "VOUCHED.td": "github:vouched-one\n",
};

function fakeGitHub({ listed = [], reread = {}, openByAuthor = [], failComment = false } = {}) {
  const writes = [];
  return {
    writes,
    async graphql(_query, variables) {
      if (variables.q) return { search: { nodes: openByAuthor.map((number) => ({ number })) } };
      if (variables.number) {
        const pr = listed.find((node) => node.number === variables.number);
        return { repository: { pullRequest: { state: "OPEN", ...pr, ...reread[variables.number] } } };
      }
      return { repository: { pullRequests: { nodes: listed, pageInfo: { hasNextPage: false } } } };
    },
    rest: {
      issues: {
        async createComment({ issue_number }) {
          if (failComment) throw Object.assign(new Error("comment failed"), { status: 500 });
          writes.push(["comment", issue_number]);
        },
        async addLabels({ issue_number, labels }) {
          writes.push(["label", issue_number, ...labels]);
        },
        async removeLabel({ issue_number, name }) {
          writes.push(["unlabel", issue_number, name]);
        },
      },
      pulls: {
        async update({ pull_number, state }) {
          writes.push([state, pull_number]);
        },
      },
      repos: {
        async getCollaboratorPermissionLevel() {
          return { data: { permission: "read" } };
        },
      },
    },
  };
}

const swept = ({ number, labels, mergeable = "CONFLICTING", updatedAt = ago(HOUR), labeled = [] }) => ({
  number,
  mergeable,
  baseRefName: "main",
  updatedAt,
  author: { login: "contributor" },
  labels: { nodes: labels.map((name) => ({ name })) },
  timelineItems: { nodes: labeled.map(([name, createdAt]) => ({ createdAt, label: { name } })) },
});
const conflictDue = (number) =>
  swept({ number, labels: ["vouch:unvouched", "needs-rebase"], updatedAt: ago(8 * 24 * HOUR) });
const noticeDue = (number) => {
  const at = ago(73 * HOUR);
  return swept({ number, labels: ["triage:closing"], updatedAt: at, labeled: [["triage:closing", at]] });
};

const opened = ({ number, action = "opened", sender = "contributor" }) => ({
  repo,
  payload: {
    action,
    sender: { login: sender },
    pull_request: { number, user: { login: "contributor", type: "User" }, labels: [] },
  },
});

test("an empty, comment-only or malformed exemption list is an error, never an empty list", () => {
  assert.deepEqual(parseExemptions("# exemptions\ngithub:Exempt-One\n"), new Set(["exempt-one"]));
  for (const text of ["", "\n", "# nobody yet\n", "github:exempt-one\nexempt-two\n"]) {
    assert.throws(() => parseExemptions(text), `${JSON.stringify(text)} parsed`);
  }
});

test("a missing exemption list stops both entry points before any write", async (t) => {
  inRepo(t, { "VOUCHED.td": lists["VOUCHED.td"] });
  const github = fakeGitHub({ listed: [noticeDue(1)], openByAuthor: [1, 2, 3, 4] });
  await assert.rejects(sweep({ github, context: { repo }, core, dryRun: false }));
  await assert.rejects(enforceOpenLimit({ github, context: opened({ number: 4 }), core, dryRun: false }));
  assert.deepEqual(github.writes, []);
});

test("a PR someone else reopens is a maintainer override and stays open", async (t) => {
  inRepo(t, lists);
  const overridden = fakeGitHub({ openByAuthor: [1, 2, 3, 4] });
  const context = opened({ number: 4, action: "reopened", sender: "maintainer" });
  await enforceOpenLimit({ github: overridden, context, core, dryRun: false });
  assert.deepEqual(overridden.writes, []);

  const own = fakeGitHub({ openByAuthor: [1, 2, 3, 4] });
  await enforceOpenLimit({ github: own, context: opened({ number: 4, action: "reopened" }), core, dryRun: false });
  assert.deepEqual(own.writes, [["comment", 4], ["closed", 4]]);
});

test("closing a PR removes its window label, so the next run cannot close a maintainer's reopen", async (t) => {
  inRepo(t, lists);
  const github = fakeGitHub({ listed: [noticeDue(7)] });
  await sweep({ github, context: { repo }, core, dryRun: false });
  assert.deepEqual(github.writes, [["comment", 7], ["closed", 7], ["unlabel", 7, "triage:closing"]]);
});

test("of two PRs opened together, only the one over the limit closes", async (t) => {
  inRepo(t, lists);
  const closed = [];
  for (const number of [3, 4]) {
    const github = fakeGitHub({ openByAuthor: [1, 2, 3, 4] });
    await enforceOpenLimit({ github, context: opened({ number }), core, dryRun: false });
    closed.push(...github.writes.filter(([kind]) => kind === "closed").map(([, n]) => n));
  }
  assert.deepEqual(closed, [4]);
});

test("a rebase request that fails to post adds no label", async (t) => {
  inRepo(t, lists);
  const github = fakeGitHub({ listed: [swept({ number: 5, labels: ["vouch:unvouched"] })], failComment: true });
  await assert.rejects(sweep({ github, context: { repo }, core, dryRun: false }));
  assert.deepEqual(github.writes, []);
});

test("a conflict closes only if a re-read right before closing still conflicts", async (t) => {
  inRepo(t, lists);
  for (const [reread, writes] of [
    [{ mergeable: "MERGEABLE" }, []],
    [{ mergeable: "UNKNOWN" }, []],
    [{ state: "CLOSED" }, []],
    [{}, [["comment", 9], ["closed", 9], ["unlabel", 9, "needs-rebase"]]],
  ]) {
    const github = fakeGitHub({ listed: [conflictDue(9)], reread: { 9: reread } });
    await sweep({ github, context: { repo }, core, dryRun: false });
    assert.deepEqual(github.writes, writes, JSON.stringify(reread));
  }
});

test("a mergeable state that is not ready yet reads as not conflicting", () => {
  const now = Date.now();
  assert.equal(decide(swept({ number: 1, labels: ["vouch:unvouched"], mergeable: "UNKNOWN" }), new Set(), now), "skip");
  assert.equal(decide({ ...conflictDue(1), mergeable: "UNKNOWN" }, new Set(), now), "skip");
  assert.equal(decide(swept({ number: 1, labels: ["vouch:unvouched"] }), new Set(), now), "request-rebase");
  assert.equal(decide(conflictDue(1), new Set(), now), "close-conflict");
});

test("a dry run labels, comments on and closes nothing", async (t) => {
  inRepo(t, lists);
  const github = fakeGitHub({
    listed: [swept({ number: 1, labels: ["vouch:unvouched"] }), conflictDue(2), noticeDue(3)],
    openByAuthor: [1, 2, 3, 4],
  });
  const count = await sweep({ github, context: { repo }, core, dryRun: true });
  assert.deepEqual(count, { "request-rebase": 1, "close-conflict": 1, "close-notice": 1 });
  await enforceOpenLimit({ github, context: opened({ number: 4 }), core, dryRun: true });
  assert.deepEqual(github.writes, []);
});

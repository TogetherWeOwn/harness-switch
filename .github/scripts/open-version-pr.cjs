// Opens the pull request that records a released version on main. Each run starts from what the
// remote holds, so running it again after a failure at any step finishes the job.
const { execFileSync } = require("node:child_process");
const { mkdtempSync, rmSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");

const BASE = "main";
const PR_ATTEMPTS = 3;
const BOT = {
  name: "github-actions[bot]",
  email: "41898282+github-actions[bot]@users.noreply.github.com",
};

function run(command, args, options = {}) {
  return execFileSync(command, args, {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
    ...options,
  }).trim();
}

const git = (...args) => run("git", args);
const treeOf = (commit) => git("rev-parse", `${commit}^{tree}`);

// The tree `commit` has once this repository's version script has run on it.
function versionedTree(commit, version) {
  const dir = mkdtempSync(join(tmpdir(), "release-version-"));
  try {
    git("worktree", "add", "--quiet", "--detach", dir, commit);
    run(process.execPath, [".github/scripts/set-release-version.cjs", version], { cwd: dir });
    git("-C", dir, "add", "--update");
    return git("-C", dir, "write-tree");
  } finally {
    rmSync(dir, { recursive: true, force: true });
    git("worktree", "prune");
  }
}

function holdsOnlyVersion(tip, main, version) {
  let base;
  try {
    base = git("merge-base", main, tip);
  } catch {
    return false; // no shared history
  }
  return versionedTree(base, version) === treeOf(tip);
}

// `--head` also matches a fork's branch of the same name, which is not this pull request.
function findPullRequest(branch) {
  const args = ["pr", "list", "--head", branch, "--base", BASE, "--state", "open"];
  const found = run("gh", [...args, "--limit", "100", "--json", "url,isCrossRepository"]);
  return JSON.parse(found).find((pr) => !pr.isCrossRepository)?.url;
}

async function ensurePullRequest(branch, title, body, retryMs) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      const args = ["pr", "create", "--base", BASE, "--head", branch];
      return findPullRequest(branch) ?? run("gh", [...args, "--title", title, "--body", body]);
    } catch (error) {
      if (attempt === PR_ATTEMPTS) {
        throw new Error(`${branch} is pushed but has no pull request. Re-run this job.`, {
          cause: error,
        });
      }
      await new Promise((resolve) => setTimeout(resolve, attempt * retryMs));
    }
  }
}

function pullRequestBody({ tag, version, repositoryUrl, runId }) {
  return `Records \`${version}\` in the version files after the stable release [${tag}](${repositoryUrl}/releases/tag/${tag}).

- CI waits for approval, because a workflow opened this pull request. Someone with write access selects **Approve workflows to run**. The wait expires after 30 days.
- It needs the same review as any other change.
- Close it if \`${BASE}\` already records a later version.

Opened by [this release run](${repositoryUrl}/actions/runs/${runId}).
`;
}

async function main(env) {
  const { RELEASE_TAG: tag, RELEASE_VERSION: version } = env;
  if (!tag || !version) throw new Error("RELEASE_TAG and RELEASE_VERSION are required.");
  const branch = `release/record-${tag}`;
  const title = `chore(release): prepare ${tag}`;

  git("fetch", "--quiet", "origin", `+refs/heads/${BASE}:refs/remotes/origin/${BASE}`);
  const base = git("rev-parse", `refs/remotes/origin/${BASE}`);
  const tree = versionedTree(base, version);
  if (tree === treeOf(base)) {
    console.log(`${BASE} already records ${version}.`);
    return;
  }

  const tip = git("ls-remote", "origin", `refs/heads/${branch}`).split("\t")[0];
  if (tip) {
    git("fetch", "--quiet", "origin", `refs/heads/${branch}`);
    if (!holdsOnlyVersion(tip, base, version)) {
      throw new Error(
        `${branch} holds changes other than version ${version}. Nothing was pushed. Delete or rename that branch, then re-run this job.`,
      );
    }
    console.log(`Reusing ${branch} at ${tip}.`);
  } else {
    const commit = run("git", ["commit-tree", tree, "-p", base, "-m", title], {
      env: {
        ...env,
        GIT_AUTHOR_NAME: BOT.name,
        GIT_AUTHOR_EMAIL: BOT.email,
        GIT_COMMITTER_NAME: BOT.name,
        GIT_COMMITTER_EMAIL: BOT.email,
      },
    });
    // Without force, a branch that appeared since the lookup makes this fail.
    git("push", "--quiet", "origin", `${commit}:refs/heads/${branch}`);
  }

  const body = pullRequestBody({
    tag,
    version,
    repositoryUrl: `${env.GITHUB_SERVER_URL}/${env.GITHUB_REPOSITORY}`,
    runId: env.GITHUB_RUN_ID,
  });
  const retryMs = Number(env.PR_RETRY_MS ?? 5_000);
  console.log(`Version pull request: ${await ensurePullRequest(branch, title, body, retryMs)}`);
}

if (require.main === module) {
  main(process.env).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}

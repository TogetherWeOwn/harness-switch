const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { delimiter, join } = require("node:path");
const { test } = require("node:test");

const dir = join(__dirname, "..", "workflows");
const workflows = readdirSync(dir)
  .filter((f) => /\.ya?ml$/.test(f))
  .map((f) => ({
    file: f,
    text: readFileSync(join(dir, f), "utf8").replace(/^\s*#.*\n/gm, ""),
  }));

function jobs(text) {
  const body = text.split(/^jobs:\n/m)[1] ?? "";
  const found = {};
  for (const block of body.split(/^(?=  [\w-]+:\n)/m)) {
    const name = /^  ([\w-]+):\n/.exec(block)?.[1];
    if (name) found[name] = block;
  }
  return found;
}

const header = (block) => block.split(/^ {4}steps:\n/m)[0];
const steps = (block) => block.split(/^ {6}- /m).slice(1);
const canWrite = (block) =>
  /contents: write|write-all|create-github-app-token|packages: write/.test(block);
const runsProjectCode = (block) =>
  /setup-ci-deps|setup-vp@|\b(?:npx|bunx|uvx) |\b(?:pnpm|yarn) dlx\b|\b(?:vp|pnpm|npm|npx|yarn|bun|cargo|uv|pip|poetry|go|make) (?:install|i|ci|run|build|test|exec|sync|get|generate)\b/.test(
    block,
  );
const workflow = (file) => workflows.find((w) => w.file === file).text;
const needsOf = (block) => {
  const m = /^ {4}needs:\s*(?:\[([^\]]*)\]|(\S+))/m.exec(header(block));
  return m ? (m[1] ?? m[2]).split(",").map((s) => s.trim()).filter(Boolean) : [];
};
const stepNamed = (block, name) => steps(block).find((s) => s.split("\n").some((l) => l.trim() === `name: ${name}`));

function field(text, key) {
  const m = new RegExp(`^( *)${key}: ?(.*)\\n`, "m").exec(text);
  if (!m || !/^[|>]/.test(m[2])) return m?.[2];
  const lines = [];
  for (const line of text.slice(m.index + m[0].length).split("\n")) {
    if (line.trim() && line.length - line.trimStart().length <= m[1].length) break;
    lines.push(line);
  }
  const indent = Math.min(...lines.filter((l) => l.trim()).map((l) => l.length - l.trimStart().length));
  return lines.map((l) => l.slice(indent)).join("\n");
}

// GitHub expressions in these workflows use only ==, !=, &&, ||, !, quoted strings, contexts and
// status functions, which map onto JavaScript. A context that is not given reads as ''.
function evaluate(expression, values) {
  const js = expression
    .trim()
    .replace(/^\$\{\{([\s\S]*)\}\}$/, "$1")
    .replace(/'(?:[^']|'')*'|\b[a-z_][\w-]*(?:\.[\w-]+)+/gi, (token) =>
      JSON.stringify(token.startsWith("'") ? token.slice(1, -1).replace(/''/g, "'") : (values[token] ?? "")),
    )
    .replace(/([!=])=/g, "$1==");
  return Function("always", "cancelled", "failure", "success", `return (${js});`)(
    () => true,
    () => false,
    () => false,
    () => true,
  );
}
const interpolate = (value, values) =>
  value.replace(/^"(.*)"$/, "$1").replace(/\$\{\{([\s\S]*?)\}\}/g, (_, e) => String(evaluate(e, values)));
const envFor = (step, values) =>
  Object.fromEntries(
    [...(/^ {8}env:\n((?: {10}.*\n)*)/m.exec(step)?.[1] ?? "").matchAll(/^ {10}([\w-]+): (.*)$/gm)].map((m) => [
      m[1],
      interpolate(m[2], values),
    ]),
  );

const AsyncFunction = (async () => {}).constructor;
const githubScript = (body, globals) => new AsyncFunction(...Object.keys(globals), body)(...Object.values(globals));

function sandbox(t, stubs) {
  const dir = mkdtempSync(join(tmpdir(), "workflow-step-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(dir, "bin"));
  for (const name of stubs) {
    writeFileSync(join(dir, "bin", name), `#!/usr/bin/env bash\necho "${name} $*" >> "${dir}/calls"\n`, { mode: 0o755 });
  }
  return {
    dir,
    calls: () => (existsSync(join(dir, "calls")) ? readFileSync(join(dir, "calls"), "utf8") : ""),
    run(script, env) {
      const output = join(dir, "output");
      writeFileSync(output, "");
      const { status } = spawnSync("bash", ["--noprofile", "--norc", "-eo", "pipefail", "-c", script], {
        cwd: dir,
        env: {
          ...process.env,
          ...env,
          RUNNER_TEMP: dir,
          GITHUB_OUTPUT: output,
          PATH: `${join(dir, "bin")}${delimiter}${process.env.PATH}`,
        },
        stdio: "ignore",
      });
      const outputs = readFileSync(output, "utf8").split("\n").filter(Boolean).map((line) => line.split(/=(.*)/s));
      return { status, outputs: Object.fromEntries(outputs) };
    },
  };
}

for (const { file, text } of workflows) {
  test(`${file}: third-party actions are pinned to a full commit SHA`, () => {
    for (const m of text.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)) {
      const ref = m[1];
      // ./ and $/ are actions in this repository; $/ reads them at the workflow's own commit.
      if (ref.startsWith("./") || ref.startsWith("$/") || ref.startsWith("docker://")) continue;
      assert.match(ref, /@[0-9a-f]{40}$/, `${ref} is not pinned to a commit SHA`);
    }
  });

  test(`${file}: permissions are declared, at the top or on every job`, () => {
    if (/^permissions:/m.test(text)) return;
    for (const [name, block] of Object.entries(jobs(text))) {
      assert.match(header(block), /^ {4}permissions:/m, `${name} has no permissions block`);
    }
  });

  test(`${file}: secrets reach steps, never the whole workflow or job`, () => {
    const top = text.split(/^jobs:\n/m)[0];
    assert.doesNotMatch(top, /secrets\./, "workflow-level env holds a secret");
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue;
      const env = /^ {4}env:\n((?: {6}.*\n)*)/m.exec(header(block))?.[1] ?? "";
      assert.doesNotMatch(env, /secrets\./, `${name} puts a secret in job-level env`);
    }
  });

  test(`${file}: no job both holds a write token and installs or runs project code`, () => {
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue;
      assert.ok(!(canWrite(block) && runsProjectCode(block)), `${name} can write and runs code`);
    }
  });

  if (/^\s*pull_request_target:/m.test(text)) {
    test(`${file}: pull_request_target never checks out the pull request's code`, () => {
      for (const [name, block] of Object.entries(jobs(text))) {
        for (const step of steps(block)) {
          const ref = /uses: actions\/checkout@/.test(step) ? field(step, "ref") : undefined;
          assert.ok(
            ref === undefined || /^\$\{\{\s*github\.event\.repository\.default_branch\s*\}\}$/.test(ref),
            `${name} checks out ${ref}; pull_request_target runs with secrets, so only the base may be checked out`,
          );
          assert.doesNotMatch(
            step,
            /\bgit\b[^\n]*\b(?:checkout|switch|worktree|restore|reset)\b|["'](?:checkout|switch|worktree|restore|reset)["']/,
            `${name} moves the work tree; the pull request's commits may only be diffed`,
          );
        }
      }
    });
  }
}

test("every job that checks out code does not keep the token unless it pushes", () => {
  for (const { file, text } of workflows) {
    for (const [name, block] of Object.entries(jobs(text))) {
      for (const step of steps(block)) {
        if (!/uses: actions\/checkout@/.test(step)) continue;
        if (/persist-credentials: true/.test(step)) {
          assert.ok(canWrite(block), `${file} ${name} keeps checkout credentials but never writes`);
        }
      }
    }
  }
});

test("ci.yml: the job branch protection requires waits on every other job", () => {
  const ruleset = JSON.parse(readFileSync(join(__dirname, "..", "ruleset.default-branch.json"), "utf8"));
  const required = ruleset.rules
    .filter((rule) => rule.type === "required_status_checks")
    .flatMap((rule) => rule.parameters.required_status_checks.map((check) => check.context));
  const ci = jobs(workflows.find((w) => w.file === "ci.yml").text);
  const gate = Object.entries(ci).filter(([, block]) => required.some((name) => block.includes(`name: ${name}\n`)));
  assert.equal(gate.length, 1, `ci.yml needs exactly one job named ${required.join(", ")} (ruleset.default-branch.json)`);
  const [gateId, gateBlock] = gate[0];
  const needs = needsOf(gateBlock);
  for (const job of Object.keys(ci).filter((id) => id !== gateId)) {
    assert.ok(needs.includes(job), `add ${job} to the needs of ${gateId} in ci.yml, or branch protection ignores it`);
  }
});

test("pr-limits.yml: nothing is labeled, commented on or closed unless PR_LIMITS_ENFORCE is true", async () => {
  const limitSteps = Object.values(jobs(workflow("pr-limits.yml"))).flatMap(steps).filter((s) => s.includes("pr-limits.cjs"));
  assert.ok(limitSteps.length > 0);
  for (const step of limitSteps) {
    const unset = [undefined, "", "false", "yes"].flatMap((enforce) =>
      ["pull_request_target", "schedule", "workflow_dispatch"].map((event) => [enforce, event, true]),
    );
    for (const [enforce, event, dryRun] of [["true", "schedule", false], ...unset]) {
      const env = envFor(step, { "vars.PR_LIMITS_ENFORCE": enforce, "github.event_name": event, "inputs.dry_run": false });
      const calls = [];
      const limits = { sweep: async (o) => calls.push(o.dryRun), enforceOpenLimit: async (o) => calls.push(o.dryRun) };
      await githubScript(field(step, "script"), { github: {}, context: {}, core: {}, require: () => limits, process: { env } });
      assert.deepEqual(calls, [dryRun], `PR_LIMITS_ENFORCE=${enforce} on ${event}`);
    }
  }
});

test("ci.yml: a job gated by change detection still runs when detection gives no answer", () => {
  for (const [name, block] of Object.entries(jobs(workflow("ci.yml")))) {
    if (!needsOf(block).includes("changes")) continue;
    for (const condition of [field(header(block), "if"), ...steps(block).map((s) => field(s, "if"))]) {
      if (condition?.includes("needs.changes")) assert.ok(evaluate(condition, {}), `${name}: ${condition}`);
    }
  }
});

test("ci.yml: a cargo-deny archive restored from cache is checksum-verified before it runs", (t) => {
  const step = stepNamed(jobs(workflow("ci.yml")).lint, "Check Rust dependencies");
  const box = sandbox(t, ["cargo", "curl"]);
  const env = envFor(step, {});
  const release = `cargo-deny-${env.CARGO_DENY_VERSION}-${execFileSync("uname", ["-m"], { encoding: "utf8" }).trim()}-unknown-linux-musl`;
  mkdirSync(join(box.dir, release));
  writeFileSync(join(box.dir, release, "cargo-deny"), "#!/bin/sh\n", { mode: 0o755 });
  execFileSync("tar", ["-czf", "cargo-deny.tar.gz", release], { cwd: box.dir });
  assert.notEqual(box.run(field(step, "run"), env).status, 0);
  assert.equal(box.calls(), "");
});

test("release.yml: SHA256SUMS is written from the downloaded assets in the job that publishes them", () => {
  const all = jobs(workflow("release.yml"));
  const publishing = Object.keys(all).filter((name) => /action-gh-release@/.test(all[name]));
  assert.deepEqual(Object.keys(all).filter((name) => /sha256sum/.test(all[name])), publishing);
  for (const name of publishing) {
    const at = (pattern) => steps(all[name]).findIndex((s) => pattern.test(s));
    const [download, sums, publish] = [/download-artifact@/, /sha256sum/, /action-gh-release@/].map(at);
    assert.ok(0 <= download && download < sums && sums < publish, `${name} must download, then sum, then publish`);
  }
});

test("release.yml: the release needs every build, so a target ships fully or the release fails", () => {
  const all = jobs(workflow("release.yml"));
  const builds = Object.keys(all).filter((name) => /upload-artifact@/.test(all[name]));
  assert.ok(builds.length > 0);
  for (const [name, block] of Object.entries(all)) {
    if (!/action-gh-release@/.test(block)) continue;
    const condition = field(header(block), "if");
    for (const build of builds) {
      assert.ok(needsOf(block).includes(build), `${name} must need ${build}`);
      const guarded = new RegExp(`!failure\\(\\)|needs\\.${build}\\.result == 'success'`);
      if (condition) assert.match(condition, guarded, `${name} must not run when ${build} fails`);
      assert.doesNotMatch(all[build], /continue-on-error: true/, `a failed ${build} target must fail the release`);
    }
  }
});

test("release.yml: only a manual run builds a preview, and it stays a draft with a warning instead of generated notes", (t) => {
  const all = jobs(workflow("release.yml"));
  const meta = stepNamed(all.preflight, "Resolve release version");
  const box = sandbox(t, ["node", "date"]);
  const resolve = (event, input) => {
    const env = envFor(meta, { "github.event.inputs.channel": input, "github.run_started_at": "2026-01-02T03:04:05Z" });
    return box.run(field(meta, "run"), { ...env, GITHUB_EVENT_NAME: event }).outputs;
  };
  assert.equal(resolve("schedule", "").release_channel, "nightly");
  const preview = resolve("workflow_dispatch", "preview");
  assert.equal(preview.release_channel, "preview");
  const values = Object.fromEntries(Object.entries(preview).map(([k, v]) => [`needs.preflight.outputs.${k}`, v]));
  for (const step of steps(all.release)) {
    if (/action-gh-release@/.test(step)) {
      assert.equal(String(evaluate(field(step, "draft") ?? "false", values)), "true", "a preview must stay a draft");
      const notes = String(evaluate(field(step, "generate_release_notes") ?? "false", values));
      assert.equal(notes, "false", "a preview gets a warning, not generated notes");
      assert.equal(evaluate(field(step, "body_path") ?? "''", values), "release-notes.md", "a preview gets a warning");
    }
    if (/--draft=false/.test(step)) assert.equal(evaluate(field(step, "if"), values), false, "a preview is never published");
  }
});

test("release.yml: the Discord announcement does nothing without its secret and never fails a release", (t) => {
  const job = jobs(workflow("release.yml")).announce_discord;
  const announce = steps(job).filter((s) => /secrets\.DISCORD/.test(s));
  assert.ok(announce.length > 0);
  for (const step of announce) {
    const tolerated = /^ {8}continue-on-error: true$/m.test(step) || /^ {4}continue-on-error: true$/m.test(header(job));
    assert.ok(tolerated, "a failed announcement must not fail a release that is already public");
    const box = sandbox(t, ["curl"]);
    assert.equal(box.run(field(step, "run"), envFor(step, {})).status, 0);
    assert.equal(box.calls(), "");
  }
});

test("release.yml: release tests run the same commands as the CI test job", () => {
  const commands = (block) =>
    steps(block)
      .map((s) => field(s, "run"))
      .filter(Boolean)
      .map((run) => run.trim().replace(/\s+/g, " "));
  assert.deepEqual(commands(jobs(workflow("release.yml")).test), commands(jobs(workflow("ci.yml")).test));
});

test("release.yml: a manual stable release builds the commit of the latest published nightly", async () => {
  const step = stepNamed(jobs(workflow("release.yml")).resolve_commit, "Resolve release commit");
  const outputs = {};
  const nightly = { tagName: "v1.2.3-nightly.20260101.7", isDraft: false, publishedAt: "2026-01-01T00:00:00Z" };
  await githubScript(field(step, "script"), {
    github: {
      graphql: async () => ({ repository: { releases: { nodes: [nightly], pageInfo: { hasNextPage: false } } } }),
      rest: {
        repos: {
          getCommit: async () => ({ data: { sha: "nightly-commit" } }),
          compareCommitsWithBasehead: async () => ({ data: { status: "ahead" } }),
        },
      },
    },
    context: {
      eventName: "workflow_dispatch",
      ref: "refs/heads/main",
      sha: "dispatched-commit",
      repo: { owner: "example", repo: "app" },
      payload: { repository: { default_branch: "main" } },
    },
    core: { setOutput: (key, value) => (outputs[key] = value), notice() {}, info() {} },
    require: (path) => require(join(__dirname, "..", "..", path)),
    process: { env: envFor(step, { "inputs.channel": "stable" }) },
  });
  assert.equal(outputs.ref, "nightly-commit");
});

test("release.yml: every job that builds checks out the resolved release commit", () => {
  const all = jobs(workflow("release.yml"));
  assert.equal(field(header(all.preflight), "ref"), "${{ needs.resolve_commit.outputs.ref }}");
  for (const [name, block] of Object.entries(all)) {
    if (!/\bcargo /.test(block)) continue;
    const checkout = steps(block).find((s) => /uses: actions\/checkout@/.test(s));
    assert.equal(field(checkout, "ref"), "${{ needs.preflight.outputs.ref }}", `${name} builds another commit`);
  }
});

test("release.yml: PAUSE_NIGHTLY skips scheduled runs only, and every job needs the job it skips", () => {
  const all = jobs(workflow("release.yml"));
  const gate = field(header(all.resolve_commit), "if");
  const repository = /github\.repository == '([^']+)'/.exec(gate)?.[1];
  const runs = (event, pause) =>
    evaluate(gate, { "github.repository": repository, "github.event_name": event, "vars.PAUSE_NIGHTLY": pause });
  assert.equal(runs("schedule", "true"), false);
  for (const event of ["schedule", "push", "workflow_dispatch"]) assert.equal(runs(event, ""), true, event);
  for (const event of ["push", "workflow_dispatch"]) assert.equal(runs(event, "true"), true, `paused ${event}`);
  const reaches = (name) => name === "resolve_commit" || needsOf(all[name]).some(reaches);
  for (const name of Object.keys(all)) assert.ok(reaches(name), `${name} must need resolve_commit`);
});

test("no workflow pushes to main, where changes land through reviewed pull requests", () => {
  for (const { file, text } of workflows) {
    assert.doesNotMatch(text, /git push[^\n]*\bmain\b/, `${file} pushes to main`);
  }
});

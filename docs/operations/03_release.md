# Release runbook

How Harness Switch ships. The whole flow lives in `.github/workflows/release.yml`; this page explains the parts a person has to know or set up once.

## Channels

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | A prerelease tagged `vX.Y.Z-nightly.YYYYMMDD.N`, only when `main` is at least 6 hours and one commit past the last nightly |
| stable | Push a `vX.Y.Z` tag, or manual `stable` | The latest nightly's exact commit, promoted. Stable never ships a commit nightly has not run |
| preview | Manual only | An untagged draft release for any branch, never published |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. Manual runs still work.

Agents may start a release themselves (a manual `nightly`, `stable` or `preview` run of `release.yml`) whenever they are working toward a specific release; it needs no separate approval. The scheduled nightly keeps its `17 9 * * *` (UTC) schedule.

## How a version is decided

The version comes from the tag and is stamped into the build in memory. Nothing is committed before the release. After a stable release, the `finalize` job pushes the version to the branch `release/record-<tag>` and opens the pull request `chore(release): prepare <tag>`. `main` records the version once that pull request merges.


## One-time setup

1. Keep **Allow GitHub Actions to create and approve pull requests** on under Settings > Actions > General. `finalize` opens the version pull request with the workflow's own token, so it needs no app or key.
2. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.

## Cutting a stable release

1. Confirm the latest nightly is healthy.
2. Run the workflow with channel `stable` (or push the tag).
3. Watch `build`, `release` and `finalize`.

## Merging the version pull request

After a stable release, open the pull request that `finalize` prints.

1. Select **Approve workflows to run**. GitHub holds CI because a workflow opened the pull request, and drops the held runs after 30 days.
2. Review and merge it like any other change. If `main` already records a later version, close it instead.

## Recovering

- A failed publisher is never cancelled by a newer run. Fix the cause and re-run the failed jobs.
- A release stuck as a draft holds no tag. Delete it and start again.
- If `finalize` fails, re-run the failed jobs. It picks up the branch and pull request it already made. If it reports that the branch holds other changes, delete or rename that branch first.

# Promoting and Publishing a Release

`v<X>-dev` stays open for the whole train and keeps cutting RCs; `v<X>` only moves
by promotion. Both publish through `release.yaml`, which refuses a tag the ref may
not publish

| Tag | Runs from | `version_override` |
|---|---|---|
| `v<X>.<Z>-rc<N>` | `v<X>-dev` | any RC of train `v<X>` |
| `v<X>.<Z>` | `v<X>` | empty or equal to `version` |

## Cut an RC

1. Run `release.yaml` from `v<X>-dev`, either at the `version` in
   `.genvm-monorepo-root` or with an RC `version_override`
2. A reviewer of the `publish` environment approves the publish job once the build
   and tests are green

## Promote `v<X>-dev` to `v<X>`

1. Land a PR on `v<X>-dev` that sets `version` to the final `v<X>.<Z>`
2. Stop landing on `v<X>-dev`: the checks below are strict, so any push restarts them
3. On the standing release-gate PR `v<X>-dev` → `v<X>`, comment `/genvm-run-tests`
   and `/run-e2e`, and wait for `validate-end`, `full-tests` and `E2E Tests`
4. An admin comments `/genvm-fast-forward`; it refuses a head other than `v<X>-dev`
   ([pr.md](../pr.md#fast-forward)). The push projects the executor gitlinks onto
   each executor release branch
5. Run `release.yaml` from `v<X>` and approve the publish job
6. Land a PR on `v<X>-dev` that sets `version` to the next `v<X>.<Z+1>-rc0`

## Credentials

Every push credential lives in an environment that admits only refs nobody but a
deploy key can create or move, so only reviewed workflow code reads it. A
repository admin sets them up under *Settings → Environments*:

1. Deployment refs repeat the `bot-only` ruleset patterns exactly. A looser pattern,
   such as `v[0-9]*-dev`, admits a branch any writer can create, say `v0.x-dev`,
   whose edited workflow then reads the secret
2. A tag ruleset on `refs/tags/v*` blocks creation, update and deletion for
   everyone but deploy keys, so only the publish job tags a release
3. No repository-level copy of these secrets remains
4. *Settings → General → Releases → Enable release immutability* is on. Any
   workflow can ask for `contents: write`, so without it a branch's edited
   workflow could replace the assets of a published release

| Environment | Secret | Deployment refs | Workflows |
|---|---|---|---|
| `promote` | `GENVM_CI_PRIVATE_KEY` | `main` | `branch_fast_forward_command` |
| `manager-push` | `GENVM_CI_PRIVATE_KEY` | `main`, `v[0-9]*[0-9]-dev` | `branch_forward`, `branch_provision` |
| `executor-sync` | `GENVM_EXECUTOR_CI_PRIVATE_KEY` | `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev` | `branch_sync_executors` |
| `executor-prs` | `GENVM_EXECUTOR_PR_TOKEN` | `main`, `v[0-9]*[0-9]-dev` | `branch_executor_prs`, `branch_provision_executor_prs` |
| `docs-deploy` | `DOCS_DEPLOY_KEY` | `main`, `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev`, tags `v*` | `docs_nightly` |
| `publish` | `GENVM_CI_PRIVATE_KEY`; required reviewers | `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev` | `release.yaml` |

`/genvm-fast-forward` and the action panel's dispatches run from `main`, the
default branch. Every deploy key bypasses the rulesets on every branch, so
`promote` marks intent: any holder of `GENVM_CI_PRIVATE_KEY` could move `v<X>`

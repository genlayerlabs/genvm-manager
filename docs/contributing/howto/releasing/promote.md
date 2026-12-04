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
2. A reviewer of `ci-credentials` approves the build and test cells (one review
   covers the waiting jobs of the run), then a reviewer of the `publish` environment
   approves the publish job once the build
   and tests are green

## Promote `v<X>-dev` to `v<X>`

1. Land a PR on `v<X>-dev` that sets `version` to the final `v<X>.<Z>`
2. Stop landing on `v<X>-dev`: the checks below are strict, so any push restarts them
3. On the standing release-gate PR `v<X>-dev` → `v<X>`, comment `/genvm-run-tests`
   and `/run-e2e`, and wait for `validate-end`, `full-tests` and `E2E Tests`
4. An admin comments `/genvm-fast-forward`; it refuses a head other than `v<X>-dev`
   ([pr.md](../pr.md#fast-forward)). The push projects the executor gitlinks onto
   each executor release branch
5. Run `release.yaml` from `v<X>`, approve the `ci-credentials` build and test cells,
   then approve the publish job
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

| Environment | Secret | Deployment refs | Workflows |
|---|---|---|---|
| `promote` | `GENVM_CI_PRIVATE_KEY` | `main` | `branch_fast_forward_command` |
| `manager-push` | `GENVM_CI_PRIVATE_KEY` | `main`, `v[0-9]*[0-9]-dev` | `branch_forward`, `branch_provision` |
| `executor-sync` | `GENVM_EXECUTOR_CI_PRIVATE_KEY` | `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev` | `branch_sync_executors` |
| `executor-prs` | `GENVM_EXECUTOR_PR_TOKEN` | `main`, `v[0-9]*[0-9]-dev` | `branch_executor_prs`, `branch_provision_executor_prs` |
| `docs-deploy` | `DOCS_DEPLOY_KEY` | `main`, `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev`, tags `v*` | `docs_nightly` |
| `publish` | `GENVM_CI_PRIVATE_KEY`; required reviewers | `v[0-9]*[0-9]`, `v[0-9]*[0-9]-dev` | `release.yaml` |
| `ci-credentials` | `GCP_SA_KEY`, `OPENAIKEY`, `HEURISTKEY`, `ANTHROPICKEY`, `XAIKEY`, `GEMINIKEY`, `NIX_CACHE_PUSH_TOKEN`; required reviewers | any branch (it runs PR code, so approval is the gate) | `queue_test_cell`, `incl_release_build_test_cell_build`, `incl_release_build_test_cell_test` |

`ci-credentials` is the one environment that must admit PR branches, because the
test cells run PR-authored code. The boundary is therefore the approval, not the
branch: set *Required reviewers* to maintainers, enable *Prevent self-review*, and
never approve a run whose diff touches `.github/`, `support/` or the test code
without reading it. The `ci-safe` label is a triage aid only; a workflow file the PR
edits cannot be trusted to check it. Scope the keys to CI as well: a GCP service
account used by this repository only, low-quota LLM keys, and a nix cache push
token limited to this cache. Ungated jobs (`initial`, `check-executor-prs`) carry
no secret and use no private cache

`NIX_CACHE_PULL_TOKEN` stays a repository secret, as a read-only token: the audit
gate, the nightly audit and the docs build (`audit_gate`, `audit_nightly`,
`docs_nightly`) and the cells read the cache with it, and a PR can read what a pull
token reads anyway. Only `NIX_CACHE_PUSH_TOKEN` can poison the cache, so only it
moves into the environment

### Migrating to `ci-credentials` (repository admin)

1. *Settings → Environments → New environment*: `ci-credentials`. Add *Required
   reviewers* (maintainers) and enable *Prevent self-review*. Leave deployment
   branches at *All branches*
2. Add the environment secrets: `GCP_SA_KEY`, `OPENAIKEY`, `HEURISTKEY`,
   `ANTHROPICKEY`, `XAIKEY`, `GEMINIKEY`, `NIX_CACHE_PUSH_TOKEN`
3. Delete those seven from *Settings → Secrets → Actions* and, if any is shared
   through the organization, remove this repository from its access list. A
   repository or organization secret of the same name stays readable by every
   job and defeats the approval
4. Verify: open a PR on `v<X>-dev` with `run-full-tests`. The `test` jobs must
   show *Waiting for review*, and the same PR's `pre-commit` job must run with
   no secret. `gh api repos/{owner}/{repo}/environments/ci-credentials` must
   list the reviewers rule and `gh api repos/{owner}/{repo}/actions/secrets`
   must not list the seven names

`/genvm-fast-forward` and the action panel's dispatches run from `main`, the
default branch. Every deploy key bypasses the rulesets on every branch, so
`promote` marks intent: any holder of `GENVM_CI_PRIVATE_KEY` could move `v<X>`

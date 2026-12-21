# Pull Requests

The E2E GitHub App owns integration landing. After the exact manager snapshot
passes full GenVM CI and cross-repository E2E, a maintainer runs `/merge`. The
App revalidates the snapshot and squash-merges the manager PR; the resulting
manager push projects its gitlinks onto executor branches. Why:
[merge-model.md](../explanation/merge-model.md)

## Branches

1. `main` is an alias of the latest `v<X>-dev` and is never developed on
2. A feature PR lands on `v<X>-dev`, which reaches `v<X>` through a standing
   release-gate PR
3. `genvm-tool git create-branches` makes `feat/<name>` in the manager and
   `pr/<line>/feat/<name>` per executor line
4. Push the submodules first, then open **one PR, in the manager only**, against
   the newest `v<X>-dev` (`git ls-remote --heads origin 'v*-dev'`). Targeting
   `main` is a mistake: automation retargets it, but its checks ran against
   `main`, which may lag `v<X>-dev`, and nothing reruns them
5. Never open an executor PR by hand — automation opens and links one per active
   line that has a pushed `pr/<line>/…` branch; they are review projections

## Panel

Boxes: *Force run full tests*, *Provision executor PRs* (force-push each mirror
branch to the pinned gitlink, after a rebase or an amend). Nothing works without
the **`ci-safe`** label, since full tests run the PR's own code with CI secrets in
scope; provisioning runs `main`'s scripts. Authors with write
access get it automatically. Everyone else needs a maintainer to add it after
reading the diff

With `ci-safe` and write access, `/genvm-run-tests` links one run and reacts
👀 → 🚀/👎 (😕 if it could not dispatch) without changing the sticky `run-full-tests` label

## Fast-Forward

`/genvm-fast-forward` lands a PR without the App: it moves the base branch to
the PR head with a non-force push, so the PR's commits land as they are. It
refuses, listing every unmet gate, unless:

1. The commenter is an admin, or a writer and the PR head carries an approval
   from a writer who is neither the author nor the commenter, with no writer's
   change request
2. The base is `v<X>-dev`, or `v<X>` for an admin with `v<X>-dev` as the head;
   the PR is not from a fork
3. `E2E Tests` and every check the base requires succeeded on the head
4. The head is strictly ahead of the base and has no merge commits

The push then syncs executor branches as any manager push does

## Gates

`queue.yaml` reports on the PR head:

| Check | Passes when |
|---|---|
| `validate-end` | Pre-commit hooks pass and the executor precondition holds: every executor line the PR moves is rebased and its pinned commit pushed. The manager head may be behind base. Forks skip the precondition |
| `full-tests` | The heavy matrix passed. It runs with the `run-full-tests` marker or a one-shot `/genvm-run-tests`; until then this commit status stays pending as *Not run*. A check run of the same name carries the result for the merge train, which cannot read statuses; GitHub lists it under an unrelated workflow. A fork PR never gets either, so it lands only through a maintainer's branch |

A command runs beside the push run instead of cancelling it, so with
`run-full-tests` set it adds a second matrix on the same head. A push cancels the
commands of older heads. The newest full run owns `full-tests`; an older one
never overwrites it

The App re-verifies the exact tested head, base, synthetic merge, approvals,
native CI, E2E proof and dependency closure. It squash-merges only the manager
PR. A push to manager `v<X>-dev` then creates or fast-forwards every declared
executor `<line>-dev` to the gitlink in that manager tip; a push to manager
`v<X>` does the same for each executor release branch declared in `.gitmodules`

Executor updates are non-force and independent. Every line is attempted even
if another line fails; the workflow reports all failures together and can be
rerun manually against the live manager branch

## Authority

Needs a maintainer: merging (a writer may `/genvm-fast-forward` an approved
PR), `--admin`, cross-repo E2E runs, and anything
irreversible outside the PR — releases, deploys, messages to other teams. Never
force-push a shared branch (`v<X>`, `v<X>-dev`); branch protection refuses it
anyway. Force-pushing your own PR branch is routine and needs no one, and so
does fixing a defect you find in your own diff

## Troubleshooting

| Symptom | Fix |
| --- | --- |
| Panel does nothing | missing `ci-safe` |
| `full-tests` pending, *Not run* | tick *Force run full tests* or comment `/genvm-run-tests` |
| `executor ... commit(s) behind base` | rebase the executor commit on its `v<X>-dev`, bump the gitlink, `push --force-with-lease` |
| `pinned commit ... is not on the executor repo` | push it, or tick *Provision executor PRs* |
| Approval revoked | re-request approval for the current head |
| Executor branch sync failed | inspect every reported line, resolve non-fast-forward divergence, rerun *branch / sync executor branches* |

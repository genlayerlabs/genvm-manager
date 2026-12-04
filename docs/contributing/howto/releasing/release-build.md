# Release Build

Nix flake packages see **committed** submodule content only, so commit inside
the submodules first ([submodules.md](../committing/submodules.md)), and always
pass `?submodules=1`:

```bash
nix build -v -L '.?submodules=1#genvm-amd64-linux'
```

Platform suffixes: none for native, `-amd64-linux`, `-arm64-linux`,
`-arm64-macos`

| Package | Contents |
|---|---|
| `genvm[-<platform>]` | everything: manager, every executor line, runners |
| `manager[-<platform>]` | the manager bundle: `bin/`, `lib/`, `config/`, `data/` |
| `executor[-<platform>]` | every active line merged, as `executor/<version>/…` |
| `executor-v0_3[-<platform>]` | one line; the dot in the line tag becomes an underscore |
| `artifact-prepack-genvm-<platform>` | a platform's release asset |
| `artifact-prepack-genvm-universal` | the universal asset: runners under a `runners/` prefix, plus the legacy-line overlay |

Every Rust release binary fails to build if its graph, as `cargo tree` resolves
it for that target with normal and build dependencies, names a crate in
`support/release-forbidden-crates.json`, such as fuzzing support or vendored Lua

## Release Assets

`.github/workflows/release.yaml` is `incl_release_build_test.yaml` — plan, build
every asset, test every platform — plus a publisher. Everything is built there;
the executor is not a standalone build entry point. The build cells skip the
GenLayer nix cache, so an asset is built from source plus cache.nixos.org; a
`test-release-pipeline` run builds the same way

An asset is the prepacked tree itself, already named — nothing renames it:

| Asset | Package |
|---|---|
| `genvm-<platform>.tar.xz` | `artifact-prepack-genvm-<platform>` |
| `genvm-universal.tar.xz` | `artifact-prepack-genvm-universal` |

All of them go onto a single **genvm-manager** release, tagged with `version`
from `.genvm-monorepo-root` ([versioning.md](versioning.md)). They overlay onto
one install root, so a full install is one platform asset plus
`genvm-universal`. The platform asset already carries every active executor
line ([versioning.md](versioning.md))

`version_override` sets both the release tag and the embedded manager version;
which refs may publish which tag: [promote.md](promote.md).
The plan passes the resolved version to every build and test cell, which applies
it to `.genvm-monorepo-root` before source setup. Nix reads that file for
`GENVM_PROFILE`, so an override changes the build inputs and cache keys.
Executor versions remain pinned by their own manifests

## Verifying an Asset

The publisher uploads `SHA256SUMS` next to the tarballs and records a keyless
sigstore provenance attestation for each of them, bound to `release.yaml` in
this repository at the commit the run was dispatched from (the tag is created
after the attestation, so it is not part of the identity). Verify a download
with either:

```bash
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify genvm-amd64-linux.tar.xz --owner genlayerlabs \
  --signer-workflow genlayerlabs/genvm-manager/.github/workflows/release.yaml \
  --source-ref refs/heads/v0.6
```

The second one is the stronger check: it proves the file came out of this
repository's release workflow on the branch that may publish it, `v<X>` for a final
and `v<X>-dev` for an RC, not merely that it matches a list published alongside it.
Without `--signer-workflow` and `--source-ref` any workflow of the organization
passes

To exercise the whole pipeline on a PR without releasing anything, add the
`test-release-pipeline` label: `queue.yaml` then runs the same
`incl_release_build_test.yaml`, and prints the generated release notes so they
can be checked beforehand

## CI Runners

Every job runs on a Blacksmith runner of one of two sizes: `blacksmith-2vcpu-ubuntu-2604`
for cheap jobs (gates, bookkeeping, lint-style checks, smoke tests) and
`blacksmith-4vcpu-ubuntu-2604` for builds and full suites. The single exception
is the `arm64-macos` release test, which runs the Darwin artifact and needs
`macos-latest`.

- Workflow jobs set `runs-on: ${{ vars.RUNNER_2VCPU || '<2vcpu label>' }}` (or
  `RUNNER_4VCPU` for build jobs). The repository variables override the default
  of every job of that size at once; unset, the literal label applies.
- Matrix jobs (the queue test cells, the release build and test cells) do not
  read those variables: the Python planners in `support/ci/pipelines` emit a
  `runs_on` per cell from `runners.py`, and the reusable `*_cell*.yaml`
  workflows take it as an input. Changing a label means changing both places.
- A new job gets the 2 vCPU label; give a build job the 4 vCPU one. The check in
  `support/ci/unit_tests/test_runners.py` only requires that every job names one
  of the `runners.py` labels (or takes it from its caller).

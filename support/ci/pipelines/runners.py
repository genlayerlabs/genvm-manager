# Blacksmith runner labels for the matrices these pipelines plan. Workflow-level
# jobs name the same two labels in `runs-on` (see .github/workflows), where the
# RUNNER_2VCPU / RUNNER_4VCPU repository variables can override them; a matrix
# is planned from this file, so changing a label means changing it in both.

# Lightweight jobs: lint, gates, bookkeeping, small smoke tests.
RUNNER_CHEAP = 'blacksmith-2vcpu-ubuntu-2604'
# Builds and full test suites.
RUNNER_BUILD = 'blacksmith-4vcpu-ubuntu-2604'

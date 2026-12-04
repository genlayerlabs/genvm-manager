import pathlib
import re

from pipelines import release, tests
from pipelines.runners import RUNNER_BUILD, RUNNER_CHEAP

WORKFLOWS = pathlib.Path(__file__).resolve().parents[3] / '.github' / 'workflows'

FROM_CALLER = '${{ inputs.runs_on }}'  # the caller's matrix names the runner


def _workflow_files() -> list[pathlib.Path]:
	files = sorted([*WORKFLOWS.glob('*.yaml'), *WORKFLOWS.glob('*.yml')])
	assert files
	return files


def _unquote(value: str) -> str:
	"""A YAML flow scalar's value: outer quotes and a trailing comment removed."""
	value = value.strip()
	if value[:1] == '"':
		m = re.match(r'^"((?:[^"\\]|\\.)*)"\s*(?:#.*)?$', value)
		if m:
			return re.sub(r'\\(.)', r'\1', m.group(1))
	elif value[:1] == "'":
		m = re.match(r"^'((?:[^']|'')*)'\s*(?:#.*)?$", value)
		if m:
			return m.group(1).replace("''", "'")
	return re.sub(r'\s+#.*$', '', value)


def _parse_jobs(text: str) -> dict[str, dict[str, str]]:
	"""job id -> its direct `runs-on` / `uses` keys, from the `jobs:` mapping.

	Indentation-based (the CI tests are stdlib-only): job ids may be quoted, and
	only keys that sit directly under a job count, never a step's `uses:`.
	"""
	jobs: dict[str, dict[str, str]] = {}
	in_jobs = False
	job_indent = key_indent = None
	job = None
	for raw in text.splitlines():
		if not raw.strip() or raw.lstrip().startswith('#'):
			continue
		indent = len(raw) - len(raw.lstrip(' '))
		line = raw.strip()
		if indent == 0:
			in_jobs = bool(re.match(r'^jobs:\s*(#.*)?$', line))
			job_indent = key_indent = job = None
			continue
		if not in_jobs:
			continue
		if job_indent is None:
			job_indent = indent
		if indent == job_indent:
			m = re.match(r'^(?:"([^"]+)"|\'([^\']+)\'|([^\s:]+))\s*:', line)
			assert m, f'cannot parse job id: {raw!r}'
			job = m.group(1) or m.group(2) or m.group(3)
			jobs[job] = {}
			key_indent = None
		elif job is not None:
			if key_indent is None:
				key_indent = indent
			if indent == key_indent:
				m = re.match(r'^(runs-on|uses)\s*:\s*(.+)$', line)
				if m:
					jobs[job][m.group(1)] = _unquote(m.group(2))
	return jobs


def _all_jobs() -> dict[str, dict[str, str]]:
	found: dict[str, dict[str, str]] = {}
	for path in _workflow_files():
		jobs = _parse_jobs(path.read_text())
		assert jobs, f'{path.name}: no jobs parsed'
		for job, keys in jobs.items():
			found[f'{path.name}:{job}'] = keys
	return found


def _runs_on() -> dict[str, str]:
	"""'file:job' -> runs-on expression, for every job; reusable-workflow
	callers (job-level `uses`) set none and are exempt, and must not set one."""
	found: dict[str, str] = {}
	for key, keys in _all_jobs().items():
		if 'uses' in keys:
			assert 'runs-on' not in keys, key
		else:
			assert 'runs-on' in keys, f'{key}: job without runs-on'
			found[key] = keys['runs-on']
	return found


def test_parser_handles_quoted_ids_and_step_uses():
	text = (
		'name: x\n'
		'jobs:\n'
		'  "quoted-job":\n'
		'    runs-on: ubuntu-latest\n'
		'    steps:\n'
		'      - uses: actions/checkout@v4\n'
		"  'single':\n"
		'    uses: ./.github/workflows/x.yaml\n'
		'  plain:\n'
		"    runs-on: '${{ inputs.runs_on }}'\n"
	)
	assert _parse_jobs(text) == {
		'quoted-job': {'runs-on': 'ubuntu-latest'},
		'single': {'uses': './.github/workflows/x.yaml'},
		'plain': {'runs-on': '${{ inputs.runs_on }}'},
	}


def test_every_workflow_file_is_scanned():
	runs_on = _runs_on()
	for path in _workflow_files():
		assert _parse_jobs(path.read_text()), path.name
	assert 'queue.yaml:validate-trigger' in runs_on


FALLBACK = re.compile(r"^\$\{\{ vars\.RUNNER_(2|4)VCPU \|\| '([^']+)' \}\}$")
LABEL_OF_SIZE = {'2': RUNNER_CHEAP, '4': RUNNER_BUILD}
# The one runner outside the two Blacksmith labels: the Darwin artifact's test.
MACOS_EXCEPTION = ('arm64-macos', 'macos-latest')


def test_workflow_jobs_use_the_shared_labels():
	"""A job's whole expression is `vars.RUNNER_<n>VCPU || '<label>'` with the
	label runners.py defines for that size, or comes from its caller."""
	for key, value in _runs_on().items():
		if value == FROM_CALLER:
			continue
		m = FALLBACK.match(value)
		assert m, f'{key}: unsupported runs-on {value!r}'
		assert m.group(2) == LABEL_OF_SIZE[m.group(1)], f'{key}: {value}'


def test_planner_cells_use_the_shared_labels():
	assert tests.QUEUE_CELLS
	shared = (RUNNER_CHEAP, RUNNER_BUILD)
	# Every cell but the release test of the Darwin artifact is a Blacksmith one;
	# the Darwin *build* cross-compiles on Linux and is not exempt.
	for cell in [*tests.QUEUE_CELLS, *release.build_cells()]:
		assert cell['runs_on'] in shared, cell['name']
	test_cells = release.test_cells()
	for cell in test_cells:
		if (cell['name'], cell['runs_on']) != MACOS_EXCEPTION:
			assert cell['runs_on'] in shared, cell['name']
	assert MACOS_EXCEPTION in [(c['name'], c['runs_on']) for c in test_cells]


def test_checks_reject_unsupported_expressions():
	bad = FALLBACK.match("${{ vars.RUNNER_2VCPU || 'ubuntu-latest' }}")
	assert bad is not None
	assert bad.group(2) != LABEL_OF_SIZE['2']
	assert not FALLBACK.match("${{ 'ubuntu-latest' || vars.RUNNER_2VCPU || 'x' }}")
	assert not FALLBACK.match('ubuntu-latest')


def test_unquote_equivalent_forms_of_the_fallback_expression():
	plain = "${{ vars.RUNNER_2VCPU || 'blacksmith-2vcpu' }}"
	assert _unquote(plain) == plain
	assert _unquote(f'"{plain}"') == plain
	assert _unquote(f'"{plain}"  # note') == plain
	assert _unquote(f'{plain} # note') == plain
	assert _unquote("'${{ vars.X || ''y'' }}'") == "${{ vars.X || 'y' }}"
	text = f'jobs:\n  a:\n    runs-on: "{plain}"\n'
	assert _parse_jobs(text) == {'a': {'runs-on': plain}}

from types import SimpleNamespace

import gh_common
import pytest
from tools import full_tests_check as check

SHA = 'a' * 40
URL = 'https://example.test/run/7'
OTHER = 'https://example.test/run/9'


@pytest.fixture(autouse=True)
def context():
	gh_common.set_ctx(
		gh_common.Ctx(
			manager_repo='org/manager',
			executor_repo='org/executor',
			_pr_number='42',
			_head_ref=None,
		)
	)


@pytest.fixture
def posted(monkeypatch):
	calls = []
	monkeypatch.setattr(
		check,
		'post',
		lambda sha, state, description, target_url='': calls.append(
			(sha, state, description, target_url)
		),
	)
	return calls


def latest(monkeypatch, status: dict | None):
	monkeypatch.setattr(check, 'current', lambda _sha: status)


def test_push_without_full_tests_marks_not_run(monkeypatch, posted):
	latest(monkeypatch, None)
	assert check.open_status(SHA, full=False, run_url=URL)
	assert posted == [(SHA, 'pending', check.NOT_RUN, '')]


@pytest.mark.parametrize('state', ['pending', 'success', 'failure'])
def test_push_without_full_tests_keeps_an_existing_status(monkeypatch, posted, state):
	latest(monkeypatch, {'state': state, 'target_url': OTHER})
	assert not check.open_status(SHA, full=False, run_url=URL)
	assert posted == []


def test_full_run_takes_the_status(monkeypatch, posted):
	latest(monkeypatch, {'state': 'success', 'target_url': OTHER})
	assert check.open_status(SHA, full=True, run_url=URL)
	assert posted == [(SHA, 'pending', 'Running', URL)]


@pytest.mark.parametrize(
	'status',
	[None, {'target_url': None}, {'target_url': ''}, {'target_url': URL}],
	ids=['none', 'not-run-null', 'not-run-empty', 'own'],
)
@pytest.mark.parametrize(
	('result', 'state'),
	[('success', 'success'), ('failure', 'failure'), ('cancelled', 'error')],
)
def test_close_reports_over_own_or_not_run(monkeypatch, posted, status, result, state):
	latest(monkeypatch, status)
	assert check.close_status(SHA, run_url=URL, result=result)
	assert posted == [(SHA, state, result.capitalize(), URL)]


def test_close_leaves_a_newer_runs_status(monkeypatch, posted):
	latest(monkeypatch, {'state': 'pending', 'target_url': OTHER})
	assert not check.close_status(SHA, run_url=URL, result='cancelled')
	assert posted == []


def test_current_picks_the_newest_full_tests_status(monkeypatch):
	captured = {}

	def gh_manager(*args, **_kwargs):
		captured['args'] = args
		return '{"state": "pending", "target_url": null}\n'

	monkeypatch.setattr(gh_common, 'gh_manager', gh_manager)
	assert check.current(SHA) == {'state': 'pending', 'target_url': None}
	assert f'repos/org/manager/commits/{SHA}/statuses?per_page=100' in captured['args']
	monkeypatch.setattr(gh_common, 'gh_manager', lambda *_a, **_k: '')
	assert check.current(SHA) is None


def test_stale_dispatches_are_this_prs_older_heads():
	old = 'b' * 40
	runs = [
		{'databaseId': 1, 'displayTitle': 'GenVM full (manual, PR #42)', 'headSha': old},
		{'databaseId': 1, 'displayTitle': 'GenVM full (manual, PR #42)', 'headSha': old},
		{'databaseId': 2, 'displayTitle': 'GenVM full (manual, PR #42)', 'headSha': SHA},
		{'databaseId': 3, 'displayTitle': 'GenVM full (manual, PR #421)', 'headSha': old},
		{'databaseId': 4, 'displayTitle': 'GenVM full (manual, PR #4)', 'headSha': old},
	]
	assert check.stale_dispatches(runs, pr='42', sha=SHA) == [1]


RUN_URL = 'https://example.test/org/manager/actions/runs/7'


@pytest.fixture
def cli(monkeypatch, tmp_path, posted):
	output = tmp_path / 'output'
	output.touch()
	monkeypatch.setenv('GITHUB_RUN_ID', '7')
	monkeypatch.setenv('GITHUB_SERVER_URL', 'https://example.test')
	monkeypatch.setenv('GITHUB_EVENT_NAME', 'pull_request')
	monkeypatch.setenv('GITHUB_OUTPUT', str(output))
	monkeypatch.setenv('PR_NUMBER', '42')
	monkeypatch.setenv('MANAGER_REPO', 'org/manager')
	monkeypatch.setattr(check, 'cancel_stale_dispatches', lambda *_args: None)
	gates = []
	monkeypatch.setattr(
		check,
		'open_gate',
		lambda sha, **kwargs: gates.append(('open', sha, kwargs)) or 55,
	)
	monkeypatch.setattr(
		check,
		'close_gate',
		lambda gate, **kwargs: gates.append(('close', gate, kwargs)),
	)

	def run(*argv: str) -> int:
		parser = check.argparse.ArgumentParser()
		tool = check.FullTestsCheck()
		tool.add_to(parser)
		return tool.handler(parser.parse_args(['--sha', SHA, *argv]))

	return SimpleNamespace(run=run, gates=gates, output=output)


def test_full_open_starts_status_and_gate(monkeypatch, cli, posted):
	latest(monkeypatch, None)
	assert cli.run('open', '--full', 'true') == 0
	assert posted == [(SHA, 'pending', 'Running', RUN_URL)]
	assert cli.gates == [('open', SHA, {'run_id': '7', 'run_url': RUN_URL})]
	assert cli.output.read_text() == 'gate=55\n'


def test_pending_open_starts_no_gate(monkeypatch, cli, posted):
	latest(monkeypatch, None)
	assert cli.run('open', '--full', 'false') == 0
	assert posted == [(SHA, 'pending', check.NOT_RUN, '')]
	assert cli.gates == []
	assert cli.output.read_text() == ''


def test_open_survives_a_failed_cancel(monkeypatch, cli, posted):
	def broken(*_args):
		raise RuntimeError('API down')

	monkeypatch.setattr(check, 'cancel_stale_dispatches', broken)
	latest(monkeypatch, None)
	assert cli.run('open', '--full', 'true') == 0
	assert posted == [(SHA, 'pending', 'Running', RUN_URL)]


def test_close_completes_the_opened_gate(monkeypatch, cli, posted):
	latest(monkeypatch, {'target_url': RUN_URL})
	assert cli.run('close', '--result', 'failure', '--gate', '12') == 0
	assert cli.gates == [('close', 12, {'run_url': RUN_URL, 'result': 'failure'})]
	assert posted == [(SHA, 'failure', 'Failure', RUN_URL)]


def test_close_opens_a_missing_gate(monkeypatch, cli, posted):
	latest(monkeypatch, None)
	assert cli.run('close', '--result', 'cancelled') == 0
	assert [kind for kind, *_rest in cli.gates] == ['open', 'close']
	assert cli.gates[1][1] == 55


def test_close_reports_its_gate_even_when_a_newer_run_owns_the_status(
	monkeypatch, cli, posted
):
	latest(monkeypatch, {'target_url': OTHER})
	assert cli.run('close', '--result', 'success', '--gate', '12') == 0
	assert cli.gates == [('close', 12, {'run_url': RUN_URL, 'result': 'success'})]
	assert posted == []


def test_gate_shares_the_status_name(monkeypatch):
	calls = []
	monkeypatch.setattr(
		gh_common, 'gh_manager', lambda *args, **_kwargs: calls.append(args) or '3'
	)
	assert check.open_gate(SHA, run_id='7', run_url=URL) == 3
	assert 'name=full-tests' in calls[0]
	check.post(SHA, 'pending', 'Running')
	assert 'context=full-tests' in calls[1]

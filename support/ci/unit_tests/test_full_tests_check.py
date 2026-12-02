import json

import gh_common
import pytest
from tools import full_tests_check as check

SHA = 'a' * 40
URL = 'https://example.test/run/7'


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


def run(id: int, status: str, external_id: str | None = None) -> dict:
	return {'id': id, 'status': status, 'external_id': external_id}


@pytest.fixture
def api(monkeypatch):
	calls = []
	monkeypatch.setattr(
		check, 'create', lambda values: calls.append(('create', values)) or 99
	)
	monkeypatch.setattr(
		check, 'update', lambda id, values: calls.append(('update', id, values))
	)
	return calls


def test_check_runs_ignore_other_apps(monkeypatch):
	listed = [
		{**run(1, 'queued'), 'app': {'id': check.ACTIONS_APP}},
		{**run(2, 'completed'), 'app': {'id': 7}},
	]
	monkeypatch.setattr(
		gh_common,
		'gh_manager',
		lambda *_args, **_kwargs: '\n'.join(json.dumps(r) for r in listed),
	)
	assert [r['id'] for r in check.check_runs(SHA)] == [1]


def test_pending_push_opens_a_placeholder(monkeypatch, api):
	monkeypatch.setattr(check, 'check_runs', lambda _sha: [])
	assert check.open_check(SHA, full=False, run_id='7', run_url=URL) == 99
	assert api == [('create', {'head_sha': SHA, **check.PENDING})]


@pytest.mark.parametrize('status', ['queued', 'in_progress', 'completed'])
def test_pending_push_keeps_an_existing_check_run(monkeypatch, api, status):
	monkeypatch.setattr(check, 'check_runs', lambda _sha: [run(5, status, '3')])
	assert check.open_check(SHA, full=False, run_id='7', run_url=URL) is None
	assert api == []


def test_full_run_opens_its_own_beside_others(monkeypatch, api):
	monkeypatch.setattr(
		check, 'check_runs', lambda _sha: [run(4, 'queued'), run(6, 'in_progress', '3')]
	)
	assert check.open_check(SHA, full=True, run_id='7', run_url=URL) == 99
	[(kind, values)] = api
	assert (kind, values['head_sha'], values['status'], values['external_id']) == (
		'create',
		SHA,
		'in_progress',
		'7',
	)


def test_close_completes_own_run_and_placeholders_only(monkeypatch, api):
	runs = [
		run(4, 'queued'),
		run(5, 'in_progress', '7'),
		# another run's, finished or not
		run(6, 'in_progress', '9'),
		run(3, 'completed'),
	]
	monkeypatch.setattr(check, 'check_runs', lambda _sha: runs)
	closed = check.close_check(SHA, 5, run_id='7', run_url=URL, result='failure')
	assert closed == [5, 4]
	assert [(id, values['conclusion']) for _kind, id, values in api] == [
		(5, 'failure'),
		(4, 'failure'),
	]


def test_close_without_an_opened_run_reports_anyway(monkeypatch, api):
	monkeypatch.setattr(check, 'check_runs', lambda _sha: [run(99, 'in_progress', '7')])
	assert check.close_check(SHA, None, run_id='7', run_url=URL, result='success') == [99]
	assert [call[0] for call in api] == ['create', 'update']
	assert api[1][2]['conclusion'] == 'success'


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


def test_open_survives_a_failed_cancel(monkeypatch, api, tmp_path):
	output = tmp_path / 'output'
	monkeypatch.setenv('GITHUB_RUN_ID', '7')
	monkeypatch.setenv('GITHUB_SERVER_URL', 'https://example.test')
	monkeypatch.setenv('GITHUB_EVENT_NAME', 'pull_request')
	monkeypatch.setenv('PR_NUMBER', '42')
	monkeypatch.setenv('GITHUB_OUTPUT', str(output))

	def broken(*_args):
		raise RuntimeError('API down')

	monkeypatch.setattr(check, 'cancel_stale_dispatches', broken)
	parser = check.argparse.ArgumentParser()
	tool = check.FullTestsCheck()
	tool.add_to(parser)
	assert tool.handler(parser.parse_args(['--sha', SHA, 'open', '--full', 'true'])) == 0
	assert output.read_text() == 'check_run=99\n'

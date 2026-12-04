import subprocess

import pytest

import gh_common
from tools import pr_branches, rebase_watch


def _r(returncode, stdout='', stderr=''):
	return subprocess.CompletedProcess(['gh'], returncode, stdout, stderr)


@pytest.mark.parametrize(
	'stderr',
	[
		'unexpected end of JSON input',
		'gh: Server Error (HTTP 500)',
		'gh: Bad Gateway (HTTP 502)',
		'HTTP 503: Service Unavailable (https://api.github.com/x)',
		'gh: API rate limit exceeded for user ID 1. (HTTP 403)',
		'Get "https://api.github.com/x": read tcp 1.2.3.4:5->6.7.8.9:443: connection reset by peer',
		'Post "https://api.github.com/x": unexpected EOF',
		'Get "https://api.github.com/x": context deadline exceeded',
		# non-JSON (HTML) 5xx body from GitHub's edge
		'gh: HTTP 502',
		'error connecting to api.github.com',
		'Get "https://api.github.com/x": http2: server sent GOAWAY and closed the connection',
	],
)
def test_transient(stderr):
	assert gh_common._is_transient(_r(1, stderr=stderr + '\n'))


@pytest.mark.parametrize(
	'stderr',
	[
		'gh: Validation Failed (HTTP 422)',
		'gh: Not Found (HTTP 404)',
		'a pull request for branch "x" already exists; see timeout docs',
		'thereof: configured eof marker',
		'',
	],
)
def test_terminal(stderr):
	assert not gh_common._is_transient(_r(1, stderr=stderr))


def test_stdout_and_zero_exit_never_transient():
	assert not gh_common._is_transient(_r(1, stdout='unexpected end of JSON input'))
	assert not gh_common._is_transient(_r(0, stderr='gh: Server Error (HTTP 500)'))


def _fake_gh(calls, responses):
	def fake(*args, **kwargs):
		calls.append((args, kwargs))
		return responses.pop(0)

	return fake


def test_force_push_head_create_422_with_matching_sha(monkeypatch):
	sha = 'a' * 40
	calls = []
	responses = [
		_r(1, stderr='gh: Not Found (HTTP 404)'),
		_r(1, stderr='gh: Reference already exists (HTTP 422)'),
		_r(0, stdout=sha + '\n'),
	]
	monkeypatch.setattr(pr_branches.pr_branches_info, 'gh', _fake_gh(calls, responses))
	assert pr_branches.force_push_head('o/r', 'b', sha, None) == 'created'
	# the force-update PATCH is idempotent, so it keeps the transient retry
	assert calls[0][1].get('retry', True) is True
	assert calls[1][1]['retry'] is False


def test_force_push_head_create_fails_when_sha_differs(monkeypatch):
	calls = []
	responses = [
		_r(1, stderr='nf'),
		_r(1, stderr='exists'),
		_r(0, stdout='b' * 40 + '\n'),
	]
	monkeypatch.setattr(pr_branches.pr_branches_info, 'gh', _fake_gh(calls, responses))
	with pytest.raises(SystemExit):
		pr_branches.force_push_head('o/r', 'b', 'a' * 40, None)


@pytest.mark.parametrize(('check_id', 'retry'), [(None, False), (7, True)])
def test_rebase_watch_retries_only_the_check_run_update(monkeypatch, check_id, retry):
	calls = []
	monkeypatch.setattr(rebase_watch, 'existing_check_id', lambda _sha: check_id)
	monkeypatch.setattr(rebase_watch, 'repo', lambda: 'o/r')
	monkeypatch.setattr(rebase_watch.gh_common, 'manager_token', lambda: None)
	monkeypatch.setattr(rebase_watch.gh_common, 'gh', _fake_gh(calls, [_r(0)]))
	rebase_watch.post_check('a' * 40, 'v0.6-dev', 0)
	assert calls[0][1].get('retry', True) is retry

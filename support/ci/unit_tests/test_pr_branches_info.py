import pytest

import pr_branches_info as info


@pytest.mark.parametrize('available', [False, True])
def test_new_executor_line_requires_remote_commit(monkeypatch, available):
	sha = 'a' * 40

	def submodule_sha(_repo, _path, ref, _token):
		return None if ref in ('manager-base', 'manager-fork') else sha

	monkeypatch.setattr(info, 'submodule_sha', submodule_sha)
	monkeypatch.setattr(info, 'commit_exists', lambda *_args: available)
	monkeypatch.setattr(info, 'existing_pr', lambda *_args: None)

	result = info.executor_info(
		'v0.4',
		'org/manager',
		'manager-base',
		'manager-fork',
		'manager-head',
		'feature',
		'org/executor',
		'manager-token',
		'executor-token',
	)

	assert result.base_sha is None
	assert result.head_sha == sha
	assert result.synced is available


def _executor_info(monkeypatch, gitlinks, compared=None):
	monkeypatch.setattr(info, 'submodule_sha', lambda _r, _p, ref, _t: gitlinks[ref])
	monkeypatch.setattr(info, 'compare', lambda *_args, **_kw: compared)
	monkeypatch.setattr(info, 'existing_pr', lambda *_args: None)
	return info.executor_info(
		'v0.4',
		'org/manager',
		'manager-base',
		'manager-fork',
		'manager-head',
		'feature',
		'org/executor',
		'manager-token',
		'executor-token',
	)


def test_line_untouched_by_a_behind_manager_is_not_moved(monkeypatch):
	result = _executor_info(
		monkeypatch,
		{'manager-base': 'b' * 40, 'manager-fork': 'a' * 40, 'manager-head': 'a' * 40},
	)

	assert not result.moved
	assert result.rebased
	assert result.synced


def test_line_moved_by_the_pr_must_contain_the_base_tip(monkeypatch):
	result = _executor_info(
		monkeypatch,
		{'manager-base': 'b' * 40, 'manager-fork': 'a' * 40, 'manager-head': 'c' * 40},
		compared=('b' * 40, 'a' * 40, 1, 1),
	)

	assert result.moved
	assert not result.rebased
	assert result.synced

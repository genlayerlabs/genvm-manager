import base64
import email.message
import hashlib
import importlib.util
import json
import shutil
import types
import urllib.error
import urllib.request
from pathlib import Path

import ci_lib
import pytest

SCRIPT = ci_lib.ROOT_DIR / 'support' / 'runner-script.py'

BUCKET = 'bkt'
ORIGINAL = 'https://example.com/a.tar'
PUBLIC = f'https://storage.googleapis.com/{BUCKET}/a.tar'

GOOD = b'good'
BAD = b'bad'


class _Resp:
	def __init__(self, data: bytes):
		self._data = data

	def __enter__(self):
		return self

	def __exit__(self, *exc):
		return False

	def read(self):
		return self._data


def _load(tmp_path: Path, *, listed: bool):
	# the script locates the dependency list relative to itself, so run a copy
	(tmp_path / 'support').mkdir()
	(tmp_path / 'libs' / 'deps').mkdir(parents=True)
	copy = tmp_path / 'support' / 'runner-script.py'
	shutil.copy(SCRIPT, copy)
	deps_file = tmp_path / 'libs' / 'deps' / 'dependency-urls.json'
	deps_file.write_text(
		json.dumps(
			[
				{
					'name': 'a',
					'original_url': ORIGINAL,
					'alternative_urls': [PUBLIC] if listed else [],
				}
			]
		)
	)

	spec = importlib.util.spec_from_file_location('runner_script_under_test', copy)
	assert spec is not None
	assert spec.loader is not None
	mod = importlib.util.module_from_spec(spec)
	spec.loader.exec_module(mod)
	return mod, deps_file


def _run(
	tmp_path,
	monkeypatch,
	capsys,
	*,
	repair: bool,
	dry_run: bool = False,
	listed: bool = True,
	mirror: bytes | int = GOOD,
	upstream: bytes = GOOD,
	served_after_upload: bool = True,
	pin_check=lambda dep, filename, data: data == GOOD,
):
	"""
	`mirror` is the object's bytes, or the HTTP status GCS answers with
	"""
	mod, deps_file = _load(tmp_path, listed=listed)
	requests: list[urllib.request.Request] = []
	state = {'mirror': mirror}

	def fake_urlopen(req):
		requests.append(req)
		if req.get_method() == 'POST':
			state['mirror'] = req.data if served_after_upload else 403
			return _Resp(b'{}')
		if req.full_url == ORIGINAL:
			return _Resp(upstream)
		assert req.full_url == PUBLIC
		if isinstance(state['mirror'], int):
			raise urllib.error.HTTPError(
				PUBLIC, state['mirror'], 'err', email.message.Message(), None
			)
		return _Resp(state['mirror'])

	monkeypatch.setattr(mod, 'run_subprocess_get_stdout', lambda *a, **k: 'tok')
	monkeypatch.setattr(mod.urllib.request, 'urlopen', fake_urlopen)
	monkeypatch.setattr(mod, '_matches_pin', pin_check)
	args = types.SimpleNamespace(
		bucket=BUCKET,
		upload_template='{filename}',
		dry_run=dry_run,
		repair=repair,
		user_agent='test',
	)
	exit_code = 0
	try:
		mod.run_mirror_to_gcs(args)
	except SystemExit as e:
		exit_code = e.code
	captured = capsys.readouterr()
	return types.SimpleNamespace(
		out=captured.out,
		err=captured.err,
		exit_code=exit_code,
		urls=json.loads(deps_file.read_text())[0]['alternative_urls'],
		fetched=[r.full_url for r in requests if r.get_method() == 'GET'],
		uploads=[r for r in requests if r.get_method() == 'POST'],
		probed=[r.full_url for r in requests if r.get_method() == 'HEAD'],
	)


def test_listed_dep_is_skipped_without_repair(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=False, mirror=BAD)
	assert r.fetched == []
	assert r.uploads == []
	assert r.urls == [PUBLIC]


def test_repair_keeps_mirror_matching_pin(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=True)
	assert 'mirror of a matches its pin' in r.out
	assert r.fetched == [PUBLIC]
	assert r.uploads == []
	assert r.exit_code == 0


@pytest.mark.parametrize(
	('mirror', 'state'), [(BAD, 'stale'), (403, 'unreadable'), (404, 'unreadable')]
)
def test_repair_reuploads_broken_mirror(tmp_path, monkeypatch, capsys, mirror, state):
	r = _run(tmp_path, monkeypatch, capsys, repair=True, mirror=mirror)
	assert f'mirror of a is {state}' in r.err
	assert r.fetched == [PUBLIC, ORIGINAL]
	[upload] = r.uploads
	assert upload.data == GOOD
	assert 'name=a.tar' in upload.full_url
	assert upload.get_header('Authorization') == 'Bearer tok'
	assert r.probed == [PUBLIC]
	assert r.urls == [PUBLIC]
	assert r.exit_code == 0


def test_repair_fails_on_unexpected_mirror_error(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=True, mirror=500)
	assert 'failed to check mirror of a' in r.err
	assert r.uploads == []
	assert r.exit_code == 1


def test_repair_dry_run_reports_without_uploading(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=True, dry_run=True, mirror=BAD)
	assert 'dry-run: would mirror a' in r.out
	assert r.fetched == [PUBLIC]
	assert r.uploads == []


def test_repair_refuses_upstream_not_matching_pin(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=True, mirror=BAD, upstream=BAD)
	assert f'{ORIGINAL} does not match the pin of a' in r.err
	assert r.uploads == []
	assert r.exit_code == 1


def test_new_dep_is_mirrored_once(tmp_path, monkeypatch, capsys):
	r = _run(tmp_path, monkeypatch, capsys, repair=False, listed=False)
	assert r.fetched == [ORIGINAL]
	assert len(r.uploads) == 1
	assert r.urls == [PUBLIC]


def test_new_dep_with_upstream_not_matching_pin_is_not_mirrored(
	tmp_path, monkeypatch, capsys
):
	r = _run(tmp_path, monkeypatch, capsys, repair=False, listed=False, upstream=BAD)
	assert r.uploads == []
	assert r.urls == []
	assert r.exit_code == 1


def test_upload_the_bucket_does_not_serve_fails(tmp_path, monkeypatch, capsys):
	r = _run(
		tmp_path, monkeypatch, capsys, repair=False, listed=False, served_after_upload=False
	)
	assert len(r.uploads) == 1
	assert 'failed to mirror a' in r.err
	assert r.urls == []
	assert r.exit_code == 1


def _broken_pin_check(dep, filename, data):
	raise RuntimeError('nix is gone')


@pytest.mark.parametrize('listed', [True, False])
def test_pin_check_error_fails_without_uploading(tmp_path, monkeypatch, capsys, listed):
	r = _run(
		tmp_path,
		monkeypatch,
		capsys,
		repair=True,
		listed=listed,
		pin_check=_broken_pin_check,
	)
	assert 'nix is gone' in r.err
	assert r.uploads == []
	assert r.exit_code == 1


@pytest.mark.skipif(shutil.which('nix') is None, reason='needs nix')
def test_pin_check_with_nix():
	# unlike the copies above, it needs flake.lock and fetch-dep.nix beside it
	spec = importlib.util.spec_from_file_location('runner_script_real', SCRIPT)
	assert spec is not None
	assert spec.loader is not None
	mod = importlib.util.module_from_spec(spec)
	spec.loader.exec_module(mod)

	data = b'pinned\n'
	dep = {
		'name': 'pin-check-test',
		'fetcher': 'fetchurl',
		'hash': 'sha256-' + base64.b64encode(hashlib.sha256(data).digest()).decode(),
		'original_url': ORIGINAL,
		'alternative_urls': [],
	}
	assert mod._matches_pin(dep, 'a.txt', data)
	assert not mod._matches_pin(dep, 'a b%20.txt', b'tampered\n')

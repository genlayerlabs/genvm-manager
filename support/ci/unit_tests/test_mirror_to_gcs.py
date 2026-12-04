import importlib.util
import json
import shutil
import types
import urllib.request
from pathlib import Path

import ci_lib

SCRIPT = ci_lib.ROOT_DIR / 'support' / 'runner-script.py'

BUCKET = 'bkt'
ORIGINAL = 'https://example.com/a.tar'
PUBLIC = f'https://storage.googleapis.com/{BUCKET}/a.tar'


class _Resp:
	def __enter__(self):
		return self

	def __exit__(self, *exc):
		return False

	def read(self):
		return b'payload'


def _load(tmp_path: Path):
	# the script locates the dependency list relative to itself, so run a copy
	(tmp_path / 'support').mkdir()
	(tmp_path / 'libs' / 'deps').mkdir(parents=True)
	copy = tmp_path / 'support' / 'runner-script.py'
	shutil.copy(SCRIPT, copy)
	deps_file = tmp_path / 'libs' / 'deps' / 'dependency-urls.json'
	deps_file.write_text(
		json.dumps([{'name': 'a', 'original_url': ORIGINAL, 'alternative_urls': [PUBLIC]}])
	)

	spec = importlib.util.spec_from_file_location('runner_script_under_test', copy)
	assert spec is not None
	assert spec.loader is not None
	mod = importlib.util.module_from_spec(spec)
	spec.loader.exec_module(mod)
	return mod, deps_file


def _args(*, force: bool, dry_run: bool):
	return types.SimpleNamespace(
		bucket=BUCKET,
		upload_template='{filename}',
		dry_run=dry_run,
		force=force,
		user_agent='test',
	)


def _run(tmp_path, monkeypatch, capsys, *, force, dry_run=True):
	mod, deps_file = _load(tmp_path)
	requests: list[urllib.request.Request] = []

	def fake_urlopen(req):
		requests.append(req)
		return _Resp()

	monkeypatch.setattr(mod, 'run_subprocess_get_stdout', lambda *a, **k: 'tok')
	monkeypatch.setattr(mod.urllib.request, 'urlopen', fake_urlopen)
	mod.run_mirror_to_gcs(_args(force=force, dry_run=dry_run))
	return capsys.readouterr().out, json.loads(deps_file.read_text()), requests


def test_already_mirrored_dep_is_skipped_without_force(tmp_path, monkeypatch, capsys):
	out, deps, requests = _run(tmp_path, monkeypatch, capsys, force=False)
	assert 'would mirror' not in out
	assert requests == []
	assert deps[0]['alternative_urls'] == [PUBLIC]


def test_force_reports_already_mirrored_dep_in_dry_run(tmp_path, monkeypatch, capsys):
	out, deps, requests = _run(tmp_path, monkeypatch, capsys, force=True)
	assert 'dry-run: would mirror a' in out
	assert requests == []
	assert deps[0]['alternative_urls'] == [PUBLIC]


def test_no_force_does_not_upload(tmp_path, monkeypatch, capsys):
	_, deps, requests = _run(tmp_path, monkeypatch, capsys, force=False, dry_run=False)
	assert requests == []
	assert deps[0]['alternative_urls'] == [PUBLIC]


def test_force_uploads_and_keeps_single_manifest_url(tmp_path, monkeypatch, capsys):
	_, deps, requests = _run(tmp_path, monkeypatch, capsys, force=True, dry_run=False)
	assert [r.full_url for r in requests][0] == ORIGINAL
	upload = requests[1]
	assert upload.get_method() == 'POST'
	assert upload.data == b'payload'
	assert 'name=a.tar' in upload.full_url
	assert upload.get_header('Authorization') == 'Bearer tok'
	assert len(requests) == 2
	assert deps[0]['alternative_urls'] == [PUBLIC]

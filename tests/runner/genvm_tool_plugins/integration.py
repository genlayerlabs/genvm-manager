"""
Integration test plugin for genvm-tool test.

This plugin collects and runs integration tests from .jsonnet files in tests/integration/.
It uses the same MockHost/base_host infrastructure as the old runner.
"""

import base64
import contextlib
import difflib
import gzip
import hashlib
import itertools
import json
import os
import pickle
import re
import shutil
import sqlite3
import sys
import threading
import time
import typing
from dataclasses import dataclass
from pathlib import Path

import genvm_tool.gvm32
import genvm_tool.io as gvm_io
import genvm_tool.tests
import genvm_tool_plugins.runners as runners
import gvm_extra.case_inputs as case_inputs
import gvm_extra.wat2wasm as wat2wasm
import origin.base_host as base_host
import origin.calldata as gvm_calldata
import origin.fees as fees
import origin.host_fns as host_fns
import origin.log_asserts as log_asserts
import origin.logger as origin_logger
import origin.public_abi as public_abi
from genvm_tool.tests.exec.command import Command, RunMode
from gvm_extra.mock_host import MockHost as MockHost
from gvm_extra.mock_host import MockStorage as MockStorage
from origin.calldata import Address
from origin.leader_public_data import LeaderPublicData

if typing.TYPE_CHECKING:
	import _jsonnet

# Get the local context
local_ctx = genvm_tool.tests.stage.configuration.current_context()

# Load build info
build_info = json.loads(
	local_ctx.shared.root_dir.joinpath('build', 'info.json').read_text()
)

BUILD_DIR = Path(build_info['build_dir'])

local_ctx.run_parser.add_argument(
	'--ignore-hash',
	action='store_true',
	default=False,
	help='Skip the committed .hash golden sidecars (no comparison, no creation). Leader-vs-validator/sync comparison still runs.',
)


def _is_ignore_hash_enabled() -> bool:
	return '--ignore-hash' in sys.argv


# Integration cases live per-version in each executor checkout
# (executors/<line>.x/tests/integration). `integration_test` iterates the active
# version lines from .genvm-monorepo-root and runs each line's suite against that
# line's own executor (see `integration_test_single_executor`, which resolves the
# line's cases dir and reroute target). The harness itself (templates, runner) is
# version-independent and lives in the manager root.
TEMPLATES_DIR = local_ctx.shared.root_dir.joinpath('tests', 'templates')


# Default environment for tests
default_env = {
	k: v
	for k, v in os.environ.items()
	if genvm_tool.tests.util.environ.DEFAULT_FILTER(k, v)
}


def _normalize_message_fee_allocation(
	allocation: fees.MessageAllocationNode,
) -> fees.MessageAllocationNode:
	allocation = allocation.copy()
	raw_allocation = typing.cast(dict[str, typing.Any], allocation)
	external_params = raw_allocation['fee_params'].get('External')
	if external_params is not None and isinstance(external_params['max_gas_price'], str):
		external_params = external_params.copy()
		external_params['max_gas_price'] = int(external_params['max_gas_price'])
		raw_allocation['fee_params'] = {'External': external_params}
	if isinstance(allocation['recipient'], str):
		allocation['recipient'] = Address(allocation['recipient'])
	if isinstance(allocation['subtree'], list):
		allocation['subtree'] = bytes(allocation['subtree'])
	return allocation


# `prepare` scripts run `cargo build`; the host `rustc` used for build
# scripts/proc-macros needs libz etc. on LD_LIBRARY_PATH. Fold in
# CARGO_LD_LIBRARY_PATH the same way cargo.py does for its own commands.
_cargo_ld_library_path = os.environ.get('CARGO_LD_LIBRARY_PATH', None)
_base_ld_library_path = default_env.get('LD_LIBRARY_PATH', None)
_new_ld_library_path = ':'.join(
	filter(None, [_cargo_ld_library_path, _base_ld_library_path])
)
if _new_ld_library_path:
	default_env['LD_LIBRARY_PATH'] = _new_ld_library_path

# After the split, build artifacts live in the manager (umbrella) root, while
# rust-contract `prepare` scripts live in the executor checkout (a submodule)
# and can no longer reach build/info.json via a relative parents[] walk. Hand
# them the absolute location explicitly.
default_env['GENVM_BUILD_INFO'] = str(
	local_ctx.shared.root_dir.joinpath('build', 'info.json')
)


class _SavedLog(typing.TypedDict):
	level: str
	msg: str
	kwargs: dict


_SHORT_TEXT_LIMIT = 2000
_SHORT_LIST_LIMIT = 12
_NOISY_CONTEXT_KEYS = frozenset(
	{
		'exp',
		'got',
		'genvm_log',
		'log',
		'logs',
		'semantics',
		'stderr',
		'stdout',
	}
)


def _shorten_text(value: str, limit: int = _SHORT_TEXT_LIMIT) -> str:
	if len(value) <= limit:
		return value
	omitted = len(value) - limit
	return f'<truncated {omitted} chars>\n{value[-limit:]}'


def _shorten_value(value: typing.Any) -> typing.Any:
	if isinstance(value, str):
		return _shorten_text(value)
	if isinstance(value, bytes):
		if len(value) <= _SHORT_TEXT_LIMIT:
			return value
		return value[:_SHORT_TEXT_LIMIT] + b'<truncated>'
	if isinstance(value, BaseException):
		return {
			'type': value.__class__.__name__,
			'message': str(value),
		}
	if isinstance(value, list):
		if len(value) <= _SHORT_LIST_LIMIT:
			return value
		return [
			*value[:_SHORT_LIST_LIMIT],
			f'<truncated {len(value) - _SHORT_LIST_LIMIT} items>',
		]
	return value


def _short_failure_context(
	context: dict[str, typing.Any], artifacts_dir: Path | None = None, *, ci: bool
) -> dict[str, typing.Any]:
	if ci:
		return context

	short = {
		k: _shorten_value(v) for k, v in context.items() if k not in _NOISY_CONTEXT_KEYS
	}
	for key in ('stderr', 'stdout'):
		if key in context and context[key]:
			short[f'{key}_tail'] = _shorten_value(context[key])
	if 'logs' in context:
		short['log_count'] = len(context['logs'])
	if 'genvm_log' in context:
		short['genvm_log_count'] = len(context['genvm_log'])
	if artifacts_dir is not None:
		short['artifacts_dir'] = str(artifacts_dir)
	short['hint'] = 'run with --ci for full inline failure context'
	return short


def _emit_ci_error_annotation(jsonnet_path: Path, reason: str) -> None:
	"""Write a GitHub Actions error annotation directly to stdout."""
	# GitHub Actions command parsing uses percent-encoded newlines and carriage
	# returns inside the annotation body.
	reason = reason.replace('%', '%25').replace('\r', '%0D').replace('\n', '%0A')
	sys.stdout.write(f'::error file={jsonnet_path}::Test failed {reason}\n')
	sys.stdout.flush()


class _FormatterLoggerAdapter(origin_logger.Logger):
	"""Adapts genvm_tool.formatter.Formatter to base_host.Logger interface."""

	saved_logs: list[_SavedLog]

	def __init__(self, formatter: genvm_tool.tests.Formatter):
		self._formatter = formatter

		self.saved_logs = []

	def log(self, level: str, msg: str, **kwargs) -> None:
		fmt_level = genvm_tool.tests.Formatter.Level.from_str(level)
		self._formatter.log(fmt_level, msg, **kwargs)
		self.saved_logs.append(
			{
				'level': level,
				'msg': msg,
				'kwargs': kwargs,
			}
		)


def _unfold_conf(x: typing.Any, vars: dict[str, str]) -> typing.Any:
	"""Recursively substitute variables in configuration."""
	if isinstance(x, str):
		return re.sub(r'\$\{[a-zA-Z0-9\-_]+\}', lambda m: vars[m.group()[2:-1]], x)
	if isinstance(x, list):
		return [_unfold_conf(item, vars) for item in x]
	if isinstance(x, dict):
		return {k: _unfold_conf(v, vars) for k, v in x.items()}
	return x


def _routing_payload(route: int | str) -> bytes:
	"""
	Where a host places a callee: a major, or a version naming a line.

	A major is resolved by the manifest's rules, which cannot separate the live
	lines while every one of them is semver major 0 — a version string is what
	names one of those.
	"""
	if isinstance(route, str):
		return gvm_calldata.encode({'kind': 'version', 'version': route})
	return gvm_calldata.encode({'kind': 'major', 'major': route})


def _flatten_tree(
	entries: list[dict],
) -> list[tuple[str, str | None, dict]]:
	"""
	DFS-traverse the step tree and return (tree_path, depends_on_tree_path, step_conf) tuples.

	The depends_on field is computed in the jsonnet template (util.jsonnet expandModes).
	A null depends_on means the step depends on /prepare.
	"""
	result: list[tuple[str, str | None, dict]] = []
	for entry in entries:
		step_conf = {k: v for k, v in entry.items() if k != 'next'}
		tree_path = step_conf['tree_path']
		depends_on = step_conf.get('depends_on')

		result.append((tree_path, depends_on, step_conf))
		if 'next' in entry:
			result.extend(_flatten_tree(entry['next']))
	return result


_TOP_LEVEL_METADATA_KEYS = frozenset({'entry', 'tags', 'debug_mode', 'cranelift_only'})

# A line that opts in runs each non-python case once per backend; the first is
# the reference the others' hashes are compared against.
_RUNTIME_COMPILERS = ('cranelift', 'winch')
# Logged once per VM whose contract ships its own wasm, with the backend it got
_WASM_BACKEND_MESSAGE = 'wasm backend'

# Ordered as in `genvm_common::DebugMode`; each level adds to the previous one.
# `unsafe` is what every case has always run with: contracts name their runner
# as `py-genlayer:test`, and that alias only resolves from `unsafe` up.
_DEBUG_MODES = typing.get_args(base_host.DebugMode)
_DEBUG_MODE_DEFAULT: base_host.DebugMode = 'unsafe'
_PHASE_TAG_BY_MODE = {
	'l': 'phase-leader',
	'v': 'phase-validator',
	's': 'phase-sync',
}


@dataclass
class IntegrationPrepareCase(genvm_tool.tests.test.Case):
	"""Test case for the preparation/setup phase of an integration test."""

	description: genvm_tool.tests.test.Description
	jsonnet_path: Path
	top_level_conf: dict
	tmp_dir: Path
	ci: bool

	hidden: bool = True

	async def into_steps(self) -> list[genvm_tool.tests.exec.step.Step]:
		return [IntegrationSetupStep(self)]


@dataclass
class IntegrationSingleCase(genvm_tool.tests.test.Case):
	"""Test case for a single step of an integration test."""

	description: genvm_tool.tests.test.Description
	jsonnet_path: Path
	cases_dir: Path
	executor_major: int
	reroute_to: str
	manager_service: genvm_tool.tests.stage.collection.Service
	tree_path: str
	parent_tree_path: str | None
	single_conf: dict
	total_steps: int
	tmp_dir: Path
	max_attempts: int
	debug_mode: base_host.DebugMode = _DEBUG_MODE_DEFAULT
	save_hashes: bool = True
	is_benchmark: bool = False
	ci: bool = False
	# Forced `runtime_compiler`; `tmp_dir` then holds one subdirectory per value
	runtime_compiler: str | None = None
	cranelift_only: str | None = None

	async def into_steps(self) -> list[genvm_tool.tests.exec.step.Step]:
		step = IntegrationSingleStep(self)
		if self.is_benchmark:
			steps: list[genvm_tool.tests.exec.step.Step] = []
			for i in range(10):
				steps.append(CheckInterruptedStep())
				steps.append(genvm_tool.tests.test.BenchMeasureStep())
				steps.append(step)
			steps.append(
				genvm_tool.tests.test.BenchCollectStep(
					local_ctx.shared.printer, test_name=self.description.name
				)
			)
			return steps
		return [step]


class CheckInterruptedStep(genvm_tool.tests.exec.step.Python):
	def to_str(self):
		return '<check interrupted>'

	async def run(self, previous_results: list[typing.Any]):
		if local_ctx.shared.is_interrupted:
			raise genvm_tool.tests.test.FinishedEarlyException(
				genvm_tool.tests.test.Result(
					passed=False,
					context={'reason': 'interrupted'},
					elapsed_seconds=0,
				)
			)


class IntegrationSkipStep(genvm_tool.tests.exec.step.Python):
	"""Returns a skipped result for tests with .skip file."""

	def __init__(self, test_name: str):
		self._test_name = test_name

	def to_str(self) -> str:
		return f'<skip: {self._test_name}>'

	async def run(
		self, previous_results: list[typing.Any]
	) -> genvm_tool.tests.test.Result:
		local_ctx.shared.logger.warning(
			'Test skipped',
			test_name=self._test_name,
		)
		return genvm_tool.tests.test.Result(
			passed=True,
			context={'skipped': True},
			elapsed_seconds=0,
		)


class IntegrationSetupStep(genvm_tool.tests.exec.step.Python):
	"""Sets up the test environment: temp dir, prepare script, base storage."""

	def __init__(self, case: IntegrationPrepareCase):
		self._case = case

	def to_str(self) -> str:
		return f'<setup: {self._case.jsonnet_path.name}>'

	async def run(
		self, previous_results: list[typing.Any]
	) -> genvm_tool.tests.test.Result:
		tmp_dir = self._case.tmp_dir
		top_level_conf = self._case.top_level_conf

		# Set up temp directory. tmp_dir is this test's per-test log root, so we
		# clear stale step artifacts but keep this prepare step's own (open) log
		# directory; per-step dirs are (re)created when each step runs.
		keep = local_ctx.shared.case_dir_for(self._case.description.name)
		if tmp_dir.exists():
			for child in tmp_dir.iterdir():
				if child == keep:
					continue
				if child.is_dir():
					shutil.rmtree(child, ignore_errors=True)
				else:
					child.unlink(missing_ok=True)
		tmp_dir.mkdir(exist_ok=True, parents=True)

		# Run preparation if needed
		if 'prepare' in top_level_conf:
			cmd = Command(
				args=[sys.executable, top_level_conf['prepare']],
				cwd=self._case.jsonnet_path.parent,
				env=default_env,
			)
			result = await cmd.run(local_ctx.shared, mode=RunMode.SILENT)
			if result.exit_code != 0:
				context = _short_failure_context(
					{
						'reason': 'prepare script failed',
						'exit_code': result.exit_code,
						'stdout': result.stdout,
						'stderr': result.stderr,
						'log': result.stderr,
					},
					tmp_dir,
					ci=self._case.ci,
				)
				if self._case.ci:
					_emit_ci_error_annotation(
						self._case.jsonnet_path,
						str(context.get('reason', 'prepare script failed')),
					)
				raise genvm_tool.tests.test.FinishedEarlyException(
					result=genvm_tool.tests.test.Result(
						passed=False,
						context=context,
						elapsed_seconds=0,
					)
				)

		# Set up base storage
		base_mock_storage = MockStorage()
		if storage_json := top_level_conf.get('storage_json'):
			storage_b64 = json.loads(await gvm_io.read_file_text(Path(storage_json)))
			base_mock_storage.load(
				{
					Address(a): {base64.b64decode(k): base64.b64decode(v) for k, v in kv.items()}
					for a, kv in storage_b64.items()
				}
			)

		empty_storage = tmp_dir.joinpath('empty-storage.pickle')
		await gvm_io.write_file_bytes(empty_storage, pickle.dumps(base_mock_storage))

		return genvm_tool.tests.test.Result(
			passed=True,
			context={},
			elapsed_seconds=0,
		)


FAKE_TX_ID = '0x' + '00' * 32
FAKE_NODE_ADDRESS = '0xE840F4456F4cD28C4f54d0F8AfA2C0DBf43e4d29'
FAKE_NODE_PRIVATE_KEY = (
	'81bd0b16ba7f9a06ca3e0e54796018b4792dbc406a93421bb8789af2dd139809'
)
FAKE_NODE_PUBLIC_KEY = '6478c39d71a8e469a2dfc5f467ab48e449012308228ab81aa2341107ea7bb3324ab8d4169d49f4705a35b7271475f6d81e210aa2ff35fea4d74d83d25ec6599c'
SIGNER_URL = 'https://test-server.genlayer.com/genvm/sign'


def _is_timeout(res: base_host.RunHostAndProgramRes) -> bool:
	return (
		res.result_kind == host_fns.ResultCode.VM_ERROR and res.result_data == 'timeout'
	)


def _get_diffs[T](exp: T, got: T, dump: typing.Callable[[T], str]) -> dict | None:
	if exp == got:
		return None
	exp_txt = dump(exp)
	got_txt = dump(got)
	diff = difflib.unified_diff(
		exp_txt.splitlines(keepends=False),
		got_txt.splitlines(keepends=False),
	)

	return {
		'exp': exp,
		'got': got,
		'diff': '\n'.join(itertools.islice(diff, 5)),
	}


class Context(base_host.Context):
	logger: base_host.Logger

	def __init__(self, logger: base_host.Logger):
		self.logger = logger

	def on_genvm_success(self): ...
	def on_genvm_failure(self): ...

	def add_stat(self, key: str, value: typing.Any):
		self.logger.debug('stat', key=key, val=value)

	def get_manager_connect_timeout(self) -> float | None:
		return 5.0


class IntegrationSingleStep(genvm_tool.tests.exec.step.Python):
	"""Executes a single step of an integration test."""

	def __init__(self, case: IntegrationSingleCase):
		self._test_case = case
		self._tree_path = case.tree_path
		self._parent_tree_path = case.parent_tree_path
		self._single_conf = case.single_conf
		self._total_steps = case.total_steps
		self._empty_storage = case.tmp_dir.joinpath('empty-storage.pickle')
		self._runtime_compiler = case.runtime_compiler
		self._tmp_dir = (
			case.tmp_dir
			if case.runtime_compiler is None
			else case.tmp_dir.joinpath(case.runtime_compiler)
		)
		self._max_attempts = case.max_attempts
		self._debug_mode: base_host.DebugMode = case.debug_mode
		self._save_hashes = case.save_hashes
		self._ci = case.ci

	def to_str(self) -> str:
		return f'<step {self._tree_path}: {self._test_case.jsonnet_path.name}>'

	async def run(
		self, previous_results: list[typing.Any]
	) -> genvm_tool.tests.test.Result:
		jsonnet_path = self._test_case.jsonnet_path

		for attempt in range(self._max_attempts):
			sub_logger = _FormatterLoggerAdapter(local_ctx.shared.logger)
			result = await self._run_single_step(self._empty_storage, sub_logger)
			if result['passed']:
				return genvm_tool.tests.test.Result(
					passed=True,
					context=result.get('context', {}),
					elapsed_seconds=0,
				)

			if local_ctx.shared.is_interrupted or attempt + 1 >= self._max_attempts:
				# Raise FinishedEarlyException to stop subsequent steps
				context = result.get('context', {})
				context['logs'] = sub_logger.saved_logs
				context = _short_failure_context(
					context,
					self._tmp_dir.joinpath(self._tree_path),
					ci=self._ci,
				)
				if self._ci:
					_emit_ci_error_annotation(
						jsonnet_path,
						str(context.get('reason', 'unknown error')),
					)
				raise genvm_tool.tests.test.FinishedEarlyException(
					result=genvm_tool.tests.test.Result(
						passed=False,
						context=context,
						elapsed_seconds=0,
					)
				)

			local_ctx.shared.logger.warning(
				'Unstable test failed',
				attempt=attempt + 1,
				max_attempts=self._max_attempts,
				test_name=str(self._test_case.description.name),
				tree_path=self._tree_path,
				context=_short_failure_context(
					result.get('context', {}),
					self._tmp_dir.joinpath(self._tree_path),
					ci=self._ci,
				),
			)

		# Should not reach here
		raise genvm_tool.tests.test.FinishedEarlyException(
			result=genvm_tool.tests.test.Result(passed=False, context={}, elapsed_seconds=0)
		)

	def _check_wasm_backends(
		self, genvm_log: list[dict], no_wasm_vm: object
	) -> str | None:
		"""
		Why the backends the executor picked contradict the forced one, if they do.

		A wasm VM left on Cranelift would make the hash comparison vacuous, so it
		fails unless the case declares `cranelift_only`, which in turn fails once
		Winch runs one. Likewise a step that logs no backend fails unless it
		declares `no_wasm_vm`, which fails once it logs one. A case without
		variants must log no backend, or its wasm would never meet Winch.
		"""
		backends = [
			r.get('backend') for r in genvm_log if r.get('message') == _WASM_BACKEND_MESSAGE
		]
		if self._runtime_compiler is None:
			if backends:
				return 'a wasm VM ran in a case without backend variants; tag it `wasm`'
			return None
		if no_wasm_vm is not None:
			if not isinstance(no_wasm_vm, str) or not no_wasm_vm:
				return '`no_wasm_vm` must be a non-empty reason'
			if backends:
				return f'a wasm VM logged its backend, drop `no_wasm_vm: {no_wasm_vm}`'
			return None
		if not backends:
			return 'no wasm VM logged its backend; declare `no_wasm_vm` on the step if it spawns none'
		expected = self._runtime_compiler
		cranelift_only = self._test_case.cranelift_only
		if expected == 'winch' and cranelift_only is not None:
			if 'winch' in backends:
				return f'a wasm VM ran on Winch, drop `cranelift_only: {cranelift_only}`'
			return None
		if any(b != expected for b in backends):
			if expected == 'winch':
				return 'a wasm VM ran on Cranelift; declare `cranelift_only` if it must'
			return f'a wasm VM ignored runtime_compiler {expected}'
		return None

	async def _run_single_step(
		self, empty_storage: Path, logger: 'origin_logger.Logger'
	) -> dict:
		single_conf = pickle.loads(pickle.dumps(self._single_conf))  # Deep copy
		jsonnet_path = self._test_case.jsonnet_path
		tree_path = self._tree_path
		parent_tree_path = self._parent_tree_path

		my_tmp_dir = self._tmp_dir.joinpath(tree_path)
		suff = f'.{tree_path}'
		if self._runtime_compiler is not None:
			suff += f'.{self._runtime_compiler}'

		my_tmp_dir.mkdir(exist_ok=True, parents=True)

		# Set up storage paths
		if parent_tree_path is None:
			pre_storage = empty_storage
		else:
			pre_storage = self._tmp_dir.joinpath(parent_tree_path + '_storage.pickle')
		post_storage = my_tmp_dir.parent.joinpath(my_tmp_dir.name[:-1] + '_storage.pickle')

		config_str = json.dumps(single_conf, indent=2)
		my_tmp_dir.joinpath('config.json').write_text(config_str)

		# Prepare calldata
		calldata_bytes = case_inputs.encode_calldata(single_conf)

		# Process code file
		code_path = single_conf.get('code')
		code = None
		if code_path is not None:
			if code_path.endswith('.wat'):
				out_path = my_tmp_dir.joinpath(Path(code_path).with_suffix('.wasm').name)
				cmd = Command(
					args=wat2wasm.command(str(out_path), code_path),
					cwd=my_tmp_dir,
					env=default_env,
				)
				result = await cmd.run(local_ctx.shared, mode=RunMode.SILENT)
				if result.exit_code != 0:
					return {
						'passed': False,
						'context': {
							'reason': 'wat2wasm failed',
							'tree_path': tree_path,
							'exit_code': result.exit_code,
							'stdout': result.stdout,
							'stderr': result.stderr,
						},
					}
				code_path = str(out_path)
			code = runners.substitute(
				await gvm_io.read_file_bytes(Path(code_path)), local_ctx.shared.root_dir
			)

		# Process message addresses
		single_conf['message']['contract_address'] = Address(
			single_conf['message']['contract_address']
		)
		single_conf['message']['sender_address'] = Address(
			single_conf['message']['sender_address']
		)
		single_conf['message']['origin_address'] = Address(
			single_conf['message']['origin_address']
		)
		single_conf['message']['signer_address'] = Address(
			single_conf['message']['signer_address']
		)

		path_to_which_leader_puts_result = my_tmp_dir.parent.joinpath(
			my_tmp_dir.name[:-1] + '_leader_public_data.bin'
		)

		# Set up paths
		# Relative to the root, not the cases dir: lines sharing a case would collide
		rel_path = jsonnet_path.relative_to(local_ctx.shared.root_dir)
		mock_sock_path = Path('/tmp', 'genvm-test', rel_path.with_suffix(f'.sock{suff}'))
		# sun_path is 104 bytes on macOS, 108 on Linux
		if len(os.fsencode(mock_sock_path)) > 100:
			path_hash = genvm_tool.gvm32.encode(
				hashlib.sha3_256(os.fsencode(mock_sock_path)).digest()
			)
			mock_sock_path = Path('/tmp', f'genvm-{path_hash}.sock')
		mock_sock_path.parent.mkdir(exist_ok=True, parents=True)

		is_leader = single_conf.get('mode') == 'l'

		# Load leader public data if available (for v/s modes)
		if is_leader:
			leader_public_data = None
		else:
			leader_nondet_fixture = single_conf.get('leader_nondet', None)
			# `leader_nondet` fills a well-formed envelope; this one replaces the
			# envelope itself, which is the only way to reach the decode failure
			raw_envelope = single_conf.get('leader_public_data_raw', None)
			if raw_envelope is not None:
				leader_public_data = bytes(raw_envelope)
			elif leader_nondet_fixture is None:
				leader_public_data = await gvm_io.read_file_bytes(
					path_to_which_leader_puts_result
				)
			else:
				encoded_nondet = []
				for res in leader_nondet_fixture:
					if isinstance(res, (bytes, bytearray, memoryview)):
						encoded_nondet.append(bytes(res))
					elif res['kind'] == 'return':
						encoded_nondet.append(
							bytes([public_abi.ResultCode.RETURN]) + gvm_calldata.encode(res['value'])
						)
					elif res['kind'] == 'user_error':
						encoded_nondet.append(
							bytes([public_abi.ResultCode.USER_ERROR])
							+ gvm_calldata.encode(res['value'])
						)
					elif res['kind'] == 'vm_error':
						encoded_nondet.append(
							bytes([public_abi.ResultCode.VM_ERROR]) + res['value'].encode('utf-8')
						)
					elif res['kind'] == 'rollback':
						# v0.2.x: a rollback is a user error carrying a plain UTF-8
						# string (v0.2 user errors are string-only).
						encoded_nondet.append(
							bytes([public_abi.ResultCode.USER_ERROR]) + res['value'].encode('utf-8')
						)
					elif res['kind'] == 'contract_error':
						# v0.2.x: a vm error carrying a plain UTF-8 string.
						encoded_nondet.append(
							bytes([public_abi.ResultCode.VM_ERROR]) + res['value'].encode('utf-8')
						)
					elif res['kind'] == 'raw':
						encoded_nondet.append(bytes(res['value']))
					else:
						raise ValueError(f'unknown leader_nondet kind: {res["kind"]}')
				leader_public_data = LeaderPublicData(encoded_nondet).encode()

		# Create mock host
		running_address = single_conf['message']['contract_address']
		ctx = Context(logger)
		# A case may declare `executor_routes` to send a callee across a major
		# boundary; without one the hook answers null and every call stays
		# in-process. `hook_cross_contract_calls` asks for the hook on its own,
		# so a case can cover a host that is consulted and declines to route.
		# A route is a major (int) or a version string (`re:` prefixed to match
		# manifest keys rather than name a directory).
		routes = {Address(k): v for k, v in single_conf.get('executor_routes', {}).items()}
		hook_calls = routes != {} or single_conf.get('hook_cross_contract_calls', False)
		route_requests: list[dict[str, typing.Any]] = []

		def resolve_executor(address, state, advisory_major):
			route_requests.append(
				{
					'contract_address': address.as_hex,
					'state_mode': int(state),
					'advisory_major': advisory_major,
				}
			)
			return _routing_payload(routes[address]) if address in routes else None

		host = MockHost(
			path=str(mock_sock_path),
			storage_path_post=post_storage,
			storage_path_pre=pre_storage,
			balances={Address(k): v for k, v in single_conf.get('balances', {}).items()},
			running_address=running_address,
			ctx=ctx,
			resolve_call_contract_executor_hook=resolve_executor,
		)

		host.balances.setdefault(running_address, 0)
		host.balances[running_address] += single_conf['message'].get('value', 0)

		# Get manager URI from the service
		manager_svc = self._test_case.manager_service
		port = manager_svc.meta['port']
		reroute_to = self._test_case.reroute_to
		manager_uri = f'http://localhost:{port}'

		# Run the test
		with host as mock_host:
			try:
				host_data = json.dumps(
					{
						'node_address': FAKE_NODE_ADDRESS,
						'tx_id': FAKE_TX_ID,
						'signerUrl': SIGNER_URL,
					}
				)
				request_extra = {}
				if 'stable' in self._test_case.description.tags:
					request_extra['no_modules'] = True
				case_permissions = single_conf.get('permissions')
				if case_permissions is not None:
					request_extra['permissions'] = case_permissions
				if hook_calls:
					request_extra['hook_cross_contract_calls'] = True
				message_fee_cascade = single_conf.get('message_fee_cascade')
				if message_fee_cascade is not None:
					request_extra['message_fee_cascade'] = message_fee_cascade
				create2 = single_conf.get('create2')
				if create2 is not None:
					request_extra['create2'] = {
						'deployer': Address(create2['deployer']),
						'code_hash': bytes.fromhex(create2['code_hash'].removeprefix('0x')),
					}
				bucket_totals = base_host.default_bucket_totals(self._test_case.executor_major)
				bucket_totals.update(single_conf.get('bucket_totals', {}))

				default_message_fee_allocation = [
					fees.DEFAULT_EXTERNAL_MESSAGE_ALLOC,
					fees.DEFAULT_INTERNAL_FIN_MESSAGE_ALLOC,
					fees.DEFAULT_INTERNAL_DEC_MESSAGE_ALLOC,
				]
				if self._test_case.executor_major >= 3:
					for index, allocation in enumerate(default_message_fee_allocation[1:], 1):
						allocation = allocation.copy()
						fee_params = allocation['fee_params']
						assert 'Internal' in fee_params
						allocation['fee_params'] = {
							'Internal': {
								**fee_params['Internal'],
								'max_price_gen_per_time_unit': 1,
							}
						}
						default_message_fee_allocation[index] = allocation

				message_fee_allocation: list[fees.MessageAllocationNode] = single_conf.get(
					'message_fee_allocation', default_message_fee_allocation
				)
				message_fee_allocation = [
					_normalize_message_fee_allocation(allocation)
					for allocation in message_fee_allocation
				]

				mode = single_conf.get('mode', 'l')
				async with base_host.ManagerClient(
					manager_uri,
					connect_timeout=ctx.get_manager_connect_timeout(),
				) as manager_client:
					res = await base_host.run_genvm(
						mock_host,
						manager_uri=manager_uri,
						manager_client=manager_client,
						message=single_conf['message'],
						timeout=single_conf.get('deadline', 10 * 60),
						is_sync=(mode == 's'),
						host_data=host_data,
						ctx=ctx,
						host='unix://' + mock_host.path,
						debug_mode=self._debug_mode,
						code=code,
						calldata=calldata_bytes,
						bucket_totals=bucket_totals,
						gas_data=single_conf.get('gas_data'),
						leader_public_data=leader_public_data,
						message_fee_allocation=message_fee_allocation,
						unsafe_overrides=base_host.UnsafeOverrides(
							reroute_to=single_conf.get('reroute_to', reroute_to),
							allow_two_workers=single_conf.get('allow_two_workers'),
						),
						extra_args=(
							()
							if self._runtime_compiler is None
							else (f'--runtime-compiler={self._runtime_compiler}',)
						),
						request_extra=request_extra,
						# A case may state the major the host claims, for the
						# cases whose subject is what the executor does with a
						# major the manager would otherwise refuse to route.
						major=single_conf.get('major'),
					)
				# Nested executors dial the same listener; wind their loops down
				# so a failure on that side surfaces here.
				await mock_host.stop_connections()
				expected_route_requests = single_conf.get('expected_executor_route_requests')
				assert (
					expected_route_requests is None or route_requests == expected_route_requests
				), (
					route_requests,
					expected_route_requests,
				)
				return_part = ''
				if res.result_kind == host_fns.ResultCode.RETURN:
					return_part += (
						f'executed with `Return({gvm_calldata.to_str(res.result_data)})`\n'
					)
				elif res.result_kind == host_fns.ResultCode.VM_ERROR:
					return_part += f'executed with `VMError("{res.result_data}")`\n'
				elif res.result_kind == host_fns.ResultCode.USER_ERROR:
					if isinstance(res.result_data, str):
						return_part += f'executed with `UserError("{res.result_data}")`\n'
					else:
						return_part += (
							f'executed with `UserError({gvm_calldata.to_str(res.result_data)})`\n'
						)
				nondet_part = ''
				if mock_host.nondet_disagreement_call_no is not None:
					nondet_part = (
						f'nondet disagreement: {mock_host.nondet_disagreement_call_no}\n'
					)

				assert mock_host.storage is not None
				for k, v in res.result_storage_deltas:
					assert len(k) == 36
					index = int.from_bytes(k[32:], byteorder='big')
					index *= 32
					mock_host.storage.write(
						mock_host.running_address,
						k[:32],
						index,
						v,
					)
			except Exception as e:
				return {
					'passed': False,
					'context': {
						'exception': e,
						'reason': f'{e.__class__.__name__}: {e}',
						'tree_path': tree_path,
					},
				}

		# Save leader nondet results for v/s modes
		if is_leader:
			leader_public_data = res.result_leader_public_data

			await gvm_io.write_file_bytes(
				path_to_which_leader_puts_result, leader_public_data
			)

		# Save outputs
		my_tmp_dir.joinpath('stdout.txt').write_text(res.stdout)
		my_tmp_dir.joinpath('stderr.txt').write_text(res.stderr)
		with gzip.open(
			my_tmp_dir.joinpath('genvm.log.gz'), 'wt', compresslevel=5
		) as log_file:
			for log_line in res.genvm_log:
				json.dump(log_line, log_file)
				log_file.write('\n')

		# Save RunHostAndProgramRes pickle
		result_path = Path(single_conf['result_path'])
		await gvm_io.make_dir(result_path.parent)
		await gvm_io.write_file_bytes(result_path, pickle.dumps(res))

		if res.result_kind == host_fns.ResultCode.INTERNAL_ERROR:
			return {
				'passed': False,
				'context': {
					'reason': 'internal error',
					'result_data': res.result_data,
					'stderr': res.stderr,
					'stdout': res.stdout,
					'genvm_log': res.genvm_log,
				},
			}

		backend_error = self._check_wasm_backends(
			res.genvm_log, single_conf.get('no_wasm_vm')
		)
		if backend_error is not None:
			return {
				'passed': False,
				'context': {
					'reason': backend_error,
					'tree_path': tree_path,
					'runtime_compiler': self._runtime_compiler,
					'wasm_backends': [
						r.get('backend')
						for r in res.genvm_log
						if r.get('message') == _WASM_BACKEND_MESSAGE
					],
					'genvm_log': res.genvm_log,
				},
			}

		messages_content = []
		for em in res.result_emissions:
			messages_content.append(
				gvm_calldata.to_str(typing.cast(gvm_calldata.Encodable, em))
			)
			messages_content.append('\n')

		# The executor's own execution hash, i.e. the value consensus actually
		# compares. It folds kind (with fatality coalesced away), data, backtrace,
		# storage deltas, sub-VM hashes, wasm store hashes, both fee counters and
		# emissions -- so a mode that emits different messages fails here, not
		# only in the main-mode `messages` semantics component.
		hash_data = res.execution_hash

		semantics_parts = {
			'stdout': res.stdout,
			'return': return_part,
			'nondet': nondet_part,
			'kind': res.result_kind.name + '\n',
			'messages': ''.join(messages_content),
		}
		semantics_components = single_conf['expected_semantics_components']
		if semantics_components:
			semantics = ''.join(semantics_parts[c] for c in semantics_components)

			semantics_path = my_tmp_dir.joinpath('semantics.txt')
			semantics_path.write_text(semantics)

			exp_semantics_path = Path(single_conf['expected_semantics_path'])
			if await gvm_io.path_exists(exp_semantics_path):
				exp_text = await gvm_io.read_file_text(exp_semantics_path)
				diff = _get_diffs(exp_text, semantics, lambda x: x)
				if diff is not None:
					return {
						'passed': False,
						'context': {
							'reason': 'semantics mismatch',
							'expected_path': str(exp_semantics_path),
							'got_path': str(semantics_path),
							'semantics': semantics,
							'stderr': res.stderr,
							'genvm_log': res.genvm_log,
							**diff,
						},
					}
			else:
				# Create expected output file
				await gvm_io.write_file_text(exp_semantics_path, semantics)

		# ADR-012 load-action log-grep assertions. A case may declare
		# `runner_load_asserts` on a step to assert on the executor's stable
		# `runner load` log records (charge counts, per-runner sizes, cached vs
		# charged); see origin.log_asserts for the schema. Gated on the main mode
		# (semantics_components is non-empty only there) so a nondet leader's
		# extra loads do not make validator/sandbox re-runs flaky.
		runner_load_asserts = single_conf.get('runner_load_asserts')
		if runner_load_asserts and semantics_components:
			load_errors = log_asserts.check(
				res.genvm_log,
				runner_load_asserts,
				code_len=(len(code) if code is not None else None),
			)
			if load_errors:
				return {
					'passed': False,
					'context': {
						'reason': 'runner load assertion failed',
						'tree_path': tree_path,
						'errors': load_errors,
						'runner_loads': log_asserts.summarize(res.genvm_log),
						'stderr': res.stderr,
						'genvm_log': res.genvm_log,
					},
				}

		my_tmp_dir.joinpath('hash').write_bytes(base64.b64encode(hash_data))

		expected_hash_path = single_conf['expected_hash_path']

		# A golden sidecar pins the hash across commits, and a line whose hashes
		# are still moving may legitimately stop tracking those. It may not stop
		# comparing this run's own modes against each other -- that is the
		# determinism property itself, and dropping it would leave a validator
		# step asserting only that it did not crash, since `expandModes` also
		# empties the semantics of every non-main mode. So when goldens are off,
		# fall back to the main mode's artifact rather than checking nothing.
		compares_golden = single_conf.get('expected_hash_is_golden', True)
		if compares_golden and (_is_ignore_hash_enabled() or not self._save_hashes):
			expected_hash_path = single_conf.get('runtime_hash_path')
			compares_golden = False

		# Don't check hash for timeouts, as they can be flaky
		is_timeout = _is_timeout(res)
		check_expected_hash = expected_hash_path is not None
		if is_timeout:
			check_expected_hash = False

		# Every step is compared, not only those with a golden; a case that is not
		# `stable` queries modules, which answer each backend's run anew
		reference_compiler = _RUNTIME_COMPILERS[0]
		if (
			self._runtime_compiler not in (None, reference_compiler)
			and 'stable' in self._test_case.description.tags
			and not is_timeout
		):
			reference_path = self._test_case.tmp_dir.joinpath(
				reference_compiler, tree_path, 'result.pickle'
			)
			if not reference_path.exists():
				return {
					'passed': False,
					'context': {
						'reason': f'{reference_compiler} produced no result artifact',
						'result_path': str(reference_path),
						'tree_path': tree_path,
					},
				}
			reference = pickle.loads(reference_path.read_bytes())
			if not _is_timeout(reference) and reference.execution_hash != hash_data:
				return {
					'passed': False,
					'context': {
						'reason': f'{self._runtime_compiler} and {reference_compiler} disagree',
						'tree_path': tree_path,
						'exp': reference.execution_hash.hex(),
						'got': hash_data.hex(),
					},
				}

		if check_expected_hash:
			expected_hash_path = Path(expected_hash_path)

			if expected_hash_path.exists():
				original_hash = base64.b64decode(expected_hash_path.read_text().strip())

				# An opaque digest: there is nothing to diff, only the two
				# values and the semantics/stdout goldens to reason from.
				if original_hash != hash_data:
					return {
						'passed': False,
						'context': {
							'reason': 'hash mismatch'
							if compares_golden
							else 'modes of one run disagree',
							'compared_against': 'committed golden'
							if compares_golden
							else 'this run of the main mode',
							'hash_path': str(expected_hash_path),
							'tree_path': tree_path,
							'exp': original_hash.hex(),
							'got': hash_data.hex(),
						},
					}
			elif not compares_golden:
				# The main mode runs first and always writes its artifact, so a
				# missing one is a harness bug, not a golden waiting to be born.
				return {
					'passed': False,
					'context': {
						'reason': 'main mode produced no hash artifact',
						'hash_path': str(expected_hash_path),
						'tree_path': tree_path,
					},
				}
			else:
				expected_hash_path.parent.mkdir(exist_ok=True, parents=True)
				expected_hash_path.write_text(
					base64.b64encode(hash_data).decode('ascii') + '\n'
				)

		return {'passed': True, 'context': {'execution_time': res.execution_time}}


def _test_needs_webdriver(jsonnet_path: Path) -> bool:
	"""Check if a test needs webdriver based on its content."""
	content = jsonnet_path.read_text()
	# Web tests typically involve screenshots or webpage interactions
	return 'screenshot' in content.lower() or 'get_webpage' in content.lower()


def integration_test(
	ctx: genvm_tool.tests.stage.collection.Context,
	*,
	manager_service: genvm_tool.tests.stage.collection.Service,
	modules_service: genvm_tool.tests.stage.collection.Service,
	webdriver_service: genvm_tool.tests.stage.collection.Service,
	ci: bool,
) -> None:
	executor_lines: dict = json.loads(
		local_ctx.shared.root_dir.joinpath('.genvm-monorepo-root').read_text()
	)['executor-lines']
	for ver in executor_lines:
		integration_test_single_executor(
			ctx,
			executor_version=ver,
			manager_service=manager_service,
			modules_service=modules_service,
			webdriver_service=webdriver_service,
			ci=ci,
		)


class RWLock:
	"""
	Many concurrent readers or a single writer, writers taking priority.

	A reader that arrives while a writer waits queues behind it, so a steady
	stream of lookups cannot starve a store.
	"""

	def __init__(self) -> None:
		self._cond = threading.Condition()
		self._readers = 0
		self._writer = False
		self._writers_waiting = 0

	@contextlib.contextmanager
	def read(self) -> typing.Iterator[None]:
		with self._cond:
			self._cond.wait_for(lambda: not self._writer and not self._writers_waiting)
			self._readers += 1
		try:
			yield
		finally:
			with self._cond:
				self._readers -= 1
				if self._readers == 0:
					self._cond.notify_all()

	@contextlib.contextmanager
	def write(self) -> typing.Iterator[None]:
		with self._cond:
			self._writers_waiting += 1
			try:
				self._cond.wait_for(lambda: not self._writer and not self._readers)
			finally:
				self._writers_waiting -= 1
			self._writer = True
		try:
			yield
		finally:
			with self._cond:
				self._writer = False
				self._cond.notify_all()


def _jsonnet_lib_dirs() -> list[str]:
	"""The search path a jsonnet vm starts with, in the order it is seeded."""
	return [
		f'/usr/share/jsonnet-{_jsonnet.version}/',
		f'/usr/local/share/jsonnet-{_jsonnet.version}/',
	]


def _digest_file(path: Path) -> str:
	"""Digest of ``path``'s contents, or '' when it is gone."""
	try:
		return hashlib.sha3_256(path.read_bytes()).hexdigest()
	except OSError:
		return ''


def _resolve_import(base: str, rel: str, jpathdir: list[str]) -> Path:
	"""
	Where jsonnet would find ``rel``, imported from a file in ``base``.

	Unresolved: a nested import resolves against this path.
	"""
	if os.path.isabs(rel):
		candidates = [Path(rel)]
	else:
		candidates = [Path(base) / rel]
		candidates.extend(Path(d) / rel for d in reversed(jpathdir))
		candidates.extend(Path(d) / rel for d in reversed(_jsonnet_lib_dirs()))
	for candidate in candidates:
		if candidate.is_file():
			return candidate
	raise RuntimeError(f'no such file to import: {rel} (from {base})')


class JsonnetCache:
	"""
	Memoizes jsonnet evaluation in a sqlite file among the test artifacts.

	Keyed by the case file's path and contents, carrying every import it read so
	that editing one of those misses too. Entries older than a day are dropped.
	"""

	MAX_AGE = 24 * 60 * 60
	COLUMNS = {'digest', 'stored_at', 'deps', 'result'}

	def __init__(self) -> None:
		# A native callback rewritten here, or a jsonnet upgrade, changes results
		# with no input file changing.
		self._evaluator_digest = hashlib.sha3_256(
			_jsonnet.version.encode('utf-8') + Path(__file__).read_bytes()
		).digest()

		artifacts_dir = local_ctx.shared.artifacts_dir
		artifacts_dir.mkdir(exist_ok=True, parents=True)
		self._path = artifacts_dir / 'jsonnet-cache.sqlite'
		self._lock = RWLock()
		# One connection per thread: a shared one would serialize the readers
		# that the lock lets run together.
		self._local = threading.local()

		with self._lock.write():
			db = self._connection()
			db.execute('PRAGMA journal_mode=WAL')
			columns = {
				row[1] for row in db.execute('PRAGMA table_info(evaluated)').fetchall()
			}
			if columns and columns != self.COLUMNS:
				db.execute('DROP TABLE evaluated')
			db.execute(
				'CREATE TABLE IF NOT EXISTS evaluated ('
				'digest BLOB PRIMARY KEY, stored_at REAL NOT NULL, '
				'deps TEXT NOT NULL, result TEXT NOT NULL'
				') WITHOUT ROWID'
			)
			db.execute(
				'DELETE FROM evaluated WHERE stored_at < ?', (time.time() - self.MAX_AGE,)
			)
			db.commit()

	def _connection(self) -> sqlite3.Connection:
		db = getattr(self._local, 'db', None)
		if db is None:
			db = sqlite3.connect(self._path)
			# Per connection, unlike the journal mode. Losing the tail of a cache
			# to a power cut costs a re-evaluation.
			db.execute('PRAGMA synchronous=NORMAL')
			self._local.db = db
		return db

	@staticmethod
	def _deps_hold(deps: list[list[str]], jpathdir: list[str]) -> bool:
		"""
		Whether every import still resolves where it did, to the same bytes.

		Re-resolved, not just re-digested: a new file of that name beside the
		case steals an import that fell through to the search path.
		"""
		for base, rel, found, digest in deps:
			try:
				if str(_resolve_import(base, rel, jpathdir)) != found:
					return False
			except RuntimeError:
				return False
			if _digest_file(Path(found)) != digest:
				return False
		return True

	def eval(self, path: Path, *args, jpathdir: list[str], **kwargs) -> str:
		# Keyed on the path too: two identical cases in different directories
		# import different files under the same relative names.
		full_digest = hashlib.sha3_256(
			self._evaluator_digest
			+ str(path.resolve()).encode('utf-8')
			+ b'\0'
			+ path.read_bytes()
		).digest()

		eval_start = time.monotonic()

		with self._lock.read():
			row = (
				self._connection()
				.execute('SELECT deps, result FROM evaluated WHERE digest = ?', (full_digest,))
				.fetchone()
			)
		cache_check_end = time.monotonic()
		local_ctx.shared.bump_metric(
			'jsonnet_cache_check_time', 0.0, cache_check_end - eval_start
		)

		if row is not None and self._deps_hold(json.loads(row[0]), jpathdir):
			return row[1]

		deps: list[list[str]] = []

		def import_callback(base: str, rel: str) -> tuple[str, bytes]:
			found = _resolve_import(base, rel, jpathdir)
			content = found.read_bytes()
			deps.append([base, rel, str(found), hashlib.sha3_256(content).hexdigest()])
			return str(found), content

		# Replaces the importer wholesale, `jpathdir` included.
		result = _jsonnet.evaluate_file(
			str(path),
			*args,
			import_callback=import_callback,
			**kwargs,
		)

		eval_end = time.monotonic()
		local_ctx.shared.bump_metric('jsonnet_eval_time', 0.0, eval_end - cache_check_end)

		with self._lock.write():
			db = self._connection()
			db.execute(
				'INSERT OR REPLACE INTO evaluated (digest, stored_at, deps, result) '
				'VALUES (?, ?, ?, ?)',
				(full_digest, time.time(), json.dumps(deps), result),
			)
			db.commit()

		write_end = time.monotonic()
		local_ctx.shared.bump_metric('jsonnet_cache_write_time', 0.0, write_end - eval_end)

		return result


def integration_test_single_executor(
	ctx: genvm_tool.tests.stage.collection.Context,
	*,
	executor_version: str,
	manager_service: genvm_tool.tests.stage.collection.Service,
	modules_service: genvm_tool.tests.stage.collection.Service,
	webdriver_service: genvm_tool.tests.stage.collection.Service,
	ci: bool,
) -> None:
	"""
	Collect integration tests from tests/integration/ directory.

	Each jsonnet file produces multiple test cases:
		- <name>/prepare  — setup (temp dir, prepare script, base storage)
		- <name>/<tree_path><mode> — one per step (e.g. /0l, /0v, /0s)

	Steps depend on /prepare, and child steps depend on their parent step.
	"""

	import _jsonnet

	globals()['_jsonnet'] = _jsonnet

	import genvm_tool.common

	EXEC_SUBDIR = os.environ.get(
		'GENVM_TEST_EXEC_SUBDIR', f'executors/{executor_version}.x'
	)
	executor_root = local_ctx.shared.root_dir / EXEC_SUBDIR
	CASES_DIR = executor_root / 'tests' / 'integration'

	# Run this line's cases against this line's own executor. The version key
	# (e.g. "v0.2") maps to the concrete built version (e.g. "v0.2.16").
	reroute_to = build_info['executor_versions'].get(executor_version, executor_version)

	executor_project = genvm_tool.common.load_project(executor_root)
	executor_integration_fn = getattr(executor_project, 'integration', None)
	executor_integration_conf: dict = (
		executor_integration_fn() if executor_integration_fn else {}
	)
	# `save-hashes` replaces the inverted `ignore-hash`; a line that has not been
	# renamed yet still gets what it asked for.
	save_hashes = executor_integration_conf.get(
		'save-hashes', not executor_integration_conf.get('ignore-hash', False)
	)
	integration_test_directory(
		ctx,
		cases_dir=CASES_DIR,
		executor_major=int(executor_version.removeprefix('v').split('.')[1]),
		reroute_to=reroute_to,
		save_hashes=save_hashes,
		runtime_compiler_variants=executor_integration_conf.get(
			'runtime-compiler-variants', False
		),
		manager_service=manager_service,
		modules_service=modules_service,
		webdriver_service=webdriver_service,
		ci=ci,
	)


def integration_test_directory(
	ctx: genvm_tool.tests.stage.collection.Context,
	*,
	cases_dir: Path,
	executor_major: int,
	reroute_to: str,
	save_hashes: bool,
	manager_service: genvm_tool.tests.stage.collection.Service,
	modules_service: genvm_tool.tests.stage.collection.Service,
	webdriver_service: genvm_tool.tests.stage.collection.Service,
	ci: bool,
	runtime_compiler_variants: bool = False,
) -> None:
	"""Collect one Jsonnet suite with the standard integration machinery."""
	import _jsonnet

	globals()['_jsonnet'] = _jsonnet

	glob_start = time.monotonic()
	jsonnet_files = list(
		x for x in cases_dir.glob('**/*.jsonnet') if not x.name.startswith('_')
	)
	glob_end = time.monotonic()
	# Bumped, not assigned: this runs once per executor line.
	local_ctx.shared.bump_metric('jsonnet_glob_time', 0.0, glob_end - glob_start)
	jsonnet_files.sort()

	from concurrent.futures import ThreadPoolExecutor, as_completed

	jsonnet_cache = JsonnetCache()

	with ThreadPoolExecutor(thread_name_prefix='integration-test-collector') as executor:
		futures = {
			executor.submit(
				_single_integration_test,
				ctx,
				jsonnet_file,
				jsonnet_cache,
				cases_dir=cases_dir,
				executor_major=executor_major,
				reroute_to=reroute_to,
				save_hashes=save_hashes,
				runtime_compiler_variants=runtime_compiler_variants,
				manager_service=manager_service,
				modules_service=modules_service,
				webdriver_service=webdriver_service,
				ci=ci,
			): jsonnet_file
			for jsonnet_file in jsonnet_files
		}
		for future in as_completed(futures):
			future.result()


def _gvm32_of_str(text: str) -> str:
	"""Hash `text` the way the executor names content: gvm32(sha3_256(utf-8))."""
	return genvm_tool.gvm32.encode(hashlib.sha3_256(text.encode('utf-8')).digest())


def _single_integration_test(
	ctx: genvm_tool.tests.stage.collection.Context,
	jsonnet_file: Path,
	jsonnet_cache: JsonnetCache,
	*,
	cases_dir: Path,
	executor_major: int,
	reroute_to: str,
	save_hashes: bool,
	runtime_compiler_variants: bool,
	manager_service: genvm_tool.tests.stage.collection.Service,
	modules_service: genvm_tool.tests.stage.collection.Service,
	webdriver_service: genvm_tool.tests.stage.collection.Service,
	ci: bool,
) -> None:
	rel_path = jsonnet_file.relative_to(cases_dir)

	# Determine stability tag from path
	tags: set[str] = {'integration'}
	stability_tag = rel_path.parts[0] if rel_path.parts else 'unknown'
	if stability_tag in ('stable', 'unstable', 'semi-stable'):
		tags.add(stability_tag)
	elif stability_tag.startswith('_'):
		tags.add('stable')
		stability_tag = 'stable'

	needed_services: set[genvm_tool.tests.stage.collection.Service] = {manager_service}

	if 'stable' not in tags:
		needed_services.add(modules_service)
		needed_services.add(webdriver_service)

	test_name = str(jsonnet_file.relative_to(local_ctx.shared.root_dir))

	# Handle skipped tests
	if jsonnet_file.with_suffix('.skip').exists():
		desc = genvm_tool.tests.test.Description(
			name=test_name,
			needed_services=frozenset(needed_services),
			tags=frozenset(tags),
		)
		ctx.add_case(
			genvm_tool.tests.test.StepsCase(
				description=desc,
				steps=[IntegrationSkipStep(test_name)],
			)
		)
		return

	# Parse jsonnet at collection time.
	#
	# `native_callbacks` exposes helpers to jsonnet as `std.native('<name>')`.
	# Note the binding only marshals *primitives* — passing an array or object
	# to a native function is a jsonnet runtime error, so anything structured
	# has to cross as a JSON string.
	jsonnet_result = jsonnet_cache.eval(
		jsonnet_file,
		jpathdir=[str(TEMPLATES_DIR.parent)],
		native_callbacks={
			# std.native('gvm32')('...') -> gvm32(sha3_256(utf8(s))), the id form
			# used by content-addressed names such as `custom:<hash>`.
			'gvm32': (('text',), _gvm32_of_str),
		},
	)

	jsonnet_parsed = json.loads(jsonnet_result)
	extra_tags = jsonnet_parsed.get('tags', [])
	if extra_tags:
		tags.update(extra_tags)

	debug_mode = jsonnet_parsed.get('debug_mode', _DEBUG_MODE_DEFAULT)
	if debug_mode not in _DEBUG_MODES:
		raise ValueError(
			f'{jsonnet_file}: unknown debug_mode {debug_mode!r}, expected one of {_DEBUG_MODES}'
		)
	if debug_mode == 'disabled':
		# `unsafe_overrides.reroute_to` is honored only from `safe` up, and that
		# is what points a case at its own line's executor. Below it the case
		# would silently run whatever the manifest resolves to.
		raise ValueError(f'{jsonnet_file}: debug_mode "disabled" cannot reroute')

	# Recompute needed_services after tags update
	needed_services = {manager_service}
	if 'stable' not in tags:
		needed_services.add(modules_service)
		needed_services.add(webdriver_service)

	# Compute tmp_dir and unfold config. Each step's artifacts share that step's
	# per-test case directory (<artifacts>/cases/<test_name>/<tree_path>/), with
	# shared storage living at the test root (<artifacts>/cases/<test_name>/).
	tmp_dir = local_ctx.shared.case_dir_for(test_name)

	def unfold(tmp: Path) -> dict:
		return _unfold_conf(
			jsonnet_parsed,
			{
				'jsonnetDir': str(jsonnet_file.parent),
				'fileBaseName': jsonnet_file.stem,
				'tmpDir': str(tmp),
				**{
					'executor' + key.replace('.', '').upper(): value
					for key, value in build_info['executor_versions'].items()
				},
			},
		)

	jsonnet_conf = unfold(tmp_dir)
	top_level_conf = {
		k: v for k, v in jsonnet_conf.items() if k not in _TOP_LEVEL_METADATA_KEYS
	}
	flat_steps = _flatten_tree(jsonnet_conf['entry'])

	# A zip may hold either python or wasm, so it needs the `wasm` tag; a case
	# without variants that runs wasm anyway fails in `_run_single_step`
	runtime_compilers: tuple[str | None, ...] = (None,)
	if runtime_compiler_variants and (
		'wasm' in jsonnet_conf.get('tags', [])
		or any(
			code.endswith(('.wat', '.wasm'))
			for _, _, conf in flat_steps
			if (code := conf.get('code')) is not None
		)
	):
		runtime_compilers = _RUNTIME_COMPILERS
	cranelift_only = jsonnet_conf.get('cranelift_only')
	if cranelift_only is not None and (
		not isinstance(cranelift_only, str) or not cranelift_only
	):
		raise ValueError(f'{jsonnet_file}: cranelift_only must be a non-empty reason')
	if cranelift_only is not None and runtime_compilers == (None,):
		raise ValueError(
			f'{jsonnet_file}: cranelift_only on a case without backend variants'
		)

	is_unstable = 'unstable' in tags
	max_attempts = 3 if is_unstable else 1

	frozen_services = frozenset(needed_services)
	frozen_tags = frozenset(tags)

	# Create prepare case
	prepare_name = f'{test_name}/prepare'
	prepare_desc = genvm_tool.tests.test.Description(
		name=prepare_name,
		needed_services=frozen_services,
		tags=frozen_tags | {'phase-prepare'},
	)
	ctx.add_case(
		IntegrationPrepareCase(
			description=prepare_desc,
			jsonnet_path=jsonnet_file,
			top_level_conf=top_level_conf,
			tmp_dir=tmp_dir,
			ci=ci,
		)
	)

	def step_name(runtime_compiler: str | None, tree_path: str) -> str:
		if runtime_compiler is None:
			return f'{test_name}/{tree_path}'
		return f'{test_name}/{runtime_compiler}/{tree_path}'

	total_steps = len(flat_steps)
	for runtime_compiler in runtime_compilers:
		compiler_tags = frozen_tags
		compiler_tmp_dir = tmp_dir
		if runtime_compiler is not None:
			compiler_tags |= {f'compiler-{runtime_compiler}'}
			compiler_tmp_dir /= runtime_compiler

		# Create one test case per step
		for tree_path, depends_on_tree_path, single_conf in _flatten_tree(
			unfold(compiler_tmp_dir)['entry']
		):
			is_benchmark = single_conf.get('benchmark', False)
			mode = single_conf.get('mode')
			phase_tag = _PHASE_TAG_BY_MODE.get(mode) if isinstance(mode, str) else None
			if phase_tag is None:
				raise ValueError(f'{jsonnet_file}: step {tree_path}: unexpected mode {mode!r}')

			if depends_on_tree_path is None:
				deps = {prepare_name}
			else:
				deps = {step_name(runtime_compiler, depends_on_tree_path)}
			# The reference backend's hash of this very step is what is compared to
			if runtime_compiler not in (None, _RUNTIME_COMPILERS[0]):
				deps.add(step_name(_RUNTIME_COMPILERS[0], tree_path))

			step_desc = genvm_tool.tests.test.Description(
				name=step_name(runtime_compiler, tree_path),
				needed_services=frozen_services,
				tags=compiler_tags | {phase_tag},
				depends_on=frozenset(deps),
			)

			# parent_tree_path from step_conf (original jsonnet base path,
			# e.g. "0") is needed for storage path resolution in _run_single_step
			ctx.add_case(
				IntegrationSingleCase(
					description=step_desc,
					jsonnet_path=jsonnet_file,
					cases_dir=cases_dir,
					executor_major=executor_major,
					reroute_to=reroute_to,
					manager_service=manager_service,
					tree_path=tree_path,
					parent_tree_path=single_conf.get('parent_tree_path'),
					single_conf=single_conf,
					total_steps=total_steps,
					tmp_dir=tmp_dir,
					max_attempts=max_attempts,
					debug_mode=debug_mode,
					save_hashes=save_hashes,
					is_benchmark=is_benchmark,
					ci=ci,
					runtime_compiler=runtime_compiler,
					cranelift_only=cranelift_only,
				)
			)

"""
A contract talks to a local WebSocket server through the web module.
"""

import pickle
import typing
from dataclasses import dataclass
from pathlib import Path

import aiohttp
import aiohttp.web
import genvm_tool.io as gvm_io
import genvm_tool.tests
import genvm_tool.tests.stage.collection
import genvm_tool_plugins.genvm as genvm
import origin.base_host as base_host
import origin.calldata as gvm_calldata
import origin.host_fns as host_fns
from gvm_extra.mock_host import MockHost, MockStorage
from origin.calldata import Address

CONTRACT = Path(__file__).resolve().parent / 'websocket_contract.py'

# The manager accepts a custom module config only from an authenticated caller
AUTH_TOKEN = 'websocket-test'

EXPECTED_STDOUT = (
	"['echo', "
	"'done', {'message': {'text': 'hello'}}, "
	"'done', {'message': {'binary': b'\\x00\\xff'}}, "
	"['WEBSOCKET_TIMEOUT']]\n"
	'2: inval\n'
)

FAKE_MESSAGE: base_host.Message = {
	'contract_address': Address('0x' + '00' * 20),
	'sender_address': Address('0x' + '01' * 20),
	'origin_address': Address('0x' + '01' * 20),
	'signer_address': Address('0x' + '01' * 20),
	'chain_id': 0,
	'value': 0,
}

# genvm-module-web.yaml with loopback allowed
WEB_CONFIG = {
	'webdriver_host': 'http://127.0.0.1:1',
	'lua_script_path': '${exeDir}/../config/genvm-web-default.lua',
	'lua_path': '${exeDir}/../lib/genvm-lua/?.lua',
	'data_dir': '${exeDir}/../data',
	'vm_count': 1,
	'signer_url': '',
	'signer_headers': {},
	'threads': 1,
	'blocking_threads': 1,
	'log_level': 'info',
	'log_disable': '',
	'extra_tld': [],
	'always_allow_hosts': ['127.0.0.1'],
}


class _TestContext(base_host.Context):
	def __init__(self, logger: base_host.Logger):
		self.logger = logger

	def on_genvm_success(self): ...
	def on_genvm_failure(self): ...
	def add_stat(self, key: str, value: typing.Any, /): ...


class _EchoServer:
	"""Echoes every message and records how each connection ended."""

	def __init__(self):
		self.close_types: list[aiohttp.WSMsgType] = []

	async def _handle(
		self, request: aiohttp.web.Request
	) -> aiohttp.web.WebSocketResponse:
		ws = aiohttp.web.WebSocketResponse(protocols=['echo'], autoclose=False)
		await ws.prepare(request)
		while True:
			message = await ws.receive()
			if message.type == aiohttp.WSMsgType.TEXT:
				await ws.send_str(message.data)
			elif message.type == aiohttp.WSMsgType.BINARY:
				await ws.send_bytes(message.data)
			else:
				self.close_types.append(message.type)
				await ws.close()
				return ws

	async def __aenter__(self):
		app = aiohttp.web.Application()
		app.router.add_get('/', self._handle)
		self._runner = aiohttp.web.AppRunner(app)
		await self._runner.setup()
		site = aiohttp.web.TCPSite(self._runner, '127.0.0.1', 0)
		await site.start()
		self.url = f'ws://127.0.0.1:{self._runner.addresses[0][1]}/'
		return self

	async def __aexit__(self, *_args):
		await self._runner.cleanup()


@dataclass
class WebSocketCase(genvm_tool.tests.test.Case):
	description: genvm_tool.tests.test.Description
	shared: genvm_tool.tests.SharedContext
	manager_service: genvm_tool.tests.stage.collection.Service
	reroute_to: str

	async def into_steps(self) -> list[genvm_tool.tests.exec.step.Step]:
		return [WebSocketStep(self)]


class WebSocketStep(genvm_tool.tests.exec.step.Python):
	def __init__(self, case: WebSocketCase):
		self.case = case

	def to_str(self) -> str:
		return '<websocket test>'

	async def run(
		self, previous_results: list[typing.Any]
	) -> genvm_tool.tests.test.Result:
		handle = self.case.manager_service.handle
		assert isinstance(handle, genvm.ManagerHandle)
		await self._start_modules(handle)

		async with _EchoServer() as server:
			res = await self._run_contract(handle.uri, server.url)

		context: dict[str, typing.Any] = {}
		if res.result_kind != host_fns.ResultCode.RETURN:
			context['result'] = f'{res.result_kind!r} {res.result_data!r}'
		if res.stdout != EXPECTED_STDOUT:
			context['stdout'] = res.stdout
		if server.close_types != [aiohttp.WSMsgType.CLOSE]:
			context['close_types'] = server.close_types
		if context:
			context['stderr'] = res.stderr
		return genvm_tool.tests.test.Result(
			passed=not context, context=context, elapsed_seconds=0
		)

	async def _start_modules(self, handle: genvm.ManagerHandle) -> None:
		"""Starts the web module with the loopback allowed, and an LLM stub."""
		for request in [
			{'module_type': 'Web', 'config': WEB_CONFIG},
			{'module_type': 'Llm', 'config': None, 'user_error': True},
		]:
			async with aiohttp.request(
				'POST', f'{handle.uri}/module/start', json=request, headers=handle.headers
			) as resp:
				if resp.status != 200:
					raise RuntimeError(f'module start failed: {await resp.text()}')

	async def _run_contract(
		self, manager_uri: str, url: str
	) -> base_host.RunHostAndProgramRes:
		work_dir = self.case.shared.case_dir_for(self.case.description.name)
		work_dir.mkdir(parents=True, exist_ok=True)
		storage_path = work_dir / 'storage.pickle'
		await gvm_io.write_file_bytes(storage_path, pickle.dumps(MockStorage()))
		sock_path = '/tmp/genvm-test-websocket.sock'
		ctx = _TestContext(self.case.shared.logger)
		host = MockHost(
			path=sock_path,
			storage_path_pre=storage_path,
			storage_path_post=storage_path,
			balances={},
			running_address=Address('0x' + '00' * 20),
			ctx=ctx,
		)
		with host as mock_host:
			async with base_host.ManagerClient(manager_uri, auth_token=AUTH_TOKEN) as client:
				return await base_host.run_genvm(
					mock_host,
					manager_uri=manager_uri,
					manager_client=client,
					ctx=ctx,
					is_sync=False,
					message=FAKE_MESSAGE,
					host_data='{"node_address":"test","tx_id":"test"}',
					host='unix://' + sock_path,
					code=CONTRACT.read_bytes(),
					calldata=gvm_calldata.encode({'args': [url]}),
					timeout=60,
					debug_mode='unsafe',
					unsafe_overrides=base_host.UnsafeOverrides(reroute_to=self.case.reroute_to),
					bucket_totals=base_host.default_bucket_totals(3),
				)


def collect(
	ctx: genvm_tool.tests.stage.collection.Context,
	*,
	manager_semaphore: genvm_tool.tests.stage.collection.Semaphore,
	build_dir: Path,
	reroute_to: str,
	ci: bool,
) -> None:
	manager_service = ctx.new_service(
		name='manager-websocket',
		manager=genvm.ManagerService(
			bin_path=build_dir / 'out' / 'bin' / 'genvm-modules',
			log_path=ctx.shared.artifacts_dir / 'websocket' / 'manager.log',
			auth_token=AUTH_TOKEN,
			env=ctx.configuration,
			ci=ci,
		),
		semaphores=[manager_semaphore],
	)
	ctx.add_case(
		WebSocketCase(
			description=genvm_tool.tests.test.Description(
				name='tests/system/websocket/echo',
				needed_services=frozenset({manager_service}),
				tags=frozenset(
					{'integration', 'stable', 'python', 'feature-nondet', 'feature-web-socket'}
				),
				console_pool=True,
			),
			shared=ctx.shared,
			manager_service=manager_service,
			reroute_to=reroute_to,
		)
	)

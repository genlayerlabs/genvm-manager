# { "Depends": "py-genlayer:test" }

import os

import genlayer as gl


def web_socket(operation: str, **payload):
	import _genlayer_wasi as wasi
	import genlayer.calldata as calldata

	fd = wasi.gl_call(calldata.encode({f'WebSocket{operation}': payload}))
	with os.fdopen(fd, 'rb') as f:
		return calldata.decode(f.read())


def connect(url: str) -> dict:
	answer = web_socket('Connect', url=url, headers={}, protocols=['echo'])
	return answer['ok']['websocket']


class Contract(gl.contract.Contract):
	def __init__(self, url: str):
		def talk():
			opened = connect(url)
			socket = opened['socket']
			res = [opened['protocol']]
			for message in [{'text': 'hello'}, {'binary': b'\x00\xff'}]:
				res.append(web_socket('Send', socket=socket, message=message)['ok'])
				res.append(web_socket('Receive', socket=socket, timeout_ms=5000)['ok'])
			timeout = web_socket('Receive', socket=socket, timeout_ms=100)
			res.append(timeout['error']['causes'])
			# left open on purpose: the VM's end closes it
			return res

		def reuse():
			try:
				web_socket('Receive', socket=1, timeout_ms=100)
			except SystemError as e:
				return str(e)
			return 'socket of a finished VM is usable'

		print(gl.eq_principle.strict_eq(talk))
		print(gl.eq_principle.strict_eq(reuse))

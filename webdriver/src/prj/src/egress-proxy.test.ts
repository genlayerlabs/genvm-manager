// genvm-tool-test-tags: feature-web-render

import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as net from 'node:net';
import { once } from 'node:events';
import { Duplex } from 'node:stream';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { Auth } from './auth.ts';
import {
	egressProxyArgs,
	startEgressProxy,
	startSharedEgressProxy,
} from './egress-proxy.ts';

function reader(socket: net.Socket) {
	const chunks = socket[Symbol.asyncIterator]();
	let buffer: Buffer = Buffer.alloc(0);
	return async (length: number) => {
		while (buffer.length < length) {
			const chunk = await chunks.next();
			assert.equal(chunk.done, false, 'socket closed before its reply');
			buffer = Buffer.concat([buffer, chunk.value]);
		}
		const result = buffer.subarray(0, length);
		buffer = buffer.subarray(length);
		return result;
	};
}

function request(host: string, port = 443) {
	const name = Buffer.from(host);
	const result = Buffer.concat([
		Buffer.from([5, 1, 0, 3, name.length]),
		name,
		Buffer.alloc(2),
	]);
	result.writeUInt16BE(port, result.length - 2);
	return result;
}

async function client(url: string) {
	const socket = net.createConnection({
		host: '127.0.0.1',
		port: Number(new URL(url).port),
	});
	await once(socket, 'connect');
	const read = reader(socket);
	socket.write(Buffer.from([5, 1, 0]));
	assert.deepEqual(await read(2), Buffer.from([5, 0]));
	return { socket, read };
}

test(
	'DNS rebinding cannot change the validated socket destination',
	{ timeout: 3000 },
	async (t) => {
		const echo = net.createServer((socket) => socket.pipe(socket));
		echo.listen(0, '127.0.0.1');
		await once(echo, 'listening');
		t.after(() => echo.close());
		const port = (echo.address() as net.AddressInfo).port;
		let lookups = 0;
		const destinations: string[] = [];
		const proxy = await startEgressProxy({
			resolve: async () => (++lookups === 1 ? ['8.8.8.8'] : ['127.0.0.1']),
			connect: (address, requestedPort) => {
				assert.equal(net.isIP(address), 4);
				assert.equal(requestedPort, port);
				destinations.push(address);
				// Map the approved public destination to a local fixture.
				return net.createConnection({ host: '127.0.0.1', port });
			},
		});
		t.after(() => proxy.close());
		const first = await client(proxy.url);
		t.after(() => first.socket.destroy());
		for (const byte of request('changing.test', port)) {
			first.socket.write(Buffer.from([byte]));
			await nextTurn();
		}
		assert.equal((await first.read(10))[1], 0);
		first.socket.write('ping');
		assert.equal((await first.read(4)).toString(), 'ping');
		assert.equal(lookups, 1);
		assert.deepEqual(destinations, ['8.8.8.8']);
		const second = await client(proxy.url);
		t.after(() => second.socket.destroy());
		second.socket.write(request('changing.test', port));
		assert.equal((await second.read(10))[1], 2);
		assert.equal(lookups, 2);
		assert.deepEqual(
			destinations,
			['8.8.8.8'],
			'a later private DNS answer must never reach connect',
		);
	},
);

for (const addresses of [
	[],
	['127.0.0.1'],
	['169.254.169.254'],
	['::1'],
	['::ffff:7f00:1'],
	['8.8.8.8', '10.0.0.1'],
	['not-an-ip'],
]) {
	test(
		`rejects DNS answers ${JSON.stringify(addresses)}`,
		{ timeout: 2000 },
		async (t) => {
			let connections = 0;
			const proxy = await startEgressProxy({
				resolve: async () => addresses,
				connect: () => {
					connections++;
					throw new Error('must not connect');
				},
			});
			t.after(() => proxy.close());
			const { socket, read } = await client(proxy.url);
			t.after(() => socket.destroy());
			socket.write(request('blocked.test'));
			assert.equal((await read(10))[1], 2);
			assert.equal(connections, 0);
		},
	);
}

for (const address of [
	Buffer.from([1, 127, 0, 0, 1]),
	Buffer.from([4, ...new Array(15).fill(0), 1]),
]) {
	test(
		`blocks private IP literals of address type ${address[0]}`,
		{ timeout: 2000 },
		async (t) => {
			let lookups = 0;
			const proxy = await startEgressProxy({
				resolve: async () => {
					lookups++;
					return ['8.8.8.8'];
				},
			});
			t.after(() => proxy.close());
			const { socket, read } = await client(proxy.url);
			t.after(() => socket.destroy());
			socket.write(
				Buffer.concat([Buffer.from([5, 1, 0]), address, Buffer.from([0, 80])]),
			);
			assert.equal((await read(10))[1], 2);
			assert.equal(lookups, 0);
		},
	);
}

test(
	'disconnect during DNS lookup does not open a late connection',
	{ timeout: 2000 },
	async (t) => {
		let resolve!: (addresses: string[]) => void;
		const pending = new Promise<string[]>((r) => {
			resolve = r;
		});
		let entered!: () => void;
		const resolving = new Promise<void>((r) => {
			entered = r;
		});
		let connections = 0;
		const proxy = await startEgressProxy({
			resolve: () => {
				entered();
				return pending;
			},
			connect: () => {
				connections++;
				throw new Error('must not connect');
			},
		});
		t.after(() => proxy.close());
		const socket = net.createConnection({
			host: '127.0.0.1',
			port: Number(new URL(proxy.url).port),
		});
		t.after(() => socket.destroy());
		await once(socket, 'connect');
		socket.resume();
		socket.write(Buffer.concat([Buffer.from([5, 1, 0]), request('slow.test')]));
		await resolving;
		const ended = once(socket, 'end');
		socket.end();
		await ended;
		resolve(['8.8.8.8']);
		await nextTurn();
		assert.equal(connections, 0);
	},
);

test(
	'DNS failure is rejected without opening a socket',
	{ timeout: 2000 },
	async (t) => {
		const proxy = await startEgressProxy({
			resolve: async () => {
				throw new Error('DNS unavailable');
			},
			connect: () => assert.fail('must not connect'),
		});
		t.after(() => proxy.close());
		const { socket, read } = await client(proxy.url);
		t.after(() => socket.destroy());
		socket.write(request('missing.test'));
		assert.equal((await read(10))[1], 4);
	},
);

test(
	'UDP association and unsupported authentication fail closed',
	{ timeout: 2000 },
	async (t) => {
		const proxy = await startEgressProxy({
			connect: () => assert.fail('must not connect'),
		});
		t.after(() => proxy.close());
		const { socket, read } = await client(proxy.url);
		t.after(() => socket.destroy());
		const udp = request('test.invalid');
		udp[1] = 3;
		socket.write(udp);
		assert.equal((await read(10))[1], 7);
		const auth = net.createConnection({
			host: '127.0.0.1',
			port: Number(new URL(proxy.url).port),
		});
		t.after(() => auth.destroy());
		await once(auth, 'connect');
		const authRead = reader(auth);
		auth.write(Buffer.from([5, 1, 2]));
		assert.deepEqual(await authRead(2), Buffer.from([5, 255]));
	},
);

test(
	'connection failure retries only the already validated addresses',
	{ timeout: 2000 },
	async (t) => {
		const echo = net.createServer((socket) => socket.pipe(socket));
		echo.listen(0, '127.0.0.1');
		await once(echo, 'listening');
		t.after(() => echo.close());
		const port = (echo.address() as net.AddressInfo).port;
		const addresses = ['2606:4700:4700::1111', '8.8.8.8'];
		const attempted: string[] = [];
		let lookups = 0;
		const proxy = await startEgressProxy({
			resolve: async () => {
				lookups++;
				return addresses;
			},
			connect: (address) => {
				attempted.push(address);
				if (attempted.length === 1) {
					const failed = new net.Socket();
					queueMicrotask(() => failed.destroy(new Error('ENETUNREACH')));
					return failed;
				}
				return net.createConnection({ host: '127.0.0.1', port });
			},
		});
		t.after(() => proxy.close());
		const { socket, read } = await client(proxy.url);
		t.after(() => socket.destroy());
		socket.write(request('dual-stack.test'));
		assert.equal((await read(10))[1], 0);
		socket.write('ok');
		assert.equal((await read(2)).toString(), 'ok');
		assert.deepEqual(attempted, addresses);
		assert.equal(lookups, 1);
	},
);

test('extra Chrome flags cannot override the egress guard', () => {
	for (const flag of [
		'--no-proxy-server',
		'--proxy-server=direct://',
		'--proxy-bypass-list=*',
		'--proxy-pac-url=file:///tmp/proxy.pac',
		'--proxy-auto-detect',
		'--host-resolver-rules=MAP * 127.0.0.1',
		'--force-webrtc-ip-handling-policy=default',
		'--enable-quic',
		'--user-data-dir=/tmp/unguarded',
		'--profile-directory=unguarded',
		'--guest',
		'-proxy-server=direct://',
		'-no-proxy-server',
		'--Proxy-Server=direct://',
	]) {
		assert.throws(
			() => egressProxyArgs('socks5://127.0.0.1:1080', [flag]),
			/conflicts with the egress guard/,
		);
	}
});

/** Sends each of `messages` once the previous one is answered, in 2 bytes or more */
async function converse(url: string, ...messages: Buffer[]) {
	const socket = net.createConnection({
		host: '127.0.0.1',
		port: Number(new URL(url).port),
	});
	await once(socket, 'connect');
	const read = reader(socket);
	const replies: number[][] = [];
	for (const message of messages) {
		socket.write(message);
		replies.push([...(await read(2))]);
	}
	socket.destroy();
	return replies;
}

const OPEN = Buffer.from([5, 1, 0]);
const WITH_PASSWORD = Buffer.from([5, 1, 2]);

function password(token: string) {
	return Buffer.concat([
		Buffer.from([1, 1, 0x2d, token.length]),
		Buffer.from(token),
	]);
}

test(
	'the password is checked as a webdriver token',
	{ timeout: 3000 },
	async (t) => {
		const auth = Auth.fromEnv({ GVM_WEBDRIVER_AUTH_TOKENS: 'secret' });
		const proxy = await startEgressProxy({ auth });
		t.after(() => proxy.close());

		assert.deepEqual(await converse(proxy.url, OPEN), [[5, 255]]);
		for (const wrong of ['', 'secre', 'secret2']) {
			assert.deepEqual(
				await converse(proxy.url, WITH_PASSWORD, password(wrong)),
				[
					[5, 2],
					[1, 1],
				],
			);
		}
		// The address filter still applies past the password
		assert.deepEqual(
			await converse(
				proxy.url,
				WITH_PASSWORD,
				password('secret'),
				request('127.0.0.1'),
			),
			[
				[5, 2],
				[1, 0],
				[5, 2],
			],
		);
	},
);

test(
	'a password split across packets is reassembled',
	{ timeout: 3000 },
	async (t) => {
		const auth = Auth.fromEnv({ GVM_WEBDRIVER_AUTH_TOKENS: 'secret' });
		const proxy = await startEgressProxy({ auth });
		t.after(() => proxy.close());
		const socket = net.createConnection({
			host: '127.0.0.1',
			port: Number(new URL(proxy.url).port),
		});
		t.after(() => socket.destroy());
		await once(socket, 'connect');
		socket.setNoDelay();
		const read = reader(socket);
		for (const byte of Buffer.concat([WITH_PASSWORD, password('secret')])) {
			socket.write(Buffer.from([byte]));
			await nextTurn();
		}
		assert.deepEqual([...(await read(4))], [5, 2, 1, 0]);
	},
);

test(
	'without auth any password or none is accepted',
	{ timeout: 3000 },
	async (t) => {
		const proxy = await startEgressProxy({ auth: Auth.fromEnv({}) });
		t.after(() => proxy.close());
		assert.deepEqual(await converse(proxy.url, OPEN), [[5, 0]]);
		assert.deepEqual(
			await converse(proxy.url, WITH_PASSWORD, password('any')),
			[
				[5, 2],
				[1, 0],
			],
		);
	},
);

test(
	'the shared proxy is off unless its port is set',
	{ timeout: 3000 },
	async (t) => {
		const name = 'GVM_WEBDRIVER_EGRESS_PROXY_PORT';
		const saved = process.env[name];
		t.after(() => {
			if (saved === undefined) delete process.env[name];
			else process.env[name] = saved;
		});
		const auth = Auth.fromEnv({ GVM_WEBDRIVER_AUTH_TOKENS: 'secret' });
		delete process.env[name];
		assert.equal(await startSharedEgressProxy(auth), undefined);

		const probe = net.createServer().listen(0);
		await once(probe, 'listening');
		const { port } = probe.address() as net.AddressInfo;
		probe.close();
		await once(probe, 'close');
		process.env[name] = `${port}`;
		const proxy = await startSharedEgressProxy(auth);
		t.after(() => proxy?.close());
		const url = `socks5://127.0.0.1:${port}`;
		assert.deepEqual(await converse(url, OPEN), [[5, 255]]);
	},
);

test(
	'a client receives everything the destination sent before it closed',
	{ timeout: 10_000 },
	async (t) => {
		// 1 chunk past any kernel buffer, so most of it is queued at the close
		const page = Buffer.alloc(64 * 1024 * 1024, 1);
		const proxy = await startEgressProxy({
			resolve: async () => ['8.8.8.8'],
			connect: () => {
				const site = new Duplex({
					allowHalfOpen: false,
					read() {},
					write: (_chunk, _encoding, done) => done(),
				});
				setImmediate(() => {
					site.emit('connect');
					site.push(page);
					site.push(null);
				});
				return Object.assign(site, {
					setTimeout: () => site,
				}) as unknown as net.Socket;
			},
		});
		t.after(() => proxy.close());
		const socket = net.createConnection({
			host: '127.0.0.1',
			port: Number(new URL(proxy.url).port),
		});
		t.after(() => socket.destroy());
		await once(socket, 'connect');
		socket.write(Buffer.concat([OPEN, request('page.test')]));

		let received = 0;
		for await (const chunk of socket) received += (chunk as Buffer).length;
		assert.equal(received, 2 + 10 + page.length);
	},
);

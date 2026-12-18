// genvm-tool-test-tags: feature-web-render

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { once } from 'node:events';
import { test, type TestContext } from 'node:test';

import { Auth, configFromEnv, DEFAULT_HEALTHCHECK_URL } from './auth.ts';

const CLIENT = 'client-token';
const ADMIN = 'admin-token';
const NAMED = 'n'.repeat(32);
const ROTATED = 'r'.repeat(32);

/** Serves `auth` in front of a handler that answers `200 passed` */
async function serve(
	t: TestContext,
	env: NodeJS.ProcessEnv,
): Promise<(path: string, init?: RequestInit) => Promise<Response>> {
	const auth = Auth.fromEnv(env);
	const server = http.createServer(async (req, res) => {
		const url = new URL(req.url || '/', 'http://localhost');
		if (await auth.handle(req, res, url)) {
			return;
		}
		res.writeHead(200, { 'Content-Type': 'text/plain' });
		res.end('passed');
	});
	server.listen(0, '127.0.0.1');
	await once(server, 'listening');
	t.after(() => {
		server.closeAllConnections();
		server.close();
	});
	const address = server.address();
	assert.ok(address && typeof address !== 'string');
	return (p, init) => fetch(`http://127.0.0.1:${address.port}${p}`, init);
}

function bearer(token: string, init: RequestInit = {}): RequestInit {
	return { ...init, headers: { Authorization: `Bearer ${token}` } };
}

function tempFile(t: TestContext): string {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'webdriver-auth-'));
	t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
	return path.join(dir, 'tokens.json');
}

const PROBE = `/healthcheck?mode=text&url=${encodeURIComponent(DEFAULT_HEALTHCHECK_URL)}`;

test('without auth env every request passes, admin api included', async (t) => {
	const get = await serve(t, {});
	for (const p of [
		'/render?url=x',
		'/log-level',
		'/healthcheck?url=x',
		'/tokens',
	]) {
		const res = await get(p);
		assert.equal(res.status, 200, p);
		assert.equal(await res.text(), 'passed', p);
	}
	assert.equal((await get('/log-level', { method: 'POST' })).status, 200);
});

test('empty auth env leaves auth disabled', () => {
	assert.equal(
		configFromEnv({
			GVM_WEBDRIVER_AUTH_TOKENS: '',
			GVM_WEBDRIVER_ADMIN_TOKEN: '',
			GVM_WEBDRIVER_AUTH_TOKENS_FILE: '',
		}).enabled,
		false,
	);
});

test('render needs a client token', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS: `other, ${CLIENT}` });

	const missing = await get('/render?url=x');
	assert.equal(missing.status, 401);
	assert.equal(missing.headers.get('www-authenticate'), 'Bearer');
	assert.equal((await get('/render?url=x', bearer('wrong'))).status, 401);
	assert.equal((await get('/render?url=x', bearer(CLIENT))).status, 200);
	assert.equal((await get('/render?url=x', bearer('other'))).status, 200);
});

test('a rejection does not reveal which tokens exist', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS: CLIENT });
	const body = await (await get('/render', bearer('wrong'))).text();
	assert.ok(!body.includes(CLIENT) && !body.includes('env-'), body);
});

test('healthcheck probe page needs no token, other pages do', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS: CLIENT });

	assert.equal((await get(PROBE)).status, 200);
	const other = '/healthcheck?mode=text&url=https%3A%2F%2Fexample.com%2F';
	assert.equal((await get(other)).status, 401);
	assert.equal((await get(other, bearer(CLIENT))).status, 200);
	assert.equal((await get('/healthcheck?mode=text')).status, 401);
});

test('healthcheck probe page is configurable', async (t) => {
	const probe = 'https://probe.example/ok.html';
	const get = await serve(t, {
		GVM_WEBDRIVER_AUTH_TOKENS: CLIENT,
		GVM_WEBDRIVER_HEALTHCHECK_URL: probe,
	});

	assert.equal(
		(await get(`/healthcheck?mode=text&url=${encodeURIComponent(probe)}`))
			.status,
		200,
	);
	assert.equal((await get(PROBE)).status, 401);
});

test('log level: reading needs a client token, setting the admin one', async (t) => {
	const get = await serve(t, {
		GVM_WEBDRIVER_AUTH_TOKENS: CLIENT,
		GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN,
	});

	assert.equal((await get('/log-level')).status, 401);
	assert.equal((await get('/log-level', bearer(CLIENT))).status, 200);
	const post = { method: 'POST' };
	assert.equal((await get('/log-level', post)).status, 401);
	assert.equal((await get('/log-level', bearer(CLIENT, post))).status, 403);
	assert.equal((await get('/log-level', bearer(ADMIN, post))).status, 200);
});

test('without an admin token, setting the log level takes a client token', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS: CLIENT });
	const post = { method: 'POST' };

	assert.equal((await get('/log-level', post)).status, 401);
	assert.equal((await get('/log-level', bearer(CLIENT, post))).status, 200);
});

test('without an admin token the admin api is forbidden', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS: CLIENT });

	assert.equal((await get('/tokens', bearer(CLIENT))).status, 403);
	assert.equal(
		(await get('/tokens/x', bearer(CLIENT, { method: 'PUT', body: NAMED })))
			.status,
		403,
	);
});

test('admin api needs the admin token', async (t) => {
	const get = await serve(t, {
		GVM_WEBDRIVER_AUTH_TOKENS: CLIENT,
		GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN,
	});

	assert.equal((await get('/tokens')).status, 401);
	assert.equal((await get('/tokens', bearer(CLIENT))).status, 403);
	assert.equal((await get('/tokens', bearer(ADMIN))).status, 200);
});

test('admin adds, rotates and deletes named tokens', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN });
	const put = (name: string, token: string) =>
		get(`/tokens/${name}`, bearer(ADMIN, { method: 'PUT', body: token }));

	assert.equal((await get('/render', bearer(NAMED))).status, 401);

	assert.equal((await put('friend', NAMED)).status, 204);
	assert.equal((await get('/render', bearer(NAMED))).status, 200);

	assert.equal((await put('friend', ROTATED)).status, 204);
	assert.equal((await get('/render', bearer(NAMED))).status, 401);
	assert.equal((await get('/render', bearer(ROTATED))).status, 200);

	const del = await get('/tokens/friend', bearer(ADMIN, { method: 'DELETE' }));
	assert.equal(del.status, 204);
	assert.equal((await get('/render', bearer(ROTATED))).status, 401);
	assert.equal(
		(await get('/tokens/friend', bearer(ADMIN, { method: 'DELETE' }))).status,
		404,
	);
});

test('admin rejects bad names and short tokens', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN });
	const put = (name: string, token: string) =>
		get(`/tokens/${name}`, bearer(ADMIN, { method: 'PUT', body: token }));

	assert.equal((await put('env-3', NAMED)).status, 400);
	assert.equal((await put('a%20b', NAMED)).status, 400);
	assert.equal((await put('x'.repeat(65), NAMED)).status, 400);
	assert.equal((await put('short', 's'.repeat(31))).status, 400);
	assert.equal((await put('spaced', `${NAMED} ${NAMED}`)).status, 400);
	assert.equal((await put('big', 'b'.repeat(8192))).status, 413);
});

test('admin lists names and sources, never tokens', async (t) => {
	const get = await serve(t, {
		GVM_WEBDRIVER_AUTH_TOKENS: `${CLIENT},second`,
		GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN,
	});
	await get('/tokens/friend', bearer(ADMIN, { method: 'PUT', body: NAMED }));

	const res = await get('/tokens', bearer(ADMIN));
	const text = await res.text();

	assert.deepEqual(JSON.parse(text), [
		{ name: 'env-0', source: 'env' },
		{ name: 'env-1', source: 'env' },
		{ name: 'friend', source: 'file' },
	]);
	assert.ok(!text.includes(CLIENT) && !text.includes(NAMED), text);
});

test('env tokens cannot be deleted', async (t) => {
	const get = await serve(t, {
		GVM_WEBDRIVER_AUTH_TOKENS: CLIENT,
		GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN,
	});

	const res = await get('/tokens/env-0', bearer(ADMIN, { method: 'DELETE' }));
	assert.equal(res.status, 409);
	assert.equal((await get('/render', bearer(CLIENT))).status, 200);
});

test('named tokens survive a restart through the tokens file', async (t) => {
	const file = tempFile(t);
	const env = {
		GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN,
		GVM_WEBDRIVER_AUTH_TOKENS_FILE: file,
	};

	const first = await serve(t, env);
	await first('/tokens/friend', bearer(ADMIN, { method: 'PUT', body: NAMED }));
	await first('/tokens/gone', bearer(ADMIN, { method: 'PUT', body: ROTATED }));
	await first('/tokens/gone', bearer(ADMIN, { method: 'DELETE' }));

	const stored = fs.readFileSync(file, 'utf8');
	assert.ok(!stored.includes(NAMED) && !stored.includes(ROTATED), stored);
	assert.deepEqual(fs.readdirSync(path.dirname(file)), ['tokens.json']);

	const second = await serve(t, env);
	assert.equal((await second('/render', bearer(NAMED))).status, 200);
	assert.equal((await second('/render', bearer(ROTATED))).status, 401);
});

test('a missing tokens file is an empty set that enables auth', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_AUTH_TOKENS_FILE: tempFile(t) });
	assert.equal((await get('/render')).status, 401);
});

test('a corrupt tokens file refuses to start', (t) => {
	const file = tempFile(t);
	for (const contents of [
		'not json',
		'[]',
		'{"friend": "not-a-digest"}',
		`{"env-0": "${'0'.repeat(64)}"}`,
	]) {
		fs.writeFileSync(file, contents);
		assert.throws(
			() => Auth.fromEnv({ GVM_WEBDRIVER_AUTH_TOKENS_FILE: file }),
			/GVM_WEBDRIVER_AUTH_TOKENS_FILE .* is corrupt/,
			contents,
		);
	}
});

test('an admin hanging up mid-token leaves the sidecar serving', async (t) => {
	const get = await serve(t, { GVM_WEBDRIVER_ADMIN_TOKEN: ADMIN });
	const port = new URL((await get('/')).url).port;

	const req = http.request({
		host: '127.0.0.1',
		port,
		method: 'PUT',
		path: '/tokens/friend',
		headers: { Authorization: `Bearer ${ADMIN}`, 'Content-Length': 100 },
	});
	req.on('error', () => {});
	req.write('partial');
	await new Promise((resolve) => setTimeout(resolve, 50));
	req.destroy();
	await new Promise((resolve) => setTimeout(resolve, 50));

	assert.equal((await get('/tokens', bearer(ADMIN))).status, 200);
});

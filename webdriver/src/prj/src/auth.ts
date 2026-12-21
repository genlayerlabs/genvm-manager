import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import type http from 'node:http';

import * as logger from './logging.ts';

export const DEFAULT_HEALTHCHECK_URL =
	'https://test-server.genlayer.com/static/genvm/hello.html';

const NAME_RE = /^[A-Za-z0-9._-]{1,64}$/;
const ENV_PREFIX = 'env-';
const MIN_TOKEN_LENGTH = 32;
const MAX_TOKEN_BODY_BYTES = 4096;
const DIGEST_RE = /^[0-9a-f]{64}$/;

export interface Config {
	enabled: boolean;
	clientTokens: string[];
	adminToken?: string;
	tokensFile?: string;
	healthcheckUrl: string;
}

export function configFromEnv(env: NodeJS.ProcessEnv = process.env): Config {
	const clientTokens = (env['GVM_WEBDRIVER_AUTH_TOKENS'] ?? '')
		.split(',')
		.map((t) => t.trim())
		.filter((t) => t !== '');
	return {
		enabled: [
			'GVM_WEBDRIVER_AUTH_TOKENS',
			'GVM_WEBDRIVER_ADMIN_TOKEN',
			'GVM_WEBDRIVER_AUTH_TOKENS_FILE',
		].some((name) => !!env[name]),
		clientTokens,
		...(env['GVM_WEBDRIVER_ADMIN_TOKEN']
			? { adminToken: env['GVM_WEBDRIVER_ADMIN_TOKEN'] }
			: {}),
		...(env['GVM_WEBDRIVER_AUTH_TOKENS_FILE']
			? { tokensFile: env['GVM_WEBDRIVER_AUTH_TOKENS_FILE'] }
			: {}),
		healthcheckUrl:
			env['GVM_WEBDRIVER_HEALTHCHECK_URL'] || DEFAULT_HEALTHCHECK_URL,
	};
}

function digest(token: string): Buffer {
	return crypto.createHash('sha256').update(token, 'utf8').digest();
}

function bearer(req: http.IncomingMessage): string | undefined {
	const match = /^Bearer[ \t]+(\S+)[ \t]*$/i.exec(
		req.headers.authorization ?? '',
	);
	return match?.[1];
}

/** Reads the persisted name -> sha256 hex map; a missing file is empty */
function loadTokensFile(file: string): Map<string, Buffer> {
	let raw: string;
	try {
		raw = fs.readFileSync(file, 'utf8');
	} catch (e) {
		if ((e as NodeJS.ErrnoException).code === 'ENOENT') {
			return new Map();
		}
		throw e;
	}
	const corrupt = (why: string) =>
		new Error(`GVM_WEBDRIVER_AUTH_TOKENS_FILE ${file} is corrupt: ${why}`);
	let parsed: unknown;
	try {
		parsed = JSON.parse(raw);
	} catch {
		throw corrupt('invalid JSON');
	}
	if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
		throw corrupt('expected a JSON object of name to sha256 hex');
	}
	const tokens = new Map<string, Buffer>();
	for (const [name, hex] of Object.entries(parsed)) {
		if (!NAME_RE.test(name) || name.startsWith(ENV_PREFIX)) {
			throw corrupt(`invalid token name ${JSON.stringify(name)}`);
		}
		if (typeof hex !== 'string' || !DIGEST_RE.test(hex)) {
			throw corrupt(`token ${JSON.stringify(name)} is not a sha256 hex digest`);
		}
		tokens.set(name, Buffer.from(hex, 'hex'));
	}
	return tokens;
}

function saveTokensFile(file: string, tokens: Map<string, Buffer>): void {
	const contents = JSON.stringify(
		Object.fromEntries(
			[...tokens].map(([name, hash]) => [name, hash.toString('hex')]),
		),
		null,
		'\t',
	);
	const tmp = path.join(
		path.dirname(file),
		`.${path.basename(file)}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`,
	);
	try {
		const fd = fs.openSync(tmp, 'wx', 0o600);
		try {
			// unlike `writeSync`, loops over short writes
			fs.writeFileSync(fd, contents + '\n');
			fs.fsyncSync(fd);
		} finally {
			fs.closeSync(fd);
		}
		fs.renameSync(tmp, file);
	} catch (e) {
		fs.rmSync(tmp, { force: true });
		throw e;
	}
}

function respond(
	res: http.ServerResponse,
	status: number,
	body?: string,
	headers: http.OutgoingHttpHeaders = {},
): void {
	if (body === undefined) {
		res.writeHead(status, headers);
		res.end();
	} else {
		res.writeHead(status, { 'Content-Type': 'text/plain', ...headers });
		res.end(body);
	}
}

type Role = 'client' | 'admin';

/**
 * Bearer-token gate in front of the sidecar's endpoints. Disabled unless one of
 * its env vars is set, in which case `handle` never answers anything
 */
export class Auth {
	readonly enabled: boolean;
	readonly #healthcheckUrl: string;
	readonly #adminToken: Buffer | undefined;
	readonly #envTokens: Map<string, Buffer>;
	readonly #tokensFile: string | undefined;
	#namedTokens: Map<string, Buffer>;

	/** Throws on a corrupt tokens file */
	constructor(config: Config) {
		this.enabled = config.enabled;
		this.#healthcheckUrl = config.healthcheckUrl;
		this.#adminToken =
			config.adminToken !== undefined ? digest(config.adminToken) : undefined;
		this.#envTokens = new Map(
			config.clientTokens.map((t, i) => [`${ENV_PREFIX}${i}`, digest(t)]),
		);
		this.#tokensFile = config.tokensFile;
		this.#namedTokens =
			config.tokensFile !== undefined
				? loadTokensFile(config.tokensFile)
				: new Map();
	}

	static fromEnv(env: NodeJS.ProcessEnv = process.env): Auth {
		const auth = new Auth(configFromEnv(env));
		if (auth.enabled) {
			logger.log('info', 'auth enabled', {
				envTokens: auth.#envTokens.size,
				namedTokens: auth.#namedTokens.size,
				admin: auth.#adminToken !== undefined,
				tokensFile: auth.#tokensFile ?? null,
			});
			if (
				auth.#adminToken === undefined &&
				auth.#envTokens.size + auth.#namedTokens.size === 0
			) {
				logger.log(
					'warn',
					'auth enabled without any token: every request except the healthcheck probe is rejected',
				);
			}
		}
		return auth;
	}

	#roleOf(token: string | undefined): Role | undefined {
		if (token === undefined) {
			return undefined;
		}
		const presented = digest(token);
		if (
			this.#adminToken !== undefined &&
			crypto.timingSafeEqual(presented, this.#adminToken)
		) {
			return 'admin';
		}
		let found = false;
		for (const known of [
			...this.#envTokens.values(),
			...this.#namedTokens.values(),
		]) {
			found = crypto.timingSafeEqual(presented, known) || found;
		}
		return found ? 'client' : undefined;
	}

	/** Whether the token grants what a client may do; any does while auth is off */
	accepts(token: string | undefined): boolean {
		return !this.enabled || this.#roleOf(token) !== undefined;
	}
	/**
	 * Rejects an unauthorized request or serves the admin API. Returns whether
	 * it answered; when false, the caller serves the request as usual
	 */
	async handle(
		req: http.IncomingMessage,
		res: http.ServerResponse,
		url: URL,
	): Promise<boolean> {
		if (!this.enabled) {
			return false;
		}
		const pathname = url.pathname;
		const role = this.#roleOf(bearer(req));
		const reject = (status: 401 | 403, reason: string) => {
			logger.log('warn', 'auth rejected', {
				method: req.method,
				path: pathname,
				reason,
				remote: req.socket.remoteAddress ?? null,
			});
			if (status === 401) {
				respond(res, 401, 'unauthorized', { 'WWW-Authenticate': 'Bearer' });
			} else {
				respond(res, 403, 'forbidden');
			}
			return true;
		};
		const demand = (needed: Role) => {
			if (role === undefined) {
				return reject(
					401,
					req.headers.authorization === undefined ? 'missing' : 'invalid',
				);
			}
			if (needed === 'admin' && role !== 'admin') {
				return reject(403, 'not admin');
			}
			return false;
		};

		if (pathname === '/tokens' || pathname.startsWith('/tokens/')) {
			if (this.#adminToken === undefined) {
				return reject(403, 'admin api disabled');
			}
			if (demand('admin')) {
				return true;
			}
			await this.#serveAdmin(req, res, pathname);
			return true;
		}
		if (pathname === '/render') {
			return demand('client');
		}
		if (pathname === '/healthcheck') {
			if (url.searchParams.get('url') === this.#healthcheckUrl) {
				return false;
			}
			return demand('client');
		}
		if (pathname === '/log-level') {
			if (req.method === 'POST' && this.#adminToken !== undefined) {
				return demand('admin');
			}
			return demand('client');
		}
		return false;
	}

	async #serveAdmin(
		req: http.IncomingMessage,
		res: http.ServerResponse,
		pathname: string,
	): Promise<void> {
		if (pathname === '/tokens') {
			if (req.method !== 'GET') {
				respond(res, 405, 'method not allowed', { Allow: 'GET' });
				return;
			}
			const list = [
				...[...this.#envTokens.keys()].map((name) => ({ name, source: 'env' })),
				...[...this.#namedTokens.keys()]
					.sort()
					.map((name) => ({ name, source: 'file' })),
			];
			res.writeHead(200, { 'Content-Type': 'application/json' });
			res.end(JSON.stringify(list));
			return;
		}

		// Names are plain `[A-Za-z0-9._-]`, so an escaped one is never valid
		const name = pathname.slice('/tokens/'.length);
		if (req.method === 'PUT') {
			if (!NAME_RE.test(name) || name.startsWith(ENV_PREFIX)) {
				respond(
					res,
					400,
					`name must match ${NAME_RE.source} and not start with ${ENV_PREFIX}`,
				);
				return;
			}
			let body: string | undefined;
			try {
				body = await readBody(req, MAX_TOKEN_BODY_BYTES);
			} catch {
				// The client went away mid-body; nobody is left to answer
				req.destroy();
				return;
			}
			if (body === undefined) {
				respond(res, 413, 'token too large', { Connection: 'close' });
				return;
			}
			const token = body.trim();
			if (token.length < MIN_TOKEN_LENGTH || !/^[\x21-\x7e]+$/.test(token)) {
				respond(
					res,
					400,
					`token must be at least ${MIN_TOKEN_LENGTH} printable ASCII characters without spaces`,
				);
				return;
			}
			const rotated = this.#namedTokens.has(name);
			const next = new Map(this.#namedTokens).set(name, digest(token));
			if (!this.#commit(res, next)) {
				return;
			}
			logger.log('info', rotated ? 'token rotated' : 'token added', { name });
			respond(res, 204);
			return;
		}
		if (req.method === 'DELETE') {
			if (this.#envTokens.has(name)) {
				respond(res, 409, 'env tokens cannot be deleted');
				return;
			}
			if (!this.#namedTokens.has(name)) {
				respond(res, 404, 'no such token');
				return;
			}
			const next = new Map(this.#namedTokens);
			next.delete(name);
			if (!this.#commit(res, next)) {
				return;
			}
			logger.log('info', 'token deleted', { name });
			respond(res, 204);
			return;
		}
		respond(res, 405, 'method not allowed', { Allow: 'PUT, DELETE' });
	}

	/** Persists before swapping, so a failed write changes nothing */
	#commit(res: http.ServerResponse, next: Map<string, Buffer>): boolean {
		if (this.#tokensFile !== undefined) {
			try {
				saveTokensFile(this.#tokensFile, next);
			} catch (e) {
				logger.log('error', 'saving tokens file failed', {
					file: this.#tokensFile,
					error: (e as Error).message,
				});
				respond(res, 500, 'saving tokens failed');
				return false;
			}
		}
		this.#namedTokens = next;
		return true;
	}
}

async function readBody(
	req: http.IncomingMessage,
	limit: number,
): Promise<string | undefined> {
	const chunks: Buffer[] = [];
	let size = 0;
	for await (const chunk of req) {
		size += (chunk as Buffer).length;
		if (size > limit) {
			return undefined;
		}
		chunks.push(chunk as Buffer);
	}
	return Buffer.concat(chunks).toString('utf8');
}

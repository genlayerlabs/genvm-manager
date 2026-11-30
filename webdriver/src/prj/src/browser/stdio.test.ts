// genvm-tool-test-tags: feature-web-render

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { test } from 'node:test';
import puppeteer from 'puppeteer-core';

import { drainOutput } from './stdio.js';

const executablePath = process.env.GVM_WEBDRIVER_CHROME_EXECUTABLE;

// Far above any pipe or socket buffer, so the writer blocks unless drained
const FLOOD_BYTES = 16 * 1024 * 1024;
// Chromium's verbose log is slower; this is still several socket buffers
const CHROMIUM_LOG_BYTES = 1024 * 1024;

test(
	'a drained child never blocks on a full stderr or stdout',
	{
		timeout: 20_000,
	},
	async (t) => {
		const child = spawn(
			process.execPath,
			[
				'-e',
				`const fs = require('fs');
			const chunk = Buffer.alloc(64 * 1024, 120);
			for (let n = 0; n < ${FLOOD_BYTES}; n += chunk.length) {
				fs.writeSync(2, chunk);
				fs.writeSync(1, chunk);
			}`,
			],
			{ stdio: ['ignore', 'pipe', 'pipe'] },
		);
		t.after(() => child.kill('SIGKILL'));
		// A reader that detached and left the streams paused
		child.stderr.pause();
		child.stdout.pause();

		drainOutput(child);
		// A later pause, e.g. from a reader closing, must not stall it again
		child.stderr.pause();

		const [code] = await once(child, 'exit');
		assert.equal(code, 0);
	},
);

test(
	'Chromium keeps answering CDP while flooding stderr',
	{
		skip:
			!executablePath &&
			'set GVM_WEBDRIVER_CHROME_EXECUTABLE to run Chromium coverage',
		timeout: 120_000,
	},
	async (t) => {
		const browser = await puppeteer.launch({
			executablePath: executablePath!,
			headless: true,
			protocolTimeout: 10_000,
			args: [
				'--no-sandbox',
				'--no-zygote',
				'--disable-gpu',
				'--enable-logging=stderr',
				'--v=1',
			],
		});
		t.after(() => browser.close());
		const child = browser.process()!;
		child.stderr!.pause();
		drainOutput(child);

		let logged = 0;
		child.stderr!.on('data', (chunk: Buffer) => (logged += chunk.length));
		const deadline = Date.now() + 90_000;
		while (logged < CHROMIUM_LOG_BYTES && Date.now() < deadline) {
			const context = await browser.createBrowserContext();
			const page = await context.newPage();
			await page.goto('data:text/html,<p>flood</p>');
			await context.close();
		}
		assert.ok(
			logged >= CHROMIUM_LOG_BYTES,
			`Chromium logged only ${logged} bytes`,
		);
	},
);

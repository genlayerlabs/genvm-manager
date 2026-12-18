/**
 * Pages written to hold or bloat a render, run against a real Chromium.
 *
 * Every page is a `data:` URL, so nothing leaves the process and the SSRF
 * guard has nothing to block. Each case bounds the render by wall-clock time
 * and checks that the browser still serves an ordinary page afterwards.
 */

// genvm-tool-test-tags: feature-web-render

import assert from 'node:assert/strict';
import { test } from 'node:test';
import puppeteer from 'puppeteer-core';
import type * as pup from 'puppeteer-core';

import { renderPageWithBrowser, type RenderOptions } from './render.ts';

const executablePath = process.env.GVM_WEBDRIVER_CHROME_EXECUTABLE;

const LOAD_TIMEOUT_MS = 3_000;
const EXTRACTION_BUDGET_MS = 2_000;
// Slack for page setup and teardown on a loaded machine
const SLACK_MS = 5_000;
// Far above the render budget, so only the deadline can end these renders
const SPIN_SEC = 60;

const LOREM = 'ordinary control paragraph. '.repeat(50);

function page(body: string, head = ''): string {
	return (
		'data:text/html,' +
		encodeURIComponent(
			`<!doctype html><html><head>${head}</head><body>${body}</body></html>`,
		)
	);
}

function spin(sec: number): string {
	return `var e=Date.now()+${sec}*1000;while(Date.now()<e){}`;
}

const PAGES = {
	control: page(`<p>${LOREM}</p>`),
	spinBeforeDomContentLoaded: page(
		`<p>${LOREM}</p>`,
		`<script>${spin(SPIN_SEC)}</script>`,
	),
	spinOnLoad: page(
		`<p>${LOREM}</p>`,
		`<script>addEventListener('load',function(){${spin(SPIN_SEC)}})</script>`,
	),
	heapThenSpin: page(
		`<p>${LOREM}</p>`,
		`<script>addEventListener('load',function(){
			window.sink=[];for(var i=0;i<40;i++){sink.push(new Array(1250000).fill(7.5))}
			${spin(SPIN_SEC)}
		})</script>`,
	),
	largeText: textNode(4 * 1024 * 1024),
	hugeText: textNode(64 * 1024 * 1024),
};

function textNode(chars: number): string {
	return page(
		'<p id=t></p>',
		`<script>addEventListener('DOMContentLoaded',function(){
			document.getElementById('t').textContent='A'.repeat(${chars})
		})</script>`,
	);
}

const OPTIONS: RenderOptions = {
	loadTimeout: LOAD_TIMEOUT_MS,
	extractionBudgetMs: EXTRACTION_BUDGET_MS,
};

test(
	'hostile pages are bounded in time and size',
	{
		skip:
			!executablePath &&
			'set GVM_WEBDRIVER_CHROME_EXECUTABLE to run Chromium coverage',
		timeout: 300_000,
	},
	async (t) => {
		const browser = await puppeteer.launch({
			headless: true,
			executablePath: executablePath!,
			// Production's default, well above every budget below
			protocolTimeout: 90_000,
			args: [
				'--no-sandbox',
				'--disable-dev-shm-usage',
				'--disable-gpu',
				'--enable-precise-memory-info',
				'--js-flags=--max-old-space-size=1024',
				'--renderer-process-limit=4',
			],
		});
		t.after(() => browser.close());

		async function render(url: string, options: RenderOptions = {}) {
			const started = Date.now();
			const result = await renderPageWithBrowser(browser, url, 'text', {
				...OPTIONS,
				...options,
			});
			return { ...result, ms: Date.now() - started };
		}

		async function assertBrowserStillServes(b: pup.Browser) {
			const contexts = b.browserContexts().length;
			const control = await render(PAGES.control);
			assert.equal(control.status, 200);
			assert.ok(control.ms < SLACK_MS, `control took ${control.ms}ms`);
			assert.equal(b.browserContexts().length, contexts);
		}

		await t.test('an ordinary page renders', async () => {
			const r = await render(PAGES.control);
			assert.equal(r.status, 200);
			assert.match(r.body, /ordinary control paragraph/);
		});

		const deadline = LOAD_TIMEOUT_MS + EXTRACTION_BUDGET_MS + SLACK_MS;

		await t.test('a spin before DOMContentLoaded is cut off', async () => {
			const r = await render(PAGES.spinBeforeDomContentLoaded);
			assert.equal(r.status, 408);
			assert.ok(r.ms < deadline, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});

		await t.test('a spin on load is cut off during extraction', async () => {
			const r = await render(PAGES.spinOnLoad);
			assert.equal(r.status, 408);
			assert.ok(r.ms < deadline, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});

		await t.test('a spin after waitAfterLoaded is still bounded', async () => {
			const r = await render(PAGES.spinOnLoad, { waitAfterLoaded: 1 });
			assert.equal(r.status, 408);
			assert.ok(r.ms < deadline + 1_000, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});

		await t.test('heap growth hidden behind a spin is bounded', async () => {
			const r = await render(PAGES.heapThenSpin, { maxPageHeapMB: 256 });
			assert.ok([408, 507].includes(r.status), `status ${r.status}`);
			assert.ok(r.ms < deadline, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});

		await t.test('a large text node is refused inside the page', async () => {
			const r = await render(PAGES.largeText, { maxResponseChars: 1 << 20 });
			assert.equal(r.status, 507);
			assert.ok(r.ms < deadline, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});

		// Laying out 64M characters can outlast the budget before the size check
		// runs; either way the render ends on time
		await t.test('a huge text node is bounded', async () => {
			const r = await render(PAGES.hugeText, { maxResponseChars: 1 << 20 });
			assert.ok([408, 507].includes(r.status), `status ${r.status}`);
			assert.ok(r.ms < deadline, `returned after ${r.ms}ms`);
			await assertBrowserStillServes(browser);
		});
	},
);

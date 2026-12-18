/**
 * Time bounds of a render, against a faked browser. The maximum load timeout is
 * read at module load, so it is set before `render.ts` is imported.
 */

// genvm-tool-test-tags: feature-web-render

import { test } from 'node:test';
import assert from 'node:assert/strict';
import type * as pup from 'puppeteer-core';

process.env.GVM_WEBDRIVER_MAX_LOAD_TIMEOUT = '5s';
const { renderPageWithBrowser } = await import('./render.ts');

/** A browser whose navigation never settles, recording the timeout it got */
function browserThatNeverLoads(): {
	browser: pup.Browser;
	gotoTimeouts: number[];
} {
	const gotoTimeouts: number[] = [];
	const page = {
		setRequestInterception: async () => {},
		goto: (_url: string, options: { timeout: number }) => {
			gotoTimeouts.push(options.timeout);
			return new Promise(() => {});
		},
		evaluate: async () => 0,
		close: async () => {},
		on: () => {},
		off: () => {},
		setViewport: () => {},
	};
	const browser = {
		createBrowserContext: async () => ({
			newPage: async () => page,
			close: async () => {},
			on: () => {},
		}),
	} as unknown as pup.Browser;
	return { browser, gotoTimeouts };
}

for (const loadTimeout of [undefined, 0, -1, NaN, 30_000]) {
	test(`loadTimeout ${loadTimeout} never exceeds the configured maximum`, async () => {
		const { browser, gotoTimeouts } = browserThatNeverLoads();

		const result = await renderPageWithBrowser(
			browser,
			'https://example.com/',
			'text',
			{
				...(loadTimeout === undefined ? {} : { loadTimeout }),
				extractionBudgetMs: 1,
			},
		);

		assert.deepEqual(gotoTimeouts, [5_000]);
		assert.equal(result.status, 408);
	});
}

// The body reaches the contract, so operator configuration must not show in it
test('the deadline message does not depend on configured budgets', async () => {
	const bodies = [];
	for (const extractionBudgetMs of [1, 7]) {
		const { browser } = browserThatNeverLoads();
		const result = await renderPageWithBrowser(
			browser,
			'https://example.com/',
			'text',
			{ loadTimeout: 10, extractionBudgetMs },
		);
		assert.equal(result.status, 408);
		bodies.push(result.body);
	}
	assert.equal(bodies[0], bodies[1]);
});

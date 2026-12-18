import type { ChildProcess } from 'node:child_process';
import type { Readable } from 'node:stream';

/**
 * Keeps the child's stdout and stderr flowing for its whole lifetime.
 *
 * Chromium writes its logs synchronously: once a pipe fills, its main thread
 * blocks in `write` and stops serving CDP. Whoever reads the output, Puppeteer
 * included, may pause the stream at any moment, so every pause is undone and
 * output nobody consumes is discarded.
 */
export function drainOutput(child: ChildProcess): void {
	for (const stream of [child.stdout, child.stderr]) {
		if (stream) {
			keepFlowing(stream);
		}
	}
}

function keepFlowing(stream: Readable): void {
	stream.on('pause', () => stream.resume());
	stream.resume();
}

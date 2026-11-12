import { Code } from '@connectrpc/connect';
import { error } from '@sveltejs/kit';
import { PAGE_MESSAGES } from '#lib/page-messages.js';
import { pageStatus, rpcCode, rpcOf } from '#lib/server/rpc.js';
import { parseTaskId } from '../task-id.js';
import type { RequestHandler } from './$types';

function refuse(err: unknown): never {
	const code = rpcCode(err);
	if (code === Code.Unauthenticated) error(401, 'Sign in again.');
	const status = pageStatus(code);
	error(status, PAGE_MESSAGES[status]);
}

/**
 * Streams one shell command's live output as plain text until the server ends it.
 *
 * A failure before the first chunk is an HTTP error by gRPC code; a failure
 * after it errors the body, so the client sees an interrupted stream.
 */
export const GET = (async ({ locals, params, url, request }) => {
	const commandId = parseTaskId(url.searchParams.get('task'));
	if (commandId === undefined) error(400, 'Bad task id');
	const chunks = rpcOf(locals, url)
		.read()
		.jobs.streamShellLog({ jobId: params.id, commandId, fromSeq: 0 }, { signal: request.signal });
	const it = chunks[Symbol.asyncIterator]();
	let first: IteratorResult<{ bytes: Uint8Array }>;
	try {
		first = await it.next();
	} catch (err) {
		refuse(err);
	}
	const body = new ReadableStream<Uint8Array>({
		start(controller) {
			if (first.done !== true) controller.enqueue(first.value.bytes);
		},
		async pull(controller) {
			try {
				const next = await it.next();
				if (next.done === true) controller.close();
				else controller.enqueue(next.value.bytes);
			} catch {
				controller.error(new Error('stream interrupted'));
			}
		},
		async cancel() {
			await it.return?.();
		}
	});
	return new Response(body, {
		headers: { 'content-type': 'text/plain; charset=utf-8', 'cache-control': 'no-store' }
	});
}) satisfies RequestHandler;

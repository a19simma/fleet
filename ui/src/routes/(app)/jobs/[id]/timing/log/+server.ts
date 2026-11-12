import { error } from '@sveltejs/kit';
import { rpcOf } from '#lib/server/rpc.js';
import { parseTaskId } from '../task-id.js';
import type { RequestHandler } from './$types';

/** Streams one shell command's live output as plain text until the server ends it. */
export const GET = (({ locals, params, url, request }) => {
	const commandId = parseTaskId(url.searchParams.get('task'));
	if (commandId === undefined) error(400, 'Bad task id');
	const chunks = rpcOf(locals)
		.read()
		.jobs.streamShellLog({ jobId: params.id, commandId, fromSeq: 0 }, { signal: request.signal });
	const it = chunks[Symbol.asyncIterator]();
	const body = new ReadableStream<Uint8Array>({
		async pull(controller) {
			try {
				const next = await it.next();
				if (next.done === true) controller.close();
				else controller.enqueue(next.value.bytes);
			} catch {
				controller.close();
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

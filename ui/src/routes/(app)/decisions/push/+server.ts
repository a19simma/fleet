import { Code } from '@connectrpc/connect';
import { error, json } from '@sveltejs/kit';
import { CSRF_REQUEST_HEADER } from '#lib/server/handle.js';
import { call, requireSession, rpcCode, rpcOf } from '#lib/server/rpc.js';
import type { RequestHandler } from './$types';

const REFUSED: ReadonlyMap<Code, 400 | 409 | 429> = new Map([
	[Code.InvalidArgument, 400],
	[Code.FailedPrecondition, 409],
	[Code.ResourceExhausted, 429]
]);

async function body(request: Request): Promise<Record<string, unknown>> {
	const parsed: unknown = await request.json().catch(() => undefined);
	if (typeof parsed !== 'object' || parsed === null) error(400, 'Bad request');
	return parsed as Record<string, unknown>;
}

function text(value: unknown): string {
	return typeof value === 'string' ? value : '';
}

async function refusing<T>(p: Promise<T>): Promise<T> {
	try {
		return await p;
	} catch (err) {
		const status = REFUSED.get(rpcCode(err));
		if (status !== undefined) error(status, 'Push subscription refused');
		return call(Promise.reject(err));
	}
}

/** Stores this device's push subscription for the signed-in user. */
export const POST: RequestHandler = async ({ locals, url, request }) => {
	const csrf = request.headers.get(CSRF_REQUEST_HEADER) ?? '';
	requireSession(locals, url);
	const sub = await body(request);
	const keys = typeof sub.keys === 'object' && sub.keys !== null ? (sub.keys as Record<string, unknown>) : {};
	await refusing(
		rpcOf(locals, url)
			.write(csrf)
			.push.subscribe({ endpoint: text(sub.endpoint), p256dh: text(keys.p256dh), auth: text(keys.auth) })
	);
	return json({}, { status: 201 });
};

/** Drops this device's push subscription. */
export const DELETE: RequestHandler = async ({ locals, url, request }) => {
	const csrf = request.headers.get(CSRF_REQUEST_HEADER) ?? '';
	requireSession(locals, url);
	const sub = await body(request);
	await refusing(
		rpcOf(locals, url)
			.write(csrf)
			.push.unsubscribe({ endpoint: text(sub.endpoint) })
	);
	return json({});
};

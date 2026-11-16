import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { isHttpError } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { ShellStatus, StreamShellLogChunkSchema, type StreamShellLogRequest } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn, testEvent } from '#lib/server/testing.js';
import { GET } from './+server.js';

type Event = Parameters<typeof GET>[0];
const enc = new TextEncoder();

function event(query: string, chunks: string[], fail: Code | undefined = undefined) {
	const seen: StreamShellLogRequest[] = [];
	const rpc = fakeRpc({
		jobs: {
			streamShellLog: (req) => {
				seen.push(req as StreamShellLogRequest);
				return (async function* () {
					let seq = 0;
					for (const c of chunks) {
						yield create(StreamShellLogChunkSchema, { commandId: 't1', seq: seq++, bytes: enc.encode(c), status: ShellStatus.RUNNING });
					}
					if (fail !== undefined) throw new ConnectError('secret upstream text', fail);
				})();
			}
		}
	});
	const ev = testEvent<Event>(`/jobs/j-1/timing/log${query}`, { locals: signedIn(rpc), params: { id: 'j-1' } });
	return { ev, seen };
}

describe('shell log stream', () => {
	it('pipes chunk bytes as plain text from seq 0', async () => {
		const { ev, seen } = event('?task=t1', ['ab', 'c\n']);
		const res = await GET(ev);
		expect(res.headers.get('content-type')).toBe('text/plain; charset=utf-8');
		expect(res.headers.get('cache-control')).toBe('no-store');
		expect(await res.text()).toBe('abc\n');
		expect(seen[0]).toMatchObject({ jobId: 'j-1', commandId: 't1', fromSeq: 0 });
	});

	it('errors the body after the first chunk so the client sees an interruption', async () => {
		const { ev } = event('?task=t1', ['x', 'y'], Code.Internal);
		const res = await GET(ev);
		expect(res.status).toBe(200);
		const err = await res.text().then(
			() => undefined,
			(e: unknown) => e
		);
		expect(err).toBeInstanceOf(Error);
		expect(String(err)).not.toContain('secret');
	});

	it.each([
		[Code.NotFound, 404],
		[Code.PermissionDenied, 403],
		[Code.Unavailable, 503],
		[Code.Internal, 500],
		[Code.Unauthenticated, 401]
	])('maps a failure before the first chunk (code %i) to %i without RPC text', async (code, status) => {
		const { ev } = event('?task=t1', [], code);
		const err = await Promise.resolve()
			.then(() => GET(ev))
			.catch((e: unknown) => e);
		expect(isHttpError(err, status)).toBe(true);
		expect(JSON.stringify(err)).not.toContain('secret');
	});

	it('ends cleanly with an empty body when the stream ends at once', async () => {
		const res = await GET(event('?task=t1', []).ev);
		expect(res.status).toBe(200);
		expect(await res.text()).toBe('');
	});

	it('refuses a malformed task id with a fixed 400', async () => {
		for (const q of ['', '?task=', '?task=a%2Fb', `?task=${'a'.repeat(65)}`, '?task=a%0Ab']) {
			const err = await Promise.resolve()
				.then(() => GET(event(q, []).ev))
				.catch((e: unknown) => e);
			expect(isHttpError(err, 400), q).toBe(true);
		}
	});
});

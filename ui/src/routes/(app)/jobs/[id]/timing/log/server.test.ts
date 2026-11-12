import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { isHttpError } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { ShellStatus, StreamShellLogChunkSchema, type StreamShellLogRequest } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn } from '#lib/server/testing.js';
import { GET } from './+server.js';

type Event = Parameters<typeof GET>[0];
const enc = new TextEncoder();

function event(query: string, chunks: string[], fail = false) {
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
					if (fail) throw new ConnectError('secret upstream text', Code.Internal);
				})();
			}
		}
	});
	const ev = {
		locals: signedIn(rpc),
		params: { id: 'j-1' },
		url: new URL(`http://ui.test/jobs/j-1/timing/log${query}`),
		request: new Request('http://ui.test/x')
	} as unknown as Event;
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

	it('ends the body without the upstream text on a stream error', async () => {
		const { ev } = event('?task=t1', ['x'], true);
		const text = await (await GET(ev)).text().catch(() => 'errored');
		expect(text).not.toContain('secret');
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

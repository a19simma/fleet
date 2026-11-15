import { create, fromBinary, toBinary } from '@bufbuild/protobuf';
import { describe, expect, test } from 'vitest';
import { FollowRequestSchema, FollowResponseSchema, ShellStatus as PbStatus } from '../gen/log_pb.js';
import { FollowError, ShellStatus, type FollowCode, type FollowFrame } from './follow.js';
import { connectFollowTransport, HTTP_FOLLOW_CODES } from './log-transport.js';

function envelope(flags: number, data: Uint8Array): Uint8Array {
	const out = new Uint8Array(5 + data.length);
	out[0] = flags;
	new DataView(out.buffer).setUint32(1, data.length);
	out.set(data, 5);
	return out;
}

function concat(parts: Uint8Array[]): Uint8Array {
	const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
	let at = 0;
	for (const p of parts) {
		out.set(p, at);
		at += p.length;
	}
	return out;
}

const chunkMsg = (seq: number, text: string, status: PbStatus) =>
	toBinary(FollowResponseSchema, create(FollowResponseSchema, { kind: { case: 'chunk', value: { commandId: 'c1', seq, bytes: new TextEncoder().encode(text), status } } }));
const heartbeatMsg = () => toBinary(FollowResponseSchema, create(FollowResponseSchema, { kind: { case: 'heartbeat', value: {} } }));
const end = (json: object) => envelope(2, new TextEncoder().encode(JSON.stringify(json)));

function streamReply(messages: Uint8Array[], trailer: object = {}): Response {
	const bodyBytes = concat([...messages.map((m) => envelope(0, m)), end(trailer)]);
	return new Response(bodyBytes, { status: 200, headers: { 'content-type': 'application/connect+proto' } });
}

interface Seen {
	url: string;
	method: string | undefined;
	contentType: string | null;
	body: Uint8Array;
}

function fakeFetch(reply: () => Response | Promise<Response>) {
	const seen: Seen[] = [];
	const fn = (async (input: RequestInfo | URL, init?: RequestInit) => {
		const raw = new Uint8Array(await new Response(init?.body ?? null).arrayBuffer());
		seen.push({ url: String(input), method: init?.method, contentType: new Headers(init?.headers).get('content-type'), body: raw });
		return reply();
	}) as typeof fetch;
	return { fn, seen };
}

async function collect(it: AsyncIterable<FollowFrame>): Promise<FollowFrame[]> {
	const out: FollowFrame[] = [];
	for await (const f of it) out.push(f);
	return out;
}

async function codeOf(it: AsyncIterable<FollowFrame>): Promise<FollowCode | string> {
	try {
		await collect(it);
	} catch (e) {
		return e instanceof FollowError ? e.code : `not FollowError: ${String(e)}`;
	}
	return 'no error';
}

const REQ = { jobId: '42', commandId: 'c:1', fromSeq: 7 };

describe('connect follow transport', () => {
	test('log_transport_posts_follow_request_binary', async () => {
		const f = fakeFetch(() => streamReply([]));
		await collect(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal));
		expect(f.seen).toHaveLength(1);
		const s = f.seen[0];
		expect(s?.url).toBe('http://fleet.test/poc.v1.LogService/Follow');
		expect(s?.method).toBe('POST');
		expect(s?.contentType).toBe('application/connect+proto');
		const req = fromBinary(FollowRequestSchema, (s?.body ?? new Uint8Array()).slice(5));
		expect({ jobId: req.jobId, commandId: req.commandId, fromSeq: req.fromSeq }).toEqual(REQ);
	});

	test('log_transport_decodes_chunks_and_heartbeats', async () => {
		const f = fakeFetch(() => streamReply([chunkMsg(7, 'hi', PbStatus.RUNNING), heartbeatMsg(), chunkMsg(8, '!', PbStatus.DONE)]));
		const frames = await collect(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal));
		expect(frames.map((x) => (x.kind === 'chunk' ? [x.seq, new TextDecoder().decode(x.bytes), x.status] : x.kind))).toEqual([
			[7, 'hi', ShellStatus.RUNNING],
			'heartbeat',
			[8, '!', ShellStatus.DONE]
		]);
	});

	test('log_transport_shell_status_values_match_proto', () => {
		expect([PbStatus.UNSPECIFIED, PbStatus.QUEUED, PbStatus.RUNNING, PbStatus.DONE, PbStatus.FAILED]).toEqual([
			ShellStatus.UNSPECIFIED,
			ShellStatus.QUEUED,
			ShellStatus.RUNNING,
			ShellStatus.DONE,
			ShellStatus.FAILED
		]);
	});

	for (const code of ['invalid_argument', 'unauthenticated', 'permission_denied', 'not_found', 'unavailable', 'internal'] as const) {
		test(`log_transport_in_stream_${code}`, async () => {
			const f = fakeFetch(() => streamReply([chunkMsg(1, 'x', PbStatus.RUNNING)], { error: { code, message: 'Fixed.' } }));
			expect(await codeOf(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal))).toBe(code);
		});
	}

	test('log_transport_unknown_in_stream_code_is_unavailable', async () => {
		const f = fakeFetch(() => streamReply([], { error: { code: 'resource_exhausted', message: 'x' } }));
		expect(await codeOf(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal))).toBe('unavailable');
	});

	for (const [status, code] of [
		[401, 'unauthenticated'],
		[403, 'permission_denied'],
		[503, 'unavailable'],
		[413, 'payload_too_large']
	] as const) {
		test(`log_transport_http_${status}`, async () => {
			const f = fakeFetch(() => new Response(JSON.stringify({ error: 'x' }), { status, headers: { 'content-type': 'application/json' } }));
			expect(await codeOf(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal))).toBe(code);
		});
	}

	test('log_transport_http_400_is_internal', async () => {
		const f = fakeFetch(() => new Response(JSON.stringify({ error: 'bad request' }), { status: 400, headers: { 'content-type': 'application/json' } }));
		expect(await codeOf(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal))).toBe('internal');
	});

	test('log_transport_http_table_is_exactly_four', () => {
		expect([...HTTP_FOLLOW_CODES.entries()]).toEqual([
			[401, 'unauthenticated'],
			[403, 'permission_denied'],
			[503, 'unavailable'],
			[413, 'payload_too_large']
		]);
	});

	test('log_transport_network_error_is_unavailable', async () => {
		const f = fakeFetch(() => Promise.reject(new TypeError('network')));
		expect(await codeOf(connectFollowTransport(f.fn, 'http://fleet.test')(REQ, new AbortController().signal))).toBe('unavailable');
	});
});

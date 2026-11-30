import { describe, expect, it } from 'vitest';
import { MAX_BODY_BYTES, MAX_EVENTS_PER_BATCH, SERVER_IP_BURST } from '#lib/telemetry/limits.js';
import { spanId, traceId } from '#lib/telemetry/ids.js';
import type { Forwarder } from './forward.js';
import { createIngest, disabledIngest } from './ingest.js';
import type { OtlpRequests } from './otlp.js';

const origin = new URL('https://fleet.example');

const event = (msg = 'boom') => ({ k: 'error', t: 1_700_000_000_000, name: 'Error', msg, route: '/decisions' });
const fetchEvent = () => ({
	k: 'fetch',
	t: 1_700_000_000_000,
	method: 'POST',
	route: '/decisions/push',
	status: 409,
	ms: 80,
	traceId: traceId(),
	spanId: spanId()
});

function rig(now = 1_700_000_000_000) {
	const sent: OtlpRequests[] = [];
	const forwarder: Forwarder = { submit: (r) => void sent.push(r) };
	return { sent, ingest: createIngest({ origin, forwarder, now: () => now }) };
}

function post(body: string, headers: Record<string, string> = { 'sec-fetch-site': 'same-origin' }): Request {
	return new Request('http://ui.test/telemetry', { method: 'POST', body, headers: { 'content-type': 'text/plain', ...headers } });
}

const batch = (events: unknown[]) => JSON.stringify({ v: 1, sid: 'b3f1c2d4-aaaa-bbbb', events });

describe('createIngest', () => {
	it('forwards a valid same-origin batch as OTLP and answers 204 with no body', async () => {
		const { sent, ingest } = rig();
		const res = await ingest(post(batch([fetchEvent(), event()])), '198.51.100.1');
		expect(res.status).toBe(204);
		expect(await res.text()).toBe('');
		expect(sent).toHaveLength(1);
		expect(sent[0]?.traces).toBeDefined();
	});

	it('accepts a matching Origin header when Sec-Fetch-Site is absent', async () => {
		const { sent, ingest } = rig();
		await ingest(post(batch([event()]), { origin: 'https://fleet.example' }), '198.51.100.1');
		expect(sent).toHaveLength(1);
	});

	it.each([
		['cross-site', { 'sec-fetch-site': 'cross-site' }],
		['foreign origin', { origin: 'https://evil.example' }],
		['no origin signal', {}]
	])('drops a %s request without forwarding', async (_name, headers) => {
		const { sent, ingest } = rig();
		const res = await ingest(post(batch([event()]), headers), '198.51.100.1');
		expect(res.status).toBe(204);
		expect(sent).toHaveLength(0);
	});

	it('drops a body over the cap, by header and by streamed size', async () => {
		const { sent, ingest } = rig();
		const big = batch([event('x'.repeat(MAX_BODY_BYTES))]);
		expect((await ingest(post(big), '198.51.100.1')).status).toBe(204);
		const streamed = new Request('http://ui.test/telemetry', {
			method: 'POST',
			headers: { 'sec-fetch-site': 'same-origin' },
			body: new ReadableStream({
				start(c) {
					c.enqueue(new TextEncoder().encode(big));
					c.close();
				}
			}),
			duplex: 'half'
		} as RequestInit);
		expect((await ingest(streamed, '198.51.100.1')).status).toBe(204);
		expect(sent).toHaveLength(0);
	});

	it.each([
		['malformed JSON', '{'],
		['wrong schema', JSON.stringify({ v: 1 })],
		['invalid UTF-8', '\u0000'],
		['too many events', batch(Array.from({ length: MAX_EVENTS_PER_BATCH + 1 }, () => event()))]
	])('drops %s', async (_name, body) => {
		const { sent, ingest } = rig();
		expect((await ingest(post(body), '198.51.100.1')).status).toBe(204);
		expect(sent).toHaveLength(0);
	});

	it('rate-limits one address and still serves another', async () => {
		const { sent, ingest } = rig();
		const events = Array.from({ length: SERVER_IP_BURST }, () => event());
		await ingest(post(batch(events)), '198.51.100.1');
		await ingest(post(batch([event()])), '198.51.100.1');
		expect(sent).toHaveLength(1);
		await ingest(post(batch([event()])), '198.51.100.2');
		expect(sent).toHaveLength(2);
	});

	it('never echoes client text in the answer', async () => {
		const { ingest } = rig();
		const res = await ingest(post('{"msg":"SECRET-PROMPT"'), '198.51.100.1');
		expect(await res.text()).not.toContain('SECRET-PROMPT');
	});

	it('answers 204 and forwards nothing when disabled', async () => {
		const res = await disabledIngest(post(batch([event()])), '198.51.100.1');
		expect(res.status).toBe(204);
	});
});

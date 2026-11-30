import { describe, expect, it, vi } from 'vitest';
import { FORWARD_BREAKER_MS, FORWARD_QUEUE_MAX } from '#lib/telemetry/limits.js';
import { createForwarder } from './forward.js';

const endpoint = new URL('http://alloy.test:4318');
const requests = (n: number) => ({ logs: { n }, traces: undefined });

function settle(): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, 20));
}

describe('createForwarder', () => {
	it('posts logs and traces to their OTLP paths', async () => {
		const calls: { url: string; body: string }[] = [];
		const fetchImpl = vi.fn((url: URL, init: RequestInit) => {
			calls.push({ url: url.href, body: String(init.body) });
			return Promise.resolve(new Response(null, { status: 200 }));
		});
		createForwarder({ endpoint, fetch: fetchImpl as unknown as typeof fetch, now: () => 0 }).submit({ logs: { a: 1 }, traces: { b: 2 } });
		await settle();
		expect(calls).toEqual([
			{ url: 'http://alloy.test:4318/v1/logs', body: '{"a":1}' },
			{ url: 'http://alloy.test:4318/v1/traces', body: '{"b":2}' }
		]);
	});

	it('opens the breaker after a failure and posts again once it closes', async () => {
		let t = 0;
		let fail = true;
		const fetchImpl = vi.fn(() => (fail ? Promise.reject(new Error('down')) : Promise.resolve(new Response(null, { status: 200 }))));
		const forwarder = createForwarder({ endpoint, fetch: fetchImpl as unknown as typeof fetch, now: () => t });
		forwarder.submit(requests(1));
		await settle();
		forwarder.submit(requests(2));
		await settle();
		expect(fetchImpl).toHaveBeenCalledTimes(1);
		t = FORWARD_BREAKER_MS + 1;
		fail = false;
		forwarder.submit(requests(3));
		await settle();
		expect(fetchImpl).toHaveBeenCalledTimes(2);
	});

	it('treats a non-2xx answer as a failure and never throws to the caller', async () => {
		const fetchImpl = vi.fn(() => Promise.resolve(new Response(null, { status: 503 })));
		const forwarder = createForwarder({ endpoint, fetch: fetchImpl as unknown as typeof fetch, now: () => 0 });
		expect(() => forwarder.submit(requests(1))).not.toThrow();
		await settle();
		forwarder.submit(requests(2));
		await settle();
		expect(fetchImpl).toHaveBeenCalledTimes(1);
	});

	it('drops only the job on a 4xx answer and keeps the breaker closed', async () => {
		const fetchImpl = vi.fn(() => Promise.resolve(new Response(null, { status: 400 })));
		const forwarder = createForwarder({ endpoint, fetch: fetchImpl as unknown as typeof fetch, now: () => 0 });
		forwarder.submit(requests(1));
		await settle();
		forwarder.submit(requests(2));
		await settle();
		expect(fetchImpl).toHaveBeenCalledTimes(2);
	});

	it('keeps a path prefix of the endpoint and refuses redirects', async () => {
		const fetchImpl = vi.fn(() => Promise.resolve(new Response(null, { status: 200 })));
		createForwarder({ endpoint: new URL('http://alloy.test:4318/otlp'), fetch: fetchImpl as unknown as typeof fetch, now: () => 0 }).submit(
			requests(1)
		);
		await settle();
		const calls = fetchImpl.mock.calls as unknown as [URL, RequestInit][];
		expect(calls[0]?.[0].href).toBe('http://alloy.test:4318/otlp/v1/logs');
		expect(calls[0]?.[1].redirect).toBe('manual');
	});

	it('drops the oldest jobs past the queue cap', async () => {
		const bodies: string[] = [];
		let release: () => void = () => undefined;
		const gate = new Promise<void>((resolve) => (release = resolve));
		const fetchImpl = vi.fn(async (_url: URL, init: RequestInit) => {
			bodies.push(String(init.body));
			await gate;
			return new Response(null, { status: 200 });
		});
		const forwarder = createForwarder({ endpoint, fetch: fetchImpl as unknown as typeof fetch, now: () => 0 });
		for (let i = 0; i <= FORWARD_QUEUE_MAX + 5; i += 1) forwarder.submit(requests(i));
		release();
		await settle();
		await settle();
		expect(bodies).toHaveLength(FORWARD_QUEUE_MAX + 1);
		expect(bodies[1]).toBe(JSON.stringify({ n: 6 }));
	});
});

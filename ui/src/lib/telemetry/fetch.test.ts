import { afterEach, describe, expect, it, vi } from 'vitest';
import { createTelemetry, useTelemetry, type Telemetry } from './client.js';
import { tracedFetch } from './fetch.js';

function collector(): { telemetry: Telemetry; recorded: Parameters<Telemetry['record']>[0][] } {
	const recorded: Parameters<Telemetry['record']>[0][] = [];
	const real = createTelemetry({
		transport: { post: () => Promise.resolve(204), beacon: () => true },
		now: Date.now,
		sessionId: 'b3f1c2d4-aaaa-bbbb',
		setTimer: () => undefined,
		clearTimer: () => undefined
	});
	return { telemetry: { ...real, record: (e) => void recorded.push(e) }, recorded };
}

afterEach(() => {
	useTelemetry(undefined);
	vi.unstubAllGlobals();
});

describe('tracedFetch', () => {
	it('records a 409 push failure with method, route and status, and sets traceparent', async () => {
		const { telemetry, recorded } = collector();
		useTelemetry(telemetry);
		const fetchMock = vi.fn<typeof fetch>(() => Promise.resolve(new Response('{"secret":"prompt text"}', { status: 409 })));
		vi.stubGlobal('fetch', fetchMock);
		const res = await tracedFetch('/decisions/push', {
			method: 'POST',
			body: '{"endpoint":"https://x"}',
			headers: { 'x-csrf-token': 't' }
		});
		expect(res.status).toBe(409);
		const init = fetchMock.mock.calls[0]?.[1];
		const headers = new Headers(init?.headers);
		expect(headers.get('x-csrf-token')).toBe('t');
		expect(headers.get('traceparent')).toMatch(/^00-[0-9a-f]{32}-[0-9a-f]{16}-01$/);
		expect(recorded).toHaveLength(1);
		expect(recorded[0]).toMatchObject({ k: 'fetch', method: 'POST', route: '/decisions/push', status: 409 });
		expect(JSON.stringify(recorded)).not.toContain('prompt text');
		expect(await res.text()).toContain('prompt text');
	});

	it('records a network failure as status 0 and rethrows the same error', async () => {
		const { telemetry, recorded } = collector();
		useTelemetry(telemetry);
		const boom = new TypeError('Failed to fetch');
		vi.stubGlobal('fetch', () => Promise.reject(boom));
		await expect(tracedFetch('/decisions/push')).rejects.toBe(boom);
		expect(recorded[0]).toMatchObject({ status: 0 });
	});

	it('records nothing for a success', async () => {
		const { telemetry, recorded } = collector();
		useTelemetry(telemetry);
		vi.stubGlobal('fetch', () => Promise.resolve(new Response('{}', { status: 200 })));
		await tracedFetch('/decisions/summary');
		expect(recorded).toHaveLength(0);
	});

	it.each(['/telemetry', 'https://other.example/x', '//other.example/x'])('is plain fetch for %s', async (url) => {
		const { telemetry, recorded } = collector();
		useTelemetry(telemetry);
		const fetchMock = vi.fn<typeof fetch>(() => Promise.resolve(new Response(null, { status: 500 })));
		vi.stubGlobal('fetch', fetchMock);
		await tracedFetch(url, { method: 'POST' });
		expect(new Headers(fetchMock.mock.calls[0]?.[1]?.headers).has('traceparent')).toBe(false);
		expect(recorded).toHaveLength(0);
	});

	it('is plain fetch when telemetry is off', async () => {
		const fetchMock = vi.fn<typeof fetch>(() => Promise.resolve(new Response(null, { status: 500 })));
		vi.stubGlobal('fetch', fetchMock);
		await tracedFetch('/decisions/push', { method: 'POST' });
		expect(new Headers(fetchMock.mock.calls[0]?.[1]?.headers).has('traceparent')).toBe(false);
	});
});

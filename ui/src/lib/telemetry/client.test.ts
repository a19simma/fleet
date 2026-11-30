import { describe, expect, it, vi } from 'vitest';
import { createTelemetry, type Transport } from './client.js';
import { CLIENT_BATCH_MS, CLIENT_DEDUPE_MAX, CLIENT_MAX_FAILURES, CLIENT_RATE_BURST } from './limits.js';

function rig(post: (body: string) => Promise<number> = () => Promise.resolve(204), beacon: (body: string) => boolean = () => true) {
	let now = 0;
	const timers: { fn: () => void; ms: number }[] = [];
	const transport: Transport = { post: vi.fn(post), beacon: vi.fn(beacon) };
	const t = createTelemetry({
		transport,
		now: () => now,
		sessionId: 'b3f1c2d4-aaaa-bbbb',
		setTimer: (fn, ms) => timers.push({ fn, ms }),
		clearTimer: () => timers.splice(0)
	});
	return { t, transport, timers, advance: (ms: number) => (now += ms) };
}

const error = (name = 'Error') => ({ k: 'error' as const, t: 1, name, msg: 'm', route: '/' });

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

describe('createTelemetry', () => {
	it('batches events behind one timer and posts them once', async () => {
		const { t, transport, timers } = rig();
		t.record(error('A'));
		t.record(error('B'));
		expect(timers).toHaveLength(1);
		expect(timers[0]?.ms).toBe(CLIENT_BATCH_MS);
		timers[0]?.fn();
		await settle();
		expect(transport.post).toHaveBeenCalledTimes(1);
		expect(JSON.parse(vi.mocked(transport.post).mock.calls[0]?.[0] ?? '').events).toHaveLength(2);
	});

	it('sends with the beacon on unload', () => {
		const { t, transport } = rig();
		t.record(error());
		t.flush(true);
		expect(transport.beacon).toHaveBeenCalledTimes(1);
		expect(transport.post).not.toHaveBeenCalled();
	});

	it('switches off after a 4xx and drops what is queued', async () => {
		const { t, transport } = rig(() => Promise.resolve(403));
		t.record(error('A'));
		t.flush(false);
		await settle();
		expect(t.disabled).toBe(true);
		t.record(error('B'));
		t.flush(false);
		await settle();
		expect(transport.post).toHaveBeenCalledTimes(1);
	});

	it('switches off after consecutive failed sends', async () => {
		const { t } = rig(() => Promise.reject(new Error('offline')));
		for (let i = 0; i < CLIENT_MAX_FAILURES; i += 1) {
			t.record(error(`E${i}`));
			t.flush(false);
			await settle();
		}
		expect(t.disabled).toBe(true);
	});

	it('reports one error name and route only a few times', () => {
		const { t, transport } = rig();
		for (let i = 0; i < CLIENT_DEDUPE_MAX + 3; i += 1) t.record(error());
		t.flush(true);
		expect(JSON.parse(vi.mocked(transport.beacon).mock.calls[0]?.[0] ?? '').events).toHaveLength(CLIENT_DEDUPE_MAX);
	});

	it('refuses events past the token bucket until time passes', () => {
		const { t, transport, advance } = rig();
		for (let i = 0; i < CLIENT_RATE_BURST + 10; i += 1) t.record(error(`E${i}`));
		t.flush(true);
		const sent = vi.mocked(transport.beacon).mock.calls.reduce((n, c) => n + JSON.parse(c[0]).events.length, 0);
		expect(sent).toBeLessThanOrEqual(CLIENT_RATE_BURST);
		advance(120_000);
		t.record(error('late'));
		t.flush(true);
		expect(vi.mocked(transport.beacon).mock.calls.length).toBeGreaterThan(1);
	});

	it('scrubs and never throws when the transport or the error is hostile', () => {
		const { t, transport } = rig(
			() => {
				throw new Error('post');
			},
			() => {
				throw new Error('beacon');
			}
		);
		const hostile = {
			get message(): string {
				throw new Error('getter');
			}
		};
		expect(() => t.reportError(hostile, '/jobs/1')).not.toThrow();
		expect(() => t.reportError(new Error('Bearer abcdefghij.klmnop'), '/jobs/1')).not.toThrow();
		expect(() => t.flush(true)).not.toThrow();
		expect(transport.beacon).toHaveBeenCalled();
	});
});

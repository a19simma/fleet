import { afterEach, describe, expect, it, vi } from 'vitest';
import { currentIngest, disabledIngest } from './ingest.js';
import { setupTelemetry } from './setup.js';

const origin = new URL('https://fleet.example');

afterEach(() => setupTelemetry({ enabled: false, endpoint: undefined, origin }));

describe('setupTelemetry', () => {
	it('stays off without the flag and without an endpoint, and does not throw', () => {
		expect(setupTelemetry({ enabled: false, endpoint: new URL('http://alloy.test'), origin })).toBe(false);
		expect(setupTelemetry({ enabled: true, endpoint: undefined, origin })).toBe(false);
		expect(currentIngest()).toBe(disabledIngest);
	});

	it('stays off for an endpoint that is not http or https', () => {
		expect(setupTelemetry({ enabled: true, endpoint: new URL('file:///tmp/x'), origin })).toBe(false);
		expect(currentIngest()).toBe(disabledIngest);
	});

	it('installs a forwarding ingest when both are set', async () => {
		const fetchImpl = vi.fn(() => Promise.resolve(new Response(null, { status: 200 })));
		expect(setupTelemetry({ enabled: true, endpoint: new URL('http://alloy.test'), origin }, fetchImpl as unknown as typeof fetch)).toBe(
			true
		);
		const body = JSON.stringify({
			v: 1,
			sid: 'b3f1c2d4-aaaa-bbbb',
			events: [{ k: 'error', t: Date.now(), name: 'E', msg: 'm', route: '/' }]
		});
		await currentIngest()(
			new Request('http://ui.test/telemetry', { method: 'POST', body, headers: { 'sec-fetch-site': 'same-origin' } }),
			'198.51.100.1'
		);
		await new Promise((resolve) => setTimeout(resolve, 20));
		expect(fetchImpl).toHaveBeenCalledTimes(1);
	});
});

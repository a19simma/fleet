import { describe, expect, it } from 'vitest';
import type { Batch } from '#lib/telemetry/schema.js';
import { toOtlp } from './otlp.js';

const trace = 'a'.repeat(32);
const span = 'b'.repeat(16);
const now = 1_700_000_100_000;

const batch: Batch = {
	v: 1,
	sid: 'sid-12345678',
	events: [
		{ k: 'fetch', t: now - 1000, method: 'POST', route: '/decisions/push', status: 409, ms: 250, traceId: trace, spanId: span },
		{ k: 'error', t: now, name: 'TypeError', msg: 'bad Bearer abcdef.ghijkl token', route: '/jobs/:id' }
	]
};

describe('toOtlp', () => {
	it('encodes a failed fetch as a log record and a client span with the browser ids', () => {
		const { logs, traces } = toOtlp(batch, now);
		const json = JSON.parse(JSON.stringify({ logs, traces }));
		const log = json.logs.resourceLogs[0].scopeLogs[0].logRecords[0];
		expect(log).toMatchObject({ severityNumber: 17, traceId: trace, spanId: span, timeUnixNano: String(BigInt(now - 1000) * 1_000_000n) });
		const s = json.traces.resourceSpans[0].scopeSpans[0].spans[0];
		expect(s).toMatchObject({ traceId: trace, spanId: span, name: 'POST /decisions/push', kind: 3, status: { code: 2 } });
		expect(BigInt(s.endTimeUnixNano) - BigInt(s.startTimeUnixNano)).toBe(250_000_000n);
		expect(json.logs.resourceLogs[0].resource.attributes).toEqual([{ key: 'service.name', value: { stringValue: 'fleet-ui-browser' } }]);
		expect(log.attributes).toContainEqual({ key: 'http.response.status_code', value: { intValue: '409' } });
	});

	it('scrubs error text and carries no key the server did not choose', () => {
		const { logs } = toOtlp(batch, now);
		const text = JSON.stringify(logs);
		expect(text).not.toContain('abcdef.ghijkl');
		const keys = new Set(
			(
				logs as { resourceLogs: { scopeLogs: { logRecords: { attributes: { key: string }[] }[] }[] }[] }
			).resourceLogs[0]?.scopeLogs[0]?.logRecords.flatMap((r) => r.attributes.map((a) => a.key))
		);
		expect([...keys].sort()).toEqual(
			['browser.session.id', 'error.type', 'exception.message', 'http.request.method', 'http.response.status_code', 'http.route'].sort()
		);
	});

	it('replaces an event time far from the server clock', () => {
		const skewed: Batch = { ...batch, events: [{ k: 'error', t: 5, name: 'E', msg: '', route: '/' }] };
		const record = JSON.parse(JSON.stringify(toOtlp(skewed, now).logs)).resourceLogs[0].scopeLogs[0].logRecords[0];
		expect(record.timeUnixNano).toBe(String(BigInt(now) * 1_000_000n));
	});

	it('makes no trace request when no event is a fetch', () => {
		expect(toOtlp({ ...batch, events: batch.events.slice(1) }, now).traces).toBeUndefined();
	});
});

import { describe, expect, it } from 'vitest';
import { traceId, spanId, validTraceparent } from './ids.js';
import { MAX_EVENTS_PER_BATCH, MAX_MSG } from './limits.js';
import { parseBatch } from './schema.js';

const fetchEvent = () => ({
	k: 'fetch',
	t: 1_700_000_000_000,
	method: 'POST',
	route: '/decisions/push',
	status: 409,
	ms: 120,
	traceId: traceId(),
	spanId: spanId()
});
const errorEvent = () => ({ k: 'error', t: 1_700_000_000_000, name: 'TypeError', msg: 'x is undefined', route: '/jobs/:id' });
const batch = (events: unknown[]) => ({ v: 1, sid: 'b3f1c2d4-aaaa-bbbb', events });

describe('parseBatch', () => {
	it('accepts an error and a failed fetch and copies only known fields', () => {
		const parsed = parseBatch(batch([{ ...errorEvent(), extra: 'x' }, fetchEvent()]));
		expect(parsed?.events).toHaveLength(2);
		expect(JSON.stringify(parsed)).not.toContain('extra');
	});

	it.each([
		['not an object', 'x'],
		['wrong version', { ...batch([errorEvent()]), v: 2 }],
		['no events', batch([])],
		['too many events', batch(Array.from({ length: MAX_EVENTS_PER_BATCH + 1 }, errorEvent))],
		['bad session id', { ...batch([errorEvent()]), sid: 'a b' }],
		['unknown kind', batch([{ ...errorEvent(), k: 'span' }])],
		['over-long message', batch([{ ...errorEvent(), msg: 'x'.repeat(MAX_MSG + 1) }])],
		['status out of range', batch([{ ...fetchEvent(), status: 700 }])],
		['non-integer duration', batch([{ ...fetchEvent(), ms: 1.5 }])],
		['all-zero trace id', batch([{ ...fetchEvent(), traceId: '0'.repeat(32) }])],
		['uppercase span id', batch([{ ...fetchEvent(), spanId: 'ABCDEF0123456789' }])],
		['method outside the list', batch([{ ...fetchEvent(), method: 'TRACE' }])],
		['route with a query', batch([{ ...errorEvent(), route: '/a?token=1' }])]
	])('refuses %s', (_name, input) => {
		expect(parseBatch(input)).toBeUndefined();
	});

	it('refuses one bad event in an otherwise good batch', () => {
		expect(parseBatch(batch([errorEvent(), { k: 'fetch' }]))).toBeUndefined();
	});
});

describe('validTraceparent', () => {
	const good = `00-${'a'.repeat(32)}-${'b'.repeat(16)}-01`;
	it.each([
		[good, good],
		[null, undefined],
		[`01-${'a'.repeat(32)}-${'b'.repeat(16)}-01`, undefined],
		[`00-${'0'.repeat(32)}-${'b'.repeat(16)}-01`, undefined],
		[`00-${'a'.repeat(32)}-${'0'.repeat(16)}-01`, undefined],
		[`${good}\r\nx: y`, undefined],
		[good.toUpperCase(), undefined],
		[`${good}-extra`, undefined]
	])('maps %s', (input, expected) => {
		expect(validTraceparent(input)).toBe(expected);
	});
});

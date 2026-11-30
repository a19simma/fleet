import { isSpanId, isTraceId } from './ids.js';
import { MAX_DURATION_MS, MAX_EVENTS_PER_BATCH, MAX_MSG, MAX_NAME, MAX_ROUTE } from './limits.js';

/** An unhandled error or a `handleError` call. */
export interface ErrorEvent {
	readonly k: 'error';
	readonly t: number;
	readonly name: string;
	readonly msg: string;
	readonly route: string;
}

/** A same-origin fetch that failed with a status of 400 or more, or did not complete (status 0). */
export interface FetchEvent {
	readonly k: 'fetch';
	readonly t: number;
	readonly method: string;
	readonly route: string;
	readonly status: number;
	readonly ms: number;
	readonly traceId: string;
	readonly spanId: string;
}

/** One thing the browser reports. */
export type TelemetryEvent = ErrorEvent | FetchEvent;

/** The private client-to-server envelope. */
export interface Batch {
	readonly v: 1;
	readonly sid: string;
	readonly events: readonly TelemetryEvent[];
}

const METHODS: ReadonlySet<string> = new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD']);

const SESSION_ID = /^[A-Za-z0-9-]{8,64}$/;

const ROUTE_SHAPE = /^\/[\w:/.\-[\]()]*$/;

function record(value: unknown): Record<string, unknown> | undefined {
	return typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as Record<string, unknown>) : undefined;
}

function text(value: unknown, max: number): string | undefined {
	return typeof value === 'string' && value.length <= max ? value : undefined;
}

function whole(value: unknown, min: number, max: number): number | undefined {
	return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max ? value : undefined;
}

function parseEvent(raw: unknown): TelemetryEvent | undefined {
	const e = record(raw);
	if (e === undefined) return undefined;
	const t = whole(e.t, 0, Number.MAX_SAFE_INTEGER);
	const route = text(e.route, MAX_ROUTE);
	if (t === undefined || route === undefined || !ROUTE_SHAPE.test(route)) return undefined;
	if (e.k === 'error') {
		const name = text(e.name, MAX_NAME);
		const msg = text(e.msg, MAX_MSG);
		return name === undefined || msg === undefined ? undefined : { k: 'error', t, name, msg, route };
	}
	if (e.k === 'fetch') {
		const method = text(e.method, 8);
		const status = whole(e.status, 0, 599);
		const ms = whole(e.ms, 0, MAX_DURATION_MS);
		const trace = text(e.traceId, 32);
		const span = text(e.spanId, 16);
		if (method === undefined || !METHODS.has(method) || status === undefined || ms === undefined) return undefined;
		if (trace === undefined || span === undefined || !isTraceId(trace) || !isSpanId(span)) return undefined;
		return { k: 'fetch', t, method, route, status, ms, traceId: trace, spanId: span };
	}
	return undefined;
}

/**
 * Parses one envelope. The only validator: it returns `undefined` for any
 * wrong type, unknown event kind, over-long string or oversize batch, and
 * copies only the known fields, so unknown keys never travel on.
 */
export function parseBatch(raw: unknown): Batch | undefined {
	const b = record(raw);
	if (b === undefined || b.v !== 1 || !Array.isArray(b.events)) return undefined;
	const sid = text(b.sid, 64);
	if (sid === undefined || !SESSION_ID.test(sid)) return undefined;
	if (b.events.length === 0 || b.events.length > MAX_EVENTS_PER_BATCH) return undefined;
	const events: TelemetryEvent[] = [];
	for (const raw of b.events) {
		const event = parseEvent(raw);
		if (event === undefined) return undefined;
		events.push(event);
	}
	return { v: 1, sid, events };
}

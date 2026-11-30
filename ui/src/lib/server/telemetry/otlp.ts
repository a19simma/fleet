import { MAX_CLOCK_SKEW_MS, MAX_MSG, MAX_ROUTE } from '#lib/telemetry/limits.js';
import { routePattern, scrubText } from '#lib/telemetry/scrub.js';
import type { Batch, FetchEvent, TelemetryEvent } from '#lib/telemetry/schema.js';

/** An OTLP/JSON request body. */
export type OtlpBody = Readonly<Record<string, unknown>>;

/** The OTLP/JSON requests one batch produces. */
export interface OtlpRequests {
	readonly logs: OtlpBody | undefined;
	readonly traces: OtlpBody | undefined;
}

const SEVERITY_ERROR = 17;

const SPAN_KIND_CLIENT = 3;

const STATUS_ERROR = 2;

const SCOPE = { name: 'fleet-ui-browser' };

type Attr = { readonly key: string; readonly value: { readonly stringValue: string } | { readonly intValue: string } };

function str(key: string, value: string): Attr {
	return { key, value: { stringValue: value } };
}

function int(key: string, value: number): Attr {
	return { key, value: { intValue: String(value) } };
}

function nanos(ms: number): string {
	return (BigInt(Math.trunc(ms)) * 1_000_000n).toString();
}

function clamp(t: number, now: number): number {
	return Math.abs(t - now) > MAX_CLOCK_SKEW_MS ? now : t;
}

function fetchAttrs(e: FetchEvent, sid: string): Attr[] {
	return [
		str('http.request.method', e.method),
		str('http.route', routePattern(e.route)),
		int('http.response.status_code', e.status),
		str('error.type', e.status === 0 ? 'network' : String(e.status)),
		str('browser.session.id', sid)
	];
}

function logRecord(e: TelemetryEvent, sid: string, now: number): Record<string, unknown> {
	const at = nanos(clamp(e.t, now));
	if (e.k === 'error') {
		return {
			timeUnixNano: at,
			severityNumber: SEVERITY_ERROR,
			severityText: 'ERROR',
			body: { stringValue: scrubText(e.name, MAX_MSG) },
			attributes: [
				str('error.type', scrubText(e.name, MAX_MSG)),
				str('exception.message', scrubText(e.msg, MAX_MSG)),
				str('http.route', routePattern(e.route).slice(0, MAX_ROUTE)),
				str('browser.session.id', sid)
			]
		};
	}
	return {
		timeUnixNano: at,
		severityNumber: SEVERITY_ERROR,
		severityText: 'ERROR',
		body: { stringValue: 'fetch failed' },
		traceId: e.traceId,
		spanId: e.spanId,
		attributes: fetchAttrs(e, sid)
	};
}

function span(e: FetchEvent, sid: string, now: number): Record<string, unknown> {
	const end = clamp(e.t, now);
	return {
		traceId: e.traceId,
		spanId: e.spanId,
		name: `${e.method} ${routePattern(e.route)}`,
		kind: SPAN_KIND_CLIENT,
		startTimeUnixNano: nanos(end - e.ms),
		endTimeUnixNano: nanos(end),
		attributes: fetchAttrs(e, sid),
		status: { code: STATUS_ERROR }
	};
}

function resource(): Record<string, unknown> {
	return { attributes: [str('service.name', 'fleet-ui-browser')] };
}

/**
 * Encodes a validated batch as OTLP/JSON.
 *
 * Resource attributes and the attribute set are fixed here, so nothing a
 * browser sends chooses a key. Text passes through `scrubText` again, and an
 * event time more than a day from `now` is replaced by `now`. Errors become
 * log records; a failed fetch becomes a log record and a client span with the
 * browser's own trace and span ids.
 */
export function toOtlp(batch: Batch, now: number): OtlpRequests {
	const logRecords = batch.events.map((e) => logRecord(e, batch.sid, now));
	const spans = batch.events.filter((e): e is FetchEvent => e.k === 'fetch').map((e) => span(e, batch.sid, now));
	return {
		logs: { resourceLogs: [{ resource: resource(), scopeLogs: [{ scope: SCOPE, logRecords }] }] },
		traces: spans.length === 0 ? undefined : { resourceSpans: [{ resource: resource(), scopeSpans: [{ scope: SCOPE, spans }] }] }
	};
}

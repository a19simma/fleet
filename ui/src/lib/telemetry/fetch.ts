import { activeTelemetry, type Telemetry } from './client.js';
import { formatTraceparent, spanId, traceId } from './ids.js';
import { routePattern } from './scrub.js';

/** The ingest path; a fetch to it is never traced or recorded. */
export const TELEMETRY_PATH = '/telemetry';

function isSameOriginPath(url: string): boolean {
	return /^\/(?![/\\])/.test(url);
}

function isTelemetry(url: string): boolean {
	return url === TELEMETRY_PATH || url.startsWith(`${TELEMETRY_PATH}?`);
}

function methodOf(init: RequestInit | undefined): string {
	return (init?.method ?? 'GET').toUpperCase();
}

function record(
	telemetry: Telemetry,
	url: string,
	init: RequestInit | undefined,
	status: number,
	started: number,
	trace: string,
	span: string
): void {
	try {
		const method = methodOf(init);
		telemetry.record({
			k: 'fetch',
			t: Date.now(),
			method: ['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD'].includes(method) ? method : 'GET',
			route: routePattern(url),
			status,
			ms: Math.max(0, Math.round(performance.now() - started)),
			traceId: trace,
			spanId: span
		});
	} catch {
		return;
	}
}

/**
 * `fetch` for a same-origin path that reports a failure to telemetry.
 *
 * With telemetry on it sets `traceparent` from a fresh trace and span id, so
 * fleet-server calls join the browser trace, and it records any answer of 400
 * or more and any network failure with the method, route pattern, status and
 * duration. It never reads a body. With telemetry off, or for a URL that is
 * not a same-origin path, or for the telemetry path itself, it is plain `fetch`.
 * The caller sees the same response or the same error as plain `fetch`.
 */
export async function tracedFetch(url: string, init?: RequestInit): Promise<Response> {
	const telemetry = activeTelemetry();
	if (telemetry === undefined || !isSameOriginPath(url) || isTelemetry(url)) return fetch(url, init);
	const trace = traceId();
	const span = spanId();
	const headers = new Headers(init?.headers);
	headers.set('traceparent', formatTraceparent(trace, span));
	const started = performance.now();
	try {
		const res = await fetch(url, { ...init, headers });
		if (res.status >= 400) record(telemetry, url, init, res.status, started, trace, span);
		return res;
	} catch (err) {
		if (init?.signal?.aborted !== true && !(err instanceof DOMException && err.name === 'AbortError')) {
			record(telemetry, url, init, 0, started, trace, span);
		}
		throw err;
	}
}

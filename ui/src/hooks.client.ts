import type { ClientInit, HandleClientError } from '@sveltejs/kit/hooks';
import { createTelemetry, useTelemetry, activeTelemetry, type Transport } from '#lib/telemetry/client.js';
import { TELEMETRY_PATH } from '#lib/telemetry/fetch.js';

const HEADERS = { 'content-type': 'text/plain' };

function transport(): Transport {
	return {
		beacon: (body) => navigator.sendBeacon(TELEMETRY_PATH, new Blob([body], { type: 'text/plain' })),
		post: async (body) => (await fetch(TELEMETRY_PATH, { method: 'POST', headers: HEADERS, body, keepalive: true })).status
	};
}

function enabled(): boolean {
	return document.querySelector('meta[name="fleet-telemetry"]')?.getAttribute('content') === '1';
}

/** Starts the collector when the server marked the page, and listens for errors SvelteKit does not catch. */
export const init: ClientInit = () => {
	try {
		if (!enabled()) return;
		const telemetry = createTelemetry({
			transport: transport(),
			now: Date.now,
			sessionId: crypto.randomUUID(),
			setTimer: (fn, ms) => setTimeout(fn, ms),
			clearTimer: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>)
		});
		useTelemetry(telemetry);
		window.addEventListener('error', (e) => telemetry.reportError(e.error ?? e.message, location.pathname));
		window.addEventListener('unhandledrejection', (e) => telemetry.reportError(e.reason, location.pathname));
		document.addEventListener('visibilitychange', () => {
			if (document.visibilityState === 'hidden') telemetry.flush(true);
		});
		window.addEventListener('pagehide', () => telemetry.flush(true));
	} catch {
		useTelemetry(undefined);
	}
};

/** Reports the error without its message beyond the scrubbed text, for unknown errors only, and keeps SvelteKit's default console output. */
export const handleError: HandleClientError = ({ kind, error, event }) => {
	if (kind !== 'unknown') return;
	console.error(error);
	try {
		activeTelemetry()?.reportError(error, event.url.pathname);
	} catch {
		return;
	}
};

import { createForwarder } from './forward.js';
import { createIngest, disabledIngest, useIngest } from './ingest.js';

/** The environment that turns browser telemetry on. */
export interface TelemetryEnv {
	readonly enabled: boolean;
	readonly endpoint: URL | undefined;
	readonly origin: URL;
}

/**
 * Installs the ingest route's handler when telemetry is on and has an endpoint.
 *
 * Returns whether telemetry is on. A flag without an http or https endpoint counts as off and
 * installs the dropping ingest, so a missing setting never stops the server.
 */
export function setupTelemetry(env: TelemetryEnv, fetchImpl: typeof fetch = fetch, now: () => number = Date.now): boolean {
	if (!env.enabled || env.endpoint === undefined || !/^https?:$/.test(env.endpoint.protocol)) {
		useIngest(disabledIngest);
		return false;
	}
	useIngest(createIngest({ origin: env.origin, forwarder: createForwarder({ endpoint: env.endpoint, fetch: fetchImpl, now }), now }));
	return true;
}

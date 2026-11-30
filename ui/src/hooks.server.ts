import { FLEET_ASK_FIXTURES, FLEET_OTLP_ENDPOINT, FLEET_TELEMETRY_ENABLED } from '$app/env/private';
import type { Handle, ServerInit } from '@sveltejs/kit/hooks';
import { serverConfig } from '#lib/server/config.js';
import { grpcAskSource } from '#lib/server/asks/grpc.js';
import { fixtureSource, useAskSource } from '#lib/server/asks/source.js';
import { createHandle } from '#lib/server/handle.js';
import { setupTelemetry } from '#lib/server/telemetry/setup.js';

let inner: Handle | undefined;
let telemetryOn = false;

function built(): Handle {
	if (inner === undefined) {
		const config = serverConfig();
		telemetryOn = setupTelemetry({ enabled: FLEET_TELEMETRY_ENABLED, endpoint: FLEET_OTLP_ENDPOINT, origin: config.origin });
		inner = createHandle({ sessions: config.sessions, webUpstream: config.webUrl, origin: config.origin, telemetry: telemetryOn });
	}
	return inner;
}

/** Fails server start when the fleet-server URLs or `ORIGIN` are missing. Installs the telemetry ingest, which is off unless `FLEET_TELEMETRY_ENABLED` is 1 and `FLEET_OTLP_ENDPOINT` is set. Installs the gRPC ask source, or the fixture source when `FLEET_ASK_FIXTURES` is 1. */
export const init: ServerInit = () => {
	const config = serverConfig();
	built();
	useAskSource(FLEET_ASK_FIXTURES ? fixtureSource() : grpcAskSource(config.rpcFor));
};

/** Delegates to {@link createHandle} built from the runtime environment. */
export const handle: Handle = (input) => built()(input);

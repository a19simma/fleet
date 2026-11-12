import { FLEET_GRPC_URL, FLEET_WEB_URL } from '$app/env/private';
import { grpcSessionClient, type SessionClient } from './session.js';

/** Runtime configuration derived from the validated environment. */
export interface ServerConfig {
	readonly webUrl: URL;
	readonly sessions: SessionClient;
}

let cached: ServerConfig | undefined;

/**
 * Returns the process configuration, building it on first use.
 *
 * Throws when `FLEET_GRPC_URL` or `FLEET_WEB_URL` is unset or not an absolute URL.
 */
export function serverConfig(): ServerConfig {
	if (cached === undefined) {
		if (FLEET_GRPC_URL === undefined) throw new Error('FLEET_GRPC_URL must be an absolute URL');
		if (FLEET_WEB_URL === undefined) throw new Error('FLEET_WEB_URL must be an absolute URL');
		cached = { webUrl: FLEET_WEB_URL, sessions: grpcSessionClient(FLEET_GRPC_URL) };
	}
	return cached;
}

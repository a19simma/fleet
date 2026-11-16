import { FLEET_CLIENT_TOKEN_FILE, FLEET_GRPC_URL, FLEET_WEB_URL, ORIGIN } from '$app/env/private';
import { clientIdentityInterceptor, readClientTokenFile } from './grpc.js';
import { grpcRpc, type Rpc } from './rpc.js';
import { grpcSessionClient, type SessionClient } from './session.js';

/** Runtime configuration derived from the validated environment. */
export interface ServerConfig {
	readonly webUrl: URL;
	readonly origin: URL;
	readonly sessions: SessionClient;
	readonly rpcFor: (sessionId: string) => Rpc;
}

let cached: ServerConfig | undefined;

/**
 * Returns the process configuration, building it on first use.
 *
 * Throws when `FLEET_GRPC_URL`, `FLEET_WEB_URL` or `ORIGIN` is unset or not an
 * absolute URL, or when `FLEET_CLIENT_TOKEN_FILE` is unset, missing or empty.
 */
export function serverConfig(): ServerConfig {
	if (cached === undefined) {
		if (FLEET_GRPC_URL === undefined) throw new Error('FLEET_GRPC_URL must be an absolute URL');
		if (FLEET_WEB_URL === undefined) throw new Error('FLEET_WEB_URL must be an absolute URL');
		if (ORIGIN === undefined) throw new Error('ORIGIN must be an absolute URL');
		if (FLEET_CLIENT_TOKEN_FILE === undefined) throw new Error('FLEET_CLIENT_TOKEN_FILE must be set');
		const tokenFile = FLEET_CLIENT_TOKEN_FILE;
		readClientTokenFile(tokenFile);
		const identity = clientIdentityInterceptor(() => readClientTokenFile(tokenFile));
		const grpcUrl = FLEET_GRPC_URL;
		cached = {
			webUrl: FLEET_WEB_URL,
			origin: new URL(ORIGIN.origin),
			sessions: grpcSessionClient(grpcUrl, identity),
			rpcFor: (sessionId) => grpcRpc(grpcUrl, identity, sessionId)
		};
	}
	return cached;
}

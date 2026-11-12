import type { Interceptor, Transport } from '@connectrpc/connect';
import { createGrpcTransport } from '@connectrpc/connect-node';

/** gRPC metadata key carrying the browser session id to fleet-server. */
export const SESSION_HEADER = 'x-fleet-session';

/** gRPC metadata key carrying the CSRF token on mutating calls. */
export const CSRF_HEADER = 'x-fleet-csrf';

/**
 * Credentials forwarded on one gRPC call.
 *
 * A read carries only the session. A mutation also carries the CSRF token the
 * browser sent, so fleet-server can verify it on every non-read RPC.
 */
export type CallCredentials =
	| { readonly kind: 'anonymous' }
	| { readonly kind: 'read'; readonly session: string }
	| { readonly kind: 'mutation'; readonly session: string; readonly csrf: string };

/**
 * Builds the interceptor that sets the session and CSRF metadata.
 *
 * Neither value is ever logged.
 */
export function credentialsInterceptor(credentials: CallCredentials): Interceptor {
	return (next) => (req) => {
		if (credentials.kind !== 'anonymous') {
			req.header.set(SESSION_HEADER, credentials.session);
		}
		if (credentials.kind === 'mutation') {
			req.header.set(CSRF_HEADER, credentials.csrf);
		}
		return next(req);
	};
}

/**
 * Creates a gRPC transport to fleet-server over h2c for one request's credentials.
 *
 * `baseUrl` is `FLEET_GRPC_URL`, a plain `http://` URL, which Connect-ES
 * speaks as HTTP/2 prior knowledge.
 */
export function fleetTransport(baseUrl: URL, credentials: CallCredentials): Transport {
	return createGrpcTransport({
		baseUrl: baseUrl.href,
		interceptors: [credentialsInterceptor(credentials)]
	});
}

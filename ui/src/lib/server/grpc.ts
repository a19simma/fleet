import { readFileSync } from 'node:fs';
import type { Interceptor, Transport } from '@connectrpc/connect';
import { createGrpcTransport } from '@connectrpc/connect-node';
import { currentTraceparent } from './telemetry/context.js';

/** gRPC metadata key carrying the browser session id to fleet-server. */
export const SESSION_HEADER = 'x-fleet-session';

/** gRPC metadata key carrying the CSRF token on mutating calls. */
export const CSRF_HEADER = 'x-fleet-csrf';

/** gRPC metadata key carrying the UI's ServiceAccount token to the internal listener. */
export const CLIENT_HEADER = 'x-fleet-client';

/** How long a read client token is reused before the file is read again. */
export const CLIENT_TOKEN_TTL_MS = 30_000;

/**
 * Reads the projected ServiceAccount token at `path`.
 *
 * Throws when the file is missing, unreadable or empty after trimming.
 */
export function readClientTokenFile(path: string): string {
	const token = readFileSync(path, 'utf8').trim();
	if (token === '') throw new Error('client token file is empty');
	return token;
}

/**
 * Builds the interceptor that sets {@link CLIENT_HEADER} on every call.
 *
 * `readToken` is called on the first call and again once
 * {@link CLIENT_TOKEN_TTL_MS} has passed on `now`, so a token the kubelet
 * rotated is picked up. When a reread throws or yields an empty token, the
 * cached token is sent and the next reread waits another window. With nothing
 * cached, a throw or an empty token fails the call before it is sent. The
 * token is never logged.
 */
export function clientIdentityInterceptor(readToken: () => string, now: () => number = Date.now): Interceptor {
	let cached: { readonly token: string; readonly at: number } | undefined;
	const token = (): string => {
		const t = now();
		if (cached !== undefined && t - cached.at < CLIENT_TOKEN_TTL_MS) return cached.token;
		let fresh = '';
		try {
			fresh = readToken().trim();
		} catch (err) {
			if (cached === undefined) throw err;
		}
		if (fresh === '') {
			if (cached === undefined) throw new Error('client token is empty');
			cached = { token: cached.token, at: t };
			return cached.token;
		}
		cached = { token: fresh, at: t };
		return cached.token;
	};
	return (next) => (req) => {
		req.header.set(CLIENT_HEADER, token());
		return next(req);
	};
}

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
 * Builds the interceptor that sets `traceparent` from the request being served.
 *
 * It sets nothing when the request carried no valid `traceparent`.
 */
export const traceparentInterceptor: Interceptor = (next) => (req) => {
	const traceparent = currentTraceparent();
	if (traceparent !== undefined) req.header.set('traceparent', traceparent);
	return next(req);
};

/**
 * Creates a gRPC transport to fleet-server over h2c for one request's credentials.
 *
 * `baseUrl` is `FLEET_GRPC_URL`, a plain `http://` URL, which Connect-ES
 * speaks as HTTP/2 prior knowledge. `identity` is the process-wide
 * {@link clientIdentityInterceptor}; it runs before the session interceptor, and {@link traceparentInterceptor} runs last.
 */
export function fleetTransport(baseUrl: URL, identity: Interceptor, credentials: CallCredentials): Transport {
	return createGrpcTransport({
		baseUrl: baseUrl.href,
		interceptors: [identity, credentialsInterceptor(credentials), traceparentInterceptor]
	});
}

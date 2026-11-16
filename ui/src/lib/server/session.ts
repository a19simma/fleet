import { Code, ConnectError, createClient, type Interceptor } from '@connectrpc/connect';
import { FleetSession } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fleetTransport } from './grpc.js';

/** Name of the session cookie that fleet-server sets and clears. */
export const SESSION_COOKIE = '__Host-fleet_session';

/** The signed-in person, as fleet-server resolved them for this request. */
export interface SessionUser {
	readonly userId: bigint;
	readonly username: string;
	readonly isAdmin: boolean;
}

/** Outcome of resolving a session cookie. */
export type SessionLookup =
	| { readonly kind: 'signed-in'; readonly user: SessionUser; readonly csrfToken: string }
	| { readonly kind: 'signed-out' }
	| { readonly kind: 'unavailable' };

/** A resolved session together with the cookie value it came from. */
export type SignedInSession = Extract<SessionLookup, { kind: 'signed-in' }> & { readonly id: string };

/** The session of one request, as `event.locals.session` holds it. */
export type RequestSession = SignedInSession | Exclude<SessionLookup, { kind: 'signed-in' }>;

/**
 * The seam between the handle hook and `FleetSession`.
 *
 * Tests pass a fake; production uses {@link grpcSessionClient}.
 */
export interface SessionClient {
	/** Resolves a session id to its user, or reports why it cannot. */
	getSession(sessionId: string): Promise<SessionLookup>;
	/** True once fleet-server answers `GetSession` with any gRPC status. */
	probe(): Promise<boolean>;
}

const PROBE_TIMEOUT_MS = 2000;

const SIGNED_OUT_CODES: ReadonlySet<Code> = new Set([Code.Unauthenticated, Code.PermissionDenied, Code.NotFound]);

/** Session client calling `FleetSession.GetSession` on fleet-server at `baseUrl`, sent with `identity`. */
export function grpcSessionClient(baseUrl: URL, identity: Interceptor): SessionClient {
	return {
		async getSession(sessionId) {
			const client = createClient(FleetSession, fleetTransport(baseUrl, identity, { kind: 'read', session: sessionId }));
			try {
				const res = await client.getSession({});
				return {
					kind: 'signed-in',
					user: { userId: res.userId, username: res.username, isAdmin: res.isAdmin },
					csrfToken: res.csrf
				};
			} catch (err) {
				const code = ConnectError.from(err).code;
				return SIGNED_OUT_CODES.has(code) ? { kind: 'signed-out' } : { kind: 'unavailable' };
			}
		},
		async probe() {
			const client = createClient(FleetSession, fleetTransport(baseUrl, identity, { kind: 'anonymous' }));
			try {
				await client.getSession({}, { timeoutMs: PROBE_TIMEOUT_MS });
				return true;
			} catch (err) {
				if (!(err instanceof ConnectError)) return false;
				const code = err.code;
				return code !== Code.Unavailable && code !== Code.DeadlineExceeded;
			}
		}
	};
}

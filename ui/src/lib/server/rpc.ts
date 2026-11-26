import { Code, ConnectError, createClient, type Client, type Interceptor } from '@connectrpc/connect';
import { error, isHttpError, isRedirect, redirect } from '@sveltejs/kit';
import { FleetAsks } from '#lib/gen/fleet/v1/ask_pb.js';
import { FleetAccount, FleetBoxes, FleetJobs } from '#lib/gen/fleet/v1/fleet_pb.js';
import { FleetPush } from '#lib/gen/fleet/v1/push_pb.js';
import { PAGE_MESSAGES, type PageStatus } from '#lib/page-messages.js';
import { serverConfig } from './config.js';
import { fleetTransport } from './grpc.js';
import type { SignedInSession } from './session.js';

/** The fleet-server services the ported pages call. */
export interface FleetClients {
	readonly jobs: Client<typeof FleetJobs>;
	readonly boxes: Client<typeof FleetBoxes>;
	readonly account: Client<typeof FleetAccount>;
	readonly asks: Client<typeof FleetAsks>;
	readonly push: Client<typeof FleetPush>;
}

/**
 * Clients bound to one request's session.
 *
 * `read` forwards only the session. `write` also forwards the CSRF token the
 * browser submitted, which fleet-server verifies.
 */
export interface Rpc {
	read(): FleetClients;
	write(csrf: string): FleetClients;
}

/** Builds {@link Rpc} over gRPC to `baseUrl` for session id `session`, sent with `identity`. */
export function grpcRpc(baseUrl: URL, identity: Interceptor, session: string): Rpc {
	const clients = (transport: ReturnType<typeof fleetTransport>): FleetClients => ({
		jobs: createClient(FleetJobs, transport),
		boxes: createClient(FleetBoxes, transport),
		account: createClient(FleetAccount, transport),
		asks: createClient(FleetAsks, transport),
		push: createClient(FleetPush, transport)
	});
	return {
		read: () => clients(fleetTransport(baseUrl, identity, { kind: 'read', session })),
		write: (csrf) => clients(fleetTransport(baseUrl, identity, { kind: 'mutation', session, csrf }))
	};
}

/** The gRPC code of a failed call. Non-Connect errors count as Unknown. */
export function rpcCode(err: unknown): Code {
	return ConnectError.from(err).code;
}

/**
 * Rethrows a failed call as a SvelteKit redirect or error.
 *
 * Unauthenticated goes to `/login`; NotFound is 404; PermissionDenied 403;
 * Unavailable and DeadlineExceeded 503; anything else 500.
 */
export function raise(err: unknown): never {
	if (isRedirect(err) || isHttpError(err)) throw err;
	const code = rpcCode(err);
	if (code === Code.Unauthenticated) redirect(303, '/login');
	error(pageStatus(code), PAGE_MESSAGES[pageStatus(code)]);
}

/** The page status for a failed call's gRPC code, Unauthenticated aside. */
export function pageStatus(code: Code): PageStatus {
	switch (code) {
		case Code.NotFound:
			return 404;
		case Code.PermissionDenied:
			return 403;
		case Code.Unavailable:
		case Code.DeadlineExceeded:
			return 503;
		default:
			return 500;
	}
}

/** Awaits `p`, mapping a failure through {@link raise}. */
export async function call<T>(p: Promise<T>): Promise<T> {
	try {
		return await p;
	} catch (err) {
		raise(err);
	}
}

/**
 * The request's signed-in session.
 *
 * Signed out redirects to `/login` with the current path as `next`; an
 * unreachable session lookup is 503.
 */
export function requireSession(locals: App.Locals, url: URL): SignedInSession {
	const s = locals.session;
	if (s.kind === 'signed-in') return s;
	if (s.kind === 'unavailable') error(503, PAGE_MESSAGES[503]);
	redirect(303, `/login?next=${encodeURIComponent(url.pathname + url.search)}`);
}

/** The request's {@link Rpc}, bound to the session {@link requireSession} returns. */
export function rpcOf(locals: App.Locals, url: URL): Rpc {
	return serverConfig().rpcFor(requireSession(locals, url).id);
}

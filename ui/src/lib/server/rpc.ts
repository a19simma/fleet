import { Code, ConnectError, createClient, type Client } from '@connectrpc/connect';
import { error, isHttpError, isRedirect, redirect } from '@sveltejs/kit';
import { FleetAccount, FleetBoxes, FleetJobs } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fleetTransport } from './grpc.js';

/** The fleet-server services the ported pages call. */
export interface FleetClients {
	readonly jobs: Client<typeof FleetJobs>;
	readonly boxes: Client<typeof FleetBoxes>;
	readonly account: Client<typeof FleetAccount>;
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

/** Builds {@link Rpc} over gRPC to `baseUrl` for session id `session`. */
export function grpcRpc(baseUrl: URL, session: string): Rpc {
	const clients = (transport: ReturnType<typeof fleetTransport>): FleetClients => ({
		jobs: createClient(FleetJobs, transport),
		boxes: createClient(FleetBoxes, transport),
		account: createClient(FleetAccount, transport)
	});
	return {
		read: () => clients(fleetTransport(baseUrl, { kind: 'read', session })),
		write: (csrf) => clients(fleetTransport(baseUrl, { kind: 'mutation', session, csrf }))
	};
}

/** The gRPC code of a failed call. Non-Connect errors count as Unknown. */
export function rpcCode(err: unknown): Code {
	return ConnectError.from(err).code;
}

/** Fixed page messages per HTTP status. RPC text never reaches a page. */
export const PAGE_MESSAGES = {
	403: 'You do not have access to this page.',
	404: 'Not found.',
	500: 'Something went wrong.',
	503: 'Fleet server is unreachable. Try again.'
} as const;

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

function pageStatus(code: Code): keyof typeof PAGE_MESSAGES {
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
 * The request's {@link Rpc}.
 *
 * Signed out redirects to `/login`; an unreachable session lookup is 503.
 */
export function rpcOf(locals: App.Locals): Rpc {
	const s = locals.session;
	if (s.kind === 'signed-in') return s.rpc;
	if (s.kind === 'unavailable') error(503, PAGE_MESSAGES[503]);
	redirect(303, '/login');
}

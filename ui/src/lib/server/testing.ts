import { Code, ConnectError } from '@connectrpc/connect';
import type { Cookies, RequestEvent } from '@sveltejs/kit';
import type { FleetClients, Rpc } from './rpc.js';
import { SESSION_COOKIE, type RequestSession } from './session.js';

/** Partial service implementations for {@link fakeRpc}. */
export type FakeServices = { readonly [K in keyof FleetClients]?: Partial<FleetClients[K]> };

/** One recorded call made through a fake. */
export interface FakeCall {
	readonly method: string;
	readonly csrf: string | undefined;
	readonly request: unknown;
}

function service<T extends object>(impl: Partial<T> | undefined, csrf: string | undefined, log: FakeCall[]): T {
	return new Proxy({} as T, {
		get(_target, method: string) {
			const fn = (impl as Record<string, unknown> | undefined)?.[method];
			return (request: unknown, options: unknown) => {
				log.push({ method, csrf, request });
				if (typeof fn !== 'function') {
					return Promise.reject(new ConnectError('not faked', Code.Unimplemented));
				}
				return fn(request, options);
			};
		}
	});
}

/**
 * Test-only {@link Rpc} whose methods come from `impl`; unfaked methods reject
 * with Unimplemented. Every call lands in `log`.
 */
export function fakeRpc(impl: FakeServices, log: FakeCall[] = []): Rpc {
	const clients = (csrf: string | undefined): FleetClients => ({
		jobs: service(impl.jobs, csrf, log),
		boxes: service(impl.boxes, csrf, log),
		account: service(impl.account, csrf, log),
		asks: service(impl.asks, csrf, log),
		push: service(impl.push, csrf, log)
	});
	return { read: () => clients(undefined), write: (csrf) => clients(csrf) };
}

const fakes = new Map<string, Rpc>();
let nextSession = 0;

/** The fake {@link Rpc} that {@link signedIn} registered for `sessionId`. */
export function fakeRpcFor(sessionId: string): Rpc {
	const rpc = fakes.get(sessionId);
	if (rpc === undefined) throw new Error('no fake rpc for this session');
	return rpc;
}

/** Test-only signed-in locals whose session resolves to `rpc` through the mocked config. */
export function signedIn(rpc: Rpc, isAdmin = false): App.Locals {
	nextSession++;
	const id = `sid-${nextSession}`;
	fakes.set(id, rpc);
	return {
		session: { kind: 'signed-in', id, user: { userId: 1n, username: 'ada', isAdmin }, csrfToken: 'csrf-1' }
	};
}

/** Test-only signed-out or unavailable locals. */
export function anonymous(kind: Exclude<RequestSession['kind'], 'signed-in'> = 'signed-out'): App.Locals {
	return { session: { kind } };
}

/** Options for {@link testEvent}. */
export interface TestEventOptions {
	readonly init?: RequestInit;
	readonly locals?: App.Locals;
	readonly params?: Record<string, string>;
	readonly cookie?: string;
	readonly clientAddress?: string;
	readonly headers?: Record<string, string>;
}

/**
 * Test-only request event for `path` on `http://ui.test`.
 *
 * `E` is the route's own event type; the one cast lives here so tests stay
 * typed. Headers set through `setHeaders` land in `headers`.
 */
export function testEvent<E = RequestEvent>(path: string, opts: TestEventOptions = {}): E {
	const request = new Request(`http://ui.test${path}`, opts.init);
	const headers = opts.headers ?? {};
	const cookies: Partial<Cookies> = {
		get: (name: string) => (name === SESSION_COOKIE ? opts.cookie : undefined)
	};
	const event: Partial<RequestEvent> = {
		request,
		url: new URL(request.url),
		locals: opts.locals ?? anonymous(),
		params: opts.params ?? {},
		cookies: cookies as Cookies,
		getClientAddress: () => opts.clientAddress ?? '203.0.113.9',
		setHeaders: (h: Record<string, string>) => {
			Object.assign(headers, h);
		}
	};
	return event as E;
}

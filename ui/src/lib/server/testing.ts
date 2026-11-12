import { Code, ConnectError } from '@connectrpc/connect';
import type { FleetClients, Rpc } from './rpc.js';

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
		account: service(impl.account, csrf, log)
	});
	return { read: () => clients(undefined), write: (csrf) => clients(csrf) };
}

/** Test-only signed-in locals around `rpc`. */
export function signedIn(rpc: Rpc, isAdmin = false): App.Locals {
	return {
		session: {
			kind: 'signed-in',
			id: 'sid',
			user: { userId: 1n, username: 'ada', isAdmin },
			csrfToken: 'csrf-1',
			rpc
		}
	};
}

import { Code, ConnectError } from '@connectrpc/connect';
import { isHttpError, isRedirect } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { call, raise, requireSession, rpcOf } from './rpc.js';
import { anonymous, fakeRpc, signedIn } from './testing.js';

const here = new URL('http://ui.test/jobs?status=failed');

function thrown(f: () => unknown): unknown {
	try {
		f();
	} catch (err) {
		return err;
	}
	throw new Error('did not throw');
}

describe('raise', () => {
	it('maps each code to a fixed status and never echoes the RPC message', () => {
		const table: [Code, number][] = [
			[Code.NotFound, 404],
			[Code.PermissionDenied, 403],
			[Code.Unavailable, 503],
			[Code.DeadlineExceeded, 503],
			[Code.Internal, 500],
			[Code.InvalidArgument, 500]
		];
		for (const [code, status] of table) {
			const err = thrown(() => raise(new ConnectError('secret-detail <b>', code)));
			expect(isHttpError(err, status), Code[code]).toBe(true);
			expect(JSON.stringify(err)).not.toContain('secret-detail');
		}
	});

	it('sends Unauthenticated to /login', () => {
		const err = thrown(() => raise(new ConnectError('x', Code.Unauthenticated)));
		expect(isRedirect(err) && err.location).toBe('/login');
	});

	it('maps a plain Error to 500', () => {
		expect(
			isHttpError(
				thrown(() => raise(new Error('boom'))),
				500
			)
		).toBe(true);
	});

	it('passes an existing redirect through', async () => {
		const err = await call(Promise.reject(thrown(() => raise(new ConnectError('x', Code.Unauthenticated))))).catch((e: unknown) => e);
		expect(isRedirect(err)).toBe(true);
	});
});

describe('rpcOf', () => {
	it('returns the rpc the config builds for the session id', () => {
		const rpc = fakeRpc({});
		expect(rpcOf(signedIn(rpc), here)).toBe(rpc);
	});

	it('redirects when signed out and is 503 when unavailable', () => {
		const out = thrown(() => rpcOf(anonymous(), here));
		expect(isRedirect(out) && out.location).toBe('/login?next=%2Fjobs%3Fstatus%3Dfailed');
		expect(
			isHttpError(
				thrown(() => rpcOf(anonymous('unavailable'), here)),
				503
			)
		).toBe(true);
	});
});

describe('requireSession', () => {
	it('returns the signed-in session', () => {
		const locals = signedIn(fakeRpc({}));
		expect(requireSession(locals, here)).toBe(locals.session);
	});
});

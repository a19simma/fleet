import { isHttpError, isRedirect } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { fakeRpc, signedIn } from '#lib/server/testing.js';
import { load } from './+layout.server.js';

type Event = Parameters<typeof load>[0];

async function run(locals: App.Locals, path = '/jobs?status=failed'): Promise<unknown> {
	try {
		return await load({ locals, url: new URL(`http://ui.test${path}`) } as Event);
	} catch (err) {
		return err;
	}
}

describe('(app) layout load', () => {
	it('returns the user and csrf token, and no count while asks are unavailable', async () => {
		expect(await run(signedIn(fakeRpc({}), true))).toEqual({ user: { name: 'ada', isAdmin: true }, csrf: 'csrf-1' });
	});

	it('sends a signed-out visitor to login with the local path as next', async () => {
		const err = await run({ session: { kind: 'signed-out' } });
		expect(isRedirect(err) && err.location).toBe('/login?next=%2Fjobs%3Fstatus%3Dfailed');
	});

	it('is 503 when the session lookup is unavailable', async () => {
		expect(isHttpError(await run({ session: { kind: 'unavailable' } }), 503)).toBe(true);
	});
});

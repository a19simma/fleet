import { isActionFailure, isRedirect } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { fakeRpc, signedIn } from '#lib/server/testing.js';
import { actions, load } from './+page.server.js';

type LoadEvent = Parameters<typeof load>[0];

describe('login', () => {
	it('redirects a signed-in visitor to /jobs', () => {
		let caught: unknown;
		try {
			load({ locals: signedIn(fakeRpc({})) } as LoadEvent);
		} catch (err) {
			caught = err;
		}
		expect(isRedirect(caught) && caught.location).toBe('/jobs');
	});

	it('renders for a signed-out visitor', () => {
		expect(load({ locals: { session: { kind: 'signed-out' } } } as LoadEvent)).toEqual({});
	});

	it('answers a native POST with needsJs', async () => {
		const out = await actions.default();
		expect(isActionFailure(out)).toBe(true);
		expect(out).toMatchObject({ status: 400, data: { needsJs: true } });
	});
});

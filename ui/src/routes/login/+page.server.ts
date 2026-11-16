import { fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';

/** A signed-in visitor goes straight to the job list. */
export const load: PageServerLoad = ({ locals }) => {
	if (locals.session.kind === 'signed-in') redirect(303, '/jobs');
	return {};
};

/** A native POST means JavaScript did not run: passkey sign-in needs it. */
export const actions = {
	default: () => fail(400, { needsJs: true })
} satisfies Actions;

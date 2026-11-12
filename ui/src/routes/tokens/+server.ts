import { redirect } from '@sveltejs/kit';
import type { RequestHandler } from './$types';

/** API tokens moved to the Account page. */
export const GET: RequestHandler = () => redirect(303, '/account#tokens');

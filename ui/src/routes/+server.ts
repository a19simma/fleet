import { redirect } from '@sveltejs/kit';
import type { RequestHandler } from './$types';

/** The root sends people to their job list. */
export const GET: RequestHandler = () => redirect(303, '/jobs');

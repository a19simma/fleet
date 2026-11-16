import type { RequestHandler } from './$types';

/** Liveness: the Node process answers. */
export const GET: RequestHandler = () => new Response('ok', { status: 200 });

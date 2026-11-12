import { serverConfig } from '#lib/server/config.js';
import type { RequestHandler } from './$types';

/** Readiness: 200 once a `GetSession` probe gets any gRPC status from fleet-server. */
export const GET: RequestHandler = async () => {
	const ready = await serverConfig().sessions.probe();
	return new Response(ready ? 'ready' : 'not ready', { status: ready ? 200 : 503 });
};

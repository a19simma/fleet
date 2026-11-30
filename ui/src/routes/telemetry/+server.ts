import { currentIngest } from '#lib/server/telemetry/ingest.js';
import type { RequestHandler } from './$types';

/** Takes a batch of browser telemetry. Answers 204 with no body whatever the outcome. */
export const POST: RequestHandler = ({ request, getClientAddress }) => {
	try {
		return currentIngest()(request, getClientAddress());
	} catch {
		return currentIngest()(request, 'unknown');
	}
};

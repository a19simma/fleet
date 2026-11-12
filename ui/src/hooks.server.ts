import type { Handle, ServerInit } from '@sveltejs/kit/hooks';
import { serverConfig } from '#lib/server/config.js';
import { createHandle } from '#lib/server/handle.js';

let inner: Handle | undefined;

/** Fails server start when the fleet-server URLs are missing. */
export const init: ServerInit = () => {
	const config = serverConfig();
	inner = createHandle({ sessions: config.sessions, webUpstream: config.webUrl, rpcFor: config.rpcFor });
};

/** Delegates to {@link createHandle} built from the runtime environment. */
export const handle: Handle = (input) => {
	if (inner === undefined) {
		const config = serverConfig();
		inner = createHandle({ sessions: config.sessions, webUpstream: config.webUrl, rpcFor: config.rpcFor });
	}
	return inner(input);
};

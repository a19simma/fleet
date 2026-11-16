import type { Handle, ServerInit } from '@sveltejs/kit/hooks';
import { serverConfig } from '#lib/server/config.js';
import { createHandle } from '#lib/server/handle.js';

let inner: Handle | undefined;

function built(): Handle {
	if (inner === undefined) {
		const config = serverConfig();
		inner = createHandle({ sessions: config.sessions, webUpstream: config.webUrl, origin: config.origin });
	}
	return inner;
}

/** Fails server start when the fleet-server URLs or `ORIGIN` are missing. */
export const init: ServerInit = () => {
	built();
};

/** Delegates to {@link createHandle} built from the runtime environment. */
export const handle: Handle = (input) => built()(input);

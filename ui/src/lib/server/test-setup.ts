import { vi } from 'vitest';

vi.mock('#lib/server/config.js', async () => {
	const { fakeRpcFor } = await import('#lib/server/testing.js');
	const origin = new URL('https://fleet.example');
	return {
		serverConfig: () => ({ origin, rpcFor: fakeRpcFor })
	};
});

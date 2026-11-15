import { defineConfig, devices } from '@playwright/test';

/** Ports for the two CSP modes of the fixture server. */
export const PORTS = { nonce: 4317, hash: 4318 } as const;

/** Playwright config: every fixture page under a nonce policy and a hash policy, in Chromium. */
export default defineConfig({
	testDir: 'tests/browser',
	fullyParallel: true,
	forbidOnly: true,
	reporter: 'list',
	projects: [
		{ name: 'nonce', use: { ...devices['Desktop Chrome'], baseURL: `http://127.0.0.1:${PORTS.nonce}` } },
		{ name: 'hash', use: { ...devices['Desktop Chrome'], baseURL: `http://127.0.0.1:${PORTS.hash}` } }
	],
	webServer: [
		{
			command: `node fixtures/serve.mjs nonce ${PORTS.nonce}`,
			url: `http://127.0.0.1:${PORTS.nonce}/`,
			reuseExistingServer: false,
			timeout: 20_000
		},
		{
			command: `node fixtures/serve.mjs hash ${PORTS.hash}`,
			url: `http://127.0.0.1:${PORTS.hash}/`,
			reuseExistingServer: false,
			timeout: 20_000
		}
	]
});

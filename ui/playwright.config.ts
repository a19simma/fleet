import { defineConfig, devices } from '@playwright/test';

const projects = [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }];
if (process.env.PW_FIREFOX === '1') {
	projects.push({ name: 'firefox', use: { ...devices['Desktop Firefox'] } });
}

export default defineConfig({
	testDir: 'tests/e2e',
	timeout: 30000,
	use: { baseURL: 'http://127.0.0.1:3000' },
	projects,
	webServer: [
		{
			command: 'node --experimental-transform-types --no-warnings tests/e2e/fake-grpc.ts',
			port: 4174,
			reuseExistingServer: false
		},
		{
			command: 'node tests/e2e/fake-upstream.mjs',
			url: 'http://127.0.0.1:4173/ping',
			reuseExistingServer: false,
			env: { FAKE_UPSTREAM_PORT: '4173' }
		},
		{
			command: 'node build',
			url: 'http://127.0.0.1:3000/healthz',
			reuseExistingServer: false,
			env: {
				PORT: '3000',
				HOST: '127.0.0.1',
				ORIGIN: 'http://127.0.0.1:3000',
				FLEET_GRPC_URL: 'http://127.0.0.1:4174',
				FLEET_WEB_URL: 'http://127.0.0.1:4173',
				FLEET_CLIENT_TOKEN_FILE: 'tests/e2e/client-token',
				FLEET_ASK_FIXTURES: '1'
			}
		}
	]
});

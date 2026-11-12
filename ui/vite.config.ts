import adapter from '@sveltejs/adapter-node';
import { sveltekit } from '@sveltejs/kit/vite';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vitest/config';
import { csp } from './csp.js';

export default defineConfig({
	plugins: [tailwindcss(), sveltekit({
			adapter: adapter(),
			csp,
			compilerOptions: {
				warningFilter: (warning) => warning.code !== 'a11y_no_noninteractive_tabindex'
			}
		})],
	test: {
		include: ['src/**/*.test.ts', 'tests/unit/**/*.test.ts'],
		environment: 'node',
		setupFiles: ['src/lib/server/test-setup.ts'],
		testTimeout: 20000
	}
});

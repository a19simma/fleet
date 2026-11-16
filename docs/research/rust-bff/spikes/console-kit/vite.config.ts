import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vitest/config';

/** Vite library build and Vitest config for the console kit. */
export default defineConfig({
	plugins: [svelte()],
	build: {
		lib: { entry: 'src/lib/index.ts', formats: ['es'] }
	},
	test: {
		include: ['src/**/*.test.ts'],
		environment: 'node'
	}
});

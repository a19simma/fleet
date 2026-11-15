import { readdirSync } from 'node:fs';
import { join } from 'node:path';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';

const root = join(import.meta.dirname, 'fixtures');

/** Multi-page static build of the fixture site: one HTML page per component. */
export default defineConfig({
	root,
	plugins: [tailwindcss(), svelte()],
	build: {
		outDir: join(import.meta.dirname, 'dist-fixtures'),
		emptyOutDir: true,
		modulePreload: false,
		assetsInlineLimit: 0,
		rollupOptions: {
			input: Object.fromEntries(
				readdirSync(root)
					.filter((f) => f.endsWith('.html'))
					.map((f) => [f.slice(0, -'.html'.length), join(root, f)])
			)
		}
	}
});

import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import tailwindcss from '@tailwindcss/vite';
import { createServer, defineConfig, type Plugin } from 'vite';
import { NONCE_PLACEHOLDER } from './fixtures/nonce.mjs';
import { assertRendered, injectBody, markedPages, pageName } from './fixtures/ssr-guard.js';
import svelteConfig from './svelte.config.js';

const root = join(import.meta.dirname, 'fixtures');
const svelteOptions = { ...svelteConfig, configFile: false } as const;
const htmlFiles = readdirSync(root).filter((f) => f.endsWith('.html'));

/**
 * Renders each page whose HTML carries `data-ssr` on an empty `#root` with `svelte/server` and writes the body into it.
 * Fails the build when a page emits head markup or a script tag, or when a marked page was not rendered.
 */
function ssrFixtures(): Plugin {
	const rendered = new Set<string>();
	let marked = new Set<string>();
	return {
		name: 'fixture-ssr',
		apply: 'build',
		buildStart() {
			rendered.clear();
			marked = markedPages(htmlFiles.map((f) => [f.slice(0, -'.html'.length), readFileSync(join(root, f), 'utf8')] as const));
		},
		async transformIndexHtml(html, ctx) {
			const name = pageName(ctx.filename, root);
			if (name === undefined || !marked.has(name)) return html;
			const server = await createServer({
				configFile: false,
				root,
				logLevel: 'silent',
				appType: 'custom',
				server: { middlewareMode: true, hmr: false, ws: false },
				plugins: [svelte(svelteOptions)]
			});
			try {
				const { render } = (await server.ssrLoadModule('svelte/server')) as typeof import('svelte/server');
				const page = (await server.ssrLoadModule(`/pages/${name}.svelte`)) as { default: import('svelte').Component };
				const out = injectBody(name, html, render(page.default));
				rendered.add(name);
				return out;
			} finally {
				await server.close();
			}
		},
		closeBundle() {
			assertRendered(marked, rendered);
		}
	};
}

/** Multi-page static build of the fixture site: one HTML page per component. */
export default defineConfig({
	root,
	plugins: [tailwindcss(), svelte(svelteOptions), ssrFixtures()],
	html: { cspNonce: NONCE_PLACEHOLDER },
	build: {
		outDir: join(import.meta.dirname, 'dist-fixtures'),
		emptyOutDir: true,
		modulePreload: false,
		assetsInlineLimit: 0,
		rollupOptions: {
			input: Object.fromEntries(htmlFiles.map((f) => [f.slice(0, -'.html'.length), join(root, f)]))
		}
	}
});

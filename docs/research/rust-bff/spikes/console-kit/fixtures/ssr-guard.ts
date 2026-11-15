/**
 * Pure checks for the fixture SSR build step: which pages opt in, where their output goes, and what output is refused.
 *
 * @module
 */
import { realpathSync } from 'node:fs';
import { basename, dirname } from 'node:path';

/** Empty `#root` that opts a fixture page into build-time server rendering. */
export const SSR_MARKER = '<main id="root" data-ssr></main>';

/** Names of the pages, given as `[name, html]` pairs, whose HTML carries the SSR marker. */
export function markedPages(pages: Iterable<readonly [string, string]>): Set<string> {
	const out = new Set<string>();
	for (const [name, html] of pages) if (html.includes(SSR_MARKER)) out.add(name);
	return out;
}

/** Page name for an HTML file that sits directly in `root`, comparing real paths; undefined for any other file. */
export function pageName(file: string, root: string): string | undefined {
	if (dirname(realpathSync(file)) !== realpathSync(root)) return undefined;
	const base = basename(file);
	return base.endsWith('.html') ? base.slice(0, -'.html'.length) : undefined;
}

/** Puts a server-rendered body into the single marked `#root`; throws on head markup, script tags or a marker count other than one. */
export function injectBody(name: string, html: string, out: { head: string; body: string }): string {
	if (html.split(SSR_MARKER).length !== 2) throw new Error(`fixture ${name} needs exactly one marked empty #root`);
	if (out.head.trim() !== '') throw new Error(`fixture ${name} renders head markup`);
	if (/<script/i.test(out.body)) throw new Error(`fixture ${name} renders a script tag`);
	return html.replace(SSR_MARKER, () => `<main id="root" data-ssr>${out.body}</main>`);
}

/** Throws when a marked page was not rendered. */
export function assertRendered(marked: ReadonlySet<string>, rendered: ReadonlySet<string>): void {
	const missed = [...marked].filter((name) => !rendered.has(name)).sort();
	if (missed.length > 0) throw new Error(`marked fixtures not server-rendered: ${missed.join(', ')}`);
}

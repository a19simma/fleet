/**
 * Shared helpers for the fixture browser tests.
 *
 * @module
 */
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import type { Page } from '@playwright/test';

/** Absolute path of the console-kit root. */
export const KIT = join(import.meta.dirname, '..', '..');

/** Every component name in `src/lib/components`, sorted. */
export const COMPONENTS: readonly string[] = readdirSync(join(KIT, 'src', 'lib', 'components'))
	.filter((f) => f.endsWith('.svelte'))
	.map((f) => f.slice(0, -'.svelte'.length))
	.sort();

/** Fixture source files for a component: its HTML page and its Svelte page. */
export function fixtureFiles(name: string): readonly string[] {
	return [join(KIT, 'fixtures', `${name}.html`), join(KIT, 'fixtures', 'pages', `${name}.svelte`)];
}

/** Installs a listener that records every CSP violation before any page script runs. */
export async function collectViolations(page: Page): Promise<() => Promise<string[]>> {
	const consoleErrors: string[] = [];
	page.on('console', (msg) => {
		if (/Content Security Policy/i.test(msg.text())) consoleErrors.push(msg.text());
	});
	await page.addInitScript(() => {
		const sink: string[] = [];
		Object.defineProperty(globalThis, '__cspViolations', { value: sink });
		document.addEventListener('securitypolicyviolation', (e) => {
			sink.push(`${e.effectiveDirective} ${e.blockedURI}`);
		});
	});
	return async () => {
		const events = await page.evaluate(() => (globalThis as unknown as { __cspViolations: string[] }).__cspViolations.slice());
		return [...events, ...consoleErrors];
	};
}

/** Lowercases a hex colour and expands the three-digit form, so minified and source values compare equal. */
export function normaliseColour(value: string): string {
	const v = value.toLowerCase();
	const short = /^#([0-9a-f])([0-9a-f])([0-9a-f])$/.exec(v);
	return short === null ? v : `#${short[1]}${short[1]}${short[2]}${short[2]}${short[3]}${short[3]}`;
}

/** Custom properties of one rule body, keyed by name. */
function declarations(body: string): Map<string, string> {
	const out = new Map<string, string>();
	for (const m of body.matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) {
		if (m[1] !== undefined && m[2] !== undefined) out.set(m[1], normaliseColour(m[2].trim()));
	}
	return out;
}

/** Dark (default) and light colour tokens parsed from `tokens.css`. */
export function tokenPalettes(): { dark: Map<string, string>; light: Map<string, string> } {
	const css = readFileSync(join(KIT, 'src', 'lib', 'tokens.css'), 'utf8');
	const root = /^:root\s*\{([^}]*)\}/m.exec(css);
	const light = /@media\s*\(prefers-color-scheme:\s*light\)\s*\{\s*:root\s*\{([^}]*)\}/.exec(css);
	if (root?.[1] === undefined || light?.[1] === undefined) throw new Error('tokens.css shape changed');
	return { dark: declarations(root[1]), light: declarations(light[1]) };
}

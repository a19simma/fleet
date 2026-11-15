/** Source and HTML scanners shared by the kit's guard tests. */
import { readdirSync } from 'node:fs';
import { join } from 'node:path';

/** Absolute path of the kit's `src/lib`. */
export const LIB = join(import.meta.dirname, '..', 'lib');

/** Absolute path of the kit's component directory. */
export const COMPONENT_DIR = join(LIB, 'components');

/** Number of components the kit ships. */
export const COMPONENT_COUNT = 15;

/** Every non-test `.ts` and `.svelte` file under `dir`, recursively. */
export function kitSources(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
		const p = join(dir, e.name);
		if (e.isDirectory()) return kitSources(p);
		return /\.(ts|svelte)$/.test(e.name) && !e.name.endsWith('.test.ts') ? [p] : [];
	});
}

/** Every component name in the component directory, sorted. */
export function componentNames(): string[] {
	return readdirSync(COMPONENT_DIR)
		.filter((f) => f.endsWith('.svelte'))
		.map((f) => f.slice(0, -'.svelte'.length))
		.sort();
}

const TAG = /<[a-zA-Z](?:"[^"]*"|'[^']*'|[^'">])*>/g;
const ATTR = /\s([^\s"'=<>/]+)(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?/g;

/** Every attribute name, lower-cased, on every start tag in `html`. */
export function attributeNames(html: string): string[] {
	const names: string[] = [];
	for (const tag of html.match(TAG) ?? []) {
		for (const m of tag.slice(1).matchAll(ATTR)) {
			if (m[1] !== undefined) names.push(m[1].toLowerCase());
		}
	}
	return names;
}

/** True when rendered `html` carries a `style` attribute in any letter case. */
export function hasStyleAttribute(html: string): boolean {
	return attributeNames(html).includes('style');
}

/** True when Svelte `source` holds a `style=` attribute or a `style:` directive. */
export function hasStyleInSource(source: string): boolean {
	return /\sstyle\s*=/i.test(source) || /\sstyle:[a-z-]/i.test(source);
}

const BANNED: readonly [string, RegExp][] = [
	['$app import', /['"`]\$app\//],
	['$env import', /['"`]\$env\//],
	['fetch call', /\bfetch\s*\(/],
	['server import', /['"`][^'"`\n]*\/server(?:\/[^'"`\n]*)?['"`]/]
];

/** Names of banned imports or calls found in `source`. */
export function bannedUses(source: string): string[] {
	return BANNED.filter(([, re]) => re.test(source)).map(([name]) => name);
}

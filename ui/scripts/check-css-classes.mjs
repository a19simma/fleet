/**
 * Fails when a class written in a Svelte template is missing from the built stylesheet.
 *
 * Usage: `node scripts/check-css-classes.mjs [srcDir] [cssDir]`, run after `vite build`.
 * Reads literal `class="..."` attributes, quoted strings inside `class={...}`, and `class:name`
 * directives from every `.svelte` file under srcDir, then looks for each class as a selector in
 * every `.css` file under cssDir. Inside an expression it takes the string literals a branch can
 * return and skips operands of comparisons and call arguments. Classes built at runtime from
 * variables are not checked.
 */
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

const srcDir = process.argv[2] ?? 'src';
const cssDir = process.argv[3] ?? 'build/client/_app/immutable/assets';

function walk(dir, ext) {
	const out = [];
	for (const name of readdirSync(dir)) {
		const path = join(dir, name);
		if (statSync(path).isDirectory()) out.push(...walk(path, ext));
		else if (path.endsWith(ext)) out.push(path);
	}
	return out;
}

function addTokens(set, text, file) {
	for (const token of text.split(/\s+/)) {
		if (token && /^[A-Za-z0-9_:/[\].#%(),!@&*>+~=-]+$/.test(token)) set.set(token, file);
	}
}

function templateClasses(files) {
	const found = new Map();
	for (const file of files) {
		const text = readFileSync(file, 'utf8').replace(/<script[\s\S]*?<\/script>|<style[\s\S]*?<\/style>/g, '');
		for (const m of text.matchAll(/\bclass="([^"]*)"/g)) {
			addTokens(found, m[1].replace(/\{[^}]*\}/g, ' '), file);
			for (const inner of m[1].matchAll(/\{([^}]*)\}/g)) {
				for (const s of inner[1].matchAll(/(?:^|[?:(]|&&|\|\|)\s*(?:'([^']*)'|"([^"]*)"|`([^`$]*)`)(?!\s*(?:===?|!==?|\)))/g))
					addTokens(found, s[1] ?? s[2] ?? s[3], file);
			}
		}
		for (const m of text.matchAll(/\bclass=\{([^}]*)\}/g)) {
			for (const s of m[1].matchAll(/(?:^|[?:(]|&&|\|\|)\s*(?:'([^']*)'|"([^"]*)"|`([^`$]*)`)(?!\s*(?:===?|!==?|\)))/g))
				addTokens(found, s[1] ?? s[2] ?? s[3], file);
		}
		for (const m of text.matchAll(/\bclass:([A-Za-z0-9_-]+)/g)) found.set(m[1], file);
	}
	return found;
}

function cssClasses(files) {
	const found = new Set();
	for (const file of files) {
		const css = readFileSync(file, 'utf8');
		for (const m of css.matchAll(/\.((?:\\.|[A-Za-z0-9_-])+)/g)) found.add(m[1].replace(/\\(.)/g, '$1'));
	}
	return found;
}

const cssFiles = walk(cssDir, '.css');
if (cssFiles.length === 0) {
	console.error(`no .css files under ${cssDir}: run the build first`);
	process.exit(2);
}
const used = templateClasses(walk(srcDir, '.svelte'));
const built = cssClasses(cssFiles);
const missing = [...used].filter(([cls]) => !built.has(cls));
if (missing.length > 0) {
	for (const [cls, file] of missing) console.error(`${relative(process.cwd(), file)}: class "${cls}" is missing from the built CSS`);
	console.error(`${missing.length} template classes missing from ${cssFiles.length} built stylesheet(s)`);
	process.exit(1);
}
console.log(`ok: ${used.size} template classes found in the built CSS`);

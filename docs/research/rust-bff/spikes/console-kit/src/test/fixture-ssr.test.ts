/**
 * The fixture SSR guard picks marked pages, resolves page names by real path, and refuses unsafe or missing output.
 *
 * @module
 */
import { mkdirSync, mkdtempSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { SSR_MARKER, assertRendered, injectBody, markedPages, pageName } from '../../fixtures/ssr-guard.js';

const PAGE = `<body>${SSR_MARKER}</body>`;

describe('markedPages', () => {
	it('selects only pages with the data-ssr root', () => {
		expect([
			...markedPages([
				['A', PAGE],
				['B', '<main id="root"></main>']
			])
		]).toEqual(['A']);
	});
});

describe('pageName', () => {
	const base = mkdtempSync(join(tmpdir(), 'fixture-ssr-'));
	const root = join(base, 'root');
	mkdirSync(root);
	writeFileSync(join(root, 'A.html'), PAGE);
	symlinkSync(root, join(base, 'link'));
	mkdirSync(join(base, 'other'));
	writeFileSync(join(base, 'other', 'A.html'), PAGE);

	it('names a page in root', () => {
		expect(pageName(join(root, 'A.html'), root)).toBe('A');
	});

	it('matches a page reached through a symlinked root', () => {
		expect(pageName(join(base, 'link', 'A.html'), root)).toBe('A');
	});

	it('refuses a same-named page outside root', () => {
		expect(pageName(join(base, 'other', 'A.html'), root)).toBeUndefined();
	});
});

describe('injectBody', () => {
	it('writes the body into the marked root', () => {
		expect(injectBody('A', PAGE, { head: '', body: '<p>$& hi</p>' })).toBe('<body><main id="root" data-ssr><p>$& hi</p></main></body>');
	});

	it('throws on head markup', () => {
		expect(() => injectBody('A', PAGE, { head: '<title>x</title>', body: '' })).toThrow('fixture A renders head markup');
	});

	it.each(['<script>x</script>', '<SCRIPT src="x"></SCRIPT>'])('throws on a script tag in the body: %s', (body) => {
		expect(() => injectBody('A', PAGE, { head: '', body })).toThrow('fixture A renders a script tag');
	});

	it.each([
		['none', '<body></body>'],
		['two', PAGE + PAGE]
	])('throws with %s marked roots', (_n, html) => {
		expect(() => injectBody('A', html, { head: '', body: '' })).toThrow('fixture A needs exactly one marked empty #root');
	});
});

describe('assertRendered', () => {
	it('passes when every marked page rendered', () => {
		expect(() => {
			assertRendered(new Set(['A']), new Set(['A']));
		}).not.toThrow();
	});

	it('throws naming a marked page that did not render', () => {
		expect(() => {
			assertRendered(new Set(['A', 'B']), new Set(['A']));
		}).toThrow('marked fixtures not server-rendered: B');
	});
});

/**
 * Every kit link goes through localHref and survives duplicate hrefs.
 *
 * @module
 */
import { readFileSync } from 'node:fs';
import { createRawSnippet } from 'svelte';
import { parse } from 'svelte/compiler';
import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import EmptyState from './EmptyState.svelte';
import ErrorState from './ErrorState.svelte';
import PageHeader from './PageHeader.svelte';
import Sidebar from './Sidebar.svelte';
import Tabs from './Tabs.svelte';

const HOSTILE = ['https://evil.test/', '//evil.test', 'javascript:alert(1)', '/\\evil.test'];

const children = createRawSnippet(() => ({ render: () => '<p>body</p>' }));

function sidebar(props: Record<string, unknown>): string {
	return render(Sidebar, {
		props: { groups: [], currentPath: '/jobs', userName: 'u', signOutAction: '/logout', children, ...props }
	}).body;
}

function anchors(html: string): string[] {
	return [...html.matchAll(/<a\b[^>]*>/g)].map((m) => m[0]);
}

function leaks(html: string): boolean {
	return anchors(html).some((a) => a.includes('evil.test') || a.includes('javascript:'));
}

describe('hostile hrefs render no anchor', () => {
	it.each(HOSTILE)('EmptyState action %s', (href) => {
		const { body } = render(EmptyState, { props: { title: 't', action: { href, label: 'Go' } } });
		expect(leaks(body)).toBe(false);
		expect(anchors(body)).toHaveLength(0);
	});

	it.each(HOSTILE)('PageHeader action %s', (href) => {
		const { body } = render(PageHeader, { props: { title: 't', action: { href, label: 'Go' } } });
		expect(leaks(body)).toBe(false);
		expect(anchors(body)).toHaveLength(0);
	});

	it.each(HOSTILE)('Tabs item %s', (href) => {
		const { body } = render(Tabs, {
			props: {
				label: 'x',
				items: [
					{ href, label: 'Bad', current: false },
					{ href: '/ok', label: 'Ok', current: true }
				]
			}
		});
		expect(leaks(body)).toBe(false);
		expect(anchors(body)).toHaveLength(1);
	});

	it.each(HOSTILE)('ErrorState retryHref %s', (href) => {
		const { body } = render(ErrorState, { props: { status: 503, retryHref: href } });
		expect(leaks(body)).toBe(false);
		expect(anchors(body)).toHaveLength(0);
	});

	it.each(HOSTILE)('Sidebar homeHref %s', (href) => {
		expect(leaks(sidebar({ homeHref: href }))).toBe(false);
	});

	it.each(HOSTILE)('Sidebar accountHref %s', (href) => {
		expect(leaks(sidebar({ accountHref: href }))).toBe(false);
	});

	it.each(HOSTILE)('Sidebar link %s', (href) => {
		const body = sidebar({ groups: [{ id: 'g', label: 'G', links: [{ href, label: 'Bad' }] }] });
		expect(leaks(body)).toBe(false);
		expect(body).not.toContain('Bad');
	});
});

describe('local links render one anchor', () => {
	it('EmptyState marks reload links', () => {
		const { body } = render(EmptyState, { props: { title: 't', action: { href: '/x', label: 'Go', reload: true } } });
		expect(anchors(body)).toHaveLength(1);
		expect(anchors(body)[0]).toContain('data-sveltekit-reload=""');
	});

	it('PageHeader keeps a local action and marks reload', () => {
		const { body } = render(PageHeader, { props: { title: 't', action: { href: '/new', label: 'New', reload: true } } });
		expect(anchors(body)).toHaveLength(1);
		expect(anchors(body)[0]).toContain('href="/new"');
		expect(anchors(body)[0]).toContain('data-sveltekit-reload=""');
	});

	it('PageHeader omits reload when unset', () => {
		const { body } = render(PageHeader, { props: { title: 't', action: { href: '/new', label: 'New' } } });
		expect(anchors(body)[0]).not.toContain('data-sveltekit-reload');
	});

	it('ErrorState keeps a local retry', () => {
		const { body } = render(ErrorState, { props: { status: 503, retryHref: '/jobs' } });
		expect(anchors(body)).toEqual([expect.stringContaining('href="/jobs"')]);
	});
});

describe('duplicate hrefs render', () => {
	it('Tabs', () => {
		const { body } = render(Tabs, {
			props: {
				label: 'x',
				items: [
					{ href: '/a', label: 'A', current: true },
					{ href: '/a', label: 'A2', current: false }
				]
			}
		});
		expect(anchors(body)).toHaveLength(2);
	});

	it('Sidebar', () => {
		const body = sidebar({
			groups: [
				{
					id: 'g',
					label: 'G',
					links: [
						{ href: '/a', label: 'A' },
						{ href: '/a', label: 'A2' }
					]
				}
			]
		});
		expect(body).toContain('A2');
	});
});

function eachKeys(node: unknown, out: string[]): string[] {
	if (Array.isArray(node)) {
		for (const n of node) eachKeys(n, out);
	} else if (node !== null && typeof node === 'object') {
		const rec = node as Record<string, unknown>;
		if (rec['type'] === 'EachBlock' && rec['key'] !== undefined && rec['key'] !== null) {
			const key = rec['key'] as { start: number; end: number };
			out.push(`${key.start}:${key.end}`);
		}
		for (const [k, v] of Object.entries(rec)) if (k !== 'key') eachKeys(v, out);
	}
	return out;
}

describe('keyed each blocks never key on href alone', () => {
	it.each(['Sidebar.svelte', 'Tabs.svelte'])('%s', (file) => {
		const source = readFileSync(new URL(file, import.meta.url), 'utf8');
		const keys = eachKeys(parse(source, { modern: true }).fragment, []).map((range) => {
			const [start, end] = range.split(':').map(Number);
			return source.slice(start, end).trim();
		});
		expect(keys.filter((k) => /^\w+\.href$/u.test(k))).toEqual([]);
	});
});

describe('Sidebar current()', () => {
	function marked(currentPath: string, href: string): boolean {
		const body = sidebar({ currentPath, groups: [{ id: 'g', label: 'G', links: [{ href, label: 'Target' }] }] });
		return anchors(body).some((a) => a.includes(`href="${href}"`) && a.includes('aria-current="page"'));
	}

	it.each([
		['/jobs?x=1', '/jobs', true],
		['/jobs/', '/jobs', true],
		['/jobs#h', '/jobs', true],
		['/jobs', '/jobs/', true],
		['/jobs', '/jobs?tab=1', true],
		['/jobs/7?x=1#h', '/jobs', true],
		['/jobsx', '/jobs', false],
		['/jobs', '/', false],
		['/', '/', true],
		['/?x=1', '/', true]
	])('path %s vs link %s is %s', (currentPath, href, expected) => {
		expect(marked(currentPath, href)).toBe(expected);
	});
});

/**
 * Server-rendered markup of the kit components: frames, pressed states, kind leads, input sizes and nav link state.
 *
 * @module
 */
import { createRawSnippet } from 'svelte';
import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import { pageMessage } from '../page-messages.js';
import Button from './Button.svelte';
import CopyOnce from './CopyOnce.svelte';
import EmptyState from './EmptyState.svelte';
import Field from './Field.svelte';
import MetaGrid from './MetaGrid.svelte';
import NeedsJs from './NeedsJs.svelte';
import Notice from './Notice.svelte';
import Select from './Select.svelte';
import Sidebar from './Sidebar.svelte';
import StatusBadge from './StatusBadge.svelte';
import Table from './Table.svelte';

const msg = createRawSnippet(() => ({ render: () => '<span>hello</span>' }));
const empty = createRawSnippet(() => ({ render: () => '<p>none</p>' }));

function classes(html: string, tag: string): string[] {
	return [...html.matchAll(new RegExp(`<${tag}[^>]*class="([^"]*)"`, 'g'))].map((m) => m[1] ?? '');
}

function buttonClass(variant: 'primary' | 'secondary' | 'sidebar' | 'danger' | 'ghost', size: 'sm' | 'md' = 'md'): string[] {
	return (classes(render(Button, { props: { variant, size, children: msg } }).body, 'button')[0] ?? '').split(/\s+/);
}

function sizes(cls: string | undefined): string[] {
	return (cls ?? '').split(/\s+/).filter((c) => /^(md:)?text-(base|body)$/.test(c));
}

describe('Button', () => {
	it.each(['md', 'sm'] as const)('secondary %s uses the neutral border', (size) => {
		const cls = buttonClass('secondary', size);
		expect(cls).toContain('border-neutral');
		expect(cls).not.toContain('border-line');
	});

	it('primary hover and press use the strong link shade', () => {
		expect(buttonClass('primary')).toEqual(expect.arrayContaining(['press:bg-link-strong', 'press:border-link-strong']));
		expect(buttonClass('primary')).not.toContain('opacity-90');
	});

	it('secondary has a pressed fill distinct from hover', () => {
		expect(buttonClass('secondary')).toEqual(expect.arrayContaining(['enabled:hover:bg-hover', 'enabled:active:bg-nav-hover']));
	});

	it('sidebar hovers and presses with the nav hover fill', () => {
		expect(buttonClass('sidebar')).toEqual(expect.arrayContaining(['border-neutral', 'press:bg-nav-hover']));
	});

	it('danger fills with error on hover and press and adds a pressed border', () => {
		expect(buttonClass('danger')).toEqual(expect.arrayContaining(['press:bg-error', 'press:text-surface', 'enabled:active:border-fg']));
	});
});

describe('Notice', () => {
	it.each([
		['info', '●', 'Info:', 'status', 'border-s-info'],
		['success', '✓', 'Success:', 'status', 'border-s-success'],
		['warning', '▲', 'Warning:', 'alert', 'border-s-warning'],
		['error', '✕', 'Error:', 'alert', 'border-s-error']
	] as const)('%s leads with its glyph and word, takes its role and border, and has no outer margin', (kind, glyph, word, role, border) => {
		const { body } = render(Notice, { props: { kind, children: msg } });
		expect(body).toContain(`<span class="shrink-0" aria-hidden="true">${glyph}</span>`);
		expect(body).toContain(`<span class="min-w-0"><span class="sr-only">${word}</span>`);
		expect(body).toContain(`role="${role}"`);
		const cls = classes(body, 'div')[0]?.split(/\s+/) ?? [];
		expect(cls).toEqual(expect.arrayContaining(['border-neutral', border]));
		expect(cls.filter((c) => /^m[ytb]?-/.test(c))).toEqual([]);
	});
});

describe('NeedsJs', () => {
	it('server-renders a bare warning Notice with no wrapper', () => {
		const { body } = render(NeedsJs, { props: { message: 'Needs JS.' } });
		const html = body.replace(/<!--[^]*?-->/g, '').trim();
		expect(html).toMatch(/^<div class="[^"]*rounded-field[^"]*" role="alert" data-kind="warning">[\s\S]*Needs JS\.<\/span><\/div>$/);
	});
});

describe('CopyOnce', () => {
	it('frames the secret with neutral and line borders and renders children in their own block', () => {
		const { body } = render(CopyOnce, { props: { id: 'c', value: 'v', label: 'L', children: msg } });
		expect(classes(body, 'section')[0]).toContain('border-neutral');
		expect(classes(body, 'pre')[0]).toContain('border-line');
		expect(body).toContain('<div class="mt-2 text-small"><span>hello</span>');
	});

	it('server-renders no Copy button and an empty live region', () => {
		const { body } = render(CopyOnce, { props: { id: 'c', value: 'v', label: 'L' } });
		expect(body).not.toContain('<button');
		expect(body).toMatch(/<span aria-live="polite"[^>]*><\/span>/);
	});
});

describe('EmptyState', () => {
	it('frame is dashed neutral', () => {
		expect(render(EmptyState, { props: { title: 'T' } }).body).toContain('border-dashed border-neutral');
	});
});

describe('ErrorState copy', () => {
	it('does not repeat the 404 heading in the body', () => {
		expect(pageMessage(404)).toBe('This page does not exist or was moved.');
	});
});

describe('Table', () => {
	it('insets the region focus ring and pads a visible caption', () => {
		const row = createRawSnippet(() => ({ render: () => '<tr><td>x</td></tr>' }));
		const { body } = render(Table, { props: { id: 't', caption: 'T', columns: [{ key: 'a', label: 'A' }], rows: ['x'], row, empty } });
		expect(body).toContain('focus-visible:outline-offset-[-2px]');
		expect(classes(body, 'caption')[0]).toContain('px-2');
	});
});

describe('MetaGrid', () => {
	it('aligns pairs on the baseline', () => {
		expect(classes(render(MetaGrid, { props: { items: [{ label: 'a', value: 'b' }] } }).body, 'dl')[0]).toContain('items-baseline');
	});
});

describe('StatusBadge', () => {
	it('gives the glyph a fixed 1em box', () => {
		expect(render(StatusBadge, { props: { status: 'done' } }).body).toContain('class="inline-block w-[1em] text-center');
	});
});

describe('Field and Select', () => {
	it('marks a required label visibly', () => {
		const { body } = render(Field, { props: { id: 'f', label: 'Name', name: 'n', required: true } });
		expect(body.replace(/<!--[^]*?-->/g, '')).toMatch(/<label[^>]*>Name <span class="[^"]*text-muted[^"]*">\(required\)<\/span><\/label>/);
	});

	it('leaves an optional label unmarked', () => {
		expect(render(Field, { props: { id: 'f', label: 'Name', name: 'n' } }).body).not.toContain('(required)');
	});

	it('Field input is 16px below md and 14px from md', () => {
		expect(sizes(classes(render(Field, { props: { id: 'f', label: 'L', name: 'n' } }).body, 'input')[0])).toEqual([
			'text-base',
			'md:text-body'
		]);
	});

	it('Select is 16px below md and 14px from md', () => {
		const { body } = render(Select, { props: { id: 's', label: 'L', name: 'n', options: [{ value: 'a', label: 'A' }], value: 'a' } });
		expect(sizes(classes(body, 'select')[0])).toEqual(['text-base', 'md:text-body']);
	});
});

describe('Sidebar', () => {
	const groups = [
		{
			id: 'run',
			label: 'Run',
			links: [
				{ href: '/jobs', label: 'Jobs' },
				{ href: '/boxes', label: 'Boxes' }
			]
		}
	];
	const { body } = render(Sidebar, { props: { groups, currentPath: '/boxes', userName: 'u', signOutAction: '/logout', children: msg } });
	const link = (label: string): string[] => (new RegExp(`<a[^>]*class="([^"]*)"[^>]*>${label}<`).exec(body)?.[1] ?? '').split(/\s+/);

	it('current nav link is marked and semibold, others regular with a transparent edge', () => {
		expect(link('Boxes')).toEqual(expect.arrayContaining(['border-link', 'bg-hover', 'font-semibold', 'hover:bg-nav-hover']));
		expect(link('Jobs')).toEqual(expect.arrayContaining(['border-transparent', 'hover:bg-nav-hover']));
		expect(link('Jobs')).not.toContain('font-semibold');
		expect(link('Account')).toEqual(expect.arrayContaining(['border-transparent', 'hover:bg-nav-hover']));
	});

	it('nav links never use the row hover fill', () => {
		expect(body).not.toContain('hover:bg-hover');
	});

	it('Sign out renders the sidebar Button', () => {
		const signOut = (/<button[^>]*class="([^"]*)"[^>]*>\s*Sign out/.exec(body.replace(/<!--[^]*?-->/g, ''))?.[1] ?? '').split(/\s+/);
		expect(signOut).toEqual(expect.arrayContaining(['border-neutral', 'press:bg-nav-hover', 'h-7']));
	});
});

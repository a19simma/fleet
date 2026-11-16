import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createRawSnippet, type Component } from 'svelte';
import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import Button from '../lib/components/Button.svelte';
import CopyOnce from '../lib/components/CopyOnce.svelte';
import EmptyState from '../lib/components/EmptyState.svelte';
import ErrorState from '../lib/components/ErrorState.svelte';
import Field from '../lib/components/Field.svelte';
import MetaGrid from '../lib/components/MetaGrid.svelte';
import NeedsJs from '../lib/components/NeedsJs.svelte';
import Notice from '../lib/components/Notice.svelte';
import PageHeader from '../lib/components/PageHeader.svelte';
import Select from '../lib/components/Select.svelte';
import Sidebar from '../lib/components/Sidebar.svelte';
import StatusBadge from '../lib/components/StatusBadge.svelte';
import Table from '../lib/components/Table.svelte';
import Tabs from '../lib/components/Tabs.svelte';
import Time from '../lib/components/Time.svelte';
import { COMPONENT_DIR, componentNames, hasStyleAttribute, hasStyleInSource } from './scan.js';

const text = (s: string) => createRawSnippet(() => ({ render: () => `<span>${s}</span>` }));
const row = createRawSnippet((r: () => unknown) => ({ render: () => `<tr><td>${String(r())}</td></tr>` }));

type AnyComponent = Component<Record<string, unknown>>;
type Case = readonly [AnyComponent, Record<string, unknown>];
const kase = <P extends object>(c: Component<P>, p: NoInfer<P>): Case => [c as AnyComponent, p as Record<string, unknown>];

const CASES: Record<string, readonly Case[]> = {
	Button: [
		kase(Button, { children: text('Save'), variant: 'primary' }),
		kase(Button, { children: text('Save'), pending: true, pendingLabel: 'Saving' })
	],
	CopyOnce: [kase(CopyOnce, { id: 'tok', value: 'secret', label: 'Token', children: text('extra') })],
	EmptyState: [kase(EmptyState, { title: 'No jobs', hint: 'Start one', action: { href: '/jobs/new', label: 'New', reload: true } })],
	ErrorState: [kase(ErrorState, { status: 503, retryHref: '/jobs' }), kase(ErrorState, { status: 404 })],
	Field: [kase(Field, { id: 'n', label: 'Name', name: 'name', hint: 'h', error: 'e' })],
	MetaGrid: [kase(MetaGrid, { items: [{ label: 'A', value: 'x', mono: true }, { label: 'B' }, { label: 'C', snippet: text('s') }] })],
	NeedsJs: [kase(NeedsJs, { message: 'Needs JavaScript' })],
	Notice: [kase(Notice, { kind: 'error', children: text('Bad') })],
	PageHeader: [kase(PageHeader, { title: 'Jobs', action: { href: '/jobs/new', label: 'New' }, meta: text('m') })],
	Select: [
		kase(Select, {
			id: 's',
			label: 'Pick',
			name: 'p',
			value: 'b',
			options: [
				{ value: 'a', label: 'A' },
				{ value: 'b', label: 'B' }
			]
		})
	],
	Sidebar: [
		kase(Sidebar, {
			groups: [
				{
					id: 'run',
					label: 'Run',
					links: [
						{ href: '/jobs', label: 'Jobs' },
						{ href: '/work', label: 'Work', reload: true }
					]
				}
			],
			currentPath: '/jobs/7',
			userName: 'ada',
			signOutAction: '/logout',
			csrf: 'c',
			children: text('main')
		})
	],
	StatusBadge: [kase(StatusBadge, { status: 'running' }), kase(StatusBadge, { status: 'nope' })],
	Table: [
		kase(Table, {
			id: 't',
			caption: 'Jobs',
			columns: [{ key: 'a', label: 'A', numeric: true }],
			rows: ['r1'],
			row,
			empty: text('none'),
			compact: true
		}),
		kase(Table, { id: 't', caption: 'Jobs', columns: [], rows: [], row, empty: text('none') })
	],
	Tabs: [
		kase(Tabs, {
			label: 'Job',
			items: [
				{ href: '/a', label: 'A', current: true },
				{ href: '/b', label: 'B', current: false }
			]
		})
	],
	Time: [kase(Time, { ms: 0, nowMs: 60_000 }), kase(Time, { ms: undefined, nowMs: 0 })]
};

const names = componentNames();

describe('style scanners', () => {
	it.each(['<p style="color:red">', '<p STYLE="x">', "<p data-x='a>' Style=y>", '<div style>', '<i\nstyle = "a">'])('flags %j', (html) => {
		expect(hasStyleAttribute(html)).toBe(true);
	});

	it.each(['<p data-style="x">', '<p class="style">', 'style="x" outside a tag', '<p title="style=x">'])('passes %j', (html) => {
		expect(hasStyleAttribute(html)).toBe(false);
	});

	it.each(['<p style:color={c}>', '<p Style="x">', '<p style={s}>'])('flags source %j', (src) => {
		expect(hasStyleInSource(src)).toBe(true);
	});

	it('passes clean source', () => {
		expect(hasStyleInSource('<p class="x" data-style="y">')).toBe(false);
	});
});

describe('no style in any component', () => {
	it('has a render case for every component file and no stale case', () => {
		expect(names).toEqual(Object.keys(CASES).sort());
	});

	it.each(Object.entries(CASES).flatMap(([name, cases]) => cases.map((c, i) => [`${name}#${i}`, c] as const)))(
		'%s renders without style',
		(_n, [C, props]) => {
			const { body, head } = render(C, { props });
			expect(body.length).toBeGreaterThan(0);
			expect(hasStyleAttribute(body + head)).toBe(false);
		}
	);

	it.each(names.map((n) => `${n}.svelte`))('%s source has no style attribute or directive', (f) => {
		expect(hasStyleInSource(readFileSync(join(COMPONENT_DIR, f), 'utf8'))).toBe(false);
	});
});

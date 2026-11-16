/**
 * Time renders its none branch for bad input; Table hands rows a per-column cell class.
 *
 * @module
 */
import { createRawSnippet } from 'svelte';
import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import Table from './Table.svelte';
import Time from './Time.svelte';

const empty = createRawSnippet(() => ({ render: () => '<p>none</p>' }));

describe('Time', () => {
	it('renders none for non-finite or out-of-range ms', () => {
		for (const ms of [NaN, Infinity, -Infinity, 8.64e15 + 1]) {
			const { body } = render(Time, { props: { ms, nowMs: 0 } });
			expect(body, String(ms)).toContain('<span class="sr-only">none</span>');
			expect(body, String(ms)).not.toContain('<time');
		}
	});
});

describe('Table', () => {
	it('gives the numeric thirteenth column the num class', () => {
		const columns = Array.from({ length: 13 }, (_, i) => ({ key: `c${i}`, label: `C${i}`, numeric: i === 12 }));
		const row = createRawSnippet((r: () => unknown, cell: () => (key: string) => string) => ({
			render: () => `<tr>${columns.map((c) => `<td class="${cell()(c.key)}">${String(r())}</td>`).join('')}</tr>`
		}));
		const { body } = render(Table, { props: { id: 't', caption: 'T', columns, rows: ['x'], row, empty } });
		const cells = [...body.matchAll(/<td class="([^"]*)"/g)].map((m) => m[1]);
		expect(cells).toHaveLength(13);
		expect(cells[12]).toBe('num');
		expect(cells.slice(0, 12).every((c) => c === '')).toBe(true);
	});

	it('does not misassign num to a cell after a colspan', () => {
		const columns = [
			{ key: 'a', label: 'A' },
			{ key: 'b', label: 'B' },
			{ key: 'n', label: 'N', numeric: true }
		];
		const row = createRawSnippet((_r: () => unknown, cell: () => (key: string) => string) => ({
			render: () => `<tr><td colspan="2" class="${cell()('a')}">wide</td><td class="${cell()('n')}">7</td></tr>`
		}));
		const { body } = render(Table, { props: { id: 't', caption: 'T', columns, rows: ['x'], row, empty } });
		expect(body).toContain('<td colspan="2" class="">wide</td>');
		expect(body).toContain('<td class="num">7</td>');
		expect(body).not.toContain('nth-child');
	});
});

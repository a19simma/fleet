import { describe, expect, it } from 'vitest';
import { SteerDraft } from './steer.svelte.js';

function memory(seed: Record<string, string> = {}) {
	const data = new Map(Object.entries(seed));
	return {
		data,
		getItem: (k: string) => data.get(k) ?? null,
		setItem: (k: string, v: string) => void data.set(k, v),
		removeItem: (k: string) => void data.delete(k),
		key: (i: number) => [...data.keys()][i] ?? null,
		get length() {
			return data.size;
		}
	};
}

describe('SteerDraft', () => {
	it('survives a reload and clears on send', () => {
		const store = memory();
		const a = new SteerDraft('p1', 2, store);
		a.note = 'use the queue';
		a.setMark('s3', { action: 'skip' });
		a.setMark('s2', { action: 'edit', text: 'cap at 3' });
		const b = new SteerDraft('p1', 2, store);
		b.load();
		expect(b.note).toBe('use the queue');
		expect(b.edits()).toEqual([
			{ key: 's2', action: 'edit', text: 'cap at 3' },
			{ key: 's3', action: 'skip' }
		]);
		b.clear();
		expect(store.data.size).toBe(0);
	});

	it('ignores a hostile stored draft', () => {
		const store = memory({ 'fleet.asks.steer.p1.v2': '{"note":5,"marks":{"s1":{"action":"nuke"}}}' });
		const d = new SteerDraft('p1', 2, store);
		d.load();
		expect(d.note).toBe('');
		expect(d.hasContent).toBe(false);
	});

	it('drops the draft of an older version of the same plan', () => {
		const store = memory({ 'fleet.asks.steer.p1.v1': '{"note":"old","marks":{}}', 'fleet.asks.steer.p2.v1': '{"note":"keep","marks":{}}' });
		new SteerDraft('p1', 2, store).load();
		expect([...store.data.keys()]).toEqual(['fleet.asks.steer.p2.v1']);
	});

	it('has content only for a note or a non-keep mark', () => {
		const d = new SteerDraft('p1', 2);
		expect(d.hasContent).toBe(false);
		d.setMark('s1', { action: 'keep' });
		expect(d.hasContent).toBe(false);
		d.setMark('s1', { action: 'skip' });
		expect(d.hasContent).toBe(true);
	});
});

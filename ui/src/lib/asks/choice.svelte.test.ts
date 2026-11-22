import { describe, expect, it } from 'vitest';
import { ChoiceRound } from './choice.svelte.js';

const KEYS = ['a', 'b', 'c', 'd', 'e', 'f'];

describe('ChoiceRound', () => {
	it('compares starred options in letter order and the winner stays on', () => {
		const r = new ChoiceRound(KEYS);
		for (const k of ['d', 'b', 'f']) r.toggleStar(k);
		expect(r.contenders).toEqual(['b', 'd', 'f']);
		r.startCompare();
		expect(r.pair).toEqual(['b', 'd']);
		r.decide('d');
		expect(r.pair).toEqual(['d', 'f']);
		expect(r.stateOf('b')).toBe('eliminated');
		r.decide('f');
		expect(r.mode).toBe('overview');
		expect(r.selected).toBe('f');
		expect(r.stateOf('f')).toBe('chosen');
		expect(r.stateOf('d')).toBe('eliminated');
	});

	it('clears the selection when the selected option loses a compare', () => {
		const r = new ChoiceRound(KEYS);
		r.select('b');
		for (const k of ['a', 'b', 'c']) r.toggleStar(k);
		r.startCompare();
		r.decide('a');
		expect(r.selected).toBeUndefined();
	});

	it('refuses to compare fewer than two contenders', () => {
		const r = new ChoiceRound(KEYS);
		r.toggleStar('a');
		expect(r.canCompare).toBe(false);
		r.startCompare();
		expect(r.mode).toBe('overview');
	});

	it('undoes one transition at a time back to the start', () => {
		const r = new ChoiceRound(KEYS);
		r.toggleStar('a');
		r.toggleStar('c');
		r.startCompare();
		r.decide('a');
		expect(r.undo()).toBe(true);
		expect(r.pair).toEqual(['a', 'c']);
		expect(r.eliminated).toEqual([]);
		r.undo();
		r.undo();
		expect(r.starred).toEqual(['a']);
		r.undo();
		expect(r.canUndo).toBe(false);
		expect(r.undo()).toBe(false);
	});

	it('does not star or select an eliminated option and restores it', () => {
		const r = new ChoiceRound(KEYS);
		r.eliminate('b');
		r.toggleStar('b');
		r.select('b');
		expect(r.starred).toEqual([]);
		expect(r.selected).toBeUndefined();
		r.restore('b');
		r.select('b');
		expect(r.selected).toBe('b');
	});

	it('compares two options directly without stars', () => {
		const r = new ChoiceRound(['a', 'b']);
		r.startCompare(['a', 'b']);
		r.decide('b');
		expect(r.selected).toBe('b');
	});
});

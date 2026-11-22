import { describe, expect, it } from 'vitest';
import { fixtureAsks } from './fixtures.js';
import { blockingDecisions, diffSteps, lockReason, riskSummary, summarizeDiff, summaryLine, visibleStepRows, wordDiff } from './plan.js';
import type { PlanAsk, PlanSpec, StepMark } from './types.js';

const NOW = Date.UTC(2026, 10, 22, 12);

function plan(): PlanAsk {
	const p = fixtureAsks(NOW).find((a) => a.kind === 'plan');
	if (p?.kind !== 'plan') throw new Error('fixture');
	return p;
}

describe('diffSteps', () => {
	it('classes every step by key against the previous version', () => {
		const p = plan();
		const base = p.history[0];
		if (base?.kind !== 'plan') throw new Error('fixture');
		const rows = diffSteps(base.spec, p.spec);
		const byKey = Object.fromEntries(rows.map((r) => [r.key, r.class]));
		expect(byKey).toEqual({ s1: 'unchanged', s2: 'changed', s3: 'added', s4: 'unchanged', s5: 'added', s6: 'added', s7: 'removed' });
		expect(summaryLine(summarizeDiff(rows))).toBe('3 added, 1 removed, 1 changed, 2 unchanged');
		expect(rows.find((r) => r.key === 's2')?.fields).toEqual(['detail', 'risk']);
	});
});

describe('diffSteps order', () => {
	const spec = (keys: string[]): PlanSpec => ({
		...plan().spec,
		steps: keys.map((key) => ({ key, title: key, detail: '', files: [], risk: 'low' as const }))
	});

	it('does not call steps after an insert moved', () => {
		const rows = diffSteps(spec(['a', 'b', 'c']), spec(['a', 'x', 'b', 'c']));
		expect(summarizeDiff(rows)).toMatchObject({ added: 1, moved: 0, unchanged: 3 });
	});

	it('calls the one step that jumped moved', () => {
		const rows = diffSteps(spec(['a', 'b', 'c', 'd']), spec(['b', 'c', 'd', 'a']));
		expect(rows.filter((r) => r.class === 'moved').map((r) => r.key)).toEqual(['a']);
	});
});

describe('blockingDecisions', () => {
	it('blocks on open children and releases the child of a skipped step', () => {
		const p = plan();
		expect(blockingDecisions(p, new Map()).map((c) => c.id)).toEqual(['d-child-1', 'd-child-2']);
		const skip = new Map<string, StepMark>([['s3', { action: 'skip' }]]);
		expect(blockingDecisions(p, skip).map((c) => c.id)).toEqual(['d-child-1']);
	});

	it('words the lock reason by count', () => {
		expect(lockReason(0)).toBeUndefined();
		expect(lockReason(1)).toBe('Answer 1 decision first');
		expect(lockReason(2)).toBe('Answer 2 decisions first');
	});
});

describe('plan helpers', () => {
	it('tallies risks and picks visible rows by height', () => {
		expect(riskSummary(plan().spec.steps)).toMatch(/high/);
		expect([800, 700, 600].map(visibleStepRows)).toEqual([6, 4, 3]);
	});

	it('word diffs inline and bounds huge input', () => {
		expect(wordDiff('add retry', 'add retry now')).toEqual([
			{ kind: 'same', text: 'add retry' },
			{ kind: 'added', text: 'now' }
		]);
		const huge = Array.from({ length: 500 }, (_, i) => `w${i}`).join(' ');
		expect(wordDiff(huge, 'x').map((r) => r.kind)).toEqual(['removed', 'added']);
	});
});

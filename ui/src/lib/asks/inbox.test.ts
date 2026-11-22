import { describe, expect, it } from 'vitest';
import { fixtureAsks } from './fixtures.js';
import { buildInbox, titleOf } from './inbox.js';

const NOW = 1_800_000_000_000;

describe('buildInbox', () => {
	const asks = fixtureAsks(NOW).flatMap((a) => (a.kind === 'plan' ? [a, ...a.children] : [a]));
	const inbox = buildInbox(asks, NOW);

	it('lists top-level pending asks by earliest deadline and gives a plan one row for its decisions', () => {
		expect(inbox.pending.map((r) => r.id)).toEqual(['d-text', 'd-pair', 'd-wide', 'd-three', 'd-six', 'p-plan']);
		expect(inbox.pending.find((r) => r.id === 'p-plan')?.detail).toBe('Plan v2, 6 steps, 2 decisions');
		expect(inbox.pending.map((r) => r.id)).not.toContain('d-child-1');
	});

	it('keeps ended asks in Recent for 24 hours and groups only when several jobs wait', () => {
		expect(inbox.recent.map((r) => r.id)).toEqual(['d-expired', 'd-done']);
		expect(buildInbox(asks, NOW + 25 * 3_600_000).recent).toEqual([]);
		expect(inbox.groups).toEqual([]);
	});

	it('cuts a long title at 80 chars', () => {
		const long = fixtureAsks(NOW)[0];
		if (long?.kind !== 'decision') throw new Error('fixture');
		expect([...titleOf({ ...long, spec: { ...long.spec, question: 'q'.repeat(200) } })].length).toBe(80);
	});
});

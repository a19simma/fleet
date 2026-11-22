import { describe, expect, it } from 'vitest';
import { cardStatus, type CardFacts } from './status.js';
import { STATUS } from '../status.js';

const ROWS: readonly (readonly [string, CardFacts, string, string])[] = [
	['pending', { state: 'open' }, 'needs-me', 'Needs me'],
	['rerolling', { state: 'rerolling' }, 'running', 'Rerolling'],
	['answered', { state: 'answered', outcome: { outcome: 'pick', key: 'a' } }, 'done', 'Answered'],
	['approved', { state: 'answered', outcome: { outcome: 'approve' } }, 'done', 'Approved'],
	[
		'approved with steering',
		{ state: 'answered', outcome: { outcome: 'steer', stepEdits: [], decisionAnswers: [] } },
		'done',
		'Approved with steering'
	],
	['rejected', { state: 'dismissed', outcome: { outcome: 'reject' } }, 'inactive', 'Rejected'],
	['expired', { state: 'expired' }, 'inactive', 'Expired'],
	['superseded state', { state: 'superseded' }, 'inactive', 'Superseded'],
	['superseded flag', { state: 'open', superseded: true }, 'inactive', 'Superseded'],
	['send error', { state: 'open', sendFailed: true }, 'failed', 'Send failed'],
	['cancelled', { state: 'cancelled' }, 'inactive', 'Cancelled']
];

describe('cardStatus', () => {
	it.each(ROWS)('%s maps onto the closed vocabulary', (_name, facts, status, label) => {
		const got = cardStatus(facts);
		expect(got).toEqual({ status, label });
		expect(Object.keys(STATUS)).toContain(got.status);
	});
});

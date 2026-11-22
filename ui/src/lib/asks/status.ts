import type { Status } from '#lib/status.js';
import type { AskState, Outcome } from './types.js';

/** A card state label: the closed status plus the word the card shows (spec section 3). */
export interface CardStatus {
	readonly status: Status;
	readonly label: string;
}

/** Facts that pick the label of one ask. */
export interface CardFacts {
	readonly state: AskState;
	readonly outcome?: Outcome | undefined;
	readonly sendFailed?: boolean;
	readonly superseded?: boolean;
}

/**
 * Maps a card to the closed status vocabulary.
 *
 * Needs me is ▲ for a pending card; every ended card without a positive answer reads Inactive with its own word.
 */
export function cardStatus(facts: CardFacts): CardStatus {
	if (facts.sendFailed === true) return { status: 'failed', label: 'Send failed' };
	if (facts.superseded === true) return { status: 'inactive', label: 'Superseded' };
	switch (facts.state) {
		case 'open':
			return { status: 'needs-me', label: 'Needs me' };
		case 'rerolling':
			return { status: 'running', label: 'Rerolling' };
		case 'answered': {
			const o = facts.outcome;
			if (o?.outcome === 'approve') return { status: 'done', label: 'Approved' };
			if (o?.outcome === 'steer') return { status: 'done', label: 'Approved with steering' };
			return { status: 'done', label: 'Answered' };
		}
		case 'dismissed':
			return { status: 'inactive', label: facts.outcome?.outcome === 'reject' ? 'Rejected' : 'Dismissed' };
		case 'expired':
			return { status: 'inactive', label: 'Expired' };
		case 'cancelled':
			return { status: 'inactive', label: 'Cancelled' };
		case 'superseded':
			return { status: 'inactive', label: 'Superseded' };
		default:
			return { status: 'inactive', label: 'Inactive' };
	}
}

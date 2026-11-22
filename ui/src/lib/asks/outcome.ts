import {
	MAX_EDIT_CHARS,
	MAX_FEEDBACK_CHARS,
	MAX_REJECT_REASON_CHARS,
	MAX_REROLLS,
	MAX_STEER_CHARS,
	type Ask,
	type DecisionAnswer,
	type Outcome,
	type StepEdit
} from './types.js';

/** Why an outcome cannot be built or sent. Every message is fixed text. */
export type OutcomeError = 'too-long' | 'empty-pick' | 'no-rerolls' | 'wrong-kind' | 'unknown-outcome' | 'unknown-key';

/** Result of building an outcome. */
export type OutcomeResult = { readonly ok: true; readonly outcome: Outcome } | { readonly ok: false; readonly error: OutcomeError };

/** Fixed user-facing text for each {@link OutcomeError}. */
export const OUTCOME_ERROR_TEXT: Readonly<Record<OutcomeError, string>> = {
	'too-long': 'That text is too long.',
	'empty-pick': 'Choose an option first.',
	'no-rerolls': 'No rerolls left.',
	'wrong-kind': 'That action does not fit this card.',
	'unknown-outcome': 'That action is not available.',
	'unknown-key': 'That answer does not match this card.'
};

/** Rerolls left on `ask`. */
export function rerollsLeft(ask: Pick<Ask, 'rerollCount'>): number {
	return Math.max(0, MAX_REROLLS - ask.rerollCount);
}

function clean(text: string | undefined, cap: number): { ok: true; text: string | undefined } | { ok: false } {
	const t = text?.trim() ?? '';
	if ([...t].length > cap) return { ok: false };
	return { ok: true, text: t === '' ? undefined : t };
}

/** A pick outcome, with an optional note. */
export function pickOutcome(key: string, note?: string): OutcomeResult {
	if (key === '') return { ok: false, error: 'empty-pick' };
	const n = clean(note, MAX_FEEDBACK_CHARS);
	if (!n.ok) return { ok: false, error: 'too-long' };
	return { ok: true, outcome: n.text === undefined ? { outcome: 'pick', key } : { outcome: 'pick', key, note: n.text } };
}

/** A reroll outcome, refused once the cap is spent. */
export function rerollOutcome(ask: Pick<Ask, 'rerollCount'>, feedback?: string): OutcomeResult {
	if (rerollsLeft(ask) === 0) return { ok: false, error: 'no-rerolls' };
	const f = clean(feedback, MAX_FEEDBACK_CHARS);
	if (!f.ok) return { ok: false, error: 'too-long' };
	return { ok: true, outcome: f.text === undefined ? { outcome: 'reroll' } : { outcome: 'reroll', feedback: f.text } };
}

/** A reject outcome with an optional reason. */
export function rejectOutcome(reason?: string): OutcomeResult {
	const r = clean(reason, MAX_REJECT_REASON_CHARS);
	if (!r.ok) return { ok: false, error: 'too-long' };
	return { ok: true, outcome: r.text === undefined ? { outcome: 'reject' } : { outcome: 'reject', reason: r.text } };
}

/** A steer outcome. Keep marks are dropped; skip and edit marks ride with the approval. */
export function steerOutcome(note: string | undefined, edits: readonly StepEdit[], answers: readonly DecisionAnswer[]): OutcomeResult {
	const n = clean(note, MAX_STEER_CHARS);
	if (!n.ok) return { ok: false, error: 'too-long' };
	const kept: StepEdit[] = [];
	for (const e of edits) {
		if (e.action === 'keep') continue;
		if (e.action === 'edit') {
			const t = clean(e.text, MAX_EDIT_CHARS);
			if (!t.ok || t.text === undefined) return { ok: false, error: t.ok ? 'empty-pick' : 'too-long' };
			kept.push({ key: e.key, action: 'edit', text: t.text });
		} else kept.push(e);
	}
	const base = { outcome: 'steer' as const, stepEdits: kept, decisionAnswers: answers };
	return { ok: true, outcome: n.text === undefined ? base : { ...base, text: n.text } };
}

/** Whether `outcome` is one the user may send for `ask`'s kind. The server alone makes `expired`. */
export function fitsKind(ask: Pick<Ask, 'kind'>, outcome: Outcome): boolean {
	const user = ask.kind === 'decision' ? ['pick', 'reroll', 'dismiss'] : ['approve', 'steer', 'reject', 'reroll'];
	return user.includes(outcome.outcome);
}

/** The label of what an outcome did, for toasts and rows. */
export function outcomeSummary(o: Outcome, optionLetter?: string, version?: number): string {
	switch (o.outcome) {
		case 'pick':
			return optionLetter === undefined ? 'Answered' : `Answered: ${optionLetter}`;
		case 'approve':
			return version === undefined ? 'Approved' : `Approved plan v${version}`;
		case 'steer':
			return version === undefined ? 'Approved with steering' : `Approved plan v${version} with steering`;
		case 'reroll':
			return 'Reroll requested';
		case 'reject':
			return 'Rejected';
		case 'dismiss':
			return 'Dismissed';
		case 'expired':
			return 'Expired';
	}
}

/**
 * Whether every key `outcome` names exists in `ask`: a pick in its options, step edits in its steps without repeats,
 * decision answers in its embedded decisions and their options.
 */
export function namesOwnKeys(ask: Ask, outcome: Outcome): boolean {
	if (outcome.outcome === 'pick') return ask.kind === 'decision' && ask.spec.options.some((o) => o.key === outcome.key);
	if (outcome.outcome !== 'steer') return true;
	if (ask.kind !== 'plan') return false;
	const steps = new Set(ask.spec.steps.map((st) => st.key));
	const seen = new Set<string>();
	for (const e of outcome.stepEdits) {
		if (!steps.has(e.key) || seen.has(e.key)) return false;
		seen.add(e.key);
	}
	const decided = new Set<string>();
	for (const a of outcome.decisionAnswers) {
		const d = ask.spec.openDecisions.find((x) => x.key === a.decisionKey);
		if (d === undefined || decided.has(a.decisionKey) || !d.options.some((o) => o.key === a.key)) return false;
		decided.add(a.decisionKey);
	}
	return true;
}

const KNOWN = new Set(['pick', 'reroll', 'dismiss', 'approve', 'steer', 'reject']);

/**
 * Parses an outcome from an untrusted JSON body, once, at the server boundary.
 *
 * Unknown fields and the server-only `expired` are refused; text caps are enforced in chars.
 */
export function parseOutcome(raw: unknown, ask: Pick<Ask, 'kind' | 'rerollCount'>): OutcomeResult {
	if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return { ok: false, error: 'unknown-outcome' };
	const r = raw as Record<string, unknown>;
	const kind = r['outcome'];
	if (typeof kind !== 'string' || !KNOWN.has(kind)) return { ok: false, error: 'unknown-outcome' };
	const str = (k: string): string | undefined => (typeof r[k] === 'string' ? (r[k] as string) : undefined);
	let result: OutcomeResult;
	switch (kind) {
		case 'pick':
			result = pickOutcome(str('key') ?? '', str('note'));
			break;
		case 'reroll':
			result = rerollOutcome(ask, str('feedback'));
			break;
		case 'reject':
			result = rejectOutcome(str('reason'));
			break;
		case 'steer': {
			const edits = parseEdits(r['stepEdits']);
			const answers = parseAnswers(r['decisionAnswers']);
			if (edits === undefined || answers === undefined) return { ok: false, error: 'unknown-outcome' };
			result = steerOutcome(str('text'), edits, answers);
			break;
		}
		case 'approve':
			result = { ok: true, outcome: { outcome: 'approve' } };
			break;
		default:
			result = { ok: true, outcome: { outcome: 'dismiss' } };
	}
	if (result.ok && !fitsKind(ask, result.outcome)) return { ok: false, error: 'wrong-kind' };
	return result;
}

const MAX_LIST = 64;

function parseEdits(raw: unknown): StepEdit[] | undefined {
	if (raw === undefined) return [];
	if (!Array.isArray(raw) || raw.length > MAX_LIST) return undefined;
	const out: StepEdit[] = [];
	for (const e of raw as unknown[]) {
		if (typeof e !== 'object' || e === null) return undefined;
		const { key, action, text } = e as Record<string, unknown>;
		if (typeof key !== 'string') return undefined;
		if (action === 'keep' || action === 'skip') out.push({ key, action });
		else if (action === 'edit' && typeof text === 'string') out.push({ key, action, text });
		else return undefined;
	}
	return out;
}

function parseAnswers(raw: unknown): DecisionAnswer[] | undefined {
	if (raw === undefined) return [];
	if (!Array.isArray(raw) || raw.length > MAX_LIST) return undefined;
	const out: DecisionAnswer[] = [];
	for (const a of raw as unknown[]) {
		if (typeof a !== 'object' || a === null) return undefined;
		const { decisionKey, key } = a as Record<string, unknown>;
		if (typeof decisionKey !== 'string' || typeof key !== 'string') return undefined;
		out.push({ decisionKey, key });
	}
	return out;
}

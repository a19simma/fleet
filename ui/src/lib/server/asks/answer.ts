import { Code, ConnectError } from '@connectrpc/connect';
import { blockingDecisions } from '#lib/asks/plan.js';
import { namesOwnKeys, parseOutcome, OUTCOME_ERROR_TEXT } from '#lib/asks/outcome.js';
import type { Ask, StepMark } from '#lib/asks/types.js';
import { askSource, type Caller } from './source.js';

/** Fixed text for each failed answer. Nothing the client sent is echoed. */
export const ANSWER_ERRORS = {
	stale: 'This card changed. Reload to see it.',
	gone: 'This card no longer exists.',
	unavailable: 'Answers are unavailable. Try again.',
	bad: 'That answer was not accepted.',
	locked: 'Answer the open decisions first.'
} as const;

/** Result of an answer request. */
export type AnswerResult =
	{ readonly ok: true; readonly ask: Ask } | { readonly ok: false; readonly status: 400 | 404 | 409 | 503; readonly error: string };

const MAX_BODY_CHARS = 16_384;

/**
 * Validates `body` once and sends it to the ask source.
 *
 * `raw` is the untrusted JSON text of an outcome; `version` the version the user saw. A stale version is refused by the
 * source and reported as 409.
 */
export async function submitAnswer(caller: Caller, id: string, version: unknown, raw: unknown): Promise<AnswerResult> {
	if (typeof raw !== 'string' || raw.length > MAX_BODY_CHARS || typeof version !== 'string' || !/^\d{1,4}$/.test(version)) {
		return { ok: false, status: 400, error: ANSWER_ERRORS.bad };
	}
	let json: unknown;
	try {
		json = JSON.parse(raw);
	} catch {
		return { ok: false, status: 400, error: ANSWER_ERRORS.bad };
	}
	let ask: Ask | undefined;
	try {
		ask = await askSource().get(caller, id);
	} catch {
		return { ok: false, status: 503, error: ANSWER_ERRORS.unavailable };
	}
	if (ask === undefined) return { ok: false, status: 404, error: ANSWER_ERRORS.gone };
	const built = parseOutcome(json, ask);
	if (!built.ok) return { ok: false, status: 400, error: OUTCOME_ERROR_TEXT[built.error] };
	if (!namesOwnKeys(ask, built.outcome)) return { ok: false, status: 400, error: OUTCOME_ERROR_TEXT['unknown-key'] };
	if (ask.kind === 'plan' && (built.outcome.outcome === 'approve' || built.outcome.outcome === 'steer')) {
		const marks = new Map<string, StepMark>(built.outcome.outcome === 'steer' ? built.outcome.stepEdits.map((e) => [e.key, e]) : []);
		if (blockingDecisions(ask, marks).length > 0) return { ok: false, status: 409, error: ANSWER_ERRORS.locked };
	}
	try {
		return { ok: true, ask: await askSource().answer(caller, id, Number(version), built.outcome) };
	} catch (err) {
		const code = ConnectError.from(err).code;
		if (code === Code.FailedPrecondition) return { ok: false, status: 409, error: ANSWER_ERRORS.stale };
		if (code === Code.NotFound) return { ok: false, status: 404, error: ANSWER_ERRORS.gone };
		return { ok: false, status: 503, error: ANSWER_ERRORS.unavailable };
	}
}

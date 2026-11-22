import type { DecisionAsk, PlanAsk, PlanSpec, PlanStep, Risk, StepMark } from './types.js';

/** Glyph, word and tone class of a step risk. The word always shows, so colour is never alone. */
export const RISK: Readonly<Record<Risk, { readonly glyph: string; readonly word: string; readonly tone: string }>> = {
	high: { glyph: '▲', word: 'High', tone: 'text-warning' },
	med: { glyph: '◑', word: 'Med', tone: 'text-info' },
	low: { glyph: '○', word: 'Low', tone: 'text-muted' }
};

/** A tally of the risks in a step list, for the "Risks: 1 high, 2 med" chip. */
export function riskSummary(steps: readonly PlanStep[]): string {
	const n = (r: Risk): number => steps.filter((s) => s.risk === r).length;
	const parts = [`${n('high')} high`, `${n('med')} med`, `${n('low')} low`].filter((p) => !p.startsWith('0 '));
	return parts.length === 0 ? 'no risks' : parts.join(', ');
}

/** The child decisions that still block Approve: open, and not made moot by a skipped step. */
export function blockingDecisions(plan: Pick<PlanAsk, 'spec' | 'children'>, marks: ReadonlyMap<string, StepMark>): DecisionAsk[] {
	return plan.children.filter((c) => {
		if (c.state !== 'open') return false;
		const affected = plan.spec.openDecisions.find((d) => d.key === c.spec.key)?.affectsStepKeys ?? [];
		return !(affected.length > 0 && affected.every((k) => marks.get(k)?.action === 'skip'));
	});
}

/** The reason line of a locked Approve, or `undefined` when it is unlocked. */
export function lockReason(blocking: number): string | undefined {
	if (blocking === 0) return undefined;
	return `Answer ${blocking} ${blocking === 1 ? 'decision' : 'decisions'} first`;
}

/** Number of visible step rows that fit under the card at viewport `height`; mirrors the CSS media queries. */
export function visibleStepRows(height: number): number {
	if (height >= 780) return 6;
	if (height >= 640) return 4;
	return 3;
}

/** How a step differs from the diff base. */
export type DiffClass = 'added' | 'removed' | 'changed' | 'moved' | 'unchanged';

/** Fields of a step that can change. */
export type StepField = 'title' | 'detail' | 'files' | 'risk' | 'image';

/** One diff row, keyed by step key. */
export interface StepDiff {
	readonly key: string;
	readonly class: DiffClass;
	readonly step: PlanStep;
	readonly base?: PlanStep;
	readonly fields: readonly StepField[];
}

/** Counts per class, for the summary line. */
export interface DiffSummary {
	readonly added: number;
	readonly removed: number;
	readonly changed: number;
	readonly moved: number;
	readonly unchanged: number;
}

const FIELDS: readonly StepField[] = ['title', 'detail', 'files', 'risk', 'image'];

function sameField(a: PlanStep, b: PlanStep, f: StepField): boolean {
	switch (f) {
		case 'files':
			return a.files.length === b.files.length && a.files.every((x, i) => x === b.files[i]);
		case 'image':
			return a.image?.hash === b.image?.hash;
		default:
			return a[f] === b[f];
	}
}

/** The kept keys that hold their relative order: the longest increasing run of base positions along `next`. */
function stableKeys(base: PlanSpec, next: PlanSpec): Set<string> {
	const pos = new Map(base.steps.map((s, i) => [s.key, i] as const));
	const kept = next.steps.flatMap((s) => {
		const at = pos.get(s.key);
		return at === undefined ? [] : [{ key: s.key, at }];
	});
	const len: number[] = [];
	const prev: number[] = [];
	let best = -1;
	kept.forEach((k, i) => {
		len[i] = 1;
		prev[i] = -1;
		for (let j = 0; j < i; j += 1) {
			if ((kept[j]?.at ?? 0) < k.at && (len[j] ?? 0) + 1 > (len[i] ?? 0)) {
				len[i] = (len[j] ?? 0) + 1;
				prev[i] = j;
			}
		}
		if (best < 0 || (len[i] ?? 0) > (len[best] ?? 0)) best = i;
	});
	const out = new Set<string>();
	for (let i = best; i >= 0; i = prev[i] ?? -1) out.add(kept[i]?.key ?? '');
	return out;
}

/**
 * Diffs the steps of `next` against `base` by step key (spec section 16.4).
 *
 * New steps come in `next` order; removed steps follow in `base` order.
 */
export function diffSteps(base: PlanSpec, next: PlanSpec): StepDiff[] {
	const baseIndex = new Map(base.steps.map((s, i) => [s.key, i] as const));
	const inOrder = stableKeys(base, next);
	const out: StepDiff[] = next.steps.map((step) => {
		const was = base.steps[baseIndex.get(step.key) ?? -1];
		if (was === undefined) return { key: step.key, class: 'added', step, fields: [] };
		const fields = FIELDS.filter((f) => !sameField(step, was, f));
		if (fields.length > 0) return { key: step.key, class: 'changed', step, base: was, fields };
		const moved = !inOrder.has(step.key);
		return { key: step.key, class: moved ? 'moved' : 'unchanged', step, base: was, fields: [] };
	});
	const nextKeys = new Set(next.steps.map((s) => s.key));
	for (const s of base.steps) if (!nextKeys.has(s.key)) out.push({ key: s.key, class: 'removed', step: s, base: s, fields: [] });
	return out;
}

/** Counts the classes of a diff. */
export function summarizeDiff(rows: readonly StepDiff[]): DiffSummary {
	const n = (c: DiffClass): number => rows.filter((r) => r.class === c).length;
	return { added: n('added'), removed: n('removed'), changed: n('changed'), moved: n('moved'), unchanged: n('unchanged') };
}

/** The summary line, such as "2 added, 1 removed, 3 changed, 5 unchanged". */
export function summaryLine(s: DiffSummary): string {
	const parts: string[] = [];
	if (s.added > 0) parts.push(`${s.added} added`);
	if (s.removed > 0) parts.push(`${s.removed} removed`);
	if (s.changed > 0) parts.push(`${s.changed} changed`);
	if (s.moved > 0) parts.push(`${s.moved} moved`);
	parts.push(`${s.unchanged} unchanged`);
	return parts.join(', ');
}

/** One run of a word diff. */
export interface WordRun {
	readonly kind: 'same' | 'added' | 'removed';
	readonly text: string;
}

const MAX_WORDS = 400;

/**
 * Word diff of two texts by longest common subsequence.
 *
 * Inputs over {@link MAX_WORDS} words fall back to one removed and one added run, which bounds the table.
 */
export function wordDiff(before: string, after: string): WordRun[] {
	const a = before.split(/\s+/).filter(Boolean);
	const b = after.split(/\s+/).filter(Boolean);
	if (a.length > MAX_WORDS || b.length > MAX_WORDS) {
		return [
			...(before === '' ? [] : [{ kind: 'removed' as const, text: before }]),
			...(after === '' ? [] : [{ kind: 'added' as const, text: after }])
		];
	}
	const t: number[][] = Array.from({ length: a.length + 1 }, () => new Array<number>(b.length + 1).fill(0));
	for (let i = a.length - 1; i >= 0; i--) {
		for (let j = b.length - 1; j >= 0; j--) {
			const row = t[i] as number[];
			row[j] =
				a[i] === b[j] ? ((t[i + 1] as number[])[j + 1] as number) + 1 : Math.max((t[i + 1] as number[])[j] as number, row[j + 1] as number);
		}
	}
	const runs: WordRun[] = [];
	const push = (kind: WordRun['kind'], word: string): void => {
		const last = runs[runs.length - 1];
		if (last?.kind === kind) runs[runs.length - 1] = { kind, text: `${last.text} ${word}` };
		else runs.push({ kind, text: word });
	};
	let i = 0;
	let j = 0;
	while (i < a.length || j < b.length) {
		if (i < a.length && j < b.length && a[i] === b[j]) {
			push('same', a[i] as string);
			i++;
			j++;
		} else if (j < b.length && (i === a.length || ((t[i] as number[])[j + 1] as number) >= ((t[i + 1] as number[])[j] as number))) {
			push('added', b[j] as string);
			j++;
		} else {
			push('removed', a[i] as string);
			i++;
		}
	}
	return runs;
}

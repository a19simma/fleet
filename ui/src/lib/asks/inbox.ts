import { cardStatus, type CardStatus } from './status.js';
import type { Ask } from './types.js';

/** Milliseconds an answered, expired or superseded ask stays in Recent. */
export const RECENT_MS = 24 * 60 * 60 * 1000;

/** One inbox row. */
export interface InboxRow {
	readonly id: string;
	readonly kind: Ask['kind'];
	readonly title: string;
	readonly jobId: string;
	readonly jobName: string;
	readonly box: string;
	readonly expiresAtMs: number;
	readonly createdAtMs: number;
	readonly detail: string;
	readonly status: CardStatus;
	readonly images: boolean;
}

/** A group of pending rows from one job. */
export interface InboxGroup {
	readonly jobId: string;
	readonly jobName: string;
	readonly rows: readonly InboxRow[];
}

/** The inbox view model. */
export interface Inbox {
	readonly pending: readonly InboxRow[];
	readonly groups: readonly InboxGroup[];
	readonly recent: readonly InboxRow[];
}

/** The text a pending push or row shows for an ask: the question or the plan summary, cut at 80 chars. */
export function titleOf(ask: Ask): string {
	const text = ask.kind === 'decision' ? ask.spec.question : ask.spec.summary;
	const chars = [...text];
	return chars.length > 80 ? `${chars.slice(0, 79).join('')}…` : text;
}

function hasImages(ask: Ask): boolean {
	return ask.kind === 'decision' ? ask.spec.options.some((o) => o.image !== undefined) : ask.spec.steps.some((s) => s.image !== undefined);
}

function detailOf(ask: Ask): string {
	if (ask.kind === 'decision') return '';
	const open = ask.children.filter((c) => c.state === 'open').length;
	const plan = `Plan v${ask.version}, ${ask.spec.steps.length} steps`;
	return open > 0 ? `${plan}, ${open} ${open === 1 ? 'decision' : 'decisions'}` : plan;
}

function row(ask: Ask): InboxRow {
	return {
		id: ask.id,
		kind: ask.kind,
		title: titleOf(ask),
		jobId: ask.jobId,
		jobName: ask.jobName,
		box: ask.box,
		expiresAtMs: ask.expiresAtMs,
		createdAtMs: ask.createdAtMs,
		detail: detailOf(ask),
		status: cardStatus({ state: ask.state, outcome: ask.outcome }),
		images: hasImages(ask)
	};
}

/**
 * Builds the inbox from `asks`.
 *
 * Pending rows sort by earliest deadline, then oldest; child decisions get no row of their own. Recent holds every ended
 * top-level ask within {@link RECENT_MS}, newest first. Groups appear only when more than one job waits.
 */
export function buildInbox(asks: readonly Ask[], nowMs: number): Inbox {
	const top = asks.filter((a) => a.parentId === undefined);
	const pending = top
		.filter((a) => a.state === 'open' || a.state === 'rerolling')
		.map(row)
		.sort((a, b) => a.expiresAtMs - b.expiresAtMs || a.createdAtMs - b.createdAtMs);
	const recent = top
		.filter((a) => a.state !== 'open' && a.state !== 'rerolling' && nowMs - a.expiresAtMs < RECENT_MS)
		.map(row)
		.sort((a, b) => b.createdAtMs - a.createdAtMs);
	const jobs = new Map<string, InboxRow[]>();
	for (const r of pending) jobs.set(r.jobId, [...(jobs.get(r.jobId) ?? []), r]);
	const groups =
		jobs.size > 1 ? [...jobs.values()].map((rows) => ({ jobId: rows[0]?.jobId ?? '', jobName: rows[0]?.jobName ?? '', rows })) : [];
	return { pending, groups, recent };
}

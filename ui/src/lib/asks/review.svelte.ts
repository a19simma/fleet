import { rerollOutcome } from './outcome.js';
import { blockingDecisions } from './plan.js';
import { SteerDraft, type DraftStore } from './steer.svelte.js';
import { MAX_REROLLS, type Ask, type DecisionAsk, type DecisionAnswer, type Outcome, type PlanAsk, type StepMark } from './types.js';

/** Length of the undo window, in ms. */
export const UNDO_MS = 6000;

/** How long a reroll waits for the job before it errors, in ms. */
export const REROLL_TIMEOUT_MS = 60_000;

/** How often a rerolling ask is refetched, in ms. */
export const REROLL_POLL_MS = 3000;

/** Result of sending an outcome. The error text is fixed copy. */
export type Delivery = { readonly ok: true; readonly ask: Ask } | { readonly ok: false; readonly error: string };

/** Sends an outcome for one ask version. */
export type Deliver = (ask: Ask, outcome: Outcome) => Promise<Delivery>;

/** Refetches one ask. */
export type Fetcher = (id: string) => Promise<Ask | undefined>;

/** Timer seam: arms `fn` after `ms` and returns the disarm function. */
export type Arm = (fn: () => void, ms: number) => () => void;

/** The default {@link Arm}, over `setTimeout`. */
export const realArm: Arm = (fn, ms) => {
	const id = setTimeout(fn, ms);
	return () => clearTimeout(id);
};

/** Where an answer is in its life. */
export type AnswerStatus = 'held' | 'sending' | 'sent' | 'failed' | 'undone' | 'rerolling' | 'reroll-failed';

/** One answer the user gave in this session. */
export interface AnswerRecord {
	readonly id: string;
	readonly outcome: Outcome;
	readonly label: string;
	readonly status: AnswerStatus;
	readonly error?: string;
	readonly startedAtMs: number;
}

/** Dependencies of {@link ReviewSession}, injected so tests use fakes. */
export interface ReviewDeps {
	readonly deliver: Deliver;
	readonly fetch: Fetcher;
	readonly arm?: Arm;
	readonly now?: () => number;
	readonly store?: Pick<Storage, 'getItem' | 'setItem'>;
	readonly drafts?: DraftStore;
	readonly onSent?: (ask: Ask, outcome: Outcome) => void;
}

function without<T>(rec: Record<string, T>, key: string): Record<string, T> {
	return Object.fromEntries(Object.entries(rec).filter(([k]) => k !== key));
}

const DEFER_KEY = 'fleet.asks.deferred';

/**
 * The state of one review stack: queue order, position, answers with their undo windows, local rejects and deferrals.
 *
 * An answer is held for {@link UNDO_MS} before it is sent, so Undo is a local cancel. `flush` sends held answers at once
 * (page hide). `destroy` disarms every timer.
 */
export class ReviewSession {
	items = $state<Ask[]>([]);
	order = $state<string[]>([]);
	answers = $state<Record<string, AnswerRecord>>({});
	rejected = $state<Record<string, string[]>>({});
	focused = $state<Record<string, string>>({});
	scope = $state<string | undefined>(undefined);
	arrivals = $state(0);
	deferred = $state<string[]>([]);

	readonly #deps: ReviewDeps;
	readonly #arm: Arm;
	#disarm: Record<string, () => void> = {};
	#left: Record<string, number> = {};
	#drafts: Record<string, SteerDraft> = {};
	#mounted = false;
	#armedAt: Record<string, number> = {};
	readonly #focus: string | undefined;

	constructor(initial: readonly Ask[], deps: ReviewDeps, focus?: string) {
		this.#deps = deps;
		this.#arm = deps.arm ?? realArm;
		this.#focus = focus;
		this.items = [...initial];
		this.order = initial.filter((a) => a.state === 'open').map((a) => a.id);
		if (focus !== undefined && this.order.includes(focus)) this.order = [focus, ...this.order.filter((i) => i !== focus)];
	}

	/** Loads the deferrals of this device and moves those cards to the end. Called once after mount. */
	restoreDeferred(): void {
		this.#mounted = true;
		for (const d of Object.values(this.#drafts)) d.load();
		this.deferred = this.#loadDeferred();
		for (const id of this.deferred) if (id !== this.#focus) this.#moveToEnd(id);
	}

	#loadDeferred(): string[] {
		try {
			const raw = this.#deps.store?.getItem(DEFER_KEY);
			const parsed: unknown = raw === null || raw === undefined ? [] : JSON.parse(raw);
			return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === 'string').slice(0, 200) : [];
		} catch {
			return [];
		}
	}

	#saveDeferred(): void {
		try {
			this.#deps.store?.setItem(DEFER_KEY, JSON.stringify(this.deferred));
		} catch {
			return;
		}
	}

	#moveToEnd(id: string): void {
		if (this.order.includes(id)) this.order = [...this.order.filter((i) => i !== id), id];
	}

	#ask(id: string): Ask | undefined {
		for (const a of this.items) {
			if (a.id === id) return a;
			if (a.kind === 'plan') {
				const c = a.children.find((k) => k.id === id);
				if (c !== undefined) return c;
			}
		}
		return undefined;
	}

	/** Whether `id` is settled for this session: answered, rejected, or sent for reroll. */
	settled(id: string): boolean {
		const r = this.answers[id];
		return r !== undefined && r.status !== 'undone' && r.status !== 'failed' && r.status !== 'reroll-failed';
	}

	/** Top-level asks still waiting, in stack order. */
	get pending(): Ask[] {
		return this.order.flatMap((id) => {
			const a = this.items.find((i) => i.id === id);
			return a === undefined || this.settled(id) ? [] : [a];
		});
	}

	/** Child decisions of the scoped plan that are still open. */
	get scopedChildren(): DecisionAsk[] {
		const plan = this.scope === undefined ? undefined : this.items.find((i) => i.id === this.scope);
		if (plan?.kind !== 'plan') return [];
		return plan.children.filter((c) => c.state === 'open' && !this.settled(c.id));
	}

	/** The card on top of the stack. */
	get current(): Ask | undefined {
		if (this.scope !== undefined) return this.scopedChildren[0];
		return this.pending[0];
	}

	/** Cards answered or sent in this session, for "3 of 7". */
	get doneCount(): number {
		return this.order.filter((id) => this.settled(id)).length;
	}

	/** Cards in the batch. */
	get total(): number {
		return this.order.length;
	}

	/** The shown position of the current card, one-based. Inside a plan's decisions it counts the children. */
	get position(): number {
		if (this.scope === undefined) return Math.min(this.doneCount + 1, this.total);
		return Math.min(this.scopeTotal - this.scopedChildren.length + 1, this.scopeTotal);
	}

	/** The steering draft of `plan`'s current version. It loads from storage once the page has mounted. */
	draftFor(plan: PlanAsk): SteerDraft {
		const key = `${plan.id}.${plan.version}`;
		let d = this.#drafts[key];
		if (d === undefined) {
			d = new SteerDraft(plan.id, plan.version, this.#deps.drafts);
			if (this.#mounted) d.load();
			this.#drafts[key] = d;
		}
		return d;
	}

	/** The pick answers of the plan's child decisions, for a steer outcome. Held answers count. */
	childAnswers(plan: PlanAsk): DecisionAnswer[] {
		return plan.children.flatMap((c) => {
			const o = this.settled(c.id) ? this.answers[c.id]?.outcome : c.state === 'answered' ? c.outcome : undefined;
			return o?.outcome === 'pick' ? [{ decisionKey: c.spec.key, key: o.key }] : [];
		});
	}

	/** Cards in the batch currently shown: the children of the scoped plan, else every pending ask. */
	get shownTotal(): number {
		return this.scope === undefined ? this.total : this.scopeTotal;
	}

	/** Child decisions of the scoped plan that were open when the plan opened. */
	get scopeTotal(): number {
		const plan = this.scope === undefined ? undefined : this.items.find((i) => i.id === this.scope);
		return plan?.kind === 'plan' ? plan.children.filter((c) => c.state === 'open' || this.answers[c.id] !== undefined).length : 0;
	}

	/** The child decisions of `plan` that still block Approve, counting held answers as answered. */
	blocking(plan: PlanAsk, marks: ReadonlyMap<string, StepMark>): DecisionAsk[] {
		const answered = (id: string): boolean => this.settled(id) && this.answers[id]?.status !== 'rerolling';
		const view: PlanAsk = { ...plan, children: plan.children.map((c) => (answered(c.id) ? { ...c, state: 'answered' as const } : c)) };
		return blockingDecisions(view, marks);
	}

	/** Opens the child decisions of `planId` (the chip on the plan card). */
	openChildren(planId: string): void {
		this.scope = planId;
	}

	/** Returns to the plan card. */
	closeChildren(): void {
		this.scope = undefined;
	}

	/** Appends a new arrival without reordering. */
	arrive(ask: Ask): void {
		if (this.items.some((i) => i.id === ask.id)) return;
		this.items = [...this.items, ask];
		this.order = [...this.order, ask.id];
		this.arrivals += 1;
	}

	/** Moves `id` to the end of the stack on this device only. */
	defer(id: string): void {
		this.#moveToEnd(id);
		if (!this.deferred.includes(id)) this.deferred = [...this.deferred, id];
		this.#saveDeferred();
	}

	/** Puts a deferred card back where it was queued. */
	reopen(id: string): void {
		this.deferred = this.deferred.filter((d) => d !== id);
		this.#saveDeferred();
	}

	/** Options of `ask` the user has rejected locally. */
	rejectedKeys(id: string): readonly string[] {
		return this.rejected[id] ?? [];
	}

	/** The focused option key of a decision: its own pick, else the recommended, else the first unrejected. */
	focusedKey(ask: DecisionAsk): string | undefined {
		const keys = ask.spec.options.map((o) => o.key);
		const own = this.focused[ask.id];
		if (own !== undefined && keys.includes(own)) return own;
		const rec = ask.spec.recommendedKey;
		const rejected = this.rejectedKeys(ask.id);
		if (rec !== undefined && !rejected.includes(rec)) return rec;
		return keys.find((k) => !rejected.includes(k));
	}

	/** Focuses option `key` of `id`. */
	focus(id: string, key: string): void {
		this.focused = { ...this.focused, [id]: key };
	}

	/** Rejects the focused option and moves focus to the next. Never rejects the decision itself (U1). */
	rejectOption(ask: DecisionAsk): void {
		const key = this.focusedKey(ask);
		if (key === undefined) return;
		const rejected = [...this.rejectedKeys(ask.id), key];
		this.rejected = { ...this.rejected, [ask.id]: rejected };
		const next = ask.spec.options.find((o) => !rejected.includes(o.key));
		const rest = without(this.focused, ask.id);
		this.focused = next === undefined ? rest : { ...rest, [ask.id]: next.key };
	}

	/** Whether every option of `ask` has been rejected locally. */
	outOfOptions(ask: DecisionAsk): boolean {
		return ask.spec.options.every((o) => this.rejectedKeys(ask.id).includes(o.key));
	}

	/** Undoes a rejected option. */
	restoreOption(id: string, key: string): void {
		this.rejected = { ...this.rejected, [id]: this.rejectedKeys(id).filter((k) => k !== key) };
	}

	/** Holds `outcome` for {@link UNDO_MS}, then sends it. */
	answer(ask: Ask, outcome: Outcome, label: string): void {
		this.#disarm[ask.id]?.();
		this.answers = { ...this.answers, [ask.id]: { id: ask.id, outcome, label, status: 'held', startedAtMs: this.#now() } };
		this.#armSend(ask.id, UNDO_MS);
		if (this.scope !== undefined && this.scopedChildren.length === 0) this.scope = undefined;
	}

	#armSend(id: string, ms: number): void {
		this.#armedAt = { ...this.#armedAt, [id]: this.#now() };
		this.#left = { ...this.#left, [id]: ms };
		this.#disarm[id] = this.#arm(() => void this.#send(id), ms);
	}

	/** Stops the undo clock of `id` while Undo holds focus. */
	pause(id: string): void {
		if (this.answers[id]?.status !== 'held' || this.#armedAt[id] === undefined) return;
		this.#disarm[id]?.();
		const spent = this.#now() - (this.#armedAt[id] ?? 0);
		this.#left = { ...this.#left, [id]: Math.max(0, (this.#left[id] ?? UNDO_MS) - spent) };
		this.#armedAt = without(this.#armedAt, id);
	}

	/** Restarts the undo clock of `id` with the time it had left. */
	resume(id: string): void {
		if (this.answers[id]?.status !== 'held' || this.#armedAt[id] !== undefined) return;
		this.#armSend(id, this.#left[id] ?? UNDO_MS);
	}

	#now(): number {
		return (this.#deps.now ?? Date.now)();
	}

	#set(id: string, patch: Partial<AnswerRecord>): void {
		const r = this.answers[id];
		if (r !== undefined) this.answers = { ...this.answers, [id]: { ...r, ...patch } };
	}

	async #send(id: string): Promise<void> {
		this.#disarm[id]?.();
		this.#disarm = without(this.#disarm, id);
		const record = this.answers[id];
		const ask = this.#ask(id);
		if (record?.status !== 'held' && record?.status !== 'failed') return;
		if (ask === undefined) return;
		this.#set(id, { status: 'sending' });
		const res = await this.#deps.deliver(ask, record.outcome);
		if (this.answers[id]?.status !== 'sending') return;
		if (res.ok) {
			this.#set(id, { status: 'sent' });
			this.#replace(res.ask);
			if (ask.kind === 'plan' && record.outcome.outcome !== 'reroll') this.draftFor(ask).clear();
			this.#deps.onSent?.(ask, record.outcome);
		} else this.#set(id, { status: 'failed', error: res.error });
	}

	/** Cancels a held answer. Returns false when the window already closed. */
	undo(id: string): boolean {
		if (this.answers[id]?.status !== 'held') return false;
		this.#disarm[id]?.();
		this.#disarm = without(this.#disarm, id);
		this.#set(id, { status: 'undone' });
		return true;
	}

	/** Sends a failed answer again. */
	retry(id: string): void {
		if (this.answers[id]?.status === 'failed') void this.#send(id);
	}

	/** Sends every held answer now, for page hide. */
	flush(): void {
		for (const [id, r] of Object.entries(this.answers)) if (r.status === 'held') void this.#send(id);
	}

	/** Requests new options or a new plan. Not undoable: the job starts work at once. */
	async reroll(ask: Ask, feedback?: string): Promise<void> {
		if (this.answers[ask.id]?.status === 'rerolling') return;
		const built = rerollOutcome(ask, feedback);
		if (!built.ok) return;
		this.answers = {
			...this.answers,
			[ask.id]: { id: ask.id, outcome: built.outcome, label: 'Rerolling', status: 'rerolling', startedAtMs: this.#now() }
		};
		const res = await this.#deps.deliver(ask, built.outcome);
		if (!res.ok) {
			this.#set(ask.id, { status: 'reroll-failed', error: res.error });
			return;
		}
		this.#replace(res.ask);
		if (res.ask.state === 'rerolling') this.#pollReroll(ask.id);
		else this.#finishReroll(ask.id);
	}

	#replace(next: Ask): void {
		this.items = this.items.map((i) => {
			if (i.id === next.id) return next;
			if (i.kind === 'plan')
				return { ...i, children: i.children.map((c) => (c.id === next.id && next.kind === 'decision' ? next : c)) } as PlanAsk;
			return i;
		});
	}

	#finishReroll(id: string): void {
		this.answers = without(this.answers, id);
		this.rejected = without(this.rejected, id);
		this.focused = without(this.focused, id);
	}

	#pollReroll(id: string): void {
		const started = this.#now();
		const tick = (): void => {
			this.#disarm[`poll:${id}`] = this.#arm(() => {
				void this.#deps.fetch(id).then((a) => {
					if (this.answers[id]?.status !== 'rerolling') return;
					if (a !== undefined && a.state === 'open') {
						this.#replace(a);
						this.#finishReroll(id);
					} else if (this.#now() - started >= REROLL_TIMEOUT_MS) {
						this.#set(id, { status: 'reroll-failed', error: 'The job did not respond.' });
					} else tick();
				});
			}, REROLL_POLL_MS);
		};
		tick();
	}

	/** Rerolls left on `ask`. */
	rerollsLeft(ask: Ask): number {
		return Math.max(0, MAX_REROLLS - ask.rerollCount);
	}

	/** Sends every held answer, then disarms every pending timer. */
	destroy(): void {
		this.flush();
		for (const d of Object.values(this.#disarm)) d();
		this.#disarm = {};
	}
}

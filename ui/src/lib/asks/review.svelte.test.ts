import { describe, expect, it } from 'vitest';
import { fixtureAsks } from './fixtures.js';
import { REROLL_POLL_MS, REROLL_TIMEOUT_MS, ReviewSession, UNDO_MS, type Arm, type Deliver } from './review.svelte.js';
import type { Ask, DecisionAsk } from './types.js';

const NOW = Date.UTC(2026, 10, 22, 12);

class Clock {
	now = NOW;
	timers: { at: number; fn: () => void; live: boolean }[] = [];
	arm: Arm = (fn, ms) => {
		const t = { at: this.now + ms, fn, live: true };
		this.timers.push(t);
		return () => {
			t.live = false;
		};
	};
	advance(ms: number): void {
		const to = this.now + ms;
		for (;;) {
			const due = this.timers.filter((t) => t.live && t.at <= to).sort((a, b) => a.at - b.at)[0];
			if (due === undefined) break;
			due.live = false;
			this.now = due.at;
			due.fn();
		}
		this.now = to;
	}
}

function setup(deliver?: Deliver, asks: readonly Ask[] = fixtureAsks(NOW)) {
	const clock = new Clock();
	const sent: string[] = [];
	const session = new ReviewSession(
		asks,
		{
			deliver:
				deliver ??
				((ask, outcome) => {
					sent.push(`${ask.id}:${outcome.outcome}`);
					return Promise.resolve({ ok: true, ask });
				}),
			fetch: () => Promise.resolve(undefined),
			arm: clock.arm,
			now: () => clock.now
		},
		undefined
	);
	return { clock, sent, session };
}

function decision(session: ReviewSession, id: string): DecisionAsk {
	const a = session.items.find((i) => i.id === id);
	if (a?.kind !== 'decision') throw new Error('fixture');
	return a;
}

describe('ReviewSession undo window', () => {
	it('sends a held answer after the window', async () => {
		const { clock, sent, session } = setup();
		session.answer(decision(session, 'd-text'), { outcome: 'pick', key: 'a' }, 'Accepted A');
		clock.advance(UNDO_MS - 1);
		expect(sent).toEqual([]);
		clock.advance(1);
		await Promise.resolve();
		expect(sent).toEqual(['d-text:pick']);
	});

	it('sends nothing after Undo', () => {
		const { clock, sent, session } = setup();
		const ask = decision(session, 'd-text');
		session.answer(ask, { outcome: 'pick', key: 'a' }, 'Accepted A');
		expect(session.undo(ask.id)).toBe(true);
		clock.advance(UNDO_MS * 2);
		expect(sent).toEqual([]);
		expect(session.pending.map((a) => a.id)).toContain('d-text');
	});

	it('pauses the window while Undo holds focus and resumes with the time left', async () => {
		const { clock, sent, session } = setup();
		const ask = decision(session, 'd-text');
		session.answer(ask, { outcome: 'pick', key: 'a' }, 'Accepted A');
		clock.advance(4000);
		session.pause(ask.id);
		clock.advance(60_000);
		expect(sent).toEqual([]);
		session.resume(ask.id);
		clock.advance(1999);
		expect(sent).toEqual([]);
		clock.advance(1);
		await Promise.resolve();
		expect(sent).toEqual(['d-text:pick']);
	});

	it('flush sends held answers at once', async () => {
		const { sent, session } = setup();
		session.answer(decision(session, 'd-text'), { outcome: 'pick', key: 'a' }, 'Accepted A');
		session.flush();
		await Promise.resolve();
		expect(sent).toEqual(['d-text:pick']);
	});
});

describe('ReviewSession reroll', () => {
	it('refuses at the cap and sends nothing', async () => {
		const { sent, session } = setup();
		const capped: DecisionAsk = { ...decision(session, 'd-text'), rerollCount: 3 };
		await session.reroll(capped);
		expect(sent).toEqual([]);
	});

	it('errors when the job does not answer in time', async () => {
		const { clock, session } = setup((ask) => Promise.resolve({ ok: true, ask: { ...ask, state: 'rerolling' } }));
		await session.reroll(decision(session, 'd-text'));
		clock.advance(REROLL_TIMEOUT_MS + REROLL_POLL_MS * 2);
		await Promise.resolve();
		await Promise.resolve();
		expect(session.answers['d-text']?.status).toBe('reroll-failed');
	});
});

describe('ReviewSession local rejects', () => {
	it('never rejects the decision itself and reports out of options', () => {
		const { session } = setup();
		const ask = decision(session, 'd-text');
		for (let i = 0; i < ask.spec.options.length; i += 1) session.rejectOption(ask);
		expect(session.outOfOptions(ask)).toBe(true);
		expect(session.pending.map((a) => a.id)).toContain('d-text');
	});
});

describe('ReviewSession plan hand-off', () => {
	function planOf(session: ReviewSession) {
		const p = session.items.find((i) => i.kind === 'plan');
		if (p?.kind !== 'plan') throw new Error('fixture');
		return p;
	}

	it('counts held child answers toward the Approve unlock and relocks on undo', () => {
		const { session } = setup();
		const plan = planOf(session);
		expect(session.blocking(plan, new Map()).length).toBe(2);
		const [a, b] = plan.children;
		if (a === undefined || b === undefined) throw new Error('fixture');
		session.answer(a, { outcome: 'pick', key: 'a' }, 'Accepted A');
		session.answer(b, { outcome: 'pick', key: 'a' }, 'Accepted A');
		expect(session.blocking(plan, new Map()).length).toBe(0);
		session.undo(b.id);
		expect(session.blocking(plan, new Map()).map((c) => c.id)).toEqual([b.id]);
	});

	it('returns to the plan card after the last child is answered', () => {
		const { session } = setup();
		const plan = planOf(session);
		session.openChildren(plan.id);
		expect(session.scopedChildren.length).toBe(2);
		for (const c of plan.children) session.answer(c, { outcome: 'pick', key: 'a' }, 'Accepted A');
		expect(session.scope).toBeUndefined();
	});
});

describe('ReviewSession review fixes', () => {
	it('sends held answers when the session is destroyed', () => {
		const { sent, session } = setup();
		session.answer(decision(session, 'd-text'), { outcome: 'pick', key: 'a' }, 'Accepted A');
		session.destroy();
		expect(sent).toEqual(['d-text:pick']);
	});

	it('sends one request for a repeated reroll', () => {
		let calls = 0;
		const { session } = setup(() => {
			calls += 1;
			return new Promise(() => undefined);
		});
		const ask = decision(session, 'd-text');
		void session.reroll(ask);
		void session.reroll(ask);
		expect(calls).toBe(1);
	});

	it('keeps a rerolling child blocking its plan', () => {
		const { session } = setup(() => new Promise(() => undefined));
		const plan = session.items.find((i) => i.kind === 'plan');
		if (plan?.kind !== 'plan') throw new Error('fixture');
		const [a] = plan.children;
		if (a === undefined) throw new Error('fixture');
		void session.reroll(a);
		expect(session.blocking(plan, new Map()).map((c) => c.id)).toContain(a.id);
	});

	it('keeps the focused card first when it was deferred before', () => {
		const store = new Map<string, string>([['fleet.asks.deferred', JSON.stringify(['d-text'])]]);
		const session = new ReviewSession(
			fixtureAsks(NOW),
			{
				deliver: (ask) => Promise.resolve({ ok: true, ask }),
				fetch: () => Promise.resolve(undefined),
				store: { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => void store.set(k, v) }
			},
			'd-text'
		);
		session.restoreDeferred();
		expect(session.pending[0]?.id).toBe('d-text');
	});
});

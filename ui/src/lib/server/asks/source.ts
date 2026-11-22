import { Code, ConnectError } from '@connectrpc/connect';
import { fixtureAsks } from '#lib/asks/fixtures.js';
import type { Ask, DecisionAsk, DecisionSpec, Outcome, PlanAsk } from '#lib/asks/types.js';
import { MAX_REROLLS } from '#lib/asks/types.js';

/** Who is asking: the user, the session id and the CSRF token the browser submitted. */
export interface Caller {
	readonly user: string;
	readonly session: string;
	readonly csrf?: string;
}

/** The ask service the pages call. The gRPC adapter and the fixture implement it. */
export interface AskSource {
	/** The user's asks, newest first. */
	list(caller: Caller): Promise<readonly Ask[]>;
	/** One ask, or `undefined` when it is unknown or not the user's. */
	get(caller: Caller, id: string): Promise<Ask | undefined>;
	/** Sends an outcome. A stale `version` fails with FailedPrecondition. */
	answer(caller: Caller, id: string, version: number, outcome: Outcome): Promise<Ask>;
}

const unavailable: AskSource = {
	list: () => Promise.reject(new ConnectError('asks are not wired', Code.Unavailable)),
	get: () => Promise.reject(new ConnectError('asks are not wired', Code.Unavailable)),
	answer: () => Promise.reject(new ConnectError('asks are not wired', Code.Unavailable))
};

let current: AskSource = unavailable;

/** The installed ask source. Until one is installed every call fails Unavailable. */
export function askSource(): AskSource {
	return current;
}

/** Installs the ask source for the process. */
export function useAskSource(source: AskSource): void {
	current = source;
}

function rerolled(spec: DecisionSpec, round: number): DecisionSpec {
	return {
		...spec,
		options: spec.options.map((o) => ({ ...o, label: `${o.label} (round ${round})` }))
	};
}

/** A fixture source with per-user in-memory state, for development and the e2e suite. */
export function fixtureSource(now: () => number = Date.now): AskSource {
	const users = new Map<string, Map<string, Ask>>();
	const store = (user: string): Map<string, Ask> => {
		let s = users.get(user);
		if (s === undefined) {
			s = new Map(
				fixtureAsks(now())
					.flatMap((a) => (a.kind === 'plan' ? [a, ...a.children] : [a]))
					.map((a) => [a.id, a])
			);
			users.set(user, s);
		}
		return s;
	};
	const sorted = (s: Map<string, Ask>): Ask[] => [...s.values()].sort((a, b) => b.createdAtMs - a.createdAtMs);
	return {
		list: ({ user }) => Promise.resolve(sorted(store(user)).filter((a) => a.parentId === undefined)),
		get: ({ user }, id) => {
			const s = store(user);
			const a = s.get(id);
			if (a?.kind === 'plan')
				return Promise.resolve({ ...a, children: a.children.map((c) => (s.get(c.id) as DecisionAsk | undefined) ?? c) });
			return Promise.resolve(a);
		},
		answer: ({ user }, id, version, outcome) => {
			const s = store(user);
			const a = s.get(id);
			if (a === undefined) return Promise.reject(new ConnectError('not found', Code.NotFound));
			if (a.state !== 'open' || a.version !== version) return Promise.reject(new ConnectError('stale', Code.FailedPrecondition));
			let next: Ask;
			if (outcome.outcome === 'reroll') {
				if (a.rerollCount >= MAX_REROLLS) return Promise.reject(new ConnectError('cap', Code.FailedPrecondition));
				const history = [
					...a.history,
					{ version: a.version, kind: a.kind, createdAtMs: a.createdAtMs, spec: a.spec, outcome } as Ask['history'][number]
				];
				next =
					a.kind === 'decision'
						? { ...a, version: a.version + 1, rerollCount: a.rerollCount + 1, spec: rerolled(a.spec, a.rerollCount + 2), history }
						: ({ ...a, version: a.version + 1, rerollCount: a.rerollCount + 1, history } as PlanAsk);
			} else {
				const state = outcome.outcome === 'reject' || outcome.outcome === 'dismiss' ? 'dismissed' : 'answered';
				next = { ...a, state, outcome, decidedBy: 'user' } as Ask;
			}
			s.set(id, next);
			return Promise.resolve(next);
		}
	};
}

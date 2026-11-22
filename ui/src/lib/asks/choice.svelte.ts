/** The state of one image option (image-choice spec, state machine). */
export type OptionState = 'shown' | 'shortlisted' | 'eliminated' | 'chosen';

/** Whether the overview or a pairwise compare is on screen. */
export type ChoiceMode = 'overview' | 'comparing';

interface Snapshot {
	readonly starred: readonly string[];
	readonly eliminated: readonly string[];
	readonly selected: string | undefined;
	readonly mode: ChoiceMode;
	readonly pair: readonly [string, string] | undefined;
	readonly queue: readonly string[];
}

/**
 * The local state of one image round: stars, eliminations, the pairwise compare and the selected option.
 *
 * Selecting never sends anything; the stack sends only on its explicit Choose button. Every transition can be undone, one at a time.
 */
export class ChoiceRound {
	starred = $state<string[]>([]);
	eliminated = $state<string[]>([]);
	selected = $state<string | undefined>(undefined);
	mode = $state<ChoiceMode>('overview');
	pair = $state<readonly [string, string] | undefined>(undefined);
	queue = $state<string[]>([]);

	readonly #keys: readonly string[];
	#history: Snapshot[] = [];

	constructor(keys: readonly string[]) {
		this.#keys = keys;
	}

	#snap(): void {
		this.#history.push({
			starred: [...this.starred],
			eliminated: [...this.eliminated],
			selected: this.selected,
			mode: this.mode,
			pair: this.pair,
			queue: [...this.queue]
		});
	}

	/** The state of `key`. */
	stateOf(key: string): OptionState {
		if (this.eliminated.includes(key)) return 'eliminated';
		if (this.selected === key && this.mode === 'overview' && this.#decided) return 'chosen';
		if (this.starred.includes(key)) return 'shortlisted';
		return 'shown';
	}

	get #decided(): boolean {
		return this.selected !== undefined;
	}

	/** The shortlist that is still in play, in letter order. */
	get contenders(): string[] {
		return this.#keys.filter((k) => this.starred.includes(k) && !this.eliminated.includes(k));
	}

	/** Whether Compare has two contenders to put side by side. */
	get canCompare(): boolean {
		return this.contenders.length >= 2;
	}

	/** Whether Undo has a transition to pop. */
	get canUndo(): boolean {
		return this.#history.length > 0;
	}

	/** Stars or un-stars `key`. Eliminated options cannot be starred. */
	toggleStar(key: string): void {
		if (this.eliminated.includes(key)) return;
		this.#snap();
		this.starred = this.starred.includes(key) ? this.starred.filter((k) => k !== key) : [...this.starred, key];
	}

	/** Selects `key` as the option to confirm. */
	select(key: string): void {
		if (this.eliminated.includes(key) || this.selected === key) return;
		this.#snap();
		this.selected = key;
	}

	/** Dismisses `key`; it stays visible, dimmed. */
	eliminate(key: string): void {
		if (this.eliminated.includes(key)) return;
		this.#snap();
		this.eliminated = [...this.eliminated, key];
		if (this.selected === key) this.selected = undefined;
	}

	/** Brings an eliminated option back. */
	restore(key: string): void {
		if (!this.eliminated.includes(key)) return;
		this.#snap();
		this.eliminated = this.eliminated.filter((k) => k !== key);
	}

	/** Opens a compare of the contenders in letter order, or of `only` when given (two options skip the grid). */
	startCompare(only?: readonly string[]): void {
		const order = only ?? this.contenders;
		const [a, b, ...rest] = order;
		if (a === undefined || b === undefined) return;
		this.#snap();
		this.mode = 'comparing';
		this.pair = [a, b];
		this.queue = rest;
	}

	/** Picks the winner of the current pair: the loser is eliminated and the winner meets the next contender. */
	decide(winner: string): void {
		const pair = this.pair;
		if (this.mode !== 'comparing' || pair === undefined || !pair.includes(winner)) return;
		this.#snap();
		const loser = pair[0] === winner ? pair[1] : pair[0];
		this.eliminated = [...this.eliminated, loser];
		if (this.selected === loser) this.selected = undefined;
		const [next, ...rest] = this.queue;
		if (next === undefined) {
			this.mode = 'overview';
			this.pair = undefined;
			this.queue = [];
			this.selected = winner;
		} else {
			this.pair = [winner, next];
			this.queue = rest;
		}
	}

	/** Leaves the compare for the overview, keeping what was decided so far. */
	back(): void {
		if (this.mode !== 'comparing') return;
		this.#snap();
		this.mode = 'overview';
		this.pair = undefined;
		this.queue = [];
	}

	/** Pops the latest transition. */
	undo(): boolean {
		const s = this.#history.pop();
		if (s === undefined) return false;
		this.starred = [...s.starred];
		this.eliminated = [...s.eliminated];
		this.selected = s.selected;
		this.mode = s.mode;
		this.pair = s.pair;
		this.queue = [...s.queue];
		return true;
	}
}

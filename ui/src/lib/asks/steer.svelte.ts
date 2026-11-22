import { SvelteMap } from 'svelte/reactivity';
import { MAX_EDIT_CHARS, MAX_STEER_CHARS, type StepEdit, type StepMark } from './types.js';

/** The storage a draft needs. `key` and `length` let it drop the drafts of older versions. */
export type DraftStore = Pick<Storage, 'getItem' | 'setItem' | 'removeItem' | 'key' | 'length'>;

const PREFIX = 'fleet.asks.steer.';

function parseMark(raw: unknown): StepMark | undefined {
	if (typeof raw !== 'object' || raw === null) return undefined;
	const m = raw as Record<string, unknown>;
	if (m['action'] === 'keep' || m['action'] === 'skip') return { action: m['action'] };
	if (m['action'] === 'edit' && typeof m['text'] === 'string')
		return { action: 'edit', text: [...m['text']].slice(0, MAX_EDIT_CHARS).join('') };
	return undefined;
}

/**
 * The steering draft of one plan version: a note and per-step marks, kept in local storage keyed by plan and version.
 *
 * Loading drops the drafts of other versions of the same plan, so a superseded plan leaves nothing behind.
 */
export class SteerDraft {
	note = $state('');
	marks = $state<Record<string, StepMark>>({});

	readonly #storeKey: string;
	readonly #planPrefix: string;
	readonly #store: DraftStore | undefined;

	constructor(planId: string, version: number, store?: DraftStore) {
		this.#planPrefix = `${PREFIX}${planId}.v`;
		this.#storeKey = `${this.#planPrefix}${version}`;
		this.#store = store;
	}

	/** Reads the stored draft. Anything malformed is ignored. */
	load(): void {
		const store = this.#store;
		if (store === undefined) return;
		const stale: string[] = [];
		for (let i = 0; i < store.length; i += 1) {
			const k = store.key(i);
			if (k !== null && k.startsWith(this.#planPrefix) && k !== this.#storeKey) stale.push(k);
		}
		for (const k of stale) store.removeItem(k);
		try {
			const raw = store.getItem(this.#storeKey);
			const parsed: unknown = raw === null ? undefined : JSON.parse(raw);
			if (typeof parsed !== 'object' || parsed === null) return;
			const body = parsed as Record<string, unknown>;
			if (typeof body['note'] === 'string') this.note = [...body['note']].slice(0, MAX_STEER_CHARS).join('');
			const marks: Record<string, StepMark> = {};
			const rawMarks = body['marks'];
			if (typeof rawMarks === 'object' && rawMarks !== null) {
				for (const [k, v] of Object.entries(rawMarks)) {
					const mark = parseMark(v);
					if (mark !== undefined) marks[k] = mark;
				}
			}
			this.marks = marks;
		} catch {
			return;
		}
	}

	/** Writes the draft. Called on every change. */
	save(): void {
		try {
			this.#store?.setItem(this.#storeKey, JSON.stringify({ note: this.note, marks: this.marks }));
		} catch {
			return;
		}
	}

	/** Sets the note and saves. */
	setNote(note: string): void {
		this.note = note;
		this.save();
	}

	/** The mark of step `key`; steps are kept until marked. */
	markFor(key: string): StepMark {
		return this.marks[key] ?? { action: 'keep' };
	}

	/** Sets a mark and saves. */
	setMark(key: string, mark: StepMark): void {
		this.marks = { ...this.marks, [key]: mark };
		this.save();
	}

	/** The marks as a map, for the unlock rule. */
	get markMap(): ReadonlyMap<string, StepMark> {
		return new SvelteMap(Object.entries(this.marks));
	}

	/** Whether there is a note or any mark other than keep. */
	get hasContent(): boolean {
		return this.note.trim() !== '' || Object.values(this.marks).some((m) => m.action !== 'keep');
	}

	/** The marks as outcome edits, in key order. Keep marks are included; the outcome builder drops them. */
	edits(): StepEdit[] {
		return Object.entries(this.marks)
			.filter(([, m]) => m.action !== 'keep')
			.sort(([a], [b]) => a.localeCompare(b))
			.map(([key, m]) => ({ key, ...m }));
	}

	/** Forgets the draft after a send. */
	clear(): void {
		this.note = '';
		this.marks = {};
		try {
			this.#store?.removeItem(this.#storeKey);
		} catch {
			return;
		}
	}
}

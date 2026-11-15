/** Reconnecting client for `poc.v1.LogService/Follow` (F16). */

/** Reconnect attempts allowed in a row without a chunk arriving. */
export const FOLLOW_RETRY_CAP = 5;
/** Delay before the first reconnect after a chunk, in milliseconds. */
export const FOLLOW_BACKOFF_BASE_MS = 1_000;
/** Upper bound on the reconnect delay, in milliseconds. */
export const FOLLOW_BACKOFF_MAX_MS = 8_000;

/** Mirror of `poc.v1.ShellStatus`. */
export enum ShellStatus {
	UNSPECIFIED = 0,
	QUEUED = 1,
	RUNNING = 2,
	DONE = 3,
	FAILED = 4
}

/**
 * `idle` before start and after stop; `streaming` from start while a stream is open or a reconnect
 * is pending; `ended` on a terminal status; `interrupted` on a fatal error or spent retries. Only
 * {@link Follower.stop} leaves `ended` or `interrupted`, back to `idle`.
 */
export type FollowState = 'idle' | 'streaming' | 'ended' | 'interrupted';

/** Refusal codes a transport reports; Connect codes plus HTTP 413. */
export type FollowCode =
	| 'unauthenticated'
	| 'permission_denied'
	| 'not_found'
	| 'invalid_argument'
	| 'unavailable'
	| 'internal'
	| 'payload_too_large';

/** One decoded `FollowResponse`, or the terminal `refused` frame a transport yields for a server refusal. */
export type FollowFrame =
	| { readonly kind: 'chunk'; readonly seq: number; readonly bytes: Uint8Array; readonly status: ShellStatus }
	| { readonly kind: 'heartbeat' }
	| { readonly kind: 'refused'; readonly code: FollowCode };

/** A chunk frame. */
export type FollowChunk = Extract<FollowFrame, { kind: 'chunk' }>;

/** Body of one `FollowRequest`. */
export interface FollowRequest {
	readonly jobId: string;
	readonly commandId: string;
	readonly fromSeq: number;
}

/**
 * Opens one stream; ends cleanly on server end and yields a final `refused` frame on a pre-stream
 * refusal or an in-stream error. A throw reads as `unavailable`.
 */
export type FollowTransport = (req: FollowRequest, signal: AbortSignal) => AsyncIterable<FollowFrame>;

/** Timer seam so tests drive retries by hand. */
export interface FollowTimer {
	set(fn: () => void, ms: number): number;
	clear(id: number): void;
}

/** Options for {@link Follower}. */
export interface FollowOptions {
	readonly jobId: string;
	readonly commandId: string;
	/** Sequence to request while no chunk has arrived; defaults to 0. */
	readonly fromSeq?: number;
	readonly transport: FollowTransport;
	readonly timer: FollowTimer;
	readonly onState: (state: FollowState) => void;
	readonly onChunk: (chunk: FollowChunk) => void;
	/** Called on `unauthenticated`, at most once between start and stop; the caller redirects to sign-in. */
	readonly onLogin: () => void;
}

const RETRY_CODES: ReadonlySet<FollowCode> = new Set(['unavailable']);
const TERMINAL: ReadonlySet<ShellStatus> = new Set([ShellStatus.DONE, ShellStatus.FAILED]);

/** Browser timer backed by `setTimeout`. */
export const browserTimer: FollowTimer = {
	set: (fn, ms) => window.setTimeout(fn, ms),
	clear: (id) => window.clearTimeout(id)
};

/**
 * Follows one command's shell log and resumes with `from_seq = last_seq + 1`.
 *
 * A clean end with a non-terminal status, or an `unavailable` or network error, reconnects after
 * exponential backoff. The attempt count resets only when a chunk arrives.
 */
export class Follower {
	#state: FollowState = 'idle';
	#reason: FollowCode | undefined;
	#nextSeq: number;
	#lastStatus: ShellStatus | undefined;
	#attempts = 0;
	#timer: number | undefined;
	#abort: AbortController | undefined;
	readonly #opts: FollowOptions;

	constructor(opts: FollowOptions) {
		this.#opts = opts;
		this.#nextSeq = opts.fromSeq ?? 0;
	}

	/** Current state. */
	get state(): FollowState {
		return this.#state;
	}

	/** Code that caused `interrupted`, if any. */
	get reason(): FollowCode | undefined {
		return this.#reason;
	}

	/** Opens the stream; no-op unless idle. */
	start(): void {
		if (this.#state !== 'idle') return;
		this.#set('streaming');
		this.#connect();
	}

	/** Aborts the open stream, cancels any pending retry and forgets the retry count, reason and last status. */
	stop(): void {
		this.#abort?.abort();
		this.#abort = undefined;
		if (this.#timer !== undefined) this.#opts.timer.clear(this.#timer);
		this.#timer = undefined;
		this.#attempts = 0;
		this.#reason = undefined;
		this.#lastStatus = undefined;
		this.#set('idle');
	}

	#set(state: FollowState): void {
		if (this.#state === state) return;
		this.#state = state;
		this.#opts.onState(state);
	}

	#connect(): void {
		const abort = new AbortController();
		this.#abort = abort;
		const req = { jobId: this.#opts.jobId, commandId: this.#opts.commandId, fromSeq: this.#nextSeq };
		void this.#run(req, abort);
	}

	async #run(req: FollowRequest, abort: AbortController): Promise<void> {
		let failure: FollowCode | undefined;
		try {
			for await (const frame of this.#opts.transport(req, abort.signal)) {
				if (abort.signal.aborted) return;
				if (frame.kind === 'refused') {
					failure = frame.code;
					break;
				}
				if (frame.kind === 'chunk' && frame.seq >= this.#nextSeq) {
					this.#attempts = 0;
					this.#nextSeq = frame.seq + 1;
					this.#lastStatus = frame.status;
					this.#opts.onChunk(frame);
				}
			}
		} catch {
			failure = 'unavailable';
		}
		if (abort.signal.aborted) return;
		this.#abort = undefined;
		if (failure === undefined) {
			if (this.#lastStatus !== undefined && TERMINAL.has(this.#lastStatus)) this.#set('ended');
			else this.#retry('unavailable');
		} else if (failure === 'unauthenticated') {
			this.#interrupt(failure);
			this.#opts.onLogin();
		} else if (RETRY_CODES.has(failure)) {
			this.#retry(failure);
		} else {
			this.#interrupt(failure);
		}
	}

	#retry(code: FollowCode): void {
		if (this.#attempts >= FOLLOW_RETRY_CAP) {
			this.#interrupt(code);
			return;
		}
		const delay = Math.min(FOLLOW_BACKOFF_BASE_MS * 2 ** this.#attempts, FOLLOW_BACKOFF_MAX_MS);
		this.#attempts += 1;
		this.#timer = this.#opts.timer.set(() => {
			this.#timer = undefined;
			this.#connect();
		}, delay);
	}

	#interrupt(code: FollowCode): void {
		this.#reason = code;
		this.#set('interrupted');
	}
}

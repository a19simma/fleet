import { Follower, type FollowState, type FollowTimer, type FollowTransport } from './follow.js';
import type { ErrorStatus } from './api.js';
import { loginHref } from './next.js';
import { loadTiming, type Timing } from './timing.js';

/**
 * State of the `/jobs/[id]/timing` page.
 *
 * A selected live command streams its log through a {@link Follower}; the streamed text replaces
 * the snapshot from the first chunk on. The UTF-8 decoder flushes when the stream ends or is
 * interrupted, so a trailing partial character shows as U+FFFD. Every load and
 * {@link TimingPage.dispose} stops the follower before anything else.
 */
export class TimingPage {
	timing: Timing | undefined = $state();
	error: ErrorStatus | undefined = $state();
	streamed: string | undefined = $state();
	streamState: FollowState = $state('idle');

	readonly #fetch: typeof fetch;
	readonly #transport: FollowTransport;
	readonly #timer: FollowTimer;
	readonly #navigate: (href: string) => void;
	readonly #path: () => string;
	#follower: Follower | undefined;
	#abort: AbortController | undefined;

	constructor(fetchFn: typeof fetch, transport: FollowTransport, timer: FollowTimer, navigate: (href: string) => void, path: () => string) {
		this.#fetch = fetchFn;
		this.#transport = transport;
		this.#timer = timer;
		this.#navigate = navigate;
		this.#path = path;
	}

	/** The log to show: streamed text once a chunk arrived, else the snapshot. */
	get log(): string {
		return this.streamed ?? this.timing?.selected?.log ?? '';
	}

	/** Reads the timing of job `id` with `task` selected and follows the task when it is live. */
	async load(id: string, task: string | undefined): Promise<void> {
		this.#stop();
		this.error = undefined;
		this.timing = undefined;
		const abort = new AbortController();
		this.#abort = abort;
		const r = await loadTiming(this.#fetch, id, task, this.#path(), abort.signal);
		if (abort.signal.aborted || r.kind === 'aborted') return;
		this.#abort = undefined;
		if (r.kind === 'signed-out') {
			this.#navigate(r.href);
			return;
		}
		if (r.kind === 'error') {
			this.error = r.status;
			this.timing = undefined;
			return;
		}
		this.error = undefined;
		this.timing = r.timing;
		const sel = r.timing.selected;
		if (sel !== undefined && sel.live) this.#follow(id, sel.id);
	}

	/** Stops the follower and any read in flight; call on unmount. */
	dispose(): void {
		this.#stop();
	}

	#stop(): void {
		this.#abort?.abort();
		this.#abort = undefined;
		this.#follower?.stop();
		this.#follower = undefined;
		this.streamed = undefined;
		this.streamState = 'idle';
	}

	#follow(jobId: string, commandId: string): void {
		const decoder = new TextDecoder('utf-8');
		this.#follower = new Follower({
			jobId,
			commandId,
			transport: this.#transport,
			timer: this.#timer,
			onState: (s) => {
				if (s === 'ended' || s === 'interrupted') {
					const tail = decoder.decode();
					if (tail !== '') this.streamed = (this.streamed ?? '') + tail;
				}
				this.streamState = s;
			},
			onChunk: (c) => {
				this.streamed = (this.streamed ?? '') + decoder.decode(c.bytes, { stream: true });
			},
			onLogin: () => this.#navigate(loginHref(this.#path()))
		});
		this.#follower.start();
	}
}

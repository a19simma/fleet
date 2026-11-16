import { describe, expect, test } from 'vitest';
import {
	FOLLOW_BACKOFF_BASE_MS,
	FOLLOW_BACKOFF_MAX_MS,
	FOLLOW_RETRY_CAP,
	Follower,
	ShellStatus,
	type FollowCode,
	type FollowFrame,
	type FollowRequest,
	type FollowState,
	type FollowTimer
} from './follow.js';

type Script = { frames: FollowFrame[]; error?: FollowCode | Error };

class FakeTimer implements FollowTimer {
	pending = new Map<number, { fn: () => void; ms: number }>();
	delays: number[] = [];
	private next = 1;
	set(fn: () => void, ms: number): number {
		const id = this.next++;
		this.pending.set(id, { fn, ms });
		this.delays.push(ms);
		return id;
	}
	clear(id: number): void {
		this.pending.delete(id);
	}
	fire(): void {
		const [id, entry] = [...this.pending.entries()][0] ?? [];
		if (id === undefined || entry === undefined) throw new Error('no pending timer');
		this.pending.delete(id);
		entry.fn();
	}
}

const flush = () => new Promise<void>((r) => setTimeout(r, 0));

function chunk(seq: number, status: ShellStatus = ShellStatus.RUNNING, text = 'x'): FollowFrame {
	return { kind: 'chunk', seq, bytes: new TextEncoder().encode(text), status };
}
const HEARTBEAT: FollowFrame = { kind: 'heartbeat' };

function harness(scripts: Script[], fromSeq?: number) {
	const timer = new FakeTimer();
	const requests: FollowRequest[] = [];
	const states: FollowState[] = [];
	const chunks: number[] = [];
	let logins = 0;
	const transport = (req: FollowRequest): AsyncIterable<FollowFrame> => {
		requests.push(req);
		const s = scripts.shift() ?? { frames: [], error: 'unavailable' };
		return (async function* () {
			for (const f of s.frames) yield f;
			if (s.error instanceof Error) throw s.error;
			if (s.error !== undefined) yield { kind: 'refused', code: s.error } satisfies FollowFrame;
		})();
	};
	const follower = new Follower({
		jobId: '42',
		commandId: 'cmd-1',
		...(fromSeq === undefined ? {} : { fromSeq }),
		transport,
		timer,
		onState: (s) => states.push(s),
		onChunk: (c) => chunks.push(c.seq),
		onLogin: () => logins++
	});
	return { follower, timer, requests, states, chunks, logins: () => logins };
}

describe('Follower', () => {
	test('follow_starts_idle_and_streams_from_initial_seq', async () => {
		const h = harness([{ frames: [chunk(7, ShellStatus.DONE)] }], 7);
		expect(h.follower.state).toBe('idle');
		h.follower.start();
		expect(h.follower.state).toBe('streaming');
		await flush();
		expect(h.requests).toEqual([{ jobId: '42', commandId: 'cmd-1', fromSeq: 7 }]);
		expect(h.chunks).toEqual([7]);
	});

	test('follow_drops_chunk_below_next_seq', async () => {
		const h = harness([{ frames: [chunk(5), chunk(3, ShellStatus.DONE), chunk(5, ShellStatus.DONE), chunk(6, ShellStatus.DONE)] }], 5);
		h.follower.start();
		await flush();
		expect(h.chunks).toEqual([5, 6]);
		expect(h.follower.state).toBe('ended');
	});

	test('follow_default_from_seq_is_zero', async () => {
		const h = harness([{ frames: [chunk(0, ShellStatus.DONE)] }]);
		h.follower.start();
		await flush();
		expect(h.requests[0]?.fromSeq).toBe(0);
	});

	test('follow_clean_end_running_reconnects_with_last_seq_plus_one', async () => {
		const h = harness([{ frames: [chunk(5), chunk(6)] }, { frames: [chunk(7, ShellStatus.DONE)] }], 5);
		h.follower.start();
		await flush();
		expect(h.follower.state).toBe('streaming');
		expect(h.timer.delays).toEqual([FOLLOW_BACKOFF_BASE_MS]);
		h.timer.fire();
		await flush();
		expect(h.requests.map((r) => r.fromSeq)).toEqual([5, 7]);
		expect(h.follower.state).toBe('ended');
	});

	test('follow_clean_end_without_chunk_reconnects_from_initial_seq', async () => {
		const h = harness([{ frames: [HEARTBEAT] }, { frames: [chunk(3, ShellStatus.DONE)] }], 3);
		h.follower.start();
		await flush();
		h.timer.fire();
		await flush();
		expect(h.requests.map((r) => r.fromSeq)).toEqual([3, 3]);
		expect(h.follower.state).toBe('ended');
	});

	test('follow_clean_end_terminal_status_goes_to_ended', async () => {
		for (const status of [ShellStatus.DONE, ShellStatus.FAILED]) {
			const h = harness([{ frames: [chunk(1), chunk(2, status)] }]);
			h.follower.start();
			await flush();
			expect(h.follower.state).toBe('ended');
			expect(h.timer.pending.size).toBe(0);
			expect(h.requests).toHaveLength(1);
		}
	});

	test('follow_clean_end_queued_reconnects', async () => {
		const h = harness([{ frames: [chunk(1, ShellStatus.QUEUED)] }]);
		h.follower.start();
		await flush();
		expect(h.follower.state).toBe('streaming');
		expect(h.timer.pending.size).toBe(1);
	});

	test('follow_retry_cap_exhausted_goes_to_interrupted', async () => {
		const h = harness([]);
		h.follower.start();
		await flush();
		for (let i = 0; i < FOLLOW_RETRY_CAP; i++) {
			expect(h.follower.state).toBe('streaming');
			h.timer.fire();
			await flush();
		}
		expect(h.requests).toHaveLength(FOLLOW_RETRY_CAP + 1);
		expect(h.follower.state).toBe('interrupted');
		expect(h.follower.reason).toBe('unavailable');
		expect(h.timer.pending.size).toBe(0);
	});

	test('follow_backoff_doubles_and_caps_at_max', async () => {
		const h = harness([]);
		h.follower.start();
		await flush();
		for (let i = 0; i < FOLLOW_RETRY_CAP - 1; i++) {
			h.timer.fire();
			await flush();
		}
		const want = Array.from({ length: FOLLOW_RETRY_CAP }, (_, i) =>
			Math.min(FOLLOW_BACKOFF_BASE_MS * 2 ** i, FOLLOW_BACKOFF_MAX_MS)
		);
		expect(h.timer.delays).toEqual(want);
		expect(h.timer.delays.at(-1)).toBe(FOLLOW_BACKOFF_MAX_MS);
	});

	test('follow_unauthenticated_goes_to_login_without_retry', async () => {
		const h = harness([{ frames: [chunk(1)], error: 'unauthenticated' }]);
		h.follower.start();
		await flush();
		expect(h.logins()).toBe(1);
		expect(h.follower.state).toBe('interrupted');
		expect(h.follower.reason).toBe('unauthenticated');
		expect(h.timer.pending.size).toBe(0);
		expect(h.requests).toHaveLength(1);
	});

	test('follow_fatal_codes_do_not_retry', async () => {
		const fatal: FollowCode[] = ['permission_denied', 'not_found', 'invalid_argument', 'internal', 'payload_too_large'];
		for (const code of fatal) {
			const h = harness([{ frames: [], error: code }]);
			h.follower.start();
			await flush();
			expect(h.follower.state).toBe('interrupted');
			expect(h.follower.reason).toBe(code);
			expect(h.timer.pending.size).toBe(0);
			expect(h.logins()).toBe(0);
		}
	});

	test('follow_unavailable_and_network_errors_retry', async () => {
		for (const error of ['unavailable' as const, new TypeError('network')]) {
			const h = harness([{ frames: [], error }, { frames: [chunk(0, ShellStatus.DONE)] }]);
			h.follower.start();
			await flush();
			expect(h.follower.state).toBe('streaming');
			expect(h.timer.pending.size).toBe(1);
			h.timer.fire();
			await flush();
			expect(h.follower.state).toBe('ended');
		}
	});

	test('follow_backoff_resets_only_after_chunk', async () => {
		const h = harness(
			[
				{ frames: [], error: 'unavailable' },
				{ frames: [HEARTBEAT], error: 'unavailable' },
				{ frames: [], error: 'unavailable' },
				{ frames: [chunk(9)], error: 'unavailable' }
			],
			9
		);
		h.follower.start();
		for (let i = 0; i < 3; i++) {
			await flush();
			h.timer.fire();
		}
		await flush();
		expect(h.timer.delays).toEqual([
			FOLLOW_BACKOFF_BASE_MS,
			FOLLOW_BACKOFF_BASE_MS * 2,
			FOLLOW_BACKOFF_BASE_MS * 4,
			FOLLOW_BACKOFF_BASE_MS
		]);
		expect(h.requests.map((r) => r.fromSeq)).toEqual([9, 9, 9, 9]);
	});

	test('follow_stop_cancels_pending_retry', async () => {
		const h = harness([{ frames: [], error: 'unavailable' }]);
		h.follower.start();
		await flush();
		expect(h.timer.pending.size).toBe(1);
		h.follower.stop();
		expect(h.timer.pending.size).toBe(0);
		expect(h.follower.state).toBe('idle');
		await flush();
		expect(h.requests).toHaveLength(1);
		expect(h.states).toEqual(['streaming', 'idle']);
	});

	test('follow_restart_after_stop_in_backoff_gets_full_retry_cap', async () => {
		const h = harness([]);
		h.follower.start();
		await flush();
		for (let i = 0; i < 3; i++) {
			h.timer.fire();
			await flush();
		}
		expect(h.requests).toHaveLength(4);
		h.follower.stop();
		h.follower.start();
		await flush();
		while (h.timer.pending.size > 0) {
			h.timer.fire();
			await flush();
		}
		expect(h.requests).toHaveLength(4 + 1 + FOLLOW_RETRY_CAP);
		expect(h.timer.delays.slice(4)).toEqual([1000, 2000, 4000, 8000, 8000]);
		expect(h.follower.state).toBe('interrupted');
	});

	test('follow_stop_clears_reason', async () => {
		const h = harness([{ frames: [], error: 'not_found' }]);
		h.follower.start();
		await flush();
		expect(h.follower.reason).toBe('not_found');
		h.follower.stop();
		expect(h.follower.reason).toBeUndefined();
	});

	test('follow_restart_after_stop_forgets_terminal_status', async () => {
		const h = harness([{ frames: [chunk(1, ShellStatus.DONE)] }, { frames: [] }]);
		h.follower.start();
		await flush();
		expect(h.follower.state).toBe('ended');
		h.follower.stop();
		h.follower.start();
		await flush();
		expect(h.follower.state).toBe('streaming');
		expect(h.timer.pending.size).toBe(1);
	});

	test('follow_stop_aborts_open_stream_and_drops_late_frames', async () => {
		let release: () => void = () => undefined;
		const gate = new Promise<void>((r) => (release = r));
		const timer = new FakeTimer();
		const seen: number[] = [];
		const states: FollowState[] = [];
		let signal: AbortSignal | undefined;
		const follower = new Follower({
			jobId: '42',
			commandId: 'cmd-1',
			transport: (_req, s) => {
				signal = s;
				return (async function* () {
					await gate;
					yield chunk(1);
				})();
			},
			timer,
			onState: (s) => states.push(s),
			onChunk: (c) => seen.push(c.seq),
			onLogin: () => undefined
		});
		follower.start();
		await flush();
		follower.stop();
		expect(signal?.aborted).toBe(true);
		release();
		await flush();
		await flush();
		expect(seen).toEqual([]);
		expect(states).toEqual(['streaming', 'idle']);
		expect(timer.pending.size).toBe(0);
	});

	test('follow_start_twice_opens_one_stream', async () => {
		const h = harness([{ frames: [chunk(0, ShellStatus.DONE)] }]);
		h.follower.start();
		h.follower.start();
		await flush();
		expect(h.requests).toHaveLength(1);
	});
});

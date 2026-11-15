import { describe, expect, test } from 'vitest';
import { ShellStatus, type FollowFrame, type FollowRequest, type FollowTimer } from './follow.js';
import { isTaskId, loadTiming, STREAM_LABELS, taskFromSearch, timingApiPath, timingSummary } from './timing.js';
import { TimingPage } from './timing.svelte.js';

const ROWS = [
	{ id: 'c1', command: 'npm test', background: false, startMs: 0, endMs: 50, durationMs: 50, exit: 0, endedBy: 'exit', status: 'done' },
	{ id: 'c2', command: 'false', background: true, startMs: 60, endMs: 70, durationMs: 10, exit: 1, endedBy: null, status: 'failed' },
	{ id: 'c:3', command: 'sleep 9', background: false, startMs: 80, endMs: null, durationMs: 5, exit: null, endedBy: null, status: 'running' }
];
const SUMMARY = { wallMs: 100, apiWaitMs: 40, toolMs: 30, shellMs: 20, idleMs: 7, overheadMs: 3 };

function body(over: Record<string, unknown> = {}) {
	return { jobId: '42', summary: SUMMARY, rows: ROWS, selected: null, ...over };
}

function fake(status: number, reply: unknown) {
	const calls: string[] = [];
	const fn = (async (input: RequestInfo | URL) => {
		calls.push(String(input));
		return new Response(JSON.stringify(reply), { status, headers: { 'content-type': 'application/json' } });
	}) as typeof fetch;
	return { fn, calls };
}

const flush = () => new Promise<void>((r) => setTimeout(r, 0));

class FakeTimer implements FollowTimer {
	pending = new Map<number, () => void>();
	private next = 1;
	set(fn: () => void): number {
		const id = this.next++;
		this.pending.set(id, fn);
		return id;
	}
	clear(id: number): void {
		this.pending.delete(id);
	}
}

function streams() {
	const requests: FollowRequest[] = [];
	const signals: AbortSignal[] = [];
	const push: ((f: FollowFrame | Error | null) => void)[] = [];
	const transport = (req: FollowRequest, signal: AbortSignal): AsyncIterable<FollowFrame> => {
		requests.push(req);
		signals.push(signal);
		const queue: (FollowFrame | Error | null)[] = [];
		let wake: (() => void) | undefined;
		push.push((f) => {
			queue.push(f);
			wake?.();
		});
		return (async function* () {
			for (;;) {
				if (queue.length === 0) await new Promise<void>((r) => (wake = r));
				const f = queue.shift();
				if (f === null || f === undefined) return;
				if (f instanceof Error) throw f;
				yield f;
			}
		})();
	};
	return { transport, requests, signals, push };
}

const enc = (s: string) => new TextEncoder().encode(s);

function page(reply: unknown, status = 200) {
	const f = fake(status, reply);
	const s = streams();
	const went: string[] = [];
	const p = new TimingPage(f.fn, s.transport, new FakeTimer(), (h) => went.push(h), () => '/jobs/42/timing?task=c:3');
	return { p, f, s, went };
}

describe('timing', () => {
	test('task_id_shape', () => {
		for (const ok of ['a', 'c:3', 'A-z_0.9', 'x'.repeat(64)]) expect(isTaskId(ok), ok).toBe(true);
		for (const bad of ['', 'x'.repeat(65), 'a b', 'a/b', 'a%3A', 'a&b', 'a=b', 'é', 'a\n', 'a ']) expect(isTaskId(bad), bad).toBe(false);
	});

	test('task_from_search_takes_one_valid_task', () => {
		expect(taskFromSearch(new URLSearchParams('task=c:3'))).toBe('c:3');
		expect(taskFromSearch(new URLSearchParams('task=c%3A3'))).toBe('c:3');
		expect(taskFromSearch(new URLSearchParams(''))).toBeUndefined();
		expect(taskFromSearch(new URLSearchParams('task=a&task=b'))).toBeUndefined();
		expect(taskFromSearch(new URLSearchParams('task=a%2Fb'))).toBeUndefined();
	});

	test('timing_api_path_sends_task_raw', () => {
		expect(timingApiPath('42', undefined)).toBe('/api/jobs/42/timing');
		expect(timingApiPath('42', 'c:3')).toBe('/api/jobs/42/timing?task=c:3');
	});

	test('timing_summary_labels', () => {
		expect(timingSummary(undefined)).toEqual([]);
		expect(timingSummary(SUMMARY)).toEqual([
			{ label: 'Wall', value: '100 ms' },
			{ label: 'API wait', value: '40 ms' },
			{ label: 'Tools', value: '30 ms' },
			{ label: 'Shell', value: '20 ms' },
			{ label: 'Idle', value: '7 ms' },
			{ label: 'Overhead', value: '3 ms' }
		]);
	});

	test('timing_summary_values_group_thousands_with_unit', () => {
		expect(timingSummary({ ...SUMMARY, wallMs: 1_234_567 })[0]).toEqual({ label: 'Wall', value: '1,234,567 ms' });
	});

	test('timing_load_rows_in_every_status', async () => {
		const f = fake(200, body());
		const r = await loadTiming(f.fn, '42', undefined, '/jobs/42/timing');
		expect(f.calls).toEqual(['/api/jobs/42/timing']);
		if (r.kind !== 'ok') throw new Error(r.kind);
		expect(r.timing.rows.map((x) => x.status)).toEqual(['done', 'failed', 'running']);
		expect(r.timing.rows[2]).toEqual({ ...ROWS[2], endMs: undefined, exit: undefined, endedBy: undefined });
		expect(r.timing.summary).toHaveLength(6);
		expect(r.timing.selected).toBeUndefined();
	});

	test('timing_load_summary_null', async () => {
		const r = await loadTiming(fake(200, body({ summary: null, rows: [] })).fn, '42', undefined, '/jobs/42/timing');
		expect(r.kind === 'ok' && r.timing.summary).toEqual([]);
	});

	test('timing_load_selected_task', async () => {
		const f = fake(200, body({ selected: { id: 'c1', log: 'ok\n', cut: true, live: false } }));
		const r = await loadTiming(f.fn, '42', 'c1', '/jobs/42/timing?task=c1');
		expect(f.calls).toEqual(['/api/jobs/42/timing?task=c1']);
		expect(r.kind === 'ok' && r.timing.selected).toEqual({ id: 'c1', log: 'ok\n', cut: true, live: false });
	});

	test('timing_load_bad_task_never_sent', async () => {
		const f = fake(200, body());
		await loadTiming(f.fn, '42', 'a/b', '/jobs/42/timing');
		await loadTiming(f.fn, '42', 'x'.repeat(65), '/jobs/42/timing');
		expect(f.calls).toEqual(['/api/jobs/42/timing', '/api/jobs/42/timing']);
	});

	test('timing_load_bad_job_id_is_404_without_fetch', async () => {
		const f = fake(200, body());
		expect(await loadTiming(f.fn, 'abc', undefined, '/jobs/abc/timing')).toEqual({ kind: 'error', status: 404 });
		expect(f.calls).toEqual([]);
	});

	test('timing_load_401_and_error_statuses', async () => {
		expect(await loadTiming(fake(401, {}).fn, '42', undefined, '/jobs/42/timing')).toEqual({ kind: 'signed-out', href: '/login?next=%2Fjobs%2F42%2Ftiming' });
		for (const [status, want] of [[403, 403], [404, 404], [503, 503], [400, 500]] as const) {
			expect(await loadTiming(fake(status, {}).fn, '42', undefined, '/x'), String(status)).toEqual({ kind: 'error', status: want });
		}
	});

	test('timing_load_bad_shape_is_500', async () => {
		for (const bad of [{}, body({ rows: [{ ...ROWS[0], status: 'lost' }] }), body({ selected: { id: 'c1', log: 1, cut: false, live: false } }), body({ summary: { ...SUMMARY, wallMs: null } })]) {
			expect(await loadTiming(fake(200, bad).fn, '42', undefined, '/x')).toEqual({ kind: 'error', status: 500 });
		}
	});

	test('stream_labels', () => {
		expect(STREAM_LABELS).toEqual({ idle: '', streaming: 'Streaming', ended: 'Ended', interrupted: 'Interrupted' });
	});
});

describe('TimingPage live log', () => {
	const live = body({ selected: { id: 'c:3', log: 'snapshot', cut: true, live: true } });

	test('timing_page_live_log_appends_chunks_as_utf8', async () => {
		const { p, s } = page(live);
		await p.load('42', 'c:3');
		expect(p.log).toBe('snapshot');
		expect(s.requests).toEqual([{ jobId: '42', commandId: 'c:3', fromSeq: 0 }]);
		expect(p.streamState).toBe('streaming');
		const euro = enc('€');
		s.push[0]?.({ kind: 'chunk', seq: 0, bytes: enc('a'), status: ShellStatus.RUNNING });
		await flush();
		expect(p.log).toBe('a');
		s.push[0]?.({ kind: 'heartbeat' });
		s.push[0]?.({ kind: 'chunk', seq: 1, bytes: euro.slice(0, 2), status: ShellStatus.RUNNING });
		await flush();
		s.push[0]?.({ kind: 'chunk', seq: 2, bytes: euro.slice(2), status: ShellStatus.RUNNING });
		await flush();
		expect(p.log).toBe('a€');
		s.push[0]?.({ kind: 'chunk', seq: 3, bytes: new Uint8Array([0xff, 0x62]), status: ShellStatus.DONE });
		s.push[0]?.(null);
		await flush();
		expect(p.log).toBe('a€�b');
		expect(p.streamState).toBe('ended');
	});

	test('timing_page_not_live_does_not_follow', async () => {
		const { p, s } = page(body({ selected: { id: 'c1', log: 'done', cut: false, live: false } }));
		await p.load('42', 'c1');
		expect(s.requests).toEqual([]);
		expect(p.log).toBe('done');
		expect(p.streamState).toBe('idle');
	});

	test('timing_page_dispose_stops_follower', async () => {
		const { p, s } = page(live);
		await p.load('42', 'c:3');
		expect(s.signals[0]?.aborted).toBe(false);
		p.dispose();
		expect(s.signals[0]?.aborted).toBe(true);
		expect(p.streamState).toBe('idle');
	});

	test('timing_page_task_change_stops_old_follower', async () => {
		const { p, s } = page(live);
		await p.load('42', 'c:3');
		s.push[0]?.({ kind: 'chunk', seq: 0, bytes: enc('old'), status: ShellStatus.RUNNING });
		await flush();
		await p.load('42', 'c:3');
		expect(s.signals[0]?.aborted).toBe(true);
		expect(s.requests).toHaveLength(2);
		expect(p.log).toBe('snapshot');
		s.push[0]?.({ kind: 'chunk', seq: 1, bytes: enc('late'), status: ShellStatus.RUNNING });
		await flush();
		expect(p.log).toBe('snapshot');
	});

	test('timing_page_task_change_to_ended_task_stops_follower', async () => {
		const replies = [live, body({ selected: { id: 'c1', log: 'x', cut: false, live: false } })];
		const fn = (async () => new Response(JSON.stringify(replies.shift()), { status: 200 })) as typeof fetch;
		const s = streams();
		const p = new TimingPage(fn, s.transport, new FakeTimer(), () => {}, () => '/jobs/42/timing');
		await p.load('42', 'c:3');
		expect(p.streamState).toBe('streaming');
		await p.load('42', 'c1');
		expect(s.signals[0]?.aborted).toBe(true);
		expect(s.requests).toHaveLength(1);
		expect(p.log).toBe('x');
		expect(p.streamState).toBe('idle');
	});

	test('timing_page_interrupted_unauthenticated_goes_to_login', async () => {
		const { p, s, went } = page(live);
		await p.load('42', 'c:3');
		s.push[0]?.({ kind: 'refused', code: 'unauthenticated' });
		await flush();
		expect(p.streamState).toBe('interrupted');
		expect(went).toEqual(['/login?next=%2Fjobs%2F42%2Ftiming%3Ftask%3Dc%3A3']);
	});

	test('timing_page_load_401_navigates_and_503_sets_error', async () => {
		const a = page({}, 401);
		await a.p.load('42', undefined);
		expect(a.went).toEqual(['/login?next=%2Fjobs%2F42%2Ftiming%3Ftask%3Dc%3A3']);
		const b = page({}, 503);
		await b.p.load('42', undefined);
		expect(b.p.error).toBe(503);
		expect(b.s.requests).toEqual([]);
	});

	test('timing_page_load_clears_error_and_timing_at_start', async () => {
		const replies = [new Response('{}', { status: 503 }), new Response(JSON.stringify(body()), { status: 200 })];
		const fn = ((_: RequestInfo | URL, init?: RequestInit) => {
			const r = replies.shift();
			return r === undefined ? new Promise<Response>((_res, rej) => init?.signal?.addEventListener('abort', () => rej(new DOMException('aborted', 'AbortError')))) : Promise.resolve(r);
		}) as typeof fetch;
		const s = streams();
		const p = new TimingPage(fn, s.transport, new FakeTimer(), () => {}, () => '/jobs/42/timing');
		await p.load('42', undefined);
		expect(p.error).toBe(503);
		void p.load('43', undefined);
		expect(p.error).toBeUndefined();
		await flush();
		expect(p.timing?.jobId).toBe('42');
		void p.load('44', undefined);
		expect(p.timing).toBeUndefined();
		p.dispose();
	});

	test('timing_page_flushes_decoder_when_stream_ends', async () => {
		const { p, s } = page(live);
		await p.load('42', 'c:3');
		const euro = enc('€');
		s.push[0]?.({ kind: 'chunk', seq: 0, bytes: euro.slice(0, 1), status: ShellStatus.RUNNING });
		await flush();
		s.push[0]?.({ kind: 'chunk', seq: 1, bytes: euro.slice(1), status: ShellStatus.RUNNING });
		await flush();
		expect(p.log).toBe('€');
		s.push[0]?.({ kind: 'chunk', seq: 2, bytes: euro.slice(0, 2), status: ShellStatus.DONE });
		s.push[0]?.(null);
		await flush();
		expect(p.streamState).toBe('ended');
		expect(p.log).toBe('€\uFFFD');
	});

	test('timing_page_flushes_decoder_when_stream_is_interrupted', async () => {
		const { p, s } = page(live);
		await p.load('42', 'c:3');
		s.push[0]?.({ kind: 'chunk', seq: 0, bytes: new Uint8Array([0x61, 0xe2]), status: ShellStatus.RUNNING });
		await flush();
		expect(p.log).toBe('a');
		s.push[0]?.({ kind: 'refused', code: 'not_found' });
		await flush();
		expect(p.streamState).toBe('interrupted');
		expect(p.log).toBe('a\uFFFD');
	});
});

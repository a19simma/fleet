import { describe, expect, it } from 'vitest';
import { followLog, STREAM_LABELS, type StreamState } from './stream.js';

const enc = new TextEncoder();

function body(chunks: string[], fail: boolean): ReadableStream<Uint8Array> {
	let i = 0;
	return new ReadableStream<Uint8Array>({
		pull(controller) {
			const c = chunks[i++];
			if (c !== undefined) controller.enqueue(enc.encode(c));
			else if (fail) controller.error(new Error('cut'));
			else controller.close();
		}
	});
}

async function run(res: Response | Error, signal = new AbortController().signal) {
	const states: StreamState[] = [];
	const texts: string[] = [];
	const fetchFn = () => (res instanceof Error ? Promise.reject(res) : Promise.resolve(res));
	const final = await followLog(fetchFn, '/x', signal, {
		text: (t) => texts.push(t),
		state: (s) => states.push(s)
	});
	return { final, states, texts };
}

describe('followLog', () => {
	it('streams text and ends', async () => {
		const out = await run(new Response(body(['a', 'b'], false)));
		expect(out.texts).toEqual(['a', 'ab']);
		expect(out.states).toEqual(['streaming', 'ended']);
		expect(out.final).toBe('ended');
	});

	it('reports an interruption when the body errors mid-stream', async () => {
		const out = await run(new Response(body(['a'], true)));
		expect(out.texts).toEqual(['a']);
		expect(out.states).toEqual(['streaming', 'interrupted']);
	});

	it('reports an interruption on a non-ok status', async () => {
		const out = await run(new Response('nope', { status: 503 }));
		expect(out.states).toEqual(['interrupted']);
		expect(out.texts).toEqual([]);
	});

	it('reports an interruption when fetch fails', async () => {
		expect((await run(new Error('net'))).states).toEqual(['interrupted']);
	});

	it('stays silent after an abort', async () => {
		const ac = new AbortController();
		ac.abort();
		const out = await run(new Error('aborted'), ac.signal);
		expect(out.states).toEqual([]);
		expect(out.final).toBe('idle');
	});

	it('labels every state', () => {
		expect(STREAM_LABELS).toEqual({ idle: '', streaming: 'Streaming', ended: 'Ended', interrupted: 'Interrupted' });
	});
});

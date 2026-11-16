/** Where the live log stream of the selected task stands. */
export type StreamState = 'idle' | 'streaming' | 'ended' | 'interrupted';

/** Words announced for each {@link StreamState}. */
export const STREAM_LABELS: Readonly<Record<StreamState, string>> = {
	idle: '',
	streaming: 'Streaming',
	ended: 'Ended',
	interrupted: 'Interrupted'
};

/** Callbacks {@link followLog} reports through. */
export interface LogSink {
	text(all: string): void;
	state(s: StreamState): void;
}

/**
 * Reads the plain-text log at `src` until it ends, passing the text so far to
 * `sink` after each chunk. A non-ok reply, a failed fetch or a broken body is
 * `interrupted`; after `signal` aborts nothing more is reported.
 */
export async function followLog(
	fetchFn: (src: string, init: RequestInit) => Promise<Response>,
	src: string,
	signal: AbortSignal,
	sink: LogSink
): Promise<StreamState> {
	const settle = (s: StreamState): StreamState => {
		if (signal.aborted) return 'idle';
		sink.state(s);
		return s;
	};
	try {
		const res = await fetchFn(src, { signal });
		if (!res.ok || res.body === null) return settle('interrupted');
		settle('streaming');
		const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
		let all = '';
		for (let next = await reader.read(); !next.done; next = await reader.read()) {
			all += next.value;
			sink.text(all);
		}
		return settle('ended');
	} catch {
		return settle('interrupted');
	}
}

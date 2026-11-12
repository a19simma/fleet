/** Most entries a job page renders. */
export const MAX_ENTRIES = 2000;
/** Most transcript text a job page renders, in UTF-16 code units. */
export const MAX_TEXT = 256 * 1024;

const TITLE_CHARS = 160;
const BODY_CHARS = 16 * 1024;

/** One labelled stat of the final Result entry. */
export interface Stat {
	readonly label: string;
	readonly value: string;
}

/** One rendered transcript entry. */
export interface Entry {
	readonly id: string;
	readonly kind: 'System' | 'Thinking' | 'Assistant' | 'User' | 'Tool' | 'Result' | 'Meta' | 'Raw';
	readonly title: string;
	readonly body: string;
	readonly muted: boolean;
	readonly open: boolean;
	result: 'ok' | 'failed' | undefined;
	output: string | undefined;
	readonly stats: readonly Stat[] | undefined;
}

/** A bounded view of a job transcript. */
export interface TranscriptView {
	readonly entries: Entry[];
	readonly raw: string;
	readonly cut: boolean;
	readonly cutText: string;
	readonly failureId: string | undefined;
}

type Json = Record<string, unknown>;

function isObject(v: unknown): v is Json {
	return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function str(v: unknown): string {
	return typeof v === 'string' ? v : '';
}

function clip(s: string, n: number): string {
	return s.length > n ? `${s.slice(0, n)}…` : s;
}

function firstLine(s: string): string {
	return clip(s.split('\n', 1)[0] ?? '', TITLE_CHARS);
}

function resultText(content: unknown): string {
	if (typeof content === 'string') return content;
	if (!Array.isArray(content)) return '';
	return content
		.filter(isObject)
		.map((b) => str(b['text']))
		.join('\n');
}

function toolSummary(input: unknown): string {
	if (!isObject(input)) return '';
	for (const key of ['command', 'file_path', 'path', 'pattern', 'url', 'description']) {
		const v = str(input[key]);
		if (v !== '') return firstLine(v);
	}
	return '';
}

function seconds(ms: unknown): string | undefined {
	return typeof ms === 'number' ? `${Math.round(ms / 1000)}s` : undefined;
}

function resultStats(o: Json): Stat[] {
	const out: Stat[] = [];
	if (typeof o['num_turns'] === 'number') out.push({ label: 'Turns', value: String(o['num_turns']) });
	const d = seconds(o['duration_ms']);
	if (d !== undefined) out.push({ label: 'Duration', value: d });
	if (typeof o['total_cost_usd'] === 'number') out.push({ label: 'Cost', value: `$${o['total_cost_usd'].toFixed(2)}` });
	return out;
}

/**
 * Turns stored stream-json lines into rendered entries.
 *
 * Pairs each `tool_use` with its `tool_result`, keeps lines it cannot read as
 * Raw or Meta entries, and stops at {@link MAX_ENTRIES} or {@link MAX_TEXT}.
 */
export function buildTranscript(lines: readonly string[]): TranscriptView {
	const entries: Entry[] = [];
	const tools = new Map<string, Entry>();
	let text = 0;
	const rawParts: string[] = [];
	let dropped = 0;

	const push = (e: Omit<Entry, 'id' | 'result' | 'output' | 'stats'> & Partial<Pick<Entry, 'stats'>>): Entry | undefined => {
		if (entries.length >= MAX_ENTRIES) {
			dropped++;
			return undefined;
		}
		const entry: Entry = { id: `e-${entries.length}`, result: undefined, output: undefined, stats: undefined, ...e };
		entries.push(entry);
		return entry;
	};

	for (const line of lines) {
		if (dropped > 0 || text + line.length > MAX_TEXT || entries.length >= MAX_ENTRIES) {
			dropped++;
			continue;
		}
		text += line.length + 1;
		rawParts.push(line);
		let parsed: unknown;
		try {
			parsed = JSON.parse(line);
		} catch {
			push({ kind: 'Raw', title: firstLine(line), body: clip(line, BODY_CHARS), muted: true, open: false });
			continue;
		}
		if (!isObject(parsed)) {
			push({ kind: 'Meta', title: firstLine(line), body: clip(line, BODY_CHARS), muted: true, open: false });
			continue;
		}
		const type = str(parsed['type']);
		const message = isObject(parsed['message']) ? parsed['message'] : undefined;
		const content = message?.['content'];
		if (type === 'system') {
			push({ kind: 'System', title: str(parsed['subtype']) || 'system', body: clip(line, BODY_CHARS), muted: true, open: false });
		} else if (type === 'result') {
			push({
				kind: 'Result',
				title: str(parsed['subtype']) || 'result',
				body: clip(str(parsed['result']), BODY_CHARS),
				muted: false,
				open: true,
				stats: resultStats(parsed)
			});
		} else if (type === 'assistant' && Array.isArray(content)) {
			for (const block of content.filter(isObject)) {
				const kind = str(block['type']);
				if (kind === 'thinking') {
					const t = str(block['thinking']);
					push({ kind: 'Thinking', title: firstLine(t), body: clip(t, BODY_CHARS), muted: true, open: false });
				} else if (kind === 'text') {
					const t = str(block['text']);
					push({ kind: 'Assistant', title: firstLine(t), body: clip(t, BODY_CHARS), muted: false, open: false });
				} else if (kind === 'tool_use') {
					const name = clip(str(block['name']) || 'tool', 64);
					const summary = toolSummary(block['input']);
					const entry = push({
						kind: 'Tool',
						title: summary === '' ? name : `${name}: ${summary}`,
						body: clip(JSON.stringify(block['input'] ?? null, null, 2), BODY_CHARS),
						muted: false,
						open: false
					});
					const id = str(block['id']);
					if (entry !== undefined && id !== '') tools.set(id, entry);
				}
			}
		} else if (type === 'user' && Array.isArray(content)) {
			for (const block of content.filter(isObject)) {
				if (str(block['type']) !== 'tool_result') continue;
				const tool = tools.get(str(block['tool_use_id']));
				if (tool === undefined) continue;
				tool.result = block['is_error'] === true ? 'failed' : 'ok';
				tool.output = clip(resultText(block['content']), BODY_CHARS);
			}
		} else if (type === 'user' && typeof content === 'string') {
			push({ kind: 'User', title: firstLine(content), body: clip(content, BODY_CHARS), muted: false, open: false });
		} else {
			push({ kind: 'Meta', title: type || 'meta', body: clip(line, BODY_CHARS), muted: true, open: false });
		}
	}
	const raw = rawParts.join('\n');
	const noun = dropped === 1 ? 'entry' : 'entries';
	return {
		entries,
		raw,
		cut: dropped > 0,
		cutText: dropped > 0 ? `Transcript cut: at least ${dropped} ${noun} not shown.` : '',
		failureId: entries.find((e) => e.result === 'failed')?.id
	};
}

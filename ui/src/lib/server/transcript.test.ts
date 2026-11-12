import { describe, expect, it } from 'vitest';
import { MAX_ENTRIES, MAX_TEXT, buildTranscript } from './transcript.js';

const line = (v: unknown) => JSON.stringify(v);

describe('buildTranscript', () => {
	it('pairs tool calls with results and marks the first failure', () => {
		const t = buildTranscript([
			line({ type: 'system', subtype: 'init' }),
			line({
				type: 'assistant',
				message: {
					content: [
						{ type: 'thinking', thinking: 'hmm' },
						{ type: 'text', text: 'Running tests' },
						{ type: 'tool_use', id: 't1', name: 'Bash', input: { command: 'cargo test' } },
						{ type: 'tool_use', id: 't2', name: 'Read', input: { file_path: 'a.rs' } }
					]
				}
			}),
			line({
				type: 'user',
				message: {
					content: [
						{ type: 'tool_result', tool_use_id: 't1', is_error: true, content: 'exit 101' },
						{ type: 'tool_result', tool_use_id: 't2', content: [{ type: 'text', text: 'fn main' }] }
					]
				}
			}),
			line({ type: 'result', subtype: 'success', num_turns: 3, duration_ms: 4000, total_cost_usd: 0.25 }),
			'not json'
		]);
		expect(t.entries.map((e) => [e.kind, e.title, e.result, e.muted, e.open])).toEqual([
			['System', 'init', undefined, true, false],
			['Thinking', 'hmm', undefined, true, false],
			['Assistant', 'Running tests', undefined, false, false],
			['Tool', 'Bash: cargo test', 'failed', false, false],
			['Tool', 'Read: a.rs', 'ok', false, false],
			['Result', 'success', undefined, false, true],
			['Raw', 'not json', undefined, true, false]
		]);
		expect(t.entries[3]?.output).toBe('exit 101');
		expect(t.entries[4]?.output).toBe('fn main');
		expect(t.entries[5]?.stats).toEqual([
			{ label: 'Turns', value: '3' },
			{ label: 'Duration', value: '4s' },
			{ label: 'Cost', value: '$0.25' }
		]);
		expect(t.failureId).toBe(t.entries[3]?.id);
		expect(t.cut).toBe(false);
		expect(t.raw).toContain('not json');
	});

	it('has no failure anchor when no tool failed', () => {
		expect(buildTranscript([line({ type: 'result', subtype: 'success' })]).failureId).toBeUndefined();
	});

	it('cuts at the entry cap and says so', () => {
		const t = buildTranscript(Array.from({ length: MAX_ENTRIES + 5 }, (_, i) => `x${i}`));
		expect(t.entries.length).toBe(MAX_ENTRIES);
		expect(t.cut).toBe(true);
		expect(t.cutText).toBe('Transcript cut: at least 5 entries not shown.');
	});

	it('cuts at the text cap', () => {
		const t = buildTranscript(['a'.repeat(MAX_TEXT - 10), 'b'.repeat(20), 'c']);
		expect(t.entries.length).toBe(1);
		expect(t.cut).toBe(true);
		expect(t.raw.length).toBeLessThanOrEqual(MAX_TEXT);
	});

	it('keeps an unparseable but JSON value as meta', () => {
		const t = buildTranscript([line({ type: 'weird' }), line([1, 2]), line(null)]);
		expect(t.entries.map((e) => e.kind)).toEqual(['Meta', 'Meta', 'Meta']);
	});
});

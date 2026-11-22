import { describe, expect, it } from 'vitest';
import { GENERIC_TEXT, parseSummary, targetUrl, textFor } from './notify.js';

describe('notify', () => {
	it('shows generic text when the summary is missing or empty', () => {
		expect(textFor(undefined)).toEqual(GENERIC_TEXT);
		expect(textFor({ count: 0 })).toEqual(GENERIC_TEXT);
	});

	it('names the one waiting decision, or counts several', () => {
		expect(textFor({ count: 1, id: 'a', title: 'Pick a theme' }).body).toBe('Pick a theme');
		expect(textFor({ count: 3 }).title).toBe('Fleet: 3 decisions waiting');
	});

	it('parses once and refuses malformed bodies', () => {
		expect(parseSummary({ count: 2, id: 'a-1', title: 't' })).toEqual({ count: 2, id: 'a-1', title: 't' });
		expect(parseSummary({ count: -1 })).toBeUndefined();
		expect(parseSummary('x')).toBeUndefined();
		expect(parseSummary({ count: 1, id: '../x' })).toEqual({ count: 1 });
	});

	it('opens the single ask or the stack', () => {
		expect(targetUrl({ count: 1, id: 'a' })).toBe('/decisions/review?focus=a');
		expect(targetUrl({ count: 4 })).toBe('/decisions/review');
		expect(targetUrl(undefined)).toBe('/decisions/review');
	});
});

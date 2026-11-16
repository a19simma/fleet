import { describe, expect, it } from 'vitest';
import { PAGE_MESSAGES, pageMessage } from './page-messages.js';

describe('pageMessage', () => {
	it.each([
		[403, PAGE_MESSAGES[403]],
		[404, PAGE_MESSAGES[404]],
		[503, PAGE_MESSAGES[503]],
		[500, PAGE_MESSAGES[500]],
		[418, PAGE_MESSAGES[500]]
	])('%i -> %s', (status, message) => {
		expect(pageMessage(status)).toBe(message);
	});
});

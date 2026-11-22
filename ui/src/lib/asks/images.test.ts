import { describe, expect, it } from 'vitest';
import { imageLayout, imageSrc, isImageChoice } from './images.js';
import type { DecisionAsk } from './types.js';

const img = { hash: 'a'.repeat(64), alt: 'x', width: 1, height: 1 };
const opt = (k: string, image = true) => ({ key: k, label: k, detail: '', consequence: '', ...(image ? { image: img } : {}) });
const ask = (opts: ReturnType<typeof opt>[]): DecisionAsk =>
	({ spec: { key: 'q', question: '', why: '', options: opts } }) as unknown as DecisionAsk;

describe('images', () => {
	it('picks the layout by option count', () => {
		expect([2, 3, 4, 6].map(imageLayout)).toEqual(['stacked', 'stacked', 'grid', 'grid']);
	});

	it('is an image choice only when every option has an image', () => {
		expect(isImageChoice(ask([opt('a'), opt('b')]))).toBe(true);
		expect(isImageChoice(ask([opt('a'), opt('b', false)]))).toBe(false);
	});

	it('builds the same-origin image path', () => {
		expect(imageSrc('p 1', 2, img)).toBe(`/asks/p%201/v/2/img/${'a'.repeat(64)}`);
	});
});

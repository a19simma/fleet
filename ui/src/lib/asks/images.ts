import type { DecisionAsk, ImageRef } from './types.js';

/** Whether every option of `ask` carries an image and the count fits the image layouts (2 to 6). */
export function isImageChoice(ask: DecisionAsk): boolean {
	const n = ask.spec.options.length;
	return n >= 2 && n <= 6 && ask.spec.options.every((o) => o.image !== undefined);
}

/** The layout for `count` image options: stacked radios for 2 and 3, the grid with shortlist for 4 to 6. */
export function imageLayout(count: number): 'stacked' | 'grid' {
	return count <= 3 ? 'stacked' : 'grid';
}

/** The same-origin URL of an image of ask `id` at `version`. */
export function imageSrc(id: string, version: number, image: ImageRef): string {
	return `/asks/${encodeURIComponent(id)}/v/${version}/img/${image.hash}`;
}

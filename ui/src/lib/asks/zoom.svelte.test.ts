import { describe, expect, it } from 'vitest';
import { clampPan, ZoomState } from './zoom.svelte.js';

describe('zoom', () => {
	it('keeps the pan inside the scaled image', () => {
		expect(clampPan(50, 300, 2)).toBe(0);
		expect(clampPan(-900, 300, 2)).toBe(-300);
		expect(clampPan(10, 300, 1)).toBe(0);
	});

	it('zooms about a point, clamps the scale and resets to fit', () => {
		const z = new ZoomState();
		z.zoomTo(2, 150, 100, 300, 200);
		expect(z.scale).toBe(2);
		expect(z.x).toBe(-150);
		expect(z.zoomed).toBe(true);
		z.zoomTo(99, 0, 0, 300, 200);
		expect(z.scale).toBe(4);
		z.reset();
		expect([z.scale, z.x, z.y, z.zoomed]).toEqual([1, 0, 0, false]);
	});

	it('copies a transform for relinking', () => {
		const a = new ZoomState();
		const b = new ZoomState();
		a.zoomTo(3, 0, 0, 300, 200);
		b.copy(a);
		expect(b.scale).toBe(3);
	});
});

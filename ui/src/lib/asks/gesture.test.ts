import { describe, expect, it } from 'vitest';
import { classifyRelease, lockAxis, overlayFor } from './gesture.js';

describe('gesture', () => {
	it('locks nothing under 10px and an axis after', () => {
		expect(lockAxis(9, 3)).toBe('none');
		expect(lockAxis(12, 3)).toBe('x');
		expect(lockAxis(3, -12)).toBe('y');
	});

	it('commits at 35% of the width and springs back under it', () => {
		expect(classifyRelease(137, 0, 800, 390)).toBe('right');
		expect(classifyRelease(-137, 0, 800, 390)).toBe('left');
		expect(classifyRelease(100, 0, 800, 390)).toBe('none');
	});

	it('commits a fast flick only past 40px', () => {
		expect(classifyRelease(60, 0, 50, 390)).toBe('right');
		expect(classifyRelease(30, 0, 5, 390)).toBe('none');
	});

	it('commits vertical drags at 80px', () => {
		expect(classifyRelease(0, -80, 400, 390)).toBe('up');
		expect(classifyRelease(0, 80, 400, 390)).toBe('down');
		expect(classifyRelease(0, 79, 400, 390)).toBe('none');
	});

	it('commits nothing while zoomed', () => {
		expect(classifyRelease(300, 0, 100, 390, true)).toBe('none');
	});

	it('shows an overlay from 20px', () => {
		expect(overlayFor(19, 0)).toBe('none');
		expect(overlayFor(20, 2)).toBe('right');
		expect(overlayFor(-25, 0)).toBe('left');
	});
});

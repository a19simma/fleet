/** Smallest and largest zoom scale. */
export const MIN_SCALE = 1;
/** Largest zoom scale. */
export const MAX_SCALE = 4;

/** Clamps `v` into `[lo, hi]`. */
export function clamp(v: number, lo: number, hi: number): number {
	return Math.min(hi, Math.max(lo, v));
}

/**
 * Clamps a pan offset so the scaled layer always covers the surface.
 *
 * `size` is the surface width or height; at scale 1 the only valid offset is 0.
 */
export function clampPan(offset: number, size: number, scale: number): number {
	return clamp(offset, size - size * scale, 0);
}

/** One zoom transform: a scale and a pan in surface pixels. */
export class ZoomState {
	scale = $state(1);
	x = $state(0);
	y = $state(0);

	/** Whether the image is zoomed in, which stops card swipes. */
	get zoomed(): boolean {
		return this.scale > 1;
	}

	/** Sets the scale about the surface point (`cx`, `cy`) and keeps the pan inside the image. */
	zoomTo(next: number, cx: number, cy: number, w: number, h: number): void {
		const s = clamp(next, MIN_SCALE, MAX_SCALE);
		const k = s / this.scale;
		this.x = clampPan(cx - (cx - this.x) * k, w, s);
		this.y = clampPan(cy - (cy - this.y) * k, h, s);
		this.scale = s;
	}

	/** Pans by a pixel delta. */
	pan(dx: number, dy: number, w: number, h: number): void {
		this.x = clampPan(this.x + dx, w, this.scale);
		this.y = clampPan(this.y + dy, h, this.scale);
	}

	/** Back to the fitted view. */
	reset(): void {
		this.scale = 1;
		this.x = 0;
		this.y = 0;
	}

	/** Copies another transform, used when Link is switched back on. */
	copy(other: ZoomState): void {
		this.scale = other.scale;
		this.x = other.x;
		this.y = other.y;
	}
}

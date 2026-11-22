/** Pixels of travel before a drag locks to an axis. */
export const AXIS_LOCK_PX = 10;

/** Pixels of travel before the overlay shows. */
export const OVERLAY_PX = 20;

/** Share of the card width a horizontal drag commits at. */
export const COMMIT_WIDTH_SHARE = 0.35;

/** Pixels per millisecond a horizontal fling commits above. */
export const COMMIT_VELOCITY = 0.5;

/** Least horizontal distance a fast flick must cover to commit, in px. */
export const MIN_FLICK_PX = 40;

/** Pixels a vertical drag commits at. */
export const VERTICAL_COMMIT_PX = 80;

/** What a finished drag does. */
export type Commit = 'right' | 'left' | 'up' | 'down' | 'none';

/** The axis a drag locked to. */
export type Axis = 'x' | 'y' | 'none';

/** The axis of a drag at offset `(dx, dy)`: none until it passes {@link AXIS_LOCK_PX}. */
export function lockAxis(dx: number, dy: number): Axis {
	if (Math.max(Math.abs(dx), Math.abs(dy)) < AXIS_LOCK_PX) return 'none';
	return Math.abs(dx) >= Math.abs(dy) ? 'x' : 'y';
}

/** What a drag that ended at `(dx, dy)` after `ms` commits, on a card `width` wide. Zoomed cards commit nothing (U12). */
export function classifyRelease(dx: number, dy: number, ms: number, width: number, zoomed = false): Commit {
	if (zoomed) return 'none';
	const axis = lockAxis(dx, dy);
	if (axis === 'x') {
		const speed = ms > 0 ? Math.abs(dx) / ms : 0;
		if (Math.abs(dx) >= width * COMMIT_WIDTH_SHARE || (speed > COMMIT_VELOCITY && Math.abs(dx) >= MIN_FLICK_PX))
			return dx > 0 ? 'right' : 'left';
		return 'none';
	}
	if (axis === 'y' && Math.abs(dy) >= VERTICAL_COMMIT_PX) return dy < 0 ? 'up' : 'down';
	return 'none';
}

/** The overlay a drag shows at offset `(dx, dy)`, once past {@link OVERLAY_PX}. */
export function overlayFor(dx: number, dy: number): Commit {
	const axis = lockAxis(dx, dy);
	if (axis === 'x' && Math.abs(dx) >= OVERLAY_PX) return dx > 0 ? 'right' : 'left';
	if (axis === 'y' && Math.abs(dy) >= OVERLAY_PX) return dy < 0 ? 'up' : 'down';
	return 'none';
}

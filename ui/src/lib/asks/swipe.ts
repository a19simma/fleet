import { classifyRelease, lockAxis, overlayFor, type Axis, type Commit } from './gesture.js';

/** Options of the {@link swipe} action. */
export interface SwipeOptions {
	readonly axes: 'x' | 'both';
	readonly disabled?: boolean;
	readonly target?: () => HTMLElement | undefined;
	readonly zoomed?: () => boolean;
	readonly onOverlay: (overlay: Commit) => void;
	readonly onCommit: (commit: Commit) => void;
}

function reduced(): boolean {
	return typeof matchMedia === 'function' && matchMedia('(prefers-reduced-motion: reduce)').matches;
}

/**
 * Pointer Events drag with an axis lock and commit thresholds.
 *
 * Offsets go to `--dx` and `--dy` through the CSSOM, which the strict CSP allows. The node needs `touch-action: pan-y`
 * (or `none` for a vertical handle) so the browser keeps native scroll.
 */
export function swipe(node: HTMLElement, initial: SwipeOptions): { update(next: SwipeOptions): void; destroy(): void } {
	let options = initial;
	let start: { x: number; y: number; t: number; id: number } | undefined;
	let axis: Axis = 'none';

	const moved = (): HTMLElement => options.target?.() ?? node;

	const reset = (): void => {
		moved().style.removeProperty('--dx');
		moved().style.removeProperty('--dy');
		options.onOverlay('none');
		start = undefined;
		axis = 'none';
	};

	const down = (e: PointerEvent): void => {
		if (options.disabled === true || !e.isPrimary || e.button > 0) return;
		start = { x: e.clientX, y: e.clientY, t: e.timeStamp, id: e.pointerId };
		axis = 'none';
	};

	const move = (e: PointerEvent): void => {
		if (start === undefined || e.pointerId !== start.id) return;
		const dx = e.clientX - start.x;
		const dy = e.clientY - start.y;
		if (axis === 'none') {
			axis = lockAxis(dx, dy);
			if (axis === 'y' && options.axes === 'x') {
				start = undefined;
				return;
			}
			if (axis !== 'none') node.setPointerCapture(e.pointerId);
		}
		if (axis === 'none') return;
		const zoomed = options.zoomed?.() === true;
		if (zoomed) return;
		moved().classList.remove('swipe-settle');
		moved().style.setProperty('--dx', axis === 'x' ? `${dx}px` : '0px');
		moved().style.setProperty('--dy', axis === 'y' ? `${dy}px` : '0px');
		options.onOverlay(overlayFor(dx, dy));
	};

	const up = (e: PointerEvent): void => {
		if (start === undefined || e.pointerId !== start.id) return;
		const dx = e.clientX - start.x;
		const dy = e.clientY - start.y;
		const commit = classifyRelease(dx, dy, e.timeStamp - start.t, node.getBoundingClientRect().width, options.zoomed?.() === true);
		if (!reduced()) moved().classList.add('swipe-settle');
		reset();
		if (commit !== 'none') {
			if (!reduced()) navigator.vibrate?.(10);
			options.onCommit(commit);
		}
	};

	const cancel = (): void => {
		if (start !== undefined) reset();
	};

	node.addEventListener('pointerdown', down);
	node.addEventListener('pointermove', move);
	node.addEventListener('pointerup', up);
	node.addEventListener('pointercancel', cancel);
	return {
		update(next) {
			options = next;
		},
		destroy() {
			node.removeEventListener('pointerdown', down);
			node.removeEventListener('pointermove', move);
			node.removeEventListener('pointerup', up);
			node.removeEventListener('pointercancel', cancel);
		}
	};
}

/** Sets a CSS custom property on the node from script, so no inline style attribute is needed. */
export function cssVar(node: HTMLElement, init: Record<string, string>): { update(next: Record<string, string>): void } {
	const apply = (vars: Record<string, string>): void => {
		for (const [k, v] of Object.entries(vars)) node.style.setProperty(k, v);
	};
	apply(init);
	return { update: apply };
}

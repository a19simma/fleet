const MAX_DATE_MS = 8.64e15;

function validMs(ms: number): boolean {
	return Number.isFinite(ms) && Math.abs(ms) <= MAX_DATE_MS;
}

/** ISO 8601 UTC text for epoch milliseconds, or `undefined` when `ms` is not finite or outside the Date range. */
export function absolute(ms: number): string | undefined {
	return validMs(ms) ? new Date(ms).toISOString() : undefined;
}

/** Short age for a count of seconds: `42s ago`, `5m ago`, `3h ago`, `2d ago`. */
export function ago(seconds: number): string {
	const s = Math.max(0, Math.floor(seconds));
	if (s < 60) return `${s}s ago`;
	if (s < 3600) return `${Math.floor(s / 60)}m ago`;
	if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
	return `${Math.floor(s / 86400)}d ago`;
}

/**
 * Age of `ms` relative to `nowMs`.
 *
 * `nowMs` comes from the server response so SSR and hydration render the same text.
 * Returns `undefined` when either value is not finite or outside the Date range.
 */
export function relative(ms: number, nowMs: number): string | undefined {
	return validMs(ms) && validMs(nowMs) ? ago((nowMs - ms) / 1000) : undefined;
}

/** Duration in seconds as `42s`, `3m 05s` or `1h 02m`. */
export function duration(seconds: number): string {
	const s = Math.max(0, Math.floor(seconds));
	const pad = (n: number) => String(n).padStart(2, '0');
	if (s < 60) return `${s}s`;
	if (s < 3600) return `${Math.floor(s / 60)}m ${pad(s % 60)}s`;
	return `${Math.floor(s / 3600)}h ${pad(Math.floor((s % 3600) / 60))}m`;
}

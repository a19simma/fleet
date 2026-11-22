/** Deadline text relative to `nowMs`: `in 12m`, `in 2h`, or `expired`. */
export function deadline(expiresAtMs: number, nowMs: number): string {
	const s = Math.floor((expiresAtMs - nowMs) / 1000);
	if (s <= 0) return 'expired';
	if (s < 60) return `in ${s}s`;
	if (s < 3600) return `in ${Math.floor(s / 60)}m`;
	return `in ${Math.floor(s / 3600)}h`;
}

/** Whether a deadline is within five minutes and so shows in the warning tone. */
export function deadlineUrgent(expiresAtMs: number, nowMs: number): boolean {
	const left = expiresAtMs - nowMs;
	return left > 0 && left <= 5 * 60 * 1000;
}

/** The letter of the option at `index`: A to E. */
export function letter(index: number): string {
	return String.fromCharCode(65 + index);
}

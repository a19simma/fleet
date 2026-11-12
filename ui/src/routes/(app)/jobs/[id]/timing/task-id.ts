/** Longest shell command id the server accepts. */
export const MAX_TASK_ID = 64;

/** Returns `raw` when it is a valid shell command id: 1 to 64 of `[A-Za-z0-9_.:-]`. */
export function parseTaskId(raw: string | null): string | undefined {
	if (raw === null || raw.length === 0 || raw.length > MAX_TASK_ID) return undefined;
	return /^[A-Za-z0-9_.:-]+$/.test(raw) ? raw : undefined;
}

/** One labelled figure shown in a stats strip. */
export interface Stat {
	readonly label: string;
	readonly value: string;
}

/** Whole seconds from milliseconds, as `12s`. */
export function seconds(ms: number | bigint): string {
	return `${Math.round(Number(ms) / 1000)}s`;
}

/** US dollars to two places, as `$1.25`. */
export function usd(amount: number): string {
	return `$${amount.toFixed(2)}`;
}

/** The pairs whose value is present, in order, as {@link Stat}s. */
export function stats(pairs: readonly (readonly [string, string | undefined])[]): Stat[] {
	return pairs.flatMap(([label, value]) => (value === undefined ? [] : [{ label, value }]));
}

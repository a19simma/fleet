import { HOSTILE_RANGES } from './hostile-ranges.js';

/** True for the ADR-0063 joiners ZWNJ, ZWJ, LRM and RLM, which reject paths accept. */
function isJoiner(cp: number): boolean {
	return cp >= 0x200c && cp <= 0x200f;
}

/** True when `cp` is in the ADR-0063 hostile set: `Cc` or a member of {@link HOSTILE_RANGES}. */
function isHostile(cp: number): boolean {
	if (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)) return true;
	let lo = 0;
	let hi = HOSTILE_RANGES.length - 1;
	while (lo <= hi) {
		const mid = (lo + hi) >> 1;
		const [start, end] = HOSTILE_RANGES[mid] ?? [0, -1];
		if (cp < start) hi = mid - 1;
		else if (cp > end) lo = mid + 1;
		else return true;
	}
	return false;
}

/**
 * True when `s` holds no ADR-0063 hostile character, with the joiners `U+200C..=U+200F` allowed.
 *
 * Matches `fleet_core::text::is_hostile_allowing_joiners`, the rule reject paths use.
 */
export function isPlainText(s: string): boolean {
	for (const ch of s) {
		const cp = ch.codePointAt(0) ?? 0;
		if (isHostile(cp) && !isJoiner(cp)) return false;
	}
	return true;
}

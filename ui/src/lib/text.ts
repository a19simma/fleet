/** True when `s` holds no C0 or C1 control character and no Unicode line or paragraph separator. */
export function isPlainText(s: string): boolean {
	for (const ch of s) {
		const cp = ch.codePointAt(0) ?? 0;
		if (cp < 0x20 || (cp >= 0x7f && cp <= 0x9f) || cp === 0x2028 || cp === 0x2029) return false;
	}
	return true;
}

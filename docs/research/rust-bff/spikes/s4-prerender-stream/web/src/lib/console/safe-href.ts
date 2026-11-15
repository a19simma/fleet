import { isPlainText } from './text.js';

/**
 * The href when it is a same-origin path (`/x`, not `//x` or `/\x`), else undefined.
 *
 * Refuses whitespace and any ADR-0063 hostile character, C1 controls and bidi overrides included.
 */
export function localHref(href: string): string | undefined {
	if (!href.startsWith('/') || href.startsWith('//') || href.startsWith('/\\')) return undefined;
	if (!isPlainText(href) || /\s/u.test(href)) return undefined;
	for (const ch of href) {
		const c = ch.codePointAt(0) ?? 0;
		if (c >= 0x200c && c <= 0x200f) return undefined;
	}
	return href;
}

/** True when `url` is an absolute `https:` URL with no userinfo, so the shown host is the real host. */
export function isHttpsUrl(url: string): boolean {
	const parsed = URL.parse(url);
	return parsed !== null && parsed.protocol === 'https:' && parsed.username === '' && parsed.password === '';
}

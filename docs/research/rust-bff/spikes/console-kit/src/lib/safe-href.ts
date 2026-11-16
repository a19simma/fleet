import { isPlainText } from './text.js';

/** A same-origin link: `href` goes through {@link localHref}, `reload` forces a full page load. */
export interface LocalLink {
	readonly href: string;
	readonly label: string;
	readonly reload?: boolean;
}

/**
 * The href when it is a same-origin path (`/x`, not `//x` or `/\x`), else undefined.
 *
 * Refuses every character {@link isPlainText} refuses. Beyond that, refuses whitespace (`\s`) and the
 * joiners U+200C to U+200F (ZWNJ, ZWJ, LRM, RLM), which isPlainText allows: the stricter caller list
 * that ADR-0063 item 4 permits.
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

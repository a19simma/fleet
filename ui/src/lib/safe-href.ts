/** The href when it is a same-origin path (`/x`, not `//x` or `/\x`), else undefined. */
export function localHref(href: string): string | undefined {
	if (!href.startsWith('/') || href.startsWith('//') || href.startsWith('/\\')) return undefined;
	for (const ch of href) {
		const c = ch.codePointAt(0) ?? 0;
		if (c <= 0x20 || c === 0x7f || /\s/u.test(ch)) return undefined;
	}
	return href;
}

/** True when `url` is an absolute `https:` URL a link may point at. */
export function isHttpsUrl(url: string): boolean {
	return URL.canParse(url) && new URL(url).protocol === 'https:';
}

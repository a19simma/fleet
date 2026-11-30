import { MAX_NAME, MAX_ROUTE } from './limits.js';

const REDACTED = '[redacted]';

const SECRET_SHAPES: readonly RegExp[] = [
	/\bBearer\s+[A-Za-z0-9._~+/=-]+/gi,
	/\beyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*/g,
	/\b(?:session|token|csrf|secret|password|passwd|key|auth|cookie)[\w-]*\s*[=:]\s*[^\s&;,]+/gi,
	/[A-Za-z0-9+/_=-]{20,}/g,
	/\b[\w.+-]+@[\w-]+(?:\.[\w-]+)+\b/g
];

const URLS = /\b[a-z][a-z0-9+.-]*:\/\/[^\s"'<>]*/gi;

function isControl(code: number): boolean {
	return code <= 0x1f || (code >= 0x7f && code <= 0x9f) || code === 0x2028 || code === 0x2029;
}

function stripControl(value: string): string {
	let out = '';
	let gap = false;
	for (const ch of value) {
		if (isControl(ch.codePointAt(0) ?? 0)) {
			gap = true;
			continue;
		}
		out += gap && out !== '' ? ` ${ch}` : ch;
		gap = false;
	}
	return out;
}

/**
 * Redacts secret shapes and strips URL queries and fragments, then truncates.
 *
 * Redaction runs before truncation so a secret that straddles the cap never
 * leaves a readable prefix. Control characters become one space.
 */
export function scrubText(value: string, max: number): string {
	let out = stripControl(value);
	out = out.replace(URLS, (url) => url.replace(/[?#].*$/, ''));
	for (const shape of SECRET_SHAPES) out = out.replace(shape, REDACTED);
	const whole = out.toWellFormed();
	return whole.length > max ? whole.slice(0, max).toWellFormed() : whole;
}

const WORD_SEGMENT = /^[a-z][a-z_-]{0,31}$/;

/**
 * The route pattern of a URL path: query and fragment removed, and every
 * segment that is not a plain lowercase word replaced by `:id`.
 */
export function routePattern(path: string): string {
	const bare = path.replace(/[?#].*$/, '');
	const segments = bare.split('/').filter((s) => s !== '');
	const out = segments.map((s) => (WORD_SEGMENT.test(s) ? s : ':id'));
	const joined = `/${out.join('/')}`;
	return joined.length > MAX_ROUTE ? joined.slice(0, MAX_ROUTE) : joined;
}

/** An error class name reduced to word characters and truncated. */
export function errorName(value: string): string {
	const clean = value.replace(/[^\w.$-]/g, '');
	return clean === '' ? 'Error' : clean.slice(0, MAX_NAME);
}

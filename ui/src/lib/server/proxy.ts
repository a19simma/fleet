const HOP_BY_HOP = new Set([
	'connection',
	'keep-alive',
	'proxy-authenticate',
	'proxy-authorization',
	'te',
	'trailer',
	'transfer-encoding',
	'upgrade',
	'host'
]);

const PORTED_EXACT: ReadonlySet<string> = new Set([
	'/',
	'/healthz',
	'/readyz',
	'/login',
	'/boxes',
	'/jobs',
	'/account',
	'/tokens',
	'/decisions',
	'/decisions/review',
	'/telemetry',
	'/manifest.webmanifest',
	'/icon.svg',
	'/service-worker.js'
]);

const PORTED_PATTERNS: readonly RegExp[] = [
	/^\/_app\//,
	/^\/decisions\/[^/]+$/,
	/^\/decisions\/[^/]+\/state$/,
	/^\/asks\/[^/]+\/v\/\d+\/img\/[0-9a-f]{64}$/,
	/^\/jobs\/[^/]+$/,
	/^\/jobs\/[^/]+\/timing$/,
	/^\/jobs\/[^/]+\/timing\/log$/
];

const ALWAYS_PROXIED_PREFIXES: readonly string[] = ['/passkey/', '/jobs/new/'];

const ALWAYS_PROXIED_EXACT: ReadonlySet<string> = new Set(['/static/passkey.js', '/jobs/new']);

const DATA_SUFFIXES: readonly string[] = ['/__data.json', '/__route.js'];

function routePath(pathname: string): string {
	for (const suffix of DATA_SUFFIXES) {
		if (pathname.endsWith(suffix)) return pathname.slice(0, -suffix.length) || '/';
	}
	return pathname;
}

/**
 * True when `pathname` belongs to fleet-server's web router.
 *
 * Passkey ceremonies and job submission always go to Rust. Every path
 * SvelteKit has not ported yet goes there too, so the two apps share one
 * origin during migration. A SvelteKit data request counts as its page.
 */
export function isProxied(pathname: string): boolean {
	const path = routePath(pathname);
	if (ALWAYS_PROXIED_EXACT.has(path)) return true;
	if (ALWAYS_PROXIED_PREFIXES.some((p) => path.startsWith(p))) return true;
	if (PORTED_EXACT.has(path)) return false;
	return !PORTED_PATTERNS.some((p) => p.test(path));
}

/** Longest request path plus query, in bytes, the proxy forwards. */
export const MAX_PROXY_PATH = 4096;

const CLIENT_FORWARDING = ['x-forwarded-for', 'x-forwarded-host', 'x-forwarded-proto', 'forwarded', 'x-real-ip'];

const HOSTILE_PATH = /\/\/|%2f|%5c|%0d|%0a|%00|%c2%85|%e2%80%a8|%e2%80%a9/i;

const BAD_REQUEST = 'Bad request';

/** Fixed body of the 503 the proxy answers when fleet-server is unreachable. */
export const UPSTREAM_DOWN = 'Fleet server is unreachable. Try again.';

/** Per-request facts the proxy forwards in place of the client's own claims. */
export interface ProxyContext {
	/** The public origin from `ORIGIN`. */
	readonly origin: URL;
	/** The peer address from `event.getClientAddress()`. */
	readonly clientAddress: string;
}

/**
 * The upstream URL for `incoming`, or `undefined` when the path could leave
 * `upstream`'s origin or smuggle a header.
 */
function targetUrl(incoming: URL, upstream: URL): URL | undefined {
	const { pathname, search } = incoming;
	if (new TextEncoder().encode(pathname + search).length > MAX_PROXY_PATH) return undefined;
	if (!pathname.startsWith('/') || HOSTILE_PATH.test(pathname)) return undefined;
	const target = new URL(upstream.origin);
	target.pathname = pathname;
	target.search = search;
	return target.origin === upstream.origin ? target : undefined;
}

function connectionNamed(source: Headers): Set<string> {
	const named = new Set(HOP_BY_HOP);
	for (const token of (source.get('connection') ?? '').split(',')) {
		const name = token.trim().toLowerCase();
		if (name !== '') named.add(name);
	}
	return named;
}

function copyHeaders(source: Headers, drop: readonly string[] = []): Headers {
	const skip = connectionNamed(source);
	for (const name of drop) skip.add(name);
	const out = new Headers();
	for (const [name, value] of source) {
		if (!skip.has(name)) out.append(name, value);
	}
	return out;
}

function isHtml(headers: Headers): boolean {
	return (headers.get('content-type') ?? '').toLowerCase().startsWith('text/html');
}

/**
 * Forwards `request` to `upstream` and returns its response.
 *
 * Status, `Location`, every `Set-Cookie` value and the streamed body pass
 * through. Redirects are not followed. Upstream compression is disabled so
 * the body bytes and their headers stay consistent. A path that could leave
 * `upstream`'s origin is 400; an unreachable upstream is 503. The client's
 * forwarding headers are replaced with `ctx`. HTML gets `no-store`, and
 * `frame-ancestors 'none'` when upstream sent no CSP.
 */
export async function proxyRequest(request: Request, upstream: URL, ctx: ProxyContext): Promise<Response> {
	const target = targetUrl(new URL(request.url), upstream);
	if (target === undefined) return new Response(BAD_REQUEST, { status: 400 });
	const headers = copyHeaders(request.headers, CLIENT_FORWARDING);
	headers.set('accept-encoding', 'identity');
	headers.set('x-forwarded-for', ctx.clientAddress);
	headers.set('x-forwarded-host', ctx.origin.host);
	headers.set('x-forwarded-proto', ctx.origin.protocol.slice(0, -1));
	const hasBody = request.method !== 'GET' && request.method !== 'HEAD';
	const init: RequestInit & { duplex?: 'half' } = {
		method: request.method,
		headers,
		redirect: 'manual',
		body: hasBody ? request.body : null,
		signal: request.signal
	};
	if (hasBody) init.duplex = 'half';
	let res: Response;
	try {
		res = await fetch(target, init);
	} catch {
		return new Response(UPSTREAM_DOWN, { status: 503, headers: { 'content-type': 'text/plain; charset=utf-8' } });
	}
	const out = copyHeaders(res.headers);
	if (isHtml(out)) {
		out.set('cache-control', 'no-store');
		if (!out.has('content-security-policy')) out.set('content-security-policy', "frame-ancestors 'none'");
	}
	return new Response(res.body, { status: res.status, statusText: res.statusText, headers: out });
}

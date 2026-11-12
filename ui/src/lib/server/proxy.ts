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
	'/tokens'
]);

const PORTED_PREFIXES: readonly string[] = ['/_app/', '/jobs/', '/@', '/node_modules/', '/src/'];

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
	return !PORTED_PREFIXES.some((p) => path.startsWith(p));
}

function copyHeaders(source: Headers): Headers {
	const out = new Headers();
	for (const [name, value] of source) {
		if (!HOP_BY_HOP.has(name)) out.append(name, value);
	}
	return out;
}

/**
 * Forwards `request` to `upstream` and returns its response unchanged.
 *
 * Status, `Location`, every `Set-Cookie` value and the streamed body pass
 * through. Redirects are not followed. Upstream compression is disabled so
 * the body bytes and their headers stay consistent.
 */
export async function proxyRequest(request: Request, upstream: URL): Promise<Response> {
	const incoming = new URL(request.url);
	const target = new URL(incoming.pathname + incoming.search, upstream);
	const headers = copyHeaders(request.headers);
	headers.set('accept-encoding', 'identity');
	const hasBody = request.method !== 'GET' && request.method !== 'HEAD';
	const init: RequestInit & { duplex?: 'half' } = {
		method: request.method,
		headers,
		redirect: 'manual',
		body: hasBody ? request.body : null
	};
	if (hasBody) init.duplex = 'half';
	const res = await fetch(target, init);
	return new Response(res.body, {
		status: res.status,
		statusText: res.statusText,
		headers: copyHeaders(res.headers)
	});
}

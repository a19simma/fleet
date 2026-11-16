/**
 * Static server for the fixture build that sends a strict CSP header.
 *
 * Usage: `node fixtures/serve.mjs <nonce|hash> <port>`. Serves `dist-fixtures/`.
 * The fixture build sets Vite `html.cspNonce` to `NONCE_PLACEHOLDER`, so Vite writes
 * ` nonce="<placeholder>"` on every script, style, stylesheet, modulepreload and preload tag
 * and on a `<meta property="csp-nonce">` tag. For each HTML response, nonce mode replaces every
 * occurrence of that exact attribute text with a fresh nonce; nothing else in the page changes.
 * Hash mode strips the attribute text, so the placeholder is never served, and allows `'self'`
 * plus the sha256 of each inline script found in the build at startup.
 * Control routes match the request pathname, ignoring the query. Paths under `/__control/` serve
 * pages that break the policy on purpose, as positive controls; they model injected markup, so
 * they never receive the nonce.
 */
import { createHash, randomBytes } from 'node:crypto';
import { readFileSync, readdirSync, realpathSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import { extname, join, sep } from 'node:path';
import { NONCE_PLACEHOLDER } from './nonce.mjs';

const ROOT = realpathSync(join(import.meta.dirname, '..', 'dist-fixtures'));
const MAX_PATH = 256;
const BASE = 'http://fixture.invalid';
const PLACEHOLDER_ATTR = ` nonce="${NONCE_PLACEHOLDER}"`;

const TYPES = /** @type {Record<string, string>} */ ({
	'.html': 'text/html; charset=utf-8',
	'.js': 'text/javascript; charset=utf-8',
	'.css': 'text/css; charset=utf-8',
	'.svg': 'image/svg+xml',
	'.json': 'application/json'
});

/** Pages that must each raise at least one violation under either policy. */
export const CONTROLS = /** @type {Record<string, string>} */ ({
	'style-attr': '<!doctype html><html lang="en"><head><title>control</title></head><body><p id="ok" style="color: red">x</p></body></html>',
	'inline-script':
		'<!doctype html><html lang="en"><head><title>control</title></head><body><p id="ok">x</p><script>document.title = "ran";</script></body></html>'
});

const COMMON = [
	"style-src 'self'",
	"style-src-attr 'none'",
	"img-src 'self' data:",
	"font-src 'self'",
	"connect-src 'self'",
	"base-uri 'none'",
	"form-action 'self'",
	"frame-ancestors 'none'"
];

const INLINE_SCRIPT = /<script(?![^>]*\ssrc=)[^>]*>([\s\S]*?)<\/script>/g;

/**
 * Lists every file under `dir`.
 * @param {string} dir
 * @returns {string[]}
 */
function files(dir) {
	return readdirSync(dir, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? files(join(dir, e.name)) : [join(dir, e.name)]));
}

/**
 * The sha256 source expressions of every non-empty inline script in the build.
 * @returns {string[]}
 */
export function inlineHashes() {
	const out = new Set();
	for (const f of files(ROOT).filter((p) => p.endsWith('.html'))) {
		for (const m of readFileSync(f, 'utf8').matchAll(INLINE_SCRIPT)) {
			const body = m[1] ?? '';
			if (body.trim() !== '') out.add(`'sha256-${createHash('sha256').update(body).digest('base64')}'`);
		}
	}
	return [...out].sort();
}

/**
 * The CSP header for one response.
 * @param {'nonce' | 'hash'} mode
 * @param {string} nonce
 * @param {readonly string[]} hashes
 */
export function policy(mode, nonce, hashes) {
	const script = mode === 'nonce' ? `script-src 'nonce-${nonce}' 'strict-dynamic'` : ["script-src 'self'", ...hashes].join(' ');
	return ["default-src 'none'", script, ...COMMON].join('; ');
}

/**
 * Resolves a request path to a file inside the build, or undefined.
 * @param {string} url
 */
function resolveFile(url) {
	if (url.length > MAX_PATH) return undefined;
	let path;
	try {
		path = decodeURIComponent(new URL(url, BASE).pathname);
	} catch {
		return undefined;
	}
	if (path.includes('\0') || path.includes('\\')) return undefined;
	const rel = path.endsWith('/') ? `${path}index.html` : path;
	const abs = join(ROOT, rel);
	if (!abs.startsWith(ROOT + sep)) return undefined;
	try {
		const real = realpathSync(abs);
		return real.startsWith(ROOT + sep) && statSync(real).isFile() ? real : undefined;
	} catch {
		return undefined;
	}
}

/**
 * Starts the server.
 * @param {'nonce' | 'hash'} mode
 * @param {number} port
 */
export function start(mode, port) {
	const hashes = mode === 'hash' ? inlineHashes() : [];
	const server = createServer((req, res) => {
		const nonce = randomBytes(16).toString('base64');
		res.setHeader('Content-Security-Policy', policy(mode, nonce, hashes));
		res.setHeader('Cache-Control', 'no-store');
		const url = req.url ?? '/';
		if (req.method !== 'GET' && req.method !== 'HEAD') {
			res.writeHead(405).end();
			return;
		}
		let pathname;
		try {
			pathname = new URL(url, BASE).pathname;
		} catch {
			pathname = '';
		}
		const control = /^\/__control\/([a-z-]+)\.html$/.exec(pathname);
		let body;
		let type;
		let trusted = true;
		if (control !== null && control[1] !== undefined && Object.hasOwn(CONTROLS, control[1])) {
			body = Buffer.from(CONTROLS[control[1]] ?? '');
			type = TYPES['.html'];
			trusted = false;
		} else {
			const file = resolveFile(url);
			if (file === undefined) {
				res.writeHead(404, { 'Content-Type': 'text/plain' }).end('not found');
				return;
			}
			body = readFileSync(file);
			type = TYPES[extname(file)] ?? 'application/octet-stream';
		}
		if (trusted && type === TYPES['.html']) {
			body = Buffer.from(body.toString('utf8').replaceAll(PLACEHOLDER_ATTR, mode === 'nonce' ? ` nonce="${nonce}"` : ''));
		}
		res.writeHead(200, { 'Content-Type': type ?? 'application/octet-stream' });
		res.end(req.method === 'HEAD' ? undefined : body);
	});
	server.listen(port, '127.0.0.1');
	return server;
}

if (process.argv[1] !== undefined && realpathSync(process.argv[1]) === realpathSync(import.meta.filename)) {
	const mode = process.argv[2];
	const port = Number(process.argv[3]);
	if ((mode !== 'nonce' && mode !== 'hash') || !Number.isInteger(port) || port < 1 || port > 65535) {
		process.stderr.write('usage: node fixtures/serve.mjs <nonce|hash> <port>\n');
		process.exit(2);
	}
	start(mode, port);
}

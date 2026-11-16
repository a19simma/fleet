import { readFileSync } from 'node:fs';
import { describe, expect, test } from 'vitest';
import { send } from './api.js';

const LIB = new URL('.', import.meta.url).pathname;

function imports(file: string): string[] {
	const src = readFileSync(`${LIB}${file}`, 'utf8');
	return [...src.matchAll(/^import\s[^;]*?from\s+'([^']+)';/gmu)].map((m) => m[1] ?? '');
}

describe('send', () => {
	test('send_keeps_same_origin_and_no_store_over_caller_init', async () => {
		const seen: RequestInit[] = [];
		const fn = (async (_: RequestInfo | URL, init?: RequestInit) => {
			seen.push(init ?? {});
			return new Response('{}', { status: 200 });
		}) as typeof fetch;
		const r = await send(fn, '/api/tokens', { method: 'POST', credentials: 'include', cache: 'force-cache', body: '{}' }, '/account');
		expect(r.kind).toBe('reply');
		expect(seen).toHaveLength(1);
		expect(seen[0]?.credentials).toBe('same-origin');
		expect(seen[0]?.cache).toBe('no-store');
		expect(seen[0]?.method).toBe('POST');
		expect(seen[0]?.body).toBe('{}');
	});

	test('send_without_method_leaves_the_fetch_default', async () => {
		const seen: RequestInit[] = [];
		const fn = (async (_: RequestInfo | URL, init?: RequestInit) => {
			seen.push(init ?? {});
			return new Response('{}', { status: 200 });
		}) as typeof fetch;
		await send(fn, '/api/session', {}, '/jobs');
		expect(Object.hasOwn(seen[0] ?? {}, 'method')).toBe(false);
	});

	test('api_and_session_do_not_import_each_other', () => {
		const api = imports('api.ts');
		const session = imports('session.ts');
		expect(api.length, 'precondition: api.ts has imports').toBeGreaterThan(0);
		expect(session, 'precondition: the import scan sees session.ts').toContain('./api.js');
		expect(api).toContain('./next.js');
		expect(api).not.toContain('./session.js');
		expect(imports('next.ts').every((i) => i.startsWith('./console/'))).toBe(true);
	});
});

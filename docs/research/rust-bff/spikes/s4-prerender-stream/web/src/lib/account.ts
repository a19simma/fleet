import { isPlainText } from './console/index.js';
import { loginHref } from './session.js';

/** The BFF endpoint the account page reads tokens and passkeys from. */
export const ACCOUNT_PATH = '/api/account';

/** Longest token label the server accepts, in characters. */
export const MAX_LABEL = 64;

/** Longest server error message shown, in characters. */
export const MAX_MESSAGE = 200;

/** Shown when a label is empty, too long or holds a hostile character. */
export const LABEL_BAD = 'Label is too long or empty';

const MAX_I64 = 9_223_372_036_854_775_807n;

/** One API token row. */
export interface TokenRow {
	readonly id: string;
	readonly label: string;
	readonly createdAt: string;
	readonly status: 'done' | 'inactive';
}

/** One passkey row; `name` is built client-side by `parsePasskey` as `Passkey <n>` in list order. */
export interface PasskeyRow {
	readonly id: string;
	readonly name: string;
	readonly createdAt: string;
	readonly lastUsedAt: string;
}

/** Tokens and passkeys of the signed-in user. */
export interface Account {
	readonly tokens: readonly TokenRow[];
	readonly passkeys: readonly PasskeyRow[];
}

/** What the page does after reading the account. */
export type AccountResult =
	| { readonly kind: 'ok'; readonly account: Account }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'error'; readonly status: 403 | 404 | 500 | 503 }
	| { readonly kind: 'aborted' };

/** Outcome of one account write. */
export type WriteResult =
	| { readonly kind: 'ok'; readonly body: unknown }
	| { readonly kind: 'signed-out'; readonly href: string }
	| { readonly kind: 'failed'; readonly message: string | undefined };

/** Badge text for a token status: `Active` for a live token, `Revoked` for a revoked one. */
export function tokenLabel(status: TokenRow['status']): string {
	return status === 'done' ? 'Active' : 'Revoked';
}

/** `YYYY-MM-DD HH:MM UTC` for an ISO 8601 timestamp; any other text comes back unchanged. */
export function displayDate(iso: string): string {
	const ms = Date.parse(iso);
	if (Number.isNaN(ms)) return iso;
	const text = new Date(ms).toISOString();
	return `${text.slice(0, 10)} ${text.slice(11, 16)} UTC`;
}

function isRecord(v: unknown): v is Record<string, unknown> {
	return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function parseToken(v: unknown): TokenRow | undefined {
	if (!isRecord(v)) return undefined;
	const { id, label, createdAt, revoked } = v;
	if (typeof id !== 'string' || typeof label !== 'string' || typeof createdAt !== 'string' || typeof revoked !== 'boolean') return undefined;
	return { id, label, createdAt, status: revoked ? 'inactive' : 'done' };
}

function parsePasskey(v: unknown, i: number): PasskeyRow | undefined {
	if (!isRecord(v)) return undefined;
	const { id, createdAt, lastUsedAt } = v;
	if (typeof id !== 'string' || typeof createdAt !== 'string') return undefined;
	if (lastUsedAt !== null && typeof lastUsedAt !== 'string') return undefined;
	return { id, name: `Passkey ${i + 1}`, createdAt, lastUsedAt: lastUsedAt ?? 'Never' };
}

function parseAccount(v: unknown): Account | undefined {
	if (!isRecord(v) || !Array.isArray(v.tokens) || !Array.isArray(v.passkeys)) return undefined;
	const tokens = v.tokens.map(parseToken);
	const passkeys = v.passkeys.map(parsePasskey);
	if (tokens.some((t) => t === undefined) || passkeys.some((p) => p === undefined)) return undefined;
	return { tokens: tokens.filter((t) => t !== undefined), passkeys: passkeys.filter((p) => p !== undefined) };
}

/** The trimmed label when it has 1 to {@link MAX_LABEL} characters and no hostile character. */
export function parseLabel(raw: string): string | undefined {
	const label = raw.trim();
	if (label.length === 0 || [...label].length > MAX_LABEL || !isPlainText(label)) return undefined;
	return label;
}

/** True for a positive decimal i64 without leading zeros, the shape token and passkey ids take. */
export function isAccountId(id: string): boolean {
	return /^[1-9][0-9]{0,18}$/u.test(id) && BigInt(id) <= MAX_I64;
}

/**
 * Reads tokens and passkeys for the page at `path`.
 *
 * 401 becomes a sign-in redirect; 403, 404 and 503 keep their status; network failure reads as
 * 503; any other status or a body off the contract shape reads as 500.
 */
export async function loadAccount(fetchFn: typeof fetch, path: string, signal?: AbortSignal): Promise<AccountResult> {
	let res: Response;
	try {
		res = await fetchFn(ACCOUNT_PATH, {
			method: 'GET',
			credentials: 'same-origin',
			cache: 'no-store',
			headers: { accept: 'application/json' },
			signal
		});
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : { kind: 'error', status: 503 };
	}
	if (res.status === 401) return { kind: 'signed-out', href: loginHref(path) };
	if (res.status === 403 || res.status === 404 || res.status === 503) return { kind: 'error', status: res.status };
	if (res.status !== 200) return { kind: 'error', status: 500 };
	let body: unknown;
	try {
		body = await res.json();
	} catch {
		return signal?.aborted === true ? { kind: 'aborted' } : { kind: 'error', status: 500 };
	}
	const account = parseAccount(body);
	return account === undefined ? { kind: 'error', status: 500 } : { kind: 'ok', account };
}

function serverMessage(body: unknown): string | undefined {
	if (!isRecord(body) || typeof body.message !== 'string') return undefined;
	const { message } = body;
	if (message === '' || [...message].length > MAX_MESSAGE || !isPlainText(message)) return undefined;
	return message;
}

/**
 * POSTs `body` as JSON to `apiPath` with the session's CSRF token.
 *
 * Sends `content-type: application/json` and one `x-csrf-token`; the browser adds `Origin`.
 * A failure carries the server's `message` when it is plain text, else none.
 */
export async function postJson(fetchFn: typeof fetch, apiPath: string, body: object, csrf: string, path: string): Promise<WriteResult> {
	let res: Response;
	try {
		res = await fetchFn(apiPath, {
			method: 'POST',
			credentials: 'same-origin',
			cache: 'no-store',
			headers: { accept: 'application/json', 'content-type': 'application/json', 'x-csrf-token': csrf },
			body: JSON.stringify(body)
		});
	} catch {
		return { kind: 'failed', message: undefined };
	}
	if (res.status === 401) return { kind: 'signed-out', href: loginHref(path) };
	let reply: unknown;
	try {
		reply = await res.json();
	} catch {
		return { kind: 'failed', message: undefined };
	}
	return res.status === 200 ? { kind: 'ok', body: reply } : { kind: 'failed', message: serverMessage(reply) };
}

/** The `{label, secret}` of a 200 from `POST /api/tokens`, or undefined off that shape. */
export function parseCreated(v: unknown): { label: string; secret: string } | undefined {
	if (!isRecord(v) || typeof v.label !== 'string' || typeof v.secret !== 'string' || v.secret === '') return undefined;
	return { label: v.label, secret: v.secret };
}

/** The `{url, minutes}` of a 200 from `POST /api/device-codes`, or undefined off that shape. */
export function parseDevice(v: unknown): { url: string; minutes: number } | undefined {
	if (!isRecord(v) || typeof v.url !== 'string' || v.url === '' || !isPlainText(v.url)) return undefined;
	if (typeof v.minutes !== 'number' || !Number.isInteger(v.minutes) || v.minutes < 0) return undefined;
	return { url: v.url, minutes: v.minutes };
}

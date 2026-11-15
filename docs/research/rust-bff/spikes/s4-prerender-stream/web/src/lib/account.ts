import { isPlainText } from './console/index.js';
import { getJson, httpError, isRecord, send, type HttpError } from './api.js';

/** The BFF endpoint the account page reads tokens and passkeys from. */
export const ACCOUNT_PATH = '/api/account';

/** Longest token label the server accepts, in characters. */
export const MAX_LABEL = 64;

/** Longest server error message shown, in characters. */
export const MAX_MESSAGE = 200;

/** Shown when a label is empty, too long or holds a hostile character. */
export const LABEL_BAD = 'Label is too long or empty';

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
	| HttpError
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

/**
 * Reads tokens and passkeys for the page at `path`.
 *
 * Errors follow {@link getJson}; a body off the contract shape reads as 500.
 */
export async function loadAccount(fetchFn: typeof fetch, path: string, signal?: AbortSignal): Promise<AccountResult> {
	const r = await getJson(fetchFn, ACCOUNT_PATH, path, signal);
	if (r.kind !== 'ok') return r;
	const account = parseAccount(r.body);
	return account === undefined ? httpError(500) : { kind: 'ok', account };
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
	const sent = await send(
		fetchFn,
		apiPath,
		{
			method: 'POST',
			headers: { accept: 'application/json', 'content-type': 'application/json', 'x-csrf-token': csrf },
			body: JSON.stringify(body)
		},
		path
	);
	if (sent.kind === 'signed-out') return sent;
	if (sent.kind !== 'reply') return { kind: 'failed', message: undefined };
	const { res } = sent;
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

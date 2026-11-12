import { Code } from '@connectrpc/connect';
import { fail, type ActionFailure } from '@sveltejs/kit';
import { call, raise, rpcCode, rpcOf, type FleetClients } from '#lib/server/rpc.js';
import { fromToken, type Status } from '#lib/status.js';
import type { Actions, PageServerLoad } from './$types';
import { MAX_LABEL } from './limits.js';


/** Which form on the page an error belongs to. */
type FormName = 'create' | 'revoke' | 'passkey' | 'device';

interface FormError {
	readonly form: FormName;
	readonly message: string;
}

/** One API token row. */
export interface TokenRow {
	readonly id: string;
	readonly label: string;
	readonly createdAt: string;
	readonly status: Status;
}

/** One passkey row, numbered in list order. */
export interface PasskeyRow {
	readonly id: string;
	readonly name: string;
	readonly createdAt: string;
	readonly lastUsedAt: string;
}

const HTTP: Partial<Record<Code, number>> = {
	[Code.InvalidArgument]: 400,
	[Code.PermissionDenied]: 403,
	[Code.NotFound]: 404,
	[Code.FailedPrecondition]: 409,
	[Code.Unavailable]: 503
};

function refuse(form: FormName, message: string, status = 400): ActionFailure<FormError> {
	return fail(status, { form, message });
}

async function write<T>(
	request: Request,
	locals: App.Locals,
	form: FormName,
	fallback: string,
	run: (c: FleetClients, data: FormData) => Promise<T> | ActionFailure<FormError>,
	byCode: Partial<Record<Code, string>> = {}
): Promise<T | ActionFailure<FormError>> {
	const rpc = rpcOf(locals);
	const data = await request.formData();
	const csrf = data.get('csrf');
	try {
		return await run(rpc.write(typeof csrf === 'string' ? csrf : ''), data);
	} catch (err) {
		const code = rpcCode(err);
		if (code === Code.Unauthenticated) raise(err);
		return refuse(form, byCode[code] ?? fallback, HTTP[code] ?? 500);
	}
}

function parseLabel(raw: FormDataEntryValue | null): string | undefined {
	if (typeof raw !== 'string') return undefined;
	const label = raw.trim();
	if (label.length === 0 || [...label].length > MAX_LABEL) return undefined;
	for (const ch of label) {
		const cp = ch.codePointAt(0) ?? 0;
		if (cp < 0x20 || (cp >= 0x7f && cp <= 0x9f) || cp === 0x2028 || cp === 0x2029) return undefined;
	}
	return label;
}

function parseId(raw: FormDataEntryValue | null): bigint | undefined {
	if (typeof raw !== 'string' || !/^[1-9][0-9]{0,18}$/.test(raw)) return undefined;
	const id = BigInt(raw);
	return id <= 9_223_372_036_854_775_807n ? id : undefined;
}

/** Tokens and passkeys of the signed-in user. */
export const load = (async ({ locals, setHeaders }) => {
	setHeaders({ 'cache-control': 'no-store' });
	const account = rpcOf(locals).read().account;
	const [tokens, passkeys] = await Promise.all([call(account.listApiTokens({})), call(account.listPasskeys({}))]);
	return {
		tokens: tokens.tokens.map(
			(t): TokenRow => ({
				id: String(t.id),
				label: t.label,
				createdAt: t.createdAt,
				status: fromToken(t.revoked ? 'revoked' : 'active', Number.POSITIVE_INFINITY)
			})
		),
		passkeys: passkeys.passkeys.map(
			(p, i): PasskeyRow => ({
				id: String(p.id),
				name: `Passkey ${i + 1}`,
				createdAt: p.createdAt,
				lastUsedAt: p.lastUsedAt ?? 'Never'
			})
		)
	};
}) satisfies PageServerLoad;

const LABEL_BAD = 'Label is too long or empty';

/** Token, passkey and device-code writes; each sends the form's CSRF token. */
export const actions = {
	create: ({ request, locals }) =>
		write(
			request,
			locals,
			'create',
			'Could not create the token',
			async (c, data) => {
				const label = parseLabel(data.get('label'));
				if (label === undefined) return refuse('create', LABEL_BAD);
				const reply = await c.account.createApiToken({ label });
				return { created: { label, secret: reply.token } };
			},
			{ [Code.InvalidArgument]: LABEL_BAD }
		),
	revoke: ({ request, locals }) =>
		write(request, locals, 'revoke', 'Could not revoke the token', async (c, data) => {
			const id = parseId(data.get('id'));
			if (id === undefined) return refuse('revoke', 'Could not revoke the token');
			await c.account.revokeApiToken({ id });
			return { revoked: true };
		}),
	deletePasskey: ({ request, locals }) =>
		write(
			request,
			locals,
			'passkey',
			'Could not delete the passkey',
			async (c, data) => {
				const id = parseId(data.get('id'));
				if (id === undefined) return refuse('passkey', 'Could not delete the passkey');
				await c.account.deletePasskey({ id });
				return { deleted: true };
			},
			{ [Code.FailedPrecondition]: 'You cannot delete your only passkey.' }
		),
	deviceCode: ({ request, locals, url }) =>
		write(request, locals, 'device', 'Could not create a device code', async (c) => {
			const reply = await c.account.createDeviceCode({});
			return { device: { url: `${url.origin}/enroll/${encodeURIComponent(reply.code)}`, minutes: reply.expiresInMinutes } };
		})
} satisfies Actions;

import { Code } from '@connectrpc/connect';
import { fail, type ActionFailure, type RequestEvent } from '@sveltejs/kit';
import { serverConfig } from '#lib/server/config.js';
import { call, raise, rpcCode, rpcOf, type FleetClients } from '#lib/server/rpc.js';
import type { Status } from '#lib/status.js';
import { isPlainText } from '#lib/text.js';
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

/** One account form action: which form it answers, its fixed copy and its call. */
interface WriteSpec<T> {
	readonly form: FormName;
	readonly fallback: string;
	readonly byCode?: Partial<Record<Code, string>>;
	readonly run: (c: FleetClients, data: FormData) => Promise<T | ActionFailure<FormError>>;
}

async function write<T>(
	{ request, locals, url }: Pick<RequestEvent, 'request' | 'locals' | 'url'>,
	spec: WriteSpec<T>
): Promise<T | ActionFailure<FormError>> {
	const rpc = rpcOf(locals, url);
	const data = await request.formData();
	const csrf = data.get('csrf');
	try {
		return await spec.run(rpc.write(typeof csrf === 'string' ? csrf : ''), data);
	} catch (err) {
		const code = rpcCode(err);
		if (code === Code.Unauthenticated) raise(err);
		return refuse(spec.form, spec.byCode?.[code] ?? spec.fallback, HTTP[code] ?? 500);
	}
}

function parseLabel(raw: FormDataEntryValue | null): string | undefined {
	if (typeof raw !== 'string') return undefined;
	const label = raw.trim();
	if (label.length === 0 || [...label].length > MAX_LABEL || !isPlainText(label)) return undefined;
	return label;
}

function parseId(raw: FormDataEntryValue | null): bigint | undefined {
	if (typeof raw !== 'string' || !/^[1-9][0-9]{0,18}$/.test(raw)) return undefined;
	const id = BigInt(raw);
	return id <= 9_223_372_036_854_775_807n ? id : undefined;
}

/** Tokens and passkeys of the signed-in user. */
export const load = (async ({ locals, setHeaders, url }) => {
	setHeaders({ 'cache-control': 'no-store' });
	const account = rpcOf(locals, url).read().account;
	const [tokens, passkeys] = await Promise.all([call(account.listApiTokens({})), call(account.listPasskeys({}))]);
	return {
		tokens: tokens.tokens.map(
			(t): TokenRow => ({
				id: String(t.id),
				label: t.label,
				createdAt: t.createdAt,
				status: t.revoked ? 'inactive' : 'done'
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
	create: (event) =>
		write(event, {
			form: 'create',
			fallback: 'Could not create the token',
			byCode: { [Code.InvalidArgument]: LABEL_BAD },
			run: async (c, data) => {
				const label = parseLabel(data.get('label'));
				if (label === undefined) return refuse('create', LABEL_BAD);
				const reply = await c.account.createApiToken({ label });
				return { created: { label, secret: reply.token } };
			}
		}),
	revoke: (event) =>
		write(event, {
			form: 'revoke',
			fallback: 'Could not revoke the token',
			run: async (c, data) => {
				const id = parseId(data.get('id'));
				if (id === undefined) return refuse('revoke', 'Could not revoke the token');
				await c.account.revokeApiToken({ id });
				return { revoked: true };
			}
		}),
	deletePasskey: (event) =>
		write(event, {
			form: 'passkey',
			fallback: 'Could not delete the passkey',
			byCode: { [Code.FailedPrecondition]: 'You cannot delete your only passkey.' },
			run: async (c, data) => {
				const id = parseId(data.get('id'));
				if (id === undefined) return refuse('passkey', 'Could not delete the passkey');
				await c.account.deletePasskey({ id });
				return { deleted: true };
			}
		}),
	deviceCode: (event) =>
		write(event, {
			form: 'device',
			fallback: 'Could not create a device code',
			run: async (c) => {
				const reply = await c.account.createDeviceCode({});
				const url = new URL(`/enroll/${encodeURIComponent(reply.code)}`, serverConfig().origin);
				return { device: { url: url.href, minutes: reply.expiresInMinutes } };
			}
		})
} satisfies Actions;

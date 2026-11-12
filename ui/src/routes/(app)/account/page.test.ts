import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { isRedirect } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import {
	CreateApiTokenReplySchema,
	CreateDeviceCodeReplySchema,
	DeletePasskeyReplySchema,
	ListApiTokensReplySchema,
	ListPasskeysReplySchema,
	RevokeApiTokenReplySchema
} from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn, type FakeCall, type FakeServices } from '#lib/server/testing.js';
import { actions, load } from './+page.server.js';

type LoadEvent = Parameters<typeof load>[0];
type ActionEvent = Parameters<typeof actions.create>[0];

function form(fields: Record<string, string>): Request {
	const body = new URLSearchParams(fields);
	return new Request('http://ui.test/account', { method: 'POST', body });
}

function actionEvent(impl: FakeServices, fields: Record<string, string>) {
	const log: FakeCall[] = [];
	const ev = {
		locals: signedIn(fakeRpc(impl, log)),
		request: form(fields),
		url: new URL('http://ui.test/account')
	} as unknown as ActionEvent;
	return { ev, log };
}

const reject = (code: Code) => () => Promise.reject(new ConnectError('raw rpc text', code));

describe('account load', () => {
	it('lists tokens and numbered passkeys and sets no-store', async () => {
		const headers: Record<string, string> = {};
		const rpc = fakeRpc({
			account: {
				listApiTokens: () =>
					Promise.resolve(
						create(ListApiTokensReplySchema, {
							tokens: [
								{ id: 2n, label: 'ci', createdAt: '2026-01-02 03:04 UTC', revoked: false },
								{ id: 1n, label: 'old', createdAt: '2025-01-01 00:00 UTC', revoked: true }
							]
						})
					),
				listPasskeys: () =>
					Promise.resolve(
						create(ListPasskeysReplySchema, {
							passkeys: [{ id: 7n, createdAt: '2026-01-01 00:00 UTC' }, { id: 9n, createdAt: 'b', lastUsedAt: 'c' }]
						})
					)
			}
		});
		const out = await load({
			locals: signedIn(rpc),
			setHeaders: (h: Record<string, string>) => Object.assign(headers, h)
		} as unknown as LoadEvent);
		expect(headers['cache-control']).toBe('no-store');
		expect(out.tokens).toEqual([
			{ id: '2', label: 'ci', createdAt: '2026-01-02 03:04 UTC', status: 'done' },
			{ id: '1', label: 'old', createdAt: '2025-01-01 00:00 UTC', status: 'inactive' }
		]);
		expect(out.passkeys).toEqual([
			{ id: '7', name: 'Passkey 1', createdAt: '2026-01-01 00:00 UTC', lastUsedAt: 'Never' },
			{ id: '9', name: 'Passkey 2', createdAt: 'b', lastUsedAt: 'c' }
		]);
	});
});

describe('account actions', () => {
	it('creates a token with the form csrf and returns the secret once', async () => {
		const { ev, log } = actionEvent(
			{ account: { createApiToken: () => Promise.resolve(create(CreateApiTokenReplySchema, { id: 3n, token: 'fleet_s3cret' })) } },
			{ csrf: 'form-csrf', label: '  laptop ' }
		);
		expect(await actions.create(ev)).toEqual({ created: { label: 'laptop', secret: 'fleet_s3cret' } });
		expect(log).toEqual([{ method: 'createApiToken', csrf: 'form-csrf', request: { label: 'laptop' } }]);
	});

	it('refuses a bad label at the edge without a call', async () => {
		for (const label of ['', '   ', 'x'.repeat(65), 'a\u0007b']) {
			const { ev, log } = actionEvent({}, { csrf: 'c', label });
			const out = await actions.create(ev);
			expect(out, JSON.stringify(label)).toMatchObject({ status: 400, data: { form: 'create', message: 'Label is too long or empty' } });
			expect(log).toEqual([]);
		}
	});

	it('maps create failures to fixed copy', async () => {
		const table: [Code, number, string][] = [
			[Code.InvalidArgument, 400, 'Label is too long or empty'],
			[Code.PermissionDenied, 403, 'Could not create the token'],
			[Code.Internal, 500, 'Could not create the token']
		];
		for (const [code, status, message] of table) {
			const { ev } = actionEvent({ account: { createApiToken: reject(code) } }, { csrf: 'c', label: 'ok' });
			const out = await actions.create(ev);
			expect(out).toMatchObject({ status, data: { form: 'create', message } });
			expect(JSON.stringify(out)).not.toContain('raw rpc text');
		}
	});

	it('redirects to login when the session ends mid-action', async () => {
		const { ev } = actionEvent({ account: { createApiToken: reject(Code.Unauthenticated) } }, { csrf: 'c', label: 'ok' });
		const err = await actions.create(ev).catch((e: unknown) => e);
		expect(isRedirect(err) && err.location).toBe('/login');
	});

	it('revokes by a positive integer id only', async () => {
		const ok = actionEvent({ account: { revokeApiToken: () => Promise.resolve(create(RevokeApiTokenReplySchema, {})) } }, { csrf: 'c', id: '42' });
		expect(await actions.revoke(ok.ev)).toEqual({ revoked: true });
		expect(ok.log[0]).toMatchObject({ method: 'revokeApiToken', csrf: 'c', request: { id: 42n } });
		for (const id of ['', '0', '-1', '1.5', '1e3', ' 1', '99999999999999999999']) {
			const bad = actionEvent({}, { csrf: 'c', id });
			expect(await actions.revoke(bad.ev), id).toMatchObject({ status: 400, data: { form: 'revoke', message: 'Could not revoke the token' } });
			expect(bad.log).toEqual([]);
		}
	});

	it('maps the last-passkey refusal to its own copy', async () => {
		const last = actionEvent({ account: { deletePasskey: reject(Code.FailedPrecondition) } }, { csrf: 'c', id: '7' });
		expect(await actions.deletePasskey(last.ev)).toMatchObject({
			status: 409,
			data: { form: 'passkey', message: 'You cannot delete your only passkey.' }
		});
		const ok = actionEvent({ account: { deletePasskey: () => Promise.resolve(create(DeletePasskeyReplySchema, {})) } }, { csrf: 'c', id: '7' });
		expect(await actions.deletePasskey(ok.ev)).toEqual({ deleted: true });
	});

	it('builds the device address from the origin', async () => {
		const { ev, log } = actionEvent(
			{ account: { createDeviceCode: () => Promise.resolve(create(CreateDeviceCodeReplySchema, { code: 'ABCD-1234', expiresInMinutes: 10 })) } },
			{ csrf: 'c' }
		);
		expect(await actions.deviceCode(ev)).toEqual({ device: { url: 'http://ui.test/enroll/ABCD-1234', minutes: 10 } });
		expect(log[0]?.csrf).toBe('c');
	});
});

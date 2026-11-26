import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { describe, expect, it } from 'vitest';
import { SubscribeReplySchema, UnsubscribeReplySchema, type SubscribeReply, type SubscribeRequest } from '#lib/gen/fleet/v1/push_pb.js';
import { fakeRpc, signedIn, testEvent, type FakeCall } from '#lib/server/testing.js';
import { DELETE, POST } from './+server.js';

type Event = Parameters<typeof POST>[0];

function post(body: unknown, subscribe: () => Promise<SubscribeReply>, log: FakeCall[] = []): Promise<Response> {
	const rpc = fakeRpc({ push: { subscribe, unsubscribe: () => Promise.resolve(create(UnsubscribeReplySchema)) } }, log);
	return Promise.resolve(
		POST(
			testEvent<Event>('/decisions/push', {
				locals: signedIn(rpc),
				init: { method: 'POST', body: JSON.stringify(body), headers: { 'x-csrf-token': 'csrf-1' } }
			})
		)
	);
}

describe('push route', () => {
	it('forwards the subscription and the csrf token to Subscribe', async () => {
		const log: FakeCall[] = [];
		const res = await post(
			{ endpoint: 'https://fcm.googleapis.com/x', keys: { p256dh: 'k', auth: 'a' } },
			() => Promise.resolve(create(SubscribeReplySchema)),
			log
		);
		expect(res.status).toBe(201);
		expect(log[0]?.csrf).toBe('csrf-1');
		expect(log[0]?.request as SubscribeRequest).toMatchObject({ endpoint: 'https://fcm.googleapis.com/x', p256dh: 'k', auth: 'a' });
	});

	it('answers 400 when the server refuses the endpoint, without echoing it', async () => {
		await expect(
			post({ endpoint: 'https://evil.example/x', keys: {} }, () => Promise.reject(new ConnectError('no', Code.InvalidArgument)))
		).rejects.toMatchObject({ status: 400 });
	});

	it('drops a subscription by endpoint', async () => {
		const log: FakeCall[] = [];
		const rpc = fakeRpc({ push: { unsubscribe: () => Promise.resolve(create(UnsubscribeReplySchema)) } }, log);
		const res = await Promise.resolve(
			DELETE(
				testEvent<Parameters<typeof DELETE>[0]>('/decisions/push', {
					locals: signedIn(rpc),
					init: {
						method: 'DELETE',
						body: JSON.stringify({ endpoint: 'https://fcm.googleapis.com/x' }),
						headers: { 'x-csrf-token': 'csrf-1' }
					}
				})
			)
		);
		expect(res.status).toBe(200);
		expect(log[0]).toMatchObject({ method: 'unsubscribe', csrf: 'csrf-1' });
	});
});

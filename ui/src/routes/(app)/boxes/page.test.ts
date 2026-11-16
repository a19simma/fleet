import { create } from '@bufbuild/protobuf';
import { Code, ConnectError } from '@connectrpc/connect';
import { isHttpError } from '@sveltejs/kit';
import { describe, expect, it } from 'vitest';
import { BoxPageState, ListBoxesPageReplySchema } from '#lib/gen/fleet/v1/fleet_pb.js';
import { fakeRpc, signedIn, type FakeCall } from '#lib/server/testing.js';
import { load } from './+page.server.js';

type Event = Parameters<typeof load>[0];

const reply = create(ListBoxesPageReplySchema, {
	asOfMs: 1_000_000n,
	rows: [
		{ name: 'zeta', state: BoxPageState.LIVE, fleetdVersion: '1.2.0', heartbeatAgeS: 5n, busy: false },
		{ name: 'alpha', state: BoxPageState.LIVE, fleetdVersion: '1.2.0', heartbeatAgeS: 3n, busy: true, runningJobId: 'j-9' },
		{ name: 'never', state: BoxPageState.NEVER, fleetdVersion: '', busy: false },
		{ name: 'gone', state: BoxPageState.LOST, fleetdVersion: '1.1.0', heartbeatAgeS: 9000n, busy: true }
	]
});

describe('boxes load', () => {
	it('maps rows, sorts by status rank then name and counts never-seen Boxes', async () => {
		const log: FakeCall[] = [];
		const rpc = fakeRpc({ boxes: { listBoxesPage: () => Promise.resolve(reply) } }, log);
		const out = await load({ locals: signedIn(rpc) } as Event);
		expect(out).toEqual({
			asOfMs: 1_000_000,
			needsMe: 1,
			rows: [
				{ name: 'never', status: 'needs-me', never: true, version: '', heartbeatAgeS: undefined, busy: false, jobId: undefined },
				{ name: 'gone', status: 'lost', never: false, version: '1.1.0', heartbeatAgeS: 9000, busy: true, jobId: undefined },
				{ name: 'alpha', status: 'running', never: false, version: '1.2.0', heartbeatAgeS: 3, busy: true, jobId: 'j-9' },
				{ name: 'zeta', status: 'done', never: false, version: '1.2.0', heartbeatAgeS: 5, busy: false, jobId: undefined }
			]
		});
		expect(log.map((c) => [c.method, c.csrf])).toEqual([['listBoxesPage', undefined]]);
	});

	it('maps Unavailable to a 503 page', async () => {
		const rpc = fakeRpc({
			boxes: { listBoxesPage: () => Promise.reject(new ConnectError('db down', Code.Unavailable)) }
		});
		const err = await load({ locals: signedIn(rpc) } as Event).catch((e: unknown) => e);
		expect(isHttpError(err, 503)).toBe(true);
	});
});

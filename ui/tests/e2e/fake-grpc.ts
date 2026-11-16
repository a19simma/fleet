/**
 * Fake fleet-server for the e2e suite: FleetSession, FleetBoxes, FleetJobs and
 * FleetAccount over h2c with fixed fixtures. A call is signed in only with the
 * session value in `E2E_SESSION`; writes also need `E2E_CSRF`. Every call
 * needs `E2E_CLIENT_TOKEN` in `x-fleet-client`, as the internal listener does.
 */
import { createServer } from 'node:http2';
import { Code, ConnectError, type ConnectRouter, type HandlerContext, type Interceptor } from '@connectrpc/connect';
import { connectNodeAdapter } from '@connectrpc/connect-node';
import {
	BoxPageState,
	FleetAccount,
	FleetBoxes,
	FleetJobs,
	FleetSession,
	JobState,
	ShellStatus
} from '../../src/lib/gen/fleet/v1/fleet_pb.ts';
import { E2E_CLIENT_TOKEN, E2E_CSRF, E2E_SESSION, FAKE_GRPC_PORT } from './fixtures.ts';

const now = BigInt(Date.now());
const line = (v: unknown) => JSON.stringify(v);
const enc = new TextEncoder();

function signedIn(ctx: HandlerContext): void {
	if (ctx.requestHeader.get('x-fleet-session') !== E2E_SESSION) {
		throw new ConnectError('no session', Code.Unauthenticated);
	}
}

function writer(ctx: HandlerContext): void {
	signedIn(ctx);
	if (ctx.requestHeader.get('x-fleet-csrf') !== E2E_CSRF) {
		throw new ConnectError('bad csrf', Code.PermissionDenied);
	}
}

const transcript = [
	line({ type: 'system', subtype: 'init' }),
	line({
		type: 'assistant',
		message: {
			content: [
				{ type: 'text', text: 'Running tests' },
				{ type: 'tool_use', id: 't1', name: 'Bash', input: { command: 'cargo test' } }
			]
		}
	}),
	line({ type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: 't1', is_error: true, content: 'exit 101' }] } }),
	line({ type: 'result', subtype: 'error', num_turns: 2, duration_ms: 4000 })
];

let tokens = [
	{ id: 1n, label: 'laptop', createdAt: '2026-01-02 03:04 UTC', revoked: false },
	{ id: 2n, label: 'old', createdAt: '2025-01-01 00:00 UTC', revoked: true }
];

function routes(router: ConnectRouter): void {
	router.service(FleetSession, {
		getSession(_req, ctx) {
			signedIn(ctx);
			return { userId: 1n, username: 'ada', isAdmin: true, csrf: E2E_CSRF };
		}
	});
	router.service(FleetBoxes, {
		listBoxesPage(_req, ctx) {
			signedIn(ctx);
			return {
				asOfMs: now,
				rows: [
					{ name: 'alpha', state: BoxPageState.LIVE, fleetdVersion: '1.4.0', heartbeatAgeS: 3n, busy: true, runningJobId: 'j-1' },
					{ name: 'beta', state: BoxPageState.LOST, fleetdVersion: '1.3.9', heartbeatAgeS: 4000n, busy: false },
					{ name: 'gamma', state: BoxPageState.NEVER, fleetdVersion: '', busy: false }
				]
			};
		}
	});
	router.service(FleetJobs, {
		listJobsPage(req, ctx) {
			signedIn(ctx);
			if (req.archived) return { jobs: [] };
			return {
				jobs: [
					{
						jobId: 'j-1',
						state: JobState.FAILED,
						box: 'alpha',
						repo: 'org/app',
						createdMs: now - 60_000n,
						finishedMs: now - 1000n,
						durationS: 59n
					},
					{ jobId: 'j-2', state: JobState.RUNNING, box: 'alpha', repo: 'org/app', createdMs: now - 5000n }
				]
			};
		},
		getJob(req, ctx) {
			signedIn(ctx);
			if (req.jobId !== 'j-1') throw new ConnectError('job not found', Code.NotFound);
			return {
				jobId: 'j-1',
				state: JobState.FAILED,
				repo: 'org/app',
				baseRef: 'main',
				branch: 'fleet/j-1',
				phase: 'done',
				progress: 'tests',
				error: 'exit 101',
				prUrl: 'https://example.com/org/app/pull/1',
				createdAtMs: now - 60_000n,
				prompt: 'Fix the failing test.',
				summary: { turns: 2n, durationMs: 4000n }
			};
		},
		readTranscript(req, ctx) {
			signedIn(ctx);
			const start = Number(req.afterSeq);
			const chunks = transcript.slice(start).map((text, i) => ({ seq: BigInt(start + i + 1), tsMs: now, text, truncated: false }));
			return { chunks, done: true };
		},
		getJobTiming(_req, ctx) {
			signedIn(ctx);
			return {
				summary: { wallMs: 60_000n, apiWaitMs: 30_000n, toolMs: 20_000n, shellMs: 8000n, idleMs: 1000n, overheadMs: 1000n },
				shellCommands: [
					{
						id: 'c1',
						command: 'cargo test',
						startedMs: 1000n,
						endedMs: 9000n,
						durationMs: 8000n,
						exitCode: 101,
						log: 'test failed\n',
						endedBy: 'exit'
					},
					{ id: 'c2', command: 'npm run dev', background: true, startedMs: 2000n, durationMs: 100n, log: 'snapshot\n' }
				]
			};
		},
		async *streamShellLog(req, ctx) {
			signedIn(ctx);
			yield { commandId: req.commandId, seq: 0, bytes: enc.encode('live line 1\n'), status: ShellStatus.RUNNING };
			await new Promise((r) => setTimeout(r, 200));
			yield { commandId: req.commandId, seq: 1, bytes: enc.encode('live line 2\n'), status: ShellStatus.DONE };
		}
	});
	router.service(FleetAccount, {
		listApiTokens(_req, ctx) {
			signedIn(ctx);
			return { tokens };
		},
		createApiToken(req, ctx) {
			writer(ctx);
			const id = BigInt(tokens.length + 1);
			tokens = [...tokens, { id, label: req.label, createdAt: '2026-11-12 10:00 UTC', revoked: false }];
			return { id, token: `fleet_e2e_secret_${id}` };
		},
		revokeApiToken(req, ctx) {
			writer(ctx);
			tokens = tokens.map((t) => (t.id === req.id ? { ...t, revoked: true } : t));
			return {};
		},
		listPasskeys(_req, ctx) {
			signedIn(ctx);
			return { passkeys: [{ id: 7n, createdAt: '2026-01-01 00:00 UTC' }] };
		},
		deletePasskey(_req, ctx) {
			writer(ctx);
			throw new ConnectError('last passkey', Code.FailedPrecondition);
		},
		createDeviceCode(_req, ctx) {
			writer(ctx);
			return { code: 'ABCD-1234', expiresInMinutes: 10 };
		}
	});
}

const clientIdentity: Interceptor = (next) => (req) => {
	if (req.header.get('x-fleet-client') !== E2E_CLIENT_TOKEN) {
		throw new ConnectError('client identity required', Code.Unauthenticated);
	}
	return next(req);
};

createServer(connectNodeAdapter({ routes, interceptors: [clientIdentity] })).listen(FAKE_GRPC_PORT, '127.0.0.1');

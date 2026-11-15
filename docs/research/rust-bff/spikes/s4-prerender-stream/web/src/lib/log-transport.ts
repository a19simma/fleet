import { Code, ConnectError, createClient } from '@connectrpc/connect';
import { createConnectTransport } from '@connectrpc/connect-web';
import { LogService } from '../gen/log_pb.js';
import { FollowError, type FollowCode, type FollowFrame, type FollowRequest, type FollowTransport } from './follow.js';

/** Pre-stream HTTP refusals of `LogService/Follow` and the code each maps to. */
export const HTTP_FOLLOW_CODES: ReadonlyMap<number, FollowCode> = new Map([
	[401, 'unauthenticated'],
	[403, 'permission_denied'],
	[503, 'unavailable'],
	[413, 'payload_too_large']
]);

const CONNECT_CODES: ReadonlyMap<Code, FollowCode> = new Map([
	[Code.InvalidArgument, 'invalid_argument'],
	[Code.Unauthenticated, 'unauthenticated'],
	[Code.PermissionDenied, 'permission_denied'],
	[Code.NotFound, 'not_found'],
	[Code.Unavailable, 'unavailable'],
	[Code.Internal, 'internal']
]);

function toFollowError(e: unknown, httpStatus: number | undefined): FollowError {
	const byHttp = httpStatus === undefined ? undefined : HTTP_FOLLOW_CODES.get(httpStatus);
	if (byHttp !== undefined) return new FollowError(byHttp);
	const byCode = e instanceof ConnectError ? CONNECT_CODES.get(e.code) : undefined;
	return new FollowError(byCode ?? 'unavailable');
}

async function* follow(fetchFn: typeof fetch, baseUrl: string, req: FollowRequest, signal: AbortSignal): AsyncGenerator<FollowFrame> {
	let httpStatus: number | undefined;
	const transport = createConnectTransport({
		baseUrl,
		useBinaryFormat: true,
		fetch: async (input, init) => {
			const res = await fetchFn(input, init);
			httpStatus = res.status;
			return res;
		}
	});
	const client = createClient(LogService, transport);
	try {
		for await (const msg of client.follow({ jobId: req.jobId, commandId: req.commandId, fromSeq: req.fromSeq }, { signal })) {
			if (msg.kind.case === 'chunk') {
				const { seq, bytes, status } = msg.kind.value;
				yield { kind: 'chunk', seq, bytes, status: Number(status) };
			} else if (msg.kind.case === 'heartbeat') {
				yield { kind: 'heartbeat' };
			}
		}
	} catch (e) {
		throw toFollowError(e, httpStatus);
	}
}

/**
 * {@link FollowTransport} over Connect-ES with the binary codec, posting to `baseUrl`.
 *
 * HTTP 401, 403, 503 and 413 map by status. Any other HTTP refusal maps by the code Connect-ES
 * derives from its status, so a pre-stream 400 reads as `internal`. In-stream Connect errors map
 * by code; anything else, a network failure included, reads as `unavailable`.
 */
export function connectFollowTransport(fetchFn: typeof fetch, baseUrl: string): FollowTransport {
	return (req, signal) => follow(fetchFn, baseUrl, req, signal);
}

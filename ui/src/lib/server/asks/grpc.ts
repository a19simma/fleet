import { Code, ConnectError } from '@connectrpc/connect';
import { rpcCode, type Rpc } from '#lib/server/rpc.js';
import type { Ask } from '#lib/asks/types.js';
import { askFromReply, outcomeToJson } from './map.js';
import type { AskSource, Caller } from './source.js';

/** Most asks `list` returns. Each costs a `GetAsk`, so the inbox reads one bounded page. */
export const LIST_LIMIT = 50;

/**
 * The {@link AskSource} backed by fleet-server's `FleetAsks` service.
 *
 * `rpcFor` binds a client to the caller's session. `answer` is a mutation: it needs the CSRF token the browser sent and
 * fails PermissionDenied without one, before any call leaves.
 */
export function grpcAskSource(rpcFor: (session: string) => Rpc): AskSource {
	const boxOf = async (rpc: Rpc, jobId: string): Promise<string> => {
		try {
			return (await rpc.read().jobs.getJob({ jobId })).box;
		} catch {
			return '';
		}
	};
	const fetch = async (rpc: Rpc, id: string): Promise<Ask | undefined> => {
		let reply;
		try {
			reply = await rpc.read().asks.getAsk({ askId: id });
		} catch (err) {
			if (rpcCode(err) === Code.NotFound) return undefined;
			throw err;
		}
		return askFromReply(reply, await boxOf(rpc, reply.ask?.jobId ?? ''));
	};
	return {
		list: async ({ session }) => {
			const rpc = rpcFor(session);
			const page = await rpc.read().asks.listAsks({ pageSize: LIST_LIMIT });
			const asks = await Promise.all(page.asks.slice(0, LIST_LIMIT).map((s) => fetch(rpc, s.askId)));
			return asks.filter((a): a is Ask => a !== undefined).sort((a, b) => b.createdAtMs - a.createdAtMs);
		},
		get: ({ session }, id) => fetch(rpcFor(session), id),
		answer: async (caller: Caller, id, version, outcome) => {
			if (caller.csrf === undefined || caller.csrf === '') {
				throw new ConnectError('a CSRF token is required', Code.PermissionDenied);
			}
			const rpc = rpcFor(caller.session);
			await rpc.write(caller.csrf).asks.answerAsk({ askId: id, version, outcomeJson: outcomeToJson(outcome) });
			const ask = await fetch(rpc, id);
			if (ask === undefined) throw new ConnectError('ask not found', Code.NotFound);
			return ask;
		}
	};
}

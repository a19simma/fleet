import { BoxPageState } from '#lib/gen/fleet/v1/fleet_pb.js';
import { call, rpcOf } from '#lib/server/rpc.js';
import { STATUS, fromBox, type Status } from '#lib/status.js';
import type { PageServerLoad } from './$types';

/** One row of the Boxes table. */
export interface BoxRow {
	readonly name: string;
	readonly status: Status;
	readonly never: boolean;
	readonly version: string;
	readonly heartbeatAgeS: number | undefined;
	readonly busy: boolean;
	readonly jobId: string | undefined;
}

/** The caller's own Boxes (ADR-0071), most urgent first. */
export const load = (async ({ locals, url }) => {
	const reply = await call(rpcOf(locals, url).read().boxes.listBoxesPage({}));
	const rows: BoxRow[] = reply.rows.map((r) => ({
		name: r.name,
		status: fromBox(r.state, r.busy),
		never: r.state === BoxPageState.NEVER,
		version: r.fleetdVersion,
		heartbeatAgeS: r.heartbeatAgeS === undefined ? undefined : Number(r.heartbeatAgeS),
		busy: r.busy,
		jobId: r.runningJobId
	}));
	rows.sort((a, b) => STATUS[a.status].rank - STATUS[b.status].rank || a.name.localeCompare(b.name));
	return {
		asOfMs: Number(reply.asOfMs),
		needsMe: rows.filter((r) => r.status === 'needs-me').length,
		rows
	};
}) satisfies PageServerLoad;

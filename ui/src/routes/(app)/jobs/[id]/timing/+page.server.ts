import { call, rpcOf } from '#lib/server/rpc.js';
import type { Stat } from '#lib/server/transcript.js';
import type { Status } from '#lib/status.js';
import type { PageServerLoad } from './$types';
import { parseTaskId } from './task-id.js';

/** One shell command in the breakdown table, job-relative ms. */
export interface TimingRow {
	readonly id: string;
	readonly command: string;
	readonly background: boolean;
	readonly startMs: number;
	readonly endMs: number | undefined;
	readonly durationMs: number;
	readonly exit: number | undefined;
	readonly endedBy: string | undefined;
	readonly status: Status;
}

/** Shell timing of one job plus the snapshot log of the selected task. */
export const load = (async ({ locals, params, url }) => {
	const reply = await call(rpcOf(locals).read().jobs.getJobTiming({ jobId: params.id }));
	const s = reply.summary;
	const summary: Stat[] =
		s === undefined
			? []
			: [
					{ label: 'Wall', value: String(s.wallMs) },
					{ label: 'API wait', value: String(s.apiWaitMs) },
					{ label: 'Tools', value: String(s.toolMs) },
					{ label: 'Shell', value: String(s.shellMs) },
					{ label: 'Idle', value: String(s.idleMs) },
					{ label: 'Overhead', value: String(s.overheadMs) }
				];
	const rows: TimingRow[] = reply.shellCommands.map((c) => ({
		id: c.id,
		command: c.command,
		background: c.background,
		startMs: Number(c.startedMs),
		endMs: c.endedMs === undefined ? undefined : Number(c.endedMs),
		durationMs: Number(c.durationMs),
		exit: c.exitCode,
		endedBy: c.endedBy,
		status: c.endedMs === undefined ? 'running' : c.exitCode === 0 ? 'done' : 'failed'
	}));
	const taskId = parseTaskId(url.searchParams.get('task'));
	const cmd = reply.shellCommands.find((c) => c.id === taskId);
	return {
		jobId: params.id,
		summary,
		rows,
		selected:
			cmd === undefined
				? undefined
				: { id: cmd.id, log: cmd.log, cut: cmd.logTruncated, live: cmd.endedMs === undefined }
	};
}) satisfies PageServerLoad;

import { call, rpcOf } from '#lib/server/rpc.js';
import { fromJobState, type Status } from '#lib/status.js';
import { JOBS_CAP, isFiltered, parseFilters, toRequest } from './filters.js';
import type { PageServerLoad } from './$types';

/** One row of the Jobs table. */
export interface JobRow {
	readonly id: string;
	readonly status: Status;
	readonly box: string;
	readonly repo: string;
	readonly createdMs: number;
	readonly durationS: number | undefined;
}

/** The caller's jobs, newest first, filtered on the server. */
export const load = (async ({ locals, url }) => {
	const filters = parseFilters(url.searchParams);
	const nowMs = Date.now();
	const reply = await call(rpcOf(locals, url).read().jobs.listJobsPage(toRequest(filters, nowMs)));
	const rows: JobRow[] = reply.jobs.map((j) => ({
		id: j.jobId,
		status: fromJobState(j.state),
		box: j.box,
		repo: j.repo,
		createdMs: Number(j.createdMs),
		durationS: j.durationS === undefined ? undefined : Number(j.durationS)
	}));
	return { filters, filtered: isFiltered(filters), capped: rows.length >= JOBS_CAP, nowMs, rows };
}) satisfies PageServerLoad;

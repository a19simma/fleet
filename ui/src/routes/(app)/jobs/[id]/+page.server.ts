import type { JobSummary } from '#lib/gen/fleet/v1/fleet_pb.js';
import { call, rpcOf } from '#lib/server/rpc.js';
import { seconds, stats, usd, type Stat } from '#lib/server/stats.js';
import { buildTranscript } from '#lib/server/transcript.js';
import { isHttpsUrl } from '#lib/safe-href.js';
import { STATUS, fromJobState } from '#lib/status.js';
import type { PageServerLoad } from './$types';
import { MAX_PAGES, PAGE_LIMIT } from './limits.js';

function summaryStats(s: JobSummary | undefined): Stat[] {
	if (s === undefined) return [];
	return stats([
		['Turns', s.turns?.toString()],
		['Duration', s.durationMs === undefined ? undefined : seconds(s.durationMs)],
		['Tool calls', s.toolCalls?.toString()],
		['Tool errors', s.toolErrors?.toString()],
		['Cost (est.)', s.costEstUsd === undefined ? undefined : usd(s.costEstUsd)],
		['Stop reason', s.stopReason]
	]);
}

/** One job with its bounded transcript. */
export const load = (async ({ locals, params, url }) => {
	const jobs = rpcOf(locals, url).read().jobs;
	const job = await call(jobs.getJob({ jobId: params.id }));
	const lines: string[] = [];
	let afterSeq = 0n;
	let done = false;
	let pages = 0;
	while (!done && pages < MAX_PAGES) {
		const reply = await call(jobs.readTranscript({ jobId: params.id, afterSeq, limit: PAGE_LIMIT }));
		pages++;
		const last = reply.chunks.at(-1);
		if (last !== undefined && last.seq <= afterSeq) break;
		for (const c of reply.chunks) {
			lines.push(c.text);
			afterSeq = c.seq;
		}
		done = reply.done || last === undefined;
	}
	const transcript = buildTranscript(lines);
	const pageCut = !done;
	const status = fromJobState(job.state);
	return {
		job: {
			id: job.jobId,
			status,
			repo: job.repo,
			baseRef: job.baseRef,
			branch: job.branch,
			phase: job.phase,
			progress: job.progress,
			error: job.error,
			prUrl: job.prUrl,
			prLink: job.prUrl !== undefined && isHttpsUrl(job.prUrl),
			createdMs: Number(job.createdAtMs),
			prompt: job.prompt
		},
		summary: summaryStats(job.summary),
		nowMs: Date.now(),
		raw: url.searchParams.get('raw') === '1',
		transcript: {
			...transcript,
			cut: transcript.cut || pageCut,
			cutText: transcript.cutText || (pageCut ? 'Transcript cut: the count of entries not shown is unknown.' : '')
		},
		empty:
			lines.length > 0
				? undefined
				: status === 'queued'
					? 'No transcript yet. The job has not started.'
					: STATUS[status].ended
						? 'The job ended without a transcript.'
						: 'No transcript yet.'
	};
}) satisfies PageServerLoad;

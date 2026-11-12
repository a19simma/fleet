import type { JobSummary } from '#lib/gen/fleet/v1/fleet_pb.js';
import { call, rpcOf } from '#lib/server/rpc.js';
import { buildTranscript, type Stat } from '#lib/server/transcript.js';
import { isHttpsUrl } from '#lib/safe-href.js';
import { fromJobState } from '#lib/status.js';
import type { PageServerLoad } from './$types';
import { MAX_PAGES, PAGE_LIMIT } from './limits.js';

function summaryStats(s: JobSummary | undefined): Stat[] {
	if (s === undefined) return [];
	const out: Stat[] = [];
	if (s.turns !== undefined) out.push({ label: 'Turns', value: String(s.turns) });
	if (s.durationMs !== undefined) out.push({ label: 'Duration', value: `${Math.round(Number(s.durationMs) / 1000)}s` });
	if (s.toolCalls !== undefined) out.push({ label: 'Tool calls', value: String(s.toolCalls) });
	if (s.toolErrors !== undefined) out.push({ label: 'Tool errors', value: String(s.toolErrors) });
	if (s.costEstUsd !== undefined) out.push({ label: 'Cost (est.)', value: `$${s.costEstUsd.toFixed(2)}` });
	if (s.stopReason !== undefined) out.push({ label: 'Stop reason', value: s.stopReason });
	return out;
}

/** One job with its bounded transcript. */
export const load = (async ({ locals, params, url }) => {
	const jobs = rpcOf(locals).read().jobs;
	const job = await call(jobs.getJob({ jobId: params.id }));
	const lines: string[] = [];
	let afterSeq = 0n;
	let done = false;
	let pages = 0;
	while (!done && pages < MAX_PAGES) {
		const reply = await call(jobs.readTranscript({ jobId: params.id, afterSeq, limit: PAGE_LIMIT }));
		pages++;
		for (const c of reply.chunks) {
			lines.push(c.text);
			afterSeq = c.seq;
		}
		done = reply.done || reply.chunks.length === 0;
	}
	const transcript = buildTranscript(lines);
	const pageCut = !done;
	const status = fromJobState(job.state);
	const ended = status === 'done' || status === 'failed' || status === 'lost' || status === 'inactive';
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
					: ended
						? 'The job ended without a transcript.'
						: 'No transcript yet.'
	};
}) satisfies PageServerLoad;

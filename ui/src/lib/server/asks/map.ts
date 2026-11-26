import { Code, ConnectError } from '@connectrpc/connect';
import type { AskState as WireState, AskSummary, AskVersion as WireVersion, GetAskReply } from '#lib/gen/fleet/v1/ask_pb.js';
import { AskKind as WireKind, AskState as WireStateEnum } from '#lib/gen/fleet/v1/ask_pb.js';
import type {
	Ask,
	AskBase,
	AskState,
	AskVersion,
	DecisionAsk,
	DecisionOption,
	DecisionSpec,
	EmbeddedDecision,
	ImageRef,
	Outcome,
	PlanSpec,
	PlanStep,
	Risk,
	StepEdit
} from '#lib/asks/types.js';

type Json = Record<string, unknown>;

function corrupt(): never {
	throw new ConnectError('ask data is malformed', Code.Internal);
}

function obj(v: unknown): Json {
	return typeof v === 'object' && v !== null && !Array.isArray(v) ? (v as Json) : corrupt();
}

function str(v: unknown): string {
	return typeof v === 'string' ? v : corrupt();
}

function optStr(v: unknown): string | undefined {
	return v === undefined || v === null ? undefined : str(v);
}

function arr(v: unknown): readonly unknown[] {
	return v === undefined ? [] : Array.isArray(v) ? v : corrupt();
}

function strs(v: unknown): readonly string[] {
	return arr(v).map(str);
}

function parse(text: string): Json {
	try {
		return obj(JSON.parse(text));
	} catch {
		return corrupt();
	}
}

function image(v: unknown, sizes: ReadonlyMap<string, { width: number; height: number }>): ImageRef | undefined {
	if (v === undefined || v === null) return undefined;
	const o = obj(v);
	const hash = str(o['hash']);
	const size = sizes.get(hash);
	return { hash, alt: str(o['alt']), width: size?.width ?? 0, height: size?.height ?? 0 };
}

function withImage<T extends object>(base: T, img: ImageRef | undefined): T & { readonly image?: ImageRef } {
	return img === undefined ? base : { ...base, image: img };
}

function decisionSpec(o: Json, sizes: Parameters<typeof image>[1]): DecisionSpec {
	const rec = optStr(o['recommended_key']);
	const def = optStr(o['default_key']);
	return {
		key: str(o['key']),
		question: str(o['question']),
		why: str(o['why']),
		options: arr(o['options']).map((raw): DecisionOption => {
			const opt = obj(raw);
			return withImage(
				{ key: str(opt['key']), label: str(opt['label']), detail: str(opt['detail']), consequence: str(opt['consequence']) },
				image(opt['image'], sizes)
			);
		}),
		...(rec === undefined ? {} : { recommendedKey: rec }),
		...(def === undefined ? {} : { defaultKey: def })
	};
}

function risk(v: unknown): Risk {
	switch (v) {
		case 'low':
			return 'low';
		case 'medium':
			return 'med';
		case 'high':
			return 'high';
		default:
			return corrupt();
	}
}

function planSpec(o: Json, sizes: Parameters<typeof image>[1]): PlanSpec {
	return {
		summary: str(o['summary']),
		steps: arr(o['steps']).map((raw): PlanStep => {
			const st = obj(raw);
			return withImage(
				{ key: str(st['key']), title: str(st['title']), detail: str(st['detail']), files: strs(st['files']), risk: risk(st['risk']) },
				image(st['image'], sizes)
			);
		}),
		sections: strs(o['sections']),
		risks: strs(o['risks']),
		openDecisions: arr(o['open_decisions']).map((raw): EmbeddedDecision => {
			const d = obj(raw);
			return { ...decisionSpec(d, sizes), affectsStepKeys: strs(d['affects_step_keys']) };
		})
	};
}

/** The UI outcome for a wire outcome JSON text. */
export function outcomeFromJson(text: string): Outcome {
	const o = parse(text);
	switch (o['outcome']) {
		case 'pick': {
			const note = optStr(o['note']);
			return { outcome: 'pick', key: str(o['key']), ...(note === undefined ? {} : { note }) };
		}
		case 'reroll': {
			const feedback = optStr(o['feedback']);
			return { outcome: 'reroll', ...(feedback === undefined ? {} : { feedback }) };
		}
		case 'dismiss':
			return { outcome: 'dismiss' };
		case 'expired': {
			const defaultKey = optStr(o['default_key']);
			return { outcome: 'expired', ...(defaultKey === undefined ? {} : { defaultKey }) };
		}
		case 'approve':
			return { outcome: 'approve' };
		case 'steer': {
			const text = optStr(o['text']);
			return {
				outcome: 'steer',
				stepEdits: arr(o['step_edits']).map((raw): StepEdit => {
					const e = obj(raw);
					const key = str(e['key']);
					if (e['action'] === 'edit') return { key, action: 'edit', text: str(e['text']) };
					return e['action'] === 'skip' ? { key, action: 'skip' } : { key, action: 'keep' };
				}),
				decisionAnswers: arr(o['decision_answers']).map((raw) => {
					const a = obj(raw);
					const note = optStr(a['note']);
					return { decisionKey: str(a['decision_key']), key: str(a['key']), ...(note === undefined ? {} : { note }) };
				}),
				...(text === undefined ? {} : { text })
			};
		}
		case 'reject': {
			const reason = optStr(o['reason']);
			return { outcome: 'reject', ...(reason === undefined ? {} : { reason }) };
		}
		default:
			return corrupt();
	}
}

/** The wire outcome JSON text for a UI outcome the user sends. */
export function outcomeToJson(outcome: Outcome): string {
	switch (outcome.outcome) {
		case 'steer':
			return JSON.stringify({
				outcome: 'steer',
				...(outcome.text === undefined ? {} : { text: outcome.text }),
				step_edits: outcome.stepEdits,
				decision_answers: outcome.decisionAnswers.map((a) => ({
					decision_key: a.decisionKey,
					key: a.key,
					...(a.note === undefined ? {} : { note: a.note })
				}))
			});
		case 'expired':
			return JSON.stringify({ outcome: 'expired' });
		default:
			return JSON.stringify(outcome);
	}
}

const STATES: ReadonlyMap<WireState, AskState> = new Map([
	[WireStateEnum.OPEN, 'open'],
	[WireStateEnum.REROLLING, 'rerolling'],
	[WireStateEnum.ANSWERED, 'answered'],
	[WireStateEnum.DISMISSED, 'dismissed'],
	[WireStateEnum.EXPIRED, 'expired'],
	[WireStateEnum.CANCELLED, 'cancelled']
]);

function state(s: WireState): AskState {
	return STATES.get(s) ?? corrupt();
}

function base(s: AskSummary, jobBox: string): AskBase {
	return {
		id: s.askId,
		jobId: s.jobId,
		jobName: s.jobId,
		box: jobBox,
		state: state(s.state),
		version: s.version,
		rerollCount: s.rerollCount,
		createdAtMs: Number(s.createdAtUnix) * 1000,
		expiresAtMs: Number(s.expiresAtUnix) * 1000,
		...(s.parentAskId === undefined ? {} : { parentId: s.parentAskId })
	};
}

function sizesOf(v: WireVersion): Parameters<typeof image>[1] {
	return new Map(v.images.map((i) => [i.hash, { width: i.width, height: i.height }]));
}

function versionOf(kind: 'decision' | 'plan', v: WireVersion): AskVersion {
	const spec = parse(v.specJson);
	const sizes = sizesOf(v);
	const outcome = v.outcomeJson === undefined ? {} : { outcome: outcomeFromJson(v.outcomeJson) };
	const head = { version: v.version, createdAtMs: Number(v.createdAtUnix) * 1000 };
	return kind === 'decision'
		? { ...head, kind, spec: decisionSpec(spec, sizes), ...outcome }
		: { ...head, kind, spec: planSpec(spec, sizes), ...outcome };
}

/**
 * Builds a UI {@link Ask} from a `GetAsk` reply.
 *
 * The newest version supplies the spec and the outcome; older versions become `history`. A plan's children pair with
 * its open decisions in order, since the server creates one child per decision in that order. `box` is the job's box.
 * Throws Internal when the reply does not parse.
 */
export function askFromReply(reply: GetAskReply, box: string): Ask {
	const summary = reply.ask ?? corrupt();
	const kind = summary.kind === WireKind.PLAN ? 'plan' : summary.kind === WireKind.DECISION ? 'decision' : corrupt();
	const mapped = [...reply.versions].sort((a, b) => a.version - b.version).map((v) => versionOf(kind, v));
	const newest = mapped.find((v) => v.version === summary.version) ?? corrupt();
	const history = mapped.filter((v) => v.version < summary.version);
	const head: AskBase = {
		...base(summary, box),
		...(reply.decidedBy === 'user' || reply.decidedBy === 'agent' ? { decidedBy: reply.decidedBy } : {})
	};
	const outcome = newest.outcome === undefined ? {} : { outcome: newest.outcome };
	if (newest.kind === 'decision') return { ...head, kind: 'decision', spec: newest.spec, history, ...outcome };
	const children = reply.children.flatMap((c, i): DecisionAsk[] => {
		const embedded = newest.spec.openDecisions[i] ?? corrupt();
		const spec: DecisionSpec = {
			key: embedded.key,
			question: embedded.question,
			why: embedded.why,
			options: embedded.options,
			...(embedded.recommendedKey === undefined ? {} : { recommendedKey: embedded.recommendedKey }),
			...(embedded.defaultKey === undefined ? {} : { defaultKey: embedded.defaultKey })
		};
		return [{ ...base(c, box), kind: 'decision', spec, history: [] }];
	});
	return { ...head, kind: 'plan', spec: newest.spec, history, children, ...outcome };
}

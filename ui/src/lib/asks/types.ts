/** Ask domain types as the UI reads them (ADR-0101). Spec and outcome JSON mirror `fleet_core::ask`. */

/** An ask kind. */
export type AskKind = 'decision' | 'plan';

/** The server-side state of an ask. */
export type AskState = 'open' | 'rerolling' | 'answered' | 'dismissed' | 'expired' | 'cancelled' | 'superseded';

/** A validated image reference on an option or a step, with the sizes the server read from its header. */
export interface ImageRef {
	readonly hash: string;
	readonly alt: string;
	readonly width: number;
	readonly height: number;
}

/** One option of a decision. */
export interface DecisionOption {
	readonly key: string;
	readonly label: string;
	readonly detail: string;
	readonly consequence: string;
	readonly image?: ImageRef;
	readonly caption?: string;
}

/** A decision spec. */
export interface DecisionSpec {
	readonly key: string;
	readonly question: string;
	readonly why: string;
	readonly options: readonly DecisionOption[];
	readonly recommendedKey?: string;
	readonly defaultKey?: string;
}

/** A step risk. */
export type Risk = 'low' | 'med' | 'high';

/** One step of a plan. */
export interface PlanStep {
	readonly key: string;
	readonly title: string;
	readonly detail: string;
	readonly files: readonly string[];
	readonly risk: Risk;
	readonly image?: ImageRef;
}

/** A decision embedded in a plan. */
export interface EmbeddedDecision extends DecisionSpec {
	readonly affectsStepKeys: readonly string[];
}

/** A plan spec. */
export interface PlanSpec {
	readonly summary: string;
	readonly steps: readonly PlanStep[];
	readonly sections: readonly string[];
	readonly risks: readonly string[];
	readonly openDecisions: readonly EmbeddedDecision[];
}

/** A step mark chosen while steering. */
export type StepMark = { readonly action: 'keep' } | { readonly action: 'skip' } | { readonly action: 'edit'; readonly text: string };

/** One step edit of a steer outcome. */
export type StepEdit = { readonly key: string } & StepMark;

/** An answer to an embedded decision. */
export interface DecisionAnswer {
	readonly decisionKey: string;
	readonly key: string;
	readonly note?: string;
}

/** An outcome the user sends, or the server records. */
export type Outcome =
	| { readonly outcome: 'pick'; readonly key: string; readonly note?: string }
	| { readonly outcome: 'reroll'; readonly feedback?: string }
	| { readonly outcome: 'dismiss' }
	| { readonly outcome: 'expired'; readonly defaultKey?: string }
	| { readonly outcome: 'approve' }
	| {
			readonly outcome: 'steer';
			readonly text?: string;
			readonly stepEdits: readonly StepEdit[];
			readonly decisionAnswers: readonly DecisionAnswer[];
	  }
	| { readonly outcome: 'reject'; readonly reason?: string };

/** One stored version of an ask. */
export type AskVersion =
	| {
			readonly version: number;
			readonly createdAtMs: number;
			readonly kind: 'decision';
			readonly spec: DecisionSpec;
			readonly outcome?: Outcome;
	  }
	| { readonly version: number; readonly createdAtMs: number; readonly kind: 'plan'; readonly spec: PlanSpec; readonly outcome?: Outcome };

/** Fields every ask carries. */
export interface AskBase {
	readonly id: string;
	readonly jobId: string;
	readonly jobName: string;
	readonly box: string;
	readonly state: AskState;
	readonly version: number;
	readonly rerollCount: number;
	readonly createdAtMs: number;
	readonly expiresAtMs: number;
	readonly parentId?: string;
	readonly decidedBy?: 'user' | 'agent';
}

/** A decision ask. */
export interface DecisionAsk extends AskBase {
	readonly kind: 'decision';
	readonly spec: DecisionSpec;
	readonly outcome?: Outcome;
	readonly history: readonly AskVersion[];
}

/** A plan ask with its child decisions. */
export interface PlanAsk extends AskBase {
	readonly kind: 'plan';
	readonly spec: PlanSpec;
	readonly outcome?: Outcome;
	readonly history: readonly AskVersion[];
	readonly children: readonly DecisionAsk[];
}

/** An ask as the pages show it. */
export type Ask = DecisionAsk | PlanAsk;

/** Most rerolls of one ask. */
export const MAX_REROLLS = 3;

/** Longest steering note, in chars. */
export const MAX_STEER_CHARS = 500;

/** Longest per-step edit instruction, in chars. */
export const MAX_EDIT_CHARS = 300;

/** Longest reject reason, in chars. */
export const MAX_REJECT_REASON_CHARS = 200;

/** Longest reroll note, in chars. */
export const MAX_FEEDBACK_CHARS = 500;

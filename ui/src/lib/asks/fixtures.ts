import type { Ask, DecisionAsk, DecisionOption, DecisionSpec, ImageRef, PlanAsk, PlanStep } from './types.js';

const MIN = 60_000;

/** A 64-digit hash whose first digits pick the fixture image colour. */
export function fixtureHash(seed: number): string {
	const h = (seed * 2654435761) >>> 0;
	return h.toString(16).padStart(8, '0').repeat(8);
}

function img(seed: number, alt: string, width = 640, height = 400): ImageRef {
	return { hash: fixtureHash(seed), alt, width, height };
}

function opt(key: string, label: string, detail: string, extra: Partial<DecisionOption> = {}): DecisionOption {
	return { key, label, detail, consequence: `Choosing ${label} takes effect on the next run.`, ...extra };
}

function decision(id: string, now: number, spec: DecisionSpec, extra: Partial<DecisionAsk> = {}): DecisionAsk {
	return {
		id,
		kind: 'decision',
		jobId: 'j-100',
		jobName: 'migrate-uploader',
		box: 'build-box',
		state: 'open',
		version: 1,
		rerollCount: 0,
		createdAtMs: now - 5 * MIN,
		expiresAtMs: now + 25 * MIN,
		spec,
		history: [],
		...extra
	};
}

const [S1, S2, S3, S4, S5, S6] = [
	{ key: 's1', title: 'Extract uploader', detail: 'Move upload code into its own module.', files: ['a.rs', 'b.rs'], risk: 'low' },
	{
		key: 's2',
		title: 'Add retry to uploader',
		detail: 'Retry transient failures with backoff.',
		files: ['up.rs', 'retry.rs', 'cfg.rs'],
		risk: 'high'
	},
	{ key: 's3', title: 'Backoff config', detail: 'Expose the backoff in config.', files: ['cfg.rs'], risk: 'med' },
	{ key: 's4', title: 'Migrate callers', detail: 'Switch callers to the new module.', files: ['x.rs', 'y.rs'], risk: 'med' },
	{ key: 's5', title: 'Update tests', detail: 'Cover retry and config.', files: ['t.rs'], risk: 'low' },
	{ key: 's6', title: 'Remove old path', detail: 'Delete the old upload code.', files: ['old.rs'], risk: 'low' }
] as const satisfies readonly PlanStep[];

/** The fixture steps of the sample plan. */
export const PLAN_STEPS: readonly PlanStep[] = [S1, S2, S3, S4, S5, S6];

/** Builds the fixture asks relative to `now`. */
export function fixtureAsks(now: number): Ask[] {
	const textDecision = decision('d-text', now, {
		key: 'retry',
		question: 'Which retry strategy should the uploader use?',
		why: 'The upload test is flaky and the job found three ways to retry.',
		options: [
			opt('a', 'Fixed delay', 'Retry every second, five times.'),
			opt('b', 'Exponential backoff', 'Double the delay each time, with jitter.'),
			opt('c', 'Circuit breaker', 'Stop retrying after three failures in a row.')
		],
		recommendedKey: 'b'
	});

	const pair = decision(
		'd-pair',
		now,
		{
			key: 'btn',
			question: 'Which primary button style fits the console?',
			why: 'The designer made two variants of the button.',
			options: [
				opt('a', 'Filled', 'Solid link colour.', {
					image: img(11, 'A filled blue button reading Save', 320, 360),
					caption: 'Filled, 40px'
				}),
				opt('b', 'Outlined', 'Border only.', { image: img(12, 'An outlined button reading Save', 320, 360), caption: 'Outlined, 40px' })
			],
			recommendedKey: 'a'
		},
		{ createdAtMs: now - 4 * MIN }
	);

	const wide = decision(
		'd-wide',
		now,
		{
			key: 'tbl',
			question: 'Which table density reads best?',
			why: 'Tables are wide, so the designer made two stacked layouts.',
			options: [
				opt('a', 'Dense', 'Rows of 28px.', { image: img(21, 'A dense table with 28px rows', 800, 400), caption: 'Dense table, 28px rows' }),
				opt('b', 'Roomy', 'Rows of 44px.', { image: img(22, 'A roomy table with 44px rows', 800, 400), caption: 'Roomy table, 44px rows' })
			]
		},
		{ createdAtMs: now - 3 * MIN }
	);

	const three = decision(
		'd-three',
		now,
		{
			key: 'hdr',
			question: 'Which header layout do you want?',
			why: 'Three variants came out of the first round.',
			options: ['a', 'b', 'c'].map((k, i) =>
				opt(k, `Header ${k.toUpperCase()}`, 'A header layout.', {
					image: img(30 + i, `Header layout variant ${k.toUpperCase()}`, 800, 480),
					caption: `Variant ${k.toUpperCase()}`
				})
			),
			recommendedKey: 'c'
		},
		{ createdAtMs: now - 2 * MIN }
	);

	const six = decision(
		'd-six',
		now,
		{
			key: 'ico',
			question: 'Which icon set should the tab bar use?',
			why: 'Six candidate sets, one has to ship.',
			options: ['a', 'b', 'c', 'd', 'e', 'f'].slice(0, 5).map((k, i) =>
				opt(k, `Icons ${k.toUpperCase()}`, 'An icon set.', {
					image: img(40 + i, `Tab bar icons, set ${k.toUpperCase()}`, 600, 400),
					caption: `Set ${k.toUpperCase()}`
				})
			)
		},
		{ createdAtMs: now - 1 * MIN }
	);

	const childA = decision(
		'd-child-1',
		now,
		{
			key: 'q1',
			question: 'Keep the old upload path behind a flag?',
			why: 'Step s6 removes it.',
			options: [opt('a', 'Keep it', 'Behind a flag for a week.'), opt('b', 'Remove it', 'Delete in this plan.')],
			recommendedKey: 'b'
		},
		{ parentId: 'p-plan', version: 2 }
	);
	const childB = decision(
		'd-child-2',
		now,
		{
			key: 'q2',
			question: 'Backoff ceiling?',
			why: 'Step s3 needs a number.',
			options: [opt('a', '30 seconds', 'Short.'), opt('b', '5 minutes', 'Long.')]
		},
		{ parentId: 'p-plan', version: 2 }
	);

	const plan: PlanAsk = {
		id: 'p-plan',
		kind: 'plan',
		jobId: 'j-100',
		jobName: 'migrate-uploader',
		box: 'build-box',
		state: 'open',
		version: 2,
		rerollCount: 1,
		createdAtMs: now - 6 * MIN,
		expiresAtMs: now + 2 * 60 * MIN,
		spec: {
			summary: 'Split the uploader into its own module, add retry with backoff and migrate callers.',
			steps: PLAN_STEPS,
			sections: ['Approach: extract first, then change behaviour.', 'Rollout: one release, old path removed at the end.'],
			risks: ['Retries can double-send a partial upload.', 'Backoff config changes defaults.'],
			openDecisions: [
				{ ...childA.spec, affectsStepKeys: ['s6'] },
				{ ...childB.spec, affectsStepKeys: ['s3'] }
			]
		},
		history: [
			{
				version: 1,
				kind: 'plan',
				createdAtMs: now - 20 * MIN,
				spec: {
					summary: 'Split the uploader and add retry.',
					steps: [
						{ ...S1 },
						{ ...S2, risk: 'med', detail: 'Retry transient failures.' },
						{ ...S4 },
						{ key: 's7', title: 'Write docs', detail: 'Document it.', files: ['d.md'], risk: 'low' }
					],
					sections: ['Approach: extract first, then change behaviour.'],
					risks: ['Retries can double-send a partial upload.'],
					openDecisions: []
				},
				outcome: { outcome: 'reroll', feedback: 'Add tests and backoff.' }
			}
		],
		children: [childA, childB]
	};

	const answered = decision(
		'd-done',
		now,
		{
			key: 'old',
			question: 'Use the vendored crate?',
			why: 'It saves a download.',
			options: [opt('a', 'Vendored', 'Use it.'), opt('b', 'Registry', 'Download it.')]
		},
		{
			state: 'answered',
			outcome: { outcome: 'pick', key: 'b' },
			decidedBy: 'user',
			createdAtMs: now - 3 * 60 * MIN,
			expiresAtMs: now - 2 * 60 * MIN
		}
	);

	const expired = decision(
		'd-expired',
		now,
		{
			key: 'exp',
			question: 'Rename the module?',
			why: 'The name is vague.',
			options: [opt('a', 'Rename', 'Rename it.'), opt('b', 'Keep', 'Keep the name.')]
		},
		{ state: 'expired', outcome: { outcome: 'expired' }, createdAtMs: now - 2 * 60 * MIN, expiresAtMs: now - 90 * MIN }
	);

	return [textDecision, pair, wide, three, six, plan, answered, expired];
}

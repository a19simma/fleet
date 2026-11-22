<!--
@component
The Details tabs of a plan: Steps, Sections, Risks and Versions with the version diff. A tablist with roving tabindex.
-->
<script lang="ts">
	import { RISK, riskSummary } from '#lib/asks/plan.js';
	import type { PlanAsk, PlanSpec, StepMark } from '#lib/asks/types.js';
	import { absolute } from '#lib/time.js';
	import VersionDiff from './VersionDiff.svelte';

	export type PlanTab = 'steps' | 'sections' | 'risks' | 'versions';

	interface Props {
		ask: PlanAsk;
		tab: PlanTab;
		marks: ReadonlyMap<string, StepMark>;
		onstep?: (key: string) => void;
	}

	let { ask, tab = $bindable(), marks, onstep }: Props = $props();

	const TABS: readonly { id: PlanTab; label: string }[] = [
		{ id: 'steps', label: 'Steps' },
		{ id: 'sections', label: 'Sections' },
		{ id: 'risks', label: 'Risks' },
		{ id: 'versions', label: 'Versions' }
	];

	interface Version {
		readonly version: number;
		readonly spec: PlanSpec;
		readonly createdAtMs: number;
		readonly note: string | undefined;
		readonly current: boolean;
	}

	const versions = $derived<Version[]>([
		{ version: ask.version, spec: ask.spec, createdAtMs: ask.createdAtMs, note: undefined, current: true },
		...[...ask.history]
			.filter((h) => h.kind === 'plan')
			.sort((a, b) => b.version - a.version)
			.map((h) => ({
				version: h.version,
				spec: h.spec as PlanSpec,
				createdAtMs: h.createdAtMs,
				note: h.outcome?.outcome === 'reroll' ? h.outcome.feedback : undefined,
				current: false
			}))
	]);
	let baseVersion = $state<number | undefined>(undefined);
	let viewing = $state<number | undefined>(undefined);
	const base = $derived(versions.find((v) => v.version === (baseVersion ?? versions[1]?.version)));
	const viewed = $derived(versions.find((v) => v.version === viewing));

	function onkey(e: KeyboardEvent): void {
		const i = TABS.findIndex((t) => t.id === tab);
		let n: number;
		if (e.key === 'ArrowRight') n = (i + 1) % TABS.length;
		else if (e.key === 'ArrowLeft') n = (i + TABS.length - 1) % TABS.length;
		else if (e.key === 'Home') n = 0;
		else if (e.key === 'End') n = TABS.length - 1;
		else return;
		e.preventDefault();
		const next = TABS[n];
		if (next === undefined) return;
		tab = next.id;
		document.getElementById(`tab-${next.id}`)?.focus();
	}

	function markWord(m: StepMark | undefined): string {
		return m?.action === 'skip' ? 'Skipped' : m?.action === 'edit' ? 'Edited' : '';
	}
</script>

<div role="tablist" aria-label="Plan details" class="flex border-b border-line">
	{#each TABS as t (t.id)}
		<button
			type="button"
			role="tab"
			id="tab-{t.id}"
			aria-selected={tab === t.id}
			aria-controls="panel-{t.id}"
			tabindex={tab === t.id ? 0 : -1}
			class="min-h-11 flex-1 border-b-2 px-2 {tab === t.id ? 'border-link font-medium text-link' : 'border-transparent text-muted'}"
			onkeydown={onkey}
			onclick={() => (tab = t.id)}>{t.label}</button
		>
	{/each}
</div>

<div role="tabpanel" id="panel-{tab}" aria-labelledby="tab-{tab}" class="pt-3">
	{#if tab === 'steps'}
		<ul>
			{#each ask.spec.steps as s (s.key)}
				{@const m = marks.get(s.key)}
				<li>
					<button
						type="button"
						class="flex min-h-11 w-full items-center gap-2 text-start hover:bg-hover"
						disabled={onstep === undefined}
						onclick={() => onstep?.(s.key)}
					>
						<span class="w-7 font-mono text-meta">{s.key}</span>
						<span class="min-w-0 flex-1 truncate {m?.action === 'skip' ? 'line-through' : ''}">{s.title}</span>
						{#if markWord(m) !== ''}<span class="text-small text-muted">{markWord(m)}</span>{/if}
						<span class="text-small {RISK[s.risk].tone}"><span aria-hidden="true">{RISK[s.risk].glyph} </span>{RISK[s.risk].word}</span>
					</button>
				</li>
			{/each}
		</ul>
	{:else if tab === 'sections'}
		{#each ask.spec.sections as sec, i (i)}
			<details class="border-b border-line">
				<summary class="flex min-h-11 cursor-pointer items-center">{sec.split(/[:.]/)[0]}</summary>
				<p class="pb-3 whitespace-pre-line">{sec}</p>
			</details>
		{/each}
		{#if ask.spec.sections.length === 0}<p class="text-muted">No sections.</p>{/if}
	{:else if tab === 'risks'}
		<p class="text-small text-muted">{riskSummary(ask.spec.steps)}</p>
		<ul class="mt-2 space-y-2">
			{#each ask.spec.risks as r, i (i)}<li class="rounded-field border border-line p-3">{r}</li>{/each}
		</ul>
		<h3 class="mt-4 font-medium">Steps by risk</h3>
		<ul class="mt-1">
			{#each ask.spec.steps as s (s.key)}
				<li class="flex min-h-11 items-center gap-2">
					<span class="w-7 font-mono text-meta">{s.key}</span>
					<span class={RISK[s.risk].tone}><span aria-hidden="true">{RISK[s.risk].glyph} </span>{RISK[s.risk].word}</span>
				</li>
			{/each}
		</ul>
	{:else}
		<ul class="space-y-2" data-testid="versions">
			{#each versions as v (v.version)}
				<li class="rounded-field border border-line p-3">
					<p class="flex flex-wrap items-center gap-2">
						<span class="font-medium">v{v.version}</span>
						<span class="text-small text-muted">{v.current ? 'Current' : 'Superseded'} · {absolute(v.createdAtMs)}</span>
					</p>
					{#if v.note !== undefined}<p class="text-small">Note: {v.note}</p>{/if}
					<div class="mt-1 flex gap-2">
						<button
							type="button"
							class="min-h-11 rounded-field border border-line px-3 hover:bg-hover"
							onclick={() => (viewing = v.version)}>View v{v.version}</button
						>
						{#if !v.current}
							<button
								type="button"
								class="min-h-11 rounded-field border border-line px-3 hover:bg-hover"
								onclick={() => (baseVersion = v.version)}>Compare v{v.version}</button
							>
						{/if}
					</div>
				</li>
			{/each}
		</ul>
		{#if viewed !== undefined}
			<h3 class="mt-4 font-medium">Steps of v{viewed.version}</h3>
			<ul>
				{#each viewed.spec.steps as s (s.key)}
					<li class="flex min-h-11 items-center gap-2">
						<span class="w-7 font-mono text-meta">{s.key}</span>{s.title}
					</li>
				{/each}
			</ul>
		{/if}
		{#if base !== undefined}
			<div class="mt-4">
				<label class="text-small font-medium" for="compare-base">Compare with</label>
				<select
					id="compare-base"
					class="ms-2 min-h-11 rounded-field border border-line bg-sunken px-2"
					value={base.version}
					onchange={(e) => (baseVersion = Number(e.currentTarget.value))}
				>
					{#each versions.filter((x) => !x.current) as v (v.version)}<option value={v.version}>v{v.version}</option>{/each}
				</select>
				<h3 class="mt-3 font-medium">v{ask.version} against v{base.version}</h3>
				<VersionDiff base={base.spec} next={ask.spec} />
			</div>
		{/if}
	{/if}
</div>

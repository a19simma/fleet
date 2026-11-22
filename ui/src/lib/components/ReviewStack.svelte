<!--
@component
The full-screen review stack: header, progress, the top card with its swipe surface, undo toasts and the action bar.
Every gesture has a button and a key.
-->
<script lang="ts">
	import { onMount, tick } from 'svelte';
	import type { BarAction } from '#lib/asks/bar.js';
	import { deadline, deadlineUrgent, letter } from '#lib/asks/format.js';
	import { isImageChoice } from '#lib/asks/images.js';
	import { lockReason } from '#lib/asks/plan.js';
	import { pickOutcome, rejectOutcome, steerOutcome } from '#lib/asks/outcome.js';
	import type { ReviewSession } from '#lib/asks/review.svelte.js';
	import { swipe } from '#lib/asks/swipe.js';
	import type { Commit } from '#lib/asks/gesture.js';
	import ActionBar from './ActionBar.svelte';
	import DecisionCard from './DecisionCard.svelte';
	import DecisionDetails from './DecisionDetails.svelte';
	import Notice from './Notice.svelte';
	import PlanCard from './PlanCard.svelte';
	import PlanTabs, { type PlanTab } from './PlanTabs.svelte';
	import RejectSheet from './RejectSheet.svelte';
	import Sheet from './Sheet.svelte';
	import SteerSheet from './SteerSheet.svelte';
	import StepSheet from './StepSheet.svelte';
	import RerollSheet from './RerollSheet.svelte';
	import UndoToast from './UndoToast.svelte';

	interface Props {
		session: ReviewSession;
		nowMs: number;
	}

	let { session, nowMs }: Props = $props();

	let now = $state(0);
	let hydrated = $state(false);
	let offline = $state(false);
	let overlay = $state<Commit>('none');
	let details = $state(false);
	let rerolling = $state(false);
	let announce = $state('');
	let imageSelected = $state<string | undefined>(undefined);
	let steering = $state(false);
	let rejecting = $state(false);
	let planDetails = $state(false);
	let planTab = $state<PlanTab>('steps');
	let stepKey = $state<string | undefined>(undefined);
	let cardEl: HTMLElement | undefined = $state();
	let handleEl: HTMLElement | undefined = $state();

	const current = $derived(session.current);
	const decision = $derived(current?.kind === 'decision' ? current : undefined);
	const plan = $derived(current?.kind === 'plan' ? current : undefined);
	const planOf = $derived(session.scope === undefined ? undefined : session.items.find((i) => i.id === session.scope));
	const draft = $derived(plan === undefined ? undefined : session.draftFor(plan));
	const blocking = $derived(plan === undefined || draft === undefined ? [] : session.blocking(plan, draft.markMap));
	const locked = $derived(blocking.length > 0);
	const record = $derived(current === undefined ? undefined : session.answers[current.id]);
	const held = $derived(Object.values(session.answers).filter((r) => r.status === 'held'));
	const busy = $derived(record?.status === 'rerolling' || current?.state === 'rerolling');
	const imageMode = $derived(decision !== undefined && isImageChoice(decision));
	const focusedKey = $derived(decision === undefined ? undefined : imageMode ? imageSelected : session.focusedKey(decision));
	const out = $derived(decision !== undefined && !imageMode && session.outOfOptions(decision));
	const focusedIndex = $derived(decision?.spec.options.findIndex((o) => o.key === focusedKey) ?? -1);
	const focusedLetter = $derived(focusedIndex < 0 ? '' : letter(focusedIndex));
	const left = $derived(current === undefined ? 0 : session.rerollsLeft(current));
	const urgent = $derived(current !== undefined && deadlineUrgent(current.expiresAtMs, now));

	onMount(() => {
		now = nowMs;
		hydrated = true;
		offline = !navigator.onLine;
		session.restoreDeferred();
		const tickId = setInterval(() => (now = Date.now()), 30_000);
		const on = (): void => {
			offline = false;
			announce = 'Back online.';
		};
		const off = (): void => {
			offline = true;
			announce = 'Offline. Answers paused.';
		};
		const hide = (): void => session.flush();
		addEventListener('online', on);
		addEventListener('offline', off);
		addEventListener('pagehide', hide);
		return () => {
			clearInterval(tickId);
			removeEventListener('online', on);
			removeEventListener('offline', off);
			removeEventListener('pagehide', hide);
			session.destroy();
		};
	});

	let lastArrivals = 0;
	$effect(() => {
		if (session.arrivals > lastArrivals) {
			announce = `${session.arrivals - lastArrivals} new item${session.arrivals - lastArrivals === 1 ? '' : 's'}`;
			lastArrivals = session.arrivals;
		}
	});

	let lastUrgent = false;
	$effect(() => {
		if (urgent && !lastUrgent) announce = 'Deadline in under 5 minutes.';
		lastUrgent = urgent;
	});

	let lastId: string | undefined;
	$effect(() => {
		const id = current?.id;
		if (id === lastId) return;
		lastId = id;
		imageSelected = undefined;
		void tick().then(() => {
			const a = document.activeElement;
			if (id !== undefined && (a === document.body || a === null)) document.getElementById(`q-${id}`)?.focus();
		});
	});

	let lastHeld = 0;
	$effect(() => {
		const n = held.length;
		const dropped = n < lastHeld;
		lastHeld = n;
		if (!dropped) return;
		void tick().then(() => {
			const a = document.activeElement;
			const id = current?.id;
			if (id !== undefined && (a === document.body || a === null)) document.getElementById(`q-${id}`)?.focus();
		});
	});

	async function focusUndo(): Promise<void> {
		await tick();
		document.querySelector<HTMLElement>('[data-testid=undo-toast] button')?.focus();
	}

	function accept(keyboard = false): void {
		if (decision === undefined || focusedKey === undefined || offline || busy) return;
		const built = pickOutcome(focusedKey);
		if (!built.ok) return;
		const label = `Accepted ${focusedLetter}`;
		session.answer(decision, built.outcome, label);
		announce = `${label}. Undo available for 6 seconds.`;
		if (keyboard) void focusUndo();
	}

	function reject(): void {
		if (imageMode) return;
		if (plan !== undefined) {
			rejecting = true;
			return;
		}
		if (decision === undefined || out) return;
		const l = focusedLetter;
		session.rejectOption(decision);
		announce = session.outOfOptions(decision) ? 'No more options.' : `Option ${l} rejected.`;
	}

	function approvePlan(keyboard = false): void {
		if (plan === undefined || draft === undefined || offline || busy) return;
		if (locked) {
			announce = `Approve is locked. ${lockReason(blocking.length) ?? ''}`;
			return;
		}
		const answers = session.childAnswers(plan);
		const staged = draft.hasContent || answers.length > 0;
		const built = staged ? steerOutcome(draft.note, draft.edits(), answers) : ({ ok: true, outcome: { outcome: 'approve' } } as const);
		if (!built.ok) return;
		const label = staged ? 'Approved with steering' : 'Approved';
		steering = false;
		session.answer(plan, built.outcome, label);
		announce = `${label}. Undo available for 6 seconds.`;
		if (keyboard) void focusUndo();
	}

	function confirmReject(reason: string): void {
		const ask = plan;
		rejecting = false;
		if (ask === undefined) return;
		const built = rejectOutcome(reason);
		if (!built.ok) return;
		session.answer(ask, built.outcome, 'Rejected');
		announce = 'Rejected. Undo available for 6 seconds.';
		void focusUndo();
	}

	function openDecisions(): void {
		if (plan === undefined) return;
		session.openChildren(plan.id);
		announce = 'Opening the open decisions.';
	}

	function backToPlan(): void {
		session.closeChildren();
		announce = 'Back to the plan.';
	}

	async function steerReroll(): Promise<void> {
		const ask = plan;
		if (ask === undefined || draft === undefined) return;
		steering = false;
		announce = 'Asking the job for a new plan.';
		await session.reroll(ask, draft.note);
		if (session.answers[ask.id] === undefined) announce = 'New plan ready.';
	}

	function defer(): void {
		if (current === undefined) return;
		session.defer(current.id);
		announce = 'Deferred to the end of the stack.';
	}

	async function confirmReroll(note: string): Promise<void> {
		const ask = current;
		rerolling = false;
		if (ask === undefined) return;
		announce = 'Asking the job for new options.';
		await session.reroll(ask, note);
		if (session.answers[ask.id] === undefined) announce = 'New options ready.';
	}

	function commit(c: Commit): void {
		if (c === 'right') {
			if (imageMode) announce = 'Use the Choose button to confirm an image.';
			else if (plan === undefined) accept();
			else approvePlan();
		} else if (c === 'left') {
			if (plan === undefined) reject();
			else rerolling = true;
		} else if (c === 'up') details = true;
		else if (c === 'down') defer();
	}

	function key(e: KeyboardEvent): void {
		const t = e.target;
		if (t instanceof HTMLElement && t.closest('input,textarea,select,[contenteditable=true]') !== null) return;
		if (e.ctrlKey || e.metaKey || e.altKey || details || rerolling || steering || rejecting || planDetails || stepKey !== undefined) return;
		const interactive = t instanceof HTMLElement && t.closest('button,a') !== null;
		const k = e.key.toLowerCase();
		if (k === 'z') {
			const latest = held.at(-1);
			if (latest !== undefined) session.undo(latest.id);
		} else if (current === undefined || busy) return;
		else if (e.key === 'Enter' && !interactive) {
			if (plan === undefined) accept(true);
			else approvePlan(true);
		} else if (e.key === 'Backspace' || k === 'x') reject();
		else if (k === 'd') {
			if (plan === undefined) details = true;
			else planDetails = true;
		} else if (k === 'v' && plan !== undefined) {
			planTab = 'versions';
			planDetails = true;
		} else if (k === 's' && plan !== undefined && !e.shiftKey) steering = true;
		else if (k === 's') defer();
		else if (k === 'r' && left > 0) rerolling = true;
		else if (decision !== undefined && /^[1-9]$/.test(e.key)) {
			const o = decision.spec.options[Number(e.key) - 1];
			if (o !== undefined && imageMode) imageSelected = o.key;
			else if (o !== undefined) session.focus(decision.id, o.key);
		} else return;
		e.preventDefault();
	}

	const actions = $derived.by((): BarAction[] => {
		if (current === undefined) return [];
		if (plan !== undefined)
			return [
				{ id: 'reject', label: 'Reject', glyph: '✕', width: 'w-[76px]', disabled: busy, onclick: reject },
				{
					id: 'reroll',
					label: 'Reroll',
					glyph: '↻',
					aria: left === 0 ? 'Reroll plan, no rerolls left' : 'Reroll plan',
					width: 'w-[76px]',
					disabled: left === 0 || offline || busy,
					reason: left === 0 ? 'No rerolls left' : 'Offline',
					onclick: () => (rerolling = true)
				},
				{ id: 'steer', label: 'Steer', glyph: '✎', width: 'w-[76px]', disabled: busy, onclick: () => (steering = true) },
				{
					id: 'approve',
					label: 'Approve',
					glyph: '✓',
					primary: true,
					width: 'w-[106px]',
					disabled: offline || busy || locked,
					reason: offline ? 'Offline. Answers paused.' : (lockReason(blocking.length) ?? 'Waiting for the job.'),
					onclick: () => approvePlan()
				}
			];
		const reroll: BarAction = {
			id: 'reroll',
			label: left === 3 ? 'Reroll' : `Reroll ${3 - left} of 3`,
			glyph: '↻',
			aria: left === 0 ? 'Reroll options, no rerolls left' : left === 3 ? 'Reroll options' : `Reroll options, ${3 - left} of 3 used`,
			disabled: left === 0 || offline || busy,
			reason: left === 0 ? 'No rerolls left' : 'Offline',
			width: 'w-14',
			onclick: () => (rerolling = true)
		};
		if (imageMode)
			return [
				{ id: 'defer', label: 'Defer', glyph: '↓', width: 'w-24', onclick: defer },
				{ ...reroll, label: 'Reroll', width: 'w-28' },
				{
					id: 'accept',
					label: focusedKey === undefined ? 'Choose' : `Choose ${focusedLetter}`,
					glyph: '✓',
					aria: focusedKey === undefined ? 'Choose an option first' : `Choose ${focusedLetter}`,
					primary: true,
					width: 'w-40',
					disabled: offline || busy || focusedKey === undefined,
					reason: offline ? 'Offline. Answers paused.' : focusedKey === undefined ? 'Select an image first' : 'Waiting for the job.',
					onclick: () => accept()
				}
			];
		if (out)
			return [
				{ id: 'defer', label: 'Defer', glyph: '↓', width: 'w-28', onclick: defer },
				{ ...reroll, label: 'Reroll', width: 'w-28', primary: true }
			];
		return [
			{ id: 'reject', label: 'Reject', glyph: '✕', aria: `Reject ${focusedLetter}`, width: 'w-[120px]', disabled: busy, onclick: reject },
			{ ...reroll, label: left === 3 ? '' : `${3 - left}/3` },
			{
				id: 'accept',
				label: `Accept ${focusedLetter}`,
				glyph: '✓',
				aria: `Accept ${focusedLetter}`,
				primary: true,
				width: 'w-40',
				disabled: offline || busy,
				reason: offline ? 'Offline. Answers paused.' : 'Waiting for the job.',
				onclick: () => accept()
			}
		];
	});

	const OVERLAY: Record<Exclude<Commit, 'none'>, { text: string; tone: string }> = {
		right: { text: '✓ Accept', tone: 'bg-accept/25' },
		left: { text: '✕ Reject', tone: 'bg-reject/25' },
		up: { text: '↑ Details', tone: 'bg-info/25' },
		down: { text: '↓ Defer', tone: 'bg-defer/25' }
	};
</script>

<svelte:window onkeydown={key} />

<div class="fixed inset-0 z-20 flex flex-col overscroll-contain bg-surface text-fg" data-testid="review" data-hydrated={hydrated}>
	<header class="flex min-h-14 items-center justify-between gap-2 border-b border-line px-4 pt-[env(safe-area-inset-top)]">
		<a href="/decisions" class="flex min-h-11 items-center gap-1" data-testid="back">‹ Inbox</a>
		<span data-testid="position" class="tabular-nums">
			{#if session.shownTotal === 0}Nothing waiting{:else}{session.position} of {session.shownTotal}{/if}
		</span>
		<span class="tabular-nums {urgent ? 'text-warning' : 'text-muted'}">
			{#if current !== undefined}{#if urgent}<span aria-hidden="true">▲ </span>{/if}{deadline(current.expiresAtMs, now || nowMs)}{/if}
		</span>
	</header>
	{#if session.total > 0}
		<div class="flex gap-1 px-4 py-2" aria-hidden="true">
			{#each session.order as id (id)}
				<span class="h-1 flex-1 rounded-full {session.settled(id) ? 'bg-success' : 'bg-line'}"></span>
			{/each}
		</div>
		<p class="sr-only">{session.doneCount} of {session.total} answered</p>
	{/if}
	{#if planOf !== undefined && decision !== undefined}
		<p class="flex items-center gap-2 px-4 text-small text-muted" data-testid="breadcrumb">
			<button type="button" class="min-h-11 text-link" onclick={backToPlan}>‹ Plan v{planOf.version}</button>
			<span>· {decision.spec.key}</span>
		</p>
	{/if}
	{#if offline}<div class="mx-4"><Notice kind="warning">Offline. Answers paused.</Notice></div>{/if}
	<div class="sr-only" role="status" aria-live="polite" data-testid="live">{announce}</div>

	<div class="flex min-h-0 flex-1 flex-col px-4 pb-2">
		{#if current === undefined}
			<section class="my-auto text-center" data-testid="caught-up">
				<h2 class="text-title font-semibold">All caught up</h2>
				<p class="mt-1 text-muted">{session.doneCount} answered this session.</p>
				<a class="mt-3 inline-flex min-h-11 items-center" href="/decisions">Back to the inbox</a>
			</section>
		{:else}
			<div
				bind:this={cardEl}
				class="swipe-card relative flex min-h-0 flex-1 flex-col rounded-field border border-line bg-surface p-3"
				data-testid="card"
				use:swipe={{ axes: 'x', disabled: busy, onOverlay: (o) => (overlay = o), onCommit: commit }}
			>
				{#if busy}
					<div class="flex flex-1 flex-col gap-3" data-testid="skeleton">
						<p class="text-info"><span aria-hidden="true" class="animate-status-pulse">●</span> Asking the job for new options</p>
						<div class="h-6 w-3/4 rounded-field bg-sunken"></div>
						<div class="min-h-60 flex-1 rounded-field bg-sunken"></div>
					</div>
				{:else if decision !== undefined}
					<DecisionCard
						ask={decision}
						{focusedKey}
						rejected={session.rejectedKeys(decision.id)}
						outOfOptions={out}
						sendFailed={record?.status === 'failed' || record?.status === 'reroll-failed'}
						bind:imageSelected
						onfocus={(k) => session.focus(decision.id, k)}
						onrestore={(k) => session.restoreOption(decision.id, k)}
						onmore={() => (details = true)}
					/>
				{:else if plan !== undefined && draft !== undefined}
					<PlanCard
						ask={plan}
						{draft}
						blocking={blocking.length}
						sendFailed={record?.status === 'failed' || record?.status === 'reroll-failed'}
						onchildren={openDecisions}
						onversions={() => {
							planTab = 'versions';
							planDetails = true;
						}}
						onrisks={() => {
							planTab = 'risks';
							planDetails = true;
						}}
						onstep={(k) => (stepKey = k)}
					/>
				{/if}
				{#if overlay !== 'none'}
					<div
						class="pointer-events-none absolute inset-0 flex items-center justify-center rounded-field text-title font-semibold {OVERLAY[
							overlay
						].tone}"
						aria-hidden="true"
						data-testid="overlay"
					>
						<span class="rounded-field bg-surface px-4 py-2">{OVERLAY[overlay].text}</span>
					</div>
				{/if}
				<div
					bind:this={handleEl}
					class="swipe-handle mt-1 flex min-h-11 items-center justify-center border-t border-line"
					use:swipe={{
						axes: 'both',
						target: () => cardEl,
						onOverlay: (o) => (overlay = o === 'up' || o === 'down' ? o : 'none'),
						onCommit: (c) => (c === 'up' || c === 'down') && commit(c)
					}}
				>
					<button type="button" class="min-h-11 px-6 text-small text-link" data-testid="details" onclick={() => (details = true)}>
						<span aria-hidden="true">⌃ </span>Details
					</button>
				</div>
			</div>
			{#if record?.status === 'failed' || record?.status === 'reroll-failed'}
				<Notice kind="error">
					<span>{record.error ?? 'That answer was not sent.'}</span>
					<button
						type="button"
						class="ms-2 min-h-11 text-link"
						onclick={() => (record.status === 'failed' ? session.retry(record.id) : current !== undefined && void session.reroll(current))}
						>Retry</button
					>
				</Notice>
			{/if}
		{/if}
	</div>

	{#if held.length > 0}
		<div class="fixed inset-x-4 bottom-[calc(5.5rem+env(safe-area-inset-bottom))] z-30 mx-auto flex max-w-md flex-col gap-2">
			{#each held.slice(-3) as r (r.id)}
				<UndoToast
					label={r.label}
					onundo={() => session.undo(r.id)}
					onpause={() => session.pause(r.id)}
					onresume={() => session.resume(r.id)}
				/>
			{/each}
		</div>
	{/if}

	{#if current !== undefined}<div class="mx-auto w-full max-w-xl"><ActionBar {actions} /></div>{/if}

	{#if plan !== undefined && draft !== undefined}
		<Sheet open={planDetails} title="Plan details" tall onclose={() => (planDetails = false)}>
			<PlanTabs ask={plan} bind:tab={planTab} marks={draft.markMap} onstep={(k) => ((planDetails = false), (stepKey = k))} />
		</Sheet>
		<StepSheet
			step={plan.spec.steps.find((x) => x.key === stepKey)}
			mark={stepKey === undefined ? { action: 'keep' } : draft.markFor(stepKey)}
			onmark={(m) => stepKey !== undefined && draft.setMark(stepKey, m)}
			onclose={() => (stepKey = undefined)}
		/>
		<SteerSheet
			open={steering}
			ask={plan}
			{draft}
			canApprove={!locked && !offline}
			rerollsLeft={left}
			onapprove={() => approvePlan()}
			onreroll={steerReroll}
			onclose={() => (steering = false)}
		/>
		<RejectSheet open={rejecting} onconfirm={confirmReject} onclose={() => (rejecting = false)} />
		<RerollSheet open={rerolling} what="plan" {left} onconfirm={confirmReroll} onclose={() => (rerolling = false)} />
	{/if}

	{#if decision !== undefined}
		<DecisionDetails
			open={details}
			ask={decision}
			rejected={session.rejectedKeys(decision.id)}
			onfocus={(k) => session.focus(decision.id, k)}
			ondefer={defer}
			onclose={() => (details = false)}
		/>
		<RerollSheet open={rerolling} what="options" {left} onconfirm={confirmReroll} onclose={() => (rerolling = false)} />
	{/if}
</div>

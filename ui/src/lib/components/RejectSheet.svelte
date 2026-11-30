<!--
@component
Confirms a plan rejection with an optional reason. Nothing is sent until Confirm; the stack then holds it for 6 seconds.
-->
<script lang="ts">
	import { MAX_REJECT_REASON_CHARS } from '#lib/asks/types.js';
	import Sheet from './Sheet.svelte';

	interface Props {
		open: boolean;
		onconfirm: (reason: string) => void;
		onclose: () => void;
	}

	let { open, onconfirm, onclose }: Props = $props();
	let reason = $state('');
</script>

<Sheet {open} title="Reject plan" {onclose}>
	<p class="mb-3">The job stops with this plan. You can undo for 6 seconds after you confirm.</p>
	<label class="block font-medium" for="reject-reason">Reason (optional)</label>
	<textarea
		id="reject-reason"
		class="mt-1 min-h-20 w-full rounded-field border border-line bg-sunken p-2 text-[16px] lg:text-body"
		maxlength={MAX_REJECT_REASON_CHARS}
		bind:value={reason}></textarea>
	<p class="text-small text-muted">{[...reason].length} of {MAX_REJECT_REASON_CHARS}</p>
	{#snippet footer()}
		<div class="flex gap-2">
			<button type="button" class="h-14 flex-1 rounded-field border border-line hover:bg-hover" onclick={onclose}>Cancel</button>
			<button
				type="button"
				class="h-14 flex-1 rounded-field border border-reject bg-reject font-medium text-on-link"
				onclick={() => {
					onconfirm(reason);
					reason = '';
				}}>Reject plan</button
			>
		</div>
	{/snippet}
</Sheet>

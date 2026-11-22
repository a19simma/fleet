<!--
@component
Keep, Skip or Edit for one step: a native radiogroup with 44px segments, plus the instruction field when Edit is on.
-->
<script lang="ts">
	import { MAX_EDIT_CHARS, type StepMark } from '#lib/asks/types.js';

	interface Props {
		stepKey: string;
		mark: StepMark;
		onchange: (mark: StepMark) => void;
	}

	let { stepKey, mark, onchange }: Props = $props();
	const ACTIONS = [
		{ id: 'keep', label: 'Keep' },
		{ id: 'skip', label: 'Skip' },
		{ id: 'edit', label: 'Edit' }
	] as const;

	function choose(id: 'keep' | 'skip' | 'edit'): void {
		if (id === 'edit') onchange({ action: 'edit', text: mark.action === 'edit' ? mark.text : '' });
		else onchange({ action: id });
	}
</script>

<fieldset class="min-w-0">
	<legend class="sr-only">Mark for step {stepKey}</legend>
	<div class="flex" data-testid="mark-{stepKey}">
		{#each ACTIONS as a (a.id)}
			<label
				class="flex min-h-11 min-w-11 flex-1 cursor-pointer items-center justify-center border border-line px-3 first:rounded-s-field last:rounded-e-field has-checked:border-link has-checked:text-link has-checked:font-medium has-focus-visible:outline-2 has-focus-visible:outline-link"
			>
				<input
					type="radio"
					class="sr-only"
					name="mark-{stepKey}"
					value={a.id}
					checked={mark.action === a.id}
					onchange={() => choose(a.id)}
				/>
				{a.label}
			</label>
		{/each}
	</div>
	{#if mark.action === 'edit'}
		<label class="mt-2 block text-small" for="edit-{stepKey}">Instruction for step {stepKey}</label>
		<textarea
			id="edit-{stepKey}"
			class="mt-1 min-h-20 w-full rounded-field border border-line bg-sunken p-2"
			maxlength={MAX_EDIT_CHARS}
			value={mark.text}
			oninput={(e) => onchange({ action: 'edit', text: e.currentTarget.value })}></textarea>
	{/if}
</fieldset>

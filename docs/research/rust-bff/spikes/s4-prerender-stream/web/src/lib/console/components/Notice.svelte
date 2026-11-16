<!--
@component
An inline message for form results. Warnings and errors are alerts. A glyph
from the status vocabulary, hidden from assistive tech, and an sr-only kind
word lead the message.
-->
<script lang="ts">
	import type { Snippet } from 'svelte';
	import { statusInfo } from '../status.js';

	type Kind = 'info' | 'success' | 'warning' | 'error';

	interface Props {
		kind: Kind;
		children: Snippet;
	}

	let { kind, children }: Props = $props();

	const KIND: Record<Kind, { border: string; glyph: string; word: string; role: 'status' | 'alert' }> = {
		info: { border: 'border-s-info', glyph: statusInfo('running').glyph, word: 'Info:', role: 'status' },
		success: { border: 'border-s-success', glyph: statusInfo('done').glyph, word: 'Success:', role: 'status' },
		warning: { border: 'border-s-warning', glyph: statusInfo('needs-me').glyph, word: 'Warning:', role: 'alert' },
		error: { border: 'border-s-error', glyph: statusInfo('failed').glyph, word: 'Error:', role: 'alert' }
	};
</script>

<div
	class="flex items-baseline gap-2 rounded-field border border-s-[3px] border-neutral bg-sunken px-3 py-2 wrap-anywhere {KIND[kind].border}"
	role={KIND[kind].role}
	data-kind={kind}
>
	<span class="shrink-0" aria-hidden="true">{KIND[kind].glyph}</span>
	<span class="min-w-0">
		<span class="sr-only">{KIND[kind].word}</span>
		{@render children()}
	</span>
</div>

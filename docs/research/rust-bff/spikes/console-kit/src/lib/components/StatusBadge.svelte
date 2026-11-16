<!--
@component
A status as glyph plus word, coloured by its tone. The glyph is hidden from
assistive tech so the word is read once. A value outside the seven statuses
renders the fixed Unknown fallback and is never echoed.
-->
<script lang="ts">
	import { statusInfo } from '../status.js';

	interface Props {
		status: string;
		label?: string;
	}

	let { status, label }: Props = $props();
	const info = $derived(statusInfo(status));
</script>

<span class="inline-flex items-center gap-1 whitespace-nowrap {info.tone}" data-status={info.key}>
	<span aria-hidden="true" class="inline-block w-[1em] text-center {info.key === 'running' ? 'animate-status-pulse' : ''}"
		>{info.glyph}</span
	>
	<span>{label ?? info.label}</span>
</span>

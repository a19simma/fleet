<!--
@component
A status as glyph plus word, coloured by its tone. The glyph is hidden from
assistive tech so the word is read once.
-->
<script lang="ts">
	import { STATUS, type Status } from '#lib/status.js';

	interface Props {
		status: Status;
		label?: string;
	}

	let { status, label }: Props = $props();
	const info = $derived(STATUS[status]);
</script>

<span class="inline-flex items-center gap-1 whitespace-nowrap {info.tone}" data-status={status}>
	<span aria-hidden="true" class={status === 'running' ? 'animate-status-pulse' : ''}>{info.glyph}</span>
	<span>{label ?? info.label}</span>
</span>

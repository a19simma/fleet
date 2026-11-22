<!--
@component
One 44px inbox row: status glyph and word, a truncated title, job, box and deadline.
-->
<script lang="ts">
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import { deadline, deadlineUrgent } from '#lib/asks/format.js';
	import type { InboxRow } from '#lib/asks/inbox.js';

	interface Props {
		row: InboxRow;
		nowMs: number;
		href: string;
	}

	let { row, nowMs, href }: Props = $props();
	const urgent = $derived(row.status.status === 'needs-me' && deadlineUrgent(row.expiresAtMs, nowMs));
</script>

<a {href} class="flex min-h-11 items-center gap-3 border-b border-line px-1 py-1 text-fg hover:bg-hover hover:no-underline">
	<StatusBadge status={row.status.status} label={row.status.label} />
	<span class="min-w-0 flex-1">
		<span class="block truncate">{row.title}</span>
		<span class="block truncate text-meta text-muted">
			{row.detail === '' ? '' : `${row.detail} · `}{row.jobName} · {row.box}{row.images ? ' · images' : ''}
		</span>
	</span>
	<span class="shrink-0 text-meta {urgent ? 'text-warning' : 'text-muted'}">{urgent ? '▲ ' : ''}{deadline(row.expiresAtMs, nowMs)}</span>
</a>

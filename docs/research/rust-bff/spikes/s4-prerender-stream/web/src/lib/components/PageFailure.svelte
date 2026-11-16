<!--
@component
Hands a page error to the nearest `+error.svelte`: it throws the kit error for
`status` while rendering, and the route's error boundary renders the error page
in its place. The message is the fixed copy for the status, never server text.
-->
<script lang="ts">
	import { error } from '@sveltejs/kit';
	import { pageMessage } from '#lib/console/page-messages.js';
	import type { ErrorStatus } from '#lib/api.js';

	interface Props {
		status: ErrorStatus;
	}

	let { status }: Props = $props();

	error(status, pageMessage(status));
</script>

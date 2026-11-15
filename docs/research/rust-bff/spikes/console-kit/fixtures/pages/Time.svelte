<script lang="ts">
	import Time from '../../src/lib/components/Time.svelte';

	const now = Date.UTC(2026, 0, 2, 12, 0, 0);
</script>

<section data-fixture="Time">
	<p><Time ms={now - 90_000} nowMs={now} /></p>
	<p><Time ms={now - 3 * 86_400_000} nowMs={now} /></p>
	<p><Time ms={undefined} nowMs={now} /></p>
</section>

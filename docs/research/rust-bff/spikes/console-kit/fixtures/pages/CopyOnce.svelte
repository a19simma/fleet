<script lang="ts">
	import CopyOnce from '../../src/lib/components/CopyOnce.svelte';
</script>

<section data-fixture="CopyOnce" class="flex flex-col gap-4 p-4">
	<h1 class="sr-only">CopyOnce fixture</h1>
	<h2 class="text-body font-semibold">Token</h2>
	<CopyOnce id="token" label="API token" value="fleet_example_token_value">Shown once. Copy it now.</CopyOnce>
</section>

<script lang="ts">
	import Notice from '../../src/lib/components/Notice.svelte';
</script>

<section data-fixture="Notice" class="flex flex-col gap-4 p-4">
	<h1 class="sr-only">Notice fixture</h1>
	<Notice kind="info">Info notice.</Notice>
	<Notice kind="success">Saved.</Notice>
	<Notice kind="warning">Box is stale.</Notice>
	<Notice kind="error">Request failed.</Notice>
	<Notice kind="info"
		>box_a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4</Notice
	>
</section>

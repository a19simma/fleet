<script lang="ts">
	import Notice from '../../src/lib/components/Notice.svelte';
</script>

<section data-fixture="Notice">
	<Notice kind="info">Info notice.</Notice>
	<Notice kind="success">Saved.</Notice>
	<Notice kind="warning">Box is stale.</Notice>
	<Notice kind="error">Request failed.</Notice>
</section>

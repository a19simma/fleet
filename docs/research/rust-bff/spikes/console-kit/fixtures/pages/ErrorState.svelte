<script lang="ts">
	import ErrorState from '../../src/lib/components/ErrorState.svelte';
</script>

<section data-fixture="ErrorState">
	<ErrorState status={403} />
	<ErrorState status={404} />
	<ErrorState status={500} retryHref="/boxes" />
	<ErrorState status={503} retryHref="/boxes" />
	<ErrorState status={418} />
</section>

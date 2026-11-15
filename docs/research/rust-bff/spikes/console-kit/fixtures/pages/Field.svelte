<script lang="ts">
	import Field from '../../src/lib/components/Field.svelte';
</script>

<section data-fixture="Field" class="flex flex-col gap-4 p-4 max-w-content-form">
	<h1 class="sr-only">Field fixture</h1>
	<Field id="name" label="Name" name="name" required maxlength={64} />
	<Field id="search" label="Search" name="q" type="search" value="build" />
	<Field id="hinted" label="Label" name="label" hint="Lowercase letters and digits." />
	<Field id="bad" label="Box" name="box" value="x" error="Name is taken." />
	<Field id="off" label="Disabled" name="off" disabled />
</section>

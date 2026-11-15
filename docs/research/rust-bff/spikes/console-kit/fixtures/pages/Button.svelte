<script lang="ts">
	import Button from '../../src/lib/components/Button.svelte';
</script>

<section data-fixture="Button" class="flex flex-wrap items-start gap-4 p-4">
	<h1 class="sr-only">Button fixture</h1>
	<Button variant="primary">Save</Button>
	<Button variant="secondary" type="button">Cancel</Button>
	<Button variant="danger" type="button">Delete</Button>
	<Button variant="ghost" type="button">More</Button>
	<Button size="sm" type="button">Small</Button>
	<Button pending pendingLabel="Saving">Save</Button>
	<Button disabled type="button">Disabled</Button>
</section>

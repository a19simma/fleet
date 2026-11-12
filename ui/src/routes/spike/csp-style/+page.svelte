<script lang="ts">
	let width = $state(10);
</script>

<h1>CSP style directive spike</h1>
<button type="button" data-testid="grow" onclick={() => (width += 10)}>Grow</button>
<div data-testid="bar" style:width="{width}px">bar</div>

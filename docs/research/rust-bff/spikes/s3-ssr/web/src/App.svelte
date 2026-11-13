<script>
  let { title, items } = $props();
  let count = $state(0);
</script>

<main>
  <h1>{title}</h1>
  <ul>
    {#each items as item}
      <li>{item}</li>
    {/each}
  </ul>
  {#if items.length === 0}
    <p id="empty">no items</p>
  {/if}
  <button id="counter" onclick={() => count++}>count is {count}</button>
</main>

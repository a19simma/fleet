<script>
  import { onMount } from 'svelte';
  let user = $state('loading');
  onMount(async () => {
    const res = await fetch('/api/me');
    user = (await res.json()).name;
  });
</script>

<p id="me">User: <span id="user">{user}</span></p>

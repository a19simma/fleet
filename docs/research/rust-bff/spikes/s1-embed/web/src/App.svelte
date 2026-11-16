<script>
  import Home from './Home.svelte';
  import About from './About.svelte';

  let path = $state(location.pathname);

  function go(event, to) {
    event.preventDefault();
    history.pushState({}, '', to);
    path = to;
  }
</script>

<svelte:window onpopstate={() => (path = location.pathname)} />

<nav>
  <a href="/" onclick={(e) => go(e, '/')}>Home</a>
  <a href="/about" onclick={(e) => go(e, '/about')}>About</a>
</nav>

{#if path === '/about'}
  <About />
{:else}
  <Home />
{/if}

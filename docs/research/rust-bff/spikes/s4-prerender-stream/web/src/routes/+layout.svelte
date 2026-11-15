<script>
  let { children } = $props();
</script>

<header><h1 id="brand">Fleet shell</h1></header>
<nav>
  <a href="/">Home</a>
</nav>
<main>{@render children()}</main>

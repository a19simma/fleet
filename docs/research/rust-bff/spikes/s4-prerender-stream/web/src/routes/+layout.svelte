<script>
  let { children } = $props();
</script>

<header><h1 id="brand">Fleet shell</h1></header>
<nav>
  <a href="/">Home</a>
  <a href="/me">Me</a>
  <a href="/stream">Stream</a>
</nav>
<main>{@render children()}</main>

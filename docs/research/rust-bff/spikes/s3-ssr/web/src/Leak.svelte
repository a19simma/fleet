<script module>
  let renders = 0;
</script>

<script>
  renders += 1;
  const seen = renders;
</script>

<p id="renders">renders:{seen}</p>

<script>
  import { onMount } from 'svelte';
  import { createClient } from '@connectrpc/connect';
  import { createConnectTransport } from '@connectrpc/connect-web';
  import { StreamService } from '../../gen/stream_pb';

  let events = $state([]);
  onMount(async () => {
    const client = createClient(StreamService, createConnectTransport({ baseUrl: window.location.origin }));
    for await (const msg of client.watch({ count: 0 })) {
      events = [...events, `${msg.kind}:${msg.seq}`];
    }
  });
</script>

<p id="stream">Stream</p>
<ul id="events">
  {#each events as e}<li>{e}</li>{/each}
</ul>

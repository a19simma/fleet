import http from 'node:http';

/**
 * Start a reverse proxy that resets a stream after `idleMs` without bytes in
 * either direction, mimicking Envoy `stream_idle_timeout`.
 *
 * Resolves to `{ port, close }`. `cuts` counts streams the proxy reset.
 */
export async function startIdleProxy({ upstreamPort, idleMs }) {
  const state = { cuts: 0 };
  const server = http.createServer((clientReq, clientRes) => {
    let timer;
    let done = false;
    const upstream = http.request({
      host: '127.0.0.1',
      port: upstreamPort,
      method: clientReq.method,
      path: clientReq.url,
      headers: clientReq.headers,
    });
    const finish = () => {
      done = true;
      clearTimeout(timer);
    };
    const arm = () => {
      if (done) return;
      clearTimeout(timer);
      timer = setTimeout(() => {
        finish();
        state.cuts += 1;
        upstream.destroy();
        clientRes.destroy();
        clientReq.destroy();
      }, idleMs);
    };
    arm();
    clientReq.on('data', arm);
    clientReq.pipe(upstream);
    upstream.on('response', (res) => {
      arm();
      clientRes.writeHead(res.statusCode, res.headers);
      res.on('data', (chunk) => {
        arm();
        clientRes.write(chunk);
      });
      res.on('end', () => {
        finish();
        clientRes.end();
      });
      res.on('error', () => {
        finish();
        clientRes.destroy();
      });
    });
    upstream.on('error', () => {
      finish();
      clientRes.destroy();
    });
    clientRes.on('close', () => {
      finish();
      upstream.destroy();
    });
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  return {
    port: server.address().port,
    state,
    close: () =>
      new Promise((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}

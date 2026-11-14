import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { chromium } from 'playwright';

import { startIdleProxy } from './idle-proxy.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const BINARY = path.resolve(here, '../../target/release/s4-prerender-stream');
const OUT_DIR = path.join(here, 'out');
const SESSION = 'e2e-session';
const GLOBAL_DEADLINE_MS = 300_000;
const READY_DEADLINE_MS = 10_000;
const PROXY_IDLE_MS = 3_000;

const children = new Set();
const resources = [];
let browser;
let main;

fs.mkdirSync(OUT_DIR, { recursive: true });
const resultsFile = path.join(OUT_DIR, 'results.jsonl');
fs.writeFileSync(resultsFile, '');

/** Append one JSON line per V result to stdout and the results file. */
function record(id, label, data) {
  const line = JSON.stringify({ id, label, ...data });
  fs.appendFileSync(resultsFile, `${line}\n`);
  process.stdout.write(`RESULT ${line}\n`);
}

function killAll() {
  for (const child of children) {
    try {
      process.kill(child.pid, 'SIGKILL');
    } catch {}
  }
  children.clear();
}

const watchdog = setTimeout(() => {
  killAll();
  process.stderr.write('global deadline exceeded\n');
  process.exit(2);
}, GLOBAL_DEADLINE_MS);
watchdog.unref();
process.on('exit', killAll);
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.on(sig, () => {
    killAll();
    process.exit(130);
  });
}

function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

const isCspMessage = (text) => /content security policy/i.test(text);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function spawnServer(heartbeatMs) {
  assert.ok(fs.existsSync(BINARY), `release binary missing: ${BINARY}`);
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  const child = spawn(
    BINARY,
    ['--heartbeat-ms', String(heartbeatMs), '--ws-origin', origin, '--ws-session', SESSION],
    { env: { ...process.env, PORT: String(port) }, stdio: 'ignore' },
  );
  children.add(child);
  const deadline = Date.now() + READY_DEADLINE_MS;
  for (;;) {
    assert.ok(Date.now() < deadline, `server on ${port} not ready`);
    assert.equal(child.exitCode, null, 'server exited during startup');
    try {
      const res = await fetch(`${origin}/`);
      if (res.status === 200) break;
    } catch {}
    await sleep(100);
  }
  return {
    port,
    origin,
    child,
    async stop() {
      if (child.exitCode === null) {
        const exited = new Promise((r) => child.once('exit', r));
        process.kill(child.pid, 'SIGKILL');
        await exited;
      }
      children.delete(child);
    },
  };
}

function encodeWatch(count) {
  const payload = Buffer.from(JSON.stringify({ count }));
  const frame = Buffer.alloc(5 + payload.length);
  frame.writeUInt32BE(payload.length, 1);
  payload.copy(frame, 5);
  return frame;
}

function watchRequest(origin, count, signal) {
  return fetch(`${origin}/s4.v1.StreamService/Watch`, {
    method: 'POST',
    headers: { 'content-type': 'application/connect+json' },
    body: encodeWatch(count),
    signal,
  });
}

function wsHandshake(port, headers) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: '127.0.0.1',
      port,
      path: '/ws',
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        'Sec-WebSocket-Version': '13',
        'Sec-WebSocket-Key': crypto.randomBytes(16).toString('base64'),
        ...headers,
      },
    });
    req.setTimeout(5_000, () => req.destroy(new Error('handshake timeout')));
    req.on('upgrade', (res, socket) => {
      socket.destroy();
      resolve(res.statusCode);
    });
    req.on('response', (res) => {
      res.resume();
      resolve(res.statusCode);
    });
    req.on('error', reject);
    req.end();
  });
}

before(async () => {
  main = await spawnServer(200);
  browser = await chromium.launch();
  resources.push({ chromium: browser.version() });
  record('env', 'info', {
    chromium: browser.version(),
    node: process.version,
    binary: BINARY,
    binaryBytes: fs.statSync(BINARY).size,
  });
});

after(async () => {
  if (browser) await browser.close();
  if (main) await main.stop();
  killAll();
});

async function newPage(options = {}) {
  const context = await browser.newContext(options);
  const page = await context.newPage();
  return { context, page };
}

test('V1 JS-disabled context sees the prerendered shell', async () => {
  const raw = await (await fetch(`${main.origin}/me`)).text();
  assert.ok(raw.includes('Fleet shell'), 'precondition: prerendered HTML holds the header');

  const off = await newPage({ javaScriptEnabled: false });
  await off.page.goto(`${main.origin}/me`);
  const header = await off.page.locator('#brand').innerText();
  const links = await off.page.locator('nav a').allInnerTexts();
  const userOff = await off.page.locator('#user').innerText();
  await off.context.close();

  const on = await newPage();
  await on.page.goto(`${main.origin}/me`);
  await on.page.waitForFunction(() => document.querySelector('#user')?.textContent === 'Ada', null, { timeout: 5_000 });
  const userOn = await on.page.locator('#user').innerText();
  await on.context.close();

  assert.equal(header, 'Fleet shell');
  assert.deepEqual(links, ['Home', 'Me', 'Stream']);
  assert.equal(userOff, 'loading');
  assert.equal(userOn, 'Ada');
  record('V1', 'verified', { header, links, userJsOff: userOff, userJsOn: userOn });
});

test('V2 hydration emits no console message of any type, no pageerror', async () => {
  const report = {};
  for (const route of ['/', '/me', '/stream']) {
    const { context, page } = await newPage();
    const console_ = [];
    const pageErrors = [];
    page.on('console', (m) => console_.push({ type: m.type(), text: m.text() }));
    page.on('pageerror', (e) => pageErrors.push(String(e)));
    await page.goto(`${main.origin}${route}`);
    if (route === '/me') {
      await page.waitForFunction(() => document.querySelector('#user')?.textContent === 'Ada', null, { timeout: 5_000 });
    } else if (route === '/stream') {
      await page.waitForFunction(() => document.querySelectorAll('#events li').length >= 1, null, { timeout: 5_000 });
    } else {
      await page.waitForLoadState('networkidle');
    }
    await sleep(500);
    await context.close();
    report[route] = { console: console_, pageErrors };
    assert.deepEqual(
      console_.filter((m) => ['warning', 'error'].includes(m.type)),
      [],
      `${route} console warnings or errors`,
    );
    assert.deepEqual(pageErrors, [], `${route} pageerrors`);
  }
  record('V2', 'verified: zero console errors or warnings on /, /me, /stream', { hydrationEvidence: '/me #user became Ada, /stream list gained items', report });
});

test('V3 lookup order over HTTP', async () => {
  const get = async (p) => {
    const res = await fetch(`${main.origin}${p}`, { redirect: 'manual' });
    return { status: res.status, body: await res.text(), headers: res.headers };
  };
  const fallback = await get('/200.html');
  const index = await get('/');
  const me = await get('/me');
  const meHtml = await get('/me.html');
  const unknown = await get('/no/such/route');
  const missingJs = await get('/missing.js');
  assert.equal(fallback.status, 200);
  assert.notEqual(fallback.body, index.body, 'control: fallback differs from index');
  assert.notEqual(fallback.body, me.body, 'control: fallback differs from me');
  assert.equal(index.status, 200);
  assert.ok(index.body.includes('Prerendered home'));
  assert.equal(me.status, 200);
  assert.ok(me.body.includes('id="me"'));
  assert.equal(me.body, meHtml.body);
  assert.equal(meHtml.status, 200);
  assert.equal(unknown.status, 200);
  assert.equal(unknown.body, fallback.body);
  assert.equal(missingJs.status, 404);
  record('V3', 'verified', {
    '/': index.status,
    '/me': { status: me.status, equalsMeHtml: me.body === meHtml.body },
    '/me.html': meHtml.status,
    '/no/such/route': { status: unknown.status, equals200html: unknown.body === fallback.body },
    '/missing.js': missingJs.status,
  });
});

test('V4 cache headers', async () => {
  const html = await (await fetch(`${main.origin}/me`)).text();
  const asset = /href="\.\/(_app\/immutable\/[^"]+\.js)"/.exec(html)?.[1];
  assert.ok(asset, 'precondition: an immutable asset link in the shell');
  const head = async (p) => {
    const res = await fetch(`${main.origin}${p}`);
    await res.arrayBuffer();
    return {
      status: res.status,
      cache: res.headers.get('cache-control'),
      csp: res.headers.get('content-security-policy'),
    };
  };
  const assetHeaders = await head(`/${asset}`);
  const pages = {};
  for (const p of ['/', '/me', '/stream', '/200.html', '/no/such/route']) pages[p] = await head(p);
  const apiMe = await head('/api/me');
  assert.equal(assetHeaders.status, 200);
  assert.equal(assetHeaders.cache, 'public, max-age=31536000, immutable');
  for (const [p, h] of Object.entries(pages)) {
    assert.equal(h.cache, 'no-cache', `${p} cache-control`);
    assert.match(h.csp ?? '', /frame-ancestors 'none'/, `${p} csp frame-ancestors`);
    assert.match(h.csp ?? '', /script-src 'self' 'sha256-/, `${p} csp hash`);
  }
  assert.notEqual(assetHeaders.cache, pages['/'].cache, 'control: asset and shell differ');
  assert.equal(apiMe.cache, 'no-store');
  record('V4', 'verified', { asset, assetHeaders, pages, apiMe });
});

const strict = {};

test('V5 hash CSP: no violations, positive controls produce one', async () => {
  const tracker = () => {
    window.__violations = [];
    window.addEventListener(
      'securitypolicyviolation',
      (e) => window.__violations.push({ directive: e.violatedDirective, blocked: e.blockedURI, sample: e.sample, source: e.sourceFile, line: e.lineNumber }),
      true,
    );
  };
  const clean = {};
  for (const route of ['/', '/me', '/stream']) {
    const { context, page } = await newPage();
    await page.addInitScript(tracker);
    const messages = [];
    page.on('console', (m) => messages.push({ type: m.type(), text: m.text() }));
    await page.goto(`${main.origin}${route}`);
    if (route === '/me') {
      await page.waitForFunction(() => document.querySelector('#user')?.textContent === 'Ada', null, { timeout: 5_000 });
    } else if (route === '/stream') {
      await page.waitForFunction(() => document.querySelectorAll('#events li').length >= 1, null, { timeout: 5_000 });
    } else {
      await page.waitForLoadState('networkidle');
    }
    const violations = await page.evaluate(() => window.__violations);
    await context.close();
    const styleViolations = violations.filter((v) => v.directive.startsWith('style-src'));
    const otherViolations = violations.filter((v) => !v.directive.startsWith('style-src'));
    const cspConsole = messages.filter((m) => isCspMessage(m.text));
    clean[route] = { totalViolations: violations.length, otherViolations, styleViolations, cspConsoleCount: cspConsole.length };
    assert.deepEqual(otherViolations, [], `${route} non-style violations`);
    strict[route] = { violations: violations.length, badConsole: messages.filter((m) => ['error', 'warning'].includes(m.type)) };
  }

  const inject = await newPage();
  await inject.page.addInitScript(tracker);
  await inject.page.goto(`${main.origin}/me`);
  await inject.page.waitForFunction(() => document.querySelector('#user')?.textContent === 'Ada', null, { timeout: 5_000 });
  await inject.page.evaluate(() => {
    const s = document.createElement('script');
    s.textContent = 'window.__ran = true';
    document.body.appendChild(s);
  });
  await sleep(300);
  const injected = await inject.page.evaluate(() => ({ v: window.__violations, ran: window.__ran === true }));
  await inject.context.close();
  assert.ok(injected.v.length >= 1, 'control: injected inline script must violate');
  assert.equal(injected.ran, false, 'control: injected script must not run');

  const attr = await newPage();
  await attr.page.addInitScript(tracker);
  await attr.page.goto(`${main.origin}/me`);
  await attr.page.waitForFunction(() => document.querySelector('#user')?.textContent === 'Ada', null, { timeout: 5_000 });
  const before = await attr.page.evaluate(() => window.__violations.length);
  await attr.page.evaluate(() => {
    const el = document.createElement('div');
    el.id = 'probe-style';
    el.textContent = 'x';
    el.setAttribute('style', 'color: rgb(255, 0, 0)');
    document.body.appendChild(el);
  });
  await sleep(300);
  const attrResult = await attr.page.evaluate(() => ({
    v: window.__violations,
    color: getComputedStyle(document.querySelector('#probe-style')).color,
  }));
  await attr.context.close();
  assert.equal(before, 0, 'precondition: hydrated page has no violations yet');
  assert.ok(attrResult.v.length >= 1, 'control: a different inline style attribute must violate');
  assert.ok(attrResult.v.every((v) => v.directive === 'style-src-attr'), 'control: violation is style-src-attr');
  assert.notEqual(attrResult.color, 'rgb(255, 0, 0)', 'control: the different inline style must not apply');

  const wrong = await newPage();
  await wrong.page.addInitScript(tracker);
  await wrong.page.route('**/me', async (route) => {
    const res = await route.fetch();
    await route.fulfill({
      response: res,
      headers: { ...res.headers(), 'content-security-policy': "default-src 'none'" },
    });
  });
  await wrong.page.goto(`${main.origin}/me`);
  await sleep(1_000);
  const wrongResult = await wrong.page.evaluate(() => ({
    v: window.__violations,
    user: document.querySelector('#user')?.textContent,
  }));
  await wrong.context.close();
  assert.ok(wrongResult.v.length >= 1, 'control: wrong policy must violate');
  assert.equal(wrongResult.user, 'loading', 'control: wrong policy blocks hydration');

  record('V5', 'verified: zero violations on /, /me, /stream; controls violate', {
    clean,
    controlOtherStyleAttribute: attrResult,
    controlInjectedInline: injected,
    controlWrongPolicy: wrongResult,
  });
});

test('V5-strict zero securitypolicyviolation events and zero console errors or warnings', () => {
  assert.deepEqual(Object.keys(strict), ['/', '/me', '/stream'], 'precondition: V5 measured every route');
  for (const [route, result] of Object.entries(strict)) {
    assert.equal(result.violations, 0, `${route} violations`);
    assert.deepEqual(result.badConsole, [], `${route} console errors or warnings`);
  }
  record('V5-strict', 'verified', { strict });
});

test('V6 browser receives Connect stream with heartbeats', async () => {
  const { context, page } = await newPage();
  await page.goto(`${main.origin}/stream`);
  await page.waitForFunction(() => document.querySelectorAll('#events li').length >= 4, null, { timeout: 8_000 });
  const events = await page.locator('#events li').allInnerTexts();
  const heartbeats = events.filter((e) => e.startsWith('heartbeat:'));
  assert.ok(heartbeats.length >= 3, `heartbeats seen: ${heartbeats.length}`);
  const seqs = events.map((e) => Number(e.split(':')[1]));
  assert.deepEqual(seqs, [...seqs].sort((a, b) => a - b), 'seq increasing');

  const ticks = await page.evaluate(async () => {
    const body = JSON.stringify({ count: 3 });
    const enc = new TextEncoder().encode(body);
    const frame = new Uint8Array(5 + enc.length);
    new DataView(frame.buffer).setUint32(1, enc.length);
    frame.set(enc, 5);
    const res = await fetch('/s4.v1.StreamService/Watch', {
      method: 'POST',
      headers: { 'content-type': 'application/connect+json' },
      body: frame,
    });
    const reader = res.body.getReader();
    let buf = new Uint8Array(0);
    const kinds = [];
    const dec = new TextDecoder();
    while (kinds.length < 4) {
      const { value, done } = await reader.read();
      if (done) break;
      const merged = new Uint8Array(buf.length + value.length);
      merged.set(buf);
      merged.set(value, buf.length);
      buf = merged;
      while (buf.length >= 5) {
        const len = new DataView(buf.buffer, buf.byteOffset).getUint32(1);
        if (buf.length < 5 + len) break;
        kinds.push(JSON.parse(dec.decode(buf.slice(5, 5 + len))).kind);
        buf = buf.slice(5 + len);
      }
    }
    await reader.cancel();
    return kinds;
  });
  await context.close();
  assert.deepEqual(ticks.slice(0, 3), ['tick', 'tick', 'tick']);
  assert.equal(ticks[3], 'heartbeat');
  record('V6', 'verified', { pageEvents: events, heartbeatIntervalMs: 200, inBrowserKinds: ticks });
});

async function timedStream(origin, maxMs) {
  const ctl = new AbortController();
  const t0 = Date.now();
  const arrivals = [];
  let outcome = 'alive-at-limit';
  let cutAt = null;
  const limit = setTimeout(() => ctl.abort(), maxMs);
  try {
    const res = await watchRequest(origin, 0, ctl.signal);
    const reader = res.body.getReader();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        outcome = 'ended';
        cutAt = Date.now() - t0;
        break;
      }
      if (value.length) arrivals.push(Date.now() - t0);
    }
  } catch (err) {
    if (err.name === 'AbortError' || ctl.signal.aborted) {
      outcome = 'alive-at-limit';
    } else {
      outcome = 'reset';
      cutAt = Date.now() - t0;
    }
  }
  clearTimeout(limit);
  return { outcome, cutAt, arrivals, elapsed: Date.now() - t0 };
}

test('V7 stream idle timeout (PROXY-SIMULATED, Envoy unverified)', async () => {
  const beating = await spawnServer(500);
  const silent = await spawnServer(10_000);
  const proxyBeating = await startIdleProxy({ upstreamPort: beating.port, idleMs: PROXY_IDLE_MS });
  const proxySilent = await startIdleProxy({ upstreamPort: silent.port, idleMs: PROXY_IDLE_MS });
  try {
    const direct = await timedStream(silent.origin, 5_000);
    assert.equal(direct.outcome, 'alive-at-limit', 'control: silent stream is not cut without the proxy');

    const survive = await timedStream(`http://127.0.0.1:${proxyBeating.port}`, 8_000);
    assert.equal(survive.outcome, 'alive-at-limit', 'heartbeat stream must survive');
    assert.ok(survive.arrivals.length >= 10, `heartbeat frames received: ${survive.arrivals.length}`);
    assert.ok(survive.arrivals.some((t) => t > PROXY_IDLE_MS + 1_000), 'bytes still flowing after the timeout');
    assert.equal(proxyBeating.state.cuts, 0);

    const cut = await timedStream(`http://127.0.0.1:${proxySilent.port}`, 10_000);
    assert.notEqual(cut.outcome, 'alive-at-limit', 'silent stream must be cut');
    assert.ok(cut.cutAt >= 2_500 && cut.cutAt <= 5_000, `cut at ${cut.cutAt} ms`);
    assert.equal(proxySilent.state.cuts, 1);

    record('V7', 'PROXY-SIMULATED, Envoy unverified', {
      idleTimeoutMs: PROXY_IDLE_MS,
      controlDirectSilent: direct,
      heartbeat500ms: { outcome: survive.outcome, runMs: survive.elapsed, frames: survive.arrivals.length, lastFrameAtMs: survive.arrivals.at(-1) },
      silent10s: { outcome: cut.outcome, cutAtMs: cut.cutAt, frames: cut.arrivals.length },
    });
  } finally {
    await proxyBeating.close();
    await proxySilent.close();
    await beating.stop();
    await silent.stop();
  }
});

test('V8 websocket origin and cookie checks', async () => {
  const good = main.origin;
  const evil = 'http://evil.example';
  const raw = {
    goodOriginCookie: await wsHandshake(main.port, { Origin: good, Cookie: `session=${SESSION}` }),
    crossOriginCookie: await wsHandshake(main.port, { Origin: evil, Cookie: `session=${SESSION}` }),
    goodOriginNoCookie: await wsHandshake(main.port, { Origin: good }),
    goodOriginWrongCookie: await wsHandshake(main.port, { Origin: good, Cookie: 'session=wrong' }),
    noOriginCookie: await wsHandshake(main.port, { Cookie: `session=${SESSION}` }),
  };
  assert.equal(raw.goodOriginCookie, 101, 'control: allowed handshake succeeds');
  assert.equal(raw.crossOriginCookie, 403);
  assert.equal(raw.goodOriginNoCookie, 401);
  assert.equal(raw.goodOriginWrongCookie, 401);
  assert.equal(raw.noOriginCookie, 403);

  const attempt = (page) =>
    page.evaluate(
      (url) =>
        new Promise((resolve) => {
          const ws = new WebSocket(url);
          const timer = setTimeout(() => resolve({ result: 'timeout' }), 5_000);
          ws.onopen = () => ws.send('ping-8');
          ws.onmessage = (e) => {
            clearTimeout(timer);
            ws.close();
            resolve({ result: 'echo', data: e.data });
          };
          ws.onerror = () => {
            clearTimeout(timer);
            resolve({ result: 'rejected' });
          };
        }),
      `ws://127.0.0.1:${main.port}/ws`,
    );
  const cookie = { name: 'session', value: SESSION, url: main.origin, sameSite: 'Lax' };

  const same = await newPage();
  await same.context.addCookies([cookie]);
  await same.page.goto(`${main.origin}/`);
  const sameOk = await attempt(same.page);
  await same.context.close();

  const nocookie = await newPage();
  await nocookie.page.goto(`${main.origin}/`);
  const noCookie = await attempt(nocookie.page);
  await nocookie.context.close();

  const cross = await newPage();
  await cross.context.addCookies([cookie]);
  await cross.page.route(`${evil}/`, (route) =>
    route.fulfill({ status: 200, contentType: 'text/html', body: '<!doctype html><title>x</title>' }),
  );
  await cross.page.goto(`${evil}/`);
  const origin = await cross.page.evaluate(() => location.origin);
  const crossResult = await attempt(cross.page);
  await cross.context.close();

  assert.equal(origin, evil, 'precondition: page really runs at the foreign origin');
  assert.deepEqual(sameOk, { result: 'echo', data: 'ping-8' }, 'control: same-origin with cookie echoes');
  assert.equal(noCookie.result, 'rejected');
  assert.equal(crossResult.result, 'rejected');
  record('V8', 'verified', { rawHandshakeStatus: raw, browser: { sameOriginWithCookie: sameOk, sameOriginNoCookie: noCookie, crossOriginWithCookie: crossResult } });
});

import { BASELINE, CODE, CSRF, SID, callsSince, expect, failedLoad, mark, test } from './harness.mjs';

const NAV = '[aria-label="Main"]';

const rows = (page, id) => page.locator(`table:has(> caption#${id}-caption) > tbody > tr`);

async function idle(page) {
  await expect(page.locator('main#app')).not.toHaveAttribute('aria-busy', 'true');
}

async function settled(page) {
  await page.waitForLoadState('networkidle');
  await expect(page.locator('main#app')).not.toHaveAttribute('aria-busy', 'true');
}

async function raw(url, init = {}) {
  const res = await fetch(url, { redirect: 'manual', signal: AbortSignal.timeout(10_000), ...init });
  return { status: res.status, headers: res.headers, body: await res.text() };
}

const cookie = { cookie: `__Host-fleet_session=${SID}` };

test('F1 / answers 303 to /jobs and the browser lands on the jobs page', async ({ page, stack }) => {
  const res = await raw(`${stack.origin}/`);
  expect(res.status).toBe(303);
  expect(res.headers.get('location')).toBe('/jobs');
  await page.goto(`${stack.origin}/`);
  await expect(page).toHaveURL(`${stack.origin}/jobs`);
  await expect(rows(page, 'jobs')).toHaveCount(2);
  await settled(page);
});

test('F2 /healthz answers 200 ok without an upstream call', async ({ stack, control }) => {
  const from = await mark(control);
  const res = await raw(`${stack.origin}/healthz`);
  expect(res.status).toBe(200);
  expect(res.body).toBe('ok');
  expect(await callsSince(control, from)).toEqual([]);
});

test('F3 /readyz is 200 on any answer but Unavailable and 503 on Unavailable or a slow upstream', async ({ stack, control }) => {
  await control.script('GetSession', { status: CODE.UNAUTHENTICATED });
  expect((await raw(`${stack.origin}/readyz`)).status).toBe(200);
  await control.script('GetSession', { status: CODE.UNAVAILABLE });
  expect((await raw(`${stack.origin}/readyz`)).status).toBe(503);
  await control.script('GetSession', { slowMs: 30_000 });
  const t0 = Date.now();
  expect((await raw(`${stack.origin}/readyz`)).status).toBe(503);
  const took = Date.now() - t0;
  expect(took).toBeGreaterThanOrEqual(1_000);
  expect(took).toBeLessThan(20_000);
  const from = await mark(control);
  await raw(`${stack.origin}/readyz`, { headers: cookie });
  const [call] = await callsSince(control, from, 'GetSession');
  expect(call.session).toEqual([]);
});

test('F4 /tokens answers 303 to /account#tokens', async ({ page, stack }) => {
  const res = await raw(`${stack.origin}/tokens`);
  expect(res.status).toBe(303);
  expect(res.headers.get('location')).toBe('/account#tokens');
  await page.goto(`${stack.origin}/tokens`);
  await expect(page).toHaveURL(`${stack.origin}/account#tokens`);
  await expect(page.locator('#tokens')).toBeVisible();
  await settled(page);
});

test('F5 session resolves from the cookie; signed out goes to /login?next=, unavailable shows 503 copy', async ({ page, stack, control, guard }) => {
  const from = await mark(control);
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const [call] = await callsSince(control, from, 'GetSession');
  expect(call.session).toEqual([SID]);
  const api = await raw(`${stack.origin}/api/session`, { headers: cookie });
  expect(api.status).toBe(200);
  expect(api.headers.get('cache-control')).toBe('no-store');
  expect(JSON.parse(api.body)).toEqual({ user: { name: 'e2e-user', isAdmin: false }, csrf: CSRF });

  guard.allow(failedLoad(401));
  guard.allow(failedLoad(503));
  for (const code of [CODE.UNAUTHENTICATED, CODE.PERMISSION_DENIED, CODE.NOT_FOUND]) {
    await control.script('GetSession', { status: code });
    await page.goto(`${stack.origin}/boxes?x=1`);
    await expect(page).toHaveURL(`${stack.origin}/login?next=${encodeURIComponent('/boxes?x=1')}`);
    await expect(page.locator('#passkey-form')).toBeVisible();
  }
  await control.script('GetSession', { status: CODE.UNAVAILABLE });
  await page.goto(`${stack.origin}/boxes`);
  await expect(page.getByText('Fleet server is unreachable. Try again.')).toBeVisible();
  await expect(page.getByRole('link', { name: 'Retry' })).toHaveAttribute('href', '/boxes');
  await idle(page);
});

test('F6 sidebar shows three groups, the user, a csrf sign-out form, Catalog for admins only', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const nav = page.locator(NAV);
  await expect(nav.locator('p[id^="wide-nav-"]')).toHaveText(['Run', 'Setup', 'Access']);
  await expect(nav.getByText('e2e-user')).toBeVisible();
  await expect(nav.locator('form[action="/logout"] input[name="csrf"]')).toHaveValue(CSRF);
  await expect(nav.locator('a[href="/catalog"]')).toHaveCount(0);

  await control.script('GetSession', { ok: { ...BASELINE.GetSession.ok, isAdmin: true } });
  await page.reload();
  await settled(page);
  await expect(nav.locator('a[href="/catalog"]')).toHaveText('Catalog');
});

test('F7 unported nav links proxy to the web router with forwarding headers replaced', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const before = (await control.web()).length;
  await page.locator(NAV).getByRole('link', { name: 'Work' }).click();
  await expect(page).toHaveURL(`${stack.origin}/work`);
  await expect(page.locator('#topcoat')).toHaveText('Topcoat page');
  const res = await raw(`${stack.origin}/repos`, { headers: { 'x-forwarded-for': '203.0.113.9', 'x-forwarded-host': 'evil.example' } });
  expect(res.status).toBe(200);
  const seen = (await control.web()).slice(before);
  expect(seen.map((s) => s.target)).toEqual(expect.arrayContaining(['/work', '/repos']));
  const repos = seen.find((s) => s.target === '/repos');
  const values = (name) => repos.headers.filter(([n]) => n === name).map(([, v]) => v);
  expect(values('x-forwarded-for')).toEqual(['127.0.0.1']);
  expect(values('x-forwarded-host')).not.toContain('evil.example');
});

test('F8 /login renders the passkey form with passkey.js; signed in goes to /jobs; no-JS POST is 400', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(401));
  await control.script('GetSession', { status: CODE.UNAUTHENTICATED });
  const signedOut = await raw(`${stack.origin}/login`, { headers: cookie });
  expect(signedOut.status).toBe(200);
  expect(signedOut.headers.get('cache-control')).toBe('no-store');
  await page.goto(`${stack.origin}/login`);
  await expect(page.locator('main#app[data-mode="login"] form#passkey-form #username')).toBeVisible();
  await expect(page.locator('#status')).toHaveAttribute('role', 'status');
  await expect(page.locator('html')).toHaveAttribute('data-passkey-js', 'loaded');
  await page.waitForLoadState('networkidle');

  const post = await raw(`${stack.origin}/login`, { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: 'username=a' });
  expect(post.status).toBe(400);

  await control.script('GetSession', BASELINE.GetSession);
  const signedIn = await raw(`${stack.origin}/login`, { headers: cookie });
  expect(signedIn.status).toBe(303);
  expect(signedIn.headers.get('location')).toBe('/jobs');
  await page.goto(`${stack.origin}/login`);
  await expect(page).toHaveURL(`${stack.origin}/jobs`);
  await settled(page);
});

test('F9 passkey ceremonies proxy with Set-Cookie passed through and no CSRF header', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const before = (await control.web()).length;
  const status = await page.evaluate(async () => {
    const res = await fetch('/passkey/login/start', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' });
    return res.status;
  });
  expect(status).toBe(200);
  const cookies = await page.context().cookies(stack.origin);
  expect(cookies.map((c) => c.name)).toContain('fake_ceremony');
  const seen = (await control.web()).slice(before);
  expect(seen.map((s) => `${s.method} ${s.target}`)).toContain('POST /passkey/login/start');
  for (const path of ['/passkey/setup/finish', '/passkey/enroll/start', '/static/passkey.js']) {
    expect((await raw(`${stack.origin}${path}`, { method: path.endsWith('.js') ? 'GET' : 'POST' })).status, path).toBe(200);
  }
});

test('F10 sign out posts the form csrf to the proxied /logout and lands on /login', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(401));
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const before = (await control.web()).length;
  const logout = page.waitForRequest((r) => r.url() === `${stack.origin}/logout`);
  await control.script('GetSession', { status: CODE.UNAUTHENTICATED });
  await page.locator(NAV).getByRole('button', { name: 'Sign out' }).click();
  const req = await logout;
  expect(req.method()).toBe('POST');
  expect(req.postData()).toBe(`csrf=${CSRF}`);
  await expect(page).toHaveURL(`${stack.origin}/login`);
  const seen = (await control.web()).slice(before);
  expect(seen.map((s) => `${s.method} ${s.target}`)).toContain('POST /logout');
  await page.waitForLoadState('networkidle');
});

test('F11 /enroll/<code> proxies to the web router', async ({ page, stack, control }) => {
  const before = (await control.web()).length;
  await page.goto(`${stack.origin}/enroll/ABCD-1234`);
  await expect(page.locator('#topcoat')).toBeVisible();
  const seen = (await control.web()).slice(before);
  expect(seen.map((s) => `${s.method} ${s.target}`)).toContain('GET /enroll/ABCD-1234');
});

test('F12 /boxes lists boxes by status rank then name with the needs-me count', async ({ page, stack, control }) => {
  const from = await mark(control);
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  await expect(rows(page, 'boxes')).toHaveCount(3);
  await expect(rows(page, 'boxes').locator('td:nth-child(2)')).toHaveText([/c-never/, /a-lost/, /b-live/]);
  await expect(page.getByText(/1\s+Box has not reported a heartbeat\./)).toBeVisible();
  const [call] = await callsSince(control, from, 'ListBoxesPage');
  expect(call.session).toEqual([SID]);

  await control.script('ListBoxesPage', { ok: { asOfMs: Date.now(), rows: [] } });
  await page.reload();
  await settled(page);
  await expect(page.getByText('No Boxes')).toBeVisible();
});

test('F13 /jobs lists jobs and applies status, box, repo and since filters from the URL', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/jobs`);
  await settled(page);
  await expect(rows(page, 'jobs')).toHaveCount(2);
  await expect(rows(page, 'jobs').locator('a[href="/jobs/42"]')).toBeVisible();

  const apiCall = page.waitForRequest((r) => r.url().startsWith(`${stack.origin}/api/jobs?`));
  await page.goto(`${stack.origin}/jobs?status=failed&box=a-lost&repo=org%2Fother&since=7d`);
  const sent = new URL((await apiCall).url());
  expect(Object.fromEntries(sent.searchParams)).toEqual({ status: 'failed', box: 'a-lost', repo: 'org/other', since: '7d' });
  await settled(page);
  await expect(page.locator('#f-status')).toHaveValue('failed');
  await expect(page.locator('#f-box')).toHaveValue('a-lost');
  await expect(page.locator('#f-repo')).toHaveValue('org/other');
  await expect(page.locator('#f-since')).toHaveValue('7d');

  await page.locator('#f-status').selectOption('running');
  await expect(page).toHaveURL(/[?&]status=running/);
  await settled(page);

  const bad = await raw(`${stack.origin}/api/jobs?status=bogus`, { headers: cookie });
  expect(bad.status).toBe(400);
  expect(JSON.parse(bad.body)).toEqual({ error: 'bad request' });
});

test('F14 /jobs/<id> shows meta, https PR link, transcript and the raw toggle', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/jobs/42`);
  await settled(page);
  await expect(page.locator('#job-meta')).toContainText('org/repo');
  await expect(page.locator('#job-meta a[href="https://github.example/org/repo/pull/7"]')).toBeVisible();
  await expect(page.locator('ol[aria-label="Transcript entries"]')).toContainText('hello transcript line');
  await expect(page.locator('nav[aria-label="Job links"] a[href="/jobs/42/timing"]')).toBeVisible();
  await page.locator('#raw-toggle').click();
  await expect(page).toHaveURL(`${stack.origin}/jobs/42?raw=1`);
  await expect(page.locator('pre[aria-label="Raw transcript"]')).toContainText('hello transcript line');
  await expect(page.locator('#raw-toggle')).toHaveText('Pretty');
  await settled(page);

  await control.script('GetJob', { ok: { ...BASELINE.GetJob.ok, prUrl: 'javascript:alert(1)' } });
  await page.goto(`${stack.origin}/jobs/42`);
  await settled(page);
  await expect(page.locator('#job-meta a[href^="javascript"]')).toHaveCount(0);
});

test('F15 /jobs/<id>/timing shows the summary, command rows and the ?task= log', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/jobs/42/timing`);
  await settled(page);
  await expect(page.locator('#timing-summary')).toBeVisible();
  await expect(rows(page, 'breakdown')).toHaveCount(2);
  await expect(rows(page, 'tasks').first()).toContainText('cargo test');
  await page.goto(`${stack.origin}/jobs/42/timing?task=t-1`);
  await settled(page);
  await expect(page.locator('#task-log')).toContainText('test result: ok');
});

test('F16 live log streams chunks of a running command and ends', async ({ page, stack, control }) => {
  await control.stream([
    { chunk: { commandId: 't-live', seq: 0, text: 'first line\n', status: 2 } },
    { silenceMs: 300 },
    { chunk: { commandId: 't-live', seq: 1, text: 'second line\n', status: 2 } },
    { silenceMs: 300 },
    { chunk: { commandId: 't-live', seq: 2, text: 'last line\n', status: 3 } },
    { end: true },
  ]);
  const from = await mark(control);
  const follow = page.waitForRequest((r) => r.url() === `${stack.origin}/poc.v1.LogService/Follow`);
  await page.goto(`${stack.origin}/jobs/42/timing?task=t-live`);
  const req = await follow;
  expect(await req.headerValue('origin')).toBe(stack.origin);
  await expect(page.locator('#task-log')).toContainText('first line');
  await expect(page.locator('#task-log')).toContainText('last line');
  await expect(page.locator('#stream-state')).toHaveAttribute('data-state', 'ended');
  const [call] = await callsSince(control, from, 'StreamShellLog');
  expect(call.session).toEqual([SID]);
  await page.waitForLoadState('networkidle');
});

test('F16 log endpoint refuses a foreign Origin in the browser and never calls upstream', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(403));
  const from = await mark(control);
  const refused = page.waitForResponse((r) => r.url() === `${stack.foreign}/poc.v1.LogService/Follow`);
  await page.goto(`${stack.foreign}/jobs/42/timing?task=t-live`);
  const res = await refused;
  expect(res.status()).toBe(403);
  expect(await res.request().headerValue('origin')).toBe(stack.foreign);
  await expect(page.locator('#stream-state')).toHaveAttribute('data-state', 'interrupted');
  expect(await callsSince(control, from, 'StreamShellLog')).toEqual([]);
  expect(await callsSince(control, from, 'GetJobTiming')).toHaveLength(1);
});

test('F17 /account lists tokens with state and passkeys', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/account`);
  await settled(page);
  const tokens = rows(page, 'token-table');
  await expect(tokens).toHaveCount(2);
  await expect(tokens.nth(0)).toContainText('laptop');
  await expect(tokens.nth(1)).toContainText('old-ci');
  await expect(tokens.nth(1).getByRole('button', { name: /Revoke/ })).toHaveCount(0);
  const passkeys = rows(page, 'passkey-table');
  await expect(passkeys).toHaveCount(2);
  await expect(passkeys.nth(0)).toContainText('Passkey 1');
  await expect(passkeys.nth(1)).toContainText('Never');
});

async function accountReady(page, origin) {
  await page.goto(`${origin}/account`);
  await settled(page);
  await expect(page.getByRole('button', { name: 'Create token' })).toBeEnabled();
}

async function expectGuardHeaders(req, origin) {
  expect(await req.headerValue('origin')).toBe(origin);
  expect(await req.headerValue('content-type')).toBe('application/json');
  expect(await req.headerValue('x-csrf-token')).toBe(CSRF);
}

test('F18 create token sends csrf, shows the secret once and drops it on Done', async ({ page, stack, control }) => {
  await accountReady(page, stack.origin);
  const from = await mark(control);
  const post = page.waitForRequest((r) => r.url() === `${stack.origin}/api/tokens` && r.method() === 'POST');
  await page.locator('#token-label').fill('  ci runner  ');
  await page.getByRole('button', { name: 'Create token' }).click();
  await expectGuardHeaders(await post, stack.origin);
  await expect(page.getByTestId('new-token-value')).toHaveText('fleet_e2e_token_secret');
  await expect(page.getByRole('heading', { name: 'New token: ci runner' })).toBeVisible();
  const [call] = await callsSince(control, from, 'CreateApiToken');
  expect(call.session).toEqual([SID]);
  expect(call.csrf).toEqual([CSRF]);
  await page.getByRole('button', { name: 'Done' }).click();
  await expect(page.getByTestId('new-token-value')).toHaveCount(0);
  await expect(page.getByText('fleet_e2e_token_secret')).toHaveCount(0);
});

test('F18 csrf endpoint refuses a foreign Origin in the browser with no upstream write', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(403));
  await accountReady(page, stack.foreign);
  const from = await mark(control);
  const refused = page.waitForResponse((r) => r.url() === `${stack.foreign}/api/tokens` && r.request().method() === 'POST');
  await page.locator('#token-label').fill('ci');
  await page.getByRole('button', { name: 'Create token' }).click();
  const res = await refused;
  expect(res.status()).toBe(403);
  await expectGuardHeaders(res.request(), stack.foreign);
  expect(await callsSince(control, from, 'CreateApiToken')).toEqual([]);
  await expect(page.getByTestId('new-token-value')).toHaveCount(0);
});

test('F19 revoke token posts with csrf and calls RevokeApiToken', async ({ page, stack, control }) => {
  await accountReady(page, stack.origin);
  const from = await mark(control);
  const post = page.waitForRequest((r) => r.url() === `${stack.origin}/api/tokens/11/revoke`);
  await page.getByRole('button', { name: 'Revoke token laptop' }).click();
  await expectGuardHeaders(await post, stack.origin);
  await expect.poll(async () => (await callsSince(control, from, 'RevokeApiToken')).length).toBe(1);
  const [call] = await callsSince(control, from, 'RevokeApiToken');
  expect(call.csrf).toEqual([CSRF]);
  await settled(page);
});

test('F20 delete passkey posts with csrf; only-passkey refusal shows the fixed message', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(500));
  await control.script('DeletePasskey', { status: CODE.FAILED_PRECONDITION });
  await accountReady(page, stack.origin);
  const from = await mark(control);
  const post = page.waitForRequest((r) => r.url() === `${stack.origin}/api/passkeys/21/delete`);
  await page.getByRole('button', { name: 'Delete Passkey 1' }).click();
  await expectGuardHeaders(await post, stack.origin);
  await expect(page.locator('#passkeys [role="alert"], #passkeys .notice').first()).toContainText('You cannot delete your only passkey.');
  const [call] = await callsSince(control, from, 'DeletePasskey');
  expect(call.csrf).toEqual([CSRF]);

  await control.script('ListPasskeys', { ok: { passkeys: [BASELINE.ListPasskeys.ok.passkeys[0]] } });
  await page.reload();
  await settled(page);
  await expect(page.getByRole('button', { name: 'Delete Passkey 1' })).toBeDisabled();
  await expect(page.locator('#only-passkey')).toHaveText('You cannot delete your only passkey.');
});

test('F21 device code shows <origin>/enroll/<code> and its minutes once', async ({ page, stack, control }) => {
  await accountReady(page, stack.origin);
  const from = await mark(control);
  const post = page.waitForRequest((r) => r.url() === `${stack.origin}/api/device-codes`);
  await page.getByRole('button', { name: 'Create a code for a new device' }).click();
  await expectGuardHeaders(await post, stack.origin);
  await expect(page.getByTestId('device-url-value')).toHaveText(`${stack.origin}/enroll/ABCD-1234`);
  await expect(page.getByText('expires in 10 minutes')).toBeVisible();
  expect(await callsSince(control, from, 'CreateDeviceCode')).toHaveLength(1);
  await page.getByRole('button', { name: 'Done' }).click();
  await expect(page.getByTestId('device-url-value')).toHaveCount(0);
});

test('F22 gRPC codes map to fixed page copy and never leak upstream text', async ({ page, stack, control, guard }) => {
  const cases = [
    { code: CODE.NOT_FOUND, status: 404, heading: 'Not found', copy: 'This page does not exist or was moved.' },
    { code: CODE.PERMISSION_DENIED, status: 403, heading: 'No access', copy: 'You do not have access to this page.' },
    { code: CODE.UNAVAILABLE, status: 503, heading: 'Error', copy: 'Fleet server is unreachable. Try again.' },
    { code: CODE.DEADLINE_EXCEEDED, status: 503, heading: 'Error', copy: 'Fleet server is unreachable. Try again.' },
    { code: CODE.INTERNAL, status: 500, heading: 'Error', copy: 'Something went wrong.' },
    { code: CODE.RESOURCE_EXHAUSTED, status: 500, heading: 'Error', copy: 'Something went wrong.' },
  ];
  for (const c of cases) {
    guard.allow(failedLoad(c.status));
    await control.script('GetJob', { status: c.code });
    await page.goto(`${stack.origin}/jobs/42`);
    await idle(page);
    await expect(page.getByRole('heading', { name: c.heading, exact: true })).toBeVisible();
    await expect(page.getByText(c.copy)).toBeVisible();
    await expect(page.locator('body')).not.toContainText('UPSTREAM-LEAK');
  }
  guard.allow(failedLoad(401));
  await control.script('GetJob', BASELINE.GetJob);
  await control.script('ListBoxesPage', { status: CODE.UNAUTHENTICATED });
  const seen = [];
  page.on('request', (r) => { if (r.isNavigationRequest()) seen.push(r.url()); });
  await page.goto(`${stack.origin}/boxes`);
  await expect.poll(() => seen).toContain(`${stack.origin}/login?next=%2Fboxes`);
  await expect(page).toHaveURL(`${stack.origin}/jobs`);
  await idle(page);
});

test('F23 unknown routes render the fixed not-found error page', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/no/such/route`);
  await page.waitForLoadState('networkidle');
  await expect(page.getByRole('heading', { name: 'Not found' })).toBeVisible();
  await expect(page.getByText('This page does not exist or was moved.')).toBeVisible();
});

test('F24 cache headers: shell no-cache, assets immutable, login and api no-store', async ({ page, stack, control }) => {
  const shell = await raw(`${stack.origin}/index.html`);
  const asset = /(\/_app\/immutable\/entry\/[^"]+\.js)/.exec(shell.body)?.[1] ?? /(_app\/immutable\/entry\/[^"]+\.js)/.exec(shell.body)?.[1];
  expect(asset, 'precondition: shell links an immutable entry asset').toBeTruthy();
  const assetPath = asset.startsWith('/') ? asset : `/${asset}`;
  expect((await raw(`${stack.origin}${assetPath}`)).headers.get('cache-control')).toBe('public, max-age=31536000, immutable');
  for (const p of ['/index.html', '/200.html', '/boxes', '/jobs/42']) {
    const r = await raw(`${stack.origin}${p}`);
    expect(r.headers.get('cache-control'), p).toBe('no-cache');
    expect(r.headers.get('content-security-policy'), p).toMatch(/frame-ancestors 'none'/);
  }
  for (const p of ['/login', '/api/session', '/api/boxes', '/api/jobs', '/api/account', '/api/jobs/42', '/api/jobs/42/timing']) {
    expect((await raw(`${stack.origin}${p}`, { headers: cookie })).headers.get('cache-control'), p).toBe('no-store');
  }
  expect((await raw(`${stack.origin}/work`)).headers.get('cache-control')).toBe('no-store');
  await control.script('GetSession', { status: CODE.UNAVAILABLE });
  expect((await raw(`${stack.origin}/api/session`, { headers: cookie })).headers.get('cache-control')).toBe('no-store');
  await control.script('GetSession', BASELINE.GetSession);
  await page.goto(`${stack.origin}/jobs`);
  await settled(page);
});

test('F25 without JavaScript the shell renders the needs-JS notice on app pages and login', async ({ browser, stack }) => {
  const context = await browser.newContext({ javaScriptEnabled: false });
  try {
    const page = await context.newPage();
    for (const p of ['/boxes', '/jobs', '/account']) {
      await page.goto(`${stack.origin}${p}`);
      await expect(page.getByText('Fleet needs JavaScript in this browser to load this page.'), p).toBeVisible();
      await expect(page.locator('tbody tr'), p).toHaveCount(0);
    }
    await page.goto(`${stack.origin}/login`);
    await expect(page.getByText('Passkey sign-in needs JavaScript in this browser.')).toBeVisible();
  } finally {
    await context.close();
  }
});

test('CSP control: the violation listener sees an injected inline script', async ({ page, stack, guard }) => {
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  expect(guard.violations).toEqual([]);
  await page.evaluate(() => {
    const s = document.createElement('script');
    s.textContent = 'window.__ran = true';
    document.body.appendChild(s);
  });
  await expect.poll(() => guard.violations.length).toBeGreaterThanOrEqual(1);
  expect(await page.evaluate(() => window.__ran === true)).toBe(false);
  expect(guard.violations[0].directive).toMatch(/^script-src/);
  guard.violations.length = 0;
  guard.errors.length = 0;
});

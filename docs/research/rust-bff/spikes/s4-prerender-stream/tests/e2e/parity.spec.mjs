import { BASELINE, CODE, CSRF, MAX_PAGES, SID, callsSince, expect, failedLoad, mark, test } from './harness.mjs';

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

const FORBIDDEN = { error: 'forbidden', message: 'You do not have access to this page.' };

function guarded(origin) {
  return { ...cookie, origin, 'content-type': 'application/json', 'x-csrf-token': CSRF };
}

async function apiPost(stack, path, body) {
  const res = await raw(`${stack.origin}${path}`, { method: 'POST', headers: guarded(stack.origin), body: JSON.stringify(body) });
  return { ...res, json: res.body === '' ? undefined : JSON.parse(res.body) };
}

async function apiGet(stack, path) {
  const res = await raw(`${stack.origin}${path}`, { headers: cookie });
  return { ...res, json: JSON.parse(res.body) };
}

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

  await control.script('GetSession', { status: CODE.DEADLINE_EXCEEDED });
  const beforeDeadline = await mark(control);
  const deadline = await raw(`${stack.origin}/readyz`);
  expect(deadline.status).toBe(503);
  expect(await callsSince(control, beforeDeadline, 'GetSession')).toHaveLength(1);
  await control.script('GetSession', { status: CODE.INTERNAL });
  expect((await raw(`${stack.origin}/readyz`)).status).toBe(200);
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
  expect(JSON.parse(api.body)).toEqual({ user: { id: '7', name: 'e2e-user', isAdmin: false }, csrf: CSRF });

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

test('F6 sidebar shows three groups, the user, a csrf sign-out form, Capabilities for admins only and no Catalog', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/boxes`);
  await settled(page);
  const nav = page.locator(NAV);
  await expect(nav.locator('p[id^="wide-nav-"]')).toHaveText(['Run', 'Setup', 'Access']);
  await expect(nav.getByText('e2e-user')).toBeVisible();
  await expect(nav.locator('form[action="/logout"] input[name="csrf"]')).toHaveValue(CSRF);
  await expect(nav.locator('a[href="/catalog"]')).toHaveCount(0);
  await expect(nav.getByRole('link', { name: 'Capabilities' })).toHaveCount(0);

  await control.script('GetSession', { ok: { ...BASELINE.GetSession.ok, isAdmin: true } });
  await page.reload();
  await settled(page);
  await expect(nav.locator('a[href="/catalog"]')).toHaveCount(0);
  await expect(nav.locator('a[href="/users/7/capabilities"]').first()).toHaveText('Capabilities');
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

  const offFrom = (await control.web()).length;
  const shell = await raw(`${stack.origin}/settings`);
  expect(shell.status).toBe(404);
  expect(shell.headers.get('content-type')).toMatch(/^text\/html/);
  expect(shell.body).not.toContain('Topcoat page');
  const notCeremony = await raw(`${stack.origin}/passkey/other/start`, { method: 'POST' });
  expect(notCeremony.status).toBe(405);
  expect(notCeremony.headers.get('allow')).toBe('GET,HEAD');
  expect(notCeremony.body).toBe('');
  const hostile = await raw(`${stack.origin}/work/%2Fetc`);
  expect(hostile.status).toBe(400);
  expect(hostile.body).toBe('Bad request');
  expect((await control.web()).slice(offFrom)).toEqual([]);
});

test('F8 /login renders the passkey form with passkey.js; signed in goes to /jobs; no-JS POST is 400', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(401));
  await control.script('GetSession', { status: CODE.UNAUTHENTICATED });
  const signedOut = await raw(`${stack.origin}/login`, { headers: cookie });
  expect(signedOut.status).toBe(200);
  expect(signedOut.headers.get('cache-control')).toBe('no-store');
  await page.goto(`${stack.origin}/login`);
  await expect(page.locator('main#app[data-mode="login"] form#passkey-form #username')).toBeVisible();
  await expect(page.locator('#app')).toHaveCount(1);
  await expect(page.locator('#status')).toHaveAttribute('role', 'status');
  await expect(page.locator('html')).toHaveAttribute('data-passkey-js', 'loaded');
  await page.waitForLoadState('networkidle');

  const postFrom = await mark(control);
  const webFrom = (await control.web()).length;
  const post = await raw(`${stack.origin}/login`, { method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: 'username=a' });
  expect(post.status).toBe(400);
  expect(post.body).toBe('Passkey sign-in needs JavaScript in this browser.');
  expect(post.headers.get('cache-control')).toBe('no-store');
  expect(await callsSince(control, postFrom)).toEqual([]);
  expect((await control.web()).slice(webFrom)).toEqual([]);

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

  const probed = (await control.web()).length;
  const withCsrf = await raw(`${stack.origin}/passkey/login/finish`, { method: 'POST', headers: { origin: stack.foreign, 'content-type': 'application/json', 'x-csrf-token': 'probe' }, body: '{}' });
  expect(withCsrf.status).toBe(200);
  const [control200] = (await control.web()).slice(probed);
  expect(control200.headers.map(([n]) => n), 'positive control: the header list shows a sent x-csrf-token').toContain('x-csrf-token');

  const bare = (await control.web()).length;
  const noCsrf = await raw(`${stack.origin}/passkey/login/finish`, { method: 'POST', headers: { origin: stack.foreign, 'content-type': 'application/json' }, body: '{}' });
  expect(noCsrf.status).toBe(200);
  const [forwarded] = (await control.web()).slice(bare);
  expect(`${forwarded.method} ${forwarded.target}`).toBe('POST /passkey/login/finish');
  expect(forwarded.headers.map(([n]) => n)).not.toContain('x-csrf-token');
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

  const asOfMs = Date.UTC(2026, 10, 15, 12, 0, 0);
  await control.script('ListBoxesPage', { ok: { ...BASELINE.ListBoxesPage.ok, asOfMs } });
  expect((await apiGet(stack, '/api/boxes')).json.asOfMs).toBe(asOfMs);
  await page.reload();
  await settled(page);
  await expect(page.getByText(/^As of/)).toBeVisible();
  await expect(page.locator('time[datetime="2026-11-15T12:00:00.000Z"]')).toHaveCount(1);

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

test('F13 clicking the Archive tab loads the archived list', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/jobs`);
  await settled(page);
  await expect(rows(page, 'jobs')).toHaveCount(2);
  await control.script('ListJobsPage', { ok: { jobs: [{ jobId: '77', state: 4, box: 'b-old', repo: 'org/archived', createdMs: Date.now(), durationS: 1 }] } });
  const from = await mark(control);
  const apiCall = page.waitForRequest((r) => r.url().startsWith(`${stack.origin}/api/jobs?`));
  await page.getByRole('link', { name: 'Archive' }).click();
  expect(Object.fromEntries(new URL((await apiCall).url()).searchParams)).toEqual({ archived: '1' });
  await expect(page).toHaveURL(`${stack.origin}/jobs?archived=1`);
  await settled(page);
  await expect(page.getByRole('link', { name: 'Archive' })).toHaveAttribute('aria-current', 'page');
  await expect(rows(page, 'jobs')).toHaveCount(1);
  await expect(rows(page, 'jobs').locator('a[href="/jobs/77"]')).toBeVisible();
  expect(await callsSince(control, from, 'ListJobsPage')).toHaveLength(1);
});

test('F13 /jobs caps at 100 rows, honours archived and flags filtered; refusals never call upstream', async ({ page, stack, control }) => {
  const job = (i) => ({ jobId: String(1000 + i), state: 4, box: 'b-live', repo: 'org/repo', createdMs: Date.now() - i * 1000, durationS: 1 });
  await control.script('ListJobsPage', { ok: { jobs: Array.from({ length: 101 }, (_, i) => job(i)) } });
  const capped = await apiGet(stack, '/api/jobs');
  expect(capped.json.rows).toHaveLength(100);
  expect(capped.json.capped).toBe(true);
  expect(capped.json.filtered).toBe(false);
  await page.goto(`${stack.origin}/jobs`);
  await settled(page);
  await expect(rows(page, 'jobs')).toHaveCount(100);
  await expect(page.getByText('Showing the newest 100. Narrow the filters to see older jobs.')).toBeVisible();

  await control.script('ListJobsPage', { ok: { jobs: Array.from({ length: 99 }, (_, i) => job(i)) } });
  expect((await apiGet(stack, '/api/jobs')).json.capped).toBe(false);
  await page.reload();
  await settled(page);
  await expect(rows(page, 'jobs')).toHaveCount(99);
  await expect(page.getByText(/Showing the newest 100/)).toHaveCount(0);

  await control.script('ListJobsPage', { ok: { jobs: [] } });
  const archived = await apiGet(stack, '/api/jobs?archived=1');
  expect(archived.json.filters).toEqual({ status: 'all', box: '', repo: '', since: 'any', archived: true });
  expect(archived.json.filtered).toBe(false);
  await page.goto(`${stack.origin}/jobs?archived=1`);
  await settled(page);
  await expect(page.getByRole('link', { name: 'Archive' })).toHaveAttribute('aria-current', 'page');
  await expect(page.getByText('No archived jobs')).toBeVisible();

  const filtered = await apiGet(stack, '/api/jobs?box=b-live');
  expect(filtered.json.filtered).toBe(true);
  await page.goto(`${stack.origin}/jobs?box=b-live`);
  await settled(page);
  await expect(page.getByText('No jobs match these filters')).toBeVisible();

  expect((await apiGet(stack, `/api/jobs?box=${'b'.repeat(200)}`)).status).toBe(200);
  const from = await mark(control);
  for (const q of [`box=${'b'.repeat(201)}`, `repo=${'r'.repeat(201)}`, 'since=1d', 'archived=2', 'status=Running', 'box=%20pad']) {
    const res = await raw(`${stack.origin}/api/jobs?${q}`, { headers: cookie });
    expect(res.status, q).toBe(400);
    expect(JSON.parse(res.body), q).toEqual({ error: 'bad request' });
  }
  expect(await callsSince(control, from)).toEqual([]);
});

test('F14 /jobs/<id> shows meta, https PR link, transcript and the raw toggle', async ({ page, stack, control }) => {
  await page.goto(`${stack.origin}/jobs/42`);
  await settled(page);
  await expect(page.locator('#needs-js')).toHaveCount(0);
  await expect(page.locator('main')).toHaveCount(1);
  await expect(page.locator('#app')).toHaveCount(1);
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

test('F14 transcript paging stops at MAX_PAGES and on a page that does not advance seq', async ({ page, stack, control }) => {
  expect(MAX_PAGES, 'precondition: MAX_PAGES read from src/job.rs').toBeGreaterThan(1);
  const pages = Array.from({ length: MAX_PAGES }, (_, i) => ({ ok: { chunks: [{ seq: i + 1, text: `page ${i + 1}` }], done: false } }));
  await control.queue('ReadTranscript', pages);
  let from = await mark(control);
  const capped = await apiGet(stack, '/api/jobs/42?raw=1');
  expect(await callsSince(control, from, 'ReadTranscript')).toHaveLength(MAX_PAGES);
  const { raw: rawText, cut, cutText, entries } = capped.json.transcript;
  expect({ raw: rawText, cut, cutText }).toEqual({
    raw: pages.map((p) => p.ok.chunks[0].text).join('\n'),
    cut: true,
    cutText: 'Transcript cut: the count of entries not shown is unknown.',
  });
  expect(entries).toHaveLength(MAX_PAGES);

  await control.queue('ReadTranscript', [
    { ok: { chunks: [{ seq: 5, text: 'advanced' }], done: false } },
    { ok: { chunks: [{ seq: 5, text: 'replayed' }], done: false } },
  ]);
  from = await mark(control);
  await page.goto(`${stack.origin}/jobs/42?raw=1`);
  await settled(page);
  expect(await callsSince(control, from, 'ReadTranscript')).toHaveLength(2);
  await expect(page.locator('pre[aria-label="Raw transcript"]')).toHaveText('advanced');
  await expect(page.getByText('Transcript cut: the count of entries not shown is unknown.')).toBeVisible();
  await expect(page.locator('#transcript')).not.toContainText('Open raw');
});

test('F14 pretty mode renders the transcript view built by the BFF', async ({ page, stack, control }) => {
  const lines = [
    { type: 'system', subtype: 'init' },
    { type: 'assistant', message: { content: [{ type: 'text', text: 'Running the build' }, { type: 'tool_use', id: 't1', name: 'Bash', input: { command: 'make test' } }] } },
    { type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: 't1', is_error: true, content: 'exit 2' }] } },
    { type: 'result', subtype: 'error_during_execution', result: 'failed', num_turns: 2, duration_ms: 1500, total_cost_usd: 0.25 },
  ];
  await control.script('ReadTranscript', { ok: { chunks: lines.map((l, i) => ({ seq: i + 1, text: JSON.stringify(l) })), done: true } });
  await page.goto(`${stack.origin}/jobs/42`);
  await settled(page);
  const items = page.locator('ol[aria-label="Transcript entries"] > li');
  await expect(items).toHaveCount(4);
  await expect(items.nth(0)).toHaveAttribute('data-kind', 'System');
  await expect(items.nth(1)).toHaveAttribute('data-kind', 'Assistant');
  await expect(items.nth(1)).toContainText('Running the build');
  const tool = page.locator('li#e-2');
  await expect(tool).toHaveAttribute('data-kind', 'Tool');
  await expect(tool.locator('summary')).toContainText('Bash: make test');
  await expect(tool.locator('summary')).toContainText('failed');
  await tool.locator('summary').click();
  await expect(tool.locator('pre[aria-label="Output of e-2"]')).toHaveText('exit 2');
  const result = page.locator('li#e-3');
  await expect(result.locator('details')).toHaveAttribute('open', '');
  await expect(result).toContainText('$0.25');
  await expect(page.locator('#jump-failure')).toHaveAttribute('href', '#e-2');
  await expect(page.locator('#transcript')).toContainText('4 entries');
  await page.locator('#raw-toggle').click();
  await expect(page.locator('pre[aria-label="Raw transcript"]')).toContainText('"tool_use_id":"t1"');
  await expect(page.locator('#jump-failure')).toHaveCount(0);
});

test('F23 a 500 on a job read renders the (app) error page inside the shell', async ({ page, stack, control, guard }) => {
  guard.allow(failedLoad(500));
  await control.script('GetJob', { status: CODE.INTERNAL });
  await page.goto(`${stack.origin}/jobs/42?raw=1`);
  await idle(page);
  const err = page.locator('#app-error');
  await expect(err).toBeVisible();
  await expect(err.getByRole('heading', { name: 'Error', exact: true })).toBeVisible();
  await expect(err.getByText('Something went wrong.')).toBeVisible();
  await expect(page.locator(NAV)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Go to jobs' })).toHaveCount(0);
  await expect(page).toHaveTitle('Error · Fleet');
  await expect(page.locator('#transcript')).toHaveCount(0);

  await control.script('GetJob', BASELINE.GetJob);
  await page.goto(`${stack.origin}/jobs/42`);
  await settled(page);
  await expect(page.locator('#app-error')).toHaveCount(0);
  await expect(page.locator('#job-meta')).toContainText('org/repo');
});

test('F1 the prerendered /index.html sends the browser on to /jobs', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/index.html`);
  await expect(page).toHaveURL(`${stack.origin}/jobs`);
  await settled(page);
  await expect(rows(page, 'jobs')).toHaveCount(2);
});

test('F15 /jobs/<id>/timing shows the summary, command rows and the ?task= log', async ({ page, stack }) => {
  await page.goto(`${stack.origin}/jobs/42/timing`);
  await settled(page);
  await expect(page.locator('#timing-summary')).toBeVisible();
  await expect(rows(page, 'breakdown')).toHaveCount(2);
  await expect(rows(page, 'tasks').first()).toContainText('cargo test');
  await expect(page.locator('#timing-summary dt')).toHaveText(['Wall', 'API wait', 'Tools', 'Shell', 'Idle', 'Overhead']);
  await expect(page.locator('#timing-summary dd')).toHaveText(['1,000 ms', '400 ms', '300 ms', '200 ms', '60 ms', '40 ms']);
  expect((await apiGet(stack, '/api/jobs/42/timing')).json.summary).toEqual(BASELINE.GetJobTiming.ok.summary);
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
  const direct = await raw(`${stack.origin}/poc.v1.LogService/Follow`, {
    method: 'POST',
    headers: { ...cookie, origin: stack.foreign, 'content-type': 'application/connect+proto' },
    body: new Uint8Array([0, 0, 0, 0, 0]),
  });
  expect(direct.status).toBe(403);
  expect(JSON.parse(direct.body)).toEqual(FORBIDDEN);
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
  expect(await res.json()).toEqual(FORBIDDEN);
  await expectGuardHeaders(res.request(), stack.foreign);
  expect(await callsSince(control, from, 'CreateApiToken')).toEqual([]);
  await expect(page.getByTestId('new-token-value')).toHaveCount(0);
});

test('F18 label is trimmed, 1 to 64 chars and plain text; refusals never call upstream', async ({ stack, control }) => {
  const wide = '\u00e9'.repeat(64);
  let from = await mark(control);
  const ok = await apiPost(stack, '/api/tokens', { label: ` ${wide}\t` });
  expect(ok.status).toBe(200);
  expect(ok.json).toEqual({ label: wide, secret: 'fleet_e2e_token_secret' });
  expect(await callsSince(control, from, 'CreateApiToken')).toHaveLength(1);

  const refusal = { error: 'bad request', message: 'Label is too long or empty' };
  from = await mark(control);
  for (const label of ['\u00e9'.repeat(65), '   ', '', 'a\u0007b', 'a\u2028b', 'a\u0085b']) {
    const res = await apiPost(stack, '/api/tokens', { label });
    expect(res.status, JSON.stringify(label)).toBe(400);
    expect(res.json, JSON.stringify(label)).toEqual(refusal);
  }
  const missing = await apiPost(stack, '/api/tokens', {});
  expect(missing.status).toBe(400);
  expect(missing.json).toEqual(refusal);
  expect(await callsSince(control, from, 'CreateApiToken')).toEqual([]);
});

test('F9 /api writes without the x-csrf-token header are refused before any upstream call', async ({ stack, control }) => {
  const accepted = await mark(control);
  const good = await raw(`${stack.origin}/api/tokens`, { method: 'POST', headers: guarded(stack.origin), body: JSON.stringify({ label: 'ci' }) });
  expect(good.status, 'positive control: the same write with the header passes').toBe(200);
  expect(await callsSince(control, accepted, 'CreateApiToken')).toHaveLength(1);

  const from = await mark(control);
  const headers = guarded(stack.origin);
  delete headers['x-csrf-token'];
  const res = await raw(`${stack.origin}/api/tokens`, { method: 'POST', headers, body: JSON.stringify({ label: 'ci' }) });
  expect(res.status).toBe(403);
  expect(JSON.parse(res.body)).toEqual(FORBIDDEN);
  expect(res.headers.get('cache-control')).toBe('no-store');
  expect(await callsSince(control, from)).toEqual([]);
});

test('F19 revoke id must match ^[1-9][0-9]{0,18}$ within i64; refusals never call upstream', async ({ stack, control }) => {
  let from = await mark(control);
  const max = await apiPost(stack, '/api/tokens/9223372036854775807/revoke', {});
  expect(max.status).toBe(200);
  expect(max.json).toEqual({ revoked: true });
  expect(await callsSince(control, from, 'RevokeApiToken')).toHaveLength(1);

  from = await mark(control);
  for (const id of ['0', '01', '9223372036854775808', '12345678901234567890', '-1', '1a', '%31']) {
    const res = await apiPost(stack, `/api/tokens/${id}/revoke`, {});
    expect(res.status, id).toBe(400);
    expect(res.json, id).toEqual({ error: 'bad request', message: 'Could not revoke the token' });
  }
  expect(await callsSince(control, from, 'RevokeApiToken')).toEqual([]);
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

test('F23 unknown routes answer 404 and render the fixed not-found error page', async ({ page, stack, guard }) => {
  guard.allow(failedLoad(404));
  const known = await raw(`${stack.origin}/jobs/42/timing`);
  expect(known.status).toBe(200);
  const res = await page.goto(`${stack.origin}/no/such/route`);
  expect(res?.status()).toBe(404);
  expect(await res?.text()).toBe(known.body);
  expect(res?.headers()['cache-control']).toBe('no-cache');
  expect(res?.headers()['x-content-type-options']).toBe('nosniff');
  expect(res?.headers()['content-security-policy']).toBe(known.headers.get('content-security-policy'));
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
    for (const p of ['/jobs/4217', '/jobs/4217/timing']) {
      await page.goto(`${stack.origin}${p}`);
      await expect(page.locator('main#needs-js').getByText('Fleet needs JavaScript in this browser to load this page.'), p).toBeVisible();
      await expect(page.locator('main'), p).toHaveCount(1);
    }
    await page.goto(`${stack.origin}/login`);
    await expect(page.getByText('Passkey sign-in needs JavaScript in this browser.')).toBeVisible();
    await expect(page.locator('#app')).toHaveCount(1);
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

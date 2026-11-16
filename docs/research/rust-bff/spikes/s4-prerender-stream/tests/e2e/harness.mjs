import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';

import { test as base, expect } from '@playwright/test';

import { CRATE, DEBUG_DIR } from './paths.mjs';

const READY_DEADLINE_MS = 20_000;
const BIND_ATTEMPTS = 5;
const ADDR_IN_USE = /address already in use/i;
const LOG_CAP_BYTES = 1 << 20;
const PORT_LINE_CAP = 4096;
const COOKIE = '__Host-fleet_session';

function rustConst(rel, name) {
  const src = fs.readFileSync(path.join(CRATE, rel), 'utf8');
  const m = new RegExp(`^pub const ${name}: usize = ([0-9][0-9_]*);$`, 'm').exec(src);
  if (m === null) throw new Error(`pub const ${name}: usize not found in ${rel}`);
  return Number(m[1].replaceAll('_', ''));
}

/** `ReadTranscript` calls per job read, from `src/job.rs`, the one place it is set. */
export const MAX_PAGES = rustConst('src/job.rs', 'MAX_PAGES');

export const SID = process.env.S4_E2E_SID ?? '';
export const CSRF = process.env.S4_E2E_CSRF ?? '';
export const CLIENT = process.env.S4_E2E_CLIENT ?? '';

/** gRPC codes the fake scripts. */
export const CODE = {
  INVALID_ARGUMENT: 3,
  DEADLINE_EXCEEDED: 4,
  NOT_FOUND: 5,
  PERMISSION_DENIED: 7,
  RESOURCE_EXHAUSTED: 8,
  FAILED_PRECONDITION: 9,
  INTERNAL: 13,
  UNAVAILABLE: 14,
  UNAUTHENTICATED: 16,
};

/** Chrome's console line for a fetch or load answered with `status`. */
export const failedLoad = (status) => new RegExp(`Failed to load resource: the server responded with a status of ${status}`);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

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

function capture(stream, file, onLine) {
  const fd = fs.openSync(file, 'w');
  let written = 0;
  let line = '';
  let lineDone = onLine === undefined;
  stream.on('data', (chunk) => {
    if (written < LOG_CAP_BYTES) {
      const part = chunk.subarray(0, LOG_CAP_BYTES - written);
      fs.writeSync(fd, part);
      written += part.length;
    }
    if (!lineDone) {
      line += chunk.toString('utf8');
      const nl = line.indexOf('\n');
      if (nl >= 0) {
        lineDone = true;
        onLine(line.slice(0, nl));
      } else if (line.length > PORT_LINE_CAP) {
        lineDone = true;
        onLine(undefined);
      }
    }
  });
  return () => {
    stream.destroy();
    fs.closeSync(fd);
  };
}

function launch(file, args, logBase, onLine) {
  const child = spawn(file, args, { stdio: ['pipe', 'pipe', 'pipe'] });
  const closeOut = capture(child.stdout, `${logBase}.out.log`, onLine);
  const closeErr = capture(child.stderr, `${logBase}.err.log`);
  let spawnError;
  const exited = new Promise((r) => {
    child.once('close', () => r());
    child.once('error', (error) => {
      spawnError = error;
      r();
    });
  });
  child.stdin.on('error', () => {});
  return {
    child,
    exited,
    errLog: `${logBase}.err.log`,
    get spawnError() {
      return spawnError;
    },
    async stop() {
      if (child.exitCode === null && child.signalCode === null) {
        try {
          process.kill(child.pid, 'SIGKILL');
        } catch {}
        await exited;
      }
      child.stdin.destroy();
      closeOut();
      closeErr();
    },
  };
}

/**
 * Starts the fake and resolves with its ports.
 *
 * Rejects when the binary cannot spawn, exits before its port line, or prints none within the deadline.
 */
export async function startFake(runDir, tag, file = path.join(DEBUG_DIR, 'examples', 'fake-fleet')) {
  let resolveLine;
  const lineP = new Promise((r) => {
    resolveLine = r;
  });
  const proc = launch(file, ['--port', '0'], path.join(runDir, `fake-${tag}`), resolveLine);
  const exitedEarly = proc.exited.then(() => 'exited');
  const timer = sleep(READY_DEADLINE_MS).then(() => 'deadline');
  const line = await Promise.race([lineP, exitedEarly, timer]);
  let ports;
  try {
    if (line === 'exited') throw new Error(proc.spawnError ? 'fake-fleet failed to spawn' : 'fake-fleet exited before its port line');
    if (line === 'deadline') throw new Error('fake-fleet printed no port line before the deadline');
    try {
      ports = JSON.parse(line ?? '');
    } catch {
      throw new Error('fake-fleet printed no port line');
    }
  } catch (error) {
    await proc.stop();
    throw error;
  }
  return { ...proc, ports };
}

async function launchS4(runDir, tag, fakePorts, port, file) {
  const origin = `http://127.0.0.1:${port}`;
  const tokenFile = path.join(runDir, `s4-${tag}-client-token`);
  fs.writeFileSync(tokenFile, CLIENT, { mode: 0o600 });
  const proc = launch(
    file,
    [
      '--port', String(port),
      '--origin', origin,
      '--grpc-url', `http://127.0.0.1:${fakePorts.grpc}`,
      '--web-url', `http://127.0.0.1:${fakePorts.web}`,
      '--client-token-file', tokenFile,
    ],
    path.join(runDir, `s4-${tag}`),
  );
  let gone = false;
  proc.exited.then(() => {
    gone = true;
  });
  const deadline = Date.now() + READY_DEADLINE_MS;
  for (;;) {
    if (gone) {
      await proc.stop();
      const err = fs.existsSync(proc.errLog) ? fs.readFileSync(proc.errLog, 'utf8') : '';
      return { retry: ADDR_IN_USE.test(err), error: new Error(proc.spawnError ? 's4 failed to spawn' : 's4 exited before it became healthy') };
    }
    if (Date.now() > deadline) {
      await proc.stop();
      return { retry: false, error: new Error('s4 did not become healthy before the deadline') };
    }
    try {
      const res = await fetch(`${origin}/healthz`, { signal: AbortSignal.timeout(1_000) });
      if (res.status === 200 && !gone) {
        await sleep(200);
        if (!gone) return { proc: { ...proc, port, origin, foreign: `http://localhost:${port}` } };
      }
    } catch {}
    await Promise.race([sleep(100), proc.exited]);
  }
}

/**
 * Starts s4 on a port from `pickPort` and resolves once `/healthz` answers from the live child.
 *
 * A child that exits with "address already in use" is relaunched on a fresh port, at most `BIND_ATTEMPTS` times.
 * Any other early exit or a spawn error rejects at once.
 */
export async function startS4(runDir, tag, fakePorts, { pickPort = freePort, file = path.join(DEBUG_DIR, 's4-prerender-stream') } = {}) {
  let last;
  for (let attempt = 1; attempt <= BIND_ATTEMPTS; attempt++) {
    const result = await launchS4(runDir, `${tag}-a${attempt}`, fakePorts, await pickPort(), file);
    if (result.proc) return { ...result.proc, attempts: attempt };
    last = result.error;
    if (!result.retry) throw last;
  }
  throw new Error(`s4 could not bind a port in ${BIND_ATTEMPTS} attempts`, { cause: last });
}

/** Client for the fake's control API. */
export class Control {
  constructor(port) {
    this.base = `http://127.0.0.1:${port}`;
  }

  async post(route, body) {
    const res = await fetch(`${this.base}${route}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(5_000),
    });
    if (res.status !== 204) throw new Error(`control ${route} answered ${res.status}`);
  }

  script(method, reply) {
    return this.post('/script', { method, reply });
  }

  queue(method, replies) {
    return this.post('/queue', { method, replies });
  }

  stream(steps) {
    return this.post('/stream', { steps });
  }

  async calls() {
    return (await fetch(`${this.base}/calls`, { signal: AbortSignal.timeout(5_000) })).json();
  }

  async web() {
    return (await fetch(`${this.base}/web`, { signal: AbortSignal.timeout(5_000) })).json();
  }
}

const NOW = Date.now();

/** The signed-in baseline every test starts from. */
export const BASELINE = {
  GetSession: { ok: { userId: 7, username: 'e2e-user', isAdmin: false, csrf: CSRF } },
  ListBoxesPage: {
    ok: {
      asOfMs: NOW,
      rows: [
        { name: 'c-never', state: 4 },
        { name: 'b-live', state: 1, version: '1.2.3', heartbeatAgeS: 4, busy: true, runningJobId: '42' },
        { name: 'a-lost', state: 3, version: '1.2.0', heartbeatAgeS: 9000 },
      ],
    },
  },
  ListJobsPage: {
    ok: {
      jobs: [
        { jobId: '42', state: 2, box: 'b-live', repo: 'org/repo', createdMs: NOW - 60_000 },
        { jobId: '43', state: 4, box: 'a-lost', repo: 'org/other', createdMs: NOW - 120_000, durationS: 42 },
      ],
    },
  },
  GetJob: {
    ok: {
      jobId: '42',
      state: 2,
      repo: 'org/repo',
      baseRef: 'main',
      prompt: 'fix the flaky test',
      phase: 'running',
      progress: 'step 2',
      branch: 'fleet/job-1',
      prUrl: 'https://github.example/org/repo/pull/7',
      createdAtMs: NOW - 60_000,
    },
  },
  ReadTranscript: { ok: { chunks: [{ seq: 1, text: 'hello transcript line' }], done: true } },
  GetJobTiming: {
    ok: {
      summary: { wallMs: 1000, apiWaitMs: 400, toolMs: 300, shellMs: 200, idleMs: 60, overheadMs: 40 },
      commands: [
        { id: 't-1', command: 'cargo test', startedMs: 10, endedMs: 30, durationMs: 20, exitCode: 0, log: 'test result: ok' },
        { id: 't-live', command: 'tail -f build.log', startedMs: 40, durationMs: 5, log: '' },
      ],
    },
  },
  ListApiTokens: {
    ok: {
      tokens: [
        { id: 11, label: 'laptop', createdAt: '2026-11-01T10:00:00Z', revoked: false },
        { id: 12, label: 'old-ci', createdAt: '2026-10-01T10:00:00Z', revoked: true },
      ],
    },
  },
  ListPasskeys: {
    ok: {
      passkeys: [
        { id: 21, createdAt: '2026-09-01T10:00:00Z', lastUsedAt: '2026-11-10T10:00:00Z' },
        { id: 22, createdAt: '2026-09-02T10:00:00Z' },
      ],
    },
  },
  CreateApiToken: { ok: { id: 13, token: 'fleet_e2e_token_secret' } },
  CreateDeviceCode: { ok: { code: 'ABCD-1234', minutes: 10 } },
  RevokeApiToken: { empty: true },
  DeletePasskey: { empty: true },
  StreamShellLog: { empty: true },
};

async function reset(control) {
  for (const [method, reply] of Object.entries(BASELINE)) await control.script(method, reply);
  await control.stream([{ end: true }]);
}

/** Adds the session cookie for both hosts the stack is reached on. */
export async function signIn(context, stack) {
  await context.addCookies(
    [stack.origin, stack.foreign].map((url) => ({
      name: COOKIE,
      value: SID,
      domain: new URL(url).hostname,
      path: '/',
      secure: true,
      httpOnly: true,
      sameSite: 'Lax',
    })),
  );
}

export const test = base.extend({
  stack: [
    async ({}, use, workerInfo) => {
      const runDir = process.env.S4_E2E_RUN;
      if (!runDir || !SID || !CSRF) throw new Error('global setup did not run');
      const tag = `w${workerInfo.workerIndex}-${Date.now()}`;
      const fake = await startFake(runDir, tag);
      let s4;
      try {
        s4 = await startS4(runDir, tag, fake.ports);
        await use({ origin: s4.origin, foreign: s4.foreign, web: `http://127.0.0.1:${fake.ports.web}`, control: new Control(fake.ports.control) });
      } finally {
        if (s4) await s4.stop();
        await fake.stop();
      }
    },
    { scope: 'worker', timeout: 60_000 },
  ],

  control: async ({ stack }, use) => {
    await reset(stack.control);
    await use(stack.control);
  },

  guard: async ({ context }, use) => {
    const violations = [];
    const errors = [];
    await context.exposeBinding('__s4Violation', (_source, v) => {
      violations.push(v);
    });
    await context.addInitScript(() => {
      window.addEventListener(
        'securitypolicyviolation',
        (e) => {
          window.__s4Violation({ directive: e.violatedDirective, blocked: e.blockedURI, source: e.sourceFile, line: e.lineNumber });
        },
        true,
      );
    });
    const allowed = [];
    context.on('console', (m) => {
      if (m.type() === 'error') errors.push(m.text());
    });
    context.on('weberror', (e) => errors.push(`pageerror: ${e.error().message}`));
    await use({
      violations,
      errors,
      allow: (re) => allowed.push(re),
    });
    expect(violations, 'securitypolicyviolation events').toEqual([]);
    expect(errors.filter((t) => !allowed.some((re) => re.test(t))), 'console errors').toEqual([]);
  },

  page: async ({ context, stack, control, guard }, use) => {
    await signIn(context, stack);
    const page = await context.newPage();
    await use(page);
  },
});

export { expect };

/** Index into `control.calls()` taken before an action, to read only the calls it caused. */
export async function mark(control) {
  return (await control.calls()).length;
}

/** Calls made after `from`, optionally only of `method`. Throws unless every call carried exactly the client token. */
export async function callsSince(control, from, method) {
  const all = (await control.calls()).slice(from);
  if (!all.every((c) => c.client.length === 1 && c.client[0] === CLIENT)) {
    throw new Error('an upstream call lacked the client token');
  }
  return method === undefined ? all : all.filter((c) => c.method === method);
}

import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import { CRATE, OUT_DIR } from './paths.mjs';

const BUILD_DEADLINE_MS = 480_000;

function build() {
  return new Promise((resolve, reject) => {
    const child = spawn('cargo', ['build', '--bin', 's4-prerender-stream', '--example', 'fake-fleet'], {
      cwd: CRATE,
      stdio: ['ignore', 'ignore', 'inherit'],
    });
    const timer = setTimeout(() => {
      process.kill(child.pid, 'SIGKILL');
      reject(new Error('cargo build deadline exceeded'));
    }, BUILD_DEADLINE_MS);
    child.once('error', (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once('exit', (code) => {
      clearTimeout(timer);
      if (code === 0) resolve();
      else reject(new Error(`cargo build exited ${code}`));
    });
  });
}

/** Builds the binaries and creates a fresh run directory holding the credentials and child logs. */
export default async function globalSetup() {
  await build();
  const stamp = new Date().toISOString().replace(/[:.]/g, '-');
  const runDir = path.join(OUT_DIR, `run-${stamp}-${randomBytes(3).toString('hex')}`);
  fs.mkdirSync(runDir, { recursive: true });
  process.env.S4_E2E_RUN = runDir;
  process.env.S4_E2E_SID = `e2e-sid-${randomBytes(12).toString('hex')}`;
  process.env.S4_E2E_CSRF = `e2e-csrf-${randomBytes(12).toString('hex')}`;
  process.env.S4_E2E_CLIENT = `e2e-client-${randomBytes(12).toString('hex')}`;
}

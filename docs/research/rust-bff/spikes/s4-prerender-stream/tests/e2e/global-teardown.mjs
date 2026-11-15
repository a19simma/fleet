import { randomBytes } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import { OUT_DIR } from './paths.mjs';

/** Returns one entry per log file and credential found in `dir`. */
function grepLogs(dir, secrets) {
  const logs = fs.readdirSync(dir).filter((f) => f.endsWith('.log'));
  const leaks = [];
  for (const file of logs) {
    const text = fs.readFileSync(path.join(dir, file), 'latin1');
    secrets.forEach((secret, i) => {
      if (text.includes(secret)) leaks.push(`${file}: ${i === 0 ? 'session id' : 'csrf'}`);
    });
  }
  return { logs, leaks };
}

function plantedControl() {
  const stamp = new Date().toISOString().replace(/[:.]/g, '-');
  const dir = path.join(OUT_DIR, `grep-control-${stamp}-${randomBytes(3).toString('hex')}`);
  fs.mkdirSync(dir, { recursive: true });
  const sentinels = [`e2e-sid-${randomBytes(12).toString('hex')}`, `e2e-csrf-${randomBytes(12).toString('hex')}`];
  fs.writeFileSync(
    path.join(dir, 's4-control.log'),
    `cookie: fleet_session=${sentinels[0]}\n{"csrf":"${sentinels[1]}"}\n`,
  );
  const { leaks } = grepLogs(dir, sentinels);
  if (!leaks.some((l) => l.endsWith('session id')) || !leaks.some((l) => l.endsWith('csrf'))) {
    throw new Error('log grep: positive control failed, planted session id and csrf not found');
  }
}

/** Fails the run when any child log holds the session id or the CSRF token. */
export default async function globalTeardown() {
  const runDir = process.env.S4_E2E_RUN;
  const secrets = [process.env.S4_E2E_SID, process.env.S4_E2E_CSRF];
  if (!runDir || secrets.some((s) => !s)) throw new Error('log grep: run directory or credentials missing');
  plantedControl();
  const { logs, leaks } = grepLogs(runDir, secrets);
  if (!logs.some((f) => f.startsWith('s4-'))) throw new Error('log grep: no s4 log captured');
  const control = logs.some(
    (f) => f.startsWith('fake-') && /"control":\d+/.test(fs.readFileSync(path.join(runDir, f), 'latin1')),
  );
  if (!control) throw new Error('log grep: positive control failed, fake port line not found');
  if (leaks.length > 0) throw new Error(`log grep found credentials: ${leaks.join(', ')}`);
  process.stdout.write(`log grep: ${logs.length} logs clean of session id and csrf\n`);
}

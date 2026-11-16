import { chromium } from 'playwright';
import { readFileSync, writeFileSync } from 'node:fs';

const url = process.argv[2] ?? 'http://127.0.0.1:3100/';
const file = new URL('./web/src/Counter.svelte', import.meta.url).pathname;
const orig = readFileSync(file, 'utf8');
const logs = [];
const browser = await chromium.launch();
const page = await browser.newPage();
page.on('console', (m) => logs.push(m.text()));
page.on('pageerror', (e) => logs.push('PAGEERROR ' + e.message));
page.on('websocket', (ws) => logs.push('WS open ' + ws.url()));
let ok = false;
try {
  await page.goto(url);
  await page.waitForSelector('#title');
  await page.click('#inc');
  await page.click('#inc');
  await page.evaluate(() => { window.__marker = 1; });
  const before = await page.textContent('#title');
  writeFileSync(file, orig.replace('Hello original', 'Hello edited'));
  await page.waitForFunction(() => document.getElementById('title').textContent === 'Hello edited', null, { timeout: 10000 });
  const marker = await page.evaluate(() => window.__marker);
  const btn = await page.textContent('#inc');
  const hot = logs.some((l) => l.includes('[vite] hot updated'));
  const connected = logs.some((l) => l.includes('[vite] connected'));
  console.log(JSON.stringify({ before, marker, btn, hot, connected }));
  ok = marker === 1 && hot;
} catch (e) {
  console.log('FAIL', e.message);
} finally {
  writeFileSync(file, orig);
  console.log(logs.join('\n'));
  await browser.close();
}
console.log(ok ? 'HMR YES' : 'HMR NO');

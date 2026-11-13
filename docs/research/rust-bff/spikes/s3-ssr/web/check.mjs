import { chromium } from 'playwright';

const base = process.env.BASE ?? 'http://127.0.0.1:3300';

async function run(path) {
  const browser = await chromium.launch();
  const page = await browser.newPage();
  const logs = [];
  page.on('console', (m) => logs.push(`[${m.type()}] ${m.text()}`));
  page.on('pageerror', (e) => logs.push(`[pageerror] ${e.message}`));
  await page.goto(base + path, { waitUntil: 'networkidle' });
  await page.evaluate(() => console.warn('positive-control'));
  const before = await page.locator('h1').textContent();
  const htmlBefore = await page.locator('#app').innerHTML();
  await page.click('#counter');
  const counter = await page.locator('#counter').textContent();
  const h1After = await page.locator('h1').textContent();
  const lis = await page.locator('li').allTextContents();
  await browser.close();
  const bad = logs.filter((l) => /hydrat|mismatch/i.test(l));
  return { path, before, h1After, counter, lis, htmlBefore, logs, bad };
}

for (const p of ['/', '/?mismatch=1', '/?struct=1']) {
  console.log(JSON.stringify(await run(p), null, 2));
}

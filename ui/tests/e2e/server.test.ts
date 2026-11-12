import { expect, test } from '@playwright/test';

test('healthz and readyz are 200 with the fake fleet-server up', async ({ request }) => {
	expect((await request.get('/healthz')).status()).toBe(200);
	expect((await request.get('/readyz')).status()).toBe(200);
});

test('proxy passes two Set-Cookie values and a 303 Location through node build', async ({ request }) => {
	const res = await request.post('/passkey/login/finish', {
		data: '{}',
		headers: { 'content-type': 'application/json' },
		maxRedirects: 0
	});
	expect(res.status()).toBe(303);
	expect(res.headers()['location']).toBe('/jobs?from=passkey');
	const cookies = res
		.headersArray()
		.filter((h) => h.name.toLowerCase() === 'set-cookie')
		.map((h) => h.value);
	expect(cookies).toEqual([
		'__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict',
		'second=2; Path=/'
	]);
});

test('proxy streams an unported page body', async ({ request }) => {
	const res = await request.get('/stream');
	expect(res.status()).toBe(200);
	expect(await res.text()).toBe('first;second');
});

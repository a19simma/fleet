import { createServer } from 'node:http';

const port = Number(process.env.FAKE_UPSTREAM_PORT ?? '4173');

createServer((req, res) => {
	if (req.url === '/passkey/login/finish') {
		res.writeHead(303, {
			location: '/jobs?from=passkey',
			'set-cookie': [
				'__Host-fleet_session=abc; Path=/; Secure; HttpOnly; SameSite=Strict',
				'second=2; Path=/'
			]
		});
		res.end();
		return;
	}
	if (req.url === '/static/passkey.js') {
		res.writeHead(200, { 'content-type': 'text/javascript' });
		res.end('');
		return;
	}
	if (req.url === '/stream') {
		res.writeHead(200, { 'content-type': 'text/plain' });
		res.write('first;');
		setTimeout(() => res.end('second'), 300);
		return;
	}
	res.writeHead(200, { 'content-type': 'text/plain' });
	res.end(`upstream ${req.method} ${req.url}`);
}).listen(port, '127.0.0.1');

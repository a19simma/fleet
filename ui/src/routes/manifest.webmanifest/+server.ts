import type { RequestHandler } from './$types';

const MANIFEST = {
	name: 'Fleet',
	short_name: 'Fleet',
	start_url: '/decisions',
	scope: '/',
	display: 'standalone',
	background_color: '#0d1117',
	theme_color: '#0d1117',
	icons: [{ src: '/icon.svg', sizes: 'any', type: 'image/svg+xml', purpose: 'any' }]
};

/** The web app manifest. Installing the app is what lets iOS deliver web push. */
export const GET: RequestHandler = () =>
	new Response(JSON.stringify(MANIFEST), {
		headers: { 'content-type': 'application/manifest+json', 'cache-control': 'public, max-age=3600' }
	});

import type { RequestHandler } from './$types';

const ICON =
	'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="12" fill="#0d1117"/><path d="M32 14 52 50H12z" fill="#d29922"/></svg>';

/** The app icon. */
export const GET: RequestHandler = () =>
	new Response(ICON, { headers: { 'content-type': 'image/svg+xml', 'cache-control': 'public, max-age=86400' } });

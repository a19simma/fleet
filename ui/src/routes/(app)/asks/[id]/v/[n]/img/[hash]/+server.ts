import { error } from '@sveltejs/kit';
import { fixturePng } from '#lib/server/asks/png.js';
import { callerOf } from '#lib/server/asks/caller.js';
import { askSource } from '#lib/server/asks/source.js';
import type { RequestHandler } from './$types';

const HASH = /^[0-9a-f]{64}$/;

/**
 * Same-origin image route. It checks that the signed-in user owns the ask and that the hash belongs to the version,
 * then answers with a fixed image type and the isolating headers. Until the image backend lands the bytes are a fixture.
 */
export const GET: RequestHandler = async ({ locals, url, params }) => {
	const caller = callerOf(locals, url);
	if (!HASH.test(params.hash) || !/^\d{1,4}$/.test(params.n)) error(404, 'Not found');
	const ask = await askSource().get(caller, params.id);
	if (ask === undefined) error(404, 'Not found');
	const n = Number(params.n);
	const version = ask.version === n ? ask : ask.history.find((h) => h.version === n);
	if (version === undefined) error(404, 'Not found');
	const refs = version.kind === 'decision' ? version.spec.options.map((o) => o.image?.hash) : version.spec.steps.map((s) => s.image?.hash);
	if (!refs.includes(params.hash)) error(404, 'Not found');
	return new Response(new Uint8Array(fixturePng(params.hash)), {
		headers: {
			'content-type': 'image/png',
			'x-content-type-options': 'nosniff',
			'content-security-policy': "default-src 'none'; sandbox",
			'cache-control': 'private, max-age=3600'
		}
	});
};

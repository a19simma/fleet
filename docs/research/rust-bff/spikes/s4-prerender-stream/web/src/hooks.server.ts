import type { Handle } from '@sveltejs/kit';
import { statusInfo } from '#lib/console/status.js';
import { NEEDS_JS_PAGE } from '#lib/messages.js';

const FALLBACK_PATH = '/[fallback]';
const SHELL = '<div id="shell">';
const HEAD_END = '</head>';
const TITLE = '<title>Fleet</title>';

const NOTICE =
	'<main id="needs-js" class="p-4 lg:p-6">' +
	'<div class="flex items-baseline gap-2 rounded-field border border-s-[3px] border-neutral bg-sunken px-3 py-2 wrap-anywhere border-s-warning" role="alert" data-kind="warning">' +
	`<span class="shrink-0" aria-hidden="true">${statusInfo('needs-me').glyph}</span>` +
	`<span class="min-w-0"><span class="sr-only">Warning:</span>${NEEDS_JS_PAGE}</span>` +
	'</div></main>';

/** Gives the `200.html` fallback a fixed title and puts the static needs-JS notice before its shell; other pages pass through. */
export const handle: Handle = ({ event, resolve }) =>
	resolve(event, {
		transformPageChunk: ({ html }) =>
			event.url.pathname === FALLBACK_PATH ? html.replace(HEAD_END, TITLE + HEAD_END).replace(SHELL, NOTICE + SHELL) : html
	});

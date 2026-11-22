import { version } from '$app/env';
import { assets, immutable } from '$app/manifest';
import { self as sw } from '$app/service-worker';
import { GENERIC_TEXT, NOTIFICATION_TAG, parseSummary, targetUrl, textFor, type PendingSummary } from '#lib/asks/notify.js';

const CACHE = `fleet-shell-${version}`;
const SHELL: readonly string[] = [...immutable, ...assets].map((f) => f.path);

sw.addEventListener('install', (event) => {
	event.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)));
});

sw.addEventListener('activate', (event) => {
	event.waitUntil(
		caches
			.keys()
			.then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
			.then(() => sw.clients.claim())
	);
});

sw.addEventListener('fetch', (event) => {
	const url = new URL(event.request.url);
	if (event.request.method !== 'GET' || url.origin !== sw.location.origin || !SHELL.includes(url.pathname)) return;
	event.respondWith(caches.match(event.request).then((hit) => hit ?? fetch(event.request)));
});

async function fetchSummary(): Promise<PendingSummary | undefined> {
	try {
		const res = await fetch('/decisions/summary', { credentials: 'same-origin', headers: { accept: 'application/json' } });
		return res.ok ? parseSummary(await res.json()) : undefined;
	} catch {
		return undefined;
	}
}

async function show(summary: PendingSummary | undefined): Promise<void> {
	const text = textFor(summary);
	await sw.registration.showNotification(text.title, {
		body: text.body,
		tag: NOTIFICATION_TAG,
		icon: '/icon.svg',
		data: { url: targetUrl(summary) }
	});
}

sw.addEventListener('push', (event) => {
	event.waitUntil(
		sw.registration
			.showNotification(GENERIC_TEXT.title, {
				body: GENERIC_TEXT.body,
				tag: NOTIFICATION_TAG,
				icon: '/icon.svg',
				data: { url: targetUrl(undefined) }
			})
			.then(fetchSummary)
			.then(show)
	);
});

sw.addEventListener('notificationclick', (event) => {
	event.notification.close();
	const data: unknown = event.notification.data;
	const raw = typeof data === 'object' && data !== null ? (data as Record<string, unknown>)['url'] : undefined;
	const target = typeof raw === 'string' && raw.startsWith('/decisions/') ? raw : '/decisions/review';
	event.waitUntil(
		sw.clients.matchAll({ type: 'window', includeUncontrolled: true }).then(async (all) => {
			const open = all.find((c) => new URL(c.url).origin === sw.location.origin);
			if (open === undefined) return sw.clients.openWindow(target);
			await open.focus();
			return open.navigate(target);
		})
	);
});

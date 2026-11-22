/** What the service worker knows about the pending asks, from `/decisions/summary`. */
export interface PendingSummary {
	readonly count: number;
	readonly id?: string;
	readonly title?: string;
}

/** The text of a notification. */
export interface NotificationText {
	readonly title: string;
	readonly body: string;
}

/** The tag every ask notification carries, so a later one replaces the earlier. */
export const NOTIFICATION_TAG = 'fleet-ask';

const MAX_BODY = 120;

/** The generic text shown at once, before any fetch. WebKit revokes a subscription after three silent pushes. */
export const GENERIC_TEXT: NotificationText = { title: 'Fleet', body: 'Something needs you.' };

/** Parses the summary JSON, once, where the service worker reads it. Anything else is `undefined`. */
export function parseSummary(raw: unknown): PendingSummary | undefined {
	if (typeof raw !== 'object' || raw === null) return undefined;
	const r = raw as Record<string, unknown>;
	const count = r['count'];
	if (typeof count !== 'number' || !Number.isInteger(count) || count < 0 || count > 10_000) return undefined;
	const id = typeof r['id'] === 'string' && /^[\w-]{1,64}$/.test(r['id']) ? r['id'] : undefined;
	const title = typeof r['title'] === 'string' ? r['title'].slice(0, MAX_BODY) : undefined;
	return { count, ...(id === undefined ? {} : { id }), ...(title === undefined ? {} : { title }) };
}

/** The replacement text once the summary is known. */
export function textFor(summary: PendingSummary | undefined): NotificationText {
	if (summary === undefined || summary.count === 0) return GENERIC_TEXT;
	if (summary.count === 1 && summary.title !== undefined) return { title: 'Fleet: 1 decision waiting', body: summary.title };
	return { title: `Fleet: ${summary.count} decisions waiting`, body: 'Open Fleet to review them.' };
}

/** Where a tap on the notification opens. */
export function targetUrl(summary: PendingSummary | undefined): string {
	return summary?.count === 1 && summary.id !== undefined ? `/decisions/review?focus=${summary.id}` : '/decisions/review';
}

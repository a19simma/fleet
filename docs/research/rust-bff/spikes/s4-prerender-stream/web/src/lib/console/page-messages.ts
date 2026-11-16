/** Fixed page messages per HTTP status. RPC text never reaches a page. */
export const PAGE_MESSAGES = {
	403: 'You do not have access to this page.',
	404: 'This page does not exist or was moved.',
	500: 'Something went wrong.',
	503: 'Fleet server is unreachable. Try again.'
} as const;

/** A status with its own fixed message. */
export type PageStatus = keyof typeof PAGE_MESSAGES;

/** The fixed message for `status`; any status without one reads as 500. */
export function pageMessage(status: number): string {
	return status === 403 || status === 404 || status === 503 ? PAGE_MESSAGES[status] : PAGE_MESSAGES[500];
}

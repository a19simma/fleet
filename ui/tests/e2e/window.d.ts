/**
 * Browser globals the e2e tests install through `page.addInitScript`.
 */
declare global {
	interface Window {
		/** CSP violations recorded by the `securitypolicyviolation` listener. */
		__csp?: { readonly directive: string; readonly source: string }[];
	}
}

export {};

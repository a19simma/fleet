/**
 * Content Security Policy for every page.
 *
 * SvelteKit runs in nonce mode, appends a per-request nonce to `script-src`
 * and `style-src`, and sends the policy as a response header.
 */
export const csp = {
	mode: 'nonce' as const,
	directives: {
		'default-src': ['self' as const],
		'script-src': ['self' as const],
		'style-src': ['self' as const],
		'img-src': ['self' as const],
		'object-src': ['none' as const],
		'base-uri': ['none' as const],
		'form-action': ['self' as const],
		'frame-ancestors': ['none' as const]
	}
};

/** Copy shared by more than one page. */

/**
 * Login notice before passkey.js runs. Byte-equal to the server's `MESSAGE_NEEDS_JS` in
 * `src/login.rs`; `messages.test.ts` fails when the two drift.
 */
export const NEEDS_JS_SIGN_IN = 'Passkey sign-in needs JavaScript in this browser.';

/** Signed-in shell notice before the SPA hydrates. */
export const NEEDS_JS_PAGE = 'Fleet needs JavaScript in this browser to load this page.';

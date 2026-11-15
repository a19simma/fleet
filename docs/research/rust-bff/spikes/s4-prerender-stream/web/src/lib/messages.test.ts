import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, test } from 'vitest';
import { NEEDS_JS_PAGE, NEEDS_JS_SIGN_IN } from './messages.js';

const LOGIN_RS = fileURLToPath(new URL('../../../src/login.rs', import.meta.url));

test('needs_js_sign_in_matches_server_message_needs_js', () => {
	const rust = readFileSync(LOGIN_RS, 'utf8');
	expect(rust).toContain(`pub const MESSAGE_NEEDS_JS: &str = ${JSON.stringify(NEEDS_JS_SIGN_IN)};`);
});

test('needs_js_page_text', () => {
	expect(NEEDS_JS_PAGE).toBe('Fleet needs JavaScript in this browser to load this page.');
});

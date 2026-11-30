import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const html = readFileSync(new URL('./app.html', import.meta.url), 'utf8');

describe('app.html', () => {
	it('extends the viewport under the notch so safe-area insets are non-zero on iOS', () => {
		expect(html).toMatch(/<meta name="viewport" content="[^"]*viewport-fit=cover[^"]*"/);
	});

	it('marks the page as an installable web app for iOS', () => {
		expect(html).toContain('name="apple-mobile-web-app-capable" content="yes"');
		expect(html).toContain('name="apple-mobile-web-app-status-bar-style"');
	});

	it('ships the telemetry marker off, for the server to switch on', () => {
		expect(html).toContain('<meta name="fleet-telemetry" content="0" />');
	});
});

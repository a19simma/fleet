import { render } from 'svelte/server';
import { describe, expect, it } from 'vitest';
import StatusBadge from './StatusBadge.svelte';

function text(html: string): string {
	return html
		.replace(/<!--[^]*?-->/g, '')
		.replace(/<[^>]+>/g, ' ')
		.replace(/\s+/g, ' ')
		.trim();
}

describe('StatusBadge', () => {
	it.each([
		['needs-me', '▲', 'Needs me', 'text-warning'],
		['failed', '✕', 'Failed', 'text-error'],
		['lost', '✕', 'Lost', 'text-error'],
		['running', '●', 'Running', 'text-info'],
		['queued', '○', 'Queued', 'text-muted'],
		['done', '✓', 'Done', 'text-success'],
		['inactive', '–', 'Inactive', 'text-muted']
	])('renders %s', (status, glyph, label, tone) => {
		const { body } = render(StatusBadge, { props: { status } });
		expect(text(body)).toBe(`${glyph} ${label}`);
		expect(body).toContain(`data-status="${status}"`);
		expect(body).toContain(tone);
	});

	it('renders the unknown fallback without echoing the input', () => {
		const { body } = render(StatusBadge, { props: { status: '<b>bogus</b>' } });
		expect(text(body)).toBe('? Unknown');
		expect(body).toContain('data-status="unknown"');
		expect(body).not.toContain('bogus');
	});

	it('pulses only while running', () => {
		expect(render(StatusBadge, { props: { status: 'running' } }).body).toContain('animate-status-pulse');
		expect(render(StatusBadge, { props: { status: 'queued' } }).body).not.toContain('animate-status-pulse');
	});
});

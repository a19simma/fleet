import { describe, expect, it } from 'vitest';
import { isHttpsUrl, localHref } from './safe-href.js';

const long = 'a'.repeat(100_000);

describe('localHref', () => {
	const table: [string, string, string | undefined][] = [
		['path', '/jobs', '/jobs'],
		['query and fragment', '/jobs?a=1#x', '/jobs?a=1#x'],
		['root', '/', '/'],
		['empty', '', undefined],
		['relative', 'jobs', undefined],
		['javascript', 'javascript:alert(1)', undefined],
		['javascript mixed case', 'JaVaScRiPt:alert(1)', undefined],
		['javascript leading space', ' javascript:alert(1)', undefined],
		['javascript leading control', '\u0001javascript:alert(1)', undefined],
		['tab inside scheme', 'java\tscript:alert(1)', undefined],
		['CR inside scheme', 'java\rscript:alert(1)', undefined],
		['LF inside scheme', 'java\nscript:alert(1)', undefined],
		['entity-encoded scheme', '&#106;avascript:alert(1)', undefined],
		['percent-encoded scheme', '%6Aavascript:alert(1)', undefined],
		['data', 'data:text/html,<script>alert(1)</script>', undefined],
		['vbscript', 'vbscript:msgbox(1)', undefined],
		['https absolute', 'https://evil.test', undefined],
		['protocol-relative', '//evil.test', undefined],
		['protocol-relative userinfo', '//user@evil.test/', undefined],
		['slash backslash', '/\\evil.test', undefined],
		['double backslash', '\\\\evil.test', undefined],
		['protocol-relative IPv6', '//[::1]/', undefined],
		['leading space path', ' /jobs', undefined],
		['CR in path', '/a\rb', undefined],
		['LF in path', '/a\nb', undefined],
		['CRLF in path', '/a\r\nb', undefined],
		['tab in path', '/a\tb', undefined],
		['NUL in path', '/a\u0000', undefined],
		['DEL in path', '/a\u007f', undefined],
		['NEL in path', '/a\u0085b', undefined],
		['C1 in path', '/a\u009bb', undefined],
		['space in path', '/a b', undefined],
		['no-break space in path', '/a\u{a0}b', undefined],
		['line separator in path', '/a\u{2028}b', undefined],
		['bidi override in path', '/a\u{202e}b', undefined],
		['zero width space in path', '/a\u{200b}b', undefined],
		['zero width joiner in path', '/a\u{200d}b', undefined],
		['right-to-left mark in path', '/a\u{200f}b', undefined],
		['percent-encoded CRLF stays inert', '/a%0d%0ab', '/a%0d%0ab'],
		['at sign in path', '/@evil.test', '/@evil.test'],
		['bracketed path', '/[::1]', '/[::1]'],
		['non-ASCII path', '/ünïcødé', '/ünïcødé'],
		['over-long path', `/${long}`, `/${long}`]
	];
	it.each(table)('%s', (_name, href, want) => {
		expect(localHref(href)).toBe(want);
	});
});

describe('isHttpsUrl', () => {
	const table: [string, string, boolean][] = [
		['https', 'https://git.test/pr/1', true],
		['upper-case scheme', 'HTTPS://git.test/', true],
		['IPv6 host', 'https://[::1]/', true],
		['non-ASCII host', 'https://ünï.test/', true],
		['over-long path', `https://git.test/${long}`, true],
		['leading space stripped by the URL parser', ' https://git.test/', true],
		['tab inside scheme stripped by the URL parser', 'ht\ttps://git.test/', true],
		['trailing CRLF stripped by the URL parser', 'https://git.test/\r\n', true],
		['backslash after scheme', 'https:\\\\git.test/', true],
		['empty userinfo', 'https://@git.test/', true],
		['http', 'http://git.test/pr/1', false],
		['empty', '', false],
		['scheme only', 'https://', false],
		['not a url', 'not a url', false],
		['protocol-relative', '//git.test/', false],
		['javascript', 'javascript:alert(1)', false],
		['javascript mixed case', 'JaVaScRiPt:alert(1)', false],
		['data', 'data:text/html,x', false],
		['vbscript', 'vbscript:msgbox(1)', false],
		['entity-encoded scheme', '&#104;ttps://git.test/', false],
		['percent-encoded scheme', '%68ttps://git.test/', false],
		['userinfo', 'https://git.test@evil.test/', false],
		['userinfo with password', 'https://user:pw@git.test/', false],
		['password only', 'https://:pw@git.test/', false]
	];
	it.each(table)('%s', (_name, url, want) => {
		expect(isHttpsUrl(url)).toBe(want);
	});
});

const TRACEPARENT = /^00-([0-9a-f]{32})-([0-9a-f]{16})-0[01]$/;

const ZERO_TRACE = '0'.repeat(32);

const ZERO_SPAN = '0'.repeat(16);

function hex(bytes: number): string {
	return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (b) => b.toString(16).padStart(2, '0')).join('');
}

/** A random non-zero 128-bit trace id as 32 lowercase hex characters. */
export function traceId(): string {
	const id = hex(16);
	return id === ZERO_TRACE ? traceId() : id;
}

/** A random non-zero 64-bit span id as 16 lowercase hex characters. */
export function spanId(): string {
	const id = hex(8);
	return id === ZERO_SPAN ? spanId() : id;
}

/** True for a 32 character lowercase hex trace id that is not all zero. */
export function isTraceId(value: string): boolean {
	return /^[0-9a-f]{32}$/.test(value) && value !== ZERO_TRACE;
}

/** True for a 16 character lowercase hex span id that is not all zero. */
export function isSpanId(value: string): boolean {
	return /^[0-9a-f]{16}$/.test(value) && value !== ZERO_SPAN;
}

/** The W3C `traceparent` value for a sampled span. */
export function formatTraceparent(trace: string, span: string): string {
	return `00-${trace}-${span}-01`;
}

/** The accepted `traceparent` value, or `undefined` when it is malformed, all-zero or not version 00. */
export function validTraceparent(value: string | null): string | undefined {
	const match = value === null ? null : TRACEPARENT.exec(value);
	if (match === null || match[1] === ZERO_TRACE || match[2] === ZERO_SPAN) return undefined;
	return value ?? undefined;
}

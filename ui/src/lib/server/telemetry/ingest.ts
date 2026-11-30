import { MAX_BODY_BYTES, SERVER_GLOBAL_PER_SEC, SERVER_IP_BURST, SERVER_IP_PER_MIN } from '#lib/telemetry/limits.js';
import { parseBatch } from '#lib/telemetry/schema.js';
import type { Forwarder } from './forward.js';
import { KeyedLimiter } from './limiter.js';
import { toOtlp } from './otlp.js';

/** Handles one `POST /telemetry` and always answers 204. */
export type Ingest = (request: Request, clientAddress: string) => Promise<Response>;

/** Dependencies of {@link createIngest}, injected so tests use fakes. */
export interface IngestDeps {
	readonly origin: URL;
	readonly forwarder: Forwarder;
	readonly now: () => number;
}

const NO_CONTENT = (): Response => new Response(null, { status: 204 });

const GLOBAL = 'global';

function sameOrigin(request: Request, origin: URL): boolean {
	const site = request.headers.get('sec-fetch-site');
	if (site !== null) return site === 'same-origin';
	return request.headers.get('origin') === origin.origin;
}

async function readCapped(request: Request): Promise<string | undefined> {
	const length = Number(request.headers.get('content-length') ?? '0');
	if (!Number.isFinite(length) || length > MAX_BODY_BYTES || request.body === null) return undefined;
	const reader = request.body.getReader();
	const chunks: Uint8Array[] = [];
	let size = 0;
	try {
		for (let part = await reader.read(); !part.done; part = await reader.read()) {
			size += part.value.byteLength;
			if (size > MAX_BODY_BYTES) return undefined;
			chunks.push(part.value);
		}
	} finally {
		await reader.cancel().catch(() => undefined);
	}
	const bytes = new Uint8Array(size);
	let at = 0;
	for (const c of chunks) {
		bytes.set(c, at);
		at += c.byteLength;
	}
	return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
}

/**
 * Builds the ingest handler.
 *
 * Order: require a same-origin request, charge the address one token, read at most {@link MAX_BODY_BYTES}
 * bytes, parse once with `parseBatch`, spend the rest of the event count from the
 * per-address bucket and all of it from the global bucket, encode as OTLP and hand it to the forwarder.
 * Every refusal and every failure answers 204 with no body, so a client never
 * retries and nothing it sent is echoed.
 */
export function createIngest(deps: IngestDeps): Ingest {
	const perClient = new KeyedLimiter(SERVER_IP_BURST, SERVER_IP_PER_MIN, deps.now);
	const global = new KeyedLimiter(SERVER_GLOBAL_PER_SEC, SERVER_GLOBAL_PER_SEC * 60, deps.now);
	return async (request, clientAddress) => {
		try {
			if (!sameOrigin(request, deps.origin)) return NO_CONTENT();
			if (!perClient.take(clientAddress, 1)) return NO_CONTENT();
			const text = await readCapped(request);
			if (text === undefined) return NO_CONTENT();
			const batch = parseBatch(JSON.parse(text));
			if (batch === undefined) return NO_CONTENT();
			const cost = batch.events.length;
			if (!global.take(GLOBAL, cost) || !perClient.take(clientAddress, cost - 1)) return NO_CONTENT();
			deps.forwarder.submit(toOtlp(batch, deps.now()));
		} catch {
			return NO_CONTENT();
		}
		return NO_CONTENT();
	};
}

/** The ingest used until `useIngest` installs one: it drops everything. */
export const disabledIngest: Ingest = () => Promise.resolve(NO_CONTENT());

let installed: Ingest = disabledIngest;

/** Installs the ingest the route calls. */
export function useIngest(ingest: Ingest): void {
	installed = ingest;
}

/** The installed ingest, {@link disabledIngest} when none was installed. */
export function currentIngest(): Ingest {
	return installed;
}

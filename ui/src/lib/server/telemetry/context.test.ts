import { describe, expect, it } from 'vitest';
import { traceparentInterceptor } from '../grpc.js';
import { currentTraceparent, withTraceparent } from './context.js';

const tp = (c: string) => `00-${c.repeat(32)}-${c.repeat(16)}-01`;

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe('trace context', () => {
	it('is empty outside a request', () => {
		expect(currentTraceparent()).toBeUndefined();
	});

	it('keeps two concurrent requests apart across awaits', async () => {
		const seen = await Promise.all([
			withTraceparent(tp('a'), async () => (await delay(5), currentTraceparent())),
			withTraceparent(tp('b'), async () => (await delay(1), currentTraceparent()))
		]);
		expect(seen).toEqual([tp('a'), tp('b')]);
	});

	it('sets traceparent on the gRPC call only inside a request', async () => {
		const call = async (): Promise<string | null> => {
			let sent: string | null = null;
			const next = (req: { header: Headers }) => {
				sent = req.header.get('traceparent');
				return Promise.resolve({} as never);
			};
			await traceparentInterceptor(next as never)({ header: new Headers() } as never);
			return sent;
		};
		expect(await withTraceparent(tp('c'), call)).toBe(tp('c'));
		expect(await call()).toBeNull();
	});
});

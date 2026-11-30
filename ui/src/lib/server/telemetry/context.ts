import { AsyncLocalStorage } from 'node:async_hooks';

const store = new AsyncLocalStorage<string>();

/** Runs `fn` with `traceparent` as the current request's trace context. */
export function withTraceparent<T>(traceparent: string | undefined, fn: () => T): T {
	return traceparent === undefined ? fn() : store.run(traceparent, fn);
}

/** The validated `traceparent` of the request running now, if it sent one. */
export function currentTraceparent(): string | undefined {
	return store.getStore();
}

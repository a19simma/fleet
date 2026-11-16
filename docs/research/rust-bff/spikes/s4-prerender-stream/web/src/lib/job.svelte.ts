import type { ErrorStatus } from './api.js';
import { loadJob, type JobDetail } from './job.js';

/** State of the `/jobs/[id]` page. */
export class JobPage {
	detail: JobDetail | undefined = $state();
	error: ErrorStatus | undefined = $state();

	readonly #fetch: typeof fetch;
	readonly #navigate: (href: string) => void;
	readonly #path: () => string;

	constructor(fetchFn: typeof fetch, navigate: (href: string) => void, path: () => string) {
		this.#fetch = fetchFn;
		this.#navigate = navigate;
		this.#path = path;
	}

	/** Reads job `id`, raw or pretty; a 401 goes to sign-in. */
	async load(id: string, raw: boolean, signal?: AbortSignal): Promise<void> {
		this.error = undefined;
		this.detail = undefined;
		const r = await loadJob(this.#fetch, id, raw, this.#path(), signal);
		if (r.kind === 'aborted') return;
		if (r.kind === 'signed-out') this.#navigate(r.href);
		else if (r.kind === 'error') {
			this.error = r.status;
			this.detail = undefined;
		} else {
			this.error = undefined;
			this.detail = r.detail;
		}
	}
}

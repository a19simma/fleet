import { DEFAULT_FILTERS, type Boxes, type JobFilters, type Jobs, type ListResult, loadBoxes, loadJobs, parseJobFilters } from './lists.js';

abstract class ListPage<T> {
	data: T | undefined = $state();
	error: number | undefined = $state();

	readonly #navigate: (href: string) => void;

	constructor(navigate: (href: string) => void) {
		this.#navigate = navigate;
	}

	protected apply(r: ListResult<T>): void {
		if (r.kind === 'aborted') return;
		if (r.kind === 'signed-out') this.#navigate(r.href);
		else if (r.kind === 'error') {
			this.error = r.status;
			this.data = undefined;
		} else {
			this.error = undefined;
			this.data = r.body;
		}
	}
}

/** State of the `/boxes` page. */
export class BoxesPage extends ListPage<Boxes> {
	readonly #fetch: typeof fetch;
	readonly #path: () => string;

	constructor(fetchFn: typeof fetch, navigate: (href: string) => void, path: () => string) {
		super(navigate);
		this.#fetch = fetchFn;
		this.#path = path;
	}

	/** Reads the Box list; a 401 goes to sign-in. */
	async load(signal?: AbortSignal): Promise<void> {
		this.apply(await loadBoxes(this.#fetch, this.#path(), signal));
	}
}

/** State of the `/jobs` page; the filters come from the search string given to {@link JobsPage.load}. */
export class JobsPage extends ListPage<Jobs> {
	filters: JobFilters = $state(DEFAULT_FILTERS);

	readonly #fetch: typeof fetch;
	readonly #path: () => string;

	constructor(fetchFn: typeof fetch, navigate: (href: string) => void, path: () => string) {
		super(navigate);
		this.#fetch = fetchFn;
		this.#path = path;
	}

	/** Parses `search`, then reads the matching jobs; a 401 goes to sign-in. */
	async load(search: string, signal?: AbortSignal): Promise<void> {
		this.filters = parseJobFilters(search);
		this.apply(await loadJobs(this.#fetch, this.filters, this.#path(), signal));
	}
}

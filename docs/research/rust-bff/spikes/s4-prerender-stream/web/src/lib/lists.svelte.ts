import { DEFAULT_FILTERS, type Boxes, type JobFilters, type Jobs, type ListResult, loadBoxes, loadJobs, parseJobFilters } from './lists.js';

abstract class ListPage<T> {
	data: T | undefined = $state();
	error: number | undefined = $state();

	protected readonly fetchFn: typeof fetch;
	protected readonly path: () => string;
	readonly #navigate: (href: string) => void;

	constructor(fetchFn: typeof fetch, navigate: (href: string) => void, path: () => string) {
		this.fetchFn = fetchFn;
		this.#navigate = navigate;
		this.path = path;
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
	/** Reads the Box list; a 401 goes to sign-in. */
	async load(signal?: AbortSignal): Promise<void> {
		this.apply(await loadBoxes(this.fetchFn, this.path(), signal));
	}
}

/** State of the `/jobs` page; the filters come from the search string given to {@link JobsPage.load}. */
export class JobsPage extends ListPage<Jobs> {
	filters: JobFilters = $state(DEFAULT_FILTERS);

	/** Parses `search`, then reads the matching jobs; a 401 goes to sign-in. */
	async load(search: string, signal?: AbortSignal): Promise<void> {
		this.filters = parseJobFilters(search);
		this.apply(await loadJobs(this.fetchFn, this.filters, this.path(), signal));
	}
}

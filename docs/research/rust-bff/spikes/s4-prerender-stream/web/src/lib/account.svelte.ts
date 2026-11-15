import { isI64Id } from './api.js';
import { type Account, LABEL_BAD, loadAccount, parseCreated, parseDevice, parseLabel, postJson, type WriteResult } from './account.js';

/** Which form on the account page an error belongs to. */
export type FormName = 'create' | 'revoke' | 'passkey' | 'device';

const FALLBACK: Record<FormName, string> = {
	create: 'Could not create the token',
	revoke: 'Could not revoke the token',
	passkey: 'Could not delete the passkey',
	device: 'Could not create a device code'
};

/**
 * State and actions of the `/account` page.
 *
 * A new token secret and a device URL live only in this object until dismissed; nothing here
 * writes them to storage, the URL or the console.
 */
export class AccountPage {
	account: Account | undefined = $state();
	loadError: number | undefined = $state();
	reloadFailed = $state(false);
	pending: ReadonlySet<string> = $state(new Set());
	errors: Partial<Record<FormName, string>> = $state({});
	created: { label: string; secret: string } | undefined = $state();
	device: { url: string; minutes: number } | undefined = $state();

	readonly #fetch: typeof fetch;
	readonly #csrf: () => string | undefined;
	readonly #navigate: (href: string) => void;
	readonly #path: () => string;
	#generation = 0;

	constructor(fetchFn: typeof fetch, csrf: () => string | undefined, navigate: (href: string) => void, path: () => string) {
		this.#fetch = fetchFn;
		this.#csrf = csrf;
		this.#navigate = navigate;
		this.#path = path;
	}

	/** Reads the account; a 401 goes to sign-in. Only the newest of overlapping reads applies. */
	async load(signal?: AbortSignal): Promise<void> {
		await this.#read(false, signal);
	}

	/**
	 * Re-reads the account after a write. A failure keeps the shown account, and with it any
	 * one-time secret, and sets {@link AccountPage.reloadFailed}.
	 */
	async #reload(): Promise<void> {
		await this.#read(true);
	}

	async #read(keep: boolean, signal?: AbortSignal): Promise<void> {
		this.#generation += 1;
		const generation = this.#generation;
		const r = await loadAccount(this.#fetch, this.#path(), signal);
		if (generation !== this.#generation || r.kind === 'aborted') return;
		if (r.kind === 'signed-out') this.#navigate(r.href);
		else if (r.kind === 'error') {
			if (keep && this.account !== undefined) this.reloadFailed = true;
			else this.loadError = r.status;
		} else {
			this.loadError = undefined;
			this.reloadFailed = false;
			this.account = r.account;
		}
	}

	async #write(form: FormName, key: string, apiPath: string, body: object): Promise<unknown> {
		const csrf = this.#csrf();
		if (csrf === undefined || csrf === '') {
			this.errors = { ...this.errors, [form]: FALLBACK[form] };
			return undefined;
		}
		this.pending = new Set([...this.pending, key]);
		this.errors = { ...this.errors, [form]: undefined };
		let r: WriteResult;
		try {
			r = await postJson(this.#fetch, apiPath, body, csrf, this.#path());
		} finally {
			const rest = new Set(this.pending);
			rest.delete(key);
			this.pending = rest;
		}
		if (r.kind === 'signed-out') {
			this.#navigate(r.href);
			return undefined;
		}
		if (r.kind === 'failed') {
			this.errors = { ...this.errors, [form]: r.message ?? FALLBACK[form] };
			return undefined;
		}
		return r.body;
	}

	#fail(form: FormName, message: string): void {
		this.errors = { ...this.errors, [form]: message };
	}

	/** Creates a token after the client-side label check; shows its secret once. */
	async create(raw: string): Promise<boolean> {
		this.created = undefined;
		const label = parseLabel(raw);
		if (label === undefined) {
			this.#fail('create', LABEL_BAD);
			return false;
		}
		const body = await this.#write('create', 'create', '/api/tokens', { label });
		if (body === undefined) return false;
		const created = parseCreated(body);
		if (created === undefined) {
			this.#fail('create', FALLBACK.create);
			return false;
		}
		this.created = created;
		await this.#reload();
		return true;
	}

	/** Revokes token `id`, then reloads. */
	async revoke(id: string): Promise<void> {
		if (!isI64Id(id)) return this.#fail('revoke', FALLBACK.revoke);
		const body = await this.#write('revoke', `revoke-${id}`, `/api/tokens/${id}/revoke`, {});
		if (body !== undefined) await this.#reload();
	}

	/** Deletes passkey `id`, then reloads. */
	async deletePasskey(id: string): Promise<void> {
		if (!isI64Id(id)) return this.#fail('passkey', FALLBACK.passkey);
		const body = await this.#write('passkey', `pk-${id}`, `/api/passkeys/${id}/delete`, {});
		if (body !== undefined) await this.#reload();
	}

	/** Creates a one-time device code and shows its URL and lifetime. */
	async deviceCode(): Promise<void> {
		this.device = undefined;
		const body = await this.#write('device', 'device', '/api/device-codes', {});
		if (body === undefined) return;
		const device = parseDevice(body);
		if (device === undefined) this.#fail('device', FALLBACK.device);
		else this.device = device;
	}

	/** Drops the shown token secret. */
	dismissToken(): void {
		this.created = undefined;
	}

	/** Drops the shown device URL. */
	dismissDevice(): void {
		this.device = undefined;
	}
}

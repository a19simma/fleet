/** The state of this device's push subscription as the toggle shows it. */
export type PushState = 'unsupported' | 'denied' | 'off' | 'on';

/** Decodes a URL-safe base64 VAPID key into the bytes `subscribe` takes. */
export function keyBytes(key: string): Uint8Array<ArrayBuffer> {
	const pad = '='.repeat((4 - (key.length % 4)) % 4);
	const bin = atob((key + pad).replace(/-/g, '+').replace(/_/g, '/'));
	const out = new Uint8Array(new ArrayBuffer(bin.length));
	for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
	return out;
}

/** The current state, read without prompting. */
export async function pushState(): Promise<PushState> {
	if (!('serviceWorker' in navigator) || !('PushManager' in window) || !('Notification' in window)) return 'unsupported';
	if (Notification.permission === 'denied') return 'denied';
	const reg = await navigator.serviceWorker.ready;
	return (await reg.pushManager.getSubscription()) === null ? 'off' : 'on';
}

/** Sends a subscription to the server. Returns whether it was stored. */
export type Register = (subscription: PushSubscriptionJSON) => Promise<boolean>;

/**
 * Asks for permission and subscribes. Call it from a tap, never on load.
 *
 * The subscription is dropped again when `register` refuses it, so the device never holds a subscription the server does not know.
 */
export async function enablePush(vapidKey: string, register: Register): Promise<PushState> {
	const permission = await Notification.requestPermission();
	if (permission !== 'granted') return permission === 'denied' ? 'denied' : 'off';
	const reg = await navigator.serviceWorker.ready;
	const sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(vapidKey) });
	if (await register(sub.toJSON())) return 'on';
	await sub.unsubscribe();
	return 'off';
}

/** Unsubscribes this device. */
export async function disablePush(): Promise<PushState> {
	const reg = await navigator.serviceWorker.ready;
	await (await reg.pushManager.getSubscription())?.unsubscribe();
	return 'off';
}

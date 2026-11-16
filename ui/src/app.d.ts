import type { RequestSession } from '#lib/server/session.js';

declare global {
	namespace App {
		interface Locals {
			session: RequestSession;
		}
	}
}

export {};

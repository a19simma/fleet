import type { SessionUser } from '#lib/server/session.js';

declare global {
	namespace App {
		interface Locals {
			session:
				| {
						readonly kind: 'signed-in';
						readonly id: string;
						readonly user: SessionUser;
						readonly csrfToken: string;
				  }
				| { readonly kind: 'signed-out' }
				| { readonly kind: 'unavailable' };
		}
	}
}

export {};

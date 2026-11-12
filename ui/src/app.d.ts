import type { Rpc } from '#lib/server/rpc.js';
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
						readonly rpc: Rpc;
				  }
				| { readonly kind: 'signed-out' }
				| { readonly kind: 'unavailable' };
		}
	}
}

export {};

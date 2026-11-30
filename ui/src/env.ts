import { defineEnvVars } from '@sveltejs/kit/env';

function optionalUrl(value: string | undefined): URL | undefined {
	return value !== undefined && URL.canParse(value) ? new URL(value) : undefined;
}

/**
 * Server environment.
 *
 * The URLs parse to `undefined` when unset or invalid, and the token file path
 * when unset or empty, because the build analyses routes without them. The
 * `init` hook refuses to start the server when any is missing.
 */
export const variables = defineEnvVars({
	FLEET_GRPC_URL: {
		description: 'fleet-server gRPC base URL, plain http:// for h2c',
		schema: optionalUrl
	},
	FLEET_WEB_URL: {
		description: 'fleet-server web base URL for proxied paths',
		schema: optionalUrl
	},
	FLEET_CLIENT_TOKEN_FILE: {
		description: 'path of the projected ServiceAccount token sent as x-fleet-client',
		schema: (value: string | undefined) => (value === undefined || value === '' ? undefined : value)
	},
	FLEET_ASK_FIXTURES: {
		description: 'set to 1 to serve asks from in-memory fixtures until the ask service is wired',
		schema: (value: string | undefined) => value === '1'
	},
	FLEET_PUSH_ENABLED: {
		description:
			'set to 1 to show the push switch in the decision inbox; off by default; set it only once the server has FLEET_VAPID_PRIVATE_KEY',
		schema: (value: string | undefined) => value === '1'
	},
	FLEET_VAPID_PUBLIC_KEY: {
		description: 'public VAPID key the push switch subscribes with',
		schema: (value: string | undefined) => (value === undefined || value === '' ? undefined : value)
	},
	FLEET_TELEMETRY_ENABLED: {
		description: 'set to 1 to collect browser errors and failed requests; off by default; needs FLEET_OTLP_ENDPOINT',
		schema: (value: string | undefined) => value === '1'
	},
	FLEET_OTLP_ENDPOINT: {
		description: 'OTLP/HTTP base URL the telemetry route forwards browser logs and spans to, such as an Alloy receiver',
		schema: optionalUrl
	},
	ORIGIN: {
		description: 'public origin of the UI, also read by adapter-node',
		schema: optionalUrl
	}
});

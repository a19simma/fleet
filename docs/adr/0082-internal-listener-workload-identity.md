# Workload identity for the internal listener

Status: Accepted 2026-11-16 for the dev instance. Amended by ADR-0089 (Proposed): a second audience and subject, `fleet-server-enrol` and ServiceAccount `fleet-box`, with pod-bound claims, served on port 7073 only, built and wired in `crates/fleet-server/src/auth/enrol_verifier.rs` and `FLEET_ENROL_LISTEN`, which reuse the `FLEET_INTERNAL_ISSUER` settings. Built and wired on the internal listener: `crates/fleet-server/src/config/internal_client.rs` parses the `FLEET_INTERNAL_*` settings at startup and refuses a bad configuration, `crates/fleet-server/src/auth/client_verifier.rs` verifies a token, and `crates/fleet-server/src/auth/client_identity.rs` runs the verifier as a layer outside `BearerAuth` in `internal_router`, on 7071 only. A refused token gets `UNAUTHENTICATED` with "client identity refused" before any bearer token or session lookup. fleet-server refuses to start when 7071 is on without an allowlist. The public listener ignores `x-fleet-client`. `internal_router` builds its services through the same `build_routes` and the same `RouteParts` and `Extras` as the public listener, so push, box control, shell, login fan-out and box backups are on at 7071 when they are on at the public port. SEC-001 is closed in code. `infra/` ships the fleet-server ServiceAccount and env, so it closes on the dev instance at the next deploy. `fleet-ui` sends its token from `ui/src/lib/server/grpc.ts` as ServiceAccount `fleet-ui` (`infra/deployment-ui.yaml`); its subject is not on the allowlist yet. Amends ADR-0042, ADR-0072 and ADR-0025.

## Context

ADR-0042 and ADR-0072 serve the session arm on the internal listener `FLEET_INTERNAL_LISTEN` (7071). Its callers are s4 (`fleet-poc`), s5 (`fleet-poc-kit`) and `fleet-ui`. Nothing authenticated the calling service: any pod that reached 7071 could replay a stolen session value (SEC-001). The callers run in Kubernetes, so the cluster already issues each of them a signed identity.

## Decision

- **Credential.** Each caller mounts a projected ServiceAccount token with audience `fleet-server` and sends it in `x-fleet-client`. It never goes in `authorization`, because ADR-0042 refuses a request that carries both a session and a bearer. No static token, stored secret, IdP or mTLS.
- **Order.** fleet-server checks `x-fleet-client` before it reads `x-fleet-session`. A missing, invalid or unlisted token gets `UNAUTHENTICATED` "client identity refused", and the session store is never read.
- **Checks.** The token is at most 8 KiB. The JOSE header must carry a `kid` and no `crit`. The algorithm must be RS256, ES256 or ES384, and must match the key's type and its `alg` when the key states one. Then the signature, `iss`, `aud == fleet-server`, `exp` and `nbf` with 30 s leeway, and `sub` on the allowlist.
- **Local JWKS, not TokenReview.** fleet-server verifies against the API server JWKS at `https://kubernetes.default.svc/openid/v1/jwks`. TokenReview needs a ClusterRoleBinding to `system:auth-delegator`, which ADR-0025 keeps out of `infra/`, and it puts the API server on every 7071 request, so an API server outage refuses every call. The JWKS is cached. An unknown `kid` refreshes it at most once per 60 s. A failed refresh keeps the last good keys. The JWKS body is capped at 64 KiB and 16 keys; a repeated `kid` refuses the set.
- **Issuer.** `FLEET_INTERNAL_ISSUER` is `https://kubernetes.default.svc.cluster.local` on the dev cluster. The discovery document advertises a `jwks_uri` on a node address; fleet-server does not follow it and fetches the in-cluster URL above.
- **JWKS fetch auth (D4).** fleet-server sends its own ServiceAccount token to the JWKS endpoint. The default `system:service-account-issuer-discovery` binding lets any ServiceAccount read it, so no new RBAC and no anonymous discovery.
- **Settings.**

  | Variable | Meaning |
  | --- | --- |
  | `FLEET_INTERNAL_CLIENTS` | comma separated `system:serviceaccount:<ns>:<sa>` subjects allowed on 7071 |
  | `FLEET_INTERNAL_ISSUER` | expected `iss`, https |
  | `FLEET_INTERNAL_JWKS_URL` | default `https://kubernetes.default.svc/openid/v1/jwks` |
  | `FLEET_INTERNAL_CA_FILE` | default `/var/run/secrets/kubernetes.io/serviceaccount/ca.crt` |
  | `FLEET_INTERNAL_TOKEN_FILE` | fleet-server's own token for the JWKS fetch, default the in-cluster path |

  Startup refuses `FLEET_INTERNAL_LISTEN` without a non-empty `FLEET_INTERNAL_CLIENTS` and an issuer, and refuses any of these settings without `FLEET_INTERNAL_LISTEN`.
- **Namespace (D1).** s4 and s5 move to the `fleet-poc` namespace. The allowlist is `system:serviceaccount:fleet-poc:fleet-poc` and `system:serviceaccount:fleet-poc:fleet-poc-kit`.
- **ServiceAccount in `infra/` (D2).** `infra/` ships a fleet-server ServiceAccount and ADR-0025 allows the kind. The Argo CD project must allow it too.
- **Network.** A CiliumNetworkPolicy `fleet-server-poc-internal` in the operator's homelab repo admits only the s4 and s5 pods of `fleet-poc` to 7071, by pod labels, ServiceAccount and namespace. It has no L7 rule. This repo's `infra/` ships no CiliumNetworkPolicy, and `check-kinds.sh` rejects one.
- **Egress (D3).** The policy is ingress-only, so fleet-server egress stays open on the dev instance. Revisit before any production instance.

## Consequences

Accepted for the dev instance and kept as follow-ups:

- Traffic on the pod network is not encrypted. WireGuard and mTLS are deferred. Cilium mutual auth was off by default in 1.19 and deprecated in 1.20, and its removal merged upstream in [cilium/cilium#48647](https://github.com/cilium/cilium/pull/48647) on 2026-09-22. Unverified: that 1.21.0 ships without it, since 1.21.0 had not been released when this was written.
- Anyone who can create pods with the `fleet-poc` or `fleet-poc-kit` ServiceAccount can mint a valid token.
- A compromised PoC pod keeps the full rights of any session it forwards.
- A token cannot be revoked before `exp`, at most 600 s with the clients' `expirationSeconds`, even after its pod is deleted.
- Open egress lets a compromised fleet-server reach any destination.
- Inferred, not part of the design: a stale JWKS after a key rotation refuses new tokens for up to 60 s, until the next allowed refresh.

## Considered and rejected

- **TokenReview.** Cluster-scoped RBAC outside `infra/` and an API server call per request.
- **Static shared token.** A stored secret to rotate, with no tie to the pod.
- **Cilium mutual auth with SPIFFE.** Deprecated upstream and removed from main.
- **An IdP such as Zitadel.** A new service to run for three callers.
- **Pinned static JWKS.** Every key rotation breaks 7071 until someone updates the file.

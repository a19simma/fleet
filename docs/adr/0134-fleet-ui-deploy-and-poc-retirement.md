# ADR-0134: fleet-ui deploy and PoC retirement

Status: accepted

## Context

fleet-ui is the phone inbox, the surface that receives web push. Its manifests sat in `infra/` unlisted while the s4 and s5 PoC frontends (`fleet-poc`, `fleet-poc-kit`) were the only callers of fleet-server port 7071.

## Decision

- `infra/kustomization.yaml` lists `deployment-ui.yaml` and `service-ui.yaml` and pins `harbor.simonmalm.com/fleet/fleet-ui` to the release tag.
- `FLEET_INTERNAL_CLIENTS` on fleet-server names the `fleet-ui` ServiceAccount beside the PoCs until they are removed.
- The PoCs are retired after fleet-ui serves its own origin. The operator removes their Argo patches, routes and CiliumNetworkPolicy first, then fleet drops the PoC manifests, so the Argo build never patches a Deployment that is gone.
- The public origin is an operator setting. It binds the installed PWA and every push subscription, so the operator picks it once.

## Consequences

- fleet-ui returns 403 on form posts until the operator patches `ORIGIN`.
- A fleet-server restart takes fleet-ui out of its Service through `/readyz`.
- The fleet-ui pin moves with each release until ImageUpdater tracks it.

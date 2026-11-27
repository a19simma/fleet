# infra

Kubernetes manifests for fleet-server. fleet-ui is not deployed: `deployment-ui.yaml` and `service-ui.yaml` stay in this directory for later, and `kustomization.yaml` does not list them. An Argo CD Application in the cluster operator's own repo tracks this directory on `main` and applies it. See [ADR-0025](../docs/adr/0025-fleet-infra-directory-and-scoped-deploy.md).

## Contents

- `deployment.yaml`: the fleet-server Deployment in namespace `fleet-server`.
- `service.yaml`: a ClusterIP Service for the gRPC port (7070), the internal gRPC port (7071, `FLEET_INTERNAL_LISTEN`, the only listener that accepts a browser session; callers listed under NetworkPolicy below) the enrolment port (7073, `FLEET_ENROL_LISTEN`) and the health port (7072).
- `deployment-ui.yaml`: not deployed, kept for later. The fleet-ui Deployment (SvelteKit on Node) in namespace `fleet-server`, port 3000, liveness `GET /healthz`, readiness `GET /readyz`. It holds no secret. See fleet-ui below.
- `service-ui.yaml`: not deployed, kept for later. A ClusterIP Service `fleet-ui` on port 3000, named `http`.
- `deployment-poc.yaml`: ServiceAccount, Deployment and ClusterIP Service `fleet-poc` for PoC s4, port 8080. The image is pinned by digest. The pod mounts a projected token with audience `fleet-server` at `/var/run/fleet-client/token` and sends it to 7071 in `x-fleet-client`. `FLEET_POC_ORIGIN` holds the placeholder `https://poc.example.com`; the operator patches the real origin.
- `deployment-poc-kit.yaml`: the same for PoC s5 `fleet-poc-kit` (SvelteKit BFF, no sidecar), port 8080. `ORIGIN` holds the placeholder `https://poc-kit.example.com`; the operator patches it. Neither PoC sets `imagePullSecrets`; the operator patches them like fleet-server.
- `networkpolicy.yaml`: two NetworkPolicies. On fleet-server, port 7071 admits ingress only from pods labelled `app: fleet-ui`, `app: fleet-poc` or `app: fleet-poc-kit`; ports 7070, 7072 and 7073 stay open (7073 is reached through the private gateway, and enrol needs a one-time code). On fleet-ui, port 3000 stays open. With fleet-ui not deployed, the two PoC pods are the only 7071 callers. See NetworkPolicy below.
- `kustomization.yaml`: lists the deployed manifests and pins the image `harbor.simonmalm.com/fleet/fleet-server` to tag `0.5.0`. That tag is a baseline floor. It lists neither the fleet-ui manifests nor the fleet-ui image.
- `master-key-generator.yaml` and `master-key-externalsecret.yaml`: an external-secrets Password generator and an ExternalSecret that create Secret `fleet-master-key` once. See Master key. `bootstrap-password-generator.yaml` and `bootstrap-password-externalsecret.yaml` do the same for the bootstrap password. See Bootstrap password.
- `check-master-key-kind.sh`: creates a uniquely named kind cluster, installs external-secrets, applies both objects, and proves a restricted pod reads the key ring file, the mount is read-only, and the key survives a forced sync, a controller restart and an ExternalSecret recreate. It deletes only its own cluster. Needs `kind`, `kubectl`, `helm` and network access.
- `check-kinds.sh`: renders the kustomization and fails on any kind outside Deployment, Service, ExternalSecret, Password, NetworkPolicy, ServiceAccount, and on any container or initContainer in a Deployment that lacks requests for cpu, memory and ephemeral-storage or limits for memory and ephemeral-storage. A cpu limit is allowed but not required.
- `test-check-kinds.sh`: proves the check accepts a ServiceAccount and rejects a Role, ClusterRoleBinding, CiliumNetworkPolicy, Namespace, HTTPRoute, GRPCRoute, Secret, non-ClusterIP Service, other namespace, `hostNetwork`, `hostPID`, `hostIPC`, `hostPath`, privileged containers and containers missing a cpu, memory or ephemeral-storage request or a memory or ephemeral-storage limit. It also proves a container with or without a cpu limit is accepted.

## Allowed kinds

Deployment, Service, ExternalSecret, Password (the external-secrets generator), NetworkPolicy, ServiceAccount, in namespace `fleet-server`. The operator adds NetworkPolicy and ServiceAccount to the Argo CD project's allowed kinds before syncing this change. `serviceaccount.yaml` defines `fleet-server` with `automountServiceAccountToken: false`. The Deployment mounts a projected volume at `/var/run/secrets/kubernetes.io/serviceaccount` with a token for the API server audience and `ca.crt` from `kube-root-ca.crt`, so fleet-server fetches the cluster JWKS with its own token (ADR-0082). No subPath, so the kubelet rotates the token. ClusterRoleBinding and CiliumNetworkPolicy stay out of `infra/`; the operator's repo owns the CNP. The Argo CD project that owns the Application allows nothing else, and CI runs `check-kinds.sh` so a change outside that set fails before merge. The check also rejects Service shapes `NodePort`, `LoadBalancer`, `ExternalName` and `externalIPs`.

The check does not cover `runAsUser`, `capabilities.add` or `serviceAccountName`. Pod Security `restricted` and the operator cover those.

## Contract with the cluster operator

The operator owns everything this directory leaves out.

- Namespace `fleet-server` exists, with Pod Security `restricted`, a resource quota and a network policy. The quota requires cpu requests and memory and ephemeral-storage limits on every container, and does not require a cpu limit.
- Secret `fleet-server-secrets` exists in that namespace with keys `FLEET_DATABASE_URL` and `FLEET_TOKEN`. The key `FLEET_CLIENT_TOKEN` is optional: the Deployment reads it with `optional: true`, and without it the static client token authenticates nobody, so the client-scope services (`FleetQuery`, `FleetJobs` and the rest) accept only per-user API tokens (ADR-0023).
- Optional retention settings, set as plain `env` entries in the Deployment when the defaults do not fit: `FLEET_EVENTS_RETENTION_DAYS` (default 90), `FLEET_SUMMARIES_RETENTION_DAYS` (default 365, not below the events value) and `FLEET_RETENTION_INTERVAL_SECS` (default 3600, minimum 60). The server prunes job events and summaries of finished jobs on that schedule and keeps job rows and transcripts. An invalid value stops startup.
- Optional CI retry: `FLEET_MAX_CI_RETRIES` (0 to 5, default 0, which turns it off). When a job's pull request CI fails, the server submits up to that many fix jobs on the same branch (ADR-0028). An invalid value stops startup.
- The external-secrets operator runs in the cluster and the Argo CD project allows `ExternalSecret` (`external-secrets.io`) and `Password` (`generators.external-secrets.io`) in the namespace.
- A Postgres 17 database and a role for the server exist, and `FLEET_DATABASE_URL` points at them.
- A Gateway named `fleet` in namespace `fleet-server` with an HTTPS listener named `https` and its certificate exist.
- This repo ships no routes. The operator owns the HTTPRoute and the GRPCRoute, in its own repo under the Argo project `routes`, along with the Gateway, the host and TLS.
- The operator patches `FLEET_WEB_RP_ID` (the bare host) and `FLEET_WEB_ORIGIN` (`https://` plus the host) on the Deployment so both match the route host. The Deployment keeps the placeholders `fleet.example.com` and `https://fleet.example.com`. The web UI needs both set. When `FLEET_WEB_EXTRA_ORIGINS` is non-empty and `FLEET_WEB_RP_ID` is set, the RP ID must equal the host of `FLEET_WEB_ORIGIN` exactly, case and trailing dot included, or fleet-server refuses to start. Browsers fetch `https://<rpId>/.well-known/webauthn` to check a related origin, and only the primary host serves that file. Tests: `extra_origins_with_a_parent_domain_rp_id_refuse_start`, `extra_origins_with_an_upper_case_rp_id_refuse_start`, `extra_origins_with_a_trailing_dot_rp_id_refuse_start`, `extra_origins_with_rp_id_equal_to_the_primary_host_start` in `crates/fleet-server/src/config.rs`.
- The operator patches `FLEET_WEB_EXTRA_ORIGINS` the same way: a comma separated list of extra `https://` origins trusted on the passkey routes, one per PoC host. The Deployment keeps the placeholders `https://poc.example.com,https://poc-kit.example.com`. Until the operator patches real values, those placeholders turn on `GET /.well-known/webauthn`, which lists the two placeholder origins. An empty value turns the list and the endpoint off (404). Only `/passkey/*` and `/logout` trust the extra origins; every other route refuses them. An invalid value stops startup.
- Both routes share one host and one listener. The Gateway API spec says an implementation MAY reject one of them (the oldest wins). Cilium behaviour is unverified here. The operator checks the `Accepted` status of each route.
- Homelab owns the static box cluster objects through GitOps (ADR-0108): the `fleet-box-static` and `fleet-boxes` namespaces, the box Role, RoleBinding and ServiceAccount, the quota, the admission policy, the CiliumNetworkPolicy and the RuntimeClass overhead. The storage classes `longhorn` and `lvm-local-nvme` already exist. `deploy/boxes/` holds drafts it copies from. There is no operator.
- Homelab adds the route `https://fleet-enrol.simonmalm.com` to the `enrol` Service port (7073, h2c). The NetworkPolicy here leaves 7073 open like 7070, since boxes arrive through the gateway and not from their own namespace.
- The gateway must redirect HTTP to HTTPS. Browsers honour `Strict-Transport-Security` only when it arrives over HTTPS, so the header does not protect a first plain HTTP request.
- The `fleet-server` ServiceAccount gets no Role, ClusterRole, RoleBinding or ClusterRoleBinding beyond the default `system:service-account-issuer-discovery` binding. Its projected token is a kube-apiserver credential, so any extra grant lets a leaked token act on the cluster. Acceptance: `kubectl auth can-i --list --as=system:serviceaccount:fleet-server:fleet-server` shows only the discovery and self-review rules every authenticated subject holds.
- Header and idle timeouts for the shared HTTP/1.1 and h2c port are not route fields. The operator sets them in the gateway implementation's policy, for example a client traffic policy with a client request header timeout and an idle timeout, and keeps them short enough to bound slow clients.

## Master key

ADR-0040 keeps the credential master key in a file. The Deployment mounts Secret `fleet-master-key` read-only at `/etc/fleet/master-key` and sets `FLEET_MASTER_KEY_FILE=/etc/fleet/master-key/keyring`. The file holds one key ring line, `k1:` followed by 64 hex characters. The first line is the active key.

The Password generator makes 32 random characters under the key `password`. The ExternalSecret template writes `keyring` as `k1:` plus the sha256 of that password, which is 64 hex characters. The installed operator's Password CRD has no `encoding`, `prefix` or `secretKeys` fields, so the template does that work. The ExternalSecret sets `refreshInterval: "0s"`, `refreshPolicy: CreatedOnce` and `creationPolicy: Orphan`, so the Secret is created once and never rewritten, and it outlives the ExternalSecret. A regenerated key would make every stored credential unreadable.

Sources, read 2026-10-29:

- Official docs, [Generator guide](https://external-secrets.io/latest/guides/generator/): "The generator does not keep track of the produced values. Every invocation produces a new set of values." So stability comes from the ExternalSecret settings alone.
- Source code, [externalsecret_types.go](https://github.com/external-secrets/external-secrets/blob/main/apis/externalsecrets/v1/externalsecret_types.go): `refreshInterval` "May be set to "0s" to fetch and create it once". `refreshPolicy` `CreatedOnce` "Creates the Secret only if it does not exist and does not update it thereafter". `creationPolicy` `Orphan` "creates the Secret and does not set the ownerReference. I.e. it will be orphaned after the deletion of the ExternalSecret."

Verified in kind with `check-master-key-kind.sh` against chart `external-secrets` 2.14.0: the key file is unchanged and the Secret uid is the same after a forced sync annotation, a controller restart and an ExternalSecret delete and recreate. Unverified: behaviour under a different operator version, and whether a new CRD default would change the semantics. The live cluster rejected the generator's `encoding`, `prefix` and `secretKeys`; the first deploy produced a key named `password` and the server refused to start. Pin the operator version in the operator's repo.

Rotation, backup and restore steps are in [docs/credential-key-runbook.md](../docs/credential-key-runbook.md).

If the Secret `fleet-master-key` is deleted outside the generator flow, the ExternalSecret (`CreatedOnce`) mints a new key and every stored credential becomes unreadable. Back the key up first. The runbook covers Back up, Rotate, and Restore with and without the key. The key is the sha256 of a 32 character generator password, so its entropy is that of the password. With about 66 symbols that is roughly 190 bits, and the generator charset is unverified.

## Web Push key

ADR-0129 sends Web Push with a VAPID key. The key is a P-256 key, so the external-secrets Password generator cannot make it, and this repo ships no ExternalSecret for it. `vapid-issuer.yaml` (a namespaced self-signed `Issuer`) and `vapid-certificate.yaml` (a `Certificate` with `secretName: fleet-vapid`) make cert-manager generate the key. The Certificate asks for an ECDSA P-256 key, `encoding: PKCS8` and `rotationPolicy: Never`, so the Secret holds a `-----BEGIN PRIVATE KEY-----` PEM in `tls.key`. The server refuses SEC1 (`BEGIN EC PRIVATE KEY`) and takes only PKCS#8. The Deployment reads `tls.key` as `FLEET_VAPID_PRIVATE_KEY` and sets `FLEET_VAPID_SUBJECT` to a plain `mailto:` value. Both stay optional, so push stays off until cert-manager has written the Secret. The server needs `FLEET_MASTER_KEY_FILE` as well, because it seals the stored subscriptions with it. The public key the UI needs as `FLEET_VAPID_PUBLIC_KEY` is in the server log line `web push is on`; copy it from the log into the UI's `FLEET_VAPID_PUBLIC_KEY`. Back up Secret `fleet-vapid` before any change to the Certificate. Deleting the Secret or changing the key makes cert-manager mint a new key, and every stored push subscription then stops working until each device subscribes again. Never print the key: read the public key from the log, not from the Secret.

## Backup key

ADR-0131 backs up a User's Claude login files from their Managed Box to the server, encrypted. `backup-issuer.yaml` (a namespaced self-signed `Issuer`) and `backup-certificate.yaml` (a `Certificate` with `secretName: fleet-backup`) make cert-manager generate the key: ECDSA P-256, `encoding: PKCS8`, `rotationPolicy: Never`, a 100-year duration. The Deployment mounts the Secret read-only at `/etc/fleet/backup-key` and sets `FLEET_BACKUP_KEY_DIR` to that path. The mount is `optional: true`, so the pod starts without the Secret and backup stays off until cert-manager has written it.

Secret `fleet-backup` is the only copy of the decrypt key. Back it up by hand, as for `fleet-vapid`, before any change to the Certificate. Never rotate it. Deleting the Secret or changing the key makes cert-manager mint a new key, and every stored backup is then unreadable for good. Never print the key.

## Box image pin

`FLEET_BOXES_IMAGE` in `deployment.yaml` is empty, which leaves Managed Boxes off. The `build-box` job of `.forgejo/workflows/image.yml` builds the box image on a release tag, pushes it and prints the digest as `repo@sha256:<64 hex>` in the job log and the job summary. It opens no pull request. The maintainer's coordinator pins the value at release with `deploy/sandbox/pin-image.sh` (see Release steps below). Argo CD Image Updater rewrites `image:` fields only and cannot manage an env value. `FLEET_BOX_SHELL` is `on` in `deployment.yaml` since homelab applied the egress floor and the `fleet-enrol` route, so `fleet box setup` can open the Claude sign-in shell.

Pin a digest only after homelab has applied the box cluster objects (ADR-0108) and the `fleet-enrol` route exists: the next sync turns boxes on.

### Release steps

1. Set `[workspace.package] version` in the root `Cargo.toml` to the release version and refresh `Cargo.lock` (`cargo update --workspace`). Check `grep -m1 '^version' Cargo.toml` against the tag first: the workspace version is not bumped by tagging, and `fleet --version` printed `0.5.4` for `v0.6.0`.
2. Run the full verify, commit, fast-forward `main`, push `main` and the `vX.Y.Z` tag to `origin`. `release.yml` and `image.yml` run on the tag.
3. Read the digest from the `build-box` job (`fj -H git.simonmalm.com actions tasks -r simon/fleet`, then the job summary or log line `box image: <ref>`).
4. Pin it: `deploy/sandbox/pin-image.sh <ref>` rewrites `FLEET_BOXES_IMAGE` in `infra/deployment.yaml` and refuses anything that is not `repo@sha256:<64 hex>`. Run `infra/check-kinds.sh`, commit as `chore(infra): pin the box image to <version>` and push `main`.
5. Argo CD syncs the Deployment. Check `fleet auth status` and the box list on the dev instance.

The release ends at the pin. Existing boxes follow without a step: with `FLEET_BOXES_ROLL_IMAGE` on, the reconciler recreates each idle `ready` box on the new digest, one per pass, keeping its row and home volume (ADR-0130). `fleet box status` marks a box that waits for a Job or shell to end. Do not delete and add boxes to move them: that makes a new home.

## Bootstrap password

ADR-0042 lets the first admin enroll a passkey with a one-time bootstrap password. `bootstrap-password-generator.yaml` and `bootstrap-password-externalsecret.yaml` create Secret `fleet-bootstrap-password` (key `password`, 32 generator characters) once, with the same `CreatedOnce` and `Orphan` settings as the master key. The Deployment passes it as `FLEET_BOOTSTRAP_PASSWORD` (optional, so a missing Secret falls back to the logged setup URL). The server hashes it with argon2id at startup and never stores the plaintext. The first passkey revokes it in the same transaction; a revoked password stays revoked, so a restart or a regenerated Secret does not re-arm it. Read it once with `kubectl -n fleet-server get secret fleet-bootstrap-password -o jsonpath='{.data.password}'` and delete the Secret after setup.

`FLEET_TRUSTED_PROXY_HOPS=1` makes the server take the client address from the last `X-Forwarded-For` entry, which the gateway appends. Set it to the number of trusted proxies in front of the server; `0` uses the TCP peer. Unverified: that the live gateway appends the peer to `X-Forwarded-For` in this form.

The operator must enable etcd encryption at rest. Without it the Secret sits in etcd in the clear (ADR-0040).

## Server variables

The Deployment sets `FLEET_LISTEN`, `FLEET_HEALTH_LISTEN`, `FLEET_DATABASE_URL`, `FLEET_TOKEN`, `FLEET_CLIENT_TOKEN`, `FLEET_WEB_RP_ID`, `FLEET_WEB_ORIGIN`, `FLEET_WEB_EXTRA_ORIGINS`, `FLEET_MASTER_KEY_FILE`, `FLEET_BOOTSTRAP_PASSWORD` (optional, see [Bootstrap password](#bootstrap-password)), `FLEET_VAPID_PRIVATE_KEY` and `FLEET_VAPID_SUBJECT` (optional, see [Web Push key](#web-push-key)), `FLEET_BACKUP_KEY_DIR` (see [Backup key](#backup-key)), `FLEET_TRUSTED_PROXY_HOPS`, `FLEET_UPDATE_HOST` and `FLEET_UPDATE_REPO`. Its volumes are the master key and the optional backup key. `FLEET_UPDATE_HOST` and `FLEET_UPDATE_REPO` are plain env values and hold no secret. The other fleet-server variables below are not set by default:

| Variable | Meaning |
| --- | --- |
| `FLEET_UPDATE_MANIFEST` | break-glass only: path of the signed update manifest. The signature is the file of the same name with `.minisig` appended. Unset or empty means no manifest. The Deployment sets no manifest path and mounts no manifest file, and setting it together with `FLEET_UPDATE_REPO` stops startup. Use it only by replacing `FLEET_UPDATE_REPO` in an operator overlay and delivering the pair to the pod by an operator-owned route. |
| `FLEET_UPDATE_REPO` | `owner/repo` of the releases repository whose latest release carries the signed update manifest (ADR-0060). The release source is the Forgejo releases repository on `FLEET_UPDATE_HOST` (ADR-0083). Set both or neither: one alone stops startup. The owner is 1 to 40 bytes of letters, digits, `.`, `_` and `-`, starts with a letter or digit, does not end with a separator and has no two separators in a row. The repository is 1 to 100 bytes of letters, digits, `.`, `_` and `-`, and not `.`, `..` or `-`. Anything else stops startup. Setting it together with `FLEET_UPDATE_MANIFEST` stops startup. Unset or empty means no feed, with no warning. The Deployment sets it in `deployment.yaml`. The server polls the latest release and relays the last good pair in `HeartbeatReply`, so a release reaches Boxes with no copy step. Change the value in `deployment.yaml` to follow another releases repository. Keep `SERVE_DIRECT` off for the Forgejo attachment storage, or the redirect to the storage host is refused (ADR-0083). |
| `FLEET_UPDATE_HOST` | the Forgejo host of the release feed (ADR-0083): an exact lowercase DNS name with no port, no userinfo and no trailing dot. Anything else stops startup. It is the first-hop host and the only redirect host. The Deployment sets it with `FLEET_UPDATE_REPO` in `deployment.yaml`. Until the first signed release exists, every poll logs `release feed fetch failed` at warn. |
| `FLEET_UPDATE_POLL_SECS` | seconds between release feed polls. Default 900. A value below 60 or above 86400 stops startup. While a poll fails or the seq gate rejects its pair, the wait doubles up to one hour (or the interval, if that is longer), and returns to the interval after an accepted pair. |
| `FLEET_ENROL_LISTEN` | address of the enrolment listener (ADR-0089), plain h2c. `infra/deployment.yaml` sets `0.0.0.0:7073`. It serves only the enrolment exchange. Needs an `https` `FLEET_INTERNAL_ISSUER`. `FLEET_INTERNAL_CLIENTS` belongs to the internal listener, and the Deployment runs both, so it stays set. A box pod reaches it through the `enrol` port of the Service; the NetworkPolicy admits only the `fleet-boxes` namespace. fleetd in managed mode needs an `https` URL: `FLEET_BOXES_ENROL_URL` names the gateway route homelab adds in front of 7073, and the `enrol` Service port carries `appProtocol: kubernetes.io/h2c` so the gateway speaks h2c to the pod. |
| `FLEET_BOXES_IMAGE` | digest-pinned box image (`repo@sha256:<64 hex>`). Setting it turns Managed Boxes on (ADR-0088): the server reconciles box pods every 5 s and serves the `FleetManagedBoxes` admin RPCs. Needs `FLEET_ENROL_LISTEN` and a Kubernetes client (in-cluster or kubeconfig); startup stops otherwise. Unset leaves boxes off and the RPCs answer `FAILED_PRECONDITION`. |
| `FLEET_BOXES_NAMESPACE`, `FLEET_BOXES_STORAGE_CLASS`, `FLEET_BOXES_SCRATCH_STORAGE_CLASS` | Optional overrides of the box namespace (`fleet-boxes`), the home PVC class (`fleet-box-home`) and the scratch volume class (`fleet-box-scratch`). DNS-1123 names. Read only when `FLEET_BOXES_IMAGE` is set; unset image ignores them. `deployment.yaml` sets both classes to `lvm-local-nvme`: Longhorn cannot attach on the sandbox node. The node needs a volume group `nvme-vg` first. |
| `FLEET_BOXES_SERVER_URL`, `FLEET_BOXES_ENROL_URL` | `https` origins (no userinfo, path or query) the box pod receives as `FLEET_SERVER_URL`, and `FLEETD_MANAGED=1` with `FLEETD_ENROL_URL`. The image's `fleetd` unit passes them through with `PassEnvironment`. `deployment.yaml` sets the server URL to the dev instance and the enrol URL to `https://fleet-enrol.simonmalm.com`, which a gateway route (homelab) terminates and forwards to port 7073 as h2c. Read only when `FLEET_BOXES_IMAGE` is set. |
| `FLEET_MODEL_ALLOWLIST` | comma-separated list of exact, case-sensitive model ids a Job may use. Unset means the server applies no model restriction. An empty list, an empty entry, a duplicate, an over-long entry or a disallowed character stops startup. The server checks it at Profile save, Job submit, batch submit and when it serves the Profile blob to a leased Box (ADR-0054). |
| `FLEET_GITHUB_APP_ID` | numeric id of the GitHub App, 1 to 20 digits with no leading zero. Not set by default. Set it together with `FLEET_GITHUB_APP_KEY_FILE`: one without the other stops startup (ADR-0058). The server signs a JWT with the key to mint an installation token at `GetJobCredentials` for a User who holds a `github_app` credential; without both variables that release fails, and it also fails when `FLEET_GITHUB_APP_ACCOUNT` is unset or the installation or repository list is empty. A Job whose first fetch fails reports `credentials could not be fetched`. The server logs `github app token mint failed` when the call to GitHub fails or its response fails validation (refusal, timeout, transport error, malformed or invalid body); a missing lane, malformed installation id or signing failure logs nothing (ADR-0058). |
| `FLEET_GITHUB_APP_KEY_FILE` | path to the App private key file. It must be a regular file that is not group or other accessible, and symlinks are followed. Not set by default. Set it together with `FLEET_GITHUB_APP_ID`: one without the other stops startup (ADR-0058). The server signs a JWT with the key to mint an installation token at `GetJobCredentials` for a User who holds a `github_app` credential; without both variables that release fails, and it also fails when `FLEET_GITHUB_APP_ACCOUNT` is unset or the installation or repository list is empty. A Job whose first fetch fails reports `credentials could not be fetched`. The server logs `github app token mint failed` when the call to GitHub fails or its response fails validation (refusal, timeout, transport error, malformed or invalid body); a missing lane, malformed installation id or signing failure logs nothing (ADR-0058). |
| `FLEET_GITHUB_APP_BOT_NAME` | git author name for App Jobs, sent as `GitIdentity`. Required when `FLEET_GITHUB_APP_ID` is set. 1 to 64 characters from letters, digits, space, `.`, `_`, `-`, `[` and `]`, starting alphanumeric, ending alphanumeric or `]` (ADR-0058 SEC-006). |
| `FLEET_GITHUB_APP_BOT_EMAIL` | git author email for App Jobs, `<id>+<slug>[bot]@users.noreply.github.com`, where `<id>` is digits and `<slug>` is lowercase letters, digits and `-`, at most 128 bytes in all. Required when `FLEET_GITHUB_APP_ID` is set (ADR-0058 SEC-006). |
| `FLEET_GITHUB_APP_ACCOUNT` | GitHub login of the operator account that owns the installation. Required when `FLEET_GITHUB_APP_ID` is set (ADR-0058 SEC-014). |
| `FLEET_GITHUB_APP_INSTALLATIONS` | comma separated allowed installation ids. Not set by default, which refuses every installation (ADR-0058 SEC-001). |
| `FLEET_GITHUB_APP_REPOS` | comma separated `owner/name` or `owner/*` entries, each owned by `FLEET_GITHUB_APP_ACCOUNT`. Not set by default, which refuses every repository (ADR-0058 SEC-002, SEC-009). |
| `FLEET_REPO_HOSTS` | repository hosts a User may add: entries separated by `;`, each `host=H,forge=github\|forgejo,api=URL[,allow_private=true\|false]`. Unset allows `github.com` only. Empty refuses every add. The last host label must start with a letter, an `api` path segment is at most 64 bytes, and `.` and `..` segments are refused. A bad value stops startup. See below. |

`FLEET_REPO_HOSTS` is the operator list of repository hosts. Unset, it holds one entry:
`host=github.com,forge=github,api=https://api.github.com`. The empty string holds no hosts, so
every add is refused. A set value that breaks the rules below stops startup, and the error names
the variable and the rule, never the value.

- `host` is a lowercase ASCII DNS name: no port, no userinfo, no trailing dot, no IP literal. The
  last label must start with a letter, which refuses numeric and hex IP forms. The same holds for
  the `api` host. A single label such as `localhost` passes; the private-address check at connect
  time, set by `allow_private`, covers it.
- `forge` is `github` or `forgejo`.
- `api` is an `https://` base URL with no userinfo, port, query or fragment. Its host equals
  `host`. The one exception: a `github` entry for `github.com` may use `api.github.com`. The
  path is empty, `/`, or a plain subpath prefix such as `/api/v1` (up to 8 segments of letters,
  digits and `. _ ~ -`). Each segment is at most 64 bytes, and `.` and `..` segments are
  refused. A trailing slash is dropped.
- `allow_private` is `true` or `false` and defaults to `false`.
- Hosts are unique. At most 16 entries and 4096 bytes. Nothing is trimmed: whitespace refuses
  the value.

The server limits App mints to `MAX_APP_MINTS_PER_JOB` (34) per Job and `MAX_APP_MINTS_PER_USER_PER_MINUTE` (20) per User. Past the Job cap, the release answers `github app token limit reached` and the Job fails. Past the User limit, it answers `github app token rate limited` and fleetd waits and retries; the denied rows are in `github_app_mint`. Mounting the App key, rotating it, the capability grant, the verify steps, the limits and audit queries and the upgrade note are in [docs/github-app-runbook.md](../docs/github-app-runbook.md).

The ADR-0048 server switch for Profile `tools` is removed. The server stops startup while that variable is set, to any value, so unset it. An admin grants the `profile:tools` capability per user instead (ADR-0054). Set `FLEET_MODEL_ALLOWLIST` and also set `model_allowlist` in each Box's `/etc/fleetd/config.toml`: fleetd re-checks the model before spawn, and with no `model_allowlist` the Box trusts the server alone. A Box also needs the `[mise]` section, see [deploy/README.md](../deploy/README.md#bundled-mise-and-the-mise-section).

## fleet-ui

fleet-ui is not deployed. Its manifests stay here for later and the kustomization does not list them. When it returns, the notes below apply.

The environment is in [deployment-ui.yaml](deployment-ui.yaml) and the [Deploy contract](../docs/design/ui-rewrite.md#deploy-contract). The operator patches one value:

| Variable | Dev value |
|---|---|
| `ORIGIN` | `https://fleet.example.com` |

The Deployment keeps the placeholder `ORIGIN=https://fleet.example.com`, like `FLEET_WEB_ORIGIN` on fleet-server. Until the operator patches it to the route origin, SvelteKit's origin check refuses every form post with 403.

Readiness on `/readyz` calls fleet-server, so a fleet-server restart takes fleet-ui out of the Service and the gateway answers 503 until fleet-server is ready again.

The root filesystem is read-only. An `emptyDir` at `/tmp` gives Node a writable temp directory.

## NetworkPolicy

`networkpolicy.yaml` limits port 7071 on fleet-server to pods labelled `app: fleet-ui`, `app: fleet-poc` or `app: fleet-poc-kit`. NetworkPolicies add to each other, so a policy in the operator's repo can widen this one. The operator's CiliumNetworkPolicy `fleet-server-poc-internal` admits the same two PoC pods. Its callers are the two PoC frontends, s4 (`fleet-poc`) and s5 (`fleet-poc-kit`), deployed from this directory in namespace `fleet-server`, and `fleet-ui`, which is built and not deployed (excluded from `infra/kustomization.yaml`). `FLEET_INTERNAL_CLIENTS` names `system:serviceaccount:fleet-server:fleet-poc` and `system:serviceaccount:fleet-server:fleet-poc-kit`. ADR-0082 adds service authentication (security finding SEC-001): each caller sends a projected ServiceAccount token in `x-fleet-client`, and 7071 checks it before the bearer token or session. A refused token gets `UNAUTHENTICATED` with "client identity refused", and the public listener ignores the header. The check is built and wired on 7071. SEC-001 is closed in code. `infra/` ships the fleet-server ServiceAccount, its projected token and CA volume, and the `FLEET_INTERNAL_*` env, so it closes on the dev instance at the next deploy. Operator items:

- The cluster CNI must enforce NetworkPolicy. Without enforcement the policy is a no-op and any pod in the cluster reaches 7071.
- fleet-ui port 3000 admits ingress from anywhere, because this repo does not know the gateway's namespace. The operator narrows it to the gateway namespace in its own repo.

## Catalog conversion

The server converts Catalog Selections into inline Profile content at startup, after the schema migrations and before it serves (ADR-0078). `crates/fleet-server/src/main.rs` calls `convert(pool, Mode::Apply)` on every start. One `catalog_conversion_run` row ends the conversion: once it exists, a later start converts nothing, so a Profile saved after the first run keeps its content. A Catalog row that fails to decode is skipped and counted, and an ungranted tool is dropped and counted in `tools_dropped`. The log line `catalog conversion finished` carries counts only (`converted`, `unchanged`, `skipped`, `tools_dropped`), never a Profile or item name. A conversion error stops startup.

Migrations for this release:

| Migration | Change |
| --- | --- |
| 0051 | instruction layer tables: Platform layer and Box layer versions (ADR-0080) |
| 0052 | `catalog_conversion` (one row per Profile: `converted`, `unchanged` or `skipped` with a reason) and `catalog_conversion_run` (counts per run) |
| 0053 | `batch.with_box_layer`, off by default |
| 0054 | `batch.box_layer_ref_set` and `batch.box_layer_ref_hash`, the Box layer reference of a Batch (ADR-0080) |

Migration 0055, which drops `catalog_items`, has not shipped. Every skipped Profile needs resolving before it lands: its owner saves a fixed version, or an admin records the skip as accepted.

Preview the conversion without writing. The pod already has `FLEET_DATABASE_URL`. Inferred, not part of the design: the exec target `deploy/fleet-server` and the binary on the image `PATH`.

```sh
kubectl -n fleet-server exec deploy/fleet-server -- fleet-server admin catalog-convert --dry-run
```

The bare form, with `FLEET_DATABASE_URL` set:

```sh
fleet-server admin catalog-convert --dry-run
```

It prints the report to stdout. Any other argument list runs the other admin commands. Review the converted content as an admin with the CLI:

```sh
fleet admin inline list
fleet admin inline show <owner> <profile> [--kind skill|context|subagent|tool] [--name <item>]
```

`list` prints one line per inline item of every Profile, without bodies. `show` prints the bodies of one Profile; `--name` needs `--kind`. Both exit 1 when the caller is not an admin and 5 when a reply breaks a size, page or shape check.

## Image tag

The Argo CD Image Updater with the `argocd` write-back method overrides the kustomize image tag on the Application. It needs no git write access. The `newTag` in `kustomization.yaml` is the lowest version a fresh sync uses.

## Trust model

A push to `main` here deploys code into the `fleet-server` namespace. A Deployment can read the namespace Secret and connect to the database. Protect `main`: require review and passing checks, and restrict who can push.

Pod Security `restricted`, the quota and the network policy sit in the operator's repo to limit what a bad Deployment can do. The Deployment rolls with `maxSurge: 0`: the quota leaves no room for a second fleet-server pod beside the running one, so an upgrade stops the old pod before the new one starts and the server is down for the length of one pod start. The pod spec here already meets `restricted`: non-root, seccomp `RuntimeDefault`, no privilege escalation, all capabilities dropped, read-only root filesystem and no service account token.

## Local check

```sh
infra/check-kinds.sh
infra/test-check-kinds.sh
```

Both need `kubectl` or `kustomize` on the path. The test writes scratch copies into a fresh `mktemp -d` directory under `$SCRATCH`, default `${TMPDIR:-/tmp}`. The test never deletes it, so the caller cleans up.

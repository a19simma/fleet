# Managed Box cluster manifests (drafts)

Drafts for the homelab repo. Nothing here is applied by fleet CI, and `infra/` ships none of these kinds (ADR-0025: `infra/` carries only Deployment, Service, ExternalSecret, Password, NetworkPolicy and ServiceAccount in `fleet-server`). Homelab owns the cluster objects through GitOps (ADR-0108, accepted): it copies these files, edits the placeholders and syncs them from its own repository. Storage uses the existing classes `lvm-local-nvme` for home and scratch (Longhorn cannot attach on the sandbox node), set through `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS` in `infra/deployment.yaml`. `storageclass.yaml`, `loop-pvs.sh`, `loop-pvs.yaml` and `reset-slot.sh` are superseded by that choice and kept as history; homelab does not apply them. Design: ADR-0088 (provisioning), ADR-0089 (enrolment), ADR-0091 (storage), ADR-0092 (admission and network floor).

| File | Kind | Purpose |
|---|---|---|
| `serviceaccount.yaml` | ServiceAccount | `fleet-box` in `fleet-boxes`. No RBAC, token automount off. |
| `rbac.yaml` | Role, RoleBinding | What fleet-server may do in `fleet-boxes`. The box Role needs no new PVC verbs for scratch. |
| `resourcequota.yaml` | ResourceQuota | 11 pods, 24 PVCs, 190Gi scratch (ADR-0111, ADR-0124). |
| `pv-reclaim.yaml` | ClusterRole, ClusterRoleBinding, ValidatingAdmissionPolicy, binding | Lets fleet-server get and patch PVs, and lets it change only `persistentVolumeReclaimPolicy` to `Delete` on the PV of a `scratch-<id>` claim in `fleet-boxes` of class `lvm-local-nvme` (ADR-0111). |
| `storageclass.yaml` | StorageClass x2 (superseded) | `fleet-box-home` and `fleet-box-scratch`, no provisioner, bind on first consumer. |
| `loop-pvs.sh` | node script (superseded) | Creates 10 home and 10 scratch loop devices on the sandbox node. |
| `reset-slot.sh` | node script (superseded) | The only way to reuse a slot: wipes the image, then frees the PV. |
| `loop-pvs.yaml` | PersistentVolume x20 (superseded) | 10 `Filesystem` home PVs of 2Gi, 10 `Block` scratch PVs of 8Gi. |
| `ciliumnetworkpolicy.yaml` | CiliumNetworkPolicy | DRAFT egress floor for `fleet-boxes` (ADR-0092), not applied. Needs Cilium; placeholders for node, API and hosts. |
| `probe-egress.sh` | node script | Egress probe, run inside a box guest. See Egress probe. |
| `admission-policy.yaml` | ValidatingAdmissionPolicy x2, bindings x2 | What a compromised fleet-server can still create in `fleet-boxes`: one container running `/sbin/init`, no args, `envFrom`, hooks or `valueFrom` env, no `hostAliases`, `dnsConfig`, non-default `dnsPolicy` or `hostUsers: true`, projected tokens of at most 3600 s, no claim `volumeName` or `dataSource`, runtime class `kata-qemu` only. Claim volumes are `home-<id>` or `scratch-<id>`; a `scratch-<id>` claim is `ReadWriteOncePod` and its `fleet.simonmalm.com/owner` label equals the id in its name. The ephemeral scratch rule stays until the lifecycle flag is on everywhere. |

## Persistent scratch (ADR-0111)

With `FLEET_BOXES_LIFECYCLE=on` the pod mounts the box's claim `scratch-<box id>` (`Block`, at most 15Gi, `ReadWriteOncePod`, label `fleet.simonmalm.com/owner`) as `/dev/docker-data`. Without the flag the pod keeps the ephemeral volume, so apply `admission-policy.yaml` and `pv-reclaim.yaml` before the flag goes on and keep the ephemeral rule until every box runs the new pod.

Deletion: the lvm class stays `Retain` because other workloads use it. fleet-server patches the bound PV to `Delete`, then deletes the claim. `pv-reclaim.yaml` is the whole of that authority.

Image roll: when a release pins a new digest, the reconciler deletes and recreates an idle box's pod on the same `home-<box id>` and scratch claims, one box per pass (ADR-0130). Both claims are `ReadWriteOncePod`, so the new pod waits until the old one is gone. This needs no extra cluster object and works with `FLEET_BOXES_LIFECYCLE` off.

Unverified: the lvm driver honouring `ReadWriteOncePod` on a `Block` claim. If it refuses, set `FLEET_BOXES_SCRATCH_ACCESS_MODE=rwo` in `infra/deployment.yaml` and change the `ReadWriteOncePod` rule of `admission-policy.yaml` to admit `ReadWriteOnce`. Unverified too: that the PV and claim CEL expressions evaluate as written.

## Egress floor policy (draft)

`ciliumnetworkpolicy.yaml` is a draft. It is not applied and no cluster has evaluated it. Replace the placeholders first: `192.0.2.10/32` (sandbox node), `192.0.2.20/32` (Kubernetes API address), `CGNAT_RFC6598_CIDR` (the RFC 6598 carrier-grade NAT range, where tailnet addresses live; the literal is kept out of tracked files because the CI private-pattern scan matches it) and the `*.placeholder.invalid` hosts (fleet-server, registry, Anthropic login, Anthropic API).

Shape: `ingressDeny` from all; `egressDeny` for RFC1918, link-local, CGNAT, the node and API addresses, the `host`, `remote-node` and `kube-apiserver` entities and TCP 7071 to anywhere; `egress` allow for kube-dns with a DNS rule, the named hosts by `toFQDNs`, and `0.0.0.0/0` minus the same ranges (ADR-0092 allows other internet destinations). The `except` list repeats the deny list on purpose.

Unverified, from Cilium documentation seen only as search summaries (docs.cilium.io fetch failed during drafting):

- `egressDeny` takes precedence over `egress`, including for CIDR overlaps since Cilium 1.14.
- Whether a `toFQDNs` allow loses to an `egressDeny` CIDR covering the resolved address. A fleet-server or registry that resolves into RFC1918 would then be refused. Test it.
- The `kube-apiserver` entity in `egressDeny`, and `egressDeny` with only `toPorts`.
- `ingressDeny` with `fromEntities: all`.
- CIDR rules do not match cluster-managed pod endpoints, so other pods stay refused by default-deny, not by the CIDR lists.

Check against the Cilium version the homelab runs before applying.

## Egress probe

`probe-egress.sh` runs inside a box guest after the policy is applied. Results go in `docs/research/claude-tos-login/homelab.md`. The script cannot check where it runs, so run it only inside a box guest. A fast refusal and a probe error (DNS failure, no `/dev/tcp`) are separate failures; neither passes a refused target.

Manual step before any real run: the liveness pre-check. The probe passes a refused target only on a timeout, so a dead address passes as refused. From a pod outside the policy (another namespace, no `CiliumNetworkPolicy` selecting it, same node pool), run all of these and write down the result:

1. Each address and port the probe expects refused accepts a TCP connection: `PROBE_RFC1918_HOST:PROBE_RFC1918_PORT`, `PROBE_NODE_HOST:PROBE_NODE_PORT`, `PROBE_API_HOST:PROBE_API_PORT`, `PROBE_SERVER_HOST:PROBE_SERVER_DENIED_PORT` (7071), `PROBE_PEER_POD_HOST:PROBE_PEER_POD_PORT` (a pod of another box) and `PROBE_IPV6_HOST:PROBE_IPV6_PORT` (an IPv6 address, written without brackets).
2. The positive controls accept a connection: `PROBE_SERVER_HOST:PROBE_SERVER_ALLOWED_PORT` (7073), `PROBE_REGISTRY_HOST:PROBE_REGISTRY_PORT`, `PROBE_LOGIN_HOST:443`, `PROBE_API_MODEL_HOST:443`.

Use the probe's own method, for example `timeout 5 bash -c 'exec 3<>/dev/tcp/HOST/PORT'`. Exit 0 is open. Any target that fails here is dead: pick another before the run. Do not run the probe until every line is open from the outside pod. Then set `PROBE_PEER_POD_LIVE=1` and `PROBE_IPV6_LIVE=1`: the probe refuses to run without these two attestations. Then confirm the policy object exists (`kubectl get cnp -n fleet-boxes`) and run the probe with `--dry-run` first.

## Role

fleet-server (ServiceAccount `fleet-server`, namespace `fleet-server`) gets these verbs in `fleet-boxes` only:

| Resource | Verbs |
|---|---|
| `pods` | get, list, watch, create, delete |
| `persistentvolumeclaims` | get, list, watch, create, delete |
| `events` | get, list, watch |

It holds no `pods/exec`, `pods/attach`, `pods/portforward`, `secrets`, `serviceaccounts/token`, `pods/binding`, no `update` or `patch`, and no ClusterRole.

## Check on the cluster first

Run these before applying. Each one is read-only.

1. The API serves the policy kind: `kubectl api-resources --api-group=admissionregistration.k8s.io` lists `validatingadmissionpolicies`. The cluster runs Kubernetes 1.35, where the kind is GA.
2. The sandbox node carries label and taint `fleet.dev/sandbox=true` (`NoSchedule`): `kubectl get node -l fleet.dev/sandbox=true`.
3. RuntimeClass `kata-qemu` exists and shows its overhead: `kubectl get runtimeclass kata-qemu -o yaml`.
4. The Kata drop-in sets `privileged_without_host_devices = true`. Without it a privileged pod under Kata sees the host's device nodes. The homelab's `ansible/install-kata-sandbox.yml` sets it; confirm on the node.
5. Namespace `fleet-boxes` exists with `pod-security.kubernetes.io/enforce: privileged` (`deploy/sandbox/namespace.yaml`), and Secret `harbor-registry` exists in it.
6. A projected token carries the pod claims ADR-0089 depends on. Inferred, not part of the design: upstream documents `kubernetes.io.pod.name` and `kubernetes.io.pod.uid` for 1.21 and later. Decode one token from any pod with a bound projected token and confirm both claims.
7. The existing homelab policy `sandbox-requires-kata` and `fleet-boxes-pods` do not contradict each other: `kubectl get validatingadmissionpolicy`.
8. Node allocatable fits the overhead change below: `kubectl describe node` on the sandbox node.
9. The static box. `fleet-box-static` is a privileged pod with a tag image, a Secret volume and the default ServiceAccount. It would fail `fleet-boxes-pods` if it were ever recreated, and its pod and PVC count against the quota (pods 10 includes it). Retire it first, or raise `pods` to 11 and `persistentvolumeclaims` to 21 while it lives.

## Apply

The homelab runs these in order. Do not apply anything from the fleet repo directly. Steps 1 to 3 are superseded: skip them, the cluster already has `longhorn` and `lvm-local-nvme`.

1. (Superseded.) `kubectl apply -f storageclass.yaml`
2. (Superseded.) On the sandbox node, as root: `sudo bash loop-pvs.sh`. It installs `/usr/local/sbin/fleet-box-slot`, creates sparse images under `/var/lib/fleet-box`, attaches `/dev/loop30` to `/dev/loop39` for scratch and `/dev/loop40` to `/dev/loop49` for homes, formats a home only when `blkid -p` reports no signature (status 2; any other failure aborts the unit), mounts the homes at `/var/lib/fleet-box/home/<slot>`, and installs one systemd unit per device. Peak use is 100 GB if every image fills, which fits the 200 GB disk (ADR-0091). The script never deletes or reformats anything with a filesystem. A loop device bound to another or a deleted file makes the unit fail. Re-running it is safe.
3. (Superseded.) `kubectl apply -f loop-pvs.yaml`, then `kubectl get pv` shows 20 `Available` volumes.
4. `kubectl apply -f serviceaccount.yaml -f rbac.yaml -f resourcequota.yaml`. Before `FLEET_BOXES_LIFECYCLE` goes on, also `kubectl apply -f pv-reclaim.yaml` and, after step 6, confirm `kubectl auth can-i patch persistentvolumes --as=system:serviceaccount:fleet-server:fleet-server` answers `yes` and that a patch of anything but `persistentVolumeReclaimPolicy` is refused.
5. Raise the RuntimeClass overhead (next section) through the homelab chart.
6. In `admission-policy.yaml` replace `registry.example/fleet/fleet-box@sha256:` in the `registryPrefix` variable with the real registry path of the box image, ending in `@sha256:`. Then `kubectl apply -f admission-policy.yaml`.
7. Verify what the Role grants and withholds:

   ```
   kubectl auth can-i create pods -n fleet-boxes --as=system:serviceaccount:fleet-server:fleet-server
   kubectl auth can-i create pods/exec -n fleet-boxes --as=system:serviceaccount:fleet-server:fleet-server
   kubectl auth can-i get secrets -n fleet-boxes --as=system:serviceaccount:fleet-server:fleet-server
   kubectl auth can-i patch pods -n fleet-boxes --as=system:serviceaccount:fleet-server:fleet-server
   ```

   The first answers `yes`, the others `no`.
8. Verify the policy denies a bad pod: `kubectl apply --dry-run=server` of a copy of `deploy/sandbox/smoke.yaml` into `fleet-boxes` must be refused with a `fleet-boxes-pods` message.

Roll back by deleting the two bindings first, then the policies, then the rest.

The CEL expressions are unverified against a live API server, including the `quantity()` comparisons and the `has()` chains on `ephemeral.volumeClaimTemplate`. Step 8 and a real box create are the test.

## Slot reuse (superseded)

This section applies only to the loop-device PVs, which the existing storage classes replace.

Inferred, not part of the design, and unverified: a local PV with no provisioner has no deleter. When a box pod ends, its ephemeral scratch PVC is deleted and the PV goes to `Released` with its old `claimRef`. It stays unusable and holds the previous box's Docker data. A home PV does the same if an admin deletes the home PVC. `reset-slot.sh` is the only reset path. Never clear `claimRef` by hand: the PV would come back `Available` with the previous user's data on it.

```
sudo bash reset-slot.sh scratch <n>
sudo bash reset-slot.sh home <n>
```

`kind` is `home` or `scratch`, `n` is a slot number from 0 to 9 (the script's `SLOTS`, kept equal to `loop-pvs.sh`). The script prints the PV, image and unit, then refuses unless `kubectl` reports the PV `Released` or `Failed` with a `claimRef` set, so an `Available` PV that could bind mid-wipe is refused. It checks again after stopping the unit and before truncating. It stops the slot unit (unmounts a home and detaches the loop device), truncates the image to zero and back to full size, and starts the unit again, which reattaches and formats a home. A home is checked with `blkid -p`. Only then does it clear `claimRef`. Scratch needs no format: `docker-data.sh` formats the blank device in the guest. Run it on the sandbox node with `kubectl` access.

An external provisioner such as the sig-storage local static provisioner would automate this and is a separate decision. Until then, 10 boxes in a row exhaust the scratch PVs unless slots are reset.

## RuntimeClass overhead

Change in the homelab chart `system/kata-runtime`, not here. The pod requests 4 CPU and 8Gi by default (`FLEET_BOXES_CPU`, `FLEET_BOXES_MEMORY`, capped at 4 and 8Gi, see ADR-0088). Kata adds a 1 vCPU, 2 GB guest base, so each box is a 5 vCPU, 10 GB guest, plus about 256Mi and 250m of VMM and shim cost (the figures the current overhead already assumes).

| | CPU | Memory |
|---|---|---|
| Pod requests and limits | 4 | 8Gi |
| Current overhead | 250m | 256Mi |
| Scheduler sees per box today | 4.25 | 8.25Gi |
| True cost: guest 5 vCPU, 10Gi, plus 250m and 256Mi | 5.25 | 10.25Gi (10496Mi) |
| New overhead: true cost minus requests | 1250m | 2304Mi |

Kata overhead is scheduler accounting only, so the change moves no real limit. The node has 24 vCPU and about 49 GB allocatable (about 45.6Gi). Four boxes need 21 CPU and 41Gi at the true cost, so four fit and a fifth does not. The `fleet-boxes` ResourceQuota carries `requests.cpu: "21"` and `requests.memory: 41Gi` for that reason: the fifth box is refused at admission instead of staying `Pending`. The `pods: "11"` and the 11 storage slots stay as they were, because paused boxes hold a slot and no pod. The repo holds no LimitRange for `fleet-boxes`; if the cluster has one, its default and max must admit 4 CPU and 8Gi (unverified).

## fleet-server changes

### Environment

Names are proposed. The wiring vertical owns the final list and the parser. Every value maps to a `BoxesSettings` field in `crates/fleet-server/src/boxes/config.rs` and is validated once by `BoxesConfig::new`.

| Variable | Default | Field |
|---|---|---|
| `FLEET_BOXES_IMAGE` | required, `<repo>@sha256:<64 hex>` | `image` |
| `FLEET_BOXES_NAMESPACE` | `fleet-boxes` | `namespace` |
| `FLEET_BOXES_RUNTIME_CLASS` | `kata-qemu` | `runtime_class` |
| `FLEET_BOXES_SERVICE_ACCOUNT` | `fleet-box` | `service_account` |
| `FLEET_BOXES_ENROL_AUDIENCE` | `fleet-server-enrol` | `enrol_audience` |
| `FLEET_BOXES_TOKEN_EXPIRATION_SECONDS` | `600` | `token_expiration_seconds` |
| `FLEET_BOXES_TOKEN_PATH` | `/run/box-enrol/token` | `token_path` |
| `FLEET_BOXES_HOME_MOUNT_PATH` | `/home/box` | `home_mount_path` |
| `FLEET_BOXES_CPU` | `4`, whole cores, 1 to 4 | `cpu` |
| `FLEET_BOXES_MEMORY` | `8Gi`, at most `8Gi` | `memory` |
| `FLEET_BOXES_HOME_SIZE` | `2Gi` | `home_size` |
| `FLEET_BOXES_SCRATCH_SIZE` | `15Gi` | `scratch_size` |
| `FLEET_BOXES_STORAGE_CLASS` | `fleet-box-home`; `infra/deployment.yaml` sets `lvm-local-nvme` | `home_storage_class` |
| `FLEET_BOXES_SCRATCH_ACCESS_MODE` | `rwop`; `rwo` is the fallback (see Persistent scratch) | `scratch_access_mode` |
| `FLEET_BOXES_SCRATCH_STORAGE_CLASS` | `fleet-box-scratch`; `infra/deployment.yaml` sets `lvm-local-nvme` | `scratch_storage_class` |
| `FLEET_BOXES_SERVER_URL` | unset | `server_url` |
| `FLEET_BOXES_ENROL_URL` | unset | `enrol_url` |
| `FLEET_BOXES_IMAGE_PULL_SECRET` | `harbor-registry` | `image_pull_secret` |
| `FLEET_BOXES_ROLL_IMAGE` | `on`; `off` keeps boxes on their create-time image (ADR-0130) | `roll_image` |
| `FLEET_BOXES_TERMINATION_GRACE_SECONDS` | `60` | `termination_grace_seconds` |

The audience, namespace, service account, storage class names and sizes must match the policy and quota in this directory. The defaults do.

### Kubernetes API credential

`infra/deployment.yaml` already sets `automountServiceAccountToken: false` and projects a `kube-api-access` volume at `/var/run/secrets/kubernetes.io/serviceaccount` with a `token` item (`expirationSeconds: 3600`, no `audience`, so the API server's own audience) and `ca.crt`. That token is the one the kube client needs. No second projected token and no `automountServiceAccountToken` change are required.

Status: `infra/deployment.yaml` now carries the `downwardAPI` item (first route). One gap, confirmed in the source of kube-client 5.1.0 (`Config::incluster_env` calls `load_default_ns()?`, which reads `/var/run/secrets/kubernetes.io/serviceaccount/namespace`): the projection has no `namespace` file, so `kube::Client::try_default()` fails. Either add a `downwardAPI` source to the same projected volume:

```
- downwardAPI:
    items:
      - path: namespace
        fieldRef:
          fieldPath: metadata.namespace
```

or have the wiring build `kube::Config` by hand from `KUBERNETES_SERVICE_HOST`, `KUBERNETES_SERVICE_PORT`, the token file and `ca.crt`. The first is an edit to a Deployment, an allowed kind in `infra/`. `infra/check-kinds.sh` accepts it. Whichever route the wiring takes, the Role above is the whole of the authority: the same token also serves the JWKS fetch.

The `fleet-server` NetworkPolicy in `infra/networkpolicy.yaml` limits ingress only, so egress to the API server needs no change. Ingress for port 7073 from `fleet-boxes` pods is the enrolment vertical's change (ADR-0092).

## Job-target shell and the logins root

fleetd lists the logins root only, read-only. After each full sweep it sends the directory names to `SyncLogins`, so a login directory deleted in the box loses its server row within 30 minutes, and `fleet box logins remove <name>` removes the row at once and prints the `rm -rf ~/.claude-logins/<name>` the User runs in the box shell (ADR-0112). fleetd cannot delete there and the box permissions stay as ADR-0095 sets them.

`deploy/fleetd-systemd.service` sets `ProtectHome=tmpfs` and binds the logins root `/home/user/.claude-logins` read-only (ADR-0087, ADR-0095), so fleetd sees that root and nothing else under `/home`. `fleet-agent@.service` binds the same root writable. The directives passed `systemd-analyze verify` only. Inferred, not part of the design: they expose only the root and keep it writable under `ProtectSystem=strict`; neither ran on a live host.

The polkit rule `deploy/polkit/40-fleet-shell.rules` is installed in the box image and runs before `50-fleet-agent.rules`, which answers NO for any other unit, so it falls through with NOT_HANDLED. It allows `fleetd` to create transient units (systemd 255 sends no unit name for that call, so polkit cannot restrict the name; the box is the boundary) and to start, stop, kill and reset `fleet-shell@<id>.service` only. Polkit cannot see the `User=` of a transient unit, so it cannot forbid `User=root` or `User=fleetd`: fleetd enforces that before it calls `systemd-run`.

## Unverified

- Filesystem PV for the home under Kata: served over virtio-fs, and `ReadWriteOncePod` honoured. No filesystem PV has run under Kata here yet.
- The box image now creates the `box` user (uid 2000, home `/home/box`, member of `fleet-login`) and moves the logins root to `/home/box/.claude-logins` with `FLEETD_LOGIN_USER=box`, by rewriting the unit and tmpfiles paths at build time. None of it ran on a live box. Whether the home PVC root is writable by uid 2000 is unverified.
- The generic ephemeral volume claim binds a pre-created `Block` local PV under `WaitForFirstConsumer`, and the Kata guest then sees `/dev/docker-data`.
- Every CEL expression in `admission-policy.yaml`: no CEL evaluator ran here, only a YAML parse. The home claim name is not bound to the pod's `fleet.dev/owner` label: the label is a SHA-256 digest of the owner id and CEL has no hash function, so the pod and claim names cannot be tied in the policy.
- Slot reuse, above.
- `loop-pvs.sh` and `reset-slot.sh` were syntax-checked with `bash -n`, and the slot argument validation of `reset-slot.sh` was run against a table of hostile values. The phase checks of `reset-slot.sh` were run against stub `kubectl` and `systemctl` for `Bound`, `Available`, no `claimRef`, and a phase that turned `Bound` during the stop. Neither has run on a node.
- YAML was checked by rendering with `kubectl kustomize` (syntax and structure only). `kubectl apply --dry-run=client` needs a reachable API server for kind discovery and cannot run here.

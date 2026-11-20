# Login sandboxes in per-user microVMs

Status: Proposed 2026-11-20. Nothing is built. Amends ADR-0011, ADR-0020, ADR-0031, ADR-0033, ADR-0040, ADR-0043, ADR-0044, ADR-0069 and ADR-0086. Builds on ADR-0016, ADR-0021, ADR-0037 and ADR-0082. Research and requirements: `docs/research/claude-tos-login/requirements.md`. Tasks: `docs/research/claude-tos-login/plan.md`.

## Context

Today a User stores a long-lived Claude subscription token (`claude_subscription_token`, made with `claude setup-token`) and fleetd injects it into Jobs. ADR-0086 lets one User hold several such tokens.

Anthropic's Claude Code docs bar a third-party service from collecting this token. The legal page says developers "may not collect, store, or intermediate Claude.ai credentials or session tokens". The same page allows an end user to sign in to the unmodified Claude Code binary on a platform that hosts it. Fleet is going commercial, so the stored-token path cannot be the commercial path. Whether the design below is inside the allowed case is an open legal question (requirements.md, questions 1 to 3 and 7). This ADR assumes the answer is yes and stops at the design.

Sessions must also run Docker, like a CI runner, and must scale to zero with KEDA.

## Decision

### Sandbox

- A **login sandbox** is one Kubernetes pod per Claude login, with a Kata `RuntimeClass`. The pod is a microVM with its own guest kernel. `dockerd` runs inside the guest.
- Guest contents: `fleetd` in a new sandbox mode, a pinned unmodified `claude`, `git`, `mise`, `dockerd` and the egress proxy of ADR-0038. The image holds no token.
- The guest is the isolation boundary between Users. Inside the guest, ADR-0031 uid separation still applies: `fleetd`, `agent` and `user` are separate uids. Root in the guest owns the guest kernel only.
- `dockerd` runs as root in the guest. Privilege inside the guest does not reach the host. A guest escape needs a hypervisor bug, so the VMM is the trust boundary and Kata must be kept patched. Kata 4.3.0 fixed guest-to-host escapes in the Dragonball VMM, which this ADR does not use.
- NetworkPolicy allows the server's internal listener, the model API through the proxy, and the hosts a Job declares. The Kata networking model has no host network mode, and none is granted.

### Runtime choice

The runtime is Kata with Cloud Hypervisor. QEMU is the fallback when a node OS ships only the QEMU build. Firecracker is not adopted in v1.

| Axis | Kata + Cloud Hypervisor | Kata + Firecracker | Kata + QEMU |
|---|---|---|---|
| Filesystem sharing (virtio-fs) | Yes | No | Yes |
| Device and memory hotplug | Yes | No | Yes |
| Block volumes | virtio-blk | virtio-blk, devmapper snapshotter required, thin-pool set up by hand on every node | virtio-blk |
| Guest memory | Elastic, balloon with free-page reporting available | Fixed at boot | Elastic |
| VMM memory (blog, one test) | about 145 MiB per VM | VMM under 5 MiB, guest on top | about 267 MiB per VM |
| Host kernel | 6.8 or newer (Cloud Hypervisor README, as fetched) | Per Firecracker docs, plus SMT off for tenant separation | None stated |
| Maintenance | Bundled in Kata 4.4.0 | `firecracker-containerd` is unmaintained since 2026-11-10. Kata 4.x notes name other VMMs first, so Firecracker support in runtime-rs is unverified | Bundled |
| Cold start | Blog range, sub-second VM boot | Under 125 ms to init, VMM only | Blog range, about 500 ms |

Reasons for Cloud Hypervisor:

- The Kata design table marks Firecracker with no virtio-fs, no device hotplug, no CPU or memory hotplug and "Limited CRI API support". A Job running `docker build` has a variable memory need. Fixed guest memory forces the largest size on every session.
- Two persistent volumes per sandbox (below) are block devices on both runtimes. Firecracker's block-only path needs the devmapper thin-pool on every node, an operational cost with no benefit for this workload.
- Firecracker's boot figure is the VMM alone. A pod adds scheduling, volume attach and `dockerd` start, which dominate. The VMM saving is not visible to the User.
- Revisit Firecracker when Kata documents it on runtime-rs and the volume path is verified.

The `RuntimeClass` is named `kata-clh` (name unverified, set by the install chart). It carries `scheduling.nodeSelector` for the KVM node pool and a `overhead` entry sized from a measurement (task SBX-9).

### Docker in the guest

- The Kata guest kernel fragments enable overlayfs, veth, bridge, nftables and NAT, namespaces including user namespaces, and cgroups. Docker needs no host device and no host socket.
- virtio-fs cannot be the overlayfs upper layer (Kata docs). `/var/lib/docker` therefore sits on its own block device. The sandbox has two volumes: the login volume and a Docker data volume.
- Inferred, not part of the design: the guest `iptables` legacy targets such as `xt_MASQUERADE` may be missing in the 6.18 guest kernel. Task SBX-9 runs `docker info` and a NAT test in a canary pod before the image is accepted.
- `dockerd` starts when the first Job or shell asks for it, through socket activation inside the guest. A Job that does not use Docker never pays the start.

### Storage

- **Login volume.** One ReadWriteOncePod block PVC per login, ext4, encrypted below the guest by a LUKS-capable CSI StorageClass. It holds `CLAUDE_CONFIG_DIR`. On Linux the Claude credentials file is `.credentials.json` with mode 0600 under that directory (official docs). It survives scale to zero, so a User logs in once. An ephemeral volume would force a new login at every cold start.
- **Docker data volume.** One block PVC per login for `/var/lib/docker`, with a size cap and a prune on a schedule. It persists, so image layers survive scale to zero. Pulls dominate a Job's start after a cold sandbox. A shared cache between sandboxes is rejected: two `dockerd` processes cannot share one graph directory.
- A pull-through registry mirror in the cluster is the second cache layer, configured in the guest `daemon.json`. Inferred, not part of the design: this removes repeat pulls across Users for public base images.
- The operator holds the volume key. The volume protects against other tenants and stolen backups. It does not protect against the operator. A User-held key would block unattended Jobs and is deferred (open decision 3 in the report).
- Kata's block-backed `emptyDir` ignores size limits and `subPath` is unsupported. The design uses neither.
- Whether the CSI block volume attaches to a Cloud Hypervisor guest as a direct-assigned device is unverified in Kata docs, which describe the path for QEMU. Task SBX-9 proves it first. Until it passes, the fallback is a virtio-fs mount for the login volume only, never for `/var/lib/docker`.
- Do not snapshot-restore a guest into several sessions. Firecracker's own docs warn that restored guests share identifiers, entropy and cryptographic tokens.

### Guided flow

- The User opens the sandbox page and starts a login. The server wakes the sandbox (KEDA below) and shows "starting".
- Path: browser xterm.js to a WebSocket on the server (session cookie, CSRF token, Origin check), to a relay in the server, to a bidirectional gRPC stream the sandbox fleetd opened outbound, to a PTY. The server never connects to a sandbox. The ADR-0016 pull-only rule holds.
- Claude Code's headless login prints a URL. The User opens it in their own browser, signs in, and pastes the code the browser shows. `claude auth login` reads the code from standard input (official docs). There is no device-code flow.
- The relay sees the login URL and the pasted code. The token exchange runs inside the guest and the token is written only to the login volume. The code is single use and bound to a PKCE verifier held in the guest (inferred from standard OAuth, not verified for Claude). Fleet never runs `claude setup-token`, which prints a token.
- Relay rules: no logging or storage of bytes, one session per sandbox, frame and rate caps, a 15 minute idle limit, a 2 hour hard limit, every read bounded by `take(cap + 1)`, a fixed error string with no client value echoed.
- Login completion: fleetd runs a status check and reports only the exit result. It never reads the credentials file. The server then creates a resident credential.
- Login expiry: Claude Code warns that a stored login ends and that unattended sessions stop without another credential. fleetd runs `claude auth status` on a schedule and reports the end time. The sandbox page asks the User to log in again before it ends.
- v1 offers the login terminal only. A general shell is deferred (open decision 4).

### Resident credential

- New kind `claude_login` with shape `resident`: a row with label, priority, pool membership and login state, and no ciphertext. The `ciphertext` column becomes nullable under a CHECK that ties it to the shape (amends ADR-0040).
- It is a member of the Claude pool of ADR-0086. Selection treats a resident member like any other: order, limit state, the authority row lock. `GetJobCredentials` returns a marker instead of a value (amends ADR-0033).
- The Claude runner (ADR-0044) sets no token variable for this kind. It links the login file from the persistent volume into the per-job config directory under a lock around refresh. Inferred, not part of the design: the lock is needed if refresh tokens are single use. That is unverified.

### How Jobs run

- A sandbox registers as an ephemeral Box with name class `sbx-<n>` (amends ADR-0069). The pod holds a projected ServiceAccount token. fleetd calls `EnrollSandbox` on the internal listener, the server validates it as ADR-0082 does for callers, and returns a 24 hour box token bound to the User and name. The token lives in memory. No static secret is stored in the cluster.
- The sandbox claims only Jobs of its owner whose agent is Claude and whose selected credential is its own login. A regular Box skips a Job whose owner runs in login mode. The mode is recorded on the Job at submit.
- Concurrency is 1 per sandbox. A User who wants parallel Jobs holds more logins, within `MAX_POOL_SIZE`.
- On SIGTERM, fleetd stops claiming, finishes or yields its Job inside the grace period, and calls `Retire`. A retired sandbox does not turn `lost` (amends ADR-0011).
- The `pod` launcher replaces the systemd launcher inside the guest (amends ADR-0031). The self-update of ADR-0047 is off in sandbox mode, because the image is immutable and pins fleetd.
- An agent running a Job shares the guest with the User's login volume. A compromised Job can read the login file, as a compromised Box can read the stored token today. ADR-0037 records this and the blast radius is now a full login, so the Job's uid has group read only on the login directory.

### KEDA scaling

- One ScaledObject per sandbox, `minReplicaCount: 0`, `maxReplicaCount: 1`, `scaleTargetRef` a StatefulSet. A controller crate (`fleet-sandbox`) creates and deletes them and serves a KEDA external scaler.
- Trigger: `external`. The scaler asks the server whether the login is wanted up. It answers yes while any of these holds: a queued Job for the owner picks this login first under ADR-0086 ordering and the login is usable, a Job runs on the sandbox, a terminal session is open, or 10 minutes have passed since the last activity. The Postgres scaler cannot express the pool order or limit state.
- Keep-alive: only the trigger holds 1 against 0. KEDA documents that it owns 0 to 1 and the HPA owns 1 to N, and `pod-deletion-cost` only biases which pod the HPA removes. A `preStop` hook and `terminationGracePeriodSeconds` delay the kill of a pod that is draining. Whether an HPA `scaleDown.selectPolicy: Disabled` leaves the 1 to 0 step intact is unverified. Task SBX-9 tests it on a dev cluster.
- ScaledJob is rejected: login state, the terminal and the warm Docker volume need a long-lived pod, and each session would pay a full cold start.
- The KEDA HTTP add-on is rejected: it is beta and pre-1.0 (v0.16.0), and whether an open WebSocket keeps a workload awake is contested.
- Per-User cap: `MAX_SANDBOXES_PER_USER` (one constant shared by server and CLI, default 2), enforced when a login is created. A namespace ResourceQuota bounds the cluster.
- Cold start from zero is the sum of: the KEDA polling interval (set to 5 seconds), node capacity, pod scheduling, volume attach for two block volumes, Kata VM boot, guest `systemd` and `fleetd` start, enrollment and the first claim. No source gives a combined figure. Inferred, not part of the design: the total is in the tens of seconds, dominated by volume attach and node capacity. Task SBX-9 measures it and sets the target. The sandbox page shows progress while it starts. A queued Job tolerates the delay. A login terminal cannot, so the 10 minute grace after activity keeps a User's sandbox warm between login attempts.
- Node capacity is fixed on bare metal. The homelab does not add nodes on demand, so a session beyond the slot count waits in the queue. A deploy on a cloud provider adds the node boot time to the sum.

### Usage limits

- ADR-0086 limit state keeps working. fleetd's Claude stdout parser reports `rate_limit_event`, result 429 and CLI text observations through `ReportJob`, and the server resolves the credential from `job_credential_pick`. None of it needs the token.
- Extra signals, in later tasks: a hook that scrapes interactive terminal usage, and a probe from inside the guest that reports numbers only. The probe is unverified against Anthropic's endpoints.
- Page copy states that a login shared with the User's other devices burns the same quota, so limit state is a hint.
- `auth_failed` marks a resident login disabled and offers a new login.

### Migration

- A server flag `FLEET_STORED_CLAUDE_TOKEN` gates `claude_subscription_token`. Default on for self-hosted use, off in the commercial deploy. With the flag off, `PutCredential` refuses the kind and the UI hides it.
- `fleet-server admin purge-claude-tokens` deletes stored tokens and records a notice for each owner.
- `anthropic_api_key` stays. A User-supplied API key is inside the own-key carve-out.
- Existing stored tokens keep working on a self-hosted deploy.

### Alternatives rejected

- **Docker-in-Docker in a privileged pod (ARC dind mode).** The official docs say the container "requires privileged mode", and a filed ARC issue shows a job mounting the node's root disk. It is host root for every tenant.
- **Sysbox.** A shared host kernel with one common uid mapping in the Community Edition, no CE image sharing, a slow release cadence, and no VM boundary.
- **gVisor.** Docker needs flags, `/var/lib/docker` is a tmpfs (layers live in RAM and die with the sandbox), port publishing is off, rootless Podman has nine open blockers, and the boundary is a user-space kernel on a shared host kernel.
- **Rootless Docker or Podman alone.** The ARC rootless variant still sets `privileged: true`.
- **Collect `setup-token` tokens.** Barred for a commercial service.

## Homelab changes

The homelab repo was not mounted in this lane. The facts below come from a probe of the cluster on 2026-11-20. The changes are tasks SBX-H1 to SBX-H7 in the plan.

### Probed state

| Node class | Hardware | KVM state | Verdict |
|---|---|---|---|
| Two small workers | Bare metal, Xeon E3-1225 v5, 4 threads, 62 GB each | `/dev/kvm` present, `kvm_intel` loaded, `nested=Y` | Kata-ready, capacity low |
| One large worker | Bare metal, Ryzen 9 5950X, 32 threads, 125 GB | `svm` flag present, `kvm-amd.ko` exists, module not loaded, `/dev/kvm` absent | Needs a fix first |
| Raspberry Pi nodes | arm64, 4 to 8 GB | Not probed | Excluded: too small, and the sandbox image is amd64 |

- Cluster: k3s v1.35.2 with containerd 2.1.5. The `RuntimeClass` objects are `crun`, `nvidia` and `wasm`. Kata is not installed.
- All KVM-capable nodes are bare metal, so Kata runs one VM level deep. The nested-virtualisation cost and the weaker boundary of a VM inside a VM do not apply.
- Inferred, not part of the design: the cause on the large worker is SVM disabled in firmware. The kernel reports the CPU flag, and the missing device points at the module failing to initialise. The probe did not confirm it. Task SBX-H1 reads `dmesg` after `modprobe kvm_amd` to find the real error.
- The Cloud Hypervisor host kernel minimum is 6.8 (Cloud Hypervisor README, as fetched). The probe did not record the host kernel version. SBX-H1 records it. A node below 6.8 runs the QEMU build.

### Capacity

- A small worker has 4 threads. A session with `dockerd` and a build needs at least 2 vCPU in the guest plus the VMM and host overhead. Inferred, not part of the design: a small worker holds one sandbox at a time.
- Until the large worker is online, `maxReplicaCount` budgets and a namespace ResourceQuota cap the cluster at the number of small-worker slots. `MAX_SANDBOXES_PER_USER` starts at 1.
- The large worker holds the bulk of the capacity: 32 threads and 125 GB. Enabling it is the first homelab task.

### Changes

1. **Enable KVM on the large worker (SBX-H1).** Enable SVM in the BIOS, then load `kvm_amd`, and confirm `/dev/kvm` and `kata-runtime check`. Record the host kernel version on every KVM node.
2. **Install Kata on k3s (SBX-H2).** Use kata-deploy for the k3s containerd (whether kata-deploy supports k3s with containerd 2.x is unverified, because its chart docs could not be fetched). If it does not, edit the k3s containerd template by hand: k3s regenerates `config.toml` on restart, so the change goes in `config.toml.tmpl`, in config version 3 for containerd 2.x. Install only on the labelled KVM nodes.
3. **Label and taint (SBX-H3).** Label KVM-capable nodes, for example `fleet.sandbox/kvm=true`, and taint them so other workloads stay off. Add `kubernetes.io/arch: amd64` to the selector, which also excludes the Pi nodes.
4. **RuntimeClass (SBX-H4).** Add `kata-clh` with `scheduling.nodeSelector` and tolerations for that label, and a `overhead` entry sized in SBX-9. If a node falls back to QEMU, add `kata-qemu` the same way.
5. **Encrypted block StorageClass (SBX-H5).** A CSI driver with raw block support, LUKS, ReadWriteOncePod, and volume expansion. The k3s default `local-path` provisioner does not give raw block or encryption, so a new driver is needed. The probe did not list the existing StorageClasses, and SBX-H5 starts by listing them. Raw block attach to a Cloud Hypervisor guest is the SBX-9 spike.
6. **KEDA and network (SBX-H6).** Install KEDA and allow it to reach the controller's scaler Service. Confirm the CNI enforces NetworkPolicy. Set WebSocket timeouts at the ingress for the terminal path.
7. **Platform objects (SBX-H7).** RBAC for the controller (StatefulSet, ScaledObject, PVC, TokenReview), a ResourceQuota and LimitRange for the sandbox namespace, a registry and pull secret for the sandbox image, and a pull-through registry mirror.
8. **Warm capacity.** Keep one KVM node up. A bare-metal node does not scale on demand, so the warm node is the only fast path and the node-scale-up stage drops out of the cold-start sum on this homelab.

## Consequences

- The commercial deploy needs a KVM node pool. A deploy without one cannot offer login sandboxes and keeps the stored-token path, for self-hosted use only.
- Fleet runs a second operator-facing runtime (Kata) and a controller crate. Kata releases carry VMM security fixes, so patch cadence becomes an operational duty.
- Per-login block volumes cost storage while a login exists, even at zero replicas.
- ADR-0020 and ADR-0031 need amendments in the same commit that builds the code. Each amended ADR gets its status line, and the README rows, rewritten at that time.

## Not decided here

- The legal questions in requirements.md. Build past SBX-1 waits on them.
- Volume key custody, shell mode, scale-out per login, and the stored-token flag default. They are open decisions in `.workmux/REPORT.md`.

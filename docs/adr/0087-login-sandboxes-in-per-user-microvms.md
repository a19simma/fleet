# Login sandboxes in per-user microVMs

Status: Proposed 2026-11-20, amended by ADR-0115 (box-local setup token), revised 2026-11-20 after the legal texts and the Kata spike results were read. The spike evidence is `spikes/kata/RESULTS.md` on the unmerged branch `ralph/kata-spike`. Built and wired: the `fleet box setup` wizard as a CLI command (`crates/fleet-cli/src/setup.rs`), self-service box add (ADR-0093) and Job login routing (ADR-0095). Built, gated off: the box shell the wizard needs for the Claude sign-in (ADR-0090). `FLEET_BOX_SHELL` defaults to off and the egress floor probe (`deploy/boxes/probe-egress.sh`) has not run, so the wizard's login step cannot run on a deployed server. Built, not wired: the login registry and fleetd login reporter (ADR-0094), because no image sets `FLEETD_LOGINS_DIR`. Not built: `fleet auth login` (ADR-0097), the box storage and network floor (ADR-0091, ADR-0092), the Kata box image per User, and the stored-token deprecation (SBX-11, SBX-14). A journey test drives the whole path against fakes (`crates/fleetd/tests/spawn/journey_box_setup.rs`). Amended 2026-11-20 by the owner's route B decision: Claude logins are built now without waiting for Anthropic (see Route B). Amended 2026-11-20 after the user's decisions: the login is no longer a pod of its own. A login lives in a per-login config directory inside the User's one Managed Box (ADR-0088), enrolment is ADR-0089, and the KEDA scaler is replaced by the fleet-server reconciler (ADR-0088). The Sandbox, Storage, Shared login, KEDA scaling and How Jobs run sections below carry the amendments. Amended 2026-11-20 by the Phase 2 decisions: the owner's route B decision replaces Gate L (see Route B), login mode is built in Phase 2 and no longer waits for a later phase, the web terminal and the `/sandbox` page (SBX-6c) leave the plan because the `fleet box setup` wizard is the login path, and the term "login sandbox" is retired in favour of "Claude login". The title and filename keep the old term. Amends ADR-0011, ADR-0020, ADR-0031, ADR-0033, ADR-0040, ADR-0043, ADR-0044, ADR-0069 and ADR-0086. Builds on ADR-0016, ADR-0021, ADR-0037 and ADR-0082. Research and requirements: `docs/research/claude-tos-login/requirements.md`. Tasks: `docs/research/claude-tos-login/plan.md`. Amended by ADR-0105.

## Context

Today a User stores a long-lived Claude subscription token (`claude_subscription_token`, made with `claude setup-token`) and fleetd injects it into Jobs. ADR-0086 lets one User hold several such tokens.

Anthropic's Claude Code docs bar a third-party service from collecting this token. The legal page says developers "may not collect, store, or intermediate Claude.ai credentials or session tokens". The same page allows an end user to sign in to the unmodified Claude Code binary on a platform that hosts it. Fleet is going commercial, so the stored-token path cannot be the commercial path.

The legal texts were read in full on 2026-11-20 (requirements.md, "What the legal text says"). A Pro or Max login falls under the Consumer Terms and the Usage Policy. The Commercial Terms govern API keys and say so: "Services under these Terms are not for consumer use." Three clauses bear on this design:

- Consumer Terms 3.7 bars access "through automated or non-human means, whether through a bot, script, or otherwise" unless "we otherwise explicitly permit it".
- Consumer Terms section 11 (EEA text) says: "You agree that you will not use our Services for any commercial or business purposes".
- The Usage Policy bars "services that route requests through consumer subscriptions" when the means are unauthorized.

None of the three texts mentions a hosted, unmodified Claude Code binary that the user signs in to. That carve-out is in the Claude Code docs only. The legal text neither permits nor bars the design. The owner decided on 2026-11-20 to build Claude logins now (Route B below). The API key path is the commercial path the legal text clearly allows.

Sessions must also run Docker, like a CI runner, and must scale to zero. The fleet-server reconciler of ADR-0088 does the scaling.

## Decision

### Sandbox

Amended 2026-11-20. The unit is one Managed Box per User (ADR-0088), not one pod per Claude login.

- A **Claude login** is one named `CLAUDE_CONFIG_DIR` inside the User's Managed Box. It has no pod. The term "login sandbox" is retired. Each login has its own `CLAUDE_CONFIG_DIR`, `~/.claude-logins/<name>/`, on the User's persistent home (ADR-0091). A User may add several logins. The User signs in through the Box shell (ADR-0090), started by the `fleet box setup` wizard (see Guided flow), and the credentials never pass through the server. The server records the login by name and state only (ADR-0094).
- Several concurrent Jobs may use one login. They run in the same box and share the same directory. Phase 1 builds only the home layout that allows this. Login mode is built in Phase 2: routing is built and wired (ADR-0095), login reporting is built, not wired (ADR-0094).
- The Managed Box is a Kata microVM with its own guest kernel. `dockerd` runs inside the guest. The box is 2 vCPU and 4 GB for every User. Resource tiers are future work and a seam only.
- Guest contents: systemd as PID 1, `fleetd` in managed mode, a pinned unmodified `claude`, `git`, `mise`, `dockerd` and the egress proxy of ADR-0038. The image holds no token.
- The guest is the isolation boundary between Users. Inside the guest, ADR-0031 uid separation still applies: `fleetd`, `agent` and `user` are separate uids. Root in the guest owns the guest kernel only.
- `dockerd` runs as root in the guest. Privilege inside the guest does not reach the host. A guest escape needs a hypervisor bug, so the VMM is the trust boundary and Kata must be kept patched. Kata 4.3.0 fixed guest-to-host escapes in the Dragonball VMM, which this ADR does not use.
- Egress follows ADR-0092. The Kata networking model has no host network mode, and none is granted.
- A User holds at most 5 logins. The shared constant is `MAX_LOGINS_PER_USER = 5`. The server enforces it when a login is created (ADR-0094, built, not wired: no image sets `FLEETD_LOGINS_DIR`, so no deployed box reports a login).

### Route B

Decided by the owner on 2026-11-20. Route B is accepted for the alpha stage of managed-boxes. The earlier blocking legal gate, named Gate L, no longer exists: building Claude logins does not wait for an answer from Anthropic. The owner's decision replaces it. Four invariants bound the route:

- The box runs the unmodified `claude` binary.
- The user completes the login themselves inside their own box.
- Fleet never stores Claude tokens in its database or any server-side store.
- The login lives only on the box's persistent home, so a box behaves like the user's own VM and not like API-key usage.

Trigger for written approval: the owner contacts Anthropic sales once fleet reaches real commercial use, not before. The request carries questions 1, 2, 3, 7 and 10 to 14 in requirements.md. The trigger replaces the blocking gate and blocks no task. The deprecation of the stored-token path stays in force.

Out of scope for this route: SBX-16 `fleet setup-token`, which stores a token in the credential pool. Amended by ADR-0115: a setup token the user hands to `fleet box setup` and that stays in the box is in scope; the server still stores none. The existing stored-token path (`FLEET_STORED_CLAUDE_TOKEN`, see Migration) keeps its deprecation plan.

The wizard starts `claude` in the Box shell for the User, and the User completes sign-in in their own browser. Inferred, not part of the design: Anthropic may read a wizard that types the sign-in command as automation next to sign-in. This is unverified and belongs to the written-approval request above.

### Runtime choice

The runtime is Kata with QEMU. Cloud Hypervisor is a re-test candidate on amd64 and is not adopted until it passes (SBX-K3). Firecracker is not adopted in v1.

Spike evidence, from `ralph/kata-spike`: Kata 4.3.1 on k3s v1.37.2 with containerd 2.3.7, Ubuntu 24.04 arm64 in a Lima VM with nested virtualisation, Cilium 1.20.4, Docker 29.9.3, guest kernel 6.18.56. One node, one run per cell, a dummy token and a stub `claude`.

| Check | kata-qemu | kata-clh |
|---|---|---|
| Raw block volume attach | Works: virtio-scsi, ext4 mounts | Fails: virtio-blk uevent timeout, matching Kata issue 12662 |
| 50 Docker builds on a block volume, 2 vCPU | 50 of 50 | Not run, block attach fails |
| 50 Docker builds on a memory emptyDir, 2 vCPU | 50 of 50 | 0 builds: the pod never started in 2 attempts (`timed out connecting to hybrid vsocket`) |
| Image persistence across pods on the block volume | Pass | Not run |
| SQLite WAL on virtio-fs and on tmpfs | Pass | Not run |
| Sandbox start | Flaky: `timed out connecting to vsock`, kubelet retries about once a minute, retried starts took 5 to 9 minutes | Flaky: the same class of timeout, two 900 s bounds exhausted |
| `/var/lib/docker` on virtio-fs | overlay2 refused | overlay2 refused |

What the arm64 result does not settle for amd64:

- Issue 12662 describes a PCI address that the arm64 `virt` machine exposes differently, and it had no maintainer reply when read. An amd64 run may pass. No amd64 evidence exists.
- The cause of the vsock timeouts is unexplained, and QEMU shows the same class of timeout. Nested virtualisation on the Lima VM, which shared 4 CPUs with the cluster, may contribute. The amd64 node is a Proxmox VM, a different nesting.
- Timings are relative to one loaded VM.

Decision: QEMU is primary. It holds the only passing results for the two things the design needs, a raw block volume and 50 clean builds, and nothing on amd64 justifies overriding that. Kata's own chart marks Cloud Hypervisor amd64 only, which keeps it a candidate, not a default. The VMM memory saving (about 145 MiB against about 267 MiB per VM, blog, one test) does not outweigh a failed gate. SBX-K3 returns Cloud Hypervisor to primary only if it passes block attach and 20 consecutive clean starts on the sandbox node.

| Axis | Kata + QEMU | Kata + Cloud Hypervisor | Kata + Firecracker |
|---|---|---|---|
| Filesystem sharing (virtio-fs) | Yes | Yes | No |
| Device and memory hotplug | Yes. Guest vCPUs were static in the spike | Yes | No |
| Block volumes | virtio-scsi, worked in the spike | virtio-blk, failed on arm64 | virtio-blk, devmapper snapshotter required, thin-pool set up by hand on every node |
| Guest memory | Elastic | Elastic, balloon with free-page reporting available | Fixed at boot |
| VMM memory (blog, one test) | about 267 MiB per VM | about 145 MiB per VM | VMM under 5 MiB, guest on top |
| Host kernel | None stated | 6.8 or newer (README, as fetched) | Per Firecracker docs, plus SMT off for tenant separation |
| Maintenance | Bundled | Bundled | `firecracker-containerd` is unmaintained since 2026-11-10. Kata 4.x support is unverified |

Firecracker stays out: no virtio-fs, no hotplug, fixed guest memory, and a devmapper thin-pool on every node. Revisit it when Kata documents it on runtime-rs and the volume path is verified.

The `RuntimeClass` is `kata-qemu`. It carries `scheduling.nodeSelector` for the sandbox node and an `overhead` entry sized from a measurement (SBX-9). Guest size is 2 vCPU: in the spike dockerd was ready after 62 s at 2 vCPU against 169 s at 1 vCPU, and 3 vCPU was slower than 2 in one run each, reason unmeasured. Pin Kata to 4.3.1, the tested version.

### Docker in the guest

- Spike result: guest kernel 6.18.56 ran `dockerd` with overlay2 on a block volume and on tmpfs, image pulls, and `docker build` with a `RUN` step. Docker needs no host device and no host socket.
- `/var/lib/docker` sits on a block device or a memory emptyDir. On virtio-fs `dockerd` fails with `failed to mount overlay: invalid argument` (both runtimes). The sandbox therefore has two volumes: the login volume and a Docker data volume.
- Init is systemd as PID 1 (spike variant A). It was the only variant that started reliably, 1 of 1 per runtime. A supervisor script as PID 1 (variant B) started in 7 of 14 attempts, with `failed to start containerd: timeout waiting for containerd to start`, cause unexplained. Variant A has two recorded starts, so SBX-K1 repeats the comparison on amd64.
- Consequences of systemd as PID 1, recorded in the spike:
  - `kubectl exec` fails on both runtimes: `Failed to attach processes to control group: Device or resource busy`. The design needs no exec, since the terminal is an outbound PTY stream. Operator access to a running guest is open (open decision 6).
  - systemd does not pass the container environment to units, so fleetd reads its configuration and the projected ServiceAccount token from files.
  - Unit output reaches the journal and not `kubectl logs`.
  - Whether SIGTERM on pod deletion reaches fleetd for the drain below is untested (SBX-K1).
- Memory and OOM limits of containers inside the guest are not enforced. `dockerd` logged `failed to enable controllers ([cpuset cpu io memory hugetlb pids rdma])` and `failed to watch oom events`. A runaway container can exhaust the guest. The guest is the cap and the harm stays inside that User's sandbox. Whether systemd cgroup delegation fixes it is untested.
- `dockerd` starts at boot, in parallel with enrollment, as a systemd unit. It needed 62 s to 169 s to become ready in the spike, so starting it on first use would put that delay on the first Docker Job.
- A pull-through registry mirror in the cluster, set in the guest `daemon.json`, is the second cache layer. Inferred, not part of the design: it removes repeat pulls of public base images across Users.

### Storage

- **Login volume.** Superseded by ADR-0091: logins live under `~/.claude-logins/<name>/` on the User's persistent home volume, one volume per User, on the loop-device PV of the root disk with no LUKS-capable CSI class. The paragraph below describes the earlier design. The volume holds `CLAUDE_CONFIG_DIR`. On Linux the Claude credentials file is `.credentials.json` with mode 0600 under that directory (official docs). It survives scale to zero, so a User logs in once. An ephemeral volume would force a new login at every cold start. Shared mode replaces it with a file volume that several pods mount (see Shared login).
- **Docker data volume.** Superseded by ADR-0091: Docker data is ephemeral scratch and the image cache is lost with the box. The earlier design was one block PVC per pod for `/var/lib/docker`, with a size cap and a scheduled prune, persisting across scale to zero. A shared cache between sandboxes is rejected: two `dockerd` processes cannot share one graph directory. Fallback: a memory emptyDir (50 of 50 builds in the spike), lost with the sandbox, counted against guest memory.
- The operator holds the volume key. The volume protects against other tenants and stolen backups. It does not protect against the operator. A User-held key would block unattended Jobs and is deferred (open decision 2 in the report).
- Kata's block-backed `emptyDir` ignores size limits and `subPath` is unsupported. The design uses neither.
- A raw block PV attached to a kata-qemu guest as a virtio-scsi disk in the spike. The PV was static, on a loop device, with `volumeMode: Block` and `WaitForFirstConsumer`. ext4 on it ran 50 builds and kept images across a pod replacement. Dynamic provisioning through a LUKS-capable CSI driver is unverified (SBX-H5, SBX-K2).
- Fallback if the CSI block volume fails to attach: the login volume on virtio-fs (SQLite WAL passed there in the spike) and `/var/lib/docker` on a memory emptyDir. Never `/var/lib/docker` on virtio-fs.
- Do not snapshot-restore a guest into several sessions. Firecracker's own docs warn that restored guests share identifiers, entropy and cryptographic tokens.

### Shared login

Amended 2026-11-20. Superseded by the one-box-per-User decision. All Jobs of a User, and all logins of a User, run in one Managed Box, so no second pod ever refreshes the same login. The `login_lease` table, the `LoginLease` RPC, the refresher and reader roles, the derived reader copy, the RWX file volume and `MAX_REPLICAS_PER_LOGIN` are dropped, and so are tasks SBX-12, SBX-13, SBX-S1a and SBX-S1b.

What remains:

- Concurrent Jobs on one login share `~/.claude-logins/<name>/` inside the box. Whether Claude Code coordinates refresh across processes on one host is unverified. A maintainer comment reports a cross-process lock around refresh (v2.1.136, worded for MCP) and races are still reported. Many Jobs per login are allowed from Phase 2 (ADR-0095), capped per login by the server (ADR-0116). The concurrent-refresh spike runs on the pinned version in parallel and blocks no task. Revisit only if heavy use shows refresh clashes, then record a per-login lock in fleetd in ADR-0095.
- Stale token detection stays: the box runs `claude auth status` on the login, exit 1 or a `loginExpiresAt` in the past marks the resident credential `auth_failed` and starts a relogin in the Box shell. A transient network error leaves the login as it is. The CLI's own error strings are recorded by the Phase 2 login task and used as the classifier.
- A dead refresh token has no automatic repair. Recovery is a relogin in the shell.

### Guided flow

Amended 2026-11-20. The `fleet box setup` wizard is the login path. The web terminal and the `/sandbox` page (SBX-6c) are out of the plan. The browser path of the earlier design is deleted.

- The User runs `fleet box setup`. The wizard adds the User's box if it is missing (ADR-0093) and waits for `ready` (ADR-0088).
- Path: the CLI opens a gRPC bidirectional stream to the relay in the server, which pairs it with a stream the box fleetd opened outbound, which feeds a PTY. The relay is the Box shell of ADR-0090. The server never connects to a box. The ADR-0016 pull-only rule holds.
- The wizard names the login, sends one line into the shell that makes `~/.claude-logins/<name>` with mode 2770, runs `claude auth login` with `CLAUDE_CONFIG_DIR` set to it and then runs `chmod -R g+rwX` on it (ADR-0095), and hands the PTY to the User. The User completes sign-in in their own browser.
- Claude Code's headless login prints a URL. The User opens it in their own browser, signs in, and pastes the code the browser shows. Unverified: `claude auth login` reads the code from standard input. There is no device-code flow.
- The relay sees the login URL and the pasted code. The token exchange runs inside the guest and the token is written only to the login volume. The code is single use and bound to a PKCE verifier held in the guest (inferred from standard OAuth, not verified for Claude). Fleet never runs `claude setup-token`, which prints a token.
- Relay rules: no logging or storage of bytes, one session per sandbox, frame and rate caps, a 15 minute idle limit, a 2 hour hard limit, every read bounded by `take(cap + 1)`, a fixed error string with no client value echoed.
- Login completion: fleetd runs a status check and reports only the exit result. The server then creates a resident credential. In the one-pod design fleetd never reads the credentials file. In shared mode fleetd reads it inside the guest to derive the reader copy, and the bytes stay in the guest.
- Login expiry: Claude Code warns that a stored login ends and that unattended sessions stop without another credential. fleetd runs `claude auth status` on a schedule and reports the end time. `fleet box setup` and `fleet box logins` tell the User to log in again before it ends.
- The shell is a general owner-only Box shell (ADR-0090), enabled after the egress rules of ADR-0092 exist. The login runs in that shell.

### Resident credential

- New kind `claude_login` with shape `resident`: a row with label, priority, pool membership and login state, and no ciphertext. The `ciphertext` column becomes nullable under a CHECK that ties it to the shape (amends ADR-0040).
- It is a member of the Claude pool of ADR-0086. Selection treats a resident member like any other: order, limit state, the authority row lock. `GetJobCredentials` returns a marker instead of a value (amends ADR-0033).
- The Claude runner (ADR-0044) sets no token variable for this kind (ADR-0115 adds a shell wrapper that exports one from a box-local token file). Amended by ADR-0095: it sets `CLAUDE_CONFIG_DIR` to the login directory and links nothing, with no lock in fleetd (ADR-0116 caps parallel Jobs per login in the server). The earlier text: in the one-pod design it linked the login file from the persistent volume into the per-job config directory under a lock around refresh. Inferred, not part of the design: the lock is needed if refresh tokens are single use, which is unverified. In shared mode a reader runs on the derived copy and only the lease holder uses the shared file (Shared login).

### How Jobs run

- A Managed Box registers as a Box with name class `sbx-` plus six hex digits, or a name its owner chose (amends ADR-0069). The pod holds a projected ServiceAccount token. fleetd calls `EnrolBox` on port 7073, the server validates the token locally as ADR-0082 does (JWKS, not TokenReview), matches the pod UID it recorded at create, and returns a 24 hour box token bound to the box's owner. The token lives in memory. No static secret is stored in the cluster. See ADR-0089.
- The box claims only Jobs of its owner. A Job in login mode uses one of the owner's logins by directory. A Static Box skips a login Job. The Job carries `claude_login` from submit (ADR-0095).
- Several Jobs run concurrently in the one box, within its 2 vCPU and 4 GB. Concurrent Jobs on one login burn the same quota, so limit state stays per login.
- On SIGTERM, fleetd stops claiming, finishes or yields its Job inside the grace period, and calls `Retire`. A retired sandbox does not turn `lost` (amends ADR-0011). Whether SIGTERM reaches fleetd under systemd as PID 1 is untested (SBX-K1).
- Inside the guest fleetd runs under systemd. Whether the existing systemd launcher of ADR-0031 works unchanged there, or a `pod` launcher replaces it, is unverified (SBX-K4). The self-update of ADR-0047 is off in sandbox mode, because the image is immutable and pins fleetd.
- An agent running a Job shares the guest with the User's login volume. A compromised Job can read the login file, as a compromised Box can read the stored token today. ADR-0037 records this and the blast radius is now a full login, so the Job's uid has group read and write on the login directory and no access for others (ADR-0095).

### Scaling

Amended 2026-11-20. KEDA is dropped. The fleet-server reconciler of ADR-0088 creates and deletes box pods from the server's own queue state, under a Postgres advisory lock, in the one namespace `fleet-boxes`. There is no ScaledObject, no external scaler, no `fleet-sandbox` crate and no HPA. ScaledJob and the KEDA HTTP add-on stay rejected: the home, the shell and the warm login need a long-lived pod, and each session would pay a full cold start.

- Per-User cap: one box per User. A ResourceQuota `pods: 10` in `fleet-boxes` and the slot cap of ADR-0091 bound the cluster.
- Cold start from zero is the sum of: the reconcile tick, node capacity, pod scheduling, volume attach, Kata VM boot, guest `systemd` and `fleetd` start, enrolment and the first claim. The spike saw sandbox start fail on `timed out connecting to vsock` and succeed on kubelet retries 5 to 9 minutes later, so the cold start has a long tail. The static box measured 10 s cached and 17 s on a first pull. The start bound and the idle grace are set by ADR-0088.
- Node capacity is fixed. The homelab does not add nodes on demand, so a session beyond the slot count waits in the queue.

### Usage limits

- ADR-0086 limit state keeps working. fleetd's Claude stdout parser reports `rate_limit_event`, result 429 and CLI text observations through `ReportJob`, and the server resolves the credential from `job_credential_pick`. None of it needs the token.
- Extra signals, in later tasks: a hook that scrapes interactive terminal usage, and a probe from inside the guest that reports numbers only. The probe is unverified against Anthropic's endpoints.
- Page copy states that a login shared with the User's other devices burns the same quota, so limit state is a hint.
- `auth_failed` marks a resident login disabled and offers a new login.

### Migration

- Both credential kinds coexist while the login path is unproven. `claude_subscription_token` and `claude_login` are both offered.
- The stored path is deprecated in three steps, not kept as a permanent flag:
  1. Notice. The web page and the `PutCredential` reply mark `claude_subscription_token` deprecated and state the removal condition.
  2. Switch. A temporary server flag, `FLEET_STORED_CLAUDE_TOKEN`, gates the stored path and defaults on. A deploy turns it off once the login path is proven: SBX-9 passes and the maintainer approves. With the flag off, `PutCredential` refuses the kind and the UI hides it. `fleet-server admin purge-claude-tokens` deletes stored tokens and records a notice for each owner.
  3. Removal. Task SBX-14 deletes the kind, the flag, the purge command and the notice code after one release with the flag off, with the maintainer's approval. A self-hosted deploy then moves to the login path or an API key. Existing stored tokens stop working at this step.
- `anthropic_api_key` stays. A User-supplied API key is inside the own-key carve-out.

### Alternatives rejected

- **Docker-in-Docker in a privileged pod (ARC dind mode).** The official docs say the container "requires privileged mode", and a filed ARC issue shows a job mounting the node's root disk. It is host root for every tenant.
- **Sysbox.** A shared host kernel with one common uid mapping in the Community Edition, no CE image sharing, a slow release cadence, and no VM boundary.
- **gVisor.** Docker needs flags, `/var/lib/docker` is a tmpfs (layers live in RAM and die with the sandbox), port publishing is off, rootless Podman has nine open blockers, and the boundary is a user-space kernel on a shared host kernel.
- **Rootless Docker or Podman alone.** The ARC rootless variant still sets `privileged: true`.
- **Collect `setup-token` tokens.** Barred for a commercial service. A token stored only in the user's box is ADR-0115.
- **Every pod of a shared login refreshes.** Single-use refresh tokens make the second refresher kill the login. A lease prevents it.
- **Send access tokens from the server to reader pods.** The server would handle a credential, which is what question 13 in requirements.md asks about. The derived copy stays in the guest instead.

## Homelab changes

The homelab repo was not mounted in this lane. The facts come from probes by the orchestrator on 2026-11-20. The changes are tasks SBX-H1 to SBX-H10 in the plan. Tracked files here carry no host names, VM names or addresses, because CI greps for them. Roles stand in.

### Probed state

| Item | Fact |
|---|---|
| Cluster | k3s v1.35.2, containerd 2.1.5. `RuntimeClass` objects: `crun`, `nvidia`, `wasm`. Kata is not installed. |
| Proxmox | One node, Proxmox VE 9.2, kernel 7.0.14 (Proxmox build), Ryzen 9 7950X, 32 threads, 61 GB RAM. `/dev/kvm` is present and nested virtualisation is on (`nested=1`). |
| CPU type | `tofu/boxes` already sets `cpu.type = "host"`. |
| Dev agent box VMs | Ten, 2 cores and 4 GB each, all running, about 40 GB RAM in total, cloned from one template into one resource pool. |
| Other VMs | Stopped: one gaming VM (16 GB), three staging VMs (10 GB each), one builder (10 GB). |
| Storage | The `fast` LVM pool is 87% full: avoid it. The `ssd-thin` thin pool has about 880 GB free. `local-lvm` has about 148 GB free. |
| Network | The VMs sit on the Proxmox bridge on the home subnet. The k3s nodes are on the same subnet. |

| Existing k3s node class | Hardware | KVM state | Verdict |
|---|---|---|---|
| Two small workers | Bare metal, Xeon E3-1225 v5, 4 threads, 62 GB each | `/dev/kvm` present, `kvm_intel` loaded, `nested=Y` | Kata-ready, capacity low |
| One large worker | Bare metal, Ryzen 9 5950X, 32 threads, 125 GB | `svm` flag present, `kvm-amd.ko` exists, module not loaded, `/dev/kvm` absent | Needs a firmware fix first |
| Raspberry Pi nodes | arm64, 4 to 8 GB | Not probed | Excluded: too small, and the sandbox image is amd64 |

Inferred, not part of the design: the cause on the large worker is SVM disabled in firmware. The probe did not confirm it.

### The sandbox node

The maintainer confirmed that the sandbox node is a VM inside Proxmox. It is not the Proxmox host, so no change to the host's KVM, QEMU or bridge is part of this design.

- A new tofu module in this repo, `tofu/k3s-sandbox-node`, creates the VM with the same `bpg/proxmox` provider and the same fnox-fed variables as `tofu/boxes`. The VM sits on `ssd-thin`, uses CPU type `host`, and has Proxmox ballooning off. Inferred, not part of the design: ballooning off keeps the RAM that the nested Kata guests use real.
- Kata runs one level deeper than on the bare-metal workers: the Kata guest is the second-level guest inside the node VM. Nested guests add boot and I/O cost, and the boundary is a VM inside a VM. No source gives a figure. SBX-9 measures the cold-start and I/O cost on this node.
- Nested virtualisation checklist (SBX-H2): host `kvm_amd` reports `nested=1` (probed on); the VM has CPU type `host`; the guest sees the `svm` flag; `/dev/kvm` exists in the guest; the guest kernel is 6.8 or newer if Cloud Hypervisor is tested (README, as fetched); `kata-runtime check` passes. The spike ran on arm64 under one level of nesting, so a pass there does not carry over: SBX-K1 repeats it on the amd64 node.
- The node joins k3s as an agent. The homelab ansible playbook `install-k3s-worker.yml` does the join. That playbook change is a PR in the homelab repo, not here. The tofu module outputs the VM address for it.
- Label and taint are set at join with `--node-label` and `--node-taint`, so the node never accepts another pod, not even briefly: label `fleet.sandbox/kvm=true`, taint `fleet.sandbox/dedicated=true:NoSchedule`. The `RuntimeClass` carries the matching `nodeSelector` and tolerations. DaemonSets that must run on the node (CNI, Kata install, node metrics) need the toleration.
- Sizing is staged, because the ten box VMs hold about 40 of the 61 GB. Start the node at 8 vCPU and 16 GB while the boxes run. Raise it to 24 to 28 vCPU and 48 GB once the boxes are gone. Inferred, not part of the design: the remaining memory covers the host and the start of one stopped VM. `vcpus` and `memory_mb` are tofu variables.
- A single node pool has no replica of any volume. Losing the node VM loses the login volumes, and each User logs in again. It loses the Docker volumes, and images pull again. The server holds no copy.

### Retiring the dev agent box VMs

The maintainer wants the ten box VMs on this host removed. Fleet's development instance runs its Jobs on them today, so removal removes job capacity.

- A sandbox claims only Jobs of its owner whose agent is Claude and whose credential is the sandbox's own login. A Job with another agent or an API key credential has no runner once the boxes are gone.
- Sequence, recommended: run the sandbox node beside the boxes at the small size; after SBX-9 passes, cut the box count in `tofu/boxes` in steps; raise the node; remove the last boxes in SBX-H10. SBX-H10 waits for the maintainer to decide what runs the Jobs that sandboxes do not claim (open decision in the report).

### Capacity

- A session with `dockerd` and a build needs at least 2 vCPU in the guest plus the VMM and node overhead. The sandbox node has 24 vCPU and 48 GB and holds 10 boxes (ADR-0088).
- The reconciler slot cap and a namespace ResourceQuota cap the cluster at the node's slots. `MAX_SANDBOXES_PER_USER` starts at 1 while the node is small.
- The sandbox node is one VM that does not scale on demand. The node-scale-up stage drops out of the cold-start sum, and a session beyond the slot count waits in the queue.

### Changes

1. **Tofu module for the node (SBX-H1).** `tofu/k3s-sandbox-node`: the VM, CPU type `host`, `ssd-thin`, staged sizing, outputs for the join.
2. **Nested virtualisation and guest kernel check (SBX-H2).** The checklist above, recorded in `homelab.md`.
3. **Join, label, taint (SBX-H3).** The homelab ansible playbook with the label and taint flags.
4. **Kata and RuntimeClass (SBX-H4).** Install Kata on the labelled node through kata-deploy (whether kata-deploy supports k3s with containerd 2.x is unverified, because its chart docs could not be fetched), or by hand in the k3s containerd template: k3s regenerates `config.toml` on restart, so the change goes in `config.toml.tmpl`, in config version 3. Add `kata-qemu` with the node selector, tolerations and an `overhead` entry sized in SBX-9. Add `kata-clh` only for SBX-K3. Run a canary pod. Pin Kata to 4.3.1.
5. **Storage (SBX-H5).** List the existing StorageClasses first. Add a CSI class with raw block, LUKS, ReadWriteOncePod and expansion. Add an RWX file class only if SBX-S1a passes: Longhorn RWX, an NFS CSI driver, or Rook CephFS, chosen in SBX-S1b. The k3s default `local-path` provisioner gives neither raw block nor encryption. Raw block attach is proven on kata-qemu in the spike on arm64, and SBX-K2 repeats it on amd64 with the CSI driver.
6. **KEDA and network (SBX-H6).** Install KEDA and allow it to reach the controller's scaler Service. Confirm the CNI enforces NetworkPolicy. The shell path is gRPC, so no WebSocket timeouts are set.
7. **Platform objects (SBX-H7).** RBAC for the controller (StatefulSet, ScaledObject, PVC, TokenReview), a ResourceQuota and LimitRange for the sandbox namespace, a registry and pull secret for the sandbox image, and a pull-through registry mirror.
8. **Optional: SVM on the large AMD worker (SBX-H8).** Enable SVM in the firmware, load `kvm_amd`, read `dmesg` if it fails. This is off the critical path. It adds a bare-metal Kata node with 32 threads and no nested cost.
9. **Optional: the two small Intel workers (SBX-H9).** Label, taint and install Kata as extra bare-metal Kata nodes.
10. **Retire the box VMs (SBX-H10).** Reduce the count in `tofu/boxes` in steps, then remove the module. Check `tofu/boxes-template` and `tofu/enroll` for references first. Gated on the maintainer's decision.

### Build order on the sandbox node

Boxes are provisioned per User, dynamically, on the sandbox node. That controller (SBX-8) comes late. Before it, the plan runs one static box pod on the node, built from the spike's image (SBX-K1). The static pod proves the runtime, the start variant, Docker and the volumes on amd64 first, so the controller automates a pod that already works. SBX-K1 to SBX-K4 are the tasks.

## Consequences

- The commercial deploy needs a KVM node pool. A deploy without one cannot offer Claude logins. Claude logins are built without written approval from Anthropic (Route B). The owner requests approval once fleet reaches real commercial use. The paths the legal text clearly allows for commercial use stay API keys and cloud-provider credentials.
- The stored-token path ends. It is deprecated now and removed by SBX-14.
- Container memory limits inside a box are not enforced and `kubectl exec` is unavailable, until the spike's open items are closed on amd64.
- Fleet runs a second operator-facing runtime (Kata) and a reconciler in fleet-server. Kata releases carry VMM security fixes, so patch cadence becomes an operational duty.
- Each User's persistent home costs storage while the User has a box, even at zero pods.
- ADR-0020 and ADR-0031 need amendments in the same commit that builds the code. Each amended ADR gets its status line, and the README rows, rewritten at that time.

## Not decided here

- The answers to the legal questions in requirements.md. The legal text settles which terms apply and does not settle the design. The owner requests them once fleet reaches real commercial use (Route B), and no task waits on them.
- Volume key custody and shell mode. They are open decisions 2 and 3 in `.workmux/REPORT.md`.
- What runs the Jobs that sandboxes do not claim once the box VMs are gone, and the order of their removal.
- The box start variant, operator access to a guest, and memory enforcement inside a guest. They are open decisions 6 and 7 in the report.
- Whether Cloud Hypervisor passes on amd64 (SBX-K3).
- Whether Claude Code coordinates refresh across processes on one host. The concurrent-refresh spike records it and blocks no task (ADR-0095).

## Amendment 2026-11-22 (ADR-0105)

Route B holds on user hardware: unmodified `claude`, the user signs in, no server-side Claude token (ADR-0105).

## Amendment 2026-11-22 (ADR-0111)

Scale to zero is the `paused` state of ADR-0111, and Docker scratch is a persistent per-owner claim kept 24 hours after the pod goes. The earlier lines on ephemeral scratch and scale to zero describe superseded designs.

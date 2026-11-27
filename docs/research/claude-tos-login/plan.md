> Amended 2026-11-20: the unit is one Managed Box per User (ADR-0088) with one `CLAUDE_CONFIG_DIR` per login under `~/.claude-logins/<name>/`. KEDA, `fleet-sandbox`, SBX-12, SBX-13, SBX-S1a and SBX-S1b are dropped. Rows below that still say one sandbox per login, KEDA or replicas are superseded by ADR-0087 as amended.

# Plan: login sandboxes in per-user microVMs

Design: `docs/adr/0087-login-sandboxes-in-per-user-microvms.md`. Requirements: `requirements.md` in this directory. Each task fits one ralph loop: build, test, review, commit. Every task runs the repo verify before its commit.

## Gates

- **Legal (Route B, owner decision 2026-11-20).** The owner's route B decision replaces the former Gate L. No task waits on Anthropic. Invariants: the box runs the unmodified `claude` binary, the user completes the login themselves inside their own box, fleet never stores Claude tokens in its database or any server-side store, except the encrypted box backup that fleet-server can decrypt (ADR-0131, 2026-11-27), and the login lives on the box's persistent home, with that backup as the only other copy. Trigger for written approval: the owner contacts Anthropic sales once fleet reaches real commercial use, not before, with questions 1, 2, 3, 7 and 10 to 14 in requirements.md. ADR-0087 (Route B) records it.
- **Gate D (design).** The maintainer approves ADR-0087 before any code.
- **Gate R (box retirement).** The maintainer decides what runs the Jobs that sandboxes do not claim, before SBX-H10 removes the last box VM.
- Spike exception: SBX-S1a and SBX-S1b run scripted `claude -p` calls on a subscription login. That is the activity question 10 asks about. The maintainer approves each run and supplies a login of their own. No agent reads the credentials file. The run checks exit codes and file modification times only.

## Dependency graph

```
SBX-0 -> SBX-1 -> [Gate D] -> SBX-2 -> SBX-3 -> SBX-4 -> SBX-5 -> SBX-6b -> SBX-7
                                         \-> SBX-6a -> SBX-6c        SBX-3,4 -> SBX-8
SBX-0 -> SBX-S1a -> SBX-S1b (needs SBX-H4, SBX-H5) -> [pass] -> SBX-12 (needs SBX-3, SBX-4) -> SBX-13 (needs SBX-5)
SBX-H1 -> SBX-H2 -> SBX-H3 -> SBX-H4 -> SBX-H5, SBX-H6, SBX-H7
SBX-H4 -> SBX-K1 -> SBX-K2 -> SBX-K4 -> SBX-8 (the controller automates the static box)
SBX-K1 -> SBX-K3 (optional re-test of Cloud Hypervisor)
SBX-9 needs SBX-5, SBX-8, SBX-K1, SBX-K2, SBX-H5, SBX-H6, SBX-H7
SBX-5, SBX-7 -> SBX-10        SBX-3 -> SBX-11 -> [SBX-9 pass] -> SBX-14
SBX-5, SBX-6b -> SBX-15 -> SBX-17   SBX-3 -> SBX-16 (out of scope)
SBX-9, Gate R -> SBX-H10      SBX-H8 and SBX-H9 are optional and block nothing
```

The K tasks need no gate: they run the spike's image with a stub `claude` and a stub fleetd, handle no login and call no Anthropic service. They start as soon as SBX-H4 is done.

Parallel waves after the gates: SBX-2; then SBX-3, SBX-6a; then SBX-4, SBX-6a; then SBX-5, SBX-8, SBX-12. The spike and the homelab tasks run beside all of them, and start before the gates.

## Task status

State on branch `box-setup` at 2026-11-21. "Wired" means a runtime path calls it. Homelab rows record this repo's view only.

| ID | Status |
|---|---|
| SBX-0 | Folded into ADR-0087; no findings file in this directory |
| SBX-1 | Done: ADR-0087 amended, README row, glossary terms |
| SBX-S1a, SBX-S1b | Dropped with the lease design (header note) |
| SBX-H1 to SBX-H9 | Homelab repo, not tracked here |
| SBX-H10 | Waits for SBX-9 and Gate R |
| SBX-K1 to SBX-K4 | Static box manifests in `deploy/sandbox/`; spike results not recorded in this repo |
| SBX-2 | Partly built: `ClaudeLogin` kind, `MAX_LOGINS_PER_USER`, `LoginName`; `MAX_SANDBOXES_PER_USER` and `MAX_REPLICAS_PER_LOGIN` dropped |
| SBX-3 | Partly built: resident `claude_login` credential and claim routing (ADR-0094, ADR-0095); `FLEET_STORED_CLAUDE_TOKEN` and the `PutCredential` refusal not built |
| SBX-4 | Built and wired (ADR-0089) |
| SBX-5 | Built and wired in managed mode (ADR-0089, ADR-0095) |
| SBX-6a | Built, gated off (ADR-0090) |
| SBX-6b | Built, gated off (ADR-0090, ADR-0096) |
| SBX-6c | Dropped 2026-11-20 |
| SBX-7 | Replaced by the login registry (ADR-0094, built, not wired) and the wizard |
| SBX-8 | Superseded by ADR-0088; reconciler built and wired |
| SBX-9, SBX-10, SBX-11, SBX-14 | Not built |
| SBX-12, SBX-13 | Dropped with the lease design (header note) |
| SBX-15 | Built and wired; login step gated off with the shell |
| SBX-16 | Out of scope |
| SBX-17 | Built, gated off |

## Spikes and research

| ID | Slice | Output | Dep |
|---|---|---|---|
| SBX-0 | One researcher per open item: Claude CLI headless login and the credentials path on the pinned version, whether refresh tokens are single use, how long an access token lives, `claude auth status` output and whether it refreshes, the CLI's error strings for an expired and a revoked login, kata-deploy on k3s with containerd 2.x, QEMU raw block attach through CSI on amd64, Kata `overhead` sizing, Firecracker support in Kata 4.x runtime-rs. | A findings file in this directory, every claim linked and quoted | none |
| SBX-1 | Fold SBX-0 and the legal reading into ADR-0087. Draft the amendments to ADR-0011, 0020, 0031, 0033, 0040, 0043, 0044, 0069 and 0086 as Proposed notes. Add `to-glossary` terms: Login sandbox, Resident credential, Sandbox Box, Terminal relay, Login lease. Update `docs/plan.md` decision 5 (KEDA seam unparked) and the ADR README row. | Docs only | 0 |
| SBX-S1a | Shared-login refresh spike on plain containers, no Kata. Criteria below. | A results file in this directory, with the pass or fail verdict per probe | 0 |
| SBX-S1b | The same probes on Kata pods on the sandbox node, with each RWX candidate. Picks the RWX backend. | Results file, the chosen backend or the fallback verdict | S1a pass, H4, H5 |

### SBX-S1a pass and fail criteria

Setup: one container image with the pinned `claude`. One container holds the lease and two are readers. The shared login directory is a volume mounted read-write in the holder and read-only in the readers. The maintainer logs in once in the holder. The lease is a stand-in file or a local service with the semantics of ADR-0087 (TTL 60 seconds, renew every 20, fencing counter). Each probe has a positive control and fails when its precondition is absent.

| Probe | Action | Pass |
|---|---|---|
| P1 premise control | Two containers run on two copies of the same login with no coordination. Both run a job every 5 minutes for 2.5 access-token lifetimes. The lifetime is measured here. | Recorded, either result. If at least one container gets an authentication error, refresh tokens are single use and the lease is needed. If none fails, the lease tasks SBX-12 and SBX-13 are dropped as unnecessary. |
| P2 reader copy | A reader runs on a derived copy with the refresh token removed, mounted read-only. | A job succeeds while the access token is valid. After expiry the job ends with an authentication error, the process neither hangs nor crashes, and the file's modification time is unchanged. |
| P3 shared run | The holder and two readers each run a job every 5 minutes for the longer of 8 hours and 2.5 access-token lifetimes. Readers re-read the shared file every 5 seconds. | Zero unrecoverable authentication errors. `claude auth status` exits 0 on all three at the end. At least 2 refreshes happened, and every change of the file's modification time came from the holder. |
| P4 holder loss | SIGKILL the holder during a run. | A reader takes the lease and refreshes within 120 seconds. At most one Job fails. No relogin. |
| P5 refresh trigger | Near expiry, run `claude auth status` alone on an idle holder, then a minimal request. | Recorded: which one extends the login. Sets the idle refresher rule in SBX-13. |

Verdict: S1a passes when P2, P3 and P4 pass. Any failure in P2, P3 or P4, or a P3 run that needs a relogin, fails the spike. A failure sets `MAX_REPLICAS_PER_LOGIN = 1`, drops SBX-12 and SBX-13, and leaves the one-pod design as the only one.

### SBX-S1b pass and fail criteria

Repeat P3 and P4 on Kata pods with a candidate RWX volume (Longhorn RWX, an NFS CSI driver, Rook CephFS, one at a time). Add two probes:

| Probe | Action | Pass |
|---|---|---|
| P6 visibility | The holder writes a marker file on the RWX volume. | Every reader sees it within 10 seconds. |
| P7 scale-down | Scale the StatefulSet from 3 to 1 while the holder runs Jobs. | The holder is never the removed pod. The remaining pod keeps the lease. |

S1b passes for a backend when P3, P4, P6 and P7 pass on it. The first passing backend in the order Longhorn RWX, NFS CSI, Rook CephFS is chosen. If none passes, the verdict is the fallback.

## Homelab and tofu

H1 lands in this repo under `tofu/`. H3 to H9 land in the homelab repo as separate PRs. The Fleet lane records each result in `docs/research/claude-tos-login/homelab.md`. The sandbox node is a VM inside Proxmox, not the Proxmox host.

| ID | Slice | Dep |
|---|---|---|
| SBX-H1 | New module `tofu/k3s-sandbox-node`: the VM through the `bpg/proxmox` provider with the same fnox-fed variables as `tofu/boxes`, CPU type `host`, disk on `ssd-thin`, ballooning off, variables `vcpus` and `memory_mb` (start 8 vCPU and 16 GB, raise to 24 to 28 vCPU and 48 GB after the boxes go), outputs for the join. Avoid the `fast` pool, which is 87% full. | none |
| SBX-H2 | Nested virtualisation and guest kernel check: host `nested=1`, guest `svm` flag, `/dev/kvm` in the guest, guest kernel 6.8 or newer, `kata-runtime check`. Record the result. The spike ran on arm64 with one level of nesting, so this check is the first amd64 evidence. | H1 |
| SBX-H3 | Join the VM to k3s through the homelab ansible `install-k3s-worker.yml`, with `--node-label fleet.sandbox/kvm=true` and `--node-taint fleet.sandbox/dedicated=true:NoSchedule`. Add tolerations to the DaemonSets that must run there. | H2 |
| SBX-H4 | Install Kata on the node (kata-deploy, or the k3s containerd template in config version 3). Pin Kata to 4.3.1 and add `kata-qemu` with the node selector, tolerations and a first `overhead`. Add `kata-clh` only for SBX-K3. Run a canary pod. | H3 |
| SBX-H5 | List the StorageClasses. Add a CSI class with raw block, LUKS, ReadWriteOncePod and expansion. Add the RWX file class that SBX-S1b chooses, if S1a passed. | H4 |
| SBX-H6 | Dropped: no KEDA (ADR-0088). Confirm NetworkPolicy enforcement. Set WebSocket timeouts at the ingress. | H4 |
| SBX-H7 | Sandbox namespace: RBAC, ResourceQuota, LimitRange, registry pull secret, pull-through registry mirror. | H4 |
| SBX-H8 | Optional. Enable SVM in the firmware of the large AMD worker, `modprobe kvm_amd`, read `dmesg` if it fails, confirm `/dev/kvm`, then repeat H3 and H4 on it. | none |
| SBX-H9 | Optional. Label, taint and install Kata on the two small Intel workers. | H4 |
| SBX-H10 | Retire the dev agent box VMs. Reduce the count in `tofu/boxes` in steps once the sandbox path runs a Job end to end (SBX-9 passed), raise the node size, then remove the module. Check `tofu/boxes-template` and `tofu/enroll` for references first. | SBX-9, Gate R |

## Early box on the sandbox node

These tasks put one static box pod on the sandbox node with the spike's image before any per-user provisioning. The spike lives on the unmerged branch `ralph/kata-spike` under `spikes/kata/`: `image/` (Dockerfile, systemd units, supervisor entrypoint, `daemon.json`, stubs, `box-selftest.sh`) and `manifests/` (`runtimeclasses.yaml`, `box-systemd.yaml`, `box-supervisor.yaml`, `t4-blk.yaml`, `t4-mem.yaml`). K1 brings those files onto this branch's successor, or builds from them with `git show`, and the choice is the implementer's. The spike's image targets arm64 and K1 rebuilds it for amd64. K tasks use a static pod. SBX-8 later creates the same pod per User.

| ID | Slice | Dep |
|---|---|---|
| SBX-K1 | One static box pod on the sandbox node, `runtimeClassName: kata-qemu`, 2 vCPU, systemd as PID 1 (spike variant A), the spike's image rebuilt for amd64. Pass: the pod is `Running` within the 900 s start bound; `docker info` shows overlay2 and `docker run hello-world` works; `box-selftest.sh` passes; a `docker build` with a `RUN` step passes; 20 consecutive pod starts record the count of vsock timeouts and the time to ready; SIGTERM on pod deletion reaches the guest's main service; the variant B supervisor is run the same way for comparison. Record `dockerd` ready time and the cgroup errors. | H4 |
| SBX-K2 | Storage on the same pod. Pass: a block PV from the CSI class of SBX-H5 attaches as `/var/lib/docker` and survives a pod replacement; the memory emptyDir variant runs 50 builds clean at 2 vCPU; the login-volume path holds SQLite WAL; `/var/lib/docker` on virtio-fs is refused as expected (control). | K1, H5 |
| SBX-K3 | Optional: re-test Cloud Hypervisor on amd64. Add `kata-clh`, run K1 and the block attach again. Pass for primary: block attach works and 20 consecutive starts are clean. Otherwise QEMU stays. | K1 |
| SBX-K4 | Decide the start variant and operator access from the K1 numbers: systemd or supervisor; a `fleetd` debug channel or another route in place of `kubectl exec`; whether the existing systemd launcher of ADR-0031 runs in the guest; whether cgroup delegation makes OOM limits work. Output: an update to ADR-0087 and the final image recipe SBX-9 builds. | K1, K2 |

## Fleet implementation

| ID | Slice | Files | Dep |
|---|---|---|---|
| SBX-2 | Core types and proto. `BoxName` gains the `sbx-<digits>` class. `CredentialKind::ClaudeLogin` with shape `resident`, in the Claude pool group. `MAX_SANDBOXES_PER_USER`, `MAX_REPLICAS_PER_LOGIN` (default 1) and `MAX_LOGINS_PER_USER` (5, enforced when a login is created) as shared constants. Additive proto fields and messages: `EnrollSandbox`, `Retire`, the terminal stream, the resident marker in the release reply. | `crates/fleet-core/src/` (box name, credential, pool), `crates/fleet-proto/proto/` | 1 |
| SBX-3 | Server schema and selection. Migration: nullable ciphertext with a CHECK tied to shape, `sandboxes` table, `box_kind`, `jobs.claude_source`. Resident branch in selection and in `GetJobCredentials`. Claim routing rule. `FLEET_STORED_CLAUDE_TOKEN` flag and the `PutCredential` refusal, marked temporary in its doc comment. | `crates/fleet-server/src/` (cred, store, jobs, config) | 2 |
| SBX-4 | `EnrolBox` on port 7073 (the projected token is validated locally against the cluster JWKS as ADR-0082 does, not by TokenReview; the pod UID must match the one the server recorded at create; 24 hour box token bound to the box's owner, older token revoked) and `Retire`. See ADR-0089. Amend the ADR-0069 caps. Sandbox tokens sit outside the 20-token cap. | `crates/fleet-server/src/auth/`, `service/` | 3 |
| SBX-5 | fleetd sandbox mode: config, enrollment loop, resident runner credential (link the login file into the per-job config dir, lock around refresh), `pod` launcher, no self-update, drain and `Retire`. | `crates/fleetd/src/` (config, runner, agent, app) | 2, 4 |
| SBX-6a | Terminal relay in the server: the stream RPC, a session table with a 60 second pairing expiry, caps (frame, rate, one session, 15 minute idle, 2 hour hard), no byte logging, a fake sandbox peer for tests. Hostile-input table first. | `crates/fleet-server/src/service/`, `web/` | 2 |
| SBX-6b | fleetd PTY service, login mode only, and the login completion check by exit result. | `crates/fleetd/src/` (new `pty.rs`) | 2, 5 |
| SBX-6c | Dropped 2026-11-20: no web terminal and no `/sandbox` page, the `fleet box setup` wizard is the login path (ADR-0087). Earlier text: web terminal and the `/sandbox` page. A `designer` spec comes first, an audit after. CSP, CSRF token, Origin check on the WebSocket. Boxes page filters out sandboxes (ADR-0071). Copy avoids the product name "Claude Code" and any use of Anthropic's name or logo that needs permission (Consumer Terms, section 13). | `crates/fleet-server/src/web/` | 6a |
| SBX-7 | Login flow state machine. The `claude_login` row on completion. Relogin on `auth_failed` and on the scheduled login-end check. Pool page rows and copy about the shared quota. | `crates/fleet-server/src/cred/`, `web/` | 3, 6a, 6b |
| SBX-8 | Superseded by ADR-0088: the reconciler lives in fleet-server (`crates/fleet-server/src/boxes/`), creates one bare Pod per User in `fleet-boxes` from `desired boxes`, and uses no KEDA, no StatefulSet and no ScaledObject. | new `crates/fleet-sandbox/` | 3, 4 |
| SBX-9 | Sandbox image and manifests, from the recipe of SBX-K4. Probe script for each directive on the real node: RuntimeClass, block attach (raw PVC to a kata-qemu guest through the CSI class), `docker info` and a NAT test in the guest, `selectPolicy: Disabled` against the 1 to 0 step. Cold-start measurement per stage, with the nested-guest overhead called out. `overhead` sizing, and the target set from the numbers. | `deploy/sandbox/`, a Dockerfile | 5, 8, H5, H6, H7 |
| SBX-10 | Extra usage signals: hook scrape of terminal usage, and the in-guest probe reporting numbers only. | `crates/fleetd/src/limit/` | 5, 7 |
| SBX-11 | Deprecation of the stored path. Notice in the web page and in the `PutCredential` reply. `fleet-server admin purge-claude-tokens` with owner notices. Docs-drift sweep: grep `docs/`, `docs/plan.md`, READMEs and crate docs for `claude_subscription_token` and the old wording. ADR status lines and README rows. | `crates/fleet-server/src/main.rs`, `docs/` | 3 |
| SBX-12 | Login lease in the server (only if S1a and S1b pass). Migration `login_lease` (login id, holder box name, fencing counter, expiry). RPC `LoginLease` for acquire, renew and release, under `FOR UPDATE` on the `claude_login` credential row. Lowest-ordinal preference. TTL and renewal interval are injected parameters. | `crates/fleet-server/src/` (store, service), `crates/fleet-proto/proto/` | S1b pass, 3, 4 |
| SBX-13 | fleetd refresher and reader roles (only if S1a and S1b pass). Lease loop, self-fencing at half the TTL, derived-copy writer on guest tmpfs polled every 5 seconds, stale-token state machine, `auth_failed` reported by the holder only, error classifier built from the SBX-0 strings, the idle refresher rule from P5, lease release in `preStop`. | `crates/fleetd/src/` (new `login_share.rs`, runner) | 5, 12 |
| SBX-14 | Final removal of the stored path. Delete `CredentialKind::ClaudeSubscriptionToken`, the `FLEET_STORED_CLAUDE_TOKEN` flag, the purge command and the notice code. Add a migration that drops the stored rows. Rewrite every ADR status line, `docs/adr/README.md` row and doc that names the kind. Runs one release after the flag defaults off, with the maintainer's approval. | `crates/`, `docs/` | 11, SBX-9 pass |
| SBX-15 | Built: `fleet box setup` wizard (`crates/fleet-cli/src/setup.rs`) with the in-box Claude login as one step, a Git and secrets pointer and a smoke Job. Needs the box shell, which is flag off. Replaces the earlier `fleet login claude`, which no longer exists as a command. Details below. | `crates/fleet-cli/src/`, `crates/fleet-server/src/` (login create check) | 2, 5, 6b |
| SBX-16 | Out of scope for Route B as a server-side `fleet setup-token`. The box-local variant is built (ADR-0115): `fleet box setup --token-env` or `--token-stdin`. Details below. | `crates/fleet-cli/src/`, `crates/fleet-server/src/cred/` | 3 |
| SBX-17 | Built, gated off (ADR-0096). `fleet exec`, a fuzzy picker over the User's box and its running jobs. Details below. | `crates/fleet-cli/src/` | 5, 6b, 15 |

## Wizard and exec tasks

SBX-15 is built and wired, and its login step needs the box shell. SBX-17 is built. Both are gated off with the shell: `FLEET_BOX_SHELL` defaults to off and the egress floor probe has not run. SBX-16 is out of scope.

### SBX-15: `fleet box setup` wizard

Dependencies: SBX-2 (`MAX_LOGINS_PER_USER`), SBX-5, SBX-6b. Uses the owner-only shell of ADR-0090. There is no standalone `fleet login claude` command.

- The wizard has one step that runs the Claude login in the User's box: the unmodified `claude` binary with `CLAUDE_CONFIG_DIR=~/.claude-logins/<name>`, through the owner-only shell. The User completes the login themselves.
- The token never leaves the box and never passes the server. The server sees session details only (ADR-0090). Route B invariants in ADR-0087 hold.
- Creating a login past `MAX_LOGINS_PER_USER` (5, ADR-0087) is refused with a fixed message at the time of creation, and the refusal names no client-supplied value.
- A login name is validated once at the boundary as a path-safe name before it forms a directory. Without a name the wizard uses a fixed default.
- The other wizard steps are the box (add and wait for `ready`), a pointer to `fleet repo add` and `fleet env`, and a smoke Job. A login name is asked for with the default `personal`; `--login <name>` skips the question.

### SBX-16: `fleet setup-token` (server-side store out of scope, box-local token built)

Dependencies: SBX-3 (the stored path and `FLEET_STORED_CLAUDE_TOKEN`). Builds on ADR-0087 (Migration) and ADR-0086.

- Route B does not include a command that stores a token in the credential pool, which invariant (c) bars. No acceptance work is planned for it.
- ADR-0115 adds the box-local variant: `fleet box setup --login <name>` with `--token-env <VAR>` or `--token-stdin` writes the token to `oauth-token` in the login directory in the box, and the server holds none.
- The existing stored-token path (`FLEET_STORED_CLAUDE_TOKEN`, ADR-0087 Migration) keeps its deprecation plan: notice (SBX-11), flag off, removal (SBX-14).
- If the command is ever built, the earlier note applies: it runs `claude setup-token` on the User's own machine, never prints or logs the token value, and SBX-14 removes it with the stored path.

### SBX-17: `fleet exec`

Dependencies: SBX-5, SBX-6b, SBX-15. Uses the owner-only shell of ADR-0090.

- The command shows a fuzzy picker over the User's box and the box's running jobs, and opens the owner-only shell into the choice. A numbered list replaces the fuzzy picker where the terminal cannot run it (ADR-0096).
- The picker lists only the caller's own box and jobs. A job or box of another User never appears.
- Inferred, not part of the design: the picked entry is validated once at the boundary, and an entry that vanishes between listing and connecting gives a fixed error message.

## Test notes per task

- SBX-3, SBX-4: `#[sqlx::test]` with Postgres 17. Selection tests keep the authority row lock. A test per branch of the claim routing rule.
- SBX-6a: a hostile-input table (oversize frame, partial frame, wrong session id, expired pairing, second session, idle and hard limits). A test that no byte is written to a log or table.
- SBX-5, SBX-8, SBX-12, SBX-13: real time with a 5 second wait and a 500 ms not-yet check, per the repo's timing rule. No paused time around sqlx or sockets. The lease TTL is an injected parameter and tests use a shrunk value.
- SBX-12: two acquirers race for one lease, an expired lease is taken, a renew with a stale fencing counter is refused and the lease row is unchanged, a release hands over without waiting for the TTL.
- SBX-13: the derived copy round-trips through the real `claude`, because the credentials file is another tool's format. A negative test per reader rule: a reader never writes the shared file, a reader never marks a login failed alone, a holder that cannot renew stops its `claude` processes.
- SBX-14: grep the whole tree for the old kind name and fix every hit.
- SBX-15 (the wizard login step): a test that the sixth login is refused and the fifth is accepted, and that a hostile login name (separator, dot segments, over-long, empty) is refused before any directory forms.
- SBX-16: out of scope, no test planned.
- SBX-17: a test that the picker lists only the caller's own box and jobs, and that a vanished entry gives the fixed error.
- SBX-K1 to SBX-K4: scripts, no Rust. A probe needs a positive control and fails when its precondition is absent, for example a start-count probe that fails when the pod is not on the sandbox node. Every pod start gets the 900 s bound and one retry count recorded. A repeat run, not a single one, backs each pass, because the spike's start flake showed single runs mislead. The memory limit probe starts a container that allocates past its limit and asserts whether the kernel kills it.
- SBX-9, SBX-K1 to SBX-K4 and both spikes are the only tasks that need the homelab. Their probes run through `mise` tasks, and no secret value is read.

# Plan: login sandboxes in per-user microVMs

Design: `docs/adr/0087-login-sandboxes-in-per-user-microvms.md`. Requirements: `requirements.md` in this directory. Each task fits one ralph loop: build, test, review, commit. Every task runs the repo verify before its commit.

## Gates

- **Gate L (legal).** Questions 1, 2, 3 and 7 in requirements.md go to Anthropic sales. Tasks SBX-2 onward wait for the answer. SBX-0, SBX-1 and the homelab tasks SBX-H1 to SBX-H4 carry no legal risk and start now.
- **Gate D (design).** The user approves ADR-0087 before any code.

## Dependency graph

```
SBX-0 -> SBX-1 -> [Gate D, Gate L] -> SBX-2 -> SBX-3 -> SBX-4 -> SBX-5 -> SBX-6b -> SBX-7
                                         \-> SBX-6a -> SBX-6c        SBX-3,4 -> SBX-8
SBX-H1 -> SBX-H2 -> SBX-H3 -> SBX-H4 -> SBX-9 (needs SBX-5, SBX-8, SBX-H5, SBX-H6, SBX-H7)
SBX-5, SBX-7 -> SBX-10        SBX-3 -> SBX-11
```

Parallel waves after the gates: SBX-2; then SBX-3, SBX-6a; then SBX-4, SBX-6a; then SBX-5, SBX-8. The homelab tasks run beside all of them.

## Spikes and research

| ID | Slice | Output | Dep |
|---|---|---|---|
| SBX-0 | One researcher per open item: Claude CLI headless login and the credentials path on the pinned version, whether refresh tokens are single use, `claude auth status` output, kata-deploy on k3s with containerd 2.x, Cloud Hypervisor raw block attach through CSI, Kata `overhead` sizing, Firecracker support in Kata 4.x runtime-rs. | A findings file in this directory, every claim linked and quoted | none |
| SBX-1 | Fold SBX-0 findings into ADR-0087. Draft the amendments to ADR-0011, 0020, 0031, 0033, 0040, 0043, 0044, 0069 and 0086 as Proposed notes. Add `to-glossary` terms: Login sandbox, Resident credential, Sandbox Box, Terminal relay. Update `docs/plan.md` decision 5 (KEDA seam unparked) and the ADR README row. | Docs only | 0 |

## Homelab (the homelab repo, a separate PR)

Each task there lands in the homelab repo, not in Fleet. The Fleet lane records the result in `docs/research/claude-tos-login/homelab.md`.

| ID | Slice | Dep |
|---|---|---|
| SBX-H1 | Enable SVM in the BIOS of the large AMD worker, `modprobe kvm_amd`, read `dmesg` for the real error if it fails, confirm `/dev/kvm`. Record the host kernel version and `kata-runtime check` on every KVM node. | none |
| SBX-H2 | Install Kata on the KVM nodes through kata-deploy, or by hand in the k3s containerd template (config version 3) if kata-deploy does not support k3s. One node first, then the rest. | H1 |
| SBX-H3 | Label and taint KVM nodes. Add the arch selector that excludes the Pi nodes. | H1 |
| SBX-H4 | Add the `kata-clh` RuntimeClass (and `kata-qemu` for any node under kernel 6.8) with scheduling and a first `overhead`. Run a canary pod. | H2, H3 |
| SBX-H5 | List the StorageClasses. Add a CSI class with raw block, LUKS, ReadWriteOncePod and expansion. | H4 |
| SBX-H6 | Install KEDA. Confirm NetworkPolicy enforcement. Set WebSocket timeouts at the ingress. | H4 |
| SBX-H7 | Sandbox namespace: RBAC, ResourceQuota, LimitRange, registry pull secret, pull-through registry mirror. | H4 |

## Fleet implementation

| ID | Slice | Files | Dep |
|---|---|---|---|
| SBX-2 | Core types and proto. `BoxName` gains the `sbx-<digits>` class. `CredentialKind::ClaudeLogin` with shape `resident`, in the Claude pool group. `MAX_SANDBOXES_PER_USER` as one shared constant. Additive proto fields and messages: `EnrollSandbox`, `Retire`, the terminal stream, the resident marker in the release reply. | `crates/fleet-core/src/` (box name, credential, pool), `crates/fleet-proto/proto/` | 1, Gate L |
| SBX-3 | Server schema and selection. Migration: nullable ciphertext with a CHECK tied to shape, `sandboxes` table, `box_kind`, `jobs.claude_source`. Resident branch in selection and in `GetJobCredentials`. Claim routing rule. `FLEET_STORED_CLAUDE_TOKEN` flag and the `PutCredential` refusal. | `crates/fleet-server/src/` (cred, store, jobs, config) | 2 |
| SBX-4 | `EnrollSandbox` (TokenReview of the projected token, 24 hour box token bound to User and name, older token revoked) and `Retire`. Amend the ADR-0069 caps. Sandbox tokens sit outside the 20-token cap. | `crates/fleet-server/src/auth/`, `service/` | 3 |
| SBX-5 | fleetd sandbox mode: config, enrollment loop, resident runner credential (link the login file into the per-job config dir, lock around refresh), `pod` launcher, no self-update, drain and `Retire`. | `crates/fleetd/src/` (config, runner, agent, app) | 2, 4 |
| SBX-6a | Terminal relay in the server: the stream RPC, a session table with a 60 second pairing expiry, caps (frame, rate, one session, 15 minute idle, 2 hour hard), no byte logging, a fake sandbox peer for tests. Hostile-input table first. | `crates/fleet-server/src/service/`, `web/` | 2 |
| SBX-6b | fleetd PTY service, login mode only, and the login completion check by exit result. | `crates/fleetd/src/` (new `pty.rs`) | 2, 5 |
| SBX-6c | Web terminal and the `/sandbox` page. A `designer` spec comes first, an audit after. CSP, CSRF token, Origin check on the WebSocket. Boxes page filters out sandboxes (ADR-0071). Copy avoids the product name "Claude Code". | `crates/fleet-server/src/web/` | 6a |
| SBX-7 | Login flow state machine. The `claude_login` row on completion. Relogin on `auth_failed` and on the scheduled login-end check. Pool page rows and copy about the shared quota. | `crates/fleet-server/src/cred/`, `web/` | 3, 6a, 6b |
| SBX-8 | Controller crate `fleet-sandbox`: kube-rs reconcile of the StatefulSet, the two PVCs and the ScaledObject per login. KEDA external scaler over gRPC with `IsActive` from the server's `desired(login)`. Per-User cap enforced at login creation. | new `crates/fleet-sandbox/` | 3, 4 |
| SBX-9 | Sandbox image and manifests. Probe script for each directive on the real node: RuntimeClass, block attach (raw PVC to a Cloud Hypervisor guest), `docker info` and a NAT test in the guest, `selectPolicy: Disabled` against the 1 to 0 step. Cold-start measurement per stage, `overhead` sizing, and the target set from the numbers. | `deploy/sandbox/`, a Dockerfile | 5, 8, H5, H6, H7 |
| SBX-10 | Extra usage signals: hook scrape of terminal usage, and the in-guest probe reporting numbers only. | `crates/fleetd/src/limit/` | 5, 7 |
| SBX-11 | `fleet-server admin purge-claude-tokens` with owner notices. Docs-drift sweep: grep `docs/`, `docs/plan.md`, READMEs and crate docs for `claude_subscription_token` and the old wording. ADR status lines and README rows. | `crates/fleet-server/src/main.rs`, `docs/` | 3 |

## Test notes per task

- SBX-3, SBX-4: `#[sqlx::test]` with Postgres 17. Selection tests keep the authority row lock. A test per branch of the claim routing rule.
- SBX-6a: a hostile-input table (oversize frame, partial frame, wrong session id, expired pairing, second session, idle and hard limits). A test that no byte is written to a log or table.
- SBX-5, SBX-8: real time with a 5 second wait and a 500 ms not-yet check, per the repo's timing rule. No paused time around sqlx or sockets.
- SBX-9 is the only task that needs the homelab. Its probes run through `mise` tasks, and no secret value is read.

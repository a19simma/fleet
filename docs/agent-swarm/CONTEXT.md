# Agent Swarm Domain Context

## Bounded Context

Remote Proxmox VMs that run Claude Code jobs, so a 20 minute job survives laptop sleep. The laptop drives the VMs over ssh on the LAN and collects results from git remotes.

---

## Terms

### Box
An agent VM on `pve`. Named `box-N`, VM ID `200+N`. Boxes use DHCP and are reached by LAN address or a name the laptop resolves (ADR-0073). Boxes 1 and 2 are full clones of the Template and Boxes 3 and up are linked clones (`thin_from` in `tofu/boxes/main.tf`). "Agent" and "runner" are not used: Box is the canonical term. "Worker" means the Claude Code process on a Box, not the Box (ADR-0007, ADR-0008).

### Template
VM 199. A cloud-init Debian 13 image with software and credentials baked in, converted to a Proxmox template. Boxes clone it. The `tofu/boxes-template` root creates it as the Build VM and `scripts/template-build.nu` converts it (ADR-0001, ADR-0005).

### Bake
Install software and credentials into the Template before conversion, so a Box needs no install at boot. A change means a rebuild (ADR-0005).

### Build VM
VM 199 while it is a normal started VM, at the static `192.168.1.89`, before `qm template 199` converts it.

### First-boot unit
`swarm-firstboot`, a systemd unit that runs once per clone. It does a best-effort dotfiles pull and writes the marker `/var/lib/swarm/firstboot.done` (ADR-0008, ADR-0073).

### SWARM_BOX
Environment variable set to `1` on a Box. It lets a worker push its own `swarm/` branch (ADR-0007).

### Pool
The Proxmox pool `agent-boxes`. Holds every Box. Tokens scope to it (ADR-0003).

### Job
One turn-based `claude -p --output-format json` run. `stream-json` is a later option for live progress. It runs as a pueue task on a Box, in its own git worktree under `~/jobs`.

### Session
The Claude Code conversation a Job belongs to. A later turn resumes the Session on the same Box.

### Result branch
The git branch a Job pushes its work to. Results leave the Box only through git remotes.

### Drain
Confirm pueue is idle and no commits are unpushed on a Box before removing it. Manual (ADR-0004).

### Fleet
All Boxes as seen by `fleet` (ADR-0009).

### Fleet CLI
`fleet`, laptop side, a Rust binary sharing the proto crate with the Fleet server. Reads the Fleet server for the list, preview and watch, and attaches over ssh (ADR-0009, ADR-0015).

### fleetd
The daemon on every Box that queues events and forwards them to the Fleet server (ADR-0011).

### Fleet server
The hosted service holding fleet state in Postgres, spoken to over gRPC and reached over a VPN at a plain-config address (ADR-0013, ADR-0014).

### Event
One record with an envelope and payload, delivered at least once (ADR-0012).

### Picker
fzf wrapper over `sesh list` and `fleet list` (ADR-0009).

### Interactive session
A tmux window on a Box. Not a Job (ADR-0009).

### Box line
A picker line whose first field is `box-N` (ADR-0009).

### box_count
The OpenTofu variable in `tofu/boxes` that sets the number of Boxes. Default 1, maximum 10.

---

## Constraints

- One Proxmox host, `pve`, shared with paas: Talos VMs 171-173 and builder 180.
- VM IDs 199-209 belong to the swarm. `192.168.1.89` is static and belongs to the Template. Boxes have no fixed IP range: they take DHCP leases, so the router pool needs room (ADR-0002).
- Boxes use the `fast` datastore and a 40 GiB disk.
- Default `box_count` is 1.
- Scale-down is manual and graceful (ADR-0004).
- Results go to git remotes. State in `~/jobs` is lost with the VM.
- Remote Control (Anthropic) is rejected.
- The guest agent is not installed. Boxes run with `agent.enabled = false`, Proxmox shows no Box IP, and Boxes are found by LAN address or name (ADR-0010, ADR-0073).
- No OpenBao.
- Software and secrets are baked into the Template. No cloud-init snippets, no provider ssh (ADR-0005).
- Credentials rotate by rebuilding the Template and re-creating Boxes. Reminders: Claude token at 11 months, GitHub PAT at 80 days (ADR-0006).
- Secrets never go in git or Tofu state.
- Pass no `--bare` to Claude Code, and keep its version pinned (ADR-0006).
- Workers run as user `agent` with the user's full global Claude config (ADR-0008).
- A worker pushes only a `swarm/` branch, and only when `SWARM_BOX=1`. The guard is a GitHub ruleset, not the rule (ADR-0007).

## State Layout

Two OpenTofu roots, each with local gitignored state.

| Root | Owns | Status |
|---|---|---|
| `tofu/boxes-template` | Debian image download, Build VM 199 | planned |
| `tofu/boxes` | Boxes 200-209 | written, not yet applied |

The Pool `agent-boxes`, the roles and the tokens are created by hand with `pveum`, not by tofu.

The Build VM becomes the Template through `scripts/template-build.nu`, outside OpenTofu. The template root ignores changes to `started` and `template`.

See ADR-0001.

## Credentials

Plain files, mode 600, in `~/.config/agent-swarm/`. Same pattern as paas's `~/.config/paas/proxmox-token`. The first two files hold Proxmox API tokens. The rest are baked into the Template.

| File | Proxmox API token ID | Used by |
|---|---|---|
| `boxes-token` | `swarm@pve!boxes` | `tofu/boxes` |
| `template-token` | `swarm-tpl@pve!template` | `tofu/boxes-template` |

| File | Credential | Baked into |
|---|---|---|
| `claude-token` | Claude Code token from `claude setup-token` | `/etc/swarm/secrets.env` |
| `github-token` | GitHub fine-grained PAT | `gh` credential store |
| `fleet-token` | Shared bearer token for fleetd to the Fleet server (ADR-0014, proposed) | `FLEET_TOKEN` in `/etc/swarm/secrets.env` |

See ADR-0003 and ADR-0006.

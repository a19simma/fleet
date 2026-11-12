# Pool-scoped Proxmox tokens

The swarm shares `pve` with paas. A leaked or misused swarm token must not reach the Talos VMs.

## Decision

Two users, two tokens, both with `privsep 0`.

- **`swarm@pve`**, token `swarm@pve!boxes`, role `SwarmBoxes`. Granted on `/pool/agent-boxes`, `/storage/fast`, `/storage/local` and `/sdn/zones/localnetwork`. Used by `tofu/boxes`.
- **`swarm-tpl@pve`**, token `swarm-tpl@pve!template`, role `SwarmTemplate`. Granted on `/`, because the image download needs node-level `Sys.Audit` and `Sys.Modify`. Used only by `tofu/boxes-template`.
- Boxes live in Pool `agent-boxes`.
- The pre-existing paas user `tofu@pve` holds `TofuVM` on `/`. The swarm does not use it.

Verified: the boxes token gets 403 on Talos VM 171.

Untested until Phase 0: whether `SwarmBoxes` holds every privilege a full clone needs.

- **Template token use is unchanged.** `swarm-tpl@pve!template` still runs only `tofu/boxes-template`. The build script's ssh to `pve` and its `qm template 199` call use root ssh to `pve`, not a Proxmox API token (ADR-0001).
- **Outside Proxmox.** The swarm GitHub PAT and the GitHub ruleset that guards the default branch live on GitHub. These tokens and rules do not scope through Proxmox (ADR-0006, ADR-0007).

## Consequences

- The day-to-day token cannot touch paas VMs.
- The Template token is broad. It stays in a mode 600 file and runs only the rarely applied root.
- A missing clone privilege shows as a 403 during the first Box apply. Fix it by adding the privilege to the role.

## Considered and rejected

- **Reuse `tofu@pve`.** Gives the swarm write access to the Talos VMs.
- **One token for both roots.** Puts node-level rights on the frequent path.

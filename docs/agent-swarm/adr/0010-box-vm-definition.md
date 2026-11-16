# Box VM definition

Status: Superseded in part by [ADR 0073](../../adr/0073-remove-tailscale.md): the Tailscale peer name check and "found by Tailscale name". "Full clone" is wrong for Boxes 3 and up, which are linked clones (`thin_from = 3` in `tofu/boxes/main.tf`).

A Box is a full clone of Template 199. The bpg provider keeps some Template settings and resets others to schema defaults. A Box must not inherit the Template's static address or hostname, and must not wait for a guest agent that is not installed.

## Decision

For `tofu/boxes`:

- **Address.** `ip_config` is `dhcp`. The Template carries `192.168.1.89` and a clone inherits it.
- **Hostname.** Set from `name = "box-<n>"`. bpg 0.116.0 has no hostname attribute in `initialization`. Proxmox cloud-init deriving the hostname from the VM name is unverified: Phase 0 checks `hostname` and the Tailscale peer name.
- **Agent.** `agent.enabled = false`, stated explicitly. A clone inherits the Template's setting, and the provider can wait up to 15 minutes for the agent.
- **Restated in full.** Disk (`scsi0`, `fast`, 40 GiB, `discard`, `ssd`), cpu, memory and network. Undeclared clone attributes reset to schema defaults, for example the disk datastore to `local-lvm`.
- **Lifecycle.** `started` true, `on_boot` false, `stop_on_destroy` true. A pve reboot leaves Boxes stopped. Destroy stops without a graceful shutdown, and ADR-0004 puts the drain with the operator.
- **User.** `user_account` is not set, so the Template's `agent` user and key carry over. `ignore_changes` covers `initialization[0].user_account`. This is an inference, unverified: Phase 0 logs in as `agent`.
- **Keys.** `for_each` over a set of strings: `toset([for i in range(var.box_count) : tostring(i + 1)])`. `tonumber(each.key)` gives the VM ID and the MAC. This corrects the wording "set of ints" in ADR-0002. Removal order is unchanged.
- **Token.** The `swarm:boxes` task reads only `~/.config/agent-swarm/boxes-token`, so an exported paas token cannot replace it (ADR-0003).

## Consequences

- Boxes are found by Tailscale name, not by IP in Proxmox.
- A change to the Template's cpu, memory or disk needs a matching edit in `locals`.
- A Template rebuild does not change running Boxes.
- The exact privileges the pool token needs after clone are unverified. Expect a 403 on the first apply and add the privilege to the role.

## Considered and rejected

- **Install qemu-guest-agent in the Template.**
- **`on_boot = true`.**
- **Static IPs.** Superseded by ADR-0002.

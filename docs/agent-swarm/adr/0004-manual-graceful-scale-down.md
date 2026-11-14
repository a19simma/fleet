# Manual graceful scale-down

Status: Superseded in part by [ADR 0073](../../adr/0073-remove-tailscale.md): the Tailscale ephemeral keys.

Removing a Box deletes its disk. A running Job or an unpushed commit dies with it.

## Decision

Scaling is a manual `box_count` edit plus an apply. No wrapper for now.

- **Drain first.** Before lowering `box_count`, wait for pueue to go idle on the highest-numbered Boxes with `ssh box-N pueue wait`. Confirm each Result branch is pushed to its git remote.
- **Ephemeral keys.** The first-boot unit joins Tailscale once per clone with an ephemeral, preauthorized, tagged key (ADR-0005), so removed nodes expire on their own. To verify in Phase 0.
- **Name suffix.** A stale ephemeral node with the same name can make a re-created Box register as `<name>-1`. Check the peer list after an apply and delete the stale node in the admin console if the suffix appears.
- **State loss.** Anything in `~/jobs` is lost with the VM. Git remotes hold the results.

## Consequences

- The operator carries the drain check. A skipped check loses work.
- No tooling to maintain until the queue arrives.
- The highest `n` goes first (ADR-0002), so the Boxes to drain are predictable.

## Considered and rejected

- **Wrapper with an automatic drain check.** Revisit when the queue arrives and several Jobs compete for Boxes.

# Fleet visibility and picker

Status: Superseded in part by [ADR 0070](../../adr/0070-remove-tailscale.md): the Tailscale peer listing and the tailnet-only picker.

Jobs run on Boxes the laptop cannot see into. The laptop already has sesh as its session picker. The user wants one list of local sessions and Boxes, with a preview of what a Box is doing, without forking sesh and without Remote Control (rejected in CONTEXT.md).

## Decision

A laptop command `fleet` polls Boxes over ssh. A picker wrapper feeds fzf with `sesh list` plus `fleet list`. workmux runs on each Box inside tmux.

- **Box side.** workmux (pinned) joins `box/mise.toml` and is baked into the Template (ADR-0005). The tmux config is stowed from the dotfiles repo (ADR-0008). Pueue stays the Job runner. Jobs are headless pueue tasks and are not tmux panes. tmux holds interactive sessions only.
- **Polling.** `fleet` lists peers with `tailscale status --json | jq`, keeping `HostName` starting `box-`, `Online` true and tag `tag:agent-box`. For each Box one ssh command prints `tmux ls` (or `workmux status --json`) and `pueue status --json`. Boxes are polled in parallel with a short connect timeout. A Box that does not answer shows as unreachable.
- **Picker, option B.** The wrapper `fleet pick` feeds fzf with `sesh list` lines, then `fleet list` lines. It is bound in tmux where the sesh picker is bound.
- **List.** `fleet list` prints one line per Box, per tmux session (`box-N/<session>`) and per pueue task (`box-N#<id>`).
- **Preview.** fzf runs `fleet preview {}`. A session line shows `ssh box-N tmux capture-pane -p -t <session>`. A task line shows the pueue task log. Other lines go to sesh's own preview if sesh has one (unverified), else eza or tmux capture-pane.
- **Connect.** A session line runs `ssh -t box-N tmux new -A -s <session>`. A task line runs `ssh -t box-N pueue follow <id>`. A Box line opens the default session. Any other line runs `sesh connect`.

## Phase 0 checks

1. Whether the installed sesh (2.30.1) has a preview subcommand.
2. Nested tmux prefix: the Box tmux needs a prefix different from the laptop's. Proposed: set it with `if-shell` on `/etc/swarm/box.env`.
3. workmux hooks on the Box: the baked `~/.claude/settings.json` has workmux hooks. workmux must be on the Box PATH, and the hooks must not fail a `claude -p` Job.
4. The `workmux status --json` fields. The schema is unverified.
5. Whether Tailscale ssh and the ACL accept `agent` from the laptop. Unverified.

## Consequences

- No sesh fork and no generated `sesh.toml`.
- One ssh round trip per Box per refresh, plus one per preview cursor move. Use ssh ControlMaster on the laptop.
- The picker shows Boxes only while the laptop is on the tailnet.
- A Box line is as fresh as the last poll.
- Local tmux sessions must not be named `box-N...`.
- workmux joins the Template, so a new version means a rebuild (ADR-0005).
- tmux formats can change, so parse `--json` where it exists.

## Considered and rejected

- **Generated `sesh.toml`.** Stale between runs, and the preview still runs locally.
- **Fork sesh.**
- **Wait for upstream sesh issue 235 (Custom Sources).** Open.
- **workmux remote sandbox, issue 330.** Open, no maintainer reply, and not a picker.
- **Remote Control.** Rejected in CONTEXT.md.
- **tmux-hosted Jobs.** They would change the Job definition and complicate `pueue wait` (ADR-0004).

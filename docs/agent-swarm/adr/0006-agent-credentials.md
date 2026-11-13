# Agent credentials

Status: Superseded in part by [ADR 0070](../../adr/0070-remove-tailscale.md): the Tailscale credential row and section.

A Box runs Claude Code unattended, joins Tailscale and pushes branches. Each needs a credential that the template carries (ADR-0005).

## Decision

Three credentials, each with a fixed form, scope and expiry. The sources are mode 600 files in `~/.config/agent-swarm/` on the laptop.

| Credential | Form | Scope | Expiry | Source file | On the Box |
|---|---|---|---|---|---|
| Claude Code | `claude setup-token` token | inference only | 1 year | `claude-token` | `CLAUDE_CODE_OAUTH_TOKEN` in `/etc/swarm/secrets.env`, 0640 `root:agent` |
| Tailscale | OAuth client secret | `auth_keys`, tag `tag:agent-box` | check in the Tailscale admin console | `tailscale-key` | `/etc/swarm/tailscale-key`, 0600 |
| GitHub | fine-grained PAT | Contents write, Pull requests write, Actions read, swarm repos only | 90 days | `github-token` | `gh auth login --with-token --insecure-storage` plus `gh auth setup-git` |

- **Tailscale.** The first-boot unit runs `tailscale up --auth-key='<secret>?ephemeral=true&preauthorized=true' --advertise-tags=tag:agent-box`. `tailscale up` accepts the client secret as the auth key; the exchange itself is per Tailscale docs.
- **GitHub.** No `GH_TOKEN` is exported. `gh` stores the token and acts as the git credential helper.
- **Reminders.** Calendar entries: Claude token at 11 months, GitHub PAT at 80 days.
- **Rotation.** Rebuild the template and re-create the Boxes (ADR-0005).
- **`--bare`.** The Claude token covers inference only. Claude Code ignores it under `--bare`, and the docs say `--bare` will become the default for `-p`. Pin the Claude Code version, 2.1.289, from the mise pin in `configs/mise/global.toml`, and pass no `--bare`.
- **Terms.** The Consumer Terms position on unattended use of a subscription token is a grey area. The user accepted it.

## Consequences

- A leaked Box leaks all three credentials. The Tailscale tag limits what the node reaches, the PAT limits repos, the Claude token limits to inference.
- An expired token fails Jobs with an auth error. The reminders are the only warning.
- A Claude Code upgrade is a deliberate change: bump the pin and rebuild. Phase 0 item: check `-p` still reads the token after an upgrade.

## Considered and rejected

- **GitHub App broker.** A service mints short-lived installation tokens per Job. It removes the 90 day PAT but adds a service to run. Revisit when the queue arrives.

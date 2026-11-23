# Remove the agent-credential pool from the server

Status: Proposed 2026-11-23. Supersedes ADR-0086. Amends ADR-0043, ADR-0044, ADR-0087, ADR-0095 and ADR-0105. Keeps the limit path of ADR-0116.

## Context

ADR-0086 let a User store several agent Credentials of one kind and made the server pick one per Job attempt. ADR-0094 and ADR-0115 moved agent logins onto the box. A login lives in the box login directory, and fleetd is the credential proxy. The server holds no Claude token. Two agent paths now exist and the pool is the one the owner does not want.

## Decision

- **No agent Credential on the server.** The kinds `anthropic_api_key`, `claude_subscription_token`, `codex_api_key`, `kimi_membership_key` and `kimi_platform_key` are removed from `CredentialKind`. The kinds `github_pat`, `github_app` and `forgejo_pat` stay, with ADR-0058 minting and ADR-0068 host binding unchanged. The `claude_login` row stays as the login registry of ADR-0094.
- **Selection is gone.** The pool, its authority row lock, `pick_agents`, `lock_pool`, `credentials.priority`, `credentials.last_picked_at` and the `job_credential_pick` table are removed. `GetJobCredentials` releases the forge Credential for the Job repo host and nothing else.
- **No-login refusal.** A Job with no `claude_login` is refused at release with the fixed text in `PRECONDITION_NO_AGENT`: `job has no claude login: the server holds no agent credential`. The text carries no client input. fleetd maps it to `ERR_NO_AGENT`.
- **Codex and Kimi runners are removed.** They drew their key from the pool and have no other source. A Job whose agent is `codex` or `kimi` is refused by fleetd with the same fixed text. A later ADR can restore them on a box-local credential.
- **Limit path stays.** The login backoff of ADR-0116 keeps `ReportJob.limits`, error class `credential_limit`, `jobs.credential_requeues`, `credentials.limited_until` and the `LOGIN_BACKOFF_BASE` and `REQUEUE` constants. The tables `credential_limits` and `credential_limit_events` are removed, since only the pool read them. The fleet-core module `pool` is renamed `limit` and keeps the observation bounds and the `Window`, `LimitStatus`, `LimitSource` and `LimitReason` enums.
- **Surfaces.** The `FleetCredentialPools` service and its messages are removed from the proto. Removed field numbers and names are reserved. `PutCredentialRequest` and `CredentialInfo` lose `label` and `priority`. The `fleet credential pools`, `enable` and agent-kind `add` and `rm` commands, the `--no-login` flag, and the web pool page are removed.
- **Migration.** Migration `0072` drops the three pool tables and the two credential columns, and deletes every `credentials` row whose kind is not a forge kind or `claude_login`. Earlier migrations stay as they are.

## Consequences

- A User who stored a subscription token or API key loses it on deploy and runs Jobs through a box login. Fleet is closed pre-alpha with throwaway data, so the migration has no export step.
- A Job whose agent is `codex` or `kimi` cannot run until a box-local path exists.
- Inferred, not part of the design: before this ADR a `codex` or `kimi` Job that carried a Claude login skipped the agent credential check. It now takes the refusal.
- ADR-0086 stays as the record of the pool design. Its status line points here.

## Not built

- A box-local credential for Codex and Kimi.

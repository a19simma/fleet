# Credential pools and limit state

Status: Superseded by ADR-0118 (2026-11-23). Was: Proposed 2026-11-18. Selection built and wired on the `GetJobCredentials` release path. Limit ingest and the `credential_limit` requeue built and wired through `ReportJob`. fleetd Claude stdout parser built and wired; Anthropic, OpenAI and Kimi parsers built, not wired. `FleetCredentialPools` RPCs, `fleet credential` pool commands and the web pool page built and wired. Web "Limit state unavailable" fallback not built. Amends ADR-0033, ADR-0040, ADR-0043 and ADR-0044. Builds on ADR-0021, ADR-0035 and ADR-0069.

A User stores one Credential per kind and host today (`UNIQUE (user_id, kind, host)`, migration 0045). A User with two Claude subscriptions cannot use the second one when the first hits its five-hour or weekly limit, and the Job fails. The same holds for two Anthropic API keys, two OpenAI keys or two Kimi keys. This ADR lets a User hold several agent Credentials of one kind, records what each provider says about its limits, and picks a usable Credential per Job attempt.

## Decision

### Pool

- A Pool is the set of live (not tombstoned) agent Credentials of one User and one kind. It has no row of its own beyond the authority row below. The unique key below also holds `host`, but an agent kind always stores the default host `github.com`, so every member of one Pool shares it.
- Agent kinds get pools: `anthropic_api_key`, `claude_subscription_token`, `codex_api_key`, `kimi_membership_key`, `kimi_platform_key`, and any later agent kind. Forge kinds (`github_pat`, `github_app`, `forgejo_pat`) keep one Credential per host. ADR-0068 host binding and ADR-0058 minting are unchanged.
- Each Credential gets a User-chosen `label` (1 to 64 bytes of printable ASCII with no space at either end, unique per User, kind and host) and a `priority` (smallint, lower first, default 100). The label is the handle in the CLI and the web page. The fingerprint stays the identity shown next to it.
- Inferred, not part of the design: an absent label means `default`. `fleet credential put` sends none, and the web form sends none for an empty field. An empty label on the wire is refused as invalid. Removing a Credential deletes its row, so its label can be added again. Only a Credential with mint history in `github_app_mint` is tombstoned (ADR-0058): its row stays in the unique key, and a put of it is refused with `tombstoned`.
- The unique constraint becomes `UNIQUE (user_id, kind, host, label)`. `PutCredential` with an existing label replaces that Credential, as today; a new label adds one. A per-kind cap of 8 live Credentials (`MAX_POOL_SIZE`, one constant shared by server and CLI) bounds the pool.

### Authority row

- New table `credential_pools (user_id, kind, PRIMARY KEY (user_id, kind))`. Selection and every limit-state write take `FOR UPDATE` on this row first, then read the member rows. Two claims for one User and kind serialise on it, so two attempts never both see the last unit of headroom on one Credential as free.
- Adding or removing a member takes the same lock.

### Service

- `FleetCredentialPools` carries `ListCredentialPools` and `EnableCredential`. It sits in the Client scope and stays out of the Box scope, as ADR-0042 records. `PutCredential` carries `label` and `priority`; `DeleteCredential` removes a member.
- The CLI has `fleet credential add <kind> --label <label> [--priority <n>]` (value on stdin), `fleet credential pools`, `fleet credential enable <kind> <label>` and `fleet credential rm <kind> <label>`. There is no `fleet credential limits` command; `pools` shows the limit state.
- The web page follows `docs/design/credential-pools.md`.

### Limit state

New table `credential_limits`, one row per Credential and window:

| Column | Meaning |
|---|---|
| `credential_id` | The member. |
| `window` | Closed set: `five_hour`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`, `requests`, `tokens`, `input_tokens`, `output_tokens`, `primary`, `secondary`, `balance`, `unknown`. |
| `status` | `ok`, `warning`, `exhausted`, `disabled`. |
| `remaining`, `limit` | Optional non-negative integers, as the provider reports them. |
| `utilization` | Optional, 0 to 10000 basis points. |
| `reset_at` | Optional instant. |
| `observed_at` | When fleetd saw the signal (fleetd clock, clamped to server receive time and to at most 24 hours, `MAX_OBSERVED_AGE`, before it). |
| `source` | `header`, `cli_event`, `error_body`, `probe`, `manual`. |
| `reason` | Closed set: `rate_limited`, `usage_limit`, `spend_limit`, `insufficient_quota`, `auth_failed`, `cooldown`, `none`. Never provider text. |

- A newer observation for one Credential and window replaces the older one only when its `observed_at` is later.
- `disabled` means the Credential needs a human: billing, spend cap with no reset, quota at zero balance, or 401 or 403 auth failure. It ends only through `fleet credential enable` or a replace, which write `source = manual`.
- `exhausted` with a `reset_at` ends at `reset_at`. `exhausted` with no known reset gets `reset_at = server receive time + COOLDOWN` (15 minutes, doubling per consecutive hit, capped at 6 hours) and `reason = cooldown`. A lagging Box clock cannot store a past reset.
- A server-side `credential_limit_events` table, insert-only like `credential_use`, keeps each observation for audit and for the page history. Retention follows job retention: the table trigger refuses every UPDATE and TRUNCATE, and refuses a DELETE unless the row's `job_id` is set and names no row in `jobs`. Events of an existing job and events with no job stay. The retention sweep deletes the events of deleted jobs in bounded batches after it prunes job telemetry. Nothing in production deletes jobs today: retention prunes job telemetry and summaries, never `jobs` rows. Until job deletion exists the sweep deletes no limit event, and every event is kept.

### Selection

At `GetJobCredentials` the server picks one agent Credential for the Job, inside the release transaction.

Inferred, not part of the design: the Job's agent fixes the kinds it needs as one group of alternatives (claude: `anthropic_api_key` and `claude_subscription_token`; kimi: `kimi_membership_key` and `kimi_platform_key`; codex: `codex_api_key`). The server tries the group kinds that hold a live, unexpired member in the order `claude_subscription_token`, `anthropic_api_key`, `kimi_membership_key`, `kimi_platform_key`, `codex_api_key`, runs the steps below per kind, and stops at the first kind with a usable member. It locks every group kind's authority row in ascending wire-name order. Stickiness is per group, and the attempt keeps at most one agent pick per group.

1. Lock the authority row `FOR UPDATE`.
2. Sticky: when this Job already has a `job_credential_pick` row for this kind and that Credential is usable, return it. Refresh calls and repeat fetches in one attempt get the same Credential.
3. Usable means: not tombstoned, not expired, no window `disabled`, and every `exhausted` window has `reset_at <= now`.
4. Order the usable set by `priority`, then by highest headroom (lowest max utilization across windows, unknown counts as 0), then by oldest `last_picked_at`, then by id.
5. Write `job_credential_pick (job_id, attempt, kind, credential_id)` and `last_picked_at`.
6. When no group kind has a usable member, return `FAILED_PRECONDITION` with the fixed message `no usable credential` and the earliest `reset_at` across the pool in a typed detail field. The claim path does not see this case, see Requeue.

`now` comes from an injected `Clock` trait in fleet-server. Tests drive it; production reads `SystemTime`.

### Signals from fleetd

fleetd parses provider signals and reports them; it never reports a raw header or CLI line.

- New `ReportJobRequest.limits` (repeated `CredentialLimitObservation`): `kind`, `window`, `status`, `remaining`, `limit`, `utilization_bp`, `reset_at_ms`, `observed_at_ms`, `source`, `reason`. No credential id: the server resolves it from the Job's `job_credential_pick` row for that attempt and kind. A Box cannot write limit state for a Credential it was not given.
- The server validates each field at the boundary into a `LimitObservation` type with private fields and a fallible constructor, caps the list at 32 entries per report, and refuses `reset_at` more than 35 days after receive time.
- Sources per runner, fixed as parsers in fleetd:
  - Claude subscription: stream-json `rate_limit_event` objects and the final `result` with `api_error_status: 429`. Built and wired: fleetd feeds each agent stdout line to `limit::claude`. Inferred, not part of the design: fleetd cuts a `resetsAt` to the window's own length after the observation (5 hours for `five_hour`, `overage` and a missing type, 7 days for the `seven_day` windows), so a forged line cannot hold a Credential past its window; the event shape is unverified against Anthropic documentation and against the pinned Claude Code version.
  - Claude subscription fallback: the documented CLI text "You've hit your ... limit" maps to `exhausted`, `reason = usage_limit`, no reset, so the cooldown applies.
  - Built, not wired: `limit::anthropic`, `limit::openai` and `limit::kimi` below. Inferred, not part of the design: the fleetd model proxy is a `CONNECT` tunnel that carries TLS end to end, so fleetd never sees these responses in clear, and no runtime path calls these parsers.
  - Anthropic API key: `anthropic-ratelimit-*` headers seen by the fleetd model proxy (ADR-0037 P2), and `retry-after` on 429. `enforced_spend_limit_reached` maps to `disabled`, `spend_limit`.
  - OpenAI and Codex: `x-ratelimit-*` (Go duration resets) and `x-codex-*` headers through the proxy; 429 `insufficient_quota` maps to `disabled`; `usage_limit_reached` maps to `exhausted` with its reset. Unverified: the `x-ratelimit-*` names rest on one recorded response in `openai/openai-dotnet`, because the OpenAI rate limit guide was unreachable on 2026-11-19.
  - Kimi: 429 `rate_limit_reached_error` maps to `exhausted`, `reason = rate_limited`, with no reset, since Kimi sends none; the server applies the cooldown above. `exceeded_current_quota_error` maps to `disabled`. Unverified: the Moonshot error table was unreachable on 2026-11-19, so both codes are unchecked.
- 529 and 5xx overload responses are not Credential failures and produce no observation.
- Every parser is bounded and fails closed: it reads at most 256 bytes per header value and 64 KiB per JSON line, accepts ASCII digits, RFC 3339 or Go duration grammar only, rejects CR, LF, NUL, non-ASCII, signs, exponents and overflow, and drops the observation on any parse failure. A dropped observation never marks a Credential.

### Limit hit during a Job

- When fleetd sees a blocking observation for the agent Credential and the agent run then ends failed (a non-zero exit or a signal), it reports the terminal state `FAILED` with error class `credential_limit` and the observations in the same `ReportJob`. An agent exit of 0 stays `SUCCEEDED` and still reports its observations, so limit state updates and no requeue happens. A timeout keeps its own error. Inferred, not part of the design: a blocking observation is `exhausted`, or `disabled` with any reason but `auth_failed`; a 401 or 403 is still reported as `disabled`, `auth_failed`, but the run fails without the class, since a replay of the same Credential fails the same way. A max-turns or budget result fails with its own error and no class, because the agent stopped on its own cap. Within one attempt a non-blocking observation never replaces a blocking one in the same window.
- The server writes the limit state, then in the same transaction requeues the Job. Inferred, not part of the design: when the picked Credential is still usable after that write, because the report carried no blocking observation for it, the server first records `exhausted` with no reset for it (window `unknown`, source `cli_event`, the cooldown above), so the requeue cannot pick it again at once. The requeue sets state back to `QUEUED`, `attempt + 1`, `not_before` set to the earliest usable time across the pool (now, when another member is usable). Claim skips Jobs whose `not_before` is in the future.
- A Job gets at most `MAX_CREDENTIAL_REQUEUES` (3) such requeues. Past that it stays `FAILED` with the fixed error `credential limits exhausted`.
- Inferred, not part of the design: a Job whose earliest usable time lies more than `MAX_EXHAUSTED_WAIT` (24 hours) ahead stays `FAILED` with `no usable credential`.
- When every member is `disabled`, the Job fails at once; no requeue waits on a human.
- The requeued attempt starts from a fresh workspace and a fresh agent session. Inferred, not part of the design: resuming the agent session across Credentials is possible for Claude Code but is left out of this ADR.

### Secrets

Sealing, key custody and release stay as ADR-0040 and ADR-0033 fix them. Labels, limit rows and events hold no secret. Logs and `Status` messages carry the Credential id and label at most, never the value, a header or a provider body. The redactor already masks released values.

### Migration

Migration 0057:

1. Add `label text NOT NULL DEFAULT 'default'`, `priority smallint NOT NULL DEFAULT 100`, `last_picked_at timestamptz`.
2. Swap `credentials_user_kind_host_key` for `UNIQUE (user_id, kind, host, label)`. Every existing row keeps its id, ciphertext, key id and audit history; each becomes the sole member, labelled `default`, of its pool.
3. Create `credential_pools` with one row per distinct live `(user_id, kind)` of agent kinds, and the limit, event and pick tables.
4. Add `jobs.not_before timestamptz` and `jobs.credential_requeues smallint NOT NULL DEFAULT 0`.

No row is rewritten or dropped. The tombstone and mint-history triggers from migration 0033 still apply.

## Consequences

- Two Claude subscriptions give one User twice the five-hour headroom, and a limit hit costs one restarted attempt instead of a failed Job.
- A requeued attempt repeats work the first attempt did. Long Jobs pay the most.
- Limit state is only as fresh as the last Job that used the Credential. An idle Credential shows its last observation and its age.
- One more lock per release. Contention is per User and kind, so it stays local.
- The Box can report false limit state for a Credential it was given, and push the User to another member or a cooldown. It cannot read or touch other members. Accepted: the per-Box token (ADR-0069) already trusts the Box with the value itself.

## Considered and rejected

- **Server-side usage probes.** The Claude OAuth usage endpoint is rate limited and refuses setup tokens; Kimi and Codex probes are undocumented. Kept as `source = probe` for a later Kimi balance probe only.
- **Round robin with no state.** It keeps sending Jobs to an exhausted Credential until each fails once.
- **fleetd picks the Credential.** The Box would receive every member's value. Release of exactly one per kind keeps ADR-0033 exposure unchanged.
- **Retry inside the same attempt with a new token.** The agent process holds the token in its environment; swapping it mid-run needs a restart anyway, and the attempt counter and lease are the existing restart unit.
- **Pools for forge kinds.** ADR-0068 binds one token per host, and forge rate limits are per identity, not a quota a second token of the same identity relieves.
- **`SKIP LOCKED` on member rows.** It lets two claims each pick a member without seeing the other's pick, so the headroom order breaks under load.

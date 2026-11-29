# Fetch tool and Box egress policy

Status: Proposed 2026-10-28. The fetch core (`fetch.rs`), the fetch event recorder and the fetch service on the job socket (`fetch_service.rs`) are built and wired: `jobs::job_services` registers `Fetch` and `EgressProxy` under the systemd launcher, so `fleetd fetch` works there and fails under the direct launcher, which creates no job socket (ADR-0036), and the runner registers each job's feed with the recorder while its agent runs. The job end hook forgets the fetch service's per-job counters, and migration `0016` is built. The `fleetd fetch` command, the default `fetch` skill and the Floor allow-set (`FLOOR_ALLOW`, `Bash(fleetd fetch *)`, merged into the generated `settings.json` allow list) are built. Amends ADR-0029, ADR-0031 and ADR-0034. Refers to ADR-0036 for the per-job unix socket and ADR-0037 for the credential broker. Amended by ADR-0067. Amended by 0068.

A Job needs to read web pages: documentation, issue threads, package pages. The Floor denies the built-in `WebFetch` (ADR-0034), and `curl` is denied by pattern. The built-in `WebSearch` stays allowed. This ADR fixes how a Job fetches a URL, which hosts it may reach, where the egress policy lives, and what gets recorded.

## Decision

### Form

- A skill tells the agent to call `fleetd fetch <url>` through Bash. The command talks to the daemon over the per-job unix socket of ADR-0036 and prints the result.
- Built-in `WebFetch` stays denied in the Floor. Built-in `WebSearch` stays allowed.
- Unverified: whether Claude Code discovers a skill under the systemd launcher, with `CLAUDE_CONFIG_DIR` inside the per-job directory (ADR-0031 lists the same gap for `.claude.json` and managed-settings hooks).

### Default policy: allow all public hosts

By explicit user decision, the first policy is `FetchPolicy::AllowAllPublicHosts`: any public host may be fetched.

This is an exfiltration path. An agent can put data in a URL path or query string and send it to any public host, and a host that logs requests receives it. Redaction (ADR-0014) covers exact secret values only, so a repo file, a prompt or any other Job data can leave this way. Even after ADR-0031 P2 ships, allow-all fetch and the server-side `WebSearch` remain exfiltration paths, because both reach the public internet on the agent's behalf.

Fetch still enforces these limits:

- Scheme and port: https on port 443 only. A URL with userinfo is refused.
- Addresses: private, loopback, link-local, carrier-grade NAT (the `100.64` block, range /10), unique local (ULA), multicast and other non-public addresses are refused. IPv4-mapped IPv6 addresses are unwrapped and checked as IPv4.
- DNS: the answer is rechecked, and so is every redirect hop.
- Dial: fetch connects only to an address that passed the check, with the name as SNI and as `Host`. A DNS rebind between the check and the connect cannot land on a private address.
- Caps: body size, decoded size (after content decoding), connect time, total time, redirect count, URL length (1024 bytes) and fetches per job. The values are set in the build task.

### Egress policy is Box-level only

- The egress policy is Box configuration. A Profile has no egress field in v1 and cannot add hosts or widen the policy.
- ADR-0034 gives a Profile a closed field list with `deny_unknown_fields`, and its Deferred list does not name egress. Unverified: a search of `docs/adr` found no ADR text that claims a Profile egress field, and nobody re-ran it after later ADRs. A Profile field would need an amendment to ADR-0034.

### Telemetry

- A new `EventKind::Fetch` and proto value `JOB_EVENT_KIND_FETCH = 6`. Migration `0016` widens the `job_event` kind CHECK, which held five values before this change.
- Fetch events count toward the 2000-event cap (ADR-0029). Summary figures do not change.
- An intent event is recorded before the fetch and an outcome event after it.
- Fail closed: if the intent event cannot be recorded, the fetch is refused with a fixed error. "Recorded" means the fleetd event feed accepted the event and has not truncated. It does not mean the server confirmed it.
- A failed outcome record adds `fetch_outcome` to the summary `missing` list.
- If the fetch is cut off after the intent (socket cancelled, lease lost, panic), the handler records a failed outcome with no status. If the feed refuses that record, `fetch_outcome` is added to `missing`, so every intent has an outcome or a mark.
- A cap slot is spent once the intent is recorded. A refusal before that point, including a failed intent record, spends none.
- Build order: the recorder first, then the fetch handler.

### Output

The agent receives the raw body when it is text-like and under the cap, labelled as untrusted data. A binary body is refused. Extraction and summarising are the job of a later service.

### Floor allow-set

ADR-0034 lets a Profile `allow` list replace the default allow list. A Profile with any allow rule would then lose the permission for `fleetd fetch` without notice. fleetd gains a fixed `FLOOR_ALLOW`, holding `Bash(fleetd fetch *)` and `Bash(fleetd broker *)`. A Profile allow list cannot drop it. No Floor deny covers either entry, so `covers()` cannot match it, and a test in `floor.rs` pins that. The rule for `fleetd broker` belongs to ADR-0037.

## Findings

- The agent unit sets `PrivateNetwork=yes` and ADR-0031 P2 is built (unverified: the proxy path was not re-probed under the real unit), so under the systemd launcher a Bash command such as `python3` reaches only the model API through the CONNECT proxy. Under the direct launcher the Job has the Box network and fetch is a logged, address-checked path that a determined agent can bypass.
- The Azure wireserver 168.63.129.16 is not in the `NON_PUBLIC_V4` block list in `netguard.rs`, so `fleetd fetch` would reach it: a known gap, open until the address joins the list.
- `egress_observe` (Box config, default false) is built. On, the CONNECT proxy logs each host it refuses against `egress_allow` once per process, up to a fixed cap, and still refuses. ADR-0049 and the deploy README use it to capture build-chain hosts.
- Unverified: a search of `docs/adr` found no Profile egress field in any ADR.

## Rollout

Deploy the server before any fleetd that emits `Fetch`. An older server rejects the whole telemetry report with `InvalidTelemetry` on kind 6.

## Radiant migration

A later standalone service, radiant (spec only, own repo), takes over search and fetch with real allowlists.

- `fleetd fetch` becomes a thin client. It sends the request to radiant under a per-job credential that fleetd mints and the agent never holds.
- `FetchPolicy::AllowAllPublicHosts` is replaced by a radiant backend variant.
- The Fetch event stays in fleetd as the local audit.
- The address checks of the netguard stay, for the P2 CONNECT proxy.
- At that time `WebSearch` joins the Floor deny set and `fleetd search` replaces it. That is an amendment to ADR-0034 then.

## Consequences

- Jobs can read the public web at once, with the exfiltration risk above accepted by decision.
- The fetch cap and the tunnel budgets are counted per attempt, not per job: fleetd clears the counters when each attempt ends, so a retried job can spend the cap again on every attempt. A cumulative per-job cap would need a server-side count.
- Every fetch leaves a local audit pair of events, and a Job that cannot record cannot fetch.
- A skill and a daemon subcommand join the Template. The migration, the proto value and the Floor constant change together.
- Moving to radiant changes the backend and leaves the command, the event and the Floor rule as they are.

## Considered and rejected

- **Re-enable `WebFetch` and route it through the proxy.** The built-in tool gives no hook for the per-fetch event and the address checks.
- **An egress field in Profiles.** A Profile is stored and shown widely (ADR-0034). A Profile that adds hosts widens the boundary per Job.
- **Server-confirmed recording before the fetch.** It adds a round trip and a dependency on the server for each fetch. The fleetd feed is the local audit.
- **An allowlist now.** The user chose allow-all for the first version. The allowlist arrives with radiant.

## Amendment (ADR-0029)

Adds `EventKind::Fetch` and migration `0016`, described above. The event kinds are then `tool`, `denial`, `api_retry`, `phase`, `stuck` and `fetch`. The summary `missing` list gains `fetch_outcome`.

## Amendment (ADR-0031)

Replaces the "per-bundle additions" wording in P2. See "Egress policy is Box-level only" above.

## Amendment (ADR-0034)

Replaces the Floor bullet "WebFetch: fetches go through the egress proxy (ADR-0031), not the tool": fetch goes through `fleetd fetch` on the per-job socket (ADR-0036). See "Floor allow-set" above for `FLOOR_ALLOW`.

## Amendment (ADR-0044)

A non-claude runner calls its own model API. Inferred, not part of the design: those hosts must be in the Box `egress_allow` for the P2 proxy to pass them. No Profile can add them.

The runner now narrows each job before its agent starts: `ConnectProxy::set_job_hosts` takes the runner's `model_hosts()` and keeps those inside the `egress_allow` ceiling, and the job end clears it. The narrowing is strict. `api.anthropic.com` is no longer always allowed, so a codex or kimi job reaches only its own model hosts and never the Anthropic host, even when the ceiling lists it. A job that was never narrowed keeps the whole ceiling plus `api.anthropic.com`.

## Amendment (ADR-0067)

ADR-0067 keeps the egress policy at Box level. The egress of an Environment Setup unit is a subset of `egress_allow`, and an Environment cannot widen it. The exfiltration note above covers agent-visible Environment secrets, and redaction of them stays exact-match.

See ADR-0067.

## Amendment (ADR-0068)

The per-job host list receives the Job's repository host from the server and admits it beyond the operator `egress_allow` ceiling, that host only. For an `allow_private` host the fetch address check admits the `approved_ips` for that Job only. A job end clears both. This is an exfiltration path to a User-chosen public host, of the same class as allow-all fetch above.

See ADR-0068.

## Amendment (ADR-0124, 2026-11-29)

The narrowing to the runner's model hosts gains one fixed addition: a job whose Profile carries the `rust` tool also gets `crates.io`, `index.crates.io` and `static.crates.io`, inside the ceiling. A Profile still has no egress field. See ADR-0124.

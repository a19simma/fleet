# Shared profile pull for Boxes and laptops

Status: Proposed 2026-11-15. Built: the fleetd runner and `fleet profile pull`, including `--from-batch`, call `fleet_core::profile::pull`, and the server serves `FleetJobs.GetJobPins`. Amends ADR-0023 and ADR-0035. Builds on ADR-0042, ADR-0052, ADR-0069, ADRs 0075 to 0078, ADR-0080 and ADR-0081.

fleetd fetches, verifies and lays down a Profile for each Job (ADR-0035). The `fleet` CLI now pulls Profiles into a Local profile store and applies them to a laptop Target (ADR-0075, ADR-0076). The user decided both must use the same pull path: one pull, verify and apply plan in `fleet-core`, called by the CLI and by fleetd. fleetd keeps its per-Job `CLAUDE_CONFIG_DIR` Target and the Floor.

## Decision

### One pull in fleet_core

`fleet_core` holds one pull function. It takes a source and an expected pin and returns a verified Profile or a fixed refusal. Steps, in order:

1. **Source trait.** A trait with one read: fetch the Profile bytes and the reply pin (name, version, hash). The CLI implements it over `GetProfile`, fleetd over `GetProfileBlob`. The pull code never sees a token, a channel or an RPC type.
2. **Bounded read.** The source reads at most `MAX_PROFILE_JSON_BYTES` plus one byte and refuses anything longer before parsing.
3. **Canonical bytes.** The pull parses the bytes into a Profile, re-encodes the canonical JSON and refuses unless it equals the received bytes.
4. **Hash.** The pull computes the Profile hash over the canonical bytes in the domain the content names (v1 to v4, ADR-0078).
5. **Pin.** The hash, name and version must equal the reply pin and, when the caller supplies one, the expected pin: the Job's `ProfileRef` on a Box, the Job's pin for `pull --from-batch` on a laptop.
6. **Validate.** The pull runs the shared validator and the strict path guard (`fleet_core::profile::local_path`, ADR-0077).
7. **Legacy snapshot item digests.** A Job submitted before the Catalog conversion (ADR-0078) carries a Catalog snapshot. The pull checks the item and byte caps, duplicate ids and each item's digest against its fields, as fleetd does today. This step exists only so fleetd still verifies those Jobs. The CLI pull refuses a reply that carries a snapshot.

Each cause has one fixed message, which echoes no blob, name, hash or path.

### Apply plan per Target kind

The pull hands the verified Profile to one apply plan builder in `fleet_core` (the Projection of ADR-0076). It takes a `TargetKind`:

| `TargetKind` | Caller | Root | After the plan |
|---|---|---|---|
| `User` | `fleet profile use` | the Claude Code user config dir (ADR-0075) | journaled switch, Drift check, trust gate (ADR-0077); no Floor |
| `JobBundle` | fleetd at Job setup | the Job's `CLAUDE_CONFIG_DIR` | layers composed (ADR-0080), then the Floor and Box ceilings last |

The pull carries the Profile only. fleetd composes the Platform and Box layers after the plan. The laptop applies layers only with `fleet profile use --with-layer [<box>]` (ADR-0080). The laptop never applies the Floor.

### CLI reads

- `fleet profile pull <name>[@<version>]` reads with the existing client-scope `FleetProfiles.GetProfile`. The server resolves the caller's own Profile first, then a shared one (ADR-0052). A private Profile of another User and an absent name both return `NOT_FOUND` with the fixed message `profile not found`, the shape of ADR-0042 and ADR-0052.
- No `ResolveProfile` read exists. Its Catalog part is void after ADR-0078 and a Profile holds its content inline, so `GetProfile` returns everything the pull needs.
- `fleet profile pull --from-batch <batch> (--job <job> | --profile <name>)` reads the Job's own pins through a new client-scope RPC, `FleetJobs.GetJobPins{job_id}`. It returns the Job's Profile name, version and hash and its Layer pins. It needs a User caller (API token or web session) and checks that the caller owns the Job (ADR-0042). The static client token is refused with `PERMISSION_DENIED` before it maps to the bootstrap user. Another User's Job, an admin who does not own the Job and a missing Job all return `NOT_FOUND` with the fixed message `job not found`. With `--profile`, the CLI reads the pins of every Job of the Batch, at most `MAX_BATCH_JOBS` (16), and takes the pin of the Jobs that name that Profile; Jobs that pin different versions or hashes under that name are a usage error (exit 2). The CLI then reads the pinned version with `GetProfile` and passes the Job's hash as the expected pin. A pinned version the caller can no longer read returns `NOT_FOUND`.

### fleetd reads

fleetd keeps `FleetWorker.GetProfileBlob`: worker scope, bound to the Box and the lease, and owner-checked for a per-Box token (ADR-0035, ADR-0069). Its source impl passes the Job's `ProfileRef` as the expected pin.

### Token separation

A per-Box token reaches only the Box scope (ADR-0069). It never calls `GetProfile` or `GetJobPins`. A client token never calls `GetProfileBlob`.

## Consequences

- A fix to verification lands once and covers both the Box and the laptop.
- The Box and the laptop refuse the same bytes with the same reasons.
- The legacy snapshot check stays in `fleet_core` until no stored Job carries a snapshot. Inferred, not part of the design: it is removed with the Catalog tables migration of ADR-0078.
- `GetJobPins` is one new client RPC to authorise, test and document.
- The CLI exits 5 for every content refusal of a pull and 4 for a local conflict (ADR-0075).

## Considered and rejected

- **A separate pull in fleet-cli.** Two verifiers drift, and the user asked for one path.
- **The CLI calls `GetProfileBlob`.** It is lease-bound worker scope; a laptop holds no lease and a client token would gain the Box scope (ADR-0023).
- **A `ResolveProfile` read.** Its only job was resolving Catalog Selections, which ADR-0078 removes.
- **`pull --from-batch` through `GetBatch`.** It returns whole Jobs, and the pin read needs an owner check scoped to one Job.
- **Floor on the laptop.** ADR-0077 rejects it: the Floor guards what fleetd does on a Box.

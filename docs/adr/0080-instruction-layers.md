# Instruction layers

Status: Proposed 2026-11-15. Built: the `FleetLayers` RPCs, Platform pins at submit and Box pins at claim, the Batch `--with-box-layer` mismatch flag, fleetd composition and `AGENTS.md` for Codex and Kimi, `fleet submit --no-platform-layer`, `fleet layer show` and `pull`, `fleet profile use --with-layer`, and the web Platform layer page, Box layer editor, Platform toggle and Job layer pins. Amends ADR-0044. Builds on ADR-0034, ADR-0035, ADR-0044, ADR-0069, ADRs 0075 to 0077 and ADR-0078. Ownership and visibility are in ADR-0081.

A Profile (ADR-0034) sets the instruction text a Job's agent reads. Two needs sit outside one User's Profile: guidance that makes every Box work better, and guidance specific to one Box. The user decided on three layers over the instruction files. Points marked "Architect recommendation, taken under the 2026-11-15 decision" were not answered by the user; the user told the agents to take the architect recommendation and record it.

## Decision

### Scope

An **Instruction layer** acts on instruction files only: `CLAUDE.md`, and `AGENTS.md` for runners other than claude (ADR-0044). A layer carries no skills, settings, permissions, context files or tools.

### Three layers

| Layer | Count | Mode | Owner (ADR-0081) |
|---|---|---|---|
| Platform layer | one global | none, always a base | admins |
| Profile | per Job, from the Profile pin | as today | the Profile owner |
| Box layer | one per (User, Box name) | `append` or `replace` | the User holding the Box's per-Box token |

Every layer is versioned and content-addressed: each version has a number and a `sha256` hash of its text.

### Order

The composed text is Platform, then Profile, then Box. The user decided this order.

- `append`: the Box layer text follows the Profile text.
- `replace`: the Box layer text takes the place of the Profile text. Architect recommendation, taken under the 2026-11-15 decision: `replace` acts on the Profile text only, so the Platform layer stays.
- The `@.claude/ctx/<path>` import lines fleetd appends for context files stay last in `CLAUDE.md`, after every layer. Architect recommendation, taken under the 2026-11-15 decision. `AGENTS.md` carries the context text inline in their place (Other runners).

The result is the **Composed instructions** of the Job. Today `profile_apply.rs` replaces the bundle `CLAUDE.md` with the Profile `claude_md` when present and appends one import line per context file; layers wrap that step.

### Platform opt-out

A User may turn the Platform layer off per Profile and per Job. The user allowed this and discouraged it: the CLI and the web UI show a warning, and the Job records `platform=off`. A Job with the layer off pins no Platform version. The CLI prints the warning only after the submit succeeds.

Built: every Job insert (submit, Batch, CI retry, judge) takes the Platform pin in the same statement, so no insert path skips it. A CI retry Job copies the pin and `platform=off` of the Job it retries. A judge Job pins no Platform layer and records `platform=off`. A replayed `SubmitJob` whose `platform=off` differs from the stored Job is refused. The web Profile toggle saves only while the Profile's latest version equals the version the page loaded, and answers 409 otherwise.

### Layer pins

A **Layer pin** is the version and hash of one layer recorded on a Job, next to the Profile pin. Architect recommendation, taken under the 2026-11-15 decision:

- The Platform pin is taken at submit.
- The Box pin is taken at claim, because the Box is known only then.
- A claim made with the shared static Box token (ADR-0069) pins no Box layer, because it names no owning User.

`FleetJobs.GetJobPins` (ADR-0079) returns the Layer pins to the Job owner only. fleetd composes from the pinned versions only, so a layer edit after the pin does not change a running or queued Job.

Built: the claim puts the stored pins on the Job (`Job.layer_pins`). fleetd checks each layer of the `GetJobLayers` reply against them: a version or hash mismatch, a missing pinned layer and a reply layer with no pin each fail the Job with a fixed reason. A server without `GetJobLayers` (`UNIMPLEMENTED`) counts as no layers only for a Job with no pins. fleetd refuses a judge Job that carries a Profile. Deploy the server before fleetd.

### Batches

Architect recommendation, taken under the 2026-11-15 decision: Batch Jobs (ADR-0034) skip the Box layer, so every Job of a Batch compares Profiles under the same instructions. A Batch submitted with `--with-box-layer` applies it; each Job then records its own Box hash, and a mismatch flag is set on a Job whose Box hash differs from the Batch reference. Built: the first claim of a Batch Job to take the Batch lock sets the reference on the Batch row (migration 0054), and a claim that pins no Box layer sets an empty reference. The flags do not depend on claim order.

### Other runners

Architect recommendation, taken under the 2026-11-15 decision: fleetd writes `AGENTS.md` for runners other than claude from the same Composed instructions. Built: fleetd writes it into the per-attempt `CODEX_HOME` and `KIMI_CODE_HOME` (`<jobs root>/.codex/<job id>.<attempt>` and `.kimi/<job id>.<attempt>`, `crates/fleetd/src/agent/codex.rs`, `crates/fleetd/src/agent/kimi.rs`), so a retry reads a fresh file. Codex and Kimi Code do not expand `@` import lines, so `AGENTS.md` carries the context text inline and holds no `@` line.

### Laptop

`fleet layer show` and `fleet layer pull` read the Platform layer and the caller's Box layers for inspection. The user decided that `fleet profile use` applies layers only with `--with-layer [<box>]`; the default applies the Profile alone, so a laptop config is not contaminated by Box guidance. Built: `--with-layer` reads only layers stored by `fleet layer pull`: the Platform layer under the local name `platform`, a Box layer under its Box name. The use report and the dry run print each applied layer's version, hash and text.

### Floor

The Floor stays in fleetd code (`floor.rs`). A layer is text and cannot change permissions, the deny set or the permission mode.

### Storage

Architect recommendation, taken under the 2026-11-15 decision: migration 0051 holds the layer tables and the Job pin columns (version, hash, `platform=off`, Batch mismatch flag). ADR-0078 reserved 0051 for this. Built: a layer text is capped at 65536 bytes (`MAX_LAYER_TEXT_BYTES`), and its hash is the sha256 of the UTF-8 text with no domain prefix.

## Consequences

- A Job's instructions are reproducible from its Profile pin and its Layer pins.
- An admin edit to the Platform layer reaches every new Job of every User that has not turned it off.
- A Box layer in `replace` mode can remove a Profile's guidance on that Box. A per-Box token claims only its owner's Jobs (ADR-0069) and the Box layer is keyed by that owner (ADR-0081), so the Job owner and the Box layer owner are the same User. The Profile owner can differ: a Job that runs another User's shared Profile gets the Job owner's Box layer.
- Inferred, not part of the design: composing at fleetd changes the bundle `CLAUDE.md` bytes, so tests that assert the applied `CLAUDE.md` gain layer cases.

## Considered and rejected

- Admin and user layer tiers with an effective-set hash: replaced by the user's three-layer model.
- A marked-section mode inside `CLAUDE.md`: the user chose `append` or `replace` only.
- Layers that carry permissions: the Floor stays in code.

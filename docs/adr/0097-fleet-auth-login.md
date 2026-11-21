# `fleet auth login` browser sign-in

Status: Proposed 2026-11-20, nothing built. Builds on ADR-0042. This is the fleet auth login task of the Phase 2 plan. The design points below the first section are open.

## Context

The CLI has `fleet auth status` and no sign-in command. A User today signs in on the web UI with a passkey, creates an API token, and configures the CLI with it (ADR-0042). That step comes first in the journey `docs/journeys/boxes/setup-and-run-job.md`, and a Phase 2 User who has just self-served a box meets it before anything else. The owner decided on 2026-11-20 (Q2) to add a browser sign-in in the style of `gh auth login`, in Phase 2, before the journey test.

## Decision

- `fleet auth login` signs the CLI in through the User's browser and stores a per-user API token in the CLI configuration, with no copy and paste of a token.
- The sign-in uses the existing passkey login of ADR-0042. The CLI holds no password and the server adds no password path.
- The change gets its own security review pass before it lands, because it mints a credential.

## Open design points

Each point below is open. None is part of the design yet.

- Inferred, not part of the design: the flow is a device flow. The CLI asks the server for a device code and a user code, prints a verification URL and the user code, and polls until the User approves in the browser.
- Inferred, not part of the design: the alternative is a loopback redirect to a port on the User's machine. It fails in an SSH session and in a container with no browser.
- Inferred, not part of the design: the approval page lives in the existing web UI behind the session cookie and the CSRF token of ADR-0042.
- Inferred, not part of the design: the minted token is an ordinary API token with a name that marks its origin, listed and revocable on `/account`.
- Inferred, not part of the design: limits on the polling rate, the lifetime of the device code and the number of open codes per User, each set as a named constant and tested with a shrunk value.
- Inferred, not part of the design: the user code is single use and refused after expiry or approval.
- Inferred, not part of the design: where the CLI stores the token and with what file mode.

## Alternatives rejected

- Keep the manual path: create a token in the UI and paste it. The owner chose to remove that step.
- A password prompt in the CLI. Passkeys are the only login of ADR-0042.

## Consequences

- The journey step 1 uses `fleet auth login`. The manual token path stays as a fallback.
- A new endpoint set and a new approval page raise the review-security bar: phishing of the user code, polling abuse and token minting under an unattended session.

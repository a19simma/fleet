# Requirements: Claude login that fits Anthropic's terms

This is an analysis of published documents. It is not legal advice. Every grey area below is an open question for Anthropic or a lawyer.

Research date: 2026-11-20. Sources are labelled by kind. The Consumer Terms, Commercial Terms and Usage Policy pages could not be fetched (the research proxy refused them), so no clause text from them is quoted. All quotes come from Claude Code's official docs.

## What the terms say

The user's claim is verified in part. The restriction is in Anthropic's official Claude Code docs. It is not confirmed in the legal text.

- Official docs, [Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use): "Anthropic does not permit third-party developers to offer Claude.ai login into their own applications, or to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users. Moreover, developers may not collect, store, or intermediate Claude.ai credentials or session tokens — sign-in to a Claude account must complete through Anthropic's own flow."
- Official docs, [Agent SDK overview](https://code.claude.com/docs/en/agent-sdk/overview): "Unless previously approved, Anthropic does not allow third party developers to offer claude.ai login or rate limits for their products, including agents built on the Claude Agent SDK."
- Official docs, same legal page, hosting: "Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription, including where a platform hosts Claude Code as described under *Can customers offer Claude Code in their products?* above."
- Conditions for hosting: "The Claude Code binary must not be modified. Claude Code must be installed and run as published by Anthropic, and customers may not remove, disable, or restrict any authentication method built into it". And: "Customers may not pay for, resell, or intermediate Claude usage on their end users' behalf. Each end user must authenticate with their own Anthropic API key, Claude subscription plan credentials, or 3P inference provider credential".
- Own keys: "This does not restrict how customers provision and manage their own API keys or third-party inference provider credentials — for example, configuring an API key in a development environment, secrets manager, or machine image for use by the customer's own authorized users — provided the resulting usage is billed to the key owner under their agreement with Anthropic (or the applicable provider) and is not resold or intermediated as described above."
- Limits: "Advertised usage limits for Pro, Max, and Ultra plans assume ordinary, individual usage of Claude Code and the Agent SDK."
- Enforcement: "Anthropic reserves the right to take measures to enforce these restrictions and may do so without prior notice."
- The only published route to an exception: "For questions about permitted authentication methods for your use case, please contact sales."
- Branding, official docs, Agent SDK overview: "Claude Code" or "Claude Code Agent" is not permitted as a product name.

What `setup-token` is, official docs, [Authentication](https://code.claude.com/docs/en/authentication#generate-a-long-lived-token): "For CI pipelines, scripts, or other environments where interactive browser login isn't available, generate a one-year OAuth token with `claude setup-token`". "This token authenticates with your Claude subscription". No Anthropic page links `setup-token` to the restriction. Reading it as covered is an inference: it is an OAuth token for a Claude.ai subscription, and Fleet would collect and store it.

Press leads, not evidence: reports of a February 2026 docs clarification and an April 2026 block of subscription use in third-party tools, and of a later partial reversal through an Agent SDK credit. A Help Center article is reported to say users "can still use the Claude Agent SDK, claude -p, and third-party apps with your subscription limits". None of these pages was read. The legal page is the stronger official text.

## Credential models

| Model | Verdict | Basis |
|---|---|---|
| Subscription OAuth, user logs in inside a sandbox Fleet hosts, unmodified `claude`, token stays in the sandbox | Unclear, leaning allowed | The hosting carve-out allows a user signing in to the unmodified binary on a platform that hosts it. Open: whether the terminal relay and the persistent volume count as "intermediate" or "store". |
| `setup-token` collected and stored by Fleet (today's `claude_subscription_token`) | Forbidden for a commercial service | "collect, store, or intermediate Claude.ai credentials or session tokens". Fine for a user's own self-hosted use. |
| `setup-token` the user keeps and sets inside their own sandbox | Unclear | The docs intend it for the user's own CI. A user typing it into a Fleet-hosted terminal puts the token through the relay. |
| API key the user supplies, stored by Fleet | Allowed | Own-key carve-out, billed to the key owner. Fleet must not resell. |
| Org API key Fleet owns, used for its customers | Unclear, leaning forbidden unless billed as the customer's own | "Customers may not pay for, resell, or intermediate Claude usage on their end users' behalf." Needs Commercial Terms review. |
| Bedrock, Vertex or Foundry credentials the user supplies | Allowed | Named as an accepted provider credential. |
| Team or Enterprise seat login in the sandbox | Unclear | Same as subscription OAuth. Org policy (`forceLoginMethod`, `forceLoginOrgUUID`) applies inside the sandbox. |

## What Fleet may store

- Store: API keys, cloud-provider credentials, forge credentials, and a resident credential row: label, priority, pool membership, login state, limit observations. The row has no secret.
- Never store or log: an OAuth access or refresh token, the contents of `.credentials.json`, the authorization code the user pastes, or relayed terminal bytes.
- Stays inside the sandbox: the Claude config directory, including the credentials file, on a per-login encrypted volume.
- Fleet sees: the login URL and the user's terminal keystrokes while the relay is open. This is the weak point. See open question 1.

## Required changes to the credential pool (ADR 0086)

1. A new kind, `claude_login`, with a `resident` shape: no ciphertext, no fingerprint of a secret. The pool tracks it by label and credential id.
2. Selection for a resident member returns a marker. fleetd links the sandbox login into the job's config dir instead of setting `CLAUDE_CODE_OAUTH_TOKEN`.
3. Limit state keeps the same rows and ingest path. fleetd's stdout parser already reports `rate_limit_event` and result 429 observations without the token.
4. `auth_failed` marks a resident login disabled and offers a new login in the web page.
5. `claude_subscription_token` is refused at `PutCredential` when a server flag turns the stored path off. The commercial deploy turns it off.
6. A purge command removes existing stored tokens and tells the owners.
7. Page copy says that a login shared with the user's other devices burns the same quota, so limit state is a hint.

## Open legal questions

1. Does relaying the terminal that carries the login URL and the pasted authorization code count as "intermediate Claude.ai credentials or session tokens"? The code is single use and bound to a PKCE verifier held in the sandbox, which is an argument that it does not.
2. Does a per-login encrypted volume on Fleet's infrastructure count as "store"? The operator holds the key in the default design.
3. Does running Claude Code jobs unattended, queued by Fleet on a user's subscription, stay inside "ordinary, individual usage"?
4. Is "Fleet hosts Claude Code and the user signs in" the "platform hosts Claude Code" case the legal page describes? What does "intermediate" exclude?
5. Can a user supply a `setup-token` to their own sandbox?
6. Who is the contracting party and who is billed when a Team or Enterprise seat is used inside a Fleet-hosted sandbox?
7. Is a written approval available ("Unless previously approved")? Who at Anthropic grants it?
8. Do the Consumer Terms restrict account sharing or bot access in a way that matters here? The text was not read.
9. Do the product names and UI copy comply with the branding rules?

Recommendation: send questions 1, 2, 3 and 7 to Anthropic sales before building past the design.

# Requirements: Claude login that fits Anthropic's terms

This is an analysis of published documents. It is not legal advice. Every grey area below is an open question for Anthropic or a lawyer.

Research date: 2026-11-20. Sources are labelled by kind. The orchestrator fetched the Commercial Terms, the Consumer Terms and the Usage Policy on the host on 2026-11-20 and this lane read all three in full. Clause quotes in "What the legal text says" are verbatim from those copies. Quotes in "What the terms say" come from Claude Code's official docs.

Two limits on the legal reading:

- The fetched Consumer Terms are the variant for consumers resident in the EEA or Switzerland, with Anthropic Ireland as the contracting party. Its first paragraphs say: "These Terms apply to you if you are a consumer who is resident in the European Economic Area or Switzerland." The text that applies to a consumer elsewhere was not read and may differ.
- Terms for Claude Team and Enterprise seats were not among the documents and are unread.

## What the terms say

The user's claim is verified in part. The restriction on collecting credentials is in Anthropic's official Claude Code docs. The three legal texts do not contain the words "collect, store, or intermediate", "OAuth", or "session token". They hold different clauses that bear on a commercial service built on consumer logins. See the next section.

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

## What the legal text says

All quotes below are official legal text, verbatim.

| Document | URL | Effective |
|---|---|---|
| Commercial Terms of Service | https://www.anthropic.com/legal/commercial-terms | Jun 17, 2025 |
| Consumer Terms of Service (EEA and Switzerland variant) | https://www.anthropic.com/legal/consumer-terms | Oct 8, 2025 |
| Usage Policy | https://www.anthropic.com/legal/aup | Nov 12, 2026 |

### Which terms cover a Pro or Max login

The Commercial Terms do not cover a consumer Pro or Max subscription login. Both documents say so.

- Commercial Terms, preamble: "They govern Customer's use of Anthropic API keys and any other Anthropic offerings that references these Terms".
- Commercial Terms, preamble: "Services under these Terms are not for consumer use. Our consumer offerings (e.g., Claude.ai) are governed by our Consumer Terms of Service instead."
- Consumer Terms, preamble: "Our Commercial Terms of Service govern your use of any Anthropic API key, the Anthropic Console, or any other Anthropic offerings that reference the Commercial Terms of Service. For clarity, this does not include Claude.ai or Claude Pro use for individuals or entities."
- Neither document names Claude Code, Max, OAuth or `setup-token`. The Consumer Terms cover "Claude.ai, Claude Pro, and other products and services that we may offer for individuals". Whether a Max plan is such a product is an inference from the plan being a consumer subscription.

So a user's own subscription login inside a Fleet sandbox falls under the Consumer Terms and the Usage Policy, as a contract between that user and Anthropic. The Commercial Terms apply to an API key, to Bedrock-style access that references them, and to Fleet itself if Fleet signs them for its own API use. The Usage Policy applies to both: it says it covers "individuals using our apps (such as Claude.ai and Claude Code), developers and businesses using our API and developer platforms" (Usage Policy, introduction).

### Clauses that bear on Fleet

| Topic | Clause | Verbatim |
|---|---|---|
| Credential sharing | Consumer Terms, section 2, "Your Anthropic Account" | "You may not share your Account login information, Anthropic API key, or Account credentials with anyone else or make your Account available to anyone else. You are responsible for all activity occurring under your Account" |
| Automated access | Consumer Terms, section 3, item 7 | "Except when you are accessing our Services via an Anthropic API Key or where we otherwise explicitly permit it, to access the Services through automated or non-human means, whether through a bot, script, or otherwise." |
| Helping others | Consumer Terms, section 3, lead-in | "You may not access or use, or help another person to access or use, our Services in the following ways:" |
| Reselling | Consumer Terms, section 3, item 2 | "To develop any products or services that compete with our Services, including to develop or train any artificial intelligence or machine learning algorithms or models or resell the Services." |
| Commercial use | Consumer Terms, section 11, "Non-commercial use only" | "You agree that you will not use our Services for any commercial or business purposes and we and our Providers have no liability to you for any loss of profit, loss of business, business interruption, or loss of business opportunity." |
| Brand | Consumer Terms, section 13, "Use of our brand" | "You may not, without our prior written permission, use our name, logos, or other trademarks in connection with products or services other than the Services, or in any other way that implies our affiliation, endorsement, or sponsorship." |
| Routing through subscriptions | Usage Policy, "Do Not Abuse Our Platform" | "Resell, proxy, or otherwise provide access to Claude through unauthorized means, including services that route requests through consumer subscriptions or misrepresent the product or client being used" |
| Log-in circumvention | Usage Policy, "Do Not Abuse Our Platform" | "Intentionally bypass or interfere with capabilities, restrictions, or guardrails established within our products, including by circumvention of the account sign-up or log-in process or by instructing the model to produce harmful outputs (e.g., jailbreaking or prompt injection), without prior authorization from Anthropic" |
| Other platforms | Usage Policy, "Do Not Engage in Fraudulent, Abusive, or Predatory Practices" | "Engage in actions or behaviors that circumvent the guardrails or terms of other platforms or services" |
| Agents | Usage Policy, "Additional Use Case Guidelines" | "Agentic use cases must comply with the Usage Policy. Users are responsible for ensuring that agents they build or deploy, including actions those agents take through tools, browsers, or connected systems, comply with this Usage Policy." |
| Powering a product (API) | Commercial Terms, A.1 | "Anthropic gives Customer permission to use the Services, including to power products and services Customer makes available to its own customers and end users (“Users”)." |
| Reselling (API) | Commercial Terms, D.4(a) | "Customer may not and must not attempt to (a) access the Services to build a competing product or service, including to train competing AI models or resell the Services except as expressly approved by Anthropic" |
| Account responsibility (API) | Commercial Terms, D.5 | "Customer is responsible for all activity under its account." |
| Policies (API) | Commercial Terms, D.2 | "Customer and its Users may only use the Services in compliance with these Terms, including (a) the Usage Policy" |

### What the text settles

- Settled: the Commercial Terms do not govern a consumer Pro or Max login. The Consumer Terms and the Usage Policy do.
- Settled: the Consumer Terms bar sharing account credentials and making an account "available to anyone else". Fleet storing a login on a Fleet-operated volume or running it on several pods is open under this clause (question 13).
- Settled: the Consumer Terms bar automated or non-human access, with two exits: an API key, or explicit permission. A queued, unattended Fleet Job on a subscription login is automated access. Claude Code's own documentation allows scripted use of the CLI, but the Consumer Terms text does not name Claude Code, so whether that counts as "explicitly permit" is open (question 10).
- Settled, for the EEA text only: the Consumer Terms bar commercial or business use of the Services. A Fleet user who runs Jobs for their work on a Pro or Max login is in that clause, and Fleet as a commercial operator offering the login path sits next to it (question 11).
- Settled: the Usage Policy names "services that route requests through consumer subscriptions" as prohibited when done "through unauthorized means". This is the closest text to Fleet's design. Fleet runs the user's own unmodified binary in the user's own sandbox, which is an argument that the means are authorised. The text gives no definition of "unauthorized" (question 12).
- Settled: approval hooks exist in all three texts: Consumer Terms 3.7 "where we otherwise explicitly permit it", Commercial Terms D.4(a) "except as expressly approved by Anthropic", Usage Policy "without prior authorization from Anthropic". A written approval from Anthropic is the route to settle every open point above.
- Not found in any legal text: "intermediate", "OAuth", "session token", Claude Code usage rules, `setup-token`, Pro and Max limits. The "collect, store, or intermediate" restriction and the "ordinary, individual usage" limit exist in Claude Code's docs only.
- The only clearly permitted commercial path is the API key under the Commercial Terms: A.1 allows powering Fleet's own product and D.5 puts account responsibility on the key owner. A key the user brings is billed to them. A key Fleet owns and hands to its customers risks D.4(a) "resell".

Plain answer: for a commercial Fleet, the legal text does not support consumer login sandboxes without Anthropic's written approval, and two clauses point against them. The text does not forbid the design either, because it never mentions a hosted, unmodified Claude Code binary. That carve-out lives in the docs.

## Credential models

| Model | Verdict | Basis |
|---|---|---|
| Subscription OAuth, user logs in inside a sandbox Fleet hosts, unmodified `claude`, token stays in the sandbox | Unclear, leaning forbidden without written approval | Docs: the hosting carve-out allows a user signing in to the unmodified binary on a platform that hosts it. Legal text: Consumer Terms 3.7 (automated access), 11 (non-commercial use, EEA text) and 2 (account made available to others), and the Usage Policy routing clause point the other way. Open: questions 1, 2, 10 to 13. |
| `setup-token` collected and stored by Fleet (today's `claude_subscription_token`) | Forbidden for a commercial service | "collect, store, or intermediate Claude.ai credentials or session tokens". Fine for a user's own self-hosted use. |
| `setup-token` the user keeps and sets inside their own sandbox | Unclear | The docs intend it for the user's own CI. A user typing it into a Fleet-hosted terminal puts the token through the relay. |
| API key the user supplies, stored by Fleet | Allowed | Own-key carve-out in the docs, billed to the key owner. Commercial Terms D.5 puts responsibility on the key owner. Fleet must not resell. |
| Org API key Fleet owns, used for its customers | Allowed as a feature that powers Fleet's own product, forbidden as resale | Commercial Terms A.1 permits powering "products and services Customer makes available to its own customers"; D.4(a) bars resale "except as expressly approved by Anthropic". The docs add: "Customers may not pay for, resell, or intermediate Claude usage on their end users' behalf." Where the line sits for a Claude Code agent product is open. |
| Bedrock, Vertex or Foundry credentials the user supplies | Allowed | Named as an accepted provider credential. |
| Team or Enterprise seat login in the sandbox | Unclear | Same as subscription OAuth. Org policy (`forceLoginMethod`, `forceLoginOrgUUID`) applies inside the sandbox. The seat terms were not read, and the Commercial Terms name no seat product. |

## What Fleet may store

- Store: API keys, cloud-provider credentials, forge credentials, and a resident credential row: label, priority, pool membership, login state, limit observations. The row has no secret.
- Never store or log: an OAuth access or refresh token, the contents of `.credentials.json`, the authorization code the user pastes, or relayed terminal bytes. Exception, 2026-11-27: the encrypted box backup of ADR-0131 stores the login files, `.credentials.json` included, readable by fleet-server. The setup flow and the shell relay still store and log none of these.
- Stays inside the sandbox: the Claude config directory, including the credentials file, on a per-login encrypted volume.
- Fleet sees: the login URL and the user's terminal keystrokes while the relay is open. This is the weak point. See open question 1.

## Required changes to the credential pool (ADR 0086)

1. A new kind, `claude_login`, with a `resident` shape: no ciphertext, no fingerprint of a secret. The pool tracks it by label and credential id.
2. Selection for a resident member returns a marker. fleetd links the sandbox login into the job's config dir instead of setting `CLAUDE_CODE_OAUTH_TOKEN`.
3. Limit state keeps the same rows and ingest path. fleetd's stdout parser already reports `rate_limit_event` and result 429 observations without the token.
4. `auth_failed` marks a resident login disabled and offers a new login in the web page.
5. `claude_subscription_token` and the login path coexist for now. The stored path is deprecated in two steps: a deprecation notice and a temporary server flag, then a final removal task that deletes the kind, the flag and the purge command. The flag is not permanent.
6. A purge command removes existing stored tokens and tells the owners.
7. Page copy says that a login shared with the user's other devices burns the same quota, so limit state is a hint.
8. A login may feed several sandbox pods (ADR-0087, shared login). One pod holds a lease and refreshes. The others read a derived copy. The row records the lease holder and the replica cap. Until the spike passes, the cap is 1.

## Open legal questions

Questions 1 to 7 are from the first pass. Questions 8 and 9 are narrowed by the legal text. Questions 10 to 14 are new from the legal text and from the shared-login design.

1. Does relaying the terminal that carries the login URL and the pasted authorization code count as "intermediate Claude.ai credentials or session tokens"? That phrase is in the Claude Code docs, not in the legal text. The code is single use and bound to a PKCE verifier held in the sandbox, which is an argument that it does not.
2. Does a per-login encrypted volume on Fleet's infrastructure count as "store"? The operator holds the key in the default design.
3. Does running Claude Code jobs unattended, queued by Fleet on a user's subscription, stay inside "ordinary, individual usage"?
3a. Does running several Claude Code jobs in parallel on one subscription login (a default of three for a setup-token login, up to eight, ADR-0116) stay inside "ordinary, individual usage"? Does Anthropic set a limit on parallel sessions of one login?
4. Is "Fleet hosts Claude Code and the user signs in" the "platform hosts Claude Code" case the legal page describes? What does "intermediate" exclude?
5. Can a user supply a `setup-token` to their own sandbox?
5a. Can the user's CLI send a `setup-token` through Fleet's shell relay into their own box, when the server holds it only in memory in transit and stores and logs nothing (ADR-0115)?
6. Who is the contracting party and who is billed when a Team or Enterprise seat is used inside a Fleet-hosted sandbox? The seat terms were not read.
7. Is a written approval available? Who at Anthropic grants it? The legal text names three approval hooks: Consumer Terms 3.7 "where we otherwise explicitly permit it", Commercial Terms D.4(a) "except as expressly approved by Anthropic", and the Usage Policy "without prior authorization from Anthropic".
8. Narrowed. The Consumer Terms were read: section 2 bars sharing credentials and making an Account available to anyone else. What remains open is whether operator custody counts (question 13).
9. Narrowed. The Consumer Terms, section 13, require written permission to use Anthropic's name or logos "in connection with products or services other than the Services". The Agent SDK docs bar "Claude Code" as a product name. Does naming the login button "Sign in with Claude" need permission?
10. Does Consumer Terms 3.7 ("automated or non-human means, whether through a bot, script, or otherwise") reach a Claude Code job started by a queue? Does Claude Code's own scripting support count as "explicitly permit"?
11. Does Consumer Terms section 11 ("not use our Services for any commercial or business purposes") bar a user from running work Jobs on a Pro or Max login through Fleet? Does the non-EEA text carry the same clause? Does Fleet offering this to paying customers sit inside it?
12. Does the Usage Policy clause on "services that route requests through consumer subscriptions" apply when the sandbox runs the user's own unmodified binary and the user completes the sign-in on Anthropic's page? What makes a means "unauthorized"?
13. Does one login running on several pods in Fleet's cluster, with Fleet holding the volume key, "make your Account available to anyone else"? Does a derived access-token copy distributed to reader pods count as intermediating a credential?
14. What is the Consumer Terms text for a consumer outside the EEA and Switzerland, and does it differ on automated access, commercial use or credential sharing?

Recommendation: send questions 1, 2, 3, 3a, 7, 10, 11, 12, 13 and 14 to Anthropic sales. Amended 2026-11-20 by the owner's Route B decision (ADR-0087): building does not wait for the answer, and the owner sends the questions once fleet reaches real commercial use. Until an answer arrives, the API key and cloud-provider paths are the only commercial paths the legal text clearly allows.

## Verified and unverified

| Item | State | Source kind |
|---|---|---|
| Commercial Terms govern API keys and not Claude.ai or Claude Pro | Verified | Official legal text |
| Consumer Terms bar credential sharing, automated access without API key or permission, reselling, commercial use (EEA text) | Verified, EEA text only | Official legal text |
| Usage Policy bars routing requests through consumer subscriptions by unauthorized means | Verified | Official legal text |
| "collect, store, or intermediate" restriction | Verified in Claude Code docs, absent from legal text | Official docs |
| Consumer Terms for a consumer outside the EEA and Switzerland | Unread | none |
| Team and Enterprise seat terms | Unread | none |
| Whether Claude Code scripting counts as explicit permission under 3.7 | Unverified | none |
| Press reports on 2026 enforcement | Unverified leads | Press |

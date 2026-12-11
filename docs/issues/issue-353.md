---
type: issue
state: open
created: 2026-12-11T15:58:38Z
updated: 2026-12-11T15:58:38Z
author: gerchowl
author_url: https://github.com/gerchowl
url: https://github.com/vig-os/scitadel/issues/353
comments: 0
labels: feature, effort:large, priority:medium, phase:design
assignees: none
milestone: none
projects: none
parent: none
children: none
synced: 2026-12-11T17:19:58.019Z
---

# [Issue 353]: [feat(acquire): owner-approved batch download in the tier-4 browser (agent proposes, human approves, OA first)](https://github.com/vig-os/scitadel/issues/353)

## Motivation

The maintainer wants an agent to work on their intent: the agent proposes the papers, a human approves the list once, and scitadel downloads the wanted full texts without a click per paper. This is how a researcher already works with a tool like Consensus, where every PDF click runs through LibKey in the user's own browser. Here the "click" becomes one recorded human approval per batch.

Today, ADR-007 has two tier-4 modes:

- **S4 (#256):** one click per work.
- **S7 (#259):** an unattended drain, gated on a per-publisher `tdm_authorisation` from the library.

This issue proposes a third gate between them: the **owner-approved batch**.

## Proposal (an ADR-007 amendment, to land with the implementation)

1. **The agent queues, the human approves.** Agents may only propose works, through the existing `acquire_queue_add`. A human approves a batch from the CLI or TUI. scitadel shows the exact list (titles, DOIs, publisher, why each needs tier 4), and the approval is recorded: who, when, which works, and which scitadel version. **There is no MCP verb that approves, starts or resizes a batch.** That is ADR-007 §6's prompt-injection boundary: fetched papers are untrusted and may tell an agent to download things.
2. **Unattended drain of the approved batch** in S4's dedicated browser profile. It reuses S4's pipe transport, the resolver-rules allowlist and `Fetch.enable`, the post-fetch identity check and the magic-byte checks.
3. **Open access never enters the batch.** The OA ladder (ADR-007 §3 steps 1–4, plus tier 2 where configured) runs first. Only works it could not get go into the browser drain. OA fetches do **not** count against the tier-4 caps, and they keep only their own per-host pacing (the OA-repository and metadata buckets in §4). That pacing is there for host rate limits, not licences.
4. **Tier-4 pacing applies to the browser drain:** at least 30 s plus jitter per work, at most 50 works per publisher and 150 in total per rolling 24 h, all through the existing SQLite pacer. A batch larger than the remaining budget is drained over several days, and the approval does not expire inside a stated window.
5. **Human-only interrupts.** A bot challenge or an expired session pauses **that publisher only**. It surfaces as "finish the check / log in in the scitadel window", and the rest of the batch continues. Nothing is ever filed from a challenge page.
6. **Artefacts** carry `access_basis = subscription_read` and `auth_context = session:<publisher>`, plus a link to the approving batch record (audit trail).

## Licence position, recorded rather than assumed

- **Why the maintainer accepts the risk.** The maintainer's position is that downloading a list they chose, paced and approved, is the authorised user retrieving their own research reading. It is not the systematic or automated harvesting that publisher terms prohibit.
- **What remains.** Publishers enforce by traffic pattern, and the sanction is institution-wide. The binding text is the institution's actual licences (largely Swiss consortium agreements), not publishers' public terms of use.
- **Open item:** ask the ETH-Bibliothek e-resources team whether paced, owner-approved batch retrieval is within the licences, and record the answer on this issue. The amendment notes that S7's library-authorisation gate stays available for publishers that need it.

## Acceptance

- [ ] ADR-007 amendment: the owner-approved-batch gate, its boundaries (agents propose, a human approves, nothing via MCP) and the licence position above.
- [ ] Approval flow in the CLI (TUI optional): the list is shown, an explicit confirm is needed, and an append-only approval record (new table via a migration) is written.
- [ ] An MCP test proves no verb can approve or start a batch, or change its size or pacing.
- [ ] OA-first test: a batch containing OA works fetches them through OA routes, never through the browser, and they don't consume `PaceTier::Session` budget.
- [ ] Pacing test: the tier-4 caps hold across a batch larger than the 24 h budget, and the drain resumes after the window.
- [ ] A challenge or expired session pauses only that publisher (test with S4's fixture harness).
- [ ] Artefacts link to their approval record.

**Depends on:** #256 (S4 transport, allowlist and extractor).
**Relates to:** #259 (S7). The TUI queue view and per-publisher probes are shared.

Refs: #256, #259, #230


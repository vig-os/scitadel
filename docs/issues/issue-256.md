---
type: issue
state: open
created: 2026-09-30T00:26:08Z
updated: 2026-12-11T13:24:28Z
author: gerchowl
author_url: https://github.com/gerchowl
url: https://github.com/vig-os/scitadel/issues/256
comments: 1
labels: feature, effort:large, priority:low, semver:minor, phase:plan
assignees: none
milestone: none
projects: none
parent: 230
children: none
synced: 2026-12-11T17:19:58.778Z
---

# [Issue 256]: [feat(acquire): S4 — tier 4 one-click 'save what I opened' in a dedicated browser profile](https://github.com/vig-os/scitadel/issues/256)

Slice S4 of ADR-007 (`docs/decisions/ADR-007-2026-09-30-literature-acquisition.md`, §5).

**Scope** (behind the `browser-session` cargo feature)
- A dedicated Chrome profile, launched by scitadel over `--remote-debugging-pipe`.
- A per-publisher origin allowlist, enforced via `Fetch.enable`, with DOIs pre-resolved through the Handle API.
- Fetches happen inside the page, so cookies never leave the browser.
- From the page the human opened, save: full text, SI, tables (JSON; S4 introduces the HTML table extractor), and figure references.
- Run the post-fetch identity check, then close scitadel's own tab. One human action per work, and the pacer applies.

**Acceptance**
- [ ] A redirect to a non-publisher origin is blocked (test).
- [ ] Session cookies can't be retrieved over the connection (`get_cookies` is linted out).
- [ ] A saved work produces artefacts with `access_basis = subscription_read` and `auth_context = session:<publisher>`.

**Depends on:** S2 (253), #248, #249, the browser spike (255).
Refs: #247, #230
---

# [Comment #1]() by [gerchowl]()

_Posted on December 11, 2026 at 01:24 PM_

## Handoff: #255 spike landed as PR #352, before S4 starts

- **Landed:** PR #352 (`feature/255-browser-spike`, sha `7ac8932`, base `dev`). It adds the proposed ADR-007 amendment "2026-12-11 — the browser spike" and `spikes/255-browser-probe/`. The report is on #255.
- **What it means for S4's acceptance criteria:**
  1. *"A redirect to a non-publisher origin is blocked (test)":* feasible. The test should also cover popups, `target=_blank` and service-worker `fetch`, because those are the routes an attach-order mistake lets out.
  2. *"`get_cookies` is linted out":* feasible as written. Disallow the cookie command parameter types workspace-wide (`Network.getCookies`, `Network.getAllCookies`, `Storage.getCookies`). **Caveat:** with `Fetch` interception, `Fetch.requestPaused` still carries the `Cookie` header across the pipe. The ruling R2 decides whether that stands.
  3. *`access_basis` / `auth_context`:* no spike impact.
- **Open items (owner):**
  - **R1:** our own pipe transport over `chromiumoxide_cdp`, not the `chromiumoxide` crate. The crate has no pipe, and it lets popups and service workers out.
  - **R2:** allowlist mechanism, (a) `Fetch` everywhere, (b) `--host-resolver-rules`, or (c) both.
  - **Q3:** the human SWITCH edu-ID run (probe `sso` mode) to learn the IdP, WAYF and challenge hosts.
- **Gotchas for the implementer:**
  - A Chrome that dies at startup only times out over a pipe. Watch the child and surface its stderr.
  - Keep `user-data-dir` short: Chrome aborts when its `SingletonSocket` path exceeds 108 bytes.
  - Bot walls (Cloudflare) gate PDF and SI URLs separately from the article page. Magic-check every body and turn an HTML challenge into "finish the check in the window".
  - ScienceDirect PDFs are cross-origin (`pdf.sciencedirectassets.com`, no CORS). Capture them from the tab that shows them.
  - Large SI should be read in chunks.
  - Do not pass `--enable-automation`. Use no stealth or UA tooling.



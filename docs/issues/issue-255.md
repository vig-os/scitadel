---
type: issue
state: open
created: 2026-09-30T00:26:07Z
updated: 2026-12-11T15:42:08Z
author: gerchowl
author_url: https://github.com/gerchowl
url: https://github.com/vig-os/scitadel/issues/255
comments: 2
labels: feature, effort:small, priority:low, phase:plan
assignees: none
milestone: none
projects: none
parent: 230
children: none
synced: 2026-12-11T17:19:59.587Z
---

# [Issue 255]: [spike(acquire): chromiumoxide PDF/SI capture + SWITCH edu-ID SSO in a dedicated profile](https://github.com/vig-os/scitadel/issues/255)

An empirical spike that must be done before S4 (ADR-007 `docs/decisions/ADR-007-2026-09-30-literature-acquisition.md`, §5, §6).

**Questions**
1. Does `chromiumoxide` `Fetch`-domain body capture (`Fetch.getResponseBody`) work for PDFs opened in Chrome's built-in viewer, and with publisher service workers?
2. Does an in-page `fetch(url, {credentials:'include'})` via `Runtime.evaluate` work for same-origin PDF and SI URLs at ACS, RSC, Elsevier, T&F and SNMMI?
3. Does SWITCH edu-ID / Shibboleth SSO complete in a **fresh dedicated profile** launched with `--remote-debugging-pipe`? Which IdP and WAYF hosts must the origin allowlist include?

**Deliverable:** a short report with working code snippets, filed on this issue. The findings update ADR-007 §5 if needed.

Refs: #247, #230
---

# [Comment #1]() by [gerchowl]()

_Posted on December 11, 2026 at 01:24 PM_

## Spike report: measured, not opined (PR #352)

All runs used Chromium 154.0.8037.97, headless and headed (Xvfb), from vm-dev. The probe is re-runnable: `spikes/255-browser-probe/` on #352. The proposed ADR-007 amendment carries the full tables.

### Transport: `chromiumoxide` cannot do this as shipped

- **No pipe.** 0.9.1 (the latest) speaks WebSocket only: `Connection` wraps a `WebSocketStream`, and `launch` adds `--remote-debugging-port`. Any local process or user can attach to that loopback port.
- **No enforceable allowlist.** Its handler sends `Runtime.runIfWaitingForDebugger` the moment a child target attaches, and it detaches service workers. Measured with `enable_request_intercept` and a blocking handler: `window.open`, `target=_blank` and a service worker's own `fetch` all reached the non-publisher origin.
- **What works:** our own pipe transport (fd 3/4, NUL-framed JSON, ~200 lines) using the `chromiumoxide_cdp` generated types. The attach order is what makes the allowlist hold:

```rust
// browser session, once
cdp.raw(None, "Target.setAutoAttach",
        json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})).await?;
// on every Target.attachedToTarget (tab, popup, OOPIF, worker, service worker):
cdp.raw(Some(&sid), "Fetch.enable", json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]})).await;
cdp.raw(Some(&sid), "Target.setAutoAttach", /* same, for its children */).await;
cdp.raw(Some(&sid), "Runtime.runIfWaitingForDebugger", json!({})).await; // only now does it run
```

That order blocked 10 of 10 escape routes: 302, JS `location`, meta refresh, iframe, img, `window.open`, `_blank`, `sendBeacon`, worker `fetch`, and a service worker's `fetch`. Resuming the target *before* `Fetch.enable` lets the popup and `_blank` escape.

### Q1 — `Fetch.getResponseBody`, PDF viewer, service workers

A navigated PDF is captured whole at the Response stage, headed (Chrome's viewer) and headless, including behind a cross-origin redirect (sha256 equal). A navigation answered by a service worker is **not** visible to the page session's interception. In-page `fetch` through that service worker works.

### Q2 — in-page `fetch(url, {credentials: 'include'})`

```js
(async () => {
  const r = await fetch(URL, {credentials: 'include'});
  const b = new Uint8Array(await r.arrayBuffer());
  let s = ''; for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));
  return {status: r.status, type: r.headers.get('content-type'), url: r.url, b64: btoa(s)};
})()   // Runtime.evaluate { awaitPromise: true, returnByValue: true }
```

- **Same origin works:** 2 MiB in 0.2 s and 8 MiB in 1.6 s. It also works from a tab that is displaying the PDF.
- **Cross-origin without CORS fails** (`TypeError`). That is the ScienceDirect → `pdf.sciencedirectassets.com` shape, so that PDF must be captured from the tab that shows it.

Real publishers, one open-access page load each:

- **SNMMI:** in-page PDF fetch returned 200 and a `%PDF` (51 KB).
- **ACS, RSC, Elsevier:** Cloudflare challenge, headless and headed.
- **T&F:** headed, the article page passed on its own, but the PDF and SI URLs returned a 403 challenge, both by fetch and by navigation.

So a human solving the challenge is part of the one action. Every body needs a magic-byte check, and a challenge page is never filed.

### Q3 — SWITCH edu-ID in a fresh pipe-launched profile

**Open.** It needs a human with a display, and vm-dev has none. The `sso` mode in the probe README is the protocol. It records the hosts the login navigated through (the allowlist candidates) and whether PDF and SI then capture; the report holds no cookies or bodies. `challenges.cloudflare.com` must already be on the navigation allowlist, or the human cannot pass the bot wall at all.

### Finding that touches ADR-007 §5

`Fetch.requestPaused` includes `request.headers.Cookie`, measured in 26 frames in one run. With `Fetch` interception, session cookies transit scitadel's memory even though scitadel never asks for them. In contrast, `--host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE …"` blocked all the same escape routes, IP literals included, with nothing intercepted and no cookie on the pipe. The control run without rules let all of them through.

### Rulings needed before #256 (in the amendment)

- **R1:** our own pipe transport over `chromiumoxide_cdp` types, instead of the `chromiumoxide` crate.
- **R2:** the allowlist mechanism. Options:
  - **(a)** `Fetch` everywhere, as the ADR is written.
  - **(b)** resolver rules only, with no cookie on the pipe.
  - **(c)** resolver rules as the outer wall, plus `Fetch` (recommended).


---

# [Comment #2]() by [gerchowl]()

_Posted on December 11, 2026 at 03:42 PM_

**Rulings (maintainer, 2026-12-11)**

- **R1:** own CDP-over-pipe transport over `chromiumoxide_cdp` types; the `chromiumoxide` crate's handler is not used.
- **R2:** (c), both layers. `--host-resolver-rules` is the launch-time outer wall (configured publishers, IdP/WAYF and challenge hosts). `Fetch.enable` on every target, attached with `waitForDebuggerOnStart`, does the per-work narrowing. There is no Response-stage capture.
- **Q3:** the maintainer will run the probe's `sso` mode on a Mac and post the report here. S4 starts now, with the IdP/WAYF host list as human-edited config.

Recorded in the ADR-007 amendment on #352.


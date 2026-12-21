# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Added

- **Tier-4 "save what I opened" browser-session route**
  ([#256](https://github.com/vig-os/scitadel/issues/256)). ADR-007 §5
  tier 4 is now wired end-to-end behind a `browser-session` cargo
  feature (off by default): one human action per work, a dedicated
  scitadel Chrome profile, and the output lands as `artefacts` with
  `access_basis = 'subscription_read'` and `auth_context =
  'session:<publisher>'`.
  - **No agent entry point** (ADR-007 §6 agent boundary). The only
    way in is `scitadel acquire-browser --paper <id> --url <url>`
    from a build compiled with `--features browser-session`. There is
    no MCP verb; agents cannot trigger browser fetching, choose the
    URL, pick the browser, or change pacing.
  - **One-click = one human action.** scitadel opens the queued
    work's URL and waits on a `HumanSignal` (CLI: stdin "press
    Enter"; test: a programmatic signal) before it saves. A
    bot-challenge detector (Cloudflare "Just a moment…", 403 HTML
    where a PDF was expected, `challenges.cloudflare.com` frames)
    reports `needs_browser_challenge` and files nothing — never an
    identity verdict computed from a login/challenge page.
  - **Transport** (R1 ruling on the browser spike amendment). We
    drive Chrome over `--remote-debugging-pipe` using scitadel's own
    CDP transport typed with `chromiumoxide_cdp` /
    `chromiumoxide_types` — not the `chromiumoxide` crate's
    `Browser`/`Handler`, not a fork. fd 3/4 are set up with `pipe` +
    `fcntl(FD_CLOEXEC)` + `pre_exec` `dup2` so the same code works
    on Linux and macOS. No CDP port is ever opened. The transport
    `send` is module-private: every call goes through a typed wrapper
    (`fetch_enable`, `page_navigate`, `target_create_target`, …), and
    a runtime method-name allowlist refuses anything outside the nine
    commands S4 uses.
  - **Allowlist, two layers** (R2 (c) ruling). Chrome starts with
    `--host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE <host>, EXCLUDE
    *.<host>, ..."` (layer 1: nothing off-platform even resolves, and
    the wildcard form covers every subdomain — Chrome's bare
    `EXCLUDE host` matches the exact host only) and every attached
    target gets `Fetch.enable` at the Request stage via
    `Target.setAutoAttach { autoAttach, waitForDebuggerOnStart,
    flatten }` plus a nested `setAutoAttach` recursion for popups,
    iframes, workers and service workers (layer 2: per-request
    origin check). Fail-closed: a Fetch.enable that fails for a
    target closes that target instead of releasing it. Loopback,
    RFC 1918, link-local and `.local` hosts deny unconditionally.
    `extra_args` refuses `--proxy-*`, `--host-resolver-rules`,
    `--remote-debugging-*`, `--user-data-dir`, `--enable-automation`,
    and every `--unsafely-*`.
  - **Cookies, headers, raw frames** (ADR-007 §6 cookie-header
    safety). The typed `Fetch.requestPaused` event struct has no
    `headers` field, and the transport scrubs incoming frames of any
    `Cookie` header before the event enters the dispatch channel. A
    workspace `clippy.toml` with `disallowed-types` entries refuses
    the two cookie-read param types `chromiumoxide_cdp` 0.9.1 exposes
    (`Network.getCookies`, `Storage.getCookies`); the transport's
    runtime method-name allowlist refuses all three commands
    (`Network.getCookies`, `Network.getAllCookies`,
    `Storage.getCookies`) with a unit test.
  - **Save the artefacts.** Full text — in-page
    `fetch({credentials:'include'})` for same-origin PDFs; a
    navigate-and-then-fetch for cross-origin PDFs (the ScienceDirect
    shape, where the PDF is on a different host with no CORS) — and
    an HTML-fulltext fallback (`kind = fulltext_html`) when there is
    no PDF. SI, tables (extracted as JSON via a new
    `scitadel_adapters::html_tables::extract_tables` with a proper
    occupancy grid for `rowspan`/`colspan`, implicit-close `<td>`
    handling, nested-table isolation, ragged rows, captions and
    locator derivation, reusable by S5) and figure references
    (`src` checked against the allowlist). Every captured body gets
    a magic-byte check.
  - **Pacer.** `PaceTier::Session` at ≥30 s + jitter per work,
    with per-publisher cap ≤50 works / rolling 24 h and total cap
    ≤150 works across every publisher, wired from the CLI through
    the shared SQLite ledger (one ledger process-wide, ADR-007 §4).
  - Acceptance tests at
    `crates/scitadel-adapters/tests/browser_session.rs` (gated on
    `SCITADEL_TEST_CHROME`) cover the full #256 brief against a real
    Chrome: (1) a cross-origin PDF on a CDN subdomain that serves
    **without `Access-Control-Allow-Origin`** is still saved — the
    in-page same-origin fetch fails CORS, the navigate-and-fetch
    fallback runs, and tables / figure refs / SI from the article
    page are saved too; (2) a 403 HTML served in place of the PDF
    sets `needs_browser_challenge` and files no fulltext artefact,
    and a paywall landing page produces no `fulltext_html` row; (3)
    the service worker is confirmed to actually control the page
    (`navigator.serviceWorker.controller` non-null, observed by a
    publisher-origin fetch to `/sw-controlled` that only runs on a
    `controllerchange` with the controller set) **before** the SW's
    own fetches to `http://evil.example` are asserted denied; (4) a
    WebSocket to `evil.localtest.me:<port>` resolved through **real
    DNS** (localtest.me is a public name whose A/AAAA answers are
    the loopback addresses) is caught by the layer-1
    `MAP * ~NOTFOUND` wall in the protected arm and reaches the
    fixture evil server in the control arm — both arms share one
    fixture bound dual-stack on `[::]:0`, and both arms share one
    `host_map` and one allowlist, so only the protection flag
    differs between them
    (`ws_wall_with_real_dns_is_discriminating_protected_vs_control`);
    the other protected arm's control (5) with
    `test_only_disable_protections` still goes through the **same
    real Chrome** without either protection layer and the HTTP
    escape vectors reach evil; (6) Chrome's child PID is read
    through a new `last_chrome_pid()` accessor after a forced error
    path (`test_only_force_error_after_launch`) and probed with
    `kill(pid, 0)` to confirm `BrowserGuard::drop` killed the
    child (`chrome_child_is_dead_after_save_opened_error`); (7) a
    `www.foo.localtest.me:<port>` subdomain article loads and
    saves end-to-end through the **real** EXCLUDE *.host wildcard
    (publisher allowlisted as `foo.localtest.me`, `host_map`
    empty, article served by a dual-stack fixture bound on
    `[::]:0`) in
    `www_subdomain_via_real_dns_loads_through_exclude_wildcard`,
    and the negative
    (`www_subdomain_rejected_when_publisher_is_not_allowlisted`)
    pins the inverse: without the allowlist entry no EXCLUDE
    *.host segment is emitted and the publisher is never reached.
    (The older `www.publisher.example` mapped-host test is kept
    for coverage but is no longer load-bearing, because the MAP
    rule won over EXCLUDE in that shape.)
  - **CLI end-to-end coverage.**
    `crates/scitadel-cli/src/commands.rs` grows
    `acquire_browser_with_waiter`, the testable body of
    `scitadel acquire-browser` (the top-level CLI entry wraps a
    stdin-line HumanWaiter around it). Two new real-Chrome
    integration tests drive it against dual-stack fixture servers
    for the article, CDN and DOI Handle API (the Handle API base
    is swapped in via the test-hooks-only
    `set_handle_api_base_for_tests`):
    `cli_acquire_browser_saves_fulltext_pdf_with_adr_columns`
    asserts the `artefacts` row ends up with
    `access_basis='subscription_read'`, `auth_context='session:acs'`
    (the fixture DOI `10.1021/jacs.fixture` classifies as ACS),
    `route='browser_session'`, `kind='fulltext_pdf'`;
    `cli_second_acquire_within_30s_is_refused_by_session_pacing`
    pre-seeds a Session/Work grant on the publisher bucket plus a
    `pacer_buckets.next_allowed_ms` 30 s into the future and
    confirms the next `acquire-browser` returns Err with a pacer
    refusal message (no artefact filed). The pre-seed approach
    also carries three pacer-ledger tests —
    `per_publisher_cap_50_refuses_the_51st_on_preseeded_ledger`,
    `session_total_cap_150_refuses_the_151st_across_publishers`,
    and
    `doi_org_handle_lookups_do_not_count_against_tier4_caps` —
    so the ≤50/≤150 caps ship as asserted boundaries rather than
    policy-table hopes.
  - **PDF-403 retry within the same Work permit.** When the PDF
    URL responds with a 4xx or HTML-where-a-PDF-was-expected and
    the human has not exhausted the challenge retry budget, the
    save flow now re-prompts the HumanWaiter and refetches the
    PDF URL within the same pacer grant — the same pattern the
    page-level challenge loop uses. Pinned by
    `pdf_403_retries_within_the_same_work_permit_and_saves`: the
    fixture serves 403 HTML until the retry HumanWaiter flips a
    shared flag, then serves the PDF; the test asserts the CDN
    saw ≥2 `/paper.pdf` requests and the HumanWaiter was called
    ≥2 times, and that a `fulltext_pdf` artefact lands.
  - **Graceful Chrome shutdown.** The CDP transport gains a typed
    `Browser.close` wrapper (`ALLOWED_METHODS` extended; still no
    `Network.getCookies` / `Storage.getCookies` / their builder
    types on the allowlist) and an async
    `close_gracefully()` that sends `Browser.close` with a short
    timeout, waits briefly for Chrome's exit path to flush, then
    falls back to `SIGKILL` via `Cdp::kill`. Every happy / early-
    exit path in `save_opened` now calls `close_gracefully` so
    the profile's cookie DB is written on shutdown instead of
    being killed mid-flush; the Drop fallback in `BrowserGuard`
    still runs `kill()`, so the Chrome-gone-after-error
    invariant is unchanged
    (`chrome_child_is_dead_after_save_opened_error` still passes).
  - **Workspace clippy ban extended.** `clippy.toml` now also
    refuses `chromiumoxide_cdp::cdp::browser_protocol::{network,
    storage}::GetCookiesParamsBuilder` — both are reachable public
    types in `chromiumoxide_cdp` 0.9.1 and are the "other
    constructor shape" for the already-banned
    `GetCookiesParams` structs. The clippy run passes with no
    `missing-reachable-type` warning, and the existing
    `_COOKIE_COMMANDS_STILL_LIVE_WHERE_CLIPPY_BANS_THEM`
    compile-time anchor is extended to the two builder paths so a
    future `chromiumoxide_cdp` rename fails the build with a
    clear message instead of silently letting a cookie read
    through.

- **OpenAlex title-aware search + DOI → metadata lookup**
  ([#210](https://github.com/vig-os/scitadel/issues/210)). Two additions
  aimed at citation-verification workloads that were forced to leave
  scitadel for `curl`.
  - `scitadel search --field <mode>` and MCP `search { field }` route
    OpenAlex through `filter=title.search:` (`title`), or a title-first
    broad-fallback merge (`auto`), instead of the pre-#210 broad
    `search=` (`any`, still the default so existing users see no
    change). Live probes recorded on the branch: for the exact title
    *Estimating the Dimension of a Model* the broad path scans 4.07M
    hits; `title.search:` narrows to 474 and pins the Schwarz-1978
    target at rank 1. Only the OpenAlex leg of a federated search sees
    the flag; other sources are untouched. When non-default, the mode
    is written into the persisted search `parameters` so `history` /
    `find_similar_searches` reflect how it was run.
  - `scitadel resolve-doi <doi>` (CLI) and `resolve_doi` (MCP) resolve
    a DOI to a full `Paper` via OpenAlex `/works/doi:<doi>`. DOIs are
    validated + canonicalised in scitadel-core before the request —
    malformed input never hits the wire. A well-formed DOI OpenAlex
    doesn't know about becomes a clear "not found" (Ok(None) at the
    adapter, non-zero exit at the CLI, structured error at the tool).
    Persists the resolved paper by default so `show` / `download` /
    `assess` can address it by id; `--no-save` prints only. When a row
    with the DOI already exists, its id is preserved so annotations
    keep resolving.
  - Title-filter values are sanitised before the wire:
    `title_filter_value` replaces OpenAlex filter metachars — `,` (a
    literal comma returns HTTP 400 "A filter value contains an
    unescaped comma"), `|` (silent OR), `!` (silent NOT), `"` (phrase
    boundary) — with spaces and collapses whitespace, so titles like
    *Bootstrap methods, another look at the jackknife* survive. Other
    title punctuation (`:` `;` `(` `)` `-` `.`) passes through — probe
    evidence in the doc comment.
  - `Auto` is fault-tolerant: a title-leg error (400 / 429 / timeout)
    falls through to the broad leg so a syntax quirk in one filter
    can't blank a valid federated search. When both legs fail, the
    broad error is surfaced so the search-run record carries a real
    reason instead of a silent zero-result.
  - Wire-level tests: `openalex_http.rs` gains twelve wiremock cases
    covering the title endpoint, the auto merge/dedup, auto's
    title-leg-error fall-through and both-legs-fail propagation, the
    comma/pipe/bang/quote sanitiser, the DOI hit / URL-prefixed / 404
    / 500 / malformed paths. Plus nine new unit tests for
    `SearchField` parsing / defaulting and `title_filter_value`.

### Changed

- **The legacy dual-write is gone; every reader is on `artefacts`**
  ([#253](https://github.com/vig-os/scitadel/issues/253), S2e;
  ADR-007 §1). The download chain used to write two shapes of one fact — the
  `artefacts` + `blobs` rows, *and* `papers.local_path` / `download_status` /
  `last_attempt_at` plus a `papers/<stem>.<ext>` copy — because S1 promised no
  behaviour change while `artefacts` was still the newer of the two. A mirror with
  two writers goes stale silently: a re-fetch through a different route moved the
  artefact and left `local_path` naming the *previous* file, so `O` in the TUI and
  `read_paper` could open the wrong paper with no error anywhere. All three now
  write one shape, and every reader asks ADR-007 §1's derivation
  (`sqlite::coverage`, the same one `scitadel coverage` and `action_list` use):
  - `read_paper` and `find_cached_file` resolve through `artefacts` → `blobs`. A
    paywall stub is no longer extracted as a paper's text, and a file no artefact
    names is no longer found by filename convention.
  - The Papers and Queue tables' state column derives from `artefacts` +
    `acquisition_state`. Same four glyphs, one answer; `missing_on_disk` and a
    non-`pending` gap are now distinguishable, and a work with nothing recorded
    stays blank rather than reading as a failure.
  - `O` in the TUI opens the derived file, which is why it keeps working after the
    columns stop being written.
  - `scitadel download <doi>` no longer writes the paper row. It never recorded an
    artefact, so the library is unchanged either way; its output now says so and
    points at `scitadel acquire` for a download that is recorded.
  - **Existing libraries need nothing.** The backfill runs on every `migrate()` and
    records every `local_path` whose extension is in the `kind` vocabulary, so those
    files resolve through `artefacts` immediately. A file sitting in
    `papers/<stem>.<ext>` that no column ever pointed at is reconciled by
    `scitadel scan` (or `scitadel attach`), which is where ADR-007 §1 always said
    manual drop-ins get picked up — never as a side effect of reading. A recorded
    path whose file is gone keeps its row with `missing_on_disk = 1`.
  - The three columns still exist and the backfill still reads them; they are
    dropped in the release after this one.
- **Devkit governance hooks adopted; `core.hooksPath` wired on shell entry**
  ([#228](https://github.com/vig-os/scitadel/issues/228)). The five hooks the
  1.17.0 template ships that had been missing since #207 are now in
  `.pre-commit-config.yaml` — `validate-commit-msg` (Conventional Commit +
  `Refs:` gate), `check-agent-identity` (rejects blocklisted author or
  committer identities), `prepare-commit-msg-strip-trailers` (removes
  `Co-authored-by:` / `Assisted-by:` / `Generated-by:` trailers) and
  `nixfmt` (this repo owns `flake.nix`); `just-fmt` stays retired for the
  same reason as #207, verified on 1.17.0's shipped justfile. `flake.nix`
  now sets `core.hooksPath = .githooks` on shell entry (main worktree only,
  mirroring devkit's `mkProjectShell` `githooksPathHook`), fixing that the
  repo uses `pkgs.mkShell` directly and never inherited that fragment — the
  commit-side gates were present, believed active, and silently inert until
  now. `pkgs.nixfmt` joins the dev shell for the new hook, and `flake.nix`
  is now nixfmt-clean.
- **vigOS devkit scaffold upgraded 1.6.0 → 1.17.0**
  ([#225](https://github.com/vig-os/scitadel/issues/225)). The pinned `vigos`
  flake input moves in lockstep with `DEVKIT_VERSION`, so the dev shell and CI
  run the 1.17.0 toolchain (`vig-utils` release scripts, `pymarkdown`, hook
  sets) rather than 1.6.0's against a 1.17.0 scaffold.
  - New release-train lanes: `abandon-release.yml` rejects a finalized but
    still-draft release, and `prepare-hotfix.yml` cuts a patch from `main`
    without carrying what `dev` has accumulated.
  - `.vig-os` gains the knobs added since 1.6.0. `DEVKIT_LANGUAGES=rust` gates
    CI on the declared language; `DEVKIT_LICENSE=none` stops devkit managing a
    `LICENSE` file for this `MIT OR Apache-2.0` workspace, which carries its own
    `LICENSE-MIT` and `LICENSE-APACHE`.
  - `shellcheck` now runs as a `language: system` hook resolved from the flake:
    the `shellcheck-py` wheel cannot be built under Python 3.14, which the
    relocked toolchain provides, so the hook could no longer install at all.
    `shellcheck` and `actionlint` are declared in the dev shell for it and for
    the newly scaffolded `actionlint` / `shellcheck-composite-actions` hooks.
  - Retired the `renovate-changelog` build/commit workflow pair, superseded
    upstream by release-time changelog synthesis.
- **Renovate manages the Rust dependencies**
  ([#240](https://github.com/vig-os/scitadel/issues/240)). `renovate.json`
  now enables `["github-actions", "cargo"]`, so Renovate opens update and
  vulnerability PRs for the Cargo workspace and its lock file maintenance
  covers `Cargo.lock`. The previous list named `uv`, which is not a Renovate
  manager and failed `renovate-config-validator --strict`, plus `pep621` and
  `npm`, which match no file in this repo. Renovate reads its config from
  `main`, so this takes effect with the next release.

### Deprecated

### Removed

- **`Paper.local_path`, `Paper.download_status`, `Paper.last_attempt_at`,
  `PaperRepository::update_download_state` and the `DownloadStatus` enum**
  ([#253](https://github.com/vig-os/scitadel/issues/253), S2e). Nothing writes the
  three columns any more, so leaving the fields on the record would hand every
  reader a frozen copy of the last pre-S2e download — a stale truth with no error
  attached. Removing them turns each remaining reader into a compile error instead
  of a silent one. The `papers` columns themselves are untouched until the release
  after this one.
- **Four orphaned devkit scaffold paths**
  ([#225](https://github.com/vig-os/scitadel/issues/225)) — `.cursor/`
  (superseded by `.claude/` in devkit 0.4.0), `.hadolint.yaml` (0.4.0),
  `.github/actions/resolve-image/` (1.1.0, superseded by `resolve-toolchain`)
  and `renovate-changelog.yml` (0.3.5). Devkit prunes a retired path only when
  the tree predates the release that retired it, so at a 1.6.0 pin all four sat
  past its reach and would have ridden along indefinitely.

### Fixed

- **Tier-4 browser-session route — pre-release correctness pass**
  ([#256](https://github.com/vig-os/scitadel/issues/256)). Changes to
  the Added entry above that keep its claims true on the way to merge,
  folded into one accurate note for #256:
  - **Pacer wiring.** `build_tier4_pacer` applied the tier-4
    `BucketPolicy` (30 s min interval + 50 cap) to every allowlisted
    host, including `doi.org`. The DOI Handle lookup is a `PaceTier::
    Meta` call on the `doi.org` bucket; a 30 s cursor on that bucket
    turns the second Handle call in a single save into a
    `WaitTooLong` on a 10 s ceiling, so `resolve_doi_target_host`
    swallowed the error and `--url`/Handle refused silently. The
    pacer now applies the tier-4 override **only to publisher
    buckets** (the allowlist's publisher-adjacent hosts), and every
    known metadata/API bucket in `BucketPolicyTable` keeps its own
    fast policy. `pacer_does_not_apply_tier4_to_doi_org_meta_lookups`
    and `session_total_cap_is_counted_only_against_session_grants`
    pin the invariant.
  - **`--url` / Handle check fails closed.** `resolve_doi_handle_
    urls` returns `Err` when the Handle API answered with no `URL`
    entries at all (the DOI did not resolve to a publisher URL) or
    could not be reached; `verify_url_matches_doi_bucket_with` now
    refuses the no-target case instead of returning `Ok(())`. The
    DOI is resolved **once** per work at the CLI (for the `--url`
    bucket comparison) and the result rides into `save_opened`
    through `OpenedWork.pre_resolved_handle_urls` so the second
    Handle call never happens.
    `verify_url_matches_doi_bucket_refuses_when_no_target_resolved`
    pins the fail-closed arm.
  - **Table extractor memory is bounded.** `html_tables` previously
    cloned each cell into every slot it spanned, which turned a
    `rowspan=1000 colspan=1000` cell with 1 KB of text into ~1 GB.
    The on-disk schema is now compact: `ExtractedTable.cells` holds
    each declared cell once and `ExtractedTable.grid` is a 2D array
    of indices into it. A new `MAX_TOTAL_TEXT_BYTES` (32 MiB) byte
    budget bounds the total extracted text per run, independent of
    the existing `MAX_TOTAL_CELLS` slot budget, so a single hostile
    `<td>` cannot blow memory even at `colspan=1`. Pins:
    `a_1000x1000_span_with_1kb_text_completes_with_bounded_memory`
    (asserts JSON size / slot < 50 B — the duplicative shape ran
    ~1 KB / slot), and `massive_oversized_text_does_not_balloon_memory`
    (truncates a 100 MB `<td>` via the byte budget).
  - **Test-only switches are feature-gated.** The three
    `BrowserSessionConfig.test_only_*` fields and the
    `last_denied_urls` / `last_chrome_pid` / `set_handle_api_base_
    for_tests` accessors are now behind the
    `browser-session-test-hooks` cargo feature, which is NOT a
    dependency of `browser-session` and is never enabled by the CLI
    crate. A production `scitadel acquire-browser` binary has the
    fields non-existent at the type level, not merely unreachable
    at runtime. `Cdp::launch` is also now `pub(crate)` so the raw
    transport can only be opened through `save_opened`'s validated
    launch path. `last_denied_urls()` redacts to origin+path (no
    query strings) in the same accessor call.
- **The `patentsview` source works again**
  ([#268](https://github.com/vig-os/scitadel/issues/268)). USPTO paused
  its PatentSearch API on 2026-03-20 and `search.patentsview.org` no
  longer resolves, so every PatentsView search failed at the connection.
  The adapter now defaults to PatentRef
  (`https://patentref.io/api/v1/patent/`), an independent third-party
  API (not USPTO, free beta: US grants 1976+, no pre-grant publications,
  1,000 requests a month) that answers the same grammar. The endpoint is
  configurable with `[patentsview] base_url` or
  `SCITADEL_PATENTSVIEW_URL`; the base URL is validated at adapter build
  (https-only, with http allowed for loopback hosts) and an empty value
  falls back to the default. Error messages that echo a configured or
  redirect URL now print scheme + host (+ port) only — no `userinfo`,
  no path, no query — so a bearer token smuggled into any of those
  cannot ride into logs. The request also asked for `patent_kind`,
  which the grammar does not have (the kind code is `wipo_kind`) and
  which a strict server rejects with 400 `ERR_Q`; it now asks for
  `wipo_kind`. A 400's `X-Status-Reason` header is included in the
  error, and the missing-key hint no longer points at the retired
  PatentsView signup page. `build_adapters_with_field` takes a
  resolved `PatentsViewAdapterConfig` instead of a `&str patentsview_key`
  so the host-binding below can be enforced before any adapter is
  built. The reqwest client uses `redirect::Policy::none()` so the
  `X-Api-Key` cannot be replayed to a 3xx-nominated host, and a
  redirect is surfaced as an error naming only the `Location` origin.
  **Host-bound keys.** `scitadel auth login patentsview` now binds the
  stored key to a host (default `patentref.io`, overridable with
  `--host <host>`). The adapter refuses to send the key to any other
  host and names the binding in the error, so a repo-level
  `.scitadel/config.toml` committing a malicious `[patentsview]
  base_url` cannot replay a keychain-stored key to that host — the
  build fails and zero requests are made. An env-set
  `SCITADEL_PATENTSVIEW_KEY` is sent only when `base_url` also comes
  from the env or the default (never when it comes from the file).
  **Migration for pre-#268 users.** A previously stored
  `patentsview.api_key` has no host binding and is treated as a USPTO
  PatentSearch key (bound to `search.patentsview.org`, which was
  retired); the adapter therefore does NOT silently forward it to
  PatentRef — it refuses and tells the user to request a PatentRef
  key at `https://patentref.io/docs/migration.html` and re-run
  `scitadel auth login patentsview`. Running `auth login patentsview
  --host <mirror>` is the way to point the stored key at a
  PatentSearch-grammar mirror instead. Offline tests check every
  requested field against the grammar's field list, replay a recorded
  response, and cover the four host-binding cases (cross-host refusal
  with zero requests, matching host, legacy-unbound refusal with the
  migration message, and the storage round-trip of the binding).
- **MCP tools now accept the short IDs they print**
  ([#232](https://github.com/vig-os/scitadel/issues/232)). Every
  ID-accepting tool (`add_search_terms`, `save_assessment`,
  `assess_paper`, `prepare_assessment`, `prepare_batch_assessments`,
  `get_papers`, `export_search`, `summarize_search`, `get_paper`,
  `read_paper`, `get_annotated_paper`, `download_paper`,
  `get_references`, `get_citations`, `create_annotation`,
  `create_paper_note`, `reply_annotation`, `update_annotation`,
  `delete_annotation`, `list_annotations`, `list_unread`,
  `mark_seen`, `mark_thread_seen`, `toggle_star`, `set_star`,
  `rekey_paper`, plus the existing bib snapshot/verify/diff paths)
  now resolves a full id OR a unique short prefix through a single
  shared resolver, backed by indexed `id GLOB '<prefix>*'` lookups
  on the DB. Before, `create_question` / `list_questions` /
  `list_searches` printed 8-char `Id::short()` values that then
  bounced off exact `WHERE id = ?` lookups (`Question '<short>' not
  found.`), so an agent could not persist any assessments or search
  terms from a copy-pasted id. `create_question`, `list_questions`,
  `list_searches`, `get_papers`, and `prepare_batch_assessments` now
  additionally print the full 32-char id in every row so the id an
  agent copies works verbatim; ambiguous prefixes error with both
  candidate ids so the caller can disambiguate.
- **OpenAlex "exact title returns nothing relevant"**
  ([#210](https://github.com/vig-os/scitadel/issues/210)). Route with
  `--field title` (or `--field auto`) to escape the fulltext-relevance
  noise that made classic titles surface far below topically-adjacent
  hits. The pre-#210 default (`--field any`) is unchanged.
- **Rust toolchain pinned in `rust-toolchain.toml`**
  ([#229](https://github.com/vig-os/scitadel/issues/229)). `just lint` failed
  in a fresh `nix develop` while CI's Lint job passed: the flake shipped
  `clippy 1.95` (via `pkgs.rust-bin.stable.latest`, resolved against an April
  `rust-overlay` pin) but `crates/scitadel-mcp/src/server.rs` carries
  `#[allow(clippy::unused_async_trait_impl)]` — a lint introduced in
  `clippy 1.98` — and `-D warnings` promoted the resulting `unknown_lints`
  warning to an error. A `rust-toolchain.toml` at the repo root now pins
  `channel = "1.98.1"` and is the single source of truth for both the flake
  (`rust-bin.fromRustupToolchainFile`, shared by the dev shell and
  `packages.default`) and every repo-owned CI workflow (rustup on the runner
  reads the file automatically). Local and CI clippy can never diverge
  again; bump the file in a dedicated PR — see
  [`docs/RELEASING.md`](docs/RELEASING.md#rust-toolchain-bumps).

### Security

- **Untrusted-content boundary for text that came out of a document**
  ([#287](https://github.com/vig-os/scitadel/issues/287), part of
  [#253](https://github.com/vig-os/scitadel/issues/253) S2e; ADR-007 §1). A
  document's title is attacker-controlled — a PDF's `/Title`, a served page's
  `citation_title`, a `meta.json` figure caption, a `.caption.txt` sidecar — and
  this repo's TUI is a terminal application, so a crafted title could move the
  cursor, repaint the status column, or become a clickable link.
  `UntrustedText` (`scitadel_core::untrusted`) is the boundary: it carries a
  `Provenance` marker (`Ours` vs the document's own) so a consumer cannot mistake
  one for the other, and **its `Display` is the neutralised form** — terminal escape
  sequences (CSI, OSC including OSC 8 hyperlinks, DCS/APC strings, charset
  designations), control characters and invisible formatting characters (bidi
  overrides, zero-width characters, BOM) are stripped, whitespace is collapsed,
  and the length is capped. `{}` is therefore the safe way to render one, and
  `as_str()` is the only way to reach the raw string for matching, hashing or the
  manifest mirror. Applied at every render boundary that shows such text today:
  `scitadel scan`, `scitadel attach` and `acquire --from` (the identity lines that
  print both titles).
  Still open in #287, and **not** in this change: the reader's own provenance
  display, the TUI chrome that would show a title at all, and the `read_paper` MCP
  return wording (ADR-007 §5's envelope for the returned full text).

## [0.8.0](https://github.com/vig-os/scitadel/releases/tag/0.8.0) - 2026-09-24

### Added

- **Nix flake package** (#205). `packages.<system>.default` builds the
  `scitadel` binary (`buildRustPackage`, pinned toolchain, nix-provided
  OpenSSL/SQLite), so `nix run github:vig-os/scitadel` works and
  downstream flakes can install it declaratively. The package version is
  read from `Cargo.toml`, so it tracks every release bump.

### Changed

- **vigOS devkit scaffold upgraded 0.3.3 → 1.6.0** (#207). Delivery
  mode `direnv` (the repo-owned `flake.nix`/`.envrc` stay in charge of
  the dev shell) and workflow model `gitflow`; the stale 0.3.3-era
  `.devcontainer/` is pruned. The git-hook runner is now `prek` instead
  of `pre-commit` (added to the dev shell), the scaffolded `ci.yml`
  replaces the legacy container-CI wiring, and `just sync`/`test`/
  `format`/`update` in `justfile.project` are folded onto the cargo
  toolchain so the managed CI jobs are not silent no-ops.
- **Releases move from release-please to the devkit release train**
  (#207). `prepare-release.yml` → `release.yml` → `promote-release.yml`
  replace the release-please PR-merge flow, and `CHANGELOG.md` is now the
  hand-maintained input rather than generated output. Tags stay
  unprefixed `X.Y.Z`. The `cargo-workspace` version lockstep moves to
  `prepare-release-extension.yml` (`cargo set-version --workspace`), the
  crates.io publishability gate moves into `release-extension.yml`,
  `binaries.yml` now uploads into the still-draft Release on the final
  tag push, and `publish-crates.yml` publishes on `release: published`.
  See [`docs/RELEASING.md`](docs/RELEASING.md).
- `[openalex] api_key` in `config.toml` means the **API key** now, not
  the email (#212). Pre-0.8 configs still load: an address-shaped
  `api_key` is read as `email`. `scitadel init` writes
  `[openalex] email = "…"` and never writes the key to disk.
- `scitadel auth login` accepts piped stdin instead of requiring a tty,
  so credentials can be provisioned non-interactively.

### Removed

- **release-please and Dependabot configuration** (#207).
  `release-please.yml`, `release-please-config.json`,
  `.release-please-manifest.json`, `.github/dependabot.yml`,
  `docs/release-bot-setup.md`, `scripts/setup-release-bot.sh` and
  `scripts/setup-release-token.sh` are gone; Renovate is the devkit
  dependency path and the release-please App and PAT secrets are no
  longer read by anything.

### Fixed

- **OpenAlex API-key support** (#212). The adapter now sends
  `api_key=<key>` on every request — search, fetch-by-id, batch
  fetch-by-ids, `cited_by`/snowball and the download OA-location lookup.
  Keyless requests are metered against a shared per-IP daily budget and
  return `HTTP 429 … Insufficient budget` once it is spent, which made
  OpenAlex unusable. The key resolves from the secret store
  (`openalex.api_key`), `SCITADEL_OPENALEX_API_KEY`, or
  `[openalex] api_key` in `.scitadel/config.toml`. The email stays the
  polite-pool `mailto` under `openalex.email` /
  `SCITADEL_OPENALEX_EMAIL`, and `scitadel auth login openalex` now asks
  for both.
- **Credential store works on Linux** (#212). `scitadel auth login` no
  longer dies with `failed to run security CLI: No such file or
  directory` off macOS. The backend is picked at runtime: macOS
  Keychain via `security`, else the Secret Service via `secret-tool`
  (GNOME Keyring, KWallet, KeePassXC…), else a `0600` TOML file under
  the XDG config dir. `scitadel auth status` names the backend in use,
  and `SCITADEL_CREDENTIAL_BACKEND` overrides the choice. Secret values
  are never logged or echoed.
- **Adapter errors are no longer reported as `0 results`** (#212).
  `OpenAlexAdapter::search` never checked the HTTP status, so a 429 body
  parsed to an empty result list and printed `[+] openalex: 0 results`.
  Failures now surface as `[!] openalex: HTTP 429 Too Many Requests —
  <message>`, are recorded on the search run (so they show in
  `scitadel history`, the MCP `search` payload's new `failed_sources`
  field and as an export warning), and never displace the other
  sources' results.

### Security

- **Patched transitive dependencies** for open advisories, lockfile-only
  (semver-compatible): `openssl` 0.10.75 → 0.10.81 (several memory-safety
  advisories), `rustls-webpki` 0.103.9 → 0.103.15 (CRL panic DoS, name
  constraints), `rpassword` 7.4.0 → 7.5.4 (partial password reveal),
  `rand` 0.9.2 → 0.9.5 / 0.10.0 → 0.10.3 (unsound with a custom logger).
- **`rmcp` 0.17 → 3.4.1** (#215), clearing its advisories: DNS
  rebinding and a session-table leak in the Streamable HTTP server
  transport, OAuth resource-URI spoofing, and a header leak on
  cross-origin redirects. scitadel only runs the stdio server, so
  exposure was small. The MCP surface is unchanged (same 41 tools and
  schemas); only the internal Rust struct name is dropped from each
  tool's `inputSchema.title`.
- **ratatui 0.29 → 0.30, crossterm 0.28 → 0.29** (#215). ratatui 0.29
  pinned `lru` 0.12, affected by the `lru < 0.16.3` `IterMut`
  unsoundness advisory; 0.30 resolves `lru` 0.18. No visible change:
  layouts, themes, keybindings and the two-pane reader render the same.

## [0.7.0](https://github.com/vig-os/scitadel/compare/0.6.0...0.7.0) (2026-06-05)


### Features

- **annotations:** synthetic sentence_id for unanchored imported notes ([#158](https://github.com/vig-os/scitadel/issues/158)) ([#172](https://github.com/vig-os/scitadel/issues/172)) ([f83f054](https://github.com/vig-os/scitadel/commit/f83f0544d559d49225575657359e71f4e462dad8))
- **bib:** --strategy interactive + PromptResolver hook ([#170](https://github.com/vig-os/scitadel/issues/170)) ([bcbc75e](https://github.com/vig-os/scitadel/commit/bcbc75eb55e61927971629d1eac99dfd5ea50060)), closes [#161](https://github.com/vig-os/scitadel/issues/161)
- **bib:** ambiguous alias is a per-row failure, not a silent create ([#160](https://github.com/vig-os/scitadel/issues/160)) ([#164](https://github.com/vig-os/scitadel/issues/164)) ([d6c3140](https://github.com/vig-os/scitadel/commit/d6c31405060d674ce035bc1d6d1e31d35b7d75e3))
- **bib:** bib diff — entry-level structural diff ([#135](https://github.com/vig-os/scitadel/issues/135) sub-feature C of 3) ([#181](https://github.com/vig-os/scitadel/issues/181)) ([930c709](https://github.com/vig-os/scitadel/commit/930c709cd516a9f996fc8df81510eb274bc0a99b))
- **bib:** CSL-JSON 1.0.2 export + sidecar format discriminant ([#135](https://github.com/vig-os/scitadel/issues/135) sub-feature A of 3) ([#180](https://github.com/vig-os/scitadel/issues/180)) ([744482a](https://github.com/vig-os/scitadel/commit/744482a54859221925d484e1d42936a29d8ad4dd))
- **bib:** import surface — parser + matcher + merger + Zotero compat ([#134](https://github.com/vig-os/scitadel/issues/134), PR-A of 3) ([#153](https://github.com/vig-os/scitadel/issues/153)) ([91648f4](https://github.com/vig-os/scitadel/commit/91648f4464dd5f3c7771de0321b25c23b56caa75))
- **bib:** rekey escape hatch — CLI + MCP + audit log ([#134](https://github.com/vig-os/scitadel/issues/134), PR-B of 3) ([#154](https://github.com/vig-os/scitadel/issues/154)) ([66b1b41](https://github.com/vig-os/scitadel/commit/66b1b412b3588d8ee01dd16df02c3323a83697c3))
- **bib:** snapshot + verify + .scitadel-bib.lock sidecar ([#178](https://github.com/vig-os/scitadel/issues/178), [#132](https://github.com/vig-os/scitadel/issues/132) carry-over) ([#179](https://github.com/vig-os/scitadel/issues/179)) ([f2cb357](https://github.com/vig-os/scitadel/commit/f2cb3575e111ada4ffbd0077b6ba8adda0b85f54))
- **bib:** watch — debounced live snapshot with hash-and-skip ([#134](https://github.com/vig-os/scitadel/issues/134), PR-C of 3) ([#155](https://github.com/vig-os/scitadel/issues/155)) ([991ec35](https://github.com/vig-os/scitadel/commit/991ec359588218b235d593a1a40f1de33ba50e7f))
- create_paper_note — quote-less paper-level commentary ([#185](https://github.com/vig-os/scitadel/issues/185) PR4/5) ([#191](https://github.com/vig-os/scitadel/issues/191)) ([5449ab2](https://github.com/vig-os/scitadel/commit/5449ab2b18a124af00542de623d25be913a2ebd0))
- **mcp:** event-driven push — broadcast + subscribe_annotations ([#185](https://github.com/vig-os/scitadel/issues/185) PR3/5) ([#190](https://github.com/vig-os/scitadel/issues/190)) ([348993c](https://github.com/vig-os/scitadel/commit/348993c8239a22fe09a87901a1192b94083410c1))
- **mcp:** read_paper folds annotations by default ([#185](https://github.com/vig-os/scitadel/issues/185) PR1/5) ([#186](https://github.com/vig-os/scitadel/issues/186)) ([23d61ba](https://github.com/vig-os/scitadel/commit/23d61ba7c6c590415e601bfecfdc3036672cdc27))
- **papers:** paper_tags table for keyword-only Zotero imports ([#174](https://github.com/vig-os/scitadel/issues/174)) ([6408f91](https://github.com/vig-os/scitadel/commit/6408f9124bf5392b68f5ff08163f413dfd43d999))
- **tui:** consume unread state — badge, glyph, inbox, focus-leave ([#185](https://github.com/vig-os/scitadel/issues/185) PR2/5) ([#189](https://github.com/vig-os/scitadel/issues/189)) ([f04af29](https://github.com/vig-os/scitadel/commit/f04af29d9380cd22e7327ecb2cc6b9aa918fd0bb))
- **tui:** E keybind on Question Dashboard exports bibliography ([#182](https://github.com/vig-os/scitadel/issues/182)) ([d4bd08b](https://github.com/vig-os/scitadel/commit/d4bd08b43136c733665572995a0f1936695f117c))
- **tui:** light mode + auto-detect ([#137](https://github.com/vig-os/scitadel/issues/137), theme iter 2) ([#151](https://github.com/vig-os/scitadel/issues/151)) ([0cfd1e0](https://github.com/vig-os/scitadel/commit/0cfd1e0d81d5f04afc0df13b0dbaff4451191000))
- **tui:** OSC 11 background-color query for theme auto-detect (theme iter 3) ([#183](https://github.com/vig-os/scitadel/issues/183)) ([98e8b91](https://github.com/vig-os/scitadel/commit/98e8b91ff6b18b849e5ef3b2822e6edfb532b417))
- **tui:** runtime theme-toggle hotkey (theme iter 3) ([#184](https://github.com/vig-os/scitadel/issues/184)) ([b49507b](https://github.com/vig-os/scitadel/commit/b49507b44cc7fd2f420dfefbb1516eac9c62318b)), closes [#175](https://github.com/vig-os/scitadel/issues/175)
- **tui:** theme iter 2 residuals — list-themes, init prompt, toast, docs ([#137](https://github.com/vig-os/scitadel/issues/137)) ([#177](https://github.com/vig-os/scitadel/issues/177)) ([e06e413](https://github.com/vig-os/scitadel/commit/e06e41361f30d770738c7251173647a0a9fb17f7))


### Bug Fixes

- **ci:** release-please single-tag config ([#199](https://github.com/vig-os/scitadel/issues/199)) ([3e371d0](https://github.com/vig-os/scitadel/commit/3e371d0ee4272df252f919e3e146681eb696e80f))
- **db:** unicode-aware title+year matching ([#159](https://github.com/vig-os/scitadel/issues/159)) ([#171](https://github.com/vig-os/scitadel/issues/171)) ([dc069a7](https://github.com/vig-os/scitadel/commit/dc069a7d27172a797155e82e3924f1c40944fec5))
- **tui:** selection fidelity for two-pane reader ([#185](https://github.com/vig-os/scitadel/issues/185) PR5/5) ([#192](https://github.com/vig-os/scitadel/issues/192)) ([4f5638c](https://github.com/vig-os/scitadel/commit/4f5638c7ca4594510c16bcb9985b8447a22d358c))
- **tui:** serialize env-mutating theme tests ([#165](https://github.com/vig-os/scitadel/issues/165)) ([#169](https://github.com/vig-os/scitadel/issues/169)) ([20004e8](https://github.com/vig-os/scitadel/commit/20004e8242a11908b668c1555463446aed3a7c7b))

## [0.6.0] - 2026-04-24

The "actually read what you found" release. Closes the workflow gap
that motivated 0.6.0: agents and the TUI now agree on a stable
citation key, the Queue tab + Question Dashboard make multi-question
research navigable, and pressing `O` on any downloaded paper escapes
to your OS PDF viewer for the figure/math-heavy work that doesn't
survive plain-text extraction. `read_paper` is also materially better
on 2-column scientific PDFs via `pdftotext -layout` when available.

### Added

- **Layout-aware PDF text extraction** (#145). `read_paper` now prefers
  `pdftotext -layout -nopgbrk` (poppler) when on PATH, falling back to
  the existing `pdf-extract` crate when not. Two-column scientific
  papers come out in correct reading order instead of left/right
  interleaved; the response envelope includes an `Extractor:` line so
  downstream agents can tell which tier produced the text. No new
  mandatory dependency — pdftotext is already common via Homebrew /
  poppler-utils, and absence of it is transparent.
- **`O` keybind in TUI Detail overlay** (#144). Spawns the OS default
  viewer (`open` / `xdg-open` / `cmd /c start`) on `paper.local_path`
  for figure/math/table-heavy PDFs that don't survive plain-text
  extraction. Failures (no local file, exec error) surface in the
  task panel as a Failed row. Status bar now: `D: download | O: open
  externally | R: reader | n: new | J: focus`.
- **Stable BibTeX citation keys + deterministic export** (#132). Migration 009
  adds `papers.bibtex_key TEXT UNIQUE`. Algorithm lives in
  `scitadel-core::bibtex_key` (Better-BibTeX-style `{lastname}{year}{firstword}`,
  ASCII-folded via NFKD, `a`/`b`/`c` suffix on collision, tiebroken by
  paper UUID lexicographic). Keys are assigned on first encounter
  (backfill migration runs on every `Database::migrate`) and never
  recomputed — the freeze contract is what makes `\cite{muller2024quantum}`
  resolve tomorrow regardless of upstream metadata churn. `export_bibtex`
  now sorts alphabetically by key, uses fixed field order, NFC-normalised
  UTF-8, and emits a `algo_hash`-pinned header without timestamps so
  `git diff` on a committed `.bib` is meaningful. Algorithm-hash pinning
  test locks in the contract: any drift in the source fails CI loudly
  and forces an explicit migration. See [ADR-006](docs/decisions/ADR-006-2026-04-21-bibtex-key-algorithm.md).
  CLI surface (`scitadel bib export` / `snapshot` / `verify`), `.scitadel-bib.lock`
  sidecar, import and watch ship in 0.6.1 (#134) and 0.6.2 (#135).
- **Question Dashboard** (#133). New TUI overlay accessed via `Enter`
  on the Questions tab. Split pane: left 40% shows papers scored
  against the question, ranked by score DESC; right 60% shows the
  focused paper's rationale + abstract + metadata. `c` toggles a
  citation shortlist (persisted per `(question_id, reader)`) marked
  with `●`. `Enter` opens the focused paper in the existing detail
  overlay; `Esc`/`q` returns to Questions. Shortlist membership feeds
  `bib snapshot <question_id>` in 0.6.1 (#134). Migration 010 adds
  the `shortlist_members` table. MCP `get_question_dashboard` /
  `toggle_shortlist` / `list_shortlist` tools ship in a follow-up.
- **Dalton Dark theme + central `theme.rs` abstraction** (#136). TUI now
  pulls colours through semantic roles (`emphasis`, `muted`,
  `selection_bg`, `quote`, `info`, `success`, `warning`, `danger`, plus
  an 8-slot highlight palette) rather than hardcoding `Color::Yellow` /
  `Color::Rgb(...)`. Default palette is [Dalton
  Dark](https://github.com/gerchowl/dalton-colorscheme), a
  colourblind-friendly scheme tuned for deuteranopia and protanopia.
  Light mode and auto-detection ship in #137.

## [0.5.0] - 2026-04-21

The 2-pane workflow release. Combines the agent-side affordances
shipped under the 0.4.0 milestone (citation graph, MCP progress
notifications, rmcp 0.17 upgrade, annotations CRUD via TUI + MCP,
two-pane reader, get_annotated_paper, multi-selector resolver) with
the 0.5.0 milestone's affordance-gap closures (download-state column,
task-panel flush, star MCP tools, get_current_selection, SQLite
cross-process visibility) and the meta-pivot away from a bundled LLM
abstraction (#60/#61 closed as superseded) toward MCP-driven
2-pane workflow as the primary recommendation.

`Cargo.toml` workspace version is bumped 0.1.0 → 0.5.0 to align with
the changelog narrative; this is the first release where the on-disk
crate version actually matches the documented release. Earlier 0.2.x
and 0.3.x sections in this file are CHANGELOG-only milestones — no
git tags exist for them.

### Fixed

- **SQLite cross-process write visibility** (#121). Added `synchronous=NORMAL`
  to the WAL pairing (already had `journal_mode=WAL` and `busy_timeout=5000`)
  and a `cross_process_write_visible_within_one_redraw` integration test
  that opens two `Database` handles on the same file and verifies a write
  through one is visible through the other on the very next read. This is
  the property the 2-pane workflow (TUI in one pane, `scitadel mcp` in
  another) depends on — without it the TUI shows stale state after every
  agent-driven edit.
- **VHS tape PATH ordering** (#116). All 9 tapes now put
  `$PWD/target/release` before `$HOME/.cargo/bin` so a stale installed
  `scitadel` can no longer shadow the project build. This was the
  root cause of false-positive bug reports #114 and #115 — both
  symptoms (R reader not opening, status bar truncated) disappeared
  once the tape used the freshly built binary.

### Changed

- **TUI task panel flush policy** (#113). Done downloads auto-flush
  after 5 s, Failed after 30 s — long enough for the user to see the
  result, short enough that they don't crowd the panel. The 10-task
  cap now only evicts terminal tasks; an in-flight Queued or Running
  download is never dropped to make room. New `c` keybind clears all
  completed/failed tasks immediately (visible in the tab-mode status
  bar).
- **CI vhs gate now asserts distinct snapshots** (#116). After
  rendering each tape, the workflow checks that every tape declaring
  `N` `Screenshot` calls produced at least `N` PNGs and that they're
  not all byte-identical. This catches the dead-tape class of bugs
  where a tape was committed but never actually exercised the feature
  (the failure mode that hid #97's reader being unverified for two
  PRs).

### Added

- **MCP `get_current_selection`** (#122). The TUI publishes its
  current selection (active tab, open paper/search/question, focused
  annotation) to a singleton `tui_state` row on every focus change.
  Agents in the adjacent pane can now ask "what is the user looking
  at right now?" without the user pasting IDs. Result includes a
  `stale: bool` flag (true when the row is >60s old) so an agent can
  tell the TUI was closed. Migration 008. Dedup by selection key —
  no UPDATE traffic when the user isn't moving.
- **MCP star tools — `toggle_star`, `set_star`, `list_starred`** (#120).
  Closes the only TUI-only affordance gap so an agent in an adjacent
  pane (the recommended 2-pane workflow) can drive every state change
  the user can drive in the TUI. Trust-on-first-use `reader` identity,
  matching the existing annotation tools (#100). Audit logged.
- **Papers-table download-state column** (#112). Migration 007 adds
  `local_path`, `download_status`, and `last_attempt_at` columns to
  `papers`. The TUI Papers table renders a one-char symbol next to
  each row: blank (never tried), `↻` (in flight), `✓` (downloaded),
  `⊘` (paywalled / abstract-only), `✗` (failed). Both the TUI's
  `D` keybind and the `scitadel download` CLI persist the outcome
  back to the row so the symbol survives restarts. The in-flight
  symbol is derived from the live task list — no DB write while
  running.
- **MCP progress notifications** (#58). The `search`,
  `download_paper`, and `prepare_batch_assessments` tools now emit
  `notifications/progress` frames when the caller supplies a
  `progressToken` in the request `_meta`. Bracketing pattern: a
  start frame at progress=0 (with a human-readable message naming
  the operation), then a done frame at progress=total on success or
  with the error string on failure. Per-source / per-paper
  granularity is a follow-up that needs the orchestrator to thread a
  callback through each adapter loop. Built on the rmcp 0.17 upgrade
  that landed earlier in 0.4.0.
- **TUI two-pane annotation reader** (#97, iter 1). Toggled with `R`
  on the paper detail overlay: left pane renders the paper body
  (`full_text` if cached, else the abstract) with background-color
  highlights over annotated ranges, palette hashed by thread root_id
  so a thread keeps the same color on every render. Right pane
  threads root annotations + replies, focused row syncs with the
  highlight underline. `J` / `K` hop between highlights. Single-
  pane fallback message when no body text is available yet.
  Multi-line gutter bars and PDF overlay are deferred.
- **`PaperRepository::update_full_text`** + caching in
  `read_paper_tool` (#97 prep). The MCP read tool now persists the
  extracted text on first call so subsequent reads — including the
  new TUI reader — hit the DB instead of re-running pdf-extract.
  Failure to cache is non-fatal (extraction still returns).
- **TUI-native annotation create / edit / reply / delete** (#92,
  iter 3b of #49). New keybindings on the paper detail overlay:
  `n` opens a two-stage Create prompt (quote → note); `Shift+J`
  enters annotation focus mode; `e` edits the focused note inline;
  `r` opens a reply prompt; `d` opens a y/n delete confirmation.
  The state machine lives in
  `crates/scitadel-tui/src/views/annotation_prompt.rs` (pure, fully
  tested). $EDITOR integration + visual-mode char-range selection
  remain out of scope — see #97 for the two-pane reader.
- **Citation graph — iter 1** (#59). New OpenAlex helpers
  (`fetch_work_by_id`, `fetch_works_by_ids`, `fetch_cited_by`,
  `short_openalex_id`, `work_to_paper`) plus two MCP tools:
  - `get_references(paper_id)` — fetches the works this paper cites
    via OpenAlex's `referenced_works`, materialises each as a Paper
    row, and persists the citation edges. Source paper must have an
    `openalex_id`.
  - `get_citations(paper_id, limit?)` — fetches the works that cite
    this paper (`cites:` filter; default 25, capped at 200).
  Idempotent: existing papers upsert on the OpenAlex id, and the
  citation edge has a uniqueness constraint so re-runs are no-ops.
  TUI graph view + snowball orchestration (`snowball(seed_paper_ids,
  depth, stop_condition)`) ship in iter 2.
- **`sentence_id` + `normalize_sentence` in `scitadel-core`** (#96):
  SHA1 of NFKC-composed, lowercased, whitespace-collapsed sentence
  text. Spec pinned in [ADR-004](docs/decisions/ADR-004-2026-04-19-sentence-id-normalization.md).
- **MCP `get_annotated_paper`** (#95): one-call JSON of a paper +
  every live annotation anchored to it (with `parent_id` / `root_id`
  for thread reconstruction and the full anchor incl.
  char_range/quote/prefix/suffix/sentence_id/source_version/status).
  Replaces `get_paper` + `list_annotations` for agents that reason
  over offsets.
- **VHS coverage for CLI search + question subcommands** (#99): two
  new tapes (`tests/vhs/cli-search.tape`,
  `tests/vhs/cli-question-workflow.tape`) plus a `Shift+Tab`
  (BackTab) + `d`/`u` page-scroll addition to `tui-launch.tape` to
  close the gaps flagged in the 0.4.0 coverage audit.

### Changed

- **rmcp upgrade 0.1.5 → 0.17** (#58 prep). Mechanical rewrite of
  `crates/scitadel-mcp/src/server.rs` against the new `tool_router`
  macro: each tool is a method with a `Parameters<T>` extractor;
  `ToolRouter<Self>` field on the server; `ServerHandler` delegates
  via `#[tool_handler]`. Per-param structs added for tools that
  used `#[tool(param)]` in 0.1.5. Behaviour unchanged — every
  existing tool still works the same — but the new API unlocks the
  `Peer<RoleServer>` extractor that #58 (MCP progress notifications)
  will use as a follow-up. Workspace `schemars` bumped 0.8 → 1 to
  match rmcp 0.17's transitive dep.
- **MCP tool-signature + return-shape consistency pass** (#98):
  - `add_search_terms.query_string` is now `Option<String>` to match
    its description (was a required `String` clients couldn't omit).
  - Every MCP tool description now telegraphs its return shape
    (`Returns: JSON` / `Returns: text`); enforced by a new style test
    in `crates/scitadel-mcp/src/server.rs`.
  - `get_assessments` description now says "at least one of paper_id
    or question_id is required" — the handler error is unchanged.
  - `list_annotations` description now states paper_id is required and
    cross-paper listing is not yet implemented (matches the schema +
    handler).
  - `prepare_assessment` and `get_rubric` cross-reference each other
    so an LLM doesn't redundantly fetch the rubric twice.
- **Annotation anchor resolver** (#96): completes the four-step
  W3C-style pipeline shipped half-done in 0.3.0. Adds
  prefix/suffix-based disambiguation for repeated quotes, sliding-
  window fuzzy match (Jaro-Winkler ≥ 0.9 default; tunable via
  `resolve_anchor_with_threshold`), sentence-id fallback, and
  bounds-checking on `char_range` so malformed rows return
  `Orphan` instead of panicking.
- **MCP annotation tool descriptions** (#100): `create_annotation`,
  `reply_annotation`, `update_annotation`, `delete_annotation`, and
  `list_unread` now flag trust-on-first-use author identity (real auth
  ships with the Phase-5 Dolt sync layer) and the wall-clock-based
  read-receipt race window (`seen_at < updated_at`). Every annotation
  write now emits a `tracing::info!` audit record (op + ids + author).

### Removed

### Fixed

### Security

## [0.3.0] - 2026-04-19

Agent DX polish + annotations. 14 PRs merged to `dev` under a
loop-driven autonomous execution session (ADR-003). Everything behind
the VHS coverage gate and the existing Rust CI bar.

Note on scope: #58 (MCP progress notifications) was deferred to 0.4.0
after discovering rmcp 0.1.5's tool macro doesn't inject a `Peer`
reference into handlers — see ADR-003 for the rationale.

### Added

- **MCP `list_sources`** (#54): per-source metadata (name, description,
  required credential fields, configured-in-this-env flag, rate-limit
  hint) so agents can introspect instead of guessing.
- **MCP `summarize_search`** (#53): one-call JSON digest of every
  paper in a search with truncated abstracts, saves N round-trips.
- **MCP `get_rubric`** (#56): cacheable access to the static scoring
  rubric so agents don't pay for it per-paper via
  `prepare_assessment`.
- **MCP `search` returns structured JSON** (#55): per-source
  `status / result_count / latency_ms / error` alongside a
  `summary` string for back-compat with human readers.
- **MCP `find_similar_searches`** (#57): FTS5 (porter + unicode61)
  over stored query strings; backed by new migration 006 with a
  trigger-based sync. FTS5-operator sanitizer so arbitrary user
  input doesn't raise syntax errors.
- **Annotations** (#49) — shipped across 5 iterations:
  - **iter 1 — data model + schema**: `annotations` +
    `annotation_reads` tables (migration 005), W3C-style multi-
    selector anchor (position, quote + context, sentence-id),
    threaded replies, soft-delete tombstones.
  - **iter 2 — repo + anchoring resolver**:
    `SqliteAnnotationRepository` with CRUD + thread loading;
    `resolve_anchor` tries position → quote-substring → orphan
    (fuzzy + sentence-id deferred to 3b).
  - **iter 3 — TUI view-only rendering**: annotations listed in
    the paper detail overlay; threaded replies indented.
  - **iter 4 — MCP CRUD**: `create_annotation`, `reply_annotation`,
    `update_annotation`, `delete_annotation`, `list_annotations`.
    Author identity is mandatory on writes.
  - **iter 5 — read receipts**: `mark_seen`, `mark_thread_seen`,
    `list_unread`. Edits auto-resurface rows as unread.
- **ADR-003** — 0.3.0 execution tracker + decision log.

### Changed

- **`search` tool response shape** is now JSON (still carries a
  `summary` string for back-compat). External clients that parsed
  the old string should read `summary` or pivot to the structured
  fields.
- `get_papers_tool` + `prepare_batch_assessments_tool` now use
  `truncate_abstract` (char-safe) instead of the byte-slice
  `&s[..300]` that panicked on non-ASCII content.
- `list_sources` OpenAlex credential field renamed from `email` to
  `polite_pool_email` to match how config actually stores it.

### Removed

- Python-era release workflows (`release.yml`, `release-core.yml`,
  `release-publish.yml`, `release-extension.yml`,
  `prepare-release.yml`, `promote-release.yml`) — all superseded by
  the Rust-native `binaries.yml` + `publish-crates.yml` shipped in
  0.2.0.

### Deferred to later milestones

- **MCP progress notifications (#58)** — 0.4.0. Waits for rmcp
  upgrade or custom tool-handler wrapper.
- **TUI-native annotation create/edit/delete (#92)** — 0.4.0.
  MCP CRUD covers it for now.
- **Fuzzy anchor matching + sentence-id resolver** — follow-up
  once the TUI surfaces orphans.
- **`get_annotated_paper` composite endpoint** — waits for the
  two-pane reader design.

## [0.2.0] - 2026-04-18

Onboarding and reading workflow. Eight PRs, every UX/TUI change backed
by a VHS tape, CI gate prevents future UI work from skipping tapes.

Note on original scope: #49 annotations is deferred to 0.3.0 — it is
an architectural effort (multi-selector anchoring, threaded replies,
two-pane reader, full MCP CRUD) that benefits from its own focused
release rather than being rushed alongside the onboarding work.

### Added

- **`scitadel init` wizard** (#47): interactive first-run setup with
  prompts for email + sources, non-interactive `--yes` mode, writes
  `config.toml`, migrates the DB, prints a ready-to-run sample query.
- **Star papers in the TUI** (#48, v1): `s` toggles a per-reader ★ flag
  on the Papers tab. New `paper_state` table scoped by reader; the
  schema already has `to_read` / `read_at` columns for the upcoming
  Queue tab in a follow-up.
- **Institutional-access hint on paywalled downloads** (#50): when
  `AccessStatus::Paywall` is detected, the task panel shows the live
  publisher URL + a note that an institutional IP range may grant
  access. Gated by `UiConfig.show_institutional_hint` (default on).
- **OFFLINE indicator** (#51, v1): startup network probe; yellow bold
  `[OFFLINE]` in the status bar when the probe fails. Reads continue
  to work from local SQLite. `SCITADEL_FORCE_OFFLINE=1` env var
  bypasses the probe for testing.
- **Prebuilt binaries** (#64): new `binaries.yml` workflow builds
  scitadel-cli on linux-x64 + macos-x64 + macos-arm64 on every semver
  tag push, tarballs + SHA256 sums attached to the GitHub Release.
- **Crates.io publishing pipeline** (#65): `publish-crates.yml`
  dry-runs metadata on every PR, sequential live-publish on tag
  push in dependency order (core → db → adapters → scoring → export
  → mcp → tui → cli). Requires `CARGO_REGISTRY_TOKEN` secret.
- **VHS walkthrough-tape harness** (#62): `tests/vhs/` + `just vhs`
  recipes + CI workflow that installs vhs on ubuntu, runs every tape
  on PR/push, uploads snapshots as artifacts. Coverage gate: PRs that
  touch TUI/CLI source must add or update a tape (or include
  `[tape-exempt: <reason>]` in a commit).

### Changed

- Every merged UX/TUI PR in this release ships with a VHS tape. Any
  future PR that misses the gate will be blocked by CI.

### Deferred

- **Annotations** (#49) — threaded notes, read receipts, multi-selector
  anchoring, two-pane reader. Moved to 0.3.0.
- **Reading queue: `r`/`R` keybindings + Queue tab** — data model exists;
  UI is a follow-up.
- **Offline retry queue** — the indicator ships; queued retries don't.

## [0.1.0] - 2026-04-18

Initial release. Rust workspace implementing the scitadel MVP: federated
scientific literature search with structured storage and retrieval/assessment
tooling across CLI, MCP server, and TUI surfaces.

### Added

- **Core domain** (`scitadel-core`): paper / search / question / assessment
  models, keychain + env-var credential resolution, strict DOI validation and
  canonicalization.
- **SQLite persistence** (`scitadel-db`): schema + migrations, deduplication on
  DOI / OpenAlex / arxiv identifiers, upsert with conflict resolution (#40).
- **Source adapters** (`scitadel-adapters`): PubMed, arXiv, OpenAlex,
  INSPIRE-HEP, EPO OPS, PatentsView, Lens. Paper download chain (arxiv →
  OpenAlex → Unpaywall → publisher HTML) with paywall detection.
- **Scoring** (`scitadel-scoring`): Claude API scorer for automated relevance
  assessment.
- **Export** (`scitadel-export`): BibTeX, JSON, CSV.
- **CLI** (`scitadel-cli`): `search`, `history`, `export`, `download`, `score`,
  `auth`, `tui`, `mcp` subcommands.
- **MCP server** (`scitadel-mcp`): 14 tools for agent-driven literature
  workflows, including `search`, `get_papers`, `assess_paper`,
  `prepare_assessment`, `download_paper`, `read_paper`.
- **TUI** (`scitadel-tui`): ratatui-based browser with Searches / Papers /
  Questions tabs, async download task panel, paper reader, vim-ish keybindings.
- **Nix flake + direnv** reproducible devshell.
- **vig-os/devcontainer 0.3.3** workflow/release standards.
- **Dual-license**: MIT OR Apache-2.0.

### Known limitations

- No citation graph / snowball (planned for 0.4.0, see #59).
- No in-TUI annotations (planned for 0.2.0, see #49).
- No prebuilt binaries; install via `cargo install --path crates/scitadel-cli`
  (cargo-dist tracked in #64).
- Not yet published to crates.io (tracked in #65).

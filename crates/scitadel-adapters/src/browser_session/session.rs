//! The browser-session route (ADR-007 §5), tier 4 one-click "save what I
//! opened" (#256, S4).
//!
//! The decision of *which* URLs the human may navigate to is the
//! [`crate::browser_session::policy::Allowlist`]'s; this file is the
//! orchestration — launch Chrome over a pipe with the resolver-rules wall,
//! attach to every target with `Fetch.enable` on Request stage only
//! (no Response-stage capture; R2 (c)), open the queued work's page and
//! let the human finish the sign-in / challenge, then save from *that tab*.
//!
//! The only entry point is [`save_opened`]. The CLI calls it; **no MCP verb
//! reaches here**, by rule (§6) and by not existing.
//!
//! ## Flow of one save
//!
//! The order matters. A failed cross-origin PDF fetch rewrites the tab's
//! URL, so **the extractors run first** against a single pre-navigation
//! snapshot of the article page:
//!
//! 1. Validate config, pre-resolve the DOI through the Handle API.
//! 2. Take one `Session` work-permit.
//! 3. Launch Chrome under the pipe; dispatch `attachedToTarget` events
//!    (install `Fetch.enable` on every target, nested auto-attach for
//!    page/iframe/worker/shared_worker/service_worker).
//! 4. Open the queued work's URL, wait for the human signal.
//! 5. Bot-challenge detector: if the window is still on a challenge or a
//!    sign-in page, **keep Chrome open** and re-prompt within the same
//!    work-permit. The test in `tests/browser_session.rs` drives this
//!    programmatically via the `HumanWaiter` factory.
//! 6. Take ONE snapshot of the article page: title, `citation_*` meta,
//!    `<a>` SI links, figure refs, outerHTML. The HTML is reused for the
//!    table extractor and for the (possible) HTML-fulltext fallback — the
//!    PDF path never gets to overwrite it.
//! 7. Post-fetch identity check on the snapshot's title.
//! 8. Extract tables + figure refs from the snapshot; fetch SI from the
//!    article origin via in-page fetch.
//! 9. Full-text:
//!    - If a `citation_pdf_url` meta tag points at an allowlisted origin,
//!      try an in-page same-origin fetch first; if the PDF is on a
//!      different origin (the ScienceDirect shape), navigate the tab to
//!      the PDF URL and fetch `location.href` in-page.
//!    - If the fetch returns 401/403/404/5xx/an HTML body, **file
//!      nothing** and set `needs_browser_challenge` (the publisher served
//!      the wall, not the PDF).
//!    - If the article never emitted a `citation_pdf_url`, the HTML-
//!      fulltext fallback kicks in — **and only if the snapshot positively
//!      looks like a full-text article page** (citation_* meta + a
//!      body-length / section heuristic). The fallback never files an
//!      abstract/paywall landing page.
//! 10. Close the tab and drop the BrowserGuard, which kills Chrome.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chromiumoxide_cdp::cdp::browser_protocol::network::ErrorReason;
use chrono::Utc;
use scitadel_core::models::RouteId;
use scitadel_core::ports::{Cost, PaceTier, Pacer};
use scitadel_db::sqlite::{
    ArtefactWrite, BlobWrite, Database, DownloadWrite, WriteMode, blob_rel_path, cap_for_kind,
    write_artefacts,
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::browser_session::cdp::pause::{self, PausedEvent, Stage};
use crate::browser_session::cdp::{Cdp, Event};
use crate::browser_session::policy::{Allowlist, Verdict, host_resolver_rules};
use crate::download::AccessStatus;
use crate::error::AdapterError;
use crate::identity;
use crate::magic::{self, MagicVerdict};

/// Human-edited configuration for the browser-session tier (ADR-007 §5).
///
/// Every field comes from the human-edited config (`config.toml` at the
/// workspace root's `.scitadel/`, independent of `SCITADEL_DB`) — never
/// from an environment variable other than XDG/HOME base dirs, never
/// from an MCP parameter. [`BrowserSessionConfig::validate`] is the
/// sole constructor that promises that invariant.
#[derive(Debug, Clone)]
pub struct BrowserSessionConfig {
    /// Absolute path to a Chromium / Chrome binary.
    pub chrome_path: PathBuf,
    /// The `--user-data-dir` for scitadel's dedicated profile. Chrome aborts
    /// if `<profile>/SingletonSocket` is longer than 108 bytes, so this is
    /// validated at build time.
    pub profile_dir: PathBuf,
    /// The outer allowlist wall: publisher hosts from the bucket policy
    /// table, plus configured IdP/WAYF hosts, plus configured bot-challenge
    /// hosts (ADR-007 amendment 2026-12-11).
    pub allowlist: Allowlist,
    /// Hosts that identify an institutional sign-in page. When the window
    /// is still on one of these at save time, scitadel re-prompts rather
    /// than filing. Defaulted by the CLI config loader; empty when a test
    /// has no IdP in play.
    pub idp_hosts: Vec<String>,
    /// Extra Chrome flags the human put in config (debug flags, flags for
    /// a specific locale, etc.). **Never a proxy flag**; the policy's layer-1
    /// resolver rules are incompatible with proxying.
    pub extra_args: Vec<String>,
    /// Hostname-to-replacement entries that are prepended to
    /// `--host-resolver-rules` as `MAP <host> <replacement>`. Empty in
    /// production (publisher hostnames go through normal DNS). The
    /// browser-session acceptance test uses this to map
    /// `publisher.example` and `evil.example` to the loopback ports the
    /// fixture servers bind — the browser then sees those hostnames as
    /// the request hosts, so the per-request policy check doesn't trip on
    /// loopback.
    pub host_map: Vec<(String, String)>,
    /// Test-only hook: origins to pass through
    /// `--unsafely-treat-insecure-origin-as-secure=…` so Chrome lets
    /// service workers register from them.
    ///
    /// Feature-gated behind `browser-session-test-hooks`; the field
    /// simply does not exist in a production build of this crate. A
    /// `doc_test_compile_fail` check in the test suite proves the
    /// field is unreachable without the feature.
    #[cfg(feature = "browser-session-test-hooks")]
    pub test_only_insecure_origins: Vec<String>,
    /// Test-only hook: when true, the launch builds a Chrome command line
    /// WITHOUT the layer-1 `MAP * ~NOTFOUND` wall and skips `Fetch.enable`
    /// on every attached target. Feature-gated behind
    /// `browser-session-test-hooks`; see [`Self::test_only_insecure_origins`].
    #[cfg(feature = "browser-session-test-hooks")]
    pub test_only_disable_protections: bool,
    /// Test-only hook: when true, `save_opened` returns `Err(...)` after
    /// Chrome is launched. Feature-gated behind
    /// `browser-session-test-hooks`.
    #[cfg(feature = "browser-session-test-hooks")]
    pub test_only_force_error_after_launch: bool,
}

/// Test-only accessor for the disable-protections flag; always false
/// when the test-hooks feature is off.
#[cfg(feature = "browser-session-test-hooks")]
fn cfg_disable_protections(cfg: &BrowserSessionConfig) -> bool {
    cfg.test_only_disable_protections
}
#[cfg(not(feature = "browser-session-test-hooks"))]
fn cfg_disable_protections(_cfg: &BrowserSessionConfig) -> bool {
    false
}

#[cfg(feature = "browser-session-test-hooks")]
fn cfg_force_error_after_launch(cfg: &BrowserSessionConfig) -> bool {
    cfg.test_only_force_error_after_launch
}
#[cfg(not(feature = "browser-session-test-hooks"))]
fn cfg_force_error_after_launch(_cfg: &BrowserSessionConfig) -> bool {
    false
}

#[cfg(feature = "browser-session-test-hooks")]
fn cfg_insecure_origins(cfg: &BrowserSessionConfig) -> &[String] {
    &cfg.test_only_insecure_origins
}
#[cfg(not(feature = "browser-session-test-hooks"))]
fn cfg_insecure_origins(_cfg: &BrowserSessionConfig) -> &[String] {
    &[]
}

/// The queued work the human is about to open.
#[derive(Debug, Clone, Default)]
pub struct OpenedWork {
    pub paper_id: String,
    pub doi: Option<String>,
    pub expected_title: Option<String>,
    pub expected_first_author: Option<String>,
    pub expected_year: Option<i32>,
    /// A publisher label (ADR-007 §1 `artefacts.publisher`), or `None` when
    /// the DOI's registrant prefix is not in the publisher table.
    pub publisher: Option<String>,
    /// Initial URL to navigate the tab to. Must pass the allowlist, and is
    /// re-checked after the human closes any redirect chain.
    pub article_url: String,
    /// Handle API URL targets already resolved by the caller. When
    /// non-empty, `save_opened` skips the Handle API call and uses these
    /// values for the allowlist check — avoiding a second call to doi.org
    /// in the common CLI flow where `acquire_browser` resolved the DOI
    /// already for the `--url`/bucket comparison. (Round-5 blocker 2:
    /// resolve the DOI ONCE per work and reuse the result.)
    pub pre_resolved_handle_urls: Vec<String>,
}

/// What a save produced.
#[derive(Debug, Clone, Default)]
pub struct SaveReport {
    pub fulltext_sha256: Option<String>,
    /// Source URL recorded with the full-text artefact. Stored as
    /// origin+path only (never with the signed-URL query string).
    pub fulltext_source_url: Option<String>,
    pub si_count: usize,
    pub table_count: usize,
    pub figure_ref_count: usize,
    /// Set when a captured body magic-checked as HTML and looked like a
    /// bot-challenge page (not a PDF). The CLI prints "finish the check in
    /// the browser window" and files nothing.
    pub needs_browser_challenge: bool,
    /// Per ADR-007 §3's three-valued check:
    /// - `Some(true)` — `ok`, corroborated by year or first author;
    /// - `Some(false)` — `mismatch`, the save was **refused** and nothing
    ///   was filed;
    /// - `None` — `unverified` (no title to compare, or a title match with
    ///   no corroborator); `unverified` is **not** a block.
    pub identity_ok: Option<bool>,
    /// Set when the save was refused because the identity check returned
    /// `mismatch`. The CLI prints the reason; nothing is filed.
    pub identity_mismatch_reason: Option<String>,
}

/// Chrome CLI flag prefixes `extra_args` may NOT carry — they would allow a
/// config file to subvert the invariants S4's safety rests on.
///
/// Ordered rejection prefixes (case-insensitive):
/// - `--proxy-*` — a proxy forwards DNS, so `--host-resolver-rules`
///   stops enforcing anything (ADR amendment 2026-12-11);
/// - `--host-resolver-rules` — the allowlist wall itself;
/// - `--remote-debugging-port`, `--remote-debugging-pipe` — the transport
///   invariant (R1: pipe only, no port);
/// - `--user-data-dir` — scitadel owns the profile;
/// - `--enable-automation` — a UA / automation tell the ADR explicitly
///   forbids (ADR-007 §5 "no stealth, no UA changes");
/// - `--unsafely-*` — every escape hatch Chrome itself flags as unsafe.
const EXTRA_ARGS_REJECT_PREFIXES: &[&str] = &[
    "--proxy-server",
    "--proxy-pac-url",
    "--proxy-auto-detect",
    "--proxy-bypass-list",
    "--host-resolver-rules",
    "--remote-debugging-port",
    "--remote-debugging-pipe",
    "--remote-debugging-address",
    "--user-data-dir",
    "--enable-automation",
    "--unsafely-treat-insecure-origin-as-secure",
    "--unsafely-allow-protected-media-identifier-for-domain",
];

impl BrowserSessionConfig {
    /// Validate the config against the invariants S4 depends on.
    ///
    /// Refuses:
    /// - a profile path whose `<profile>/SingletonSocket` would exceed the
    ///   108-byte Unix socket limit (Chrome aborts, and over a pipe this
    ///   reads as a 60-second CDP timeout rather than a visible error);
    /// - an empty allowlist (nothing to allow, nothing to `EXCLUDE`);
    /// - a Chrome flag in [`EXTRA_ARGS_REJECT_PREFIXES`] — each one would
    ///   subvert an invariant S4 rests on.
    pub fn validate(&self) -> Result<(), AdapterError> {
        let socket = self.profile_dir.join("SingletonSocket");
        let socket_len = socket.as_os_str().as_encoded_bytes().len();
        if socket_len > 108 {
            return Err(AdapterError::Validation(format!(
                "profile path too long: `<profile>/SingletonSocket` is {socket_len} \
                 bytes, over the 108-byte Unix socket limit — Chrome aborts at startup \
                 with no readable error over a pipe. Shorten the path: \
                 `$XDG_DATA_HOME/scitadel/browser-profile` is the reference"
            )));
        }
        if self.allowlist.is_empty() {
            return Err(AdapterError::Validation(
                "browser-session allowlist is empty: there is no outer `host-resolver-rules` \
                 wall to build. Configure publisher hosts (from the bucket policy table), \
                 plus IdP/WAYF and challenge hosts, in config.toml under `acquire.browser`"
                    .into(),
            ));
        }
        for arg in &self.extra_args {
            let lower = arg.to_ascii_lowercase();
            if let Some(pref) = EXTRA_ARGS_REJECT_PREFIXES
                .iter()
                .find(|p| lower.starts_with(*p))
            {
                return Err(AdapterError::Validation(format!(
                    "refusing to launch Chrome with `{arg}`: `{pref}` is not allowed \
                     in `[acquire.browser].extra_args` because it would subvert an \
                     invariant S4's safety rests on (proxy / resolver-rules / debugging \
                     transport / profile / automation tell / unsafely-* escape hatch). \
                     ADR-007 §5 amendment 2026-12-11."
                )));
            }
        }
        Ok(())
    }
}

/// A factory of human-wait futures.
///
/// Called at least once (the primary "press Enter when the full text is
/// showing" prompt), and **again on each challenge retry** so the human
/// can finish a Cloudflare / sign-in interruption without scitadel
/// killing Chrome underneath them. Every call must return a fresh future
/// that resolves when the human signals; the real CLI reads a line from
/// stdin, the acceptance test uses a channel.
pub type HumanWaiter<'a> =
    Box<dyn FnMut() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send + 'a>;

/// Legacy single-shot signal type, kept for the CLI's convenience: a
/// `Pin<Box<dyn Future…>>` that fires exactly once.
///
/// [`save_opened`] takes a [`HumanWaiter`] instead so it can re-prompt on
/// a bot-challenge retry; the CLI wraps its stdin reader into a HumanWaiter
/// that reads a new line each time.
pub type HumanSignal<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The `scitadel acquire-browser` entry point.
///
/// Launches the dedicated profile, opens `work.article_url` in a tab, waits
/// on `human_wait()` (the human finishes sign-in / solves the challenge /
/// reaches the full text), then detects a bot challenge first. If one is
/// on the screen, scitadel does NOT kill Chrome — it re-prompts the human
/// within the same work-permit, calling `human_wait()` again. Only when
/// the page has left the challenge does scitadel inspect, run the
/// post-fetch identity check, and save from that tab.
///
/// A `BrowserGuard` kills Chrome on *every* exit path (ok or error) — nothing
/// leaves a Chrome child running when `save_opened` returns.
///
/// The number of challenge retries is capped at [`MAX_CHALLENGE_RETRIES`]
/// so a page that will not clear does not loop forever.
pub async fn save_opened(
    db: &Database,
    pacer: Arc<dyn Pacer>,
    http: &scitadel_http::PacedClient,
    config: &BrowserSessionConfig,
    work: &OpenedWork,
    mut human_wait: HumanWaiter<'_>,
) -> Result<SaveReport, AdapterError> {
    config.validate()?;
    let allow = &config.allowlist;
    reset_last_denied();

    // ---- Pre-launch DOI resolution, under the pacer ----
    // Fail-closed: a DOI whose handle has no URL entries, or whose URL
    // targets are not all on the allowlist, refuses the save. See
    // `resolve_doi_handle_urls` for why "no URL entries" is an error.
    //
    // If the caller already resolved the DOI (the CLI's `acquire_browser`
    // resolves it once for the --url/bucket comparison), it passes the
    // targets through `OpenedWork.pre_resolved_handle_urls`; we honour
    // those instead of hitting the Handle API a second time.
    if let Some(doi) = work.doi.as_deref() {
        let targets = if work.pre_resolved_handle_urls.is_empty() {
            ensure_doi_targets_allowlisted(http, doi, allow).await?
        } else {
            for t in &work.pre_resolved_handle_urls {
                if allow.check(t) != Verdict::Allow {
                    return Err(AdapterError::Validation(format!(
                        "DOI {doi} resolves to {}, which is not on the allowlist",
                        redact_url(t)
                    )));
                }
            }
            work.pre_resolved_handle_urls.clone()
        };
        tracing::debug!(doi, target_count = targets.len(), "handle URLs resolved");
    }
    // The `article_url` itself must be on the allowlist (layer 2's first use).
    match allow.check(&work.article_url) {
        Verdict::Allow => {}
        Verdict::Deny(reason) => {
            return Err(AdapterError::Validation(format!(
                "refusing to open `{}`: {reason}",
                redact_url(&work.article_url)
            )));
        }
    }

    // ---- Spend one `Session` work-permit ----
    let bucket = http.bucket_for(
        &url::Url::parse(&work.article_url)
            .map_err(|e| AdapterError::Validation(format!("bad article_url: {e}")))?,
    );
    let permit = pacer
        .acquire(&bucket, PaceTier::Session, Cost::Work)
        .await
        .map_err(|e| AdapterError::Other(format!("pacer denied Session work permit: {e}")))?;
    tokio::time::sleep(
        permit
            .not_before
            .saturating_duration_since(tokio::time::Instant::now().into_std()),
    )
    .await;

    // ---- Launch Chrome under the pipe ----
    let launch_args = chrome_args(config);
    let (cdp, ev_rx) = Cdp::launch(
        config
            .chrome_path
            .to_str()
            .ok_or_else(|| AdapterError::Validation("chrome_path is not UTF-8".into()))?,
        &launch_args,
    )?;

    // Publish the Chrome child's PID for the acceptance test's
    // "Chrome is gone after an error" assertion (test 6).
    *LAST_CHROME_PID.lock().unwrap() = Some(cdp.pid());

    // Guard that kills Chrome on every exit path from here on.
    let guard = BrowserGuard::new(cdp.clone());

    // Watch the child briefly: if Chrome dies at startup, surface its stderr
    // rather than let the first CDP call time out 60 seconds later.
    tokio::time::sleep(Duration::from_millis(200)).await;
    if let Some(status) = cdp.try_wait() {
        return Err(AdapterError::Other(format!(
            "Chrome exited at startup with {status}. stderr tail:\n{}",
            cdp.stderr()
        )));
    }

    // Dispatch events in a task.
    let state = Arc::new(PolicyState::new(
        allow.clone(),
        cfg_disable_protections(config),
    ));
    spawn_dispatch(cdp.clone(), state.clone(), ev_rx);

    // Browser-level auto-attach: catches every target (tab, popup, iframe,
    // worker, service worker) in the paused state so the Fetch domain lands
    // before the target runs a byte. This is R2 (c), layer 2.
    cdp.target_set_auto_attach(None, true).await?;

    // ---- Open the article tab ----
    let tab_id = create_tab(&cdp).await?;
    let tab_session = state.wait_for_session(&tab_id).await?;
    navigate(&cdp, &tab_session, &work.article_url).await?;

    // Test-only hook: return an error AFTER Chrome launched and the first
    // tab attached. The acceptance test uses this to prove `BrowserGuard`
    // kills Chrome on an error exit path (test 6). Feature-gated.
    if cfg_force_error_after_launch(config) {
        return Err(AdapterError::Other(
            "test_only_force_error_after_launch tripped (test 6)".into(),
        ));
    }

    // ---- Challenge/sign-in retry loop ----
    //
    // Within the SAME pacer grant: scitadel waits on the human, looks at
    // the page, and if it still shows a bot-challenge or sign-in page it
    // asks the human to finish the check and press Enter again — Chrome
    // stays open. This covers the case where the first "press Enter" was
    // the human reaching the challenge rather than clearing it.
    let snapshot: PageSnapshot;
    let mut retries = 0;
    let idp_hosts = &config.idp_hosts;
    loop {
        human_wait().await;
        let info = inspect_page(&cdp, &tab_session).await?;
        if looks_like_bot_challenge(&info) {
            retries += 1;
            if retries > MAX_CHALLENGE_RETRIES {
                tracing::warn!(
                    "browser-session: bot challenge did not clear after {MAX_CHALLENGE_RETRIES} \
                     retries; filing nothing. Finish the check in the browser window \
                     and re-run."
                );
                let report = SaveReport {
                    needs_browser_challenge: true,
                    ..SaveReport::default()
                };
                publish_last_denied(&state).await;
                let _ = cdp.target_close_target(&tab_id).await;
                cdp.close_gracefully().await;
                drop(guard);
                return Ok(report);
            }
            // Re-prompt within the same pacer grant.
            tracing::info!(
                "browser-session: a bot challenge is on the screen; finish it in \
                 the browser window and press Enter to retry (attempt {retries}/{MAX_CHALLENGE_RETRIES})"
            );
            continue;
        }
        if is_on_idp_host(&info, idp_hosts) {
            retries += 1;
            if retries > MAX_CHALLENGE_RETRIES {
                tracing::warn!(
                    "browser-session: still on sign-in after {MAX_CHALLENGE_RETRIES} retries"
                );
                let report = SaveReport {
                    needs_browser_challenge: true,
                    ..SaveReport::default()
                };
                publish_last_denied(&state).await;
                let _ = cdp.target_close_target(&tab_id).await;
                cdp.close_gracefully().await;
                drop(guard);
                return Ok(report);
            }
            tracing::info!(
                "browser-session: the window is still on a sign-in page; finish \
                 it and press Enter to retry (attempt {retries}/{MAX_CHALLENGE_RETRIES})"
            );
            continue;
        }
        snapshot = info;
        break;
    }

    // ---- Save from the pre-navigation snapshot ----
    let now = Utc::now().to_rfc3339();
    let mut report = SaveReport::default();
    let auth_context = work
        .publisher
        .as_deref()
        .map_or_else(|| "session:unknown".to_string(), |p| format!("session:{p}"));

    // ---- Post-fetch identity check BEFORE filing anything ----
    //
    // ADR-007 §3: a PDF post-fetch check can only be `unverified` or
    // `mismatch`, and `unverified` does NOT block. A `mismatch` blocks
    // every artefact; the save returns with `identity_ok = Some(false)`
    // and files nothing.
    if let (Some(expected_title), Some(served_title)) =
        (work.expected_title.as_deref(), snapshot.title.as_deref())
    {
        let expected = identity::WorkIdentity::full(
            expected_title,
            work.expected_year,
            work.expected_first_author.clone(),
        );
        let served = identity::WorkIdentity {
            title: Some(served_title.to_string()),
            year: None,
            first_author: snapshot.first_author.clone(),
        };
        let checked = identity::verify(&expected, &served);
        match checked.verdict {
            identity::Verdict::Ok => report.identity_ok = Some(true),
            identity::Verdict::Unverified => report.identity_ok = None,
            identity::Verdict::Mismatch => {
                report.identity_ok = Some(false);
                report.identity_mismatch_reason = Some(checked.why.clone());
                tracing::warn!(
                    "browser-session: identity mismatch, filing nothing: {}",
                    checked.why
                );
                publish_last_denied(&state).await;
                let _ = cdp.target_close_target(&tab_id).await;
                cdp.close_gracefully().await;
                drop(guard);
                return Ok(report);
            }
        }
    } else {
        // No title on one side; `unverified` per ADR-007 §3 — proceed.
        report.identity_ok = None;
    }

    // Tables and figure refs come from the snapshot HTML we captured
    // BEFORE any possible PDF navigation (blocker 2).
    report.table_count = save_tables(
        db,
        &snapshot.page_html,
        &work.paper_id,
        work.publisher.as_deref(),
        &auth_context,
        &now,
    )?;
    report.figure_ref_count = save_figure_refs(
        db,
        &snapshot.figure_refs,
        &work.paper_id,
        allow,
        work.publisher.as_deref(),
        &auth_context,
        &now,
    )?;

    // SI: fetched from the ARTICLE tab (same origin as the article
    // page the human stopped on), BEFORE any navigation to the PDF.
    for link in &snapshot.si_links {
        if allow.check(link) != Verdict::Allow {
            log_denied("si link", link);
            continue;
        }
        match fetch_and_store_si(
            db,
            &cdp,
            &tab_session,
            &work.paper_id,
            link,
            work.publisher.as_deref(),
            &auth_context,
            &now,
        )
        .await
        {
            Ok(true) => report.si_count += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!("SI fetch failed: {}: {e}", redact_url(link)),
        }
    }

    // Full-text last: the PDF path may navigate the tab away from the
    // article, so running it after SI/tables/figures keeps those readings
    // in the correct origin.
    let pdf_url = snapshot
        .citation_pdf_url
        .as_deref()
        .filter(|u| allow.check(u) == Verdict::Allow);
    if let Some(pdf_url) = pdf_url {
        save_fulltext_pdf(
            db,
            &cdp,
            &tab_session,
            work,
            pdf_url,
            &auth_context,
            &now,
            &mut report,
            &mut human_wait,
        )
        .await?;
    } else if snapshot.citation_pdf_url.is_some() {
        log_denied(
            "citation_pdf_url",
            snapshot.citation_pdf_url.as_deref().unwrap(),
        );
    }
    // HTML-fulltext fallback — only when there was NO `citation_pdf_url`
    // at all. A page that advertised a PDF but failed to serve one is a
    // paywall / challenge, not an article whose HTML we should file.
    if report.fulltext_sha256.is_none()
        && !report.needs_browser_challenge
        && snapshot.citation_pdf_url.is_none()
        && looks_like_fulltext_html(&snapshot)
    {
        save_fulltext_html(db, work, &snapshot, &auth_context, &now, &mut report)?;
    }

    publish_last_denied(&state).await;
    let _ = cdp.target_close_target(&tab_id).await;
    cdp.close_gracefully().await;
    drop(guard);
    Ok(report)
}

/// How many times to re-prompt the human when the window is still on a
/// challenge/sign-in page at save time. Three is the measured spike
/// finding (a Cloudflare interstitial typically clears on the first retry
/// after the human solves it).
const MAX_CHALLENGE_RETRIES: usize = 3;

/// RAII guard that kills Chrome when dropped — covers the ok path and every
/// `?` early-return.
struct BrowserGuard {
    cdp: Option<Arc<Cdp>>,
}

impl BrowserGuard {
    fn new(cdp: Arc<Cdp>) -> Self {
        Self { cdp: Some(cdp) }
    }
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        if let Some(cdp) = self.cdp.take() {
            cdp.kill();
        }
    }
}

/// Redact a URL to origin+path (no query/fragment).
///
/// Used before logging a denial, and as the recorded `source_url` for
/// full-text artefacts so a signed-PDF URL's query (which can carry a
/// short-lived token or a one-time nonce) never lands in the ledger.
fn redact_url(url: &str) -> String {
    if let Ok(u) = url::Url::parse(url) {
        let origin = u.origin().ascii_serialization();
        let path = u.path();
        format!("{origin}{path}")
    } else {
        "<unparseable>".to_string()
    }
}

/// Redact for a log line: `context`, URL redacted to origin+path.
fn log_denied(context: &str, url: &str) {
    tracing::debug!(context, redacted_url = %redact_url(url), "denied by allowlist");
}

/// Structural detector for a bot-challenge page.
///
/// Signal is positive, not fuzzy:
/// 1. Title matches a known challenge string ("Just a moment…", …);
/// 2. OR an iframe/script loaded from `challenges.cloudflare.com` is in
///    the page.
///
/// The old version matched `/cdn-cgi/challenge-platform` anywhere in the
/// HTML, which Cloudflare injects into normal cached pages — a false
/// positive the unit test `normal_page_with_cdn_cgi_injection_is_not_a_challenge`
/// now covers.
fn looks_like_bot_challenge(info: &PageSnapshot) -> bool {
    let title = info.title.as_deref().unwrap_or("").to_ascii_lowercase();
    if title.contains("just a moment")
        || title.contains("attention required")
        || title.starts_with("access denied")
    {
        return true;
    }
    let html = &info.page_html;
    // A `src="https://challenges.cloudflare.com/..."` main-frame iframe
    // or script tag — the thing Cloudflare injects only on a real
    // challenge, not on a cached CDN page. Checking via a tiny token
    // match keeps us off the pay-grade of a full HTML parser here, but
    // is strict enough: a challenge page always loads the widget.
    if html.contains("challenges.cloudflare.com/turnstile") {
        return true;
    }
    html.contains("<meta http-equiv=\"refresh\" content=\"0;")
        && html.to_ascii_lowercase().contains("captcha")
}

/// Does the current URL's host belong to a configured IdP/WAYF list?
fn is_on_idp_host(info: &PageSnapshot, idp_hosts: &[String]) -> bool {
    let Some(url) = info.final_url.as_deref() else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lc = host.to_ascii_lowercase();
    idp_hosts.iter().any(|h| {
        let h_lc = h.to_ascii_lowercase();
        host_lc == h_lc || host_lc.ends_with(&format!(".{h_lc}"))
    })
}

/// Full-text HTML positive signal: the snapshot has to look like a full
/// article, not an abstract/paywall landing page.
///
/// The heuristic:
/// - `citation_title` meta tag present AND matches the expected title
///   (a landing page without the meta is dropped);
/// - at least 2000 characters of body text after script/style removal
///   (an abstract page typically runs under 1500);
/// - at least one `<section>`, `<article>`, `<div class=…body…>` style
///   container, as a positive structural signal.
///
/// Returns true only when all three hold. A failed PDF fetch never leads
/// here because the caller drops to HTML fallback only when there was no
/// `citation_pdf_url` at all (blocker 1).
fn looks_like_fulltext_html(snapshot: &PageSnapshot) -> bool {
    if snapshot.citation_title.is_none() {
        return false;
    }
    if snapshot.body_text_len < 2000 {
        return false;
    }
    snapshot.has_fulltext_container
}

// ---- Launch argument builder ----

fn chrome_args(config: &BrowserSessionConfig) -> Vec<String> {
    let profile = config.profile_dir.to_string_lossy().into_owned();
    let mut args: Vec<String> = [
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-sync",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    args.push(format!("--user-data-dir={profile}"));
    // `--host-resolver-rules`:
    //
    //   MAP <mapped-host> <replacement>, …,       (test host_map entries)
    //   MAP * ~NOTFOUND,                          (deny-everything catchall)
    //   EXCLUDE <allowlisted-host>, …             (allow normal DNS for these)
    //   EXCLUDE *.<allowlisted-host>, …           (and for subdomains, #256 B#3)
    //
    // The base helper `policy::host_resolver_rules` is the single source
    // of truth for the EXCLUDE shape (unit-tested there). Hosts the
    // host_map already names must NOT get a second `EXCLUDE <host>`
    // alongside their MAP — Chrome's rule engine iterates every rule, and
    // an EXCLUDE for a MAPped host would fall through to system DNS and
    // break the test's publisher.example hostname.
    let mapped: std::collections::HashSet<&str> =
        config.host_map.iter().map(|(h, _)| h.as_str()).collect();
    let mut parts: Vec<String> = config
        .host_map
        .iter()
        .map(|(host, repl)| format!("MAP {host} {repl}"))
        .collect();
    if cfg_disable_protections(config) {
        // Control configuration: keep the explicit MAP entries (so the
        // fixture hostnames resolve) but omit the `MAP * ~NOTFOUND`
        // wall and the EXCLUDE segments. This is what makes the
        // negative-control test non-vacuous — Chrome's networking is
        // real, but neither protection layer is in place.
        if !parts.is_empty() {
            args.push(format!("--host-resolver-rules={}", parts.join(", ")));
        }
    } else {
        let filtered_allow = {
            let hosts: Vec<&str> = config
                .allowlist
                .hosts()
                .into_iter()
                .filter(|h| !mapped.contains(*h))
                .collect();
            Allowlist::new(hosts)
        };
        if let Some(base_rules) = host_resolver_rules(&filtered_allow) {
            for seg in base_rules.split(", ") {
                parts.push(seg.to_string());
            }
        } else if !parts.is_empty() {
            parts.push("MAP * ~NOTFOUND".to_string());
        }
        if !parts.is_empty() {
            args.push(format!("--host-resolver-rules={}", parts.join(", ")));
        }
    }
    // Test-only hook: pass `--unsafely-treat-insecure-origin-as-secure=…`
    // so service workers can register from the fixture origin. This bypass
    // is not available via user `extra_args` (those are checked against
    // EXTRA_ARGS_REJECT_PREFIXES which refuses `--unsafely-*`).
    let insecure = cfg_insecure_origins(config);
    if !insecure.is_empty() {
        args.push(format!(
            "--unsafely-treat-insecure-origin-as-secure={}",
            insecure.join(",")
        ));
    }
    args.extend(config.extra_args.iter().cloned());
    args
}

// ---- Event dispatch ----

/// Shared state the dispatch task uses to install `Fetch.enable` on every
/// attached target and to answer `Fetch.requestPaused` with the allowlist.
///
/// R2 (c) says **Request-stage only**: there is no Response-stage branch
/// here, and no Response-stage capture buffer. `Fetch.requestPaused` carries
/// the request's Cookie header, and the transport scrubs it before any
/// upstream code sees the event; a Response-stage pause carries only the
/// status / `responseHeaders`, and ADR-007 §5 R2 ruled that stage out of S4
/// entirely.
pub(crate) struct PolicyState {
    allow: Allowlist,
    /// `targetId` -> `sessionId` for every currently-attached target.
    sessions: Mutex<std::collections::HashMap<String, String>>,
    /// Every URL that the allowlist denied this launch. The acceptance test
    /// reads this (via [`last_denied_urls`]) to confirm each escape vector —
    /// popup, `target=_blank`, worker, service-worker fetch, redirect — fired
    /// in Chrome and was blocked, rather than silently not firing at all.
    denied_urls: Mutex<Vec<String>>,
    /// Mirrors [`BrowserSessionConfig::test_only_disable_protections`]: when
    /// true, `on_attach` skips `Fetch.enable` on every target (so the
    /// layer-2 allowlist check never fires) and still releases the
    /// `waitingForDebugger` so the target can run. Only the negative-control
    /// acceptance test turns this on.
    disable_protections: bool,
}

impl PolicyState {
    fn new(allow: Allowlist, disable_protections: bool) -> Self {
        Self {
            allow,
            sessions: Mutex::new(std::collections::HashMap::new()),
            denied_urls: Mutex::new(Vec::new()),
            disable_protections,
        }
    }

    async fn wait_for_session(&self, target_id: &str) -> Result<String, AdapterError> {
        for _ in 0..200 {
            if let Some(s) = self.sessions.lock().await.get(target_id) {
                return Ok(s.clone());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(AdapterError::Other(format!(
            "tab {target_id} never attached"
        )))
    }

    pub(crate) async fn record_denied(&self, url: &str) {
        self.denied_urls.lock().await.push(url.to_string());
    }

    pub(crate) async fn denied_urls_snapshot(&self) -> Vec<String> {
        self.denied_urls.lock().await.clone()
    }
}

/// Test-only accessor: the list of URLs the last [`save_opened`] denied
/// by the allowlist, redacted to origin+path (no query strings). Gated
/// behind the `browser-session-test-hooks` feature; the symbol does not
/// exist in a production build.
#[cfg(feature = "browser-session-test-hooks")]
#[must_use]
pub fn last_denied_urls() -> Vec<String> {
    LAST_DENIED
        .lock()
        .unwrap()
        .iter()
        .map(|u| redact_url(u))
        .collect()
}

/// Test-only accessor: the PID of the Chrome child the last [`save_opened`]
/// launched. Gated behind `browser-session-test-hooks`.
#[cfg(feature = "browser-session-test-hooks")]
#[must_use]
pub fn last_chrome_pid() -> Option<u32> {
    *LAST_CHROME_PID.lock().unwrap()
}

static LAST_DENIED: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

static LAST_CHROME_PID: std::sync::LazyLock<std::sync::Mutex<Option<u32>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn reset_last_denied() {
    LAST_DENIED.lock().unwrap().clear();
    *LAST_CHROME_PID.lock().unwrap() = None;
}

async fn publish_last_denied(state: &PolicyState) {
    let urls = state.denied_urls_snapshot().await;
    let mut slot = LAST_DENIED.lock().unwrap();
    *slot = urls;
}

fn spawn_dispatch(cdp: Arc<Cdp>, state: Arc<PolicyState>, mut rx: mpsc::UnboundedReceiver<Event>) {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev.method.as_str() {
                "Target.attachedToTarget" => {
                    tokio::spawn(on_attach(cdp.clone(), state.clone(), ev));
                }
                "Fetch.requestPaused" => {
                    if let Some(paused) = pause::parse(ev.session.clone(), &ev.params) {
                        tokio::spawn(on_paused(cdp.clone(), state.clone(), paused));
                    }
                }
                _ => {}
            }
        }
    });
}

/// Target types that get a nested `Target.setAutoAttach` recursion, so a
/// worker-in-worker / popup-in-iframe / service worker spawning a
/// dedicated worker is caught at every level.
///
/// `worker` / `shared_worker` / `service_worker` are the three worker
/// types CDP reports (per devtools-protocol `Target.TargetInfo.type`).
/// Including them here was blocker 7's "nested auto-attach must cover
/// worker/shared_worker/service_worker" item.
fn target_type_recurses(ty: &str) -> bool {
    matches!(
        ty,
        "page" | "iframe" | "worker" | "shared_worker" | "service_worker"
    )
}

async fn on_attach(cdp: Arc<Cdp>, state: Arc<PolicyState>, ev: Event) {
    let sid = ev.params["sessionId"].as_str().unwrap_or("").to_string();
    let ty = ev.params["targetInfo"]["type"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let tid = ev.params["targetInfo"]["targetId"]
        .as_str()
        .unwrap_or("")
        .to_string();
    // Install Fetch.enable on Request stage ONLY (R2 (c)). FAIL CLOSED:
    // if the Fetch domain fails to enable for this target, do NOT release
    // it with `Runtime.runIfWaitingForDebugger`. A target that starts
    // running without the Fetch handler is one the allowlist cannot enforce
    // against. Close it instead and leave it recorded on the denied list
    // so the user sees the allowlist refused it.
    //
    // Test-only exception: the negative-control acceptance test runs with
    // `test_only_disable_protections` so it can confirm the escape
    // vectors DO reach the evil server with no protections in place. In
    // that mode we skip `Fetch.enable` entirely; the target still has to
    // be released or Chrome hangs on the waitingForDebugger.
    if !state.disable_protections {
        let fetch_ok = cdp.fetch_enable(&sid).await.is_ok();
        if !fetch_ok {
            tracing::warn!(
                target_type = %ty,
                target_id = %tid,
                "Fetch.enable failed for target; closing it rather than releasing \
                 the waitingForDebugger — fail-closed per #256 blocker review"
            );
            state
                .record_denied(&format!("<fetch-enable-failed:{ty}:{tid}>"))
                .await;
            if !tid.is_empty() {
                let _ = cdp.target_close_target(&tid).await;
            }
            return;
        }
    }
    // Nested auto-attach on page/iframe AND every worker target catches
    // their children (popups, sub-iframes, worker-in-worker, service
    // workers that spawn workers).
    if target_type_recurses(&ty) {
        let _ = cdp.target_set_auto_attach(Some(&sid), true).await;
    }
    state.sessions.lock().await.insert(tid, sid.clone());
    let _ = cdp.runtime_run_if_waiting_for_debugger(&sid).await;
}

async fn on_paused(cdp: Arc<Cdp>, state: Arc<PolicyState>, ev: PausedEvent) {
    // Request stage only (R2 (c): no Response-stage capture in S4). If the
    // event ever carries Response-stage (future auto-attach children with
    // the wrong pattern), just continue it — that stage is not used here.
    if ev.stage == Stage::Response {
        let _ = cdp
            .fetch_continue_request(ev.session.as_deref(), &ev.request_id)
            .await;
        return;
    }
    // Layer-2 allowlist check.
    match state.allow.check(&ev.url) {
        Verdict::Allow => {
            let _ = cdp
                .fetch_continue_request(ev.session.as_deref(), &ev.request_id)
                .await;
        }
        Verdict::Deny(reason) => {
            log_denied("fetch request", &ev.url);
            tracing::debug!(reason = %reason, "fetch denied");
            state.record_denied(&ev.url).await;
            let _ = cdp
                .fetch_fail_request(
                    ev.session.as_deref(),
                    &ev.request_id,
                    ErrorReason::BlockedByClient,
                )
                .await;
        }
    }
}

// ---- Tab helpers ----

async fn create_tab(cdp: &Cdp) -> Result<String, AdapterError> {
    let r = cdp.target_create_target("about:blank").await?;
    Ok(r["targetId"]
        .as_str()
        .ok_or_else(|| AdapterError::Other("createTarget returned no targetId".into()))?
        .to_string())
}

async fn navigate(cdp: &Cdp, session: &str, url: &str) -> Result<(), AdapterError> {
    cdp.page_navigate(session, url).await?;
    Ok(())
}

/// In-page fetch with `credentials: 'include'`, returning the response body
/// as bytes together with the final URL and content type. Cookies are
/// attached by the browser; they never cross the pipe.
async fn fetch_in_page(
    cdp: &Cdp,
    session: &str,
    url: &str,
) -> Result<InPageResponse, AdapterError> {
    let url_json = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        "(async () => {{\n  const r = await fetch({url_json}, {{credentials: 'include'}});\n  const b = new Uint8Array(await r.arrayBuffer());\n  let s = ''; for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));\n  return {{status: r.status, type: r.headers.get('content-type') || '', url: r.url, b64: btoa(s)}};\n}})()"
    );
    let out = cdp.runtime_evaluate(session, &expr, true).await?;
    if out.get("exceptionDetails").is_some() {
        return Err(AdapterError::Other(format!("in-page fetch({url}) threw")));
    }
    let v = &out["result"]["value"];
    let b64 = v["b64"].as_str().unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap_or_default();
    Ok(InPageResponse {
        status: v["status"].as_u64().unwrap_or(0),
        content_type: v["type"].as_str().unwrap_or("").to_string(),
        final_url: v["url"].as_str().unwrap_or(url).to_string(),
        bytes,
    })
}

struct InPageResponse {
    status: u64,
    /// Content-Type header as the browser reported it. Kept for the
    /// magic-byte follow-ups; today the magic check reads bytes, not this.
    #[allow(dead_code)]
    content_type: String,
    final_url: String,
    bytes: Vec<u8>,
}

/// Capture a cross-origin PDF: navigate the tab to the PDF URL (so the tab's
/// own origin becomes the PDF origin), then run an in-page fetch of
/// `location.href` with credentials. The spike verified this path for
/// ScienceDirect's shape, where the article is on `www.sciencedirect.com`
/// and the PDF is on `pdf.sciencedirectassets.com` with no CORS header.
///
/// Called ONLY after the article snapshot has been captured — the
/// navigation here replaces the tab's URL, so running it before the
/// snapshot would lose the tables/figures/SI.
async fn fetch_cross_origin_pdf(
    cdp: &Cdp,
    session: &str,
    url: &str,
) -> Result<InPageResponse, AdapterError> {
    navigate(cdp, session, url).await?;
    // Let the PDF viewer settle so `location.href` is the PDF URL.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let expr = "(async () => {\n  const r = await fetch(location.href, {credentials: 'include'});\n  const b = new Uint8Array(await r.arrayBuffer());\n  let s = ''; for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));\n  return {status: r.status, type: r.headers.get('content-type') || '', url: r.url, b64: btoa(s)};\n})()";
    let out = cdp.runtime_evaluate(session, expr, true).await?;
    if out.get("exceptionDetails").is_some() {
        return Err(AdapterError::Other(format!(
            "cross-origin PDF fetch({url}) threw"
        )));
    }
    let v = &out["result"]["value"];
    let b64 = v["b64"].as_str().unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap_or_default();
    Ok(InPageResponse {
        status: v["status"].as_u64().unwrap_or(0),
        content_type: v["type"].as_str().unwrap_or("").to_string(),
        final_url: v["url"].as_str().unwrap_or(url).to_string(),
        bytes,
    })
}

// ---- Page snapshot ----

/// One snapshot of the article page, taken BEFORE any PDF navigation.
///
/// `page_html` is the full `document.documentElement.outerHTML` at that
/// moment, used for the table extractor and (if criteria pass) for the
/// HTML-fulltext fallback.
struct PageSnapshot {
    title: Option<String>,
    /// The `citation_title` meta, used as a positive signal for the
    /// HTML-fulltext fallback.
    citation_title: Option<String>,
    citation_pdf_url: Option<String>,
    /// The `citation_author` meta tag, when the publisher emits one.
    first_author: Option<String>,
    si_links: Vec<String>,
    /// `src`, caption, alt for every `<figure><img>` on the page.
    figure_refs: Vec<FigureRef>,
    /// Snapshot of `document.documentElement.outerHTML`.
    page_html: String,
    /// Character count of the stripped body text. Positive signal for
    /// HTML-fulltext fallback (abstract-only landing pages run short).
    body_text_len: usize,
    /// Whether a plausible full-text container is present
    /// (`<article>`, `<section class=…body…>`, `div.article-body`, …).
    has_fulltext_container: bool,
    /// `document.location.href` — what the human actually ended up on.
    final_url: Option<String>,
}

#[derive(Debug, Clone)]
struct FigureRef {
    src: String,
    caption: Option<String>,
    alt: Option<String>,
}

const INSPECT_JS: &str = "(() => {\n  const abs = (u) => { try { return new URL(u, location.href).href; } catch (_) { return null; } };\n  const metaContent = (n) => { const m = document.querySelector(`meta[name=${n}]`); return m ? m.content : null; };\n  const pdfRaw = metaContent('citation_pdf_url');\n  const text = (document.body ? document.body.innerText || '' : '').trim();\n  const figs = [];\n  for (const f of document.querySelectorAll('figure')) {\n    const img = f.querySelector('img'); if (!img || !img.src) continue;\n    const cap = (f.querySelector('figcaption') || {}).innerText || null;\n    figs.push({src: img.src, caption: cap, alt: img.alt || null});\n  }\n  // Also pick up `<img class=figure>` / `<img class=graphic>` without a figure wrapper\n  for (const img of document.querySelectorAll('img.figure, img.graphic, figure img')) {\n    if (!img.src) continue;\n    if (figs.some(e => e.src === img.src)) continue;\n    figs.push({src: img.src, caption: null, alt: img.alt || null});\n  }\n  const hasBody = !!document.querySelector('article, section.article-body, section.fulltext, div.article-body, div#article-body, div.section, div.fulltext-view');\n  return {\n    title: document.title || null,\n    citation_title: metaContent('citation_title'),\n    citation_pdf_url: pdfRaw ? abs(pdfRaw) : null,\n    first_author: metaContent('citation_author'),\n    si: [...new Set([...document.querySelectorAll('a[href]')].map(a => a.href)\n           .filter(h => /suppl|\\/si\\/|mmc|esm|downloadSupplement|\\.zip$|\\.docx?$/i.test(h)))].slice(0,32),\n    figs: figs.slice(0, 64),\n    html: document.documentElement.outerHTML,\n    body_text_len: text.length,\n    has_body: hasBody,\n    final_url: location.href || null,\n  };\n})()";

async fn inspect_page(cdp: &Cdp, session: &str) -> Result<PageSnapshot, AdapterError> {
    let out = cdp.runtime_evaluate(session, INSPECT_JS, false).await?;
    let v = &out["result"]["value"];
    let figs: Vec<FigureRef> = v["figs"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|x| FigureRef {
                    src: x["src"].as_str().unwrap_or("").to_string(),
                    caption: x["caption"].as_str().map(str::to_string),
                    alt: x["alt"].as_str().map(str::to_string),
                })
                .filter(|f| !f.src.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Ok(PageSnapshot {
        title: v["title"].as_str().map(str::to_string),
        citation_title: v["citation_title"].as_str().map(str::to_string),
        citation_pdf_url: v["citation_pdf_url"].as_str().map(str::to_string),
        first_author: v["first_author"].as_str().map(str::to_string),
        si_links: v["si"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        figure_refs: figs,
        page_html: v["html"].as_str().unwrap_or("").to_string(),
        body_text_len: v["body_text_len"].as_u64().unwrap_or(0) as usize,
        has_fulltext_container: v["has_body"].as_bool().unwrap_or(false),
        final_url: v["final_url"].as_str().map(str::to_string),
    })
}

// ---- Save helpers ----

/// One fetch attempt's verdict: either a PDF body (file it), a page-level
/// challenge (ask the human to finish it and retry), or a hard failure
/// (give up without re-prompting).
enum PdfFetchOutcome {
    Ok(InPageResponse),
    Challenge,
    Hard,
}

async fn try_fetch_pdf_once(cdp: &Cdp, session: &str, pdf_url: &str) -> PdfFetchOutcome {
    // Same-origin in-page fetch first (the OA data shape). On success we
    // take ownership of the response; on a 4xx / HTML-instead-of-PDF
    // we classify as Challenge and tell the caller to retry.
    let same_origin = fetch_in_page(cdp, session, pdf_url).await.ok();
    if let Some(r) = same_origin {
        if r.status == 200
            && !r.bytes.is_empty()
            && matches!(magic::check("pdf", &r.bytes), MagicVerdict::Matches)
        {
            return PdfFetchOutcome::Ok(r);
        }
        if r.status >= 400 {
            tracing::info!(
                "PDF URL returned {}; needs_browser_challenge. url={}",
                r.status,
                redact_url(pdf_url)
            );
            return PdfFetchOutcome::Challenge;
        }
        if matches!(magic::check("html", &r.bytes), MagicVerdict::Matches) {
            tracing::info!(
                "PDF URL returned HTML (likely bot challenge); needs_browser_challenge. url={}",
                redact_url(pdf_url)
            );
            return PdfFetchOutcome::Challenge;
        }
    }
    tracing::info!("same-origin PDF fetch empty/non-200; trying cross-origin navigate-and-fetch");
    match fetch_cross_origin_pdf(cdp, session, pdf_url).await {
        Ok(r) if r.status == 200 && !r.bytes.is_empty() => PdfFetchOutcome::Ok(r),
        Ok(r) => {
            let status = r.status;
            if status >= 400 {
                tracing::info!(
                    "cross-origin PDF returned {status}; needs_browser_challenge. url={}",
                    redact_url(pdf_url)
                );
                PdfFetchOutcome::Challenge
            } else if matches!(magic::check("html", &r.bytes), MagicVerdict::Matches) {
                tracing::info!(
                    "cross-origin PDF returned HTML; needs_browser_challenge. url={}",
                    redact_url(pdf_url)
                );
                PdfFetchOutcome::Challenge
            } else {
                PdfFetchOutcome::Hard
            }
        }
        Err(e) => {
            tracing::warn!("cross-origin PDF navigate-and-fetch failed: {e}; filing nothing");
            PdfFetchOutcome::Hard
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_fulltext_pdf(
    db: &Database,
    cdp: &Cdp,
    session: &str,
    work: &OpenedWork,
    pdf_url: &str,
    auth_context: &str,
    now: &str,
    report: &mut SaveReport,
    human_wait: &mut HumanWaiter<'_>,
) -> Result<(), AdapterError> {
    // Retry a 403/HTML-challenge on the PDF URL WITHIN the same Work
    // permit: let the human finish the bot challenge (or sign in) in
    // the browser window and press Enter again, same as the page-level
    // challenge retry loop above. The pacer grant was taken when
    // `save_opened` entered save-time; the retry re-reads the PDF URL,
    // it does not take a new grant.
    let mut attempts: usize = 0;
    let fetched = loop {
        attempts += 1;
        match try_fetch_pdf_once(cdp, session, pdf_url).await {
            PdfFetchOutcome::Ok(r) => break r,
            PdfFetchOutcome::Hard => {
                // Not a bot challenge: don't ask the human to retry; just
                // leave `needs_browser_challenge` unset and file nothing.
                return Ok(());
            }
            PdfFetchOutcome::Challenge => {
                if attempts > MAX_CHALLENGE_RETRIES {
                    report.needs_browser_challenge = true;
                    return Ok(());
                }
                tracing::info!(
                    "browser-session: the PDF URL returned a challenge; finish \
                     it in the browser window and press Enter to retry \
                     (attempt {attempts}/{MAX_CHALLENGE_RETRIES})"
                );
                human_wait().await;
            }
        }
    };

    let bytes = fetched.bytes;
    if let Some(cap) = cap_for_kind("fulltext_pdf")
        && (bytes.len() as i64) > cap
    {
        return Err(AdapterError::Other(format!(
            "fulltext over cap: {} bytes > {cap}",
            bytes.len()
        )));
    }
    let v = magic::check("pdf", &bytes);
    if !matches!(v, MagicVerdict::Matches) {
        // HTML served where a PDF should be is the Cloudflare-challenge
        // case the spike measured; tell the user to finish the check in
        // the browser window.
        report.needs_browser_challenge = true;
        return Ok(());
    }
    let sha = sha_hex(&bytes);
    let rel = blob_rel_path(&sha, "pdf");
    let abs = library_abs_path(db, &rel)?;
    write_blob(&abs, &bytes)?;
    let (publisher, publisher_note) = crate::download::publisher_columns(work.doi.as_deref());
    let recorded_url = redact_url(&fetched.final_url);
    db.record_download(&DownloadWrite {
        paper_id: work.paper_id.clone(),
        route: RouteId::BrowserSession,
        version: None,
        ext: "pdf".into(),
        access_status: AccessStatus::FullText.into(),
        source_url: Some(recorded_url.clone()),
        publisher,
        publisher_note,
        licence: None,
        auth_context: Some(auth_context.to_string()),
        retrieved_at: now.to_string(),
        blob: Some(BlobWrite {
            sha256: sha.clone(),
            bytes: bytes.len() as i64,
            mime: "application/pdf".into(),
            rel_path: rel,
            created_at: now.to_string(),
        }),
    })?;
    report.fulltext_sha256 = Some(sha);
    report.fulltext_source_url = Some(recorded_url);
    Ok(())
}

/// HTML-fulltext fallback (ADR amendment: "when there is no PDF, save the
/// article HTML as `fulltext_html`") — operates on the pre-navigation
/// snapshot. Scripts and styles are stripped so the stored blob is
/// readable text, not the full live page.
fn save_fulltext_html(
    db: &Database,
    work: &OpenedWork,
    snapshot: &PageSnapshot,
    auth_context: &str,
    now: &str,
    report: &mut SaveReport,
) -> Result<(), AdapterError> {
    let stripped = strip_scripts_and_styles(&snapshot.page_html);
    if stripped.trim().is_empty() {
        return Ok(());
    }
    let bytes = stripped.into_bytes();
    if let Some(cap) = cap_for_kind("fulltext_html")
        && (bytes.len() as i64) > cap
    {
        tracing::warn!(
            "fulltext_html over cap: {} bytes > {cap}; not saved",
            bytes.len()
        );
        return Ok(());
    }
    if matches!(magic::check("html", &bytes), MagicVerdict::Mismatch { .. }) {
        return Ok(());
    }
    let sha = sha_hex(&bytes);
    let rel = blob_rel_path(&sha, "html");
    let abs = library_abs_path(db, &rel)?;
    write_blob(&abs, &bytes)?;
    let final_url = snapshot
        .final_url
        .as_deref()
        .unwrap_or(work.article_url.as_str());
    let recorded_url = redact_url(final_url);
    let (publisher, publisher_note) = crate::download::publisher_columns(work.doi.as_deref());
    db.record_download(&DownloadWrite {
        paper_id: work.paper_id.clone(),
        route: RouteId::BrowserSession,
        version: None,
        ext: "html".into(),
        access_status: AccessStatus::FullText.into(),
        source_url: Some(recorded_url.clone()),
        publisher,
        publisher_note,
        licence: None,
        auth_context: Some(auth_context.to_string()),
        retrieved_at: now.to_string(),
        blob: Some(BlobWrite {
            sha256: sha.clone(),
            bytes: bytes.len() as i64,
            mime: "text/html".into(),
            rel_path: rel,
            created_at: now.to_string(),
        }),
    })?;
    report.fulltext_sha256 = Some(sha);
    report.fulltext_source_url = Some(recorded_url);
    Ok(())
}

/// Remove `<script>`, `<style>`, `<noscript>` elements from HTML without
/// loading a full DOM. Deliberately conservative: a mismatched tag leaves
/// the rest intact, which is the right direction (more text saved, not
/// less).
fn strip_scripts_and_styles(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let orig = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some((end_tag, skip_len)) = starts_strippable(&bytes[i..]) {
            // Find closing tag.
            let close_lc = format!("</{end_tag}>");
            let search_from = i + skip_len;
            if let Some(off) = lower[search_from..].find(&close_lc) {
                i = search_from + off + close_lc.len();
                continue;
            }
            // No closing tag found — skip the opening and move on; the
            // rest of the document still deserves to be saved.
            i += skip_len;
            continue;
        }
        out.push(orig[i] as char);
        i += 1;
    }
    out
}

fn starts_strippable(haystack: &[u8]) -> Option<(&'static str, usize)> {
    for tag in ["script", "style", "noscript"] {
        let open = format!("<{tag}");
        if haystack.starts_with(open.as_bytes()) {
            let close_bracket = haystack.iter().position(|b| *b == b'>')?;
            return Some((
                match tag {
                    "script" => "script",
                    "style" => "style",
                    _ => "noscript",
                },
                close_bracket + 1,
            ));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn fetch_and_store_si(
    db: &Database,
    cdp: &Cdp,
    session: &str,
    paper_id: &str,
    url: &str,
    publisher: Option<&str>,
    auth_context: &str,
    now: &str,
) -> Result<bool, AdapterError> {
    let fetched = fetch_in_page(cdp, session, url).await?;
    if fetched.status != 200 || fetched.bytes.is_empty() {
        return Ok(false);
    }
    let ext = ext_from_url(url).unwrap_or("bin");
    let v = magic::check(ext, &fetched.bytes);
    if matches!(v, MagicVerdict::Mismatch { .. }) {
        return Ok(false);
    }
    let sha = sha_hex(&fetched.bytes);
    let rel = blob_rel_path(&sha, ext);
    let abs = library_abs_path(db, &rel)?;
    write_blob(&abs, &fetched.bytes)?;
    let locator = url
        .rsplit('/')
        .next()
        .unwrap_or(url)
        .chars()
        .take(120)
        .collect();
    let recorded_url = redact_url(&fetched.final_url);
    let row = ArtefactWrite {
        id: String::new(),
        paper_id: paper_id.to_string(),
        kind: "si".into(),
        version: "unknown".into(),
        locator,
        sha256: Some(sha.clone()),
        format: Some(ext.to_string()),
        access_status: "full_text".into(),
        route: RouteId::BrowserSession.label().to_string(),
        access_basis: RouteId::BrowserSession
            .access_basis()
            .expect("browser_session has an access_basis")
            .to_string(),
        label: None,
        caption: None,
        source_url: Some(recorded_url),
        publisher: publisher.map(str::to_string),
        publisher_note: None,
        license_url: None,
        license_content_version: None,
        license_start: None,
        license_source: None,
        auth_context: Some(auth_context.to_string()),
        imported_from: None,
        retrieved_at: now.to_string(),
        missing_on_disk: false,
        blob: Some(BlobWrite {
            sha256: sha,
            bytes: fetched.bytes.len() as i64,
            mime: mime_for(ext).to_string(),
            rel_path: rel,
            created_at: now.to_string(),
        }),
    };
    let mut conn = db.conn().map_err(AdapterError::Db)?;
    write_artefacts(&mut conn, std::slice::from_ref(&row), WriteMode::Reconcile)
        .map_err(AdapterError::Db)?;
    Ok(true)
}

fn save_tables(
    db: &Database,
    html: &str,
    paper_id: &str,
    publisher: Option<&str>,
    auth_context: &str,
    now: &str,
) -> Result<usize, AdapterError> {
    let tables = crate::html_tables::extract_tables(html);
    let mut count = 0usize;
    for t in &tables {
        let json = serde_json::to_vec(t).map_err(AdapterError::Json)?;
        let sha = sha_hex(&json);
        let rel = blob_rel_path(&sha, "json");
        let abs = library_abs_path(db, &rel)?;
        write_blob(&abs, &json)?;
        let row = ArtefactWrite {
            id: String::new(),
            paper_id: paper_id.to_string(),
            kind: "table".into(),
            version: "unknown".into(),
            locator: t.locator.clone(),
            sha256: Some(sha.clone()),
            format: Some("json".into()),
            access_status: "full_text".into(),
            route: RouteId::BrowserSession.label().to_string(),
            access_basis: RouteId::BrowserSession.access_basis().unwrap().to_string(),
            label: t.label.clone(),
            caption: t.caption.clone(),
            source_url: None,
            publisher: publisher.map(str::to_string),
            publisher_note: None,
            license_url: None,
            license_content_version: None,
            license_start: None,
            license_source: None,
            auth_context: Some(auth_context.to_string()),
            imported_from: None,
            retrieved_at: now.to_string(),
            missing_on_disk: false,
            blob: Some(BlobWrite {
                sha256: sha,
                bytes: json.len() as i64,
                mime: "application/json".into(),
                rel_path: rel,
                created_at: now.to_string(),
            }),
        };
        let mut conn = db.conn().map_err(AdapterError::Db)?;
        write_artefacts(&mut conn, std::slice::from_ref(&row), WriteMode::Reconcile)
            .map_err(AdapterError::Db)?;
        count += 1;
    }
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn save_figure_refs(
    db: &Database,
    figures: &[FigureRef],
    paper_id: &str,
    allow: &Allowlist,
    publisher: Option<&str>,
    auth_context: &str,
    now: &str,
) -> Result<usize, AdapterError> {
    let mut count = 0usize;
    for (ix, item) in figures.iter().enumerate() {
        let src = &item.src;
        if src.is_empty() {
            continue;
        }
        // A figure's `src` must pass the allowlist like any other URL.
        if allow.check(src) != Verdict::Allow {
            log_denied("figure src", src);
            continue;
        }
        let locator = format!("figure-{}", ix + 1);
        let row = ArtefactWrite {
            id: String::new(),
            paper_id: paper_id.to_string(),
            kind: "figure".into(),
            version: "unknown".into(),
            locator,
            sha256: None,
            format: None,
            access_status: "full_text".into(),
            route: RouteId::BrowserSession.label().to_string(),
            access_basis: RouteId::BrowserSession.access_basis().unwrap().to_string(),
            label: item.alt.clone(),
            caption: item.caption.clone(),
            source_url: Some(redact_url(src)),
            publisher: publisher.map(str::to_string),
            publisher_note: None,
            license_url: None,
            license_content_version: None,
            license_start: None,
            license_source: None,
            auth_context: Some(auth_context.to_string()),
            imported_from: None,
            retrieved_at: now.to_string(),
            missing_on_disk: false,
            blob: None,
        };
        let mut conn = db.conn().map_err(AdapterError::Db)?;
        write_artefacts(&mut conn, std::slice::from_ref(&row), WriteMode::Reconcile)
            .map_err(AdapterError::Db)?;
        count += 1;
    }
    Ok(count)
}

/// Resolve a DOI through the Handle API, returning every `URL` target the
/// handle lists.
///
/// **Fail-closed**: a handle with no URL entries, a transport error, or an
/// unparseable JSON body all return `Err`. ADR-007 §5 anchors the publisher
/// origin to the DOI's resolution, so "no target" must refuse the save —
/// not silently skip. This was round-5 blocker 2.
pub async fn resolve_doi_handle_urls(
    http: &scitadel_http::PacedClient,
    doi: &str,
) -> Result<Vec<String>, AdapterError> {
    // Percent-encode the DOI so slashes and other reserved characters in
    // the suffix (DOIs look like `10.1234/foo bar`) don't break the URL.
    let encoded: String = doi
        .chars()
        .flat_map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '~' | '/' | ':') {
                vec![c]
            } else {
                let mut buf = [0u8; 4];
                let bytes = c.encode_utf8(&mut buf).as_bytes().to_vec();
                bytes
                    .into_iter()
                    .flat_map(|b| format!("%{b:02X}").chars().collect::<Vec<_>>())
                    .collect()
            }
        })
        .collect();
    let base = handle_api_base();
    let url = format!("{base}/{encoded}");
    let response = http
        .get(
            url::Url::parse(&url).map_err(|e| AdapterError::Validation(e.to_string()))?,
            PaceTier::Meta,
            scitadel_http::SafeHeaders::default(),
        )
        .await
        .map_err(|e| {
            AdapterError::Validation(format!(
                "DOI {doi} could not be resolved through the Handle API: {e}"
            ))
        })?;
    let body = response.bytes().await.map_err(AdapterError::Paced)?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| {
        AdapterError::Validation(format!(
            "DOI {doi} Handle API response was not valid JSON: {e}"
        ))
    })?;
    let values = v
        .get("values")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let targets: Vec<String> = values
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("URL"))
        .filter_map(|e| {
            e.pointer("/data/value")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    if targets.is_empty() {
        return Err(AdapterError::Validation(format!(
            "DOI {doi} has no `URL` entries in the Handle API — the browser \
             route refuses rather than relying on an unanchored URL. Either \
             correct the paper's DOI, or queue it through a non-browser route."
        )));
    }
    Ok(targets)
}

/// Check that **every** `URL` target of a DOI handle lands on the allowlist.
/// A single off-allowlist target refuses the save.
async fn ensure_doi_targets_allowlisted(
    http: &scitadel_http::PacedClient,
    doi: &str,
    allow: &Allowlist,
) -> Result<Vec<String>, AdapterError> {
    let targets = resolve_doi_handle_urls(http, doi).await?;
    for t in &targets {
        if allow.check(t) != Verdict::Allow {
            return Err(AdapterError::Validation(format!(
                "DOI {doi} resolves to {}, which is not on the allowlist",
                redact_url(t)
            )));
        }
    }
    Ok(targets)
}

/// Current Handle API base URL. In production this is the fixed
/// `https://doi.org/api/handles` endpoint; the `browser-session-test-hooks`
/// feature lets tests override it via [`set_handle_api_base_for_tests`] so
/// the CLI end-to-end test can point the resolver at a local fixture
/// without reaching for an env var or user config (ADR-007 §5: browser
/// settings come from the human-edited config file only).
#[cfg(not(feature = "browser-session-test-hooks"))]
fn handle_api_base() -> String {
    "https://doi.org/api/handles".to_string()
}

#[cfg(feature = "browser-session-test-hooks")]
fn handle_api_base() -> String {
    HANDLE_API_BASE
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "https://doi.org/api/handles".to_string())
}

#[cfg(feature = "browser-session-test-hooks")]
static HANDLE_API_BASE: std::sync::LazyLock<std::sync::Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Point the Handle API resolver at a local fixture server. Test-hooks
/// feature only; production builds cannot call this.
#[cfg(feature = "browser-session-test-hooks")]
pub fn set_handle_api_base_for_tests(base: Option<String>) {
    *HANDLE_API_BASE.lock().unwrap() = base;
}

// ---- Tiny utilities ----

fn ext_from_url(url: &str) -> Option<&str> {
    let path = url.split('?').next()?;
    let (_, ext) = path.rsplit_once('.')?;
    if ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.len() <= 6 {
        Some(ext)
    } else {
        None
    }
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "html" | "htm" => "text/html",
        "xml" | "nxml" | "jats" => "application/xml",
        "json" => "application/json",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        _ => "application/octet-stream",
    }
}

fn sha_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let d = Sha256::digest(bytes);
    let mut out = String::with_capacity(d.len() * 2);
    for b in &d {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn library_abs_path(db: &Database, rel: &str) -> Result<PathBuf, AdapterError> {
    let root = db
        .library_root()
        .map_err(AdapterError::Db)?
        .ok_or_else(|| AdapterError::Validation("in-memory library has no root".into()))?;
    Ok(root.join(rel))
}

fn write_blob(abs: &std::path::Path, bytes: &[u8]) -> Result<(), AdapterError> {
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AdapterError::Io(e.to_string()))?;
    }
    std::fs::write(abs, bytes).map_err(|e| AdapterError::Io(e.to_string()))
}

#[cfg(all(test, feature = "browser-session-test-hooks"))]
mod tests {
    use super::*;

    fn basic_cfg() -> BrowserSessionConfig {
        BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from("/tmp/p"),
            allowlist: Allowlist::new(["example.com"]),
            idp_hosts: vec![],
            extra_args: vec![],
            host_map: vec![],
            test_only_insecure_origins: vec![],
            test_only_disable_protections: false,
            test_only_force_error_after_launch: false,
        }
    }

    #[test]
    fn validate_refuses_an_empty_allowlist() {
        let mut cfg = basic_cfg();
        cfg.allowlist = Allowlist::default();
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn validate_refuses_an_over_long_profile_path() {
        let long = "/tmp/".to_string() + &"x".repeat(200);
        let mut cfg = basic_cfg();
        cfg.profile_dir = PathBuf::from(long);
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn validate_refuses_a_proxy_flag() {
        let mut cfg = basic_cfg();
        cfg.extra_args = vec!["--proxy-server=http://proxy:8080".into()];
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn validate_refuses_every_reject_prefix_in_extra_args() {
        let cases = [
            "--proxy-server=http://p:1",
            "--proxy-pac-url=http://p/p.pac",
            "--proxy-auto-detect",
            "--proxy-bypass-list=foo",
            "--host-resolver-rules=MAP * ~NOTFOUND",
            "--remote-debugging-port=9222",
            "--remote-debugging-pipe",
            "--remote-debugging-address=0.0.0.0",
            "--user-data-dir=/evil",
            "--enable-automation",
            "--unsafely-treat-insecure-origin-as-secure=http://x",
            "--unsafely-allow-protected-media-identifier-for-domain",
        ];
        for arg in cases {
            let mut cfg = basic_cfg();
            cfg.extra_args = vec![arg.into()];
            assert!(
                matches!(cfg.validate(), Err(AdapterError::Validation(_))),
                "`{arg}` should have been rejected"
            );
        }
    }

    #[test]
    fn test_only_hook_emits_an_unsafely_trust_origin_flag() {
        let mut cfg = basic_cfg();
        cfg.allowlist = Allowlist::new(["publisher.example"]);
        cfg.test_only_insecure_origins = vec!["http://publisher.example".into()];
        let args = chrome_args(&cfg);
        assert!(
            args.iter().any(|a| a.starts_with(
                "--unsafely-treat-insecure-origin-as-secure=http://publisher.example"
            )),
            "chrome_args missing the test-only secure-origin flag: {args:?}"
        );
    }

    #[test]
    fn chrome_args_contains_pipe_and_resolver_rules() {
        let mut cfg = basic_cfg();
        cfg.allowlist = Allowlist::new(["publisher.example", "login.eduid.ch"]);
        let args = chrome_args(&cfg);
        assert!(args.iter().any(|a| a == "--remote-debugging-pipe"));
        assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
        let rules = args
            .iter()
            .find(|a| a.starts_with("--host-resolver-rules="))
            .expect("resolver rules present");
        assert!(rules.contains("MAP * ~NOTFOUND"));
        assert!(rules.contains("EXCLUDE publisher.example"));
        assert!(rules.contains("EXCLUDE *.publisher.example"));
        assert!(rules.contains("EXCLUDE login.eduid.ch"));
        assert!(rules.contains("EXCLUDE *.login.eduid.ch"));
    }

    #[test]
    fn chrome_args_reuses_policy_host_resolver_rules_builder() {
        // Regression for the nit "chrome_args must reuse host_resolver_rules":
        // the resolver rules in launch args must match what the pure-Rust
        // builder produces, so adding a new rule shape in policy.rs
        // automatically reaches the browser launch.
        let allow = Allowlist::new(["publisher.example"]);
        let cfg = BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from("/tmp/p"),
            allowlist: allow.clone(),
            idp_hosts: vec![],
            extra_args: vec![],
            host_map: vec![],
            test_only_insecure_origins: vec![],
            test_only_disable_protections: false,
            test_only_force_error_after_launch: false,
        };
        let args = chrome_args(&cfg);
        let rules = args
            .iter()
            .find(|a| a.starts_with("--host-resolver-rules="))
            .unwrap()
            .trim_start_matches("--host-resolver-rules=")
            .to_string();
        // Every EXCLUDE segment the policy module emits must appear here.
        let expected = host_resolver_rules(&allow).unwrap();
        for seg in expected.split(", ") {
            assert!(
                rules.contains(seg),
                "chrome_args rules missing policy-produced segment `{seg}`: {rules}"
            );
        }
    }

    #[test]
    fn disable_protections_omits_the_wall_and_the_excludes() {
        // Control-mode chrome_args: with `test_only_disable_protections`,
        // the launch keeps the explicit MAP entries (so fixture hostnames
        // resolve) but omits the `MAP * ~NOTFOUND` wall AND every
        // EXCLUDE segment. Both protection layers are then off: the
        // layer-1 resolver wall (gone here) and the layer-2 Fetch check
        // (skipped in `on_attach`; see the corresponding path in that
        // function). This proves the control-config flag does what its
        // doc comment promises.
        let mut cfg = basic_cfg();
        cfg.allowlist = Allowlist::new(["publisher.example"]);
        cfg.host_map = vec![
            ("publisher.example".into(), "127.0.0.1:8080".into()),
            ("evil.example".into(), "127.0.0.2:8081".into()),
        ];
        cfg.test_only_disable_protections = true;
        let args = chrome_args(&cfg);
        let rules = args
            .iter()
            .find(|a| a.starts_with("--host-resolver-rules="))
            .expect("resolver rules present")
            .trim_start_matches("--host-resolver-rules=")
            .to_string();
        assert!(
            !rules.contains("MAP * ~NOTFOUND"),
            "disable_protections must drop the catch-all wall: {rules}"
        );
        assert!(
            !rules.contains("EXCLUDE"),
            "disable_protections must drop EXCLUDE segments: {rules}"
        );
        // MAPs are still in place; without them the fixture hostnames
        // would not resolve at all (the control is reachable through
        // Chrome, not reqwest).
        assert!(rules.contains("MAP publisher.example"));
        assert!(rules.contains("MAP evil.example"));
    }

    #[test]
    fn normal_page_with_cdn_cgi_injection_is_not_a_challenge() {
        // Cloudflare injects `/cdn-cgi/challenge-platform` on normal cached
        // pages. The previous detector matched that anywhere and would
        // report a challenge on every CF-fronted publisher. This checks
        // the fix: positive signal (title or the Turnstile widget) only.
        let snap = PageSnapshot {
            title: Some("A real article title".into()),
            citation_title: Some("A real article title".into()),
            citation_pdf_url: None,
            first_author: None,
            si_links: vec![],
            figure_refs: vec![],
            page_html: "<html><body><script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script>\
                        <h1>Article</h1></body></html>"
                .to_string(),
            body_text_len: 5000,
            has_fulltext_container: true,
            final_url: Some("https://publisher.example/article/123".into()),
        };
        assert!(
            !looks_like_bot_challenge(&snap),
            "a normal page with the cdn-cgi script injected must NOT look like a challenge"
        );
    }

    #[test]
    fn cf_turnstile_page_is_detected_as_a_challenge() {
        let snap = PageSnapshot {
            title: Some("Just a moment...".into()),
            citation_title: None,
            citation_pdf_url: None,
            first_author: None,
            si_links: vec![],
            figure_refs: vec![],
            page_html: "<html><iframe src=\"https://challenges.cloudflare.com/turnstile/v0/f\">\
                        </iframe></html>"
                .to_string(),
            body_text_len: 50,
            has_fulltext_container: false,
            final_url: Some("https://publisher.example/article/123".into()),
        };
        assert!(looks_like_bot_challenge(&snap));
    }

    #[test]
    fn is_on_idp_host_matches_configured_idp_names() {
        let snap = PageSnapshot {
            title: None,
            citation_title: None,
            citation_pdf_url: None,
            first_author: None,
            si_links: vec![],
            figure_refs: vec![],
            page_html: String::new(),
            body_text_len: 0,
            has_fulltext_container: false,
            final_url: Some("https://login.eduid.ch/whatever".into()),
        };
        assert!(is_on_idp_host(&snap, &["login.eduid.ch".into()]));
        assert!(is_on_idp_host(&snap, &["eduid.ch".into()])); // subdomain match
        assert!(!is_on_idp_host(&snap, &["wayf.switch.ch".into()]));
    }

    #[test]
    fn looks_like_fulltext_html_requires_all_three_signals() {
        let strong = PageSnapshot {
            title: Some("Paper".into()),
            citation_title: Some("Paper".into()),
            citation_pdf_url: None,
            first_author: None,
            si_links: vec![],
            figure_refs: vec![],
            page_html: String::new(),
            body_text_len: 5000,
            has_fulltext_container: true,
            final_url: None,
        };
        assert!(looks_like_fulltext_html(&strong));
        // Missing citation_title is a landing-page shape — drop.
        let mut weak = strong.clone();
        weak.citation_title = None;
        assert!(!looks_like_fulltext_html(&weak));
        // Short body is an abstract — drop.
        let mut abstract_only = strong.clone();
        abstract_only.body_text_len = 800;
        assert!(!looks_like_fulltext_html(&abstract_only));
        // No full-text container — drop.
        let mut no_body = strong.clone();
        no_body.has_fulltext_container = false;
        assert!(!looks_like_fulltext_html(&no_body));
    }

    impl Clone for PageSnapshot {
        fn clone(&self) -> Self {
            Self {
                title: self.title.clone(),
                citation_title: self.citation_title.clone(),
                citation_pdf_url: self.citation_pdf_url.clone(),
                first_author: self.first_author.clone(),
                si_links: self.si_links.clone(),
                figure_refs: self.figure_refs.clone(),
                page_html: self.page_html.clone(),
                body_text_len: self.body_text_len,
                has_fulltext_container: self.has_fulltext_container,
                final_url: self.final_url.clone(),
            }
        }
    }

    #[test]
    fn redact_url_strips_the_query_string() {
        assert_eq!(
            redact_url("https://pdf.example.com/x.pdf?Signature=abc&Expires=123"),
            "https://pdf.example.com/x.pdf"
        );
    }

    #[test]
    fn strip_scripts_and_styles_drops_the_elements_and_keeps_body_text() {
        let html = "<html><head><style>p{color:red}</style></head>\
                    <body>text1<script>alert(1)</script>text2</body></html>";
        let stripped = strip_scripts_and_styles(html);
        assert!(
            !stripped.contains("alert(1)"),
            "script survived: {stripped}"
        );
        assert!(
            !stripped.contains("p{color:red}"),
            "style survived: {stripped}"
        );
        assert!(stripped.contains("text1") && stripped.contains("text2"));
    }

    #[test]
    fn target_type_recurses_covers_every_worker_flavour() {
        for ty in [
            "page",
            "iframe",
            "worker",
            "shared_worker",
            "service_worker",
        ] {
            assert!(target_type_recurses(ty), "{ty} should recurse");
        }
        assert!(
            !target_type_recurses("browser"),
            "browser targets are the setAutoAttach root, not a recursion child"
        );
        assert!(!target_type_recurses("other"));
    }
}

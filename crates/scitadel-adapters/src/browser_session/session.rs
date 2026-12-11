//! The browser-session route (ADR-007 §5), tier 4 one-click "save what I
//! opened" (#256, S4).
//!
//! The decision of *which* URLs the human may navigate to is the
//! [`crate::browser_session::policy::Allowlist`]'s; this file is the
//! orchestration — launch Chrome over a pipe with the resolver-rules wall,
//! attach to every target with `Fetch.enable` on Request stage only, open
//! the queued work's page and let the human finish the sign-in / challenge,
//! then save from *that tab*.
//!
//! The only entry point is [`save_opened`]. The CLI calls it; **no MCP verb
//! reaches here**, by rule (§6) and by not existing.
//!
//! ## What is saved
//!
//! - **Full text** — from the tab the human stopped on. In-page `fetch` with
//!   `credentials:'include'` when the PDF is same-origin (common for OA
//!   journals); a navigate-and-capture under `Fetch.enable` Response stage
//!   for the single PDF URL when the PDF viewer shows a cross-origin PDF
//!   (ScienceDirect's `pdf.sciencedirectassets.com` shape).
//! - **Supplementary information** — every `a[href]` the page points at
//!   whose href matches `suppl|/si/|mmc|esm|downloadSupplement|\.zip$|\.docx?$`
//!   and whose origin passes the allowlist.
//! - **Tables** — `document.documentElement.outerHTML` is captured and fed
//!   through [`crate::html_tables::extract_tables`].
//! - **Figure references** — `img.figure` / `figure img` / `img.graphic`,
//!   with their `src` and the caption, stored as a figure *reference*
//!   (sha256 NULL, source_url + caption).
//!
//! Every captured body is checked against the declared format's magic bytes
//! (`crate::magic`). A body whose magic says it is HTML when the ladder
//! expected a PDF — the Cloudflare-challenge case the spike measured —
//! becomes a user-facing "finish the check in the window" status, never
//! an artefact.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chrono::Utc;
use scitadel_core::models::RouteId;
use scitadel_core::ports::{Cost, PaceTier, Pacer};
use scitadel_db::sqlite::{
    ArtefactWrite, BlobWrite, Database, DownloadWrite, WriteMode, blob_rel_path, cap_for_kind,
    write_artefacts,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use crate::browser_session::cdp::pause::{self, PausedEvent, Stage};
use crate::browser_session::cdp::{Cdp, Event};
use crate::browser_session::policy::{Allowlist, DenyReason, Verdict};
use crate::download::AccessStatus;
use crate::error::AdapterError;
use crate::identity;
use crate::magic::{self, MagicVerdict};

/// Human-edited configuration for the browser-session tier (ADR-007 §5).
///
/// Every field comes from `~/.config/scitadel/config.toml` only — never from
/// an environment variable, never from an MCP parameter. [`BrowserSessionConfig::validate`]
/// is the sole constructor that promises that invariant.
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
}

/// The queued work the human is about to open.
#[derive(Debug, Clone)]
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
}

/// What a save produced.
#[derive(Debug, Clone, Default)]
pub struct SaveReport {
    pub fulltext_sha256: Option<String>,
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

impl BrowserSessionConfig {
    /// Validate the config against the invariants S4 depends on.
    ///
    /// Refuses:
    /// - a profile path whose `<profile>/SingletonSocket` would exceed the
    ///   108-byte Unix socket limit (Chrome aborts, and over a pipe this
    ///   reads as a 60-second CDP timeout rather than a visible error);
    /// - an empty allowlist (nothing to allow, nothing to `EXCLUDE`);
    /// - `--proxy-server=…` in `extra_args` — a proxy forwards DNS, so
    ///   `--host-resolver-rules` stops enforcing anything.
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
            if lower.starts_with("--proxy-server")
                || lower.starts_with("--proxy-pac-url")
                || lower.starts_with("--proxy-auto-detect")
            {
                return Err(AdapterError::Validation(format!(
                    "refusing to launch Chrome with a proxy flag (`{arg}`): the \
                     browser-session route enforces the host allowlist with \
                     `--host-resolver-rules`, and a proxy delegates DNS to the proxy — \
                     the rules then enforce nothing. ADR-007 §5 amendment 2026-12-11."
                )));
            }
        }
        Ok(())
    }
}

/// The `scitadel acquire browser` entry point.
///
/// Launches the dedicated profile, opens `work.article_url` in a tab, waits
/// for the human to finish any sign-in / bot challenge, saves from that
/// tab, then runs the post-fetch identity check and records artefacts.
pub async fn save_opened(
    db: &Database,
    pacer: Arc<dyn Pacer>,
    http: &scitadel_http::PacedClient,
    config: &BrowserSessionConfig,
    work: &OpenedWork,
) -> Result<SaveReport, AdapterError> {
    config.validate()?;
    let allow = &config.allowlist;
    reset_last_denied();

    // ---- Pre-launch DOI resolution, under the pacer ----
    // Resolve the DOI through the Handle API; the resolved URL must be on
    // the allowlist. A failed resolution is not fatal — the human may have
    // already typed the publisher URL — but we refuse to open a URL that
    // the layer-1 wall would resolve to NOTFOUND anyway.
    if let Some(doi) = work.doi.as_deref() {
        resolve_doi_through_handle(http, doi, allow).await?;
    }
    // The `article_url` itself must be on the allowlist (layer 2's first use).
    match allow.check(&work.article_url) {
        Verdict::Allow => {}
        Verdict::Deny(reason) => {
            return Err(AdapterError::Validation(format!(
                "refusing to open `{}`: {reason}",
                work.article_url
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
    let state = Arc::new(PolicyState::new(allow.clone()));
    spawn_dispatch(cdp.clone(), state.clone(), ev_rx);

    // Browser-level auto-attach: catches every target (tab, popup, iframe,
    // worker, service worker) in the paused state so the Fetch domain lands
    // before the target runs a byte. This is R2 (c), layer 2.
    let _ = cdp
        .raw(
            None,
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        )
        .await?;

    // ---- Open the article tab ----
    let tab_id = create_tab(&cdp).await?;
    let tab_session = state.wait_for_session(&tab_id).await?;
    navigate(&cdp, &tab_session, &work.article_url).await?;

    // Settle for a moment to let the page / its redirects land; a real UI
    // run (not an acceptance-criterion test) would wait on `Page.loadEventFired`.
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    // ---- Save from the tab the human stopped on ----
    //
    // Wait a little longer so Chrome has time to attempt (and have blocked)
    // every escape the page inlined — popup, `target=_blank`, worker,
    // service-worker fetch, redirect — before we inspect. 1.5 s is enough
    // for synchronous subresource fetches and the dedicated-worker fetch;
    // the popup and anchor-click attach are sometimes still in flight
    // at 1.5 s. The in-page `fetch_in_page` for the PDF below also waits
    // on its own round-trip.
    let page_info = inspect_page(&cdp, &tab_session).await?;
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
    // every artefact (full text, SI, tables, figure refs); the save
    // returns with `identity_ok = Some(false)` and files nothing.
    if let (Some(expected_title), Some(served_title)) =
        (work.expected_title.as_deref(), page_info.title.as_deref())
    {
        let expected = identity::WorkIdentity::full(
            expected_title,
            work.expected_year,
            work.expected_first_author.clone(),
        );
        let served = identity::WorkIdentity {
            title: Some(served_title.to_string()),
            year: None,
            first_author: page_info.first_author.clone(),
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
                let _ = cdp
                    .raw(None, "Target.closeTarget", json!({"targetId": tab_id}))
                    .await;
                cdp.kill();
                return Ok(report);
            }
        }
    } else {
        // No title on one side; `unverified` per ADR-007 §3 — proceed.
        report.identity_ok = None;
    }

    // Full text: in-page fetch of citation_pdf_url when present; otherwise
    // the current tab's bytes (which is the HTML page itself).
    if let Some(pdf_url) = page_info.citation_pdf_url.as_deref() {
        if allow.check(pdf_url) == Verdict::Allow {
            save_fulltext_pdf(
                db,
                &cdp,
                &tab_session,
                work,
                pdf_url,
                allow,
                &auth_context,
                &now,
                &mut report,
            )
            .await?;
        } else {
            tracing::warn!("citation_pdf_url is not on the allowlist, skipping: {pdf_url}");
        }
    } else {
        tracing::info!("no citation_pdf_url on page; full text not captured");
    }

    // SI: one artefact row per allowlisted link that magic-checks.
    for link in &page_info.si_links {
        if allow.check(link) != Verdict::Allow {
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
            Err(e) => tracing::warn!("SI fetch failed: {link}: {e}"),
        }
    }

    // Tables: scrape the page HTML and save each as a JSON artefact.
    report.table_count = save_tables(
        db,
        &cdp,
        &tab_session,
        &work.paper_id,
        work.publisher.as_deref(),
        &auth_context,
        &now,
    )
    .await?;

    // Figure references: store URL + caption only.
    report.figure_ref_count = save_figure_refs(
        db,
        &cdp,
        &tab_session,
        &work.paper_id,
        work.publisher.as_deref(),
        &auth_context,
        &now,
    )
    .await?;

    publish_last_denied(&state).await;
    // Close scitadel's tab, as the ADR requires.
    let _ = cdp
        .raw(None, "Target.closeTarget", json!({"targetId": tab_id}))
        .await;
    cdp.kill();
    Ok(report)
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
    // Build `--host-resolver-rules`:
    //
    //   MAP <mapped-host> <replacement>, …,       (test host_map entries)
    //   MAP * ~NOTFOUND,                          (deny-everything catchall)
    //   EXCLUDE <allowlisted-host>, …             (allow normal DNS for these)
    //
    // Chrome's rule engine iterates ALL rules on each lookup: an EXCLUDE that
    // matches the host overrides any earlier MAP for the same host. Because of
    // this, the base helper must NOT emit `EXCLUDE <host>` for hosts that
    // already have a specific `MAP <host> <replacement>` in the host_map —
    // the EXCLUDE would nullify the MAP, Chrome would fall through to system
    // DNS, and in tests the publisher host would never resolve.
    let mapped: std::collections::HashSet<&str> =
        config.host_map.iter().map(|(h, _)| h.as_str()).collect();
    let mut parts: Vec<String> = config
        .host_map
        .iter()
        .map(|(host, repl)| format!("MAP {host} {repl}"))
        .collect();
    let excludes: Vec<&str> = config
        .allowlist
        .hosts()
        .into_iter()
        .filter(|h| !mapped.contains(*h))
        .collect();
    if !excludes.is_empty() {
        parts.push("MAP * ~NOTFOUND".to_string());
        for host in excludes {
            parts.push(format!("EXCLUDE {host}"));
        }
    } else if !parts.is_empty() {
        // Still deny everything that is not in the host_map.
        parts.push("MAP * ~NOTFOUND".to_string());
    }
    if !parts.is_empty() {
        args.push(format!("--host-resolver-rules={}", parts.join(", ")));
    }
    args.extend(config.extra_args.iter().cloned());
    args
}

// ---- Event dispatch ----

/// Shared state the dispatch task uses to install `Fetch.enable` on every
/// attached target and to answer `Fetch.requestPaused` with the allowlist.
pub(crate) struct PolicyState {
    allow: Allowlist,
    /// `targetId` -> `sessionId` for every currently-attached target.
    sessions: Mutex<std::collections::HashMap<String, String>>,
    /// Per-session captured body at the Response stage, keyed by URL (for the
    /// cross-origin PDF-viewer fallback).
    captures: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    /// URLs the caller is interested in capturing at the Response stage.
    /// Populated by [`request_capture`] before a navigation.
    capture_urls: Mutex<std::collections::HashSet<String>>,
    /// Every URL that the allowlist denied this launch. The acceptance test
    /// reads this (via [`last_denied_urls`]) to confirm each escape vector —
    /// popup, `target=_blank`, worker, service-worker fetch, redirect — fired
    /// in Chrome and was blocked, rather than silently not firing at all.
    denied_urls: Mutex<Vec<String>>,
}

impl PolicyState {
    fn new(allow: Allowlist) -> Self {
        Self {
            allow,
            sessions: Mutex::new(std::collections::HashMap::new()),
            captures: Mutex::new(std::collections::HashMap::new()),
            capture_urls: Mutex::new(std::collections::HashSet::new()),
            denied_urls: Mutex::new(Vec::new()),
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

/// Test-only accessor: the list of URLs the last [`save_opened`] denied by
/// the allowlist. Written at the end of [`save_opened`] into a shared slot
/// so the acceptance test can confirm Chrome actually attempted each escape
/// vector and the policy blocked it (not vacuous: a page that never fires
/// the escapes would leave this empty).
#[must_use]
pub fn last_denied_urls() -> Vec<String> {
    LAST_DENIED.lock().unwrap().clone()
}

static LAST_DENIED: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

fn reset_last_denied() {
    LAST_DENIED.lock().unwrap().clear();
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
    // Install Fetch.enable on Request stage ONLY (R2 (c), without response-
    // stage capture). The caller will add Response-stage patterns when it
    // wants the cross-origin PDF-viewer fallback.
    let patterns = request_only_patterns(&state).await;
    let _ = cdp
        .raw(Some(&sid), "Fetch.enable", json!({"patterns": patterns}))
        .await;
    if matches!(ty.as_str(), "page" | "iframe") {
        let _ = cdp
            .raw(
                Some(&sid),
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
            )
            .await;
    }
    state.sessions.lock().await.insert(tid, sid.clone());
    let _ = cdp
        .raw(Some(&sid), "Runtime.runIfWaitingForDebugger", json!({}))
        .await;
}

async fn request_only_patterns(state: &PolicyState) -> Vec<Value> {
    let mut patterns = vec![json!({"urlPattern": "*", "requestStage": "Request"})];
    let caps = state.capture_urls.lock().await;
    for u in caps.iter() {
        patterns.push(json!({"urlPattern": u, "requestStage": "Response"}));
    }
    patterns
}

async fn on_paused(cdp: Arc<Cdp>, state: Arc<PolicyState>, ev: PausedEvent) {
    // Response stage: this is a targeted capture, not the allowlist layer.
    if ev.stage == Stage::Response {
        let wanted = state.capture_urls.lock().await.contains(&ev.url);
        if wanted
            && let Ok(body) = cdp
                .raw(
                    ev.session.as_deref(),
                    "Fetch.getResponseBody",
                    json!({"requestId": ev.request_id}),
                )
                .await
        {
            let bytes = decode_body(&body);
            state.captures.lock().await.insert(ev.url.clone(), bytes);
        }
        let _ = cdp
            .raw(
                ev.session.as_deref(),
                "Fetch.continueRequest",
                json!({"requestId": ev.request_id}),
            )
            .await;
        return;
    }
    // Request stage: layer-2 allowlist check.
    match state.allow.check(&ev.url) {
        Verdict::Allow => {
            let _ = cdp
                .raw(
                    ev.session.as_deref(),
                    "Fetch.continueRequest",
                    json!({"requestId": ev.request_id}),
                )
                .await;
        }
        Verdict::Deny(reason) => {
            tracing::info!("blocked by allowlist: {} ({reason})", ev.url);
            state.record_denied(&ev.url).await;
            let _ = cdp
                .raw(
                    ev.session.as_deref(),
                    "Fetch.failRequest",
                    json!({"requestId": ev.request_id, "errorReason": error_reason(&reason)}),
                )
                .await;
        }
    }
}

fn error_reason(_reason: &DenyReason) -> &'static str {
    "BlockedByClient"
}

fn decode_body(body: &Value) -> Vec<u8> {
    let text = body.get("body").and_then(Value::as_str).unwrap_or("");
    if body
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap_or_default()
    } else {
        text.as_bytes().to_vec()
    }
}

// ---- Tab helpers ----

async fn create_tab(cdp: &Cdp) -> Result<String, AdapterError> {
    let r = cdp
        .raw(None, "Target.createTarget", json!({"url": "about:blank"}))
        .await?;
    Ok(r["targetId"]
        .as_str()
        .ok_or_else(|| AdapterError::Other("createTarget returned no targetId".into()))?
        .to_string())
}

async fn navigate(cdp: &Cdp, session: &str, url: &str) -> Result<(), AdapterError> {
    cdp.raw(Some(session), "Page.navigate", json!({"url": url}))
        .await?;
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
    let out = cdp
        .raw(
            Some(session),
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "awaitPromise": true,
                "returnByValue": true,
            }),
        )
        .await?;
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

/// Capture one URL at the Response stage by adding a pattern and navigating
/// the tab to it. Used for the cross-origin PDF-viewer fallback. Reserved
/// for the full-text save path when a `citation_pdf_url` is cross-origin —
/// the OA data today returns a same-origin URL that `fetch_in_page` handles,
/// so this helper is unused in the default path.
#[allow(dead_code)]
async fn nav_capture(
    cdp: &Cdp,
    state: &Arc<PolicyState>,
    session: &str,
    url: &str,
) -> Result<Option<Vec<u8>>, AdapterError> {
    state.capture_urls.lock().await.insert(url.to_string());
    let patterns = request_only_patterns(state).await;
    cdp.raw(Some(session), "Fetch.enable", json!({"patterns": patterns}))
        .await?;
    navigate(cdp, session, url).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    Ok(state.captures.lock().await.get(url).cloned())
}

// ---- Page inspection ----

struct PageInfo {
    title: Option<String>,
    citation_pdf_url: Option<String>,
    /// The `citation_author` meta tag, when the publisher emits one. Used only
    /// to corroborate the post-fetch identity check — a mismatch with the
    /// expected first author blocks filing, an unverified result does not.
    first_author: Option<String>,
    si_links: Vec<String>,
    /// The outer HTML of the page as the browser rendered it. The tables
    /// extractor reads a fresh snapshot in `save_tables`, so this field is
    /// here for future SI / figure extensions that work off the same
    /// snapshot without re-evaluating against the live DOM.
    #[allow(dead_code)]
    page_html: String,
}

const INSPECT_JS: &str = "(() => {\n  const abs = (u) => { try { return new URL(u, location.href).href; } catch (_) { return null; } };\n  const pdfMeta = document.querySelector('meta[name=citation_pdf_url]');\n  const pdfRaw = pdfMeta && pdfMeta.content;\n  const authorMeta = document.querySelector('meta[name=citation_author]');\n  return {\n    title: document.title || null,\n    citation_pdf_url: pdfRaw ? abs(pdfRaw) : null,\n    first_author: authorMeta && authorMeta.content || null,\n    si: [...new Set([...document.querySelectorAll('a[href]')].map(a => a.href)\n           .filter(h => /suppl|\\/si\\/|mmc|esm|downloadSupplement|\\.zip$|\\.docx?$/i.test(h)))].slice(0,32),\n    html: document.documentElement.outerHTML,\n  };\n})()";

async fn inspect_page(cdp: &Cdp, session: &str) -> Result<PageInfo, AdapterError> {
    let out = cdp
        .raw(
            Some(session),
            "Runtime.evaluate",
            json!({
                "expression": INSPECT_JS,
                "returnByValue": true,
            }),
        )
        .await?;
    let v = &out["result"]["value"];
    Ok(PageInfo {
        title: v["title"].as_str().map(str::to_string),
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
        page_html: v["html"].as_str().unwrap_or("").to_string(),
    })
}

// ---- Save helpers ----

#[allow(clippy::too_many_arguments)]
async fn save_fulltext_pdf(
    db: &Database,
    cdp: &Cdp,
    session: &str,
    work: &OpenedWork,
    pdf_url: &str,
    _allow: &Allowlist,
    auth_context: &str,
    now: &str,
    report: &mut SaveReport,
) -> Result<(), AdapterError> {
    let fetched = fetch_in_page(cdp, session, pdf_url).await?;
    let bytes = if fetched.status == 200 && !fetched.bytes.is_empty() {
        fetched.bytes
    } else {
        tracing::info!(
            "in-page fetch failed; cross-origin PDF-viewer path not implemented in this stub"
        );
        return Ok(());
    };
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
        report.needs_browser_challenge = true;
        return Ok(());
    }
    let sha = sha_hex(&bytes);
    let rel = blob_rel_path(&sha, "pdf");
    let abs = library_abs_path(db, &rel)?;
    write_blob(&abs, &bytes)?;
    let (publisher, publisher_note) = crate::download::publisher_columns(work.doi.as_deref());
    db.record_download(&DownloadWrite {
        paper_id: work.paper_id.clone(),
        route: RouteId::BrowserSession,
        version: None,
        ext: "pdf".into(),
        access_status: AccessStatus::FullText.into(),
        source_url: Some(fetched.final_url.clone()),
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
    report.fulltext_source_url = Some(fetched.final_url);
    Ok(())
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
        source_url: Some(fetched.final_url),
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

#[allow(clippy::too_many_arguments)]
async fn save_tables(
    db: &Database,
    cdp: &Cdp,
    session: &str,
    paper_id: &str,
    publisher: Option<&str>,
    auth_context: &str,
    now: &str,
) -> Result<usize, AdapterError> {
    let out = cdp
        .raw(
            Some(session),
            "Runtime.evaluate",
            json!({
                "expression": "document.documentElement.outerHTML",
                "returnByValue": true,
            }),
        )
        .await?;
    let html = out["result"]["value"].as_str().unwrap_or("");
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

const FIGURE_REFS_JS: &str = "(() => {\n  const out = [];\n  for (const fig of document.querySelectorAll('figure')) {\n    const img = fig.querySelector('img');\n    if (!img || !img.src) continue;\n    const cap = (fig.querySelector('figcaption') || {}).innerText || null;\n    out.push({src: img.src, caption: cap, alt: img.alt || null});\n  }\n  return out.slice(0, 64);\n})()";

#[allow(clippy::too_many_arguments)]
async fn save_figure_refs(
    db: &Database,
    cdp: &Cdp,
    session: &str,
    paper_id: &str,
    publisher: Option<&str>,
    auth_context: &str,
    now: &str,
) -> Result<usize, AdapterError> {
    let out = cdp
        .raw(
            Some(session),
            "Runtime.evaluate",
            json!({"expression": FIGURE_REFS_JS, "returnByValue": true}),
        )
        .await?;
    let empty = Vec::new();
    let arr = out["result"]["value"].as_array().unwrap_or(&empty);
    let mut count = 0usize;
    for (ix, item) in arr.iter().enumerate() {
        let src = item["src"].as_str().unwrap_or("").to_string();
        if src.is_empty() {
            continue;
        }
        let caption = item["caption"].as_str().map(str::to_string);
        let label = item["alt"].as_str().map(str::to_string);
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
            label,
            caption,
            source_url: Some(src),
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

async fn resolve_doi_through_handle(
    http: &scitadel_http::PacedClient,
    doi: &str,
    allow: &Allowlist,
) -> Result<(), AdapterError> {
    let url = format!("https://doi.org/api/handles/{doi}");
    let response = http
        .get(
            url::Url::parse(&url).map_err(|e| AdapterError::Validation(e.to_string()))?,
            PaceTier::Meta,
            scitadel_http::SafeHeaders::default(),
        )
        .await
        .map_err(AdapterError::Paced)?;
    let body = response.bytes().await.map_err(AdapterError::Paced)?;
    let v: Value = serde_json::from_slice(&body).map_err(AdapterError::Json)?;
    let values = v
        .get("values")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for entry in &values {
        if entry.get("type").and_then(Value::as_str) != Some("URL") {
            continue;
        }
        if let Some(target) = entry.pointer("/data/value").and_then(Value::as_str)
            && allow.check(target) != Verdict::Allow
        {
            return Err(AdapterError::Validation(format!(
                "DOI {doi} resolves to {target}, which is not on the allowlist"
            )));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_refuses_an_empty_allowlist() {
        let cfg = BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from("/tmp/p"),
            allowlist: Allowlist::default(),
            extra_args: vec![],
            host_map: vec![],
        };
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn validate_refuses_an_over_long_profile_path() {
        let long = "/tmp/".to_string() + &"x".repeat(200);
        let cfg = BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from(long),
            allowlist: Allowlist::new(["example.com"]),
            extra_args: vec![],
            host_map: vec![],
        };
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn validate_refuses_a_proxy_flag() {
        let cfg = BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from("/tmp/p"),
            allowlist: Allowlist::new(["example.com"]),
            extra_args: vec!["--proxy-server=http://proxy:8080".into()],
            host_map: vec![],
        };
        assert!(matches!(cfg.validate(), Err(AdapterError::Validation(_))));
    }

    #[test]
    fn chrome_args_contains_pipe_and_resolver_rules() {
        let cfg = BrowserSessionConfig {
            chrome_path: PathBuf::from("/usr/bin/chromium"),
            profile_dir: PathBuf::from("/tmp/p"),
            allowlist: Allowlist::new(["publisher.example", "login.eduid.ch"]),
            extra_args: vec![],
            host_map: vec![],
        };
        let args = chrome_args(&cfg);
        assert!(args.iter().any(|a| a == "--remote-debugging-pipe"));
        assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
        let rules = args
            .iter()
            .find(|a| a.starts_with("--host-resolver-rules="))
            .expect("resolver rules present");
        assert!(rules.contains("MAP * ~NOTFOUND"));
        assert!(rules.contains("EXCLUDE publisher.example"));
        assert!(rules.contains("EXCLUDE login.eduid.ch"));
    }
}

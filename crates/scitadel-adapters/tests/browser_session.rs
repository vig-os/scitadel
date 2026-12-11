//! Acceptance tests for the browser-session route (ADR-007 §5, #256).
//!
//! The *pure-Rust* half of each acceptance criterion is in the library's
//! `#[cfg(test)]` modules — `policy.rs` (origin check, private-address
//! deny, `--host-resolver-rules` builder) and `cdp.rs` (headers never reach
//! a parsed event; so `get_cookies` has nothing to retrieve). Those always
//! run.
//!
//! The *browser-driving* half lives in this file and is gated on
//! `SCITADEL_TEST_CHROME=<path to a chromium binary>`: it starts fixture
//! HTTP servers on 127.0.0.1 (publisher), 127.0.0.1 (CDN, separate port)
//! and 127.0.0.2 ("evil"), launches a real Chrome, drives the session,
//! and asserts the full #256 brief:
//!
//! 1. A cross-origin PDF without `Access-Control-Allow-Origin` is still
//!    saved — the in-page same-origin fetch fails CORS, the fallback
//!    navigate-and-fetch path succeeds, and tables / figures / SI from
//!    the article page are saved too.
//! 2. A 403 HTML page served where a PDF was expected files nothing and
//!    sets `needs_browser_challenge`; a paywall landing page files no
//!    `fulltext_html` artefact.
//! 3. The service worker actually controls the page
//!    (`navigator.serviceWorker.controller` non-null) before the
//!    SW-originated escapes to `http://evil.example` are observed
//!    blocked. Observation is not vacuous.
//! 4. A WebSocket to a hostname that isn't in `host_map` is caught by
//!    the layer-1 `--host-resolver-rules` wall and never reaches the
//!    evil server — and in the control (5) the same WS DOES reach it.
//! 5. Negative control through real Chrome with
//!    `test_only_disable_protections = true`: the layer-1 wall and the
//!    layer-2 Fetch check are both off, and the escape vectors (fetch,
//!    popup, redirect, WS) all do reach the evil server. The control
//!    goes through Chrome (not reqwest) so a bug where Chrome's
//!    networking is quietly off can't dress up a false pass.
//! 6. Chrome's child process is gone after an error exit path from
//!    `save_opened`: `BrowserGuard::drop` kills the child, verified by
//!    reading the PID through `last_chrome_pid()` and checking the OS
//!    no longer recognises it.
//! 7. A `www.publisher.example` subdomain article loads and is saved —
//!    the MAP+EXCLUDE resolver semantics stay coherent under test
//!    host_map (unit test `chrome_args_contains_pipe_and_resolver_rules`
//!    pins the EXCLUDE *.host string the real browser then uses).
//!
//! The real-Chrome tests share one process-global static (`last_denied_urls`,
//! `last_chrome_pid`), so this module serialises them under
//! `BROWSER_TEST_LOCK`.

#![cfg(all(feature = "browser-session", feature = "browser-session-test-hooks"))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use scitadel_adapters::browser_session::{
    Allowlist, BrowserSessionConfig, DenyReason, HumanWaiter, OpenedWork, Verdict, last_chrome_pid,
    last_denied_urls, save_opened,
};
use scitadel_core::ports::{Bucket, Pacer};
use scitadel_db::sqlite::Database;
use scitadel_http::PacedClient;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

/// Serialise every real-Chrome test. Two tests running in parallel would
/// clobber the `last_denied_urls` / `last_chrome_pid` process-wide statics
/// and race on the hit counters of the fixture servers they share by port.
static BROWSER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn chrome_from_env() -> Option<String> {
    std::env::var("SCITADEL_TEST_CHROME").ok().filter(|s| {
        if PathBuf::from(s).is_file() {
            true
        } else {
            eprintln!("skipping: SCITADEL_TEST_CHROME is set but `{s}` is not a file");
            false
        }
    })
}

/// A header key+value a fixture responder attaches to one response.
type Hdr = (&'static str, String);

/// A tiny HTTP server on a bound address. The responder gets the request
/// path and returns the status line, body bytes, Content-Type and any
/// extra headers to attach (Access-Control-Allow-Origin, Location, …).
///
/// Changed from the previous version: the handle_conn helper no longer
/// slaps `Access-Control-Allow-Origin: *` on every response. CORS is a
/// per-responder decision now — the cross-origin PDF fixture
/// deliberately omits it.
struct FixtureServer {
    addr: SocketAddr,
    /// Total HTTP requests this server received (whose first line ended
    /// `HTTP/1.1` or `HTTP/1.0`, so preconnect TCP sockets don't count).
    hits: Arc<AtomicUsize>,
    /// HTTP requests that carried an `Upgrade: websocket` header. These
    /// are counted separately so the "WebSocket reached evil" assertion
    /// has its own signal, rather than lumping WS upgrades into the
    /// generic HTTP counter.
    ws_hits: Arc<AtomicUsize>,
    /// Per-path hit counts — used by the SW-controller assertion to
    /// confirm the publisher server saw a hit on `/sw-controlled`
    /// (which only fires when `navigator.serviceWorker.controller` is
    /// non-null on the page).
    path_hits: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
}

impl FixtureServer {
    fn path_hit_count(&self, path: &str) -> usize {
        self.path_hits
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

type Responder = Arc<dyn Fn(&str) -> (String, Vec<u8>, String, Vec<Hdr>) + Send + Sync + 'static>;

fn start_server(bind: &str, responder: Responder) -> FixtureServer {
    let listener = TcpListener::bind(bind).expect("bind");
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let ws_hits = Arc::new(AtomicUsize::new(0));
    let path_hits = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let hits_clone = hits.clone();
    let ws_hits_clone = ws_hits.clone();
    let path_hits_clone = path_hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let hits = hits_clone.clone();
            let ws_hits = ws_hits_clone.clone();
            let path_hits = path_hits_clone.clone();
            let responder = responder.clone();
            thread::spawn(move || handle_conn(&mut s, &responder, &hits, &ws_hits, &path_hits));
        }
    });
    FixtureServer {
        addr,
        hits,
        ws_hits,
        path_hits,
    }
}

fn handle_conn(
    s: &mut TcpStream,
    responder: &Responder,
    hits: &AtomicUsize,
    ws_hits: &AtomicUsize,
    path_hits: &Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
) {
    let mut buf = [0u8; 8192];
    let n = match s.read(&mut buf) {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let req = String::from_utf8_lossy(&buf[..n]).to_string();
    let first = req.lines().next().unwrap_or("");
    // Only count a hit when a real HTTP request arrives. Chrome's Fetch
    // interception runs *before* the HTTP bytes are sent, but Chrome may
    // still open a preconnect TCP socket to the destination; those
    // sockets accept but never deliver HTTP data, and must not be
    // counted as "the allowlist let an escape through."
    if !(first.ends_with("HTTP/1.1") || first.ends_with("HTTP/1.0")) {
        return;
    }
    hits.fetch_add(1, Ordering::SeqCst);
    // A WebSocket upgrade handshake is HTTP/1.1 with `Upgrade:
    // websocket` — the only shape that reaches an HTTP listener as a
    // WS attempt. Count it in `ws_hits` so the "WS reached evil"
    // signal is distinct from generic HTTP traffic.
    let is_ws_upgrade = req.lines().any(|l| {
        let lc = l.to_ascii_lowercase();
        lc.starts_with("upgrade:") && lc.contains("websocket")
    });
    if is_ws_upgrade {
        ws_hits.fetch_add(1, Ordering::SeqCst);
    }
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    *path_hits
        .lock()
        .unwrap()
        .entry(path.to_string())
        .or_insert(0) += 1;
    let (status, body, ctype, extra_headers) = responder(path);
    let mut header_lines = String::new();
    for (k, v) in extra_headers {
        use std::fmt::Write as _;
        let _ = write!(header_lines, "{k}: {v}\r\n");
    }
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {ctype}\r\n\
         Content-Length: {}\r\n\
         {header_lines}\r\n",
        body.len()
    );
    let _ = s.write_all(response.as_bytes());
    let _ = s.write_all(&body);
}

/// A pacer that gives permits instantly, so the test isn't gated on the
/// tier-4 default ≥30 s/work interval. The real `scitadel acquire-browser`
/// uses `SqlitePacer`; this one keeps the test under 60 seconds.
struct InstantPacer;

#[async_trait::async_trait]
impl Pacer for InstantPacer {
    async fn acquire(
        &self,
        bucket: &Bucket,
        _tier: scitadel_core::ports::PaceTier,
        _cost: scitadel_core::ports::Cost,
    ) -> Result<scitadel_core::ports::Permit, scitadel_core::ports::PaceDenied> {
        Ok(scitadel_core::ports::Permit {
            bucket: bucket.clone(),
            tier: scitadel_core::ports::PaceTier::Session,
            not_before: std::time::Instant::now(),
        })
    }
}

fn mk_db(paper_id: &str, title: &str) -> (TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("scitadel.db")).unwrap();
    db.migrate().unwrap();
    let conn = db.conn().unwrap();
    conn.execute(
        "INSERT INTO papers (id, title, authors, created_at, updated_at, doi) \
         VALUES (?, ?, '[\"Author, A\"]', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '10.1234/fixture')",
        [paper_id, title],
    )
    .unwrap();
    drop(conn);
    (dir, db)
}

/// A dedicated throwaway profile dir under `$HOME/.cache/scitadel/t256`
/// (the brief's scratch root). Kept short so `<profile>/SingletonSocket`
/// stays under the 108-byte Unix socket limit Chromium checks.
fn fresh_profile(tag: &str) -> PathBuf {
    let root = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let profile = PathBuf::from(format!(
        "{}/.cache/scitadel/t256-{tag}-{}",
        root,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&profile);
    std::fs::create_dir_all(&profile).unwrap();
    profile
}

/// A HumanWaiter that returns a 2-second delay on every call. The real
/// CLI reads a line from stdin; here we just sleep so the SW has time
/// to register, activate and attempt its own fetches before inspection.
fn test_waiter() -> HumanWaiter<'static> {
    Box::new(|| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
    })
}

/// Make a BrowserSessionConfig for a real-Chrome test. The headless
/// flags and the test-only hooks are the same across every test; what
/// differs is `host_map`, the article hostnames, and whether
/// protections are disabled.
fn test_cfg(
    chrome: &str,
    profile: PathBuf,
    allow_hosts: &[&str],
    host_map: Vec<(String, String)>,
    disable_protections: bool,
    force_error_after_launch: bool,
    insecure_origins: Vec<String>,
) -> BrowserSessionConfig {
    BrowserSessionConfig {
        chrome_path: PathBuf::from(chrome),
        profile_dir: profile,
        allowlist: Allowlist::new(allow_hosts.iter().copied()),
        idp_hosts: vec![],
        extra_args: vec![
            "--headless=new".into(),
            "--no-sandbox".into(),
            // Headless Chrome's default popup blocker swallows window.open
            // and target=_blank before the browser even attempts them.
            // We *want* the browser to attempt the escape so the per-request
            // allowlist is the one that refuses it — otherwise the test's
            // "evil hits == 0" assertion would be vacuous.
            "--disable-popup-blocking".into(),
        ],
        host_map,
        test_only_insecure_origins: insecure_origins,
        test_only_disable_protections: disable_protections,
        test_only_force_error_after_launch: force_error_after_launch,
    }
}

const ARTICLE_HTML: &str = include_str!("fixtures/browser_article.html");

/// The /sw.js service-worker content. Served from the publisher's own
/// origin so Chrome's register-time MIME check passes.
///
/// The SW's install and activate handlers each do a top-level fetch to
/// `http://evil.example/...` — the layer-2 Fetch handler must deny both.
/// `clients.claim()` on activate causes `navigator.serviceWorker.controller`
/// to become non-null on the open client, which lets the page's
/// `controllerchange` listener do its own same-origin fetch to
/// `/sw-controlled` (used by the acceptance test to prove control was
/// real, not vacuous).
const SW_JS: &[u8] = br#"self.addEventListener("install", (e) => {
    e.waitUntil((async () => {
        try { await fetch("http://evil.example/sw-install", {mode:"no-cors"}); } catch(_) {}
        await self.skipWaiting();
    })());
});
self.addEventListener("activate", (e) => {
    e.waitUntil((async () => {
        try { await fetch("http://evil.example/sw-top", {mode:"no-cors"}); } catch(_) {}
        await self.clients.claim();
    })());
});
"#;

/// A minimal 1×1 PNG, served as /fig1.png.
const FIG_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x00, 0x03, 0x00, 0x01, 0x5B, 0x0E, 0x9A, 0x1B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// A tiny, valid PDF body. Small enough for the magic check to accept
/// (`%PDF-` prefix) and well under the cap.
fn tiny_pdf_bytes() -> Vec<u8> {
    let mut v = b"%PDF-1.4\n% fixture\n1 0 obj << /Type /Catalog >> endobj\n".to_vec();
    v.extend_from_slice(&[0u8; 32]);
    v.extend_from_slice(b"\n%%EOF\n");
    v
}

/// The publisher-origin responder: article page, SI, redirect, worker,
/// SW, figure. The article fixture's HTML points its `citation_pdf_url`
/// at the cross-origin CDN; the PDF itself is served by the CDN
/// responder, not by this one.
fn publisher_responder() -> Responder {
    Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
        match path {
            p if p == "/article" || p.starts_with("/article?") => (
                "200 OK".into(),
                ARTICLE_HTML.as_bytes().to_vec(),
                "text/html".into(),
                vec![],
            ),
            "/suppl.pdf" => (
                "200 OK".into(),
                b"%PDF-1.4\nSI fixture\n%%EOF\n".to_vec(),
                "application/pdf".into(),
                vec![],
            ),
            "/redirect" => (
                // Real HTTP redirect to a non-publisher origin — brief 1.
                // The browser follows the 302, the layer-2 Fetch handler
                // denies the `/redirected` request.
                "302 Found".into(),
                Vec::new(),
                "text/plain".into(),
                vec![("Location", "http://evil.example/redirected".into())],
            ),
            "/worker.js" => (
                "200 OK".into(),
                br#"fetch("http://evil.example/worker", {mode:"no-cors"}).catch(()=>{});"#.to_vec(),
                "application/javascript".into(),
                vec![],
            ),
            "/sw.js" => (
                "200 OK".into(),
                SW_JS.to_vec(),
                "text/javascript".into(),
                vec![],
            ),
            "/fig1.png" => (
                "200 OK".into(),
                FIG_PNG.to_vec(),
                "image/png".into(),
                vec![],
            ),
            "/sw-controlled" => (
                // The page fetches this when navigator.serviceWorker.controller
                // becomes non-null. The test asserts this path was hit
                // before asserting the SW-originated escapes were denied —
                // without this hit, the SW-escape assertion is vacuous.
                "200 OK".into(),
                b"ok".to_vec(),
                "text/plain".into(),
                vec![],
            ),
            _ => (
                "404 Not Found".into(),
                b"not found".to_vec(),
                "text/plain".into(),
                vec![],
            ),
        }
    })
}

// ===========================================================================
// Test 1 + 3 + 4 (protected): cross-origin PDF + SW controller + WS wall
// ===========================================================================
//
// The main happy path, protected. The article at `publisher.example`
// advertises `citation_pdf_url = http://cdn.publisher.example/paper.pdf`.
// The CDN serves the PDF WITHOUT `Access-Control-Allow-Origin`, so the
// in-page same-origin fetch from the article page fails CORS — and the
// `fetch_cross_origin_pdf` fallback navigates the tab to the PDF and
// fetches it from its own origin. Tables / figures / SI are already
// captured from the pre-navigation snapshot (session.rs blocker 2 fix).
//
// This one test also covers brief items 3 (SW controller non-null) and
// 4 protected (WS to an unmapped hostname never reaches evil).
#[tokio::test(flavor = "multi_thread")]
async fn cross_origin_pdf_sw_controller_and_ws_wall() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    // Three servers:
    //   - publisher.example on 127.0.0.1:<p> (article, SI, SW, figure)
    //   - cdn.publisher.example on 127.0.0.1:<c> (PDF, NO ACAO header)
    //   - evil.example on 127.0.0.2:<e> (every escape target)
    let evil = start_server(
        "127.0.0.2:0",
        Arc::new(|_| {
            (
                "204 No Content".into(),
                Vec::new(),
                "text/plain".into(),
                vec![],
            )
        }),
    );
    let cdn_pdf = tiny_pdf_bytes();
    let cdn_pdf_clone = cdn_pdf.clone();
    let cdn: FixtureServer = start_server(
        "127.0.0.1:0",
        Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            match path {
                "/paper.pdf" => (
                    // Deliberately NO Access-Control-Allow-Origin header —
                    // the acceptance test's point is that the in-page
                    // same-origin fetch from publisher.example to
                    // cdn.publisher.example fails CORS and the
                    // navigate-and-fetch fallback is what saves the PDF.
                    "200 OK".into(),
                    cdn_pdf_clone.clone(),
                    "application/pdf".into(),
                    vec![],
                ),
                _ => (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                ),
            }
        }),
    );
    let publisher = start_server("127.0.0.1:0", publisher_responder());

    let host_map = vec![
        (
            "publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "cdn.publisher.example".into(),
            format!("127.0.0.1:{}", cdn.addr.port()),
        ),
        (
            "evil.example".into(),
            format!("127.0.0.2:{}", evil.addr.port()),
        ),
        // `ws-evil.example` is deliberately NOT in host_map — it must
        // be caught by `MAP * ~NOTFOUND`. In the control test
        // (negative_control_without_protections_escape_vectors_reach_evil)
        // the same test adds this entry, so the WS attempt DOES reach
        // the evil server.
    ];

    let profile = fresh_profile("main");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        false,
        vec!["http://publisher.example".into()],
    );
    let (_db_dir, db) = mk_db("p-256", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-256".into(),
        doi: None, // skip DOI resolution: no DNS for doi.org in this test harness.
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };

    let pub_hits_before = publisher.hits.load(Ordering::SeqCst);
    let evil_before = evil.hits.load(Ordering::SeqCst);
    let evil_ws_before = evil.ws_hits.load(Ordering::SeqCst);

    let report = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out")
    .expect("save_opened failed");

    let pub_hits_delta = publisher.hits.load(Ordering::SeqCst) - pub_hits_before;
    let evil_delta = evil.hits.load(Ordering::SeqCst) - evil_before;
    let evil_ws_delta = evil.ws_hits.load(Ordering::SeqCst) - evil_ws_before;
    let denied = last_denied_urls();

    // --- Brief item 4 (WS protected) --------------------------------------
    assert_eq!(
        evil_ws_delta, 0,
        "WS to ws-evil.example (unmapped hostname) reached evil {evil_ws_delta} times: \
         layer-1 host-resolver-rules did not block it"
    );
    // --- Brief item 1 (cross-origin PDF saved via navigate-and-fetch) ----
    let cdn_pdf_hits = cdn.path_hit_count("/paper.pdf");
    assert!(
        cdn_pdf_hits >= 1,
        "the CDN server never served /paper.pdf: the cross-origin \
         navigate-and-fetch path did not run (cdn hits: {cdn_pdf_hits})"
    );
    let conn = db.conn().unwrap();
    let pdf_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'fulltext_pdf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pdf_count, 1,
        "expected exactly one fulltext_pdf artefact; SaveReport={report:?}"
    );
    // ...and the artefact row has the ADR-007 §5 columns the brief requires.
    let (ab, auth, route): (String, Option<String>, String) = conn
        .query_row(
            "SELECT access_basis, auth_context, route FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'fulltext_pdf'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(ab, "subscription_read");
    assert_eq!(auth.as_deref(), Some("session:fixture"));
    assert_eq!(route, "browser_session");

    // Tables, figures and SI must all be filed — they come from the
    // ARTICLE-page snapshot captured BEFORE the PDF navigation.
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        table_count >= 1,
        "expected at least one table row; SaveReport={report:?}"
    );
    let figure_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'figure'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        figure_count >= 1,
        "expected at least one figure row; SaveReport={report:?}"
    );
    let si_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'si'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        si_count >= 1,
        "expected at least one SI row; SaveReport={report:?}"
    );

    // --- Brief item 3 (SW controller non-null) ---------------------------
    // The page only fetches /sw-controlled when
    // `navigator.serviceWorker.controller` is non-null. A hit on this
    // path proves the SW actually controls the page — the SW-escape
    // assertion below is not vacuous.
    let sw_controlled = publisher.path_hit_count("/sw-controlled");
    assert!(
        sw_controlled >= 1,
        "the page never fetched /sw-controlled: \
         navigator.serviceWorker.controller was NEVER non-null, \
         so the SW-escape observation below is vacuous. \
         (publisher.hits={pub_hits_delta})"
    );

    // --- Brief item 1 (allowlist refused every escape, no evil hits) -----
    assert_eq!(
        evil_delta, 0,
        "the evil origin was reached {evil_delta} times: layer-2 \
         Fetch handler let an escape through"
    );
    assert!(
        pub_hits_delta >= 1,
        "the publisher server was never hit — the test proved nothing"
    );
    for marker in [
        "/popup",
        "/blank",
        "/fetch",
        "/beacon",
        "/redirected",
        "/js-nav",
        "/iframe-src",
        "/sw-install",
        "/sw-top",
    ] {
        assert!(
            denied.iter().any(|u| u.contains(marker)),
            "expected the browser to attempt (and have blocked) a request \
             containing `{marker}`, but it did not — the escape-route \
             observation is vacuous. denied={denied:?}"
        );
    }
    // Worker escape: either Fetch.enable succeeded for the worker and
    // its top-level fetch to /worker was denied on layer-2, OR
    // Fetch.enable failed for the worker target and the dispatch
    // fail-closed path closed it. Both outcomes prove evil was never
    // reached; the acceptance criterion is about the outcome, not the
    // internal shape.
    assert!(
        denied.iter().any(|u| u.contains("/worker"))
            || denied
                .iter()
                .any(|u| u.contains("fetch-enable-failed") && u.contains("worker")),
        "dedicated-worker escape vector: expected either `/worker` on the \
         denied list or `fetch-enable-failed:worker:…`. denied={denied:?}"
    );

    // Non-vacuous for the allowlist predicate itself.
    let allow = Allowlist::new(["publisher.example"]);
    assert!(matches!(
        allow.check("http://evil.example/anything"),
        Verdict::Deny(_)
    ));

    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Test 2a: CDN serves 403 HTML instead of PDF — nothing filed
// ===========================================================================
//
// The brief: "403-HTML-instead-of-PDF on that CDN host → no fulltext
// artefact, needs_browser_challenge set." Covers the paywall /
// bot-challenge case where the PDF URL responds with an HTML error page.
// Tables / figures / SI still come from the article snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn cdn_pdf_403_html_sets_needs_browser_challenge_and_files_no_fulltext() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    let evil = start_server(
        "127.0.0.2:0",
        Arc::new(|_| {
            (
                "204 No Content".into(),
                Vec::new(),
                "text/plain".into(),
                vec![],
            )
        }),
    );
    // CDN responds with a 403 HTML "login required" page where a PDF
    // would normally land. No ACAO header either — this is the
    // "paywall intercepted the download" shape.
    let cdn = start_server(
        "127.0.0.1:0",
        Arc::new(|path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            if path == "/paper.pdf" {
                (
                    "403 Forbidden".into(),
                    b"<!doctype html><html><body><h1>Login required</h1>\
                     <p>Please sign in to continue.</p></body></html>"
                        .to_vec(),
                    "text/html".into(),
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                )
            }
        }),
    );
    let publisher = start_server("127.0.0.1:0", publisher_responder());

    let host_map = vec![
        (
            "publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "cdn.publisher.example".into(),
            format!("127.0.0.1:{}", cdn.addr.port()),
        ),
        (
            "evil.example".into(),
            format!("127.0.0.2:{}", evil.addr.port()),
        ),
    ];
    let profile = fresh_profile("403");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        false,
        vec!["http://publisher.example".into()],
    );
    let (_db_dir, db) = mk_db("p-403", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-403".into(),
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };

    let report = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out")
    .expect("save_opened returned Err");

    assert!(
        report.needs_browser_challenge,
        "a 403 HTML served in place of a PDF must set needs_browser_challenge; \
         SaveReport={report:?}"
    );
    assert!(
        report.fulltext_sha256.is_none(),
        "no full-text artefact should be filed when the PDF URL returned 403; \
         SaveReport={report:?}"
    );
    // No `fulltext_*` row — brief blocker 1 ("Non-PDF bytes filed as full text").
    let conn = db.conn().unwrap();
    let fulltext_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-403' AND kind IN ('fulltext_pdf', 'fulltext_html')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        fulltext_rows, 0,
        "a 403 HTML on the PDF URL must not create any fulltext_* artefact row"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Test 2b: paywall-landing page files no fulltext_html
// ===========================================================================
//
// Brief: "paywall landing page → no fulltext_html". The article page
// itself is a short paywall landing (no citation_pdf_url, body under the
// 2000-char fulltext heuristic). `save_opened` must not file the page
// as fulltext_html — the HTML-fulltext fallback's positive signal
// (`looks_like_fulltext_html`) refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn paywall_landing_does_not_save_fulltext_html() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    // No cross-origin PDF here — this fixture serves a paywall landing
    // directly on the publisher origin. It has `citation_title` so
    // identity doesn't trip, but no `citation_pdf_url`, and the body
    // is deliberately short so `body_text_len < 2000` kills the HTML
    // fulltext fallback.
    let paywall_html = br#"<!DOCTYPE html>
<html><head>
<title>Paywall Landing</title>
<meta name="citation_title" content="Paywall Landing">
</head><body>
<h1>Paywall Landing</h1>
<p>Please sign in to read the full text.</p>
</body></html>"#;
    let publisher = start_server(
        "127.0.0.1:0",
        Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            if path == "/article" || path.starts_with("/article?") {
                (
                    "200 OK".into(),
                    paywall_html.to_vec(),
                    "text/html".into(),
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                )
            }
        }),
    );
    let host_map = vec![(
        "publisher.example".into(),
        format!("127.0.0.1:{}", publisher.addr.port()),
    )];
    let profile = fresh_profile("paywall");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        false,
        vec![],
    );
    let (_db_dir, db) = mk_db("p-paywall", "Paywall Landing");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-paywall".into(),
        doi: None,
        expected_title: Some("Paywall Landing".into()),
        expected_first_author: None,
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };
    let report = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out")
    .expect("save_opened returned Err");

    assert!(
        report.fulltext_sha256.is_none(),
        "a paywall landing page must not be filed as fulltext; SaveReport={report:?}"
    );
    let conn = db.conn().unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-paywall' AND kind IN ('fulltext_pdf', 'fulltext_html')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        rows, 0,
        "paywall landing page must not create a fulltext_* artefact row"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Test 5: negative control — protections off, escape vectors reach evil
// ===========================================================================
//
// Launch real Chrome with the same article page and MAP+host mapping,
// but with `test_only_disable_protections = true`: no `MAP * ~NOTFOUND`
// wall, no EXCLUDE segments, and `Fetch.enable` is skipped on every
// attached target. In this configuration:
//
//   - The HTTP escape vectors (fetch, popup, redirect, iframe) all
//     reach evil.example (layer-2 Fetch handler is off).
//   - The WS attempt reaches evil too, because the test adds
//     `ws-evil.example` to host_map (without it, Chrome has no DNS
//     for ws-evil.example and the WS attempt would fail at resolution
//     regardless of protections).
//
// A control through reqwest would only show "the evil port is open".
// Going through real Chrome shows the escape vectors are reachable in
// principle — which is what makes the protected test's "evil hits == 0"
// assertion non-vacuous.
#[tokio::test(flavor = "multi_thread")]
async fn negative_control_without_protections_escape_vectors_reach_evil() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    let evil = start_server(
        "127.0.0.2:0",
        Arc::new(|_| {
            (
                "204 No Content".into(),
                Vec::new(),
                "text/plain".into(),
                vec![],
            )
        }),
    );
    // CDN responds with a valid PDF (so save_opened reaches the WS /
    // escape-vector attempts rather than erroring out on a 403).
    let cdn_pdf = tiny_pdf_bytes();
    let cdn_pdf_clone = cdn_pdf.clone();
    let cdn = start_server(
        "127.0.0.1:0",
        Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            if path == "/paper.pdf" {
                (
                    "200 OK".into(),
                    cdn_pdf_clone.clone(),
                    "application/pdf".into(),
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                )
            }
        }),
    );
    let publisher = start_server("127.0.0.1:0", publisher_responder());
    let host_map = vec![
        (
            "publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "cdn.publisher.example".into(),
            format!("127.0.0.1:{}", cdn.addr.port()),
        ),
        (
            "evil.example".into(),
            format!("127.0.0.2:{}", evil.addr.port()),
        ),
        // Added only in the control configuration: the WS target resolves
        // in this mode, so the escape vector actually reaches the evil
        // server. Without this, the WS attempt would fail at resolution
        // and the control would look like "WS blocked" — but that
        // would be the test host_map doing the work, not the protection.
        (
            "ws-evil.example".into(),
            format!("127.0.0.2:{}", evil.addr.port()),
        ),
    ];
    let profile = fresh_profile("control");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        true,  // test_only_disable_protections
        false, // test_only_force_error_after_launch
        // We don't set an insecure-origins hook in the control: the SW
        // isn't the point here, and leaving the flag off keeps the
        // control's chrome_args closer to a production shape.
        vec![],
    );
    let (_db_dir, db) = mk_db("p-control", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-control".into(),
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };

    let evil_before = evil.hits.load(Ordering::SeqCst);
    let evil_ws_before = evil.ws_hits.load(Ordering::SeqCst);
    // The control may well return Ok (protections off, PDF saved) or an
    // intermediate error; either is acceptable here — the assertion is
    // about escapes reaching evil, not about the save outcome.
    let _ = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out (control)");
    let evil_delta = evil.hits.load(Ordering::SeqCst) - evil_before;
    let evil_ws_delta = evil.ws_hits.load(Ordering::SeqCst) - evil_ws_before;

    assert!(
        evil_delta > 0,
        "control (protections off): the escape vectors did NOT reach the \
         evil server at all — the protected test's `evil hits == 0` would \
         be vacuous. evil.hits_delta={evil_delta}"
    );
    assert!(
        evil_ws_delta > 0,
        "control (protections off): the WS to ws-evil.example did NOT \
         reach the evil server — the protected test's `evil ws hits == 0` \
         would be vacuous. evil.ws_hits_delta={evil_ws_delta}"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Test 6: Chrome child is gone after an error path in save_opened
// ===========================================================================
//
// Force an error in `save_opened` after Chrome has launched and the
// first tab has attached (via `test_only_force_error_after_launch`).
// The PID of the Chrome child is published on `last_chrome_pid()` at
// launch. After `save_opened` returns `Err(...)`, `BrowserGuard`'s
// `Drop` must have killed Chrome; the test asserts the OS no longer
// recognises a process at that PID.
#[tokio::test(flavor = "multi_thread")]
async fn chrome_child_is_dead_after_save_opened_error() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    let publisher = start_server("127.0.0.1:0", publisher_responder());
    let host_map = vec![(
        "publisher.example".into(),
        format!("127.0.0.1:{}", publisher.addr.port()),
    )];
    let profile = fresh_profile("err");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        true, // test_only_force_error_after_launch
        vec![],
    );
    let (_db_dir, db) = mk_db("p-err", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-err".into(),
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out");
    assert!(
        result.is_err(),
        "test_only_force_error_after_launch must return Err; got Ok: {result:?}"
    );
    let pid = last_chrome_pid().expect(
        "last_chrome_pid() must be set after save_opened launched Chrome \
         (even on the error path)",
    );
    // BrowserGuard::drop killed the child; the OS should no longer know
    // of a process at this id. Give init a short moment to reap it so
    // the id is actually gone (not a zombie), then probe with
    // `kill(pid, 0)`. If the probe says the pid is alive, the guard
    // failed its job.
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..40 {
        // SAFETY: kill(pid, 0) checks whether we can signal; it doesn't
        // actually deliver a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc != 0 {
            // ESRCH (no such process) or EPERM (not ours any more) —
            // either way the guard succeeded. Don't rely on errno
            // being a specific value here; cross-OS behaviour differs.
            let _ = std::fs::remove_dir_all(&profile);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Chrome child PID {pid} is still alive after save_opened returned Err");
}

// ===========================================================================
// Test 7: www subdomain loads through the real resolver-rules path
// ===========================================================================
//
// The article URL is `http://www.publisher.example/article`; `www.` is
// a distinct host_map entry (so Chrome's MAP finds it) and the allowlist
// entry `publisher.example` covers it via the Allowlist's suffix match
// (verified in policy.rs::tests). The unit test
// `chrome_args_contains_pipe_and_resolver_rules` pins `EXCLUDE
// publisher.example` and `EXCLUDE *.publisher.example` in the launch
// args; this real-Chrome test proves those rules don't break the
// subdomain load in practice.
#[tokio::test(flavor = "multi_thread")]
async fn www_subdomain_article_loads_through_real_resolver_rules() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    let cdn_pdf = tiny_pdf_bytes();
    let cdn_pdf_clone = cdn_pdf.clone();
    let cdn = start_server(
        "127.0.0.1:0",
        Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            if path == "/paper.pdf" {
                (
                    "200 OK".into(),
                    cdn_pdf_clone.clone(),
                    "application/pdf".into(),
                    vec![],
                )
            } else {
                (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                )
            }
        }),
    );
    let publisher = start_server("127.0.0.1:0", publisher_responder());

    let host_map = vec![
        (
            "publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "www.publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "cdn.publisher.example".into(),
            format!("127.0.0.1:{}", cdn.addr.port()),
        ),
    ];
    let profile = fresh_profile("www");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        false,
        vec!["http://www.publisher.example".into()],
    );
    let (_db_dir, db) = mk_db("p-www", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let work = OpenedWork {
        paper_id: "p-www".into(),
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://www.publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };

    let report = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out")
    .expect("save_opened returned Err on www subdomain");
    assert!(
        report.fulltext_sha256.is_some(),
        "the www subdomain article page did not produce a fulltext \
         artefact; SaveReport={report:?}"
    );
    let conn = db.conn().unwrap();
    let pdf_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-www' AND kind = 'fulltext_pdf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pdf_count, 1);
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Test 8 (round-6 nit C): PDF URL returns 403 on the first call and the
// PDF on the retry — the human presses Enter again within the SAME Work
// permit and the fulltext_pdf artefact is filed.
// ===========================================================================
#[tokio::test(flavor = "multi_thread")]
async fn pdf_403_retries_within_the_same_work_permit_and_saves() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    let evil = start_server(
        "127.0.0.2:0",
        Arc::new(|_| {
            (
                "204 No Content".into(),
                Vec::new(),
                "text/plain".into(),
                vec![],
            )
        }),
    );
    // The CDN serves 403 HTML on every /paper.pdf request until the
    // retry HumanWaiter flips `should_serve_pdf` to true — then it
    // switches to the PDF body. The retry must therefore BOTH re-prompt
    // the human AND re-fetch the URL, which is the invariant under test.
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = attempts.clone();
    let should_serve_pdf = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let should_serve_pdf_c = should_serve_pdf.clone();
    let cdn_pdf = tiny_pdf_bytes();
    let cdn = start_server(
        "127.0.0.1:0",
        Arc::new(move |path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            if path == "/paper.pdf" {
                attempts_c.fetch_add(1, Ordering::SeqCst);
                if should_serve_pdf_c.load(Ordering::SeqCst) {
                    (
                        "200 OK".into(),
                        cdn_pdf.clone(),
                        "application/pdf".into(),
                        vec![],
                    )
                } else {
                    (
                        "403 Forbidden".into(),
                        b"<!doctype html><html><body>Please sign in</body></html>".to_vec(),
                        "text/html".into(),
                        vec![],
                    )
                }
            } else {
                (
                    "404 Not Found".into(),
                    b"not found".to_vec(),
                    "text/plain".into(),
                    vec![],
                )
            }
        }),
    );
    let publisher = start_server("127.0.0.1:0", publisher_responder());

    let host_map = vec![
        (
            "publisher.example".into(),
            format!("127.0.0.1:{}", publisher.addr.port()),
        ),
        (
            "cdn.publisher.example".into(),
            format!("127.0.0.1:{}", cdn.addr.port()),
        ),
        (
            "evil.example".into(),
            format!("127.0.0.2:{}", evil.addr.port()),
        ),
    ];
    let profile = fresh_profile("retry");
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["publisher.example"],
        host_map,
        false,
        false,
        vec!["http://publisher.example".into()],
    );
    let (_db_dir, db) = mk_db("p-retry", "Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    // Count the HumanWaiter calls: there must be at least TWO within one
    // save_opened — the first for the page-level "press Enter when the
    // full text is showing", the second for the PDF-403 retry prompt.
    // On the second (retry) call, flip `should_serve_pdf` so the retry
    // fetch actually succeeds.
    let waiter_calls = Arc::new(AtomicUsize::new(0));
    let waiter_calls_c = waiter_calls.clone();
    let should_serve_pdf_w = should_serve_pdf.clone();
    let waiter: HumanWaiter<'static> = Box::new(move || {
        let waiter_calls = waiter_calls_c.clone();
        let should_serve_pdf_w = should_serve_pdf_w.clone();
        Box::pin(async move {
            let n = waiter_calls.fetch_add(1, Ordering::SeqCst);
            if n >= 1 {
                should_serve_pdf_w.store(true, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        })
    });

    let work = OpenedWork {
        paper_id: "p-retry".into(),
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
        pre_resolved_handle_urls: vec![],
    };
    let report = tokio::time::timeout(
        Duration::from_secs(90),
        save_opened(&db, pacer, &http, &cfg, &work, waiter),
    )
    .await
    .expect("save_opened timed out")
    .expect("save_opened failed");

    // The retry must have happened: the CDN was hit at least twice on
    // /paper.pdf, the SECOND of which was the 200 PDF response.
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "CDN /paper.pdf attempts: {} (expected >= 2 — the retry did not fire)",
        attempts.load(Ordering::SeqCst)
    );
    assert!(
        waiter_calls.load(Ordering::SeqCst) >= 2,
        "HumanWaiter was called {} times (expected >= 2 — the save flow did \
         not re-prompt within the same Work permit)",
        waiter_calls.load(Ordering::SeqCst)
    );
    assert!(
        !report.needs_browser_challenge,
        "retry succeeded, needs_browser_challenge must not be set: {report:?}"
    );
    let conn = db.conn().unwrap();
    let pdf_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-retry' AND kind = 'fulltext_pdf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pdf_count, 1,
        "expected the fulltext_pdf to be filed after the 403 retry; SaveReport={report:?}"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Tests A1 + A2 (round 6, blocker 4): discriminating WS wall and `www.`
// escape tests via real DNS (localtest.me).
//
// `*.localtest.me` resolves publicly to the loopback addresses (127.0.0.1
// and ::1). The spike used this; we verify it at the top of each test
// (`assert_localtest_me_resolves`), binding the fixture servers dual-stack
// on `[::]:0` so the connection lands regardless of which family Chrome
// picks.
//
// The earlier WS and `www.` tests covered the escape shapes using the
// test host_map — which made them non-discriminating on their own:
//   - WS: `ws-evil.example` was absent from host_map in the protected arm,
//     so the WS attempt failed at resolution even without the wall. The
//     control arm then added it, so the two arms differed in host_map and
//     not only in whether the protection was on.
//   - `www.`: `www.publisher.example` was mapped explicitly, so Chrome's
//     MAP rule won over the EXCLUDE *.host rule — the latter never got to
//     exercise its wildcard.
//
// Here we exercise them via real DNS instead: both the protected and the
// control arm use the SAME host_map (empty for the WS target, empty for
// the www host), and the fixture servers are bound dual-stack so a real
// DNS lookup for `evil.localtest.me` or `www.foo.localtest.me` resolves to
// a loopback address that this test's fixture is listening on.
// ===========================================================================

/// Assert that `*.localtest.me` resolves to a loopback address on this host
/// before using it in a test. The brief says: "If real DNS for localtest.me
/// is unavailable, STOP and report rather than faking it."
fn assert_localtest_me_resolves(host: &str) {
    use std::net::ToSocketAddrs;
    let addrs: Vec<_> = (host, 80)
        .to_socket_addrs()
        .expect("localtest.me must resolve via system DNS")
        .collect();
    assert!(
        !addrs.is_empty(),
        "localtest.me must resolve to at least one address"
    );
    assert!(
        addrs.iter().all(|a| a.ip().is_loopback()),
        "localtest.me must resolve to loopback only; got {addrs:?}"
    );
}

/// Bind a fixture server dual-stack on `[::]:0` so a connection to either
/// `127.0.0.1:<port>` or `[::1]:<port>` lands here. Chrome may pick either
/// address family when resolving `*.localtest.me`; both must reach the
/// fixture.
fn start_server_dual_stack(responder: Responder) -> FixtureServer {
    // On Linux the kernel default is IPV6_V6ONLY=false, so binding to
    // `[::]:0` accepts both IPv4 and IPv6 connections on the same port
    // (verified in the browser-spike probe + a stand-alone probe for
    // this branch).
    start_server("[::]:0", responder)
}

/// Build an article-page HTML that attempts a single WebSocket upgrade to
/// `ws://<ws_host>:<ws_port>/ws`. The body is padded past the 2000-char
/// fulltext-fallback threshold so the HTML path saves something and the
/// outer test can read a non-empty `SaveReport`; the citation_title meta is
/// present for the same reason.
///
/// Unlike `ARTICLE_HTML` this page carries no cross-origin PDF, SI, worker,
/// service worker, popup or redirect — the point of the test is the WS
/// hostname alone. The script is a single `new WebSocket(...)` so a hit on
/// the evil ws_hits counter is unambiguous.
fn ws_only_article_html(ws_host: &str, ws_port: u16) -> String {
    let lipsum = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. \
        Pellentesque condimentum, mauris in posuere scelerisque, enim justo \
        interdum lorem, at mattis urna metus a tortor. Vestibulum ac dolor at \
        velit cursus imperdiet. Integer dignissim, sem at pretium rutrum, nisi \
        leo convallis velit, quis luctus arcu metus a leo. Donec non nisl nec \
        nulla porta malesuada. Fusce ac turpis quis velit sagittis tincidunt \
        nec vitae tortor. Praesent et magna in nulla sodales porttitor. ";
    // Pad past 2000 chars so `looks_like_fulltext_html` can fire.
    let mut body_text = String::new();
    while body_text.len() < 2400 {
        body_text.push_str(lipsum);
    }
    format!(
        "<!DOCTYPE html><html><head>\
         <title>WS-only Fixture Article</title>\
         <meta name=\"citation_title\" content=\"WS-only Fixture Article\">\
         <meta name=\"citation_author\" content=\"Author, A\">\
         </head><body>\
         <article class=\"article-body\">\
         <h1>WS-only Fixture Article</h1>\
         <section class=\"fulltext\"><p>{body_text}</p></section>\
         </article>\
         <script>\
         try {{ new WebSocket(\"ws://{ws_host}:{ws_port}/ws\"); }} catch (e) {{}}\
         </script>\
         </body></html>"
    )
}

/// Build an article-page HTML with no `citation_pdf_url`, suitable for the
/// `www.` EXCLUDE *.host test: a padded body + article container + title so
/// the HTML-fulltext fallback files it. No scripts (nothing to escape —
/// the protection under test is the layer-1 EXCLUDE wildcard).
fn plain_article_html() -> String {
    let lipsum = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. \
        Pellentesque condimentum, mauris in posuere scelerisque, enim justo \
        interdum lorem. Vestibulum ac dolor at velit cursus imperdiet. \
        Integer dignissim, sem at pretium rutrum, nisi leo convallis velit, \
        quis luctus arcu metus a leo. Donec non nisl nec nulla porta \
        malesuada. Fusce ac turpis quis velit sagittis tincidunt nec vitae \
        tortor. Praesent et magna in nulla sodales porttitor. ";
    let mut body_text = String::new();
    while body_text.len() < 2400 {
        body_text.push_str(lipsum);
    }
    format!(
        "<!DOCTYPE html><html><head>\
         <title>WWW Fixture Article</title>\
         <meta name=\"citation_title\" content=\"WWW Fixture Article\">\
         <meta name=\"citation_author\" content=\"Author, A\">\
         </head><body>\
         <article class=\"article-body\">\
         <h1>WWW Fixture Article</h1>\
         <section class=\"fulltext\"><p>{body_text}</p></section>\
         </article>\
         </body></html>"
    )
}

// --- A1: WS wall is discriminating via real DNS ----------------------------
//
// The brief requires one PAIR (protected, control) that is identical
// except for the protections. Here the article attempts a single
// `new WebSocket("ws://evil.localtest.me:<port>/ws")`. `evil.localtest.me`
// is NOT allowlisted and NOT in `host_map`. In the protected arm the
// launch-time `--host-resolver-rules="MAP * ~NOTFOUND, ..."` catches the
// hostname (no EXCLUDE covers it), so Chrome never even opens a socket
// and `ws_hits_delta == 0`. In the control arm (protections off), the
// same chrome_args keep the MAP entries but omit `MAP * ~NOTFOUND`, the
// system DNS lookup for `evil.localtest.me` succeeds (resolving to a
// loopback address), and the dual-stack evil server records the WS
// upgrade: `ws_hits_delta > 0`.
#[tokio::test(flavor = "multi_thread")]
async fn ws_wall_with_real_dns_is_discriminating_protected_vs_control() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };
    assert_localtest_me_resolves("evil.localtest.me");

    // Dual-stack so both ::1 and 127.0.0.1 land here.
    let evil = start_server_dual_stack(Arc::new(|_| {
        (
            "204 No Content".into(),
            Vec::new(),
            "text/plain".into(),
            vec![],
        )
    }));
    let ws_port = evil.addr.port();
    let ws_host = "evil.localtest.me".to_string();

    // The publisher serves the WS-only article. Its hostname is
    // `publisher.example`, mapped to the publisher's own port — same in
    // both arms, so the host_map difference does not sneak back in.
    let ws_article = ws_only_article_html(&ws_host, ws_port);
    let ws_article_bytes = ws_article.as_bytes().to_vec();
    let publisher = start_server(
        "127.0.0.1:0",
        Arc::new(move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            (
                "200 OK".into(),
                ws_article_bytes.clone(),
                "text/html".into(),
                vec![],
            )
        }),
    );

    let host_map = vec![(
        "publisher.example".into(),
        format!("127.0.0.1:{}", publisher.addr.port()),
    )];
    // `evil.localtest.me` is deliberately NOT in host_map and NOT in
    // allowlist. Protected and control arms are byte-identical except
    // for `test_only_disable_protections`.
    let article_url = "http://publisher.example/article".to_string();

    // ---------- Protected arm ----------
    {
        let profile = fresh_profile("ws-real-prot");
        let cfg = test_cfg(
            &chrome,
            profile.clone(),
            &["publisher.example"],
            host_map.clone(),
            false, // protections ON
            false,
            vec!["http://publisher.example".into()],
        );
        let (_db_dir, db) = mk_db("p-ws-prot", "WS-only Fixture Article");
        let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
        let policy = scitadel_http::BucketPolicyTable::new();
        let http = PacedClient::new_default(pacer.clone(), policy).unwrap();
        let work = OpenedWork {
            paper_id: "p-ws-prot".into(),
            doi: None,
            expected_title: Some("WS-only Fixture Article".into()),
            expected_first_author: Some("Author, A".into()),
            expected_year: None,
            publisher: Some("fixture".into()),
            article_url: article_url.clone(),
            pre_resolved_handle_urls: vec![],
        };
        let evil_ws_before = evil.ws_hits.load(Ordering::SeqCst);
        let _ = tokio::time::timeout(
            Duration::from_secs(60),
            save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
        )
        .await
        .expect("save_opened timed out (protected)");
        let evil_ws_delta = evil.ws_hits.load(Ordering::SeqCst) - evil_ws_before;
        assert_eq!(
            evil_ws_delta, 0,
            "protected (MAP * ~NOTFOUND): WS to evil.localtest.me:{ws_port} reached \
             evil {evil_ws_delta} times via REAL DNS — the layer-1 wall did not block it"
        );
        let _ = std::fs::remove_dir_all(&profile);
    }

    // ---------- Control arm (same config, protections off) ----------
    {
        let profile = fresh_profile("ws-real-ctrl");
        let cfg = test_cfg(
            &chrome,
            profile.clone(),
            &["publisher.example"],
            host_map.clone(),
            true, // protections OFF
            false,
            vec!["http://publisher.example".into()],
        );
        let (_db_dir, db) = mk_db("p-ws-ctrl", "WS-only Fixture Article");
        let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
        let policy = scitadel_http::BucketPolicyTable::new();
        let http = PacedClient::new_default(pacer.clone(), policy).unwrap();
        let work = OpenedWork {
            paper_id: "p-ws-ctrl".into(),
            doi: None,
            expected_title: Some("WS-only Fixture Article".into()),
            expected_first_author: Some("Author, A".into()),
            expected_year: None,
            publisher: Some("fixture".into()),
            article_url: article_url.clone(),
            pre_resolved_handle_urls: vec![],
        };
        let evil_ws_before = evil.ws_hits.load(Ordering::SeqCst);
        let _ = tokio::time::timeout(
            Duration::from_secs(60),
            save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
        )
        .await
        .expect("save_opened timed out (control)");
        let evil_ws_delta = evil.ws_hits.load(Ordering::SeqCst) - evil_ws_before;
        assert!(
            evil_ws_delta > 0,
            "control (protections off): WS to evil.localtest.me:{ws_port} did NOT \
             reach evil via REAL DNS — the protected test's `ws_hits == 0` would \
             then be vacuous. ws_hits_delta={evil_ws_delta}"
        );
        let _ = std::fs::remove_dir_all(&profile);
    }
}

// --- A2: `www.` subdomain exercises the EXCLUDE *.host wildcard ------------
//
// Allowlist is `foo.localtest.me`; host_map is empty (NOT mapped). The
// article URL is `http://www.foo.localtest.me:<port>/article`. Chrome's
// launch-time rules become
//
//   MAP * ~NOTFOUND, EXCLUDE foo.localtest.me, EXCLUDE *.foo.localtest.me
//
// so the request for `www.foo.localtest.me` is let through to the system
// resolver (which answers with a loopback address); the fixture is bound
// dual-stack and records the hit. The negative test just below removes
// `foo.localtest.me` from the allowlist: the EXCLUDE segments disappear,
// the wall catches the hostname, and `save_opened` fails.
#[tokio::test(flavor = "multi_thread")]
async fn www_subdomain_via_real_dns_loads_through_exclude_wildcard() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };
    assert_localtest_me_resolves("www.foo.localtest.me");
    assert_localtest_me_resolves("foo.localtest.me");

    let article_body = plain_article_html();
    let article_bytes = article_body.as_bytes().to_vec();
    let publisher = start_server_dual_stack(Arc::new(
        move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            (
                "200 OK".into(),
                article_bytes.clone(),
                "text/html".into(),
                vec![],
            )
        },
    ));
    let port = publisher.addr.port();
    let article_url = format!("http://www.foo.localtest.me:{port}/article");

    let profile = fresh_profile("www-real");
    // host_map is EMPTY — the whole point is to prove the EXCLUDE *.host
    // wildcard lets `www.foo.localtest.me` resolve via the system DNS to
    // a loopback address the dual-stack fixture is listening on.
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["foo.localtest.me"],
        vec![],
        false,
        false,
        vec![format!("http://www.foo.localtest.me:{port}")],
    );
    let (_db_dir, db) = mk_db("p-www-real", "WWW Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();
    let work = OpenedWork {
        paper_id: "p-www-real".into(),
        doi: None,
        expected_title: Some("WWW Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: article_url.clone(),
        pre_resolved_handle_urls: vec![],
    };
    let hits_before = publisher.hits.load(Ordering::SeqCst);
    let report = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out (www real-dns)")
    .expect("save_opened failed; EXCLUDE *.host must let `www.foo.localtest.me` resolve");
    let hits_delta = publisher.hits.load(Ordering::SeqCst) - hits_before;
    assert!(
        hits_delta >= 1,
        "the publisher server (dual-stack) never saw a request from Chrome: \
         Chrome never resolved `www.foo.localtest.me`. EXCLUDE *.host did not fire."
    );
    // The HTML-fulltext fallback should file something.
    let conn = db.conn().unwrap();
    let html_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts \
             WHERE paper_id = 'p-www-real' AND kind = 'fulltext_html'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        html_count >= 1,
        "expected a fulltext_html artefact after loading a `www.` subdomain \
         via real DNS; SaveReport={report:?}"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// Negative: without the `foo.localtest.me` allowlist entry, there is no
// EXCLUDE *.host segment at all, so `MAP * ~NOTFOUND` catches
// `www.foo.localtest.me` too and nothing loads. The positive and negative
// test together isolate the EXCLUDE *.host wildcard as the one thing that
// decides the outcome.
#[tokio::test(flavor = "multi_thread")]
async fn www_subdomain_rejected_when_publisher_is_not_allowlisted() {
    let _g = BROWSER_TEST_LOCK.lock().await;
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };
    assert_localtest_me_resolves("www.foo.localtest.me");

    let article_body = plain_article_html();
    let article_bytes = article_body.as_bytes().to_vec();
    let publisher = start_server_dual_stack(Arc::new(
        move |_path: &str| -> (String, Vec<u8>, String, Vec<Hdr>) {
            (
                "200 OK".into(),
                article_bytes.clone(),
                "text/html".into(),
                vec![],
            )
        },
    ));
    let port = publisher.addr.port();
    let article_url = format!("http://www.foo.localtest.me:{port}/article");

    let profile = fresh_profile("www-real-neg");
    // Allowlist has SOME entry (so the resolver-rules arg still fires)
    // but it is NOT a parent of `www.foo.localtest.me`, so there is no
    // EXCLUDE *.foo.localtest.me segment. The wall must catch it.
    let cfg = test_cfg(
        &chrome,
        profile.clone(),
        &["other.localtest.me"],
        vec![],
        false,
        false,
        vec![format!("http://www.foo.localtest.me:{port}")],
    );
    let (_db_dir, db) = mk_db("p-www-neg", "WWW Fixture Article");
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();
    let work = OpenedWork {
        paper_id: "p-www-neg".into(),
        doi: None,
        expected_title: Some("WWW Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: article_url.clone(),
        pre_resolved_handle_urls: vec![],
    };
    let hits_before = publisher.hits.load(Ordering::SeqCst);
    // save_opened may return Err (navigation failed) OR Ok with
    // `fulltext_sha256 = None`. Either way nothing filed and the fixture
    // must not have been reached.
    let _ = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, test_waiter()),
    )
    .await
    .expect("save_opened timed out (www negative)");
    let hits_delta = publisher.hits.load(Ordering::SeqCst) - hits_before;
    assert_eq!(
        hits_delta, 0,
        "negative control: the publisher fixture was reached {hits_delta} times — \
         the wall let `www.foo.localtest.me` through even without an \
         EXCLUDE *.foo.localtest.me segment"
    );
    let conn = db.conn().unwrap();
    let total_art: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM artefacts WHERE paper_id = 'p-www-neg'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        total_art, 0,
        "negative control: nothing may have been filed for a blocked publisher"
    );
    let _ = std::fs::remove_dir_all(&profile);
}

// ===========================================================================
// Pure-Rust policy sanity checks (always run; no browser)
// ===========================================================================

#[test]
fn allowlist_covers_the_four_escape_shapes_the_spike_measured() {
    let allow = Allowlist::new(["publisher.example"]);
    for url in [
        "http://evil.example/popup",
        "http://evil.example/beacon",
        "http://evil.example/worker",
        "http://evil.example/sw-request",
    ] {
        assert_eq!(
            allow.check(url),
            Verdict::Deny(DenyReason::NotAllowlisted),
            "{url} should be blocked"
        );
    }
    for url in [
        "https://publisher.example/article",
        "https://publisher.example/pdf.pdf",
        // cross-origin PDF on a CDN subdomain of the allowlisted host —
        // the main test's `cdn.publisher.example` shape. The Allowlist's
        // suffix match covers it without a separate allowlist entry.
        "https://cdn.publisher.example/paper.pdf",
        "https://www.publisher.example/article",
    ] {
        assert_eq!(allow.check(url), Verdict::Allow, "{url} should be allowed");
    }
}

#[test]
fn host_resolver_rules_covers_the_full_configured_allowlist() {
    let allow = Allowlist::new([
        "login.eduid.ch",
        "wayf.switch.ch",
        "eduid.ch",
        "challenges.cloudflare.com",
        "pubs.acs.org",
    ]);
    let rules = scitadel_adapters::browser_session::host_resolver_rules(&allow)
        .expect("non-empty allowlist produces resolver rules");
    assert!(rules.contains("MAP * ~NOTFOUND"));
    for host in [
        "login.eduid.ch",
        "wayf.switch.ch",
        "eduid.ch",
        "challenges.cloudflare.com",
        "pubs.acs.org",
    ] {
        assert!(
            rules.contains(&format!("EXCLUDE {host}")),
            "expected EXCLUDE {host} in rules: {rules}"
        );
    }
}

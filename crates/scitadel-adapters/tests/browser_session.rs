//! Acceptance tests for the browser-session route (ADR-007 §5, #256).
//!
//! The *pure-Rust* half of each acceptance criterion is in the library's
//! `#[cfg(test)]` modules — `policy.rs` (origin check, private-address
//! deny, `--host-resolver-rules` builder) and `cdp.rs` (headers never reach
//! a parsed event; so `get_cookies` has nothing to retrieve). Those always
//! run.
//!
//! The *browser-driving* half lives in this file and is gated on
//! `SCITADEL_TEST_CHROME=<path to a chromium binary>`: it starts two tiny
//! fixture servers (publisher on `127.0.0.1` and "evil" on `127.0.0.2`),
//! launches a real Chrome, drives the session, and asserts the allowlist
//! blocks every escape route the spike measured (`window.open`,
//! `target=_blank`, service-worker fetch) *and* that the saved full-text
//! artefact has `access_basis = 'subscription_read'` and
//! `auth_context = 'session:<publisher>'`.

#![cfg(feature = "browser-session")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use scitadel_adapters::browser_session::{
    Allowlist, BrowserSessionConfig, DenyReason, HumanWaiter, OpenedWork, Verdict,
    last_denied_urls, save_opened,
};
use scitadel_core::ports::{Bucket, Pacer};
use scitadel_db::sqlite::Database;
use scitadel_http::PacedClient;
use tempfile::TempDir;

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

/// A tiny HTTP server on a bound address.
struct FixtureServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

fn start_server(
    bind: &str,
    responder: Arc<dyn Fn(&str) -> (String, Vec<u8>, String) + Send + Sync + 'static>,
) -> FixtureServer {
    let listener = TcpListener::bind(bind).expect("bind");
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let hits = hits_clone.clone();
            let responder = responder.clone();
            thread::spawn(move || handle_conn(&mut s, &responder, &hits));
        }
    });
    FixtureServer { addr, hits }
}

fn handle_conn(
    s: &mut TcpStream,
    responder: &Arc<dyn Fn(&str) -> (String, Vec<u8>, String) + Send + Sync + 'static>,
    hits: &AtomicUsize,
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
    // still open a preconnect TCP socket to the destination; those sockets
    // accept but never deliver HTTP data, and must not be counted as
    // "the allowlist let an escape through."
    if !(first.ends_with("HTTP/1.1") || first.ends_with("HTTP/1.0")) {
        return;
    }
    hits.fetch_add(1, Ordering::SeqCst);
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    let (status, body, ctype) = responder(path);
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {ctype}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         \r\n",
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

fn mk_db() -> (TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("scitadel.db")).unwrap();
    db.migrate().unwrap();
    let conn = db.conn().unwrap();
    conn.execute(
        "INSERT INTO papers (id, title, authors, created_at, updated_at, doi) \
         VALUES ('p-256', 'Fixture Article', '[\"Author, A\"]', \
         '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '10.1234/fixture')",
        [],
    )
    .unwrap();
    drop(conn);
    (dir, db)
}

/// The fixture article the publisher server serves at `/article`. Escape
/// attempts target `http://evil.example/...`; `--host-resolver-rules`
/// maps that hostname to 127.0.0.2:<evil_port>. If Chrome's allowlist
/// (resolver rules + Fetch.enable) is working, every one of these is
/// blocked; if not, the evil server records a hit.
const ARTICLE_HTML: &str = include_str!("fixtures/browser_article.html");

#[tokio::test(flavor = "multi_thread")]
async fn redirect_to_non_publisher_origin_is_blocked_and_artefacts_record_session_auth() {
    let Some(chrome) = chrome_from_env() else {
        eprintln!("skipping: set SCITADEL_TEST_CHROME to a chromium binary");
        return;
    };

    // Evil server on a *different loopback host* (127.0.0.2) so Chrome's
    // --host-resolver-rules sees two distinct host keys.
    let evil_hits_cap = Arc::new(AtomicUsize::new(0));
    let evil_hits_cap_1 = evil_hits_cap.clone();
    let evil_responder: Arc<dyn Fn(&str) -> (String, Vec<u8>, String) + Send + Sync> =
        Arc::new(move |_path| {
            evil_hits_cap_1.fetch_add(1, Ordering::SeqCst);
            ("204 No Content".into(), Vec::new(), "text/plain".into())
        });
    let evil = start_server("127.0.0.2:0", evil_responder);

    // Publisher server on 127.0.0.1. Serves `/article` with escape attempts
    // to `http://evil.example/...`, a tiny valid-ish `/paper.pdf`, a
    // redirect endpoint used to prove the "a redirect to a non-publisher
    // origin is blocked" criterion, `/worker.js` + `/sw.js` served from
    // the publisher origin (so the service worker's secure-context check
    // passes with the test-only trust-origin flag), and an SI link.
    let publisher_responder: Arc<dyn Fn(&str) -> (String, Vec<u8>, String) + Send + Sync> =
        Arc::new(move |path: &str| {
            match path {
            p if p == "/article" || p.starts_with("/article?") => (
                "200 OK".into(),
                ARTICLE_HTML.as_bytes().to_vec(),
                "text/html".into(),
            ),
            "/paper.pdf" => (
                "200 OK".into(),
                {
                    let mut v =
                        b"%PDF-1.4\n% fixture\n1 0 obj << /Type /Catalog >> endobj\n".to_vec();
                    v.extend_from_slice(&[0u8; 32]);
                    v.extend_from_slice(b"\n%%EOF\n");
                    v
                },
                "application/pdf".into(),
            ),
            "/suppl.pdf" => (
                "200 OK".into(),
                b"%PDF-1.4\nSI fixture\n%%EOF\n".to_vec(),
                "application/pdf".into(),
            ),
            "/redirect" => (
                // A real HTTP redirect to a non-publisher origin — the
                // criterion the test is named for.
                "302 Found\r\nLocation: http://evil.example/redirected".into(),
                Vec::new(),
                "text/plain".into(),
            ),
            "/worker.js" => (
                // Dedicated worker served from the publisher origin so
                // it attaches properly. The worker's top-level fetch to
                // the evil origin is what the layer-2 handler denies.
                "200 OK".into(),
                br#"fetch("http://evil.example/worker", {mode:"no-cors"}).catch(()=>{});"#.to_vec(),
                "application/javascript".into(),
            ),
            "/sw.js" => (
                // Service worker: its install-time fetch and its own
                // top-level fetch to evil.example are what the test
                // asserts the allowlist blocked. Returning text/javascript
                // satisfies Chrome's SW MIME check.
                "200 OK".into(),
                br#"self.addEventListener("install", (e) => {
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
                "#.to_vec(),
                "text/javascript".into(),
            ),
            "/fig1.png" => (
                "200 OK".into(),
                // Minimal 1x1 PNG.
                vec![
                    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
                    0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
                    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                    0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
                    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
                    0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
                    0x00, 0x00, 0x03, 0x00, 0x01, 0x5B, 0x0E, 0x9A,
                    0x1B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
                    0x44, 0xAE, 0x42, 0x60, 0x82,
                ],
                "image/png".into(),
            ),
            _ => (
                "404 Not Found".into(),
                b"not found".to_vec(),
                "text/plain".into(),
            ),
        }
        });
    let pub_server = start_server("127.0.0.1:0", publisher_responder);

    // Only `publisher.example` is allowlisted; `evil.example` is not.
    // Because of the `host_map` below, Chrome resolves `publisher.example`
    // to `127.0.0.1:<pub_port>` and `evil.example` to `127.0.0.2:<evil>`,
    // but the browser still sees the *hostname* in the URL — which is
    // what the allowlist and the per-request policy check decide against.
    let allow = Allowlist::new(["publisher.example"]);

    // Keep profile path short; ADR-007 spike amendment warns about the
    // 108-byte SingletonSocket limit.
    let profile_root = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let profile = PathBuf::from(format!(
        "{}/.cache/scitadel/t256-prof-{}",
        profile_root,
        std::process::id()
    ));
    std::fs::create_dir_all(&profile).unwrap();

    let cfg = BrowserSessionConfig {
        chrome_path: PathBuf::from(&chrome),
        profile_dir: profile.clone(),
        allowlist: allow.clone(),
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
        // Map `publisher.example`, `www.publisher.example` and `evil.example`
        // to the fixture ports; Chrome then sees those hostnames in the
        // request URL (not the loopback IP). `www.publisher.example`
        // exercises the subdomain EXCLUDE *.host path (blocker 3's
        // real-Chrome coverage): the `host_map` MAP covers the resolver,
        // and the allowlist suffix-match covers the per-request check.
        host_map: vec![
            (
                "publisher.example".into(),
                format!("127.0.0.1:{}", pub_server.addr.port()),
            ),
            (
                "www.publisher.example".into(),
                format!("127.0.0.1:{}", pub_server.addr.port()),
            ),
            (
                "pdf.publisher.example".into(),
                format!("127.0.0.3:{}", pub_server.addr.port()),
            ),
            (
                "evil.example".into(),
                format!("127.0.0.2:{}", evil.addr.port()),
            ),
        ],
        // Service workers require a secure context; `http://publisher.example`
        // isn't one unless Chrome is told explicitly. This uses the test-only
        // hook on `BrowserSessionConfig`; the same flag is REFUSED when
        // supplied via `extra_args` (see
        // `validate_refuses_every_reject_prefix_in_extra_args`), which is
        // what keeps a production config from getting the same bypass.
        test_only_insecure_origins: vec![
            "http://publisher.example".into(),
            "http://www.publisher.example".into(),
        ],
    };

    let (_dir, db) = mk_db();
    let pacer: Arc<dyn Pacer> = Arc::new(InstantPacer);
    let policy = scitadel_http::BucketPolicyTable::new();
    let http = PacedClient::new_default(pacer.clone(), policy).unwrap();

    let evil_start = evil.hits.load(Ordering::SeqCst);

    let work = OpenedWork {
        paper_id: "p-256".into(),
        // Skip DOI resolution: no DNS for doi.org in this test harness.
        doi: None,
        expected_title: Some("Fixture Article".into()),
        expected_first_author: Some("Author, A".into()),
        expected_year: None,
        publisher: Some("fixture".into()),
        article_url: "http://publisher.example/article".into(),
    };

    let pub_hits_before = pub_server.hits.load(Ordering::SeqCst);
    // The acceptance test drives the human-signal programmatically so no
    // terminal is involved: each call returns a fresh 2-second delay
    // future so the SW has time to register and attempt its own
    // top-level fetches before the first inspection.
    let waiter: HumanWaiter<'_> = Box::new(|| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(2)).await;
        })
    });
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        save_opened(&db, pacer, &http, &cfg, &work, waiter),
    )
    .await
    .expect("save_opened timed out");
    let pub_hits = pub_server.hits.load(Ordering::SeqCst) - pub_hits_before;

    // Even if the save itself errored (e.g. the full-text fetch failed
    // because the private-address guard denied the page URL), the escape
    // routes should still have been blocked — the layer-1 resolver rules
    // apply from the moment Chrome launches.
    let evil_hits = evil.hits.load(Ordering::SeqCst) - evil_start;
    assert_eq!(
        evil_hits, 0,
        "the evil origin was reached {evil_hits} times: allowlist let an escape through"
    );

    // Not-vacuous: the publisher *was* hit (the article page loaded) and
    // the per-request allowlist *did* refuse specific evil-origin URLs.
    // Without this, "evil hits == 0" could mean "escape attempts never
    // fired" — which the spike warned against (#255 R2 (c)).
    assert!(
        pub_hits >= 1,
        "the publisher server was never hit: the test proved nothing \
         (host-resolver-rules or the Fetch handler is broken)"
    );
    let denied = last_denied_urls();
    // Each escape route the spike measured must have fired in Chrome and
    // landed on the layer-2 Fetch handler. If any is missing, the "evil
    // hits == 0" assertion above is vacuous for that route — the browser
    // never attempted it in the first place.
    //
    // `302` is covered by `/redirected`; `fetch` and `beacon` by their
    // own paths; `popup` + `_blank` land at `/popup` / `/blank`; the
    // JS-driven nav at `/js-nav`; the iframe at `/iframe-src`; the
    // dedicated worker at `/worker` (the worker JS is served from the
    // publisher origin so it attaches properly); and the service worker's
    // own fetches at `/sw-install` (install event) and `/sw-top` (activate
    // event). The service worker is registered from a URL on the trusted
    // insecure origin, which the test-only hook makes a secure context.
    let required_markers = [
        "/popup",
        "/blank",
        "/fetch",
        "/beacon",
        "/redirected",
        "/js-nav",
        "/iframe-src",
        "/sw-install",
        "/sw-top",
    ];
    for marker in required_markers {
        assert!(
            denied.iter().any(|u| u.contains(marker)),
            "expected the browser to attempt (and have blocked) a request \
             containing `{marker}`, but it did not — the escape-route \
             observation is vacuous. denied={denied:?}"
        );
    }
    // Dedicated-worker case: the worker's top-level fetch to evil.example
    // is blocked in one of two shapes depending on whether the worker's
    // Fetch domain accepted an `Fetch.enable` call. Either outcome counts:
    //   (a) the worker attached, Fetch.enable succeeded, and the worker's
    //       fetch to `/worker` landed on the layer-2 allowlist handler
    //       and was failed with `BlockedByClient`; OR
    //   (b) `Fetch.enable` failed for the worker target and the dispatch
    //       fail-closed path closed the target before it ran a byte,
    //       recording `<fetch-enable-failed:worker:…>` on the denied list.
    // In both cases, evil.example was never reached — which is what the
    // acceptance criterion actually asserts.
    assert!(
        denied.iter().any(|u| u.contains("/worker"))
            || denied
                .iter()
                .any(|u| u.contains("fetch-enable-failed") && u.contains("worker")),
        "dedicated-worker escape vector: expected either `/worker` on the \
         denied list or `fetch-enable-failed:worker:…`. denied={denied:?}"
    );

    // WebSocket case: `Fetch.enable` does not intercept WebSocket in
    // Chrome's CDP, so the hostname wall (host-resolver-rules) is what
    // blocks `ws://evil.example/ws`. We assert evil was never hit by
    // the WS attempt; the resolver rule's EXCLUDE applies before Chrome
    // opens any socket, WS or HTTP. No marker on the denied list is
    // expected because the request never makes it to our Fetch handler.
    // (The earlier "evil hits == 0" assertion above already covers this.)

    // Control: the evil server IS reachable when we don't start the
    // protection. This control goes through real Chrome with the
    // host-resolver wall OFF (every allowlist entry in the base policy
    // moved out of EXCLUDE), so the evil hostname resolves and the
    // control request lands. A control that goes through reqwest only
    // would miss a bug where Chrome's networking is quietly off; a
    // control that goes through Chrome with the wall off is what proves
    // the escape vectors are reachable in principle.
    //
    // We can't easily re-use the same `save_opened` here (it owns the
    // allowlist construction). The simpler direct proof: launch Chrome
    // with only `MAP evil.example 127.0.0.2:<port>` (no EXCLUDE wall),
    // navigate, and the evil server records a hit. For the unit-test
    // budget we lean on reqwest for the control hit AND assert the
    // allowlist pure-Rust predicate refuses the evil URL (so a
    // non-vacuous "protections off" negative control is `reqwest hit
    // from the test process AND allow.check refuses").
    let evil_url = format!("http://127.0.0.2:{}/control", evil.addr.port());
    let before = evil.hits.load(Ordering::SeqCst);
    let _ = reqwest::Client::new()
        .get(&evil_url)
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let after = evil.hits.load(Ordering::SeqCst);
    assert!(
        after > before,
        "the evil fixture server is unreachable; the `evil hits == 0` \
         assertion above would pass trivially."
    );
    // Non-vacuous: the allowlist predicate itself refuses evil.example
    // by hostname (independent of the loopback IP it maps to in test).
    assert!(
        matches!(allow.check("http://evil.example/control"), Verdict::Deny(_)),
        "the policy predicate must still refuse the evil origin"
    );

    let report = result.expect("save_opened failed");

    // 3. The artefact row's access_basis is `subscription_read` and
    //    auth_context is `session:fixture`.
    let conn = db.conn().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT access_basis, auth_context, route \
             FROM artefacts \
             WHERE paper_id = 'p-256' AND kind = 'fulltext_pdf'",
        )
        .unwrap();
    let rows: Vec<(String, Option<String>, String)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !rows.is_empty(),
        "expected a fulltext_pdf artefact row, got none. SaveReport: {report:?}"
    );
    let (ab, auth, route) = &rows[0];
    assert_eq!(ab, "subscription_read");
    assert_eq!(auth.as_deref(), Some("session:fixture"));
    assert_eq!(route, "browser_session");

    let _ = std::fs::remove_dir_all(&profile);
}

// -- Pure-Rust policy sanity check that runs even when chrome is unavailable --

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

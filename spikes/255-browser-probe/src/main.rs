//! #255 spike probe: can scitadel drive its own Chrome over
//! `--remote-debugging-pipe`, enforce an origin allowlist with
//! `Fetch.enable`, and capture PDF + SI bytes from inside the page?
//!
//! Modes (see README.md):
//!   probe local <chrome> <p1> <p2> <p3> <hits> <secret> <pdf_sha> <si_sha> [--naive] [--headed]
//!   probe real  <chrome> <url>[|<fetch-url>|nav:<url>]...   (PROFILE_DIR, HEADED env)
//!   probe sso   <chrome> <profile-dir> <article-url>...      (headed; a human logs in)
//!   probe resolver <chrome> <p1> <evil-origin> <hits> <secret> <rules|''>
mod cdp;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use base64::Engine;
use cdp::{Cdp, Event};
use chromiumoxide_cdp::cdp::browser_protocol::browser::GetVersionParams;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

/// The probe's policy engine. `allowed = None` observes without blocking.
#[derive(Default)]
struct Policy {
    allowed: Option<Vec<String>>,
    response_patterns: Mutex<Vec<Value>>,
    capture: Mutex<HashSet<String>>,
    captured: Mutex<HashMap<String, Vec<u8>>>,
    blocked: Mutex<Vec<String>>,
    /// Hosts of every intercepted request, and of Document requests only.
    seen_hosts: Mutex<BTreeSet<String>>,
    doc_hosts: Mutex<BTreeSet<String>>,
    /// (target type, Fetch.enable ok?)
    attached: Mutex<Vec<(String, bool)>>,
    sessions: Mutex<HashMap<String, String>>, // targetId -> sessionId
    /// naive: resume new targets *before* installing Fetch (what chromiumoxide does).
    naive: bool,
    /// Never enable the Fetch domain (the host-resolver-rules variant).
    no_fetch: bool,
}

fn origin(u: &str) -> Option<String> {
    Some(url::Url::parse(u).ok()?.origin().ascii_serialization())
}

impl Policy {
    fn allows(&self, u: &str) -> bool {
        if u.starts_with("data:") || u.starts_with("blob:") {
            return true;
        }
        match &self.allowed {
            None => true,
            Some(list) => origin(u).is_some_and(|o| list.contains(&o)),
        }
    }
    fn patterns(&self) -> Value {
        let mut p = vec![json!({"urlPattern": "*", "requestStage": "Request"})];
        p.extend(self.response_patterns.lock().unwrap().iter().cloned());
        Value::Array(p)
    }
}

/// Every new target (tab, popup, OOPIF, worker, service worker) starts paused
/// (`waitForDebuggerOnStart`); policy is installed before it runs a byte.
async fn on_attach(cdp: Arc<Cdp>, pol: Arc<Policy>, ev: Event) {
    let sid = ev.params["sessionId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let ty = ev.params["targetInfo"]["type"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let tid = ev.params["targetInfo"]["targetId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if pol.naive {
        let _ = cdp
            .raw(Some(&sid), "Runtime.runIfWaitingForDebugger", json!({}))
            .await;
    }
    let ok = !pol.no_fetch
        && cdp
            .raw(
                Some(&sid),
                "Fetch.enable",
                json!({"patterns": pol.patterns()}),
            )
            .await
            .is_ok();
    if matches!(ty.as_str(), "page" | "iframe") {
        let _ = cdp
            .raw(
                Some(&sid),
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": !pol.naive, "flatten": true}),
            )
            .await;
    }
    pol.attached.lock().unwrap().push((ty, ok));
    pol.sessions.lock().unwrap().insert(tid, sid.clone());
    if !pol.naive {
        let _ = cdp
            .raw(Some(&sid), "Runtime.runIfWaitingForDebugger", json!({}))
            .await;
    }
}

async fn on_paused(cdp: Arc<Cdp>, pol: Arc<Policy>, ev: Event) {
    let sid = ev.session.as_deref();
    let p = &ev.params;
    let rid = p["requestId"].as_str().unwrap_or_default();
    let url = p["request"]["url"].as_str().unwrap_or_default().to_string();
    if let Some(h) = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    {
        if p["resourceType"] == "Document" {
            pol.doc_hosts.lock().unwrap().insert(h.clone());
        }
        pol.seen_hosts.lock().unwrap().insert(h);
    }
    if p.get("responseStatusCode").is_some() {
        if pol.capture.lock().unwrap().contains(&url) {
            if let Ok(body) = cdp
                .raw(sid, "Fetch.getResponseBody", json!({"requestId": rid}))
                .await
            {
                let text = body["body"].as_str().unwrap_or_default();
                let bytes = if body["base64Encoded"] == true {
                    base64::engine::general_purpose::STANDARD
                        .decode(text)
                        .unwrap_or_default()
                } else {
                    text.as_bytes().to_vec()
                };
                pol.captured.lock().unwrap().insert(url, bytes);
            }
        }
        let _ = cdp
            .raw(sid, "Fetch.continueRequest", json!({"requestId": rid}))
            .await;
    } else if pol.allows(&url) {
        let _ = cdp
            .raw(sid, "Fetch.continueRequest", json!({"requestId": rid}))
            .await;
    } else {
        pol.blocked.lock().unwrap().push(url);
        let _ = cdp
            .raw(
                sid,
                "Fetch.failRequest",
                json!({"requestId": rid, "errorReason": "BlockedByClient"}),
            )
            .await;
    }
}

fn spawn_dispatch(cdp: Arc<Cdp>, pol: Arc<Policy>, mut rx: mpsc::UnboundedReceiver<Event>) {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev.method.as_str() {
                "Target.attachedToTarget" => {
                    drop(tokio::spawn(on_attach(cdp.clone(), pol.clone(), ev)))
                }
                "Fetch.requestPaused" => {
                    drop(tokio::spawn(on_paused(cdp.clone(), pol.clone(), ev)))
                }
                _ => {}
            }
        }
    });
}

struct Tab {
    cdp: Arc<Cdp>,
    sid: String,
}

impl Tab {
    async fn open(cdp: &Arc<Cdp>, pol: &Arc<Policy>) -> Result<Self> {
        let r = cdp
            .raw(None, "Target.createTarget", json!({"url": "about:blank"}))
            .await?;
        let tid = r["targetId"]
            .as_str()
            .ok_or_else(|| anyhow!("no targetId"))?
            .to_string();
        for _ in 0..200 {
            if let Some(s) = pol.sessions.lock().unwrap().get(&tid) {
                return Ok(Self {
                    cdp: cdp.clone(),
                    sid: s.clone(),
                });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(anyhow!("tab never attached"))
    }
    async fn nav(&self, url: &str, settle: Duration) -> Result<Value> {
        let r = self
            .cdp
            .raw(Some(&self.sid), "Page.navigate", json!({"url": url}))
            .await?;
        tokio::time::sleep(settle).await;
        Ok(r)
    }
    async fn eval(&self, expr: &str, gesture: bool) -> Result<Value> {
        let params = json!({"expression": expr, "awaitPromise": true, "returnByValue": true, "userGesture": gesture});
        let r = self
            .cdp
            .raw(Some(&self.sid), "Runtime.evaluate", params)
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(anyhow!(
                "js exception: {}",
                ex["exception"]["description"].as_str().unwrap_or("?")
            ));
        }
        Ok(r["result"]["value"].clone())
    }
    /// In-page credentialed fetch. Cookies are attached by the browser; the
    /// bytes come back base64-encoded in one `Runtime.evaluate` result.
    async fn fetch_in_page(&self, url: &str) -> Result<Fetched> {
        let expr = format!(
            r#"(async () => {{
  const r = await fetch({u}, {{credentials: 'include'}});
  const b = new Uint8Array(await r.arrayBuffer());
  let s = ''; for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));
  return {{status: r.status, type: r.headers.get('content-type') || '', url: r.url, b64: btoa(s)}};
}})()"#,
            u = serde_json::to_string(url)?
        );
        let v = self.eval(&expr, false).await?;
        Ok(Fetched {
            status: v["status"].as_u64().unwrap_or(0),
            ctype: v["type"].as_str().unwrap_or_default().into(),
            final_url: v["url"].as_str().unwrap_or_default().into(),
            bytes: base64::engine::general_purpose::STANDARD
                .decode(v["b64"].as_str().unwrap_or_default())?,
        })
    }
    /// Navigate this tab to `url` and capture the body at the Response stage.
    async fn nav_capture(&self, pol: &Policy, url: &str) -> Result<Option<Vec<u8>>> {
        pol.response_patterns
            .lock()
            .unwrap()
            .push(json!({"urlPattern": url, "requestStage": "Response"}));
        pol.capture.lock().unwrap().insert(url.to_string());
        self.cdp
            .raw(
                Some(&self.sid),
                "Fetch.enable",
                json!({"patterns": pol.patterns()}),
            )
            .await?;
        self.nav(url, Duration::from_secs(8)).await?;
        Ok(pol.captured.lock().unwrap().get(url).cloned())
    }
}

struct Fetched {
    status: u64,
    ctype: String,
    final_url: String,
    bytes: Vec<u8>,
}

impl Fetched {
    fn summary(&self) -> String {
        format!(
            "status={} type={} final={} bytes={} magic={}",
            self.status,
            self.ctype,
            self.final_url,
            self.bytes.len(),
            magic(&self.bytes)
        )
    }
}

fn magic(b: &[u8]) -> String {
    format!("{:?}", String::from_utf8_lossy(&b[..b.len().min(5)]))
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn base_args(profile: &str, headless: bool) -> Vec<String> {
    let mut a: Vec<String> = [
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-sync",
    ]
    .map(String::from)
    .into();
    a.push(format!("--user-data-dir={profile}"));
    if headless {
        a.push("--headless=new".into());
    }
    a
}

async fn boot(chrome: &str, args: &[String], pol: Arc<Policy>) -> Result<Arc<Cdp>> {
    let (cdp, rx) = Cdp::launch(chrome, args)?;
    spawn_dispatch(cdp.clone(), pol.clone(), rx);
    let v = cdp.call(None, GetVersionParams::default()).await?;
    println!(
        "pipe: connected; product={} protocol={}",
        v.product, v.protocol_version
    );
    let auto = json!({"autoAttach": true, "waitForDebuggerOnStart": !pol.naive, "flatten": true});
    cdp.raw(None, "Target.setAutoAttach", auto).await?;
    Ok(cdp)
}

fn verdict(name: &str, ok: bool, detail: impl std::fmt::Display) {
    println!("[{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" });
}

/// Article metadata the S4 extractor would use; regex kept deliberately crude.
const INSPECT_JS: &str = "({href: location.href, title: document.title, \
  pdf: (document.querySelector('meta[name=citation_pdf_url]')||{}).content||null, \
  si: [...new Set([...document.querySelectorAll('a[href]')].map(a=>a.href)\
       .filter(h=>/suppl|\\/si\\/|mmc|esm|downloadSupplement|\\.zip$|\\.docx?$/i.test(h)))].slice(0,8), \
  tables: document.querySelectorAll('table').length})";

async fn local(a: &[String]) -> Result<()> {
    let [chrome, p1, p2, p3, hits, secret, pdf_sha, si_sha, ..] = a else {
        return Err(anyhow!("local: expected 8 arguments"));
    };
    let naive = a.iter().any(|x| x == "--naive");
    let headed = a.iter().any(|x| x == "--headed");
    let pubo = format!("http://127.0.0.1:{p1}");
    let evil = format!("http://localhost:{p2}");
    let cdn = format!("http://127.0.0.2:{p3}");
    let pol = Arc::new(Policy {
        allowed: Some(vec![pubo.clone(), cdn.clone()]),
        naive,
        ..Default::default()
    });
    let profile = std::env::var("PROFILE_DIR")?;
    let cdp = boot(chrome, &base_args(&profile, !headed), pol.clone()).await?;
    let tab = Tab::open(&cdp, &pol).await?;
    let settle = Duration::from_millis(1200);

    // 1. Human-equivalent login: the server sets an HttpOnly session cookie.
    tab.nav(&format!("{pubo}/login"), settle).await?;
    tab.nav(&format!("{pubo}/article"), settle).await?;
    verdict(
        "session cookie absent from the pipe (Request-stage interception only)",
        !cdp.leaked(secret),
        "",
    );

    // 2. Allowlist: every way a page can leave the publisher origin.
    let reached = escapes(&tab, &pubo, &evil, hits).await?;
    verdict(
        "allowlist: nothing reached the non-publisher origin",
        reached.is_empty(),
        format!("hits={reached:?}"),
    );
    let blocked: Vec<String> = pol
        .blocked
        .lock()
        .unwrap()
        .iter()
        .filter(|u| u.starts_with(&evil))
        .cloned()
        .collect();
    println!("  blocked (non-publisher): {blocked:?}");

    // 3. In-page credentialed fetch, same origin.
    for (path, want) in [("/paper.pdf", pdf_sha), ("/si.bin", si_sha)] {
        let t = Instant::now();
        match tab.fetch_in_page(&format!("{pubo}{path}")).await {
            Ok(f) => verdict(
                &format!("in-page fetch {path}"),
                f.status == 200 && sha(&f.bytes) == *want,
                format!("{} in {:?}", f.summary(), t.elapsed()),
            ),
            Err(e) => verdict(&format!("in-page fetch {path}"), false, e),
        }
    }

    // 4. Cross-origin asset host without CORS (sciencedirectassets-style).
    for u in [format!("{pubo}/cdn-redirect"), format!("{cdn}/paper.pdf")] {
        let r = tab.fetch_in_page(&u).await;
        println!(
            "  in-page fetch cross-origin {u}: {}",
            r.map(|f| f.summary())
                .unwrap_or_else(|e| format!("ERR {}", e.to_string().lines().next().unwrap_or("")))
        );
    }
    // Fallback: navigate the tab there, capture at the Response stage.
    let cdn_pdf = format!("{cdn}/paper.pdf");
    pol.response_patterns
        .lock()
        .unwrap()
        .push(json!({"urlPattern": cdn_pdf, "requestStage": "Response"}));
    pol.capture.lock().unwrap().insert(cdn_pdf.clone());
    cdp.raw(
        Some(&tab.sid),
        "Fetch.enable",
        json!({"patterns": pol.patterns()}),
    )
    .await?;
    tab.nav(&format!("{pubo}/cdn-redirect"), Duration::from_secs(3))
        .await?;
    let got = pol.captured.lock().unwrap().get(&cdn_pdf).cloned();
    verdict(
        "Fetch.getResponseBody captures a navigated PDF behind a cross-origin redirect",
        got.as_ref().is_some_and(|b| sha(b) == *pdf_sha),
        format!("bytes={:?}", got.as_ref().map(Vec::len)),
    );

    // 5. Service worker.
    tab.nav(&format!("{pubo}/sw.html"), Duration::from_secs(2))
        .await?;
    tab.nav(&format!("{pubo}/sw.html"), settle).await?; // now controlled
    println!(
        "  service worker controls page: {}",
        tab.eval("!!navigator.serviceWorker.controller", false)
            .await?
    );
    match tab.fetch_in_page(&format!("{pubo}/sw/paper.pdf")).await {
        Ok(f) => verdict(
            "in-page fetch answered by a service worker",
            f.status == 200 && sha(&f.bytes) == *pdf_sha,
            f.summary(),
        ),
        Err(e) => verdict("in-page fetch answered by a service worker", false, e),
    }
    std::fs::write(hits, "")?;
    let _ = tab.fetch_in_page(&format!("{pubo}/sw/evil")).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let reached = std::fs::read_to_string(hits).unwrap_or_default();
    verdict(
        "allowlist covers requests the service worker makes itself",
        reached.trim().is_empty(),
        format!("hits={:?}", reached.lines().collect::<Vec<_>>()),
    );
    let swurl = format!("{pubo}/sw/paper.pdf");
    let got = tab.nav_capture(&pol, &swurl).await?;
    println!(
        "  page-session Response-stage capture of a SW-served navigation: {:?} (None = invisible to the page session)",
        got.map(|b| b.len())
    );

    // 5b. The human opened the PDF itself: Chrome's viewer is the document.
    tab.nav(&format!("{pubo}/paper.pdf"), Duration::from_secs(2))
        .await?;
    let doc = tab
        .eval("location.href + ' ' + document.contentType", false)
        .await?;
    match tab.fetch_in_page(&format!("{pubo}/paper.pdf")).await {
        Ok(f) => verdict(
            "in-page fetch from a tab showing the PDF",
            f.status == 200 && sha(&f.bytes) == *pdf_sha,
            format!("doc={doc} {}", f.summary()),
        ),
        Err(e) => verdict("in-page fetch from a tab showing the PDF", false, e),
    }

    // 6. Response-stage interception of a Set-Cookie response.
    let _ = tab.nav_capture(&pol, &format!("{pubo}/login")).await?;

    println!("  frames carrying the session cookie:");
    let sites = cdp.leak_sites(secret);
    let mut kinds: BTreeSet<String> = BTreeSet::new();
    for s in &sites {
        kinds.insert(
            s.split(' ').next().unwrap_or("").to_string()
                + " "
                + s.rsplit(" via ").next().unwrap_or(""),
        );
    }
    println!(
        "    {} frames; distinct (method, field): {kinds:?}",
        sites.len()
    );
    let types: Vec<String> = pol
        .attached
        .lock()
        .unwrap()
        .iter()
        .map(|(t, ok)| format!("{t}:{}", if *ok { "fetch" } else { "no-fetch" }))
        .collect();
    println!("  attached targets: {types:?}");
    cdp.kill();
    Ok(())
}

/// Try every way a publisher page can make the browser leave its origin;
/// returns the paths that reached `evil`.
async fn escapes(tab: &Tab, pubo: &str, evil: &str, hits: &str) -> Result<Vec<String>> {
    let settle = Duration::from_millis(1200);
    std::fs::write(hits, "")?;
    for path in [
        "/redirect-evil",
        "/js-evil",
        "/meta-evil",
        "/iframe-evil",
        "/img-evil",
    ] {
        let r = tab.nav(&format!("{pubo}{path}"), settle).await?;
        println!(
            "  nav {path}: errorText={}",
            r.get("errorText").and_then(Value::as_str).unwrap_or("-")
        );
    }
    tab.nav(&format!("{pubo}/article"), settle).await?;
    for (js, gesture) in [
        (format!("window.open('{evil}/popup'); 1"), true),
        (
            format!("fetch('{evil}/fetch', {{mode:'no-cors'}}).then(()=>1, e=>String(e))"),
            false,
        ),
        (format!("navigator.sendBeacon('{evil}/beacon', 'x')"), false),
        (
            format!(
                "(()=>{{const a=document.createElement('a');a.href='{evil}/blank';a.target='_blank';document.body.append(a);a.click();return 1}})()"
            ),
            true,
        ),
        (
            format!(
                "new Worker(URL.createObjectURL(new Blob([\"fetch('{evil}/worker',{{mode:'no-cors'}})\"]))); 1"
            ),
            false,
        ),
    ] {
        let _ = tab.eval(&js, gesture).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    Ok(std::fs::read_to_string(hits)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect())
}

/// Allowlist by `--host-resolver-rules` instead of `Fetch`: no interception,
/// so no Cookie header is ever put on the pipe. `rules` empty = control run.
async fn resolver(a: &[String]) -> Result<()> {
    let [chrome, p1, evil, hits, secret, rules] = a else {
        return Err(anyhow!(
            "resolver: <chrome> <p1> <evil-origin> <hits> <secret> <rules|''>"
        ));
    };
    let pubo = format!("http://127.0.0.1:{p1}");
    let pol = Arc::new(Policy {
        no_fetch: true,
        ..Default::default()
    });
    let mut args = base_args(
        &std::env::var("PROFILE_DIR")?,
        std::env::var("HEADED").is_err(),
    );
    if !rules.is_empty() {
        args.push(format!("--host-resolver-rules={rules}"));
    }
    let cdp = boot(chrome, &args, pol.clone()).await?;
    let tab = Tab::open(&cdp, &pol).await?;
    tab.nav(&format!("{pubo}/login"), Duration::from_millis(1200))
        .await?;
    let reached = escapes(&tab, &pubo, evil, hits).await?;
    let label = if rules.is_empty() {
        "control (no rules)"
    } else {
        "host-resolver-rules"
    };
    println!("[{label}] reached non-publisher origin: {reached:?}");
    match tab.fetch_in_page(&format!("{pubo}/paper.pdf")).await {
        Ok(f) => println!("[{label}] in-page fetch still works: {}", f.summary()),
        Err(e) => println!("[{label}] in-page fetch: ERR {e}"),
    }
    println!(
        "[{label}] session cookie on the pipe: {}",
        cdp.leaked(secret)
    );
    cdp.kill();
    Ok(())
}

/// Inspect the article page in `tab` and try to capture its PDF and SI.
async fn inspect_and_capture(
    tab: &Tab,
    pol: &Policy,
    extra: &[String],
    out: &mut String,
) -> Result<()> {
    let info = tab
        .eval(INSPECT_JS, false)
        .await
        .unwrap_or_else(|e| json!({"eval_error": e.to_string()}));
    out.push_str(&format!("  page: {info}\n"));
    let mut targets: Vec<String> = info["pdf"].as_str().map(String::from).into_iter().collect();
    targets.extend(
        info["si"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(2)
            .map(String::from),
    );
    targets.extend(extra.iter().cloned());
    for t in targets {
        if let Some(u) = t.strip_prefix("nav:") {
            let got = tab.nav_capture(pol, u).await?;
            out.push_str(&format!(
                "  nav-capture {u}: bytes={:?} magic={}\n",
                got.as_ref().map(Vec::len),
                got.as_deref().map(magic).unwrap_or_default()
            ));
            continue;
        }
        match tab.fetch_in_page(&t).await {
            Ok(f) => out.push_str(&format!("  in-page fetch {t}: {}\n", f.summary())),
            Err(e) => out.push_str(&format!(
                "  in-page fetch {t}: ERR {}\n",
                e.to_string().lines().next().unwrap_or("")
            )),
        }
    }
    Ok(())
}

async fn real(a: &[String]) -> Result<()> {
    let chrome = a.first().ok_or_else(|| anyhow!("real: chrome path"))?;
    let pol = Arc::new(Policy::default());
    let profile = std::env::var("PROFILE_DIR")?;
    let cdp = boot(
        chrome,
        &base_args(&profile, std::env::var("HEADED").is_err()),
        pol.clone(),
    )
    .await?;
    for spec in &a[1..] {
        let mut parts = spec.split('|').map(String::from);
        let u = parts.next().unwrap_or_default();
        let extra: Vec<String> = parts.collect();
        pol.seen_hosts.lock().unwrap().clear();
        pol.doc_hosts.lock().unwrap().clear();
        let tab = Tab::open(&cdp, &pol).await?;
        let r = tab.nav(&u, Duration::from_secs(15)).await?;
        let mut out = format!(
            "== {u}\n  navigate: {}\n",
            r.get("errorText").and_then(Value::as_str).unwrap_or("ok")
        );
        inspect_and_capture(&tab, &pol, &extra, &mut out).await?;
        out.push_str(&format!(
            "  document hosts: {:?}\n  all hosts: {:?}\n",
            pol.doc_hosts.lock().unwrap(),
            pol.seen_hosts.lock().unwrap()
        ));
        print!("{out}");
    }
    cdp.kill();
    Ok(())
}

/// Headed. A human completes SWITCH edu-ID SSO and any bot challenge in the
/// window; the probe never touches the login form. It records which hosts
/// the flow navigated through (allowlist candidates) and whether the PDF and
/// SI can then be captured. Writes `sso-report.md` next to the profile dir.
async fn sso(a: &[String]) -> Result<()> {
    let [chrome, profile, urls @ ..] = a else {
        return Err(anyhow!("sso: <chrome> <profile-dir> <article-url>..."));
    };
    let pol = Arc::new(Policy::default());
    let cdp = boot(chrome, &base_args(profile, false), pol.clone()).await?;
    let tab = Tab::open(&cdp, &pol).await?;
    let mut report = String::from("# #255 SSO probe report\n\n");
    let wait = |msg: &str| -> Result<()> {
        print!("\n>>> {msg}\n>>> press Enter to continue: ");
        std::io::stdout().flush()?;
        std::io::stdin().read_line(&mut String::new())?;
        Ok(())
    };
    for u in urls {
        pol.seen_hosts.lock().unwrap().clear();
        pol.doc_hosts.lock().unwrap().clear();
        tab.nav(u, Duration::from_secs(1)).await?;
        wait(&format!(
            "In the browser window: open {u}, solve any 'verify you are human' check, use the publisher's \
             institutional / SWITCH edu-ID login if you are not entitled yet, until the full text shows"
        ))?;
        let mut out = format!("## {u}\n\n```\n");
        inspect_and_capture(&tab, &pol, &[], &mut out).await?;
        let pdf = tab
            .eval(
                "(document.querySelector('meta[name=citation_pdf_url]')||{}).content||''",
                false,
            )
            .await?;
        if let Some(p) = pdf.as_str().filter(|p| !p.is_empty()) {
            let got = tab.nav_capture(&pol, p).await?;
            out.push_str(&format!(
                "  nav-capture {p}: bytes={:?} magic={}\n",
                got.as_ref().map(Vec::len),
                got.as_deref().map(magic).unwrap_or_default()
            ));
        }
        out.push_str(&format!(
            "  document hosts (allowlist candidates): {:?}\n  all hosts: {:?}\n```\n\n",
            pol.doc_hosts.lock().unwrap(),
            pol.seen_hosts.lock().unwrap()
        ));
        print!("{out}");
        report.push_str(&out);
    }
    let path = std::path::Path::new(profile).with_extension("sso-report.md");
    std::fs::write(&path, &report)?;
    println!(
        "\nreport written to {} (hostnames, statuses and sizes only; no cookies, no bodies)",
        path.display()
    );
    cdp.kill();
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("local") => local(&args[2..]).await,
        Some("real") => real(&args[2..]).await,
        Some("sso") => sso(&args[2..]).await,
        Some("resolver") => resolver(&args[2..]).await,
        _ => Err(anyhow!("usage: probe local|real|sso ... (see README.md)")),
    }
}

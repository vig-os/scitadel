//! CDP transport over `--remote-debugging-pipe`.
//!
//! Hardened under the 2026-12-11 ADR amendment's R1 ruling: **scitadel's
//! own transport**, not the `chromiumoxide` crate's `Browser`/`Handler`.
//! Typed params come from `chromiumoxide_cdp` (the generated protocol
//! types of the chromiumoxide project — protocol types only); the
//! transport (fd 3/4, NUL-framed JSON) is this file.
//!
//! ## Why a raw frame never reaches a logger or `Debug`
//!
//! ADR-007 §5 and R2 (c): `Fetch.requestPaused` carries the request's
//! `Cookie` header. The parser lifts only the fields S4 reads (url,
//! requestId, resourceType, responseStatusCode); the headers map is
//! dropped on the floor. This file therefore:
//!
//! - never derives `Debug` on anything that holds a parsed frame,
//! - never logs the raw `Value` at any tracing level,
//! - never returns `serde_json::Value` upward from a `Fetch.requestPaused`
//!   dispatch (see `pause::parse`).
//!
//! WebSockets are not intercepted by `Fetch.enable` at all (Chrome's Fetch
//! domain only pauses HTTP fetches). The outer `--host-resolver-rules`
//! wall still blocks a WebSocket to an unlisted hostname — resolver rules
//! run before Chrome tries to open a socket, HTTP or WS. The acceptance
//! test in `tests/browser_session.rs` names a `ws://evil.example` hostname
//! and asserts no hit lands on the evil server.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chromiumoxide_cdp::cdp::browser_protocol::browser::CloseParams as BrowserCloseParams;
use chromiumoxide_cdp::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, FailRequestParams, RequestPattern,
    RequestStage,
};
use chromiumoxide_cdp::cdp::browser_protocol::network::ErrorReason;
use chromiumoxide_cdp::cdp::browser_protocol::page::NavigateParams;
use chromiumoxide_cdp::cdp::browser_protocol::target::{
    CloseTargetParams, CreateTargetParams, SetAutoAttachParams,
};
use chromiumoxide_cdp::cdp::js_protocol::runtime::{EvaluateParams, RunIfWaitingForDebuggerParams};
use chromiumoxide_types::{Command as CdpCommand, MethodType};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::error::AdapterError;

/// A CDP event ready for dispatch.
///
/// `params` is a `Value` for every event **except** `Fetch.requestPaused`,
/// which is parsed into `pause::PausedEvent` before this struct is
/// returned, in [`Cdp::next_event`]. For any other method name, the
/// scrubbed params Value is attached (headers already stripped by
/// `scrub_event` — no Cookie risk on `Target.attachedToTarget`, `Page.*`,
/// or `Runtime.*`).
pub struct Event {
    /// The CDP method name (`Target.attachedToTarget`, etc.).
    pub method: String,
    /// The session id this event was dispatched on, if any.
    pub session: Option<String>,
    /// The event's `params`. Deliberately not Debug-printed by the transport.
    pub params: Value,
}

/// One running Chrome and the open-pipe connection to it.
pub struct Cdp {
    writer: Mutex<std::fs::File>,
    pending: Pending,
    next: AtomicU64,
    child: Mutex<Child>,
    /// Chrome's stderr (bounded, 64 KiB), captured in a background thread so
    /// a startup crash surfaces as text rather than as a 60-second pipe
    /// timeout. [`Self::stderr`] copies it out.
    stderr: Arc<Mutex<Vec<u8>>>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, AdapterError>>>>>;

impl Cdp {
    /// Spawn `chrome` with `args` and open fd 3/4 to it.
    ///
    /// The Chrome child inherits exactly fd 3 and 4 — `pipe()` + `fcntl`
    /// `FD_CLOEXEC` keeps every other descriptor from leaking into the
    /// child, which matches Linux's `pipe2(O_CLOEXEC)` but also works on
    /// macOS (which has no `pipe2`).
    ///
    /// Returns the `Cdp` handle and an event stream the caller dispatches
    /// against.
    pub(crate) fn launch(
        chrome: &str,
        args: &[String],
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Event>), AdapterError> {
        let (to_chrome_r, to_chrome_w) = cloexec_pipe()?;
        let (from_chrome_r, from_chrome_w) = cloexec_pipe()?;

        // Capture Chrome's stderr so a startup crash (an over-long profile
        // path, a missing library, a flag Chromium rejected) surfaces as
        // text rather than as a pipe-read timeout.
        let mut cmd = Command::new(chrome);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // SAFETY: only async-signal-safe `dup2` runs between fork and exec.
        // `dup2` clears FD_CLOEXEC on the new descriptors, so exactly fds
        // 3 and 4 survive into the child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(to_chrome_r, 3) < 0 || libc::dup2(from_chrome_w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|source| AdapterError::Io(format!("spawn {chrome}: {source}")))?;

        // SAFETY: we own these descriptors; the child holds its own copies.
        let (writer, mut reader) = unsafe {
            libc::close(to_chrome_r);
            libc::close(from_chrome_w);
            (
                std::fs::File::from_raw_fd(to_chrome_w),
                std::fs::File::from_raw_fd(from_chrome_r),
            )
        };

        let pending: Pending = Arc::default();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();

        // Stderr collector — kept bounded, so a chatty Chrome cannot
        // exhaust memory, but readable if the browser dies.
        let stderr_cap = Arc::new(Mutex::new(Vec::<u8>::with_capacity(16 * 1024)));
        if let Some(mut stderr) = child.stderr.take() {
            let buf = stderr_cap.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let mut g = buf.lock().unwrap();
                    let remaining = 64 * 1024 - g.len().min(64 * 1024);
                    let take = n.min(remaining);
                    g.extend_from_slice(&chunk[..take]);
                }
            });
        }

        {
            let pending = pending.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = vec![0u8; 1 << 16];
                loop {
                    let n = match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(end) = buf.iter().position(|b| *b == 0) {
                        let frame: Vec<u8> = buf.drain(..=end).collect();
                        // The frame's bytes are deliberately not held in any
                        // variable visible to a logger beyond this scope.
                        let Ok(v) = serde_json::from_slice::<Value>(&frame[..frame.len() - 1])
                        else {
                            continue;
                        };
                        if let Some(id) = v.get("id").and_then(Value::as_u64) {
                            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                                let r = match v.get("error") {
                                    Some(e) => Err(AdapterError::Network(format!(
                                        "cdp error (method id {id}): {}",
                                        e.get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("<no message>")
                                    ))),
                                    None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                                };
                                let _ = tx.send(r);
                            }
                        } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                            // Filter out the Cookie header on paused events
                            // before anyone else touches the value.
                            let (method, params) = scrub_event(m.to_string(), v.get("params"));
                            let session = v
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let _ = ev_tx.send(Event {
                                method,
                                session,
                                params,
                            });
                        }
                    }
                }
            });
        }

        Ok((
            Arc::new(Self {
                writer: Mutex::new(writer),
                pending,
                next: AtomicU64::new(1),
                child: Mutex::new(child),
                stderr: stderr_cap,
            }),
            ev_rx,
        ))
    }

    /// Whatever Chrome has written to stderr so far, as a UTF-8 lossy
    /// string. Used by the session to surface a startup crash.
    #[must_use]
    pub fn stderr(&self) -> String {
        let g = self.stderr.lock().unwrap();
        String::from_utf8_lossy(&g).into_owned()
    }

    /// Whether the child process has exited. `None` if the wait itself
    /// failed (treated as "still running").
    #[must_use]
    pub fn try_wait(&self) -> Option<std::process::ExitStatus> {
        let mut c = self.child.lock().unwrap();
        c.try_wait().ok().flatten()
    }

    /// The Chrome child's PID. Used by the acceptance test to prove that
    /// `BrowserGuard` kills Chrome on every exit path from `save_opened`
    /// — the test holds on to this PID across an error return and asserts
    /// the OS no longer knows of a process by that id.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    /// The ONLY method names this transport sends.
    ///
    /// The structural ban is the main defence (every public wrapper is
    /// named for the exact command, and none of the cookie commands has
    /// one); this allowlist is a second line of defence against a future
    /// wrapper that shells through an unapproved method name, with a unit
    /// test that `Network.getCookies`, `Network.getAllCookies` and
    /// `Storage.getCookies` are refused.
    pub(crate) const ALLOWED_METHODS: &'static [&'static str] = &[
        "Target.setAutoAttach",
        "Target.createTarget",
        "Target.closeTarget",
        "Fetch.enable",
        "Fetch.continueRequest",
        "Fetch.failRequest",
        "Page.navigate",
        "Runtime.evaluate",
        "Runtime.runIfWaitingForDebugger",
        // Graceful shutdown (round-6 nit C): Chrome flushes the profile's
        // cookie database on `Browser.close`. We send this before killing
        // the child so a sign-in cookie set inside the session survives.
        "Browser.close",
    ];

    /// Serialise a typed `chromiumoxide_cdp` command and send it under the
    /// transport's method allowlist. Private to this module: every call
    /// site goes through one of the typed wrappers below.
    ///
    /// The method name comes from `C`'s `Method::identifier`, so a mismatch
    /// between the wire name and the param type is impossible. The one
    /// place a `Value` is still used as a payload is as a request we
    /// constructed ourselves, so no untrusted JSON ever flows outward.
    async fn call<C>(&self, session: Option<&str>, cmd: &C) -> Result<Value, AdapterError>
    where
        C: CdpCommand + MethodType,
    {
        let method: &'static str = Self::allowed_method_for::<C>()?;
        let params = serde_json::to_value(cmd).map_err(AdapterError::Json)?;
        self.send(session, method, params).await
    }

    /// Return the static method name for `C` after verifying it is on the
    /// allowlist. The `&'static str` is a transport-owned constant, so
    /// subsequent `send()`s compare pointers through `contains`.
    fn allowed_method_for<C>() -> Result<&'static str, AdapterError>
    where
        C: MethodType,
    {
        let id = C::method_id();
        let id_str: &str = id.as_ref();
        if let Some(allowed) = Self::ALLOWED_METHODS.iter().find(|m| **m == id_str) {
            Ok(*allowed)
        } else {
            Err(AdapterError::Validation(format!(
                "cdp transport refused command `{id_str}`: not in the S4 allowlist. \
                 ADR-007 §5 and #255 R2 (c): the transport exposes typed wrappers \
                 only for the commands S4 uses; cookie-reading commands are not on \
                 the list."
            )))
        }
    }

    /// Send a pre-serialised JSON params payload on `session` (or the
    /// browser session if `None`), wait for its reply.
    ///
    /// Private to this module. The `ALLOWED_METHODS` check is the second
    /// line of defence: a method the caller forgot to add a typed wrapper
    /// for fails at runtime, with the three cookie commands exercised by
    /// `cookie_methods_are_not_in_the_transport_allowlist`.
    async fn send(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, AdapterError> {
        if !Self::ALLOWED_METHODS.contains(&method) {
            return Err(AdapterError::Validation(format!(
                "cdp transport refused method `{method}`: not in the S4 allowlist."
            )));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(0);
        self.writer
            .lock()
            .unwrap()
            .write_all(&bytes)
            .map_err(|source| AdapterError::Io(format!("writing CDP frame: {source}")))?;
        tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .map_err(|_| AdapterError::Network("CDP call timed out after 60s".into()))?
            .map_err(|_| AdapterError::Network("CDP sender dropped".into()))?
    }

    /// Install `Target.setAutoAttach` on `session` (or the browser session
    /// if `None`). Attaching to every popup / iframe / worker before it
    /// runs a byte is the acceptance-criterion coverage for `window.open`
    /// and `target=_blank` (R2 (c)).
    pub(crate) async fn target_set_auto_attach(
        &self,
        session: Option<&str>,
        wait_for_debugger: bool,
    ) -> Result<Value, AdapterError> {
        // The typed param has an `Option<bool>` for `flatten`. R2 (c)
        // requires flatten=true so session ids are routed on each frame.
        let mut params = SetAutoAttachParams::new(true, wait_for_debugger);
        params.flatten = Some(true);
        self.call(session, &params).await
    }

    /// Create a new `about:blank` tab and return its `targetId`.
    pub(crate) async fn target_create_target(&self, url: &str) -> Result<Value, AdapterError> {
        let params = CreateTargetParams::new(url);
        self.call(None, &params).await
    }

    /// Close a target by id. Best-effort — a failure here is never fatal
    /// because the caller is already about to kill the browser.
    pub(crate) async fn target_close_target(&self, target_id: &str) -> Result<Value, AdapterError> {
        // `CloseTargetParams::builder()` is infallible on `target_id` only.
        let params = CloseTargetParams::builder()
            .target_id(target_id.to_string())
            .build()
            .map_err(|e| AdapterError::Validation(format!("CloseTargetParams: {e}")))?;
        self.call(None, &params).await
    }

    /// Enable `Fetch` on `session`, Request stage only (R2 (c); Response
    /// stage was ruled out of S4). `*` pattern means every HTTP request.
    pub(crate) async fn fetch_enable(&self, session: &str) -> Result<Value, AdapterError> {
        let pattern = RequestPattern {
            url_pattern: Some("*".to_string()),
            resource_type: None,
            request_stage: Some(RequestStage::Request),
        };
        let params = FetchEnableParams {
            patterns: Some(vec![pattern]),
            handle_auth_requests: None,
        };
        self.call(Some(session), &params).await
    }

    pub(crate) async fn fetch_continue_request(
        &self,
        session: Option<&str>,
        request_id: &str,
    ) -> Result<Value, AdapterError> {
        let params = ContinueRequestParams::new(request_id.to_string());
        self.call(session, &params).await
    }

    pub(crate) async fn fetch_fail_request(
        &self,
        session: Option<&str>,
        request_id: &str,
        error_reason: ErrorReason,
    ) -> Result<Value, AdapterError> {
        let params = FailRequestParams::new(request_id.to_string(), error_reason);
        self.call(session, &params).await
    }

    pub(crate) async fn page_navigate(
        &self,
        session: &str,
        url: &str,
    ) -> Result<Value, AdapterError> {
        let params = NavigateParams::new(url.to_string());
        self.call(Some(session), &params).await
    }

    pub(crate) async fn runtime_evaluate(
        &self,
        session: &str,
        expression: &str,
        await_promise: bool,
    ) -> Result<Value, AdapterError> {
        let mut params = EvaluateParams::new(expression.to_string());
        params.await_promise = Some(await_promise);
        params.return_by_value = Some(true);
        self.call(Some(session), &params).await
    }

    pub(crate) async fn runtime_run_if_waiting_for_debugger(
        &self,
        session: &str,
    ) -> Result<Value, AdapterError> {
        let params = RunIfWaitingForDebuggerParams {};
        self.call(Some(session), &params).await
    }

    /// Kill the browser and reap it. Synchronous; called from
    /// `BrowserGuard::drop` and from `close_gracefully` as a fallback.
    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }

    /// Graceful shutdown (round-6 nit C): send `Browser.close` over the
    /// pipe so Chrome's exit path runs — the profile's cookie DB is
    /// flushed so any sign-in cookie set during the session survives.
    /// A `SIGKILL` fallback (via `kill()`) still fires after a short
    /// wait so a Chrome build that ignored the close request (or a
    /// child that is already dead) does not leave a zombie.
    ///
    /// Idempotent and best-effort: any error on the send is swallowed,
    /// and `kill()` is safe to call on an already-exited child.
    pub async fn close_gracefully(&self) {
        // Best-effort: swallow errors. If the pipe is already dead
        // (Chrome crashed) the call returns Err and we fall through to
        // kill() immediately.
        let params = BrowserCloseParams::default();
        let send = self.call::<BrowserCloseParams>(None, &params);
        let _ = tokio::time::timeout(Duration::from_millis(500), send).await;
        // Give Chrome a tick to finish writing the cookie DB and exit
        // its own event loop before the hard kill.
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.kill();
    }
}

/// Type-level anchor: the two cookie-reading param types still live at the
/// paths `clippy.toml` bans. If `chromiumoxide_cdp` ever renames one, the
/// build fails here with a clear message rather than quietly letting a
/// cookie read slip through the type-level ban.
///
/// `GetAllCookiesParams` does NOT exist in 0.9.1 (the earlier clippy entry
/// on it was unreachable), so it is NOT anchored here — the runtime
/// method-name allowlist in [`Cdp::send`] still refuses the method name
/// `Network.getAllCookies`, with a unit test.
///
/// The clippy lint fires on these lines as expected; the allow below is
/// the single exception, because these very lines are the proof the lint
/// is reachable.
#[cfg(test)]
#[allow(dead_code, clippy::disallowed_types)]
const _COOKIE_COMMANDS_STILL_LIVE_WHERE_CLIPPY_BANS_THEM: fn() = || {
    let _: Option<chromiumoxide_cdp::cdp::browser_protocol::network::GetCookiesParams> = None;
    let _: Option<chromiumoxide_cdp::cdp::browser_protocol::storage::GetCookiesParams> = None;
    // Round-6 nit C: the builder types for `Network.getCookies` and
    // `Storage.getCookies` are reachable public types in
    // `chromiumoxide_cdp` 0.9.1 (another constructor shape for the
    // banned Params struct). Anchoring them here keeps the clippy.toml
    // disallowed-types entries pointing at paths that still exist.
    let _: Option<chromiumoxide_cdp::cdp::browser_protocol::network::GetCookiesParamsBuilder> =
        None;
    let _: Option<chromiumoxide_cdp::cdp::browser_protocol::storage::GetCookiesParamsBuilder> =
        None;
};

impl Drop for Cdp {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Scrub `Fetch.requestPaused` (and any future paused/intercepted event) of
/// its headers before anyone upstream of us can see them.
///
/// Keeps only: `requestId`, `request.url`, `request.method`, `frameId`,
/// `resourceType`, `responseStatusCode`. Headers are dropped. The resulting
/// `Value` is the one the event dispatcher reads — so nothing in the rest of
/// S4 sees a Cookie, by construction rather than by convention.
fn scrub_event(method: String, params: Option<&Value>) -> (String, Value) {
    if !is_paused_event(&method) {
        return (method, params.cloned().unwrap_or(Value::Null));
    }
    let empty = Value::Null;
    let p = params.unwrap_or(&empty);
    let mut out = serde_json::Map::new();
    if let Some(v) = p.get("sessionId").cloned() {
        out.insert("sessionId".into(), v);
    }
    if let Some(v) = p.get("requestId").cloned() {
        out.insert("requestId".into(), v);
    }
    if let Some(v) = p.get("frameId").cloned() {
        out.insert("frameId".into(), v);
    }
    if let Some(v) = p.get("resourceType").cloned() {
        out.insert("resourceType".into(), v);
    }
    if let Some(v) = p.get("responseStatusCode").cloned() {
        out.insert("responseStatusCode".into(), v);
    }
    if let Some(req) = p.get("request") {
        let mut scrubbed = serde_json::Map::new();
        if let Some(u) = req.get("url").cloned() {
            scrubbed.insert("url".into(), u);
        }
        if let Some(m) = req.get("method").cloned() {
            scrubbed.insert("method".into(), m);
        }
        // Headers deliberately not copied.
        out.insert("request".into(), Value::Object(scrubbed));
    }
    (method, Value::Object(out))
}

fn is_paused_event(method: &str) -> bool {
    matches!(
        method,
        "Fetch.requestPaused" | "Fetch.authRequired" | "Network.requestWillBeSent"
    )
}

/// A close-on-exec pipe. `pipe2` is Linux-only, so set the flag by hand
/// (the transport is single-threaded at launch, so there is no fork race).
fn cloexec_pipe() -> Result<(RawFd, RawFd), AdapterError> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid two-element buffer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(AdapterError::Io(format!(
            "libc::pipe for CDP transport: {err}"
        )));
    }
    for fd in fds {
        // SAFETY: `fd` was just returned by pipe().
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(AdapterError::Io(format!(
                "libc::fcntl F_SETFD FD_CLOEXEC: {err}"
            )));
        }
    }
    Ok((fds[0], fds[1]))
}

/// A typed, Cookie-free view of `Fetch.requestPaused`.
///
/// This is the only struct in S4 that can be built from a paused event's
/// params: there is no `headers` field, and a frame containing a `Cookie`
/// cannot be reconstructed from an instance of it.
pub mod pause {
    use super::Value;

    /// A stage the pause fired at.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Stage {
        /// Before the request left the client (what S4 uses for the
        /// allowlist check).
        Request,
        /// After the response's headers arrived (S4 does not enable this).
        Response,
    }

    /// The parsed fields S4 reads off a `Fetch.requestPaused`. **No headers
    /// field**; nothing in this type can be rebuilt into a frame with a
    /// Cookie in it.
    #[derive(Clone, PartialEq, Eq)]
    pub struct PausedEvent {
        pub session: Option<String>,
        pub request_id: String,
        pub url: String,
        pub resource_type: Option<String>,
        pub stage: Stage,
    }

    impl std::fmt::Debug for PausedEvent {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // Belt-and-braces: a hand-written Debug that still cannot name
            // a header, even if a future change adds one. `session` is
            // deliberately excluded — it is an opaque id the browser
            // issued, not evidence worth showing in a log line.
            let _ = &self.session;
            f.debug_struct("PausedEvent")
                .field("request_id", &self.request_id)
                .field("url", &self.url)
                .field("resource_type", &self.resource_type)
                .field("stage", &self.stage)
                .finish_non_exhaustive()
        }
    }

    /// Parse a `Fetch.requestPaused` event's params into [`PausedEvent`].
    /// Returns `None` on a malformed frame.
    #[must_use]
    pub fn parse(session: Option<String>, params: &Value) -> Option<PausedEvent> {
        let request_id = params.get("requestId")?.as_str()?.to_string();
        let url = params.get("request")?.get("url")?.as_str()?.to_string();
        let resource_type = params
            .get("resourceType")
            .and_then(Value::as_str)
            .map(str::to_string);
        let stage = if params.get("responseStatusCode").is_some() {
            Stage::Response
        } else {
            Stage::Request
        };
        Some(PausedEvent {
            session,
            request_id,
            url,
            resource_type,
            stage,
        })
    }
}

/// Compile-time proof that [`pause::PausedEvent`] does not carry any field
/// that could store a Cookie header: if someone adds a `headers` field,
/// this test — and the ban in R2 — stops compiling.
#[cfg(test)]
mod _no_headers_on_paused {
    use super::pause::PausedEvent;

    const _: fn() = || {
        // Destructure every field, so a new one forces a compile error.
        let _ = |p: PausedEvent| {
            let PausedEvent {
                session: _,
                request_id: _,
                url: _,
                resource_type: _,
                stage: _,
            } = p;
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_event_strips_request_headers_on_fetch_request_paused() {
        let raw = serde_json::json!({
            "requestId": "r-1",
            "request": {
                "url": "https://publisher.example/paper.pdf",
                "method": "GET",
                "headers": {
                    "Cookie": "session=secret-token"
                }
            },
            "resourceType": "Document"
        });
        let (method, scrubbed) = scrub_event("Fetch.requestPaused".to_string(), Some(&raw));
        assert_eq!(method, "Fetch.requestPaused");
        // Walk the scrubbed value: no "Cookie" string anywhere.
        let rendered = serde_json::to_string(&scrubbed).unwrap();
        assert!(
            !rendered.contains("Cookie") && !rendered.contains("secret-token"),
            "scrubbed value still contains a Cookie: {rendered}"
        );
        // And the fields S4 does need are still there.
        assert_eq!(scrubbed["requestId"], "r-1");
        assert_eq!(
            scrubbed["request"]["url"],
            "https://publisher.example/paper.pdf"
        );
    }

    #[test]
    fn scrub_event_passes_non_paused_events_through_whole() {
        let raw = serde_json::json!({"targetInfo": {"type": "page"}});
        let (method, out) = scrub_event("Target.attachedToTarget".to_string(), Some(&raw));
        assert_eq!(method, "Target.attachedToTarget");
        assert_eq!(out["targetInfo"]["type"], "page");
    }

    #[test]
    fn cookie_methods_are_not_in_the_transport_allowlist() {
        for banned in [
            "Network.getCookies",
            "Network.getAllCookies",
            "Storage.getCookies",
        ] {
            assert!(
                !Cdp::ALLOWED_METHODS.contains(&banned),
                "`{banned}` must not appear in the CDP transport's method \
                 allowlist — ADR-007 §5 R2 (c)"
            );
        }
    }

    #[test]
    fn allowlist_names_only_methods_s4_uses() {
        // Snapshot of what the transport is allowed to send. If this list
        // grows, the review that approved it must note why — and the
        // reviewer is expected to confirm no cookie read sneaks in with it.
        let expected = [
            "Target.setAutoAttach",
            "Target.createTarget",
            "Target.closeTarget",
            "Fetch.enable",
            "Fetch.continueRequest",
            "Fetch.failRequest",
            "Page.navigate",
            "Runtime.evaluate",
            "Runtime.runIfWaitingForDebugger",
            // Graceful shutdown added in round 6 (nit C).
            "Browser.close",
        ];
        assert_eq!(Cdp::ALLOWED_METHODS, expected);
    }

    #[test]
    fn each_typed_wrapper_builds_from_the_generated_param_struct() {
        // A compile-time proof that the typed param types S4 depends on
        // are reachable in `chromiumoxide_cdp` 0.9.1, and that their
        // generated `MethodType::method_id()` matches the transport's
        // allowlist.
        //
        // If chromiumoxide_cdp renames a Params type or changes its
        // IDENTIFIER string, this test fails with a clear message
        // instead of the transport silently refusing a valid command.
        use chromiumoxide_types::MethodType;
        let ids = [
            SetAutoAttachParams::method_id(),
            CreateTargetParams::method_id(),
            CloseTargetParams::method_id(),
            FetchEnableParams::method_id(),
            ContinueRequestParams::method_id(),
            FailRequestParams::method_id(),
            NavigateParams::method_id(),
            EvaluateParams::method_id(),
            RunIfWaitingForDebuggerParams::method_id(),
            BrowserCloseParams::method_id(),
        ];
        for id in &ids {
            let name: &str = id.as_ref();
            assert!(
                Cdp::ALLOWED_METHODS.contains(&name),
                "typed wrapper's generated method id `{name}` must appear \
                 in the transport allowlist"
            );
        }
        assert_eq!(
            ids.len(),
            Cdp::ALLOWED_METHODS.len(),
            "every allowlist entry must be backed by a typed wrapper"
        );
    }

    #[test]
    fn parsed_paused_event_has_no_headers_field_on_debug() {
        let params = serde_json::json!({
            "requestId": "r-1",
            "request": {"url": "https://x.example/p"},
            "resourceType": "Document"
        });
        let ev = pause::parse(Some("S".into()), &params).unwrap();
        let dbg = format!("{ev:?}");
        assert!(
            !dbg.contains("Cookie") && !dbg.contains("header"),
            "PausedEvent Debug leaked a header: {dbg}"
        );
    }
}

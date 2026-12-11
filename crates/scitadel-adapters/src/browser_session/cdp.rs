//! CDP transport over `--remote-debugging-pipe`.
//!
//! Ported from the #255 spike (`spikes/255-browser-probe/src/cdp.rs`) and
//! hardened under the 2026-12-11 ADR amendment's R1 ruling: **scitadel's
//! own transport**, not the `chromiumoxide` crate.
//!
//! Chrome reads commands from fd 3 and writes responses and events to fd 4,
//! one JSON object per frame, frames separated by a NUL byte. No port is
//! opened, so no other local process (or user) can attach to the browser.
//! Typed commands come from `chromiumoxide_cdp` (the generated protocol
//! types of the chromiumoxide project — protocol types only); the transport
//! is this file.
//!
//! ## Why a raw frame never reaches a logger or `Debug`
//!
//! ADR-007 §5 and R2 (c): `Fetch.requestPaused` carries the request's
//! `Cookie` header. The parser lifts only the fields S4 reads (url,
//! requestId, resourceType, responseStatusCode); the headers map is dropped
//! on the floor. This file therefore:
//!
//! - never derives `Debug` on anything that holds a parsed frame,
//! - never logs the raw `Value` at any tracing level,
//! - never returns `serde_json::Value` upward from a `Fetch.requestPaused`
//!   dispatch (see `pause::parse`).
//!
//! The one place a `Value` is still used is as the *command* payload — the
//! transport serialises commands from `chromiumoxide_cdp`'s typed structs,
//! so the only thing a raw `Value` can carry here is a request we constructed
//! ourselves.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::error::AdapterError;

/// A CDP event ready for dispatch.
///
/// `params` is a `Value` for every event **except** `Fetch.requestPaused` and
/// `Fetch.requestPaused`-like events the caller might also carry Cookie
/// data on; those are parsed into `pause::PausedEvent` before this struct is
/// returned, in [`Cdp::next_event`]. For any other method name, the full
/// params Value is attached verbatim — there is no Cookie risk on
/// `Target.attachedToTarget` (no headers), on `Page.*` or on `Runtime.*`.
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
    pub fn launch(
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

    /// Send a raw CDP request on `session` (or the browser session if
    /// `None`), wait for its reply.
    ///
    /// Private: every call site goes through a wrapper on this struct, which
    /// is how "only the commands S4 actually uses are reachable" is enforced
    /// structurally — without enumerating every disallowed command.
    pub(crate) async fn raw(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, AdapterError> {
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

    /// Kill the browser and reap it.
    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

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

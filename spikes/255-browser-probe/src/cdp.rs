//! Minimal CDP client over `--remote-debugging-pipe`.
//!
//! Chrome reads commands from fd 3 and writes responses and events to fd 4,
//! one JSON object per frame, frames separated by a NUL byte. No port is
//! opened, so no other local process (or user) can attach to the browser.
//! Typed commands come from `chromiumoxide_cdp` (the generated protocol
//! types of the chromiumoxide project); the transport is this file.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use chromiumoxide_types::Command as CdpCommand;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub session: Option<String>,
    pub params: Value,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

pub struct Cdp {
    writer: Mutex<std::fs::File>,
    pending: Pending,
    next: AtomicU64,
    /// Every byte the browser sent, kept only so the probe can scan for leaks.
    transcript: Arc<Mutex<Vec<u8>>>,
    child: Mutex<Child>,
}

/// A close-on-exec pipe. `pipe2` is Linux-only, so set the flag by hand
/// (the probe is single-threaded at launch, so there is no fork race).
fn cloexec_pipe() -> Result<(RawFd, RawFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid two-element buffer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    for fd in fds {
        // SAFETY: `fd` was just returned by pipe().
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok((fds[0], fds[1]))
}

impl Cdp {
    pub fn launch(
        chrome: &str,
        args: &[String],
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Event>)> {
        let (to_chrome_r, to_chrome_w) = cloexec_pipe()?;
        let (from_chrome_r, from_chrome_w) = cloexec_pipe()?;
        let mut cmd = Command::new(chrome);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe dup2 between fork and exec. dup2
        // clears FD_CLOEXEC on the new descriptors, so exactly 3 and 4 survive.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(to_chrome_r, 3) < 0 || libc::dup2(from_chrome_w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().with_context(|| format!("spawn {chrome}"))?;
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
        let transcript: Arc<Mutex<Vec<u8>>> = Arc::default();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        {
            let pending = pending.clone();
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = vec![0u8; 1 << 16];
                loop {
                    let n = match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    transcript.lock().unwrap().extend_from_slice(&chunk[..n]);
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(end) = buf.iter().position(|b| *b == 0) {
                        let frame: Vec<u8> = buf.drain(..=end).collect();
                        let Ok(v) = serde_json::from_slice::<Value>(&frame[..frame.len() - 1])
                        else {
                            continue;
                        };
                        if let Some(id) = v.get("id").and_then(Value::as_u64) {
                            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                                let r = match v.get("error") {
                                    Some(e) => Err(anyhow!("cdp error: {e}")),
                                    None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                                };
                                let _ = tx.send(r);
                            }
                        } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                            let _ = ev_tx.send(Event {
                                method: m.to_string(),
                                session: v
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                params: v.get("params").cloned().unwrap_or(Value::Null),
                            });
                        }
                    }
                }
            });
        }
        let cdp = Self {
            writer: Mutex::new(writer),
            pending,
            next: AtomicU64::new(1),
            transcript,
            child: Mutex::new(child),
        };
        Ok((Arc::new(cdp), ev_rx))
    }

    pub async fn raw(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(0);
        self.writer.lock().unwrap().write_all(&bytes)?;
        tokio::time::timeout(std::time::Duration::from_secs(60), rx).await??
    }

    /// Typed call through chromiumoxide_cdp's generated params.
    pub async fn call<C: CdpCommand>(&self, session: Option<&str>, cmd: C) -> Result<C::Response> {
        let method = cmd.identifier();
        let v = self
            .raw(session, &method, serde_json::to_value(&cmd)?)
            .await?;
        Ok(C::response_from_value(v)?)
    }

    pub fn leaked(&self, needle: &str) -> bool {
        let t = self.transcript.lock().unwrap();
        t.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    /// Method, stage and field of every frame that carried `needle`.
    pub fn leak_sites(&self, needle: &str) -> Vec<String> {
        let t = self.transcript.lock().unwrap();
        let mut out = Vec::new();
        for frame in t.split(|b| *b == 0) {
            if !frame.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                continue;
            }
            let v: Value = serde_json::from_slice(frame).unwrap_or(Value::Null);
            let m = v["method"].as_str().unwrap_or("<response>");
            let stage = if v["params"].get("responseStatusCode").is_some() {
                "Response"
            } else {
                "Request"
            };
            let mut fields = Vec::new();
            for (k, hv) in v["params"]["request"]["headers"]
                .as_object()
                .into_iter()
                .flatten()
            {
                if hv.to_string().contains(needle) {
                    fields.push(format!("request.headers.{k}"));
                }
            }
            for h in v["params"]["responseHeaders"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if h["value"].to_string().contains(needle) {
                    fields.push(format!(
                        "responseHeaders.{}",
                        h["name"].as_str().unwrap_or("?")
                    ));
                }
            }
            let url = v["params"]["request"]["url"].as_str().unwrap_or("");
            out.push(format!("{m} [{stage}] {url} via {fields:?}"));
        }
        out
    }

    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

//! ADR-007 §5 and #256 (S4): the browser-session tier-4 route — one-click
//! "save what I opened" in a dedicated Chrome profile launched by scitadel
//! over `--remote-debugging-pipe`.
//!
//! Off by default; behind the `browser-session` cargo feature. Nothing here
//! reaches an MCP verb, by rule and by construction: the only entry point is
//! `scitadel acquire browser` in the CLI (ADR-007 §6: "Agents may queue
//! works and read status and artefacts. They never ... trigger browser
//! fetching.").
//!
//! ## Shape
//!
//! - [`policy`] — pure-Rust allowlist (origin check, private-address deny,
//!   `--host-resolver-rules` string builder). No CDP code, so the unit tests
//!   here run without a browser.
//! - [`cdp`] — the CDP transport over `pipe()` fds 3/4 with NUL-framed JSON
//!   (R1 ruling on #255: scitadel's own transport, not the `chromiumoxide`
//!   crate's).
//! - [`session`] — the session type: launch, open a queued work in the
//!   human's tab, save full text + SI + tables + figure refs, run the
//!   post-fetch identity check, write artefacts.

pub mod cdp;
pub mod policy;
pub mod session;

pub use policy::{Allowlist, DenyReason, Verdict, host_resolver_rules};
pub use session::{
    BrowserSessionConfig, HumanSignal, HumanWaiter, OpenedWork, SaveReport,
    resolve_doi_handle_urls, save_opened,
};

#[cfg(feature = "browser-session-test-hooks")]
pub use session::{last_chrome_pid, last_denied_urls, set_handle_api_base_for_tests};

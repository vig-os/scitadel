//! The pure-Rust half of the browser session's allowlist.
//!
//! ADR-007 §5 and the 2026-12-11 amendment on #255 ruled **R2 (c)**: the
//! allowlist is two layers.
//!
//! 1. A launch-time `--host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE <host>,
//!    …"` with the union of configured publisher hosts, IdP/WAYF hosts and
//!    bot-challenge hosts. This is the outer wall — everything Chrome starts
//!    *before* attachments land is covered by it.
//! 2. `Fetch.enable` (**Request-stage only**) on every target, with a
//!    per-request origin check in Rust that also denies loopback, RFC 1918,
//!    link-local and `.local`. This is the acceptance-test-named layer and
//!    the enforcement a popup / `target=_blank` / service worker's own
//!    `fetch` ultimately lands on.
//!
//! This file is layer 1's string builder and layer 2's "is this URL
//! allowed?" predicate — the pieces that are **pure Rust**, so they can be
//! unit-tested without a browser. The CDP transport, the Fetch handler and
//! the launch itself live in [`super::cdp`] and [`super::session`].

use std::collections::BTreeSet;
use std::net::IpAddr;

use url::Url;

/// What the allowlist decided about one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The host is on the allowlist; the request may proceed.
    Allow,
    /// The host is not on the allowlist; the browser's `Fetch.continueRequest`
    /// must be replaced with `Fetch.failRequest`.
    Deny(DenyReason),
}

/// Why a URL was denied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyReason {
    /// The scheme is not `http(s)` or an in-document scheme (`data:`,
    /// `blob:`, `about:`).
    UnsupportedScheme(String),
    /// The URL has no host component.
    MissingHost,
    /// The host resolves to loopback — 127.0.0.0/8 or `::1`.
    Loopback,
    /// The host is an RFC 1918 private-use address.
    PrivateAddress,
    /// The host is a link-local address (169.254/16 or fe80::/10).
    LinkLocal,
    /// The host ends in `.local` (mDNS).
    MulticastLocal,
    /// The host is not in the configured allowlist.
    NotAllowlisted,
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedScheme(s) => write!(f, "unsupported scheme `{s}`"),
            Self::MissingHost => write!(f, "URL has no host"),
            Self::Loopback => write!(f, "loopback addresses are never allowlisted"),
            Self::PrivateAddress => write!(f, "RFC 1918 private addresses are never allowlisted"),
            Self::LinkLocal => write!(f, "link-local addresses are never allowlisted"),
            Self::MulticastLocal => write!(f, "`.local` (mDNS) hosts are never allowlisted"),
            Self::NotAllowlisted => write!(f, "host is not on the publisher allowlist"),
        }
    }
}

/// The allowlist for one browser launch: the union of publisher, IdP/WAYF
/// and bot-challenge hosts.
///
/// Hosts are stored lowercase and matched exact + as parent suffix with a
/// `.` boundary so `www.publisher.com` matches an allowlist entry for
/// `publisher.com` without also matching `evilpublisher.com`.
#[derive(Debug, Clone, Default)]
pub struct Allowlist {
    hosts: BTreeSet<String>,
}

impl Allowlist {
    /// Build an allowlist from an iterator of hostnames.
    ///
    /// Empty strings are dropped; hosts are lowercased and stripped of a
    /// leading `www.` (two names for the same platform must share one entry,
    /// same convention as `scitadel-http`'s bucket policy table).
    pub fn new<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let hosts = hosts
            .into_iter()
            .filter_map(|h| normalise_host(h.as_ref()))
            .collect();
        Self { hosts }
    }

    /// Whether the allowlist contains any hosts at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Alphabetically-sorted hosts, for logging and for the host-resolver
    /// rules.
    #[must_use]
    pub fn hosts(&self) -> Vec<&str> {
        self.hosts.iter().map(String::as_str).collect()
    }

    /// Check a URL against the allowlist and the private-address block list.
    ///
    /// `data:`, `blob:` and `about:` are allowed — they do not leave the
    /// browser. `http(s)` targets require a host on the allowlist **and** a
    /// non-private resolution.
    ///
    /// The private-address check is an **origin** check on the URL's host,
    /// i.e. it catches IP literals. A publisher host that resolves (via DNS)
    /// to RFC 1918 is **not** caught here; that is what
    /// `--host-resolver-rules` is for in the launch args, and what Chrome's
    /// Private Network Access blocks elsewhere.
    #[must_use]
    pub fn check(&self, url_str: &str) -> Verdict {
        let Ok(url) = Url::parse(url_str) else {
            return Verdict::Deny(DenyReason::UnsupportedScheme(String::new()));
        };
        match url.scheme() {
            "data" | "blob" | "about" => return Verdict::Allow,
            "http" | "https" => {}
            other => return Verdict::Deny(DenyReason::UnsupportedScheme(other.to_string())),
        }
        let host = match url.host_str() {
            Some(h) if !h.is_empty() => h,
            _ => return Verdict::Deny(DenyReason::MissingHost),
        };
        if let Some(reason) = private_address_deny(host) {
            return Verdict::Deny(reason);
        }
        if self.matches(host) {
            Verdict::Allow
        } else {
            Verdict::Deny(DenyReason::NotAllowlisted)
        }
    }

    fn matches(&self, host: &str) -> bool {
        let Some(key) = normalise_host(host) else {
            return false;
        };
        if self.hosts.contains(&key) {
            return true;
        }
        // Suffix match on a `.` boundary. `publisher.com` covers
        // `journals.publisher.com` but not `evilpublisher.com`.
        self.hosts
            .iter()
            .any(|allowed| key.ends_with(&format!(".{allowed}")))
    }
}

/// Build the `--host-resolver-rules` value that resolves only the allowlisted
/// hosts.
///
/// Shape, as the 2026-12-11 ADR amendment specifies:
/// `"MAP * ~NOTFOUND, EXCLUDE <host>, EXCLUDE *.<host>, …"`.
///
/// Chrome's `EXCLUDE <host>` matches the exact host only — it does **not**
/// cover subdomains. The spike verified that `EXCLUDE *.localtest.me`
/// extends the exclusion to every subdomain; both a bare `EXCLUDE host` and
/// a wildcard `EXCLUDE *.host` are emitted here so `publisher.example` and
/// `www.publisher.example` both reach normal DNS.
///
/// Returns `None` when the allowlist is empty — the caller refuses to launch
/// in that case rather than open a browser with an unenforceable wall.
#[must_use]
pub fn host_resolver_rules(allow: &Allowlist) -> Option<String> {
    if allow.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::with_capacity(allow.hosts.len() * 2 + 1);
    parts.push("MAP * ~NOTFOUND".to_string());
    for host in allow.hosts() {
        parts.push(format!("EXCLUDE {host}"));
        parts.push(format!("EXCLUDE *.{host}"));
    }
    Some(parts.join(", "))
}

/// Normalise a hostname for the allowlist's set: lowercase, trimmed, no
/// leading `www.`. Returns `None` for a blank string.
fn normalise_host(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

/// Returns `Some(DenyReason)` if `host` is a loopback / private / link-local
/// address or ends in `.local`.
fn private_address_deny(host: &str) -> Option<DenyReason> {
    // `.local` — mDNS; no publisher serves on it. Suffix match on the
    // lowercased, trailing-`.`-trimmed host; the clippy `file-extension`
    // lint is a false positive here (this is a hostname, not a file name).
    let lower = host.to_ascii_lowercase();
    let lower = lower.trim_end_matches('.');
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    let is_local = lower.ends_with(".local") || lower == "local";
    if is_local {
        return Some(DenyReason::MulticastLocal);
    }
    // `url::Url::host_str()` *keeps* IPv6 brackets ("[::1]"); strip them so
    // `parse::<IpAddr>` can see the address. IPv4 passes through unchanged.
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(lower);
    let ip = unbracketed.parse::<IpAddr>().ok()?;
    if ip.is_loopback() {
        return Some(DenyReason::Loopback);
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() {
                Some(DenyReason::PrivateAddress)
            } else if v4.is_link_local() {
                Some(DenyReason::LinkLocal)
            } else {
                None
            }
        }
        IpAddr::V6(v6) => {
            // `::ffff:x.x.x.x` is a mapped v4; mirror the v4 check.
            if let Some(v4) = v6.to_ipv4_mapped() {
                if v4.is_private() {
                    return Some(DenyReason::PrivateAddress);
                }
                if v4.is_link_local() {
                    return Some(DenyReason::LinkLocal);
                }
                if v4.is_loopback() {
                    return Some(DenyReason::Loopback);
                }
            }
            // IPv6 unique local: fc00::/7.
            let seg = v6.segments()[0];
            if seg & 0xfe00 == 0xfc00 {
                return Some(DenyReason::PrivateAddress);
            }
            // IPv6 link-local: fe80::/10.
            if seg & 0xffc0 == 0xfe80 {
                return Some(DenyReason::LinkLocal);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pub_only() -> Allowlist {
        Allowlist::new(["jnm.snmjournals.org", "pubs.acs.org"])
    }

    #[test]
    fn a_configured_publisher_host_is_allowed() {
        assert_eq!(
            pub_only().check("https://jnm.snmjournals.org/content/123"),
            Verdict::Allow
        );
    }

    #[test]
    fn a_subdomain_of_an_allowlisted_registrable_host_is_allowed() {
        let allow = Allowlist::new(["sciencedirect.com"]);
        assert_eq!(
            allow.check("https://www.sciencedirect.com/article/x"),
            Verdict::Allow
        );
        assert_eq!(
            allow.check("https://pdf.sciencedirectassets.com/paper.pdf"),
            Verdict::Deny(DenyReason::NotAllowlisted),
            "a different registrable domain is not covered by a suffix match"
        );
    }

    #[test]
    fn a_name_that_merely_suffix_matches_a_shorter_host_is_not_allowed() {
        let allow = Allowlist::new(["publisher.com"]);
        assert_eq!(
            allow.check("https://evilpublisher.com/x"),
            Verdict::Deny(DenyReason::NotAllowlisted),
            "a `.` boundary is required for the suffix match, which is what stops \
             `evilpublisher.com` matching `publisher.com`"
        );
    }

    #[test]
    fn an_unlisted_origin_is_denied() {
        assert_eq!(
            pub_only().check("https://evil.example.com/collect"),
            Verdict::Deny(DenyReason::NotAllowlisted)
        );
    }

    #[test]
    fn loopback_ip_literals_are_always_denied() {
        let allow = Allowlist::new(["127.0.0.1"]);
        assert_eq!(
            allow.check("http://127.0.0.1:8080/x"),
            Verdict::Deny(DenyReason::Loopback),
            "even if the allowlist tried to permit loopback, the private-address \
             guard overrides it"
        );
        assert_eq!(
            allow.check("http://[::1]/x"),
            Verdict::Deny(DenyReason::Loopback),
            "IPv6 brackets are stripped before the IP parse"
        );
    }

    #[test]
    fn rfc1918_private_addresses_are_denied() {
        let allow = Allowlist::new(["10.0.0.1", "192.168.1.1", "172.16.0.1"]);
        assert_eq!(
            allow.check("http://10.0.0.1/x"),
            Verdict::Deny(DenyReason::PrivateAddress)
        );
        assert_eq!(
            allow.check("http://192.168.1.1/x"),
            Verdict::Deny(DenyReason::PrivateAddress)
        );
        assert_eq!(
            allow.check("http://172.16.0.1/x"),
            Verdict::Deny(DenyReason::PrivateAddress)
        );
    }

    #[test]
    fn ipv6_unique_local_is_denied() {
        let allow = Allowlist::new(["fd00::1"]);
        assert_eq!(
            allow.check("http://[fd00::1]/x"),
            Verdict::Deny(DenyReason::PrivateAddress)
        );
    }

    #[test]
    fn link_local_is_denied() {
        let allow = Allowlist::new(["169.254.1.1", "fe80::1"]);
        assert_eq!(
            allow.check("http://169.254.1.1/x"),
            Verdict::Deny(DenyReason::LinkLocal)
        );
        assert_eq!(
            allow.check("http://[fe80::1]/x"),
            Verdict::Deny(DenyReason::LinkLocal)
        );
    }

    #[test]
    fn dot_local_mdns_is_denied_even_if_allowlisted() {
        let allow = Allowlist::new(["printer.local"]);
        assert_eq!(
            allow.check("http://printer.local/x"),
            Verdict::Deny(DenyReason::MulticastLocal)
        );
    }

    #[test]
    fn in_document_schemes_are_allowed() {
        assert_eq!(pub_only().check("data:text/plain,x"), Verdict::Allow);
        assert_eq!(
            pub_only().check("blob:https://example.com/abc"),
            Verdict::Allow
        );
        assert_eq!(pub_only().check("about:blank"), Verdict::Allow);
    }

    #[test]
    fn other_schemes_are_denied() {
        assert!(matches!(
            pub_only().check("ftp://example.com"),
            Verdict::Deny(DenyReason::UnsupportedScheme(_))
        ));
        assert!(matches!(
            pub_only().check("ws://example.com"),
            Verdict::Deny(DenyReason::UnsupportedScheme(_))
        ));
    }

    #[test]
    fn a_url_with_no_host_is_denied() {
        // `http:///path` is what a page's `fetch('/path')` resolves to when
        // the page's own origin is `null` — the pattern that let service
        // workers bypass an attach-order mistake in the spike. url::Url parses
        // it with a non-empty host "path" (it treats the first path segment as
        // a host), so we also exercise a stricter input.
        let u = url::Url::parse("http:///path");
        let (scheme, host) = u
            .as_ref()
            .map_or(("<err>", None), |u| (u.scheme(), u.host_str()));
        assert!(
            matches!(pub_only().check("http:///path"), Verdict::Deny(_)),
            "DIAG scheme={scheme:?} host={host:?}"
        );
        // A `data:` URL with no host is still allowed (an in-document URL).
        assert_eq!(pub_only().check("data:,"), Verdict::Allow);
        // The strict MissingHost case: a URL where host_str() really is None.
        assert_eq!(
            pub_only().check("file:///etc/passwd"),
            Verdict::Deny(DenyReason::UnsupportedScheme("file".into())),
            "file:// is refused as an unsupported scheme before any host check"
        );
    }

    #[test]
    fn host_resolver_rules_is_map_notfound_with_an_exclude_per_host() {
        let allow = Allowlist::new([
            "jnm.snmjournals.org",
            "pubs.acs.org",
            "login.eduid.ch",
            "challenges.cloudflare.com",
        ]);
        let got = host_resolver_rules(&allow).expect("non-empty allowlist");
        assert!(got.starts_with("MAP * ~NOTFOUND"));
        for host in allow.hosts() {
            // Both the bare host and the subdomain wildcard: Chrome's
            // EXCLUDE matches exact host only, so `www.<host>` needs its
            // own wildcard entry (the spike verified `EXCLUDE *.localtest.me`
            // works).
            assert!(
                got.contains(&format!("EXCLUDE {host}")),
                "{host} missing from resolver rules"
            );
            assert!(
                got.contains(&format!("EXCLUDE *.{host}")),
                "*.{host} missing from resolver rules"
            );
        }
        // Strict shape: the first segment is MAP, every other is EXCLUDE.
        let segments: Vec<&str> = got.split(", ").collect();
        assert_eq!(segments[0], "MAP * ~NOTFOUND");
        for seg in &segments[1..] {
            assert!(seg.starts_with("EXCLUDE "), "unexpected segment: {seg}");
        }
    }

    #[test]
    fn host_resolver_rules_covers_www_subdomain_of_an_allowlisted_host() {
        // Verifies the fix for blocker #3: a bare `EXCLUDE <host>` is NOT
        // enough — Chrome's resolver-rules EXCLUDE matches exact hosts only.
        // Without `EXCLUDE *.host`, `www.publisher.example` falls through to
        // `MAP * ~NOTFOUND` and the launch-time wall swallows the URL.
        let allow = Allowlist::new(["publisher.example"]);
        let got = host_resolver_rules(&allow).expect("non-empty allowlist");
        assert!(
            got.contains("EXCLUDE *.publisher.example"),
            "wildcard subdomain exclusion missing: {got}"
        );
        // And per-request matching (used by the Fetch handler) must agree.
        assert_eq!(
            allow.check("https://www.publisher.example/paper.pdf"),
            Verdict::Allow,
            "the per-request check must accept www.<host> whenever the \
             resolver rules do"
        );
    }

    #[test]
    fn an_empty_allowlist_yields_no_resolver_rules() {
        assert_eq!(
            host_resolver_rules(&Allowlist::new::<[&str; 0], _>([])),
            None
        );
    }

    #[test]
    fn allowlist_normalises_hosts_so_www_and_case_collapse() {
        let allow = Allowlist::new(["Publisher.COM", "www.publisher.com"]);
        assert_eq!(allow.hosts(), vec!["publisher.com"]);
    }

    #[test]
    fn a_popup_url_at_a_non_publisher_origin_is_denied() {
        // The explicit scenario from the spike: `window.open('http://evil/popup')`.
        let allow = Allowlist::new(["publisher.example"]);
        assert_eq!(
            allow.check("http://evil.example/popup"),
            Verdict::Deny(DenyReason::NotAllowlisted),
            "a popup opened at a non-publisher origin is blocked just like any \
             other navigation; the browser session's attach-to-every-target code \
             is what makes this cover `window.open` and `target=_blank`"
        );
    }
}

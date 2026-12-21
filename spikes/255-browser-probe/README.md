# #255 browser probe (spike, not shipped)

Throwaway evidence for the tier-4 spike
([#255](https://github.com/vig-os/scitadel/issues/255)); the findings live in
the 2026-12-11 amendment of
[ADR-007](../../docs/decisions/ADR-007-2026-09-30-literature-acquisition.md).
It is its own Cargo workspace, so the scitadel workspace, CI and the
publish order never see it.

What it is: a ~200-line CDP client over `--remote-debugging-pipe`
(`src/cdp.rs`) using the `chromiumoxide_cdp` protocol types, plus a policy
engine that installs `Fetch.enable` on every new target *before* the target
runs (`Target.setAutoAttach { waitForDebuggerOnStart: true, flatten: true }`).

## Modes

```sh
# Local fixture scenarios: allowlist, in-page fetch, PDF/SI capture,
# service worker, PDF viewer, which CDP frames carry the session cookie.
export CHROME=$(command -v chromium)
./run-local.sh            # headless
./run-local.sh --headed   # needs a display (or xvfb-run -a)
./run-local.sh --naive    # resume targets before Fetch.enable
./run-local.sh --compare  # the same escapes through chromiumoxide 0.9.1

# Allowlist by --host-resolver-rules instead of Fetch (no interception).
EVIL=http://evil.localtest.me:18302
EVIL_ORIGIN=$EVIL python3 fixtures.py 18301 18302 18303 hits.txt s3cret &
RULES='MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE 127.0.0.2'
PROFILE_DIR=$(mktemp -d) cargo run -q --bin probe -- \
  resolver "$CHROME" 18301 "$EVIL" hits.txt s3cret "$RULES"

# Real publisher pages, observe-only (no allowlist), one page load each.
# Each argument: '<page>|<extra in-page fetch url>|nav:<url to capture>'.
PROFILE_DIR=$(mktemp -d) [HEADED=1] cargo run -q --bin probe -- \
  real "$CHROME" 'https://doi.org/<doi>'
```

Keep the profile path short: Chrome aborts when
`<user-data-dir>/SingletonSocket` exceeds the 108-byte Unix socket limit,
and over a pipe that shows only as a timeout.

## The human run (SWITCH edu-ID SSO) — needs a display

The probe never touches a login form. A human logs in; the probe records
which hosts the flow *navigated* through (the allowlist candidates) and
whether PDF and SI can then be captured. The report holds hostnames,
statuses and sizes only — no cookies, no bodies.

```sh
cd spikes/255-browser-probe
cargo run -q --bin probe -- sso \
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
  /tmp/s255 \
  https://doi.org/10.1021/acscentsci.5c00904 \
  https://doi.org/10.1039/d3sc05387c \
  https://doi.org/10.1016/j.rechem.2023.100958 \
  https://doi.org/10.1080/14756366.2023.2167078 \
  https://doi.org/10.2967/jnumed.123.267034
```

Swap in paywalled DOIs your institution subscribes to for a real
entitlement test. For each URL: solve any "verify you are human" check,
use the publisher's institutional login → SWITCH edu-ID, wait until the
full text shows, press Enter. The report lands at `/tmp/s255.sso-report.md`.
Delete `/tmp/s255` afterwards: it holds your edu-ID session.

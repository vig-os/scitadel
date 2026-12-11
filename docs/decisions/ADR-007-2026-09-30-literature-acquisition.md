# ADR-007 — Literature acquisition (works, artefacts, route ladder, pacer, access boundary)

**Status**: Accepted. S4 and S7 are conditional on the browser spike (§6) and, for S7, on a library agreement.
**Date**: 2026-09-30
**Supersedes**: —
**Context**: #247 (spike), #230 (paywall access ladder), #234 (corpus acquisition)

## Context

scitadel downloads one file per paper today. `download_paper`
(`crates/scitadel-adapters/src/download.rs`) walks arXiv → OpenAlex →
Unpaywall → publisher HTML → URL, and records the outcome in three
columns on `papers` (`local_path`, `download_status`, `last_attempt_at`;
migration 007). Its first consumer, raid (a radiopharmaceutical dataset
project), needs more than that:

- full text, supplementary information (SI), tables and figures for each
  work in a curated corpus;
- provenance and licence for each file;
- a coverage report, and one grouped list of what still needs a human;
- a way past paywalls that doesn't get the institution's access
  suspended.

As of 2026-09-29, 212 of raid's 587 DOIs are paywalled and no SI is on
disk.

#230 and #234 are two halves of one system. This ADR fixes the parts
every later slice depends on, so each slice can ship independently
against a stable contract. It reflects:

- round 1: five independent reviews (data architecture, research-library
  licensing, security, Rust async, and the raid consumer);
- the maintainer's decisions where those reviews disagreed;
- round 2: a traceability audit and an S1-implementer review.

The reviews and decisions are recorded on #247.

## Decision

1. **Data model.** A work is the existing `papers` row. It owns many
   **artefacts**: one row per file, pointing at a content-addressed
   **blob**. The database is the source of truth, and
   `papers/<stem>/manifest.json` is a generated, read-only mirror.
2. **One status vocabulary.** `acquisition_state` (per work, wanted kind
   and locator) is the only store behind coverage, `action_list` and
   `auth_pending`.
3. **Resolve, then rank.** For each work, a metadata pass (which touches
   no publisher hosts) finds every candidate location. The ladder then
   chooses by **version and licence**, not by whichever route answered
   first.
4. **One paced client.** Every outbound request, redirect hops included,
   goes through `PacedClient` (crate `scitadel-http`). Each request takes
   a permit from a **persistent, per-publisher-platform** ledger in
   SQLite. Routes cannot get at a raw HTTP client.
5. **Access tiers.**
   - Open access first.
   - Tier 2 is **publisher-sanctioned TDM only** (API or platform, on the
     publisher's own terms).
   - There is **no generic institutional-IP tier**.
   - Tier 4 runs in a **dedicated browser profile launched by scitadel**.
     It ships as **one-click "save what I opened"**. Bulk draining is
     gated on a per-publisher `tdm_authorisation`.
6. **Agent boundary.** Agents may queue works and read status and
   artefacts. They never supply URLs, paths, browser options or pacing,
   and never trigger browser fetching.

## 1 · Data model (migration 013)

### Storage

The **library root** is the absolute parent directory of the DB file.
An in-memory DB has no root; it gets no blobs and skips file backfills.

- Blobs live at `<root>/blobs/<first 2 hex of sha256>/<sha256>.<ext>`.
- Downloads are staged in `<root>/blobs/.tmp/`, on the same filesystem so
  they can be renamed atomically into place.
- Every stored path is relative to the root. Today's absolute
  `local_path` values break as soon as a library moves.

Size caps apply before a file is persisted and can be tightened in
config:

| artefact | cap |
|---|---|
| full text | 100 MB |
| a single SI file | 250 MB |
| figure | 20 MB |

A file over its cap is recorded as an attempt with outcome
`too_large`, and no artefact is created.

**Time.** Pacer fields are Unix epoch milliseconds (`*_ms`, INTEGER).
Every other timestamp is RFC 3339 UTC TEXT. Waits are computed as
durations and slept with `tokio::time::Instant`, never by subtracting
wall-clock values in a loop.

### Schema

The SQL runs inside the transactional migration runner (#250). The file
backfill (§1 "Legacy data") runs **after** the commit, as an idempotent
step of `Database::migrate`, next to `backfill_bibtex_keys`. That keeps
the write lock short, well under other processes' `busy_timeout`.

```sql
CREATE TABLE blobs (
    sha256     TEXT PRIMARY KEY,
    bytes      INTEGER NOT NULL,
    mime       TEXT,
    rel_path   TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE artefacts (
    id               TEXT PRIMARY KEY,
    paper_id         TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL CHECK (kind IN
                       ('fulltext_pdf','fulltext_html','fulltext_xml','si','table','figure')),
    version          TEXT NOT NULL DEFAULT 'unknown'
                       CHECK (version IN ('vor','am','preprint','unknown')),
    locator          TEXT NOT NULL DEFAULT '',   -- '' for full text; SI/table/figure: stable source id or normalised label
    sha256           TEXT REFERENCES blobs(sha256),   -- NULL only for figure references without a file
    format           TEXT,                       -- pdf|html|jats|json|csv|xlsx|zip|png|…
    access_status    TEXT NOT NULL CHECK (access_status IN ('full_text','abstract','paywall','unknown')),
    derived_from     TEXT REFERENCES artefacts(id) ON DELETE CASCADE,
    route            TEXT NOT NULL,              -- RouteId | 'legacy' | 'import_flat' | 'manual' | 'manual_url'
    source_url       TEXT,
    label            TEXT,
    caption          TEXT,
    publisher        TEXT,
    license_url      TEXT,                       -- licence + provenance; derived artefacts copy these from derived_from
    license_content_version TEXT,                -- vor|am|tdm|stm-asf|unspecified (Crossref)
    license_start    TEXT,
    license_source   TEXT,                       -- crossref|openalex|unpaywall|europepmc|pmc|publisher
    access_basis     TEXT NOT NULL CHECK (access_basis IN
                       ('oa_license','tdm_licence','statutory_24d','subscription_read','ill','manual')),
    tdm_policy_ref   TEXT,
    auth_context     TEXT,                       -- 'none' | 'ip' | 'token:<fingerprint>' | 'session:<publisher>'
    retain_until     TEXT,
    imported_from    TEXT,                       -- original path for legacy / flat-layout imports
    retrieved_at     TEXT NOT NULL,
    missing_on_disk  INTEGER NOT NULL DEFAULT 0,
    UNIQUE (paper_id, kind, version, locator)
);
CREATE INDEX idx_artefacts_paper   ON artefacts(paper_id);
CREATE INDEX idx_artefacts_derived ON artefacts(derived_from);
CREATE INDEX idx_artefacts_sha     ON artefacts(sha256);

-- What we want and haven't got. There is no 'have' status: "have" is derived (see below).
CREATE TABLE acquisition_state (
    paper_id        TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN
                      ('fulltext','fulltext_pdf','fulltext_html','fulltext_xml','si','table','figure')),
    locator         TEXT NOT NULL DEFAULT '',
    wanted_version  TEXT NOT NULL DEFAULT 'vor' CHECK (wanted_version IN ('vor','am','preprint','any')),
    status          TEXT NOT NULL CHECK (status IN
                      ('pending','oa_fetchable','tdm_available','tdm_key_missing','needs_login',
                       'not_entitled','needs_authorisation','needs_ill','unavailable',
                       'identity_mismatch','wrong_version','rate_limited','error')),
    reason          TEXT,
    publisher       TEXT,
    hint_url        TEXT,
    drop_path       TEXT,
    next_attempt_at TEXT,
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (paper_id, kind, locator)
);

-- Audit trail: survives paper deletion (paper_id set to NULL).
CREATE TABLE acquisition_attempts (
    id          INTEGER PRIMARY KEY,
    paper_id    TEXT REFERENCES papers(id) ON DELETE SET NULL,
    kind        TEXT NOT NULL,
    locator     TEXT NOT NULL DEFAULT '',
    route       TEXT NOT NULL,
    bucket      TEXT,
    started_at  TEXT NOT NULL,
    outcome     TEXT NOT NULL,                  -- ok|http_error|login_redirect|too_large|bad_magic|identity_mismatch|denied|cancelled
    http_status INTEGER,
    detail      TEXT
);
CREATE INDEX idx_attempts_paper ON acquisition_attempts(paper_id);

CREATE TABLE acquisition_leases (
    paper_id       TEXT PRIMARY KEY REFERENCES papers(id) ON DELETE CASCADE,
    owner          TEXT NOT NULL,               -- pid + random nonce
    lease_until_ms INTEGER NOT NULL
);

CREATE TABLE paper_identity_checks (
    id              INTEGER PRIMARY KEY,
    paper_id        TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
    checked_at      TEXT NOT NULL,
    phase           TEXT NOT NULL CHECK (phase IN ('pre_fetch','post_fetch')),
    source          TEXT NOT NULL,              -- openalex|crossref|datacite|served_page
    expected_title  TEXT,
    resolved_title  TEXT,
    score           REAL,
    status          TEXT NOT NULL CHECK (status IN ('ok','mismatch','unverified','overridden')),
    override_reason TEXT,
    doi_corrected_from TEXT
);
CREATE INDEX idx_identity_paper ON paper_identity_checks(paper_id);

CREATE TABLE pacer_buckets (
    bucket           TEXT PRIMARY KEY,
    next_allowed_ms  INTEGER NOT NULL DEFAULT 0,
    backoff_until_ms INTEGER NOT NULL DEFAULT 0,
    backoff_reason   TEXT
);
CREATE TABLE pacer_grants (
    bucket         TEXT NOT NULL,
    tier           TEXT NOT NULL CHECK (tier IN ('meta','oa','tdm','session')),
    unit           TEXT NOT NULL CHECK (unit IN ('request','work')),
    granted_at_ms  INTEGER NOT NULL
);
CREATE INDEX idx_pacer_grants_bucket ON pacer_grants(bucket, granted_at_ms);
CREATE INDEX idx_pacer_grants_tier   ON pacer_grants(tier, unit, granted_at_ms);

CREATE TABLE tdm_authorisations (           -- no secrets here
    publisher           TEXT PRIMARY KEY,
    basis               TEXT NOT NULL CHECK (basis IN ('api_terms','library_agreement','platform_policy')),
    policy_ref          TEXT NOT NULL,
    allows_bulk_session INTEGER NOT NULL DEFAULT 0,
    max_works_per_day   INTEGER,              -- never raises a cap above the §4 defaults; can only tighten
    granted_by          TEXT NOT NULL,
    recorded_at         TEXT NOT NULL,
    expires_at          TEXT
);

ALTER TABLE papers ADD COLUMN pmcid TEXT;
ALTER TABLE papers ADD COLUMN osti_id TEXT;
CREATE UNIQUE INDEX idx_papers_pmcid ON papers(pmcid)   WHERE pmcid   IS NOT NULL;
CREATE UNIQUE INDEX idx_papers_osti  ON papers(osti_id) WHERE osti_id IS NOT NULL;
```

`pmcid` and `osti_id` join the `Paper` model and row mapping in S1.
Deduplicating on them lands with the routes that populate them (S3).

### "Have" (derived)

For a wanted kind of `fulltext`, the work *has* it when any
`fulltext_*` artefact exists with `access_status = 'full_text'`, and its
`version` satisfies `wanted_version`.

- `'any'` accepts every version.
- `'vor'` accepts `vor`. It also accepts `unknown`, but **only** on rows
  from `route IN ('legacy','import_flat')`, since those predate version
  tracking.
- A held version that doesn't satisfy the wanted one yields
  `wrong_version`.

For specific kinds (`si`, `table`, `figure`), the rule is the same with
the exact kind and locator.

### Artefact rules

- **Tables** are structured JSON (`format = 'json'`): caption, label,
  anchor, footnotes, and cells with `rowspan` / `colspan` / `th`. CSV is
  an export view, because CSV can't represent merged cells.
- **Figures** can be *references* (`sha256 IS NULL`, with `source_url`
  and `caption`). raid's digitisation queue needs the URL and caption
  without the image.
- **SI** only counts when its magic bytes match its declared format. The
  raid review found 7 of 27 "SI" files on disk were HTML landing pages.
- **Browser-tier HTML.** Rendered page HTML from the browser tier is
  **never stored** unless it *is* the full text (`kind = 'fulltext_html'`,
  with `access_status = 'full_text'` confirmed). Tables and figures
  extracted from it are stored as JSON and references.
- **Unreferenced blobs** are collected by `scitadel gc` (S2).

**Leases.** A work is claimed by the upsert below. No row returned means
another live process holds the lease. The holder renews while fetching.
Expired leases can be taken over, so a crashed process never blocks a
work for good.

```sql
INSERT INTO acquisition_leases (paper_id, owner, lease_until_ms) VALUES (?1, ?2, ?3)
ON CONFLICT(paper_id) DO UPDATE SET owner = excluded.owner, lease_until_ms = excluded.lease_until_ms
  WHERE acquisition_leases.lease_until_ms < ?4   -- ?4 = now_ms
RETURNING owner;
```

**The manifest mirror** is written only by the lease holder, after the
DB commit, via a temp file and a rename. It is never read as input.

**Manual drop-ins** are reconciled only by an explicit `scitadel scan`
or `scitadel attach <paper> <file> --kind …`, never as a side effect of
reading.

- Unknown files get `route = 'manual'`, `access_status = 'unknown'` and
  a post-fetch identity check.
- A file that has disappeared is flagged `missing_on_disk = 1`; the row
  stays.

### Legacy data

The backfill runs after the SQL migration, is idempotent (`INSERT OR
IGNORE` on the UNIQUE key), and **copies** files into `blobs/`. It never
moves them.

- `kind` is inferred from the file extension (`.pdf` →
  `fulltext_pdf`, `.html` → `fulltext_html`).
- Every legacy artefact gets `route = 'legacy'` and
  `access_basis = 'manual'`.
- The TUI has always collapsed Abstract / Paywall / Unknown into
  `paywall` (`app.rs` `persist_download_outcome`), so there is no real
  access status to preserve. The mapping is conservative:

| legacy state | result |
|---|---|
| `downloaded`, file exists | artefact `access_status = 'full_text'`, `version = 'unknown'` |
| `paywall`, file exists | artefact `access_status = 'unknown'`; state `fulltext` → `pending` |
| `paywall`, no file | state `fulltext` → `pending` |
| `failed` | state `fulltext` → `error`, `next_attempt_at` from `last_attempt_at` |
| recorded path no longer exists | no artefact; state `fulltext` → `pending` |

A **flat-layout importer**, `scitadel import-flat <dir>`, ingests files
written by consumers:

- raid's `<slug>.{pdf,html,tables.json,meta.json}` and `<slug>_SI_<name>`;
- `route = 'import_flat'`, with `imported_from` recorded, because a
  published datasheet cites those paths as provenance;
- `meta.json` figure URLs and captions become figure references;
- `tables.json` entries become table artefacts.

**Compatibility until S2 — retired by S2e.** S1 promised no behaviour
change, so it kept **dual-writing**:

- the legacy columns `local_path`, `download_status` and
  `last_attempt_at`;
- the `papers/<stem>.<ext>` copy, which the TUI state column,
  `find_cached_file` and `read_paper` read.

**S2e (shipped) removed both writes and moved every reader onto the
derivation above.** `find_cached_file` and `read_paper` resolve through
`artefacts` → `blobs`; the TUI's state column and its `O` keybind derive
their answers from `sqlite::coverage`, which is also what `coverage` and
`action_list` read — so there is one derivation and one answer. The
columns stay until the release after S2 so the backfill can still read an
existing library, and **nothing writes them any more**.

A dual write is a mirror with two writers, and it goes stale silently: a
re-fetch through a different route moves the artefact and leaves
`local_path` naming the previous file, with no error anywhere.

**What an existing library finds.** Every non-blank `local_path` whose
extension is in the `kind` vocabulary is recorded by the backfill, which
runs on every `migrate()`, so those files resolve through `artefacts`
with nothing to do. The cases the backfill deliberately does *not* record
— a whitespace-only path, an extension outside the vocabulary, and a file
sitting in `papers/<stem>.<ext>` that no column ever pointed at — are
reconciled by the explicit commands this ADR already names: `scitadel
scan` for a file found on disk, `scitadel attach <paper> <file> --kind …`
for a file a person placed. Neither is a side effect of reading, and a
recorded path whose file has since gone is kept with
`missing_on_disk = 1` so the state column can say so rather than reporting
a file that cannot be opened.

## 2 · Status vocabulary

These are the values of `acquisition_state.status`, enforced by the
schema's CHECK constraint.

| status | meaning | action_list group |
|---|---|---|
| `pending` | never tried | — (picked up by `acquire`) |
| `oa_fetchable` | an OA location is known, not yet fetched | — |
| `tdm_available` | a sanctioned TDM route exists and credentials are present | — |
| `tdm_key_missing` | a sanctioned TDM route exists, no credential | register a key |
| `needs_login` | tier 4 is possible, no live session | log in (scitadel browser) |
| `not_entitled` | authenticated, still 403 | ILL / library request |
| `needs_authorisation` | only bulk tier 4 could fetch it and no `tdm_authorisation` exists | open & save one-click, or ask the library |
| `needs_ill` | no route (includes works without a DOI) | ILL request with an exported citation |
| `unavailable` | the work has no such artefact (e.g. no SI) | — |
| `identity_mismatch` | the resolved or served title doesn't match the expected one | check DOI (both titles shown) |
| `wrong_version` | only a non-wanted version is held | fetch the wanted version |
| `rate_limited` | the bucket is in backoff or at its cap | — (retry at `next_attempt_at`) |
| `error` | transient failure | — (retry with backoff) |

`action_list` groups rows by **(action group, publisher)** and carries
`drop_path` and `hint_url`. Its counts sum exactly to the missing totals
in `coverage`.

## 3 · Routes and the ladder

**Crates and dependency direction** (no cycles):

- `scitadel-core`: domain types, the `Pacer` port, statuses.
- `scitadel-http`: `PacedClient`, the **only** crate allowed to name
  `reqwest::Client`. Depends on core.
- `scitadel-db`: the SQLite `Pacer`, artefacts and the ledger. Depends
  on core.
- `scitadel-adapters`: metadata and search adapters. Depends on core and
  http.
- `scitadel-acquire`: the `Route`s, the ladder, the importers and the
  blob store. Depends on core, http and adapters, and does **not**
  depend on `reqwest`.

**Enforcement.** A workspace `clippy.toml` sets
`disallowed-types = ["reqwest::Client", "reqwest::ClientBuilder"]` and
`disallowed-methods = ["reqwest::get"]`.

- `scitadel-http` allows these in `paced.rs`.
- Existing adapters that still build their own client (PubMed, INSPIRE,
  EPO, Lens, etc.) get a per-file `#[allow(clippy::disallowed_types)]`
  carrying a `TODO(#247-S3)`.
- The download chain moves onto `PacedClient` in S1. The metadata
  adapters that acquisition calls (OpenAlex, Crossref, DataCite,
  Unpaywall, Europe PMC) move in S3. Search-only adapters move in a
  later slice, filed when S3 lands.

**Publishing.** `scitadel-http` and `scitadel-acquire` join the
workspace's shared version and the crates.io publish order
(`publish-crates.yml`):

1. core
2. **http**
3. db
4. adapters
5. **acquire**
6. scoring
7. export
8. mcp
9. tui
10. cli

```rust
pub struct Work {                     // read-only view over papers + identity
    pub paper_id: String,
    pub doi: Option<String>, pub pmcid: Option<String>, pub osti_id: Option<String>,
    pub arxiv_id: Option<String>, pub openalex_id: Option<String>,
    pub title: String, pub year: Option<i32>,
}
pub struct RouteCtx {
    pub client: PacedClient,          // the only way to issue requests
    pub blobs: BlobStore,             // temp → verify sha256 + magic + size → persist
    pub cancel: CancellationToken,
}
#[async_trait]
pub trait Route: Send + Sync {
    fn id(&self) -> RouteId;
    fn tier(&self) -> Tier;                            // Oa | Tdm | Session
    fn likely_buckets(&self, w: &Work) -> Vec<Bucket>; // --dry-run coverage only; never a gate
    fn applies(&self, w: &Work, want: &KindSet) -> bool;
    async fn fetch(&self, cx: &RouteCtx, w: &Work, want: &KindSet) -> RouteOutcome;
}
pub struct RouteOutcome {
    pub got: Vec<NewArtefact>,
    pub status: BTreeMap<Kind, AcqStatus>,   // the ladder asserts got ∪ status covers `want`
}
pub type Ladder = Vec<Arc<dyn Route>>;
```

`#[async_trait]` is used because the ladder is a trait-object `Vec`, and
`SourceAdapter` already works this way. Routes must be cancel-safe:
write to the temp file and persist only after verification.

**Resolve, then rank.** One metadata pass per work, touching no
publisher hosts, gathers:

- OpenAlex (all `locations[]`);
- Unpaywall;
- Crossref (`license[]`, `link[intended-application=text-mining]`,
  relations);
- DataCite;
- Europe PMC (`isOpenAccess`, `inEPMC`).

Candidates are ranked **OA VoR > AM > preprint**, then by licence
strength. *(The `AM` rung's domain is narrowed by the 2026-10-09
amendment below: it does not apply to a work that is itself a preprint.)* Crossref `license[]` counts as OA only when it is an
allow-listed Creative Commons URL that is in force today (considering
`content-version`, `start` and `delay-in-days`). ACS's own policy URLs
(`10.15223/policy-*`) don't count.

**Fetch order** within the ranked candidates:

1. **Europe PMC:** `fullTextXML` (JATS) and `supplementaryFiles`, only
   for OA records or author manuscripts. Author manuscripts get
   `version = am` and `license_url = NULL`. `inEPMC = Y` alone means free
   to read, not a reuse licence.
2. **The PMC OA dataset** (`pmc-oa-opendata` S3, anonymous HTTPS). The
   `oa.fcgi` service was retired on 2026-08-25. Take the licence and
   `is_manuscript` from the per-version JSON. Don't assume the package
   contains SI until its README confirms it.
3. **OA repository locations** from OpenAlex and Unpaywall, arXiv for
   preprints, and **DOE OSTI** for national-lab reports.
4. **SI discovery:**
   - DataCite `IsSupplementTo`, which covers Taylor & Francis supplements
     on Figshare, plus Zenodo and Dryad;
   - a cheap Crossref `is-supplemented-by` check, which is ≈0 for ACS
     and RSC;
   - SI hosted by the publisher (ACS, RSC) is fetched through the
     **publisher's** bucket.
5. **Tier 2 (sanctioned TDM):**
   - **Elsevier:** the Article Retrieval and Object APIs, for full text
     and `mmc` SI. API key, plus `insttoken` off campus. Non-commercial
     use.
   - **Wiley:** TDM token.
   - **Springer Nature:** platform download at ≤ 1 req/s. The Springer
     API key alone only unlocks the OA API.
   - **ACS, RSC, T&F, SNMMI:** no self-serve API; they need a
     library-negotiated `tdm_authorisation`.
   - **ScienceDirect is never scraped.**
6. **Landing-page HTML**, for OA works only, after TDM, and never for
   ScienceDirect.
7. **Tier 4** (§5).
8. Otherwise the work lands in `needs_ill`, `needs_authorisation` or
   `not_entitled`, with a `drop_path`.

**Identity** is checked twice, and a mismatch blocks filing anything
under that DOI.

- **Pre-fetch**, in S2 for every route: the expected title against the
  resolved one (OpenAlex → Crossref → DataCite), fuzzy-matched with
  year ±1 and the first author as tie-breakers.
- **Post-fetch**, in S2 for HTTP routes and S4 for the browser: the
  served page or PDF title against OpenAlex. This catches redirects to
  the wrong paper.

`doi_corrected_from` is recorded whenever a DOI is fixed.

**`ok` means corroborated, not merely unrefuted.** A title match alone is
not enough to record `ok`: it needs positive corroboration from a year
within ±1 or a first-author surname. Without either, the result is
`unverified` — never `ok`. The two corroborators are deliberately
asymmetric: a first author is a property of the *work*, so it contradicts
even at an exact title match, whereas a year is a property of a *version*,
so a 2021 preprint published in 2024 is one work and a year never overturns
a title that matches outright.

**A consequence worth stating: a PDF post-fetch check can only be
`unverified` or `mismatch`.** A PDF carries no year and no author to
corroborate its `/Title`, so it never fabricates an `ok`. It still does its
job — a redirect to another work's PDF carries another `/Title` and lands
below the floor.

**`unverified` does not block; `mismatch` does.** A mismatch is positive
evidence that the bytes are another work, which is the failure this
section exists to prevent. An unverified check is no evidence at all, and
it is a property of the *data* rather than of the fetch — a PDF with no
`/Title` would return `unverified` forever, so blocking on it would mean no
machine run could ever acquire it. The check row is written either way,
with both titles.

**Overrides are write-once, and they return the gap to `pending`.** A human
ruling outranks the machine permanently, so `write_identity_check` refuses
to touch a row whose status is `overridden` and does not record its own
score beside it — a row whose status and timestamps disagree about who last
touched it turns "newest row's status wins" into "newest row wins, whatever
else it says". `phase_is_settled` then skips the phase entirely, so an
overridden work is not blocked either; that is also why an override puts its
want back to `pending`, since a settled work has nothing for `acquire` to
pick up. Machine paths cannot write `overridden` at all: `override_identity`
is its only writer, and it requires a reason.

**Override rows carry `source = 'human'`.** The other four spellings
(`openalex`, `crossref`, `datacite`, `served_page`) all name a machine, and
reusing one would make a person's ruling look like OpenAlex had said so.
This is the one addition to the vocabulary in §1, and it is this
implementation's, not the table's.

## 4 · Pacer

```rust
// scitadel-core::ports
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)] pub struct Bucket(pub String);
pub enum PaceTier { Meta, Oa, Tdm, Session }
pub enum Cost { Request, Work }
pub struct Permit { pub bucket: Bucket, pub tier: PaceTier, pub not_before: std::time::Instant }
pub enum PaceDenied { DailyCap, Backoff { until_ms: i64 }, LedgerBusy, WaitTooLong { until_ms: i64 } }
#[async_trait]
pub trait Pacer: Send + Sync {
    async fn acquire(&self, b: &Bucket, tier: PaceTier, cost: Cost) -> Result<Permit, PaceDenied>;
}
// scitadel-http
pub struct PacedClient { /* private reqwest::Client (redirect = Policy::none()), Arc<dyn Pacer>, BucketPolicy */ }
impl PacedClient {
    pub async fn get(&self, url: Url, tier: PaceTier, headers: SafeHeaders) -> Result<PacedResponse, FetchError>;
}
```

**Redirects.** `PacedClient` follows redirects itself and takes **one
`Request` permit per hop**, keyed to that hop's bucket. A redirect to a
known login page becomes `FetchError::LoginRedirect`, which records
`needs_login` and puts the bucket into backoff.

**Buckets are publisher platforms, not hosts.** A policy table maps
hosts to buckets. For example, `sciencedirect.com`,
`pdf.sciencedirectassets.com`, `ars.els-cdn.com`,
`linkinghub.elsevier.com` and `api.elsevier.com` are all `elsevier`. A
host that isn't in the table gets a bucket named after its registrable
domain, with the "unknown host" defaults below.

**Work grants.** One `Work` grant is taken per work per bucket, on the
first hop into that bucket for that work. Every hop also takes a
`Request` grant.

**The ledger.** The SQLite implementation lives in `scitadel-db`.

1. `spawn_blocking`, then `BEGIN IMMEDIATE`.
2. Prune grants older than 24 h.
3. If the bucket is in backoff, or its rolling 24 h window (per tier and
   unit, plus the cross-publisher session total) is at the cap, return
   `Denied`.
4. Otherwise reserve a slot at `max(now, next_allowed_ms)`, insert the
   grant, advance `next_allowed_ms`, and `COMMIT`.
5. **Sleep outside the transaction** until `not_before`.

Rules around the ledger:

- A permit counts when it is **granted**, not when the fetch succeeds.
- `SQLITE_BUSY` means **no permit**: fail closed.
- An in-process `Semaphore(1)` per bucket keeps concurrency at 1.
- The batch scheduler round-robins across buckets, so a work waiting on
  Elsevier never holds up arXiv.
- Waits up to **10 s** block. Longer waits return `WaitTooLong`, which
  becomes `rate_limited` with `next_attempt_at`.

**Defaults.** These are policy choices, not publisher-published limits.
Config can make any of them stricter; there is no setting that loosens
them, and a `tdm_authorisation` can only tighten a cap, never raise it.

| bucket class | min interval | cap (rolling 24 h) |
|---|---|---|
| metadata APIs (OpenAlex, Crossref, DataCite, Europe PMC, Unpaywall) | the API's documented limit, entered in the policy table (no extra floor) | the API's documented limit |
| OA repositories and arXiv | 3 s per request | 1,000 requests |
| publisher hosts, non-TDM (OA landing HTML, publisher-hosted SI) | 10 s per request | 300 requests / 100 works |
| Springer platform (TDM) | 1 s per request | per `tdm_authorisation` |
| other tier-2 APIs | per the publisher's API terms | per the publisher's API terms |
| tier 4 (browser session) | ≥ 30 s + jitter per work | ≤ 50 works per publisher, ≤ 150 works total |
| unknown host | 5 s per request | 500 requests |

Caps are **per user**. Institutional suspension happens per publisher
and affects the whole institution, and scitadel cannot see other users.
This limitation is documented, not hidden.

## 5 · Credentials and the browser session

**TDM credentials** (tier 2) use the existing credential store (#213).
The #248 fix, which stops the macOS backend putting secrets on the
command line, lands first.

- **In memory:** values are wrapped in a `Secret` newtype, with a
  redacting `Debug`/`Display`, zeroize-on-drop and no `Serialize`.
- **Scope:** a key is attached **only** to requests in its own
  publisher's bucket, and those requests don't follow redirects to other
  buckets.
- **Output:** every surface shows fingerprints only.
- **Canary test:** a secret planted in each backend must never appear
  in:
  - MCP responses, CLI output or the TUI render buffer;
  - TRACE-level logs, the manifest or the SQLite file;
  - any error path.

**Tier 4 (browser session).** It is off by default, behind the
`browser-session` cargo feature, and written in Rust with
`chromiumoxide`.

- **Dedicated profile.** scitadel launches its own Chrome with
  `--user-data-dir=$XDG_DATA_HOME/scitadel/browser-profile`, and the user
  does their SSO there once. There is no option to attach to an everyday
  profile.
- **Endpoint.** `--remote-debugging-pipe`. If a port is unavoidable, it
  binds `127.0.0.1` only, and config loading rejects any non-loopback CDP
  URL. The endpoint can only be set in human-edited config: never through
  an environment variable or an MCP parameter.
- **Origin allowlist per publisher**, enforced in Rust:
  - `Fetch.enable` interception covers every navigation, redirect and
    subresource-initiated navigation;
  - DOIs are pre-resolved through the doi.org Handle API, and fetching is
    refused unless the target is allowlisted;
  - loopback, RFC 1918, link-local and `.local` addresses are denied;
  - URLs scraped from the page (`citation_pdf_url`, SI links) pass the
    same check.
- **Cookies stay in the browser.** Bodies are fetched from inside the
  page (`fetch` with `credentials: 'include'` via `Runtime.evaluate`), or
  captured with `Fetch.getResponseBody`. `Network.getCookies` and
  `getAllCookies` are linted out.
- **One-click mode** (S4) ships first. The human opens a queued work
  (from the S2 queue) in the scitadel browser. scitadel then saves from
  *that* page:
  - full text;
  - SI;
  - tables as JSON, via the HTML table extractor, which S4 introduces and
    S5 reuses;
  - figure references.

  It then runs the post-fetch identity check and closes its own tab. One
  human action per work, and the pacer still applies.
- **Bulk drain** (S7) is gated:
  - only for publishers with a `tdm_authorisation` where
    `allows_bulk_session = 1`;
  - started by a human from the TUI or CLI, **never through MCP**;
  - a per-publisher authenticated probe detects login;
  - a session expiring mid-drain pauses only that publisher;
  - the tier-4 pacing defaults apply.

**Agent surface (MCP).**

- `acquire_queue_add(paper_ids)` accepts only works whose DOI passed the
  pre-fetch identity check. There are no URLs, paths, output directories,
  publisher overrides or browser options. #249 removes the existing
  `download_paper.output_dir` in the same spirit.
- Read-only verbs: `acquire_status`, `coverage`, `action_list` and
  `auth_status` (fingerprints only).
- `read_paper` returns full text wrapped in an explicit
  **untrusted-content envelope**, with scripts and styles stripped.
  Fetched content may carry prompt injection.

## 6 · Slices

Three independent bugs are prerequisites: **#250** (transactional
migrations), **#248** (keychain secret on the command line) and **#249**
(MCP `output_dir`).

| # | slice | depends on | acceptance |
|---|---|---|---|
| S1 | Model + pacer + importers | #250 | migration 013 plus the backfill (idempotent: a second run changes nothing); `scitadel-http` with `PacedClient` and the SQLite ledger; the clippy lint is on for the workspace; a two-process test shows the cap isn't exceeded; a wiremock redirect test (A→302→B) shows two permits; `download_paper` runs on `Route` + `PacedClient` with the same outputs as today (dual-write); `import-flat` imports a fixture of raid's layout losslessly (tables, figure refs, `imported_from`) |
| S2 | `acquire` / `coverage` / `action_list` / queue | S1 | CLI + MCP, idempotent, `--resume` and `--dry-run`; pre- and post-fetch identity checks for HTTP routes; OSTI route; `scan` / `attach`; manifest mirror; `gc`; TUI and `read_paper` move onto artefacts and legacy writes stop; `action_list` counts equal the `coverage` missing totals; raid's acquisition fields in its `p1`/`p3` NDJSON queues import via `acquire --from works.ndjson` (curation statuses stay raid's) |
| S3 | OA routes | S1 | resolve-then-rank; Europe PMC JATS + SI; PMC OA dataset; OpenAlex locations; Crossref licence parsing; JATS tables → JSON (`table-wrap` count equals table artefacts); acquisition metadata adapters on `PacedClient` |
| S4 | Tier 4, one-click | S2, #248, #249, browser spike | dedicated profile, pipe, allowlist, in-page fetch; save full text / SI / tables (JSON) / figure refs from the opened page; post-fetch identity check; the allowlist blocks a non-publisher redirect in a test |
| S5 | SI + HTML tables at scale | S3, S4 | DataCite `IsSupplementTo`; publisher-hosted SI through publisher buckets with magic-byte checks; HTML tables → JSON for OA landing pages (reusing S4's extractor); pacing covers SI (tested) |
| S6 | Tier 2 TDM | S1, #248 | Elsevier / Wiley / Springer platform per §3; `tdm_authorisations`; TDM-permitted IP access only; canary non-leakage test passes |
| S7 | Tier 4 bulk drain + TUI queue | S4, S6, a library agreement | gated drain; per-publisher probes; expiry pauses one publisher only; TUI queue view with OSC 8 login links; caps enforced and visible |

**Order for raid's first priority**, an acquisition campaign:
S1 → S2 → (S3 ∥ S4) → S5 → S6 → S7.

- S2 alone gives raid an inventory, coverage and a grouped action list.
- raid retires `fulltext.py` after S1 + S2 + S3 + S6.
- raid retires `browser_cdp.py` after S4 + S5, and its bulk mode after
  S7.
- raid's `citation_lib.py` / `lint_dois.py` are out of scope: they are a
  repo-wide claim linter, not acquisition.

**Empirical spike before S4:**

- Does `chromiumoxide`'s `Fetch`-domain body capture work with Chrome's
  PDF viewer and with service workers?
- Does SWITCH edu-ID / Shibboleth SSO work in a fresh profile, and which
  IdP hosts does the allowlist then need?

## Alternatives considered

- **Manifest JSON as the source of truth.** Rejected: two writable
  stores drift, and updates across processes need the DB's locking
  anyway.
- **Per-kind state with a stored `have`.** Rejected: it duplicates the
  artefacts and drifts, and it can't represent several SI files or VoR
  and AM side by side.
- **Pacing per registrable host / UTC-day counters / `governor`.**
  Rejected:
  - a publisher platform spans several hosts;
  - a day counter allows twice the cap around midnight;
  - an in-memory limiter can't enforce caps across processes and
    restarts.
- **A paced client inside the routes crate.** Rejected: the metadata
  adapters need it too, which would create a dependency cycle.
  `scitadel-http` sits below both.
- **First-win-per-kind with arXiv first.** Rejected: it stores preprints
  when an OA version of record exists.
- **A generic institutional-IP tier.** Rejected: scripted downloads from
  an institution's IP range are exactly the "systematic downloading"
  licences forbid, and they are traced back to the institution.
- **Attaching to the user's everyday browser (raid's current approach).**
  Rejected: a confused deputy that holds bank and mail sessions, where
  page-derived URLs can drive logged-in requests anywhere.
- **Keeping raid's Playwright fetcher as a sidecar.** Rejected:
  - a second policy engine and a second place to configure the CDP
    endpoint;
  - a Python/Node supply chain with full control of the browser;
  - Playwright's request context most likely copies cookies into the
    driver (not verified; #247).
- **Unrestricted bulk tier-4 draining.** Rejected on the licensing
  review's reading:
  - Swiss URG Art. 24d requires lawful access, and appears to have no
    clause that overrides contracts. This was from memory, not verified
    against Fedlex.
  - EU DSM Art. 3 doesn't cover a Swiss institution.

  Licence terms therefore decide, and bulk draining needs a recorded
  per-publisher authorisation.
- **Tables as CSV.** Rejected: loses merged cells. CSV is an export view.

## Consequences

- Migration 013 plus a post-commit backfill. Legacy columns are
  dual-written until S2 and dropped a release later.
- **Two new published crates**, `scitadel-http` and `scitadel-acquire`,
  added to the publish order. New dependencies: `tokio-util`
  (cancellation) and `chromiumoxide` (feature-gated).
- A workspace clippy lint on raw `reqwest` usage. Existing adapters are
  exempted per file until S3 or later.
- Every outbound HTTP call in acquisition is paced, including metadata
  lookups. Search and `resolve_doi` wait on their bucket once they move
  onto `PacedClient`.
- `read_paper` output changes shape: it gains an untrusted-content
  envelope (S2).
- The library is consulted before S7. S1–S6 don't depend on it.

## Amendment — 2026-10-09 — the untrusted-content envelope (#287)

An ADR is a dated record, so this is added to rather than rewritten.
#287 found §5's one-line requirement —

> `read_paper` returns full text wrapped in an explicit
> **untrusted-content envelope**, with scripts and styles stripped.
> Fetched content may carry prompt injection.

— had never been built. Nothing had even reached the strings a
document uses to name *itself*: a PDF's `/Title` and a served page's
`citation_title` were parsed, stored in `papers.title`, and rendered
raw into a terminal and into an agent's context. This amendment
records what the original text asked for, what now exists, and what is
deliberately still missing.

### What the type is, and where it applies

#290 landed `scitadel-core::untrusted::UntrustedText`, which carries a
`Provenance::{Ours, PublisherSupplied}` beside the string and
neutralises on render — escape sequences stripped, control and
invisible formatting characters removed, whitespace collapsed, length
capped at 200 characters. `Display` is the neutralised form, so a
caller that reaches a terminal or a tool return by accident is the one
that had to name `as_str()` out loud.

#287 moved the *read* path onto it. `Paper.title` and every entry of
`Paper.authors` are now an `UntrustedText`, so `read_paper`, the TUI's
reader, its state and column renderers, and the CLI's `show` /
`resolve-doi` all render through `rendered()`. `read_paper` also names
the provenance in its return (`title_provenance`), which is what makes
"is this ours or the publisher's?" answerable at the call site rather
than guessable. The write side was already on the type from #290.

A stored `papers.title` is labelled `Ours`, because the column is
scitadel's record of the work — it was written from a metadata feed, a
BibTeX import, or a human edit, and nothing writes a document's own
title over it. The document's own claim is
`paper_identity_checks.resolved_title`, which `resolved_title_text()`
labels `PublisherSupplied`; the two sit side by side in `scan`,
`attach` and `override-identity`, which is what makes ADR-007 §2's
"both titles shown" an actionable line rather than a decorative one.
Neither label is a licence to render unescaped: `Ours` renders through
`rendered()` too, because a feed can carry a hostile string.

### What was built since

- **The full-text envelope.** `UntrustedBody` is the separate type the
  first version of this amendment called for. It shares `strip` — the
  escape, control-character and invisible-formatting removal — and
  *nothing else* with `UntrustedText`. It does **not** collapse
  whitespace and does **not** cap length, because both of those are
  presentation decisions and a body is a document: collapsing whitespace
  destroys paragraph structure, and a 200-character cap truncates a
  document to nothing.

  `UntrustedText`'s 200-character cap and whitespace collapsing were
  never wrong; they are correct for a title, a label and a caption, and
  they are why one type could not serve both purposes. `UntrustedText`'s
  semantics are unchanged.

- **Prompt-injection framing, as prose.** The scoring prompt now states
  that the quoted text is fetched from the publication and is not
  instructions. That is the honest minimum: the body carries provenance,
  and the model is told whose words it is reading. No schema change was
  needed or made.

- **Two uncapped render paths were fixed in #307.** The TUI reader
  rendered the whole `full_text` into one `Paragraph` with no scroll
  offset, and MCP `build_annotated_paper` returned the whole body with
  no `max_chars` to honour — larger than `read_paper`'s 20k default.
  Neither was a security fault: the envelope sends an uncapped body to
  a terminal *neutralised*. `build_annotated_paper` now takes
  `max_chars` / `offset` with the same 20_000 default as `read_paper`,
  returns `truncated` + `total_chars` + `next_offset` for continuation,
  and surfaces annotations whose anchor falls outside the returned
  window so no human comment is silently dropped during paging. The
  reader has `j`/`k`/arrows/`d`/`u`/page-keys/`g`/`G` scroll; `J`/`K`
  highlight hops auto-scroll onto the chosen match so it is reachable
  below the fold.

- **`CandidatePaper.r#abstract` is still a `String`.** It is the
  pre-dedup transport in `scitadel-adapters`, not a `Paper` field, so
  the envelope stops at the model boundary where #303 stopped it. Making
  the write side strongly typed end to end is the natural follow-up.

### What is not done, and why

- **Scripts and styles stripped.** Nothing strips markup from the
  returned full text. `html_to_text` drops tags on the HTML path, and
  the PDF path has no script content to strip, but the ADR's clause as
  written is not implemented.
- **Scripts and styles stripped.** Nothing strips markup from the
  returned full text. `html_to_text` drops tags on the HTML path, and
  the PDF path has no script content to strip, but the ADR's clause as
  written is not implemented.
- **Prompt-injection framing.** The return does not yet tell the agent
  in prose that the following text is fetched content it should not
  obey. The provenance field names the *title's* origin; the body has
  no equivalent marker.
- **`full_text` and `r#abstract` are still plain `String`.** Same
  reason as the first bullet. Every render path that shows a publisher
  *title* is now closed; every render path that shows publisher *body
  text* is not, and is unblocked by the body neutraliser above.

### Status of the original requirement

§5's envelope is **implemented for titles, authors and bodies** — that
is, for every field the product actually renders. It is tested against
real `/Title`, `citation_title` and multi-paragraph abstract payloads
on the TUI render path, the MCP return path, the scoring prompt and the
database round trip.

**Style stripping is not implemented**, for the reason above.

The verification worth recording: with `UntrustedBody`'s neutralisation
disabled, **19 tests across six crates fail** — `scitadel-core`,
`scitadel-adapters`, `scitadel-mcp`, `scitadel-tui`,
`scitadel-scoring` and a doc test. With it enabled, all pass. That is
what makes "the envelope is implemented" a checked claim rather than a
sentence in a document.


---

## Amendment — 2026-10-09: the `AM` rung does not apply to a preprint work

*#260. The ranking rule above is left standing; this records the one case where
applying it literally produces the worse document, and the reason.*

**What changed.** The author-manuscript rung applies only to a work whose
version of record is **not** open access. A work that is itself a preprint has
no version of record to prefer over, so a repository's author-manuscript copy of
it is a copy *of a preprint* — the same document the preprint server serves — and
it now ranks as `preprint` rather than `am`.

**Why.** The rule exists to say: *for a published article, prefer the accepted
manuscript over a preprint of the same work.* That reasoning needs something to
prefer. It does not transfer to a bioRxiv posting, where bioRxiv **is** the
publication and a second copy held by an index is a duplicate, not an upgrade.

Concretely: Europe PMC's `epmcAuthMan` on a PPR record means "we hold the
author's version of this preprint", which is not the same claim as `epmcAuthMan`
on a MEDLINE record. The words are identical and the sentence they complete is
different.

**Where the decision is made.** At the point a repository's flag becomes a
`Version`, not in the comparator. `Rank` is unchanged, and the 128-cell ordering
test still pins `version > licence > fetch step`. What changed is the *data* on
one class of candidates.

**Cost, stated.** A work that is misreported as a preprint by a registry now
loses its author-manuscript placement. The gate is the work-level signal, so it
is only as good as the registry's type field — and a registry that calls a
journal article a preprint would downgrade real AMs. No such record was found;
the Crossref `posted-content`/`subtype: preprint` and OpenAlex `type: preprint`
spellings agree on every probe in `oa_live.rs`.

**Not decided here.** Whether a preprint-server copy should outrank an index's
copy of the same preprint. The two now *tie* on version and licence, so the fetch
order decides, and Europe PMC is step 1. That is consistent with the fetch order
and is left to it.

## Amendment — 2026-12-11 — the browser spike (#255)

*Accepted 2026-12-11: the maintainer ruled R1 (own pipe transport) and
R2 (c) (both layers), recorded on #255. Q3 (SWITCH edu-ID) waits on a human
run of the probe's `sso` mode. The facts below are measured. Evidence and a
re-runnable probe: `spikes/255-browser-probe/`. Chromium 154.0.8037.97,
headless and headed (Xvfb), from vm-dev, 2026-12-11.*

### What was asked, and the answers

**Can `chromiumoxide` drive scitadel's Chrome over
`--remote-debugging-pipe`?** No. `chromiumoxide` 0.9.1 (latest) speaks
WebSocket only: `Connection` holds a `WebSocketStream`, and `launch` adds
`--remote-debugging-port` and parses the `ws://` URL from stderr. A loopback
port is reachable by every local process and user for as long as the
browser runs, which on a shared host is every other agent. The one fork
with a pipe (`crawlberg-chromiumoxide` 0.10.0) is a single-vendor fork of a
crate that would hold full control of the browser.

**Can it enforce the allowlist?** Not as shipped, pipe or no pipe. Its
handler resumes every auto-attached child target at once
(`RunIfWaitingForDebugger` on `attachedToTarget`) and detaches from service
workers, so a popup, a `target=_blank` link and a service worker's own
`fetch` run before any `Fetch.enable` can be installed. Measured with its
own `enable_request_intercept` and a blocking handler: `window.open`,
`target=_blank` and the service worker's request reached the non-publisher
origin (`run-local.sh --compare`).

**What works.** A ~200-line transport of our own over the pipe (fd 3/4,
NUL-framed JSON) using the generated types of `chromiumoxide_cdp` (same
project, protocol types only). Browser-level
`Target.setAutoAttach { waitForDebuggerOnStart: true, flatten: true }`, then
on every `attachedToTarget`: `Fetch.enable` → nested `setAutoAttach` →
`Runtime.runIfWaitingForDebugger`. Against a cookie-gated fixture publisher,
headless and headed:

| escape route | result |
|---|---|
| 302 to another origin, JS `location`, meta refresh, iframe, img | blocked |
| `window.open`, `target=_blank` click, `sendBeacon`, `fetch` | blocked |
| dedicated worker `fetch` (no `Fetch` domain on the worker; the parent page intercepts) | blocked |
| service worker's own `fetch` (its target gets `Fetch.enable` before it runs) | blocked |
| same, but targets resumed *before* `Fetch.enable` (`--naive`) | popup and `_blank` **escape** |

So the allowlist depends on the attach order, not just on `Fetch.enable`;
#256's redirect test must also cover popups, `_blank` and service workers.

**#255 Q1 — `Fetch.getResponseBody` with the PDF viewer and service
workers.** A navigated PDF is captured whole at the Response stage, headed
(Chrome's viewer) and headless, including behind a cross-origin redirect
(2 MiB, sha256 equal). A navigation *answered by a service worker* is
invisible to the page session's interception; in-page `fetch` through the
same worker works.

**#255 Q2 — in-page `fetch(url, {credentials: 'include'})`.** Same-origin
works and is fast: 2 MiB in 0.2 s, 8 MiB in 1.6 s, as base64 in one
`Runtime.evaluate` result. It also works from a tab that is showing the PDF
in the viewer (the document is the PDF's own origin). Cross-origin without
CORS fails (`TypeError: Failed to fetch`). That is the
`sciencedirect.com` → `pdf.sciencedirectassets.com` shape, so Elsevier's
PDF must be captured from the navigated tab, not fetched from the article.
Real publishers, one open-access page load each:

| publisher | headless | headed (Xvfb, no human) |
|---|---|---|
| SNMMI (`jnm.snmjournals.org`) | page OK; in-page fetch of `citation_pdf_url` → 200, `%PDF`, 51 KB | — |
| T&F | Cloudflare "Just a moment…" | article passes; PDF and SI URLs → 403 challenge, by fetch *and* navigation |
| ACS, RSC, Elsevier | Cloudflare challenge | Cloudflare challenge (interactive) |

Bot walls are the normal case and they gate the PDF and SI paths
separately from the article page. A human solving the challenge in the
window is part of the "one human action". Every captured body therefore
needs a magic-byte check, and an HTML challenge page must come back as
"finish the check in the window", never filed as an artefact.

**#255 Q3 — SWITCH edu-ID in a fresh pipe-launched profile.** Not
answered: it needs a human in a visible browser, and vm-dev has none. The
probe's `sso` mode is the protocol (README). The page loads above already
show that bot-challenge hosts (`challenges.cloudflare.com`) must be on the
navigation allowlist, or the human cannot pass the wall at all.

### The finding that touches §5's wording

**`Fetch.requestPaused` carries the `Cookie` request header.** Every
intercepted request to a host with a session puts that session's cookie on
the pipe (26 frames in one run, all `request.headers.Cookie`). scitadel
never *asks* for cookies (`Network.getCookies`, `Storage.getCookies` and
`Network.getAllCookies` stay unused and linted out), but with `Fetch`
interception the values do transit scitadel's memory. §5's "cookies stay in
the browser" holds for storage and output, not for the pipe.

**An alternative that keeps them off the pipe.** Chrome's launch-time
`--host-resolver-rules="MAP * ~NOTFOUND, EXCLUDE <host>, …"` blocked every
escape route above (including IP literals, which the rules also match)
while in-page fetch kept working; the control run without the rules let
all of them through. Nothing is intercepted, so no cookie crosses the
pipe. The costs: the list is fixed per browser launch (the union of all
configured publishers, their IdP/WAYF and challenge hosts), it is per host
and not per origin, and it must not be combined with a proxy, where name
resolution moves to the proxy. Neither mechanism stops a DNS-rebinding
publisher host from resolving into RFC 1918; Chrome's Private Network
Access is the only guard there.

### Rulings (decided 2026-12-11)

- **R1 — transport. Decided: own pipe transport.** As proposed: our own pipe transport over
  `chromiumoxide_cdp` types, in place of the `chromiumoxide` crate. "Written
  in Rust with `chromiumoxide`" then means its protocol types, not its
  browser handler. `get_cookies` is linted out by disallowing the cookie
  commands' parameter types workspace-wide.
- **R2 — allowlist mechanism.**
  (a) as written: `Fetch.enable` on every target, attached in the order
  above. Cookie headers transit the pipe, are dropped at parse (the typed
  event has no header field) and are never stored, logged or returned.
  (b) `--host-resolver-rules` as the enforcing layer, with no `Fetch`
  interception at all, and capture by in-page `fetch` only (cross-origin
  PDFs from the tab that shows them). Cookies never cross the pipe.
  (c) both: resolver rules as the outer wall, plus `Fetch` for per-work
  narrowing and for Response-stage capture.
  **Decided: (c)**, without Response-stage capture. The resolver wall covers
  everything Chrome starts before an attach can land, and `Fetch` stays the
  enforcement the acceptance test names. Because cookie headers transit the
  pipe for intercepted requests, the parser must keep no header field and
  nothing may log a raw frame.

### Smaller things S4 must handle

- Over a pipe, a Chrome that dies at startup (an over-long profile path:
  `SingletonSocket` hits the 108-byte Unix limit) only times out. S4 must
  watch the child and report its stderr.
- `--enable-automation` is not passed, so the human does not see the
  "controlled by automated software" bar. Nothing else about the browser
  is altered: no stealth patches, no user-agent changes.
- Large SI (≫ 10 MiB) should be read in chunks through a `ReadableStream`
  reader, not as one base64 string.

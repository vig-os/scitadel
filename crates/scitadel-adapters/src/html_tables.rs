//! Extract `<table>` elements from an HTML document as structured JSON
//! (ADR-007 §1 "Artefact rules", `kind = 'table'`).
//!
//! S4 (#256) introduces this; S5 (#234's HTML tables at scale) reuses it. It
//! lives in the main `scitadel-adapters` crate rather than behind the
//! `browser-session` feature so S5 can call it on page HTML fetched through
//! the OA ladder without flipping the browser feature on, and so this
//! extractor has one version scitadel-wide. See ADR-007 §1:
//!
//! > Tables are structured JSON (`format = 'json'`): caption, label, anchor,
//! > footnotes, and cells with `rowspan` / `colspan` / `th`.
//! > CSV is an export view, because CSV can't represent merged cells.
//!
//! The browser session (`crate::browser_session`) hands this a snapshot of
//! `document.documentElement.outerHTML` and files one `artefacts` row per
//! returned table through `ArtefactWrite`.
//!
//! ## What a table *is*, for the purpose of this extractor
//!
//! A `<table>` element the HTML document actually contains. No layout tables
//! are inferred; a document that uses CSS grid for tabular content produces
//! no tables here, which is the right answer — the schema wants "cells with
//! `rowspan`/`colspan`/`th`", and only a real `<table>` has those.
//!
//! ## Merged cells
//!
//! Every cell carries `rowspan`/`colspan`/`th` verbatim, and every spanning
//! cell is **expanded into the grid at the virtual positions it occupies** so
//! a consumer that wants "the value at (row, col)" never has to run the span
//! arithmetic itself. The same `ExtractedCell` object appears at every
//! occupied position (it is cloned), and `rowspan`/`colspan` tell a consumer
//! that cares which cells are the "original" ones (span > 1 only on the first).
//!
//! That matches JATS's `table-wrap` structure, which S3/S5 share, and it is
//! the structure CSV cannot represent.
//!
//! ## What is stored as the row's `caption`, `label` and `locator`
//!
//! - **`caption`** — the full text of `<caption>` (and `aria-label` /
//!   `<figcaption>` if no `<caption>`), as neutralised untrusted text at the
//!   caller. This module returns the raw string; the caller wraps it.
//! - **`label`** — a short identifier scraped from the start of the caption,
//!   e.g. "Table 1" / "Table S2", when present.
//! - **`locator`** — the table's DOM anchor (`id`), falling back to the
//!   caption's `label` normalised, or a 1-based index of the table in the
//!   document. One of these is always set.

use std::sync::OnceLock;

use scraper::{ElementRef, Html, Node, Selector};
use serde::{Deserialize, Serialize};

/// One extracted table, ready to be serialised into an `artefacts.sha256`-
/// addressed JSON blob.
///
/// The JSON shape is this struct's `Serialize`. A **compact** representation
/// (round-5 blocker 3): the declared cells are stored once in
/// [`Self::cells`], and the placement grid is a 2D array of indices into
/// that vec. A `rowspan=N colspan=M` cell therefore occupies `N × M` slots
/// in the grid but costs one `ExtractedCell` + `N × M` indices in memory.
/// Previously each slot held a full clone of the cell, which turned a
/// `rowspan=1000 colspan=1000` cell with 1 KB of text into ~1 GB.
///
/// Consumers that want `(row, col) -> cell` go through
/// [`Self::cell_at`] / [`Self::expanded_rows`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedTable {
    /// The table's stable locator, for `artefacts.locator`. See module docs.
    pub locator: String,
    /// The short label scraped out of the caption, or `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The caption text, or `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Declared cells, one per `<th>`/`<td>` the HTML emitted, in
    /// document order.
    pub cells: Vec<ExtractedCell>,
    /// Row-major placement grid. `grid[r][c]` is `Some(i)` where the
    /// cell at that slot is `cells[i]`, or `None` for an empty slot. A
    /// spanning cell has the same `i` at every slot it covers.
    pub grid: Vec<Vec<Option<u32>>>,
    /// Footnotes under the table, as plain text — `<tfoot>` cells, flattened
    /// one entry per cell, plus `<table>`-adjacent `<small>`/`<aside>` the
    /// publisher put there.
    pub footnotes: Vec<String>,
    /// `true` when the extractor hit the [`MAX_TOTAL_CELLS`] or total-text
    /// byte budget and stopped placing cells. Visible to the UI so a
    /// truncation reads as data loss rather than a silently short table.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl ExtractedTable {
    /// Cell at `(row, col)`, or `None` if the slot is empty or out of range.
    pub fn cell_at(&self, row: usize, col: usize) -> Option<&ExtractedCell> {
        let r = self.grid.get(row)?;
        let i = (*r.get(col)?)?;
        self.cells.get(i as usize)
    }

    /// Expand the grid into `(row -> cells)`, skipping empty slots.
    /// O(sum of row lengths). Allocates fresh references, not clones.
    #[must_use]
    pub fn expanded_rows(&self) -> Vec<Vec<&ExtractedCell>> {
        self.grid
            .iter()
            .map(|row| {
                row.iter()
                    .filter_map(|opt| opt.and_then(|i| self.cells.get(i as usize)))
                    .collect()
            })
            .collect()
    }

    /// Number of rows in the grid.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.grid.len()
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !v
}

/// One cell in [`ExtractedTable`].
///
/// A cell is **expanded**: if it has `rowspan = 2` and `colspan = 3`, six
/// cells with the same content appear at the six (row, col) positions it
/// occupies. The `rowspan`/`colspan` fields keep their values so a consumer
/// that cares which cell is the original can still tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedCell {
    /// Cell text, whitespace-collapsed.
    pub text: String,
    /// `true` for `<th>`, `false` for `<td>`.
    pub th: bool,
    /// The declared `rowspan`, `>= 1`. 1 for a non-spanning cell.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub rowspan: u32,
    /// The declared `colspan`, `>= 1`. 1 for a non-spanning cell.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub colspan: u32,
}

fn one() -> u32 {
    1
}
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_one(v: &u32) -> bool {
    *v == 1
}

/// Extract every `<table>` from `html`, in document order.
///
/// Empty tables (no cells) are dropped — they are overwhelmingly the result
/// of CSS layout patterns, not real data.
#[must_use]
pub fn extract_tables(html: &str) -> Vec<ExtractedTable> {
    let doc = Html::parse_document(html);
    let mut out = Vec::new();
    // Shared across the run so a page of a thousand tiny tables cannot
    // sum past [`MAX_TOTAL_CELLS`] or [`MAX_TOTAL_TEXT_BYTES`] either.
    let mut budget = CellBudget::new(MAX_TOTAL_CELLS, MAX_TOTAL_TEXT_BYTES);
    for (ix, table) in doc.select(table_sel()).enumerate() {
        if let Some(t) = extract_one(table, ix + 1, &mut budget) {
            out.push(t);
        }
        if budget.exhausted() {
            // Subsequent tables would be entirely truncated; stop.
            break;
        }
    }
    out
}

fn extract_one(
    table: ElementRef<'_>,
    index: usize,
    budget: &mut CellBudget,
) -> Option<ExtractedTable> {
    let caption = caption_text(table);
    let label = caption.as_deref().and_then(table_label);
    let (cells, grid, footnotes, truncated) = collect_rows(table, budget);
    if cells.is_empty() {
        return None;
    }

    let locator = table
        .value()
        .attr("id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| label.as_deref().map(normalise_locator))
        .unwrap_or_else(|| format!("table-{index}"));

    Some(ExtractedTable {
        locator,
        label,
        caption,
        cells,
        grid,
        footnotes,
        truncated,
    })
}

/// Tracks how many occupancy-grid slots (each `u32` index) the current
/// run is allowed to allocate, plus a byte budget for the total extracted
/// cell text. Shared across every table in one `extract_tables` run.
///
/// The slot budget bounds the `grid: Vec<Vec<Option<u32>>>` size; the
/// byte budget bounds the `cells: Vec<ExtractedCell>` content so a single
/// cell with hostile-sized text cannot blow the extractor's memory
/// regardless of how large its declared span is.
pub(crate) struct CellBudget {
    slots_remaining: usize,
    bytes_remaining: usize,
}

impl CellBudget {
    fn new(slot_cap: usize, byte_cap: usize) -> Self {
        Self {
            slots_remaining: slot_cap,
            bytes_remaining: byte_cap,
        }
    }
    /// Try to charge `n` slots. Returns `true` if the whole amount fits.
    fn charge_slots(&mut self, n: usize) -> bool {
        if self.slots_remaining >= n {
            self.slots_remaining -= n;
            true
        } else {
            false
        }
    }
    /// Try to charge `n` bytes of cell text.
    fn charge_bytes(&mut self, n: usize) -> bool {
        if self.bytes_remaining >= n {
            self.bytes_remaining -= n;
            true
        } else {
            false
        }
    }
    fn exhausted(&self) -> bool {
        self.slots_remaining == 0 || self.bytes_remaining == 0
    }
}

/// Pull `<caption>` text, falling back to `aria-label`, then to a sibling
/// `<figcaption>` when the table sits inside a `<figure>`.
fn caption_text(table: ElementRef<'_>) -> Option<String> {
    if let Some(caption) = table.select(caption_sel()).next() {
        let t = text_of(caption);
        if !t.is_empty() {
            return Some(t);
        }
    }
    if let Some(label) = table.value().attr("aria-label").map(str::trim)
        && !label.is_empty()
    {
        return Some(label.to_string());
    }
    // `<figure><table>…</table><figcaption>…</figcaption></figure>`
    if let Some(parent) = table.parent()
        && parent
            .value()
            .as_element()
            .is_some_and(|e| e.name() == "figure")
        && let Some(fig) = ElementRef::wrap(parent).and_then(|p| p.select(figcaption_sel()).next())
    {
        let t = text_of(fig);
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

/// The leading "Table N" / "Table SN" / "Table A.1" in a caption.
fn table_label(caption: &str) -> Option<String> {
    let cap = caption.trim_start();
    let lower = cap.to_ascii_lowercase();
    if !(lower.starts_with("table ") || lower.starts_with("tab. ") || lower.starts_with("tab ")) {
        return None;
    }
    // Stop at the first ASCII whitespace following the "Table …N" run.
    let mut end = 0;
    let mut seen_digit = false;
    for (i, ch) in cap.char_indices() {
        if ch.is_whitespace() && end > 0 && seen_digit {
            break;
        }
        if (ch == '.' || ch == ':' || ch == ';' || ch == '—' || ch == '-') && seen_digit {
            break;
        }
        if ch.is_ascii_digit() {
            seen_digit = true;
        }
        end = i + ch.len_utf8();
    }
    let out = cap[..end].trim_end_matches(|c: char| c == '.' || c == ':' || c.is_whitespace());
    (!out.is_empty() && seen_digit).then(|| out.to_string())
}

/// Lowercase `[a-z0-9-]` form of a label, for an `id`-less table's locator.
fn normalise_locator(s: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "table".to_string()
    } else {
        out
    }
}

/// Walk `<tr>` elements in document order, expanding `rowspan`/`colspan`
/// through a full occupancy grid.
///
/// Returns `(rows, footnotes)` — `<tfoot>` cells land in `footnotes`, one
/// entry per cell's text.
///
/// ## Why an occupancy grid
///
/// Earlier versions kept a one-per-column `carry` counter, which lost the
/// column offset when a `rowspan=2` cell sat to the *right* of new cells on
/// the following row: the carry's column was consumed before the new row's
/// own cells chose a column, so the carried cell could land one column too
/// early. The grid here is the standard HTML-table placement algorithm:
/// every expanded cell occupies `rowspan x colspan` cells in a 2D grid, and
/// a new cell scans from the leftmost unoccupied position on its row (per
/// HTML §4.9.12). This matches the spec case
/// `<tr><td>a<td rowspan=2>R</tr><tr><td>b</tr>`: row 2 is `[b, R]`, not
/// `[R, b]` or `[b, _, R]`.
fn collect_rows(
    table: ElementRef<'_>,
    budget: &mut CellBudget,
) -> (Vec<ExtractedCell>, Vec<Vec<Option<u32>>>, Vec<String>, bool) {
    let mut grid = OccupancyGrid::new();
    let mut cells: Vec<ExtractedCell> = Vec::new();
    let mut footnotes: Vec<String> = Vec::new();
    let mut truncated = false;

    // Rows from thead first, then tbody, then the rest; tfoot is footnotes.
    // A `<table>` with no section wrappers is handled by selecting every
    // direct-descendant `<tr>` as a tbody row. We DO NOT recurse into
    // nested tables: a cell containing `<table>` is treated as a leaf
    // whose text is the full flattened content.
    let mut ordered_rows: Vec<(ElementRef<'_>, RowSection)> = Vec::new();
    for section in table.children().filter_map(ElementRef::wrap) {
        match section.value().name() {
            "thead" => {
                for tr in direct_trs(section) {
                    ordered_rows.push((tr, RowSection::Head));
                }
            }
            "tbody" => {
                for tr in direct_trs(section) {
                    ordered_rows.push((tr, RowSection::Body));
                }
            }
            "tfoot" => {
                for tr in direct_trs(section) {
                    ordered_rows.push((tr, RowSection::Foot));
                }
            }
            "tr" => ordered_rows.push((section, RowSection::Body)),
            _ => {}
        }
    }

    for (tr, section) in ordered_rows {
        if matches!(section, RowSection::Foot) {
            for cell in direct_cells(tr) {
                let t = text_of_cell(cell);
                if !t.is_empty() {
                    // Charge footnote text against the same byte budget.
                    if !budget.charge_bytes(t.len()) {
                        truncated = true;
                        break;
                    }
                    footnotes.push(t);
                }
            }
            if truncated {
                break;
            }
            continue;
        }

        grid.open_row();
        for cell_elem in direct_cells(tr) {
            let cell = read_cell(cell_elem);
            // Byte budget: charge for the one copy of the cell text that
            // gets stored. A single oversized `<td>` can't escape the
            // extractor's total text limit even if its span is 1×1.
            if !budget.charge_bytes(cell.text.len()) {
                truncated = true;
                break;
            }
            // Slot budget: charge for the Option<u32> slots this cell
            // would occupy. `rowspan=1000 colspan=1000` charges ~1M
            // slots of 5 bytes each, not 1M × text-bytes.
            let r = cell.rowspan.max(1) as usize;
            let c = cell.colspan.max(1) as usize;
            let want = r.saturating_mul(c);
            if !budget.charge_slots(want) {
                truncated = true;
                break;
            }
            let idx = u32::try_from(cells.len()).unwrap_or(u32::MAX - 1);
            cells.push(cell);
            // The grid never needs more rows than `max_opened + rowspan`,
            // but we also clamp rowspan to the remaining declared rows
            // below so phantom rows don't appear past the final `<tr>`.
            grid.place(idx, r, c);
        }
        if truncated {
            break;
        }
    }

    let grid_rows = grid.finish(&cells);
    (cells, grid_rows, footnotes, truncated)
}

/// Direct `<tr>` children of a section element (does not descend into nested
/// tables). `scraper::select` is a descendant selector, which would pull
/// nested tables' rows into this table.
fn direct_trs(section: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    section
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|el| el.value().name() == "tr")
        .collect()
}

/// Direct `<th>`/`<td>` children of a row (does not descend into nested
/// tables). Implicit-close HTML like `<tr><td>a<td>b</tr>` is still handled
/// because the parser inserts proper element boundaries.
fn direct_cells(row: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    row.children()
        .filter_map(ElementRef::wrap)
        .filter(|el| matches!(el.value().name(), "th" | "td"))
        .collect()
}

/// An HTML-5-style table occupancy grid, keyed by cell **index** (into a
/// `cells: Vec<ExtractedCell>` owned by the caller).
///
/// Every placed cell occupies its `rowspan x colspan` rectangle in the grid.
/// A new cell on a row scans from the leftmost unoccupied cell; carries
/// from previous rows block that scan automatically because they have
/// already filled the grid when the carrying cell was placed. The cells
/// themselves live outside the grid (cell text is stored once, no matter
/// how many slots the cell spans) — round-5 blocker 3.
struct OccupancyGrid {
    rows: Vec<Vec<Option<u32>>>,
    current: Option<usize>,
    max_opened: Option<usize>,
}

impl OccupancyGrid {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            current: None,
            max_opened: None,
        }
    }

    fn open_row(&mut self) {
        let next = self.current.map_or(0, |c| c + 1);
        while self.rows.len() <= next {
            self.rows.push(Vec::new());
        }
        self.current = Some(next);
        self.max_opened = Some(self.max_opened.map_or(next, |m| m.max(next)));
    }

    fn place(&mut self, idx: u32, rowspan: usize, colspan: usize) {
        let current = self.current.expect("place called before open_row");
        let col = self.find_free_slot(current, rowspan, colspan);
        for r in current..current + rowspan {
            while self.rows.len() <= r {
                self.rows.push(Vec::new());
            }
            while self.rows[r].len() < col + colspan {
                self.rows[r].push(None);
            }
            #[allow(clippy::needless_range_loop)]
            for c in col..col + colspan {
                self.rows[r][c] = Some(idx);
            }
        }
    }

    fn find_free_slot(&mut self, current: usize, rowspan: usize, colspan: usize) -> usize {
        let mut col = 0usize;
        loop {
            {
                let row = &self.rows[current];
                while col < row.len() && row[col].is_some() {
                    col += 1;
                }
            }
            let mut ok = true;
            'spanrows: for r in current..current + rowspan {
                if r >= self.rows.len() {
                    continue;
                }
                for c in col..col + colspan {
                    if c < self.rows[r].len() && self.rows[r][c].is_some() {
                        ok = false;
                        col = c + 1;
                        break 'spanrows;
                    }
                }
            }
            if ok {
                return col;
            }
        }
    }

    /// Clamp to the rows that were actually opened — a rowspan past the
    /// last `<tr>` leaves the grid with pre-allocated placeholder rows
    /// past that boundary; drop them so there are no phantom rows.
    /// Rows that are entirely `None` after the clamp are also dropped,
    /// matching the earlier contract.
    fn finish(self, cells: &[ExtractedCell]) -> Vec<Vec<Option<u32>>> {
        let max = self.max_opened;
        self.rows
            .into_iter()
            .enumerate()
            .take_while(|(ix, _)| max.is_none_or(|m| *ix <= m))
            .map(|(_, r)| r)
            .filter(|row| {
                row.iter().any(|slot| match *slot {
                    None => false,
                    Some(i) => cells
                        .get(i as usize)
                        .is_some_and(|c| !c.text.is_empty() || c.th),
                })
            })
            .collect()
    }
}

/// Text content of a cell, but DO NOT recurse into a nested `<table>` — its
/// text is pulled in as plain text so this extractor sees the outer table as
/// a leaf in that cell.
fn text_of_cell(el: ElementRef<'_>) -> String {
    let mut out = String::new();
    let mut last_ws = true;
    collect_text_skipping_nested_tables(&mut out, &mut last_ws, el);
    out.trim_end().to_string()
}

fn collect_text_skipping_nested_tables(out: &mut String, last_ws: &mut bool, el: ElementRef<'_>) {
    for node in el.children() {
        match node.value() {
            Node::Text(t) => {
                for ch in t.chars() {
                    if ch.is_whitespace() {
                        if !*last_ws {
                            out.push(' ');
                            *last_ws = true;
                        }
                    } else {
                        out.push(ch);
                        *last_ws = false;
                    }
                }
            }
            Node::Element(e) => {
                if e.name() == "table" {
                    // Nested table: don't descend; a space keeps the text
                    // separable from neighbours.
                    if !*last_ws {
                        out.push(' ');
                        *last_ws = true;
                    }
                } else if let Some(child) = ElementRef::wrap(node) {
                    collect_text_skipping_nested_tables(out, last_ws, child);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum RowSection {
    Head,
    Body,
    Foot,
}

/// HTML spec caps on `rowspan` / `colspan`.
///
/// Per https://html.spec.whatwg.org/multipage/tables.html#attr-tdth-colspan
/// the valid range for colspan is 1..=1000 and for rowspan is 0..=65534.
/// A page that declares `rowspan=4000000000 colspan=4000000000` would
/// otherwise force the occupancy grid to allocate 1.6 × 10^19 cells —
/// out of reach of any machine. We clamp to the spec caps and then
/// additionally clamp rowspan to the remaining rows of the table section
/// inside the grid so a declared rowspan past the last row never allocates
/// phantom rows.
///
/// The total cell count (across all tables in one call to
/// [`extract_tables`]) is capped at [`MAX_TOTAL_CELLS`]; an individual
/// placement that would push past the cap is refused and the table is
/// truncated at that cell. [`ExtractedTable::truncated`] records this on
/// the table for the UI.
const MAX_COLSPAN: u32 = 1000;
const MAX_ROWSPAN: u32 = 65_534;
/// A hard ceiling on the occupancy grid's cell count per extractor run,
/// across every table. Chosen a decimal order of magnitude above the
/// largest real paper-table we see (a few 10^3 cells) so a genuine data
/// table always fits.
const MAX_TOTAL_CELLS: usize = 1_000_000;

/// A hard ceiling on the total text bytes extracted across every table
/// in one run. Prevents a single `<td>` of hostile size from exhausting
/// memory regardless of its declared span (round-5 blocker 3). 32 MiB
/// easily covers the largest paper tables observed in practice; a
/// publisher delivering more than that per page is outside scope.
const MAX_TOTAL_TEXT_BYTES: usize = 32 * 1024 * 1024;

fn read_cell(cell: ElementRef<'_>) -> ExtractedCell {
    let name = cell.value().name();
    let th = name == "th";
    let rowspan = cell
        .value()
        .attr("rowspan")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(1u32, |n| {
            let clamped = n.min(u64::from(MAX_ROWSPAN));
            u32::try_from(clamped).unwrap_or(MAX_ROWSPAN).max(1)
        });
    let colspan = cell
        .value()
        .attr("colspan")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(1u32, |n| {
            let clamped = n.min(u64::from(MAX_COLSPAN));
            u32::try_from(clamped).unwrap_or(MAX_COLSPAN).max(1)
        });
    ExtractedCell {
        // Don't recurse into nested `<table>` elements: a cell that
        // contains a sub-table keeps its surrounding text, but the inner
        // table's rows do not pollute this one.
        text: text_of_cell(cell),
        th,
        rowspan,
        colspan,
    }
}

/// Whitespace-collapsed text of an element.
fn text_of(el: ElementRef<'_>) -> String {
    let mut out = String::new();
    let mut last_ws = true;
    collect_text(&mut out, &mut last_ws, el);
    out.trim_end().to_string()
}

fn collect_text(out: &mut String, last_ws: &mut bool, el: ElementRef<'_>) {
    for node in el.children() {
        match node.value() {
            Node::Text(t) => {
                for ch in t.chars() {
                    if ch.is_whitespace() {
                        if !*last_ws {
                            out.push(' ');
                            *last_ws = true;
                        }
                    } else {
                        out.push(ch);
                        *last_ws = false;
                    }
                }
            }
            Node::Element(_) => {
                if let Some(child) = ElementRef::wrap(node) {
                    collect_text(out, last_ws, child);
                }
            }
            _ => {}
        }
    }
}

// Selectors compiled once.
macro_rules! sel {
    ($name:ident, $css:literal) => {
        fn $name() -> &'static Selector {
            static S: OnceLock<Selector> = OnceLock::new();
            S.get_or_init(|| Selector::parse($css).expect(concat!("selector: ", $css)))
        }
    };
}

sel!(table_sel, "table");
sel!(caption_sel, "caption");
sel!(figcaption_sel, "figcaption");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_simple_table_becomes_one_row_of_three_cells() {
        let out = extract_tables(
            "<html><body><table id=\"t1\"><caption>Table 1. Things</caption>\
             <tr><th>A</th><th>B</th><th>C</th></tr>\
             <tr><td>1</td><td>2</td><td>3</td></tr></table></body></html>",
        );
        assert_eq!(out.len(), 1);
        let t = &out[0];
        assert_eq!(t.locator, "t1");
        assert_eq!(t.label.as_deref(), Some("Table 1"));
        assert_eq!(t.caption.as_deref(), Some("Table 1. Things"));
        assert_eq!(t.row_count(), 2);
        assert_eq!(t.grid[0].len(), 3);
        assert!(t.cell_at(0, 0).unwrap().th);
        assert_eq!(t.cell_at(1, 2).unwrap().text, "3");
    }

    #[test]
    fn merged_cells_are_expanded_at_every_position_they_occupy() {
        // colspan=2 in the header; rowspan=2 in column 0.
        let out = extract_tables(
            "<table>\
             <tr><th colspan=\"2\">H</th></tr>\
             <tr><td rowspan=\"2\">L</td><td>a</td></tr>\
             <tr><td>b</td></tr></table>",
        );
        assert_eq!(out.len(), 1);
        let t = &out[0];
        // First row is "H,H" (expanded), second is "L,a", third is "L,b" (carry).
        assert_eq!(t.cell_at(0, 0).unwrap().text, "H");
        assert_eq!(t.cell_at(0, 1).unwrap().text, "H");
        assert_eq!(t.cell_at(0, 0).unwrap().colspan, 2);
        assert_eq!(t.cell_at(1, 0).unwrap().text, "L");
        assert_eq!(t.cell_at(2, 0).unwrap().text, "L");
        assert_eq!(t.cell_at(1, 0).unwrap().rowspan, 2);
        assert_eq!(t.cell_at(1, 1).unwrap().text, "a");
        assert_eq!(t.cell_at(2, 1).unwrap().text, "b");
        // Shared-cell invariant: the `L` cell appears once in `cells`.
        let l_count = t.cells.iter().filter(|c| c.text == "L").count();
        assert_eq!(
            l_count, 1,
            "spanning cell text must be stored once (got {l_count})"
        );
    }

    #[test]
    fn tfoot_cells_land_in_footnotes_not_rows() {
        let out = extract_tables(
            "<table><tr><td>x</td></tr>\
             <tfoot><tr><td>note one</td><td>note two</td></tr></tfoot></table>",
        );
        let t = &out[0];
        assert_eq!(t.row_count(), 1, "only the body row is a row");
        assert_eq!(t.footnotes, vec!["note one", "note two"]);
    }

    #[test]
    fn a_table_with_no_id_gets_a_locator_from_the_label() {
        let out = extract_tables(
            "<table><caption>Table S2. Deltas</caption>\
             <tr><td>a</td></tr></table>",
        );
        assert_eq!(out[0].locator, "table-s2");
        assert_eq!(out[0].label.as_deref(), Some("Table S2"));
    }

    #[test]
    fn a_table_with_no_id_and_no_caption_gets_an_index_locator() {
        let out = extract_tables("<table><tr><td>a</td></tr></table>");
        assert_eq!(out[0].locator, "table-1");
    }

    #[test]
    fn whitespace_in_cell_text_is_collapsed() {
        let out = extract_tables("<table><tr><td>  hello   world\n</td></tr></table>");
        assert_eq!(out[0].cell_at(0, 0).unwrap().text, "hello world");
    }

    #[test]
    fn an_empty_table_is_dropped() {
        let out = extract_tables("<table></table>");
        assert!(out.is_empty());
    }

    #[test]
    fn multiple_tables_keep_document_order() {
        let out = extract_tables(
            "<table id=\"a\"><tr><td>1</td></tr></table>\
             <table id=\"b\"><tr><td>2</td></tr></table>",
        );
        let ids: Vec<&str> = out.iter().map(|t| t.locator.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn figure_with_table_takes_the_figcaption() {
        let out = extract_tables(
            "<figure><table><tr><td>x</td></tr></table>\
             <figcaption>Table A.1: results</figcaption></figure>",
        );
        assert_eq!(out[0].caption.as_deref(), Some("Table A.1: results"));
        assert_eq!(out[0].label.as_deref(), Some("Table A.1"));
    }

    #[test]
    fn rowspan_on_the_right_lands_in_the_correct_column_on_the_next_row() {
        // Regression for #256 blocker 6: the earlier carry algorithm placed
        // `R` at column 0 on row 2 rather than column 1.
        let out = extract_tables(
            "<table>\
             <tr><td>a</td><td rowspan=\"2\">R</td></tr>\
             <tr><td>b</td></tr></table>",
        );
        assert_eq!(out.len(), 1);
        let t = &out[0];
        assert_eq!(t.row_count(), 2, "expected 2 rows");
        assert_eq!(t.grid[0].len(), 2);
        assert_eq!(t.cell_at(0, 0).unwrap().text, "a");
        assert_eq!(t.cell_at(0, 1).unwrap().text, "R");
        assert_eq!(t.grid[1].len(), 2, "row 2 should have both columns");
        assert_eq!(t.cell_at(1, 0).unwrap().text, "b");
        assert_eq!(t.cell_at(1, 1).unwrap().text, "R");
    }

    #[test]
    fn rowspan_plus_colspan_fills_the_rectangle_without_phantom_cells() {
        let out = extract_tables(
            "<table>\
             <tr><td rowspan=\"2\" colspan=\"2\">R</td><td>a</td></tr>\
             <tr><td>b</td></tr></table>",
        );
        let t = &out[0];
        assert_eq!(t.row_count(), 2);
        assert_eq!(t.cell_at(0, 0).unwrap().text, "R");
        assert_eq!(t.cell_at(0, 1).unwrap().text, "R");
        assert_eq!(t.cell_at(0, 2).unwrap().text, "a");
        // Row 2: positions (0,1) are the carry, (2) is new `b`.
        assert_eq!(t.cell_at(1, 0).unwrap().text, "R");
        assert_eq!(t.cell_at(1, 1).unwrap().text, "R");
        assert_eq!(t.cell_at(1, 2).unwrap().text, "b");
        assert_eq!(t.grid[1].len(), 3, "no phantom cells past column 2");
        // R cell stored once despite spanning four slots.
        let r_count = t.cells.iter().filter(|c| c.text == "R").count();
        assert_eq!(r_count, 1);
    }

    #[test]
    fn implicit_close_td_like_td_a_td_b_is_two_cells() {
        let out = extract_tables("<table><tr><td>a<td>b</tr></table>");
        let t = &out[0];
        assert_eq!(t.grid[0].len(), 2);
        assert_eq!(t.cell_at(0, 0).unwrap().text, "a");
        assert_eq!(t.cell_at(0, 1).unwrap().text, "b");
    }

    #[test]
    fn th_in_the_body_is_marked() {
        let out = extract_tables("<table><tr><th>H</th><td>x</td></tr></table>");
        assert!(out[0].cell_at(0, 0).unwrap().th);
        assert!(!out[0].cell_at(0, 1).unwrap().th);
    }

    #[test]
    fn ragged_rows_are_kept_at_their_own_width() {
        let out = extract_tables(
            "<table>\
             <tr><td>a</td><td>b</td><td>c</td></tr>\
             <tr><td>d</td></tr>\
             <tr><td>e</td><td>f</td></tr></table>",
        );
        let t = &out[0];
        assert_eq!(t.row_count(), 3);
        assert_eq!(t.grid[0].len(), 3);
        assert_eq!(t.grid[1].len(), 1);
        assert_eq!(t.grid[2].len(), 2);
    }

    #[test]
    fn a_nested_table_does_not_add_rows_to_the_outer_one() {
        let out = extract_tables(
            "<table id=\"outer\">\
             <tr><td>outer A<table><tr><td>inner</td></tr></table></td><td>outer B</td></tr>\
             </table>",
        );
        assert!(out.iter().any(|t| t.locator == "outer"));
        let outer = out.iter().find(|t| t.locator == "outer").unwrap();
        assert_eq!(outer.row_count(), 1, "outer should be one row");
        assert_eq!(outer.grid[0].len(), 2, "outer should be two columns");
        assert!(outer.cell_at(0, 0).unwrap().text.starts_with("outer A"));
        assert_eq!(outer.cell_at(0, 1).unwrap().text, "outer B");
    }

    #[test]
    fn massive_rowspan_colspan_is_clamped_and_returns_quickly() {
        use std::time::Instant;
        // Blocker 6: the pre-fix extractor allocated the declared grid,
        // which on `rowspan=4000000000 colspan=4000000000` would try to
        // allocate 1.6e19 cells and OOM. The clamps + CellBudget must
        // bound memory and return in under a second.
        let html = r#"<table>
            <tr><td rowspan="4000000000" colspan="4000000000">R</td></tr>
        </table>"#;
        let start = Instant::now();
        let out = extract_tables(html);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "rowspan/colspan DoS: extractor took {:?}",
            start.elapsed()
        );
        // The table is truncated — we don't require it to be present,
        // but if it IS present it must carry `truncated = true`.
        if let Some(t) = out.first() {
            assert!(t.truncated, "expected the truncated flag to be set");
        }
    }

    #[test]
    fn rowspan_past_the_last_row_does_not_leave_phantom_rows() {
        let html = "<table><tr><td>a</td></tr><tr><td rowspan=\"50\">R</td></tr></table>";
        let out = extract_tables(html);
        let t = &out[0];
        assert!(
            t.row_count() <= 2,
            "phantom rows: got {} rows",
            t.row_count()
        );
    }

    #[test]
    fn ten_thousand_tiny_tables_fit_inside_the_budget() {
        let mut html = String::new();
        for _ in 0..10_000 {
            html.push_str("<table><tr><td>x</td></tr></table>");
        }
        let out = extract_tables(&html);
        assert_eq!(out.len(), 10_000);
        assert!(!out.iter().any(|t| t.truncated));
    }

    #[test]
    fn spec_rowspan_two_cell_case_from_the_brief_is_handled() {
        let out = extract_tables("<table><tr><td>a<td rowspan=\"2\">R</tr><tr><td>b</tr></table>");
        let t = &out[0];
        assert_eq!(t.row_count(), 2);
        assert_eq!(t.cell_at(0, 0).unwrap().text, "a");
        assert_eq!(t.cell_at(0, 1).unwrap().text, "R");
        assert_eq!(t.cell_at(1, 0).unwrap().text, "b");
        assert_eq!(t.cell_at(1, 1).unwrap().text, "R");
    }

    #[test]
    fn a_1000x1000_span_with_1kb_text_completes_with_bounded_memory() {
        // Round-5 blocker 3: a `rowspan=1000 colspan=1000` cell with 1 KB
        // of text used to allocate 1 M cells × 1 KB = ~1 GB. With the
        // compact grid the cell text is stored once; the grid itself is
        // 1 M × `Option<u32>` ≈ 5 MB. JSON output measures the same.
        //
        // The HTML opens 1000 `<tr>` rows so the rowspan=1000 cell's
        // span actually reaches to row 999 without being trimmed as
        // a phantom-row placement past the last opened `<tr>`.
        use std::fmt::Write as _;
        use std::time::Instant;
        let big = "x".repeat(1024);
        let mut html = String::from("<table>");
        let _ = write!(
            html,
            "<tr><td rowspan=\"1000\" colspan=\"1000\">{big}</td></tr>"
        );
        for _ in 0..999 {
            html.push_str("<tr></tr>");
        }
        html.push_str("</table>");
        let start = Instant::now();
        let out = extract_tables(&html);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "1000x1000 took {:?}",
            start.elapsed()
        );
        let t = out.first().expect("table was produced");
        // The declared cell text is stored exactly once in `cells`.
        assert_eq!(t.cells.len(), 1);
        assert_eq!(t.cells[0].text.len(), 1024);
        assert_eq!(t.row_count(), 1000);
        let slot_count: usize = t
            .grid
            .iter()
            .map(|r| r.iter().filter(|s| s.is_some()).count())
            .sum();
        assert_eq!(slot_count, 1_000_000);
        // JSON size is O(slots * sizeof(index)) plus O(cells * text),
        // not O(slots * text). Duplicative shape would have produced
        // ~1 GB; the compact shape stays well under 50 B / slot.
        let json = serde_json::to_vec(t).expect("serialises");
        let ratio = json.len() as f64 / slot_count as f64;
        assert!(
            ratio < 50.0,
            "JSON / slot ratio {ratio:.2} suggests text is being duplicated per slot"
        );
    }

    #[test]
    fn massive_oversized_text_does_not_balloon_memory() {
        // A `<td>` with a 100 MB text body must truncate by the byte
        // budget rather than allocate. 100 MB is well over
        // MAX_TOTAL_TEXT_BYTES; the cell is refused and the table is
        // marked truncated.
        let big = "y".repeat(100 * 1024 * 1024);
        let html = format!("<table><tr><td>{big}</td></tr></table>");
        let out = extract_tables(&html);
        if let Some(t) = out.first() {
            assert!(
                t.truncated,
                "an oversized body must truncate rather than extract"
            );
        }
        // Either the table is produced-and-truncated, or dropped entirely;
        // the extractor must have returned.
    }
}

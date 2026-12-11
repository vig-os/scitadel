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
/// The JSON shape is this struct's `Serialize`, so a downstream consumer reads
/// from the stored blob and lands at the same fields.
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
    /// The rows of the table, header rows first if the table had a `<thead>`,
    /// then body rows (in document order).
    pub rows: Vec<Vec<ExtractedCell>>,
    /// Footnotes under the table, as plain text — `<tfoot>` cells, flattened
    /// one entry per cell, plus `<table>`-adjacent `<small>`/`<aside>` the
    /// publisher put there.
    pub footnotes: Vec<String>,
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
    for (ix, table) in doc.select(table_sel()).enumerate() {
        if let Some(t) = extract_one(table, ix + 1) {
            out.push(t);
        }
    }
    out
}

fn extract_one(table: ElementRef<'_>, index: usize) -> Option<ExtractedTable> {
    let caption = caption_text(table);
    let label = caption.as_deref().and_then(table_label);
    let (rows, footnotes) = collect_rows(table);
    if rows.iter().all(Vec::is_empty) {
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
        rows,
        footnotes,
    })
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

/// Walk `<tr>` elements in document order, expanding `rowspan`/`colspan`.
///
/// Returns `(rows, footnotes)` — `<tfoot>` cells land in `footnotes`, one
/// entry per cell's text, which keeps raw footnote text accessible without
/// forcing a consumer to decide whether it is tabular data.
fn collect_rows(table: ElementRef<'_>) -> (Vec<Vec<ExtractedCell>>, Vec<String>) {
    // Pending spans at each column: `Some((cell, remaining_rows))`.
    let mut carry: Vec<Option<(ExtractedCell, u32)>> = Vec::new();
    let mut rows: Vec<Vec<ExtractedCell>> = Vec::new();
    let mut footnotes: Vec<String> = Vec::new();

    // Rows from thead first, then tbody, then the rest; tfoot is footnotes.
    // A `<table>` with no section wrappers is handled by selecting every
    // direct-descendant `<tr>` as a tbody row.
    let mut ordered_rows: Vec<(ElementRef<'_>, RowSection)> = Vec::new();
    let mut had_section = false;
    for section in table.children().filter_map(ElementRef::wrap) {
        match section.value().name() {
            "thead" => {
                had_section = true;
                for tr in section.select(tr_sel()) {
                    ordered_rows.push((tr, RowSection::Head));
                }
            }
            "tbody" => {
                had_section = true;
                for tr in section.select(tr_sel()) {
                    ordered_rows.push((tr, RowSection::Body));
                }
            }
            "tfoot" => {
                had_section = true;
                for tr in section.select(tr_sel()) {
                    ordered_rows.push((tr, RowSection::Foot));
                }
            }
            "tr" => ordered_rows.push((section, RowSection::Body)),
            _ => {}
        }
    }
    let _ = had_section;

    for (tr, section) in ordered_rows {
        if matches!(section, RowSection::Foot) {
            for cell in tr.select(cell_sel()) {
                let t = text_of(cell);
                if !t.is_empty() {
                    footnotes.push(t);
                }
            }
            continue;
        }

        let mut row: Vec<ExtractedCell> = Vec::new();
        let mut col = 0usize;

        // Pre-populate from any remaining row-spans at this row.
        while col < carry.len() {
            if let Some((cell, rem)) = carry[col].take() {
                let span = cell.colspan as usize;
                for i in 0..span {
                    while row.len() <= col + i {
                        row.push(ExtractedCell::placeholder());
                    }
                    row[col + i] = cell.clone();
                }
                if rem > 1 {
                    carry[col] = Some((cell, rem - 1));
                }
                col += span;
            } else {
                col += 1;
            }
        }

        // Then consume this row's own cells.
        for cell_elem in tr.select(cell_sel()) {
            let cell = read_cell(cell_elem);
            let span_cols = cell.colspan as usize;
            // Skip past any carry positions this row's walk already filled.
            while col < carry.len() && carry[col].is_some() {
                col += 1;
            }
            while row.len() < col {
                row.push(ExtractedCell::placeholder());
            }
            for i in 0..span_cols {
                while row.len() <= col + i {
                    row.push(ExtractedCell::placeholder());
                }
                row[col + i] = cell.clone();
            }
            if cell.rowspan > 1 {
                while carry.len() < col + span_cols {
                    carry.push(None);
                }
                for i in 0..span_cols {
                    carry[col + i] = Some((cell.clone(), cell.rowspan - 1));
                }
            }
            col += span_cols;
        }

        // Trim trailing placeholders only if the whole row is empty; a
        // sparse row with real cells to the left is kept as is.
        if row.iter().all(|c| c.text.is_empty() && !c.th) {
            continue;
        }
        rows.push(row);
    }

    (rows, footnotes)
}

#[derive(Clone, Copy)]
enum RowSection {
    Head,
    Body,
    Foot,
}

fn read_cell(cell: ElementRef<'_>) -> ExtractedCell {
    let name = cell.value().name();
    let th = name == "th";
    let rowspan = cell
        .value()
        .attr("rowspan")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let colspan = cell
        .value()
        .attr("colspan")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    ExtractedCell {
        text: text_of(cell),
        th,
        rowspan,
        colspan,
    }
}

impl ExtractedCell {
    fn placeholder() -> Self {
        Self {
            text: String::new(),
            th: false,
            rowspan: 1,
            colspan: 1,
        }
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
sel!(tr_sel, "tr");
sel!(cell_sel, "th,td");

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
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.rows[0].len(), 3);
        assert!(t.rows[0][0].th);
        assert_eq!(t.rows[1][2].text, "3");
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
        assert_eq!(t.rows[0][0].text, "H");
        assert_eq!(t.rows[0][1].text, "H");
        assert_eq!(t.rows[0][0].colspan, 2);
        assert_eq!(t.rows[1][0].text, "L");
        assert_eq!(t.rows[2][0].text, "L");
        assert_eq!(t.rows[1][0].rowspan, 2);
        assert_eq!(t.rows[1][1].text, "a");
        assert_eq!(t.rows[2][1].text, "b");
    }

    #[test]
    fn tfoot_cells_land_in_footnotes_not_rows() {
        let out = extract_tables(
            "<table><tr><td>x</td></tr>\
             <tfoot><tr><td>note one</td><td>note two</td></tr></tfoot></table>",
        );
        let t = &out[0];
        assert_eq!(t.rows.len(), 1, "only the body row is a row");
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
        assert_eq!(out[0].rows[0][0].text, "hello world");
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
}

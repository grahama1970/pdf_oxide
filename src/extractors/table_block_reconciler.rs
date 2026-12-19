//! Reconcile detected tables with the classified block stream.
//!
//! The lattice table detector and the block classifier run independently over
//! the same page text. On table pages both emit the same content: the table
//! carries the grid structure (with lossy cell text from its own decoding
//! path), and the block stream re-emits every cell fragment as a standalone
//! misclassified block (Title/Body/...) with intact text. Neither output alone
//! is correct.
//!
//! This module merges them: for each accepted table, blocks geometrically
//! contained in the table region are decomposed into their text spans, spans
//! are assigned to grid cells by centroid, cell text is rebuilt from the
//! intact span text, and only blocks whose every non-whitespace character is
//! proven present in the rebuilt cells are consumed (removed from the
//! standalone block stream). Anything ambiguous fails open: the block is
//! retained unchanged.
//!
//! Matching is purely positional (bbox containment + centroid), so the same
//! rule applies to every detected table on every page and no path executes on
//! pages without tables.
//!
//! Coordinate note: `ClassifiedBlock`/`TextSpan` bboxes are xywh with a
//! bottom-left origin; `Table` cells are x0y0x1y1 with a top-left origin.
//! Everything here is converted to top-origin x0y0x1y1 via the page height.

use crate::extractors::block_classifier::ClassifiedBlock;
use crate::layout::TextSpan;
use crate::tables::Table;

/// Minimum fraction of a block's area that must lie inside the table region.
const CONTAINMENT_THRESHOLD: f64 = 0.98;

/// Provenance record for a block consumed into a table.
#[derive(Debug, Clone)]
pub struct ConsumedBlock {
    /// Index of the block in the original classified block list.
    pub block_index: usize,
    /// Original classified type (Debug format), e.g. "Title".
    pub original_type: String,
    /// Original block text, preserved verbatim.
    pub text: String,
    /// Original block bbox (xywh, bottom-left origin, as classified).
    pub bbox: (f32, f32, f32, f32),
    /// Table order on the page this block was consumed into.
    pub table_order: usize,
    /// Distinct (row, col) cells that received this block's spans.
    pub cells: Vec<(usize, usize)>,
}

/// Result of reconciling one page.
#[derive(Debug, Clone, Default)]
pub struct ReconciliationResult {
    /// Indices (into the original block list) of consumed blocks.
    pub consumed: Vec<ConsumedBlock>,
    /// Indices of blocks inside a table region that were retained fail-open.
    pub retained_ambiguous: Vec<usize>,
}

#[derive(Debug, Clone, Copy)]
struct TopRect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl TopRect {
    fn area(&self) -> f64 {
        (self.x1 - self.x0).max(0.0) * (self.y1 - self.y0).max(0.0)
    }

    fn intersection_area(&self, other: &TopRect) -> f64 {
        let w = self.x1.min(other.x1) - self.x0.max(other.x0);
        let h = self.y1.min(other.y1) - self.y0.max(other.y0);
        w.max(0.0) * h.max(0.0)
    }

    fn contains_point(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

/// Convert an xywh bottom-origin rect to top-origin x0y0x1y1.
fn to_top_rect(x: f32, y: f32, w: f32, h: f32, page_height: f64) -> TopRect {
    TopRect {
        x0: x as f64,
        y0: page_height - y as f64 - h as f64,
        x1: x as f64 + w as f64,
        y1: page_height - y as f64,
    }
}

fn table_bbox(table: &Table) -> Option<TopRect> {
    let (first_col, last_col) = (table.cols.first()?, table.cols.last()?);
    let (first_row, last_row) = (table.rows.first()?, table.rows.last()?);
    Some(TopRect {
        x0: first_col.0,
        y0: first_row.0,
        x1: last_col.1,
        y1: last_row.1,
    })
}

fn non_ws_chars(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

fn non_ws_multiset(text: &str) -> std::collections::BTreeMap<char, usize> {
    let mut chars = std::collections::BTreeMap::new();
    for ch in text.chars().filter(|ch| !ch.is_whitespace()) {
        *chars.entry(ch).or_insert(0) += 1;
    }
    chars
}

fn provenance_explains_geometric_surplus(
    geometric_indices: &[usize],
    exact_indices: &[usize],
    spans: &[TextSpan],
    all_block_sequences: &[Vec<usize>],
    block_index: usize,
) -> bool {
    if !exact_indices
        .iter()
        .all(|index| geometric_indices.contains(index))
    {
        return false;
    }
    // A multi-line or multi-column block bbox can overlap a neighboring line's
    // span even though that span belongs to a different block. Exact block
    // provenance is safe to use when every geometric surplus span is either a
    // border bracket fragment or owned by exactly one other block in the same
    // stream (that block still accounts for its own span). An unowned surplus
    // remains a geometry disagreement and fails open.
    for span_index in geometric_indices
        .iter()
        .filter(|index| !exact_indices.contains(index))
    {
        let span = &spans[*span_index];
        let characters: Vec<char> = span
            .text
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        if characters.is_empty() {
            continue;
        }
        let bracket_only = characters
            .iter()
            .all(|character| matches!(*character, '\u{f8ee}' | '\u{f8fb}'));
        if bracket_only {
            continue;
        }
        let other_owner_count = all_block_sequences
            .iter()
            .enumerate()
            .filter(|(owner_index, sequences)| {
                *owner_index != block_index && sequences.contains(&span.sequence)
            })
            .count();
        if other_owner_count != 1 {
            return false;
        }
    }
    true
}

/// One span assigned to one cell during reconciliation.
struct AssignedRun {
    row: usize,
    col: usize,
    x0: f64,
    x1: f64,
    y0: f64,
    y1: f64,
    text: String,
}

/// Borrowed geometric/text view of one block, independent of block struct.
///
/// The reconciler only needs geometry and raw text, so both the classifier
/// stream (`ClassifiedBlock`) and the document extractor's merged stream can
/// feed it. Text must be UN-normalized: character accounting compares block
/// text against the raw span text that built it.
pub struct BlockView<'a> {
    /// xywh, bottom-left origin (as carried by classified/merged blocks).
    pub bbox: (f32, f32, f32, f32),
    /// Raw block text.
    pub text: &'a str,
    /// Type label for provenance (Debug form, e.g. "Title").
    pub type_label: String,
}

/// Reconcile classified blocks with detected tables on one page, in place.
///
/// Consumed blocks are removed from `blocks`; affected cell text in `tables`
/// is rebuilt from the intact span text. Blocks that cannot be fully and
/// unambiguously accounted for are retained unchanged (fail open).
/// Claim the characters of `part` inside `cell` that no earlier run claimed.
/// Returns false when no entirely unclaimed match exists, meaning the run
/// carries an occurrence the cell does not already show.
fn claim_occurrence(cell: &[char], part: &[char], claimed: &mut [bool]) -> bool {
    if part.is_empty() || part.len() > cell.len() {
        return part.is_empty();
    }
    for start in 0..=cell.len() - part.len() {
        if cell[start..start + part.len()] == *part
            && (start..start + part.len()).all(|i| !claimed[i])
        {
            for i in start..start + part.len() {
                claimed[i] = true;
            }
            return true;
        }
    }
    false
}

pub fn reconcile_page(
    blocks: &mut Vec<ClassifiedBlock>,
    tables: &mut [Table],
    spans: &[TextSpan],
    page_height: f64,
) -> ReconciliationResult {
    let span_sequences: Vec<Vec<usize>> = blocks
        .iter()
        .map(|block| {
            block
                .lines
                .iter()
                .flat_map(|line| line.span_sequences.iter().copied())
                .collect()
        })
        .collect();
    let views: Vec<BlockView> = blocks
        .iter()
        .map(|b| BlockView {
            bbox: (b.bbox.x, b.bbox.y, b.bbox.width, b.bbox.height),
            text: &b.text,
            type_label: format!("{:?}", b.block_type),
        })
        .collect();
    let result =
        reconcile_views_with_provenance(&views, tables, spans, page_height, &span_sequences);
    let mut consumed: Vec<usize> = result.consumed.iter().map(|c| c.block_index).collect();
    consumed.sort_unstable_by(|a, b| b.cmp(a));
    for index in consumed {
        blocks.remove(index);
    }
    result
}

/// Core reconciliation over block views. Does NOT mutate the block list;
/// callers remove `result.consumed[*].block_index` themselves.
pub fn reconcile_views(
    blocks: &[BlockView<'_>],
    tables: &mut [Table],
    spans: &[TextSpan],
    page_height: f64,
) -> ReconciliationResult {
    reconcile_views_inner(blocks, tables, spans, page_height, None)
}

/// Reconcile using the classifier's exact source-span provenance.
///
/// Geometry still decides whether a block belongs to a table and which cell
/// receives each run. Provenance only replaces the lossy centroid-based
/// reconstruction of which source spans created the block. Exact character
/// equality remains mandatory before consumption.
pub fn reconcile_views_with_provenance(
    blocks: &[BlockView<'_>],
    tables: &mut [Table],
    spans: &[TextSpan],
    page_height: f64,
    block_span_sequences: &[Vec<usize>],
) -> ReconciliationResult {
    reconcile_views_inner(blocks, tables, spans, page_height, Some(block_span_sequences))
}

fn reconcile_views_inner(
    blocks: &[BlockView<'_>],
    tables: &mut [Table],
    spans: &[TextSpan],
    page_height: f64,
    block_span_sequences: Option<&[Vec<usize>]>,
) -> ReconciliationResult {
    let mut result = ReconciliationResult::default();
    if tables.is_empty() || blocks.is_empty() {
        return result;
    }

    let span_rects: Vec<TopRect> = spans
        .iter()
        .map(|s| to_top_rect(s.bbox.x, s.bbox.y, s.bbox.width, s.bbox.height, page_height))
        .collect();

    let mut consumed_indices: Vec<usize> = Vec::new();

    for (table_idx, table) in tables.iter_mut().enumerate() {
        // Consumption is authorized for ruled (lattice) tables only. Stream
        // detection has no line evidence and is too false-positive-prone to
        // let it swallow prose blocks; its tables pass through untouched.
        if table.flavor != crate::tables::Flavor::Lattice {
            continue;
        }
        let Some(tb) = table_bbox(table) else { continue };
        let mut assigned_runs: Vec<AssignedRun> = Vec::new();
        let mut cells_to_clear = std::collections::BTreeSet::new();

        for (block_index, block) in blocks.iter().enumerate() {
            if consumed_indices.contains(&block_index) {
                continue;
            }
            let (bx, by, bw, bh) = block.bbox;
            let br = to_top_rect(bx, by, bw, bh, page_height);
            let block_area = br.area();
            if block_area <= 0.0 {
                continue;
            }
            let contained = br.intersection_area(&tb) / block_area >= CONTAINMENT_THRESHOLD;
            let centroid_in =
                tb.contains_point((br.x0 + br.x1) / 2.0, (br.y0 + br.y1) / 2.0);
            if !contained || !centroid_in {
                continue;
            }

            // Recover the block's spans geometrically: span centroid inside
            // the block rect (small epsilon for rounding at block edges).
            let eps = 0.5;
            let geometric_member_spans: Vec<usize> = span_rects
                .iter()
                .enumerate()
                .filter(|(_, sr)| {
                    let cx = (sr.x0 + sr.x1) / 2.0;
                    let cy = (sr.y0 + sr.y1) / 2.0;
                    cx >= br.x0 - eps
                        && cx <= br.x1 + eps
                        && cy >= br.y0 - eps
                        && cy <= br.y1 + eps
                })
                .map(|(i, _)| i)
                .collect();
            let member_spans: Vec<usize> =
                if let Some(sequences) = block_span_sequences.and_then(|all| all.get(block_index)) {
                    match exact_span_indices(spans, sequences) {
                        Some(indices) => {
                            if geometric_member_spans == indices
                                || provenance_explains_geometric_surplus(
                                    &geometric_member_spans,
                                    &indices,
                                    spans,
                                    block_span_sequences.unwrap_or_default(),
                                    block_index,
                                )
                            {
                                indices
                            } else {
                                geometric_member_spans.clone()
                            }
                        },
                        None => {
                            result.retained_ambiguous.push(block_index);
                            continue;
                        },
                    }
                } else {
                    geometric_member_spans.clone()
                };

            // Assign each member span to exactly one grid cell by centroid.
            let mut block_runs: Vec<AssignedRun> = Vec::new();
            let mut ambiguous = false;
            for &si in &member_spans {
                let sr = &span_rects[si];
                let cx = (sr.x0 + sr.x1) / 2.0;
                let cy = (sr.y0 + sr.y1) / 2.0;
                let mut hit: Option<(usize, usize)> = None;
                for (ri, row) in table.cells.iter().enumerate() {
                    for (ci, cell) in row.iter().enumerate() {
                        if cx >= cell.x0 && cx <= cell.x1 && cy >= cell.y0 && cy <= cell.y1 {
                            if hit.is_some() {
                                ambiguous = true;
                            }
                            hit = Some((ri, ci));
                        }
                    }
                }
                match hit {
                    Some((ri, ci)) if !ambiguous => block_runs.push(AssignedRun {
                        row: ri,
                        col: ci,
                        x0: sr.x0,
                        x1: sr.x1,
                        y0: sr.y0,
                        y1: sr.y1,
                        text: spans[si].text.clone(),
                    }),
                    _ => {
                        ambiguous = true;
                        break;
                    },
                }
            }

            // Character accounting: every non-whitespace character of the
            // block text must be represented by the assigned runs.
            let block_chars = non_ws_chars(block.text);
            let run_chars: usize = block_runs.iter().map(|r| non_ws_chars(&r.text)).sum();
            let run_text: String = block_runs.iter().map(|run| run.text.as_str()).collect();
            if ambiguous
                || block_chars == 0
                || run_chars != block_chars
                || non_ws_multiset(block.text) != non_ws_multiset(&run_text)
            {
                result.retained_ambiguous.push(block_index);
                continue;
            }

            result.consumed.push(ConsumedBlock {
                block_index,
                original_type: block.type_label.clone(),
                text: block.text.to_string(),
                bbox: block.bbox,
                table_order: table_idx,
                cells: {
                    let mut cells: Vec<(usize, usize)> =
                        block_runs.iter().map(|r| (r.row, r.col)).collect();
                    cells.sort_unstable();
                    cells.dedup();
                    cells
                },
            });
            for (row, cells) in table.cells.iter().enumerate() {
                for (col, cell) in cells.iter().enumerate() {
                    let cell_rect = TopRect {
                        x0: cell.x0,
                        y0: cell.y0,
                        x1: cell.x1,
                        y1: cell.y1,
                    };
                    if cell_rect.intersection_area(&br) > 0.0 {
                        cells_to_clear.insert((row, col));
                    }
                }
            }
            consumed_indices.push(block_index);
            assigned_runs.extend(block_runs);
        }

        // Rebuild text for every cell that received runs from consumed blocks.
        if !assigned_runs.is_empty() {
            // Remove lossy detector fragments only where an exactly-accounted
            // consumed block geometrically touched the cell. Ambiguous blocks
            // never reach this set and therefore always fail open unchanged.
            // consolidate_span_text already moved a merged region's text into its
            // anchor, which the consumed block may not touch geometrically; the
            // rebuild then re-consolidates and the anchor holds the text TWICE.
            // Clear the whole region ONLY when the rebuilt runs carry every
            // non-whitespace character the region currently holds, so the
            // re-consolidation is lossless. Otherwise leave the touched cells
            // alone: the runs are written and the pin's cell text is cleared as
            // before, so no run is ever discarded (a discarded run would be
            // dropped from the output entirely once its block counts as
            // consumed).
            let regions = table.span_regions();
            // A merged region is one cell on the page. A run whose centroid
            // falls in a non-anchor column (the tail of a line that crosses the
            // missing rule: "AC" | "-2k.") belongs to the anchor, otherwise the
            // region holds two labels and is no longer recognised as a span.
            for run in assigned_runs.iter_mut() {
                if let Some(m) = regions.iter().find(|m| {
                    run.row >= m.start_row
                        && run.row < m.start_row + m.row_span
                        && run.col >= m.start_col
                        && run.col < m.start_col + m.col_span
                }) {
                    run.row = m.start_row;
                    run.col = m.start_col;
                }
            }
            let mut expanded = cells_to_clear.clone();
            // Cells of a merged region whose held text the rebuild does not
            // reproduce. Their text came from the span pass, not from these
            // runs, so it must survive: keep the cells uncleared and append the
            // runs instead of replacing (OX2-1).
            let mut deferred: std::collections::BTreeMap<(usize, usize), Vec<String>> =
                std::collections::BTreeMap::new();
            let mut kept_cells: std::collections::BTreeSet<(usize, usize)> =
                std::collections::BTreeSet::new();
            let mut claimed_chars: std::collections::BTreeMap<(usize, usize), Vec<bool>> =
                std::collections::BTreeMap::new();
            for m in &regions {
                let inside = |r: usize, c: usize| {
                    r >= m.start_row
                        && r < m.start_row + m.row_span
                        && c >= m.start_col
                        && c < m.start_col + m.col_span
                };
                if !cells_to_clear.iter().any(|&(r, c)| inside(r, c)) {
                    continue;
                }
                let mut held = String::new();
                for r in m.start_row..m.start_row + m.row_span {
                    for c in m.start_col..m.start_col + m.col_span {
                        held.push_str(&table.cells[r][c].text);
                    }
                }
                let rebuilt: String = assigned_runs
                    .iter()
                    .filter(|run| inside(run.row, run.col))
                    .map(|run| run.text.as_str())
                    .collect();
                let have = non_ws_multiset(&held);
                let get = non_ws_multiset(&rebuilt);
                let covered = have.iter().all(|(ch, n)| get.get(ch).copied().unwrap_or(0) >= *n);
                if covered {
                    for r in m.start_row..m.start_row + m.row_span {
                        for c in m.start_col..m.start_col + m.col_span {
                            expanded.insert((r, c));
                        }
                    }
                } else {
                    for r in m.start_row..m.start_row + m.row_span {
                        for c in m.start_col..m.start_col + m.col_span {
                            expanded.remove(&(r, c));
                        }
                    }
                    // Keep the region's own text and append the runs, skipping
                    // only the text this very cell already shows (the page may
                    // legitimately print the same value in two cells).
                    // Claim characters, don't count substrings: two runs whose
                    // texts overlap (an "A" and an "AB") must not both be
                    // satisfied by the same "A" in the cell. Each match claims
                    // the characters it uses; a run with no unclaimed match is
                    // appended, so every distinct source occurrence survives.
                    for run in assigned_runs.iter().filter(|run| inside(run.row, run.col)) {
                        kept_cells.insert((run.row, run.col));
                        let part = run.text.trim();
                        let part_norm: Vec<char> = part.chars().filter(|c| !c.is_whitespace()).collect();
                        if part_norm.is_empty() {
                            continue;
                        }
                        let cell_norm: Vec<char> = table.cells[run.row][run.col]
                            .text
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect();
                        let claimed = claimed_chars
                            .entry((run.row, run.col))
                            .or_insert_with(|| vec![false; cell_norm.len()]);
                        if !claim_occurrence(&cell_norm, &part_norm, claimed) {
                            deferred.entry((run.row, run.col)).or_default().push(part.to_string());
                        }
                    }
                }
            }
            for &(row, col) in &expanded {
                table.cells[row][col].text.clear();
            }
            assigned_runs.sort_by(|a, b| {
                (a.row, a.col)
                    .cmp(&(b.row, b.col))
                    .then(a.y0.partial_cmp(&b.y0).unwrap_or(std::cmp::Ordering::Equal))
                    .then(a.x0.partial_cmp(&b.x0).unwrap_or(std::cmp::Ordering::Equal))
            });
            assigned_runs.retain(|run| !kept_cells.contains(&(run.row, run.col)));
            let mut idx = 0;
            while idx < assigned_runs.len() {
                let (row, col) = (assigned_runs[idx].row, assigned_runs[idx].col);
                let mut end = idx;
                while end < assigned_runs.len()
                    && assigned_runs[end].row == row
                    && assigned_runs[end].col == col
                {
                    end += 1;
                }
                // Group runs into lines. A run joins the current line when its
                // top edge OR its bottom edge is within 2pt of the previous
                // run's: a taller glyph on a shared baseline ("-", "/" at 9pt
                // among 7pt letters) matches on the bottom edge, a superscript
                // ("10" + "-1") matches on the top edge. Inside a line runs are
                // ordered by x, so neither glyph jumps to the front.
                let mut groups: Vec<Vec<usize>> = Vec::new();
                let (mut gy0, mut gy1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for i in idx..end {
                    let run = &assigned_runs[i];
                    let same_line = !groups.is_empty()
                        && ((run.y0 - gy0).abs() <= 2.0 || (run.y1 - gy1).abs() <= 2.0);
                    if same_line {
                        groups.last_mut().unwrap().push(i);
                    } else {
                        groups.push(vec![i]);
                    }
                    gy0 = run.y0;
                    gy1 = run.y1;
                }
                // Join runs on the same line with spaces, distinct lines with
                // newlines.
                let mut lines: Vec<String> = Vec::new();
                let mut line = String::new();
                let mut line_y = f64::NEG_INFINITY;
                let mut line_y1 = f64::NEG_INFINITY;
                let mut prev_x1: Option<f64> = None;
                for mut group in groups {
                    group.sort_by(|&a, &b| {
                        assigned_runs[a]
                            .x0
                            .partial_cmp(&assigned_runs[b].x0)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    if !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                        prev_x1 = None;
                    }
                    for &i in &group {
                        let run = &assigned_runs[i];
                        if let Some(x1) = prev_x1 {
                            let height = (run.y1 - run.y0).abs().max(1.0);
                            let em = height * 0.15;
                            // A superscript/subscript marker sits on a different
                            // baseline from the word it belongs to ("a" + "Range",
                            // "P" + "Torque"). Its sort position puts it next to
                            // that word with a backward or zero gap, so the gap test
                            // alone glues them.
                            // A taller glyph on the same baseline moves only its top
                            // edge, so both edges must differ for a real shift.
                            let baseline_shift = (run.y0 - line_y).abs() > height * 0.3
                                && (run.y1 - line_y1).abs() > height * 0.3;
                            // A backward gap means the runs are out of order on the
                            // line (a marker set to the left of a word it belongs
                            // with); it needs the same separator a forward gap does.
                            let needs_space = ((run.x0 - x1).abs() > em || baseline_shift)
                                && !line.ends_with(char::is_whitespace)
                                && !run.text.starts_with(char::is_whitespace);
                            if needs_space {
                                line.push(' ');
                            }
                        }
                        // Concatenate the runs as the page sets them: the whitespace
                        // runs are real text. Inventing a space between runs both
                        // doubles spaces the page has and splits words the
                        // typesetter put in two font runs ("than" -> "tha n").
                        line.push_str(&run.text);
                        prev_x1 = Some(run.x1);
                        line_y = run.y0;
                        line_y1 = run.y1;
                    }
                }
                if !line.split_whitespace().next().is_some() {
                    line.clear();
                }
                if !line.is_empty() {
                    lines.push(line);
                }
                let cleaned: Vec<String> = lines
                    .iter()
                    .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                    .filter(|l| !l.is_empty())
                    .collect();
                table.cells[row][col].text = cleaned.join("\n");
                idx = end;
            }
            for ((row, col), parts) in deferred {
                let mut text = std::mem::take(&mut table.cells[row][col].text);
                for part in parts {
                    if !text.trim().is_empty() {
                        text.push(' ');
                    }
                    text.push_str(part.trim());
                }
                table.cells[row][col].text = text;
            }
            // The rebuild assigns runs by geometry; restore the merged-cell
            // anchor convention (spanned text in the span's top-left cell).
            table.consolidate_span_text();
        }
    }

    result
}

fn exact_span_indices(spans: &[TextSpan], sequences: &[usize]) -> Option<Vec<usize>> {
    if sequences.is_empty() {
        return None;
    }
    let requested: std::collections::BTreeSet<usize> = sequences.iter().copied().collect();
    if requested.len() != sequences.len() {
        return None;
    }
    let mut indices = Vec::with_capacity(sequences.len());
    for sequence in sequences {
        let mut matches = spans
            .iter()
            .enumerate()
            .filter(|(_, span)| span.sequence == *sequence)
            .map(|(index, _)| index);
        let index = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        indices.push(index);
    }
    Some(indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extractors::block_classifier::{BlockClassifier, BlockType};
    use crate::geometry::Rect;
    use crate::layout::text_block::{Color, FontWeight};
    use crate::tables::{Flavor, Table};

    const PAGE_H: f64 = 792.0;

    fn span(text: &str, x: f32, y_top: f32, w: f32, h: f32) -> TextSpan {
        TextSpan {
            text: text.to_string(),
            bbox: Rect {
                x,
                y: (PAGE_H as f32) - y_top - h,
                width: w,
                height: h,
            },
            font_name: "Helvetica".to_string(),
            font_size: 9.0,
            font_weight: FontWeight::Normal,
            is_italic: false,
            color: Color { r: 0.0, g: 0.0, b: 0.0 },
            mcid: None,
            sequence: y_top.round() as usize,
            split_boundary_before: false,
            offset_semantic: false,
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scaling: 100.0,
            primary_detected: false,
        }
    }

    fn classify(spans: &[TextSpan]) -> Vec<ClassifiedBlock> {
        BlockClassifier::new(612.0, PAGE_H as f32, spans).classify_spans(spans)
    }

    /// Two cells' worth of spans inside a 2x1 table: blocks are consumed,
    /// cell text is rebuilt from intact span text.
    #[test]
    fn consumes_contained_blocks_and_rebuilds_cells() {
        let spans = vec![
            span("CONTROL NUMBER", 100.0, 110.0, 80.0, 10.0),
            span("AC-4(11) CONFIGURATION", 100.0, 140.0, 120.0, 10.0),
        ];
        let mut blocks = classify(&spans);
        let n_before = blocks.len();
        assert!(n_before >= 1);

        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0), (130.0, 160.0)],
            Flavor::Lattice,
        )];
        // Lossy text the lattice path produced on its own.
        tables[0].cells[0][0].text = "CONTRL NMBER".to_string();
        tables[0].cells[1][0].text = "AC-4(11) CONFIURATIN".to_string();

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);

        assert_eq!(result.consumed.len(), n_before, "all in-table blocks consumed");
        assert!(blocks.is_empty(), "no standalone duplicates remain");
        assert_eq!(tables[0].cells[0][0].text, "CONTROL NUMBER");
        assert_eq!(tables[0].cells[1][0].text, "AC-4(11) CONFIGURATION");
    }

    /// Letters at 7pt and a '-' at 9pt share one baseline (same bottom edge,
    /// taller top edge). Ordering by the top edge sent the hyphen to the front
    /// of the cell ("- DISABLE ... HIGH RISK").
    #[test]
    fn taller_glyph_on_a_shared_baseline_keeps_its_place() {
        let spans = vec![
            span("DISABLE HIGH", 100.0, 113.0, 70.0, 6.0),
            span("-", 170.0, 110.0, 3.0, 9.0),
            span("RISK", 173.0, 112.0, 20.0, 7.0),
        ];
        let mut blocks = classify(&spans);
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0)],
            Flavor::Lattice,
        )];
        reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);
        assert_eq!(tables[0].cells[0][0].text, "DISABLE HIGH-RISK");
    }

    /// A line that crosses a missing vertical rule ("AC" | "-2k.") is one
    /// merged cell: every run lands in the anchor and the span survives.
    #[test]
    fn runs_inside_a_merged_region_go_to_its_anchor() {
        let spans = vec![
            span("Name", 100.0, 105.0, 30.0, 8.0),
            span("W: Incorporated into AC", 100.0, 135.0, 105.0, 8.0),
            span("-", 205.0, 134.0, 3.0, 9.0),
            span("2k.", 208.0, 136.0, 12.0, 7.0),
        ];
        let mut blocks = classify(&spans);
        let mut tables = vec![Table::new(
            vec![(90.0, 200.0), (200.0, 400.0)],
            vec![(100.0, 120.0), (130.0, 150.0)],
            Flavor::Lattice,
        )];
        for row in &mut tables[0].cells {
            for cell in row {
                cell.left = true;
                cell.right = true;
                cell.top = true;
                cell.bottom = true;
            }
        }
        tables[0].cells[1][0].right = false;
        tables[0].cells[1][1].left = false;
        tables[0].cells[1][0].text = "W: Incorporated into AC-2k.".to_string();
        reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);
        assert_eq!(tables[0].cells[1][0].text, "W: Incorporated into AC-2k.");
        assert_eq!(tables[0].cells[1][1].text, "");
        assert_eq!(tables[0].span_regions().len(), 1);
    }

    /// An exponent ("10" then a smaller raised "-1") shares the line of its
    /// base: it matches on the top edge, not the bottom edge. Grouping by the
    /// bottom edge alone put it on a line of its own ("-1" / "10 .").
    #[test]
    fn raised_exponent_stays_on_the_line_of_its_base() {
        let spans = vec![
            span("equal to 10", 100.0, 110.0, 50.0, 7.0),
            span("-1", 150.0, 111.0, 6.0, 5.0),
            span(".", 156.0, 112.0, 2.0, 5.0),
        ];
        let mut blocks = classify(&spans);
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0)],
            Flavor::Lattice,
        )];
        reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);
        assert_eq!(tables[0].cells[0][0].text, "equal to 10-1.");
    }

    #[test]
    fn reconciliation_conserves_characters_across_blocks_and_table_cells() {
        let spans = vec![
            span("TABLE VALUE", 100.0, 110.0, 70.0, 10.0),
            span("outside prose", 450.0, 300.0, 80.0, 10.0),
        ];
        let mut blocks = classify(&spans);
        let expected = non_ws_multiset(
            &blocks
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join(""),
        );
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);
        let reachable = blocks
            .iter()
            .map(|block| block.text.as_str())
            .chain(
                tables
                    .iter()
                    .flat_map(|table| table.cells.iter())
                    .flat_map(|row| row.iter())
                    .map(|cell| cell.text.as_str()),
            )
            .collect::<Vec<_>>()
            .join("");

        assert_eq!(non_ws_multiset(&reachable), expected);
        assert_eq!(result.consumed.len(), 1);
    }

    #[test]
    fn exact_provenance_excludes_neighbor_bracket_fragments() {
        let mut upper = span("\u{f8ee}", 100.0, 110.0, 5.0, 8.0);
        upper.sequence = 10;
        let mut middle = span("\u{f8f0} 1x1 \u{f8f9}", 100.0, 120.0, 50.0, 8.0);
        middle.sequence = 11;
        let mut lower = span("\u{f8fb}", 100.0, 130.0, 5.0, 8.0);
        lower.sequence = 12;
        let spans = vec![upper, middle, lower];
        let blocks = vec![BlockView {
            bbox: (95.0, 650.0, 65.0, 35.0),
            text: "\u{f8f0} 1x1 \u{f8f9}",
            type_label: "Body".to_string(),
        }];
        let table = || {
            vec![Table::new(
                vec![(90.0, 200.0)],
                vec![(100.0, 160.0)],
                Flavor::Lattice,
            )]
        };

        let geometric = reconcile_views(&blocks, &mut table(), &spans, PAGE_H);
        assert!(geometric.consumed.is_empty());

        let mut tables = table();
        let exact =
            reconcile_views_with_provenance(&blocks, &mut tables, &spans, PAGE_H, &[vec![11]]);
        assert_eq!(exact.consumed.len(), 1);
        assert_eq!(tables[0].cells[0][0].text, "\u{f8f0} 1x1 \u{f8f9}");
    }

    #[test]
    fn exact_provenance_still_fails_open_on_character_mismatch() {
        let mut owned = span("SHORT", 100.0, 120.0, 40.0, 8.0);
        owned.sequence = 17;
        let spans = vec![owned];
        let blocks = vec![BlockView {
            bbox: (95.0, 650.0, 65.0, 35.0),
            text: "SHORT EXTRA",
            type_label: "Body".to_string(),
        }];
        let mut tables = vec![Table::new(
            vec![(90.0, 200.0)],
            vec![(100.0, 160.0)],
            Flavor::Lattice,
        )];

        let result =
            reconcile_views_with_provenance(&blocks, &mut tables, &spans, PAGE_H, &[vec![17]]);

        assert!(result.consumed.is_empty());
        assert_eq!(result.retained_ambiguous, vec![0]);
    }

    #[test]
    fn exact_provenance_does_not_override_ordinary_geometry_disagreement() {
        let mut owned = span("OWNED", 100.0, 120.0, 40.0, 8.0);
        owned.sequence = 21;
        let mut neighboring = span("NEIGHBOR", 100.0, 130.0, 50.0, 8.0);
        neighboring.sequence = 22;
        let spans = vec![owned, neighboring];
        let blocks = vec![BlockView {
            bbox: (95.0, 650.0, 65.0, 35.0),
            text: "OWNED",
            type_label: "Body".to_string(),
        }];
        let mut tables = vec![Table::new(
            vec![(90.0, 200.0)],
            vec![(100.0, 160.0)],
            Flavor::Lattice,
        )];

        let result =
            reconcile_views_with_provenance(&blocks, &mut tables, &spans, PAGE_H, &[vec![21]]);

        assert!(result.consumed.is_empty());
        assert_eq!(result.retained_ambiguous, vec![0]);
    }

    #[test]
    fn bracket_surplus_does_not_mask_unrelated_geometry_disagreement() {
        let mut owned = span("OWNED", 100.0, 120.0, 40.0, 8.0);
        owned.sequence = 31;
        let mut bracket = span("\u{f8ee}", 100.0, 130.0, 5.0, 8.0);
        bracket.sequence = 32;
        let mut neighboring = span("NEIGHBOR", 110.0, 130.0, 50.0, 8.0);
        neighboring.sequence = 33;
        let spans = vec![owned, bracket, neighboring];
        let blocks = vec![BlockView {
            bbox: (95.0, 650.0, 70.0, 35.0),
            text: "OWNED",
            type_label: "Body".to_string(),
        }];
        let mut tables = vec![Table::new(
            vec![(90.0, 200.0)],
            vec![(100.0, 160.0)],
            Flavor::Lattice,
        )];

        let result =
            reconcile_views_with_provenance(&blocks, &mut tables, &spans, PAGE_H, &[vec![31]]);

        assert!(result.consumed.is_empty());
        assert_eq!(result.retained_ambiguous, vec![0]);
    }

    #[test]
    fn bracket_surplus_can_exclude_span_uniquely_owned_by_neighbor() {
        let mut owned = span("OWNED", 100.0, 120.0, 40.0, 8.0);
        owned.sequence = 41;
        let mut bracket = span("\u{f8ee}", 100.0, 130.0, 5.0, 8.0);
        bracket.sequence = 42;
        let mut neighboring = span("NEIGHBOR", 110.0, 130.0, 50.0, 8.0);
        neighboring.sequence = 43;
        let spans = vec![owned, bracket, neighboring];
        let blocks = vec![
            BlockView {
                bbox: (95.0, 650.0, 70.0, 35.0),
                text: "OWNED",
                type_label: "Body".to_string(),
            },
            BlockView {
                bbox: (108.0, 650.0, 55.0, 15.0),
                text: "NEIGHBOR",
                type_label: "Body".to_string(),
            },
        ];
        let mut tables = vec![Table::new(
            vec![(90.0, 200.0)],
            vec![(100.0, 160.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_views_with_provenance(
            &blocks,
            &mut tables,
            &spans,
            PAGE_H,
            &[vec![41], vec![43]],
        );

        assert!(result
            .consumed
            .iter()
            .any(|consumed| consumed.block_index == 0));
    }

    #[test]
    fn exact_provenance_allows_overlapping_spans_owned_by_other_blocks() {
        let mut neighbor = span("Description", 100.0, 125.0, 40.0, 8.0);
        neighbor.sequence = 1;
        let mut category = span("Category", 100.0, 137.0, 30.0, 8.0);
        category.sequence = 2;
        let mut mishap = span("Mishap Result Criteria", 150.0, 125.0, 80.0, 8.0);
        mishap.sequence = 3;
        let spans = vec![neighbor, category, mishap];
        let blocks = vec![
            BlockView {
                // Multi-line block whose bbox also covers the neighboring
                // "Description" span from the other block.
                bbox: (95.0, 642.0, 140.0, 30.0),
                text: "Category Mishap Result Criteria",
                type_label: "Body".to_string(),
            },
            BlockView {
                bbox: (95.0, 654.0, 50.0, 18.0),
                text: "Description",
                type_label: "Body".to_string(),
            },
        ];
        let mut tables = vec![Table::new(
            vec![(90.0, 140.0), (140.0, 250.0)],
            vec![(110.0, 160.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_views_with_provenance(
            &blocks,
            &mut tables,
            &spans,
            PAGE_H,
            &[vec![2, 3], vec![1]],
        );

        assert_eq!(result.consumed.len(), 2, "both exact-provenance blocks consumed");
        assert!(result.retained_ambiguous.is_empty());
        assert!(tables[0].cells[0][0].text.contains("Description"));
        assert!(tables[0].cells[0][0].text.contains("Category"));
        assert_eq!(tables[0].cells[0][1].text, "Mishap Result Criteria");
    }

    /// A block outside every table region is untouched.
    #[test]
    fn blocks_outside_tables_are_untouched() {
        let spans = vec![span("A caption below the table", 100.0, 700.0, 150.0, 10.0)];
        let mut blocks = classify(&spans);
        let n = blocks.len();
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 160.0)],
            Flavor::Lattice,
        )];
        let before = tables[0].cells[0][0].text.clone();

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);

        assert!(result.consumed.is_empty());
        assert_eq!(blocks.len(), n);
        assert_eq!(tables[0].cells[0][0].text, before);
    }

    /// No tables: nothing happens at all.
    #[test]
    fn no_tables_no_change() {
        let spans = vec![span("Plain body text on a page", 100.0, 300.0, 150.0, 10.0)];
        let mut blocks = classify(&spans);
        let n = blocks.len();
        let result = reconcile_page(&mut blocks, &mut [], &spans, PAGE_H);
        assert!(result.consumed.is_empty());
        assert_eq!(blocks.len(), n);
    }

    /// A block whose spans cannot all be assigned to cells is retained
    /// unchanged (fail open), never partially consumed.
    #[test]
    fn ambiguous_assignment_fails_open() {
        // Span centroid lies inside the table bbox but outside every cell
        // row boundary (gap between rows).
        let spans = vec![span("ORPHAN RUN", 100.0, 131.0, 60.0, 8.0)];
        let mut blocks = classify(&spans);
        let n = blocks.len();
        assert!(n >= 1);
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0), (145.0, 175.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);

        assert!(result.consumed.is_empty());
        assert_eq!(blocks.len(), n, "fail-open retains the block");
        assert!(!result.retained_ambiguous.is_empty());
    }

    /// Character accounting: if the block text has characters no span
    /// provides, the block is retained.
    #[test]
    fn accounting_mismatch_fails_open() {
        let spans = vec![span("SHORT", 100.0, 110.0, 40.0, 10.0)];
        let mut blocks = classify(&spans);
        assert!(!blocks.is_empty());
        // Corrupt the block text so accounting cannot balance.
        blocks[0].text = "SHORT PLUS EXTRA TEXT".to_string();
        blocks[0].block_type = BlockType::Body;
        let n = blocks.len();
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);

        assert!(result.consumed.is_empty());
        assert_eq!(blocks.len(), n);
    }

    /// Equal character counts are insufficient: different characters must
    /// fail open so reconciliation can never authorize text deletion.
    #[test]
    fn same_length_character_mismatch_fails_open() {
        let spans = vec![span("TABLE DATA", 100.0, 110.0, 70.0, 10.0)];
        let mut blocks = classify(&spans);
        assert!(!blocks.is_empty());
        blocks[0].text = "TABLF DATA".to_string();
        let n = blocks.len();
        let mut tables = vec![Table::new(
            vec![(90.0, 400.0)],
            vec![(100.0, 130.0)],
            Flavor::Lattice,
        )];

        let result = reconcile_page(&mut blocks, &mut tables, &spans, PAGE_H);

        assert!(result.consumed.is_empty());
        assert_eq!(blocks.len(), n, "same-length mismatch must retain the block");
        assert!(!result.retained_ambiguous.is_empty());
    }
}

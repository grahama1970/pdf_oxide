//! Text-to-cell assignment with character-level splitting.
//!
//! Implements Camelot-style text assignment:
//! 1. Find row by vertical midpoint
//! 2. If character positions available, split text at column boundaries
//! 3. Otherwise, assign whole element to column with maximum overlap

use crate::tables::types::{BBox, CharPosition, ExtractConfig, Flavor, Table, TextElement};

const WATERMARK_PHRASES: [&str; 3] = [
    "This publication is available",
    "https://doi.org",
    "free of charge from",
];

/// Assign text elements to table cells with optional character-level splitting.
///
/// When `TextElement.chars` is present, splits text at column boundaries
/// (like Camelot's `split_textline()` using LTChar objects).
///
/// Returns a list of assignment errors (0.0 = perfect fit, >0 = spillover).
pub fn assign_text_to_cells(table: &mut Table, elements: &[TextElement]) -> Vec<f64> {
    let mut errors = Vec::with_capacity(elements.len());
    // Column-spanning cells: an element lying wholly inside a span goes to the
    // span's anchor cell intact instead of being split at the (absent) column
    // boundaries it crosses.
    let span_regions = table.span_regions();

    for elem in elements {
        let text = elem.text.trim();
        if text.is_empty() || is_watermark_text(text) {
            continue;
        }

        let y_mid = elem.y_mid();

        // Find row: y_mid must be between row.y0 (top) and row.y1 (bottom)
        let row_idx = match table
            .rows
            .iter()
            .position(|&(ry0, ry1)| y_mid >= ry0 && y_mid <= ry1)
        {
            Some(r) => r,
            None => continue,
        };

        if let Some((ar, ac)) = table.span_anchor_for(&span_regions, row_idx, elem.x0, elem.x1, 2.0)
        {
            errors.push(0.0);
            // Every distinct source element inside a span is conserved: no
            // duplicate folding here ("cc" and "c" are two elements).
            append_to_cell_verbatim(table, ar, ac, text);
            continue;
        }

        // If character positions available, split across columns
        if let Some(ref chars) = elem.chars {
            let split_errors = assign_with_char_splitting(table, elem, chars, row_idx);
            errors.extend(split_errors);
        } else {
            // Fallback: assign whole element to best-matching column
            if let Some((col_idx, error)) = assign_whole_element(table, elem, row_idx) {
                errors.push(error);
                append_to_cell(table, row_idx, col_idx, text);
            }
        }
    }

    merge_withdrawn_note_spanning_cells(table);
    table.consolidate_span_text();
    errors
}

/// Split text element across columns using character positions.
///
/// For each column boundary, finds characters whose center falls within
/// that column and assigns them to the corresponding cell.
fn assign_with_char_splitting(
    table: &mut Table,
    elem: &TextElement,
    chars: &[CharPosition],
    row_idx: usize,
) -> Vec<f64> {
    let mut errors = Vec::new();

    // Group characters by column
    let mut col_chars: Vec<Vec<&CharPosition>> = vec![Vec::new(); table.cols.len()];

    // Column of each glyph by its centre (None = outside every column).
    let mut glyph_col: Vec<Option<usize>> = Vec::with_capacity(chars.len());
    for ch in chars {
        let x_mid = ch.x_mid();
        // Find column containing this character's center
        let mut found = table.cols.iter().position(|&(cx0, cx1)| x_mid >= cx0 && x_mid <= cx1);
        // Column intervals are disjoint, so a glyph centered on a narrow
        // ruling-line gap between two columns matches no interval. Dropping it
        // loses real text, but assigning arbitrary out-of-grid glyphs to the
        // nearest column creates confident false cells. Keep only narrow
        // inter-column gap cases.
        if found.is_none() {
            found = nearest_column_for_narrow_gap(&table.cols, ch);
        }
        glyph_col.push(found);
    }

    // A word is never cut by a column boundary. A word is a maximal run of
    // non-whitespace glyphs with no geometric gap between neighbours (a gap wider
    // than 30% of the mean glyph width breaks the run, so two values set without a
    // space glyph stay separate). Glyphs already placed in a column move to the
    // column holding most of the word's placed glyphs (ties: leftmost). Glyphs the
    // out-of-grid guard left unplaced stay unplaced. Camelot's default
    // (split_text=False) also keeps a word whole; "DAEHCP" must not become
    // "DAEH" | "CP".
    let mut i = 0;
    while i < chars.len() {
        if chars[i].char.is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < chars.len() && !chars[i].char.is_whitespace() {
            let w = ((chars[i - 1].x1 - chars[i - 1].x0) + (chars[i].x1 - chars[i].x0)) / 2.0;
            if chars[i].x0 - chars[i - 1].x1 > 0.3 * w.max(0.0) {
                break;
            }
            i += 1;
        }
        let mut counts: Vec<usize> = vec![0; table.cols.len()];
        for c in glyph_col[start..i].iter().flatten() {
            counts[*c] += 1;
        }
        if let Some((best, _)) = counts
            .iter()
            .enumerate()
            .filter(|(_, n)| **n > 0)
            .max_by(|(ia, na), (ib, nb)| na.cmp(nb).then(ib.cmp(ia)))
        {
            for g in glyph_col[start..i].iter_mut() {
                if g.is_some() {
                    *g = Some(best);
                }
            }
        }
    }
    for (ch, col) in chars.iter().zip(glyph_col.iter()) {
        if let Some(c) = col {
            col_chars[*c].push(ch);
        }
    }

    // Assign text to each column that has characters
    for (col_idx, chars_in_col) in col_chars.iter().enumerate() {
        if chars_in_col.is_empty() {
            continue;
        }

        // Build text from characters in this column
        let text: String = chars_in_col.iter().map(|c| c.char).collect();
        let text = text.trim();
        if text.is_empty() {
            continue;
        }

        // Compute error based on character bounds vs cell bounds
        let char_x0 = chars_in_col
            .iter()
            .map(|c| c.x0)
            .fold(f64::INFINITY, f64::min);
        let char_x1 = chars_in_col
            .iter()
            .map(|c| c.x1)
            .fold(f64::NEG_INFINITY, f64::max);

        let pseudo_elem = TextElement {
            text: text.to_string(),
            x0: char_x0,
            y0: elem.y0,
            x1: char_x1,
            y1: elem.y1,
            font_size: elem.font_size,
            is_bold: elem.is_bold,
            chars: None,
        };

        let error = assignment_error(&pseudo_elem, table, row_idx, col_idx);
        errors.push(error);

        append_to_cell(table, row_idx, col_idx, text);
    }

    errors
}

fn nearest_column_for_narrow_gap(cols: &[(f64, f64)], ch: &CharPosition) -> Option<usize> {
    const MAX_RULING_GAP_POINTS: f64 = 3.0;

    if cols.len() < 2 {
        return None;
    }

    let x_mid = ch.x_mid();
    for (left_idx, window) in cols.windows(2).enumerate() {
        let left_edge = window[0].1;
        let right_edge = window[1].0;
        let gap_width = right_edge - left_edge;
        if gap_width <= 0.0 || gap_width > MAX_RULING_GAP_POINTS {
            continue;
        }
        if x_mid > left_edge && x_mid < right_edge {
            let right_idx = left_idx + 1;
            let left_distance = x_mid - left_edge;
            let right_distance = right_edge - x_mid;
            return Some(if left_distance <= right_distance {
                left_idx
            } else {
                right_idx
            });
        }
    }

    None
}

/// Assign whole element to column with maximum overlap (fallback mode).
fn assign_whole_element(table: &Table, elem: &TextElement, row_idx: usize) -> Option<(usize, f64)> {
    let mut best_col: Option<usize> = None;
    let mut best_ratio: f64 = 0.0;

    for (c, &(cx0, cx1)) in table.cols.iter().enumerate() {
        if cx0 <= elem.x1 && cx1 >= elem.x0 {
            let left = elem.x0.max(cx0);
            let right = elem.x1.min(cx1);
            let col_width = (cx1 - cx0).abs();
            if col_width > 0.0 {
                let ratio = (right - left).abs() / col_width;
                if ratio > best_ratio {
                    best_ratio = ratio;
                    best_col = Some(c);
                }
            }
        }
    }

    best_col.map(|col_idx| {
        let error = assignment_error(elem, table, row_idx, col_idx);
        (col_idx, error)
    })
}

/// Append text to a cell, joining with newline if cell already has content.
fn append_to_cell(table: &mut Table, row: usize, col: usize, text: &str) {
    let cell = &mut table.cells[row][col];
    if cell.text.is_empty() {
        cell.text = text.to_string();
    } else if should_skip_cell_append(&cell.text, text) {
        return;
    } else if should_replace_cell_text(&cell.text, text) {
        cell.text = text.to_string();
    } else {
        cell.text.push('\n');
        cell.text.push_str(text);
    }
}

/// Append text to a cell without the duplicate filter.
fn append_to_cell_verbatim(table: &mut Table, row: usize, col: usize, text: &str) {
    let cell = &mut table.cells[row][col];
    if !cell.text.is_empty() {
        cell.text.push('\n');
    }
    cell.text.push_str(text);
}

fn is_watermark_text(text: &str) -> bool {
    WATERMARK_PHRASES.iter().any(|phrase| text.contains(phrase))
}

fn compact_cell_text(text: &str) -> String {
    text.split_whitespace().collect::<String>().to_lowercase()
}

fn should_skip_cell_append(existing: &str, incoming: &str) -> bool {
    let incoming_compact = compact_cell_text(incoming);
    if incoming_compact.is_empty() {
        return true;
    }

    existing.lines().any(|line| {
        let line_compact = compact_cell_text(line);
        !line_compact.is_empty() && line_compact.contains(&incoming_compact)
    }) || compact_cell_text(existing).contains(&incoming_compact)
}

fn should_replace_cell_text(existing: &str, incoming: &str) -> bool {
    let mut lines = existing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(existing_line) = lines.next() else {
        return false;
    };
    if lines.next().is_some() {
        return false;
    }

    let existing_compact = compact_cell_text(existing_line);
    let incoming_compact = compact_cell_text(incoming);
    existing_compact.len() >= 4
        && incoming_compact.len() > existing_compact.len()
        && incoming_compact.starts_with(&existing_compact)
}

fn merge_withdrawn_note_spanning_cells(table: &mut Table) {
    if table.cols.len() < 2 {
        return;
    }

    for row in &mut table.cells {
        for col_idx in 0..row.len().saturating_sub(1) {
            let left = row[col_idx].text.trim();
            let right = row[col_idx + 1].text.trim();
            if !is_withdrawn_note_lead(left) || !is_withdrawn_note_continuation(right) {
                continue;
            }

            row[col_idx].text = repair_withdrawn_note_join_artifacts(&join_cell_text(left, right));
            row[col_idx + 1].text.clear();
        }
    }
}

fn is_withdrawn_note_lead(text: &str) -> bool {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.starts_with("W:")
        && (compact.contains("Incorporated into") || compact.contains("Moved to"))
}

fn is_withdrawn_note_continuation(text: &str) -> bool {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    !compact.is_empty() && compact != "√"
}

fn join_cell_text(left: &str, right: &str) -> String {
    [left, right]
        .iter()
        .flat_map(|part| part.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

fn repair_withdrawn_note_join_artifacts(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut repaired = Vec::with_capacity(words.len());
    for (index, word) in words.iter().enumerate() {
        if word.eq_ignore_ascii_case("a")
            && words
                .get(index + 1)
                .is_some_and(|next| next.eq_ignore_ascii_case("and"))
            && index > 0
            && looks_like_control_reference(words[index - 1])
        {
            continue;
        }
        repaired.push(*word);
    }
    repaired.join(" ")
}

fn looks_like_control_reference(text: &str) -> bool {
    let trimmed = text.trim_matches(|ch: char| matches!(ch, ',' | ';' | '.'));
    let Some((family, suffix)) = trimmed.split_once('-') else {
        return false;
    };
    family
        .chars()
        .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
        && suffix.chars().any(|ch| ch.is_ascii_digit())
}

/// Calculate how much a text element spills outside its assigned cell.
fn assignment_error(elem: &TextElement, table: &Table, row: usize, col: usize) -> f64 {
    let (ry0, ry1) = table.rows[row];
    let (cx0, cx1) = table.cols[col];

    let y_top_spill = (ry0 - elem.y0).max(0.0);
    let y_bot_spill = (elem.y1 - ry1).max(0.0);
    let x_left_spill = (cx0 - elem.x0).max(0.0);
    let x_right_spill = (elem.x1 - cx1).max(0.0);

    let w = elem.width().max(1.0);
    let h = elem.height().max(1.0);
    let area = w * h;

    let spill = (w * (y_top_spill + y_bot_spill)) + (h * (x_left_spill + x_right_spill));
    spill / area
}

/// Compute overall accuracy from assignment errors.
pub fn compute_accuracy(errors: &[f64]) -> f64 {
    if errors.is_empty() {
        return 100.0;
    }
    let mean_error: f64 = errors.iter().sum::<f64>() / errors.len() as f64;
    100.0 * (1.0 - mean_error).max(0.0)
}

#[derive(Debug, Clone)]
struct DefinitionPair {
    term: String,
    definition: String,
    bbox: BBox,
}

/// Extract a borderless two-column definition list as a single shared table.
pub fn extract_definition_list_table(
    elements: &[TextElement],
    page_width: f64,
    _page_height: f64,
    config: &ExtractConfig,
) -> Option<Table> {
    let x_mid = page_width * config.definition_list_column_ratio;
    let row_tol = config.definition_list_row_tol.max(0.5);

    let mut filtered: Vec<&TextElement> = elements
        .iter()
        .filter(|elem| should_keep_for_definition_list(elem, page_width))
        .collect();
    filtered.sort_by(|a, b| {
        a.y0.partial_cmp(&b.y0)
            .unwrap()
            .then_with(|| a.x0.partial_cmp(&b.x0).unwrap())
    });

    let rows = group_definition_rows(&filtered, row_tol);
    let pairs = collect_definition_pairs(&rows, x_mid)?;

    let mut left_x0 = f64::INFINITY;
    let mut left_x1 = f64::NEG_INFINITY;
    let mut right_x0 = f64::INFINITY;
    let mut right_x1 = f64::NEG_INFINITY;
    let mut table_bbox: Option<BBox> = None;

    for pair in &pairs {
        table_bbox = Some(match table_bbox {
            Some(bbox) => bbox.union(&pair.bbox),
            None => pair.bbox,
        });
    }

    for row in &rows {
        for elem in row {
            if elem.x0 < x_mid {
                left_x0 = left_x0.min(elem.x0);
                left_x1 = left_x1.max(elem.x1.min(x_mid));
            } else {
                right_x0 = right_x0.min(elem.x0.max(x_mid));
                right_x1 = right_x1.max(elem.x1);
            }
        }
    }

    let bbox = table_bbox?;
    let left_col = (
        if left_x0.is_finite() {
            left_x0
        } else {
            bbox.x0
        },
        if left_x1.is_finite() && left_x1 > left_x0 {
            left_x1
        } else {
            x_mid.max(bbox.x0)
        },
    );
    let right_col = (
        if right_x0.is_finite() && right_x0 > left_col.1 {
            right_x0
        } else {
            left_col.1
        },
        if right_x1.is_finite() {
            right_x1
        } else {
            bbox.x1
        },
    );

    let row_bounds: Vec<(f64, f64)> = pairs
        .iter()
        .map(|pair| (pair.bbox.y0, pair.bbox.y1.max(pair.bbox.y0 + 1.0)))
        .collect();
    let mut table = Table::new(vec![left_col, right_col], row_bounds, Flavor::Stream);
    for (row_idx, pair) in pairs.iter().enumerate() {
        table.cells[row_idx][0].text = pair.term.clone();
        table.cells[row_idx][1].text = pair.definition.clone();
    }
    table.set_border();
    table.accuracy = 100.0;
    table.compute_whitespace();
    Some(table)
}

fn should_keep_for_definition_list(elem: &TextElement, page_width: f64) -> bool {
    let text = elem.text.trim();
    if text.is_empty() {
        return false;
    }
    if WATERMARK_PHRASES.iter().any(|phrase| text.contains(phrase)) {
        return false;
    }

    !(elem.x1 <= page_width * 0.05 && text.chars().count() <= 5)
}

fn group_definition_rows<'a>(
    elements: &'a [&'a TextElement],
    row_tol: f64,
) -> Vec<Vec<&'a TextElement>> {
    let mut rows: Vec<Vec<&TextElement>> = Vec::new();
    let mut current_row: Vec<&TextElement> = Vec::new();
    let mut current_y = None;

    for &elem in elements {
        match current_y {
            None => {
                current_y = Some(elem.y0);
                current_row.push(elem);
            },
            Some(y0) if (elem.y0 - y0).abs() <= row_tol => {
                current_row.push(elem);
            },
            Some(_) => {
                current_row.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap());
                rows.push(current_row);
                current_row = vec![elem];
                current_y = Some(elem.y0);
            },
        }
    }

    if !current_row.is_empty() {
        current_row.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap());
        rows.push(current_row);
    }

    rows
}

fn collect_definition_pairs(rows: &[Vec<&TextElement>], x_mid: f64) -> Option<Vec<DefinitionPair>> {
    let mut pairs = Vec::new();
    let mut current_term: Option<String> = None;
    let mut current_definition: Vec<String> = Vec::new();
    let mut current_bbox: Option<BBox> = None;

    for row in rows {
        let (left, right): (Vec<_>, Vec<_>) = row.iter().copied().partition(|elem| elem.x0 < x_mid);
        let left_text = join_row_text(&left);
        let right_text = join_row_text(&right);
        let row_bbox = union_row_bbox(row);

        if current_term.is_some() && is_citation_row(&left_text, &right_text) {
            push_definition_part(
                &mut current_definition,
                citation_payload(&left_text, &right_text),
            );
            current_bbox = Some(merge_bbox(current_bbox, row_bbox));
            continue;
        }

        if !left_text.is_empty() && starts_new_definition_term(&left, &left_text) {
            flush_pair(
                &mut pairs,
                current_term.take(),
                &mut current_definition,
                current_bbox.take(),
            );
            current_term = Some(left_text);
            current_bbox = Some(row_bbox);
            if !right_text.is_empty() {
                push_definition_part(&mut current_definition, right_text);
            }
            continue;
        }

        if current_term.is_some() {
            if !right_text.is_empty() {
                push_definition_part(&mut current_definition, right_text);
            }
            if !left_text.is_empty() {
                push_definition_part(&mut current_definition, left_text);
            }
            current_bbox = Some(merge_bbox(current_bbox, row_bbox));
        }
    }

    flush_pair(&mut pairs, current_term.take(), &mut current_definition, current_bbox.take());

    if pairs.is_empty() {
        None
    } else {
        Some(pairs)
    }
}

fn starts_new_definition_term(left: &[&TextElement], left_text: &str) -> bool {
    let short_term = left_text.chars().count() < 40;
    left.iter().any(|elem| elem.is_bold) || short_term
}

fn is_citation_row(left_text: &str, right_text: &str) -> bool {
    if left_text.is_empty() {
        return false;
    }
    if !is_bracket_citation(left_text) {
        return false;
    }
    right_text.is_empty() || !right_text.contains('|')
}

fn citation_payload(left_text: &str, right_text: &str) -> String {
    if right_text.is_empty() {
        left_text.to_string()
    } else {
        format!("{left_text} {right_text}")
    }
}

fn is_bracket_citation(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 3
}

fn join_row_text(elements: &[&TextElement]) -> String {
    elements
        .iter()
        .map(|elem| elem.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn union_row_bbox(row: &[&TextElement]) -> BBox {
    row.iter().fold(
        BBox::new(f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY),
        |bbox, elem| {
            BBox::new(
                bbox.x0.min(elem.x0),
                bbox.y0.min(elem.y0),
                bbox.x1.max(elem.x1),
                bbox.y1.max(elem.y1),
            )
        },
    )
}

fn merge_bbox(existing: Option<BBox>, next: BBox) -> BBox {
    match existing {
        Some(bbox) => bbox.union(&next),
        None => next,
    }
}

fn push_definition_part(parts: &mut Vec<String>, text: impl Into<String>) {
    let text = text.into();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
}

fn flush_pair(
    pairs: &mut Vec<DefinitionPair>,
    term: Option<String>,
    definition_parts: &mut Vec<String>,
    bbox: Option<BBox>,
) {
    let Some(term) = term else {
        definition_parts.clear();
        return;
    };
    let definition = definition_parts.join(" ").trim().to_string();
    definition_parts.clear();
    if definition.is_empty() {
        return;
    }
    if let Some(bbox) = bbox {
        pairs.push(DefinitionPair {
            term,
            definition,
            bbox,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::types::Flavor;

    fn make_table() -> Table {
        Table::new(
            vec![(0.0, 100.0), (100.0, 200.0)],
            vec![(0.0, 50.0), (50.0, 100.0)],
            Flavor::Stream,
        )
    }

    #[test]
    fn assign_centered_element() {
        let mut table = make_table();
        let elements = vec![TextElement {
            text: "hello".into(),
            x0: 10.0,
            y0: 10.0,
            x1: 80.0,
            y1: 30.0,
            font_size: 12.0,
            chars: None,
            is_bold: false,
        }];
        let errors = assign_text_to_cells(&mut table, &elements);
        assert_eq!(table.cells[0][0].text, "hello");
        assert!(errors[0] < 0.01);
    }

    #[test]
    fn assign_to_second_column() {
        let mut table = make_table();
        let elements = vec![TextElement {
            text: "world".into(),
            x0: 120.0,
            y0: 60.0,
            x1: 180.0,
            y1: 80.0,
            font_size: 12.0,
            chars: None,
            is_bold: false,
        }];
        let errors = assign_text_to_cells(&mut table, &elements);
        assert_eq!(table.cells[1][1].text, "world");
        assert!(errors[0] < 0.01);
    }

    #[test]
    fn skip_empty_text() {
        let mut table = make_table();
        let elements = vec![TextElement {
            text: "   ".into(),
            x0: 10.0,
            y0: 10.0,
            x1: 80.0,
            y1: 30.0,
            font_size: 12.0,
            chars: None,
            is_bold: false,
        }];
        let errors = assign_text_to_cells(&mut table, &elements);
        assert!(errors.is_empty());
        assert!(table.cells[0][0].text.is_empty());
    }

    #[test]
    fn multiple_elements_same_cell() {
        let mut table = make_table();
        let elements = vec![
            TextElement {
                text: "line1".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 80.0,
                y1: 20.0,
                font_size: 12.0,
                chars: None,
                is_bold: false,
            },
            TextElement {
                text: "line2".into(),
                x0: 10.0,
                y0: 25.0,
                x1: 80.0,
                y1: 35.0,
                font_size: 12.0,
                chars: None,
                is_bold: false,
            },
        ];
        assign_text_to_cells(&mut table, &elements);
        assert_eq!(table.cells[0][0].text, "line1\nline2");
    }

    #[test]
    fn split_text_across_columns() {
        let mut table = make_table();
        // Text "A B" spans both columns: word 'A' in col 0, word 'B' in col 1
        let elements = vec![TextElement {
            text: "A B".into(),
            x0: 50.0,
            y0: 10.0,
            x1: 150.0,
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(vec![
                CharPosition {
                    char: 'A',
                    x0: 50.0,
                    x1: 90.0,
                }, // center=70, in col 0
                CharPosition {
                    char: ' ',
                    x0: 90.0,
                    x1: 110.0,
                },
                CharPosition {
                    char: 'B',
                    x0: 110.0,
                    x1: 150.0,
                }, // center=130, in col 1
            ]),
        }];
        let errors = assign_text_to_cells(&mut table, &elements);

        assert_eq!(table.cells[0][0].text, "A", "col 0 should have 'A'");
        assert_eq!(table.cells[0][1].text, "B", "col 1 should have 'B'");
        assert_eq!(errors.len(), 2, "should have 2 assignments");
    }

    #[test]
    fn word_crossing_column_boundary_stays_whole() {
        // "DAEHCP" (MIL-STD-882E acronym list): the word's tail crosses the column
        // boundary; it must stay one cell value, not "DAEH" | "CP".
        let mut table = make_table();
        let xs = [(60.0, 72.0), (72.0, 84.0), (84.0, 96.0), (96.0, 108.0), (108.0, 120.0), (120.0, 132.0)];
        let word: Vec<CharPosition> = "DAEHCP"
            .chars()
            .zip(xs.iter())
            .map(|(c, &(x0, x1))| CharPosition { char: c, x0, x1 })
            .collect();
        let elements = vec![TextElement {
            text: "DAEHCP".into(),
            x0: 60.0,
            y0: 10.0,
            x1: 132.0,
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(word),
        }];
        assign_text_to_cells(&mut table, &elements);
        assert_eq!(table.cells[0][0].text, "DAEHCP");
        assert!(table.cells[0][1].text.is_empty());
    }

    fn elem(text: &str, glyphs: &[(char, f64, f64)]) -> TextElement {
        TextElement {
            text: text.into(),
            x0: glyphs.first().map(|g| g.1).unwrap_or(0.0),
            y0: 10.0,
            x1: glyphs.last().map(|g| g.2).unwrap_or(0.0),
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(glyphs.iter().map(|&(c, x0, x1)| CharPosition { char: c, x0, x1 }).collect()),
        }
    }

    #[test]
    fn out_of_grid_glyphs_in_a_word_stay_excluded() {
        // Columns (0,50) and (150,200): the word "XAB" has X (centre 44) in col 0 and
        // A, B (centres 52, 60) in the wide gutter. The guard drops A and B; the word
        // pass must not pull them into col 0.
        let mut table =
            Table::new(vec![(0.0, 50.0), (150.0, 200.0)], vec![(0.0, 50.0)], Flavor::Stream);
        // Contiguous glyphs (no gap), so A and B are in the same run as the placed X.
        let e = elem("XAB", &[('X', 40.0, 48.0), ('A', 48.0, 56.0), ('B', 56.0, 64.0)]);
        assign_text_to_cells(&mut table, &[e]);
        assert_eq!(table.cells[0][0].text, "X");
        assert!(table.cells[0][1].text.is_empty());
    }

    #[test]
    fn two_numbers_without_space_but_with_gap_stay_separate() {
        let mut table = make_table();
        let e = elem("1234", &[('1', 80.0, 86.0), ('2', 86.0, 92.0), ('3', 120.0, 126.0), ('4', 126.0, 132.0)]);
        assign_text_to_cells(&mut table, &[e]);
        assert_eq!(table.cells[0][0].text, "12");
        assert_eq!(table.cells[0][1].text, "34");
    }

    #[test]
    fn right_aligned_value_crossing_left_boundary_goes_to_its_column() {
        // "12345" right-aligned in col 1; its first glyph's centre lies in col 0.
        let mut table = make_table();
        let e = elem(
            "12345",
            &[('1', 94.0, 102.0), ('2', 102.0, 110.0), ('3', 110.0, 118.0), ('4', 118.0, 126.0), ('5', 126.0, 134.0)],
        );
        assign_text_to_cells(&mut table, &[e]);
        assert!(table.cells[0][0].text.is_empty());
        assert_eq!(table.cells[0][1].text, "12345");
    }

    #[test]
    fn split_text_all_in_one_column() {
        let mut table = make_table();
        // Text "AB" where both chars are in column 0
        let elements = vec![TextElement {
            text: "AB".into(),
            x0: 10.0,
            y0: 10.0,
            x1: 80.0,
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(vec![
                CharPosition {
                    char: 'A',
                    x0: 10.0,
                    x1: 40.0,
                }, // center=25
                CharPosition {
                    char: 'B',
                    x0: 45.0,
                    x1: 80.0,
                }, // center=62.5
            ]),
        }];
        assign_text_to_cells(&mut table, &elements);

        assert_eq!(table.cells[0][0].text, "AB");
        assert!(table.cells[0][1].text.is_empty());
    }

    #[test]
    fn gap_glyph_in_wide_gutter_is_not_forced_into_nearest_column() {
        let mut table =
            Table::new(vec![(0.0, 50.0), (150.0, 200.0)], vec![(0.0, 50.0)], Flavor::Stream);
        let elements = vec![TextElement {
            text: "X".into(),
            x0: 96.0,
            y0: 10.0,
            x1: 104.0,
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(vec![CharPosition {
                char: 'X',
                x0: 96.0,
                x1: 104.0,
            }]),
        }];

        let errors = assign_text_to_cells(&mut table, &elements);

        assert!(errors.is_empty());
        assert!(table.cells[0][0].text.is_empty());
        assert!(table.cells[0][1].text.is_empty());
    }

    #[test]
    fn gap_glyph_inside_narrow_ruling_gap_is_retained() {
        let mut table =
            Table::new(vec![(0.0, 50.0), (52.0, 100.0)], vec![(0.0, 50.0)], Flavor::Stream);
        let elements = vec![TextElement {
            text: "p".into(),
            x0: 49.2,
            y0: 10.0,
            x1: 52.0,
            y1: 30.0,
            font_size: 12.0,
            is_bold: false,
            chars: Some(vec![CharPosition {
                char: 'p',
                x0: 49.2,
                x1: 52.0,
            }]),
        }];

        let errors = assign_text_to_cells(&mut table, &elements);

        assert_eq!(table.cells[0][0].text, "p");
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn duplicate_overlapping_cell_text_is_not_appended_twice() {
        let mut table = make_table();
        let elements = vec![
            TextElement {
                text: "AC-4(32)".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 45.0,
                y1: 20.0,
                font_size: 9.0,
                is_bold: false,
                chars: None,
            },
            TextElement {
                text: "AC-4(32)".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 45.0,
                y1: 20.0,
                font_size: 9.0,
                is_bold: false,
                chars: None,
            },
        ];

        assign_text_to_cells(&mut table, &elements);

        assert_eq!(table.cells[0][0].text, "AC-4(32)");
    }

    #[test]
    fn overlapping_prefix_fragment_is_replaced_by_complete_run() {
        let mut table = make_table();
        let elements = vec![
            TextElement {
                text: "PROCE".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 35.0,
                y1: 20.0,
                font_size: 7.0,
                is_bold: false,
                chars: None,
            },
            TextElement {
                text: "PROCESS REQUIREMENTS FOR INFORMATION TRANSFER".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 95.0,
                y1: 20.0,
                font_size: 7.0,
                is_bold: false,
                chars: None,
            },
        ];

        assign_text_to_cells(&mut table, &elements);

        assert_eq!(table.cells[0][0].text, "PROCESS REQUIREMENTS FOR INFORMATION TRANSFER");
    }

    #[test]
    fn nist_watermark_text_is_not_assigned_to_table_cells() {
        let mut table = make_table();
        let elements = vec![TextElement {
            text: "This publication is available free of charge from:".into(),
            x0: 10.0,
            y0: 10.0,
            x1: 95.0,
            y1: 20.0,
            font_size: 9.0,
            is_bold: false,
            chars: None,
        }];

        assign_text_to_cells(&mut table, &elements);

        assert!(table.cells[0][0].text.is_empty());
        assert!(table.cells[0][1].text.is_empty());
    }

    #[test]
    fn withdrawn_note_spanning_cells_are_merged() {
        let mut table = Table::new(
            vec![(0.0, 80.0), (80.0, 300.0), (300.0, 420.0), (420.0, 520.0)],
            vec![(0.0, 50.0)],
            Flavor::Stream,
        );
        table.cells[0][0].text = "PE-3(6)".into();
        table.cells[0][1].text = "FACILITY PENETRATION TESTING".into();
        table.cells[0][2].text = "W: Incorporated into".into();
        table.cells[0][3].text = "CA-8.".into();

        merge_withdrawn_note_spanning_cells(&mut table);

        assert_eq!(table.cells[0][2].text, "W: Incorporated into CA-8.");
        assert!(table.cells[0][3].text.is_empty());
    }

    #[test]
    fn withdrawn_note_merge_removes_stray_split_article() {
        let mut table = Table::new(
            vec![(0.0, 80.0), (80.0, 300.0), (300.0, 420.0), (420.0, 520.0)],
            vec![(0.0, 50.0)],
            Flavor::Stream,
        );
        table.cells[0][0].text = "SA-6".into();
        table.cells[0][1].text = "Software Usage Restrictions".into();
        table.cells[0][2].text = "W: Incorporated into".into();
        table.cells[0][3].text = "CM-10 a\nand SI-7.".into();

        merge_withdrawn_note_spanning_cells(&mut table);

        assert_eq!(table.cells[0][2].text, "W: Incorporated into CM-10 and SI-7.");
        assert!(table.cells[0][3].text.is_empty());
    }

    #[test]
    fn definition_list_extracts_rows() {
        let config = ExtractConfig {
            strategy: crate::tables::types::Strategy::DefinitionList,
            definition_list_column_ratio: 0.35,
            ..Default::default()
        };
        let elements = vec![
            TextElement {
                text: "Access Control".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 140.0,
                y1: 24.0,
                font_size: 12.0,
                is_bold: true,
                chars: None,
            },
            TextElement {
                text: "Limits system access".into(),
                x0: 220.0,
                y0: 10.0,
                x1: 420.0,
                y1: 24.0,
                font_size: 12.0,
                is_bold: false,
                chars: None,
            },
            TextElement {
                text: "Audit".into(),
                x0: 10.0,
                y0: 40.0,
                x1: 80.0,
                y1: 54.0,
                font_size: 12.0,
                is_bold: true,
                chars: None,
            },
            TextElement {
                text: "Events recorded".into(),
                x0: 220.0,
                y0: 40.0,
                x1: 390.0,
                y1: 54.0,
                font_size: 12.0,
                is_bold: false,
                chars: None,
            },
        ];

        let table = extract_definition_list_table(&elements, 600.0, 800.0, &config).unwrap();
        assert_eq!(table.num_rows(), 2);
        assert_eq!(table.cells[0][0].text, "Access Control");
        assert_eq!(table.cells[0][1].text, "Limits system access");
    }

    #[test]
    fn definition_list_merges_citation_rows() {
        let config = ExtractConfig {
            strategy: crate::tables::types::Strategy::DefinitionList,
            definition_list_column_ratio: 0.35,
            ..Default::default()
        };
        let elements = vec![
            TextElement {
                text: "Access Control".into(),
                x0: 10.0,
                y0: 10.0,
                x1: 140.0,
                y1: 24.0,
                font_size: 12.0,
                is_bold: true,
                chars: None,
            },
            TextElement {
                text: "Limits system access".into(),
                x0: 220.0,
                y0: 10.0,
                x1: 420.0,
                y1: 24.0,
                font_size: 12.0,
                is_bold: false,
                chars: None,
            },
            TextElement {
                text: "[ SP 800-128 ]".into(),
                x0: 12.0,
                y0: 26.0,
                x1: 110.0,
                y1: 38.0,
                font_size: 12.0,
                is_bold: false,
                chars: None,
            },
        ];

        let table = extract_definition_list_table(&elements, 600.0, 800.0, &config).unwrap();
        assert_eq!(table.num_rows(), 1);
        assert!(table.cells[0][1].text.contains("[ SP 800-128 ]"));
    }

    #[test]
    fn accuracy_perfect() {
        assert!((compute_accuracy(&[0.0, 0.0, 0.0]) - 100.0).abs() < 0.01);
    }

    #[test]
    fn accuracy_with_errors() {
        let acc = compute_accuracy(&[0.1, 0.1, 0.1]);
        assert!((acc - 90.0).abs() < 0.01);
    }
}

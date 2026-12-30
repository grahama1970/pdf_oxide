//! Table extraction from PDF pages.
//!
//! Two extraction flavors:
//! - **Lattice**: Detects tables from ruled lines in rendered page images.
//!   Best for tables with visible borders/gridlines.
//! - **Stream**: Detects tables from text element positions using the
//!   Nurminen algorithm. Best for borderless tables.
//!
//! Algorithms are based on Camelot's proven approaches, reimplemented in
//! pure Rust with improvements:
//! - No OpenCV or Ghostscript dependencies
//! - Adaptive thresholds instead of hardcoded magic numbers
//! - Phantom table filtering
//! - Multi-page strategy caching

pub mod lattice;
pub mod stream;
pub mod text_assign;
pub mod types;

pub use types::{
    BBox, Cell, CharPosition, ExtractConfig, Flavor, MergedRegion, Segment, Strategy, Table,
    TextElement,
};

use crate::document::PdfDocument;

/// Extract tables from a PDF document.
///
/// Processes the specified pages (or all pages if `config.pages` is None)
/// using the configured flavor (Lattice or Stream).
///
/// Returns tables sorted by (page, y-position).
pub fn extract_tables(doc: &mut PdfDocument, config: &ExtractConfig) -> crate::Result<Vec<Table>> {
    let page_count = doc.page_count()?;
    let pages: Vec<usize> = match &config.pages {
        Some(p) => p.iter().filter(|&&p| p < page_count).cloned().collect(),
        None => (0..page_count).collect(),
    };

    let mut all_tables = Vec::new();

    for &page_num in &pages {
        let page_tables = extract_page(doc, page_num, config)?;
        for (i, mut table) in page_tables.into_iter().enumerate() {
            table.page = page_num;
            table.order = i;
            all_tables.push(table);
        }
    }

    Ok(all_tables)
}

/// Extract tables from a single page.
fn extract_page(
    doc: &mut PdfDocument,
    page_num: usize,
    config: &ExtractConfig,
) -> crate::Result<Vec<Table>> {
    // Get page dimensions from media box
    // Rect has {x, y, width, height} where (x,y) is the origin
    let page_info = doc.get_page_info(page_num)?;
    let mb = page_info.media_box;
    let page_width = mb.width as f64;
    let page_height = mb.height as f64;
    let mb_x0 = mb.x as f64;
    let mb_y0 = mb.y as f64;

    // Extract text spans
    let spans = doc.extract_spans(page_num)?;

    // Extract characters for precise column splitting (Camelot LTChar equivalent)
    let chars = doc.extract_chars(page_num).unwrap_or_default();

    // Convert spans to TextElements with character-level positions.
    let elements: Vec<TextElement> = spans
        .iter()
        .map(|span| {
            let ox = span.bbox.x as f64;
            let oy = span.bbox.y as f64;
            let ow = span.bbox.width as f64;
            let oh = span.bbox.height as f64;

            // Normalize to (0,0)-based coords and convert to top-left origin.
            let x0 = ox - mb_x0;
            let x1 = ox - mb_x0 + ow;
            let y0_top = page_height - (oy - mb_y0) - oh;
            let y1_bottom = page_height - (oy - mb_y0);

            // Match chars back to the span so stream extraction can split cells precisely.
            let span_chars: Vec<CharPosition> = chars
                .iter()
                .filter(|ch| {
                    let ch_cx = (ch.bbox.x + ch.bbox.width / 2.0) as f64;
                    let ch_cy = (ch.bbox.y + ch.bbox.height / 2.0) as f64;
                    ch_cx >= ox - 1.0
                        && ch_cx <= ox + ow + 1.0
                        && ch_cy >= oy - 1.0
                        && ch_cy <= oy + oh + 1.0
                })
                .map(|ch| {
                    let cx0 = ch.bbox.x as f64 - mb_x0;
                    let cx1 = (ch.bbox.x + ch.bbox.width) as f64 - mb_x0;
                    CharPosition {
                        char: ch.char,
                        x0: cx0,
                        x1: cx1,
                    }
                })
                .collect();

            TextElement {
                text: span.text.clone(),
                x0,
                y0: y0_top,
                x1,
                y1: y1_bottom,
                font_size: span.font_size as f64,
                is_bold: span.font_weight.is_bold(),
                chars: if span_chars.is_empty() {
                    None
                } else {
                    Some(span_chars)
                },
            }
        })
        .filter(TextElement::is_placed)
        .collect();

    if config.strategy == Strategy::DefinitionList {
        return Ok(text_assign::extract_definition_list_table(
            &elements,
            page_width,
            page_height,
            config,
        )
        .into_iter()
        .collect());
    }

    match config.flavor {
        Flavor::Stream => Ok(stream::extract_stream(&elements, page_width, page_height, config)),
        Flavor::Lattice => {
            // Try vector path-based detection first (more accurate than rendering)
            let paths = doc.extract_paths(page_num).unwrap_or_default();
            let (h_segs, v_segs) = lattice::paths_to_segments(&paths, page_height, 5.0);

            // Horizontal-rule-delimited tables (for example booktabs) may
            // contain only a few vertical rules. Detect their full geometric
            // regions alongside lattice so a tiny lattice fragment cannot
            // prevent recovery of the real table.
            let ruled_tables = lattice::extract_ruled_regions_from_paths(
                &h_segs,
                &v_segs,
                &elements,
                page_width,
                config,
            );

            if h_segs.len() >= 2 && v_segs.len() >= 2 {
                let lattice_tables = lattice::extract_lattice_from_paths(
                    &h_segs,
                    &v_segs,
                    &elements,
                    page_width,
                    page_height,
                    config,
                );
                let tables = merge_lattice_and_ruled(lattice_tables, ruled_tables.clone());
                if !tables.is_empty() {
                    return Ok(augment_boxed_frames_with_stream(
                        tables,
                        &elements,
                        page_width,
                        page_height,
                        config,
                    ));
                }
            }

            if !ruled_tables.is_empty() {
                return Ok(ruled_tables);
            }

            // Hybrid fallback: if we have horizontal lines but no vertical lines,
            // this is likely a "row-separated" table (common in government docs).
            // Try stream detection instead.
            if h_segs.len() >= 2 && v_segs.len() < 2 {
                log::debug!(
                    "Page {}: {} h_segs, {} v_segs - trying stream for row-separated table",
                    page_num,
                    h_segs.len(),
                    v_segs.len()
                );
                let stream_tables =
                    stream::extract_stream(&elements, page_width, page_height, config);
                if !stream_tables.is_empty() {
                    return Ok(stream_tables);
                }
            }

            // Fall back to image-based detection
            #[cfg(feature = "rendering")]
            {
                use crate::rendering::{render_page, RenderOptions};

                let opts = RenderOptions::with_dpi(300);
                match render_page(doc, page_num, &opts) {
                    Ok(rendered) => {
                        match image::load_from_memory(rendered.as_bytes()) {
                            Ok(img) => {
                                let gray = img.to_luma8();
                                let tables = lattice::extract_lattice(
                                    &gray,
                                    &elements,
                                    page_width,
                                    page_height,
                                    config,
                                );
                                // Final fallback to stream if image-based also fails
                                if tables.is_empty() {
                                    return Ok(stream::extract_stream(
                                        &elements,
                                        page_width,
                                        page_height,
                                        config,
                                    ));
                                }
                                Ok(tables)
                            },
                            Err(_) => Ok(stream::extract_stream(
                                &elements,
                                page_width,
                                page_height,
                                config,
                            )),
                        }
                    },
                    Err(_) => {
                        Ok(stream::extract_stream(&elements, page_width, page_height, config))
                    },
                }
            }
            #[cfg(not(feature = "rendering"))]
            {
                log::warn!(
                    "Lattice extraction requires 'rendering' feature; falling back to stream"
                );
                Ok(stream::extract_stream(&elements, page_width, page_height, config))
            }
        },
    }
}

/// A page whose only ruled tables are 1x1 boxes (a framed figure or note) can
/// still hold a borderless table elsewhere; returning just the frames loses it.
/// Run the stream detector too and keep stream tables that do not overlap a frame.
fn augment_boxed_frames_with_stream(
    mut tables: Vec<Table>,
    elements: &[TextElement],
    page_width: f64,
    page_height: f64,
    config: &ExtractConfig,
) -> Vec<Table> {
    if tables.is_empty() || !tables.iter().all(|t| t.num_rows() == 1 && t.num_cols() == 1) {
        return tables;
    }
    let frames: Vec<BBox> = tables.iter().filter_map(table_bbox).collect();
    for stream_table in stream::extract_stream(elements, page_width, page_height, config) {
        let Some(sb) = table_bbox(&stream_table) else {
            continue;
        };
        let overlaps_frame = frames
            .iter()
            .any(|f| intersection_area(sb, *f) / bbox_area(sb).min(bbox_area(*f)).max(1.0) > 0.10);
        if !overlaps_frame {
            tables.push(stream_table);
        }
    }
    tables.sort_by(|a, b| {
        let ay = a.rows.first().map(|row| row.0).unwrap_or(f64::INFINITY);
        let by = b.rows.first().map(|row| row.0).unwrap_or(f64::INFINITY);
        ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
    });
    tables
}

fn table_bbox(table: &Table) -> Option<BBox> {
    Some(BBox::new(
        table.cols.first()?.0,
        table.rows.first()?.0,
        table.cols.last()?.1,
        table.rows.last()?.1,
    ))
}

fn intersection_area(a: BBox, b: BBox) -> f64 {
    let width = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let height = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    width * height
}

fn bbox_area(bbox: BBox) -> f64 {
    bbox.width().max(0.0) * bbox.height().max(0.0)
}

/// Prefer a complete lattice grid when it covers the ruled region. Otherwise
/// retain the larger horizontal-rule region and suppress lattice fragments it
/// geometrically contains, preventing duplicate table output.
fn merge_lattice_and_ruled(lattice_tables: Vec<Table>, ruled_tables: Vec<Table>) -> Vec<Table> {
    let mut accepted_ruled = Vec::new();
    for ruled in ruled_tables {
        let Some(ruled_bbox) = table_bbox(&ruled) else {
            continue;
        };
        let covered_by_lattice = lattice_tables.iter().any(|lattice| {
            // A partial outer border can produce a 1x1 lattice whose bbox is
            // the whole table. Only a lattice that is a real grid on both axes
            // (rows and cols >= 2) may supersede the ruled reconstruction;
            // 1xN and Nx1 strip fragments are exactly the same bug class.
            lattice.num_rows() >= 2
                && lattice.num_cols() >= 2
                && table_bbox(lattice).is_some_and(|lattice_bbox| {
                    intersection_area(ruled_bbox, lattice_bbox)
                        / bbox_area(ruled_bbox).max(1.0)
                        >= 0.90
                })
        });
        if !covered_by_lattice {
            accepted_ruled.push(ruled);
        }
    }

    let mut merged: Vec<Table> = lattice_tables
        .into_iter()
        .filter(|lattice| {
            let Some(lattice_bbox) = table_bbox(lattice) else {
                return true;
            };
            !accepted_ruled.iter().any(|ruled| {
                ruled.num_rows() >= lattice.num_rows()
                    && ruled.num_cols() >= lattice.num_cols()
                    && table_bbox(ruled).is_some_and(|ruled_bbox| {
                        let overlap = intersection_area(lattice_bbox, ruled_bbox);
                        let min_area = bbox_area(lattice_bbox)
                            .min(bbox_area(ruled_bbox))
                            .max(1.0);
                        overlap / min_area >= 0.90
                    })
            })
        })
        .collect();
    merged.extend(accepted_ruled);
    merged.sort_by(|a, b| {
        let ay = a.rows.first().map(|row| row.0).unwrap_or(f64::INFINITY);
        let by = b.rows.first().map(|row| row.0).unwrap_or(f64::INFINITY);
        ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
    });
    merged
}

#[cfg(test)]
mod ruled_merge_tests {
    use super::*;

    /// One Helvetica page holding `content`.
    fn page(content: &str) -> PdfDocument {
        let objects = [
            "<</Type/Catalog/Pages 2 0 R>>".to_string(),
            "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_string(),
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>".to_string(),
            format!("<</Length {}>>stream\n{content}\nendstream", content.len()),
            "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_string(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut starts = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            starts.push(out.len());
            out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
        }
        let xref = out.len();
        out += "xref\n0 6\n0000000000 65535 f \n";
        for start in starts {
            out += &format!("{start:010} 00000 n \n");
        }
        out += &format!("trailer<</Size 6/Root 1 0 R>>\nstartxref\n{xref}\n%%EOF");
        PdfDocument::open_from_bytes(out.into_bytes()).unwrap()
    }

    #[test]
    fn unplaced_text_does_not_stop_a_definition_list() {
        let good: String = ["Alpha", "Bravo", "Charlie", "Delta"]
            .iter()
            .enumerate()
            .map(|(i, term)| {
                let y = 700 - 30 * i;
                format!("BT /F1 10 Tf 1 0 0 1 72 {y} Tm ({term}) Tj ET BT /F1 10 Tf 1 0 0 1 300 {y} Tm (the meaning of {term}) Tj ET ")
            })
            .collect();
        let huge = "9".repeat(60); // read as infinity, and infinity times zero is NaN
        let lost = format!("BT /F1 10 Tf {huge} 0 0 {huge} {huge} {huge} Tm (lost) Tj ET");
        let config = ExtractConfig { strategy: Strategy::DefinitionList, ..Default::default() };
        let texts = |doc: &mut PdfDocument| -> Vec<Vec<String>> {
            extract_tables(doc, &config).unwrap().iter()
                .flat_map(|t| t.cells.iter().map(|r| r.iter().map(|c| c.text.clone()).collect()))
                .collect()
        };
        let want = texts(&mut page(&good));
        let mut doc = page(&format!("{good}{lost}"));
        let spans = doc.extract_spans(0).unwrap();
        assert!(
            spans.iter().any(|s| s.text.contains("lost") && !(s.bbox.x.is_finite() && s.bbox.y.is_finite())),
            "the page must hold unplaced text: {:?}",
            spans.iter().map(|s| (&s.text, s.bbox)).collect::<Vec<_>>()
        );
        assert!(!want.is_empty(), "the page must hold a definition list");
        assert_eq!(texts(&mut doc), want);
    }

    #[test]
    fn boxed_frame_does_not_hide_borderless_stream_table() {
        let frame = Table::new(vec![(72.0, 283.0)], vec![(411.0, 471.0)], Flavor::Lattice);
        let el = |t: &str, x0: f64, y0: f64, x1: f64| TextElement {
            text: t.to_string(), x0, y0, x1, y1: y0 + 10.0, font_size: 10.0, is_bold: false, chars: None,
        };
        let mut elements = Vec::new();
        for (i, row) in [("Sensor", "Minimum", "Maximum"), ("Pitch", "-200", "200"), ("Roll", "40", "650"), ("Air", "0", "50000")].iter().enumerate() {
            let y = 100.0 + 16.0 * i as f64;
            elements.push(el(row.0, 76.0, y, 110.0));
            elements.push(el(row.1, 232.0, y, 276.0));
            elements.push(el(row.2, 388.0, y, 434.0));
        }
        let cfg = ExtractConfig { flavor: Flavor::Lattice, min_edge_elements: 2, ..Default::default() };
        let out = augment_boxed_frames_with_stream(vec![frame], &elements, 612.0, 792.0, &cfg);
        assert_eq!(out.len(), 2, "frame plus the stream table");
        assert!(out.iter().any(|t| t.num_cols() == 3));
    }

    #[test]
    fn full_ruled_region_supersedes_enclosed_lattice_fragment() {
        let fragment = Table::new(
            vec![(120.0, 180.0), (180.0, 240.0)],
            vec![(110.0, 130.0), (130.0, 150.0)],
            Flavor::Lattice,
        );
        let ruled = Table::new(
            vec![(50.0, 150.0), (150.0, 250.0), (250.0, 350.0)],
            vec![(100.0, 125.0), (125.0, 150.0), (150.0, 175.0)],
            Flavor::Lattice,
        );

        let merged = merge_lattice_and_ruled(vec![fragment], vec![ruled]);

        assert_eq!(merged.len(), 1, "enclosed fragment must not be duplicated");
        assert_eq!(merged[0].num_rows(), 3);
        assert_eq!(merged[0].num_cols(), 3);
        assert_eq!(table_bbox(&merged[0]).unwrap().x0, 50.0);
    }

    #[test]
    fn outer_border_lattice_does_not_supersede_complete_ruled_grid() {
        let outer_border = Table::new(
            vec![(72.0, 512.0)],
            vec![(382.0, 434.0)],
            Flavor::Lattice,
        );
        let ruled = Table::new(
            vec![(72.0, 182.0), (182.0, 292.0), (292.0, 402.0), (402.0, 512.0)],
            vec![(382.0, 408.0), (408.0, 434.0)],
            Flavor::Lattice,
        );

        let merged = merge_lattice_and_ruled(vec![outer_border], vec![ruled]);

        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].num_rows(), merged[0].num_cols()), (2, 4));
        assert_eq!(table_bbox(&merged[0]).unwrap().x1, 512.0);
    }

    #[test]
    fn one_row_lattice_strip_does_not_supersede_richer_ruled() {
        let strip = Table::new(
            vec![(72.0, 182.0), (182.0, 292.0), (292.0, 402.0), (402.0, 512.0)],
            vec![(382.0, 434.0)],
            Flavor::Lattice,
        );
        let ruled = Table::new(
            vec![(72.0, 182.0), (182.0, 292.0), (292.0, 402.0), (402.0, 512.0)],
            vec![(382.0, 408.0), (408.0, 434.0)],
            Flavor::Lattice,
        );

        let merged = merge_lattice_and_ruled(vec![strip], vec![ruled]);

        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].num_rows(), merged[0].num_cols()), (2, 4));
    }

    #[test]
    fn non_degenerate_lattice_supersedes_fragmented_ruled_table() {
        let lattice = Table::new(
            vec![(67.44, 248.0), (248.0, 405.0), (405.0, 546.36)],
            vec![
                (100.44, 123.0),
                (123.0, 153.24),
                (153.24, 190.8),
                (190.8, 235.32),
                (235.32, 272.4),
                (272.4, 311.76),
            ],
            Flavor::Lattice,
        );
        let ruled = Table::new(
            vec![(68.88, 248.0), (248.0, 405.0), (405.0, 546.36)],
            vec![
                (124.44, 138.6),
                (138.6, 150.12),
                (150.12, 153.24),
                (153.24, 167.28),
                (167.28, 177.6),
                (177.6, 190.8),
                (190.8, 208.32),
                (208.32, 218.64),
                (218.64, 235.32),
                (235.32, 253.2),
                (253.2, 264.0),
                (264.0, 272.4),
                (272.4, 288.0),
                (288.0, 300.0),
                (300.0, 311.76),
            ],
            Flavor::Lattice,
        );

        let merged = merge_lattice_and_ruled(vec![lattice], vec![ruled]);

        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].num_rows(), merged[0].num_cols()), (6, 3));
    }

    #[test]
    fn larger_outer_border_lattice_is_suppressed_by_complete_ruled_grid() {
        let outer_border = Table::new(
            vec![(50.0, 550.0)],
            vec![(370.0, 450.0)],
            Flavor::Lattice,
        );
        let ruled = Table::new(
            vec![(72.0, 182.0), (182.0, 292.0), (292.0, 402.0), (402.0, 512.0)],
            vec![(382.0, 408.0), (408.0, 434.0)],
            Flavor::Lattice,
        );

        let merged = merge_lattice_and_ruled(vec![outer_border], vec![ruled]);

        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].num_rows(), merged[0].num_cols()), (2, 4));
    }
}

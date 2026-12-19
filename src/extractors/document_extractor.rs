//! Unified document extraction orchestrator.
//!
//! Runs the full extraction pipeline in a single call: profile → classify → merge →
//! detect figures → build section hierarchy → normalize text. Returns a comprehensive
//! ExtractionResult that replaces the multi-step Python pipeline.

use serde::Serialize;

use crate::document::PdfDocument;
use crate::error::Result;
use crate::extractors::block_classifier::{
    major_section_boundary_y, reference_section_anchor_geometry, BlockClassifier, BlockType,
    ClassifiedBlock,
};
use crate::extractors::block_merger::{
    apply_band_furniture_keys, mark_running_headers_footers, merge_blocks,
    promote_repeated_band_furniture, promote_repeated_bottom_center_notes, MergedBlock,
};
use crate::extractors::document_profiler::{profile_document_with_cache, DocumentProfile};
use crate::extractors::engineering::{detect_engineering_features_from_spans, EngineeringProfile};
use crate::extractors::figure_detector::{
    detect_figures_from_blocks, detect_figures_from_blocks_and_paths,
};
use crate::extractors::section_hierarchy::{build_section_hierarchy_from_classified, SectionTree};
use crate::extractors::text_normalizer::full_normalize;
use crate::layout::text_block::TextSpan;

/// Complete extraction result from a PDF document.
#[derive(Debug, Clone, Serialize)]
pub struct ExtractionResult {
    /// Document profile (domain, layout, complexity)
    pub profile: ProfileSummary,
    /// Per-page extracted blocks (merged, normalized)
    pub pages: Vec<PageResult>,
    /// Detected figures across all pages
    pub figures: Vec<FigureSummary>,
    /// Section hierarchy (flat list for easy consumption)
    pub sections: Vec<SectionSummary>,
    /// Engineering features (if detected)
    pub engineering: Option<EngineeringSummary>,
    /// Running headers/footers detected
    pub running_headers: Vec<String>,
    pub running_footers: Vec<String>,
    /// Recommended extraction strategy
    pub recommended_strategy: String,
    /// Total page count
    pub page_count: usize,
    /// Detected tables with reconciled cell text (only populated when
    /// `ExtractionConfig::reconcile_tables` is set).
    #[serde(skip)]
    pub tables: Vec<crate::tables::Table>,
    /// Provenance for blocks consumed into tables, keyed by page.
    #[serde(skip)]
    pub consumed_blocks: Vec<(usize, crate::extractors::table_block_reconciler::ConsumedBlock)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileSummary {
    pub domain: String,
    pub complexity_score: u8,
    pub is_scanned: bool,
    pub has_tables: bool,
    pub has_images: bool,
    pub has_toc: bool,
    /// Where the TOC was found: "structure_tree", "outline", or "none"
    pub toc_source: String,
    /// Pages the TOC spans (from structure tree; empty if from outline or none)
    pub toc_pages: Vec<u32>,
    pub column_count: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageResult {
    pub page: usize,
    pub blocks: Vec<BlockSummary>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlockSummary {
    pub block_type: String,
    pub text: String,
    pub bbox: [f32; 4],
    pub font_size: f32,
    pub font_name: String,
    pub is_bold: bool,
    pub confidence: f32,
    pub header_level: Option<u8>,
    pub paragraph_id: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FigureSummary {
    pub page: usize,
    pub bbox: [f32; 4],
    pub caption: Option<String>,
    pub caption_number: Option<u32>,
    pub context_above: String,
    pub context_below: String,
    pub section_title: Option<String>,
    /// Raw blocks absorbed from the standalone stream into this figure.
    /// Text is preserved verbatim for lossless retrieval.
    pub content_blocks: Vec<crate::extractors::figure_block_reconciler::ConsumedBlock>,
    /// Original page-local indices of table detections suppressed inside this figure.
    pub suppressed_table_orders: Vec<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SectionSummary {
    pub title: String,
    pub level: u8,
    pub page: usize,
    pub numbering: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineeringSummary {
    pub has_title_block: bool,
    pub has_revision_table: bool,
    pub has_drawing_border: bool,
    pub security_markings: Vec<String>,
    pub document_number: Option<String>,
}

/// Configuration for document extraction.
#[derive(Debug, Clone)]
pub struct ExtractionConfig {
    /// Whether to detect figures (default: true)
    pub detect_figures: bool,
    /// Whether to detect engineering features (default: true)
    pub detect_engineering: bool,
    /// Whether to normalize text (default: true)
    pub normalize_text: bool,
    /// Whether to build section hierarchy (default: true)
    pub build_sections: bool,
    /// Maximum pages to process (0 = all)
    pub max_pages: usize,
    /// Override the body font size used for header classification.
    /// When set, the BlockClassifier uses this instead of auto-computing
    /// the median from spans. This is the key tuning knob for convergence:
    /// if the auto-detected median is wrong (e.g., code-heavy docs where
    /// monospace font dominates), setting the true body size fixes header
    /// classification.
    pub body_font_size_override: Option<f32>,
    /// Override the header-to-body font ratio threshold (default: 1.2).
    /// Fonts >= body_size * this ratio are considered potential headers.
    pub header_ratio_override: Option<f32>,
    /// Reconcile detected lattice tables with the block stream (default:
    /// false). When enabled, blocks geometrically contained in an accepted
    /// lattice table are consumed into it (cell text rebuilt from intact
    /// span text) and removed from the standalone block stream. Ambiguous
    /// cases fail open. See `table_block_reconciler`.
    pub reconcile_tables: bool,
}

impl Default for ExtractionConfig {
    fn default() -> Self {
        Self {
            detect_figures: true,
            detect_engineering: true,
            normalize_text: true,
            build_sections: true,
            max_pages: 0,
            body_font_size_override: None,
            header_ratio_override: None,
            reconcile_tables: false,
        }
    }
}

/// Run the full extraction pipeline on a PDF document.
///
/// This is the primary entry point for the `/extract-pdf` skill, replacing the
/// multi-step Python pipeline with a single Rust call.
pub fn extract_document(doc: &mut PdfDocument) -> Result<ExtractionResult> {
    extract_document_with_config(doc, &ExtractionConfig::default())
}

/// Run the full extraction pipeline with custom configuration.
///
/// Optimized to extract spans ONCE per page and share cached data across all
/// pipeline stages (profiling, classification, figures, sections, engineering).
pub fn extract_document_with_config(
    doc: &mut PdfDocument,
    config: &ExtractionConfig,
) -> Result<ExtractionResult> {
    let page_count = doc.page_count().unwrap_or(0);
    let max_pages = if config.max_pages > 0 {
        config.max_pages.min(page_count)
    } else {
        page_count
    };

    // Step 1: Extract spans and classify blocks ONCE per page (shared by all stages)
    let mut all_spans: Vec<Vec<TextSpan>> = Vec::with_capacity(max_pages);
    let mut all_classified: Vec<Vec<ClassifiedBlock>> = Vec::with_capacity(max_pages);
    let mut all_dims: Vec<(f32, f32)> = Vec::with_capacity(max_pages);
    let mut all_page_blocks: Vec<Vec<MergedBlock>> = Vec::new();
    let mut pages: Vec<PageResult> = Vec::new();
    let mut figures: Vec<FigureSummary> = Vec::new();
    let mut result_tables: Vec<crate::tables::Table> = Vec::new();
    let mut result_consumed_blocks: Vec<(
        usize,
        crate::extractors::table_block_reconciler::ConsumedBlock,
    )> = Vec::new();
    let mut reference_section_active = false;
    let mut reference_heading_font_size = None;

    for pg in 0..max_pages {
        let mut spans = doc.extract_spans_unsorted(pg).unwrap_or_default();
        restore_space_glyphs(doc, pg, &mut spans);
        if spans.is_empty() {
            if config.detect_figures {
                if let Ok(detected) = detect_figures_from_blocks(doc, pg, &[]) {
                    figures.extend(detected.into_iter().map(|figure| FigureSummary {
                        page: figure.page,
                        bbox: [
                            figure.bbox.x,
                            figure.bbox.y,
                            figure.bbox.width,
                            figure.bbox.height,
                        ],
                        caption: figure.caption,
                        caption_number: figure.caption_number,
                        context_above: figure.context_above,
                        context_below: figure.context_below,
                        section_title: figure.section_title,
                        content_blocks: Vec::new(),
                        suppressed_table_orders: Vec::new(),
                    }));
                }
            }
            all_spans.push(vec![]);
            all_classified.push(vec![]);
            all_dims.push((612.0, 792.0));
            all_page_blocks.push(vec![]);
            pages.push(PageResult {
                page: pg,
                blocks: vec![],
                text: String::new(),
            });
            continue;
        }

        let (width, height) = doc
            .get_page_info(pg)
            .ok()
            .map(|info| (info.media_box.width, info.media_box.height))
            .unwrap_or((612.0, 792.0));

        let page_paths = doc.extract_paths(pg).unwrap_or_default();
        let underline_rects = page_paths
            .iter()
            .filter(|path| path.has_fill() || path.has_stroke())
            .map(|path| path.bbox)
            .collect();
        let classifier = BlockClassifier::new_with_overrides(
            width,
            height,
            &spans,
            config.body_font_size_override,
            config.header_ratio_override,
        )
        .with_underline_rects(underline_rects);
        let reference_anchor = reference_section_anchor_geometry(&spans, width, height);
        if let Some((font_size, _)) = reference_anchor {
            reference_section_active = true;
            reference_heading_font_size = Some(font_size);
        }
        let reference_boundary_y = reference_section_active
            .then(|| reference_heading_font_size)
            .flatten()
            .and_then(|font_size| {
                major_section_boundary_y(
                    &spans,
                    width,
                    height,
                    font_size,
                    reference_anchor.map(|(_, anchor_y)| anchor_y),
                )
            });
        let classified = classifier.classify_spans_with_reference_context_until(
            &spans,
            reference_section_active,
            reference_boundary_y,
        );
        if reference_boundary_y.is_some() {
            reference_section_active = false;
            reference_heading_font_size = None;
        }
        let mut merged = merge_blocks(&classified, height);

        // Detect raw table candidates first, then make one shared geometric
        // table-vs-figure decision before either asset stream is materialized.
        let mut page_tables = Vec::new();
        if config.reconcile_tables {
            let mut table_config = crate::tables::ExtractConfig::default();
            table_config.pages = Some(vec![pg]);
            table_config.flavor = crate::tables::Flavor::Lattice;
            page_tables = crate::tables::extract_tables(doc, &table_config).unwrap_or_default();
        }

        let detected_figures = if config.detect_figures {
            detect_figures_from_blocks_and_paths(
                doc,
                pg,
                &classified,
                &page_paths,
                &page_tables,
                height,
            )
            .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut figure_content = vec![Vec::new(); detected_figures.len()];
        let mut suppressed_table_orders = vec![Vec::new(); detected_figures.len()];
        if !detected_figures.is_empty() {
            let span_sequences: Vec<Vec<usize>> = merged
                .iter()
                .map(|block| block.span_sequences.clone())
                .collect();
            let views: Vec<crate::extractors::figure_block_reconciler::BlockView> = merged
                .iter()
                .map(|block| crate::extractors::figure_block_reconciler::BlockView {
                    bbox: (block.bbox.x, block.bbox.y, block.bbox.width, block.bbox.height),
                    text: &block.text,
                    type_label: format!("{:?}", block.block_type),
                })
                .collect();
            let reconciliation =
                crate::extractors::figure_block_reconciler::reconcile_views_with_provenance(
                    &views,
                    &detected_figures,
                    &page_tables,
                    &spans,
                    height as f64,
                    &span_sequences,
                );

            let mut consumed_indices: Vec<usize> = reconciliation
                .consumed
                .iter()
                .map(|record| record.block_index)
                .collect();
            consumed_indices.sort_unstable_by(|a, b| b.cmp(a));
            for index in consumed_indices {
                merged.remove(index);
            }
            for record in reconciliation.consumed {
                figure_content[record.figure_index].push(record);
            }

            let mut suppressed_indices: Vec<usize> = reconciliation
                .suppressed_tables
                .iter()
                .map(|record| record.table_index)
                .collect();
            for record in reconciliation.suppressed_tables {
                suppressed_table_orders[record.figure_index].push(record.table_index);
            }
            suppressed_indices.sort_unstable_by(|a, b| b.cmp(a));
            suppressed_indices.dedup();
            for index in suppressed_indices {
                page_tables.remove(index);
            }
        }

        // Reconcile the merged block stream with detected lattice tables
        // BEFORE normalization: character accounting compares raw block
        // text against the raw span text that built it.
        if !page_tables.is_empty() {
            let span_sequences: Vec<Vec<usize>> = merged
                .iter()
                .map(|block| block.span_sequences.clone())
                .collect();
            let views: Vec<crate::extractors::table_block_reconciler::BlockView> = merged
                .iter()
                .map(|b| crate::extractors::table_block_reconciler::BlockView {
                    bbox: (b.bbox.x, b.bbox.y, b.bbox.width, b.bbox.height),
                    text: &b.text,
                    type_label: format!("{:?}", b.block_type),
                })
                .collect();
            let reconciliation =
                crate::extractors::table_block_reconciler::reconcile_views_with_provenance(
                    &views,
                    &mut page_tables,
                    &spans,
                    height as f64,
                    &span_sequences,
                );
            let mut consumed: Vec<usize> = reconciliation
                .consumed
                .iter()
                .map(|c| c.block_index)
                .collect();
            consumed.sort_unstable_by(|a, b| b.cmp(a));
            for index in consumed {
                merged.remove(index);
            }
            for record in reconciliation.consumed {
                result_consumed_blocks.push((pg, record));
            }
            for (order, mut table) in page_tables.into_iter().enumerate() {
                table.page = pg;
                table.order = order;
                result_tables.push(table);
            }
        }

        for (figure_index, figure) in detected_figures.into_iter().enumerate() {
            figures.push(FigureSummary {
                page: figure.page,
                bbox: [
                    figure.bbox.x,
                    figure.bbox.y,
                    figure.bbox.width,
                    figure.bbox.height,
                ],
                caption: figure.caption,
                caption_number: figure.caption_number,
                context_above: figure.context_above,
                context_below: figure.context_below,
                section_title: figure.section_title,
                content_blocks: std::mem::take(&mut figure_content[figure_index]),
                suppressed_table_orders: std::mem::take(&mut suppressed_table_orders[figure_index]),
            });
        }

        // Build page text from merged blocks
        let page_text: String = merged
            .iter()
            .filter(|b| {
                matches!(b.block_type, BlockType::Body | BlockType::Title | BlockType::List)
            })
            .map(|b| {
                if config.normalize_text {
                    full_normalize(&b.text)
                } else {
                    b.text.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let block_summaries: Vec<BlockSummary> = merged
            .iter()
            .map(|b| BlockSummary {
                block_type: format!("{:?}", b.block_type),
                text: if config.normalize_text {
                    full_normalize(&b.text)
                } else {
                    b.text.clone()
                },
                bbox: [b.bbox.x, b.bbox.y, b.bbox.width, b.bbox.height],
                font_size: b.font_size,
                font_name: b.font_name.clone(),
                is_bold: b.is_bold,
                confidence: b.confidence,
                header_level: b.header_level,
                paragraph_id: b.paragraph_id,
            })
            .collect();

        all_spans.push(spans);
        all_classified.push(classified);
        all_dims.push((width, height));
        all_page_blocks.push(merged);
        pages.push(PageResult {
            page: pg,
            blocks: block_summaries,
            text: page_text,
        });
    }

    // Step 2: Profile using cached spans and first-page classified blocks
    let first_page_blocks = if !all_classified.is_empty() {
        &all_classified[0]
    } else {
        &[] as &[ClassifiedBlock]
    };
    let profile = profile_document_with_cache(doc, &all_spans, first_page_blocks)?;

    // Step 3: Promote and mark running headers/footers across pages.  The
    // promotion is deliberately document-wide so repeated margin physics,
    // rather than document-family vocabulary, decides the block type.
    promote_repeated_bottom_center_notes(&mut all_page_blocks, &all_dims);
    let band_furniture = promote_repeated_band_furniture(&mut all_page_blocks, &all_dims);
    apply_band_furniture_keys(&mut all_classified, &all_dims, &band_furniture);
    mark_running_headers_footers(&mut all_page_blocks);

    // PageResult summaries were built while each page was reconciled.  Sync
    // the document-wide promotion back into that public page-level output and
    // rebuild its content-only text view.  Blocks and their text are retained.
    for (page, blocks) in pages.iter_mut().zip(&all_page_blocks) {
        for (summary, block) in page.blocks.iter_mut().zip(blocks) {
            summary.block_type = format!("{:?}", block.block_type);
            summary.confidence = block.confidence;
            summary.header_level = block.header_level;
        }
        page.text = blocks
            .iter()
            .filter(|block| {
                matches!(block.block_type, BlockType::Body | BlockType::Title | BlockType::List)
            })
            .map(|block| {
                if config.normalize_text {
                    full_normalize(&block.text)
                } else {
                    block.text.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }

    let mut running_headers: Vec<String> = Vec::new();
    let mut running_footers: Vec<String> = Vec::new();
    for page_blocks in &all_page_blocks {
        for block in page_blocks {
            if block.is_running_header {
                let text = block.text.trim().to_string();
                if !running_headers.contains(&text) {
                    running_headers.push(text);
                }
            }
            if block.is_running_footer {
                let text = block.text.trim().to_string();
                if !running_footers.contains(&text) {
                    running_footers.push(text);
                }
            }
        }
    }

    // Step 4: Build section hierarchy from cached classified blocks
    let mut sections: Vec<SectionSummary> = Vec::new();
    if config.build_sections {
        let page_blocks: Vec<(usize, Vec<ClassifiedBlock>)> = all_classified
            .iter()
            .enumerate()
            .map(|(pg, blocks)| (pg, blocks.clone()))
            .collect();
        let outline = doc.get_outline().ok().flatten();
        if let Ok(tree) = build_section_hierarchy_from_classified(&page_blocks, outline) {
            for section in &tree.sections {
                flatten_sections(section, &mut sections);
            }
        }
    }

    // Step 6: Detect engineering features from cached spans (sample pages only)
    let engineering = if config.detect_engineering {
        let pages_to_check: Vec<usize> = if max_pages <= 3 {
            (0..max_pages).collect()
        } else {
            vec![0, 1, max_pages - 1]
        };
        let eng_data: Vec<(&[TextSpan], f32, f32, usize)> = pages_to_check
            .iter()
            .map(|&pg| (all_spans[pg].as_slice(), all_dims[pg].0, all_dims[pg].1, pg))
            .collect();
        detect_engineering_features_from_spans(&eng_data, page_count)
            .ok()
            .and_then(|eng| {
                if !eng.is_engineering {
                    return None;
                }
                use crate::extractors::engineering::EngineeringElement;
                let has_title_block = eng
                    .elements
                    .iter()
                    .any(|e| matches!(e.element_type, EngineeringElement::TitleBlock));
                let has_revision_table = eng
                    .elements
                    .iter()
                    .any(|e| matches!(e.element_type, EngineeringElement::RevisionTable));
                let has_drawing_border = eng
                    .elements
                    .iter()
                    .any(|e| matches!(e.element_type, EngineeringElement::DrawingBorder));
                let security_markings: Vec<String> = eng
                    .elements
                    .iter()
                    .filter(|e| matches!(e.element_type, EngineeringElement::SecurityMarking))
                    .map(|e| e.text.clone())
                    .collect();
                Some(EngineeringSummary {
                    has_title_block,
                    has_revision_table,
                    has_drawing_border,
                    security_markings,
                    document_number: eng.drawing_number.clone(),
                })
            })
    } else {
        None
    };

    // Step 7: Determine TOC source (structure tree > outline > none)
    let (toc_source, toc_pages) = {
        let mut source = "none".to_string();
        let mut pages = Vec::new();
        if let Ok(Some(struct_tree)) = doc.structure_tree() {
            if let Some(toc) = crate::structure::extract_toc_from_structure(&struct_tree) {
                source = "structure_tree".to_string();
                pages = toc.toc_pages;
            }
        }
        if source == "none" {
            if let Ok(Some(outline)) = doc.get_outline() {
                if !outline.is_empty() {
                    source = "outline".to_string();
                }
            }
        }
        (source, pages)
    };

    // Step 8: Recommend strategy
    let recommended_strategy = recommend_strategy(&profile, &engineering);

    Ok(ExtractionResult {
        profile: ProfileSummary {
            domain: profile.domain.clone(),
            complexity_score: profile.complexity_score,
            is_scanned: profile.is_scanned,
            // The profiler samples the first pages with a default table config; tables
            // the pipeline actually extracted are authoritative (NIST SP 800-53 Table C-1).
            has_tables: profile.has_tables || !result_tables.is_empty(),
            has_images: profile.has_images,
            has_toc: profile.has_toc || toc_source != "none",
            toc_source,
            toc_pages,
            column_count: profile.layout.columns,
        },
        pages,
        figures,
        sections,
        engineering,
        tables: result_tables,
        consumed_blocks: result_consumed_blocks,
        running_headers,
        running_footers,
        recommended_strategy,
        page_count,
    })
}

fn flatten_sections(
    section: &crate::extractors::section_hierarchy::Section,
    out: &mut Vec<SectionSummary>,
) {
    out.push(SectionSummary {
        title: section.title.clone(),
        level: section.level,
        page: section.page,
        numbering: section.numbering.clone(),
    });
    for child in &section.children {
        flatten_sections(child, out);
    }
}

fn recommend_strategy(
    profile: &DocumentProfile,
    engineering: &Option<EngineeringSummary>,
) -> String {
    if profile.is_scanned {
        return "ocr_first".to_string();
    }

    if let Some(eng) = engineering {
        if eng.has_drawing_border || eng.has_title_block {
            return "drawing_extraction".to_string();
        }
    }

    match profile.domain.as_str() {
        "academic" | "arxiv" => "academic_extraction".to_string(),
        "defense" | "standards" | "nist" => "structured_extraction".to_string(),
        "engineering" => "drawing_extraction".to_string(),
        "slides" => "slide_extraction".to_string(),
        _ => "structured_extraction".to_string(),
    }
}

/// Re-attach source space glyphs that the unsorted span pieces lost.
///
/// When a real space glyph (from `extract_chars`) sits between the end of one span and the start of the
/// next span on the same baseline, the next span gets a leading space. Only gaps the source marks with a
/// space glyph are touched, so kerning/positioning splits ("S"+"oftware") stay joined
/// (MIL-STD-882E: "receive"+"and retain" read "receiveand").
fn restore_space_glyphs(doc: &mut PdfDocument, pg: usize, spans: &mut [crate::layout::TextSpan]) {
    let spaces: Vec<(f32, f32, f32)> = match doc.extract_chars(pg) {
        Ok(chars) => chars
            .iter()
            .filter(|c| c.char == ' ')
            .map(|c| (c.bbox.x, c.bbox.x + c.bbox.width, c.bbox.y))
            .collect(),
        Err(_) => return,
    };
    attach_space_glyphs(&spaces, spans);
}

/// Pure core of [`restore_space_glyphs`]: `spaces` are (x0, x1, y) of source space glyphs.
fn attach_space_glyphs(spaces: &[(f32, f32, f32)], spans: &mut [crate::layout::TextSpan]) {
    if spaces.is_empty() {
        return;
    }
    let starts: Vec<(f32, f32, f32)> = spans
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| (s.bbox.x, s.bbox.y, s.bbox.height.max(1.0)))
        .collect();
    let ends: Vec<(f32, f32, f32)> = spans
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| (s.bbox.x + s.bbox.width, s.bbox.y, s.bbox.height.max(1.0)))
        .collect();
    for span in spans.iter_mut() {
        if span.text.trim().is_empty() || span.text.starts_with(char::is_whitespace) {
            continue;
        }
        let (x, y, h) = (span.bbox.x, span.bbox.y, span.bbox.height.max(1.0));
        let has_space = spaces.iter().any(|&(s0, s1, sy)| {
            (sy - y).abs() <= h * 0.3 && s0 >= x - h && s1 <= x + 0.5
                && ends
                    .iter()
                    .any(|&(ex, ey, eh)| (ey - y).abs() <= eh.max(h) * 0.3 && (ex - s0).abs() <= 0.6)
                // the space must be the last thing before this span: no other piece ends after it
                && !ends.iter().any(|&(ex, ey, eh)| {
                    (ey - y).abs() <= eh.max(h) * 0.3 && ex > s0 + 0.6 && ex <= x + 0.5
                })
                && !starts.iter().any(|&(sx, sy, sh)| {
                    (sy - y).abs() <= sh.max(h) * 0.3 && sx >= s1 - 0.6 && sx < x - 0.1
                })
        });
        if has_space {
            span.text.insert(0, ' ');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::extractors::document_profiler::LayoutProfile;

    fn make_profile(domain: &str, is_scanned: bool) -> DocumentProfile {
        DocumentProfile {
            page_count: 10,
            domain: domain.to_string(),
            layout: LayoutProfile {
                columns: 1,
                has_header: false,
                has_footer: false,
                has_page_numbers: false,
                has_margin_notes: false,
                avg_chars_per_page: 2000.0,
                page_width: 612.0,
                page_height: 792.0,
                orientation: "portrait".to_string(),
            },
            complexity_score: 3,
            is_scanned,
            has_toc: false,
            has_outline: false,
            has_tables: false,
            has_images: false,
            has_forms: false,
            has_annotations: false,
            languages: vec![],
            primary_font: "Arial".to_string(),
            primary_font_size: 11.0,
            title: None,
            preset: "default".to_string(),
        }
    }

    #[test]
    fn test_recommend_strategy_scanned() {
        let profile = make_profile("unknown", true);
        assert_eq!(recommend_strategy(&profile, &None), "ocr_first");
    }

    #[test]
    fn test_recommend_strategy_engineering() {
        let profile = make_profile("engineering", false);
        let eng = Some(EngineeringSummary {
            has_title_block: true,
            has_revision_table: true,
            has_drawing_border: true,
            security_markings: vec![],
            document_number: Some("DWG-001".to_string()),
        });
        assert_eq!(recommend_strategy(&profile, &eng), "drawing_extraction");
    }

    #[test]
    fn test_recommend_strategy_academic() {
        let profile = make_profile("academic", false);
        assert_eq!(recommend_strategy(&profile, &None), "academic_extraction");
    }

    #[test]
    fn test_extraction_config_default() {
        let config = ExtractionConfig::default();
        assert!(config.detect_figures);
        assert!(config.detect_engineering);
        assert!(config.normalize_text);
        assert!(config.build_sections);
        assert_eq!(config.max_pages, 0);
    }

    #[test]
    fn page_without_detected_figures_is_byte_identical() {
        let fixture = "tests/fixtures/simple.pdf";
        let mut with_detection = PdfDocument::open(fixture).expect("open fixture");
        let enabled = extract_document_with_config(
            &mut with_detection,
            &ExtractionConfig {
                detect_figures: true,
                ..ExtractionConfig::default()
            },
        )
        .expect("extract with figure detection");
        assert!(enabled.figures.is_empty(), "fixture must not contain a figure");

        let mut without_detection = PdfDocument::open(fixture).expect("open fixture again");
        let disabled = extract_document_with_config(
            &mut without_detection,
            &ExtractionConfig {
                detect_figures: false,
                ..ExtractionConfig::default()
            },
        )
        .expect("extract without figure detection");

        assert_eq!(
            serde_json::to_vec(&enabled).expect("serialize enabled result"),
            serde_json::to_vec(&disabled).expect("serialize disabled result"),
        );
    }
}

#[cfg(test)]
mod space_glyph_tests {
    use super::attach_space_glyphs;
    use crate::geometry::Rect;
    use crate::layout::{Color, FontWeight, TextSpan};

    fn span(text: &str, x: f32, width: f32) -> TextSpan {
        TextSpan {
            text: text.to_string(),
            bbox: Rect {
                x,
                y: 351.0,
                width,
                height: 12.0,
            },
            font_name: "T".to_string(),
            font_size: 12.0,
            font_weight: FontWeight::Normal,
            is_italic: false,
            color: Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
            },
            mcid: None,
            sequence: 0,
            split_boundary_before: false,
            offset_semantic: false,
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scaling: 100.0,
            primary_detected: false,
        }
    }

    #[test]
    fn source_space_glyph_between_pieces_is_restored() {
        // MIL-STD-882E p14: "receive" ends at 216.72, a space glyph 216.72..219.72, "and" starts at 219.72.
        let mut s = vec![
            span("receive", 182.16, 34.56),
            span("and retain", 219.72, 50.0),
        ];
        attach_space_glyphs(&[(216.72, 219.72, 351.0)], &mut s);
        assert_eq!(s[1].text, " and retain");
    }

    #[test]
    fn kerning_split_without_space_glyph_stays_joined() {
        let mut s = vec![span("S", 108.0, 7.0), span("oftware", 118.0, 36.0)];
        attach_space_glyphs(&[], &mut s);
        assert_eq!(s[1].text, "oftware");
        // a space glyph elsewhere on the line does not split it either
        attach_space_glyphs(&[(160.0, 163.0, 351.0)], &mut s);
        assert_eq!(s[1].text, "oftware");
    }

    #[test]
    fn space_before_the_previous_piece_is_not_moved_onto_the_next() {
        // TOC "..... 45": the space precedes "4", so "5" must not get it.
        let mut s = vec![
            span(".....", 336.0, 189.0),
            span("4", 526.68, 6.0),
            span("5", 532.44, 6.0),
        ];
        attach_space_glyphs(&[(525.0, 528.0, 351.0)], &mut s);
        assert_eq!(s[2].text, "5");
    }
}

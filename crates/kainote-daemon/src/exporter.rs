use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader};
use kainote_protocol::{
    is_notes_page, notes_sheet, AnnotatedItem, BlockAnchor, DocManifest, InlineReply,
    NotesSheetExport, PageMeta, Rect, ReviewExport, ReviewSubmission, Stamp, StampKind, Stroke,
    ToolKind,
};

/// Clusters handwritten strokes, stamps, and inline AI margin replies against semantic
/// `BlockAnchor`s, renders high-contrast RGB annotated crop PNGs, and writes `review.md`
/// + `review.json` ready for your coding/research agents.
pub fn export_review(
    manifest: &DocManifest,
    doc_dir: &Path,
    review_dir: &Path,
    submission: &ReviewSubmission,
) -> Result<ReviewExport> {
    let crops_dir = review_dir.join("crops");
    fs::create_dir_all(&crops_dir).context("failed to create review crops dir")?;

    let mut items: Vec<AnnotatedItem> = Vec::new();

    for page_meta in &manifest.pages {
        let page_idx = page_meta.index;
        let page_strokes: Vec<&Stroke> = submission
            .strokes
            .iter()
            .filter(|s| s.page == page_idx && s.tool != ToolKind::Eraser && !s.points.is_empty())
            .collect();
        let page_stamps: Vec<&Stamp> = submission
            .stamps
            .iter()
            .filter(|s| s.page == page_idx)
            .collect();
        let page_replies: Vec<&InlineReply> = submission
            .replies
            .iter()
            .filter(|r| r.page == page_idx)
            .collect();

        if page_strokes.is_empty() && page_stamps.is_empty() && page_replies.is_empty() {
            continue;
        }

        let page_png_path = doc_dir.join(format!("page_{page_idx:03}.png"));
        let (pw, ph, gray_pixels) = decode_grayscale_png(&page_png_path)?;

        let mut by_anchor: BTreeMap<
            Option<String>,
            (Vec<&Stroke>, Vec<&Stamp>, Vec<&InlineReply>),
        > = BTreeMap::new();
        for s in page_strokes {
            let aid = match_stroke_to_anchor(s, page_meta).map(|a| a.id.clone());
            by_anchor.entry(aid).or_default().0.push(s);
        }
        for st in page_stamps {
            let aid = match_rect_to_anchor(st.bounds(), page_meta).map(|a| a.id.clone());
            by_anchor.entry(aid).or_default().1.push(st);
        }
        for r in page_replies {
            by_anchor.entry(r.anchor_id.clone()).or_default().2.push(r);
        }

        let mut ordered_groups: Vec<(
            Option<&BlockAnchor>,
            Vec<&Stroke>,
            Vec<&Stamp>,
            Vec<&InlineReply>,
        )> = Vec::new();
        for (aid, (strokes, stamps, replies)) in by_anchor {
            let anchor = aid
                .as_deref()
                .and_then(|id| page_meta.blocks.iter().find(|b| b.id == id));
            ordered_groups.push((anchor, strokes, stamps, replies));
        }
        ordered_groups
            .sort_by_key(|(a, _, _, _)| a.map(|b| (0u8, b.bbox.y)).unwrap_or((1u8, u32::MAX)));

        for (anchor, strokes, stamps, replies) in ordered_groups {
            let item_index = items.len() + 1;
            let mut ink_bounds = Rect::new(0, 0, 0, 0);
            let mut in_margin = false;
            let mut over_text = false;

            for s in &strokes {
                if let Some(b) = s.bounds_for(page_meta.width, page_meta.height) {
                    ink_bounds = ink_bounds.union(&b);
                    let cx = b.x + b.w / 2;
                    if cx >= page_meta.margin_divider_x.saturating_sub(24) {
                        in_margin = true;
                    }
                    if b.x < page_meta.margin_divider_x {
                        over_text = true;
                    }
                }
            }
            for st in &stamps {
                let b = st.bounds();
                ink_bounds = ink_bounds.union(&b);
                if st.x >= page_meta.margin_divider_x.saturating_sub(24) {
                    in_margin = true;
                } else {
                    over_text = true;
                }
            }

            let combined = if let Some(a) = anchor {
                ink_bounds.union(&a.bbox)
            } else {
                ink_bounds
            };
            let crop_rect = combined.expand(36, pw, ph);

            let crop_rel = format!("crops/item_{item_index:02}_p{}.png", page_idx + 1);
            let crop_abs = review_dir.join(&crop_rel);
            let png_bytes = render_annotated_crop_png_bytes(
                pw,
                ph,
                &gray_pixels,
                crop_rect,
                &strokes,
                &stamps,
            )?;
            fs::write(&crop_abs, png_bytes)
                .with_context(|| format!("failed to write {}", crop_abs.display()))?;

            let mut stamp_kinds: Vec<StampKind> = stamps.iter().map(|s| s.kind).collect();
            stamp_kinds.sort_by_key(|k| k.display_name());
            stamp_kinds.dedup();

            items.push(AnnotatedItem {
                index: item_index,
                page: page_idx,
                anchor: anchor.cloned(),
                stamps: stamp_kinds,
                stroke_count: strokes.len(),
                in_margin,
                over_text,
                crop_rect,
                crop_image_file: crop_rel,
                replies: replies.into_iter().cloned().collect(),
            });
        }
    }

    let notes = export_notes_sheets(review_dir, submission)?;

    let review_md_path = review_dir.join("review.md");
    let export = ReviewExport {
        doc_id: manifest.summary.id.clone(),
        title: manifest.summary.title.clone(),
        submitted_at: submission.submitted_at.clone(),
        review_markdown_path: review_md_path.display().to_string(),
        items,
        notes,
    };

    let md = format_review_markdown(manifest, &export, review_dir);
    fs::write(&review_md_path, md).context("failed to write review.md")?;
    let json = serde_json::to_string_pretty(&export)?;
    fs::write(review_dir.join("review.json"), json).context("failed to write review.json")?;

    Ok(export)
}

/// Side-notes sheets: an image of each sheet's handwriting plus the AI answers asked on it.
fn export_notes_sheets(
    review_dir: &Path,
    submission: &ReviewSubmission,
) -> Result<Vec<NotesSheetExport>> {
    let mut sheets: BTreeMap<usize, (Vec<&Stroke>, Vec<InlineReply>)> = BTreeMap::new();
    for s in submission
        .strokes
        .iter()
        .filter(|s| is_notes_page(s.page) && s.tool != ToolKind::Eraser && !s.points.is_empty())
    {
        sheets.entry(notes_sheet(s.page)).or_default().0.push(s);
    }
    for r in submission.replies.iter().filter(|r| r.is_notes()) {
        sheets
            .entry(notes_sheet(r.page))
            .or_default()
            .1
            .push(r.clone());
    }
    if sheets.is_empty() {
        return Ok(Vec::new());
    }
    let notes_dir = review_dir.join("notes");
    fs::create_dir_all(&notes_dir).context("failed to create review notes dir")?;
    let mut out = Vec::with_capacity(sheets.len());
    for (sheet, (strokes, mut replies)) in sheets {
        replies.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        let image_file = if strokes.is_empty() {
            None
        } else {
            let (mut max_x, mut max_y) = (0f32, 0f32);
            for s in &strokes {
                for p in &s.points {
                    max_x = max_x.max(p.x);
                    max_y = max_y.max(p.y);
                }
            }
            let w = ((max_x + 48.0).ceil() as u32).clamp(200, 4096);
            let h = ((max_y + 48.0).ceil() as u32).clamp(120, 4096);
            let white = vec![255u8; (w * h) as usize];
            let png = render_annotated_crop_png_bytes(
                w,
                h,
                &white,
                Rect::new(0, 0, w, h),
                &strokes,
                &[],
            )?;
            let rel = format!("notes/sheet_{:02}.png", sheet + 1);
            let abs = review_dir.join(&rel);
            fs::write(&abs, png).with_context(|| format!("failed to write {}", abs.display()))?;
            Some(rel)
        };
        out.push(NotesSheetExport {
            sheet,
            stroke_count: strokes.len(),
            image_file,
            replies,
        });
    }
    Ok(out)
}

/// The answer text with highlighted words wrapped in `==...==` (Markdown highlight).
pub fn marked_answer(reply: &InlineReply, turn: Option<usize>) -> String {
    let Some(text) = reply.answer_text(turn) else {
        return String::new();
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut marked = vec![false; words.len()];
    for h in reply.highlights.iter().filter(|h| h.turn == turn) {
        for m in marked
            .iter_mut()
            .take(h.end_word.min(words.len()))
            .skip(h.start_word)
        {
            *m = true;
        }
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0;
    while i < words.len() {
        if !out.is_empty() {
            out.push(' ');
        }
        if marked[i] {
            let start = i;
            while i < words.len() && marked[i] {
                i += 1;
            }
            out.push_str("==");
            out.push_str(&words[start..i].join(" "));
            out.push_str("==");
        } else {
            out.push_str(words[i]);
            i += 1;
        }
    }
    out
}

/// A reply with its whole thread and highlights, as Markdown list lines.
pub fn format_reply_markdown(r: &InlineReply, indent: &str) -> String {
    let mut md = String::new();
    if let Some(q) = r
        .handwriting_summary
        .as_deref()
        .filter(|q| !q.trim().is_empty())
    {
        md.push_str(&format!("{indent}- **You asked:** {q}\n"));
    }
    md.push_str(&format!(
        "{indent}- **Inline reply [{}]:** {}\n",
        r.provider,
        marked_answer(r, None)
    ));
    for (i, t) in r.thread.iter().enumerate() {
        md.push_str(&format!(
            "{indent}  - **You replied:** {}\n",
            t.user_text.as_deref().unwrap_or("(handwritten reply)")
        ));
        md.push_str(&format!(
            "{indent}  - **{}:** {}\n",
            t.provider,
            marked_answer(r, Some(i))
        ));
    }
    let passages = r.highlighted_passages();
    if !passages.is_empty() {
        md.push_str(&format!("{indent}- **Highlighted:**\n"));
        for (_, p) in passages {
            md.push_str(&format!("{indent}  - \"{p}\"\n"));
        }
    }
    md
}

pub fn match_stroke_to_anchor<'a>(stroke: &Stroke, page: &'a PageMeta) -> Option<&'a BlockAnchor> {
    let bounds = stroke.bounds()?;
    match_rect_to_anchor(bounds, page)
}

pub fn match_rect_to_anchor<'a>(rect: Rect, page: &'a PageMeta) -> Option<&'a BlockAnchor> {
    if page.blocks.is_empty() {
        return None;
    }

    let mut best_overlap: Option<(u32, &'a BlockAnchor)> = None;
    for b in &page.blocks {
        let overlap = if rect.intersects(&b.bbox) || rect.intersects(&b.margin_bbox) {
            rect.vertical_overlap(&b.bbox).max(1)
        } else {
            0
        };
        if overlap > 0 && best_overlap.is_none_or(|(best, _)| overlap > best) {
            best_overlap = Some((overlap, b));
        }
    }
    if let Some((_, b)) = best_overlap {
        return Some(b);
    }

    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let mut nearest: Option<(f32, &'a BlockAnchor)> = None;
    for b in &page.blocks {
        let clamped_y = cy.clamp(b.bbox.y as f32, b.bbox.bottom() as f32);
        let dy = (cy - clamped_y).abs();
        if dy <= 160.0 && nearest.is_none_or(|(best, _)| dy < best) {
            nearest = Some((dy, b));
        }
    }
    nearest.map(|(_, b)| b)
}

pub fn decode_grayscale_png(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let luma = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png)
        .decode()
        .context("png decode failed")?
        .into_luma8();
    let (w, h) = luma.dimensions();
    Ok((w, h, luma.into_raw()))
}

/// Renders an RGB crop PNG with grayscale document underneath, translucent golden-yellow
/// highlighter, vivid crimson-red pen ink, and high-contrast stamp badges.
pub fn render_annotated_crop_png_bytes(
    page_w: u32,
    page_h: u32,
    gray: &[u8],
    crop: Rect,
    strokes: &[&Stroke],
    stamps: &[&Stamp],
) -> Result<Vec<u8>> {
    let cw = crop.w.max(1);
    let ch = crop.h.max(1);
    let mut rgb = vec![255u8; (cw * ch * 3) as usize];

    for y in 0..ch {
        let sy = (crop.y + y).min(page_h - 1);
        for x in 0..cw {
            let sx = (crop.x + x).min(page_w - 1);
            let g = gray[(sy * page_w + sx) as usize];
            let off = ((y * cw + x) * 3) as usize;
            rgb[off] = g;
            rgb[off + 1] = g;
            rgb[off + 2] = g;
        }
    }

    for s in strokes.iter().filter(|s| s.tool == ToolKind::Highlighter) {
        draw_rgb_stroke(&mut rgb, cw, ch, crop, s, [255, 232, 92], true);
    }
    for s in strokes
        .iter()
        .filter(|s| matches!(s.tool, ToolKind::Pen | ToolKind::Pencil))
    {
        draw_rgb_stroke(&mut rgb, cw, ch, crop, s, [217, 30, 24], false);
    }
    for st in stamps {
        let color = match st.kind {
            StampKind::Question => [24, 98, 214],
            StampKind::Important => [210, 28, 28],
            StampKind::Bookmark => [22, 148, 66],
            StampKind::FollowUp => [196, 112, 16],
        };
        let lx = st.x as i32 - crop.x as i32;
        let ly = st.y as i32 - crop.y as i32;
        draw_rgb_ring(&mut rgb, cw, ch, lx, ly, 22, 5, color);
    }

    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(&rgb, cw, ch, ExtendedColorType::Rgb8)
        .context("crop png encode failed")?;
    Ok(out)
}

/// Renders a compact, ink-preserving downscaled RGB crop PNG (`<= 880px` wide) for live `[ASK AI]`
/// vision inference — cuts LLM vision prefill tokens by ~2.5x while keeping Charter text and
/// crimson handwritten strokes razor-sharp.
pub fn render_annotated_crop_png_for_ai(
    page_w: u32,
    page_h: u32,
    gray: &[u8],
    crop: Rect,
    strokes: &[&Stroke],
    stamps: &[&Stamp],
) -> Result<Vec<u8>> {
    let cw = crop.w.max(1);
    let ch = crop.h.max(1);
    if cw <= 880 {
        return render_annotated_crop_png_bytes(page_w, page_h, gray, crop, strokes, stamps);
    }

    let mut rgb = vec![255u8; (cw * ch * 3) as usize];
    for y in 0..ch {
        let sy = (crop.y + y).min(page_h - 1);
        for x in 0..cw {
            let sx = (crop.x + x).min(page_w - 1);
            let g = gray[(sy * page_w + sx) as usize];
            let off = ((y * cw + x) * 3) as usize;
            rgb[off] = g;
            rgb[off + 1] = g;
            rgb[off + 2] = g;
        }
    }
    for s in strokes.iter().filter(|s| s.tool == ToolKind::Highlighter) {
        draw_rgb_stroke(&mut rgb, cw, ch, crop, s, [255, 232, 92], true);
    }
    for s in strokes
        .iter()
        .filter(|s| matches!(s.tool, ToolKind::Pen | ToolKind::Pencil))
    {
        draw_rgb_stroke(&mut rgb, cw, ch, crop, s, [217, 30, 24], false);
    }
    for st in stamps {
        let color = match st.kind {
            StampKind::Question => [24, 98, 214],
            StampKind::Important => [210, 28, 28],
            StampKind::Bookmark => [22, 148, 66],
            StampKind::FollowUp => [196, 112, 16],
        };
        let lx = st.x as i32 - crop.x as i32;
        let ly = st.y as i32 - crop.y as i32;
        draw_rgb_ring(&mut rgb, cw, ch, lx, ly, 22, 5, color);
    }

    let out_w = 880u32;
    let scale = cw as f32 / out_w as f32;
    let out_h = ((ch as f32 / scale).round() as u32).max(1);
    let mut small = vec![255u8; (out_w * out_h * 3) as usize];

    for oy in 0..out_h {
        let sy0 = ((oy as f32 * scale) as u32).min(ch - 1);
        let sy1 = (((oy + 1) as f32 * scale).ceil() as u32)
            .min(ch)
            .max(sy0 + 1);
        for ox in 0..out_w {
            let sx0 = ((ox as f32 * scale) as u32).min(cw - 1);
            let sx1 = (((ox + 1) as f32 * scale).ceil() as u32)
                .min(cw)
                .max(sx0 + 1);
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut count = 0u32;
            let mut darkest_lum = u32::MAX;
            let mut darkest_px = [255u8; 3];
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = ((sy * cw + sx) * 3) as usize;
                    let pr = rgb[i] as u32;
                    let pg = rgb[i + 1] as u32;
                    let pb = rgb[i + 2] as u32;
                    r_sum += pr;
                    g_sum += pg;
                    b_sum += pb;
                    count += 1;
                    let lum = pr + pg * 2 + pb;
                    if lum < darkest_lum {
                        darkest_lum = lum;
                        darkest_px = [rgb[i], rgb[i + 1], rgb[i + 2]];
                    }
                }
            }
            let avg_r = (r_sum / count) as u8;
            let avg_g = (g_sum / count) as u8;
            let avg_b = (b_sum / count) as u8;
            let di = ((oy * out_w + ox) * 3) as usize;
            // Blend 55% average + 45% darkest sample so fine pen ink & serifs stay bold.
            small[di] = ((avg_r as u16 * 55 + darkest_px[0] as u16 * 45) / 100) as u8;
            small[di + 1] = ((avg_g as u16 * 55 + darkest_px[1] as u16 * 45) / 100) as u8;
            small[di + 2] = ((avg_b as u16 * 55 + darkest_px[2] as u16 * 45) / 100) as u8;
        }
    }

    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(&small, out_w, out_h, ExtendedColorType::Rgb8)
        .context("ai crop png encode failed")?;
    Ok(out)
}

fn draw_rgb_stroke(
    rgb: &mut [u8],
    cw: u32,
    ch: u32,
    crop: Rect,
    stroke: &Stroke,
    color: [u8; 3],
    multiply: bool,
) {
    if stroke.points.is_empty() {
        return;
    }
    for win in stroke.points.windows(2) {
        let p0 = win[0];
        let p1 = win[1];
        let radius = ((stroke.width * (0.65 + 0.55 * p1.pressure)) * 0.5).max(1.2);
        draw_rgb_segment(
            rgb,
            cw,
            ch,
            p0.x - crop.x as f32,
            p0.y - crop.y as f32,
            p1.x - crop.x as f32,
            p1.y - crop.y as f32,
            radius,
            color,
            multiply,
        );
    }
    if stroke.points.len() == 1 {
        let p = stroke.points[0];
        let radius = (stroke.width * 0.5).max(1.5);
        draw_rgb_segment(
            rgb,
            cw,
            ch,
            p.x - crop.x as f32,
            p.y - crop.y as f32,
            p.x - crop.x as f32,
            p.y - crop.y as f32,
            radius,
            color,
            multiply,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rgb_segment(
    rgb: &mut [u8],
    cw: u32,
    ch: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    color: [u8; 3],
    multiply: bool,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let dist = (dx * dx + dy * dy).sqrt();
    let steps = (dist / (radius * 0.5).max(0.8)).ceil().max(1.0) as usize;
    let r_ceil = radius.ceil() as i32;
    let r2 = radius * radius;

    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let cx = x0 + dx * t;
        let cy = y0 + dy * t;
        let ix = cx.round() as i32;
        let iy = cy.round() as i32;
        for oy in -r_ceil..=r_ceil {
            let py = iy + oy;
            if py < 0 || py >= ch as i32 {
                continue;
            }
            let fy = py as f32 - cy;
            for ox in -r_ceil..=r_ceil {
                let px = ix + ox;
                if px < 0 || px >= cw as i32 {
                    continue;
                }
                let fx = px as f32 - cx;
                if fx * fx + fy * fy <= r2 {
                    let off = ((py as u32 * cw + px as u32) * 3) as usize;
                    if multiply {
                        rgb[off] = ((rgb[off] as u32 * color[0] as u32) / 255) as u8;
                        rgb[off + 1] = ((rgb[off + 1] as u32 * color[1] as u32) / 255) as u8;
                        rgb[off + 2] = ((rgb[off + 2] as u32 * color[2] as u32) / 255) as u8;
                    } else {
                        rgb[off] = color[0];
                        rgb[off + 1] = color[1];
                        rgb[off + 2] = color[2];
                    }
                }
            }
        }
    }
}

fn draw_rgb_ring(
    rgb: &mut [u8],
    cw: u32,
    ch: u32,
    cx: i32,
    cy: i32,
    radius: i32,
    thickness: i32,
    color: [u8; 3],
) {
    let outer2 = radius * radius;
    let inner = (radius - thickness).max(0);
    let inner2 = inner * inner;
    for oy in -radius..=radius {
        let py = cy + oy;
        if py < 0 || py >= ch as i32 {
            continue;
        }
        for ox in -radius..=radius {
            let px = cx + ox;
            if px < 0 || px >= cw as i32 {
                continue;
            }
            let d2 = ox * ox + oy * oy;
            if d2 <= outer2 && d2 >= inner2 {
                let off = ((py as u32 * cw + px as u32) * 3) as usize;
                rgb[off] = color[0];
                rgb[off + 1] = color[1];
                rgb[off + 2] = color[2];
            }
        }
    }
}

fn format_review_markdown(
    manifest: &DocManifest,
    export: &ReviewExport,
    review_dir: &Path,
) -> String {
    let mut md = String::new();
    md.push_str(&format!("# Kainote Notes: {}\n\n", manifest.summary.title));
    md.push_str(&format!("- **Document ID:** `{}`\n", export.doc_id));
    md.push_str(&format!(
        "- **Category:** {}\n",
        manifest.summary.category.tab_label()
    ));
    if let Some(src) = &manifest.summary.source_path {
        md.push_str(&format!("- **Source File:** `{src}`\n"));
    }
    if let Some(url) = &manifest.summary.source_url {
        md.push_str(&format!("- **Source URL:** {url}\n"));
    }
    md.push_str(&format!("- **Exported:** {}\n", export.submitted_at));
    md.push_str(&format!(
        "- **Annotated Regions:** {}\n",
        export.items.len()
    ));
    let thread_turns: usize = export.all_replies().map(|r| r.thread.len()).sum();
    let highlights: usize = export
        .all_replies()
        .map(|r| r.highlighted_passages().len())
        .sum();
    md.push_str(&format!(
        "- **Notes Sheets:** {} · **Thread Replies:** {thread_turns} · **Highlights:** {highlights}\n\n",
        export.notes.len()
    ));

    if export.items.is_empty() && export.notes.is_empty() {
        md.push_str("_No handwritten annotations or replies were recorded._\n");
        return md;
    }

    md.push_str("## Agent Instructions\n\n");
    md.push_str(
        "Each section below maps the user's handwritten reMarkable annotations (rendered in **red ink** and **yellow highlighter**) and any real-time inline margin replies back to the exact source block/line range. Inspect the attached crop images to read handwritten notes and incorporate the user's feedback.\n\n",
    );

    for item in &export.items {
        let location = match &item.anchor {
            Some(a) => {
                let file_part = a.source_file.as_deref().unwrap_or("document");
                match a.source_lines {
                    Some((s, e)) if s == e => format!("{file_part}:{s}"),
                    Some((s, e)) => format!("{file_part}:{s}-{e}"),
                    None => format!("{file_part} ({})", a.id),
                }
            }
            None => format!("Page {} (unanchored)", item.page + 1),
        };

        md.push_str(&format!(
            "### {}. `{}` (Page {})\n\n",
            item.index,
            location,
            item.page + 1
        ));

        if !item.stamps.is_empty() {
            let tags: Vec<&str> = item.stamps.iter().map(|s| s.display_name()).collect();
            md.push_str(&format!("- **Stamps:** {}\n", tags.join(", ")));
        }

        let mut placement = Vec::new();
        if item.over_text {
            placement.push("inline markup over text");
        }
        if item.in_margin {
            placement.push("handwritten margin note");
        }
        if !placement.is_empty() {
            md.push_str(&format!(
                "- **Annotation type:** {} ({} stroke{})\n",
                placement.join(" + "),
                item.stroke_count,
                if item.stroke_count == 1 { "" } else { "s" }
            ));
        }

        if let Some(a) = &item.anchor {
            if !a.text_excerpt.is_empty() {
                md.push_str("- **Anchored context:**\n\n> ");
                md.push_str(&a.text_excerpt.replace('\n', "\n> "));
                md.push_str("\n\n");
            }
        }

        for r in &item.replies {
            md.push_str(&format_reply_markdown(r, ""));
        }

        let abs_crop = review_dir.join(&item.crop_image_file);
        md.push_str(&format!(
            "- **Annotated crop image:** `{}`\n",
            abs_crop.display()
        ));
        md.push_str(&format!(
            "![Annotation {}]({})\n\n",
            item.index, item.crop_image_file
        ));
    }

    if !export.notes.is_empty() {
        md.push_str("## Side Notes\n\n");
        md.push_str(
            "Handwritten notes the user kept on separate sheets while reading (red ink in the images), with the questions they asked the AI about them.\n\n",
        );
        for sheet in &export.notes {
            md.push_str(&format!(
                "### Notes sheet {} ({} stroke{})\n\n",
                sheet.sheet + 1,
                sheet.stroke_count,
                if sheet.stroke_count == 1 { "" } else { "s" }
            ));
            for r in &sheet.replies {
                md.push_str(&format_reply_markdown(r, ""));
            }
            if let Some(img) = &sheet.image_file {
                md.push_str(&format!(
                    "- **Notes image:** `{}`\n",
                    review_dir.join(img).display()
                ));
                md.push_str(&format!("![Notes sheet {}]({img})\n", sheet.sheet + 1));
            }
            md.push('\n');
        }
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paginator::render_document;
    use kainote_protocol::{DocCategory, DocKind, DocStatus, DocSummary, StrokePoint};

    #[test]
    fn exports_strokes_stamps_and_inline_replies_mapped_to_anchors() {
        let tmp = std::env::temp_dir().join(format!("kainote_test_{}", uuid::Uuid::new_v4()));
        let doc_dir = tmp.join("doc");
        let review_dir = tmp.join("review");
        fs::create_dir_all(&doc_dir).unwrap();

        let md = "# LSM-Tree Compaction\n\nLeveled compaction minimizes space amplification at the cost of write amplification.\n\nTiered compaction optimizes write throughput.\n";
        let rendered = render_document(
            "LSM-Tree Compaction",
            DocCategory::Reading,
            DocKind::Markdown,
            md,
            Some("lsm.md"),
        )
        .unwrap();
        fs::write(doc_dir.join("page_000.png"), &rendered[0].png_bytes).unwrap();

        let target_block = &rendered[0].meta.blocks[1];
        let margin_y = target_block.margin_bbox.y as f32 + 12.0;

        let manifest = DocManifest {
            summary: DocSummary {
                id: "doc1".into(),
                title: "LSM-Tree Compaction".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                status: DocStatus::Unread,
                page_count: 1,
                created_at: "2026-11-29T12:00:00Z".into(),
                updated_at: "2026-11-29T12:00:00Z".into(),
                source_path: Some("lsm.md".into()),
                source_url: None,
                author: None,
                annotation_count: 0,
                reply_count: 0,
                archived: false,
                last_page: None,
            },
            pages: vec![rendered[0].meta.clone()],
        };

        let submission = ReviewSubmission {
            doc_id: "doc1".into(),
            strokes: vec![Stroke {
                id: "s1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 4.0,
                points: vec![
                    StrokePoint {
                        x: target_block.margin_bbox.x as f32 + 20.0,
                        y: margin_y,
                        pressure: 0.8,
                    },
                    StrokePoint {
                        x: target_block.margin_bbox.x as f32 + 140.0,
                        y: margin_y + 18.0,
                        pressure: 0.8,
                    },
                ],
                timestamp_ms: 100,
                author_is_ai: false,
            }],
            stamps: vec![Stamp {
                id: "st1".into(),
                page: 0,
                kind: StampKind::Question,
                x: target_block.margin_bbox.x + 30,
                y: target_block.margin_bbox.y + 10,
                timestamp_ms: 101,
            }],
            replies: vec![InlineReply {
                id: "r1".into(),
                page: 0,
                anchor_id: Some(target_block.id.clone()),
                stroke_ids: vec!["s1".into()],
                placement: Rect::new(970, 260, 400, 120),
                handwriting_summary: None,
                reply_text: "RocksDB uses leveled compaction by default to bound read & space amp."
                    .into(),
                provider: "CLAUDE".into(),
                created_at: "2026-11-29T12:01:00Z".into(),
                thread: Vec::new(),
                highlights: Vec::new(),
            }],
            submitted_at: "2026-11-29T12:05:00Z".into(),
            device: None,
        };

        let export = export_review(&manifest, &doc_dir, &review_dir, &submission).unwrap();
        assert_eq!(export.items.len(), 1);
        assert_eq!(export.items[0].anchor.as_ref().unwrap().id, target_block.id);
        assert_eq!(export.items[0].replies.len(), 1);

        let md_out = fs::read_to_string(review_dir.join("review.md")).unwrap();
        assert!(md_out.contains("RocksDB uses leveled compaction"));
        assert!(md_out.contains("Question"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_hal::{FontStyle, TextRenderer};
use kainote_protocol::{
    AskInlineRequest, BlockAnchor, BlockKind, DeviceId, DocManifest, InlineReply, NotesAskContext,
    PendingQuestion, Rect, Stroke, ToolKind, MARGIN_DIVIDER_X,
};
use uuid::Uuid;

use crate::config::AppConfig;
use crate::exporter::{
    decode_grayscale_png, match_rect_to_anchor, render_annotated_crop_png_for_ai,
};

pub const REPLY_MARGIN_X: u32 = MARGIN_DIVIDER_X + 14;
const VIEWPORT_TOP: u32 = 96;

/// Returns `(margin_divider_x, reply_x, reply_w, view_top, view_bottom)` for `(pw, ph)`.
pub fn reply_geometry_for_dims(pw: u32, ph: u32) -> (u32, u32, u32, u32, u32) {
    if pw <= 1150 {
        let rw = 340u32.min(pw.saturating_sub(96));
        let rx = pw.saturating_sub(rw + 64);
        (pw, rx, rw, 80, ph.saturating_sub(68).max(160))
    } else {
        (
            MARGIN_DIVIDER_X,
            REPLY_MARGIN_X,
            pw.saturating_sub(REPLY_MARGIN_X + 24),
            VIEWPORT_TOP,
            ph.saturating_sub(92).max(200),
        )
    }
}

pub struct PreparedInlineAsk {
    pub question: PendingQuestion,
    pub pending_rect: Rect,
    pub crop_png_bytes: Vec<u8>,
    pub prompt: String,
    pub context: String,
}

/// Renders the high-contrast crimson-ink crop PNG and builds the `PendingQuestion` metadata
/// and prompt for `store::ask_inline_opt`.
pub fn prepare_inline_ask(
    cfg: &AppConfig,
    data_dir: &Path,
    manifest: &DocManifest,
    doc_dir: &Path,
    req: &AskInlineRequest,
) -> Result<PreparedInlineAsk> {
    if let Some(notes) = req
        .notes
        .filter(|_| kainote_protocol::is_notes_page(req.page))
    {
        return prepare_notes_ask(cfg, data_dir, manifest, req, notes);
    }
    let page_meta = manifest
        .pages
        .get(req.page)
        .with_context(|| format!("page {} out of range", req.page))?;

    let active_strokes: Vec<&Stroke> = req
        .new_strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if active_strokes.is_empty() {
        bail!("no ink strokes supplied for inline reply");
    }

    let mut page_w = page_meta.width;
    let mut page_h = page_meta.height;
    if page_w == 0 || page_h == 0 {
        let p = req.device.unwrap_or(DeviceId::Rm1).profile();
        page_w = p.width;
        page_h = p.height;
    }

    let mut new_bounds = Rect::new(0, 0, 0, 0);
    for s in &active_strokes {
        if let Some(b) = s.bounds_for(page_w, page_h) {
            new_bounds = new_bounds.union(&b);
        }
    }

    let anchor: Option<&BlockAnchor> = match_rect_to_anchor(new_bounds, page_meta);

    let page_rle = doc_dir.join(format!("page_{:03}.rle", req.page));
    let (pw, ph, gray) = if let Ok(rle_bytes) = fs::read(&page_rle) {
        let expected = (page_w * page_h) as usize;
        (
            page_w,
            page_h,
            kainote_protocol::rle::decode_rle(&rle_bytes, expected),
        )
    } else {
        let page_png = doc_dir.join(format!("page_{:03}.png", req.page));
        decode_grayscale_png(&page_png)?
    };
    let combined = match anchor {
        Some(a) => new_bounds.union(&a.bbox),
        None => new_bounds,
    };
    let crop_rect = combined.expand(44, pw, ph);

    let all_refs: Vec<&Stroke> = if req.all_page_strokes.is_empty() {
        active_strokes.clone()
    } else {
        req.all_page_strokes
            .iter()
            .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
            .collect()
    };
    let crop_png_bytes =
        render_annotated_crop_png_for_ai(pw, ph, &gray, crop_rect, &all_refs, &[])?;

    let qid = Uuid::new_v4().to_string()[..8].to_string();
    let crop_path = data_dir
        .join("questions/pending")
        .join(format!("{qid}.png"));
    let prompt = build_inline_prompt(manifest, anchor, &req.existing_replies, cfg.reply_max_words);
    let context = anchor.map(|a| a.text_excerpt.clone()).unwrap_or_default();

    let question = PendingQuestion {
        id: qid,
        doc_id: manifest.summary.id.clone(),
        doc_title: manifest.summary.title.clone(),
        page: req.page,
        anchor_id: anchor.map(|a| a.id.clone()),
        anchor_text: anchor.map(|a| a.text_excerpt.clone()),
        source_file: anchor
            .and_then(|a| a.source_file.clone())
            .or_else(|| manifest.summary.source_path.clone()),
        source_url: manifest.summary.source_url.clone(),
        stroke_ids: active_strokes.iter().map(|s| s.id.clone()).collect(),
        stroke_bounds: new_bounds,
        crop_image_path: crop_path.display().to_string(),
        prior_replies: req.existing_replies.clone(),
        created_at: Utc::now().to_rfc3339(),
        device: req.device,
    };
    let pending_rect = compute_pending_pill_rect_in(new_bounds, &req.existing_replies, pw, ph);

    Ok(PreparedInlineAsk {
        question,
        pending_rect,
        crop_png_bytes,
        prompt,
        context,
    })
}

/// A question written on a side-notes sheet: the sheet has no page image behind it, so the
/// AI sees the handwriting on white, and the text of the page being read as context.
fn prepare_notes_ask(
    cfg: &AppConfig,
    data_dir: &Path,
    manifest: &DocManifest,
    req: &AskInlineRequest,
    notes: NotesAskContext,
) -> Result<PreparedInlineAsk> {
    let active_strokes: Vec<&Stroke> = req
        .new_strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if active_strokes.is_empty() {
        bail!("no ink strokes supplied for the notes question");
    }
    let sw = notes.sheet_w.clamp(64, 4096);
    let sh = notes.sheet_h.clamp(64, 4096);
    let mut new_bounds = Rect::new(0, 0, 0, 0);
    for s in &active_strokes {
        if let Some(b) = s.bounds_for(sw, sh) {
            new_bounds = new_bounds.union(&b);
        }
    }
    let all_refs: Vec<&Stroke> = req
        .all_page_strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    // Earlier notes above the question are context too; keep the crop to the inked area.
    let mut ink_bounds = new_bounds;
    for s in &all_refs {
        if let Some(b) = s.bounds_for(sw, sh) {
            ink_bounds = ink_bounds.union(&b);
        }
    }
    let crop_rect = ink_bounds.expand(36, sw, sh);
    let white = vec![255u8; (sw * sh) as usize];
    let strokes_for_image = if all_refs.is_empty() {
        active_strokes.clone()
    } else {
        all_refs
    };
    let crop_png_bytes =
        render_annotated_crop_png_for_ai(sw, sh, &white, crop_rect, &strokes_for_image, &[])?;

    let sheet = kainote_protocol::notes_sheet(req.page);
    let page_text = page_text_excerpt(manifest, notes.reading_page, 1800);
    let qid = Uuid::new_v4().to_string()[..8].to_string();
    let crop_path = data_dir
        .join("questions/pending")
        .join(format!("{qid}.png"));
    let prompt = build_notes_prompt(
        manifest,
        notes.reading_page,
        &page_text,
        &req.existing_replies,
        cfg.reply_max_words,
    );
    let question = PendingQuestion {
        id: qid,
        doc_id: manifest.summary.id.clone(),
        doc_title: manifest.summary.title.clone(),
        page: req.page,
        anchor_id: None,
        anchor_text: Some(format!(
            "Side notes, sheet {}, written while reading page {}",
            sheet + 1,
            notes.reading_page + 1
        )),
        source_file: manifest.summary.source_path.clone(),
        source_url: manifest.summary.source_url.clone(),
        stroke_ids: active_strokes.iter().map(|s| s.id.clone()).collect(),
        stroke_bounds: new_bounds,
        crop_image_path: crop_path.display().to_string(),
        prior_replies: req.existing_replies.clone(),
        created_at: Utc::now().to_rfc3339(),
        device: req.device,
    };
    let pending_rect = compute_pending_pill_rect_in(new_bounds, &req.existing_replies, sw, sh);
    Ok(PreparedInlineAsk {
        question,
        pending_rect,
        crop_png_bytes,
        prompt,
        context: String::new(),
    })
}

/// The text of one page of the document, block by block, cut to `max_chars`.
pub fn page_text_excerpt(manifest: &DocManifest, page: usize, max_chars: usize) -> String {
    let Some(meta) = manifest.pages.get(page) else {
        return String::new();
    };
    let mut out = String::new();
    for b in &meta.blocks {
        let t = b.text_excerpt.trim();
        if t.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(t);
        if out.chars().count() >= max_chars {
            out = out.chars().take(max_chars).collect();
            out.push_str("...");
            break;
        }
    }
    out
}

fn build_notes_prompt(
    manifest: &DocManifest,
    reading_page: usize,
    page_text: &str,
    existing_replies: &[InlineReply],
    max_words: usize,
) -> String {
    let mut p = format!(
        "You are a research assistant on the user's e-ink tablet. While reading a document they \
keep handwritten side notes on a separate sheet, and they are asking you about them.\n\
Document title: \"{}\"\n",
        manifest.summary.title
    );
    if !page_text.is_empty() {
        p.push_str(&format!(
            "Text of the page they are reading (page {}):\n\"\"\"\n{page_text}\n\"\"\"\n\n",
            reading_page + 1
        ));
    }
    if !existing_replies.is_empty() {
        p.push_str("Earlier questions and answers on this notes sheet:\n");
        for r in existing_replies.iter().rev().take(3).rev() {
            if let Some(q) = &r.handwriting_summary {
                p.push_str(&format!("- Q: {q}\n"));
            }
            p.push_str(&format!("  A: {}\n", r.reply_text));
        }
        p.push('\n');
    }
    p.push_str(&format!(
        "The attached image shows their notes sheet with their handwriting in RED INK (highlighter in yellow). \
The newest writing is the question; earlier notes on the sheet are context.\n\
Respond in EXACTLY this 2-line format:\n\
Q: <concise transcription of their newest handwritten question or note, max 16 words>\n\
A: <direct, clear answer, grounded in the document where it helps, max {max_words} words>\n\
Rules:\n\
- Plain text only (no markdown headings, bold asterisks, or code fences).\n\
- Always include both the Q: line and the A: line."
    ));
    p
}

/// Builds the prompt for a follow-up the user handwrote under an AI reply.
pub fn build_thread_prompt(
    manifest: &DocManifest,
    reply: &InlineReply,
    context: &str,
    max_words: usize,
) -> String {
    let mut p = format!(
        "You are a research assistant on the user's e-ink tablet. Earlier you answered a \
handwritten question of theirs, and now they have handwritten a reply to your answer.\n\
Document title: \"{}\"\n",
        manifest.summary.title
    );
    if !context.trim().is_empty() {
        p.push_str(&format!(
            "Passage the conversation is about:\n\"\"\"\n{}\n\"\"\"\n\n",
            context.trim()
        ));
    }
    p.push_str("Conversation so far:\n");
    if let Some(q) = &reply.handwriting_summary {
        p.push_str(&format!("USER: {q}\n"));
    }
    p.push_str(&format!("YOU: {}\n", reply.reply_text));
    for t in &reply.thread {
        p.push_str(&format!(
            "USER: {}\n",
            t.user_text.as_deref().unwrap_or("(handwritten reply)")
        ));
        p.push_str(&format!("YOU: {}\n", t.reply_text));
    }
    let marked = reply.highlighted_passages();
    if !marked.is_empty() {
        p.push_str("Parts of your answers the user highlighted:\n");
        for (_, h) in marked.iter().take(6) {
            p.push_str(&format!("- \"{h}\"\n"));
        }
    }
    p.push_str(&format!(
        "\nThe first attached image is the user's new handwritten reply, in RED INK. \
A second image, when present, shows the place in the document where the conversation started.\n\
Read their reply and respond in EXACTLY this 2-line format:\n\
Q: <concise transcription of their handwritten reply, max 20 words>\n\
A: <your answer to it, continuing the conversation, max {max_words} words>\n\
Rules:\n\
- Plain text only (no markdown headings, bold asterisks, or code fences).\n\
- Always include both the Q: line and the A: line."
    ));
    p
}

/// Renders handwriting from a reply box on white, for the AI to read.
pub fn render_reply_box_png(strokes: &[Stroke], box_w: u32, box_h: u32) -> Result<Vec<u8>> {
    let w = box_w.clamp(64, 4096);
    let h = box_h.clamp(64, 4096);
    let ink: Vec<&Stroke> = strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if ink.is_empty() {
        bail!("the reply box is empty");
    }
    let mut bounds = Rect::new(0, 0, 0, 0);
    for s in &ink {
        if let Some(b) = s.bounds_for(w, h) {
            bounds = bounds.union(&b);
        }
    }
    let white = vec![255u8; (w * h) as usize];
    render_annotated_crop_png_for_ai(w, h, &white, bounds.expand(28, w, h), &ink, &[])
}

/// Parses structured `Q: ...` / `A: ...` output from an AI reply into `(handwriting_summary, answer)`.
pub fn parse_qa_reply(raw: &str, fallback_anchor: Option<&str>) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let mut q_part: Option<String> = None;
    let mut a_lines: Vec<&str> = Vec::new();
    let mut in_answer = false;

    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if !in_answer && (l.starts_with("Q:") || l.starts_with("q:")) {
            let q = sanitize_margin_reply(l[2..].trim());
            if !q.is_empty() {
                q_part = Some(q);
            }
        } else if l.starts_with("A:") || l.starts_with("a:") {
            in_answer = true;
            let rest = l[2..].trim();
            if !rest.is_empty() {
                a_lines.push(rest);
            }
        } else {
            a_lines.push(l);
        }
    }

    let answer = if a_lines.is_empty() {
        sanitize_margin_reply(trimmed)
    } else {
        sanitize_margin_reply(&a_lines.join(" "))
    };

    let final_q = q_part.or_else(|| {
        fallback_anchor
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let short: String = s.chars().take(72).collect();
                if s.chars().count() > 72 {
                    format!("Circled: \"{short}...\"")
                } else {
                    format!("Circled: \"{short}\"")
                }
            })
    });

    (final_q, answer)
}

fn build_inline_prompt(
    manifest: &DocManifest,
    anchor: Option<&BlockAnchor>,
    existing_replies: &[InlineReply],
    max_words: usize,
) -> String {
    let mut p = format!(
        "You are an intelligent research & engineering assistant embedded directly inside the margin of a reMarkable e-ink tablet.\n\
Document title: \"{}\"\n",
        manifest.summary.title
    );
    if let Some(a) = anchor {
        let label = match a.kind {
            BlockKind::Figure => "Anchored figure",
            BlockKind::Table => "Anchored table",
            BlockKind::Math => "Anchored equation",
            BlockKind::CodeBlock => "Anchored code block",
            _ => "Anchored paragraph/section",
        };
        p.push_str(&format!("{label}:\n\"\"\"\n{}\n\"\"\"\n\n", a.text_excerpt));
    }
    if !existing_replies.is_empty() {
        p.push_str("Previous margin replies on this page:\n");
        for r in existing_replies.iter().rev().take(3).rev() {
            p.push_str(&format!("- [{}]: {}\n", r.provider, r.reply_text));
        }
        p.push('\n');
    }
    p.push_str(&format!(
        "The attached image shows the page context with the user's handwritten note/markup in RED INK (and any highlighter in yellow).\n\
Read their handwritten question, comment, or circled concept carefully and respond in EXACTLY this 2-line format:\n\
Q: <concise transcription of the user's handwritten question or the exact phrase they circled, max 16 words>\n\
A: <direct, technically crisp, insightful answer, max {} words>\n\
Rules:\n\
- Plain text only (no markdown headings, bold asterisks, or code fences).\n\
- Always include both the Q: line and the A: line.",
        max_words
    ));
    p
}

pub fn sanitize_margin_reply(raw: &str) -> String {
    raw.replace("**", "")
        .replace("```", "")
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn compute_pending_pill_rect_in(
    stroke_bounds: Rect,
    existing_replies: &[InlineReply],
    pw: u32,
    ph: u32,
) -> Rect {
    let (divider_x, reply_x, _, view_top, view_bottom) = reply_geometry_for_dims(pw, ph);
    let mut y = if stroke_bounds.x >= divider_x.saturating_sub(32) {
        stroke_bounds.bottom().saturating_add(12)
    } else {
        stroke_bounds.y.max(view_top + 12)
    };
    let mut candidate = Rect::new(reply_x, y, 276, 44);
    for _ in 0..8 {
        if let Some(hit) = existing_replies
            .iter()
            .find(|r| candidate.intersects(&r.placement.expand(6, pw, view_bottom)))
        {
            y = hit.placement.bottom().saturating_add(10);
            candidate = Rect::new(reply_x, y, 276, 44);
        } else {
            break;
        }
    }
    if candidate.bottom() > view_bottom {
        candidate.y = view_bottom.saturating_sub(candidate.h);
    }
    candidate
}

thread_local! {
    static THREAD_TEXT: TextRenderer = TextRenderer::load_system();
}

/// Computes a non-overlapping reply placement box constrained to page dimensions `(pw, ph)`.
pub fn compute_reply_placement_in(
    stroke_bounds: Rect,
    reply_text: &str,
    existing_replies: &[InlineReply],
    pw: u32,
    ph: u32,
) -> Rect {
    let (divider_x, reply_x, reply_w, view_top, view_bottom) = reply_geometry_for_dims(pw, ph);
    let inner_w = (reply_w.saturating_sub(26)) as f32;
    let line_count = THREAD_TEXT
        .with(|text| {
            text.wrap_text(reply_text, 20.0, FontStyle::Sans, inner_w)
                .len()
        })
        .clamp(1, 14) as u32;
    let card_h = 34 + line_count * 26 + 14;

    let mut y = if stroke_bounds.x >= divider_x.saturating_sub(32) {
        stroke_bounds.bottom().saturating_add(14)
    } else {
        stroke_bounds.y.max(view_top + 12)
    };

    let mut candidate = Rect::new(reply_x, y, reply_w, card_h);
    for _ in 0..8 {
        if let Some(hit) = existing_replies
            .iter()
            .find(|r| candidate.intersects(&r.placement.expand(6, pw, view_bottom)))
        {
            y = hit.placement.bottom().saturating_add(12);
            candidate = Rect::new(reply_x, y, reply_w, card_h);
        } else {
            break;
        }
    }

    if candidate.bottom() > view_bottom {
        let clamped_y = view_bottom.saturating_sub(card_h).max(view_top + 8);
        candidate = Rect::new(
            reply_x,
            clamped_y,
            reply_w,
            card_h.min(view_bottom - clamped_y),
        );
    }

    candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{BotConfig, BotKind};
    use crate::store::Store;
    use kainote_protocol::{AgentReplyRequest, DocCategory, DocKind, PushDocRequest, StrokePoint};

    #[test]
    fn agent_queue_roundtrip_without_api_keys() {
        let tmp = std::env::temp_dir().join(format!("kainote_agent_q_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let cfg = AppConfig {
            reply: String::new(),
            ..AppConfig::default()
        };

        let pushed = store
            .push_doc(PushDocRequest {
                title: "LSM-Tree Notes".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                content: "# LSM-Trees\n\nLeveled compaction bounds space amplification.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let stroke1 = Stroke {
            id: "s1".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.6,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: 260.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1180.0,
                    y: 295.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 1000,
            author_is_ai: false,
        };

        // 1. Empty `cfg.reply` queues a PendingQuestion without calling any bot.
        let ask_resp = store
            .ask_inline(
                &pushed.id,
                &cfg,
                AskInlineRequest {
                    doc_id: pushed.id.clone(),
                    page: 0,
                    new_strokes: vec![stroke1.clone()],
                    all_page_strokes: vec![stroke1.clone()],
                    existing_replies: vec![],
                    device: None,
                    notes: None,
                },
            )
            .unwrap();
        assert!(ask_resp.reply.is_none());
        let qid = ask_resp.pending_question_id.expect("should queue question");

        // 2. Independent agent fetches pending question & inspects crimson-ink crop PNG.
        let pending = store.list_pending_questions().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, qid);
        assert!(Path::new(&pending[0].crop_image_path).exists());

        // 3. Independent agent posts reply -> persisted & placed right below stroke1.
        let reply1 =
            store
                .answer_question(
                    &qid,
                    AgentReplyRequest {
                        reply_text:
                            "RocksDB uses leveled compaction by default to keep space amp ~1.1x."
                                .into(),
                        agent: Some("Claude".into()),
                        handwriting_summary: Some("Compare with RocksDB?".into()),
                    },
                )
                .unwrap();
        assert_eq!(reply1.provider, "CLAUDE");
        assert!(reply1.placement.y >= 295);
        assert!(store.list_pending_questions().unwrap().is_empty());

        // 4. Device polls GET /docs/:id/replies and receives reply1.
        let replies = store.list_doc_replies(&pushed.id).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id, reply1.id);

        // 5. Follow-up question & reply stacks cleanly below reply1 without overlapping.
        let stroke2 = Stroke {
            id: "s2".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.6,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: reply1.placement.y as f32 + 10.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1140.0,
                    y: reply1.placement.y as f32 + 30.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 2000,
            author_is_ai: false,
        };
        let ask2 = store
            .ask_inline(
                &pushed.id,
                &cfg,
                AskInlineRequest {
                    doc_id: pushed.id.clone(),
                    page: 0,
                    new_strokes: vec![stroke2.clone()],
                    all_page_strokes: vec![stroke1, stroke2],
                    existing_replies: vec![reply1.clone()],
                    device: None,
                    notes: None,
                },
            )
            .unwrap();
        let qid2 = ask2.pending_question_id.unwrap();
        let reply2 = store
            .answer_question(
                &qid2,
                AgentReplyRequest {
                    reply_text: "Universal compaction trades more space for lower write amp."
                        .into(),
                    agent: Some("Gemini".into()),
                    handwriting_summary: None,
                },
            )
            .unwrap();
        assert!(!reply2.placement.intersects(&reply1.placement));
        assert!(reply2.placement.y >= reply1.placement.bottom());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ask_inline_opt_with_mock_saves_qa_reply_and_propagates_errors_cleanly() {
        let tmp = std::env::temp_dir().join(format!("kainote_mock_bot_q_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let cfg = AppConfig::default();

        let pushed = store
            .push_doc(PushDocRequest {
                title: "B-Trees & WAL".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                content: "# B-Trees\n\nWrite-ahead logging guarantees crash durability.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let stroke_ok = Stroke {
            id: "s_ok".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.4,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: 240.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1150.0,
                    y: 265.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 500,
            author_is_ai: false,
        };

        // 1. Mock bot returning structured Q/A -> saved as CLAUDE reply, zero pending orphans.
        let ask_ok = crate::bots::with_mock(
            |_bot, req| {
                assert_eq!(req.images.len(), 1);
                assert!(req.images[0].starts_with(b"\x89PNG"));
                assert!(req.search.is_none());
                Ok("Q: Why WAL before page flush?\nA: Steal/no-force recovery replays committed redo records and rolls back uncommitted pages.".into())
            },
            || {
                store
                    .ask_inline_opt(
                        &pushed.id,
                        &cfg,
                        AskInlineRequest {
                            doc_id: pushed.id.clone(),
                            page: 0,
                            new_strokes: vec![stroke_ok.clone()],
                            all_page_strokes: vec![stroke_ok],
                            existing_replies: vec![],
                            device: None,
                            notes: None,
                        },
                        true,
                    )
                    .unwrap()
            },
        );
        assert!(ask_ok.pending_question_id.is_none());
        let rep = ask_ok.reply.expect("expected immediate bot reply");
        assert_eq!(rep.provider, "CLAUDE");
        assert_eq!(
            rep.handwriting_summary.as_deref(),
            Some("Why WAL before page flush?")
        );
        assert!(rep.reply_text.contains("Steal/no-force recovery"));
        assert!(store.list_pending_questions().unwrap().is_empty());

        // 2. Mock bot returning Err -> propagates Err, removes pending files, saves ZERO fake ERR reply.
        let stroke_err = Stroke {
            id: "s_err".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.2,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: 380.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1140.0,
                    y: 400.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 600,
            author_is_ai: false,
        };
        let res_err = crate::bots::with_mock(
            |_bot, _req| bail!("simulated provider outage"),
            || {
                store.ask_inline_opt(
                    &pushed.id,
                    &cfg,
                    AskInlineRequest {
                        doc_id: pushed.id.clone(),
                        page: 0,
                        new_strokes: vec![stroke_err.clone()],
                        all_page_strokes: vec![stroke_err],
                        existing_replies: vec![rep.clone()],
                        device: None,
                        notes: None,
                    },
                    true,
                )
            },
        );
        let err_msg = format!("{:#}", res_err.unwrap_err());
        assert!(err_msg.contains("simulated provider outage"));

        let saved_replies = store.list_doc_replies(&pushed.id).unwrap();
        assert_eq!(saved_replies.len(), 1);
        assert_ne!(saved_replies[0].provider, "ERR");
        assert!(!saved_replies[0].reply_text.contains("error"));
        assert!(store.list_pending_questions().unwrap().is_empty());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_api_key_bot_returns_err_not_reply_text() {
        let tmp = std::env::temp_dir().join(format!("kainote_err_q_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let mut cfg = AppConfig::default();
        cfg.bots.insert(
            "claude_api".into(),
            BotConfig {
                kind: BotKind::Anthropic,
                command: Vec::new(),
                base_url: None,
                model: Some("claude-sonnet-4-5".into()),
                api_key: None,
                search: Vec::new(),
                timeout: "5s".into(),
            },
        );
        cfg.reply = "claude_api".into();

        let pushed = store
            .push_doc(PushDocRequest {
                title: "API Error Propagation".into(),
                category: DocCategory::Plan,
                source: None,
                kind: DocKind::Markdown,
                content: "# Test\n\nEnsure errors never masquerade as reply text.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let stroke = Stroke {
            id: "s_err".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.0,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: 220.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1120.0,
                    y: 240.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 1,
            author_is_ai: false,
        };

        let res = store.ask_inline_opt(
            &pushed.id,
            &cfg,
            AskInlineRequest {
                doc_id: pushed.id.clone(),
                page: 0,
                new_strokes: vec![stroke.clone()],
                all_page_strokes: vec![stroke],
                existing_replies: vec![],
                device: None,
                notes: None,
            },
            true,
        );
        assert!(res.is_err(), "missing API key must propagate Err");
        assert!(store.list_doc_replies(&pushed.id).unwrap().is_empty());
        assert!(store.list_pending_questions().unwrap().is_empty());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pw3_compact_inline_ask_uses_pw3_crop_and_reply_bounds() {
        use crate::store::Store;
        use kainote_protocol::{
            AgentReplyRequest, DeviceId, DocCategory, DocKind, PushDocRequest, StrokePoint,
        };

        let tmp = std::env::temp_dir().join(format!("kainote_ai_pw3_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let cfg = AppConfig::default();

        let pushed = store
            .push_doc(PushDocRequest {
                title: "Compact Ask Test".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                content: "# Compact Ask\n\nWait-free snapshot reads require monotonic counters.\n"
                    .into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let stroke = Stroke {
            id: "s_pw3".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.2,
            points: vec![
                StrokePoint {
                    x: 200.0,
                    y: 340.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 420.0,
                    y: 380.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 100,
            author_is_ai: false,
        };

        let ask_resp = store
            .ask_inline(
                &pushed.id,
                &cfg,
                AskInlineRequest {
                    doc_id: pushed.id.clone(),
                    page: 0,
                    new_strokes: vec![stroke.clone()],
                    all_page_strokes: vec![stroke],
                    existing_replies: vec![],
                    device: Some(DeviceId::KindlePw3),
                    notes: None,
                },
            )
            .unwrap();
        let qid = ask_resp.pending_question_id.unwrap();
        let pending = store.list_pending_questions().unwrap();
        assert_eq!(pending[0].device, Some(DeviceId::KindlePw3));
        assert!(Path::new(&pending[0].crop_image_path).exists());

        let reply = store
            .answer_question(
                &qid,
                AgentReplyRequest {
                    reply_text: "Monotonic sequence IDs prevent torn reads cleanly.".into(),
                    agent: Some("Claude".into()),
                    handwriting_summary: None,
                },
            )
            .unwrap();
        assert!(
            reply.placement.right() <= 1072 && reply.placement.bottom() <= 1448,
            "PW3 reply placement {:?} exceeds 1072x1448 viewport",
            reply.placement
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}

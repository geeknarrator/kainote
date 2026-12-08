//! Ask AI from the Kindle overlay: the Kindle sends a page of a book open in the stock Kindle
//! reader (as an image, since the daemon has no copy of the book) with the handwriting to
//! answer. The page goes to the reply bot with the handwriting drawn in red, like a margin
//! Ask in Kainote's own documents.

use anyhow::{bail, Context, Result};
use base64::Engine;
use kainote_protocol::{OverlayAskRequest, OverlayAskResponse, Rect, Stroke, ToolKind};

use crate::ai::parse_qa_reply;
use crate::bots::BotRequest;
use crate::config::AppConfig;
use crate::exporter::render_annotated_crop_png_for_ai;

/// Largest page edge accepted (the Kindle sends 1072x1448).
const MAX_PAGE_DIMENSION: u32 = 4096;

pub fn answer(cfg: &AppConfig, req: &OverlayAskRequest) -> Result<OverlayAskResponse> {
    if cfg.reply.trim().is_empty() {
        bail!("no reply bot configured: set `reply` in ~/.kainote/config.toml");
    }
    let bot = cfg.bot(&cfg.reply)?.clone();
    let provider = cfg.reply.trim().to_ascii_uppercase();

    let ink: Vec<&Stroke> = req
        .question_strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if ink.is_empty() {
        bail!("no handwriting to ask about");
    }

    let (w, h, gray) = decode_page(req)?;
    let all: Vec<&Stroke> = if req.all_strokes.is_empty() {
        ink.clone()
    } else {
        req.all_strokes
            .iter()
            .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
            .collect()
    };
    // The whole page: the question often points at a passage some distance away.
    let image = render_annotated_crop_png_for_ai(w, h, &gray, Rect::new(0, 0, w, h), &all, &[])?;
    let prompt = build_prompt(req, cfg.reply_max_words);

    let raw = crate::bots::complete(
        &bot,
        &BotRequest {
            system: "",
            prompt: &prompt,
            images: std::slice::from_ref(&image),
            search: None,
            max_output_tokens: 300,
        },
    )
    .context("reply bot call failed")?;
    let (handwriting_summary, reply_text) = parse_qa_reply(&raw, None);
    if reply_text.trim().is_empty() {
        bail!("the reply bot returned an empty answer");
    }
    Ok(OverlayAskResponse {
        handwriting_summary,
        reply_text,
        provider,
    })
}

fn decode_page(req: &OverlayAskRequest) -> Result<(u32, u32, Vec<u8>)> {
    let png = base64::engine::general_purpose::STANDARD
        .decode(req.page_png_base64.as_bytes())
        .context("page image is not valid base64")?;
    let img = image::load_from_memory(&png)
        .context("page image is not a readable PNG")?
        .to_luma8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || w > MAX_PAGE_DIMENSION || h > MAX_PAGE_DIMENSION {
        bail!("page image has an unusable size {w}x{h}");
    }
    Ok((w, h, img.into_raw()))
}

fn build_prompt(req: &OverlayAskRequest, max_words: usize) -> String {
    let mut p = String::from(
        "You are a reading assistant on the user's Kindle e-reader.\n\
The attached image is the page of the book they are reading right now. Their handwritten \
note, question or markup is drawn on it in RED INK (highlighter in yellow).\n",
    );
    if !req.prior_replies.is_empty() {
        p.push_str("Earlier answers on this page (the new note may follow up on them):\n");
        for r in req.prior_replies.iter().rev().take(3).rev() {
            if let Some(q) = &r.handwriting_summary {
                p.push_str(&format!("- Q: {q}\n"));
            }
            p.push_str(&format!("  A: {}\n", r.reply_text));
        }
        p.push('\n');
    }
    p.push_str(&format!(
        "Read their handwriting and the passage it marks, and respond in EXACTLY this 2-line format:\n\
Q: <concise transcription of the handwritten question, or the phrase they circled or marked, max 16 words>\n\
A: <direct, clear answer grounded in the page, max {max_words} words>\n\
Rules:\n\
- Plain text only (no markdown, bold asterisks or code fences).\n\
- Always include both the Q: line and the A: line."
    ));
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::StrokePoint;

    fn page_png_b64(w: u32, h: u32) -> String {
        let mut img = image::GrayImage::from_pixel(w, h, image::Luma([255u8]));
        for y in 100..140 {
            for x in 50..400 {
                img.put_pixel(x, y, image::Luma([30u8]));
            }
        }
        let mut bytes = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn stroke() -> Stroke {
        Stroke {
            id: "q1".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.4,
            points: vec![
                StrokePoint {
                    x: 60.0,
                    y: 200.0,
                    pressure: 0.7,
                },
                StrokePoint {
                    x: 300.0,
                    y: 220.0,
                    pressure: 0.7,
                },
            ],
            timestamp_ms: 0,
            author_is_ai: false,
        }
    }

    fn request() -> OverlayAskRequest {
        OverlayAskRequest {
            width: 1072,
            height: 1448,
            page_png_base64: page_png_b64(1072, 1448),
            question_strokes: vec![stroke()],
            all_strokes: vec![stroke()],
            prior_replies: Vec::new(),
            device: None,
        }
    }

    fn cfg_with_reply_bot() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.reply = cfg
            .bots
            .keys()
            .next()
            .cloned()
            .expect("default config defines bots");
        cfg
    }

    #[test]
    fn answers_with_page_image_and_parses_q_and_a() {
        let cfg = cfg_with_reply_bot();
        let seen = std::rc::Rc::new(std::cell::RefCell::new((0usize, String::new())));
        let seen2 = seen.clone();
        let resp = crate::bots::with_mock(
            move |_bot, req| {
                *seen2.borrow_mut() = (req.images.len(), req.prompt.to_string());
                Ok("Q: what does this mean\nA: It means the obvious thing.".to_string())
            },
            || answer(&cfg, &request()),
        )
        .unwrap();
        assert_eq!(
            resp.handwriting_summary.as_deref(),
            Some("what does this mean")
        );
        assert_eq!(resp.reply_text, "It means the obvious thing.");
        assert_eq!(resp.provider, cfg.reply.trim().to_ascii_uppercase());
        let (images, prompt) = seen.borrow().clone();
        assert_eq!(images, 1);
        assert!(prompt.contains("Kindle"));
    }

    #[test]
    fn rejects_missing_bot_empty_ink_and_bad_images() {
        let mut cfg = cfg_with_reply_bot();
        let mut req = request();
        req.question_strokes.clear();
        assert!(answer(&cfg, &req).is_err());

        let mut req = request();
        req.page_png_base64 = "not base64!".into();
        assert!(answer(&cfg, &req).is_err());

        cfg.reply.clear();
        assert!(answer(&cfg, &request()).is_err());
    }
}

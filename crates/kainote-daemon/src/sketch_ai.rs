use std::fs;
use std::path::Path;

use anyhow::{bail, Result};
use chrono::Utc;
use kainote_protocol::{
    InlineReply, Rect, SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke, ToolKind,
};
use serde_json::Value;
use uuid::Uuid;

use crate::ai::{compute_reply_placement_in, parse_qa_reply, sanitize_margin_reply};
use crate::bots::{BotConfig, BotRequest};
use crate::config::AppConfig;

/// Logical coordinate grid exposed to the AI (`0..1000` x `0..1300`).
const VISION_W: u32 = 1000;
const VISION_H: u32 = 1300;
/// Compact physical vision image (`680x884` = ~800 vision tokens vs 1,733 before -> >2x faster prefill!).
const IMG_W: u32 = 680;
const IMG_H: u32 = 884;
const IMG_SCALE: f32 = 0.68;

struct RgbCanvas {
    buf: Vec<u8>,
}

impl RgbCanvas {
    fn new(r: u8, g: u8, b: u8) -> Self {
        let len = (IMG_W * IMG_H * 3) as usize;
        let mut buf = vec![0u8; len];
        for px in buf.as_chunks_mut::<3>().0 {
            *px = [r, g, b];
        }
        Self { buf }
    }

    #[inline]
    fn put(&mut self, x: u32, y: u32, col: [u8; 3]) {
        if x < IMG_W && y < IMG_H {
            let i = ((y * IMG_W + x) * 3) as usize;
            self.buf[i] = col[0];
            self.buf[i + 1] = col[1];
            self.buf[i + 2] = col[2];
        }
    }

    fn encode_png(&self) -> Result<Vec<u8>> {
        use image::codecs::png::PngEncoder;
        use image::{ExtendedColorType, ImageEncoder};

        let mut out = Vec::new();
        PngEncoder::new(&mut out).write_image(&self.buf, IMG_W, IMG_H, ExtendedColorType::Rgb8)?;
        Ok(out)
    }
}

/// Renders the active Sketchpad viewport into a compact `680x884` RGB PNG labeled with
/// logical `0..1000` x `0..1300` grid coordinates (`100`-unit lines):
/// - User strokes in bold crimson (`#C81428`)
/// - Prior AI strokes in bold royal blue (`#1450DC`)
pub fn render_sketch_vision_png(req: &SketchAskRequest) -> Result<Vec<u8>> {
    let mut img = RgbCanvas::new(252, 252, 250);
    let vw = req.view_w.max(100.0);
    let vh = req.view_h.max(100.0);

    // 1. Coordinate grid lines every 100 logical units (major lines at 500 & 1000)
    for gx in (100..VISION_W).step_by(100) {
        let px_x = ((gx as f32) * IMG_SCALE).round() as u32;
        let col = if gx == 500 {
            [165, 198, 232]
        } else {
            [216, 232, 248]
        };
        for y in 0..IMG_H {
            img.put(px_x, y, col);
        }
        draw_tiny_number(&mut img, px_x + 3, 5, gx, [90, 130, 175]);
        draw_tiny_number(&mut img, px_x + 3, IMG_H - 15, gx, [90, 130, 175]);
    }
    for gy in (100..VISION_H).step_by(100) {
        let px_y = ((gy as f32) * IMG_SCALE).round() as u32;
        let col = if gy == 500 || gy == 1000 {
            [165, 198, 232]
        } else {
            [216, 232, 248]
        };
        for x in 0..IMG_W {
            img.put(x, px_y, col);
        }
        draw_tiny_number(&mut img, 5, px_y + 3, gy, [90, 130, 175]);
        draw_tiny_number(&mut img, IMG_W - 38, px_y + 3, gy, [90, 130, 175]);
    }

    // 2. Render strokes mapped into physical [0..IMG_W, 0..IMG_H]
    let scale_x = IMG_W as f32 / vw;
    let scale_y = IMG_H as f32 / vh;
    let scale_avg = 0.5 * (scale_x + scale_y);

    for s in &req.strokes {
        if s.tool == ToolKind::Eraser || s.points.is_empty() {
            continue;
        }
        let color = if s.author_is_ai {
            [20, 80, 220] // Royal blue = AI's previous drawings
        } else if s.tool == ToolKind::Highlighter {
            [240, 210, 70]
        } else {
            [200, 20, 40] // Crimson red = User's handwriting/drawings
        };
        let radius = ((s.width * scale_avg * 0.62).clamp(1.5, 7.5)).ceil() as i32;

        if s.points.len() == 1 {
            let (vx, vy) = map_world_to_vision(s.points[0].x, s.points[0].y, req);
            stamp_disc(&mut img, vx * IMG_SCALE, vy * IMG_SCALE, radius, color);
        } else {
            for win in s.points.windows(2) {
                let (x0, y0) = map_world_to_vision(win[0].x, win[0].y, req);
                let (x1, y1) = map_world_to_vision(win[1].x, win[1].y, req);
                draw_rgb_seg(
                    &mut img,
                    x0 * IMG_SCALE,
                    y0 * IMG_SCALE,
                    x1 * IMG_SCALE,
                    y1 * IMG_SCALE,
                    radius,
                    color,
                );
            }
        }
    }

    img.encode_png()
}

fn map_world_to_vision(wx: f32, wy: f32, req: &SketchAskRequest) -> (f32, f32) {
    let vw = req.view_w.max(100.0);
    let vh = req.view_h.max(100.0);
    let nx = ((wx - req.view_x) / vw) * VISION_W as f32;
    let ny = ((wy - req.view_y) / vh) * VISION_H as f32;
    (nx, ny)
}

fn map_vision_to_world(nx: f32, ny: f32, req: &SketchAskRequest) -> (f32, f32) {
    let vw = req.view_w.max(100.0);
    let vh = req.view_h.max(100.0);
    (
        req.view_x + (nx / VISION_W as f32) * vw,
        req.view_y + (ny / VISION_H as f32) * vh,
    )
}

fn stamp_disc(img: &mut RgbCanvas, cx: f32, cy: f32, r: i32, col: [u8; 3]) {
    let ix = cx.round() as i32;
    let iy = cy.round() as i32;
    let r2 = r * r;
    for dy in -r..=r {
        let py = iy + dy;
        if py < 0 || py >= IMG_H as i32 {
            continue;
        }
        for dx in -r..=r {
            let px = ix + dx;
            if px < 0 || px >= IMG_W as i32 {
                continue;
            }
            if dx * dx + dy * dy <= r2 {
                img.put(px as u32, py as u32, col);
            }
        }
    }
}

fn draw_rgb_seg(img: &mut RgbCanvas, x0: f32, y0: f32, x1: f32, y1: f32, r: i32, col: [u8; 3]) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = (dx.hypot(dy) / (r as f32 * 0.5).max(1.0)).ceil().max(1.0) as usize;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        stamp_disc(img, x0 + dx * t, y0 + dy * t, r, col);
    }
}

/// Tiny 3x5 pixel scaled x2 (`6x10`) bitmap digits for grid coordinate labels (`100`..`1200`).
fn draw_tiny_number(img: &mut RgbCanvas, mut x: u32, y: u32, val: u32, col: [u8; 3]) {
    const DIGITS: [u16; 10] = [
        0b111_101_101_101_111, // 0
        0b010_110_010_010_111, // 1
        0b111_001_111_100_111, // 2
        0b111_001_111_001_111, // 3
        0b101_101_111_001_001, // 4
        0b111_100_111_001_111, // 5
        0b111_100_111_101_111, // 6
        0b111_001_001_010_010, // 7
        0b111_101_111_101_111, // 8
        0b111_101_111_001_111, // 9
    ];
    for ch in val.to_string().bytes() {
        let idx = (ch.saturating_sub(b'0') as usize).min(9);
        let bits = DIGITS[idx];
        for row in 0..5u32 {
            for col_i in 0..3u32 {
                let bit = 14 - (row * 3 + col_i);
                if (bits >> bit) & 1 == 1 {
                    for sy in 0..2 {
                        for sx in 0..2 {
                            let px = x + col_i * 2 + sx;
                            let py = y + row * 2 + sy;
                            img.put(px, py, col);
                        }
                    }
                }
            }
        }
        x += 8;
    }
}

#[derive(Clone, Debug)]
struct VisionStrokeInfo {
    author_is_ai: bool,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    chord: f32,
    straightness: f32,
    pts: Vec<(f32, f32)>,
}

fn collect_vision_strokes(req: &SketchAskRequest) -> Vec<VisionStrokeInfo> {
    let mut out = Vec::new();
    for s in &req.strokes {
        if s.tool == ToolKind::Eraser || s.points.is_empty() {
            continue;
        }
        let mut pts = Vec::with_capacity(s.points.len());
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut path_len = 0.0f32;

        for (i, p) in s.points.iter().enumerate() {
            let (vx, vy) = map_world_to_vision(p.x, p.y, req);
            min_x = min_x.min(vx);
            min_y = min_y.min(vy);
            max_x = max_x.max(vx);
            max_y = max_y.max(vy);
            if i > 0 {
                let prev: (f32, f32) = pts[i - 1];
                path_len += (vx - prev.0).hypot(vy - prev.1);
            }
            pts.push((vx, vy));
        }

        if max_x < -80.0 || max_y < -80.0 || min_x > 1080.0 || min_y > 1380.0 {
            continue;
        }

        let first = pts[0];
        let last = *pts.last().unwrap();
        let chord = (last.0 - first.0).hypot(last.1 - first.1);

        out.push(VisionStrokeInfo {
            author_is_ai: s.author_is_ai,
            min_x,
            min_y,
            max_x,
            max_y,
            chord,
            straightness: chord / path_len.max(1.0),
            pts,
        });
    }
    out
}

pub fn build_sketch_prompt(req: &SketchAskRequest) -> String {
    let mut stroke_summary = String::new();
    let visible: Vec<&Stroke> = req
        .strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    let start_idx = visible.len().saturating_sub(28);
    for (idx, s) in visible[start_idx..].iter().enumerate() {
        if let Some((min_x, min_y, max_x, max_y)) = s.world_bounds() {
            let (vx0, vy0) = map_world_to_vision(min_x, min_y, req);
            let (vx1, vy1) = map_world_to_vision(max_x, max_y, req);
            if vx1 < -50.0 || vy1 < -50.0 || vx0 > 1050.0 || vy0 > 1350.0 {
                continue;
            }
            let who = if s.author_is_ai {
                "AI(blue)"
            } else {
                "USER(red)"
            };
            let p_first = map_world_to_vision(s.points[0].x, s.points[0].y, req);
            let p_last =
                map_world_to_vision(s.points.last().unwrap().x, s.points.last().unwrap().y, req);
            stroke_summary.push_str(&format!(
                "  #{}: {} bbox=[{:.0},{:.0}]..[{:.0},{:.0}] start=({:.0},{:.0}) end=({:.0},{:.0})\n",
                idx + 1,
                who,
                vx0,
                vy0,
                vx1,
                vy1,
                p_first.0,
                p_first.1,
                p_last.0,
                p_last.1
            ));
        }
    }

    format!(
        "You are collaborating on an unlimited e-ink Sketchpad (`1000` wide x `1300` tall coordinate grid shown in the image).\n\
         - RED ink = the user's strokes.\n\
         - BLUE ink = your own previous AI strokes.\n\
         - Light blue lines mark every 100 units (`x` in `0..1000` left-to-right, `y` in `0..1300` top-to-bottom).\n\
         \n\
         Recent strokes in `0..1000 x 0..1300` grid coordinates:\n\
         {stroke_summary}\n\
         INSTRUCTIONS — JUDGE WHETHER TO SKETCH ON THE CANVAS OR SEND AN OVERLAY REPLY:\n\
         1. Inspect what the user drew or wrote, and choose the single best response mode:\n\
            - **SKETCH ON CANVAS (`\"mode\": \"sketch\"`, with `\"draw\": [...]`)** when:\n\
              * The user asked you to draw or sketch an idea, architecture diagram, flowchart, state machine, data structure, or visual note.\n\
              * The user drew an incomplete diagram, flowchart, box-and-arrow layout, or shape to extend, annotate, or complete.\n\
              * The user wrote a short equation or visual problem (`3x + 5 = 20`, `2 + 2 =`) expecting an inline drawn solution.\n\
            - **OVERLAY REPLY CARD (`\"mode\": \"reply\"`, with `\"question\"` + `\"reply\"`)** when:\n\
              * The user wrote a handwritten question, brainstorm note, or asked for an explanation, design critique, architecture review, debugging advice, or multi-sentence answer where clean typeset text in a collapsible overlay card is clearer than block letters on the canvas.\n\
         2. Place new shapes and labels in open space near the relevant sketch elements, and NEVER draw directly on top of existing RED user strokes.\n\
         3. Respond ONLY with a single valid JSON object in ONE of these two schemas (no markdown prose outside JSON):\n\
            Schema A (Sketch directly onto canvas):\n\
            {{\"mode\": \"sketch\", \"draw\": [\n\
              {{\"op\": \"rect\", \"x\": 470, \"y\": 460, \"w\": 180, \"h\": 80, \"width\": 3.8}},\n\
              {{\"op\": \"arrow\", \"x1\": 300, \"y1\": 500, \"x2\": 460, \"y2\": 500, \"width\": 3.8}},\n\
              {{\"op\": \"line\", \"x1\": 100, \"y1\": 200, \"x2\": 300, \"y2\": 200, \"width\": 4.0}},\n\
              {{\"op\": \"circle\", \"cx\": 500, \"cy\": 300, \"r\": 42, \"width\": 4.0}},\n\
              {{\"op\": \"cross\", \"cx\": 320, \"cy\": 300, \"r\": 28, \"width\": 3.8}},\n\
              {{\"op\": \"polyline\", \"points\": [[200,300],[240,260],[280,300]], \"smooth\": true, \"closed\": false, \"width\": 3.8}},\n\
              {{\"op\": \"text\", \"x\": 480, \"y\": 488, \"text\": \"CACHE\", \"size\": 26}}\n\
            ]}}\n\
            Schema B (Collapsible typeset overlay reply card):\n\
            {{\"mode\": \"reply\", \"question\": \"<concise 3-12 word summary of user's handwritten prompt or diagram>\", \"reply\": \"<direct, insightful, meaningful plain-text response, max 60 words>\"}}\n\
         Output ONLY valid JSON."
    )
}

pub fn parse_sketch_ai_strokes(raw: &str, req: &SketchAskRequest) -> Result<Vec<Stroke>> {
    let start = raw
        .find('{')
        .or_else(|| raw.find('['))
        .ok_or_else(|| anyhow::anyhow!("AI output contained no JSON drawing object"))?;
    let end = if raw.as_bytes()[start] == b'{' {
        raw.rfind('}')
            .ok_or_else(|| anyhow::anyhow!("unclosed JSON object in AI output"))?
    } else {
        raw.rfind(']')
            .ok_or_else(|| anyhow::anyhow!("unclosed JSON array in AI output"))?
    };
    let json_slice = &raw[start..=end];
    let val: Value = serde_json::from_str(json_slice)?;

    let ops = if let Some(arr) = val.get("draw").and_then(|v| v.as_array()) {
        arr.as_slice()
    } else if let Some(arr) = val.get("strokes").and_then(|v| v.as_array()) {
        arr.as_slice()
    } else if let Some(arr) = val.as_array() {
        arr.as_slice()
    } else {
        bail!("JSON missing `draw` array");
    };

    let scale_w = (req.view_w.max(100.0) / VISION_W as f32).clamp(0.25, 4.0);
    let map = |vx: f32, vy: f32| map_vision_to_world(vx, vy, req);
    let infos = collect_vision_strokes(req);
    let mut out = Vec::new();

    for item in ops {
        let op = item
            .get("op")
            .or_else(|| item.get("type"))
            .or_else(|| item.get("shape"))
            .or_else(|| item.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let width = (item.get("width").and_then(|v| v.as_f64()).unwrap_or(4.0) as f32 * scale_w)
            .clamp(2.2, 10.0);

        match op.as_str() {
            "line" | "segment" => {
                let Some((x1, y1, x2, y2)) = endpoints_field(item) else {
                    continue;
                };
                out.push(crate::ink::line_mapped(x1, y1, x2, y2, width, map));
            }
            "arrow" => {
                let Some((x1, y1, x2, y2)) = endpoints_field(item) else {
                    continue;
                };
                out.extend(crate::ink::arrow_mapped(x1, y1, x2, y2, width, map));
            }
            "circle" | "ellipse" | "oval" | "o" => {
                let Some((raw_cx, raw_cy)) = center_field(item) else {
                    continue;
                };
                let rx = f32_field(item, "rx")
                    .or_else(|| f32_field(item, "r"))
                    .or_else(|| f32_field(item, "radius"))
                    .or_else(|| f32_field(item, "size"))
                    .unwrap_or(40.0);
                let ry = f32_field(item, "ry")
                    .or_else(|| f32_field(item, "r"))
                    .or_else(|| f32_field(item, "radius"))
                    .unwrap_or(rx);
                let (cx, cy) = nudge_away_from_user_ink(raw_cx, raw_cy, rx.max(ry), &infos);
                if (rx - ry).abs() <= f32::EPSILON {
                    out.push(crate::ink::circle_mapped(cx, cy, rx, width, map));
                } else {
                    out.push(crate::ink::ellipse_mapped(cx, cy, rx, ry, width, map));
                }
            }
            "cross" | "x" | "x_mark" => {
                let Some((raw_cx, raw_cy)) = center_field(item) else {
                    continue;
                };
                let r = f32_field(item, "r")
                    .or_else(|| f32_field(item, "radius"))
                    .or_else(|| f32_field(item, "size"))
                    .unwrap_or(36.0);
                let (cx, cy) = nudge_away_from_user_ink(raw_cx, raw_cy, r, &infos);
                out.extend(crate::ink::cross_mapped(cx, cy, r, width, map));
            }
            "rect" | "rectangle" | "box" => {
                let (Some(x), Some(y)) = (f32_field(item, "x"), f32_field(item, "y")) else {
                    continue;
                };
                let (Some(w), Some(h)) = (
                    f32_field(item, "w").or_else(|| f32_field(item, "width_box")),
                    f32_field(item, "h").or_else(|| f32_field(item, "height")),
                ) else {
                    continue;
                };
                out.push(crate::ink::rect_mapped(x, y, w, h, width, map));
            }
            "polyline" | "path" | "curve" => {
                let Some(arr) = item.get("points").and_then(|v| v.as_array()) else {
                    continue;
                };
                let mut pts = Vec::with_capacity(arr.len());
                for p in arr {
                    if let Some(pair) = p.as_array() {
                        if pair.len() >= 2 {
                            if let (Some(px), Some(py)) = (pair[0].as_f64(), pair[1].as_f64()) {
                                pts.push((px as f32, py as f32));
                            }
                        }
                    } else if let (Some(px), Some(py)) = (f32_field(p, "x"), f32_field(p, "y")) {
                        pts.push((px, py));
                    }
                }
                if pts.len() >= 2 {
                    let closed = item
                        .get("closed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let smooth = item
                        .get("smooth")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    out.push(crate::ink::polyline_mapped(
                        &pts, closed, smooth, width, map,
                    ));
                }
            }
            "text" | "label" => {
                let (Some(x), Some(y)) = (f32_field(item, "x"), f32_field(item, "y")) else {
                    continue;
                };
                let Some(txt) = item.get("text").and_then(|v| v.as_str()) else {
                    continue;
                };
                let sz = f32_field(item, "size").unwrap_or(28.0).clamp(14.0, 96.0);
                let text_w = (sz * 0.11 * scale_w).clamp(2.2, 6.5);
                out.extend(crate::ink::text_mapped(x, y, txt, sz, text_w, map));
            }
            _ => {}
        }
    }

    Ok(out)
}

pub struct ParsedSketchOutput {
    pub strokes: Vec<Stroke>,
    pub reply: Option<InlineReply>,
}

fn build_sketch_inline_reply(
    question: Option<String>,
    reply_raw: &str,
    req: &SketchAskRequest,
    badge: &str,
) -> Option<InlineReply> {
    let clean = sanitize_margin_reply(reply_raw);
    if clean.is_empty() {
        return None;
    }
    let user_strokes: Vec<&Stroke> = req
        .strokes
        .iter()
        .filter(|s| !s.author_is_ai && s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    let tail_start = user_strokes.len().saturating_sub(6);
    let anchor_strokes = &user_strokes[tail_start..];
    let stroke_ids: Vec<String> = anchor_strokes.iter().map(|s| s.id.clone()).collect();

    let mut min_wy = f32::INFINITY;
    let mut max_wy = f32::NEG_INFINITY;
    for s in anchor_strokes {
        if let Some((_, y0, _, y1)) = s.world_bounds() {
            min_wy = min_wy.min(y0);
            max_wy = max_wy.max(y1);
        }
    }
    let anchor_y = if min_wy.is_finite() {
        min_wy.max(96.0) as u32
    } else {
        (req.view_y.max(0.0) + 180.0) as u32
    };
    let anchor_h = if max_wy.is_finite() && min_wy.is_finite() {
        (max_wy - min_wy).clamp(24.0, 400.0) as u32
    } else {
        48
    };
    let vw = req.view_w.round().clamp(320.0, 2400.0) as u32;
    let vh = req.view_h.round().clamp(320.0, 2400.0) as u32;
    let anchor_rect = Rect::new(
        vw.saturating_sub(420),
        anchor_y.min(vh.saturating_sub(140)),
        320,
        anchor_h,
    );
    let placement = compute_reply_placement_in(anchor_rect, &clean, &[], vw, vh);
    let q_clean = question
        .map(|q| sanitize_margin_reply(&q))
        .filter(|q| !q.is_empty());

    Some(InlineReply {
        id: Uuid::new_v4().to_string()[..8].to_string(),
        page: 0,
        anchor_id: None,
        stroke_ids,
        placement,
        handwriting_summary: q_clean,
        reply_text: clean,
        provider: badge.to_string(),
        created_at: Utc::now().to_rfc3339(),
        thread: Vec::new(),
        highlights: Vec::new(),
    })
}

/// Parses hybrid Sketchpad AI output: either `"draw"` canvas strokes, a `"reply"` overlay card, or both.
pub fn parse_sketch_ai_output(
    raw: &str,
    req: &SketchAskRequest,
    badge: &str,
) -> Result<ParsedSketchOutput> {
    let trimmed = raw.trim();
    if let Some(start) = trimmed.find('{').or_else(|| trimmed.find('[')) {
        let end_opt = if trimmed.as_bytes()[start] == b'{' {
            trimmed.rfind('}')
        } else {
            trimmed.rfind(']')
        };
        if let Some(end) = end_opt {
            if end > start {
                if let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                    let mut reply: Option<InlineReply> = None;
                    let q_field = val
                        .get("question")
                        .or_else(|| val.get("summary"))
                        .or_else(|| val.get("title"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);

                    if let Some(rep_val) = val
                        .get("reply")
                        .or_else(|| val.get("answer"))
                        .or_else(|| val.get("comment"))
                        .or_else(|| val.get("message"))
                    {
                        if let Some(rep_str) = rep_val.as_str() {
                            reply = build_sketch_inline_reply(q_field, rep_str, req, badge);
                        } else if let Some(rep_obj) = rep_val.as_object() {
                            let nested_q = rep_obj
                                .get("question")
                                .or_else(|| rep_obj.get("summary"))
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                                .or(q_field);
                            if let Some(txt) = rep_obj
                                .get("text")
                                .or_else(|| rep_obj.get("answer"))
                                .or_else(|| rep_obj.get("reply"))
                                .and_then(|v| v.as_str())
                            {
                                reply = build_sketch_inline_reply(nested_q, txt, req, badge);
                            }
                        }
                    }

                    let has_draw =
                        val.get("draw").is_some() || val.get("strokes").is_some() || val.is_array();
                    let strokes = if has_draw {
                        parse_sketch_ai_strokes(trimmed, req).unwrap_or_default()
                    } else {
                        Vec::new()
                    };

                    if !strokes.is_empty() || reply.is_some() {
                        return Ok(ParsedSketchOutput { strokes, reply });
                    }
                }
            }
        }
    }

    // Graceful fallback if the model answered in plain prose / `Q: ... A: ...` instead of JSON:
    let (q_opt, ans) = parse_qa_reply(trimmed, None);
    if let Some(rep) = build_sketch_inline_reply(q_opt, &ans, req, badge) {
        return Ok(ParsedSketchOutput {
            strokes: Vec::new(),
            reply: Some(rep),
        });
    }

    bail!("AI output contained neither valid drawing ops nor a reply message")
}

/// Nudges a symbol (`circle` / `cross`) away from existing compact user marks so AI never
/// stamps directly over the user's handwriting or freehand symbols on non-grid sketches.
fn nudge_away_from_user_ink(
    cx: f32,
    cy: f32,
    radius: f32,
    infos: &[VisionStrokeInfo],
) -> (f32, f32) {
    let clearance = (radius * 0.78 + 8.0).max(18.0);
    let collides = |tx: f32, ty: f32| -> bool {
        for s in infos {
            if s.author_is_ai {
                continue;
            }
            // Ignore long straight structural/divider lines so symbols can sit inside boxes/axes.
            if s.straightness >= 0.78 && s.chord >= 145.0 {
                continue;
            }
            if tx < s.min_x - clearance
                || tx > s.max_x + clearance
                || ty < s.min_y - clearance
                || ty > s.max_y + clearance
            {
                continue;
            }
            if s.pts
                .iter()
                .any(|&(px, py)| (px - tx).hypot(py - ty) < clearance)
            {
                return true;
            }
        }
        false
    };

    if !collides(cx, cy) {
        return (cx, cy);
    }

    const DIRS: [(f32, f32); 8] = [
        (1.0, 0.0),
        (-1.0, 0.0),
        (0.0, 1.0),
        (0.0, -1.0),
        (0.707, 0.707),
        (-0.707, 0.707),
        (0.707, -0.707),
        (-0.707, -0.707),
    ];
    for ring in [1.6f32, 2.5, 3.5] {
        let step = clearance * ring;
        for &(dx, dy) in &DIRS {
            let nx = (cx + dx * step).clamp(45.0, VISION_W as f32 - 45.0);
            let ny = (cy + dy * step).clamp(45.0, VISION_H as f32 - 45.0);
            if !collides(nx, ny) {
                return (nx, ny);
            }
        }
    }
    (cx, cy)
}

fn f32_field(v: &Value, key: &str) -> Option<f32> {
    v.get(key).and_then(|n| n.as_f64()).map(|n| n as f32)
}

fn pair_field(v: &Value, key: &str) -> Option<(f32, f32)> {
    let val = v.get(key)?;
    if let Some(arr) = val.as_array() {
        if arr.len() >= 2 {
            return Some((arr[0].as_f64()? as f32, arr[1].as_f64()? as f32));
        }
    }
    Some((f32_field(val, "x")?, f32_field(val, "y")?))
}

fn center_field(item: &Value) -> Option<(f32, f32)> {
    if let (Some(cx), Some(cy)) = (f32_field(item, "cx"), f32_field(item, "cy")) {
        return Some((cx, cy));
    }
    if let (Some(x), Some(y)) = (f32_field(item, "x"), f32_field(item, "y")) {
        return Some((x, y));
    }
    pair_field(item, "center").or_else(|| pair_field(item, "pos"))
}

fn endpoints_field(item: &Value) -> Option<(f32, f32, f32, f32)> {
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
        f32_field(item, "x1"),
        f32_field(item, "y1"),
        f32_field(item, "x2"),
        f32_field(item, "y2"),
    ) {
        return Some((x1, y1, x2, y2));
    }
    let (x1, y1) = pair_field(item, "from").or_else(|| pair_field(item, "start"))?;
    let (x2, y2) = pair_field(item, "to").or_else(|| pair_field(item, "end"))?;
    Some((x1, y1, x2, y2))
}

pub struct PreparedSketchAsk {
    pub task_id: String,
    pub bot: BotConfig,
    pub badge: String,
    pub png_bytes: Vec<u8>,
    pub prompt: String,
}

pub fn prepare_sketch_ask(
    cfg: &AppConfig,
    data_dir: &Path,
    req: &SketchAskRequest,
) -> Result<PreparedSketchAsk> {
    let bot = cfg.bot(&cfg.sketch)?.clone();
    let badge = cfg.sketch.trim().to_ascii_uppercase();
    let png_bytes = render_sketch_vision_png(req)?;
    let tid = Uuid::new_v4().to_string()[..8].to_string();
    let tasks_dir = data_dir.join("sketch_tasks");
    fs::create_dir_all(&tasks_dir)?;
    let png_path = tasks_dir.join(format!("{tid}.png"));
    fs::write(&png_path, &png_bytes)?;

    let prompt = build_sketch_prompt(req);
    let init_status = SketchTaskStatus {
        task_id: tid.clone(),
        done: false,
        ai_strokes: Vec::new(),
        reply: None,
        error: None,
    };
    crate::store::atomic_write(
        &tasks_dir.join(format!("{tid}.json")),
        serde_json::to_string_pretty(&init_status)?.as_bytes(),
    )?;

    Ok(PreparedSketchAsk {
        task_id: tid,
        bot,
        badge,
        png_bytes,
        prompt,
    })
}

pub fn execute_sketch_job(
    tasks_dir: &Path,
    job: &PreparedSketchAsk,
    req: &SketchAskRequest,
) -> SketchTaskStatus {
    let task_id = &job.task_id;
    let badge = &job.badge;
    println!("[sketch-ai] evaluating task={task_id} via {badge}...");
    let call_res = crate::bots::complete(
        &job.bot,
        &BotRequest {
            system: "",
            prompt: &job.prompt,
            images: std::slice::from_ref(&job.png_bytes),
            search: None,
            max_output_tokens: 900,
        },
    );
    let status = match call_res {
        Ok(raw) => match parse_sketch_ai_output(&raw, req, badge) {
            Ok(parsed) => {
                if let Some(ref rep) = parsed.reply {
                    println!(
                        "[sketch-ai] task={task_id} [{badge}] chose OVERLAY REPLY -> {} (+{} strokes)",
                        rep.reply_text,
                        parsed.strokes.len()
                    );
                } else {
                    println!(
                        "[sketch-ai] task={task_id} [{badge}] chose SKETCH -> {} canvas strokes",
                        parsed.strokes.len()
                    );
                }
                SketchTaskStatus {
                    task_id: task_id.to_string(),
                    done: true,
                    ai_strokes: parsed.strokes,
                    reply: parsed.reply,
                    error: None,
                }
            }
            Err(e) => {
                eprintln!("[sketch-ai] parse error task={task_id}: {e:#} (raw={raw})");
                SketchTaskStatus {
                    task_id: task_id.to_string(),
                    done: true,
                    ai_strokes: Vec::new(),
                    reply: None,
                    error: Some(format!("AI parse error: {e}")),
                }
            }
        },
        Err(e) => {
            eprintln!("[sketch-ai] bot error task={task_id}: {e:#}");
            SketchTaskStatus {
                task_id: task_id.to_string(),
                done: true,
                ai_strokes: Vec::new(),
                reply: None,
                error: Some(format!("AI bot error: {e}")),
            }
        }
    };

    if let Ok(json) = serde_json::to_string_pretty(&status) {
        // Best-effort status file update; caller also receives `status` directly.
        let _ =
            crate::store::atomic_write(&tasks_dir.join(format!("{task_id}.json")), json.as_bytes());
    }
    status
}

pub fn make_immediate_response(
    strokes: Vec<Stroke>,
    reply: Option<InlineReply>,
) -> SketchAskResponse {
    SketchAskResponse {
        ai_strokes: strokes,
        reply,
        task_id: None,
    }
}

#[cfg(test)]
mod tests {
    use kainote_protocol::StrokePoint;

    use super::*;

    #[test]
    fn renders_vision_grid_and_parses_ai_draw_primitives() {
        let req = SketchAskRequest {
            doc_id: "sk1".into(),
            view_x: -200.0,
            view_y: 100.0,
            view_w: 1404.0,
            view_h: 1872.0,
            strokes: vec![Stroke {
                id: "u1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 4.0,
                points: vec![
                    StrokePoint {
                        x: 100.0,
                        y: 300.0,
                        pressure: 0.8,
                    },
                    StrokePoint {
                        x: 400.0,
                        y: 300.0,
                        pressure: 0.8,
                    },
                ],
                timestamp_ms: 1,
                author_is_ai: false,
            }],
        };

        let png = render_sketch_vision_png(&req).unwrap();
        assert!(png.starts_with(b"\x89PNG"));

        let ai_json = r#"```json
        {
          "draw": [
            {"op": "circle", "cx": 500, "cy": 650, "r": 45, "width": 4.2},
            {"op": "cross", "cx": 300, "cy": 450, "r": 36},
            {"op": "arrow", "x1": 200, "y1": 800, "x2": 500, "y2": 800},
            {"op": "text", "x": 350, "y": 950, "text": "NODE A", "size": 30}
          ]
        }
        ```"#;
        let strokes = parse_sketch_ai_strokes(ai_json, &req).unwrap();
        assert!(strokes.len() >= 8);
        assert!(strokes
            .iter()
            .all(|s| s.author_is_ai && !s.points.is_empty()));
    }

    #[test]
    fn parses_hybrid_sketch_vs_overlay_reply_modes() {
        let req = SketchAskRequest {
            doc_id: "sk2".into(),
            view_x: 0.0,
            view_y: 0.0,
            view_w: 1404.0,
            view_h: 1872.0,
            strokes: vec![Stroke {
                id: "q1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 3.8,
                points: vec![
                    StrokePoint {
                        x: 220.0,
                        y: 420.0,
                        pressure: 0.8,
                    },
                    StrokePoint {
                        x: 680.0,
                        y: 460.0,
                        pressure: 0.8,
                    },
                ],
                timestamp_ms: 10,
                author_is_ai: false,
            }],
        };

        let reply_json = r#"{"mode":"reply","question":"Why use Raft quorum?","reply":"Majority quorums guarantee any two leader-election or commit quorums intersect in at least one up-to-date node."}"#;
        let out_reply = parse_sketch_ai_output(reply_json, &req, "CLAUDE").unwrap();
        assert!(out_reply.strokes.is_empty());
        let rep = out_reply.reply.expect("expected InlineReply");
        assert_eq!(rep.provider, "CLAUDE");
        assert_eq!(
            rep.handwriting_summary.as_deref(),
            Some("Why use Raft quorum?")
        );
        assert!(rep.reply_text.contains("Majority quorums"));
        assert_eq!(rep.stroke_ids, vec!["q1".to_string()]);

        let sketch_json = r#"{"mode":"sketch","draw":[{"op":"circle","cx":500,"cy":600,"r":40}]}"#;
        let out_sketch = parse_sketch_ai_output(sketch_json, &req, "CLAUDE").unwrap();
        assert_eq!(out_sketch.strokes.len(), 1);
        assert!(out_sketch.reply.is_none());
    }
}

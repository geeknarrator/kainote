use std::f32::consts::TAU;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use kainote_protocol::{
    SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke, StrokePoint, ToolKind,
};
use serde_json::Value;
use uuid::Uuid;

use crate::ai::{resolve_cli_job, run_cli_job, AsyncCliJob};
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
        for px in buf.chunks_exact_mut(3) {
            px[0] = r;
            px[1] = g;
            px[2] = b;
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
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, IMG_W, IMG_H);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut writer = enc.write_header()?;
            writer.write_image_data(&self.buf)?;
        }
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
            [20, 80, 220] // Royal blue = AI's previous moves/drawings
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

fn draw_rgb_seg(
    img: &mut RgbCanvas,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: i32,
    col: [u8; 3],
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = (dx.hypot(dy) / (r as f32 * 0.5).max(1.0)).ceil().max(1.0) as usize;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        stamp_disc(img, x0 + dx * t, y0 + dy * t, r, col);
    }
}

/// Tiny 3x5 pixel scaled x2 (`6x10`) bitmap digits for grid coordinate labels (`100`..`1200`).
fn draw_tiny_number(
    img: &mut RgbCanvas,
    mut x: u32,
    y: u32,
    val: u32,
    col: [u8; 3],
) {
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
            let who = if s.author_is_ai { "AI(blue)" } else { "USER(red)" };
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
        "You are collaborating directly on an e-ink Sketchpad (`1000` wide x `1300` tall coordinate grid shown in the image).\n\
         - RED ink = the user's strokes.\n\
         - BLUE ink = your own previous AI strokes.\n\
         - Light blue lines mark every 100 units (`x` in `0..1000` left-to-right, `y` in `0..1300` top-to-bottom).\n\
         \n\
         Recent strokes in `0..1000 x 0..1300` grid coordinates:\n\
         {stroke_summary}\n\
         INSTRUCTIONS:\n\
         1. Understand what the user is doing on the canvas:\n\
            - If playing a game (like Tic-Tac-Toe, Hangman, Dots & Boxes, Pictionary, Connect-4): make ONLY your single next legal/smart move inside the exact empty cell/spot using the grid coordinates! Play whichever symbol (`O` via `circle` or `X` via `cross`) opposes the user's symbol (and if the user just drew an empty board/grid with no moves yet, make the opening move inside a cell!). If someone wins, you may also draw the winning strike-through line!\n\
            - If the user wrote a math expression (e.g. `3x + 5 = 20` or `2 + 2 =`), question, diagram, or incomplete sketch: draw the solution, missing architecture boxes/arrows, or requested drawing directly in clean open canvas space next to or below their ink!\n\
         2. NEVER return an empty `\"draw\": []` array—always draw at least one clear, visible response on the canvas.\n\
         3. DO NOT output prose explanations or markdown commentary—respond ONLY with a single JSON object containing `\"draw\"` commands that draw directly onto the canvas:\n\
         {{\"draw\": [\n\
           {{\"op\": \"circle\", \"cx\": 500, \"cy\": 450, \"r\": 42, \"width\": 4.2}},\n\
           {{\"op\": \"cross\", \"cx\": 320, \"cy\": 450, \"r\": 38, \"width\": 4.2}},\n\
           {{\"op\": \"line\", \"x1\": 100, \"y1\": 200, \"x2\": 300, \"y2\": 200, \"width\": 4.0}},\n\
           {{\"op\": \"arrow\", \"x1\": 300, \"y1\": 500, \"x2\": 460, \"y2\": 500, \"width\": 3.8}},\n\
           {{\"op\": \"rect\", \"x\": 470, \"y\": 460, \"w\": 180, \"h\": 80, \"width\": 3.8}},\n\
           {{\"op\": \"polyline\", \"points\": [[200,300],[240,260],[280,300]], \"smooth\": true, \"closed\": false, \"width\": 3.8}},\n\
           {{\"op\": \"text\", \"x\": 480, \"y\": 488, \"text\": \"CACHE\", \"size\": 26}}\n\
         ]}}\n\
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
                out.push(make_line_stroke(x1, y1, x2, y2, width, req));
            }
            "arrow" => {
                let Some((x1, y1, x2, y2)) = endpoints_field(item) else {
                    continue;
                };
                out.push(make_line_stroke(x1, y1, x2, y2, width, req));
                let dx = x2 - x1;
                let dy = y2 - y1;
                let len = dx.hypot(dy);
                if len > 6.0 {
                    let ux = dx / len;
                    let uy = dy / len;
                    let head = (len * 0.22).clamp(14.0, 28.0);
                    let wx1 = x2 - ux * head + (-uy) * head * 0.55;
                    let wy1 = y2 - uy * head + ux * head * 0.55;
                    let wx2 = x2 - ux * head - (-uy) * head * 0.55;
                    let wy2 = y2 - uy * head - ux * head * 0.55;
                    out.push(make_polyline_stroke(
                        &[(wx1, wy1), (x2, y2), (wx2, wy2)],
                        false,
                        false,
                        width,
                        req,
                    ));
                }
            }
            "circle" | "ellipse" | "oval" | "o" => {
                let Some((cx, cy)) = center_field(item) else {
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
                let steps = 40usize;
                let mut pts = Vec::with_capacity(steps + 2);
                for i in 0..=steps {
                    let a = (i as f32 / steps as f32) * (TAU + 0.08);
                    pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
                }
                out.push(make_polyline_stroke(&pts, false, false, width, req));
            }
            "cross" | "x" | "x_mark" => {
                let Some((cx, cy)) = center_field(item) else {
                    continue;
                };
                let r = f32_field(item, "r")
                    .or_else(|| f32_field(item, "radius"))
                    .or_else(|| f32_field(item, "size"))
                    .unwrap_or(36.0);
                out.push(make_line_stroke(cx - r, cy - r, cx + r, cy + r, width, req));
                out.push(make_line_stroke(cx + r, cy - r, cx - r, cy + r, width, req));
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
                let pts = [(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
                out.push(make_polyline_stroke(&pts, false, false, width, req));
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
                    let closed = item.get("closed").and_then(|v| v.as_bool()).unwrap_or(false);
                    let smooth = item.get("smooth").and_then(|v| v.as_bool()).unwrap_or(false);
                    out.push(make_polyline_stroke(&pts, closed, smooth, width, req));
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
                out.extend(text_to_strokes(x, y, txt, sz, text_w, req));
            }
            _ => {}
        }
    }

    Ok(out)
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

fn make_line_stroke(
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    width: f32,
    req: &SketchAskRequest,
) -> Stroke {
    make_polyline_stroke(&[(x1, y1), (x2, y2)], false, false, width, req)
}

fn make_polyline_stroke(
    pts: &[(f32, f32)],
    closed: bool,
    smooth: bool,
    width: f32,
    req: &SketchAskRequest,
) -> Stroke {
    let mut vpts = pts.to_vec();
    if closed && vpts.len() >= 3 && vpts.first() != vpts.last() {
        vpts.push(vpts[0]);
    }
    let refined = if smooth && vpts.len() >= 3 {
        catmull_rom_subdivide(&vpts, 6)
    } else {
        subdivide_linear(&vpts, 14.0)
    };
    let points = refined
        .into_iter()
        .map(|(vx, vy)| {
            let (wx, wy) = map_vision_to_world(vx, vy, req);
            StrokePoint {
                x: wx,
                y: wy,
                pressure: 0.78,
            }
        })
        .collect();

    Stroke {
        id: format!("ai_{}", &Uuid::new_v4().to_string()[..8]),
        page: 0,
        tool: ToolKind::Pen,
        width,
        points,
        timestamp_ms: now_ms(),
        author_is_ai: true,
    }
}

fn subdivide_linear(pts: &[(f32, f32)], max_step: f32) -> Vec<(f32, f32)> {
    if pts.len() <= 1 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len() * 4);
    for win in pts.windows(2) {
        let (x0, y0) = win[0];
        let (x1, y1) = win[1];
        let dist = (x1 - x0).hypot(y1 - y0);
        let n = (dist / max_step).ceil().max(1.0) as usize;
        for i in 0..n {
            let t = i as f32 / n as f32;
            out.push((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t));
        }
    }
    if let Some(&last) = pts.last() {
        out.push(last);
    }
    out
}

fn catmull_rom_subdivide(pts: &[(f32, f32)], seg_steps: usize) -> Vec<(f32, f32)> {
    let n = pts.len();
    if n < 3 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(n * seg_steps + 1);
    for i in 0..n - 1 {
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 < n { pts[i + 2] } else { pts[n - 1] };
        for s in 0..seg_steps {
            let t = s as f32 / seg_steps as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let x = 0.5
                * ((2.0 * p1.0)
                    + (-p0.0 + p2.0) * t
                    + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * t2
                    + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * t3);
            let y = 0.5
                * ((2.0 * p1.1)
                    + (-p0.1 + p2.1) * t
                    + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * t2
                    + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * t3);
            out.push((x, y));
        }
    }
    out.push(pts[n - 1]);
    out
}

/// Clean single-line vector Hershey-style glyph strokes so AI can write short labels, numbers,
/// equations, or game messages directly as real ink strokes on the Sketchpad!
fn text_to_strokes(
    start_x: f32,
    start_y: f32,
    text: &str,
    size: f32,
    width: f32,
    req: &SketchAskRequest,
) -> Vec<Stroke> {
    let mut out = Vec::new();
    let char_w = size * 0.62;
    let char_h = size;
    let step_x = size * 0.78;
    let mut cx = start_x;
    let mut cy = start_y;

    for ch in text.chars() {
        if ch == '\n' {
            cx = start_x;
            cy += char_h * 1.45;
            continue;
        }
        if ch == ' ' {
            cx += step_x * 0.75;
            continue;
        }
        for poly in glyph_polylines(ch.to_ascii_uppercase()) {
            let pts: Vec<(f32, f32)> = poly
                .iter()
                .map(|&(gx, gy)| (cx + gx * char_w, cy + gy * char_h))
                .collect();
            out.push(make_polyline_stroke(&pts, false, false, width, req));
        }
        cx += step_x;
    }
    out
}

fn glyph_polylines(ch: char) -> Vec<&'static [(f32, f32)]> {
    match ch {
        'A' => vec![&[(0.0, 1.0), (0.5, 0.0), (1.0, 1.0)], &[(0.2, 0.62), (0.8, 0.62)]],
        'B' => vec![
            &[(0.0, 0.0), (0.0, 1.0)],
            &[(0.0, 0.0), (0.75, 0.0), (0.95, 0.2), (0.75, 0.48), (0.0, 0.48)],
            &[(0.75, 0.48), (1.0, 0.72), (0.78, 1.0), (0.0, 1.0)],
        ],
        'C' => vec![&[(0.95, 0.18), (0.65, 0.0), (0.25, 0.0), (0.0, 0.28), (0.0, 0.72), (0.25, 1.0), (0.65, 1.0), (0.95, 0.82)]],
        'D' => vec![&[(0.0, 0.0), (0.0, 1.0), (0.65, 1.0), (0.98, 0.72), (0.98, 0.28), (0.65, 0.0), (0.0, 0.0)]],
        'E' => vec![&[(0.95, 0.0), (0.0, 0.0), (0.0, 1.0), (0.95, 1.0)], &[(0.0, 0.48), (0.72, 0.48)]],
        'F' => vec![&[(0.95, 0.0), (0.0, 0.0), (0.0, 1.0)], &[(0.0, 0.48), (0.72, 0.48)]],
        'G' => vec![&[(0.95, 0.18), (0.65, 0.0), (0.22, 0.0), (0.0, 0.28), (0.0, 0.72), (0.22, 1.0), (0.75, 1.0), (0.95, 0.78), (0.95, 0.52), (0.52, 0.52)]],
        'H' => vec![&[(0.0, 0.0), (0.0, 1.0)], &[(1.0, 0.0), (1.0, 1.0)], &[(0.0, 0.48), (1.0, 0.48)]],
        'I' => vec![&[(0.2, 0.0), (0.8, 0.0)], &[(0.5, 0.0), (0.5, 1.0)], &[(0.2, 1.0), (0.8, 1.0)]],
        'J' => vec![&[(0.2, 0.0), (0.9, 0.0)], &[(0.65, 0.0), (0.65, 0.78), (0.4, 1.0), (0.1, 0.85)]],
        'K' => vec![&[(0.0, 0.0), (0.0, 1.0)], &[(0.95, 0.0), (0.0, 0.52), (0.95, 1.0)]],
        'L' => vec![&[(0.0, 0.0), (0.0, 1.0), (0.95, 1.0)]],
        'M' => vec![&[(0.0, 1.0), (0.0, 0.0), (0.5, 0.55), (1.0, 0.0), (1.0, 1.0)]],
        'N' => vec![&[(0.0, 1.0), (0.0, 0.0), (1.0, 1.0), (1.0, 0.0)]],
        'O' => vec![&[(0.25, 0.0), (0.75, 0.0), (1.0, 0.28), (1.0, 0.72), (0.75, 1.0), (0.25, 1.0), (0.0, 0.72), (0.0, 0.28), (0.25, 0.0)]],
        'P' => vec![&[(0.0, 1.0), (0.0, 0.0), (0.75, 0.0), (1.0, 0.22), (0.75, 0.48), (0.0, 0.48)]],
        'Q' => vec![
            &[(0.25, 0.0), (0.75, 0.0), (1.0, 0.28), (1.0, 0.72), (0.75, 1.0), (0.25, 1.0), (0.0, 0.72), (0.0, 0.28), (0.25, 0.0)],
            &[(0.58, 0.65), (1.02, 1.04)],
        ],
        'R' => vec![
            &[(0.0, 1.0), (0.0, 0.0), (0.75, 0.0), (1.0, 0.22), (0.75, 0.48), (0.0, 0.48)],
            &[(0.52, 0.48), (1.0, 1.0)],
        ],
        'S' => vec![&[(0.92, 0.16), (0.68, 0.0), (0.25, 0.0), (0.02, 0.2), (0.2, 0.44), (0.8, 0.56), (0.98, 0.8), (0.75, 1.0), (0.25, 1.0), (0.04, 0.84)]],
        'T' => vec![&[(0.0, 0.0), (1.0, 0.0)], &[(0.5, 0.0), (0.5, 1.0)]],
        'U' => vec![&[(0.0, 0.0), (0.0, 0.75), (0.25, 1.0), (0.75, 1.0), (1.0, 0.75), (1.0, 0.0)]],
        'V' => vec![&[(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)]],
        'W' => vec![&[(0.0, 0.0), (0.25, 1.0), (0.5, 0.45), (0.75, 1.0), (1.0, 0.0)]],
        'X' => vec![&[(0.0, 0.0), (1.0, 1.0)], &[(1.0, 0.0), (0.0, 1.0)]],
        'Y' => vec![&[(0.0, 0.0), (0.5, 0.48), (1.0, 0.0)], &[(0.5, 0.48), (0.5, 1.0)]],
        'Z' => vec![&[(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]],
        '0' => vec![&[(0.25, 0.0), (0.75, 0.0), (1.0, 0.28), (1.0, 0.72), (0.75, 1.0), (0.25, 1.0), (0.0, 0.72), (0.0, 0.28), (0.25, 0.0)]],
        '1' => vec![&[(0.2, 0.22), (0.52, 0.0), (0.52, 1.0)], &[(0.2, 1.0), (0.85, 1.0)]],
        '2' => vec![&[(0.05, 0.22), (0.3, 0.0), (0.75, 0.0), (0.98, 0.24), (0.0, 1.0), (1.0, 1.0)]],
        '3' => vec![&[(0.08, 0.15), (0.35, 0.0), (0.78, 0.0), (0.96, 0.24), (0.68, 0.48), (0.38, 0.48)], &[(0.68, 0.48), (0.98, 0.74), (0.75, 1.0), (0.28, 1.0), (0.05, 0.84)]],
        '4' => vec![&[(0.75, 1.0), (0.75, 0.0), (0.0, 0.65), (1.0, 0.65)]],
        '5' => vec![&[(0.95, 0.0), (0.08, 0.0), (0.04, 0.46), (0.72, 0.44), (0.98, 0.68), (0.75, 1.0), (0.22, 1.0), (0.04, 0.84)]],
        '6' => vec![&[(0.88, 0.12), (0.55, 0.0), (0.2, 0.08), (0.0, 0.45), (0.0, 0.78), (0.25, 1.0), (0.75, 1.0), (0.98, 0.76), (0.75, 0.48), (0.04, 0.52)]],
        '7' => vec![&[(0.0, 0.0), (1.0, 0.0), (0.32, 1.0)]],
        '8' => vec![&[(0.28, 0.48), (0.06, 0.26), (0.28, 0.0), (0.72, 0.0), (0.94, 0.26), (0.72, 0.48), (0.28, 0.48), (0.02, 0.74), (0.26, 1.0), (0.74, 1.0), (0.98, 0.74), (0.72, 0.48)]],
        '9' => vec![&[(0.96, 0.48), (0.25, 0.52), (0.02, 0.26), (0.25, 0.0), (0.75, 0.0), (0.98, 0.28), (0.98, 0.72), (0.68, 1.0), (0.2, 0.94)]],
        '+' => vec![&[(0.5, 0.2), (0.5, 0.8)], &[(0.15, 0.5), (0.85, 0.5)]],
        '-' => vec![&[(0.15, 0.5), (0.85, 0.5)]],
        '=' => vec![&[(0.15, 0.36), (0.85, 0.36)], &[(0.15, 0.64), (0.85, 0.64)]],
        '*' => vec![&[(0.2, 0.25), (0.8, 0.75)], &[(0.8, 0.25), (0.2, 0.75)], &[(0.5, 0.18), (0.5, 0.82)]],
        '/' => vec![&[(0.15, 0.95), (0.85, 0.05)]],
        '?' => vec![&[(0.12, 0.22), (0.35, 0.0), (0.75, 0.0), (0.95, 0.22), (0.75, 0.46), (0.5, 0.58), (0.5, 0.72)], &[(0.5, 0.92), (0.5, 1.0)]],
        '!' => vec![&[(0.5, 0.0), (0.5, 0.72)], &[(0.5, 0.92), (0.5, 1.0)]],
        '.' => vec![&[(0.45, 0.92), (0.55, 0.92), (0.55, 1.0), (0.45, 1.0), (0.45, 0.92)]],
        ',' => vec![&[(0.52, 0.88), (0.4, 1.12)]],
        ':' => vec![&[(0.48, 0.32), (0.52, 0.32)], &[(0.48, 0.82), (0.52, 0.82)]],
        '(' => vec![&[(0.68, 0.0), (0.32, 0.32), (0.32, 0.68), (0.68, 1.0)]],
        ')' => vec![&[(0.32, 0.0), (0.68, 0.32), (0.68, 0.68), (0.32, 1.0)]],
        '[' => vec![&[(0.72, 0.0), (0.28, 0.0), (0.28, 1.0), (0.72, 1.0)]],
        ']' => vec![&[(0.28, 0.0), (0.72, 0.0), (0.72, 1.0), (0.28, 1.0)]],
        '<' => vec![&[(0.78, 0.15), (0.18, 0.5), (0.78, 0.85)]],
        '>' => vec![&[(0.22, 0.15), (0.82, 0.5), (0.22, 0.85)]],
        '_' => vec![&[(0.0, 1.0), (1.0, 1.0)]],
        _ => vec![&[(0.15, 0.5), (0.85, 0.5)]],
    }
}

pub enum SketchOutcome {
    Immediate(Vec<Stroke>),
    Async {
        task_id: String,
        job: AsyncCliJob,
    },
}

pub fn prepare_sketch_ask(
    cfg: &AppConfig,
    data_dir: &Path,
    req: &SketchAskRequest,
) -> Result<SketchOutcome> {
    let png_bytes = render_sketch_vision_png(req)?;
    let tid = Uuid::new_v4().to_string()[..8].to_string();
    let tasks_dir = data_dir.join("sketch_tasks");
    fs::create_dir_all(&tasks_dir)?;
    let png_path = tasks_dir.join(format!("{tid}.png"));
    fs::write(&png_path, &png_bytes)?;

    let pref = cfg.reply.provider.to_ascii_lowercase();
    if pref == "mock" {
        let mock_json = r#"{"draw":[{"op":"circle","cx":500,"cy":650,"r":45,"width":4.2},{"op":"text","x":455,"y":730,"text":"OK!","size":28}]}"#;
        let strokes = parse_sketch_ai_strokes(mock_json, req)?;
        return Ok(SketchOutcome::Immediate(strokes));
    }

    let prompt = build_sketch_prompt(req);
    if let Some(job) = resolve_cli_job(
        cfg,
        &pref,
        &png_path,
        png_bytes,
        &prompt,
        "Sketchpad canvas",
    ) {
        // Persist initial in-progress task file
        let init_status = SketchTaskStatus {
            task_id: tid.clone(),
            done: false,
            ai_strokes: Vec::new(),
            error: None,
        };
        crate::store::atomic_write(
            &tasks_dir.join(format!("{tid}.json")),
            serde_json::to_string_pretty(&init_status)?.as_bytes(),
        )?;
        return Ok(SketchOutcome::Async { task_id: tid, job });
    }

    bail!("no AI CLI/provider available for Sketchpad; run `kainote-daemon set-agent claude-cli`")
}

pub fn execute_async_sketch_job(
    tasks_dir: &Path,
    task_id: &str,
    job: &AsyncCliJob,
    req: &SketchAskRequest,
) -> SketchTaskStatus {
    let badge = &job.badge;
    println!("[sketch-ai] drawing task={task_id} via {badge}...");
    let status = match run_cli_job(job) {
        Ok(raw) => match parse_sketch_ai_strokes(&raw, req) {
            Ok(strokes) => {
                if strokes.is_empty() {
                    println!(
                        "[sketch-ai] task={task_id} [{badge}] generated 0 canvas strokes (raw={raw})"
                    );
                } else {
                    println!(
                        "[sketch-ai] task={task_id} [{badge}] generated {} canvas strokes",
                        strokes.len()
                    );
                }
                SketchTaskStatus {
                    task_id: task_id.to_string(),
                    done: true,
                    ai_strokes: strokes,
                    error: None,
                }
            }
            Err(e) => {
                eprintln!("[sketch-ai] JSON parse error task={task_id}: {e:#} (raw={raw})");
                SketchTaskStatus {
                    task_id: task_id.to_string(),
                    done: true,
                    ai_strokes: Vec::new(),
                    error: Some(format!("AI draw parse error: {e}")),
                }
            }
        },
        Err(e) => {
            eprintln!("[sketch-ai] CLI error task={task_id}: {e:#}");
            SketchTaskStatus {
                task_id: task_id.to_string(),
                done: true,
                ai_strokes: Vec::new(),
                error: Some(format!("AI CLI error: {e}")),
            }
        }
    };

    if let Ok(json) = serde_json::to_string_pretty(&status) {
        let _ = crate::store::atomic_write(&tasks_dir.join(format!("{task_id}.json")), json.as_bytes());
    }
    status
}

pub fn make_immediate_response(strokes: Vec<Stroke>) -> SketchAskResponse {
    SketchAskResponse {
        ai_strokes: strokes,
        task_id: None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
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
            {"op": "text", "x": 350, "y": 950, "text": "WIN!", "size": 30}
          ]
        }
        ```"#;
        let strokes = parse_sketch_ai_strokes(ai_json, &req).unwrap();
        assert!(strokes.len() >= 8);
        assert!(strokes.iter().all(|s| s.author_is_ai && !s.points.is_empty()));
    }
}

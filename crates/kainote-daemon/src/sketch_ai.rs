use std::f32::consts::TAU;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use chrono::Utc;
use kainote_protocol::{
    InlineReply, Rect, SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke, StrokePoint,
    ToolKind, DISPLAY_HEIGHT, DISPLAY_WIDTH,
};
use serde_json::Value;
use uuid::Uuid;

use crate::ai::{
    compute_reply_placement, parse_qa_reply, resolve_cli_job, run_cli_job, sanitize_margin_reply,
    AsyncCliJob,
};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellOwner {
    Empty,
    User,
    Ai,
}

#[derive(Clone, Debug)]
struct VisionStrokeInfo {
    author_is_ai: bool,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    mean_x: f32,
    mean_y: f32,
    dx: f32,
    dy: f32,
    chord: f32,
    straightness: f32,
    closed_loop: bool,
    pts: Vec<(f32, f32)>,
}

#[derive(Clone, Debug)]
struct TicTacToeBoard {
    vx1: f32,
    vx2: f32,
    vy1: f32,
    vy2: f32,
    x0: f32,
    x3: f32,
    y0: f32,
    y3: f32,
    centers: [[(f32, f32); 3]; 3],
    sym_r: f32,
    cells: [[CellOwner; 3]; 3],
    ai_prefers_circle: bool,
    has_win_slash: bool,
}

impl TicTacToeBoard {
    fn contains_point(&self, x: f32, y: f32, margin: f32) -> bool {
        x >= self.x0 - margin
            && x <= self.x3 + margin
            && y >= self.y0 - margin
            && y <= self.y3 + margin
    }

    fn cell_at(&self, x: f32, y: f32) -> (usize, usize) {
        let col = if x < self.vx1 {
            0
        } else if x < self.vx2 {
            1
        } else {
            2
        };
        let row = if y < self.vy1 {
            0
        } else if y < self.vy2 {
            1
        } else {
            2
        };
        (row, col)
    }

    fn winner(&self) -> Option<CellOwner> {
        const LINES: [[(usize, usize); 3]; 8] = [
            [(0, 0), (0, 1), (0, 2)],
            [(1, 0), (1, 1), (1, 2)],
            [(2, 0), (2, 1), (2, 2)],
            [(0, 0), (1, 0), (2, 0)],
            [(0, 1), (1, 1), (2, 1)],
            [(0, 2), (1, 2), (2, 2)],
            [(0, 0), (1, 1), (2, 2)],
            [(0, 2), (1, 1), (2, 0)],
        ];
        for line in &LINES {
            let a = self.cells[line[0].0][line[0].1];
            if a != CellOwner::Empty
                && a == self.cells[line[1].0][line[1].1]
                && a == self.cells[line[2].0][line[2].1]
            {
                return Some(a);
            }
        }
        None
    }

    fn empty_cells(&self) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (r, row) in self.cells.iter().enumerate() {
            for (c, &cell) in row.iter().enumerate() {
                if cell == CellOwner::Empty {
                    out.push((r, c));
                }
            }
        }
        out
    }

    fn would_win(cells: &[[CellOwner; 3]; 3], who: CellOwner, r: usize, c: usize) -> bool {
        let mut next = *cells;
        next[r][c] = who;
        const LINES: [[(usize, usize); 3]; 8] = [
            [(0, 0), (0, 1), (0, 2)],
            [(1, 0), (1, 1), (1, 2)],
            [(2, 0), (2, 1), (2, 2)],
            [(0, 0), (1, 0), (2, 0)],
            [(0, 1), (1, 1), (2, 1)],
            [(0, 2), (1, 2), (2, 2)],
            [(0, 0), (1, 1), (2, 2)],
            [(0, 2), (1, 1), (2, 0)],
        ];
        LINES.iter().any(|line| {
            next[line[0].0][line[0].1] == who
                && next[line[1].0][line[1].1] == who
                && next[line[2].0][line[2].1] == who
        })
    }

    /// Picks the strongest legal empty cell:
    /// 1) Immediate AI win, 2) Block immediate User win, 3) Center, 4) Corners, 5) Edges.
    fn best_ai_move(&self) -> Option<(usize, usize)> {
        let empties = self.empty_cells();
        if empties.is_empty() {
            return None;
        }
        for &(r, c) in &empties {
            if Self::would_win(&self.cells, CellOwner::Ai, r, c) {
                return Some((r, c));
            }
        }
        for &(r, c) in &empties {
            if Self::would_win(&self.cells, CellOwner::User, r, c) {
                return Some((r, c));
            }
        }
        let priority = [
            (1, 1),
            (0, 0),
            (0, 2),
            (2, 0),
            (2, 2),
            (0, 1),
            (1, 0),
            (1, 2),
            (2, 1),
        ];
        priority
            .into_iter()
            .find(|cell| self.cells[cell.0][cell.1] == CellOwner::Empty)
    }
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
        let mut sum_x = 0.0f32;
        let mut sum_y = 0.0f32;
        let mut path_len = 0.0f32;

        for (i, p) in s.points.iter().enumerate() {
            let (vx, vy) = map_world_to_vision(p.x, p.y, req);
            min_x = min_x.min(vx);
            min_y = min_y.min(vy);
            max_x = max_x.max(vx);
            max_y = max_y.max(vy);
            sum_x += vx;
            sum_y += vy;
            if i > 0 {
                let prev: (f32, f32) = pts[i - 1];
                path_len += (vx - prev.0).hypot(vy - prev.1);
            }
            pts.push((vx, vy));
        }

        if max_x < -80.0 || max_y < -80.0 || min_x > 1080.0 || min_y > 1380.0 {
            continue;
        }

        let n = pts.len() as f32;
        let first = pts[0];
        let last = *pts.last().unwrap();
        let dx = (last.0 - first.0).abs();
        let dy = (last.1 - first.1).abs();
        let chord = dx.hypot(dy);
        let diag = (max_x - min_x).hypot(max_y - min_y);
        let closed_loop = pts.len() >= 8 && diag >= 18.0 && chord <= diag * 0.55;

        out.push(VisionStrokeInfo {
            author_is_ai: s.author_is_ai,
            min_x,
            min_y,
            max_x,
            max_y,
            mean_x: sum_x / n,
            mean_y: sum_y / n,
            dx,
            dy,
            chord,
            straightness: chord / path_len.max(1.0),
            closed_loop,
            pts,
        });
    }
    out
}

/// Deterministically detects the newest active hand-drawn `#` Tic-Tac-Toe board in vision space
/// and classifies which of the 9 cells are already occupied by USER vs AI!
fn detect_tictactoe_board(infos: &[VisionStrokeInfo]) -> Option<TicTacToeBoard> {
    let mut verts: Vec<usize> = Vec::new();
    let mut horizs: Vec<usize> = Vec::new();
    for (idx, s) in infos.iter().enumerate() {
        if s.author_is_ai {
            continue;
        }
        if s.straightness >= 0.76 && s.chord >= 135.0 {
            if s.dy >= s.dx * 1.4 {
                verts.push(idx);
            } else if s.dx >= s.dy * 1.4 {
                horizs.push(idx);
            }
        }
    }
    if verts.len() < 2 || horizs.len() < 2 {
        return None;
    }

    let mut best_board: Option<(usize, TicTacToeBoard)> = None;

    for i in 0..verts.len() {
        for j in (i + 1)..verts.len() {
            let (vi1, vi2) = if infos[verts[i]].mean_x <= infos[verts[j]].mean_x {
                (verts[i], verts[j])
            } else {
                (verts[j], verts[i])
            };
            let v1 = &infos[vi1];
            let v2 = &infos[vi2];
            let cell_w = v2.mean_x - v1.mean_x;
            if !(36.0..=460.0).contains(&cell_w) {
                continue;
            }
            let v_ov = v1.max_y.min(v2.max_y) - v1.min_y.max(v2.min_y);
            let v_min_h = (v1.max_y - v1.min_y).min(v2.max_y - v2.min_y).max(1.0);
            if v_ov < v_min_h * 0.45 {
                continue;
            }

            for a in 0..horizs.len() {
                for b in (a + 1)..horizs.len() {
                    let (hi1, hi2) = if infos[horizs[a]].mean_y <= infos[horizs[b]].mean_y {
                        (horizs[a], horizs[b])
                    } else {
                        (horizs[b], horizs[a])
                    };
                    let h1 = &infos[hi1];
                    let h2 = &infos[hi2];
                    let cell_h = h2.mean_y - h1.mean_y;
                    if !(36.0..=460.0).contains(&cell_h) {
                        continue;
                    }
                    let h_ov = h1.max_x.min(h2.max_x) - h1.min_x.max(h2.min_x);
                    let h_min_w = (h1.max_x - h1.min_x).min(h2.max_x - h2.min_x).max(1.0);
                    if h_ov < h_min_w * 0.45 {
                        continue;
                    }

                    let h_left = h1.min_x.min(h2.min_x);
                    let h_right = h1.max_x.max(h2.max_x);
                    let v_top = v1.min_y.min(v2.min_y);
                    let v_bot = v1.max_y.max(v2.max_y);

                    if v1.mean_x < h_left - 35.0
                        || v2.mean_x > h_right + 35.0
                        || h1.mean_y < v_top - 35.0
                        || h2.mean_y > v_bot + 35.0
                    {
                        continue;
                    }

                    let vx1 = v1.mean_x;
                    let vx2 = v2.mean_x;
                    let vy1 = h1.mean_y;
                    let vy2 = h2.mean_y;
                    let x0 = h_left.min(vx1 - cell_w * 0.85);
                    let x3 = h_right.max(vx2 + cell_w * 0.85);
                    let y0 = v_top.min(vy1 - cell_h * 0.85);
                    let y3 = v_bot.max(vy2 + cell_h * 0.85);

                    let col_cx = [
                        (vx1 - cell_w * 0.52).max(x0 + 22.0).min(vx1 - 22.0),
                        0.5 * (vx1 + vx2),
                        (vx2 + cell_w * 0.52).min(x3 - 22.0).max(vx2 + 22.0),
                    ];
                    let row_cy = [
                        (vy1 - cell_h * 0.52).max(y0 + 22.0).min(vy1 - 22.0),
                        0.5 * (vy1 + vy2),
                        (vy2 + cell_h * 0.52).min(y3 - 22.0).max(vy2 + 22.0),
                    ];
                    let mut centers = [[(0.0f32, 0.0f32); 3]; 3];
                    for r in 0..3 {
                        for c in 0..3 {
                            centers[r][c] = (col_cx[c], row_cy[r]);
                        }
                    }

                    let mut cells = [[CellOwner::Empty; 3]; 3];
                    let mut user_circles = 0usize;
                    let mut user_marks = 0usize;
                    let mut ai_circles = 0usize;
                    let mut ai_crosses = 0usize;
                    let mut has_win_slash = false;
                    let mut newest_idx = vi1.max(vi2).max(hi1).max(hi2);
                    let slash_thresh = (cell_w.min(cell_h) * 1.80).max(165.0);

                    for (s_idx, st) in infos.iter().enumerate() {
                        if s_idx == vi1 || s_idx == vi2 || s_idx == hi1 || s_idx == hi2 {
                            continue;
                        }
                        if st.mean_x < x0 - 35.0
                            || st.mean_x > x3 + 35.0
                            || st.mean_y < y0 - 35.0
                            || st.mean_y > y3 + 35.0
                        {
                            continue;
                        }
                        newest_idx = newest_idx.max(s_idx);
                        if st.straightness >= 0.80 && st.chord >= slash_thresh {
                            has_win_slash = true;
                            continue;
                        }
                        let col = if st.mean_x < vx1 {
                            0
                        } else if st.mean_x < vx2 {
                            1
                        } else {
                            2
                        };
                        let row = if st.mean_y < vy1 {
                            0
                        } else if st.mean_y < vy2 {
                            1
                        } else {
                            2
                        };
                        if !st.author_is_ai {
                            cells[row][col] = CellOwner::User;
                            user_marks += 1;
                            if st.closed_loop {
                                user_circles += 1;
                            }
                        } else {
                            if cells[row][col] == CellOwner::Empty {
                                cells[row][col] = CellOwner::Ai;
                            }
                            if st.closed_loop {
                                ai_circles += 1;
                            } else {
                                ai_crosses += 1;
                            }
                        }
                    }

                    let ai_prefers_circle = if ai_circles + ai_crosses > 0 {
                        ai_circles >= ai_crosses
                    } else if user_marks > 0 {
                        user_circles * 2 < user_marks
                    } else {
                        true
                    };

                    let board = TicTacToeBoard {
                        vx1,
                        vx2,
                        vy1,
                        vy2,
                        x0,
                        x3,
                        y0,
                        y3,
                        centers,
                        sym_r: (cell_w.min(cell_h) * 0.30).clamp(20.0, 42.0),
                        cells,
                        ai_prefers_circle,
                        has_win_slash,
                    };

                    if best_board
                        .as_ref()
                        .is_none_or(|(best_idx, _)| newest_idx >= *best_idx)
                    {
                        best_board = Some((newest_idx, board));
                    }
                }
            }
        }
    }

    best_board.map(|(_, b)| b)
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

    let infos = collect_vision_strokes(req);
    let mut board_section = String::new();
    if let Some(board) = detect_tictactoe_board(&infos) {
        board_section.push_str("\nDETECTED 3x3 TIC-TAC-TOE BOARD STATE (authoritative):\n");
        for r in 0..3 {
            board_section.push_str(&format!("  Row {r}:"));
            for c in 0..3 {
                let (cx, cy) = board.centers[r][c];
                let tag = match board.cells[r][c] {
                    CellOwner::Empty => format!("EMPTY(cx={cx:.0},cy={cy:.0})"),
                    CellOwner::User => "OCCUPIED_BY_USER(FORBIDDEN)".to_string(),
                    CellOwner::Ai => "OCCUPIED_BY_AI(FORBIDDEN)".to_string(),
                };
                board_section.push_str(&format!(" [{r},{c}: {tag}]"));
            }
            board_section.push('\n');
        }
        let ai_op = if board.ai_prefers_circle {
            "circle"
        } else {
            "cross"
        };
        if board.winner().is_some() || board.has_win_slash || board.empty_cells().is_empty() {
            let outcome_desc = match board.winner() {
                Some(CellOwner::User) => "the user won",
                Some(CellOwner::Ai) => "you (AI) won",
                _ => "the board is a draw / finished",
            };
            board_section.push_str(&format!(
                "  GAME OVER ({outcome_desc}): Do NOT draw inside any board cell! Prefer returning a meaningful, natural `\"reply\"` overlay card (commenting on the game, key turning point, or offering a rematch), OR a thoughtful short message in open canvas space below y={:.0}.\n",
                (board.y3 + 52.0).min(1220.0)
            ));
        } else if let Some((br, bc)) = board.best_ai_move() {
            let (bx, by) = board.centers[br][bc];
            board_section.push_str(&format!(
                "  STRICT RULE: NEVER draw on any OCCUPIED cell! Play `{ai_op}` (`r`: {:.0}) ONLY inside an EMPTY cell (recommended optimal empty cell `[{br},{bc}]` at `cx`: {bx:.0}, `cy`: {by:.0}).\n",
                board.sym_r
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
         {stroke_summary}{board_section}\n\
         INSTRUCTIONS — JUDGE WHETHER TO SKETCH ON THE CANVAS OR SEND AN OVERLAY REPLY:\n\
         1. Inspect what the user drew or wrote, and choose the single best response mode:\n\
            - **SKETCH ON CANVAS (`\"mode\": \"sketch\"`, with `\"draw\": [...]`)** when:\n\
              * Playing an active visual/board game (Tic-Tac-Toe move, Hangman, Dots & Boxes, Pictionary, Connect-4): make ONLY your single next legal/smart move inside an EMPTY cell/spot! Play whichever symbol (`O` via `circle` or `X` via `cross`) opposes the user's symbol (or make the opening move if the board is blank). If your move completes 3-in-a-row, also draw the winning strike-through `line`.\n\
              * The user explicitly asked you to draw/sketch something, drew an incomplete diagram/flowchart/shape to complete, or wrote a short equation (`3x + 5 = 20`, `2 + 2 =`) expecting an inline drawn solution.\n\
            - **OVERLAY REPLY CARD (`\"mode\": \"reply\"`, with `\"question\"` + `\"reply\"`)** when:\n\
              * The user wrote a handwritten question, brainstorm note, or asked for an explanation, design critique, architecture review, debugging advice, or multi-sentence answer where clean typeset text in a collapsible overlay card is much clearer than scribbling blocky letters on the canvas.\n\
              * A board game is already finished (`GAME OVER`) and a meaningful, conversational comment (max 50 words) is better than generic canvas text.\n\
         2. NEVER override or draw symbols (`circle`, `cross`, `text`, `rect`) on top of existing RED user strokes or occupied game cells!\n\
         3. Respond ONLY with a single valid JSON object in ONE of these two schemas (no markdown prose outside JSON):\n\
            Schema A (Sketch directly onto canvas):\n\
            {{\"mode\": \"sketch\", \"draw\": [\n\
              {{\"op\": \"circle\", \"cx\": 500, \"cy\": 450, \"r\": 42, \"width\": 4.2}},\n\
              {{\"op\": \"cross\", \"cx\": 320, \"cy\": 450, \"r\": 38, \"width\": 4.2}},\n\
              {{\"op\": \"line\", \"x1\": 100, \"y1\": 200, \"x2\": 300, \"y2\": 200, \"width\": 4.0}},\n\
              {{\"op\": \"arrow\", \"x1\": 300, \"y1\": 500, \"x2\": 460, \"y2\": 500, \"width\": 3.8}},\n\
              {{\"op\": \"rect\", \"x\": 470, \"y\": 460, \"w\": 180, \"h\": 80, \"width\": 3.8}},\n\
              {{\"op\": \"polyline\", \"points\": [[200,300],[240,260],[280,300]], \"smooth\": true, \"closed\": false, \"width\": 3.8}},\n\
              {{\"op\": \"text\", \"x\": 480, \"y\": 488, \"text\": \"CACHE\", \"size\": 26}}\n\
            ]}}\n\
            Schema B (Collapsible typeset overlay reply card):\n\
            {{\"mode\": \"reply\", \"question\": \"<concise 3-12 word summary of user's handwritten prompt/board>\", \"reply\": \"<direct, insightful, meaningful plain-text response, max 60 words>\"}}\n\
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
    let infos = collect_vision_strokes(req);
    let ttt_board = detect_tictactoe_board(&infos);
    let board_game_over = ttt_board
        .as_ref()
        .is_some_and(|b| b.winner().is_some() || b.has_win_slash || b.empty_cells().is_empty());
    let mut ttt_move_placed: Option<(usize, usize)> = None;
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
                if let Some(board) = &ttt_board {
                    let mid_x = 0.5 * (x1 + x2);
                    let mid_y = 0.5 * (y1 + y2);
                    let len = (x2 - x1).hypot(y2 - y1);
                    if board.contains_point(mid_x, mid_y, 20.0) {
                        if board_game_over {
                            continue;
                        }
                        // Only allow a strike-through line inside the board if AI's move actually wins!
                        if len >= 140.0 {
                            let won = ttt_move_placed.is_some_and(|(mr, mc)| {
                                TicTacToeBoard::would_win(&board.cells, CellOwner::Ai, mr, mc)
                            });
                            if !won {
                                continue;
                            }
                        }
                    }
                }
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
                let Some((raw_cx, raw_cy)) = center_field(item) else {
                    continue;
                };
                let mut rx = f32_field(item, "rx")
                    .or_else(|| f32_field(item, "r"))
                    .or_else(|| f32_field(item, "radius"))
                    .or_else(|| f32_field(item, "size"))
                    .unwrap_or(40.0);
                let mut ry = f32_field(item, "ry")
                    .or_else(|| f32_field(item, "r"))
                    .or_else(|| f32_field(item, "radius"))
                    .unwrap_or(rx);

                let (cx, cy) = if let Some(board) = &ttt_board {
                    if board.contains_point(raw_cx, raw_cy, 65.0) {
                        if board_game_over || ttt_move_placed.is_some() {
                            continue;
                        }
                        let (r, c) = board.cell_at(raw_cx, raw_cy);
                        let (tr, tc) = if board.cells[r][c] == CellOwner::Empty {
                            (r, c)
                        } else if let Some(best) = board.best_ai_move() {
                            println!(
                                "[sketch-ai] blocked circle override on occupied cell ({r},{c}); relocated to empty cell ({},{})",
                                best.0, best.1
                            );
                            best
                        } else {
                            continue;
                        };
                        ttt_move_placed = Some((tr, tc));
                        let (ccx, ccy) = board.centers[tr][tc];
                        let final_x = if (tr, tc) == (r, c) {
                            0.72 * ccx + 0.28 * raw_cx
                        } else {
                            ccx
                        };
                        let final_y = if (tr, tc) == (r, c) {
                            0.72 * ccy + 0.28 * raw_cy
                        } else {
                            ccy
                        };
                        rx = rx.clamp(board.sym_r * 0.65, board.sym_r * 1.15);
                        ry = ry.clamp(board.sym_r * 0.65, board.sym_r * 1.15);
                        (final_x, final_y)
                    } else {
                        nudge_away_from_user_ink(raw_cx, raw_cy, rx.max(ry), &infos)
                    }
                } else {
                    nudge_away_from_user_ink(raw_cx, raw_cy, rx.max(ry), &infos)
                };

                let steps = 40usize;
                let mut pts = Vec::with_capacity(steps + 2);
                for i in 0..=steps {
                    let a = (i as f32 / steps as f32) * (TAU + 0.08);
                    pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
                }
                out.push(make_polyline_stroke(&pts, false, false, width, req));
            }
            "cross" | "x" | "x_mark" => {
                let Some((raw_cx, raw_cy)) = center_field(item) else {
                    continue;
                };
                let mut r = f32_field(item, "r")
                    .or_else(|| f32_field(item, "radius"))
                    .or_else(|| f32_field(item, "size"))
                    .unwrap_or(36.0);

                let (cx, cy) = if let Some(board) = &ttt_board {
                    if board.contains_point(raw_cx, raw_cy, 65.0) {
                        if board_game_over || ttt_move_placed.is_some() {
                            continue;
                        }
                        let (row, col) = board.cell_at(raw_cx, raw_cy);
                        let (tr, tc) = if board.cells[row][col] == CellOwner::Empty {
                            (row, col)
                        } else if let Some(best) = board.best_ai_move() {
                            println!(
                                "[sketch-ai] blocked cross override on occupied cell ({row},{col}); relocated to empty cell ({},{})",
                                best.0, best.1
                            );
                            best
                        } else {
                            continue;
                        };
                        ttt_move_placed = Some((tr, tc));
                        let (ccx, ccy) = board.centers[tr][tc];
                        let final_x = if (tr, tc) == (row, col) {
                            0.72 * ccx + 0.28 * raw_cx
                        } else {
                            ccx
                        };
                        let final_y = if (tr, tc) == (row, col) {
                            0.72 * ccy + 0.28 * raw_cy
                        } else {
                            ccy
                        };
                        r = r.clamp(board.sym_r * 0.65, board.sym_r * 1.12);
                        (final_x, final_y)
                    } else {
                        nudge_away_from_user_ink(raw_cx, raw_cy, r, &infos)
                    }
                } else {
                    nudge_away_from_user_ink(raw_cx, raw_cy, r, &infos)
                };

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
                    if let Some(board) = &ttt_board {
                        let mx = pts.iter().map(|p| p.0).sum::<f32>() / pts.len() as f32;
                        let my = pts.iter().map(|p| p.1).sum::<f32>() / pts.len() as f32;
                        if board.contains_point(mx, my, 30.0) {
                            let (r, c) = board.cell_at(mx, my);
                            if board_game_over || board.cells[r][c] != CellOwner::Empty {
                                continue;
                            }
                        }
                    }
                    let closed = item
                        .get("closed")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let smooth = item
                        .get("smooth")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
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
    let anchor_rect = Rect::new(
        DISPLAY_WIDTH.saturating_sub(420),
        anchor_y.min(DISPLAY_HEIGHT.saturating_sub(140)),
        320,
        anchor_h,
    );
    let placement = compute_reply_placement(anchor_rect, &clean, &[]);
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
        'A' => vec![
            &[(0.0, 1.0), (0.5, 0.0), (1.0, 1.0)],
            &[(0.2, 0.62), (0.8, 0.62)],
        ],
        'B' => vec![
            &[(0.0, 0.0), (0.0, 1.0)],
            &[
                (0.0, 0.0),
                (0.75, 0.0),
                (0.95, 0.2),
                (0.75, 0.48),
                (0.0, 0.48),
            ],
            &[(0.75, 0.48), (1.0, 0.72), (0.78, 1.0), (0.0, 1.0)],
        ],
        'C' => vec![&[
            (0.95, 0.18),
            (0.65, 0.0),
            (0.25, 0.0),
            (0.0, 0.28),
            (0.0, 0.72),
            (0.25, 1.0),
            (0.65, 1.0),
            (0.95, 0.82),
        ]],
        'D' => vec![&[
            (0.0, 0.0),
            (0.0, 1.0),
            (0.65, 1.0),
            (0.98, 0.72),
            (0.98, 0.28),
            (0.65, 0.0),
            (0.0, 0.0),
        ]],
        'E' => vec![
            &[(0.95, 0.0), (0.0, 0.0), (0.0, 1.0), (0.95, 1.0)],
            &[(0.0, 0.48), (0.72, 0.48)],
        ],
        'F' => vec![
            &[(0.95, 0.0), (0.0, 0.0), (0.0, 1.0)],
            &[(0.0, 0.48), (0.72, 0.48)],
        ],
        'G' => vec![&[
            (0.95, 0.18),
            (0.65, 0.0),
            (0.22, 0.0),
            (0.0, 0.28),
            (0.0, 0.72),
            (0.22, 1.0),
            (0.75, 1.0),
            (0.95, 0.78),
            (0.95, 0.52),
            (0.52, 0.52),
        ]],
        'H' => vec![
            &[(0.0, 0.0), (0.0, 1.0)],
            &[(1.0, 0.0), (1.0, 1.0)],
            &[(0.0, 0.48), (1.0, 0.48)],
        ],
        'I' => vec![
            &[(0.2, 0.0), (0.8, 0.0)],
            &[(0.5, 0.0), (0.5, 1.0)],
            &[(0.2, 1.0), (0.8, 1.0)],
        ],
        'J' => vec![
            &[(0.2, 0.0), (0.9, 0.0)],
            &[(0.65, 0.0), (0.65, 0.78), (0.4, 1.0), (0.1, 0.85)],
        ],
        'K' => vec![
            &[(0.0, 0.0), (0.0, 1.0)],
            &[(0.95, 0.0), (0.0, 0.52), (0.95, 1.0)],
        ],
        'L' => vec![&[(0.0, 0.0), (0.0, 1.0), (0.95, 1.0)]],
        'M' => vec![&[(0.0, 1.0), (0.0, 0.0), (0.5, 0.55), (1.0, 0.0), (1.0, 1.0)]],
        'N' => vec![&[(0.0, 1.0), (0.0, 0.0), (1.0, 1.0), (1.0, 0.0)]],
        'O' => vec![&[
            (0.25, 0.0),
            (0.75, 0.0),
            (1.0, 0.28),
            (1.0, 0.72),
            (0.75, 1.0),
            (0.25, 1.0),
            (0.0, 0.72),
            (0.0, 0.28),
            (0.25, 0.0),
        ]],
        'P' => vec![&[
            (0.0, 1.0),
            (0.0, 0.0),
            (0.75, 0.0),
            (1.0, 0.22),
            (0.75, 0.48),
            (0.0, 0.48),
        ]],
        'Q' => vec![
            &[
                (0.25, 0.0),
                (0.75, 0.0),
                (1.0, 0.28),
                (1.0, 0.72),
                (0.75, 1.0),
                (0.25, 1.0),
                (0.0, 0.72),
                (0.0, 0.28),
                (0.25, 0.0),
            ],
            &[(0.58, 0.65), (1.02, 1.04)],
        ],
        'R' => vec![
            &[
                (0.0, 1.0),
                (0.0, 0.0),
                (0.75, 0.0),
                (1.0, 0.22),
                (0.75, 0.48),
                (0.0, 0.48),
            ],
            &[(0.52, 0.48), (1.0, 1.0)],
        ],
        'S' => vec![&[
            (0.92, 0.16),
            (0.68, 0.0),
            (0.25, 0.0),
            (0.02, 0.2),
            (0.2, 0.44),
            (0.8, 0.56),
            (0.98, 0.8),
            (0.75, 1.0),
            (0.25, 1.0),
            (0.04, 0.84),
        ]],
        'T' => vec![&[(0.0, 0.0), (1.0, 0.0)], &[(0.5, 0.0), (0.5, 1.0)]],
        'U' => vec![&[
            (0.0, 0.0),
            (0.0, 0.75),
            (0.25, 1.0),
            (0.75, 1.0),
            (1.0, 0.75),
            (1.0, 0.0),
        ]],
        'V' => vec![&[(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)]],
        'W' => vec![&[
            (0.0, 0.0),
            (0.25, 1.0),
            (0.5, 0.45),
            (0.75, 1.0),
            (1.0, 0.0),
        ]],
        'X' => vec![&[(0.0, 0.0), (1.0, 1.0)], &[(1.0, 0.0), (0.0, 1.0)]],
        'Y' => vec![
            &[(0.0, 0.0), (0.5, 0.48), (1.0, 0.0)],
            &[(0.5, 0.48), (0.5, 1.0)],
        ],
        'Z' => vec![&[(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]],
        '0' => vec![&[
            (0.25, 0.0),
            (0.75, 0.0),
            (1.0, 0.28),
            (1.0, 0.72),
            (0.75, 1.0),
            (0.25, 1.0),
            (0.0, 0.72),
            (0.0, 0.28),
            (0.25, 0.0),
        ]],
        '1' => vec![
            &[(0.2, 0.22), (0.52, 0.0), (0.52, 1.0)],
            &[(0.2, 1.0), (0.85, 1.0)],
        ],
        '2' => vec![&[
            (0.05, 0.22),
            (0.3, 0.0),
            (0.75, 0.0),
            (0.98, 0.24),
            (0.0, 1.0),
            (1.0, 1.0),
        ]],
        '3' => vec![
            &[
                (0.08, 0.15),
                (0.35, 0.0),
                (0.78, 0.0),
                (0.96, 0.24),
                (0.68, 0.48),
                (0.38, 0.48),
            ],
            &[
                (0.68, 0.48),
                (0.98, 0.74),
                (0.75, 1.0),
                (0.28, 1.0),
                (0.05, 0.84),
            ],
        ],
        '4' => vec![&[(0.75, 1.0), (0.75, 0.0), (0.0, 0.65), (1.0, 0.65)]],
        '5' => vec![&[
            (0.95, 0.0),
            (0.08, 0.0),
            (0.04, 0.46),
            (0.72, 0.44),
            (0.98, 0.68),
            (0.75, 1.0),
            (0.22, 1.0),
            (0.04, 0.84),
        ]],
        '6' => vec![&[
            (0.88, 0.12),
            (0.55, 0.0),
            (0.2, 0.08),
            (0.0, 0.45),
            (0.0, 0.78),
            (0.25, 1.0),
            (0.75, 1.0),
            (0.98, 0.76),
            (0.75, 0.48),
            (0.04, 0.52),
        ]],
        '7' => vec![&[(0.0, 0.0), (1.0, 0.0), (0.32, 1.0)]],
        '8' => vec![&[
            (0.28, 0.48),
            (0.06, 0.26),
            (0.28, 0.0),
            (0.72, 0.0),
            (0.94, 0.26),
            (0.72, 0.48),
            (0.28, 0.48),
            (0.02, 0.74),
            (0.26, 1.0),
            (0.74, 1.0),
            (0.98, 0.74),
            (0.72, 0.48),
        ]],
        '9' => vec![&[
            (0.96, 0.48),
            (0.25, 0.52),
            (0.02, 0.26),
            (0.25, 0.0),
            (0.75, 0.0),
            (0.98, 0.28),
            (0.98, 0.72),
            (0.68, 1.0),
            (0.2, 0.94),
        ]],
        '+' => vec![&[(0.5, 0.2), (0.5, 0.8)], &[(0.15, 0.5), (0.85, 0.5)]],
        '-' => vec![&[(0.15, 0.5), (0.85, 0.5)]],
        '=' => vec![&[(0.15, 0.36), (0.85, 0.36)], &[(0.15, 0.64), (0.85, 0.64)]],
        '*' => vec![
            &[(0.2, 0.25), (0.8, 0.75)],
            &[(0.8, 0.25), (0.2, 0.75)],
            &[(0.5, 0.18), (0.5, 0.82)],
        ],
        '/' => vec![&[(0.15, 0.95), (0.85, 0.05)]],
        '?' => vec![
            &[
                (0.12, 0.22),
                (0.35, 0.0),
                (0.75, 0.0),
                (0.95, 0.22),
                (0.75, 0.46),
                (0.5, 0.58),
                (0.5, 0.72),
            ],
            &[(0.5, 0.92), (0.5, 1.0)],
        ],
        '!' => vec![&[(0.5, 0.0), (0.5, 0.72)], &[(0.5, 0.92), (0.5, 1.0)]],
        '.' => vec![&[
            (0.45, 0.92),
            (0.55, 0.92),
            (0.55, 1.0),
            (0.45, 1.0),
            (0.45, 0.92),
        ]],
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
    Async { task_id: String, job: AsyncCliJob },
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
            reply: None,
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
    println!("[sketch-ai] evaluating task={task_id} via {badge}...");
    let status = match run_cli_job(job) {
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
            eprintln!("[sketch-ai] CLI error task={task_id}: {e:#}");
            SketchTaskStatus {
                task_id: task_id.to_string(),
                done: true,
                ai_strokes: Vec::new(),
                reply: None,
                error: Some(format!("AI CLI error: {e}")),
            }
        }
    };

    if let Ok(json) = serde_json::to_string_pretty(&status) {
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
        assert!(strokes
            .iter()
            .all(|s| s.author_is_ai && !s.points.is_empty()));
    }

    #[test]
    fn prevents_ai_circle_from_overriding_user_x_in_tictactoe() {
        let line = |id: &str, x0: f32, y0: f32, x1: f32, y1: f32, is_ai: bool| Stroke {
            id: id.into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 4.0,
            points: vec![
                StrokePoint {
                    x: x0,
                    y: y0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: x1,
                    y: y1,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 1,
            author_is_ai: is_ai,
        };

        // Reproduce the exact `7f2035ea` game state in 1000x1300 vision space (`view_w=1000, view_h=1300`):
        // - Grid: vx1=258, vx2=460; vy1=405, vy2=505
        // - AI `O` at (0,0) and (0,1)
        // - User `X` at (1,1), (2,2), and (0,2) -> User threatens diagonal win at (2,0)!
        let mut circle_00 = Vec::new();
        let mut circle_01 = Vec::new();
        for i in 0..=16 {
            let a = (i as f32 / 16.0) * TAU;
            circle_00.push(StrokePoint {
                x: 205.0 + 28.0 * a.cos(),
                y: 345.0 + 28.0 * a.sin(),
                pressure: 0.8,
            });
            circle_01.push(StrokePoint {
                x: 360.0 + 28.0 * a.cos(),
                y: 345.0 + 28.0 * a.sin(),
                pressure: 0.8,
            });
        }
        let req = SketchAskRequest {
            doc_id: "ttt".into(),
            view_x: 0.0,
            view_y: 0.0,
            view_w: 1000.0,
            view_h: 1300.0,
            strokes: vec![
                line("v1", 258.0, 285.0, 258.0, 650.0, false),
                line("v2", 460.0, 275.0, 460.0, 660.0, false),
                line("h1", 135.0, 405.0, 605.0, 405.0, false),
                line("h2", 160.0, 505.0, 590.0, 505.0, false),
                Stroke {
                    id: "ai0".into(),
                    page: 0,
                    tool: ToolKind::Pen,
                    width: 4.0,
                    points: circle_00,
                    timestamp_ms: 2,
                    author_is_ai: true,
                },
                Stroke {
                    id: "ai1".into(),
                    page: 0,
                    tool: ToolKind::Pen,
                    width: 4.0,
                    points: circle_01,
                    timestamp_ms: 3,
                    author_is_ai: true,
                },
                // User X at center (1,1)
                line("ux_c1", 345.0, 440.0, 385.0, 480.0, false),
                line("ux_c2", 385.0, 440.0, 345.0, 480.0, false),
                // User X at bottom-right (2,2)
                line("ux_br1", 520.0, 520.0, 565.0, 570.0, false),
                line("ux_br2", 565.0, 520.0, 520.0, 570.0, false),
                // User X at top-right (0,2)
                line("ux_tr1", 515.0, 330.0, 555.0, 380.0, false),
                line("ux_tr2", 555.0, 330.0, 515.0, 380.0, false),
            ],
        };

        let prompt = build_sketch_prompt(&req);
        assert!(prompt.contains("[2,2: OCCUPIED_BY_USER(FORBIDDEN)]"));

        // Even if the LLM erroneously attempts to draw a circle on top of User's bottom-right X at (545, 590):
        let bad_ai_json = r#"{"draw":[{"op":"circle","cx":545,"cy":590,"r":38}]}"#;
        let strokes = parse_sketch_ai_strokes(bad_ai_json, &req).unwrap();
        assert_eq!(strokes.len(), 1);
        let mean_x =
            strokes[0].points.iter().map(|p| p.x).sum::<f32>() / strokes[0].points.len() as f32;
        let mean_y =
            strokes[0].points.iter().map(|p| p.y).sum::<f32>() / strokes[0].points.len() as f32;
        // Must NOT be in occupied bottom-right (2,2) (`y > 505`); must relocate to an empty
        // immediate-threat-blocking cell (`(1,2)` blocks User's `(0,2)+(2,2)` column threat, or `(2,0)` blocks diagonal)!
        assert!(
            !(mean_x > 460.0 && mean_y > 505.0),
            "must never land in occupied cell (2,2), got ({mean_x}, {mean_y})"
        );
        let in_12 = mean_x > 460.0 && (405.0..505.0).contains(&mean_y);
        let in_20 = mean_x < 258.0 && mean_y > 505.0;
        assert!(
            in_12 || in_20,
            "expected empty threat-blocking cell (1,2) or (2,0), got ({mean_x}, {mean_y})"
        );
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

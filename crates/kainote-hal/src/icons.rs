//! geometric vector icons and e-ink halftone textures drawn natively onto `Canvas`.
//! Designed specifically for 226 DPI 16-level grayscale Carta e-ink displays.

use kainote_protocol::Rect;

use crate::Canvas;

/// Fills a rectangle with a clean dot-matrix halftone pattern (4px spacing).
pub fn fill_dither_light(canvas: &mut Canvas, rect: Rect, bg: u8, dot: u8) {
    let r = canvas.clamp_rect(rect);
    if r.is_empty() {
        return;
    }
    canvas.fill_rect(r, bg);
    let mut y = r.y;
    while y < r.bottom() {
        let x_offset = if (y / 4).is_multiple_of(2) { 0 } else { 2 };
        let mut x = r.x + x_offset;
        while x < r.right() {
            canvas.set_pixel_raw(x, y, dot);
            if x + 1 < r.right() && y + 1 < r.bottom() {
                canvas.set_pixel_raw(x + 1, y, dot);
            }
            x += 4;
        }
        y += 4;
    }
    canvas.mark_dirty(r);
}

/// Draws a straight line of given thickness between integer coordinates.
pub fn draw_line(
    canvas: &mut Canvas,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: f32,
    color: u8,
) {
    canvas.draw_pen_segment(
        x0 as f32, y0 as f32, x1 as f32, y1 as f32, thickness, color, None,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Back,
    CollapseOpen,
    CollapseClosed,
    Pen,
    Pencil,
    Highlighter,
    Eraser,
    Lasso,
    Undo,
    Redo,
    Clear,
    SparkAi,
    Export,
    Sync,
    Feeds,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronDown,
    CloseX,
    Archive,
    Trash,
    /// Contents: a list with indented entries.
    Contents,
    /// Search: a magnifying glass.
    Search,
    /// Hand/page icon for Read mode on non-EMR devices.
    Hand,
    /// Sun/light icon for frontlight brightness control.
    Sun,
}

/// Draws a vector icon centered inside `rect` in `fg` grayscale color.
pub fn draw_icon(canvas: &mut Canvas, icon: Icon, rect: Rect, fg: u8) {
    let cx = (rect.x + rect.w / 2) as i32;
    let cy = (rect.y + rect.h / 2) as i32;
    let s = (rect.w.min(rect.h) as i32 / 2).clamp(10, 22);

    match icon {
        Icon::Back => {
            draw_line(canvas, cx - s + 5, cy, cx + s - 5, cy, 2.8, fg);
            draw_line(canvas, cx - s + 5, cy, cx - 1, cy - s + 7, 2.8, fg);
            draw_line(canvas, cx - s + 5, cy, cx - 1, cy + s - 7, 2.8, fg);
        }
        Icon::CollapseOpen => {
            canvas.stroke_circle(cx, cy, s - 5, 3, fg);
            canvas.fill_circle(cx, cy, 4, fg);
        }
        Icon::CollapseClosed => {
            canvas.stroke_circle(cx, cy, s - 4, 3, fg);
            draw_line(canvas, cx - 5, cy - 4, cx + 5, cy - 4, 2.2, fg);
            draw_line(canvas, cx - 5, cy, cx + 5, cy, 2.2, fg);
            draw_line(canvas, cx - 5, cy + 4, cx + 5, cy + 4, 2.2, fg);
        }
        Icon::Pen => {
            // Angled fountain/ballpoint pen nib
            draw_line(
                canvas,
                cx - s + 6,
                cy + s - 6,
                cx + s - 7,
                cy - s + 7,
                3.0,
                fg,
            );
            draw_line(
                canvas,
                cx - s + 6,
                cy + s - 6,
                cx - s + 12,
                cy + s - 9,
                2.6,
                fg,
            );
            draw_line(
                canvas,
                cx - s + 6,
                cy + s - 6,
                cx - s + 9,
                cy + s - 12,
                2.6,
                fg,
            );
            draw_line(canvas, cx + 2, cy - 9, cx + 9, cy - 2, 2.8, fg);
            draw_line(canvas, cx - 6, cy + 1, cx + 1, cy + 8, 2.2, fg);
            canvas.fill_circle(cx, cy, 2, fg);
        }
        Icon::Pencil => {
            // Classic hexagonal pencil with sharpened tip
            draw_line(
                canvas,
                cx - s + 7,
                cy + s - 7,
                cx + s - 7,
                cy - s + 7,
                2.6,
                fg,
            );
            draw_line(
                canvas,
                cx - s + 11,
                cy + s - 3,
                cx + s - 3,
                cy - s + 11,
                2.6,
                fg,
            );
            draw_line(
                canvas,
                cx + s - 7,
                cy - s + 7,
                cx + s - 3,
                cy - s + 11,
                2.6,
                fg,
            );
            // Tip triangle
            draw_line(
                canvas,
                cx - s + 7,
                cy + s - 7,
                cx - s + 4,
                cy + s - 4,
                2.8,
                fg,
            );
            draw_line(
                canvas,
                cx - s + 11,
                cy + s - 3,
                cx - s + 4,
                cy + s - 4,
                2.6,
                fg,
            );
            // Eraser collar line
            draw_line(
                canvas,
                cx + s - 11,
                cy - s + 11,
                cx + s - 7,
                cy - s + 15,
                2.4,
                fg,
            );
        }
        Icon::Highlighter => {
            // Broad chisel-tip marker
            draw_line(
                canvas,
                cx - s + 8,
                cy + s - 8,
                cx + s - 6,
                cy - s + 6,
                4.8,
                fg,
            );
            draw_line(canvas, cx - s + 5, cy + s - 4, cx + 4, cy + s - 4, 3.2, fg);
            draw_line(
                canvas,
                cx - s + 5,
                cy + s - 4,
                cx - s + 8,
                cy + s - 9,
                2.4,
                fg,
            );
        }
        Icon::Eraser => {
            // Angled eraser block + desk baseline
            draw_line(
                canvas,
                cx - s + 5,
                cy + s - 5,
                cx + s - 5,
                cy + s - 5,
                2.6,
                fg,
            );
            draw_line(canvas, cx - 8, cy + 4, cx + 3, cy - 7, 2.8, fg);
            draw_line(canvas, cx + 3, cy - 7, cx + 10, cy, 2.8, fg);
            draw_line(canvas, cx + 10, cy, cx - 1, cy + 11, 2.8, fg);
            draw_line(canvas, cx - 1, cy + 11, cx - 8, cy + 4, 2.8, fg);
            draw_line(canvas, cx - 2, cy - 2, cx + 5, cy + 5, 2.2, fg);
        }
        Icon::Lasso => {
            // Dashed selection loop + knot tail
            let rx = (s - 5) as f32;
            let ry = (s - 8) as f32;
            let steps = 16usize;
            for i in (0..steps).step_by(2) {
                let a0 = (i as f32 / steps as f32) * std::f32::consts::TAU;
                let a1 = ((i + 1) as f32 / steps as f32) * std::f32::consts::TAU;
                draw_line(
                    canvas,
                    cx + (a0.cos() * rx) as i32,
                    cy - 2 + (a0.sin() * ry) as i32,
                    cx + (a1.cos() * rx) as i32,
                    cy - 2 + (a1.sin() * ry) as i32,
                    2.6,
                    fg,
                );
            }
            // Knot tail at bottom-left
            draw_line(
                canvas,
                cx - 3,
                cy + (ry as i32) - 2,
                cx - 6,
                cy + s - 4,
                2.6,
                fg,
            );
            draw_line(canvas, cx - 6, cy + s - 4, cx + 1, cy + s - 4, 2.6, fg);
        }
        Icon::Undo => {
            // Curved arrow pointing left
            draw_line(canvas, cx - s + 6, cy - 3, cx + 4, cy - 3, 2.8, fg);
            draw_line(canvas, cx - s + 6, cy - 3, cx - s + 12, cy - 9, 2.8, fg);
            draw_line(canvas, cx - s + 6, cy - 3, cx - s + 12, cy + 3, 2.8, fg);
            draw_line(canvas, cx + 4, cy - 3, cx + 9, cy + 2, 2.8, fg);
            draw_line(canvas, cx + 9, cy + 2, cx + 9, cy + 8, 2.8, fg);
            draw_line(canvas, cx + 9, cy + 8, cx + 1, cy + 10, 2.8, fg);
        }
        Icon::Redo => {
            // Curved arrow pointing right
            draw_line(canvas, cx + s - 6, cy - 3, cx - 4, cy - 3, 2.8, fg);
            draw_line(canvas, cx + s - 6, cy - 3, cx + s - 12, cy - 9, 2.8, fg);
            draw_line(canvas, cx + s - 6, cy - 3, cx + s - 12, cy + 3, 2.8, fg);
            draw_line(canvas, cx - 4, cy - 3, cx - 9, cy + 2, 2.8, fg);
            draw_line(canvas, cx - 9, cy + 2, cx - 9, cy + 8, 2.8, fg);
            draw_line(canvas, cx - 9, cy + 8, cx - 1, cy + 10, 2.8, fg);
        }
        Icon::Clear => {
            // geometric X inside box
            let d = s - 7;
            draw_line(canvas, cx - d, cy - d, cx + d, cy + d, 2.8, fg);
            draw_line(canvas, cx + d, cy - d, cx - d, cy + d, 2.8, fg);
        }
        Icon::SparkAi => {
            // 4-point geometric star
            let r = s - 4;
            let m = 4;
            draw_line(canvas, cx, cy - r, cx + m, cy - m, 2.6, fg);
            draw_line(canvas, cx + m, cy - m, cx + r, cy, 2.6, fg);
            draw_line(canvas, cx + r, cy, cx + m, cy + m, 2.6, fg);
            draw_line(canvas, cx + m, cy + m, cx, cy + r, 2.6, fg);
            draw_line(canvas, cx, cy + r, cx - m, cy + m, 2.6, fg);
            draw_line(canvas, cx - m, cy + m, cx - r, cy, 2.6, fg);
            draw_line(canvas, cx - r, cy, cx - m, cy - m, 2.6, fg);
            draw_line(canvas, cx - m, cy - m, cx, cy - r, 2.6, fg);
            canvas.fill_circle(cx, cy, 3, fg);
        }
        Icon::Export => {
            // Tray + upward arrow
            draw_line(canvas, cx - 9, cy + 5, cx - 9, cy + 10, 2.6, fg);
            draw_line(canvas, cx - 9, cy + 10, cx + 9, cy + 10, 2.6, fg);
            draw_line(canvas, cx + 9, cy + 10, cx + 9, cy + 5, 2.6, fg);
            draw_line(canvas, cx, cy + 4, cx, cy - 10, 2.8, fg);
            draw_line(canvas, cx, cy - 10, cx - 6, cy - 4, 2.8, fg);
            draw_line(canvas, cx, cy - 10, cx + 6, cy - 4, 2.8, fg);
        }
        Icon::Sync => {
            canvas.stroke_circle(cx, cy, s - 6, 3, fg);
            draw_line(canvas, cx + s - 10, cy - 8, cx + s - 4, cy - 4, 2.8, fg);
            draw_line(canvas, cx + s - 4, cy - 4, cx + s - 9, cy + 1, 2.8, fg);
        }
        Icon::Feeds => {
            // RSS / broadcast arcs
            canvas.fill_circle(cx - 7, cy + 7, 3, fg);
            draw_line(canvas, cx - 7, cy - 1, cx + 1, cy + 7, 2.6, fg);
            draw_line(canvas, cx - 7, cy - 9, cx + 9, cy + 7, 2.6, fg);
        }
        Icon::ChevronLeft => {
            draw_line(canvas, cx + 4, cy - 9, cx - 5, cy, 3.0, fg);
            draw_line(canvas, cx - 5, cy, cx + 4, cy + 9, 3.0, fg);
        }
        Icon::ChevronRight => {
            draw_line(canvas, cx - 4, cy - 9, cx + 5, cy, 3.0, fg);
            draw_line(canvas, cx + 5, cy, cx - 4, cy + 9, 3.0, fg);
        }
        Icon::ChevronUp => {
            draw_line(canvas, cx - 9, cy + 4, cx, cy - 5, 3.0, fg);
            draw_line(canvas, cx, cy - 5, cx + 9, cy + 4, 3.0, fg);
        }
        Icon::ChevronDown => {
            draw_line(canvas, cx - 9, cy - 4, cx, cy + 5, 3.0, fg);
            draw_line(canvas, cx, cy + 5, cx + 9, cy - 4, 3.0, fg);
        }
        Icon::CloseX => {
            draw_line(canvas, cx - 7, cy - 7, cx + 7, cy + 7, 2.8, fg);
            draw_line(canvas, cx + 7, cy - 7, cx - 7, cy + 7, 2.8, fg);
        }
        Icon::Archive => {
            // Bankers box lid + body + slot
            let w = (s - 4) as u32 * 2;
            canvas.stroke_rect(
                Rect::new((cx - s + 4) as u32, (cy - s + 6) as u32, w, 6),
                2,
                fg,
            );
            canvas.stroke_rect(
                Rect::new(
                    (cx - s + 6) as u32,
                    (cy - s + 12) as u32,
                    w.saturating_sub(4),
                    (s + 2) as u32,
                ),
                2,
                fg,
            );
            draw_line(canvas, cx - 4, cy + 2, cx + 4, cy + 2, 2.6, fg);
        }
        Icon::Trash => {
            // minimal trash bin
            draw_line(
                canvas,
                cx - s + 5,
                cy - s + 8,
                cx + s - 5,
                cy - s + 8,
                2.6,
                fg,
            );
            draw_line(canvas, cx - 4, cy - s + 5, cx + 4, cy - s + 5, 2.6, fg);
            let bw = (s - 6) as u32 * 2;
            canvas.stroke_rect(
                Rect::new((cx - s + 6) as u32, (cy - s + 8) as u32, bw, (s + 5) as u32),
                2,
                fg,
            );
            draw_line(canvas, cx - 3, cy - 2, cx - 3, cy + 7, 2.2, fg);
            draw_line(canvas, cx + 3, cy - 2, cx + 3, cy + 7, 2.2, fg);
        }
        Icon::Contents => {
            // Three entries, the middle one indented like a section under a chapter.
            for (i, indent) in [(0, 0), (1, 6), (2, 0)] {
                let y = cy - s + 8 + i * (s - 4);
                canvas.fill_circle(cx - s + 7 + indent, y, 3, fg);
                draw_line(canvas, cx - s + 14 + indent, y, cx + s - 5, y, 2.6, fg);
            }
        }
        Icon::Search => {
            let r = s - 9;
            let (gx, gy) = (cx - 3, cy - 3);
            canvas.stroke_circle(gx, gy, r, 3, fg);
            let d = (r as f32 * 0.72) as i32;
            draw_line(canvas, gx + d, gy + d, cx + s - 5, cy + s - 5, 3.4, fg);
        }
        Icon::Hand => {
            // Simple open book / reading pointer glyph
            let w = (s - 6).max(6);
            draw_line(canvas, cx, cy - 7, cx, cy + 8, 2.4, fg);
            draw_line(canvas, cx - w, cy - 8, cx, cy - 6, 2.4, fg);
            draw_line(canvas, cx + w, cy - 8, cx, cy - 6, 2.4, fg);
            draw_line(canvas, cx - w, cy - 8, cx - w, cy + 6, 2.4, fg);
            draw_line(canvas, cx + w, cy - 8, cx + w, cy + 6, 2.4, fg);
            draw_line(canvas, cx - w, cy + 6, cx, cy + 8, 2.4, fg);
            draw_line(canvas, cx + w, cy + 6, cx, cy + 8, 2.4, fg);
        }
        Icon::Sun => {
            let r = (s - 10).max(4);
            canvas.stroke_circle(cx, cy, r, 2, fg);
            let inner = r + 3;
            let outer = r + 6;
            for (dx, dy) in [
                (0, -1),
                (0, 1),
                (-1, 0),
                (1, 0),
                (-1, -1),
                (1, -1),
                (-1, 1),
                (1, 1),
            ] {
                let scale = if dx != 0 && dy != 0 { 0.72 } else { 1.0 };
                let x0 = cx + (dx as f32 * inner as f32 * scale).round() as i32;
                let y0 = cy + (dy as f32 * inner as f32 * scale).round() as i32;
                let x1 = cx + (dx as f32 * outer as f32 * scale).round() as i32;
                let y1 = cy + (dy as f32 * outer as f32 * scale).round() as i32;
                draw_line(canvas, x0, y0, x1, y1, 2.0, fg);
            }
        }
    }
}

/// Draws a dot-progress bar (e.g. `●●●○○○`) representing page count / reading progress.
pub fn draw_dot_bar(canvas: &mut Canvas, x: u32, y: u32, filled: usize, total: usize) {
    let count = total.clamp(1, 7);
    let filled = filled.min(count);
    for i in 0..count {
        let cx = (x + i as u32 * 16) as i32;
        let cy = y as i32;
        if i < filled {
            canvas.fill_circle(cx, cy, 5, 25);
        } else {
            canvas.stroke_circle(cx, cy, 5, 2, 110);
        }
    }
}

/// Draws a minimal battery level bar icon.
pub fn draw_battery_icon(canvas: &mut Canvas, x: u32, y: u32, pct: u8) {
    canvas.stroke_rect(Rect::new(x, y, 32, 16), 2, 20);
    canvas.fill_rect(Rect::new(x + 32, y + 4, 4, 8), 20);
    let fill_w = ((pct as u32).min(100) * 24) / 100;
    if fill_w > 0 {
        canvas.fill_rect(Rect::new(x + 4, y + 4, fill_w, 8), 25);
    }
}

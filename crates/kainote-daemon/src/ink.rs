use std::f32::consts::TAU;
use std::time::{SystemTime, UNIX_EPOCH};

use kainote_protocol::{Stroke, StrokePoint, ToolKind};
use uuid::Uuid;

pub fn line_mapped<F>(x1: f32, y1: f32, x2: f32, y2: f32, width: f32, map: F) -> Stroke
where
    F: Fn(f32, f32) -> (f32, f32),
{
    polyline_mapped(&[(x1, y1), (x2, y2)], false, false, width, map)
}

pub fn polyline_mapped<F>(
    pts: &[(f32, f32)],
    closed: bool,
    smooth: bool,
    width: f32,
    map: F,
) -> Stroke
where
    F: Fn(f32, f32) -> (f32, f32),
{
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
        .map(|(px, py)| {
            let (wx, wy) = map(px, py);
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

pub fn ellipse_mapped<F>(cx: f32, cy: f32, rx: f32, ry: f32, width: f32, map: F) -> Stroke
where
    F: Fn(f32, f32) -> (f32, f32),
{
    let steps = 40usize;
    let mut pts = Vec::with_capacity(steps + 2);
    for i in 0..=steps {
        let a = (i as f32 / steps as f32) * (TAU + 0.08);
        pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
    }
    polyline_mapped(&pts, false, false, width, map)
}

pub fn circle_mapped<F>(cx: f32, cy: f32, r: f32, width: f32, map: F) -> Stroke
where
    F: Fn(f32, f32) -> (f32, f32),
{
    ellipse_mapped(cx, cy, r, r, width, map)
}

pub fn rect_mapped<F>(x: f32, y: f32, w: f32, h: f32, width: f32, map: F) -> Stroke
where
    F: Fn(f32, f32) -> (f32, f32),
{
    let pts = [(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
    polyline_mapped(&pts, false, false, width, map)
}

pub fn arrow_mapped<F>(x1: f32, y1: f32, x2: f32, y2: f32, width: f32, map: F) -> Vec<Stroke>
where
    F: Fn(f32, f32) -> (f32, f32),
{
    let mut out = vec![line_mapped(x1, y1, x2, y2, width, &map)];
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
        out.push(polyline_mapped(
            &[(wx1, wy1), (x2, y2), (wx2, wy2)],
            false,
            false,
            width,
            &map,
        ));
    }
    out
}

pub fn cross_mapped<F>(cx: f32, cy: f32, r: f32, width: f32, map: F) -> Vec<Stroke>
where
    F: Fn(f32, f32) -> (f32, f32),
{
    vec![
        line_mapped(cx - r, cy - r, cx + r, cy + r, width, &map),
        line_mapped(cx + r, cy - r, cx - r, cy + r, width, &map),
    ]
}

/// Single-line vector Hershey-style glyph strokes so both Sketchpad AI and extensions can render
/// labels, numbers, equations, and status messages directly as ink strokes.
pub fn text_mapped<F>(
    start_x: f32,
    start_y: f32,
    text: &str,
    size: f32,
    width: f32,
    map: F,
) -> Vec<Stroke>
where
    F: Fn(f32, f32) -> (f32, f32),
{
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
            out.push(polyline_mapped(&pts, false, false, width, &map));
        }
        cx += step_x;
    }
    out
}

pub fn subdivide_linear(pts: &[(f32, f32)], max_step: f32) -> Vec<(f32, f32)> {
    if pts.len() <= 1 {
        return pts.to_vec();
    }
    let step = max_step.max(1.0);
    let mut out = Vec::with_capacity(pts.len() * 4);
    for win in pts.windows(2) {
        let (x0, y0) = win[0];
        let (x1, y1) = win[1];
        let dist = (x1 - x0).hypot(y1 - y0);
        let n = ((dist / step).ceil().max(1.0) as usize).min(4096);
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

pub fn catmull_rom_subdivide(pts: &[(f32, f32)], seg_steps: usize) -> Vec<(f32, f32)> {
    let n = pts.len();
    if n < 3 || seg_steps == 0 {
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

pub fn glyph_polylines(ch: char) -> Vec<&'static [(f32, f32)]> {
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
        '-' | '–' | '—' => vec![&[(0.15, 0.5), (0.85, 0.5)]],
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
        '\'' => vec![&[(0.5, 0.0), (0.45, 0.28)]],
        '"' => vec![&[(0.35, 0.0), (0.35, 0.28)], &[(0.65, 0.0), (0.65, 0.28)]],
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
    fn generates_ai_strokes_for_all_primitives_and_glyphs() {
        let id_map = |x: f32, y: f32| (x, y);
        let ln = line_mapped(10.0, 20.0, 110.0, 20.0, 4.0, id_map);
        assert!(ln.author_is_ai);
        assert!(ln.points.len() >= 8);

        let cr = circle_mapped(200.0, 200.0, 50.0, 4.0, id_map);
        assert!(cr.points.len() >= 40);

        let rc = rect_mapped(50.0, 60.0, 120.0, 80.0, 3.8, id_map);
        assert!(rc.points.len() >= 20);

        let ar = arrow_mapped(100.0, 100.0, 260.0, 100.0, 3.8, id_map);
        assert_eq!(ar.len(), 2);

        let cx = cross_mapped(300.0, 300.0, 35.0, 4.0, id_map);
        assert_eq!(cx.len(), 2);

        let pl = polyline_mapped(
            &[(10.0, 10.0), (40.0, 30.0), (80.0, 10.0)],
            true,
            true,
            3.5,
            id_map,
        );
        assert!(pl.points.len() >= 12);

        let tx = text_mapped(
            100.0,
            200.0,
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789\n+-=*/?!.,'\":()[]<>_",
            28.0,
            3.2,
            id_map,
        );
        assert!(tx.len() >= 50);
        assert!(tx.iter().all(|s| s.author_is_ai && !s.points.is_empty()));
    }
}

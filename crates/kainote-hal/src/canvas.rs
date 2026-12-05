use kainote_protocol::{Rect, DISPLAY_HEIGHT, DISPLAY_WIDTH};

/// 8-bit grayscale e-ink canvas (0 = solid black, 255 = paper white).
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    /// Row-major grayscale pixels (`width * height` bytes).
    pub pixels: Vec<u8>,
    dirty: Option<Rect>,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new(DISPLAY_WIDTH, DISPLAY_HEIGHT)
    }
}

/// Ink for live previews. The fast black-and-white (DU) update on the reMarkable 1 shows only
/// near-black pixels; this is the pen's own ink.
pub const PREVIEW_INK: u8 = 10;

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![255u8; (width * height) as usize],
            dirty: Some(Rect::new(0, 0, width, height)),
        }
    }

    pub fn full_rect(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    pub fn mark_dirty(&mut self, rect: Rect) {
        let clamped = self.clamp_rect(rect);
        if clamped.is_empty() {
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(existing) => existing.union(&clamped),
            None => clamped,
        });
    }

    pub fn take_dirty(&mut self) -> Option<Rect> {
        self.dirty.take()
    }

    pub fn clamp_rect(&self, r: Rect) -> Rect {
        let x1 = r.x.min(self.width);
        let y1 = r.y.min(self.height);
        let x2 = r.right().min(self.width);
        let y2 = r.bottom().min(self.height);
        Rect::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
    }

    pub fn clear(&mut self, color: u8) {
        self.pixels.fill(color);
        self.mark_dirty(self.full_rect());
    }

    #[inline]
    pub fn get_pixel(&self, x: u32, y: u32) -> u8 {
        if x < self.width && y < self.height {
            self.pixels[(y * self.width + x) as usize]
        } else {
            255
        }
    }

    #[inline]
    pub fn set_pixel_raw(&mut self, x: u32, y: u32, color: u8) {
        if x < self.width && y < self.height {
            self.pixels[(y * self.width + x) as usize] = color;
        }
    }

    /// Exact division-free `v / 255` for `v in 0..=65025` (Cortex-A9 has no hardware integer divide).
    #[inline(always)]
    fn div255(v: u32) -> u8 {
        let t = v + 128;
        ((t + (t >> 8)) >> 8) as u8
    }

    /// Alpha-blends a grayscale ink pixel (`alpha` 0..=255) over the existing pixel.
    #[inline]
    pub fn blend_pixel_raw(&mut self, x: u32, y: u32, color: u8, alpha: u8) {
        if x >= self.width || y >= self.height || alpha == 0 {
            return;
        }
        let idx = (y * self.width + x) as usize;
        if alpha == 255 {
            self.pixels[idx] = color;
        } else {
            let dst = self.pixels[idx] as u32;
            let src = color as u32;
            let a = alpha as u32;
            self.pixels[idx] = Self::div255(src * a + dst * (255 - a));
        }
    }

    pub fn fill_rect(&mut self, rect: Rect, color: u8) {
        let r = self.clamp_rect(rect);
        if r.is_empty() {
            return;
        }
        let w = self.width as usize;
        for y in r.y..r.bottom() {
            let start = y as usize * w + r.x as usize;
            let end = start + r.w as usize;
            self.pixels[start..end].fill(color);
        }
        self.mark_dirty(r);
    }

    pub fn stroke_rect(&mut self, rect: Rect, thickness: u32, color: u8) {
        let r = self.clamp_rect(rect);
        if r.is_empty() || thickness == 0 {
            return;
        }
        let t = thickness.min(r.w).min(r.h);
        self.fill_rect(Rect::new(r.x, r.y, r.w, t), color);
        self.fill_rect(Rect::new(r.x, r.bottom().saturating_sub(t), r.w, t), color);
        self.fill_rect(Rect::new(r.x, r.y, t, r.h), color);
        self.fill_rect(Rect::new(r.right().saturating_sub(t), r.y, t, r.h), color);
    }

    pub fn draw_hline(&mut self, x: u32, y: u32, len: u32, thickness: u32, color: u8) {
        self.fill_rect(Rect::new(x, y, len, thickness), color);
    }

    pub fn draw_vline(&mut self, x: u32, y: u32, len: u32, thickness: u32, color: u8) {
        self.fill_rect(Rect::new(x, y, thickness, len), color);
    }

    pub fn draw_dashed_vline(&mut self, x: u32, y: u32, len: u32, dash: u32, gap: u32, color: u8) {
        let mut cur = y;
        let end = y.saturating_add(len).min(self.height);
        while cur < end {
            let seg = dash.min(end - cur);
            self.fill_rect(Rect::new(x, cur, 2, seg), color);
            cur = cur.saturating_add(dash + gap);
        }
    }

    pub fn fill_circle(&mut self, cx: i32, cy: i32, radius: i32, color: u8) {
        if radius <= 0 {
            if cx >= 0 && cy >= 0 {
                self.set_pixel_raw(cx as u32, cy as u32, color);
                self.mark_dirty(Rect::new(cx as u32, cy as u32, 1, 1));
            }
            return;
        }
        let r2 = radius * radius;
        let x0 = (cx - radius).max(0) as u32;
        let y0 = (cy - radius).max(0) as u32;
        let x1 = (cx + radius + 1).min(self.width as i32).max(0) as u32;
        let y1 = (cy + radius + 1).min(self.height as i32).max(0) as u32;
        for y in y0..y1 {
            let dy = y as i32 - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let dx = x as i32 - cx;
                if dx * dx + dy2 <= r2 {
                    self.set_pixel_raw(x, y, color);
                }
            }
        }
        self.mark_dirty(Rect::new(
            x0,
            y0,
            x1.saturating_sub(x0),
            y1.saturating_sub(y0),
        ));
    }

    pub fn stroke_circle(&mut self, cx: i32, cy: i32, radius: i32, thickness: i32, color: u8) {
        if radius <= 0 {
            return;
        }
        let outer2 = radius * radius;
        let inner = (radius - thickness.max(1)).max(0);
        let inner2 = inner * inner;
        let x0 = (cx - radius).max(0) as u32;
        let y0 = (cy - radius).max(0) as u32;
        let x1 = (cx + radius + 1).min(self.width as i32).max(0) as u32;
        let y1 = (cy + radius + 1).min(self.height as i32).max(0) as u32;
        for y in y0..y1 {
            let dy = y as i32 - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let dx = x as i32 - cx;
                let d2 = dx * dx + dy2;
                if d2 <= outer2 && d2 >= inner2 {
                    self.set_pixel_raw(x, y, color);
                }
            }
        }
        self.mark_dirty(Rect::new(
            x0,
            y0,
            x1.saturating_sub(x0),
            y1.saturating_sub(y0),
        ));
    }

    /// Draws a smooth thick pen segment between `(x0, y0)` and `(x1, y1)` and returns its dirty rect.
    pub fn draw_pen_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        color: u8,
        clip: Option<Rect>,
    ) -> Rect {
        let radius = (diameter * 0.5).max(0.75);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let dist = (dx * dx + dy * dy).sqrt();
        let steps = (dist / (radius * 0.45).max(0.75)).ceil().max(1.0) as usize;
        let r_ceil = radius.ceil() as i32;
        let r2 = radius * radius;

        let min_x = (x0.min(x1) - radius - 1.0).max(0.0) as u32;
        let min_y = (y0.min(y1) - radius - 1.0).max(0.0) as u32;
        let max_x = (x0.max(x1) + radius + 2.0).min(self.width as f32) as u32;
        let max_y = (y0.max(y1) + radius + 2.0).min(self.height as f32) as u32;
        let mut dirty = Rect::new(
            min_x,
            min_y,
            max_x.saturating_sub(min_x),
            max_y.saturating_sub(min_y),
        );
        if let Some(c) = clip {
            let cx1 = dirty.x.max(c.x);
            let cy1 = dirty.y.max(c.y);
            let cx2 = dirty.right().min(c.right());
            let cy2 = dirty.bottom().min(c.bottom());
            dirty = Rect::new(cx1, cy1, cx2.saturating_sub(cx1), cy2.saturating_sub(cy1));
        }
        if dirty.is_empty() {
            return dirty;
        }

        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let cx = x0 + dx * t;
            let cy = y0 + dy * t;
            let ix = cx.round() as i32;
            let iy = cy.round() as i32;
            for oy in -r_ceil..=r_ceil {
                let py = iy + oy;
                if py < dirty.y as i32 || py >= dirty.bottom() as i32 {
                    continue;
                }
                let fy = py as f32 - cy;
                for ox in -r_ceil..=r_ceil {
                    let px = ix + ox;
                    if px < dirty.x as i32 || px >= dirty.right() as i32 {
                        continue;
                    }
                    let fx = px as f32 - cx;
                    if fx * fx + fy * fy <= r2 {
                        self.set_pixel_raw(px as u32, py as u32, color);
                    }
                }
            }
        }
        self.mark_dirty(dirty);
        dirty
    }

    /// Draws a pressure-sensitive pencil segment: a mostly solid line with a light paper grain.
    /// Light pressure gives mid gray, heavy pressure near black.
    pub fn draw_pencil_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        pressure: f32,
        clip: Option<Rect>,
    ) -> Rect {
        let p = pressure.clamp(0.15, 1.0);
        let tone = (115.0 - p * 95.0).clamp(20.0, 112.0) as u8;
        self.pencil_segment(x0, y0, x1, y1, diameter, p, tone, clip)
    }

    /// Draws the live preview of a pencil segment: the same shape and grain in black
    /// (`PREVIEW_INK`). The fast black-and-white pen update shows only near-black pixels, so the
    /// real pencil grays would stay invisible while drawing. Repaint the area with
    /// `draw_pencil_segment` when the pen is lifted.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_pencil_preview_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        pressure: f32,
        clip: Option<Rect>,
    ) -> Rect {
        let p = pressure.clamp(0.15, 1.0);
        self.pencil_segment(x0, y0, x1, y1, diameter, p, PREVIEW_INK, clip)
    }

    #[allow(clippy::too_many_arguments)]
    fn pencil_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        p: f32,
        ink_tone: u8,
        clip: Option<Rect>,
    ) -> Rect {
        let radius = (diameter * 0.5).max(1.0);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let dist = (dx * dx + dy * dy).sqrt();
        let steps = (dist / (radius * 0.45).max(0.8)).ceil().max(1.0) as usize;
        let r_ceil = radius.ceil() as i32;
        let r2 = radius * radius;

        let min_x = (x0.min(x1) - radius - 1.0).max(0.0) as u32;
        let min_y = (y0.min(y1) - radius - 1.0).max(0.0) as u32;
        let max_x = (x0.max(x1) + radius + 2.0).min(self.width as f32) as u32;
        let max_y = (y0.max(y1) + radius + 2.0).min(self.height as f32) as u32;
        let mut dirty = Rect::new(
            min_x,
            min_y,
            max_x.saturating_sub(min_x),
            max_y.saturating_sub(min_y),
        );
        if let Some(c) = clip {
            let cx1 = dirty.x.max(c.x);
            let cy1 = dirty.y.max(c.y);
            let cx2 = dirty.right().min(c.right());
            let cy2 = dirty.bottom().min(c.bottom());
            dirty = Rect::new(cx1, cy1, cx2.saturating_sub(cx1), cy2.saturating_sub(cy1));
        }
        if dirty.is_empty() {
            return dirty;
        }

        // Grain density follows pressure. Coverage stays high so the line never breaks up.
        let grain_threshold = (0.86 + p * 0.14).clamp(0.86, 1.0);

        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let cx = x0 + dx * t;
            let cy = y0 + dy * t;
            let ix = cx.round() as i32;
            let iy = cy.round() as i32;
            for oy in -r_ceil..=r_ceil {
                let py = iy + oy;
                if py < dirty.y as i32 || py >= dirty.bottom() as i32 {
                    continue;
                }
                let fy = py as f32 - cy;
                for ox in -r_ceil..=r_ceil {
                    let px = ix + ox;
                    if px < dirty.x as i32 || px >= dirty.right() as i32 {
                        continue;
                    }
                    let fx = px as f32 - cx;
                    let d2 = fx * fx + fy * fy;
                    if d2 <= r2 {
                        // Deterministic paper-grain hash, so a redraw gives the same texture.
                        let h = ((px as u32).wrapping_mul(374_761_393)
                            ^ (py as u32).wrapping_mul(668_265_263))
                        .wrapping_mul(1_274_126_177);
                        let noise = ((h >> 16) & 0xFF) as f32 / 255.0;
                        let edge_falloff = 1.0 - (d2 / r2.max(1.0)) * 0.2;
                        if noise < grain_threshold * edge_falloff {
                            let ux = px as u32;
                            let uy = py as u32;
                            // Ink only paper-light pixels. A pixel inked once is never changed
                            // again, so the e-ink controller never has to wait for a pixel
                            // that is still mid-refresh (that wait is what made the pencil lag).
                            if self.get_pixel(ux, uy) >= 128 {
                                self.set_pixel_raw(ux, uy, ink_tone);
                            }
                        }
                    }
                }
            }
        }
        self.mark_dirty(dirty);
        dirty
    }

    /// Draws a highlighter segment: paper lighter than `shade` becomes `shade`, darker pixels
    /// (text) stay as they are. Drawing over the same spot again changes nothing, so the
    /// overlapping segments of one stroke, and overlapping strokes, never darken the tint.
    pub fn draw_highlighter_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        shade: u8,
        clip: Option<Rect>,
    ) -> Rect {
        self.map_capsule(x0, y0, x1, y1, diameter, clip, |_, _, cur| {
            (cur > shade).then_some(shade)
        })
    }

    /// Draws the live preview of a highlighter segment: black dots on every other pixel of every
    /// other row (a light dotted gray). Black and white only, so it shows with the fast pen update.
    /// Text and earlier dots are left alone, so each pixel changes at most once per stroke.
    pub fn draw_highlighter_preview_segment(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        clip: Option<Rect>,
    ) -> Rect {
        self.map_capsule(x0, y0, x1, y1, diameter, clip, |px, py, cur| {
            (px % 2 == 0 && py % 2 == 0 && cur >= 128).then_some(PREVIEW_INK)
        })
    }

    /// Applies `f(x, y, current)` to every pixel within `diameter / 2` (at least 4) of the
    /// segment, writing the value it returns. Returns the dirty rect.
    #[allow(clippy::too_many_arguments)]
    fn map_capsule(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        diameter: f32,
        clip: Option<Rect>,
        f: impl Fn(u32, u32, u8) -> Option<u8>,
    ) -> Rect {
        let radius = (diameter * 0.5).max(4.0);
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = dx * dx + dy * dy;
        let r2 = radius * radius;

        let min_x = (x0.min(x1) - radius - 1.0).max(0.0) as u32;
        let min_y = (y0.min(y1) - radius - 1.0).max(0.0) as u32;
        let max_x = (x0.max(x1) + radius + 2.0).min(self.width as f32) as u32;
        let max_y = (y0.max(y1) + radius + 2.0).min(self.height as f32) as u32;
        let mut dirty = Rect::new(
            min_x,
            min_y,
            max_x.saturating_sub(min_x),
            max_y.saturating_sub(min_y),
        );
        if let Some(c) = clip {
            let cx1 = dirty.x.max(c.x);
            let cy1 = dirty.y.max(c.y);
            let cx2 = dirty.right().min(c.right());
            let cy2 = dirty.bottom().min(c.bottom());
            dirty = Rect::new(cx1, cy1, cx2.saturating_sub(cx1), cy2.saturating_sub(cy1));
        }
        if dirty.is_empty() {
            return dirty;
        }

        let inv_len2 = if len2 > 1e-4 { 1.0 / len2 } else { 0.0 };
        let w = self.width as usize;
        for py in dirty.y..dirty.bottom() {
            let fy = py as f32 - y0;
            let row_off = py as usize * w;
            for px in dirty.x..dirty.right() {
                let fx = px as f32 - x0;
                let d2 = if inv_len2 > 0.0 {
                    let t = ((fx * dx + fy * dy) * inv_len2).clamp(0.0, 1.0);
                    let ex = fx - dx * t;
                    let ey = fy - dy * t;
                    ex * ex + ey * ey
                } else {
                    fx * fx + fy * fy
                };
                if d2 <= r2 {
                    let idx = row_off + px as usize;
                    if let Some(v) = f(px, py, self.pixels[idx]) {
                        self.pixels[idx] = v;
                    }
                }
            }
        }
        self.mark_dirty(dirty);
        dirty
    }

    /// Blits a grayscale buffer onto this canvas at `(dst_x, dst_y)`.
    pub fn blit_gray(&mut self, dst_x: u32, dst_y: u32, src_w: u32, src_h: u32, src: &[u8]) {
        if src.len() < (src_w * src_h) as usize {
            return;
        }
        if dst_x == 0 && dst_y == 0 && src_w == self.width && src_h == self.height {
            let len = self.pixels.len();
            self.pixels.copy_from_slice(&src[..len]);
            self.mark_dirty(self.full_rect());
            return;
        }
        let copy_w = src_w.min(self.width.saturating_sub(dst_x));
        let copy_h = src_h.min(self.height.saturating_sub(dst_y));
        if copy_w == 0 || copy_h == 0 {
            return;
        }
        for y in 0..copy_h {
            let s_off = (y * src_w) as usize;
            let d_off = ((dst_y + y) * self.width + dst_x) as usize;
            self.pixels[d_off..d_off + copy_w as usize]
                .copy_from_slice(&src[s_off..s_off + copy_w as usize]);
        }
        self.mark_dirty(Rect::new(dst_x, dst_y, copy_w, copy_h));
    }

    /// Copies a sub-rectangle from another same-sized background pixel buffer (fast erase/restore).
    pub fn restore_from_bg(&mut self, bg: &[u8], rect: Rect) {
        if bg.len() != self.pixels.len() {
            return;
        }
        let r = self.clamp_rect(rect);
        if r.is_empty() {
            return;
        }
        let w = self.width as usize;
        for y in r.y..r.bottom() {
            let start = y as usize * w + r.x as usize;
            let end = start + r.w as usize;
            self.pixels[start..end].copy_from_slice(&bg[start..end]);
        }
        self.mark_dirty(r);
    }

    /// Blits a zoomed & panned view of `bg` (`doc_pt = pan + screen_pt / zoom`) into `rect`.
    /// Uses ultra-fast 16.16 fixed-point nearest-neighbor (~3ms) during active pinch/pan gestures,
    /// and precomputed-X 24.8 fixed-point bilinear interpolation (~10ms, zero FP/div) when settled.
    pub fn blit_zoomed_region(
        &mut self,
        bg: &[u8],
        rect: Rect,
        zoom: f32,
        pan_x: f32,
        pan_y: f32,
        bilinear: bool,
    ) {
        if bg.len() != self.pixels.len() {
            return;
        }
        if zoom <= 1.005 && pan_x.abs() < 0.5 && pan_y.abs() < 0.5 {
            self.restore_from_bg(bg, rect);
            return;
        }
        let r = self.clamp_rect(rect);
        if r.is_empty() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let max_x = w.saturating_sub(1);
        let max_y = h.saturating_sub(1);

        if !bilinear {
            let step_fp = ((65536.0 / zoom).round() as usize).max(1);
            let base_x_fp = ((pan_x.max(0.0) * 65536.0).round() as usize) + r.x as usize * step_fp;
            let mut sy_fp = ((pan_y.max(0.0) * 65536.0).round() as usize) + r.y as usize * step_fp;

            for dy in r.y as usize..r.bottom() as usize {
                let sy = (sy_fp >> 16).min(max_y);
                let src_row = &bg[sy * w..(sy + 1) * w];
                let dst_start = dy * w + r.x as usize;
                let dst_row = &mut self.pixels[dst_start..dst_start + r.w as usize];
                let mut sx_fp = base_x_fp;
                for px in dst_row.iter_mut() {
                    *px = src_row[(sx_fp >> 16).min(max_x)];
                    sx_fp += step_fp;
                }
                sy_fp += step_fp;
            }
        } else {
            let step_fp = ((256.0 / zoom).round() as usize).max(1);
            let base_x_fp = ((pan_x.max(0.0) * 256.0).round() as usize) + r.x as usize * step_fp;
            let mut sy_fp = ((pan_y.max(0.0) * 256.0).round() as usize) + r.y as usize * step_fp;

            let rw = r.w as usize;
            let mut x0_lut = vec![0u16; rw];
            let mut x1_lut = vec![0u16; rw];
            let mut wx_lut = vec![0u16; rw];
            let mut sx_fp = base_x_fp;
            for i in 0..rw {
                let x0 = (sx_fp >> 8).min(max_x);
                let x1 = (x0 + 1).min(max_x);
                x0_lut[i] = x0 as u16;
                x1_lut[i] = x1 as u16;
                wx_lut[i] = (sx_fp & 0xFF) as u16;
                sx_fp += step_fp;
            }

            for dy in r.y as usize..r.bottom() as usize {
                let y0 = (sy_fp >> 8).min(max_y);
                let y1 = (y0 + 1).min(max_y);
                let wy = (sy_fp & 0xFF) as u32;
                let inv_wy = 256 - wy;
                let row0 = &bg[y0 * w..(y0 + 1) * w];
                let row1 = &bg[y1 * w..(y1 + 1) * w];
                let dst_start = dy * w + r.x as usize;
                let dst_row = &mut self.pixels[dst_start..dst_start + rw];

                // SAFETY: Every entry in `x0_lut`/`x1_lut` was clamped to `<= max_x < w` above,
                // and `x0_lut`, `x1_lut`, `wx_lut`, and `dst_row` all have exact length `rw`.
                unsafe {
                    for i in 0..rw {
                        let x0 = *x0_lut.get_unchecked(i) as usize;
                        let x1 = *x1_lut.get_unchecked(i) as usize;
                        let p00 = *row0.get_unchecked(x0);
                        let p01 = *row0.get_unchecked(x1);
                        let p10 = *row1.get_unchecked(x0);
                        let p11 = *row1.get_unchecked(x1);
                        if (p00 & p01 & p10 & p11) == 255 {
                            *dst_row.get_unchecked_mut(i) = 255;
                        } else {
                            let wx = *wx_lut.get_unchecked(i) as u32;
                            let top = (p00 as u32) * (256 - wx) + (p01 as u32) * wx;
                            let bot = (p10 as u32) * (256 - wx) + (p11 as u32) * wx;
                            *dst_row.get_unchecked_mut(i) =
                                ((top * inv_wy + bot * wy + 32768) >> 16) as u8;
                        }
                    }
                }
                sy_fp += step_fp;
            }
        }
        self.mark_dirty(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(w: u32, h: u32) -> Canvas {
        let mut c = Canvas::new(w, h);
        c.fill_rect(Rect::new(0, 0, w, h), 255);
        c
    }

    #[test]
    fn highlighter_overlapping_segments_keep_one_light_tint_and_leave_text_dark() {
        let mut c = white(400, 100);
        c.fill_rect(Rect::new(150, 45, 4, 10), 20); // a dark "glyph" under the stroke
        let mut x = 20.0;
        while x < 380.0 {
            c.draw_highlighter_segment(x, 50.0, x + 2.0, 50.0, 26.0, 198, None);
            x += 2.0;
        }
        assert_eq!(
            c.get_pixel(200, 50),
            198,
            "paper gets the tint exactly once"
        );
        assert_eq!(c.get_pixel(200, 40), 198);
        assert_eq!(
            c.get_pixel(151, 50),
            20,
            "text under the highlight is unchanged"
        );
        assert_eq!(c.get_pixel(200, 80), 255, "outside the stroke is untouched");

        // Highlighting the same line again changes nothing.
        let before = c.pixels.clone();
        c.draw_highlighter_segment(20.0, 50.0, 380.0, 50.0, 26.0, 198, None);
        assert_eq!(c.pixels, before);
    }

    #[test]
    fn pencil_line_is_mostly_solid_at_every_pressure() {
        for pressure in [0.0f32, 0.2, 0.5, 1.0] {
            let mut c = white(400, 100);
            let mut x = 20.0;
            while x < 380.0 {
                c.draw_pencil_segment(x, 50.0, x + 4.0, 50.0, 6.0, pressure, None);
                x += 4.0;
            }
            let (mut inked, mut total) = (0, 0);
            for y in 48..53 {
                for x in 100..300 {
                    total += 1;
                    let v = c.get_pixel(x, y);
                    if v < 255 {
                        inked += 1;
                        assert!(v < 128, "pressure {pressure}: tone {v} is too light");
                    }
                }
            }
            assert!(
                inked * 100 / total >= 80,
                "pressure {pressure}: only {}% of the line core is inked",
                inked * 100 / total
            );
        }
    }

    #[test]
    fn highlighter_preview_is_sparse_black_dots_that_skip_text_and_never_change_twice() {
        let mut c = white(200, 60);
        c.fill_rect(Rect::new(100, 25, 4, 10), 20);
        c.draw_highlighter_preview_segment(20.0, 30.0, 180.0, 30.0, 26.0, None);
        let before = c.pixels.clone();
        c.draw_highlighter_preview_segment(20.0, 30.0, 180.0, 30.0, 26.0, None);
        assert_eq!(c.pixels, before, "a second pass changes nothing");
        assert_eq!(c.get_pixel(60, 30), PREVIEW_INK);
        assert_eq!(c.get_pixel(61, 30), 255);
        assert_eq!(c.get_pixel(60, 31), 255);
        assert_eq!(c.get_pixel(101, 30), 20, "text is left alone");
    }

    #[test]
    fn pencil_never_changes_a_pixel_it_already_inked() {
        let mut c = white(200, 60);
        c.draw_pencil_segment(20.0, 30.0, 180.0, 30.0, 6.0, 0.2, None);
        let light = c.pixels.clone();
        c.draw_pencil_segment(20.0, 30.0, 180.0, 30.0, 6.0, 1.0, None);
        for (i, (a, b)) in light.iter().zip(&c.pixels).enumerate() {
            if *a < 255 {
                assert_eq!(a, b, "pixel {i} was inked and then changed");
            }
        }
    }

    #[test]
    fn pencil_preview_has_the_same_shape_in_pen_black() {
        let mut real = white(200, 60);
        let mut preview = white(200, 60);
        real.draw_pencil_segment(20.0, 30.0, 180.0, 30.0, 6.0, 0.3, None);
        preview.draw_pencil_preview_segment(20.0, 30.0, 180.0, 30.0, 6.0, 0.3, None);
        for (a, b) in real.pixels.iter().zip(&preview.pixels) {
            assert_eq!(*a == 255, *b == 255, "same pixels are inked");
            assert!(*b == 255 || *b == PREVIEW_INK);
        }
        assert!(
            real.pixels.iter().any(|v| *v != 255 && *v > 60),
            "the real line is gray"
        );
    }
}

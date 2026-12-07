use std::time::Instant;

use anyhow::{Context, Result};
use kainote_protocol::{DeviceProfile, Rect};
use minifb::{Key, KeyRepeat, MouseButton, MouseMode, Window, WindowOptions};

use crate::touch::CapacitiveDrawFilter;
use crate::{Canvas, InputEvent, PhysicalButton, PlatformBackend, RefreshMode};

/// Mac / desktop simulator backend for e-ink devices (rM1 1404x1872, Kindle PW3 1072x1448, etc.).
///
/// Controls:
/// - Left-click drag: Stylus pen / UI tap (or Read pan/tap vs. Draw ink on non-EMR devices)
/// - Right-click drag: Quick eraser
/// - Left / Right arrows (or H / L): Previous / Next page
/// - Space / M: Home / back
/// - D: Toggle Read vs. Draw mode on non-EMR devices (`--device pw3`)
/// - 1 / 2 / 3: Pen / Pencil / Eraser
/// - + / -: Simulate two-finger pinch zoom
/// - R: Force full e-ink refresh flash
/// - Esc / Q: Quit
pub struct SimBackend {
    profile: DeviceProfile,
    touch_draw_mode: bool,
    frontlight_pct: u8,
    draw_filter: CapacitiveDrawFilter,
    window: Window,
    scale_div: usize,
    win_w: usize,
    win_h: usize,
    rgb_buf: Vec<u32>,
    left_down: bool,
    right_down: bool,
    drag_start: Option<(f32, f32)>,
    drag_moved: bool,
    last_pos: Option<(f32, f32)>,
}

impl SimBackend {
    pub fn new(title: &str, scale_div: usize) -> Result<Self> {
        Self::new_with_profile(title, scale_div, DeviceProfile::RM1)
    }

    pub fn new_with_profile(title: &str, scale_div: usize, profile: DeviceProfile) -> Result<Self> {
        let scale_div = scale_div.clamp(1, 3);
        let win_w = profile.width as usize / scale_div;
        let win_h = profile.height as usize / scale_div;

        let mut window = Window::new(
            title,
            win_w,
            win_h,
            WindowOptions {
                resize: false,
                ..WindowOptions::default()
            },
        )
        .context("failed to create simulator window")?;
        window.set_target_fps(60);

        Ok(Self {
            profile,
            touch_draw_mode: false,
            frontlight_pct: if profile.has_frontlight { 40 } else { 0 },
            draw_filter: CapacitiveDrawFilter::new(),
            window,
            scale_div,
            win_w,
            win_h,
            rgb_buf: vec![0x00F4_F3EE; win_w * win_h],
            left_down: false,
            right_down: false,
            drag_start: None,
            drag_moved: false,
            last_pos: None,
        })
    }

    fn map_gray_to_eink_rgb(gray: u8) -> u32 {
        // Slight warm paper tint (Carta e-ink is warm off-white rather than harsh LCD white).
        let r = ((gray as u32 * 244) / 255).min(255);
        let g = ((gray as u32 * 243) / 255).min(255);
        let b = ((gray as u32 * 238) / 255).min(255);
        (r << 16) | (g << 8) | b
    }

    fn blit_region(&mut self, canvas: &Canvas, region: Rect) {
        let s = self.scale_div;
        let x0 = (region.x as usize / s).min(self.win_w);
        let y0 = (region.y as usize / s).min(self.win_h);
        let x1 = (region.right() as usize).div_ceil(s).min(self.win_w);
        let y1 = (region.bottom() as usize).div_ceil(s).min(self.win_h);
        let cw = canvas.width as usize;

        for wy in y0..y1 {
            let sy_base = wy * s;
            for wx in x0..x1 {
                let sx_base = wx * s;
                let mut sum = 0u32;
                let mut cnt = 0u32;
                for dy in 0..s {
                    let sy = sy_base + dy;
                    if sy >= canvas.height as usize {
                        continue;
                    }
                    let row = sy * cw;
                    for dx in 0..s {
                        let sx = sx_base + dx;
                        if sx >= cw {
                            continue;
                        }
                        sum += canvas.pixels[row + sx] as u32;
                        cnt += 1;
                    }
                }
                let avg = sum.checked_div(cnt).map_or(255, |v| v as u8);
                self.rgb_buf[wy * self.win_w + wx] = Self::map_gray_to_eink_rgb(avg);
            }
        }
    }
}

impl PlatformBackend for SimBackend {
    fn profile(&self) -> DeviceProfile {
        self.profile
    }

    fn set_touch_draw_mode(&mut self, enabled: bool) {
        if self.touch_draw_mode != enabled {
            self.touch_draw_mode = enabled;
            self.draw_filter.reset();
        }
    }

    fn frontlight_percent(&self) -> Option<u8> {
        self.profile.has_frontlight.then_some(self.frontlight_pct)
    }

    fn set_frontlight_percent(&mut self, percent: u8) -> Result<()> {
        if self.profile.has_frontlight {
            self.frontlight_pct = percent.min(100);
        }
        Ok(())
    }

    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        if mode == RefreshMode::FullClear {
            // Brief subtle inverted flash mimicking an e-ink full anti-ghosting cycle.
            self.rgb_buf.fill(0x0024_2422);
            let _ = self
                .window
                .update_with_buffer(&self.rgb_buf, self.win_w, self.win_h);
            std::thread::sleep(std::time::Duration::from_millis(35));
            self.blit_region(canvas, canvas.full_rect());
        } else {
            self.blit_region(canvas, region);
        }
        self.window
            .update_with_buffer(&self.rgb_buf, self.win_w, self.win_h)
            .context("failed to update simulator framebuffer")?;
        Ok(())
    }

    fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()> {
        if !self.window.is_open() {
            out.push(InputEvent::Quit);
            return Ok(());
        }
        self.window.update();

        // Keyboard -> physical buttons & simulator shortcuts.
        if self.window.is_key_pressed(Key::Escape, KeyRepeat::No)
            || self.window.is_key_pressed(Key::Q, KeyRepeat::No)
        {
            out.push(InputEvent::Quit);
        }
        if self.window.is_key_pressed(Key::Left, KeyRepeat::No)
            || self.window.is_key_pressed(Key::H, KeyRepeat::No)
        {
            out.push(InputEvent::ButtonPress(PhysicalButton::Left));
        }
        if self.window.is_key_pressed(Key::Right, KeyRepeat::No)
            || self.window.is_key_pressed(Key::L, KeyRepeat::No)
        {
            out.push(InputEvent::ButtonPress(PhysicalButton::Right));
        }
        if self.window.is_key_pressed(Key::Space, KeyRepeat::No)
            || self.window.is_key_pressed(Key::M, KeyRepeat::No)
        {
            out.push(InputEvent::ButtonPress(PhysicalButton::Home));
        }
        if self.window.is_key_pressed(Key::Key1, KeyRepeat::No) {
            out.push(InputEvent::QuickTool(0));
        }
        if self.window.is_key_pressed(Key::Key2, KeyRepeat::No) {
            out.push(InputEvent::QuickTool(1));
        }
        if self.window.is_key_pressed(Key::Key3, KeyRepeat::No) {
            out.push(InputEvent::QuickTool(2));
        }
        if !self.profile.has_emr_stylus && self.window.is_key_pressed(Key::D, KeyRepeat::No) {
            out.push(InputEvent::ToggleTouchDraw);
        }
        if self.window.is_key_pressed(Key::R, KeyRepeat::No) {
            out.push(InputEvent::ForceRefresh);
        }
        if self.window.is_key_pressed(Key::Equal, KeyRepeat::No) {
            out.push(InputEvent::PinchZoom {
                scale_ratio: 1.25,
                center_x: (self.profile.width / 2) as f32,
                center_y: (self.profile.height / 2) as f32,
            });
            out.push(InputEvent::TouchGestureEnd);
        }
        if self.window.is_key_pressed(Key::Minus, KeyRepeat::No) {
            out.push(InputEvent::PinchZoom {
                scale_ratio: 0.8,
                center_x: (self.profile.width / 2) as f32,
                center_y: (self.profile.height / 2) as f32,
            });
            out.push(InputEvent::TouchGestureEnd);
        }

        let max_x = self.profile.width.saturating_sub(1) as f32;
        let max_y = self.profile.height.saturating_sub(1) as f32;
        let pos = self.window.get_mouse_pos(MouseMode::Clamp).map(|(mx, my)| {
            (
                (mx * self.scale_div as f32).clamp(0.0, max_x),
                (my * self.scale_div as f32).clamp(0.0, max_y),
            )
        });
        let left_now = self.window.get_mouse_down(MouseButton::Left);
        let right_now = self.window.get_mouse_down(MouseButton::Right);
        let now = Instant::now();

        if let Some((x, y)) = pos {
            if self.profile.has_emr_stylus {
                if left_now && !self.left_down {
                    out.push(InputEvent::PenDown {
                        x,
                        y,
                        pressure: 0.78,
                    });
                    self.last_pos = Some((x, y));
                } else if left_now && self.left_down {
                    if self.last_pos != Some((x, y)) {
                        out.push(InputEvent::PenMove {
                            x,
                            y,
                            pressure: 0.78,
                        });
                        self.last_pos = Some((x, y));
                    }
                } else if !left_now && self.left_down {
                    out.push(InputEvent::PenUp);
                }
            } else if self.touch_draw_mode {
                if left_now && !self.left_down {
                    let (sx, sy, pressure) = self.draw_filter.down(x, y, now);
                    out.push(InputEvent::PenDown {
                        x: sx,
                        y: sy,
                        pressure,
                    });
                    self.last_pos = Some((x, y));
                } else if left_now && self.left_down {
                    if self.last_pos != Some((x, y)) {
                        let (sx, sy, pressure) = self.draw_filter.sample(x, y, now);
                        out.push(InputEvent::PenMove {
                            x: sx,
                            y: sy,
                            pressure,
                        });
                        self.last_pos = Some((x, y));
                    }
                } else if !left_now && self.left_down {
                    out.push(InputEvent::PenUp);
                }
            } else {
                // Capacitive Read mode: click -> TouchTap, drag -> TouchPan + TouchGestureEnd.
                if left_now && !self.left_down {
                    self.drag_start = Some((x, y));
                    self.drag_moved = false;
                    self.last_pos = Some((x, y));
                } else if left_now && self.left_down {
                    if let Some((sx0, sy0)) = self.drag_start {
                        let dx0 = x - sx0;
                        let dy0 = y - sy0;
                        if !self.drag_moved && dx0 * dx0 + dy0 * dy0 >= 16.0 * 16.0 {
                            self.drag_moved = true;
                        }
                        if self.drag_moved {
                            if let Some((lx, ly)) = self.last_pos {
                                let dx = x - lx;
                                let dy = y - ly;
                                if dx * dx + dy * dy >= 4.0 {
                                    out.push(InputEvent::TouchPan { dx, dy });
                                    self.last_pos = Some((x, y));
                                }
                            }
                        } else {
                            self.last_pos = Some((x, y));
                        }
                    }
                } else if !left_now && self.left_down {
                    if self.drag_moved {
                        out.push(InputEvent::TouchGestureEnd);
                    } else if let Some((lx, ly)) = self.last_pos {
                        out.push(InputEvent::TouchTap {
                            x: lx.round() as u32,
                            y: ly.round() as u32,
                        });
                    }
                    self.drag_start = None;
                    self.drag_moved = false;
                }
            }

            if right_now && !self.right_down {
                out.push(InputEvent::AltEraserDown { x, y });
            } else if right_now && self.right_down {
                out.push(InputEvent::AltEraserMove { x, y });
            } else if !right_now && self.right_down {
                out.push(InputEvent::AltEraserUp);
            }
        } else {
            if self.left_down {
                if self.profile.has_emr_stylus || self.touch_draw_mode {
                    out.push(InputEvent::PenUp);
                } else if self.drag_moved {
                    out.push(InputEvent::TouchGestureEnd);
                }
                self.drag_start = None;
                self.drag_moved = false;
            }
            if self.right_down {
                out.push(InputEvent::AltEraserUp);
            }
        }

        self.left_down = left_now;
        self.right_down = right_now;
        Ok(())
    }

    fn battery_percent(&self) -> Option<u8> {
        Some(92)
    }

    fn is_open(&self) -> bool {
        self.window.is_open()
    }
}

use anyhow::{Context, Result};
use kainote_protocol::{Rect, DISPLAY_HEIGHT, DISPLAY_WIDTH};
use minifb::{Key, KeyRepeat, MouseButton, MouseMode, Window, WindowOptions};

use crate::{Canvas, InputEvent, PhysicalButton, PlatformBackend, RefreshMode};

/// Mac / desktop simulator backend for the reMarkable 1 (1404x1872 scaled cleanly to fit laptop screens).
///
/// Controls:
/// - Left-click drag: Stylus pen / UI tap
/// - Right-click drag: Quick eraser
/// - Left / Right arrows (or H / L): Physical Left / Right buttons (prev/next page)
/// - Space / M: Physical Home button (Inbox / menu)
/// - 1 / 2 / 3: Pen / Highlighter / Eraser
/// - R: Force full e-ink refresh flash
/// - Esc / Q: Quit
pub struct SimBackend {
    window: Window,
    scale_div: usize,
    win_w: usize,
    win_h: usize,
    rgb_buf: Vec<u32>,
    left_down: bool,
    right_down: bool,
    last_pos: Option<(f32, f32)>,
}

impl SimBackend {
    pub fn new(title: &str, scale_div: usize) -> Result<Self> {
        let scale_div = scale_div.clamp(1, 3);
        let win_w = DISPLAY_WIDTH as usize / scale_div;
        let win_h = DISPLAY_HEIGHT as usize / scale_div;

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
            window,
            scale_div,
            win_w,
            win_h,
            rgb_buf: vec![0x00F4_F3EE; win_w * win_h],
            left_down: false,
            right_down: false,
            last_pos: None,
        })
    }

    fn map_gray_to_eink_rgb(gray: u8) -> u32 {
        // Slight warm paper tint (rM1 Carta e-ink is warm off-white rather than harsh LCD white).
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
                let avg = if cnt > 0 { (sum / cnt) as u8 } else { 255 };
                self.rgb_buf[wy * self.win_w + wx] = Self::map_gray_to_eink_rgb(avg);
            }
        }
    }
}

impl PlatformBackend for SimBackend {
    fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        if mode == RefreshMode::FullClear {
            // Brief subtle inverted flash mimicking an e-ink full anti-ghosting cycle.
            for px in &mut self.rgb_buf {
                *px = 0x0024_2422;
            }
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

        // Keyboard -> physical rM1 buttons & simulator shortcuts.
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
        if self.window.is_key_pressed(Key::R, KeyRepeat::No) {
            out.push(InputEvent::ForceRefresh);
        }
        if self.window.is_key_pressed(Key::Equal, KeyRepeat::No) {
            out.push(InputEvent::PinchZoom {
                scale_ratio: 1.25,
                center_x: (DISPLAY_WIDTH / 2) as f32,
                center_y: (DISPLAY_HEIGHT / 2) as f32,
            });
            out.push(InputEvent::TouchGestureEnd);
        }
        if self.window.is_key_pressed(Key::Minus, KeyRepeat::No) {
            out.push(InputEvent::PinchZoom {
                scale_ratio: 0.8,
                center_x: (DISPLAY_WIDTH / 2) as f32,
                center_y: (DISPLAY_HEIGHT / 2) as f32,
            });
            out.push(InputEvent::TouchGestureEnd);
        }

        // Mouse -> stylus pen (left button) / quick eraser (right button).
        let pos = self.window.get_mouse_pos(MouseMode::Clamp).map(|(mx, my)| {
            (
                (mx * self.scale_div as f32).clamp(0.0, (DISPLAY_WIDTH - 1) as f32),
                (my * self.scale_div as f32).clamp(0.0, (DISPLAY_HEIGHT - 1) as f32),
            )
        });
        let left_now = self.window.get_mouse_down(MouseButton::Left);
        let right_now = self.window.get_mouse_down(MouseButton::Right);

        if let Some((x, y)) = pos {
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

            if right_now && !self.right_down {
                out.push(InputEvent::AltEraserDown { x, y });
            } else if right_now && self.right_down {
                out.push(InputEvent::AltEraserMove { x, y });
            } else if !right_now && self.right_down {
                out.push(InputEvent::AltEraserUp);
            }
        } else {
            if self.left_down {
                out.push(InputEvent::PenUp);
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

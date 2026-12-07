use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use kainote_hal::icons::{draw_battery_icon, fill_dither_light};
use kainote_hal::{
    Canvas, FontStyle, InputEvent, PhysicalButton, PlatformBackend, RefreshMode, TextRenderer,
};
use kainote_protocol::{DeviceProfile, Rect};

pub const KAINOTE_EXIT_CODE: i32 = 10;
pub const STOCK_OS_EXIT_CODE: i32 = 20;

struct LauncherLayout {
    w: u32,
    h: u32,
    top_h: u32,
    footer_y: u32,
    footer_h: u32,
    card_kainote: Rect,
    card_stock: Rect,
    status_panel: Rect,
    footer_left: Rect,
    footer_right: Rect,
    compact: bool,
}

impl LauncherLayout {
    fn for_profile(profile: DeviceProfile) -> Self {
        let w = profile.width;
        let h = profile.height;
        let compact = profile.is_compact();
        let top_h = if compact { 88 } else { 108 };
        let footer_h = if compact { 64 } else { 76 };
        let footer_y = h - footer_h;
        let pad_x = if compact { 40 } else { 72 };
        let card_w = w - 2 * pad_x;
        let card_h = if compact { 370 } else { 492 };
        let k_y = if compact { 258 } else { 344 };
        let gap = if compact { 38 } else { 66 };
        let s_y = k_y + card_h + gap;
        let st_y = s_y + card_h + gap;
        let st_h = footer_y
            .saturating_sub(st_y + if compact { 28 } else { 124 })
            .min(if compact { 164 } else { 212 });
        Self {
            w,
            h,
            top_h,
            footer_y,
            footer_h,
            card_kainote: Rect::new(pad_x, k_y, card_w, card_h),
            card_stock: Rect::new(pad_x, s_y, card_w, card_h),
            status_panel: Rect::new(pad_x, st_y, card_w, st_h),
            footer_left: Rect::new(0, footer_y, w / 2, footer_h),
            footer_right: Rect::new(w / 2, footer_y, w - w / 2, footer_h),
            compact,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootChoice {
    Kainote,
    StockOs,
}

impl BootChoice {
    pub fn exit_code(self) -> i32 {
        match self {
            BootChoice::Kainote => KAINOTE_EXIT_CODE,
            BootChoice::StockOs => STOCK_OS_EXIT_CODE,
        }
    }
}

/// Interactive OS Boot Selector for e-ink hardware.
/// Waits cleanly for explicit user selection (finger touch, stylus tap, or Left/Right buttons).
pub fn run_boot_launcher(backend: &mut dyn PlatformBackend) -> Result<BootChoice> {
    let profile = backend.profile();
    let lay = LauncherLayout::for_profile(profile);
    let mut canvas = Canvas::new(lay.w, lay.h);
    let mut text = TextRenderer::load_system();
    let battery = backend.battery_percent();
    let full = Rect::new(0, 0, lay.w, lay.h);
    let started_at = Instant::now();

    render_full(&mut canvas, &mut text, &lay, battery, None);
    // FullClear wipes the kernel boot splash cleanly with zero ghosting.
    backend.present(&canvas, full, RefreshMode::FullClear)?;

    // Drain any buffered boot-time key presses.
    let mut events = Vec::new();
    let _ = backend.poll_events(&mut events);
    events.clear();

    while backend.is_open() {
        events.clear();
        backend.poll_events(&mut events)?;

        let mut choice: Option<BootChoice> = None;

        // Ignore phantom boot-time presses during the first 200ms.
        if started_at.elapsed() >= Duration::from_millis(200) {
            for ev in &events {
                match *ev {
                    InputEvent::Quit => return Ok(BootChoice::Kainote),
                    InputEvent::ForceRefresh => {
                        render_full(&mut canvas, &mut text, &lay, battery, None);
                        backend.present(&canvas, full, RefreshMode::FullClear)?;
                    }
                    InputEvent::ButtonPress(PhysicalButton::Left) => {
                        choice = Some(BootChoice::Kainote);
                        break;
                    }
                    InputEvent::ButtonPress(PhysicalButton::Right) => {
                        choice = Some(BootChoice::StockOs);
                        break;
                    }
                    InputEvent::TouchTap { x, y } => {
                        if let Some(c) = handle_tap(&lay, x, y) {
                            choice = Some(c);
                            break;
                        }
                    }
                    InputEvent::PenDown { x, y, .. } => {
                        if let Some(c) = handle_tap(&lay, x as u32, y as u32) {
                            choice = Some(c);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(selected) = choice {
            render_status_panel(&mut canvas, &mut text, &lay, Some(selected));
            backend.present(&canvas, lay.status_panel, RefreshMode::Crisp)?;
            // Give the EPDC a moment to display the confirmation banner before handoff.
            thread::sleep(Duration::from_millis(220));
            return Ok(selected);
        }

        backend.wait_for_events(50);
    }

    Ok(BootChoice::Kainote)
}

fn handle_tap(lay: &LauncherLayout, x: u32, y: u32) -> Option<BootChoice> {
    if lay.card_kainote.contains(x, y) || lay.footer_left.contains(x, y) {
        return Some(BootChoice::Kainote);
    }
    if lay.card_stock.contains(x, y) || lay.footer_right.contains(x, y) {
        return Some(BootChoice::StockOs);
    }
    None
}

fn render_full(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    lay: &LauncherLayout,
    battery: Option<u8>,
    launching: Option<BootChoice>,
) {
    canvas.clear(255);

    // 1. Dithered Top Instrument Header
    fill_dither_light(canvas, Rect::new(0, 0, lay.w, lay.top_h), 246, 195);
    canvas.draw_hline(0, lay.top_h - 3, lay.w, 3, 18);

    let brand_w = if lay.compact { 310 } else { 392 };
    let brand = Rect::new(
        if lay.compact { 24 } else { 36 },
        20,
        brand_w,
        lay.top_h - 42,
    );
    canvas.fill_rect(brand, 255);
    canvas.stroke_rect(brand, 3, 18);
    text.draw_text(
        canvas,
        (brand.x + 18) as i32,
        (brand.y + 13) as i32,
        "KAINOTE // BOOT",
        if lay.compact { 21.0 } else { 26.0 },
        15,
        FontStyle::Mono,
        Some(brand),
    );

    let bat = battery.unwrap_or(100);
    let bat_w = if lay.compact { 164 } else { 188 };
    let bat_plate = Rect::new(
        lay.w - bat_w - if lay.compact { 24 } else { 36 },
        20,
        bat_w,
        lay.top_h - 42,
    );
    canvas.fill_rect(bat_plate, 255);
    canvas.stroke_rect(bat_plate, 2, 18);
    draw_battery_icon(canvas, bat_plate.x + 18, bat_plate.y + 16, bat);
    text.draw_text(
        canvas,
        (bat_plate.x + 64) as i32,
        (bat_plate.y + 13) as i32,
        &format!("{bat}%"),
        if lay.compact { 19.0 } else { 22.0 },
        18,
        FontStyle::Mono,
        Some(bat_plate),
    );

    // 2. Title Block
    let pad_x = lay.card_kainote.x;
    let sub_sz = if lay.compact { 16.5 } else { 21.0 };
    text.draw_text(
        canvas,
        pad_x as i32,
        if lay.compact { 114 } else { 154 },
        "SYSTEM SELECTOR  •  TAP A CARD TO LAUNCH",
        sub_sz,
        92,
        FontStyle::Mono,
        None,
    );
    text.draw_text(
        canvas,
        pad_x as i32,
        if lay.compact { 148 } else { 200 },
        "Choose Interface",
        if lay.compact { 46.0 } else { 58.0 },
        15,
        FontStyle::Sans,
        None,
    );
    canvas.draw_hline(
        pad_x,
        if lay.compact { 214 } else { 286 },
        lay.card_kainote.w,
        3,
        18,
    );

    // 3. Card 01: Kainote
    draw_boot_card(
        canvas,
        text,
        lay.card_kainote,
        lay.compact,
        "01",
        "AGENTIC UI",
        true,
        "KAINOTE",
        "Agentic reading, X feed briefings, CS papers & margin AI",
        "Reading, notes and margin AI  •  synced with your computer",
        "[ LEFT BUTTON ]  OR  TAP TO LAUNCH",
    );

    // 4. Card 02: Stock OS
    draw_boot_card(
        canvas,
        text,
        lay.card_stock,
        lay.compact,
        "02",
        "STOCK OS",
        false,
        "STOCK SYSTEM",
        "Original manufacturer software & notebook library",
        "Cloud sync  •  folders & PDFs  •  built-in templates",
        "[ RIGHT BUTTON ]  OR  TAP TO LAUNCH",
    );

    // 5. Persistent switch tip / launch confirmation panel
    render_status_panel(canvas, text, lay, launching);

    // 6. Hardware-button-aligned footer strip
    canvas.draw_hline(0, lay.footer_y, lay.w, 3, 18);
    fill_dither_light(
        canvas,
        Rect::new(0, lay.footer_y + 3, lay.w, lay.h - lay.footer_y - 3),
        248,
        208,
    );
    canvas.draw_vline(lay.footer_right.x, lay.footer_y, lay.footer_h, 2, 18);

    let f_sz = if lay.compact { 18.0 } else { 22.0 };
    let left_lbl = "<   [01] LAUNCH KAINOTE";
    let left_tw = text.measure_width(left_lbl, f_sz, FontStyle::Mono);
    text.draw_text(
        canvas,
        (lay.footer_left.x as f32 + (lay.footer_left.w as f32 - left_tw) * 0.5).round() as i32,
        (lay.footer_y + (lay.footer_h - 22) / 2) as i32,
        left_lbl,
        f_sz,
        18,
        FontStyle::Mono,
        Some(lay.footer_left),
    );

    let right_lbl = "[02] LAUNCH STOCK OS   >";
    let right_tw = text.measure_width(right_lbl, f_sz, FontStyle::Mono);
    text.draw_text(
        canvas,
        (lay.footer_right.x as f32 + (lay.footer_right.w as f32 - right_tw) * 0.5).round() as i32,
        (lay.footer_y + (lay.footer_h - 22) / 2) as i32,
        right_lbl,
        f_sz,
        18,
        FontStyle::Mono,
        Some(lay.footer_right),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_boot_card(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    rect: Rect,
    compact: bool,
    index: &str,
    badge: &str,
    primary: bool,
    title: &str,
    line1: &str,
    line2: &str,
    hint: &str,
) {
    let shadow_off = if primary { 10 } else { 6 };
    canvas.fill_rect(
        Rect::new(rect.x + shadow_off, rect.y + shadow_off, rect.w, rect.h),
        if primary { 24 } else { 145 },
    );

    canvas.fill_rect(rect, 255);

    let top_strip = if compact { 14 } else { 18 };
    if primary {
        canvas.fill_rect(Rect::new(rect.x, rect.y, rect.w, top_strip), 18);
    } else {
        fill_dither_light(
            canvas,
            Rect::new(rect.x, rect.y, rect.w, top_strip),
            240,
            175,
        );
        canvas.draw_hline(rect.x, rect.y + top_strip, rect.w, 2, 18);
    }

    canvas.stroke_rect(rect, if primary { 4 } else { 3 }, 18);

    let idx_col_w = if compact { 164 } else { 232 };
    let sep_x = rect.x + idx_col_w;
    canvas.draw_vline(sep_x, rect.y + top_strip, rect.h - top_strip, 2, 185);
    text.draw_text(
        canvas,
        (rect.x + if compact { 30 } else { 48 }) as i32,
        (rect.y + if compact { 130 } else { 178 }) as i32,
        index,
        if compact { 78.0 } else { 104.0 },
        if primary { 18 } else { 64 },
        FontStyle::Mono,
        Some(rect),
    );

    let content_x = sep_x + if compact { 30 } else { 46 };
    let badge_rect = Rect::new(content_x, rect.y + if compact { 36 } else { 54 }, 168, 36);
    if primary {
        canvas.fill_rect(badge_rect, 18);
    } else {
        canvas.fill_rect(badge_rect, 255);
        canvas.stroke_rect(badge_rect, 2, 18);
    }
    let bw = text.measure_width(badge, 18.5, FontStyle::Mono);
    text.draw_text(
        canvas,
        (badge_rect.x as f32 + (badge_rect.w as f32 - bw) * 0.5).round() as i32,
        (badge_rect.y + 9) as i32,
        badge,
        18.5,
        if primary { 255 } else { 18 },
        FontStyle::Mono,
        Some(badge_rect),
    );

    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + if compact { 92 } else { 124 }) as i32,
        title,
        if compact { 46.0 } else { 62.0 },
        15,
        FontStyle::Sans,
        Some(rect),
    );

    let avail_text_w = rect.right().saturating_sub(content_x + 24) as f32;
    let l1_fit = text.fit_text(
        line1,
        if compact { 21.0 } else { 27.0 },
        FontStyle::Sans,
        avail_text_w,
    );
    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + if compact { 164 } else { 224 }) as i32,
        &l1_fit,
        if compact { 21.0 } else { 27.0 },
        42,
        FontStyle::Sans,
        Some(rect),
    );
    let l2_fit = text.fit_text(
        line2,
        if compact { 18.0 } else { 23.0 },
        FontStyle::Mono,
        avail_text_w,
    );
    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + if compact { 202 } else { 272 }) as i32,
        &l2_fit,
        if compact { 18.0 } else { 23.0 },
        96,
        FontStyle::Mono,
        Some(rect),
    );

    let hint_w = rect.right().saturating_sub(content_x + 24).min(560);
    let hint_rect = Rect::new(
        content_x,
        rect.y + rect.h - if compact { 76 } else { 98 },
        hint_w,
        if compact { 48 } else { 56 },
    );
    canvas.fill_rect(hint_rect, if primary { 242 } else { 250 });
    canvas.stroke_rect(hint_rect, 2, 18);
    let hint_fit = text.fit_text(
        hint,
        if compact { 17.5 } else { 21.0 },
        FontStyle::Mono,
        (hint_rect.w.saturating_sub(28)) as f32,
    );
    text.draw_text(
        canvas,
        (hint_rect.x + 16) as i32,
        (hint_rect.y + if compact { 14 } else { 17 }) as i32,
        &hint_fit,
        if compact { 17.5 } else { 21.0 },
        18,
        FontStyle::Mono,
        Some(hint_rect),
    );
}

fn render_status_panel(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    lay: &LauncherLayout,
    launching: Option<BootChoice>,
) {
    let panel = lay.status_panel;
    canvas.fill_rect(panel, 255);
    canvas.stroke_rect(panel, 2, 18);

    if let Some(choice) = launching {
        canvas.fill_rect(panel, 18);
        let msg = match choice {
            BootChoice::Kainote => "LAUNCHING KAINOTE...",
            BootChoice::StockOs => "LAUNCHING STOCK OS...",
        };
        let sz = if lay.compact { 28.0 } else { 36.0 };
        let tw = text.measure_width(msg, sz, FontStyle::Mono);
        text.draw_text(
            canvas,
            (panel.x as f32 + (panel.w as f32 - tw) * 0.5).round() as i32,
            (panel.y + panel.h / 3) as i32,
            msg,
            sz,
            255,
            FontStyle::Mono,
            Some(panel),
        );
        let sub = "HOLD [LEFT + RIGHT] BUTTONS TOGETHER ANYTIME TO SWITCH BACK";
        let sw = text.measure_width(sub, if lay.compact { 16.0 } else { 20.0 }, FontStyle::Mono);
        text.draw_text(
            canvas,
            (panel.x as f32 + (panel.w as f32 - sw) * 0.5).round() as i32,
            (panel.y + (panel.h * 2) / 3) as i32,
            sub,
            if lay.compact { 16.0 } else { 20.0 },
            215,
            FontStyle::Mono,
            Some(panel),
        );
        return;
    }

    // Dithered subtle info panel reminding the user of the zero-reboot hardware switch chord
    fill_dither_light(canvas, panel, 250, 224);
    canvas.stroke_rect(panel, 2, 18);

    let sz1 = if lay.compact { 17.5 } else { 22.0 };
    let sz2 = if lay.compact { 23.0 } else { 30.0 };
    let sz3 = if lay.compact { 17.5 } else { 22.0 };
    text.draw_text(
        canvas,
        (panel.x + 28) as i32,
        (panel.y + 26) as i32,
        "INSTANT SWITCH SHORTCUT (NO REBOOT REQUIRED)",
        sz1,
        85,
        FontStyle::Mono,
        Some(panel),
    );
    text.draw_text(
        canvas,
        (panel.x + 28) as i32,
        (panel.y + 66) as i32,
        "Hold  [ LEFT + RIGHT ]  buttons together for 0.5s",
        sz2,
        15,
        FontStyle::Sans,
        Some(panel),
    );
    text.draw_text(
        canvas,
        (panel.x + 28) as i32,
        (panel.y + 114) as i32,
        "Toggles seamlessly between Kainote and Stock OS from anywhere.",
        sz3,
        75,
        FontStyle::Mono,
        Some(panel),
    );
}

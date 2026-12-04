use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use kainote_hal::icons::{draw_battery_icon, fill_dither_light};
use kainote_hal::{
    Canvas, FontStyle, InputEvent, PhysicalButton, PlatformBackend, RefreshMode, TextRenderer,
};
use kainote_protocol::{Rect, DISPLAY_HEIGHT, DISPLAY_WIDTH};

pub const KAINOTE_EXIT_CODE: i32 = 10;
pub const STOCK_OS_EXIT_CODE: i32 = 20;

const TOP_H: u32 = 108;
const FOOTER_Y: u32 = DISPLAY_HEIGHT - 76;

const CARD_KAINOTE: Rect = Rect::new(72, 344, DISPLAY_WIDTH - 144, 492);
const CARD_STOCK: Rect = Rect::new(72, 902, DISPLAY_WIDTH - 144, 492);
const STATUS_PANEL: Rect = Rect::new(72, 1468, DISPLAY_WIDTH - 144, 212);

const FOOTER_LEFT: Rect = Rect::new(0, FOOTER_Y, DISPLAY_WIDTH / 2, 76);
const FOOTER_RIGHT: Rect = Rect::new(
    DISPLAY_WIDTH / 2,
    FOOTER_Y,
    DISPLAY_WIDTH - DISPLAY_WIDTH / 2,
    76,
);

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

/// Interactive Swiss Hardware OS Boot Selector for reMarkable 1.
/// Waits cleanly for explicit user selection (finger touch, stylus tap, or Left/Right buttons).
pub fn run_boot_launcher(backend: &mut dyn PlatformBackend) -> Result<BootChoice> {
    let mut canvas = Canvas::default();
    let mut text = TextRenderer::load_system();
    let battery = backend.battery_percent();
    let full = Rect::new(0, 0, DISPLAY_WIDTH, DISPLAY_HEIGHT);
    let started_at = Instant::now();

    render_full(&mut canvas, &mut text, battery, None);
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
                        render_full(&mut canvas, &mut text, battery, None);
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
                        if let Some(c) = handle_tap(x, y) {
                            choice = Some(c);
                            break;
                        }
                    }
                    InputEvent::PenDown { x, y, .. } => {
                        if let Some(c) = handle_tap(x as u32, y as u32) {
                            choice = Some(c);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(selected) = choice {
            render_status_panel(&mut canvas, &mut text, Some(selected));
            backend.present(&canvas, STATUS_PANEL, RefreshMode::Crisp)?;
            // Give the EPDC a moment to display the confirmation banner before handoff.
            thread::sleep(Duration::from_millis(220));
            return Ok(selected);
        }

        backend.wait_for_events(50);
    }

    Ok(BootChoice::Kainote)
}

fn handle_tap(x: u32, y: u32) -> Option<BootChoice> {
    if CARD_KAINOTE.contains(x, y) || FOOTER_LEFT.contains(x, y) {
        return Some(BootChoice::Kainote);
    }
    if CARD_STOCK.contains(x, y) || FOOTER_RIGHT.contains(x, y) {
        return Some(BootChoice::StockOs);
    }
    None
}

fn render_full(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    battery: Option<u8>,
    launching: Option<BootChoice>,
) {
    canvas.clear(255);

    // 1. Dithered Top Instrument Header
    fill_dither_light(canvas, Rect::new(0, 0, DISPLAY_WIDTH, TOP_H), 246, 195);
    canvas.draw_hline(0, TOP_H - 3, DISPLAY_WIDTH, 3, 18);

    let brand = Rect::new(36, 24, 392, 58);
    canvas.fill_rect(brand, 255);
    canvas.stroke_rect(brand, 3, 18);
    text.draw_text(
        canvas,
        58,
        39,
        "REMARKABLE // BOOT",
        26.0,
        15,
        FontStyle::Mono,
        Some(brand),
    );

    let bat = battery.unwrap_or(100);
    let bat_plate = Rect::new(DISPLAY_WIDTH - 224, 26, 188, 54);
    canvas.fill_rect(bat_plate, 255);
    canvas.stroke_rect(bat_plate, 2, 18);
    draw_battery_icon(canvas, bat_plate.x + 22, bat_plate.y + 19, bat);
    text.draw_text(
        canvas,
        (bat_plate.x + 70) as i32,
        (bat_plate.y + 15) as i32,
        &format!("{bat}%"),
        22.0,
        18,
        FontStyle::Mono,
        Some(bat_plate),
    );

    // 2. Title Block
    text.draw_text(
        canvas,
        74,
        154,
        "SYSTEM SELECTOR  •  TAP A CARD OR PRESS LEFT / RIGHT BUTTON",
        21.0,
        92,
        FontStyle::Mono,
        None,
    );
    text.draw_text(
        canvas,
        72,
        200,
        "Choose Interface",
        58.0,
        15,
        FontStyle::Sans,
        None,
    );
    canvas.draw_hline(72, 286, DISPLAY_WIDTH - 144, 3, 18);

    // 3. Card 01: Kainote
    draw_boot_card(
        canvas,
        text,
        CARD_KAINOTE,
        "01",
        "AGENTIC UI",
        true,
        "KAINOTE",
        "Agentic reading, X feed briefings, CS papers & margin AI",
        "Swiss Hardware UI  •  collapsible vector rail  •  live Mac sync",
        "[ LEFT BUTTON ]  OR  TAP TO LAUNCH",
    );

    // 4. Card 02: Stock reMarkable OS
    draw_boot_card(
        canvas,
        text,
        CARD_STOCK,
        "02",
        "STOCK OS",
        false,
        "REMARKABLE OS",
        "Original reMarkable xochitl software & notebook library",
        "Cloud sync  •  folders & PDFs  •  built-in templates",
        "[ RIGHT BUTTON ]  OR  TAP TO LAUNCH",
    );

    // 5. Persistent switch tip / launch confirmation panel
    render_status_panel(canvas, text, launching);

    // 6. Hardware-button-aligned footer strip
    canvas.draw_hline(0, FOOTER_Y, DISPLAY_WIDTH, 3, 18);
    fill_dither_light(
        canvas,
        Rect::new(
            0,
            FOOTER_Y + 3,
            DISPLAY_WIDTH,
            DISPLAY_HEIGHT - FOOTER_Y - 3,
        ),
        248,
        208,
    );
    canvas.draw_vline(FOOTER_RIGHT.x, FOOTER_Y, 76, 2, 18);

    let left_lbl = "<   [01] LAUNCH KAINOTE";
    let left_tw = text.measure_width(left_lbl, 22.0, FontStyle::Mono);
    text.draw_text(
        canvas,
        (FOOTER_LEFT.x as f32 + (FOOTER_LEFT.w as f32 - left_tw) * 0.5).round() as i32,
        (FOOTER_Y + 26) as i32,
        left_lbl,
        22.0,
        18,
        FontStyle::Mono,
        Some(FOOTER_LEFT),
    );

    let right_lbl = "[02] LAUNCH REMARKABLE OS   >";
    let right_tw = text.measure_width(right_lbl, 22.0, FontStyle::Mono);
    text.draw_text(
        canvas,
        (FOOTER_RIGHT.x as f32 + (FOOTER_RIGHT.w as f32 - right_tw) * 0.5).round() as i32,
        (FOOTER_Y + 26) as i32,
        right_lbl,
        22.0,
        18,
        FontStyle::Mono,
        Some(FOOTER_RIGHT),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_boot_card(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    rect: Rect,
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

    if primary {
        canvas.fill_rect(Rect::new(rect.x, rect.y, rect.w, 18), 18);
    } else {
        fill_dither_light(canvas, Rect::new(rect.x, rect.y, rect.w, 18), 240, 175);
        canvas.draw_hline(rect.x, rect.y + 18, rect.w, 2, 18);
    }

    canvas.stroke_rect(rect, if primary { 4 } else { 3 }, 18);

    let idx_col_w = 232;
    let sep_x = rect.x + idx_col_w;
    canvas.draw_vline(sep_x, rect.y + 18, rect.h - 18, 2, 185);
    text.draw_text(
        canvas,
        (rect.x + 48) as i32,
        (rect.y + 178) as i32,
        index,
        104.0,
        if primary { 18 } else { 64 },
        FontStyle::Mono,
        Some(rect),
    );

    let content_x = sep_x + 46;
    let badge_rect = Rect::new(content_x, rect.y + 54, 176, 40);
    if primary {
        canvas.fill_rect(badge_rect, 18);
    } else {
        canvas.fill_rect(badge_rect, 255);
        canvas.stroke_rect(badge_rect, 2, 18);
    }
    let bw = text.measure_width(badge, 20.0, FontStyle::Mono);
    text.draw_text(
        canvas,
        (badge_rect.x as f32 + (badge_rect.w as f32 - bw) * 0.5).round() as i32,
        (badge_rect.y + 10) as i32,
        badge,
        20.0,
        if primary { 255 } else { 18 },
        FontStyle::Mono,
        Some(badge_rect),
    );

    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + 124) as i32,
        title,
        62.0,
        15,
        FontStyle::Sans,
        Some(rect),
    );

    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + 224) as i32,
        line1,
        27.0,
        42,
        FontStyle::Sans,
        Some(rect),
    );
    text.draw_text(
        canvas,
        content_x as i32,
        (rect.y + 272) as i32,
        line2,
        23.0,
        96,
        FontStyle::Mono,
        Some(rect),
    );

    let hint_rect = Rect::new(content_x, rect.y + rect.h - 98, 560, 56);
    canvas.fill_rect(hint_rect, if primary { 242 } else { 250 });
    canvas.stroke_rect(hint_rect, 2, 18);
    text.draw_text(
        canvas,
        (hint_rect.x + 22) as i32,
        (hint_rect.y + 17) as i32,
        hint,
        21.0,
        18,
        FontStyle::Mono,
        Some(hint_rect),
    );
}

fn render_status_panel(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    launching: Option<BootChoice>,
) {
    canvas.fill_rect(STATUS_PANEL, 255);
    canvas.stroke_rect(STATUS_PANEL, 2, 18);

    if let Some(choice) = launching {
        canvas.fill_rect(STATUS_PANEL, 18);
        let msg = match choice {
            BootChoice::Kainote => "LAUNCHING KAINOTE...",
            BootChoice::StockOs => "LAUNCHING REMARKABLE OS...",
        };
        let sz = 36.0;
        let tw = text.measure_width(msg, sz, FontStyle::Mono);
        text.draw_text(
            canvas,
            (STATUS_PANEL.x as f32 + (STATUS_PANEL.w as f32 - tw) * 0.5).round() as i32,
            (STATUS_PANEL.y + 62) as i32,
            msg,
            sz,
            255,
            FontStyle::Mono,
            Some(STATUS_PANEL),
        );
        let sub = "HOLD [LEFT + RIGHT] BUTTONS TOGETHER ANYTIME TO SWITCH BACK";
        let sw = text.measure_width(sub, 20.0, FontStyle::Mono);
        text.draw_text(
            canvas,
            (STATUS_PANEL.x as f32 + (STATUS_PANEL.w as f32 - sw) * 0.5).round() as i32,
            (STATUS_PANEL.y + 132) as i32,
            sub,
            20.0,
            215,
            FontStyle::Mono,
            Some(STATUS_PANEL),
        );
        return;
    }

    // Dithered subtle info panel reminding the user of the zero-reboot hardware switch chord
    fill_dither_light(canvas, STATUS_PANEL, 250, 224);
    canvas.stroke_rect(STATUS_PANEL, 2, 18);

    text.draw_text(
        canvas,
        (STATUS_PANEL.x + 36) as i32,
        (STATUS_PANEL.y + 44) as i32,
        "INSTANT SWITCH SHORTCUT (NO REBOOT REQUIRED)",
        22.0,
        85,
        FontStyle::Mono,
        Some(STATUS_PANEL),
    );
    text.draw_text(
        canvas,
        (STATUS_PANEL.x + 36) as i32,
        (STATUS_PANEL.y + 92) as i32,
        "Hold  [ LEFT + RIGHT ]  buttons together for 0.5s",
        30.0,
        15,
        FontStyle::Sans,
        Some(STATUS_PANEL),
    );
    text.draw_text(
        canvas,
        (STATUS_PANEL.x + 36) as i32,
        (STATUS_PANEL.y + 144) as i32,
        "Toggles seamlessly between Kainote and reMarkable OS from anywhere.",
        22.0,
        75,
        FontStyle::Mono,
        Some(STATUS_PANEL),
    );
}

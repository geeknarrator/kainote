//! Ask AI answer cards on Kindle overlay pages: a white box with a black frame, the
//! transcribed question in small type and the answer below. Cards are saved with the page and
//! drawn again with its ink.

use kainote_hal::icons::{draw_icon, Icon};
use kainote_hal::{Canvas, FontStyle, TextRenderer};
use kainote_protocol::{InlineReply, Rect, Stroke};

use super::session::{draw_strokes, intersect, TOOLBAR_H};

const SIDE: u32 = 36;
const PAD: u32 = 22;
const Q_PX: f32 = 22.0;
const Q_LINE: u32 = 30;
const A_PX: f32 = 28.0;
const A_LINE: u32 = 38;
const GAP: u32 = 18;
/// Rows at the bottom kept clear for the Kindle reader's footer.
pub const FOOTER_H: u32 = 80;
/// The close (×) button in a card's top-right corner while you write: its tap area, and the
/// width text keeps clear of it.
const CLOSE: u32 = 72;
const CLOSE_CLEAR: u32 = 46;

struct Layout {
    q_lines: Vec<String>,
    a_lines: Vec<String>,
    h: u32,
}

/// Lays out a card's text. `right` is extra room kept free on the right (for the × button).
fn layout(
    text: &TextRenderer,
    question: Option<&str>,
    answer: &str,
    width: u32,
    right: u32,
) -> Layout {
    let inner = width.saturating_sub(2 * PAD + right) as f32;
    let q_lines = question
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| text.wrap_text(&format!("Q: {q}"), Q_PX, FontStyle::Mono, inner))
        .unwrap_or_default();
    let a_lines = text.wrap_text(answer, A_PX, FontStyle::Sans, inner);
    let q_h = if q_lines.is_empty() {
        0
    } else {
        q_lines.len() as u32 * Q_LINE + 10
    };
    let h = PAD + q_h + a_lines.len().max(1) as u32 * A_LINE + PAD - 6;
    Layout {
        q_lines,
        a_lines,
        h,
    }
}

/// Height of the card for this question and answer on a `screen_w` wide screen.
pub fn card_height(
    text: &TextRenderer,
    question: Option<&str>,
    answer: &str,
    screen_w: u32,
) -> u32 {
    layout(text, question, answer, card_width(screen_w), CLOSE_CLEAR).h
}

/// The tap area of a card's close (×) button.
pub fn close_rect(card: Rect) -> Rect {
    let s = CLOSE.min(card.w).min(card.h);
    Rect::new(card.right() - s, card.y, s, s)
}

pub fn card_width(screen_w: u32) -> u32 {
    screen_w.saturating_sub(2 * SIDE)
}

/// Where a new card of height `h` goes: just below the question if it fits above the footer,
/// else just above it, else at the bottom. Moves past earlier cards it would cover.
pub fn place_card(question: Rect, h: u32, screen_w: u32, screen_h: u32, others: &[Rect]) -> Rect {
    let w = card_width(screen_w);
    let top_min = TOOLBAR_H + 12;
    let bottom_max = screen_h.saturating_sub(FOOTER_H);
    let below = question.bottom() + GAP;
    let above = question.y.saturating_sub(GAP + h);
    let mut candidates = vec![below];
    if above >= top_min {
        candidates.push(above);
    }
    candidates.push(bottom_max.saturating_sub(h));
    for &y in &candidates {
        let r = Rect::new(SIDE, y, w, h);
        if y >= top_min && r.bottom() <= bottom_max && !others.iter().any(|o| o.intersects(&r)) {
            return r;
        }
    }
    // Everything overlaps something: take the first spot that fits on screen.
    let y = candidates
        .into_iter()
        .find(|&y| y >= top_min && y + h <= bottom_max)
        .unwrap_or_else(|| bottom_max.saturating_sub(h).max(top_min));
    Rect::new(SIDE, y, w, h)
}

fn frame(canvas: &mut Canvas, r: Rect, fill: u8) {
    canvas.fill_rect(r, fill);
    canvas.stroke_rect(r, 3, 0);
}

/// Draws one answer card at its saved place, with its close (×) button when `closable`.
pub fn draw_card(canvas: &mut Canvas, text: &TextRenderer, reply: &InlineReply, closable: bool) {
    let r = canvas.clamp_rect(reply.placement);
    if r.is_empty() {
        return;
    }
    let question = reply.handwriting_summary.as_deref();
    let mut lay = layout(text, question, &reply.reply_text, r.w, CLOSE_CLEAR);
    if lay.h > r.h {
        // Saved before the × kept text clear of the corner: use the full width as then.
        lay = layout(text, question, &reply.reply_text, r.w, 0);
    }
    frame(canvas, r, 255);
    let x = (r.x + PAD) as i32;
    let mut y = (r.y + PAD) as i32;
    for line in &lay.q_lines {
        text.draw_text(canvas, x, y, line, Q_PX, 70, FontStyle::Mono, Some(r));
        y += Q_LINE as i32;
    }
    if !lay.q_lines.is_empty() {
        y += 10;
    }
    for line in &lay.a_lines {
        text.draw_text(canvas, x, y, line, A_PX, 0, FontStyle::Sans, Some(r));
        y += A_LINE as i32;
    }
    if closable {
        let c = close_rect(r);
        let icon = Rect::new(c.x + 14, c.y + 10, c.w - 24, c.h - 24);
        canvas.fill_rect(icon, 255);
        draw_icon(canvas, Icon::CloseX, icon, 0);
    }
    canvas.mark_dirty(r);
}

/// Where the status card ("Asking AI…", errors) goes.
pub fn status_rect(screen_w: u32, screen_h: u32) -> Rect {
    let h = 96;
    Rect::new(
        SIDE,
        screen_h.saturating_sub(FOOTER_H + h + 10),
        card_width(screen_w),
        h,
    )
}

/// Draws a one- or two-line message in a black box.
pub fn draw_status(canvas: &mut Canvas, text: &TextRenderer, msg: &str) {
    let r = status_rect(canvas.width, canvas.height);
    frame(canvas, r, 0);
    let inner = (r.w - 2 * PAD) as f32;
    let lines = text.wrap_text(msg, 26.0, FontStyle::SansBold, inner);
    let shown = &lines[..lines.len().min(2)];
    let total = shown.len() as i32 * 34;
    let mut y = r.y as i32 + (r.h as i32 - total) / 2;
    for line in shown {
        let x = r.x as i32 + PAD as i32;
        text.draw_text(canvas, x, y, line, 26.0, 255, FontStyle::SansBold, Some(r));
        y += 34;
    }
    canvas.mark_dirty(r);
}

/// Grows `region` to cover every card it touches (cards are drawn whole).
pub fn grow_to_cards(region: Rect, replies: &[InlineReply]) -> Rect {
    let mut out = region;
    for _ in 0..3 {
        let before = out;
        for r in replies {
            if r.placement.intersects(&out) {
                out = out.union(&r.placement);
            }
        }
        if out == before {
            break;
        }
    }
    out
}

/// Draws a page's overlay (ink, then answer cards) into `clip`. Cards touching `clip` are
/// drawn whole, so pass a region from `grow_to_cards` when only part of the screen is redrawn.
/// `closable` draws the cards' × buttons (only while writing: taps reach the reader otherwise).
pub fn draw_page_overlay(
    canvas: &mut Canvas,
    text: &TextRenderer,
    strokes: &[Stroke],
    replies: &[InlineReply],
    clip: Rect,
    closable: bool,
) {
    let ink = super::session::ink_area(canvas.width, canvas.height);
    if let Some(c) = intersect(clip, ink) {
        draw_strokes(canvas, strokes, c);
    }
    for r in replies {
        if r.placement.intersects(&clip) {
            draw_card(canvas, text, r, closable);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_go_below_then_above_the_question_and_avoid_each_other() {
        let (w, h) = (1072, 1448);
        let q = Rect::new(100, 300, 400, 80);
        let a = place_card(q, 200, w, h, &[]);
        assert_eq!(a.y, 398);
        assert_eq!(a.x, SIDE);

        let low = Rect::new(100, 1250, 400, 60);
        let b = place_card(low, 200, w, h, &[]);
        assert!(b.bottom() <= low.y);

        let c = place_card(q, 200, w, h, &[a]);
        assert!(!c.intersects(&a));
        assert!(c.bottom() <= h - FOOTER_H);
    }

    #[test]
    fn close_button_sits_in_the_top_right_corner_clear_of_the_text() {
        let card = Rect::new(36, 400, 1000, 150);
        let c = close_rect(card);
        assert_eq!((c.right(), c.y), (card.right(), card.y));
        assert!(c.w >= 64 && c.h >= 64, "big enough to hit with a finger");
        assert!(close_rect(Rect::new(0, 0, 40, 30)).w <= 30);

        let text = TextRenderer::load_system();
        let long = "word ".repeat(60);
        let narrow = layout(&text, Some("why?"), &long, 1000, CLOSE_CLEAR);
        let wide = layout(&text, Some("why?"), &long, 1000, 0);
        assert!(narrow.h >= wide.h);
        assert_eq!(card_height(&text, Some("why?"), &long, 1072), narrow.h);
    }

    #[test]
    fn grow_to_cards_covers_touched_cards_only() {
        let mk = |y| InlineReply {
            id: format!("r{y}"),
            page: 0,
            anchor_id: None,
            stroke_ids: Vec::new(),
            placement: Rect::new(36, y, 1000, 150),
            handwriting_summary: None,
            reply_text: "x".into(),
            provider: "T".into(),
            created_at: String::new(),
            thread: Vec::new(),
            highlights: Vec::new(),
        };
        let replies = vec![mk(400), mk(900)];
        let grown = grow_to_cards(Rect::new(500, 450, 20, 20), &replies);
        assert_eq!(grown, Rect::new(36, 400, 1000, 150));
    }
}

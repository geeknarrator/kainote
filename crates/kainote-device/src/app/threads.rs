//! Threads on AI replies.
//!
//! - Every AI answer card ends in a small "write a reply" box. Tapping it widens the card to
//!   almost the full screen with a large box to handwrite in; SEND has the daemon read the
//!   handwriting and answer, and the answer joins the same card as a thread.
//! - Swiping the pen across words of an AI answer highlights them (swipe again to clear);
//!   a tap on a word highlights its whole sentence.
//!
//! The card overlay here serves page comments, answers asked from the notes sheet, and the
//! Sketchpad (without replies or highlights).

use super::notes::{notes_layout, NotesView};
use super::*;
use kainote_protocol::{
    is_notes_page, normalize_highlights, notes_sheet, ReplyHighlight, ThreadReplyRequest,
};

/// Ink width of handwriting in the reply box.
const REPLY_INK_W: f32 = 3.0;

/// The handwritten reply being written under one AI reply.
pub(super) struct ReplyComposer {
    pub reply_id: String,
    /// Strokes in reply-box coordinates.
    pub strokes: Vec<Stroke>,
    pub active: Option<Stroke>,
    pub sending: bool,
    pub error: Option<String>,
    /// Size of the reply box the strokes were written in.
    pub box_w: u32,
    pub box_h: u32,
}

impl ReplyComposer {
    pub(super) fn new(reply_id: String) -> Self {
        Self {
            reply_id,
            strokes: Vec::new(),
            active: None,
            sending: false,
            error: None,
            box_w: 0,
            box_h: 0,
        }
    }
}

/// Where one word of an AI answer was drawn in the open overlay.
#[derive(Debug, Clone)]
pub(super) struct WordBox {
    pub reply_id: String,
    pub turn: Option<usize>,
    pub word: usize,
    pub rect: Rect,
}

/// Geometry of the open overlay, kept for pen hit-testing.
#[derive(Debug, Clone, Default)]
pub(super) struct OverlayGeom {
    pub words: Vec<WordBox>,
    pub compose_box: Option<Rect>,
}

/// A pen swipe across AI text, being drawn.
pub(super) struct HighlightSwipe {
    pub points: Vec<(f32, f32)>,
}

/// What a reply card shows.
pub(super) struct OverlaySpec<'a> {
    pub view: &'a CommentView,
    /// The replies of the page or notes sheet the overlay belongs to.
    pub replies: &'a [InlineReply],
    /// Page strokes, to place a single card next to the note it answers.
    pub page_strokes: &'a [Stroke],
    /// "C" for page comments, "A" for answers on the notes sheet.
    pub tag: &'a str,
    /// "P03" or "NOTES 1".
    pub place: String,
    pub loading: Option<String>,
    /// Replies and highlights are offered (the Reader; not the Sketchpad).
    pub interactive: bool,
    pub composer: Option<&'a ReplyComposer>,
    /// Reply with a follow-up in flight.
    pub thread_pending: Option<&'a str>,
    /// How many of the newest messages are scrolled away in a single card.
    pub scroll: usize,
    /// Leftmost x the wide reply card may use.
    pub left_limit: u32,
}

pub(super) struct OverlayOut {
    pub rect: Rect,
    pub buttons: Vec<(Rect, UiAction)>,
    pub geom: OverlayGeom,
}

struct Metrics {
    body_px: f32,
    line_h: u32,
    mono_px: f32,
    mono_h: u32,
    gap: u32,
}

fn metrics(compact: bool, crowded: bool) -> Metrics {
    if crowded {
        Metrics {
            body_px: 18.0,
            line_h: 24,
            mono_px: 16.0,
            mono_h: 22,
            gap: 12,
        }
    } else if compact {
        Metrics {
            body_px: 19.0,
            line_h: 26,
            mono_px: 16.0,
            mono_h: 22,
            gap: 14,
        }
    } else {
        Metrics {
            body_px: 21.0,
            line_h: 28,
            mono_px: 17.5,
            mono_h: 24,
            gap: 16,
        }
    }
}

/// One wrapped line of an answer: `(word index, x offset, width)` per word.
type WordLine = Vec<(usize, f32, f32)>;

/// Wraps `s` into lines no wider than `max_w`, keeping each word's index and position.
pub(super) fn layout_words(
    text: &TextRenderer,
    s: &str,
    px: f32,
    style: FontStyle,
    max_w: f32,
) -> Vec<WordLine> {
    let space = text.measure_width(" ", px, style).max(px * 0.25);
    let mut lines: Vec<WordLine> = Vec::new();
    let mut cur: WordLine = Vec::new();
    let mut x = 0f32;
    for (i, word) in s.split_whitespace().enumerate() {
        let w = text.measure_width(word, px, style);
        if !cur.is_empty() && x + space + w > max_w {
            lines.push(std::mem::take(&mut cur));
            x = 0.0;
        }
        if !cur.is_empty() {
            x += space;
        }
        cur.push((i, x, w));
        x += w;
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Word flags for one answer: `true` where the word is highlighted.
pub(super) fn highlight_mask(reply: &InlineReply, turn: Option<usize>, words: usize) -> Vec<bool> {
    let mut m = vec![false; words];
    for h in reply.highlights.iter().filter(|h| h.turn == turn) {
        for f in m.iter_mut().take(h.end_word.min(words)).skip(h.start_word) {
            *f = true;
        }
    }
    m
}

/// Toggles `words` of one answer: when all are highlighted they are cleared, otherwise all
/// become highlighted.
pub(super) fn toggle_highlight(reply: &mut InlineReply, turn: Option<usize>, words: &[usize]) {
    let Some(text) = reply.answer_text(turn) else {
        return;
    };
    let n = text.split_whitespace().count();
    let mut mask = highlight_mask(reply, turn, n);
    let valid: Vec<usize> = words.iter().copied().filter(|w| *w < n).collect();
    if valid.is_empty() {
        return;
    }
    let all_on = valid.iter().all(|w| mask[*w]);
    for w in valid {
        mask[w] = !all_on;
    }
    let mut runs: Vec<ReplyHighlight> = reply
        .highlights
        .iter()
        .copied()
        .filter(|h| h.turn != turn)
        .collect();
    let mut i = 0;
    while i < n {
        if mask[i] {
            let start = i;
            while i < n && mask[i] {
                i += 1;
            }
            runs.push(ReplyHighlight {
                turn,
                start_word: start,
                end_word: i,
            });
        } else {
            i += 1;
        }
    }
    reply.highlights = normalize_highlights(&runs);
}

/// Word indices of the sentence containing `word` (sentences end in `.`, `!` or `?`).
pub(super) fn sentence_of(text: &str, word: usize) -> Vec<usize> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if word >= words.len() {
        return Vec::new();
    }
    let ends = |w: &str| {
        let w = w.trim_end_matches(['"', '\'', ')', ']', '\u{201d}']);
        w.ends_with('.') || w.ends_with('!') || w.ends_with('?')
    };
    let mut start = word;
    while start > 0 && !ends(words[start - 1]) {
        start -= 1;
    }
    let mut end = word;
    while end + 1 < words.len() && !ends(words[end]) {
        end += 1;
    }
    (start..=end).collect()
}

/// Words a swipe passed over: the swipe's points, joined, crossing the word's box.
pub(super) fn words_under_swipe(words: &[WordBox], pts: &[(f32, f32)]) -> Vec<WordBox> {
    let mut samples: Vec<(f32, f32)> = Vec::with_capacity(pts.len() * 2);
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let d = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let n = (d / 4.0).ceil().max(1.0) as usize;
        for k in 0..n {
            let t = k as f32 / n as f32;
            samples.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
        }
    }
    if let Some(last) = pts.last() {
        samples.push(*last);
    }
    words
        .iter()
        .filter(|wb| {
            let r = wb.rect;
            samples.iter().any(|(x, y)| {
                *x >= r.x as f32
                    && *x <= r.right() as f32
                    && *y >= r.y as f32 - 4.0
                    && *y <= r.bottom() as f32 + 4.0
            })
        })
        .cloned()
        .collect()
}

/// A block of a card, measured before drawing.
enum Piece {
    /// The user's words (question or reply), in mono.
    User(Vec<String>),
    /// An AI answer.
    Answer {
        turn: Option<usize>,
        lines: Vec<WordLine>,
        provider: Option<String>,
    },
    Rule,
    /// A full-width button row.
    Button(String, UiAction),
}

fn piece_h(p: &Piece, m: &Metrics) -> u32 {
    match p {
        Piece::User(lines) => lines.len() as u32 * m.mono_h + 10,
        Piece::Answer {
            lines, provider, ..
        } => {
            lines.len().max(1) as u32 * m.line_h + 6 + if provider.is_some() { m.mono_h } else { 0 }
        }
        Piece::Rule => 14,
        Piece::Button(..) => 46,
    }
}

/// The messages of a reply: the first question and answer, then one group per follow-up.
fn message_groups(
    text: &TextRenderer,
    rep: &InlineReply,
    m: &Metrics,
    inner_w: f32,
) -> Vec<Vec<Piece>> {
    let mut groups = Vec::with_capacity(rep.thread.len() + 1);
    let mut first = Vec::new();
    if let Some(q) = rep
        .handwriting_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        first.push(Piece::User(text.wrap_text(
            &format!("Q: {q}"),
            m.mono_px,
            FontStyle::Mono,
            inner_w,
        )));
    }
    first.push(Piece::Answer {
        turn: None,
        lines: layout_words(text, &rep.reply_text, m.body_px, FontStyle::Sans, inner_w),
        provider: None,
    });
    groups.push(first);
    for (i, t) in rep.thread.iter().enumerate() {
        let you = t
            .user_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(handwritten reply)");
        groups.push(vec![
            Piece::Rule,
            Piece::User(text.wrap_text(
                &format!("YOU: {you}"),
                m.mono_px,
                FontStyle::Mono,
                inner_w,
            )),
            Piece::Answer {
                turn: Some(i),
                lines: layout_words(text, &t.reply_text, m.body_px, FontStyle::Sans, inner_w),
                provider: Some(t.provider.clone()),
            },
        ]);
    }
    groups
}

const CARD_HEAD_H: u32 = 44;
const CARD_FOOT_PAD: u32 = 14;
const REPLY_STUB_H: u32 = 54;

/// Draws the AI reply cards (single, all, or the wide reply card with its writing box).
pub(super) fn draw_reply_overlay(
    canvas: &mut Canvas,
    text: &TextRenderer,
    lay: UiLayout,
    spec: &OverlaySpec,
) -> OverlayOut {
    let mut buttons: Vec<(Rect, UiAction)> = Vec::new();
    let mut geom = OverlayGeom::default();
    let max_r = lay.comments_overlay_rect;
    let header_h = 64u32;

    let single_id = match spec.view {
        CommentView::Single(id) => spec.replies.iter().any(|r| &r.id == id).then_some(id),
        _ => None,
    };
    let visible: Vec<(usize, &InlineReply)> = match single_id {
        Some(id) => spec
            .replies
            .iter()
            .enumerate()
            .filter(|(_, r)| &r.id == id)
            .collect(),
        None => spec.replies.iter().enumerate().collect(),
    };
    let is_single = single_id.is_some();
    let composing = spec
        .composer
        .filter(|c| spec.interactive && single_id.is_some_and(|id| *id == c.reply_id));

    // The reply card grows to nearly the full width while the user writes a reply.
    let r_x = if composing.is_some() {
        spec.left_limit + 12
    } else {
        max_r.x
    };
    let r_w = if composing.is_some() {
        lay.w.saturating_sub(r_x + 16)
    } else {
        max_r.w
    };
    let card_x = r_x + 18;
    let card_w = r_w.saturating_sub(36);
    let inner_w = card_w.saturating_sub(32) as f32;
    let m = metrics(lay.compact, !is_single && visible.len() > 3);

    let compose_h = if composing.is_some() {
        let box_h = if lay.compact { 330 } else { 470 };
        52 + box_h + 16
    } else {
        0
    };

    // Measure cards.
    struct Card<'a> {
        num: usize,
        rep: &'a InlineReply,
        pieces: Vec<Piece>,
        h: u32,
    }
    let avail_single = max_r
        .h
        .saturating_sub(header_h + 20 + 22 + compose_h + CARD_HEAD_H + CARD_FOOT_PAD);
    let mut cards: Vec<Card> = Vec::with_capacity(visible.len());
    for (idx, rep) in &visible {
        let groups = message_groups(text, rep, &m, inner_w);
        let mut pieces: Vec<Piece> = Vec::new();
        if is_single {
            // Newest messages first: show as many as fit, ending `scroll` messages from the end.
            let end = groups.len().saturating_sub(spec.scroll).max(1);
            let reserve = 46 * 2
                + if spec.interactive {
                    REPLY_STUB_H + 12
                } else {
                    0
                };
            let mut start = end;
            let mut used = 0u32;
            while start > 0 {
                let h: u32 = groups[start - 1].iter().map(|p| piece_h(p, &m)).sum();
                if start < end && used + h + reserve > avail_single {
                    break;
                }
                used += h;
                start -= 1;
            }
            if start > 0 {
                pieces.push(Piece::Button(
                    format!("^ {start} EARLIER"),
                    UiAction::ThreadEarlier,
                ));
            }
            for g in groups.into_iter().take(end).skip(start) {
                pieces.extend(g);
            }
            if end < rep.thread.len() + 1 {
                pieces.push(Piece::Button(
                    format!("v {} LATER", rep.thread.len() + 1 - end),
                    UiAction::ThreadLater,
                ));
            }
        } else {
            let n = rep.thread.len();
            pieces.extend(groups.into_iter().next().unwrap_or_default());
            if n > 0 {
                pieces.push(Piece::Button(
                    format!("THREAD: {n} REPL{} >", if n == 1 { "Y" } else { "IES" }),
                    UiAction::OpenReplyById(rep.id.clone()),
                ));
            }
        }
        let stub = if spec.interactive && composing.is_none() {
            REPLY_STUB_H + 10
        } else {
            0
        };
        let h =
            CARD_HEAD_H + pieces.iter().map(|p| piece_h(p, &m)).sum::<u32>() + stub + CARD_FOOT_PAD;
        cards.push(Card {
            num: idx + 1,
            rep,
            pieces,
            h,
        });
    }

    let show_loading = spec.loading.is_some() && !is_single;
    let hint_lines = if cards.is_empty() && !show_loading {
        text.wrap_text(
            "Write a question anywhere on this page and tap [ASK AI] in the top bar (or Lasso-circle any specific note -> ASK AI). Unasked personal notes are left untouched.",
            21.0,
            FontStyle::Sans,
            inner_w,
        )
    } else {
        Vec::new()
    };

    let mut content_h = header_h + 20;
    if show_loading {
        content_h += 66 + 16;
    }
    if !hint_lines.is_empty() {
        content_h += hint_lines.len() as u32 * 30 + 18;
    } else {
        for (i, c) in cards.iter().enumerate() {
            content_h += c.h;
            if i + 1 < cards.len() {
                content_h += m.gap;
            }
        }
        content_h += 22 + compose_h;
    }
    let actual_h = if composing.is_some() {
        max_r.h
    } else {
        content_h.clamp(190, max_r.h)
    };

    let overlay_y = if is_single && composing.is_none() {
        let rep = cards[0].rep;
        let anchor_y = if is_notes_page(rep.page) {
            max_r.y
        } else {
            compute_strokes_bounds(
                spec.page_strokes,
                &rep.stroke_ids,
                canvas.width,
                canvas.height,
            )
            .map(|b| b.y)
            .unwrap_or(rep.placement.y)
        };
        let max_y = lay.h.saturating_sub(actual_h + 24);
        anchor_y
            .saturating_sub(32)
            .clamp(max_r.y, max_y.max(max_r.y))
    } else {
        max_r.y
    };
    let r = Rect::new(r_x, overlay_y, r_w, actual_h);

    canvas.fill_rect(Rect::new(r.x + 8, r.y + 8, r.w, r.h), 40);
    canvas.fill_rect(r, 255);
    canvas.stroke_rect(r, 3, 18);
    fill_dither_light(
        canvas,
        Rect::new(r.x + 3, r.y + 3, r.w - 6, header_h - 3),
        246,
        200,
    );
    canvas.draw_hline(r.x, r.y + header_h, r.w, 2, 18);

    let title = if let Some(c) = cards.first().filter(|_| is_single) {
        let n = c.rep.thread.len();
        if n > 0 {
            format!(
                "{}{} // {} // THREAD {}",
                spec.tag,
                c.num,
                spec.place,
                n + 1
            )
        } else {
            format!(
                "{} {}{} // {}",
                if spec.tag == "A" { "ANSWER" } else { "COMMENT" },
                spec.tag,
                c.num,
                spec.place
            )
        }
    } else {
        format!(
            "{} // {} [{:02}]",
            if spec.tag == "A" {
                "ANSWERS"
            } else {
                "COMMENTS"
            },
            spec.place,
            spec.replies.len()
        )
    };
    let title_w = r.w.saturating_sub(if is_single && spec.replies.len() > 1 {
        280
    } else {
        170
    });
    let title_fit = text.fit_text(&title, 21.0, FontStyle::Mono, title_w as f32);
    text.draw_text(
        canvas,
        (r.x + 20) as i32,
        (r.y + 21) as i32,
        &title_fit,
        21.0,
        15,
        FontStyle::Mono,
        Some(r),
    );

    if is_single && spec.replies.len() > 1 && composing.is_none() {
        let ab = Rect::new(r.right() - 224, r.y + 12, 92, 40);
        canvas.fill_rect(ab, 255);
        canvas.stroke_rect(ab, 2, 18);
        let lbl = format!("ALL {}", spec.replies.len());
        draw_centered(canvas, text, ab, &lbl, 17.5, 18);
        buttons.push((ab, UiAction::ToggleCommentsAll));
    }

    let close_btn = Rect::new(r.right() - 122, r.y + 12, 108, 40);
    canvas.fill_rect(close_btn, 18);
    draw_centered(canvas, text, close_btn, "CLOSE x", 18.0, 255);
    buttons.push((
        close_btn,
        if composing.is_some() {
            UiAction::CancelReply
        } else {
            UiAction::CloseComments
        },
    ));

    let mut y = r.y + header_h + 18;
    let bot_limit = r.bottom().saturating_sub(14 + compose_h);

    if show_loading {
        let load_r = Rect::new(card_x, y, card_w, 66);
        canvas.fill_rect(load_r, 242);
        canvas.stroke_rect(load_r, 2, 18);
        canvas.fill_rect(Rect::new(load_r.x, load_r.y, 8, load_r.h), 18);
        let msg = format!(
            "{}  {}",
            spec.tag,
            spec.loading
                .as_deref()
                .unwrap_or("ANALYZING HANDWRITING...")
        );
        text.draw_text(
            canvas,
            (load_r.x + 20) as i32,
            (load_r.y + 22) as i32,
            &msg,
            19.0,
            18,
            FontStyle::Mono,
            Some(load_r),
        );
        y = load_r.bottom() + 16;
    }

    if !hint_lines.is_empty() {
        for line in hint_lines {
            text.draw_text(
                canvas,
                (card_x + 8) as i32,
                y as i32,
                &line,
                21.0,
                75,
                FontStyle::Sans,
                Some(r),
            );
            y += 30;
        }
        return OverlayOut {
            rect: r,
            buttons,
            geom,
        };
    }

    for card in cards {
        if y + 72 >= bot_limit {
            break;
        }
        let card_h = card.h.min(bot_limit.saturating_sub(y));
        let cr = Rect::new(card_x, y, card_w, card_h);
        canvas.fill_rect(cr, 248);
        canvas.stroke_rect(cr, 2, 24);
        canvas.fill_rect(Rect::new(cr.x, cr.y, 6, cr.h), 18);

        let badge_w = (text.measure_width(&card.rep.provider, 15.0, FontStyle::Mono) as u32 + 20)
            .max(76)
            .min(cr.w.saturating_sub(80));
        let badge_r = Rect::new(cr.x + 16, cr.y + 10, badge_w, 24);
        canvas.fill_rect(badge_r, 18);
        text.draw_text(
            canvas,
            (badge_r.x + 10) as i32,
            (badge_r.y + 5) as i32,
            &card.rep.provider,
            15.0,
            255,
            FontStyle::Mono,
            Some(badge_r),
        );
        let idx_tag = format!("{}{}", spec.tag, card.num);
        text.draw_text(
            canvas,
            (cr.right() - 48) as i32,
            (cr.y + 13) as i32,
            &idx_tag,
            15.0,
            100,
            FontStyle::Mono,
            Some(cr),
        );
        if !is_single {
            // The card header opens the card on its own (where its thread lives).
            buttons.push((
                Rect::new(cr.x + 8, cr.y, cr.w.saturating_sub(16), 40),
                UiAction::OpenReplyById(card.rep.id.clone()),
            ));
        }

        let stub_h = if spec.interactive && composing.is_none() {
            REPLY_STUB_H + 10
        } else {
            0
        };
        let text_bottom = cr.bottom().saturating_sub(stub_h + 6);
        let mut ty = cr.y + CARD_HEAD_H;
        let tx = cr.x + 16;
        for piece in &card.pieces {
            match piece {
                Piece::User(lines) => {
                    for line in lines {
                        if ty + m.mono_h > text_bottom {
                            break;
                        }
                        text.draw_text(
                            canvas,
                            tx as i32,
                            ty as i32,
                            line,
                            m.mono_px,
                            60,
                            FontStyle::Mono,
                            Some(cr),
                        );
                        ty += m.mono_h;
                    }
                    ty += 10;
                }
                Piece::Answer {
                    turn,
                    lines,
                    provider,
                } => {
                    if let Some(p) = provider {
                        if ty + m.mono_h <= text_bottom {
                            text.draw_text(
                                canvas,
                                tx as i32,
                                ty as i32,
                                &format!("{p}:"),
                                m.mono_px,
                                100,
                                FontStyle::Mono,
                                Some(cr),
                            );
                        }
                        ty += m.mono_h;
                    }
                    let answer = card.rep.answer_text(*turn).unwrap_or("");
                    let words: Vec<&str> = answer.split_whitespace().collect();
                    let mask = highlight_mask(card.rep, *turn, words.len());
                    for line in lines {
                        if ty + m.line_h > text_bottom + 4 {
                            break;
                        }
                        // Highlight bands first, joined across the spaces between marked words.
                        for (k, (wi, wx, ww)) in line.iter().enumerate() {
                            if !mask.get(*wi).copied().unwrap_or(false) {
                                continue;
                            }
                            let next_marked = line
                                .get(k + 1)
                                .is_some_and(|(nw, _, _)| mask.get(*nw).copied().unwrap_or(false));
                            let x0 = tx as f32 + wx - 3.0;
                            let x1 = if next_marked {
                                tx as f32 + line[k + 1].1
                            } else {
                                tx as f32 + wx + ww + 3.0
                            };
                            let band = Rect::new(
                                x0.max(cr.x as f32 + 8.0) as u32,
                                ty.saturating_sub(3),
                                (x1 - x0).max(1.0) as u32,
                                m.line_h - 1,
                            );
                            canvas.fill_rect(clamp_rect_to(band, cr), 196);
                        }
                        for (wi, wx, ww) in line {
                            let word = words.get(*wi).copied().unwrap_or("");
                            let wxp = tx + *wx as u32;
                            text.draw_text(
                                canvas,
                                wxp as i32,
                                ty as i32,
                                word,
                                m.body_px,
                                12,
                                FontStyle::Sans,
                                Some(cr),
                            );
                            if spec.interactive {
                                geom.words.push(WordBox {
                                    reply_id: card.rep.id.clone(),
                                    turn: *turn,
                                    word: *wi,
                                    rect: Rect::new(
                                        wxp,
                                        ty.saturating_sub(2),
                                        (*ww as u32).max(6),
                                        m.line_h,
                                    ),
                                });
                            }
                        }
                        ty += m.line_h;
                    }
                    ty += 6;
                }
                Piece::Rule => {
                    if ty + 14 <= text_bottom {
                        canvas.draw_hline(tx, ty + 5, cr.w.saturating_sub(32), 1, 170);
                    }
                    ty += 14;
                }
                Piece::Button(label, action) => {
                    if ty + 40 <= text_bottom + 4 {
                        let br = Rect::new(tx, ty + 2, cr.w.saturating_sub(32), 38);
                        canvas.fill_rect(br, 255);
                        canvas.stroke_rect(br, 2, 60);
                        draw_centered(canvas, text, br, label, 16.5, 30);
                        buttons.push((br, action.clone()));
                    }
                    ty += 46;
                }
            }
        }

        if stub_h > 0 {
            let stub = Rect::new(
                tx,
                cr.bottom().saturating_sub(REPLY_STUB_H + 12),
                cr.w.saturating_sub(32),
                REPLY_STUB_H,
            );
            if spec.thread_pending == Some(card.rep.id.as_str()) {
                canvas.fill_rect(stub, 236);
                canvas.stroke_rect(stub, 2, 60);
                draw_centered(
                    canvas,
                    text,
                    stub,
                    &format!("{} IS ANSWERING YOUR REPLY...", card.rep.provider),
                    17.0,
                    30,
                );
            } else {
                canvas.fill_rect(stub, 255);
                draw_dashed_rect(canvas, stub, 90);
                text.draw_text(
                    canvas,
                    (stub.x + 16) as i32,
                    (stub.y + (REPLY_STUB_H - 20) / 2) as i32,
                    "Write a reply...",
                    19.0,
                    110,
                    FontStyle::Sans,
                    Some(stub),
                );
                let tag = "REPLY >";
                let tw = text.measure_width(tag, 16.0, FontStyle::Mono);
                text.draw_text(
                    canvas,
                    (stub.right() as f32 - tw - 16.0) as i32,
                    (stub.y + (REPLY_STUB_H - 18) / 2) as i32,
                    tag,
                    16.0,
                    40,
                    FontStyle::Mono,
                    Some(stub),
                );
                buttons.push((stub, UiAction::StartReply(card.rep.id.clone())));
            }
        }
        y = cr.bottom() + m.gap;
    }

    if let Some(c) = composing {
        // The writing box takes whatever room the thread above leaves free.
        let thread_bottom = y.max(r.y + header_h + 18);
        let base_box = compose_h - 52 - 16;
        let free = r
            .bottom()
            .saturating_sub(14 + 52 + 16)
            .saturating_sub(thread_bottom);
        let box_h = free.max(base_box);
        let compose_h = box_h + 52 + 16;
        let head = Rect::new(card_x, r.bottom() - compose_h, card_w, 46);
        let box_r = Rect::new(card_x, head.bottom() + 6, card_w, box_h);
        let label = if c.sending {
            "SENDING YOUR REPLY..."
        } else if let Some(e) = &c.error {
            e.as_str()
        } else {
            "YOUR REPLY  // WRITE BELOW"
        };
        let btn_w = if lay.compact { 104 } else { 118 };
        let gap = 10u32;
        let send_r = Rect::new(head.right() - btn_w, head.y + 3, btn_w, 40);
        let clear_r = Rect::new(send_r.x - gap - btn_w, head.y + 3, btn_w, 40);
        let label_w = clear_r.x.saturating_sub(head.x + 12) as f32;
        let fit = text.fit_text(label, 18.0, FontStyle::Mono, label_w);
        text.draw_text(
            canvas,
            head.x as i32,
            (head.y + 13) as i32,
            &fit,
            18.0,
            if c.error.is_some() { 18 } else { 60 },
            FontStyle::Mono,
            Some(head),
        );
        canvas.fill_rect(clear_r, 255);
        canvas.stroke_rect(clear_r, 2, 18);
        draw_centered(canvas, text, clear_r, "CLEAR", 17.0, 18);
        canvas.fill_rect(send_r, if c.sending { 120 } else { 18 });
        draw_centered(
            canvas,
            text,
            send_r,
            if c.sending { "..." } else { "SEND" },
            17.0,
            255,
        );
        if !c.sending {
            buttons.push((clear_r, UiAction::ClearReply));
            buttons.push((send_r, UiAction::SendReply));
        }

        canvas.fill_rect(box_r, 255);
        canvas.stroke_rect(box_r, 3, 18);
        // Faint writing lines.
        let step = if lay.compact { 52 } else { 62 };
        let mut ly = box_r.y + step;
        while ly + 8 < box_r.bottom() {
            canvas.draw_hline(box_r.x + 16, ly, box_r.w.saturating_sub(32), 1, 222);
            ly += step;
        }
        let inner = Rect::new(box_r.x + 3, box_r.y + 3, box_r.w - 6, box_r.h - 6);
        for s in &c.strokes {
            replay_stroke_zoomed(
                canvas,
                s,
                1.0,
                -(box_r.x as f32),
                -(box_r.y as f32),
                Some(inner),
            );
        }
        if c.strokes.is_empty() && !c.sending {
            text.draw_text(
                canvas,
                (box_r.x + 20) as i32,
                (box_r.y + 18) as i32,
                "Write your reply here with the pen, then tap SEND.",
                18.0,
                170,
                FontStyle::Sans,
                Some(box_r),
            );
        }
        geom.compose_box = Some(inner);
    }

    OverlayOut {
        rect: r,
        buttons,
        geom,
    }
}

fn draw_centered(canvas: &mut Canvas, text: &TextRenderer, r: Rect, s: &str, px: f32, fg: u8) {
    let fit = text.fit_text(s, px, FontStyle::Mono, r.w.saturating_sub(12) as f32);
    let tw = text.measure_width(&fit, px, FontStyle::Mono);
    text.draw_text(
        canvas,
        (r.x as f32 + (r.w as f32 - tw) * 0.5).round() as i32,
        (r.y + r.h.saturating_sub(px as u32) / 2) as i32,
        &fit,
        px,
        fg,
        FontStyle::Mono,
        Some(r),
    );
}

/// Replies the overlay shows: for a single card, the replies of the same page or notes
/// sheet; for "all", the current page's.
pub(super) fn overlay_replies(r: &ReaderState) -> Vec<InlineReply> {
    let page = match &r.comment_view {
        CommentView::Single(id) => r
            .replies
            .iter()
            .find(|rep| &rep.id == id)
            .map_or(r.page_idx, |rep| rep.page),
        _ => r.page_idx,
    };
    r.replies
        .iter()
        .filter(|rep| rep.page == page)
        .cloned()
        .collect()
}

impl App {
    /// Draws the reply overlay over the reader and registers its buttons.
    pub(super) fn render_reader_reply_overlay(&mut self, page_strokes: &[Stroke], loading: bool) {
        let lay = self.layout;
        let Screen::Reader(r) = &self.screen else {
            return;
        };
        let replies = overlay_replies(r);
        let on_notes = replies.first().is_some_and(|rep| rep.is_notes())
            && matches!(r.comment_view, CommentView::Single(_));
        let place = if on_notes {
            format!("NOTES {}", notes_sheet(replies[0].page) + 1)
        } else {
            format!("P{:02}", r.page_idx + 1)
        };
        let view = r.comment_view.clone();
        let spec = OverlaySpec {
            view: &view,
            replies: &replies,
            page_strokes,
            tag: if on_notes { "A" } else { "C" },
            place,
            loading: loading.then(|| "ANALYZING HANDWRITING...".to_string()),
            interactive: true,
            composer: r.composer.as_ref(),
            thread_pending: r.thread_rx.as_ref().map(|(id, _)| id.as_str()),
            scroll: r.thread_scroll,
            left_limit: if r.rail_open { lay.rail_w } else { 0 },
        };
        let out = draw_reply_overlay(&mut self.canvas, &self.text, lay, &spec);
        if let Screen::Reader(r) = &mut self.screen {
            r.comments_overlay_rect = Some(out.rect);
            if let (Some(c), Some(b)) = (r.composer.as_mut(), out.geom.compose_box) {
                c.box_w = b.w;
                c.box_h = b.h;
            }
            r.overlay_geom = out.geom;
        }
        for (rect, action) in out.buttons {
            self.buttons.push(UiButton { rect, action });
        }
    }

    /// Pen and touch input for the reply overlay and the notes sheet, before the reader's
    /// own handling. Returns `Some(dirty)` when the event was used here.
    pub(super) fn handle_reader_extras(
        &mut self,
        ev: InputEvent,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Option<Rect>> {
        if !matches!(self.screen, Screen::Reader(_)) {
            return Ok(None);
        }
        match ev {
            InputEvent::PenDown { x, y, pressure } => {
                if self.hit_button(x as u32, y as u32).is_some() {
                    return Ok(None);
                }
                let lay = self.layout;
                let Screen::Reader(r) = &mut self.screen else {
                    return Ok(None);
                };
                if r.comment_view != CommentView::Closed {
                    let overlay = r.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                    if let Some(c) = r.composer.as_mut() {
                        if let Some(b) = r.overlay_geom.compose_box {
                            if b.contains(x as u32, y as u32) && !c.sending {
                                r.last_pen_activity = Some(Instant::now());
                                if r.mode == ActiveMode::Tool(ToolKind::Eraser) {
                                    if erase_composer_at(c, x - b.x as f32, y - b.y as f32) {
                                        self.pending_refresh =
                                            Some(RefreshScope::Full(RefreshMode::FastUi));
                                    }
                                    return Ok(Some(Rect::new(0, 0, 0, 0)));
                                }
                                let p = StrokePoint {
                                    x: x - b.x as f32,
                                    y: y - b.y as f32,
                                    pressure,
                                };
                                c.active = Some(Stroke {
                                    id: Uuid::new_v4().to_string()[..8].to_string(),
                                    page: 0,
                                    tool: ToolKind::Pen,
                                    width: REPLY_INK_W,
                                    points: vec![p],
                                    timestamp_ms: now_ms(),
                                    author_is_ai: false,
                                });
                                let sp = StrokePoint { x, y, pressure };
                                let d = draw_stroke_segment(
                                    &mut self.canvas,
                                    ToolKind::Pen,
                                    REPLY_INK_W,
                                    sp,
                                    sp,
                                    Some(b),
                                );
                                return Ok(Some(d));
                            }
                        }
                        // While a reply is being written, the pen elsewhere does nothing (a
                        // stray tap must not throw the writing away).
                        if !overlay.contains(x as u32, y as u32) {
                            return Ok(Some(Rect::new(0, 0, 0, 0)));
                        }
                    }
                    if overlay.contains(x as u32, y as u32) {
                        r.highlight_swipe = Some(HighlightSwipe {
                            points: vec![(x, y)],
                        });
                        return Ok(Some(Rect::new(0, 0, 0, 0)));
                    }
                    return Ok(None);
                }
                self.notes_pen_down(x, y, pressure, backend)
            }
            InputEvent::PenMove { x, y, pressure } => {
                let Screen::Reader(r) = &mut self.screen else {
                    return Ok(None);
                };
                if let Some(c) = r.composer.as_mut() {
                    if let (Some(stroke), Some(b)) = (c.active.as_mut(), r.overlay_geom.compose_box)
                    {
                        r.last_pen_activity = Some(Instant::now());
                        let lx = (x - b.x as f32).clamp(0.0, b.w as f32 - 1.0);
                        let ly = (y - b.y as f32).clamp(0.0, b.h as f32 - 1.0);
                        let prev = *stroke.points.last().unwrap();
                        let (dx, dy) = (lx - prev.x, ly - prev.y);
                        if dx * dx + dy * dy < 2.25 {
                            return Ok(Some(Rect::new(0, 0, 0, 0)));
                        }
                        let p0 = StrokePoint {
                            x: prev.x + b.x as f32,
                            y: prev.y + b.y as f32,
                            pressure: prev.pressure,
                        };
                        let p1 = StrokePoint {
                            x: lx + b.x as f32,
                            y: ly + b.y as f32,
                            pressure,
                        };
                        let d = draw_stroke_segment(
                            &mut self.canvas,
                            ToolKind::Pen,
                            REPLY_INK_W,
                            p0,
                            p1,
                            Some(b),
                        );
                        stroke.points.push(StrokePoint {
                            x: lx,
                            y: ly,
                            pressure,
                        });
                        return Ok(Some(d));
                    }
                }
                if let Some(sw) = r.highlight_swipe.as_mut() {
                    let prev = *sw.points.last().unwrap();
                    let (dx, dy) = (x - prev.0, y - prev.1);
                    if dx * dx + dy * dy < 9.0 {
                        return Ok(Some(Rect::new(0, 0, 0, 0)));
                    }
                    sw.points.push((x, y));
                    let clip = r.comments_overlay_rect;
                    // A thin near-black trail while swiping; the real highlight is drawn in
                    // grays once the pen lifts.
                    let d = self
                        .canvas
                        .draw_pen_segment(prev.0, prev.1, x, y, 2.0, 10, clip);
                    return Ok(Some(d));
                }
                self.notes_pen_move(x, y, pressure, backend)
            }
            InputEvent::PenUp => {
                let Screen::Reader(r) = &mut self.screen else {
                    return Ok(None);
                };
                if let Some(c) = r.composer.as_mut() {
                    if let Some(s) = c.active.take() {
                        c.strokes.push(s);
                        c.error = None;
                        return Ok(Some(Rect::new(0, 0, 0, 0)));
                    }
                }
                if let Some(sw) = r.highlight_swipe.take() {
                    self.finish_highlight_swipe(sw.points);
                    return Ok(Some(Rect::new(0, 0, 0, 0)));
                }
                self.notes_pen_up()
            }
            InputEvent::PenCancel => {
                let Screen::Reader(r) = &mut self.screen else {
                    return Ok(None);
                };
                let mut used = false;
                if let Some(c) = r.composer.as_mut() {
                    used |= c.active.take().is_some();
                }
                used |= r.highlight_swipe.take().is_some();
                used |= r.notes.active.take().is_some();
                if used {
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                    return Ok(Some(Rect::new(0, 0, 0, 0)));
                }
                Ok(None)
            }
            InputEvent::TouchTap { x, y } => {
                if self.hit_button(x, y).is_some() {
                    return Ok(None);
                }
                let lay = self.layout;
                let Screen::Reader(r) = &mut self.screen else {
                    return Ok(None);
                };
                if r.comment_view != CommentView::Closed {
                    let overlay = r.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                    if r.composer.is_some() {
                        // Taps never close a card with a reply being written.
                        return Ok(Some(Rect::new(0, 0, 0, 0)));
                    }
                    if overlay.contains(x, y) {
                        self.finish_highlight_swipe(vec![(x as f32, y as f32)]);
                        return Ok(Some(Rect::new(0, 0, 0, 0)));
                    }
                    return Ok(None);
                }
                if r.notes.view == NotesView::Open && notes_layout(lay).panel.contains(x, y) {
                    return Ok(Some(Rect::new(0, 0, 0, 0)));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Applies a finished swipe (or a single tap) over AI text: a swipe toggles the words it
    /// crossed, a tap toggles the sentence under it.
    fn finish_highlight_swipe(&mut self, points: Vec<(f32, f32)>) {
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        let span = points
            .iter()
            .map(|p| ((p.0 - points[0].0).powi(2) + (p.1 - points[0].1).powi(2)).sqrt())
            .fold(0f32, f32::max);
        let hits = words_under_swipe(&r.overlay_geom.words, &points);
        if hits.is_empty() {
            if span > 6.0 {
                // The trail is drawn on the card; redraw to clear it.
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            return;
        }
        let is_tap = span < 14.0;
        let mut changed: Vec<String> = Vec::new();
        let mut keys: Vec<(String, Option<usize>)> = Vec::new();
        for h in &hits {
            let k = (h.reply_id.clone(), h.turn);
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        for (rid, turn) in keys {
            let Some(rep) = r.replies.iter_mut().find(|rep| rep.id == rid) else {
                continue;
            };
            let words: Vec<usize> = if is_tap {
                let w = hits
                    .iter()
                    .find(|h| h.reply_id == rid && h.turn == turn)
                    .map_or(0, |h| h.word);
                sentence_of(rep.answer_text(turn).unwrap_or(""), w)
            } else {
                hits.iter()
                    .filter(|h| h.reply_id == rid && h.turn == turn)
                    .map(|h| h.word)
                    .collect()
            };
            toggle_highlight(rep, turn, &words);
            if !changed.contains(&rid) {
                changed.push(rid);
            }
        }
        let doc_id = r.manifest.summary.id.clone();
        for rid in changed {
            if let Some(rep) = r.replies.iter().find(|rep| rep.id == rid) {
                let client = self.client.clone();
                let hs = rep.highlights.clone();
                let doc_id = doc_id.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(client.set_reply_highlights(&doc_id, &rid, &hs));
                });
                r.highlight_rx = Some(rx);
            }
        }
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
    }

    /// Handles reply-thread buttons. Returns false for actions that are not thread actions.
    pub(super) fn thread_action(&mut self, action: &UiAction) -> bool {
        let profile = self.profile;
        let Screen::Reader(r) = &mut self.screen else {
            return false;
        };
        match action {
            UiAction::StartReply(rid) => {
                if r.thread_rx.as_ref().is_some_and(|(id, _)| id == rid) {
                    return true;
                }
                if r.composer.as_ref().is_none_or(|c| &c.reply_id != rid) {
                    r.composer = Some(ReplyComposer::new(rid.clone()));
                }
                r.comment_view = CommentView::Single(rid.clone());
                r.thread_scroll = 0;
                if !profile.has_emr_stylus {
                    self.reader_draw_mode = true;
                }
            }
            UiAction::ClearReply => {
                if let Some(c) = r.composer.as_mut() {
                    c.strokes.clear();
                    c.active = None;
                    c.error = None;
                }
            }
            UiAction::CancelReply => {
                r.composer = None;
            }
            UiAction::SendReply => {
                let Some(c) = r.composer.as_mut() else {
                    return true;
                };
                if c.sending {
                    return true;
                }
                if c.strokes.is_empty() {
                    c.error = Some("WRITE YOUR REPLY IN THE BOX FIRST".into());
                } else if r.thread_rx.is_some() {
                    c.error = Some("WAIT FOR THE LAST REPLY TO BE ANSWERED".into());
                } else {
                    c.sending = true;
                    c.error = None;
                    let req = ThreadReplyRequest {
                        strokes: c.strokes.clone(),
                        box_w: c.box_w.max(1),
                        box_h: c.box_h.max(1),
                        device: (profile.id != DeviceId::Rm1).then_some(profile.id),
                    };
                    let rid = c.reply_id.clone();
                    let doc_id = r.manifest.summary.id.clone();
                    let client = self.client.clone();
                    let (tx, rx) = mpsc::channel();
                    let rid2 = rid.clone();
                    thread::spawn(move || {
                        let _ = tx.send(client.reply_in_thread(&doc_id, &rid2, &req));
                    });
                    r.thread_rx = Some((rid, rx));
                }
            }
            UiAction::ThreadEarlier => {
                r.thread_scroll += 1;
            }
            UiAction::ThreadLater => {
                r.thread_scroll = r.thread_scroll.saturating_sub(1);
            }
            UiAction::OpenReplyById(rid) => {
                if r.comment_view == CommentView::Single(rid.clone()) && r.composer.is_none() {
                    r.comment_view = CommentView::Closed;
                    r.comments_overlay_rect = None;
                } else {
                    r.comment_view = CommentView::Single(rid.clone());
                }
                r.thread_scroll = 0;
                if r.composer.as_ref().is_some_and(|c| &c.reply_id != rid) {
                    r.composer = None;
                }
            }
            _ => return false,
        }
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
        true
    }

    /// Picks up answers to thread replies and highlight saves.
    pub(super) fn poll_threads(&mut self) {
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        if let Some(rx) = &r.highlight_rx {
            if let Ok(res) = rx.try_recv() {
                r.highlight_rx = None;
                if let Err(e) = res {
                    self.status_msg = Some(format!("HIGHLIGHT NOT SAVED: {e}"));
                }
            }
        }
        let done = match &r.thread_rx {
            Some((rid, rx)) => match rx.try_recv() {
                Ok(res) => Some((rid.clone(), res)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some((
                    rid.clone(),
                    Err(anyhow::anyhow!("the reply request stopped")),
                )),
            },
            None => None,
        };
        let Some((rid, res)) = done else {
            return;
        };
        r.thread_rx = None;
        match res {
            Ok(updated) => {
                if let Some(slot) = r.replies.iter_mut().find(|rep| rep.id == rid) {
                    // Highlights made while the answer was on its way stay.
                    let hs = std::mem::take(&mut slot.highlights);
                    *slot = updated;
                    if !hs.is_empty() {
                        slot.highlights = hs;
                    }
                }
                if r.composer.as_ref().is_some_and(|c| c.reply_id == rid) {
                    r.composer = None;
                }
                let pen_busy = r
                    .last_pen_activity
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                if r.comment_view == CommentView::Single(rid.clone()) || !pen_busy {
                    r.comment_view = CommentView::Single(rid);
                    r.thread_scroll = 0;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                } else {
                    self.status_msg = Some("AI ANSWERED YOUR REPLY".into());
                    self.pending_refresh = Some(RefreshScope::AskChromeOnly);
                }
            }
            Err(e) => {
                if let Some(c) = r.composer.as_mut().filter(|c| c.reply_id == rid) {
                    c.sending = false;
                    c.error = Some(format!("NOT SENT: {e}"));
                } else {
                    self.status_msg = Some(format!("REPLY ERR: {e}"));
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
        }
    }
}

/// Removes reply-box strokes near `(x, y)` (box coordinates). True when any was removed.
fn erase_composer_at(c: &mut ReplyComposer, x: f32, y: f32) -> bool {
    let before = c.strokes.len();
    c.strokes.retain(|s| {
        !s.points
            .iter()
            .any(|p| (p.x - x).powi(2) + (p.y - y).powi(2) <= 24.0 * 24.0)
    });
    c.strokes.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str) -> InlineReply {
        InlineReply {
            id: "r1".into(),
            page: 0,
            anchor_id: None,
            stroke_ids: Vec::new(),
            placement: Rect::new(0, 0, 10, 10),
            handwriting_summary: Some("why?".into()),
            reply_text: text.into(),
            provider: "CLAUDE".into(),
            created_at: String::new(),
            thread: Vec::new(),
            highlights: Vec::new(),
        }
    }

    #[test]
    fn toggling_words_adds_merges_and_clears_runs() {
        let mut r = reply("one two three four five");
        toggle_highlight(&mut r, None, &[1, 2]);
        assert_eq!(
            r.highlights,
            vec![ReplyHighlight {
                turn: None,
                start_word: 1,
                end_word: 3
            }]
        );
        toggle_highlight(&mut r, None, &[3]);
        assert_eq!(r.highlights[0].end_word, 4);
        // All of them already on: they go off.
        toggle_highlight(&mut r, None, &[2, 3]);
        assert_eq!(
            r.highlights,
            vec![ReplyHighlight {
                turn: None,
                start_word: 1,
                end_word: 2
            }]
        );
        // Out-of-range words are ignored.
        toggle_highlight(&mut r, None, &[99]);
        assert_eq!(r.highlights.len(), 1);
        assert_eq!(r.highlighted_passages(), vec![(None, "two".to_string())]);
    }

    #[test]
    fn sentence_of_finds_the_sentence_around_a_word() {
        let t = "First one here. Second (quoted) part! Third?";
        assert_eq!(sentence_of(t, 0), vec![0, 1, 2]);
        assert_eq!(sentence_of(t, 4), vec![3, 4, 5]);
        assert_eq!(sentence_of(t, 6), vec![6]);
        assert!(sentence_of(t, 40).is_empty());
    }

    #[test]
    fn swipe_hits_only_words_it_crosses() {
        let words: Vec<WordBox> = (0..4)
            .map(|i| WordBox {
                reply_id: "r1".into(),
                turn: None,
                word: i,
                rect: Rect::new(100 + i as u32 * 60, 200, 50, 28),
            })
            .collect();
        let hits = words_under_swipe(&words, &[(105.0, 214.0), (215.0, 212.0)]);
        let idx: Vec<usize> = hits.iter().map(|w| w.word).collect();
        assert_eq!(idx, vec![0, 1]);
        assert!(words_under_swipe(&words, &[(105.0, 300.0), (300.0, 300.0)]).is_empty());
    }

    #[test]
    fn layout_words_keeps_indices_and_wraps() {
        let text = TextRenderer::load_system();
        let lines = layout_words(
            &text,
            "alpha beta gamma delta epsilon",
            21.0,
            FontStyle::Sans,
            140.0,
        );
        assert!(lines.len() > 1);
        let flat: Vec<usize> = lines.iter().flatten().map(|(i, _, _)| *i).collect();
        assert_eq!(flat, vec![0, 1, 2, 3, 4]);
        for line in &lines {
            assert_eq!(line[0].1, 0.0);
        }
    }

    // ---- Headless end-to-end run against a test daemon (screenshots in KAINOTE_E2E_SHOTS) ----

    use kainote_hal::headless::HeadlessBackend;

    fn shot(app: &App, dir: &std::path::Path, name: &str) {
        let f = std::fs::File::create(dir.join(format!("{name}.png"))).unwrap();
        let mut enc = png::Encoder::new(
            std::io::BufWriter::new(f),
            app.profile.width,
            app.profile.height,
        );
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&app.canvas.pixels)
            .unwrap();
    }

    fn tap(app: &mut App, backend: &mut HeadlessBackend, action: UiAction) {
        let r = app
            .buttons
            .iter()
            .find(|b| b.action == action)
            .unwrap_or_else(|| {
                let names: Vec<String> = app
                    .buttons
                    .iter()
                    .map(|b| format!("{:?}", b.action))
                    .collect();
                panic!("no button for {action:?}; have {names:?}")
            })
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: r.x + r.w / 2,
                y: r.y + r.h / 2,
            },
            backend,
        )
        .unwrap();
        settle(app, backend);
    }

    /// Runs pending refreshes like the main loop would.
    fn settle(app: &mut App, _backend: &mut HeadlessBackend) {
        app.pending_refresh = None;
        app.render_screen(Some(90));
    }

    /// Writes a few loops and lines inside `area`, like a short handwritten line.
    fn scribble(app: &mut App, backend: &mut HeadlessBackend, area: Rect, words: usize) {
        let mut x = area.x as f32 + 20.0;
        let y = area.y as f32 + area.h as f32 * 0.45;
        for wi in 0..words {
            let len = 40.0 + (wi % 3) as f32 * 25.0;
            let mut pts = Vec::new();
            for i in 0..=40 {
                let t = i as f32 / 40.0;
                pts.push((
                    x + t * len,
                    y + (t * 18.0).sin() * 14.0 - (wi % 2) as f32 * 6.0,
                ));
            }
            app.handle_event(
                InputEvent::PenDown {
                    x: pts[0].0,
                    y: pts[0].1,
                    pressure: 0.6,
                },
                backend,
            )
            .unwrap();
            for &(px, py) in &pts[1..] {
                app.handle_event(
                    InputEvent::PenMove {
                        x: px,
                        y: py,
                        pressure: 0.6,
                    },
                    backend,
                )
                .unwrap();
            }
            app.handle_event(InputEvent::PenUp, backend).unwrap();
            x += len + 26.0;
            if x > area.right() as f32 - 80.0 {
                break;
            }
        }
    }

    fn reader(app: &App) -> &ReaderState {
        match &app.screen {
            Screen::Reader(r) => r,
            _ => panic!("not in the reader"),
        }
    }

    fn wait_for(app: &mut App, backend: &mut HeadlessBackend, done: impl Fn(&App) -> bool) {
        let t0 = Instant::now();
        while !done(app) {
            assert!(t0.elapsed() < Duration::from_secs(60), "timed out");
            std::thread::sleep(Duration::from_millis(100));
            app.tick_background(backend).unwrap();
        }
        settle(app, backend);
    }

    #[test]
    #[ignore]
    fn e2e_threads_highlights_and_notes() {
        let (Ok(url), Ok(doc)) = (
            std::env::var("KAINOTE_E2E_URL"),
            std::env::var("KAINOTE_E2E_DOC"),
        ) else {
            return;
        };
        let token = std::env::var("KAINOTE_E2E_TOKEN").ok();
        let profile = match std::env::var("KAINOTE_E2E_DEVICE").as_deref() {
            Ok("pw3") => DeviceProfile::KINDLE_PW3,
            _ => DeviceProfile::RM1,
        };
        let shots = std::path::PathBuf::from(
            std::env::var("KAINOTE_E2E_SHOTS").unwrap_or_else(|_| "/tmp/kainote-e2e".into()),
        );
        std::fs::create_dir_all(&shots).unwrap();
        let mut backend = HeadlessBackend::default();
        let mut app = App::new_with_profile(
            DaemonClient::new_with_profile(&url, token, profile),
            profile,
        );
        app.journal = LocalJournal::open_at(shots.join("journal"));
        app.docs = app.client.list_docs().unwrap();
        let idx = app
            .docs
            .iter()
            .position(|d| d.id == doc)
            .expect("doc listed");
        app.open_document(idx);
        settle(&mut app, &mut backend);
        let lay = app.layout;

        // 1. A margin question, answered as a card.
        let margin = Rect::new(lay.w * 70 / 100, 420, lay.w * 25 / 100, 120);
        scribble(&mut app, &mut backend, margin, 4);
        tap(&mut app, &mut backend, UiAction::AskNow);
        wait_for(&mut app, &mut backend, |a| {
            !reader(a).replies.is_empty() && reader(a).pending_ask.is_none()
        });
        let rid = reader(&app).replies[0].id.clone();
        if reader(&app).comment_view == CommentView::Closed {
            tap(&mut app, &mut backend, UiAction::OpenComment(0));
        }
        shot(&app, &shots, "01-answer-card");

        // 2. The little reply box opens the wide reply card.
        tap(&mut app, &mut backend, UiAction::StartReply(rid.clone()));
        let b = reader(&app).overlay_geom.compose_box.expect("reply box");
        assert!(b.w * 10 >= lay.w * 7, "reply box is wide: {b:?}");
        shot(&app, &shots, "02-reply-box");
        scribble(&mut app, &mut backend, Rect::new(b.x, b.y, b.w, b.h / 3), 9);
        scribble(
            &mut app,
            &mut backend,
            Rect::new(b.x, b.y + b.h / 3, b.w, b.h / 3),
            6,
        );
        settle(&mut app, &mut backend);
        assert!(!reader(&app).composer.as_ref().unwrap().strokes.is_empty());
        shot(&app, &shots, "03-reply-written");

        // 3. SEND: the answer joins the same card.
        tap(&mut app, &mut backend, UiAction::SendReply);
        shot(&app, &shots, "04-sending");
        wait_for(&mut app, &mut backend, |a| reader(a).thread_rx.is_none());
        let rep = reader(&app)
            .replies
            .iter()
            .find(|r| r.id == rid)
            .unwrap()
            .clone();
        assert_eq!(rep.thread.len(), 1, "thread turn added");
        assert!(reader(&app).composer.is_none());
        assert_eq!(reader(&app).comment_view, CommentView::Single(rid.clone()));
        shot(&app, &shots, "05-thread");

        // 4. Swipe across words of the follow-up answer to highlight them.
        let words: Vec<WordBox> = reader(&app)
            .overlay_geom
            .words
            .iter()
            .filter(|w| w.turn == Some(0) && w.word >= 2 && w.word <= 6)
            .cloned()
            .collect();
        assert!(!words.is_empty());
        let (a0, a1) = (words[0].rect, words[words.len() - 1].rect);
        let yy = (a0.y + a0.h / 2) as f32;
        app.handle_event(
            InputEvent::PenDown {
                x: a0.x as f32 + 2.0,
                y: yy,
                pressure: 0.5,
            },
            &mut backend,
        )
        .unwrap();
        let steps = 20;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let x = a0.x as f32 + 2.0 + t * ((a1.right() as f32 - 2.0) - (a0.x as f32 + 2.0));
            let y = yy + t * ((a1.y + a1.h / 2) as f32 - yy);
            app.handle_event(
                InputEvent::PenMove {
                    x,
                    y,
                    pressure: 0.5,
                },
                &mut backend,
            )
            .unwrap();
        }
        app.handle_event(InputEvent::PenUp, &mut backend).unwrap();
        settle(&mut app, &mut backend);
        let rep = reader(&app)
            .replies
            .iter()
            .find(|r| r.id == rid)
            .unwrap()
            .clone();
        assert!(
            rep.highlights.iter().any(|h| h.turn == Some(0)),
            "{:?}",
            rep.highlights
        );

        // A tap on a word of the first answer highlights its sentence.
        if let Some(w) = reader(&app)
            .overlay_geom
            .words
            .iter()
            .find(|w| w.turn.is_none() && w.word == 3)
            .cloned()
        {
            app.handle_event(
                InputEvent::TouchTap {
                    x: w.rect.x + w.rect.w / 2,
                    y: w.rect.y + w.rect.h / 2,
                },
                &mut backend,
            )
            .unwrap();
            settle(&mut app, &mut backend);
        }
        shot(&app, &shots, "06-highlights");
        std::thread::sleep(Duration::from_millis(400));
        app.tick_background(&mut backend).unwrap();
        let saved = app.client.get_replies(&doc).unwrap();
        let saved = saved.iter().find(|r| r.id == rid).unwrap();
        assert_eq!(saved.thread.len(), 1);
        assert!(
            !saved.highlights.is_empty(),
            "highlights saved on the daemon"
        );

        // 5. The notes sheet: write, ask, answer pin, answer card, hide.
        tap(&mut app, &mut backend, UiAction::CloseComments);
        tap(&mut app, &mut backend, UiAction::ToggleNotes);
        shot(&app, &shots, "07-notes-open");
        let nl = notes_layout(lay);
        for row in 0..3u32 {
            let line = Rect::new(
                nl.ink.x,
                nl.ink.y + 40 + row * nl.rule_step,
                nl.ink.w * 9 / 10,
                nl.rule_step,
            );
            scribble(&mut app, &mut backend, line, 12);
        }
        settle(&mut app, &mut backend);
        shot(&app, &shots, "08-notes-written");
        tap(&mut app, &mut backend, UiAction::NotesAsk);
        shot(&app, &shots, "09-notes-asking");
        wait_for(&mut app, &mut backend, |a| {
            reader(a).replies.iter().any(|r| r.is_notes()) && reader(a).pending_ask.is_none()
        });
        shot(&app, &shots, "10-notes-answer");
        let nid = reader(&app)
            .replies
            .iter()
            .find(|r| r.is_notes())
            .unwrap()
            .id
            .clone();
        if reader(&app).comment_view != CommentView::Closed {
            tap(&mut app, &mut backend, UiAction::CloseComments);
        }
        shot(&app, &shots, "11-notes-pin");
        tap(&mut app, &mut backend, UiAction::OpenReplyById(nid.clone()));
        shot(&app, &shots, "11b-notes-answer-card");
        tap(&mut app, &mut backend, UiAction::StartReply(nid));
        shot(&app, &shots, "12-notes-answer-reply-box");
        tap(&mut app, &mut backend, UiAction::CancelReply);
        tap(&mut app, &mut backend, UiAction::CloseComments);
        tap(&mut app, &mut backend, UiAction::NotesHide);
        shot(&app, &shots, "13-notes-hidden");

        // 6. Export carries everything.
        app.flush_dirty_sync(false);
        tap(&mut app, &mut backend, UiAction::ExportNotes);
        shot(&app, &shots, "14-exported");
        eprintln!("status: {:?}", app.status_msg);
    }
}

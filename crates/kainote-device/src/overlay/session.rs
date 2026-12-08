//! Writing on a frozen Kindle page: a slim toolbar at the top (pen, highlighter, eraser, undo,
//! clear, ask AI, done) and finger or capacitive-stylus ink over the page underneath. Ask sends
//! the page and the new handwriting to the Kainote daemon; the answer appears as a card.
//!
//! Works with any `PlatformBackend`, so the same session runs on the Kindle and, for a preview,
//! in the Mac simulator over a page image.

use std::rc::Rc;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine;
use kainote_hal::icons::{draw_icon, Icon};
use kainote_hal::{
    Canvas, FontStyle, InputEvent, PhysicalButton, PlatformBackend, RefreshMode, TextRenderer,
};
use kainote_protocol::{
    DeviceId, InlineReply, OverlayAskRequest, OverlayAskResponse, Rect, Stroke, StrokePoint,
    ToolKind,
};

use super::cards;
use crate::app::{draw_live_segment, replay_stroke};

/// Sends an Ask to the Kainote daemon (runs on a background thread).
pub type Asker = Arc<dyn Fn(OverlayAskRequest) -> Result<OverlayAskResponse> + Send + Sync>;

pub const TOOLBAR_H: u32 = 104;
const PEN_WIDTH: f32 = 3.4;
const HIGHLIGHTER_WIDTH: f32 = 30.0;
const ERASER_RADIUS: f32 = 22.0;
const INK_FLUSH: Duration = Duration::from_millis(28);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Done,
    /// The Kainote button: open the full-screen Kainote app.
    OpenApp,
    PowerButton,
    Idle,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Pen,
    Highlighter,
    Eraser,
    Undo,
    Clear,
    Ask,
    App,
    Done,
}

const BUTTONS: [Button; 8] = [
    Button::Pen,
    Button::Highlighter,
    Button::Eraser,
    Button::Undo,
    Button::Clear,
    Button::Ask,
    Button::App,
    Button::Done,
];
const APP_LABEL: &str = "Kainote";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Pen,
    Highlighter,
    Eraser,
}

enum Gesture {
    None,
    Toolbar,
    Ink(Stroke),
    /// `true` until the gesture first erases something (then one undo step is taken).
    Erase(bool),
}

struct PendingAsk {
    rx: mpsc::Receiver<Result<OverlayAskResponse>>,
    stroke_ids: Vec<String>,
    question: Rect,
}

/// Ink and answer cards together, for undo.
type Snapshot = (Vec<Stroke>, Vec<InlineReply>);

pub struct Annotator {
    /// The page as the reader drew it, without any overlay ink.
    bg: Vec<u8>,
    pub canvas: Canvas,
    strokes: Vec<Stroke>,
    replies: Vec<InlineReply>,
    undo: Vec<Snapshot>,
    tool: Tool,
    gesture: Gesture,
    live_dirty: Option<Rect>,
    last_flush: Instant,
    changed: bool,
    text: Rc<TextRenderer>,
    asker: Option<Asker>,
    pending: Option<PendingAsk>,
    status: Option<String>,
    /// Done or Kainote was tapped while an answer was on its way; a second tap leaves
    /// without it.
    leave_armed: bool,
    /// Draw the cards' × buttons (until `finish`: the reader gets the taps after that).
    closable: bool,
}

impl Annotator {
    /// `page` is the clean page (gray, `width x height`); `strokes` and `replies` were saved
    /// earlier. Without an `asker` the Ask button explains how to connect the daemon.
    pub fn new(
        page: Vec<u8>,
        width: u32,
        height: u32,
        strokes: Vec<Stroke>,
        replies: Vec<InlineReply>,
        text: Rc<TextRenderer>,
        asker: Option<Asker>,
    ) -> Self {
        let mut canvas = Canvas::new(width, height);
        canvas
            .pixels
            .copy_from_slice(&page[..(width * height) as usize]);
        Self {
            bg: page,
            canvas,
            strokes,
            replies,
            undo: Vec::new(),
            tool: Tool::Pen,
            gesture: Gesture::None,
            live_dirty: None,
            last_flush: Instant::now(),
            changed: false,
            text,
            asker,
            pending: None,
            status: None,
            leave_armed: false,
            closable: true,
        }
    }

    pub fn strokes(&self) -> &[Stroke] {
        &self.strokes
    }

    pub fn replies(&self) -> &[InlineReply] {
        &self.replies
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    pub fn clean_page(&self) -> &[u8] {
        &self.bg
    }

    fn toolbar_rect(&self) -> Rect {
        Rect::new(0, 0, self.canvas.width, TOOLBAR_H)
    }

    fn ink_clip(&self) -> Rect {
        ink_area(self.canvas.width, self.canvas.height)
    }

    fn button_rect(&self, i: usize) -> Rect {
        let w = self.canvas.width / BUTTONS.len() as u32;
        Rect::new(i as u32 * w, 0, w, TOOLBAR_H - 4)
    }

    fn button_at(&self, x: f32, y: f32) -> Option<Button> {
        if y < 0.0 || y >= TOOLBAR_H as f32 {
            return None;
        }
        (0..BUTTONS.len())
            .find(|&i| self.button_rect(i).contains(x as u32, y as u32))
            .map(|i| BUTTONS[i])
    }

    fn draw_toolbar(&mut self) {
        let bar = self.toolbar_rect();
        self.canvas.fill_rect(bar, 255);
        self.canvas
            .draw_hline(0, TOOLBAR_H - 4, self.canvas.width, 4, 0);
        for (i, b) in BUTTONS.iter().enumerate() {
            let r = self.button_rect(i);
            let active = matches!(
                (b, self.tool),
                (Button::Pen, Tool::Pen)
                    | (Button::Highlighter, Tool::Highlighter)
                    | (Button::Eraser, Tool::Eraser)
            );
            let fg = if active {
                let pill = Rect::new(r.x + 16, r.y + 12, r.w - 32, r.h - 24);
                self.canvas.fill_rect(pill, 0);
                255
            } else {
                0
            };
            if *b == Button::App {
                let size = 26.0;
                let style = FontStyle::SansBold;
                let tw = self.text.measure_width(APP_LABEL, size, style);
                let x = r.x as i32 + ((r.w as f32 - tw) / 2.0).max(4.0) as i32;
                let y = r.y as i32 + (r.h as i32 - size as i32) / 2 - 2;
                let text = self.text.clone();
                text.draw_text(&mut self.canvas, x, y, APP_LABEL, size, fg, style, Some(r));
                continue;
            }
            let icon = match b {
                Button::Pen => Icon::Pen,
                Button::Highlighter => Icon::Highlighter,
                Button::Eraser => Icon::Eraser,
                Button::Undo => Icon::Undo,
                Button::Clear => Icon::Trash,
                Button::Ask => Icon::SparkAi,
                Button::App | Button::Done => Icon::CloseX,
            };
            let dim = (matches!(b, Button::Undo) && self.undo.is_empty())
                || (matches!(b, Button::Ask) && self.pending.is_some());
            draw_icon(
                &mut self.canvas,
                icon,
                r,
                if dim && !active { 150 } else { fg },
            );
        }
        self.canvas.mark_dirty(bar);
    }

    fn status_rect(&self) -> Rect {
        cards::status_rect(self.canvas.width, self.canvas.height)
    }

    /// Repaints `region` from the clean page plus ink, answer cards, the status card and the
    /// toolbar. Returns the area actually repainted (grown to whole cards): present that.
    fn repaint(&mut self, region: Rect) -> Rect {
        let mut region = self.canvas.clamp_rect(region);
        if region.is_empty() {
            return region;
        }
        region = cards::grow_to_cards(region, &self.replies);
        let status = self.status_rect();
        if self.status.is_some() && status.intersects(&region) {
            region = cards::grow_to_cards(region.union(&status), &self.replies);
        }
        let region = self.canvas.clamp_rect(region);
        self.canvas.restore_from_bg(&self.bg, region);
        cards::draw_page_overlay(
            &mut self.canvas,
            &self.text,
            &self.strokes,
            &self.replies,
            region,
            self.closable,
        );
        if let Some(msg) = &self.status {
            if status.intersects(&region) {
                cards::draw_status(&mut self.canvas, &self.text, msg);
            }
        }
        if region.y < TOOLBAR_H {
            self.draw_toolbar();
        }
        region
    }

    fn repaint_and_show(
        &mut self,
        backend: &mut dyn PlatformBackend,
        region: Rect,
        mode: RefreshMode,
    ) -> Result<()> {
        let r = self.repaint(region);
        self.present(backend, r, mode)
    }

    fn set_status(&mut self, backend: &mut dyn PlatformBackend, msg: Option<String>) -> Result<()> {
        if self.status == msg {
            return Ok(());
        }
        self.status = msg;
        let r = self.status_rect();
        self.repaint_and_show(backend, r, RefreshMode::FastUi)
    }

    /// Draws saved ink and the toolbar over the page and shows them.
    pub fn show(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        let full = self.canvas.full_rect();
        self.repaint(full);
        backend.present(&self.canvas, full, RefreshMode::FastUi)
    }

    /// Takes the toolbar and any status message away again (page, ink and answers stay on
    /// screen) before handing the screen back to the reader.
    pub fn finish(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        self.flush_live(backend)?;
        if self.status.take().is_some() {
            let r = self.status_rect();
            self.repaint_and_show(backend, r, RefreshMode::FastUi)?;
        }
        // The reader gets the taps from now on: take the cards' × buttons away.
        self.closable = false;
        let cards = self
            .replies
            .iter()
            .map(|r| r.placement)
            .reduce(|a, b| a.union(&b));
        if let Some(r) = cards {
            self.repaint_and_show(backend, r, RefreshMode::FastUi)?;
        }
        // Ink and cards never reach under the toolbar, so the clean page is all that belongs there.
        let bar = self.toolbar_rect();
        self.canvas.restore_from_bg(&self.bg, bar);
        backend.present(&self.canvas, bar, RefreshMode::Crisp)
    }

    fn snapshot_for_undo(&mut self) {
        self.undo.push((self.strokes.clone(), self.replies.clone()));
        if self.undo.len() > 64 {
            self.undo.remove(0);
        }
    }

    /// Strokes not covered by an earlier answer: what an Ask is about.
    fn unasked_strokes(&self) -> Vec<Stroke> {
        self.strokes
            .iter()
            .filter(|s| {
                s.tool != ToolKind::Eraser
                    && !self.replies.iter().any(|r| r.stroke_ids.contains(&s.id))
            })
            .cloned()
            .collect()
    }

    fn ask(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        if self.pending.is_some() {
            return self.set_status(backend, Some("Still waiting for the answer…".into()));
        }
        let Some(asker) = self.asker.clone() else {
            return self.set_status(
                backend,
                Some("Ask AI needs the Kainote daemon: set KAINOTE_SERVER in device.env".into()),
            );
        };
        let question = self.unasked_strokes();
        let Some(bounds) = union_bounds(&question, &self.canvas) else {
            return self.set_status(
                backend,
                Some("Write your question on the page (or circle a passage), then tap Ask".into()),
            );
        };
        let (w, h) = (self.canvas.width, self.canvas.height);
        let page = self.bg.clone();
        let all = self.strokes.clone();
        let prior = self.replies.clone();
        let stroke_ids = question.iter().map(|s| s.id.clone()).collect();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let res = (|| {
                let png = super::store::encode_gray_png(&page, w, h)?;
                asker(OverlayAskRequest {
                    width: w,
                    height: h,
                    page_png_base64: base64::engine::general_purpose::STANDARD.encode(png),
                    question_strokes: question,
                    all_strokes: all,
                    prior_replies: prior,
                    device: Some(DeviceId::KindlePw3),
                })
            })();
            let _ = tx.send(res);
        });
        self.pending = Some(PendingAsk {
            rx,
            stroke_ids,
            question: bounds,
        });
        self.set_status(backend, Some("Asking AI…".into()))?;
        self.draw_toolbar();
        let bar = self.toolbar_rect();
        self.present(backend, bar, RefreshMode::FastUi)
    }

    /// Shows the answer if it has arrived.
    fn poll_ask(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        let Some(p) = &self.pending else {
            return Ok(());
        };
        let res = match p.rx.try_recv() {
            Ok(res) => res,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("the request stopped")),
        };
        let p = self.pending.take().expect("pending ask");
        self.leave_armed = false;
        match res {
            Ok(resp) => {
                let (w, h) = (self.canvas.width, self.canvas.height);
                let card_h = cards::card_height(
                    &self.text,
                    resp.handwriting_summary.as_deref(),
                    &resp.reply_text,
                    w,
                );
                let others: Vec<Rect> = self.replies.iter().map(|r| r.placement).collect();
                let placement = cards::place_card(p.question, card_h, w, h, &others);
                self.snapshot_for_undo();
                self.replies.push(InlineReply {
                    id: uuid::Uuid::new_v4().to_string(),
                    page: 0,
                    anchor_id: None,
                    stroke_ids: p.stroke_ids,
                    placement,
                    handwriting_summary: resp.handwriting_summary,
                    reply_text: resp.reply_text,
                    provider: resp.provider,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    thread: Vec::new(),
                    highlights: Vec::new(),
                });
                self.changed = true;
                let old_status = self.status_rect();
                self.status = None;
                self.repaint_and_show(backend, placement.union(&old_status), RefreshMode::Crisp)?;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let short: String = msg.chars().take(110).collect();
                self.set_status(backend, Some(format!("Ask failed: {short}")))?;
            }
        }
        self.draw_toolbar();
        let bar = self.toolbar_rect();
        self.present(backend, bar, RefreshMode::FastUi)
    }

    fn present(
        &mut self,
        backend: &mut dyn PlatformBackend,
        region: Rect,
        mode: RefreshMode,
    ) -> Result<()> {
        if region.is_empty() {
            return Ok(());
        }
        backend.present(&self.canvas, region, mode)
    }

    fn flush_live(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        if let Some(r) = self.live_dirty.take() {
            self.present(backend, r, RefreshMode::FastInk)?;
        }
        self.last_flush = Instant::now();
        Ok(())
    }

    fn add_live(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        self.live_dirty = Some(match self.live_dirty {
            Some(d) => d.union(&r),
            None => r,
        });
    }

    fn press(
        &mut self,
        b: Button,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Option<ExitReason>> {
        match b {
            Button::Pen => self.tool = Tool::Pen,
            Button::Highlighter => self.tool = Tool::Highlighter,
            Button::Eraser => self.tool = Tool::Eraser,
            Button::Undo => {
                let Some((strokes, replies)) = self.undo.pop() else {
                    return Ok(None);
                };
                let region = changed_region(&self.strokes, &strokes, &self.canvas);
                let cards = changed_cards(&self.replies, &replies);
                self.strokes = strokes;
                self.replies = replies;
                self.changed = true;
                if let Some(r) = union_opt(region, cards) {
                    self.repaint_and_show(backend, r, RefreshMode::FastUi)?;
                }
            }
            Button::Clear => {
                if self.strokes.is_empty() && self.replies.is_empty() {
                    return Ok(None);
                }
                self.snapshot_for_undo();
                let region = union_opt(
                    union_bounds(&self.strokes, &self.canvas),
                    self.replies
                        .iter()
                        .map(|r| r.placement)
                        .reduce(|a, b| a.union(&b)),
                );
                self.strokes.clear();
                self.replies.clear();
                self.changed = true;
                if let Some(r) = region {
                    self.repaint_and_show(backend, r, RefreshMode::Crisp)?;
                }
            }
            Button::Ask => self.ask(backend)?,
            Button::App | Button::Done => {
                if self.pending.is_some() && !self.leave_armed {
                    self.leave_armed = true;
                    self.set_status(
                        backend,
                        Some("Waiting for the answer. Tap again to leave without it.".into()),
                    )?;
                    return Ok(None);
                }
                return Ok(Some(if b == Button::App {
                    ExitReason::OpenApp
                } else {
                    ExitReason::Done
                }));
            }
        }
        self.draw_toolbar();
        let bar = self.toolbar_rect();
        self.present(backend, bar, RefreshMode::FastUi)?;
        Ok(None)
    }

    /// The answer card whose × button is under `(x, y)` (the top one where cards overlap).
    fn card_close_at(&self, x: f32, y: f32) -> Option<usize> {
        if x < 0.0 || y < 0.0 {
            return None;
        }
        (0..self.replies.len())
            .rev()
            .find(|&i| cards::close_rect(self.replies[i].placement).contains(x as u32, y as u32))
    }

    /// Erases strokes near `(x, y)` and any answer card under it. `snapshot` is true for the
    /// first erase of a gesture (one undo step per gesture).
    fn erase_at(&mut self, x: f32, y: f32, snapshot: &mut bool) -> Option<Rect> {
        let hit: Vec<usize> = self
            .strokes
            .iter()
            .enumerate()
            .filter(|(_, s)| stroke_hit(s, x, y, ERASER_RADIUS))
            .map(|(i, _)| i)
            .collect();
        let card_hit: Vec<usize> = self
            .replies
            .iter()
            .enumerate()
            .filter(|(_, r)| r.placement.contains(x as u32, y as u32))
            .map(|(i, _)| i)
            .collect();
        if hit.is_empty() && card_hit.is_empty() {
            return None;
        }
        if std::mem::take(snapshot) {
            self.snapshot_for_undo();
        }
        let mut region: Option<Rect> = None;
        for &i in hit.iter().rev() {
            let s = self.strokes.remove(i);
            region = union_opt(region, s.bounds_for(self.canvas.width, self.canvas.height));
        }
        for &i in card_hit.iter().rev() {
            let r = self.replies.remove(i);
            region = union_opt(region, Some(r.placement));
        }
        self.changed = true;
        region
    }

    /// Handles one input event. Returns `Some` when the session should end.
    pub fn handle(
        &mut self,
        ev: InputEvent,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Option<ExitReason>> {
        match ev {
            InputEvent::ButtonPress(PhysicalButton::Power) => {
                return Ok(Some(ExitReason::PowerButton))
            }
            InputEvent::Quit => return Ok(Some(ExitReason::Stopped)),
            InputEvent::PenDown { x, y, pressure } => {
                if let Some(b) = self.button_at(x, y) {
                    self.gesture = Gesture::Toolbar;
                    return self.press(b, backend);
                }
                if let Some(i) = self.card_close_at(x, y) {
                    // Like a toolbar tap: the rest of the touch draws nothing.
                    self.gesture = Gesture::Toolbar;
                    self.snapshot_for_undo();
                    let card = self.replies.remove(i);
                    self.changed = true;
                    self.repaint_and_show(backend, card.placement, RefreshMode::Crisp)?;
                    self.draw_toolbar();
                    let bar = self.toolbar_rect();
                    return self
                        .present(backend, bar, RefreshMode::FastUi)
                        .map(|_| None);
                }
                if self.pending.is_none() && self.status.is_some() {
                    self.set_status(backend, None)?;
                }
                match self.tool {
                    Tool::Eraser => {
                        let mut fresh = true;
                        if let Some(r) = self.erase_at(x, y, &mut fresh) {
                            self.repaint_and_show(backend, r, RefreshMode::FastUi)?;
                        }
                        self.gesture = Gesture::Erase(fresh);
                    }
                    Tool::Pen | Tool::Highlighter => {
                        let (tool, width) = if self.tool == Tool::Pen {
                            (ToolKind::Pen, PEN_WIDTH)
                        } else {
                            (ToolKind::Highlighter, HIGHLIGHTER_WIDTH)
                        };
                        let p = StrokePoint { x, y, pressure };
                        let clip = Some(self.ink_clip());
                        let r = draw_live_segment(&mut self.canvas, tool, width, p, p, clip);
                        self.add_live(r);
                        self.gesture = Gesture::Ink(Stroke {
                            id: uuid::Uuid::new_v4().to_string(),
                            page: 0,
                            tool,
                            width,
                            points: vec![p],
                            timestamp_ms: crate::journal::monotonic_now_ms(),
                            author_is_ai: false,
                        });
                    }
                }
            }
            InputEvent::PenMove { x, y, pressure } => match &mut self.gesture {
                Gesture::Ink(stroke) => {
                    let p = StrokePoint { x, y, pressure };
                    let prev = *stroke.points.last().unwrap_or(&p);
                    if (p.x - prev.x).hypot(p.y - prev.y) < 1.0 {
                        return Ok(None);
                    }
                    stroke.points.push(p);
                    let (tool, width) = (stroke.tool, stroke.width);
                    let clip = Some(self.ink_clip());
                    let r = draw_live_segment(&mut self.canvas, tool, width, prev, p, clip);
                    self.add_live(r);
                }
                Gesture::Erase(fresh) => {
                    let mut fresh_now = *fresh;
                    if let Some(r) = self.erase_at(x, y, &mut fresh_now) {
                        self.repaint_and_show(backend, r, RefreshMode::FastUi)?;
                    }
                    self.gesture = Gesture::Erase(fresh_now);
                }
                Gesture::None | Gesture::Toolbar => {}
            },
            InputEvent::PenUp => {
                self.flush_live(backend)?;
                if let Gesture::Ink(stroke) = std::mem::replace(&mut self.gesture, Gesture::None) {
                    let bounds = stroke.bounds_for(self.canvas.width, self.canvas.height);
                    self.snapshot_for_undo();
                    self.strokes.push(stroke);
                    self.changed = true;
                    if let Some(b) = bounds {
                        // Repaint with the real grays (the live preview is black and white).
                        self.repaint_and_show(backend, b, RefreshMode::FastUi)?;
                    }
                    if self.undo.len() == 1 {
                        self.draw_toolbar();
                        let bar = self.toolbar_rect();
                        self.present(backend, bar, RefreshMode::FastUi)?;
                    }
                }
                self.gesture = Gesture::None;
            }
            InputEvent::PenCancel => {
                self.live_dirty = None;
                if let Gesture::Ink(stroke) = std::mem::replace(&mut self.gesture, Gesture::None) {
                    if let Some(b) = stroke.bounds_for(self.canvas.width, self.canvas.height) {
                        self.repaint_and_show(backend, b, RefreshMode::FastUi)?;
                    }
                }
            }
            _ => {}
        }
        if self.live_dirty.is_some() && self.last_flush.elapsed() >= INK_FLUSH {
            self.flush_live(backend)?;
        }
        Ok(None)
    }

    /// Runs until Done, the power button, `idle` without input, or `stop()` returning true.
    pub fn run(
        &mut self,
        backend: &mut dyn PlatformBackend,
        idle: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<ExitReason> {
        let mut events = Vec::with_capacity(64);
        let mut last_input = Instant::now();
        loop {
            if stop() || !backend.is_open() {
                return Ok(ExitReason::Stopped);
            }
            let wait = if self.live_dirty.is_some() { 10 } else { 250 };
            backend.wait_for_events(wait);
            events.clear();
            backend.poll_events(&mut events)?;
            self.poll_ask(backend)?;
            if events.is_empty() {
                self.flush_live(backend)?;
                if last_input.elapsed() >= idle && self.pending.is_none() {
                    return Ok(ExitReason::Idle);
                }
                continue;
            }
            last_input = Instant::now();
            for ev in events.drain(..) {
                if let Some(reason) = self.handle(ev, backend)? {
                    return Ok(reason);
                }
            }
            self.flush_live(backend)?;
        }
    }
}

/// The overlap of `a` and `b`, or `None` when they do not overlap.
pub fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = a.right().min(b.right());
    let y2 = a.bottom().min(b.bottom());
    (x2 > x1 && y2 > y1).then(|| Rect::new(x1, y1, x2 - x1, y2 - y1))
}

/// Where overlay ink may appear on a `width x height` screen (everything below the toolbar).
pub fn ink_area(width: u32, height: u32) -> Rect {
    Rect::new(0, TOOLBAR_H, width, height.saturating_sub(TOOLBAR_H))
}

/// Draws every stroke that reaches into `clip`, clipped to it.
pub fn draw_strokes(canvas: &mut Canvas, strokes: &[Stroke], clip: Rect) {
    for s in strokes {
        if s.bounds_for(canvas.width, canvas.height)
            .is_some_and(|b| b.intersects(&clip))
        {
            replay_stroke(canvas, s, Some(clip));
        }
    }
}

fn union_opt(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(&b)),
        (a, b) => a.or(b),
    }
}

/// Area of answer cards present in only one of `a` and `b`.
fn changed_cards(a: &[InlineReply], b: &[InlineReply]) -> Option<Rect> {
    let only_a = a.iter().filter(|r| !b.iter().any(|o| o.id == r.id));
    let only_b = b.iter().filter(|r| !a.iter().any(|o| o.id == r.id));
    only_a
        .chain(only_b)
        .map(|r| r.placement)
        .reduce(|x, y| x.union(&y))
}

fn union_bounds(strokes: &[Stroke], canvas: &Canvas) -> Option<Rect> {
    strokes
        .iter()
        .filter_map(|s| s.bounds_for(canvas.width, canvas.height))
        .reduce(|a, b| a.union(&b))
}

/// Area covered by strokes present in only one of `a` and `b`.
fn changed_region(a: &[Stroke], b: &[Stroke], canvas: &Canvas) -> Option<Rect> {
    let only_a = a.iter().filter(|s| !b.iter().any(|o| o.id == s.id));
    let only_b = b.iter().filter(|s| !a.iter().any(|o| o.id == s.id));
    only_a
        .chain(only_b)
        .filter_map(|s| s.bounds_for(canvas.width, canvas.height))
        .reduce(|x, y| x.union(&y))
}

fn stroke_hit(s: &Stroke, x: f32, y: f32, radius: f32) -> bool {
    let r = radius + s.width * 0.5;
    let r2 = r * r;
    match s.points.as_slice() {
        [] => false,
        [p] => (p.x - x).powi(2) + (p.y - y).powi(2) <= r2,
        pts => pts.windows(2).any(|w| seg_dist_sq(w[0], w[1], x, y) <= r2),
    }
}

fn seg_dist_sq(a: StrokePoint, b: StrokePoint, x: f32, y: f32) -> f32 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((x - a.x) * dx + (y - a.y) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (px, py) = (a.x + dx * t, a.y + dy * t);
    (px - x).powi(2) + (py - y).powi(2)
}

#[cfg(test)]
mod tests {
    use super::super::pagesig::tests::{fake_page, H, W};
    use super::*;
    use kainote_hal::headless::HeadlessBackend;
    use kainote_protocol::DeviceProfile;

    fn backend() -> HeadlessBackend {
        HeadlessBackend::with_profile(DeviceProfile::KINDLE_PW3)
    }

    fn draw(a: &mut Annotator, b: &mut HeadlessBackend, pts: &[(f32, f32)]) {
        let (x, y) = pts[0];
        a.handle(
            InputEvent::PenDown {
                x,
                y,
                pressure: 0.7,
            },
            b,
        )
        .unwrap();
        for &(x, y) in &pts[1..] {
            a.handle(
                InputEvent::PenMove {
                    x,
                    y,
                    pressure: 0.7,
                },
                b,
            )
            .unwrap();
        }
        a.handle(InputEvent::PenUp, b).unwrap();
    }

    fn tap(a: &mut Annotator, b: &mut HeadlessBackend, x: f32, y: f32) -> Option<ExitReason> {
        let r = a
            .handle(
                InputEvent::PenDown {
                    x,
                    y,
                    pressure: 0.7,
                },
                b,
            )
            .unwrap();
        a.handle(InputEvent::PenUp, b).unwrap();
        r
    }

    const PEN: usize = 0;
    const HIGHLIGHTER: usize = 1;
    const ERASER: usize = 2;
    const UNDO: usize = 3;
    const CLEAR: usize = 4;
    const ASK: usize = 5;
    const APP: usize = 6;
    const DONE: usize = 7;

    fn button_x(i: usize) -> f32 {
        let w = W / BUTTONS.len() as u32;
        (w * i as u32 + w / 2) as f32
    }

    fn annotator(page: Vec<u8>, asker: Option<Asker>) -> Annotator {
        let text = Rc::new(TextRenderer::load_system());
        Annotator::new(page, W, H, Vec::new(), Vec::new(), text, asker)
    }

    /// Waits for the background Ask to finish and shows the answer.
    fn settle(a: &mut Annotator, b: &mut HeadlessBackend) {
        for _ in 0..200 {
            a.poll_ask(b).unwrap();
            if a.pending.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("ask never finished");
    }

    #[test]
    fn pen_highlighter_eraser_undo_clear_done() {
        let page = fake_page(4);
        let mut a = annotator(page.clone(), None);
        let mut b = backend();
        a.show(&mut b).unwrap();

        draw(
            &mut a,
            &mut b,
            &[(100.0, 400.0), (300.0, 420.0), (500.0, 430.0)],
        );
        assert_eq!(a.strokes().len(), 1);
        assert_eq!(a.strokes()[0].tool, ToolKind::Pen);
        assert!(a.canvas.get_pixel(300, 420) < 40);

        tap(&mut a, &mut b, button_x(HIGHLIGHTER), 50.0);
        draw(&mut a, &mut b, &[(100.0, 700.0), (600.0, 700.0)]);
        assert_eq!(a.strokes()[1].tool, ToolKind::Highlighter);

        tap(&mut a, &mut b, button_x(ERASER), 50.0);
        draw(&mut a, &mut b, &[(300.0, 421.0)]);
        assert_eq!(a.strokes().len(), 1);
        assert_eq!(a.strokes()[0].tool, ToolKind::Highlighter);
        // Erased pen ink is gone: the pixels are back to the page.
        assert_eq!(a.canvas.get_pixel(300, 420), page[(420 * W + 300) as usize]);

        tap(&mut a, &mut b, button_x(UNDO), 50.0); // undo the erase
        assert_eq!(a.strokes().len(), 2);

        tap(&mut a, &mut b, button_x(CLEAR), 50.0);
        assert!(a.strokes().is_empty());
        tap(&mut a, &mut b, button_x(UNDO), 50.0); // undo clear
        assert_eq!(a.strokes().len(), 2);

        assert_eq!(
            tap(&mut a, &mut b, button_x(DONE), 50.0),
            Some(ExitReason::Done)
        );
        a.finish(&mut b).unwrap();
        assert!(a.changed());
        // Toolbar is gone after finish: top rows are the page again.
        for x in (0..W).step_by(97) {
            assert_eq!(a.canvas.get_pixel(x, 10), page[(10 * W + x) as usize]);
        }
    }

    #[test]
    fn ink_never_lands_on_the_toolbar() {
        let page = vec![255u8; (W * H) as usize];
        let mut a = annotator(page, None);
        let mut b = backend();
        a.show(&mut b).unwrap();
        draw(&mut a, &mut b, &[(500.0, 400.0), (500.0, 20.0)]);
        a.finish(&mut b).unwrap();
        assert_eq!(a.canvas.get_pixel(500, 40), 255);
        assert!(a.canvas.get_pixel(500, 300) < 40);
    }

    #[test]
    fn power_button_ends_session() {
        let page = vec![255u8; (W * H) as usize];
        let mut a = annotator(page, None);
        let mut b = backend();
        let r = a
            .handle(InputEvent::ButtonPress(PhysicalButton::Power), &mut b)
            .unwrap();
        assert_eq!(r, Some(ExitReason::PowerButton));
    }

    type Seen = Arc<std::sync::Mutex<Vec<OverlayAskRequest>>>;

    fn answering(reply: &'static str) -> (Asker, Seen) {
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let asker: Asker = Arc::new(move |req: OverlayAskRequest| {
            seen2.lock().unwrap().push(req);
            Ok(OverlayAskResponse {
                handwriting_summary: Some("what is this".into()),
                reply_text: reply.into(),
                provider: "TEST".into(),
            })
        });
        (asker, seen)
    }

    #[test]
    fn ask_sends_new_ink_and_shows_a_saved_card() {
        let page = fake_page(6);
        let (asker, seen) = answering("It is a test answer.");
        let mut a = annotator(page.clone(), Some(asker));
        let mut b = backend();
        a.show(&mut b).unwrap();
        draw(&mut a, &mut b, &[(100.0, 400.0), (400.0, 420.0)]);
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        assert!(a.pending.is_some());
        settle(&mut a, &mut b);

        assert_eq!(a.replies().len(), 1);
        let card = a.replies()[0].placement;
        assert!(card.y > 420, "card goes below the question");
        assert_eq!(a.replies()[0].stroke_ids, vec![a.strokes()[0].id.clone()]);
        assert_eq!(
            a.canvas.get_pixel(card.x + 1, card.y + 1),
            0,
            "card frame drawn"
        );
        assert!(a.status.is_none());
        {
            let reqs = seen.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].question_strokes.len(), 1);
            assert!(!reqs[0].page_png_base64.is_empty());
        }

        // A follow-up only sends the new ink, with the earlier answer as context.
        tap(&mut a, &mut b, button_x(PEN), 50.0);
        draw(&mut a, &mut b, &[(100.0, 900.0), (400.0, 910.0)]);
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        settle(&mut a, &mut b);
        assert_eq!(a.replies().len(), 2);
        {
            let reqs = seen.lock().unwrap();
            assert_eq!(reqs[1].question_strokes.len(), 1);
            assert_eq!(reqs[1].prior_replies.len(), 1);
        }
        assert!(!a.replies()[1].placement.intersects(&card));

        // Erasing a card removes it; undo brings it back.
        tap(&mut a, &mut b, button_x(ERASER), 50.0);
        draw(
            &mut a,
            &mut b,
            &[((card.x + 300) as f32, (card.y + 20) as f32)],
        );
        assert_eq!(a.replies().len(), 1);
        tap(&mut a, &mut b, button_x(UNDO), 50.0);
        assert_eq!(a.replies().len(), 2);
        assert!(a.changed());
    }

    #[test]
    fn a_cards_close_button_removes_it_with_any_tool_and_finish_hides_the_buttons() {
        let page = fake_page(7);
        let (asker, _) = answering("An answer.");
        let mut a = annotator(page, Some(asker));
        let mut b = backend();
        a.show(&mut b).unwrap();
        draw(&mut a, &mut b, &[(100.0, 400.0), (400.0, 420.0)]);
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        settle(&mut a, &mut b);
        tap(&mut a, &mut b, button_x(PEN), 50.0);
        draw(&mut a, &mut b, &[(100.0, 1000.0), (400.0, 1010.0)]);
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        settle(&mut a, &mut b);
        assert_eq!(a.replies().len(), 2);
        let first = a.replies()[0].clone();
        let close = cards::close_rect(first.placement);
        let (cx, cy) = (close.x + close.w / 2, close.y + close.h / 2);
        assert!(
            a.canvas.get_pixel(cx, cy) < 80,
            "the × is drawn while writing"
        );

        // The pen is the current tool: tapping the × closes the card and draws nothing.
        let strokes = a.strokes().len();
        tap(&mut a, &mut b, cx as f32, cy as f32);
        assert_eq!(a.replies().len(), 1);
        assert_ne!(a.replies()[0].id, first.id);
        assert_eq!(a.strokes().len(), strokes);
        tap(&mut a, &mut b, button_x(UNDO), 50.0);
        assert_eq!(a.replies().len(), 2);

        a.finish(&mut b).unwrap();
        let p = a.replies()[0].placement;
        let c = cards::close_rect(p);
        let corner = (c.y + 4..c.bottom() - 4)
            .flat_map(|y| (c.x + 4..c.right() - 4).map(move |x| (x, y)))
            .filter(|&(x, y)| a.canvas.get_pixel(x, y) < 80)
            .count();
        assert_eq!(corner, 0, "no × once the reader has the screen again");
    }

    #[test]
    fn the_kainote_button_opens_the_app() {
        let page = fake_page(9);
        let mut a = annotator(page, None);
        let mut b = backend();
        a.show(&mut b).unwrap();
        // The label is drawn in its button.
        let w = W / BUTTONS.len() as u32;
        let dark = (0..TOOLBAR_H - 4)
            .flat_map(|y| (w * APP as u32..w * (APP as u32 + 1)).map(move |x| (x, y)))
            .filter(|&(x, y)| a.canvas.get_pixel(x, y) < 80)
            .count();
        assert!(dark > 100, "Kainote label drawn ({dark} dark pixels)");
        assert_eq!(
            tap(&mut a, &mut b, button_x(APP), 50.0),
            Some(ExitReason::OpenApp)
        );
    }

    #[test]
    fn ask_without_new_ink_or_daemon_explains_and_done_waits_once() {
        let page = fake_page(8);
        let mut a = annotator(page.clone(), None);
        let mut b = backend();
        a.show(&mut b).unwrap();
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        assert!(a.status.as_deref().unwrap().contains("KAINOTE_SERVER"));

        let (asker, _) = answering("x");
        let mut a = annotator(page.clone(), Some(asker));
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        assert!(a.status.as_deref().unwrap().contains("Write your question"));
        assert!(a.pending.is_none());

        // A slow daemon: Done asks once to confirm leaving without the answer.
        let (tx, rx) = mpsc::channel::<()>();
        let rx = std::sync::Mutex::new(rx);
        let slow: Asker = Arc::new(move |_req| {
            let _ = rx.lock().unwrap().recv();
            anyhow::bail!("daemon offline")
        });
        let mut a = annotator(page, Some(slow));
        draw(&mut a, &mut b, &[(100.0, 400.0), (400.0, 420.0)]);
        tap(&mut a, &mut b, button_x(ASK), 50.0);
        assert_eq!(tap(&mut a, &mut b, button_x(DONE), 50.0), None);
        assert!(a.status.as_deref().unwrap().contains("Tap again"));
        tx.send(()).unwrap();
        settle(&mut a, &mut b);
        assert!(a.status.as_deref().unwrap().starts_with("Ask failed"));
        assert!(a.replies().is_empty());
        assert_eq!(
            tap(&mut a, &mut b, button_x(DONE), 50.0),
            Some(ExitReason::Done)
        );
    }
}

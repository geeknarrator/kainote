//! Side notes: a large ruled sheet that slides over the lower part of the page, for notes
//! and questions that don't fit in the margins.
//!
//! - NOTES in the top bar opens it; HIDE folds it into a small tab at the bottom of the
//!   screen, and the tab brings it back. A document can have several sheets.
//! - ASK AI on the sheet sends the newest handwriting on it (with the text of the page being
//!   read) to the AI. Answers get `A1`, `A2` pins on the sheet's right edge; they open as the
//!   usual reply cards, so they can be replied to and highlighted like page comments.
//! - Notes ink is stored with the document's other ink, on pages from `NOTES_PAGE_BASE` up,
//!   so autosave, the offline journal, undo and export all cover it.

use super::*;
use kainote_protocol::{is_notes_page, notes_page, notes_sheet, NotesAskContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum NotesView {
    #[default]
    Closed,
    Open,
    /// Folded into a tab at the bottom of the screen.
    Hidden,
}

#[derive(Default)]
pub(super) struct NotesState {
    pub view: NotesView,
    pub sheet: usize,
    pub active: Option<Stroke>,
    pub eraser_active: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct NotesLayout {
    pub panel: Rect,
    pub header: Rect,
    /// The writing area; note strokes are stored relative to its top-left corner.
    pub ink: Rect,
    /// Column on the right of the sheet holding the `A1` answer pins.
    pub pins: Rect,
    pub tab: Rect,
    pub rule_step: u32,
}

/// Geometry of the notes sheet. It does not depend on the rail, so notes keep their place.
pub(super) fn notes_layout(lay: UiLayout) -> NotesLayout {
    let x = lay.rail_w + 10;
    let y = lay.h * 30 / 100;
    let panel = Rect::new(x, y, lay.w - x - 10, lay.h - y - 10);
    let header_h = if lay.compact { 56 } else { 62 };
    let header = Rect::new(panel.x + 3, panel.y + 3, panel.w - 6, header_h);
    let body_y = header.bottom() + 2;
    let body_h = panel.bottom().saturating_sub(body_y + 3);
    let pin_w = if lay.compact { 60 } else { 66 };
    let ink = Rect::new(panel.x + 3, body_y, panel.w - 6 - pin_w, body_h);
    let pins = Rect::new(ink.right(), body_y, pin_w, body_h);
    let tab_w = if lay.compact { 190 } else { 220 };
    let tab = Rect::new(lay.w - tab_w - 14, lay.h - 62, tab_w, 50);
    NotesLayout {
        panel,
        header,
        ink,
        pins,
        tab,
        rule_step: if lay.compact { 50 } else { 58 },
    }
}

/// Number of sheets: one past the last sheet with ink or answers, and at least up to the
/// one being shown.
pub(super) fn sheet_count(r: &ReaderState) -> usize {
    let used = r
        .strokes
        .iter()
        .map(|s| s.page)
        .chain(r.replies.iter().map(|rep| rep.page))
        .filter(|p| is_notes_page(*p))
        .map(notes_sheet)
        .max()
        .map_or(0, |s| s + 1);
    used.max(r.notes.sheet + 1).max(1)
}

fn sheet_is_empty(r: &ReaderState, sheet: usize) -> bool {
    let page = notes_page(sheet);
    !r.strokes.iter().any(|s| s.page == page) && !r.replies.iter().any(|rep| rep.page == page)
}

/// Paints the ruled paper and the sheet's ink inside `clip` (screen pixels).
pub(super) fn paint_notes_ink(canvas: &mut Canvas, r: &ReaderState, nl: &NotesLayout, clip: Rect) {
    let clip = clamp_rect_to(clip, nl.ink);
    if clip.is_empty() {
        return;
    }
    canvas.fill_rect(clip, 255);
    let mut ly = nl.ink.y + nl.rule_step;
    while ly < nl.ink.bottom() {
        if ly >= clip.y && ly < clip.bottom() {
            canvas.draw_hline(clip.x, ly, clip.w, 1, 224);
        }
        ly += nl.rule_step;
    }
    let page = notes_page(r.notes.sheet);
    let (ox, oy) = (nl.ink.x as f32, nl.ink.y as f32);
    let in_clip = |s: &Stroke| {
        s.bounds().is_some_and(|b| {
            rects_intersect(Rect::new(b.x + nl.ink.x, b.y + nl.ink.y, b.w, b.h), clip)
        })
    };
    for s in r
        .strokes
        .iter()
        .filter(|s| s.page == page && s.tool == ToolKind::Highlighter && in_clip(s))
    {
        replay_stroke_zoomed(canvas, s, 1.0, -ox, -oy, Some(clip));
    }
    for s in r.strokes.iter().filter(|s| {
        s.page == page && matches!(s.tool, ToolKind::Pen | ToolKind::Pencil) && in_clip(s)
    }) {
        replay_stroke_zoomed(canvas, s, 1.0, -ox, -oy, Some(clip));
    }
}

impl App {
    fn notes_layout(&self) -> NotesLayout {
        notes_layout(self.layout)
    }

    /// Draws the open sheet, or the tab of a hidden one, and registers their buttons.
    pub(super) fn render_notes(&mut self) {
        let nl = self.notes_layout();
        let lay = self.layout;
        let Screen::Reader(r) = &self.screen else {
            return;
        };
        match r.notes.view {
            NotesView::Closed => {}
            NotesView::Hidden => {
                let count = sheet_count(r);
                let tab = nl.tab;
                self.canvas
                    .fill_rect(Rect::new(tab.x + 5, tab.y + 5, tab.w, tab.h), 60);
                self.canvas.fill_rect(tab, 18);
                let lbl = if count > 1 {
                    format!("NOTES {count} ^")
                } else {
                    "NOTES ^".to_string()
                };
                let px = if lay.compact { 17.0 } else { 19.0 };
                let tw = self.text.measure_width(&lbl, px, FontStyle::Mono);
                self.text.draw_text(
                    &mut self.canvas,
                    (tab.x as f32 + (tab.w as f32 - tw) * 0.5) as i32,
                    (tab.y + (tab.h - px as u32) / 2) as i32,
                    &lbl,
                    px,
                    255,
                    FontStyle::Mono,
                    Some(tab),
                );
                self.buttons.push(UiButton {
                    rect: tab,
                    action: UiAction::NotesShow,
                });
            }
            NotesView::Open => self.render_notes_sheet(nl),
        }
    }

    fn render_notes_sheet(&mut self, nl: NotesLayout) {
        let lay = self.layout;
        let Screen::Reader(r) = &self.screen else {
            return;
        };
        let sheet = r.notes.sheet;
        let count = sheet_count(r);
        let page = notes_page(sheet);
        let sheet_replies: Vec<InlineReply> = r
            .replies
            .iter()
            .filter(|rep| rep.page == page)
            .cloned()
            .collect();
        let sheet_strokes: Vec<Stroke> = r
            .strokes
            .iter()
            .filter(|s| s.page == page)
            .cloned()
            .collect();
        let queued_y: Vec<u32> = r
            .queued_notes
            .iter()
            .filter(|q| q.page == page)
            .map(|q| q.anchor_y)
            .chain(
                r.pending_ask
                    .as_ref()
                    .filter(|pa| pa.page == page)
                    .map(|pa| pa.anchor_y),
            )
            .collect();
        let asking = r.pending_ask.as_ref().is_some_and(|pa| pa.page == page)
            || r.queued_notes.iter().any(|q| q.page == page);

        let p = nl.panel;
        self.canvas
            .fill_rect(Rect::new(p.x + 8, p.y + 8, p.w, p.h), 50);
        self.canvas.fill_rect(p, 255);
        self.canvas.stroke_rect(p, 3, 18);
        fill_dither_light(&mut self.canvas, nl.header, 246, 200);
        self.canvas.draw_hline(p.x, nl.header.bottom(), p.w, 2, 18);
        self.canvas.fill_rect(nl.pins, 246);
        self.canvas
            .draw_vline(nl.pins.x, nl.pins.y, nl.pins.h, 1, 150);

        // Header: title on the left, buttons on the right.
        let h = nl.header;
        let btn_h = if lay.compact { 40 } else { 42 };
        let by = h.y + (h.h - btn_h) / 2;
        let gap = if lay.compact { 6 } else { 8 };
        let sq = if lay.compact { 50 } else { 56 };
        let ask_w = if lay.compact { 112 } else { 136 };
        let new_w = if lay.compact { 80 } else { 92 };
        let hide_w = if lay.compact { 88 } else { 100 };
        let close_r = Rect::new(h.right() - 8 - sq, by, sq, btn_h);
        let hide_r = Rect::new(close_r.x - gap - hide_w, by, hide_w, btn_h);
        let new_r = Rect::new(hide_r.x - gap - new_w, by, new_w, btn_h);
        let next_r = Rect::new(new_r.x - gap - sq, by, sq, btn_h);
        let prev_r = Rect::new(next_r.x - gap - sq, by, sq, btn_h);
        let ask_r = Rect::new(prev_r.x - gap * 2 - ask_w, by, ask_w, btn_h);

        let title = format!("NOTES // SHEET {}/{}", sheet + 1, count);
        let title_px = if lay.compact { 17.5 } else { 20.0 };
        let fit = self.text.fit_text(
            &title,
            title_px,
            FontStyle::Mono,
            ask_r.x.saturating_sub(h.x + 24) as f32,
        );
        self.text.draw_text(
            &mut self.canvas,
            (h.x + 16) as i32,
            (h.y + (h.h - title_px as u32) / 2) as i32,
            &fit,
            title_px,
            15,
            FontStyle::Mono,
            Some(h),
        );
        self.draw_swiss_icon_label_btn_opt(
            ask_r,
            Icon::SparkAi,
            if asking { "ASKING" } else { "ASK AI" },
            asking,
            UiAction::NotesAsk,
            true,
        );
        self.draw_swiss_pill_opt(prev_r, "<", false, UiAction::NotesPrevSheet, true);
        self.draw_swiss_pill_opt(next_r, ">", false, UiAction::NotesNextSheet, true);
        self.draw_swiss_pill_opt(new_r, "+ NEW", false, UiAction::NotesNewSheet, true);
        self.draw_swiss_pill_opt(hide_r, "HIDE v", false, UiAction::NotesHide, true);
        self.draw_swiss_pill_opt(close_r, "x", true, UiAction::NotesClose, true);

        if let Screen::Reader(r) = &self.screen {
            paint_notes_ink(&mut self.canvas, r, &nl, nl.ink);
        }
        if sheet_strokes.is_empty() && sheet_replies.is_empty() {
            self.text.draw_text(
                &mut self.canvas,
                (nl.ink.x + 24) as i32,
                (nl.ink.y + 18) as i32,
                "Write notes or a question here. ASK AI answers the newest writing.",
                if lay.compact { 17.0 } else { 19.0 },
                160,
                FontStyle::Sans,
                Some(nl.ink),
            );
        }

        // Answer pins, next to the writing they answer.
        let pin_h = 44u32;
        let pin_w = nl.pins.w - 12;
        let mut pins: Vec<(u32, String, bool, Option<UiAction>)> = Vec::new();
        for (i, rep) in sheet_replies.iter().enumerate() {
            let y = compute_strokes_bounds(&sheet_strokes, &rep.stroke_ids, nl.ink.w, nl.ink.h)
                .map_or(rep.placement.y.min(nl.ink.h), |b| b.y);
            pins.push((
                y,
                format!("A{}", i + 1),
                false,
                Some(UiAction::OpenReplyById(rep.id.clone())),
            ));
        }
        for y in queued_y {
            pins.push((y.min(nl.ink.h), "A..".into(), true, None));
        }
        pins.sort_by_key(|p| p.0);
        let mut min_y = nl.pins.y + 8;
        let max_y = nl.pins.bottom().saturating_sub(pin_h + 8);
        for (ly, label, loading, action) in pins {
            let y = (nl.ink.y + ly).max(min_y).min(max_y);
            let pr = Rect::new(nl.pins.x + 6, y, pin_w, pin_h);
            if loading {
                self.canvas.fill_rect(pr, 255);
                self.canvas.stroke_rect(pr, 3, 18);
            } else {
                self.canvas.fill_rect(pr, 18);
            }
            let tw = self.text.measure_width(&label, 18.0, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (pr.x as f32 + (pr.w as f32 - tw) * 0.5) as i32,
                (pr.y + 13) as i32,
                &label,
                18.0,
                if loading { 18 } else { 255 },
                FontStyle::Mono,
                Some(pr),
            );
            if let Some(a) = action {
                self.buttons.push(UiButton {
                    rect: pr,
                    action: a,
                });
            }
            min_y = y + pin_h + 8;
        }
    }

    /// Handles the notes buttons. Returns false for other actions.
    pub(super) fn notes_action(&mut self, action: &UiAction) -> bool {
        let has_emr = self.profile.has_emr_stylus;
        let Screen::Reader(r) = &mut self.screen else {
            return false;
        };
        let mut refresh = RefreshMode::Crisp;
        match action {
            UiAction::ToggleNotes => {
                r.notes.view = match r.notes.view {
                    NotesView::Open => NotesView::Hidden,
                    NotesView::Hidden | NotesView::Closed => NotesView::Open,
                };
                r.notes.active = None;
                if r.notes.view == NotesView::Open {
                    r.selection = None;
                    r.reset_zoom();
                    if !has_emr {
                        self.reader_draw_mode = true;
                    }
                }
            }
            UiAction::NotesShow => {
                r.notes.view = NotesView::Open;
                r.reset_zoom();
                if !has_emr {
                    self.reader_draw_mode = true;
                }
            }
            UiAction::NotesHide => {
                r.notes.view = NotesView::Hidden;
                r.notes.active = None;
            }
            UiAction::NotesClose => {
                r.notes.view = NotesView::Closed;
                r.notes.active = None;
            }
            UiAction::NotesPrevSheet => {
                if r.notes.sheet == 0 {
                    return true;
                }
                r.notes.sheet -= 1;
                refresh = RefreshMode::FastUi;
            }
            UiAction::NotesNextSheet => {
                if r.notes.sheet + 1 >= sheet_count(r) {
                    self.status_msg = Some("LAST SHEET: TAP + NEW FOR A BLANK ONE".into());
                } else {
                    r.notes.sheet += 1;
                }
                refresh = RefreshMode::FastUi;
            }
            UiAction::NotesNewSheet => {
                let count = sheet_count(r);
                let last = count - 1;
                r.notes.sheet = if sheet_is_empty(r, last) { last } else { count };
                refresh = RefreshMode::FastUi;
            }
            UiAction::NotesAsk => {
                self.trigger_notes_ask();
                return true;
            }
            _ => return false,
        }
        if let Screen::Reader(r) = &mut self.screen {
            if r.comment_view != CommentView::Closed && r.composer.is_none() {
                r.comment_view = CommentView::Closed;
                r.comments_overlay_rect = None;
            }
        }
        self.pending_refresh = Some(RefreshScope::Full(refresh));
        true
    }

    /// Sends the newest unanswered writing on the current sheet to the AI.
    fn trigger_notes_ask(&mut self) {
        let nl = self.notes_layout();
        let profile = self.profile;
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        if r.pending_ask.is_some() {
            self.status_msg = Some("AGENT ALREADY WORKING ON YOUR QUESTION...".into());
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            return;
        }
        let page = notes_page(r.notes.sheet);
        let new_strokes: Vec<Stroke> = r
            .strokes
            .iter()
            .filter(|s| {
                s.page == page
                    && s.tool != ToolKind::Eraser
                    && !r.answered_stroke_ids.contains(&s.id)
            })
            .cloned()
            .collect();
        if new_strokes.is_empty() {
            self.status_msg = Some("WRITE A QUESTION ON THE NOTES SHEET, THEN TAP ASK AI".into());
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            return;
        }
        let mut bounds = Rect::new(0, 0, 0, 0);
        for s in &new_strokes {
            if let Some(b) = s.bounds_for(nl.ink.w, nl.ink.h) {
                bounds = bounds.union(&b);
            }
        }
        for s in &new_strokes {
            r.answered_stroke_ids.insert(s.id.clone());
        }
        let req = AskInlineRequest {
            doc_id: r.manifest.summary.id.clone(),
            page,
            new_strokes,
            all_page_strokes: r
                .strokes
                .iter()
                .filter(|s| s.page == page)
                .cloned()
                .collect(),
            existing_replies: r
                .replies
                .iter()
                .filter(|rep| rep.page == page)
                .cloned()
                .collect(),
            device: (profile.id != DeviceId::Rm1).then_some(profile.id),
            notes: Some(NotesAskContext {
                reading_page: r.page_idx,
                sheet_w: nl.ink.w,
                sheet_h: nl.ink.h,
            }),
        };
        let doc_id = r.manifest.summary.id.clone();
        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        let doc_id2 = doc_id.clone();
        thread::spawn(move || {
            let _ = tx.send(client.ask_inline(&doc_id2, &req));
        });
        r.pending_ask = Some(PendingAsk {
            doc_id,
            page,
            anchor_y: bounds.y,
            rx,
        });
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
    }

    /// Starts notes ink when the pen lands on the open sheet. The rest of the sheet swallows
    /// the pen so nothing lands on the page underneath.
    pub(super) fn notes_pen_down(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Option<Rect>> {
        let nl = self.notes_layout();
        let Screen::Reader(r) = &mut self.screen else {
            return Ok(None);
        };
        if r.notes.view != NotesView::Open || !nl.panel.contains(x as u32, y as u32) {
            return Ok(None);
        }
        if !nl.ink.contains(x as u32, y as u32) {
            return Ok(Some(Rect::new(0, 0, 0, 0)));
        }
        r.last_pen_activity = Some(Instant::now());
        r.selection = None;
        let tool = match r.mode {
            ActiveMode::Tool(t) => t,
            _ => ToolKind::Pen,
        };
        if tool == ToolKind::Eraser {
            r.notes.eraser_active = true;
            r.erased_batch.clear();
            self.notes_erase_at(x, y, backend);
            return Ok(Some(Rect::new(0, 0, 0, 0)));
        }
        let width = r.stroke_size.width_for(tool);
        let local = StrokePoint {
            x: x - nl.ink.x as f32,
            y: y - nl.ink.y as f32,
            pressure,
        };
        r.notes.active = Some(Stroke {
            id: Uuid::new_v4().to_string()[..8].to_string(),
            page: notes_page(r.notes.sheet),
            tool,
            width,
            points: vec![local],
            timestamp_ms: now_ms(),
            author_is_ai: false,
        });
        let sp = StrokePoint { x, y, pressure };
        let d = draw_live_segment(&mut self.canvas, tool, width, sp, sp, Some(nl.ink));
        Ok(Some(d))
    }

    pub(super) fn notes_pen_move(
        &mut self,
        x: f32,
        y: f32,
        pressure: f32,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Option<Rect>> {
        let nl = self.notes_layout();
        let Screen::Reader(r) = &mut self.screen else {
            return Ok(None);
        };
        if r.notes.eraser_active {
            r.last_pen_activity = Some(Instant::now());
            self.notes_erase_at(x, y, backend);
            return Ok(Some(Rect::new(0, 0, 0, 0)));
        }
        let Some(stroke) = r.notes.active.as_mut() else {
            return Ok(None);
        };
        r.last_pen_activity = Some(Instant::now());
        let lx = (x - nl.ink.x as f32).clamp(0.0, nl.ink.w as f32 - 1.0);
        let ly = (y - nl.ink.y as f32).clamp(0.0, nl.ink.h as f32 - 1.0);
        let prev = *stroke.points.last().unwrap();
        let (dx, dy) = (lx - prev.x, ly - prev.y);
        if dx * dx + dy * dy < 2.25 {
            return Ok(Some(Rect::new(0, 0, 0, 0)));
        }
        let p0 = StrokePoint {
            x: prev.x + nl.ink.x as f32,
            y: prev.y + nl.ink.y as f32,
            pressure: prev.pressure,
        };
        let p1 = StrokePoint {
            x: lx + nl.ink.x as f32,
            y: ly + nl.ink.y as f32,
            pressure,
        };
        let d = draw_live_segment(
            &mut self.canvas,
            stroke.tool,
            stroke.width,
            p0,
            p1,
            Some(nl.ink),
        );
        stroke.points.push(StrokePoint {
            x: lx,
            y: ly,
            pressure,
        });
        Ok(Some(d))
    }

    pub(super) fn notes_pen_up(&mut self) -> Result<Option<Rect>> {
        let Screen::Reader(r) = &mut self.screen else {
            return Ok(None);
        };
        if r.notes.eraser_active {
            r.notes.eraser_active = false;
            if !r.erased_batch.is_empty() {
                let removed = std::mem::take(&mut r.erased_batch);
                r.push_undo(UndoOp::RemoveStrokes(removed));
            }
            return Ok(Some(Rect::new(0, 0, 0, 0)));
        }
        let Some(stroke) = r.notes.active.take() else {
            return Ok(None);
        };
        if !stroke.points.is_empty() {
            r.strokes.push(stroke.clone());
            r.push_undo(UndoOp::AddStroke(stroke));
            mark_reader_dirty(r, &self.journal);
        }
        Ok(Some(Rect::new(0, 0, 0, 0)))
    }

    fn notes_erase_at(&mut self, x: f32, y: f32, backend: &mut dyn PlatformBackend) {
        let nl = self.notes_layout();
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        let page = notes_page(r.notes.sheet);
        let (lx, ly) = (x - nl.ink.x as f32, y - nl.ink.y as f32);
        let mut dirty = Rect::new(0, 0, 0, 0);
        let mut kept = Vec::with_capacity(r.strokes.len());
        for s in r.strokes.drain(..) {
            let hit = s.page == page
                && s.points
                    .iter()
                    .any(|p| (p.x - lx).powi(2) + (p.y - ly).powi(2) <= 28.0 * 28.0);
            if hit {
                if let Some(b) = s.bounds_for(nl.ink.w, nl.ink.h) {
                    let pad = (s.width.ceil() as u32).max(10) + 6;
                    dirty = dirty.union(&Rect::new(
                        (b.x + nl.ink.x).saturating_sub(pad),
                        (b.y + nl.ink.y).saturating_sub(pad),
                        b.w + 2 * pad,
                        b.h + 2 * pad,
                    ));
                }
                r.erased_batch.push(s);
            } else {
                kept.push(s);
            }
        }
        r.strokes = kept;
        if dirty.is_empty() {
            return;
        }
        mark_reader_dirty(r, &self.journal);
        let clip = clamp_rect_to(dirty, nl.ink);
        paint_notes_ink(&mut self.canvas, r, &nl, clip);
        self.canvas.take_dirty();
        // Best-effort fast repaint of the erased part of the sheet.
        let _ = backend.present(&self.canvas, clip, RefreshMode::FastUi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_sheet_fits_inside_both_screens_below_the_top_bar() {
        for profile in [DeviceProfile::RM1, DeviceProfile::KINDLE_PW3] {
            let lay = UiLayout::for_profile(profile);
            let nl = notes_layout(lay);
            assert!(nl.panel.y > lay.reader_top_h);
            assert!(nl.panel.right() <= lay.w && nl.panel.bottom() <= lay.h);
            assert!(nl.panel.x >= lay.rail_w);
            // Big enough to write on comfortably: most of the width, well over half the height.
            assert!(nl.ink.w * 10 >= lay.w * 8, "{:?}", nl.ink);
            assert!(nl.ink.h * 2 >= lay.h, "{:?}", nl.ink);
            assert!(nl.ink.right() <= nl.pins.x);
            assert!(nl.tab.right() <= lay.w && nl.tab.bottom() <= lay.h);
        }
    }
}

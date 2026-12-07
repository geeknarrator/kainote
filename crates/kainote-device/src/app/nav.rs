//! Navigator: a full-screen panel over the reader with three tabs.
//!
//! - CONTENTS lists the document's headings with page numbers; tap one to go there.
//! - SEARCH takes a handwritten word or phrase, has the daemon read it and search the
//!   whole document, and lists the matching pages with a snippet each.
//! - GO TO PAGE is a number pad, with first/last page and a way back after a jump.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NavTab {
    Contents,
    Search,
    GoTo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutlineEntry {
    pub level: u8,
    pub title: String,
    pub page: usize,
    /// The `§ NN` number the page prints above a section (level 2) heading.
    pub section: Option<u32>,
}

pub(super) struct NavState {
    pub tab: NavTab,
    pub outline: Vec<OutlineEntry>,
    pub contents_page: usize,
    pub search_strokes: Vec<Stroke>,
    pub search_active: Option<Stroke>,
    pub search_busy: bool,
    pub search_rx: Option<Receiver<Result<DocSearchResponse>>>,
    pub search_result: Option<DocSearchResponse>,
    pub search_error: Option<String>,
    pub results_page: usize,
    pub page_input: String,
}

// Responsive Navigator layout derived from `DeviceProfile`.
#[derive(Debug, Clone, Copy)]
pub(super) struct NavLayout {
    pub w: u32,
    pub h: u32,
    pub compact: bool,
    pub margin: u32,
    pub header_h: u32,
    pub body_top: u32,
    pub body_bottom: u32,
    pub row_h: u32,
    pub contents_rows: usize,
    pub search_box: Rect,
    pub results_top: u32,
    pub hit_h: u32,
    pub result_rows: usize,
    pub key_w: u32,
    pub key_h: u32,
    pub key_gap: u32,
    pub pad_x: u32,
    pub pad_y: u32,
}

impl NavLayout {
    pub(super) fn for_profile(profile: DeviceProfile) -> Self {
        let w = profile.width;
        let h = profile.height;
        let compact = profile.is_compact();
        let margin = if compact { 24 } else { 40 };
        let header_h = if compact { 88 } else { 108 };
        let body_top = header_h + 16;
        let body_bottom = h - if compact { 96 } else { 124 };
        let row_h = if compact { 58 } else { 66 };
        let contents_rows = ((body_bottom.saturating_sub(body_top)) / row_h).max(1) as usize;
        let search_h = if compact { 216 } else { 300 };
        let search_box = Rect::new(margin, header_h + 24, w - 2 * margin, search_h);
        let results_top = search_box.bottom() + 20 + 64 + 36;
        let hit_h = if compact { 106 } else { 119 };
        let result_rows = ((body_bottom.saturating_sub(results_top)) / hit_h).max(1) as usize;
        let key_w = if compact { 196 } else { 240 };
        let key_h = if compact { 104 } else { 140 };
        let key_gap = if compact { 18 } else { 24 };
        let pad_x = (w - (3 * key_w + 2 * key_gap)) / 2;
        let pad_y = if compact { 248 } else { 330 };
        Self {
            w,
            h,
            compact,
            margin,
            header_h,
            body_top,
            body_bottom,
            row_h,
            contents_rows,
            search_box,
            results_top,
            hit_h,
            result_rows,
            key_w,
            key_h,
            key_gap,
            pad_x,
            pad_y,
        }
    }
}

const SEARCH_INK_W: f32 = 3.2;

/// Headings that make up the contents. Chapters and sections always; sub-sections only when
/// the document is small enough that they do not drown the rest.
pub(super) fn build_outline(manifest: &DocManifest) -> Vec<OutlineEntry> {
    let mut seq = 0u32;
    let all: Vec<OutlineEntry> = manifest
        .pages
        .iter()
        .flat_map(|p| p.blocks.iter())
        .filter_map(|b| match b.kind {
            BlockKind::Heading(level) if level <= 3 => {
                // The paginator numbers every level-2 heading it draws, in order.
                let section = (level == 2).then(|| {
                    seq += 1;
                    seq
                });
                let title = b
                    .text_excerpt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                (!title.is_empty()).then_some(OutlineEntry {
                    level,
                    title,
                    page: b.page,
                    section,
                })
            }
            _ => None,
        })
        .collect();
    let top = all.iter().filter(|e| e.level <= 2).count();
    let max_level = if top < 12 { 3 } else { 2 };
    all.into_iter().filter(|e| e.level <= max_level).collect()
}

/// Index of the heading the reader is in: the last one starting on or before `page`.
pub(super) fn current_entry(outline: &[OutlineEntry], page: usize) -> Option<usize> {
    outline.iter().rposition(|e| e.page <= page)
}

fn list_pages(len: usize, per_page: usize) -> usize {
    len.div_ceil(per_page).max(1)
}

impl NavState {
    pub(super) fn new(
        manifest: &DocManifest,
        page: usize,
        tab: NavTab,
        profile: DeviceProfile,
    ) -> Self {
        let lay = NavLayout::for_profile(profile);
        let outline = build_outline(manifest);
        let contents_page = current_entry(&outline, page).unwrap_or(0) / lay.contents_rows;
        Self {
            tab,
            outline,
            contents_page,
            search_strokes: Vec::new(),
            search_active: None,
            search_busy: false,
            search_rx: None,
            search_result: None,
            search_error: None,
            results_page: 0,
            page_input: String::new(),
        }
    }

    fn list_len_and_rows(&self, lay: &NavLayout) -> (usize, usize) {
        match self.tab {
            NavTab::Contents => (self.outline.len(), lay.contents_rows),
            NavTab::Search => (
                self.search_result.as_ref().map_or(0, |r| r.hits.len()),
                lay.result_rows,
            ),
            NavTab::GoTo => (0, 1),
        }
    }

    /// Moves the current tab's list by `delta` pages; false when already at an end.
    pub(super) fn turn_list(&mut self, delta: i32, profile: DeviceProfile) -> bool {
        let lay = NavLayout::for_profile(profile);
        let (len, rows) = self.list_len_and_rows(&lay);
        let pages = list_pages(len, rows);
        let cur = match self.tab {
            NavTab::Contents => &mut self.contents_page,
            NavTab::Search => &mut self.results_page,
            NavTab::GoTo => return false,
        };
        let next = (*cur as i64 + delta as i64).clamp(0, pages as i64 - 1) as usize;
        let moved = next != *cur;
        *cur = next;
        moved
    }
}

/// What the navigator draws, copied out of the reader so drawing can borrow the canvas.
struct NavView {
    tab: NavTab,
    page_idx: usize,
    page_count: usize,
    jump_origin: Option<usize>,
    outline: Vec<OutlineEntry>,
    contents_page: usize,
    strokes: Vec<Stroke>,
    busy: bool,
    result: Option<DocSearchResponse>,
    error: Option<String>,
    results_page: usize,
    page_input: String,
}

impl App {
    #[cfg(test)]
    fn screen_reader_nav(&self) -> Option<&NavState> {
        match &self.screen {
            Screen::Reader(r) => r.nav.as_deref(),
            _ => None,
        }
    }

    pub(super) fn nav_open(&self) -> bool {
        matches!(&self.screen, Screen::Reader(r) if r.nav.is_some())
    }

    /// Input while the navigator is open. Only its own buttons, the search box and the
    /// physical buttons act; nothing reaches the page underneath.
    pub(super) fn handle_nav_event(
        &mut self,
        ev: InputEvent,
        backend: &mut dyn PlatformBackend,
    ) -> Result<Rect> {
        let lay = NavLayout::for_profile(self.profile);
        let search_box = lay.search_box;
        let mut dirty = Rect::new(0, 0, 0, 0);
        match ev {
            InputEvent::ForceRefresh => {
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FullClear));
            }
            InputEvent::TouchTap { x, y } => {
                if let Some(action) = self.hit_button(x, y) {
                    self.trigger_action(action, backend)?;
                }
            }
            InputEvent::PenDown { x, y, pressure } => {
                if let Some(action) = self.hit_button(x as u32, y as u32) {
                    self.trigger_action(action, backend)?;
                    return Ok(dirty);
                }
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(nav) = r.nav.as_mut() {
                        if nav.tab == NavTab::Search
                            && !nav.search_busy
                            && search_box.contains(x as u32, y as u32)
                        {
                            nav.search_active = Some(Stroke {
                                id: Uuid::new_v4().to_string()[..8].to_string(),
                                page: 0,
                                tool: ToolKind::Pen,
                                width: SEARCH_INK_W,
                                points: vec![StrokePoint { x, y, pressure }],
                                timestamp_ms: now_ms(),
                                author_is_ai: false,
                            });
                            dirty = self.canvas.draw_pen_segment(
                                x,
                                y,
                                x,
                                y,
                                SEARCH_INK_W,
                                0,
                                Some(search_box),
                            );
                        }
                    }
                }
            }
            InputEvent::PenMove { x, y, pressure } => {
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(stroke) = r.nav.as_mut().and_then(|n| n.search_active.as_mut()) {
                        let x = x.clamp(search_box.x as f32, (search_box.right() - 1) as f32);
                        let y = y.clamp(search_box.y as f32, (search_box.bottom() - 1) as f32);
                        let prev = *stroke.points.last().unwrap();
                        let (dx, dy) = (x - prev.x, y - prev.y);
                        if dx * dx + dy * dy >= 4.0 {
                            dirty = self.canvas.draw_pen_segment(
                                prev.x,
                                prev.y,
                                x,
                                y,
                                SEARCH_INK_W,
                                0,
                                Some(search_box),
                            );
                            stroke.points.push(StrokePoint { x, y, pressure });
                        }
                    }
                }
            }
            InputEvent::PenUp => {
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(nav) = r.nav.as_mut() {
                        if let Some(s) = nav.search_active.take() {
                            nav.search_strokes.push(s);
                        }
                    }
                }
            }
            InputEvent::PenCancel => {
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(nav) = r.nav.as_mut() {
                        nav.search_active = None;
                    }
                }
            }
            InputEvent::ButtonPress(PhysicalButton::Left) => {
                self.trigger_action(UiAction::NavListPrev, backend)?;
            }
            InputEvent::ButtonPress(PhysicalButton::Right) => {
                self.trigger_action(UiAction::NavListNext, backend)?;
            }
            InputEvent::ButtonPress(PhysicalButton::Home) => {
                self.trigger_action(UiAction::CloseNav, backend)?;
            }
            InputEvent::ButtonPress(btn) => self.handle_physical_button(btn, backend)?,
            _ => {}
        }
        Ok(dirty)
    }

    pub(super) fn nav_action(&mut self, action: UiAction) {
        let profile = self.profile;
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        let mut refresh = RefreshMode::FastUi;
        match action {
            UiAction::OpenNav(tab) => {
                r.selection = None;
                r.comment_view = CommentView::Closed;
                r.comments_overlay_rect = None;
                match r.nav.as_mut() {
                    Some(nav) => nav.tab = tab,
                    None => {
                        r.nav = Some(Box::new(NavState::new(
                            &r.manifest,
                            r.page_idx,
                            tab,
                            profile,
                        )));
                        refresh = RefreshMode::Crisp;
                    }
                }
            }
            UiAction::CloseNav => {
                r.nav = None;
                refresh = RefreshMode::Crisp;
            }
            UiAction::NavListPrev | UiAction::NavListNext => {
                let delta = if action == UiAction::NavListPrev {
                    -1
                } else {
                    1
                };
                let moved = r.nav.as_mut().is_some_and(|n| n.turn_list(delta, profile));
                if !moved {
                    return;
                }
            }
            UiAction::NavJump(page) => {
                self.go_to_page(page, true);
                return;
            }
            UiAction::NavReturn => {
                if let Some(origin) = r.jump_origin {
                    self.go_to_page(origin, true);
                }
                return;
            }
            UiAction::NavSearchRun => {
                let doc_id = r.manifest.summary.id.clone();
                let Some(nav) = r.nav.as_mut() else {
                    return;
                };
                if nav.search_busy {
                    return;
                }
                if nav.search_strokes.is_empty() {
                    nav.search_error = Some("Write a word or phrase in the box first.".into());
                } else {
                    nav.search_busy = true;
                    nav.search_error = None;
                    let req = DocSearchRequest {
                        query: None,
                        strokes: nav.search_strokes.clone(),
                        device: (profile.id != DeviceId::Rm1).then_some(profile.id),
                    };
                    let (tx, rx) = mpsc::channel();
                    nav.search_rx = Some(rx);
                    let client = self.client.clone();
                    thread::spawn(move || {
                        let _ = tx.send(client.search_doc(&doc_id, &req));
                    });
                }
            }
            UiAction::NavSearchClear => {
                if let Some(nav) = r.nav.as_mut() {
                    if nav.search_busy {
                        return;
                    }
                    nav.search_strokes.clear();
                    nav.search_result = None;
                    nav.search_error = None;
                    nav.results_page = 0;
                }
            }
            UiAction::NavDigit(d) => {
                if let Some(nav) = r.nav.as_mut() {
                    if nav.page_input.len() < 5 {
                        nav.page_input.push(char::from(b'0' + d.min(9)));
                    }
                }
            }
            UiAction::NavBackspace => {
                if let Some(nav) = r.nav.as_mut() {
                    nav.page_input.pop();
                }
            }
            UiAction::NavGo => {
                let count = r.manifest.pages.len();
                let typed = r
                    .nav
                    .as_ref()
                    .and_then(|n| n.page_input.parse::<usize>().ok());
                match typed {
                    Some(n) if n >= 1 && n <= count => {
                        self.go_to_page(n - 1, true);
                        return;
                    }
                    _ => {
                        if let Some(nav) = r.nav.as_mut() {
                            nav.page_input.clear();
                        }
                    }
                }
            }
            _ => return,
        }
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::Full(refresh));
    }

    /// Picks up a finished search, if any.
    pub(super) fn poll_nav_search(&mut self) {
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        let Some(nav) = r.nav.as_mut() else {
            return;
        };
        let Some(rx) = &nav.search_rx else {
            return;
        };
        let outcome = match rx.try_recv() {
            Ok(res) => res,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("the search stopped")),
        };
        nav.search_rx = None;
        nav.search_busy = false;
        match outcome {
            Ok(resp) => {
                nav.search_result = Some(resp);
                nav.results_page = 0;
                nav.search_error = None;
            }
            Err(e) => {
                let msg = e.to_string();
                nav.search_error = Some(if msg.len() > 140 {
                    format!(
                        "{}…",
                        &msg[..msg.char_indices().nth(140).map_or(msg.len(), |(i, _)| i)]
                    )
                } else {
                    msg
                });
            }
        }
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
    }

    pub(super) fn render_nav(&mut self) {
        let lay = NavLayout::for_profile(self.profile);
        let view = {
            let Screen::Reader(r) = &self.screen else {
                return;
            };
            let Some(nav) = r.nav.as_ref() else {
                return;
            };
            NavView {
                tab: nav.tab,
                page_idx: r.page_idx,
                page_count: r.manifest.pages.len().max(1),
                jump_origin: r.jump_origin,
                outline: nav.outline.clone(),
                contents_page: nav.contents_page,
                strokes: nav.search_strokes.clone(),
                busy: nav.search_busy,
                result: nav.search_result.clone(),
                error: nav.search_error.clone(),
                results_page: nav.results_page,
                page_input: nav.page_input.clone(),
            }
        };
        self.canvas.clear(255);
        self.draw_nav_header(&lay, &view);
        match view.tab {
            NavTab::Contents => self.draw_nav_contents(&lay, &view),
            NavTab::Search => self.draw_nav_search(&lay, &view),
            NavTab::GoTo => self.draw_nav_goto(&lay, &view),
        }
    }

    fn draw_nav_header(&mut self, lay: &NavLayout, v: &NavView) {
        let mut x = lay.margin;
        let btn_y = if lay.compact { 20 } else { 28 };
        let btn_h = if lay.compact { 48 } else { 56 };
        let tab_specs = if lay.compact {
            [
                (NavTab::Contents, "CONTENTS", 170),
                (NavTab::Search, "SEARCH", 142),
                (NavTab::GoTo, "GO TO", 146),
            ]
        } else {
            [
                (NavTab::Contents, "CONTENTS", 220),
                (NavTab::Search, "SEARCH", 180),
                (NavTab::GoTo, "GO TO PAGE", 240),
            ]
        };
        for (tab, label, w) in tab_specs {
            self.draw_swiss_pill_opt(
                Rect::new(x, btn_y, w, btn_h),
                label,
                v.tab == tab,
                UiAction::OpenNav(tab),
                true,
            );
            x += w + if lay.compact { 10 } else { 14 };
        }
        let close_w = if lay.compact { 116 } else { 140 };
        let close = Rect::new(lay.w - lay.margin - close_w, btn_y, close_w, btn_h);
        self.draw_swiss_pill_opt(close, "CLOSE", false, UiAction::CloseNav, true);
        let here = format!("PAGE {} / {}", v.page_idx + 1, v.page_count);
        let here_sz = if lay.compact { 17.5 } else { 20.0 };
        let w = self.text.measure_width(&here, here_sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            (close.x as f32 - if lay.compact { 18.0 } else { 28.0 } - w).round() as i32,
            (btn_y + (btn_h - 20) / 2) as i32,
            &here,
            here_sz,
            60,
            FontStyle::Mono,
            None,
        );
        self.canvas.draw_hline(0, lay.header_h - 2, lay.w, 2, 18);
    }

    fn draw_nav_footer(&mut self, lay: &NavLayout, page: usize, pages: usize, hint: &str) {
        self.canvas
            .draw_hline(0, lay.body_bottom + 8, lay.w, 2, 200);
        let y = lay.body_bottom + if lay.compact { 18 } else { 26 };
        let btn_w = if lay.compact { 164 } else { 200 };
        let btn_h = if lay.compact { 52 } else { 60 };
        if pages > 1 {
            self.draw_swiss_pill_opt(
                Rect::new(lay.margin, y, btn_w, btn_h),
                "< PREV",
                false,
                UiAction::NavListPrev,
                true,
            );
            self.draw_swiss_pill_opt(
                Rect::new(lay.w - lay.margin - btn_w, y, btn_w, btn_h),
                "NEXT >",
                false,
                UiAction::NavListNext,
                true,
            );
        }
        let label = if pages > 1 {
            format!("{} / {}   {hint}", page + 1, pages)
        } else {
            hint.to_string()
        };
        let sz = if lay.compact { 16.5 } else { 19.0 };
        let w = self.text.measure_width(&label, sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            ((lay.w as f32 - w) * 0.5).round() as i32,
            (y + (btn_h - 19) / 2) as i32,
            &label,
            sz,
            90,
            FontStyle::Mono,
            None,
        );
    }

    fn draw_nav_contents(&mut self, lay: &NavLayout, v: &NavView) {
        if v.outline.is_empty() {
            self.draw_centered_note(
                lay,
                "This document has no headings. Use GO TO PAGE or SEARCH.",
                lay.body_top + 180,
            );
            return;
        }
        let current = current_entry(&v.outline, v.page_idx);
        let top_level = v.outline.iter().map(|e| e.level).min().unwrap_or(1);
        let start = v.contents_page * lay.contents_rows;
        for (i, e) in v
            .outline
            .iter()
            .enumerate()
            .skip(start)
            .take(lay.contents_rows)
        {
            let y = lay.body_top + (i - start) as u32 * lay.row_h;
            let (size, style, color) = match (e.level, lay.compact) {
                (1, false) => (27.0, FontStyle::SansBold, 10),
                (1, true) => (23.0, FontStyle::SansBold, 10),
                (2, false) => (23.0, FontStyle::SansBold, 30),
                (2, true) => (20.0, FontStyle::SansBold, 30),
                (_, false) => (23.0, FontStyle::Serif, 60),
                (_, true) => (20.0, FontStyle::Serif, 60),
            };
            let indent = u32::from(e.level - top_level) * if lay.compact { 34 } else { 48 };
            if Some(i) == current {
                self.canvas
                    .fill_rect(Rect::new(lay.margin / 2 + 4, y + 10, 8, lay.row_h - 20), 18);
            }
            let num = format!("{}", e.page + 1);
            let num_sz = if lay.compact { 19.0 } else { 22.0 };
            let nw = self.text.measure_width(&num, num_sz, FontStyle::Mono);
            let row_x = lay.margin + 12 + indent;
            let mut tx = row_x;
            if let Some(n) = e.section {
                let k = format!("§ {n:02}");
                self.text.draw_text(
                    &mut self.canvas,
                    tx as i32,
                    (y as f32 + (lay.row_h as f32 - 17.0) * 0.5).round() as i32,
                    &k,
                    if lay.compact { 15.0 } else { 17.0 },
                    120,
                    FontStyle::Mono,
                    None,
                );
                tx += if lay.compact { 64 } else { 78 };
            }
            let max_w = (lay.w - lay.margin) as f32 - nw - 30.0 - tx as f32;
            let title = self.text.fit_text(&e.title, size, style, max_w);
            self.text.draw_text(
                &mut self.canvas,
                tx as i32,
                (y as f32 + (lay.row_h as f32 - size) * 0.5 - 2.0).round() as i32,
                &title,
                size,
                color,
                style,
                None,
            );
            self.text.draw_text(
                &mut self.canvas,
                (lay.w as f32 - lay.margin as f32 - nw).round() as i32,
                (y as f32 + (lay.row_h as f32 - num_sz) * 0.5).round() as i32,
                &num,
                num_sz,
                40,
                FontStyle::Mono,
                None,
            );
            self.canvas.draw_hline(
                row_x,
                y + lay.row_h - 1,
                (lay.w - lay.margin).saturating_sub(row_x),
                1,
                225,
            );
            self.buttons.push(UiButton {
                rect: Rect::new(lay.margin / 2, y, lay.w - lay.margin, lay.row_h),
                action: UiAction::NavJump(e.page),
            });
        }
        let pages = list_pages(v.outline.len(), lay.contents_rows);
        self.draw_nav_footer(lay, v.contents_page, pages, "TAP A LINE TO GO THERE");
    }

    fn draw_nav_search(&mut self, lay: &NavLayout, v: &NavView) {
        let search_box = lay.search_box;
        self.canvas.stroke_rect(search_box, 3, 18);
        if v.strokes.is_empty() {
            let hint = "Write a word or phrase here";
            let h_sz = if lay.compact { 25.0 } else { 30.0 };
            let w = self.text.measure_width(hint, h_sz, FontStyle::SerifItalic);
            self.text.draw_text(
                &mut self.canvas,
                (search_box.x as f32 + (search_box.w as f32 - w) * 0.5).round() as i32,
                (search_box.y + search_box.h / 2 - 16) as i32,
                hint,
                h_sz,
                165,
                FontStyle::SerifItalic,
                None,
            );
        }
        for s in &v.strokes {
            replay_stroke(&mut self.canvas, s, Some(search_box));
        }

        let row_y = search_box.bottom() + 20;
        let run_w = if lay.compact { 184 } else { 220 };
        let clr_w = if lay.compact { 144 } else { 170 };
        let btn_h = if lay.compact { 56 } else { 64 };
        self.draw_swiss_pill_opt(
            Rect::new(lay.margin, row_y, run_w, btn_h),
            if v.busy { "SEARCHING" } else { "SEARCH" },
            true,
            UiAction::NavSearchRun,
            true,
        );
        self.draw_swiss_pill_opt(
            Rect::new(lay.margin + run_w + 16, row_y, clr_w, btn_h),
            "CLEAR",
            false,
            UiAction::NavSearchClear,
            true,
        );
        let status = if v.busy {
            "Reading your handwriting, then searching…".to_string()
        } else if let Some(err) = &v.error {
            err.clone()
        } else if let Some(res) = &v.result {
            let shown = if res.total > res.hits.len() {
                format!(" (first {} shown)", res.hits.len())
            } else {
                String::new()
            };
            match res.total {
                0 if res.query.is_empty() => {
                    "Could not read the handwriting. Clear and try again.".into()
                }
                0 => format!("No matches for “{}”", res.query),
                1 => format!("1 match for “{}”", res.query),
                n => format!("{n} matches for “{}”{shown}", res.query),
            }
        } else {
            "Tap SEARCH when you have written your query.".into()
        };
        let status_x = lay.margin + run_w + 16 + clr_w + 20;
        let st_sz = if lay.compact { 21.0 } else { 25.0 };
        let status = self.text.fit_text(
            &status,
            st_sz,
            FontStyle::Serif,
            lay.w.saturating_sub(lay.margin + status_x) as f32,
        );
        self.text.draw_text(
            &mut self.canvas,
            status_x as i32,
            (row_y + 16) as i32,
            &status,
            st_sz,
            30,
            FontStyle::Serif,
            None,
        );

        let Some(res) = &v.result else {
            return;
        };
        self.canvas
            .draw_hline(0, lay.results_top - 12, lay.w, 2, 18);
        let start = v.results_page * lay.result_rows;
        let text_x = lay.margin + if lay.compact { 100 } else { 136 };
        let text_w = lay.w.saturating_sub(lay.margin + text_x) as f32;
        for (i, hit) in res
            .hits
            .iter()
            .enumerate()
            .skip(start)
            .take(lay.result_rows)
        {
            let y = lay.results_top + (i - start) as u32 * lay.hit_h;
            let pg = format!("p.{}", hit.page + 1);
            self.text.draw_text(
                &mut self.canvas,
                lay.margin as i32,
                (y + 14) as i32,
                &pg,
                if lay.compact { 22.0 } else { 26.0 },
                10,
                FontStyle::Mono,
                None,
            );
            if !hit.section.is_empty() {
                let sec = self.text.fit_text(
                    &hit.section,
                    if lay.compact { 17.0 } else { 19.0 },
                    FontStyle::SansBold,
                    text_w,
                );
                self.text.draw_text(
                    &mut self.canvas,
                    text_x as i32,
                    (y + 10) as i32,
                    &sec,
                    if lay.compact { 17.0 } else { 19.0 },
                    95,
                    FontStyle::SansBold,
                    None,
                );
            }
            let snip_sz = if lay.compact { 20.0 } else { 23.0 };
            let mut lines = self
                .text
                .wrap_text(&hit.snippet, snip_sz, FontStyle::Serif, text_w);
            if lines.len() > 2 {
                lines.truncate(2);
                let last = format!("{} …", lines[1].trim_end_matches(" …"));
                lines[1] = self.text.fit_text(&last, snip_sz, FontStyle::Serif, text_w);
            }
            for (k, line) in lines.iter().enumerate() {
                self.text.draw_text(
                    &mut self.canvas,
                    text_x as i32,
                    (y + 36 + k as u32 * if lay.compact { 29 } else { 33 }) as i32,
                    line,
                    snip_sz,
                    20,
                    FontStyle::Serif,
                    None,
                );
            }
            self.canvas.draw_hline(
                lay.margin,
                y + lay.hit_h - 2,
                lay.w - 2 * lay.margin,
                1,
                215,
            );
            self.buttons.push(UiButton {
                rect: Rect::new(lay.margin / 2, y, lay.w - lay.margin, lay.hit_h),
                action: UiAction::NavJump(hit.page),
            });
        }
        let pages = list_pages(res.hits.len(), lay.result_rows);
        self.draw_nav_footer(lay, v.results_page, pages, "TAP A RESULT TO GO THERE");
    }

    fn draw_nav_goto(&mut self, lay: &NavLayout, v: &NavView) {
        let wide = 3 * lay.key_w + 2 * lay.key_gap;
        let disp_y = if lay.compact { 120 } else { 150 };
        let disp_h = if lay.compact { 98 } else { 130 };
        let display = Rect::new(lay.pad_x, disp_y, wide, disp_h);
        self.canvas.stroke_rect(display, 3, 18);
        if v.page_input.is_empty() {
            let hint = "Page number";
            let h_sz = if lay.compact { 28.0 } else { 34.0 };
            let w = self.text.measure_width(hint, h_sz, FontStyle::SerifItalic);
            self.text.draw_text(
                &mut self.canvas,
                (display.x as f32 + (display.w as f32 - w) * 0.5).round() as i32,
                (display.y + (disp_h - 34) / 2) as i32,
                hint,
                h_sz,
                165,
                FontStyle::SerifItalic,
                None,
            );
        } else {
            let sz = if lay.compact { 50.0 } else { 64.0 };
            let w = self.text.measure_width(&v.page_input, sz, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (display.x as f32 + (display.w as f32 - w) * 0.5).round() as i32,
                (display.y + (disp_h - sz as u32) / 2) as i32,
                &v.page_input,
                sz,
                10,
                FontStyle::Mono,
                None,
            );
        }
        let of = format!("of {}", v.page_count);
        let w = self.text.measure_width(&of, 20.0, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            ((lay.w as f32 - w) * 0.5).round() as i32,
            (display.bottom() + 10) as i32,
            &of,
            20.0,
            90,
            FontStyle::Mono,
            None,
        );

        let keys: [(&str, UiAction); 12] = [
            ("1", UiAction::NavDigit(1)),
            ("2", UiAction::NavDigit(2)),
            ("3", UiAction::NavDigit(3)),
            ("4", UiAction::NavDigit(4)),
            ("5", UiAction::NavDigit(5)),
            ("6", UiAction::NavDigit(6)),
            ("7", UiAction::NavDigit(7)),
            ("8", UiAction::NavDigit(8)),
            ("9", UiAction::NavDigit(9)),
            ("DEL", UiAction::NavBackspace),
            ("0", UiAction::NavDigit(0)),
            ("GO", UiAction::NavGo),
        ];
        for (i, (label, action)) in keys.into_iter().enumerate() {
            let (col, row) = ((i % 3) as u32, (i / 3) as u32);
            let r = Rect::new(
                lay.pad_x + col * (lay.key_w + lay.key_gap),
                lay.pad_y + row * (lay.key_h + lay.key_gap),
                lay.key_w,
                lay.key_h,
            );
            let dark = label == "GO";
            self.canvas.fill_rect(r, if dark { 18 } else { 255 });
            self.canvas.stroke_rect(r, 3, 18);
            let size = match (label.len() > 1, lay.compact) {
                (true, true) => 28.0,
                (true, false) => 34.0,
                (false, true) => 42.0,
                (false, false) => 52.0,
            };
            let w = self.text.measure_width(label, size, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (r.x as f32 + (r.w as f32 - w) * 0.5).round() as i32,
                (r.y as f32 + (r.h as f32 - size) * 0.5 - 2.0).round() as i32,
                label,
                size,
                if dark { 255 } else { 18 },
                FontStyle::Mono,
                None,
            );
            self.buttons.push(UiButton { rect: r, action });
        }

        let half = (wide - lay.key_gap) / 2;
        let y = lay.pad_y + 4 * (lay.key_h + lay.key_gap) + 12;
        let pill_h = if lay.compact { 60 } else { 72 };
        self.draw_swiss_pill_opt(
            Rect::new(lay.pad_x, y, half, pill_h),
            "FIRST PAGE",
            false,
            UiAction::NavJump(0),
            true,
        );
        self.draw_swiss_pill_opt(
            Rect::new(lay.pad_x + half + lay.key_gap, y, half, pill_h),
            "LAST PAGE",
            false,
            UiAction::NavJump(v.page_count - 1),
            true,
        );
        if let Some(origin) = v.jump_origin.filter(|o| *o != v.page_idx) {
            self.draw_swiss_pill_opt(
                Rect::new(lay.pad_x, y + pill_h + 18, wide, pill_h),
                &format!("BACK TO PAGE {}", origin + 1),
                true,
                UiAction::NavReturn,
                true,
            );
        }
        self.draw_centered_note(
            lay,
            "Tip: tap the page counter at the top of any page to come here.",
            (y + pill_h * 2 + 42).min(lay.h.saturating_sub(48)),
        );
    }

    fn draw_centered_note(&mut self, lay: &NavLayout, note: &str, y: u32) {
        let sz = if lay.compact { 20.0 } else { 24.0 };
        let w = self.text.measure_width(note, sz, FontStyle::SerifItalic);
        self.text.draw_text(
            &mut self.canvas,
            ((lay.w as f32 - w) * 0.5).round() as i32,
            y as i32,
            note,
            sz,
            110,
            FontStyle::SerifItalic,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::{BlockAnchor, DocKind, DocStatus, PageMeta};

    fn heading(page: usize, level: u8, text: &str) -> BlockAnchor {
        BlockAnchor {
            id: format!("h{page}{text}"),
            page,
            kind: BlockKind::Heading(level),
            bbox: Rect::new(0, 0, 1, 1),
            margin_bbox: Rect::new(0, 0, 1, 1),
            source_file: None,
            source_lines: None,
            text_excerpt: text.into(),
        }
    }

    fn manifest(pages: Vec<Vec<BlockAnchor>>) -> DocManifest {
        DocManifest {
            summary: DocSummary {
                id: "d".into(),
                title: "T".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                status: DocStatus::Unread,
                page_count: pages.len(),
                created_at: String::new(),
                updated_at: String::new(),
                source_path: None,
                source_url: None,
                author: None,
                annotation_count: 0,
                reply_count: 0,
                archived: false,
                last_page: None,
            },
            pages: pages
                .into_iter()
                .enumerate()
                .map(|(i, blocks)| PageMeta {
                    index: i,
                    width: DeviceProfile::RM1.width,
                    height: DeviceProfile::RM1.height,
                    margin_divider_x: 956,
                    blocks,
                })
                .collect(),
        }
    }

    #[test]
    fn outline_keeps_subsections_only_for_small_documents() {
        let small = manifest(vec![
            vec![heading(0, 1, "Book"), heading(0, 2, "Intro")],
            vec![heading(1, 3, "Detail"), heading(1, 4, "Too deep")],
        ]);
        let o = build_outline(&small);
        assert_eq!(
            o.iter()
                .map(|e| (e.level, e.page, e.section))
                .collect::<Vec<_>>(),
            vec![(1, 0, None), (2, 0, Some(1)), (3, 1, None)]
        );

        let pages: Vec<Vec<BlockAnchor>> = (0..14)
            .map(|p| vec![heading(p, 2, &format!("S{p}")), heading(p, 3, "sub")])
            .collect();
        let big = build_outline(&manifest(pages));
        assert_eq!(big.len(), 14);
        assert!(big.iter().all(|e| e.level == 2));
    }

    #[test]
    fn current_entry_is_the_last_heading_at_or_before_the_page() {
        let o = build_outline(&manifest(vec![
            vec![heading(0, 1, "A")],
            vec![],
            vec![heading(2, 2, "B"), heading(2, 2, "C")],
        ]));
        assert_eq!(current_entry(&o, 0), Some(0));
        assert_eq!(current_entry(&o, 1), Some(0));
        assert_eq!(current_entry(&o, 5), Some(2));
        assert_eq!(current_entry(&[], 3), None);
    }

    #[test]
    fn lists_open_at_the_current_section_and_turn_within_bounds() {
        let profile = DeviceProfile::RM1;
        let lay = NavLayout::for_profile(profile);
        let pages: Vec<Vec<BlockAnchor>> = (0..60)
            .map(|p| vec![heading(p, 2, &format!("S{p}"))])
            .collect();
        let m = manifest(pages);
        let mut nav = NavState::new(&m, 50, NavTab::Contents, profile);
        assert_eq!(nav.contents_page, 50 / lay.contents_rows);
        let last = list_pages(60, lay.contents_rows) - 1;
        while nav.turn_list(1, profile) {}
        assert_eq!(nav.contents_page, last);
        assert!(!nav.turn_list(1, profile));
        while nav.turn_list(-1, profile) {}
        assert_eq!(nav.contents_page, 0);
        nav.tab = NavTab::GoTo;
        assert!(!nav.turn_list(1, profile));
    }

    #[test]
    fn nav_layouts_fit_both_rm1_and_pw3_without_button_overlap() {
        for profile in [DeviceProfile::RM1, DeviceProfile::KINDLE_PW3] {
            let client = DaemonClient::new("http://127.0.0.1:9", None);
            let mut app = App::new_with_profile(client, profile);
            let pages: Vec<Vec<BlockAnchor>> = (0..12)
                .map(|p| vec![heading(p, 2, &format!("Section {p}"))])
                .collect();
            let mut r = ReaderState::new_for_test(manifest(pages), profile);
            for tab in [NavTab::Contents, NavTab::Search, NavTab::GoTo] {
                r.nav = Some(Box::new(NavState::new(&r.manifest, 0, tab, profile)));
                app.screen = Screen::Reader(Box::new(r));
                app.render_screen(Some(90));
                for (i, btn_i) in app.buttons.iter().enumerate() {
                    let b_i = btn_i.rect;
                    assert!(
                        b_i.right() <= profile.width && b_i.bottom() <= profile.height,
                        "tab {tab:?} button {i} out of bounds on {:?}: {b_i:?}",
                        profile.id
                    );
                    for (j, btn_j) in app.buttons.iter().enumerate().skip(i + 1) {
                        assert!(
                            !b_i.intersects(&btn_j.rect),
                            "tab {tab:?} buttons {i} and {j} overlap on {:?}: {b_i:?} vs {:?}",
                            profile.id,
                            btn_j.rect
                        );
                    }
                }
                let Screen::Reader(extracted) = std::mem::replace(&mut app.screen, Screen::Inbox)
                else {
                    unreachable!();
                };
                r = *extracted;
            }
        }
    }

    // ------------------------------------------------------------------ end to end
    //
    // Drives the real reader against a running daemon and saves screenshots:
    //   KAINOTE_E2E_URL=http://127.0.0.1:8799 KAINOTE_E2E_TOKEN=... KAINOTE_E2E_DOC=<id>
    //   KAINOTE_E2E_SHOTS=/some/dir cargo test -p kainote-device e2e_navigator -- --ignored
    // Set KAINOTE_E2E_SEARCH=1 to also read handwriting with the daemon's AI bot.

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

    fn tap(app: &mut App, backend: &mut kainote_hal::headless::HeadlessBackend, action: UiAction) {
        let r = app
            .buttons
            .iter()
            .find(|b| b.action == action)
            .unwrap_or_else(|| panic!("no button for {:?}", std::mem::discriminant(&action)))
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: r.x + r.w / 2,
                y: r.y + r.h / 2,
            },
            backend,
        )
        .unwrap();
        app.render_screen(Some(90));
    }

    fn page(app: &App) -> usize {
        match &app.screen {
            Screen::Reader(r) => r.page_idx,
            _ => panic!("not in the reader"),
        }
    }

    /// Block capitals drawn with the pen: T, T, L.
    fn write_ttl(app: &mut App, backend: &mut kainote_hal::headless::HeadlessBackend) {
        let search_box = NavLayout::for_profile(app.profile).search_box;
        let (bx, by) = (search_box.x as f32 + 420.0, search_box.y as f32 + 70.0);
        let h = 150.0;
        let strokes: Vec<Vec<(f32, f32)>> = vec![
            vec![(bx, by), (bx + 110.0, by)],
            vec![(bx + 55.0, by), (bx + 55.0, by + h)],
            vec![(bx + 150.0, by), (bx + 260.0, by)],
            vec![(bx + 205.0, by), (bx + 205.0, by + h)],
            vec![(bx + 300.0, by), (bx + 300.0, by + h), (bx + 390.0, by + h)],
        ];
        for pts in strokes {
            let mut dense = Vec::new();
            for w in pts.windows(2) {
                for i in 0..=20 {
                    let t = i as f32 / 20.0;
                    dense.push((
                        w[0].0 + (w[1].0 - w[0].0) * t,
                        w[0].1 + (w[1].1 - w[0].1) * t,
                    ));
                }
            }
            let (x0, y0) = dense[0];
            app.handle_event(
                InputEvent::PenDown {
                    x: x0,
                    y: y0,
                    pressure: 0.6,
                },
                backend,
            )
            .unwrap();
            for &(x, y) in &dense[1..] {
                app.handle_event(
                    InputEvent::PenMove {
                        x,
                        y,
                        pressure: 0.6,
                    },
                    backend,
                )
                .unwrap();
            }
            app.handle_event(InputEvent::PenUp, backend).unwrap();
        }
        app.render_screen(Some(90));
    }

    #[test]
    #[ignore]
    fn e2e_navigator() {
        let (Ok(url), Ok(doc)) = (
            std::env::var("KAINOTE_E2E_URL"),
            std::env::var("KAINOTE_E2E_DOC"),
        ) else {
            return;
        };
        let token = std::env::var("KAINOTE_E2E_TOKEN").ok();
        let shots = std::path::PathBuf::from(
            std::env::var("KAINOTE_E2E_SHOTS").unwrap_or_else(|_| "/tmp/kainote-e2e".into()),
        );
        std::fs::create_dir_all(&shots).unwrap();
        let mut backend = kainote_hal::headless::HeadlessBackend::default();
        let mut app = App::new(DaemonClient::new(&url, token.clone()));
        app.journal = LocalJournal::open_at(shots.join("journal"));
        app.docs = app.client.list_docs().unwrap();
        let idx = app
            .docs
            .iter()
            .position(|d| d.id == doc)
            .expect("doc listed");
        let start = app.docs[idx].last_page.unwrap_or(0);

        // Opens where it was left, with the new rail buttons.
        app.open_document(idx);
        assert_eq!(page(&app), start);
        app.render_screen(Some(90));
        shot(&app, &shots, "01-reader");

        // CONTENTS opens at the current section; turn its pages; jump.
        tap(&mut app, &mut backend, UiAction::OpenNav(NavTab::Contents));
        assert!(app.nav_open());
        shot(&app, &shots, "02-contents");
        tap(&mut app, &mut backend, UiAction::NavListNext);
        shot(&app, &shots, "03-contents-next");
        let target = app
            .buttons
            .iter()
            .filter_map(|b| match b.action {
                UiAction::NavJump(p) if p != page(&app) => Some(p),
                _ => None,
            })
            .nth(3)
            .expect("a contents row");
        tap(&mut app, &mut backend, UiAction::NavJump(target));
        assert!(!app.nav_open());
        assert_eq!(page(&app), target);
        shot(&app, &shots, "04-after-jump");

        // GO TO PAGE from the page counter: 1, 2, GO.
        tap(&mut app, &mut backend, UiAction::OpenNav(NavTab::GoTo));
        tap(&mut app, &mut backend, UiAction::NavDigit(1));
        tap(&mut app, &mut backend, UiAction::NavDigit(2));
        shot(&app, &shots, "05-goto");
        tap(&mut app, &mut backend, UiAction::NavGo);
        assert_eq!(page(&app), 11);
        tap(&mut app, &mut backend, UiAction::OpenNav(NavTab::GoTo));
        shot(&app, &shots, "06-goto-back-button");
        tap(&mut app, &mut backend, UiAction::NavReturn);
        assert_eq!(page(&app), target);

        // SEARCH with handwriting, read by the daemon's bot.
        if std::env::var("KAINOTE_E2E_SEARCH").is_ok() {
            tap(&mut app, &mut backend, UiAction::OpenNav(NavTab::Search));
            write_ttl(&mut app, &mut backend);
            shot(&app, &shots, "07-search-ink");
            tap(&mut app, &mut backend, UiAction::NavSearchRun);
            shot(&app, &shots, "08-search-busy");
            let t0 = Instant::now();
            while app.screen_reader_nav().is_some_and(|n| n.search_busy)
                && t0.elapsed() < Duration::from_secs(200)
            {
                std::thread::sleep(Duration::from_millis(300));
                app.poll_nav_search();
            }
            app.render_screen(Some(90));
            shot(&app, &shots, "09-search-results");
            let nav = app.screen_reader_nav().expect("nav still open");
            let res = nav.search_result.clone().expect("search finished");
            eprintln!("read query: {:?}, {} matches", res.query, res.total);
            assert!(res.total > 0, "no matches for {:?}", res.query);
            let first = res.hits[0].page;
            tap(&mut app, &mut backend, UiAction::NavJump(first));
            assert_eq!(page(&app), first);
        }

        // Back in the inbox the daemon knows the page; reopening lands there.
        let here = page(&app);
        tap(&mut app, &mut backend, UiAction::BackToInbox);
        std::thread::sleep(Duration::from_millis(400));
        app.docs = app.client.list_docs().unwrap();
        let idx = app.docs.iter().position(|d| d.id == doc).unwrap();
        assert_eq!(app.docs[idx].last_page, Some(here));
        app.open_document(idx);
        assert_eq!(page(&app), here);
    }
}

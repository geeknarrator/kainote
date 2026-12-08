use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Local, Utc};
use kainote_hal::icons::{draw_battery_icon, draw_dot_bar, draw_icon, fill_dither_light, Icon};
use kainote_hal::{
    Canvas, FontStyle, InputEvent, PhysicalButton, PlatformBackend, RefreshMode, TextRenderer,
};
use kainote_protocol::{
    AppInkResponse, AppSummary, AskInlineRequest, AskInlineResponse, AutosaveRequest, BlockKind,
    DeviceId, DeviceProfile, DocCategory, DocManifest, DocSearchRequest, DocSearchResponse,
    DocStatus, DocSummary, InlineReply, Rect, ReviewSubmission, SketchAskRequest,
    SketchAskResponse, SketchTaskStatus, Stamp, StampKind, Stroke, StrokePoint, ToolKind,
};
use uuid::Uuid;

use crate::client::DaemonClient;
use crate::journal::{JournalEntry, LocalJournal};

mod nav;
use nav::{NavState, NavTab};

const BRAND_NAME: &str = "KAINOTE";
const BRAND_TAGLINE: &str = "BUILT FOR THINKERS";

/// Responsive UI chrome metrics computed from a target `DeviceProfile`.
#[derive(Debug, Clone, Copy)]
struct UiLayout {
    w: u32,
    h: u32,
    compact: bool,
    reader_top_h: u32,
    rail_w: u32,
    inbox_top_h: u32,
    inbox_tab_h: u32,
    inbox_bottom_h: u32,
    inbox_bottom_y: u32,
    inbox_row_h: u32,
    inbox_rows_per_page: usize,
    comments_overlay_rect: Rect,
}

impl UiLayout {
    const fn for_profile(profile: DeviceProfile) -> Self {
        let w = profile.width;
        let h = profile.height;
        let compact = profile.is_compact();
        let reader_top_h = if compact { 58 } else { 64 };
        let rail_w = if compact { 54 } else { 60 };
        let inbox_top_h = if compact { 84 } else { 96 };
        let inbox_tab_h = if compact { 62 } else { 74 };
        let inbox_bottom_h = if compact { 66 } else { 74 };
        let inbox_bottom_y = h - inbox_bottom_h;
        let inbox_row_h = if compact { 120 } else { 128 };
        let list_avail = inbox_bottom_y - (inbox_top_h + inbox_tab_h + 14);
        let inbox_rows_per_page = (list_avail / inbox_row_h) as usize;
        let ov_w = if compact {
            let scaled = (w * 48) / 100;
            if scaled < 480 {
                480
            } else {
                scaled
            }
        } else {
            w - 748 - 20
        };
        let ov_x = w - ov_w - 20;
        let comments_overlay_rect = Rect::new(ov_x, reader_top_h + 12, ov_w, h - reader_top_h - 28);
        Self {
            w,
            h,
            compact,
            reader_top_h,
            rail_w,
            inbox_top_h,
            inbox_tab_h,
            inbox_bottom_h,
            inbox_bottom_y,
            inbox_row_h,
            inbox_rows_per_page,
            comments_overlay_rect,
        }
    }
}

const REPLY_POLL_FAST_MS: u64 = 600;
const REPLY_POLL_IDLE_MS: u64 = 4000;
const INBOX_AUTO_SYNC_SECS: u64 = 8;
/// Pause background network polling briefly after any pen activity so the single-core Cortex-A9
/// devotes all of CPU and EPDC bandwidth to handwriting.
const PEN_QUIET_BEFORE_POLL_MS: u64 = 750;
/// Optimal EPDC pen-ink interval (~35 Hz) keeps active i.MX6 LUT slots (~4/16) completely collision-free.
const INK_FLUSH_INTERVAL_MS: u64 = 28;
const AUTOSAVE_DEBOUNCE_MS: u64 = 1200;
const AUTOSAVE_ERR_BACKOFF_SECS: u64 = 8;
const OFFLINE_REPLAY_INTERVAL_SECS: u64 = 12;
const IDLE_SLEEP_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const MAX_UNDO_STEPS: usize = 32;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMode {
    Tool(ToolKind),
    Lasso,
    Stamp(StampKind),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrokeSize {
    Small,
    Medium,
    Large,
}

#[allow(dead_code)]
impl StrokeSize {
    fn next(self) -> Self {
        match self {
            StrokeSize::Small => StrokeSize::Medium,
            StrokeSize::Medium => StrokeSize::Large,
            StrokeSize::Large => StrokeSize::Small,
        }
    }

    fn dot_radius(self) -> i32 {
        match self {
            StrokeSize::Small => 4,
            StrokeSize::Medium => 7,
            StrokeSize::Large => 11,
        }
    }

    fn width_for(self, tool: ToolKind) -> f32 {
        match (tool, self) {
            (ToolKind::Pen, StrokeSize::Small) => 2.4,
            (ToolKind::Pen, StrokeSize::Medium) => 3.8,
            (ToolKind::Pen, StrokeSize::Large) => 5.8,
            (ToolKind::Pencil, StrokeSize::Small) => 3.0,
            (ToolKind::Pencil, StrokeSize::Medium) => 5.0,
            (ToolKind::Pencil, StrokeSize::Large) => 7.6,
            (ToolKind::Highlighter, StrokeSize::Small) => 18.0,
            (ToolKind::Highlighter, StrokeSize::Medium) => 26.0,
            (ToolKind::Highlighter, StrokeSize::Large) => 36.0,
            (ToolKind::Eraser, _) => 28.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboxFilter {
    All,
    Reading,
    Plans,
    Notes,
    Apps,
    Archive,
}

fn is_doc_archived(d: &DocSummary) -> bool {
    d.archived || d.status == DocStatus::Archived
}

fn doc_row_badge(d: &DocSummary) -> &str {
    d.source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| d.category.badge())
}

impl InboxFilter {
    fn matches(self, d: &DocSummary) -> bool {
        match self {
            InboxFilter::All => !is_doc_archived(d),
            InboxFilter::Reading => !is_doc_archived(d) && d.category == DocCategory::Reading,
            InboxFilter::Plans => !is_doc_archived(d) && d.category == DocCategory::Plan,
            InboxFilter::Notes => !is_doc_archived(d) && d.category == DocCategory::Notes,
            InboxFilter::Apps => false,
            InboxFilter::Archive => is_doc_archived(d),
        }
    }
}

#[derive(Clone)]
enum UndoOp {
    AddStroke(Stroke),
    RemoveStrokes(Vec<Stroke>),
    RemovePageAnnotations {
        strokes: Vec<Stroke>,
        stamps: Vec<Stamp>,
    },
    MoveStrokes {
        ids: Vec<String>,
        dx: f32,
        dy: f32,
    },
    AddStamp(Stamp),
}

enum Screen {
    Inbox,
    Reader(Box<ReaderState>),
    Sketchpad(Box<SketchpadState>),
    App(Box<AppState>),
}

/// Shared stroke buffer, undo stack, pen/eraser gesture state, and rasterization helpers
/// reused by both `SketchpadState` (unbounded camera) and `AppState` (fixed 1404x1872 page).
struct InkSurface {
    strokes: Vec<Stroke>,
    undo_stack: Vec<Vec<Stroke>>,
    active_stroke: Option<Stroke>,
    eraser_active: bool,
    eraser_pushed_undo: bool,
    mode: ActiveMode,
    stroke_size: StrokeSize,
    last_pen_activity: Option<Instant>,
}

impl InkSurface {
    fn new(strokes: Vec<Stroke>) -> Self {
        Self {
            strokes,
            undo_stack: Vec::new(),
            active_stroke: None,
            eraser_active: false,
            eraser_pushed_undo: false,
            mode: ActiveMode::Tool(ToolKind::Pen),
            stroke_size: StrokeSize::Medium,
            last_pen_activity: None,
        }
    }

    fn is_pen_quiet(&self) -> bool {
        self.active_stroke.is_none()
            && self
                .last_pen_activity
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(PEN_QUIET_BEFORE_POLL_MS))
    }

    fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.strokes.clone());
    }

    fn undo(&mut self) -> bool {
        self.active_stroke = None;
        self.eraser_active = false;
        self.eraser_pushed_undo = false;
        if let Some(prev) = self.undo_stack.pop() {
            self.strokes = prev;
            self.last_pen_activity = Some(Instant::now());
            true
        } else {
            false
        }
    }

    fn finish_stroke(&mut self) -> Option<Stroke> {
        self.eraser_active = false;
        self.eraser_pushed_undo = false;
        if let Some(stroke) = self.active_stroke.take() {
            if !stroke.points.is_empty() {
                self.push_undo_snapshot();
                self.strokes.push(stroke.clone());
                return Some(stroke);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn pen_down(
        &mut self,
        canvas: &mut Canvas,
        sx: f32,
        sy: f32,
        pressure: f32,
        cam_x: f32,
        cam_y: f32,
        zoom: f32,
        vp: Rect,
        disp_w: u32,
        disp_h: u32,
    ) -> (Rect, Option<Rect>) {
        self.last_pen_activity = Some(Instant::now());
        if !vp.contains(sx as u32, sy as u32) {
            return (Rect::new(0, 0, 0, 0), None);
        }
        match self.mode {
            ActiveMode::Tool(ToolKind::Eraser) => {
                self.eraser_active = true;
                self.eraser_pushed_undo = false;
                let (wx, wy) = (cam_x + sx / zoom, cam_y + sy / zoom);
                (
                    Rect::new(0, 0, 0, 0),
                    self.erase_at(wx, wy, cam_x, cam_y, zoom, disp_w, disp_h),
                )
            }
            ActiveMode::Tool(tool @ (ToolKind::Pen | ToolKind::Pencil | ToolKind::Highlighter)) => {
                let width = self.stroke_size.width_for(tool);
                let world_pt = StrokePoint {
                    x: cam_x + sx / zoom,
                    y: cam_y + sy / zoom,
                    pressure,
                };
                let screen_pt = StrokePoint {
                    x: sx,
                    y: sy,
                    pressure,
                };
                self.active_stroke = Some(Stroke {
                    id: Uuid::new_v4().to_string()[..8].to_string(),
                    page: 0,
                    tool,
                    width,
                    points: vec![world_pt],
                    timestamp_ms: now_ms(),
                    author_is_ai: false,
                });
                let dirty =
                    draw_live_segment(canvas, tool, width * zoom, screen_pt, screen_pt, Some(vp));
                (dirty, None)
            }
            _ => (Rect::new(0, 0, 0, 0), None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pen_move(
        &mut self,
        canvas: &mut Canvas,
        sx: f32,
        sy: f32,
        pressure: f32,
        cam_x: f32,
        cam_y: f32,
        zoom: f32,
        vp: Rect,
        disp_w: u32,
        disp_h: u32,
    ) -> (Rect, Option<Rect>) {
        self.last_pen_activity = Some(Instant::now());
        if self.eraser_active {
            let (wx, wy) = (cam_x + sx / zoom, cam_y + sy / zoom);
            return (
                Rect::new(0, 0, 0, 0),
                self.erase_at(wx, wy, cam_x, cam_y, zoom, disp_w, disp_h),
            );
        }
        if let Some(stroke) = &mut self.active_stroke {
            if vp.contains(sx as u32, sy as u32) {
                let prev_w = *stroke.points.last().unwrap();
                let prev_sx = (prev_w.x - cam_x) * zoom;
                let prev_sy = (prev_w.y - cam_y) * zoom;
                let dx = sx - prev_sx;
                let dy = sy - prev_sy;
                if dx * dx + dy * dy >= 2.25 {
                    let prev_screen = StrokePoint {
                        x: prev_sx,
                        y: prev_sy,
                        pressure: prev_w.pressure,
                    };
                    let next_screen = StrokePoint {
                        x: sx,
                        y: sy,
                        pressure,
                    };
                    let next_w = StrokePoint {
                        x: cam_x + sx / zoom,
                        y: cam_y + sy / zoom,
                        pressure,
                    };
                    let dirty = draw_live_segment(
                        canvas,
                        stroke.tool,
                        stroke.width * zoom,
                        prev_screen,
                        next_screen,
                        Some(vp),
                    );
                    stroke.points.push(next_w);
                    return (dirty, None);
                }
            }
        }
        (Rect::new(0, 0, 0, 0), None)
    }

    /// Erases any user or AI stroke within `28px / zoom` of `(wx, wy)` and returns the dirty screen `Rect`.
    fn erase_at(
        &mut self,
        wx: f32,
        wy: f32,
        cam_x: f32,
        cam_y: f32,
        zoom: f32,
        disp_w: u32,
        disp_h: u32,
    ) -> Option<Rect> {
        let world_rad = 28.0 / zoom.max(0.35);
        let rad_sq = world_rad * world_rad;
        let any_hit = self.strokes.iter().any(|st| {
            st.points.iter().any(|p| {
                let dx = p.x - wx;
                let dy = p.y - wy;
                dx * dx + dy * dy <= rad_sq
            })
        });
        if !any_hit {
            return None;
        }
        if !self.eraser_pushed_undo {
            self.push_undo_snapshot();
            self.eraser_pushed_undo = true;
        }

        let mut dirty = Rect::new(0, 0, 0, 0);
        let mut kept = Vec::with_capacity(self.strokes.len());
        let map_wb = |wb: (f32, f32, f32, f32), pad_px: u32| -> Option<Rect> {
            let sx0 = (wb.0 - cam_x) * zoom;
            let sy0 = (wb.1 - cam_y) * zoom;
            let sx1 = (wb.2 - cam_x) * zoom;
            let sy1 = (wb.3 - cam_y) * zoom;
            if sx1 < 0.0 || sy1 < 0.0 || sx0 >= disp_w as f32 || sy0 >= disp_h as f32 {
                return None;
            }
            let x0 = sx0.floor().clamp(0.0, disp_w as f32) as u32;
            let y0 = sy0.floor().clamp(0.0, disp_h as f32) as u32;
            let x1 = sx1.ceil().clamp(0.0, disp_w as f32) as u32;
            let y1 = sy1.ceil().clamp(0.0, disp_h as f32) as u32;
            let r = Rect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0));
            Some(r.expand(pad_px, disp_w, disp_h))
        };

        for st in self.strokes.drain(..) {
            let hit = st.points.iter().any(|p| {
                let dx = p.x - wx;
                let dy = p.y - wy;
                dx * dx + dy * dy <= rad_sq
            });
            if hit {
                if let Some(wb) = st.world_bounds() {
                    let pad = ((st.width * zoom).ceil() as u32).max(10) + 6;
                    if let Some(sr) = map_wb(wb, pad) {
                        dirty = dirty.union(&sr);
                    }
                }
            } else {
                kept.push(st);
            }
        }
        self.strokes = kept;
        if dirty.is_empty() {
            None
        } else {
            Some(dirty)
        }
    }

    fn render_strokes(
        &self,
        canvas: &mut Canvas,
        cam_x: f32,
        cam_y: f32,
        zoom: f32,
        clip: Option<Rect>,
    ) {
        for st in self
            .strokes
            .iter()
            .filter(|s| s.tool == ToolKind::Highlighter)
        {
            replay_sketch_stroke(canvas, st, cam_x, cam_y, zoom, clip);
        }
        for st in self
            .strokes
            .iter()
            .filter(|s| matches!(s.tool, ToolKind::Pen | ToolKind::Pencil))
        {
            replay_sketch_stroke(canvas, st, cam_x, cam_y, zoom, clip);
        }
    }
}

/// Fixed-page extension app session (`Screen::App`), sharing `InkSurface` with `SketchpadState`.
struct AppState {
    id: String,
    name: String,
    status: String,
    surface: InkSurface,
    unsent_strokes: Vec<Stroke>,
    ink_rx: Option<Receiver<Result<AppInkResponse>>>,
}

impl AppState {
    fn viewport(&self, lay: UiLayout) -> Rect {
        Rect::new(0, lay.reader_top_h, lay.w, lay.h - lay.reader_top_h)
    }

    fn sync_unsent_with_surface(&mut self) {
        let live_ids: HashSet<&str> = self.surface.strokes.iter().map(|s| s.id.as_str()).collect();
        self.unsent_strokes
            .retain(|s| live_ids.contains(s.id.as_str()));
    }
}

/// Unlimited 2D dot-grid Sketchpad where AI draws strokes directly onto the canvas.
struct SketchpadState {
    doc_id: String,
    title: String,
    archived: bool,
    newly_created: bool,
    dirty_rev: u64,
    synced_rev: u64,
    autosave_inflight_rev: u64,
    last_dirty_ms: u64,
    last_mutation: Option<Instant>,
    autosave_rx: Option<Receiver<(u64, u64, Option<String>, Result<()>)>>,
    last_autosave_err: Option<Instant>,
    surface: InkSurface,
    replies: Vec<InlineReply>,
    comment_view: CommentView,
    comments_overlay_rect: Option<Rect>,
    rail_open: bool,
    /// Unbounded world coordinate at screen `(0, 0)` and zoom scale (`0.35 ..= 3.2`).
    cam_x: f32,
    cam_y: f32,
    zoom: f32,
    gesture_active: bool,
    zoom_dirty: bool,
    last_gesture_event: Instant,
    last_hud_flush: Instant,
    pending_ask_rx: Option<Receiver<Result<SketchAskResponse>>>,
    active_task_id: Option<String>,
    task_poll_rx: Option<Receiver<Result<SketchTaskStatus>>>,
    last_task_poll: Instant,
}

impl SketchpadState {
    fn viewport(&self, lay: UiLayout) -> Rect {
        let left = if self.rail_open { lay.rail_w } else { 0 };
        let top = if self.rail_open { lay.reader_top_h } else { 0 };
        Rect::new(left, top, lay.w - left, lay.h - top)
    }

    #[inline]
    fn screen_to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        (self.cam_x + sx / self.zoom, self.cam_y + sy / self.zoom)
    }

    fn is_ai_working(&self) -> bool {
        self.pending_ask_rx.is_some() || self.active_task_id.is_some()
    }

    fn commit_active_stroke(&mut self, journal: &LocalJournal) {
        if self.surface.finish_stroke().is_some() {
            mark_sketch_dirty(self, journal);
        }
    }
}

/// Timing for one pen stroke, logged on pen-up as a `[perf] stroke(...)` line.
struct StrokeTrace {
    tool: ToolKind,
    started: Instant,
    dirty: Rect,
    presents: u32,
    present_total: Duration,
    present_max: Duration,
}

impl StrokeTrace {
    fn new(tool: ToolKind) -> Self {
        Self {
            tool,
            started: Instant::now(),
            dirty: Rect::new(0, 0, 0, 0),
            presents: 0,
            present_total: Duration::ZERO,
            present_max: Duration::ZERO,
        }
    }

    fn record_present(&mut self, took: Duration) {
        self.presents += 1;
        self.present_total += took;
        self.present_max = self.present_max.max(took);
    }

    fn log(&self) {
        let avg_us = self
            .present_total
            .as_micros()
            .checked_div(self.presents as u128)
            .unwrap_or(0);
        eprintln!(
            "[perf] stroke({:?}): {}ms long, {} updates, present avg={}us max={}us, area={}x{}",
            self.tool,
            self.started.elapsed().as_millis(),
            self.presents,
            avg_us,
            self.present_max.as_micros(),
            self.dirty.w,
            self.dirty.h
        );
    }
}

struct PendingAsk {
    doc_id: String,
    page: usize,
    anchor_y: u32,
    rx: Receiver<Result<AskInlineResponse>>,
}

#[derive(Clone)]
struct QueuedMarginNote {
    question_id: String,
    page: usize,
    anchor_y: u32,
}

struct SelectionState {
    page: usize,
    stroke_ids: Vec<String>,
    bounds: Rect,
    dragging: bool,
    drag_start: (f32, f32),
    drag_last: (f32, f32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommentView {
    Closed,
    /// Shows ONLY the single comment card matching `reply_id`, anchored near its right-gutter `C` pin.
    Single(String),
    /// Shows all comments on this page (opened from the top-bar `C N` button or `[ALL]` toggle).
    All,
}

struct ReaderState {
    manifest: DocManifest,
    doc_index_label: String,
    page_idx: usize,
    page_cache: HashMap<usize, Vec<u8>>,
    prefetch_inflight: HashSet<usize>,
    prefetch_rx: Option<Receiver<(usize, Vec<u8>)>>,
    prefetch_tx: mpsc::Sender<(usize, Vec<u8>)>,
    strokes: Vec<Stroke>,
    stamps: Vec<Stamp>,
    replies: Vec<InlineReply>,
    undo_stack: Vec<UndoOp>,
    redo_stack: Vec<UndoOp>,
    active_stroke: Option<Stroke>,
    eraser_active: bool,
    erased_batch: Vec<Stroke>,
    lasso_points: Vec<(f32, f32)>,
    selection: Option<SelectionState>,
    mode: ActiveMode,
    stroke_size: StrokeSize,
    /// reMarkable collapsible left vector icon rail (false = pure paper!).
    rail_open: bool,
    /// Multi-touch pinch-to-zoom factor (`1.0 ..= 3.2`) and top-left document viewport offset.
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    gesture_active: bool,
    zoom_dirty: bool,
    last_gesture_event: Instant,
    last_gesture_flush: Instant,
    last_hud_flush: Instant,
    /// Decoupled per-comment overlay state (Closed | Single(reply_id) | All).
    comment_view: CommentView,
    /// Actual compact bounding rect of the currently rendered Comments overlay (for tap-outside-to-close).
    comments_overlay_rect: Option<Rect>,
    /// Timestamp of most recent pen event (suppresses background polling & intrusive popups while writing).
    last_pen_activity: Option<Instant>,
    answered_stroke_ids: HashSet<String>,
    pending_ask: Option<PendingAsk>,
    queued_notes: Vec<QueuedMarginNote>,
    last_reply_poll: Instant,
    reply_poll_rx: Option<Receiver<Result<Vec<InlineReply>>>>,
    dirty_rev: u64,
    synced_rev: u64,
    autosave_inflight_rev: u64,
    last_dirty_ms: u64,
    last_mutation: Option<Instant>,
    flush_immediately: bool,
    autosave_rx: Option<Receiver<(u64, u64, Result<()>)>>,
    last_autosave_err: Option<Instant>,
    /// Contents / search / go-to-page panel, when open.
    nav: Option<Box<NavState>>,
    /// Page the reader was on before the last jump, for "back to page N".
    jump_origin: Option<usize>,
    /// Last page reported to the daemon as the reading position.
    last_saved_page: usize,
    /// Target viewport width/height for zoom & coordinate clamping.
    disp_w: u32,
    disp_h: u32,
}

impl ReaderState {
    fn viewport(&self, lay: UiLayout) -> Rect {
        let left = if self.rail_open { lay.rail_w } else { 0 };
        let top = if self.rail_open { lay.reader_top_h } else { 0 };
        Rect::new(left, top, self.disp_w - left, self.disp_h - top)
    }

    #[inline]
    fn is_zoomed(&self) -> bool {
        self.zoom > 1.01
    }

    fn clamp_pan(&mut self) {
        if self.zoom <= 1.01 {
            self.zoom = 1.0;
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        } else {
            let max_px = (self.disp_w as f32 * (1.0 - 1.0 / self.zoom)).max(0.0);
            let max_py = (self.disp_h as f32 * (1.0 - 1.0 / self.zoom)).max(0.0);
            self.pan_x = self.pan_x.clamp(0.0, max_px);
            self.pan_y = self.pan_y.clamp(0.0, max_py);
        }
    }

    fn reset_zoom(&mut self) {
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.gesture_active = false;
        self.zoom_dirty = false;
    }

    #[inline]
    fn screen_to_doc(&self, sx: f32, sy: f32) -> (f32, f32) {
        (self.pan_x + sx / self.zoom, self.pan_y + sy / self.zoom)
    }

    fn doc_rect_to_screen(&self, dr: Rect) -> Rect {
        if !self.is_zoomed() {
            return dr;
        }
        let x0 = ((dr.x as f32 - self.pan_x) * self.zoom)
            .floor()
            .clamp(0.0, self.disp_w as f32) as u32;
        let y0 = ((dr.y as f32 - self.pan_y) * self.zoom)
            .floor()
            .clamp(0.0, self.disp_h as f32) as u32;
        let x1 = ((dr.right() as f32 - self.pan_x) * self.zoom)
            .ceil()
            .clamp(0.0, self.disp_w as f32) as u32;
        let y1 = ((dr.bottom() as f32 - self.pan_y) * self.zoom)
            .ceil()
            .clamp(0.0, self.disp_h as f32) as u32;
        Rect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }

    fn push_undo(&mut self, op: UndoOp) {
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(op);
        self.redo_stack.clear();
    }

    #[cfg(test)]
    pub(super) fn new_for_test(manifest: DocManifest, profile: DeviceProfile) -> Self {
        let (prefetch_tx, prefetch_rx) = mpsc::channel();
        Self {
            manifest,
            doc_index_label: "01".into(),
            page_idx: 0,
            page_cache: HashMap::new(),
            prefetch_inflight: HashSet::new(),
            prefetch_rx: Some(prefetch_rx),
            prefetch_tx,
            strokes: Vec::new(),
            stamps: Vec::new(),
            replies: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            active_stroke: None,
            eraser_active: false,
            erased_batch: Vec::new(),
            lasso_points: Vec::new(),
            selection: None,
            mode: ActiveMode::Tool(ToolKind::Pen),
            stroke_size: StrokeSize::Medium,
            rail_open: true,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            gesture_active: false,
            zoom_dirty: false,
            last_gesture_event: Instant::now(),
            last_gesture_flush: Instant::now(),
            last_hud_flush: Instant::now(),
            comment_view: CommentView::Closed,
            comments_overlay_rect: None,
            last_pen_activity: None,
            answered_stroke_ids: HashSet::new(),
            pending_ask: None,
            queued_notes: Vec::new(),
            last_reply_poll: Instant::now(),
            reply_poll_rx: None,
            dirty_rev: 0,
            synced_rev: 0,
            autosave_inflight_rev: 0,
            last_dirty_ms: 0,
            last_mutation: None,
            flush_immediately: false,
            autosave_rx: None,
            last_autosave_err: None,
            nav: None,
            jump_origin: None,
            last_saved_page: 0,
            disp_w: profile.width,
            disp_h: profile.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshScope {
    Full(RefreshMode),
    LeftRailFast,
    /// Zero-flicker live `[ 1.6x x ]` zoom badge update in the top bar while fingers are pinching.
    ZoomHudOnly,
    /// Zero-collision top-bar-only update for Sketchpad (`ASKING` / `ASK AI` / camera HUD).
    SketchTopBarOnly,
    /// Zero-collision edge-only refresh: updates ONLY the 64px top bar + 64px right gutter (`C` pins),
    /// leaving all of the reading/writing canvas untouched so pen strokes never stall on EPDC collisions.
    AskChromeOnly,
}

#[derive(Clone)]
struct UiButton {
    rect: Rect,
    action: UiAction,
}

#[allow(dead_code)]
#[derive(Clone, PartialEq, Eq)]
enum UiAction {
    // Inbox
    SyncInbox,
    RefreshFeeds,
    NewSketchpad,
    OpenExtensionApp { id: String, name: String },
    SwitchToStockOs,
    SelectTab(InboxFilter),
    OpenDoc(usize),
    InboxArchive(String),
    InboxRestore(String),
    InboxDelete(String),
    InboxPrev,
    InboxNext,
    // Extension App chrome
    CloseApp,
    ResetExtensionApp,
    // Sketchpad chrome
    CloseSketchpad,
    ClearSketchpad,
    SaveSketchpad,
    SketchPan(i8, i8),
    SketchResetCamera,
    // Reader & Sketchpad shared archive action
    ToggleArchiveCurrent,
    // Reader chrome
    ToggleRail,
    ToggleTouchDraw,
    CycleFrontlight,
    ExitToSystem,
    ResetZoom,
    ToggleCommentsAll,
    OpenComment(usize),
    CloseComments,
    BackToInbox,
    AskNow,
    ExportNotes,
    // Left vector icon rail tools & undo/clear
    SelectTool(ToolKind),
    SelectLasso,
    CycleSize,
    SelectStamp(StampKind),
    Undo,
    Redo,
    ClearPage,
    PagePrev,
    PageNext,
    // Navigator: contents, search, go to page
    OpenNav(NavTab),
    CloseNav,
    NavListPrev,
    NavListNext,
    NavJump(usize),
    NavReturn,
    NavSearchRun,
    NavSearchClear,
    NavDigit(u8),
    NavBackspace,
    NavGo,
    // Floating Lasso selection actions
    SelectionAskAi,
    SelectionDelete,
    SelectionCancel,
}

pub struct App {
    profile: DeviceProfile,
    layout: UiLayout,
    client: DaemonClient,
    journal: LocalJournal,
    canvas: Canvas,
    text: TextRenderer,
    screen: Screen,
    docs: Vec<DocSummary>,
    apps: Vec<AppSummary>,
    filter: InboxFilter,
    inbox_page: usize,
    buttons: Vec<UiButton>,
    status_msg: Option<String>,
    online: bool,
    reader_draw_mode: bool,
    sketch_draw_mode: bool,
    last_touch_draw_synced: Option<bool>,
    swipe_pan_accum: (f32, f32),
    frontlight_pct: Option<u8>,
    exit_requested: bool,
    pending_refresh: Option<RefreshScope>,
    pending_feed_refresh: Option<Receiver<Result<()>>>,
    last_inbox_poll: Instant,
    inbox_poll_rx: Option<Receiver<Result<Vec<DocSummary>>>>,
    apps_poll_rx: Option<Receiver<Result<Vec<AppSummary>>>>,
    offline_sync_rx: Option<Receiver<Vec<(String, String, u64)>>>,
    last_offline_retry: Instant,
    last_user_input: Instant,
    last_wake: Option<Instant>,
    sim_sleeping: bool,
}

impl App {
    pub fn new(client: DaemonClient) -> Self {
        let profile = client.profile();
        Self::new_with_profile(client, profile)
    }

    pub fn new_with_profile(client: DaemonClient, profile: DeviceProfile) -> Self {
        let now = Instant::now();
        let layout = UiLayout::for_profile(profile);
        Self {
            profile,
            layout,
            client,
            journal: LocalJournal::open(),
            canvas: Canvas::new(profile.width, profile.height),
            text: TextRenderer::load_system(),
            screen: Screen::Inbox,
            docs: Vec::new(),
            apps: Vec::new(),
            filter: InboxFilter::All,
            inbox_page: 0,
            buttons: Vec::new(),
            status_msg: None,
            online: false,
            reader_draw_mode: false,
            sketch_draw_mode: true,
            last_touch_draw_synced: None,
            swipe_pan_accum: (0.0, 0.0),
            frontlight_pct: profile.has_frontlight.then_some(40),
            exit_requested: false,
            pending_refresh: Some(RefreshScope::Full(RefreshMode::FullClear)),
            pending_feed_refresh: None,
            last_inbox_poll: now,
            inbox_poll_rx: None,
            apps_poll_rx: None,
            offline_sync_rx: None,
            last_offline_retry: now.checked_sub(Duration::from_secs(10)).unwrap_or(now),
            last_user_input: now,
            last_wake: None,
            sim_sleeping: false,
        }
    }

    pub fn init(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        if self.profile.has_frontlight {
            self.frontlight_pct = backend.frontlight_percent().or(self.frontlight_pct);
        }
        self.sync_touch_mode(backend);
        // Start async sync immediately, and paint the Inbox right away with zero startup stall.
        self.trigger_async_inbox_sync();
        self.render_screen(backend.battery_percent());
        self.flush_canvas(backend, RefreshMode::FullClear)?;
        Ok(())
    }

    fn desired_touch_draw_mode(&self) -> bool {
        if self.profile.has_emr_stylus || self.sim_sleeping {
            return false;
        }
        match &self.screen {
            Screen::Inbox => false,
            Screen::Reader(r) => {
                if let Some(nav) = &r.nav {
                    nav.tab == NavTab::Search
                } else if r.comment_view != CommentView::Closed {
                    false
                } else {
                    self.reader_draw_mode
                }
            }
            Screen::Sketchpad(s) => {
                if s.comment_view != CommentView::Closed {
                    false
                } else {
                    self.sketch_draw_mode
                }
            }
            Screen::App(_) => true,
        }
    }

    fn sync_touch_mode(&mut self, backend: &mut dyn PlatformBackend) {
        let desired = self.desired_touch_draw_mode();
        if self.last_touch_draw_synced != Some(desired) {
            self.last_touch_draw_synced = Some(desired);
            backend.set_touch_draw_mode(desired);
        }
    }

    /// The tool of the stroke being drawn right now, if any.
    fn active_ink_tool(&self) -> Option<ToolKind> {
        match &self.screen {
            Screen::Reader(r) => r.active_stroke.as_ref().map(|s| s.tool),
            Screen::Sketchpad(s) => s.surface.active_stroke.as_ref().map(|s| s.tool),
            Screen::App(a) => a.surface.active_stroke.as_ref().map(|s| s.tool),
            Screen::Inbox => None,
        }
    }

    /// Redraws `region` of the drawing area from the document and its strokes, so a finished
    /// pencil or highlighter stroke replaces its live preview with its real grays.
    /// Returns the area drawn.
    fn repaint_ink_region(&mut self, region: Rect) -> Rect {
        let lay = self.layout;
        let canvas = &mut self.canvas;
        let clip = match &self.screen {
            Screen::Reader(r) => {
                let clip = clamp_rect_to(region, r.viewport(lay));
                if !clip.is_empty() {
                    paint_reader_region(canvas, r, clip);
                }
                clip
            }
            Screen::Sketchpad(s) => {
                let clip = clamp_rect_to(region, s.viewport(lay));
                if !clip.is_empty() {
                    paint_sketch_region(canvas, s, clip);
                }
                clip
            }
            Screen::App(a) => {
                let clip = clamp_rect_to(region, a.viewport(lay));
                if !clip.is_empty() {
                    paint_app_region(canvas, a, clip);
                }
                clip
            }
            Screen::Inbox => Rect::new(0, 0, 0, 0),
        };
        canvas.take_dirty();
        clip
    }

    pub fn run(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        self.init(backend)?;
        let mut events = Vec::with_capacity(64);
        let mut pending_ink_dirty = Rect::new(0, 0, 0, 0);
        let mut last_ink_flush = Instant::now();
        let mut trace: Option<StrokeTrace> = None;

        while backend.is_open() {
            events.clear();
            backend.poll_events(&mut events)?;

            let mut should_quit = false;
            let mut pen_lifted = false;
            let mut pen_started = false;
            for ev in events.drain(..) {
                if ev == InputEvent::Quit {
                    should_quit = true;
                    break;
                }
                if matches!(ev, InputEvent::PenUp) {
                    pen_lifted = true;
                } else if matches!(ev, InputEvent::PenDown { .. }) {
                    pen_started = true;
                    trace = None;
                } else if matches!(ev, InputEvent::PenCancel) {
                    pending_ink_dirty = Rect::new(0, 0, 0, 0);
                    trace = None;
                }
                let d = self.handle_event(ev, backend)?;
                if trace.is_none() {
                    if let Some(tool) = self.active_ink_tool() {
                        trace = Some(StrokeTrace::new(tool));
                    }
                }
                if !d.is_empty() {
                    pending_ink_dirty = pending_ink_dirty.union(&d);
                    if let Some(t) = &mut trace {
                        t.dirty = t.dirty.union(&d);
                    }
                }
                if self.exit_requested {
                    should_quit = true;
                    break;
                }
            }
            if should_quit || self.exit_requested || crate::journal::shutdown_requested() {
                break;
            }

            // Live ink goes out as fast black-and-white updates: at once on the first segment and
            // on pen-up, otherwise every INK_FLUSH_INTERVAL_MS.
            if !pending_ink_dirty.is_empty()
                && (pen_started
                    || pen_lifted
                    || last_ink_flush.elapsed() >= Duration::from_millis(INK_FLUSH_INTERVAL_MS))
            {
                self.canvas.take_dirty();
                let t0 = Instant::now();
                backend.present(&self.canvas, pending_ink_dirty, RefreshMode::FastInk)?;
                if let Some(t) = &mut trace {
                    t.record_present(t0.elapsed());
                }
                pending_ink_dirty = Rect::new(0, 0, 0, 0);
                last_ink_flush = Instant::now();
            }

            if pen_lifted && self.active_ink_tool().is_none() {
                if let Some(t) = trace.take() {
                    // One grayscale update per stroke, after the pen is lifted: the black preview
                    // of the pencil and the dotted preview of the highlighter are replaced by
                    // their real grays.
                    let gray_area = match t.tool {
                        ToolKind::Pencil | ToolKind::Highlighter if !t.dirty.is_empty() => {
                            self.repaint_ink_region(t.dirty)
                        }
                        _ => Rect::new(0, 0, 0, 0),
                    };
                    if !gray_area.is_empty() {
                        backend.present(&self.canvas, gray_area, RefreshMode::FastUi)?;
                    }
                    t.log();
                }
            }

            let actively_drawing = match &self.screen {
                Screen::Reader(r) => {
                    r.active_stroke.is_some()
                        || !r.lasso_points.is_empty()
                        || r.nav.as_ref().is_some_and(|n| n.search_active.is_some())
                }
                Screen::Sketchpad(s) => s.surface.active_stroke.is_some(),
                Screen::App(a) => a.surface.active_stroke.is_some(),
                Screen::Inbox => false,
            };
            if !actively_drawing && !self.sim_sleeping {
                self.tick_background(backend)?;
            }

            if !self.sim_sleeping {
                if let Some(scope) = self.pending_refresh.take() {
                    pending_ink_dirty = Rect::new(0, 0, 0, 0);
                    let t0 = Instant::now();
                    let nav_open = self.nav_open();
                    match scope {
                        // The navigator covers the reader chrome these partial updates redraw.
                        s if nav_open && !matches!(s, RefreshScope::Full(_)) => {}
                        RefreshScope::Full(mode) => {
                            self.render_screen(backend.battery_percent());
                            let t_render = t0.elapsed().as_millis();
                            self.flush_canvas(backend, mode)?;
                            let t_total = t0.elapsed().as_millis();
                            eprintln!(
                                "[perf] full({mode:?}): render={t_render}ms present={}ms total={t_total}ms",
                                t_total.saturating_sub(t_render)
                            );
                        }
                        RefreshScope::LeftRailFast => {
                            let lay = self.layout;
                            self.render_reader_left_rail_only();
                            self.canvas.take_dirty();
                            backend.present(
                                &self.canvas,
                                Rect::new(
                                    0,
                                    lay.reader_top_h,
                                    lay.rail_w + 2,
                                    lay.h - lay.reader_top_h,
                                ),
                                RefreshMode::FastUi,
                            )?;
                        }
                        RefreshScope::ZoomHudOnly => {
                            self.render_zoom_hud_only(backend)?;
                        }
                        RefreshScope::SketchTopBarOnly => {
                            self.render_sketch_top_bar_only(backend)?;
                        }
                        RefreshScope::AskChromeOnly => {
                            self.render_ask_chrome_only(backend)?;
                        }
                    }
                }
            }

            let waiting_zoom_settle = match &self.screen {
                Screen::Reader(r) => r.gesture_active && r.zoom_dirty,
                Screen::Sketchpad(s) => s.gesture_active && s.zoom_dirty,
                Screen::App(_) | Screen::Inbox => false,
            };
            let waiting_ai = match &self.screen {
                Screen::Reader(r) => r.pending_ask.is_some(),
                Screen::Sketchpad(s) => s.is_ai_working(),
                Screen::App(a) => a.ink_rx.is_some() || !a.unsent_strokes.is_empty(),
                Screen::Inbox => false,
            };

            if !self.sim_sleeping
                && !actively_drawing
                && !waiting_ai
                && self.last_user_input.elapsed() >= IDLE_SLEEP_TIMEOUT
            {
                pending_ink_dirty = Rect::new(0, 0, 0, 0);
                self.enter_sleep(backend)?;
            }

            if !self.sim_sleeping {
                self.sync_touch_mode(backend);
            }
            // Kernel poll() wakeup (<0.2ms latency on pen/touch/button, 0% idle CPU!).
            let wait_ms = if !pending_ink_dirty.is_empty() {
                INK_FLUSH_INTERVAL_MS
                    .saturating_sub(last_ink_flush.elapsed().as_millis() as u64)
                    .max(1) as i32
            } else if actively_drawing {
                8
            } else if waiting_ai {
                16
            } else if waiting_zoom_settle {
                25
            } else {
                45
            };
            backend.wait_for_events(wait_ms);
            if crate::journal::shutdown_requested() {
                events.clear();
                // Best-effort final drain of queued input events during shutdown.
                let _ = backend.poll_events(&mut events);
                for ev in events.drain(..) {
                    if ev != InputEvent::Quit {
                        // Best-effort final commit of in-progress stroke during shutdown.
                        let _ = self.handle_event(ev, backend);
                    }
                }
                break;
            }
        }
        self.flush_dirty_on_shutdown();
        Ok(())
    }

    fn tick_background(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        self.poll_nav_search();
        if let Screen::Reader(r) = &mut self.screen {
            if let Some(rx) = &r.prefetch_rx {
                while let Ok((pidx, pixels)) = rx.try_recv() {
                    r.prefetch_inflight.remove(&pidx);
                    r.page_cache.insert(pidx, pixels);
                }
            }
            // If fingers held completely still for >=260ms while touching, settle crisply once.
            if r.gesture_active
                && r.zoom_dirty
                && r.last_gesture_event.elapsed() >= Duration::from_millis(260)
            {
                r.zoom_dirty = false;
                r.last_gesture_flush = Instant::now();
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
            }
        }

        // Extension App: 750ms pen-quiet -> POST /apps/<id>/ink -> apply strokes_to_add & clear.
        if let Screen::App(a) = &mut self.screen {
            if let Some(rx) = &a.ink_rx {
                if let Ok(res) = rx.try_recv() {
                    a.ink_rx = None;
                    match res {
                        Ok(resp) => {
                            self.online = true;
                            if resp.clear {
                                let inflight_ids: HashSet<&str> =
                                    a.unsent_strokes.iter().map(|s| s.id.as_str()).collect();
                                a.surface
                                    .strokes
                                    .retain(|s| inflight_ids.contains(s.id.as_str()));
                                a.surface.undo_stack.clear();
                            }
                            a.surface.strokes.extend(resp.strokes_to_add);
                            a.status = resp.status;
                        }
                        Err(e) => {
                            self.online = false;
                            a.status = format!("INK ERR: {e}");
                        }
                    }
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            } else if !a.unsent_strokes.is_empty() && a.surface.is_pen_quiet() {
                let batch = std::mem::take(&mut a.unsent_strokes);
                let app_id = a.id.clone();
                let client = self.client.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    // Receiver only drops if user closes the app while /ink is in flight.
                    let _ = tx.send(client.send_app_ink(&app_id, &batch));
                });
                a.ink_rx = Some(rx);
            }
        }

        // Sketchpad background zoom settle + non-blocking AI hybrid sketch/overlay-reply arrival.
        let arrived_ai: Option<(Vec<Stroke>, Option<InlineReply>, Option<String>)> =
            if let Screen::Sketchpad(s) = &mut self.screen {
                if s.gesture_active
                    && s.zoom_dirty
                    && s.last_gesture_event.elapsed() >= Duration::from_millis(260)
                {
                    s.zoom_dirty = false;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                }

                let mut got: Option<(Vec<Stroke>, Option<InlineReply>, Option<String>)> = None;
                if let Some(rx) = &s.pending_ask_rx {
                    if let Ok(res) = rx.try_recv() {
                        s.pending_ask_rx = None;
                        match res {
                            Ok(resp) => {
                                if !resp.ai_strokes.is_empty() || resp.reply.is_some() {
                                    got = Some((resp.ai_strokes, resp.reply, None));
                                } else if let Some(tid) = resp.task_id {
                                    s.active_task_id = Some(tid);
                                    s.last_task_poll = Instant::now();
                                } else {
                                    got = Some((Vec::new(), None, None));
                                }
                            }
                            Err(e) => {
                                got = Some((Vec::new(), None, Some(format!("ASK ERR: {e}"))));
                            }
                        }
                    }
                } else if let Some(rx) = &s.task_poll_rx {
                    if let Ok(res) = rx.try_recv() {
                        s.task_poll_rx = None;
                        match res {
                            Ok(status) if status.done => {
                                s.active_task_id = None;
                                got = Some((status.ai_strokes, status.reply, status.error));
                            }
                            Ok(_) => {}
                            Err(e) => {
                                s.active_task_id = None;
                                got = Some((Vec::new(), None, Some(format!("AI POLL ERR: {e}"))));
                            }
                        }
                    }
                } else if let Some(tid) = s.active_task_id.clone() {
                    if s.surface.is_pen_quiet()
                        && s.last_task_poll.elapsed() >= Duration::from_millis(350)
                    {
                        s.last_task_poll = Instant::now();
                        let client = self.client.clone();
                        let (tx, rx) = mpsc::channel();
                        thread::spawn(move || {
                            // Receiver only drops if Sketchpad closes while task poll is in flight.
                            let _ = tx.send(client.get_sketch_task(&tid));
                        });
                        s.task_poll_rx = Some(rx);
                    }
                }
                got
            } else {
                None
            };

        if let Some((new_ai_strokes, new_reply, err_opt)) = arrived_ai {
            if let Some(err) = err_opt {
                self.status_msg = Some(err);
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            } else {
                let mut ai_dirty = Rect::new(0, 0, 0, 0);
                let mut opened_overlay = false;

                if let Screen::Sketchpad(s) = &mut self.screen {
                    if !new_ai_strokes.is_empty() {
                        s.surface.push_undo_snapshot();
                        let vp = s.viewport(self.layout);
                        let cam_x = s.cam_x;
                        let cam_y = s.cam_y;
                        let zoom = s.zoom;
                        for st in &new_ai_strokes {
                            let d = replay_sketch_stroke(
                                &mut self.canvas,
                                st,
                                cam_x,
                                cam_y,
                                zoom,
                                Some(vp),
                            );
                            if !d.is_empty() {
                                ai_dirty = ai_dirty.union(&d);
                            }
                        }
                        s.surface.strokes.extend(new_ai_strokes.clone());
                        mark_sketch_dirty(s, &self.journal);
                    }

                    if let Some(rep) = new_reply {
                        let rid = rep.id.clone();
                        if !s.replies.iter().any(|ex| ex.id == rid) {
                            s.replies.push(rep);
                        }
                        let pen_busy = s
                            .surface
                            .last_pen_activity
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                        if !pen_busy {
                            s.comment_view = CommentView::Single(rid);
                        }
                        opened_overlay = true;
                    }
                }

                self.status_msg = None;
                if opened_overlay {
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                } else if !new_ai_strokes.is_empty() {
                    self.canvas.take_dirty();
                    if !ai_dirty.is_empty() {
                        let padded = ai_dirty.expand(8, self.profile.width, self.profile.height);
                        backend.present(&self.canvas, padded, RefreshMode::FastUi)?;
                    }
                    self.render_sketch_top_bar_only(backend)?;
                } else {
                    self.pending_refresh = Some(RefreshScope::SketchTopBarOnly);
                }
            }
        }

        if let Some(rx) = &self.pending_feed_refresh {
            if let Ok(res) = rx.try_recv() {
                self.pending_feed_refresh = None;
                match res {
                    Ok(()) => {
                        self.status_msg = Some("READER RUNNING IN BACKGROUND...".into());
                        self.trigger_async_inbox_sync();
                    }
                    Err(e) => {
                        self.status_msg = Some(format!("READER RUN ERR: {e}"));
                    }
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
        }

        if matches!(self.screen, Screen::Inbox) {
            if let Some(rx) = &self.apps_poll_rx {
                if let Ok(res) = rx.try_recv() {
                    self.apps_poll_rx = None;
                    if let Ok(new_apps) = res {
                        self.online = true;
                        if new_apps != self.apps {
                            self.apps = new_apps;
                            self.clamp_inbox_page();
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                    }
                }
            }
            if let Some(rx) = &self.inbox_poll_rx {
                if let Ok(res) = rx.try_recv() {
                    self.inbox_poll_rx = None;
                    if let Ok(new_docs) = res {
                        self.online = true;
                        let was_syncing = self
                            .status_msg
                            .as_deref()
                            .map(|s| s.starts_with("SYNCING"))
                            .unwrap_or(false);
                        let changed = new_docs.len() != self.docs.len()
                            || new_docs.iter().zip(self.docs.iter()).any(|(a, b)| {
                                a.id != b.id
                                    || a.updated_at != b.updated_at
                                    || a.reply_count != b.reply_count
                                    || a.archived != b.archived
                                    || a.status != b.status
                            });
                        if changed || was_syncing {
                            self.docs = new_docs;
                            self.clamp_inbox_page();
                            if was_syncing {
                                self.status_msg = None;
                            }
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                    }
                }
            } else if self.last_inbox_poll.elapsed() >= Duration::from_secs(INBOX_AUTO_SYNC_SECS) {
                self.trigger_async_inbox_sync();
            }
        }

        let completed_ask: Option<(String, usize, u32, Result<AskInlineResponse>)> =
            if let Screen::Reader(r) = &mut self.screen {
                if let Some(pending) = &r.pending_ask {
                    if let Ok(result) = pending.rx.try_recv() {
                        let p = r.pending_ask.take().unwrap();
                        Some((p.doc_id, p.page, p.anchor_y, result))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

        if let Some((doc_id, page, anchor_y, result)) = completed_ask {
            if let Screen::Reader(r) = &mut self.screen {
                if r.manifest.summary.id == doc_id {
                    match result {
                        Ok(resp) => {
                            if let Some(reply) = resp.reply {
                                let new_id = reply.id.clone();
                                for sid in &reply.stroke_ids {
                                    r.answered_stroke_ids.insert(sid.clone());
                                }
                                r.replies.push(reply);
                                if r.page_idx == page {
                                    let pen_busy = r
                                        .last_pen_activity
                                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                                    if pen_busy {
                                        self.pending_refresh = Some(RefreshScope::AskChromeOnly);
                                    } else {
                                        r.comment_view = CommentView::Single(new_id);
                                        self.pending_refresh =
                                            Some(RefreshScope::Full(RefreshMode::Crisp));
                                    }
                                }
                            } else if let Some(qid) = resp.pending_question_id {
                                let y = resp
                                    .pending_rect
                                    .map(|pr| pr.y)
                                    .unwrap_or(anchor_y)
                                    .max(self.layout.reader_top_h + 16);
                                r.queued_notes.push(QueuedMarginNote {
                                    question_id: qid,
                                    page,
                                    anchor_y: y,
                                });
                                if r.page_idx == page && r.comment_view != CommentView::Closed {
                                    self.pending_refresh =
                                        Some(RefreshScope::Full(RefreshMode::Crisp));
                                }
                            }
                        }
                        Err(e) => {
                            self.status_msg = Some(format!("ASK ERR: {e}"));
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                    }
                }
            }
        }

        let arrived_replies: Option<Vec<InlineReply>> = if let Screen::Reader(r) = &mut self.screen
        {
            if let Some(rx) = &r.reply_poll_rx {
                if let Ok(res) = rx.try_recv() {
                    r.reply_poll_rx = None;
                    res.ok()
                } else {
                    None
                }
            } else {
                let interval = if !r.queued_notes.is_empty() {
                    Duration::from_millis(REPLY_POLL_FAST_MS)
                } else {
                    Duration::from_millis(REPLY_POLL_IDLE_MS)
                };
                let pen_quiet = r.active_stroke.is_none()
                    && r.last_pen_activity
                        .map(|t| t.elapsed() >= Duration::from_millis(PEN_QUIET_BEFORE_POLL_MS))
                        .unwrap_or(true);
                if r.last_reply_poll.elapsed() >= interval && pen_quiet {
                    r.last_reply_poll = Instant::now();
                    let client = self.client.clone();
                    let doc_id = r.manifest.summary.id.clone();
                    let (tx, rx) = mpsc::channel();
                    thread::spawn(move || {
                        // Receiver only drops if Reader closes while reply poll is in flight.
                        let _ = tx.send(client.get_replies(&doc_id));
                    });
                    r.reply_poll_rx = Some(rx);
                }
                None
            }
        } else {
            None
        };

        if let Some(remote_replies) = arrived_replies {
            if let Screen::Reader(r) = &mut self.screen {
                let existing_ids: HashSet<String> =
                    r.replies.iter().map(|rep| rep.id.clone()).collect();
                let new_ones: Vec<InlineReply> = remote_replies
                    .into_iter()
                    .filter(|rep| !existing_ids.contains(&rep.id))
                    .collect();
                if !new_ones.is_empty() {
                    let cur_page = r.page_idx;
                    let mut newest_on_page: Option<String> = None;
                    for rep in new_ones {
                        for sid in &rep.stroke_ids {
                            r.answered_stroke_ids.insert(sid.clone());
                        }
                        r.queued_notes.retain(|q| q.question_id != rep.id);
                        if rep.page == cur_page {
                            newest_on_page = Some(rep.id.clone());
                        }
                        r.replies.push(rep);
                    }
                    if let Some(new_id) = newest_on_page {
                        let pen_busy = r
                            .last_pen_activity
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                        if pen_busy {
                            // Never interrupt active handwriting: silently update the right-gutter `C` pin.
                            self.pending_refresh = Some(RefreshScope::AskChromeOnly);
                        } else {
                            // Open ONLY this newly arrived single comment card right next to its `C` pin.
                            r.comment_view = CommentView::Single(new_id);
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                    }
                }
            }
        }

        // Debounced 1,200ms Reader & Sketchpad ink/stamp autosave
        match &mut self.screen {
            Screen::Reader(r) => {
                if let Some(rx) = &r.autosave_rx {
                    if let Ok((rev, updated_at_ms, res)) = rx.try_recv() {
                        r.autosave_rx = None;
                        match res {
                            Ok(()) => {
                                r.synced_rev = r.synced_rev.max(rev);
                                r.last_autosave_err = None;
                                self.online = true;
                                self.journal
                                    .mark_synced(&r.manifest.summary.id, updated_at_ms);
                            }
                            Err(_) => {
                                r.autosave_inflight_rev = r.synced_rev;
                                self.online = false;
                                r.last_autosave_err = Some(Instant::now());
                            }
                        }
                    }
                }
                let debounce_ready = r.flush_immediately
                    || r.last_mutation.is_some_and(|t| {
                        t.elapsed() >= Duration::from_millis(AUTOSAVE_DEBOUNCE_MS)
                    });
                let backoff_ready = r.flush_immediately
                    || r.last_autosave_err.is_none_or(|t| {
                        t.elapsed() >= Duration::from_secs(AUTOSAVE_ERR_BACKOFF_SECS)
                    });
                if r.dirty_rev > r.synced_rev
                    && r.active_stroke.is_none()
                    && r.autosave_rx.is_none()
                    && debounce_ready
                    && backoff_ready
                {
                    r.flush_immediately = false;
                    spawn_reader_autosave(r, &self.client, &self.journal);
                }
            }
            Screen::Sketchpad(s) => {
                if let Some(rx) = &s.autosave_rx {
                    if let Ok((rev, updated_at_ms, maybe_new_id, res)) = rx.try_recv() {
                        s.autosave_rx = None;
                        if let Some(new_id) = maybe_new_id {
                            if s.doc_id != new_id {
                                let old_id = s.doc_id.clone();
                                self.journal.remap_doc_id(&old_id, &new_id);
                                s.doc_id = new_id;
                            }
                        }
                        match res {
                            Ok(()) => {
                                s.synced_rev = s.synced_rev.max(rev);
                                s.last_autosave_err = None;
                                self.online = true;
                                self.journal.mark_synced(&s.doc_id, updated_at_ms);
                            }
                            Err(_) => {
                                s.autosave_inflight_rev = s.synced_rev;
                                self.online = false;
                                s.last_autosave_err = Some(Instant::now());
                            }
                        }
                    }
                }
                if s.dirty_rev > s.synced_rev
                    && s.surface.active_stroke.is_none()
                    && s.autosave_rx.is_none()
                    && !s.is_ai_working()
                    && s.last_mutation
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(AUTOSAVE_DEBOUNCE_MS))
                    && s.last_autosave_err.is_none_or(|t| {
                        t.elapsed() >= Duration::from_secs(AUTOSAVE_ERR_BACKOFF_SECS)
                    })
                {
                    spawn_sketch_autosave(s, &self.client, &self.journal);
                }
            }
            Screen::App(_) | Screen::Inbox => {}
        }

        // Background 12s offline journal replay for closed documents & offline-created sketchpads
        if let Some(rx) = &self.offline_sync_rx {
            if let Ok(synced_items) = rx.try_recv() {
                self.offline_sync_rx = None;
                if !synced_items.is_empty() {
                    let was_online = self.online;
                    self.online = true;
                    let mut remapped_any = false;
                    for (old_id, new_id, _ts) in &synced_items {
                        if old_id != new_id {
                            remapped_any = true;
                            for d in &mut self.docs {
                                if d.id == *old_id {
                                    d.id = new_id.clone();
                                }
                            }
                        }
                    }
                    if matches!(self.screen, Screen::Inbox) && (!was_online || remapped_any) {
                        self.trigger_async_inbox_sync();
                    }
                }
            }
        } else if self.last_offline_retry.elapsed()
            >= Duration::from_secs(OFFLINE_REPLAY_INTERVAL_SECS)
        {
            let pen_quiet = match &self.screen {
                Screen::Reader(r) => r
                    .last_pen_activity
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(PEN_QUIET_BEFORE_POLL_MS)),
                Screen::Sketchpad(s) => s.surface.is_pen_quiet(),
                Screen::App(a) => a.surface.is_pen_quiet(),
                Screen::Inbox => true,
            };
            if pen_quiet {
                self.last_offline_retry = Instant::now();
                let active_doc_id = match &self.screen {
                    Screen::Reader(r) => Some(r.manifest.summary.id.as_str()),
                    Screen::Sketchpad(s) => Some(s.doc_id.as_str()),
                    Screen::App(_) | Screen::Inbox => None,
                };
                let unsynced: Vec<JournalEntry> = self
                    .journal
                    .list_unsynced()
                    .into_iter()
                    .filter(|e| Some(e.doc_id.as_str()) != active_doc_id)
                    .collect();
                if !unsynced.is_empty() {
                    self.offline_sync_rx =
                        Some(spawn_journal_replay(unsynced, &self.client, &self.journal));
                }
            }
        }

        Ok(())
    }

    fn trigger_inline_ask(
        &mut self,
        explicit_strokes: Option<Vec<Stroke>>,
        _backend: &mut dyn PlatformBackend,
    ) -> Result<()> {
        let top_h = self.layout.reader_top_h;
        let profile = self.profile;
        let Screen::Reader(r) = &mut self.screen else {
            return Ok(());
        };
        if r.pending_ask.is_some() {
            self.status_msg = Some("AGENT ALREADY WORKING ON YOUR QUESTION...".into());
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            return Ok(());
        }
        let new_strokes = explicit_strokes.unwrap_or_else(|| collect_recent_unasked_cluster(r));
        if new_strokes.is_empty() {
            self.status_msg = Some("WRITE A NOTE (OR LASSO OLD NOTES), THEN TAP [ASK AI]".into());
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            return Ok(());
        }

        let doc_id = r.manifest.summary.id.clone();
        let page = r.page_idx;

        let mut s_bounds = Rect::new(0, 0, 0, 0);
        for s in &new_strokes {
            if let Some(b) = s.bounds_for(profile.width, profile.height) {
                s_bounds = s_bounds.union(&b);
            }
        }
        let anchor_y = s_bounds.y.max(top_h + 16);

        let all_page_strokes: Vec<Stroke> = r
            .strokes
            .iter()
            .filter(|s| s.page == page)
            .cloned()
            .collect();
        let existing_replies: Vec<InlineReply> = r
            .replies
            .iter()
            .filter(|rep| rep.page == page)
            .cloned()
            .collect();

        for s in &new_strokes {
            r.answered_stroke_ids.insert(s.id.clone());
        }

        let req = AskInlineRequest {
            doc_id: doc_id.clone(),
            page,
            new_strokes,
            all_page_strokes,
            existing_replies,
            device: (profile.id != DeviceId::Rm1).then_some(profile.id),
        };

        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        let doc_id_clone = doc_id.clone();
        thread::spawn(move || {
            let res = client.ask_inline(&doc_id_clone, &req);
            let _ = tx.send(res);
        });

        r.pending_ask = Some(PendingAsk {
            doc_id,
            page,
            anchor_y,
            rx,
        });
        self.status_msg = None;
        // Edge-only refresh (top bar + 64px right gutter `C..` pin): ZERO EPDC collision with writing.
        self.pending_refresh = Some(if r.comment_view != CommentView::Closed {
            RefreshScope::Full(RefreshMode::Crisp)
        } else {
            RefreshScope::AskChromeOnly
        });
        Ok(())
    }

    fn flush_canvas(&mut self, backend: &mut dyn PlatformBackend, mode: RefreshMode) -> Result<()> {
        if let Some(dirty) = self.canvas.take_dirty() {
            backend.present(&self.canvas, dirty, mode)?;
        }
        Ok(())
    }

    fn trigger_async_apps_sync(&mut self) {
        if self.apps_poll_rx.is_some() {
            return;
        }
        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // Receiver only drops if App shuts down while GET /apps is in flight.
            let _ = tx.send(client.list_apps());
        });
        self.apps_poll_rx = Some(rx);
    }

    fn trigger_async_inbox_sync(&mut self) {
        self.trigger_async_apps_sync();
        if self.inbox_poll_rx.is_some() {
            return;
        }
        self.last_inbox_poll = Instant::now();
        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // Receiver only drops if App shuts down while GET /docs is in flight.
            let _ = tx.send(client.list_docs());
        });
        self.inbox_poll_rx = Some(rx);
    }

    fn sync_inbox(&mut self, show_err: bool) -> bool {
        let mut apps_changed = false;
        if let Ok(new_apps) = self.client.list_apps() {
            if new_apps != self.apps {
                self.apps = new_apps;
                apps_changed = true;
            }
        }
        match self.client.list_docs() {
            Ok(list) => {
                let changed = apps_changed
                    || list.len() != self.docs.len()
                    || list.iter().zip(self.docs.iter()).any(|(a, b)| {
                        a.id != b.id
                            || a.updated_at != b.updated_at
                            || a.reply_count != b.reply_count
                            || a.archived != b.archived
                            || a.status != b.status
                    });
                self.docs = list;
                self.clamp_inbox_page();
                self.online = true;
                if show_err {
                    self.status_msg = None;
                }
                changed
            }
            Err(e) => {
                self.online = false;
                if show_err {
                    self.status_msg = Some(format!("OFFLINE: {e}"));
                }
                apps_changed
            }
        }
    }

    fn filtered_doc_indices(&self) -> Vec<usize> {
        filtered_doc_indices_for(&self.docs, self.filter)
    }

    fn inbox_item_count(&self) -> usize {
        if self.filter == InboxFilter::Apps {
            1 + self.apps.len()
        } else {
            self.filtered_doc_indices().len()
        }
    }

    fn clamp_inbox_page(&mut self) {
        let count = self.inbox_item_count();
        let rows = self.layout.inbox_rows_per_page.max(1);
        let max_p = count.saturating_sub(1) / rows;
        if self.inbox_page > max_p {
            self.inbox_page = max_p;
        }
    }

    fn flush_dirty_ink_on_navigation(&mut self) {
        self.flush_dirty_sync(false);
    }

    fn flush_dirty_on_shutdown(&mut self) {
        self.flush_dirty_sync(true);
    }

    fn flush_dirty_sync(&mut self, delete_empty_new_sketch: bool) {
        match &mut self.screen {
            Screen::Reader(r) => {
                if let Some(stroke) = r.active_stroke.take() {
                    if !stroke.points.is_empty() {
                        r.strokes.push(stroke.clone());
                        r.push_undo(UndoOp::AddStroke(stroke));
                        mark_reader_dirty(r, &self.journal);
                    }
                }
                let doc_id = r.manifest.summary.id.clone();
                let has_unsynced_journal = self.journal.load(&doc_id).is_some_and(|j| !j.synced);
                if r.dirty_rev > r.synced_rev || has_unsynced_journal {
                    let ts = now_ms();
                    r.last_dirty_ms = ts;
                    let entry = JournalEntry {
                        doc_id: doc_id.clone(),
                        title: r.manifest.summary.title.clone(),
                        is_sketch: false,
                        strokes: r.strokes.clone(),
                        stamps: r.stamps.clone(),
                        updated_at_ms: ts,
                        synced: false,
                    };
                    self.journal.save(&entry);
                    let req = AutosaveRequest {
                        doc_id: doc_id.clone(),
                        strokes: r.strokes.clone(),
                        stamps: r.stamps.clone(),
                        updated_at_ms: ts,
                    };
                    if self.client.autosave_doc(&doc_id, &req).is_ok() {
                        self.journal.mark_synced(&doc_id, ts);
                        r.synced_rev = r.dirty_rev;
                        r.autosave_inflight_rev = r.dirty_rev;
                        self.online = true;
                    }
                }
            }
            Screen::Sketchpad(s) => {
                s.commit_active_stroke(&self.journal);
                let doc_id = s.doc_id.clone();
                if s.newly_created && s.surface.strokes.is_empty() {
                    if delete_empty_new_sketch {
                        self.journal.remove(&doc_id);
                        if !doc_id.starts_with("local_") {
                            // Best-effort cleanup of empty newly-created remote sketchpad on shutdown.
                            let _ = self.client.delete_doc(&doc_id);
                        }
                    }
                    self.journal.flush();
                    return;
                }
                let has_unsynced_journal = self.journal.load(&doc_id).is_some_and(|j| !j.synced);
                if s.dirty_rev > s.synced_rev
                    || doc_id.starts_with("local_")
                    || has_unsynced_journal
                {
                    let ts = now_ms();
                    s.last_dirty_ms = ts;
                    let entry = JournalEntry {
                        doc_id: doc_id.clone(),
                        title: s.title.clone(),
                        is_sketch: true,
                        strokes: s.surface.strokes.clone(),
                        stamps: Vec::new(),
                        updated_at_ms: ts,
                        synced: false,
                    };
                    self.journal.save(&entry);
                    let mut target_id = doc_id.clone();
                    let mut can_autosave = true;
                    if target_id.starts_with("local_") {
                        match self.client.create_sketchpad(&s.title) {
                            Ok(resp) => {
                                self.journal.remap_doc_id(&doc_id, &resp.id);
                                target_id = resp.id;
                                s.doc_id = target_id.clone();
                            }
                            Err(_) => {
                                can_autosave = false;
                            }
                        }
                    }
                    if can_autosave {
                        let req = AutosaveRequest {
                            doc_id: target_id.clone(),
                            strokes: s.surface.strokes.clone(),
                            stamps: Vec::new(),
                            updated_at_ms: ts,
                        };
                        if self.client.autosave_doc(&target_id, &req).is_ok() {
                            self.journal.mark_synced(&target_id, ts);
                            s.synced_rev = s.dirty_rev;
                            s.autosave_inflight_rev = s.dirty_rev;
                            self.online = true;
                        }
                    }
                }
            }
            Screen::App(_) | Screen::Inbox => {}
        }
        self.journal.flush();
    }

    fn flush_journal_queue(&mut self, blocking: bool) {
        let active_doc_id = match &self.screen {
            Screen::Reader(r) => Some(r.manifest.summary.id.clone()),
            Screen::Sketchpad(s) => Some(s.doc_id.clone()),
            Screen::App(_) | Screen::Inbox => None,
        };
        let unsynced: Vec<JournalEntry> = self
            .journal
            .list_unsynced()
            .into_iter()
            .filter(|e| active_doc_id.as_deref() != Some(e.doc_id.as_str()))
            .collect();
        if unsynced.is_empty() {
            return;
        }
        if blocking {
            for entry in unsynced {
                let old_id = entry.doc_id.clone();
                let mut target_id = old_id.clone();
                if entry.is_sketch && target_id.starts_with("local_") {
                    match self.client.create_sketchpad(&entry.title) {
                        Ok(resp) => {
                            self.journal.remap_doc_id(&old_id, &resp.id);
                            target_id = resp.id;
                            for d in &mut self.docs {
                                if d.id == old_id {
                                    d.id = target_id.clone();
                                }
                            }
                        }
                        Err(err) => {
                            if !err.to_string().contains("returned HTTP") {
                                break;
                            }
                            continue;
                        }
                    }
                }
                let req = AutosaveRequest {
                    doc_id: target_id.clone(),
                    strokes: entry.strokes,
                    stamps: entry.stamps,
                    updated_at_ms: entry.updated_at_ms,
                };
                match self.client.autosave_doc(&target_id, &req) {
                    Ok(()) => {
                        self.journal.mark_synced(&target_id, entry.updated_at_ms);
                        self.online = true;
                    }
                    Err(err) => {
                        if !err.to_string().contains("returned HTTP") {
                            break;
                        }
                    }
                }
            }
        } else if self.offline_sync_rx.is_none() {
            self.last_offline_retry = Instant::now();
            self.offline_sync_rx =
                Some(spawn_journal_replay(unsynced, &self.client, &self.journal));
        }
    }

    fn enter_sleep(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        self.flush_dirty_ink_on_navigation();
        self.flush_journal_queue(true);
        self.journal.flush();
        self.pending_refresh = None;

        draw_sleep_screen(&mut self.canvas, &self.text, self.profile);
        self.canvas.take_dirty();
        let full = Rect::new(0, 0, self.profile.width, self.profile.height);
        backend.present(&self.canvas, full, RefreshMode::FullClear)?;

        match backend.suspend() {
            Ok(true) => {
                let now = Instant::now();
                self.sim_sleeping = false;
                self.last_user_input = now;
                self.last_wake = Some(now);
                self.render_screen(backend.battery_percent());
                self.canvas.take_dirty();
                backend.present(&self.canvas, full, RefreshMode::FullClear)?;
                self.flush_journal_queue(true);
                if matches!(self.screen, Screen::Inbox) && self.sync_inbox(false) {
                    self.render_screen(backend.battery_percent());
                    self.flush_canvas(backend, RefreshMode::Crisp)?;
                }
            }
            Ok(false) => {
                self.sim_sleeping = true;
            }
            Err(e) => {
                self.sim_sleeping = false;
                self.last_user_input = Instant::now();
                self.status_msg = Some(format!("Sleep failed: {e}"));
                self.render_screen(backend.battery_percent());
                self.canvas.take_dirty();
                backend.present(&self.canvas, full, RefreshMode::FullClear)?;
            }
        }
        Ok(())
    }

    fn wake_from_sim_sleep(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        self.sim_sleeping = false;
        self.last_user_input = Instant::now();
        self.pending_refresh = None;
        self.render_screen(backend.battery_percent());
        self.canvas.take_dirty();
        backend.present(
            &self.canvas,
            Rect::new(0, 0, self.profile.width, self.profile.height),
            RefreshMode::FullClear,
        )?;
        self.flush_journal_queue(false);
        if matches!(self.screen, Screen::Inbox) {
            self.trigger_async_inbox_sync();
        }
        Ok(())
    }

    fn create_and_open_sketchpad(&mut self) {
        self.flush_active_document_async();
        let title = format!("Sketchpad — {}", Local::now().format("%b %d %H:%M"));
        let doc_id = match self.client.create_sketchpad(&title) {
            Ok(resp) => {
                self.online = true;
                resp.id
            }
            Err(_) => {
                self.online = false;
                format!("local_{}", &Uuid::new_v4().to_string()[..6])
            }
        };
        self.screen = Screen::Sketchpad(Box::new(SketchpadState {
            doc_id,
            title,
            archived: false,
            newly_created: true,
            dirty_rev: 0,
            synced_rev: 0,
            autosave_inflight_rev: 0,
            last_dirty_ms: 0,
            last_mutation: None,
            autosave_rx: None,
            last_autosave_err: None,
            surface: InkSurface::new(Vec::new()),
            replies: Vec::new(),
            comment_view: CommentView::Closed,
            comments_overlay_rect: None,
            rail_open: true,
            cam_x: 0.0,
            cam_y: 0.0,
            zoom: 1.0,
            gesture_active: false,
            zoom_dirty: false,
            last_gesture_event: Instant::now(),
            last_hud_flush: Instant::now(),
            pending_ask_rx: None,
            active_task_id: None,
            task_poll_rx: None,
            last_task_poll: Instant::now(),
        }));
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
    }

    fn close_sketchpad(&mut self) {
        self.flush_active_document_async();
        self.screen = Screen::Inbox;
        self.status_msg = None;
        self.trigger_async_inbox_sync();
        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
    }

    fn open_extension_app(&mut self, id: String, name: String) {
        self.flush_active_document_async();
        match self.client.open_app(&id) {
            Ok(resp) => {
                self.online = true;
                self.screen = Screen::App(Box::new(AppState {
                    id,
                    name,
                    status: resp.status,
                    surface: InkSurface::new(resp.strokes),
                    unsent_strokes: Vec::new(),
                    ink_rx: None,
                }));
                self.status_msg = None;
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
            Err(e) => {
                self.online = false;
                self.status_msg = Some(format!("OPEN APP ERR: {e}"));
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
        }
    }

    fn trigger_immediate_reader_autosave(&mut self) {
        if let Screen::Reader(r) = &mut self.screen {
            if let Some(stroke) = r.active_stroke.take() {
                if !stroke.points.is_empty() {
                    r.strokes.push(stroke.clone());
                    r.push_undo(UndoOp::AddStroke(stroke));
                    mark_reader_dirty(r, &self.journal);
                }
            }
            if r.dirty_rev > r.synced_rev {
                if r.last_dirty_ms == 0 {
                    r.last_dirty_ms = now_ms();
                }
                let entry = JournalEntry {
                    doc_id: r.manifest.summary.id.clone(),
                    title: r.manifest.summary.title.clone(),
                    is_sketch: false,
                    strokes: r.strokes.clone(),
                    stamps: r.stamps.clone(),
                    updated_at_ms: r.last_dirty_ms,
                    synced: false,
                };
                self.journal.save_async(entry);
                r.last_autosave_err = None;
                if r.autosave_rx.is_none() {
                    spawn_reader_autosave(r, &self.client, &self.journal);
                } else {
                    r.flush_immediately = true;
                }
            }
        }
    }

    fn flush_active_document_async(&mut self) {
        match &mut self.screen {
            Screen::Reader(r) => {
                if let Some(stroke) = r.active_stroke.take() {
                    if !stroke.points.is_empty() {
                        r.strokes.push(stroke.clone());
                        r.push_undo(UndoOp::AddStroke(stroke));
                        mark_reader_dirty(r, &self.journal);
                    }
                }
                if r.dirty_rev > r.synced_rev {
                    let ts = if r.last_dirty_ms > 0 {
                        r.last_dirty_ms
                    } else {
                        now_ms()
                    };
                    r.last_dirty_ms = ts;
                    let doc_id = r.manifest.summary.id.clone();
                    let entry = JournalEntry {
                        doc_id: doc_id.clone(),
                        title: r.manifest.summary.title.clone(),
                        is_sketch: false,
                        strokes: r.strokes.clone(),
                        stamps: r.stamps.clone(),
                        updated_at_ms: ts,
                        synced: false,
                    };
                    self.journal.save_async(entry);
                    if r.dirty_rev > r.autosave_inflight_rev {
                        r.autosave_inflight_rev = r.dirty_rev;
                        let req = AutosaveRequest {
                            doc_id: doc_id.clone(),
                            strokes: r.strokes.clone(),
                            stamps: r.stamps.clone(),
                            updated_at_ms: ts,
                        };
                        let client = self.client.clone();
                        let journal = self.journal.clone();
                        thread::spawn(move || {
                            if client.autosave_doc(&doc_id, &req).is_ok() {
                                journal.mark_synced(&doc_id, ts);
                            }
                        });
                    }
                }
            }
            Screen::Sketchpad(s) => {
                s.commit_active_stroke(&self.journal);
                let doc_id = s.doc_id.clone();
                if s.newly_created && s.surface.strokes.is_empty() {
                    self.journal.remove(&doc_id);
                    if !doc_id.starts_with("local_") {
                        let client = self.client.clone();
                        thread::spawn(move || {
                            // Best-effort cleanup of empty newly-created remote sketchpad.
                            let _ = client.delete_doc(&doc_id);
                        });
                    }
                } else {
                    let has_unsynced_journal =
                        self.journal.load(&doc_id).is_some_and(|j| !j.synced);
                    if s.dirty_rev > s.synced_rev
                        || doc_id.starts_with("local_")
                        || has_unsynced_journal
                    {
                        let ts = if s.last_dirty_ms > 0 {
                            s.last_dirty_ms
                        } else {
                            now_ms()
                        };
                        s.last_dirty_ms = ts;
                        let title = s.title.clone();
                        let strokes = s.surface.strokes.clone();
                        let entry = JournalEntry {
                            doc_id: doc_id.clone(),
                            title: title.clone(),
                            is_sketch: true,
                            strokes: strokes.clone(),
                            stamps: Vec::new(),
                            updated_at_ms: ts,
                            synced: false,
                        };
                        self.journal.save_async(entry);
                        if s.dirty_rev > s.autosave_inflight_rev
                            || doc_id.starts_with("local_")
                            || has_unsynced_journal
                        {
                            s.autosave_inflight_rev = s.dirty_rev;
                            let client = self.client.clone();
                            let journal = self.journal.clone();
                            thread::spawn(move || {
                                let mut target_id = doc_id.clone();
                                if target_id.starts_with("local_") {
                                    match client.create_sketchpad(&title) {
                                        Ok(resp) => {
                                            journal.remap_doc_id(&doc_id, &resp.id);
                                            target_id = resp.id;
                                        }
                                        Err(_) => return,
                                    }
                                }
                                let req = AutosaveRequest {
                                    doc_id: target_id.clone(),
                                    strokes,
                                    stamps: Vec::new(),
                                    updated_at_ms: ts,
                                };
                                if client.autosave_doc(&target_id, &req).is_ok() {
                                    journal.mark_synced(&target_id, ts);
                                }
                            });
                        }
                    }
                }
            }
            Screen::App(_) | Screen::Inbox => {}
        }
    }

    fn trigger_sketchpad_ask(&mut self) {
        let Screen::Sketchpad(s) = &mut self.screen else {
            return;
        };
        if s.is_ai_working() {
            return;
        };
        if s.surface.strokes.is_empty() {
            self.status_msg = Some("DRAW SOMETHING FIRST, THEN TAP [ASK AI]".into());
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            return;
        }
        // If created offline earlier, materialize on daemon right before asking AI.
        if s.doc_id.starts_with("local_") {
            if let Ok(resp) = self.client.create_sketchpad(&s.title) {
                self.journal.remap_doc_id(&s.doc_id, &resp.id);
                s.doc_id = resp.id;
            }
        }
        let req = SketchAskRequest {
            doc_id: s.doc_id.clone(),
            view_x: s.cam_x,
            view_y: s.cam_y,
            view_w: self.profile.width as f32 / s.zoom,
            view_h: self.profile.height as f32 / s.zoom,
            strokes: s.surface.strokes.clone(),
        };
        let doc_id = s.doc_id.clone();
        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // Receiver only drops if Sketchpad closes while sketch-ask is in flight.
            let _ = tx.send(client.ask_sketchpad(&doc_id, &req));
        });
        s.pending_ask_rx = Some(rx);
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::SketchTopBarOnly);
    }

    fn open_document(&mut self, idx: usize) {
        self.flush_active_document_async();
        let Some(summary) = self.docs.get(idx).cloned() else {
            return;
        };
        if summary.category == DocCategory::Sketch {
            let sketch_archived = is_doc_archived(&summary);
            let review_res = self.client.get_review(&summary.id);
            let existing_sub = review_res.as_ref().ok().and_then(|opt| opt.clone());
            let replies = existing_sub
                .as_ref()
                .map(|sub| sub.replies.clone())
                .unwrap_or_default();
            let local_journal = self.journal.load(&summary.id);
            let (strokes, dirty_rev, synced_rev, last_dirty_ms, last_mutation) = match local_journal
            {
                Some(j) if !j.synced => (j.strokes, 1, 0, j.updated_at_ms, Some(Instant::now())),
                Some(j) if review_res.is_err() => (j.strokes, 0, 0, j.updated_at_ms, None),
                _ => (
                    existing_sub.map(|sub| sub.strokes).unwrap_or_default(),
                    0,
                    0,
                    0,
                    None,
                ),
            };
            self.screen = Screen::Sketchpad(Box::new(SketchpadState {
                doc_id: summary.id,
                title: summary.title,
                archived: sketch_archived,
                newly_created: false,
                dirty_rev,
                synced_rev,
                autosave_inflight_rev: 0,
                last_dirty_ms,
                last_mutation,
                autosave_rx: None,
                last_autosave_err: None,
                surface: InkSurface::new(strokes),
                replies,
                comment_view: CommentView::Closed,
                comments_overlay_rect: None,
                rail_open: true,
                cam_x: 0.0,
                cam_y: 0.0,
                zoom: 1.0,
                gesture_active: false,
                zoom_dirty: false,
                last_gesture_event: Instant::now(),
                last_hud_flush: Instant::now(),
                pending_ask_rx: None,
                active_task_id: None,
                task_poll_rx: None,
                last_task_poll: Instant::now(),
            }));
            self.status_msg = None;
            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            return;
        }
        let t0 = Instant::now();
        let doc_index_label = format!("{:02}", idx + 1);
        let client = &self.client;
        let doc_id = summary.id.as_str();
        // Reopen where the reader left off.
        let start_page = summary
            .last_page
            .filter(|p| *p < summary.page_count)
            .unwrap_or(0);

        // Fetch manifest, page 0, and existing review in parallel (1 roundtrip instead of 3 sequential!).
        let (manifest_res, page0_res, review_res) = thread::scope(|s| {
            let h_manifest = s.spawn(|| client.get_manifest(doc_id));
            let h_page0 = s.spawn(|| client.get_page_gray(doc_id, start_page));
            let h_review = s.spawn(|| client.get_review(doc_id));
            (
                h_manifest
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("manifest thread panicked"))),
                h_page0
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("page0 thread panicked"))),
                h_review.join().unwrap_or(Ok(None)),
            )
        });

        match manifest_res {
            Ok(manifest) => {
                let start_page = if start_page < manifest.pages.len() {
                    start_page
                } else {
                    0
                };
                let mut cache = HashMap::new();
                if let Ok(bg) = page0_res {
                    cache.insert(start_page, bg);
                }
                let review_failed = review_res.is_err();
                let existing = review_res.ok().flatten();
                let (daemon_strokes, daemon_stamps, replies) = match existing {
                    Some(sub) => (sub.strokes, sub.stamps, sub.replies),
                    None => (Vec::new(), Vec::new(), Vec::new()),
                };
                let local_journal = self.journal.load(doc_id);
                let (strokes, stamps, dirty_rev, synced_rev, last_dirty_ms, last_mutation) =
                    match local_journal {
                        Some(j) if !j.synced => (
                            j.strokes,
                            j.stamps,
                            1,
                            0,
                            j.updated_at_ms,
                            Some(Instant::now()),
                        ),
                        Some(j) if review_failed => {
                            (j.strokes, j.stamps, 0, 0, j.updated_at_ms, None)
                        }
                        _ => (daemon_strokes, daemon_stamps, 0, 0, 0, None),
                    };
                let answered_stroke_ids: HashSet<String> =
                    strokes.iter().map(|s| s.id.clone()).collect();
                let (prefetch_tx, prefetch_rx) = mpsc::channel();
                self.screen = Screen::Reader(Box::new(ReaderState {
                    manifest,
                    doc_index_label,
                    page_idx: start_page,
                    page_cache: cache,
                    prefetch_inflight: HashSet::new(),
                    prefetch_rx: Some(prefetch_rx),
                    prefetch_tx,
                    strokes,
                    stamps,
                    replies,
                    undo_stack: Vec::new(),
                    redo_stack: Vec::new(),
                    active_stroke: None,
                    eraser_active: false,
                    erased_batch: Vec::new(),
                    lasso_points: Vec::new(),
                    selection: None,
                    mode: ActiveMode::Tool(ToolKind::Pen),
                    stroke_size: StrokeSize::Medium,
                    rail_open: true,
                    zoom: 1.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    gesture_active: false,
                    zoom_dirty: false,
                    last_gesture_event: Instant::now(),
                    last_gesture_flush: Instant::now(),
                    last_hud_flush: Instant::now(),
                    comment_view: CommentView::Closed,
                    comments_overlay_rect: None,
                    last_pen_activity: None,
                    answered_stroke_ids,
                    pending_ask: None,
                    queued_notes: Vec::new(),
                    last_reply_poll: Instant::now(),
                    reply_poll_rx: None,
                    dirty_rev,
                    synced_rev,
                    autosave_inflight_rev: 0,
                    last_dirty_ms,
                    last_mutation,
                    flush_immediately: false,
                    autosave_rx: None,
                    last_autosave_err: None,
                    nav: None,
                    jump_origin: None,
                    last_saved_page: start_page,
                    disp_w: self.profile.width,
                    disp_h: self.profile.height,
                }));
                self.prefetch_nearby_pages();
                self.status_msg = None;
                eprintln!(
                    "[perf] open_document({doc_id}) loaded in {}ms",
                    t0.elapsed().as_millis()
                );
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
            Err(e) => {
                self.status_msg = Some(format!("OPEN ERR: {e}"));
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
        }
    }

    /// Shows page `target` of the open document. A jump (from the navigator) remembers the
    /// page it left, so the reader can go back; turning one page does not.
    fn go_to_page(&mut self, target: usize, is_jump: bool) {
        let (cur, total) = match &self.screen {
            Screen::Reader(r) => (r.page_idx, r.manifest.pages.len()),
            _ => return,
        };
        if total == 0 {
            return;
        }
        let target = target.min(total - 1);
        if target != cur {
            self.trigger_immediate_reader_autosave();
        }
        if let Screen::Reader(r) = &mut self.screen {
            r.nav = None;
            if target != cur {
                if is_jump {
                    r.jump_origin = Some(cur);
                }
                r.page_idx = target;
                r.reset_zoom();
                r.comment_view = CommentView::Closed;
                r.comments_overlay_rect = None;
                r.selection = None;
            }
        }
        self.ensure_current_page_loaded();
        self.save_reading_position();
        self.status_msg = None;
        self.pending_refresh = Some(RefreshScope::Full(if is_jump {
            RefreshMode::Crisp
        } else {
            RefreshMode::FastUi
        }));
    }

    /// Tells the daemon which page is open, in the background, so the document reopens here.
    fn save_reading_position(&mut self) {
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        if r.page_idx == r.last_saved_page {
            return;
        }
        r.last_saved_page = r.page_idx;
        let (doc_id, page) = (r.manifest.summary.id.clone(), r.page_idx);
        if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
            d.last_page = Some(page);
        }
        let client = self.client.clone();
        thread::spawn(move || {
            if let Err(e) = client.set_position(&doc_id, page) {
                eprintln!("[position] could not save page {page} of {doc_id}: {e}");
            }
        });
    }

    fn prefetch_nearby_pages(&mut self) {
        let Screen::Reader(r) = &mut self.screen else {
            return;
        };
        let total = r.manifest.pages.len();
        let doc_id = r.manifest.summary.id.clone();
        let candidates = [r.page_idx + 1, r.page_idx + 2, r.page_idx.saturating_sub(1)];
        for p in candidates {
            if p < total && !r.page_cache.contains_key(&p) && !r.prefetch_inflight.contains(&p) {
                r.prefetch_inflight.insert(p);
                let client = self.client.clone();
                let doc_id_c = doc_id.clone();
                let tx = r.prefetch_tx.clone();
                thread::spawn(move || {
                    if let Ok(bg) = client.get_page_gray(&doc_id_c, p) {
                        let _ = tx.send((p, bg));
                    }
                });
            }
        }
    }

    fn ensure_current_page_loaded(&mut self) {
        if let Screen::Reader(r) = &mut self.screen {
            let pidx = r.page_idx;
            if !r.page_cache.contains_key(&pidx) {
                if let Ok(bg) = self.client.get_page_gray(&r.manifest.summary.id, pidx) {
                    r.page_cache.insert(pidx, bg);
                }
            }
        }
        self.prefetch_nearby_pages();
    }

    fn handle_event(&mut self, ev: InputEvent, backend: &mut dyn PlatformBackend) -> Result<Rect> {
        let mut ink_dirty = Rect::new(0, 0, 0, 0);
        let lay = self.layout;
        let disp_w = self.profile.width;
        let disp_h = self.profile.height;
        if ev != InputEvent::Quit {
            self.last_user_input = Instant::now();
        }
        if self.sim_sleeping {
            if matches!(
                ev,
                InputEvent::ButtonPress(PhysicalButton::Power) | InputEvent::TouchTap { .. }
            ) {
                self.wake_from_sim_sleep(backend)?;
            }
            return Ok(ink_dirty);
        }
        if self.nav_open() && ev != InputEvent::Quit {
            let d = self.handle_nav_event(ev, backend)?;
            self.sync_touch_mode(backend);
            return Ok(d);
        }
        match ev {
            InputEvent::ForceRefresh => {
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FullClear));
            }
            InputEvent::ToggleTouchDraw => {
                self.trigger_action(UiAction::ToggleTouchDraw, backend)?;
            }
            InputEvent::QuickTool(n) => {
                match &mut self.screen {
                    Screen::Reader(r) => {
                        r.selection = None;
                        r.mode = match n {
                            0 => ActiveMode::Tool(ToolKind::Pen),
                            1 => ActiveMode::Tool(ToolKind::Pencil),
                            _ => ActiveMode::Tool(ToolKind::Eraser),
                        };
                        if !self.profile.has_emr_stylus {
                            self.reader_draw_mode = true;
                        }
                        self.pending_refresh = Some(if r.rail_open {
                            RefreshScope::LeftRailFast
                        } else {
                            RefreshScope::Full(RefreshMode::Crisp)
                        });
                    }
                    Screen::Sketchpad(s) => {
                        s.surface.mode = match n {
                            0 => ActiveMode::Tool(ToolKind::Pen),
                            1 => ActiveMode::Tool(ToolKind::Pencil),
                            _ => ActiveMode::Tool(ToolKind::Eraser),
                        };
                        if !self.profile.has_emr_stylus {
                            self.sketch_draw_mode = true;
                        }
                        self.pending_refresh = Some(if s.rail_open {
                            RefreshScope::LeftRailFast
                        } else {
                            RefreshScope::Full(RefreshMode::FastUi)
                        });
                    }
                    Screen::App(a) => {
                        a.surface.mode = match n {
                            0 | 1 => ActiveMode::Tool(ToolKind::Pen),
                            _ => ActiveMode::Tool(ToolKind::Eraser),
                        };
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                    }
                    Screen::Inbox => {}
                }
                self.sync_touch_mode(backend);
            }
            InputEvent::ButtonPress(btn) => self.handle_physical_button(btn, backend)?,
            InputEvent::TouchTap { x, y } => {
                if let Some(action) = self.hit_button(x, y) {
                    self.trigger_action(action, backend)?;
                } else if !self.profile.has_emr_stylus {
                    // On touch-first devices: tap outside open comments closes them; in unzoomed
                    // Read mode, left/right edge taps turn pages when no physical page buttons exist.
                    let mut closed_overlay = false;
                    match &mut self.screen {
                        Screen::Reader(r) if r.comment_view != CommentView::Closed => {
                            let overlay =
                                r.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                            if !overlay.contains(x, y) {
                                r.comment_view = CommentView::Closed;
                                r.comments_overlay_rect = None;
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                            }
                            closed_overlay = true;
                        }
                        Screen::Sketchpad(s) if s.comment_view != CommentView::Closed => {
                            let overlay =
                                s.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                            if !overlay.contains(x, y) {
                                s.comment_view = CommentView::Closed;
                                s.comments_overlay_rect = None;
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                            }
                            closed_overlay = true;
                        }
                        _ => {}
                    }
                    if !closed_overlay
                        && !self.profile.has_physical_nav_buttons
                        && !self.desired_touch_draw_mode()
                    {
                        if let Screen::Reader(r) = &self.screen {
                            if !r.is_zoomed() && r.selection.is_none() && y > lay.reader_top_h {
                                let left_margin = if r.rail_open { lay.rail_w } else { 0 };
                                if x >= disp_w * 76 / 100 {
                                    self.trigger_action(UiAction::PageNext, backend)?;
                                } else if x >= left_margin && x <= left_margin + disp_w * 22 / 100 {
                                    self.trigger_action(UiAction::PagePrev, backend)?;
                                }
                            }
                        }
                    }
                }
            }
            InputEvent::PinchZoom {
                scale_ratio,
                center_x,
                center_y,
            } => match &mut self.screen {
                Screen::Reader(r) => {
                    if r.comment_view == CommentView::Closed {
                        let (doc_cx, doc_cy) = r.screen_to_doc(center_x, center_y);
                        let mut new_zoom = (r.zoom * scale_ratio).clamp(1.0, 3.2);
                        if new_zoom < 1.03 && scale_ratio < 1.0 {
                            new_zoom = 1.0;
                        }
                        if (new_zoom - r.zoom).abs() >= 0.008 {
                            r.zoom = new_zoom;
                            r.pan_x = doc_cx - center_x / r.zoom;
                            r.pan_y = doc_cy - center_y / r.zoom;
                            r.clamp_pan();
                            r.gesture_active = true;
                            r.zoom_dirty = true;
                            r.last_gesture_event = Instant::now();
                            if self.pending_refresh.is_none()
                                && r.last_hud_flush.elapsed() >= Duration::from_millis(120)
                            {
                                r.last_hud_flush = Instant::now();
                                self.pending_refresh = Some(RefreshScope::ZoomHudOnly);
                            }
                        }
                    }
                }
                Screen::Sketchpad(s) => {
                    if s.comment_view == CommentView::Closed {
                        let (wcx, wcy) = s.screen_to_world(center_x, center_y);
                        let new_zoom = (s.zoom * scale_ratio).clamp(0.35, 3.2);
                        if (new_zoom - s.zoom).abs() >= 0.008 {
                            s.zoom = new_zoom;
                            s.cam_x = wcx - center_x / s.zoom;
                            s.cam_y = wcy - center_y / s.zoom;
                            s.gesture_active = true;
                            s.zoom_dirty = true;
                            s.last_gesture_event = Instant::now();
                            if self.pending_refresh.is_none()
                                && s.last_hud_flush.elapsed() >= Duration::from_millis(120)
                            {
                                s.last_hud_flush = Instant::now();
                                self.pending_refresh = Some(RefreshScope::SketchTopBarOnly);
                            }
                        }
                    }
                }
                Screen::App(_) | Screen::Inbox => {}
            },
            InputEvent::TouchPan { dx, dy } => {
                if !self.profile.has_emr_stylus {
                    match &mut self.screen {
                        Screen::Reader(r) => {
                            if r.comment_view == CommentView::Closed {
                                if r.is_zoomed() {
                                    r.pan_x -= dx / r.zoom;
                                    r.pan_y -= dy / r.zoom;
                                    r.clamp_pan();
                                    r.gesture_active = true;
                                    r.zoom_dirty = true;
                                    r.last_gesture_event = Instant::now();
                                } else {
                                    self.swipe_pan_accum.0 += dx;
                                    self.swipe_pan_accum.1 += dy;
                                }
                            }
                        }
                        Screen::Sketchpad(s) => {
                            if s.comment_view == CommentView::Closed {
                                s.cam_x -= dx / s.zoom;
                                s.cam_y -= dy / s.zoom;
                                s.gesture_active = true;
                                s.zoom_dirty = true;
                                s.last_gesture_event = Instant::now();
                            }
                        }
                        Screen::Inbox => {
                            self.swipe_pan_accum.0 += dx;
                            self.swipe_pan_accum.1 += dy;
                        }
                        Screen::App(_) => {}
                    }
                }
            }
            InputEvent::TouchGestureEnd => {
                let (sw_x, sw_y) = std::mem::take(&mut self.swipe_pan_accum);
                let horiz_swipe = sw_x.abs() >= 70.0 && sw_x.abs() > sw_y.abs() * 1.5;
                match &mut self.screen {
                    Screen::Reader(r) => {
                        if r.gesture_active {
                            r.gesture_active = false;
                            if r.zoom < 1.03 {
                                r.reset_zoom();
                                r.zoom_dirty = true;
                            }
                            if r.zoom_dirty {
                                r.zoom_dirty = false;
                                r.last_gesture_flush = Instant::now();
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                            }
                        } else if horiz_swipe && !self.profile.has_emr_stylus && !r.is_zoomed() {
                            if sw_x < 0.0 {
                                self.trigger_action(UiAction::PageNext, backend)?;
                            } else {
                                self.trigger_action(UiAction::PagePrev, backend)?;
                            }
                        }
                    }
                    Screen::Sketchpad(s) => {
                        if s.gesture_active {
                            s.gesture_active = false;
                            if s.zoom_dirty {
                                s.zoom_dirty = false;
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                            }
                        }
                    }
                    Screen::Inbox => {
                        if horiz_swipe && !self.profile.has_emr_stylus {
                            if sw_x < 0.0 {
                                self.trigger_action(UiAction::InboxNext, backend)?;
                            } else {
                                self.trigger_action(UiAction::InboxPrev, backend)?;
                            }
                        }
                    }
                    Screen::App(_) => {}
                }
            }
            InputEvent::PenDown { x, y, pressure } => {
                let ux = x as u32;
                let uy = y as u32;
                if let Some(action) = self.hit_button(ux, uy) {
                    self.trigger_action(action, backend)?;
                    return Ok(ink_dirty);
                }
                if let Screen::Reader(r) = &mut self.screen {
                    if r.comment_view != CommentView::Closed {
                        let overlay = r.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                        if !overlay.contains(ux, uy) {
                            r.comment_view = CommentView::Closed;
                            r.comments_overlay_rect = None;
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                        return Ok(ink_dirty);
                    }
                    r.last_pen_activity = Some(Instant::now());
                    let vp = r.viewport(lay);
                    if vp.contains(ux, uy) {
                        if let Some(sel) = &mut r.selection {
                            if sel.bounds.expand(16, disp_w, disp_h).contains(ux, uy) {
                                sel.dragging = true;
                                sel.drag_start = (x, y);
                                sel.drag_last = (x, y);
                                return Ok(ink_dirty);
                            } else {
                                r.selection = None;
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                            }
                        }

                        match r.mode {
                            ActiveMode::Lasso => {
                                r.lasso_points.clear();
                                r.lasso_points.push((x, y));
                            }
                            ActiveMode::Stamp(kind) => {
                                let st = Stamp {
                                    id: Uuid::new_v4().to_string()[..8].to_string(),
                                    page: r.page_idx,
                                    kind,
                                    x: ux,
                                    y: uy,
                                    timestamp_ms: now_ms(),
                                };
                                r.stamps.push(st.clone());
                                r.push_undo(UndoOp::AddStamp(st));
                                mark_reader_dirty(r, &self.journal);
                                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                            }
                            ActiveMode::Tool(ToolKind::Eraser) => {
                                r.eraser_active = true;
                                r.erased_batch.clear();
                                let (doc_x, doc_y) = r.screen_to_doc(x, y);
                                if let Some(doc_patch) = erase_near(r, doc_x, doc_y, disp_w, disp_h)
                                {
                                    mark_reader_dirty(r, &self.journal);
                                    let screen_patch = r.doc_rect_to_screen(doc_patch);
                                    let clamped = clamp_rect_to(screen_patch, vp);
                                    if !clamped.is_empty() {
                                        paint_reader_region(&mut self.canvas, r, clamped);
                                        self.canvas.take_dirty();
                                        // Best-effort fast partial repaint of erased Reader region.
                                        let _ = backend.present(
                                            &self.canvas,
                                            clamped,
                                            RefreshMode::FastUi,
                                        );
                                    }
                                }
                            }
                            ActiveMode::Tool(
                                tool @ (ToolKind::Pen | ToolKind::Pencil | ToolKind::Highlighter),
                            ) => {
                                let width = r.stroke_size.width_for(tool);
                                let (doc_x, doc_y) = r.screen_to_doc(x, y);
                                let doc_pt = StrokePoint {
                                    x: doc_x,
                                    y: doc_y,
                                    pressure,
                                };
                                let screen_pt = StrokePoint { x, y, pressure };
                                let stroke = Stroke {
                                    id: Uuid::new_v4().to_string()[..8].to_string(),
                                    page: r.page_idx,
                                    tool,
                                    width,
                                    points: vec![doc_pt],
                                    timestamp_ms: now_ms(),
                                    author_is_ai: false,
                                };
                                let dirty = draw_live_segment(
                                    &mut self.canvas,
                                    tool,
                                    width * r.zoom,
                                    screen_pt,
                                    screen_pt,
                                    Some(vp),
                                );
                                r.active_stroke = Some(stroke);
                                if !dirty.is_empty() {
                                    ink_dirty = ink_dirty.union(&dirty);
                                }
                            }
                        }
                    }
                } else if let Screen::Sketchpad(s) = &mut self.screen {
                    if s.comment_view != CommentView::Closed {
                        let overlay = s.comments_overlay_rect.unwrap_or(lay.comments_overlay_rect);
                        if !overlay.contains(ux, uy) {
                            s.comment_view = CommentView::Closed;
                            s.comments_overlay_rect = None;
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                        return Ok(ink_dirty);
                    }
                    let vp = s.viewport(lay);
                    let (cam_x, cam_y, zoom) = (s.cam_x, s.cam_y, s.zoom);
                    let (dirty, erased) = s.surface.pen_down(
                        &mut self.canvas,
                        x,
                        y,
                        pressure,
                        cam_x,
                        cam_y,
                        zoom,
                        vp,
                        disp_w,
                        disp_h,
                    );
                    if !dirty.is_empty() {
                        ink_dirty = ink_dirty.union(&dirty);
                    }
                    if let Some(screen_patch) = erased {
                        repaint_sketch_erase(
                            &mut self.canvas,
                            backend,
                            s,
                            &self.journal,
                            screen_patch,
                            vp,
                        );
                    }
                } else if let Screen::App(a) = &mut self.screen {
                    let vp = a.viewport(lay);
                    let (dirty, erased) = a.surface.pen_down(
                        &mut self.canvas,
                        x,
                        y,
                        pressure,
                        0.0,
                        0.0,
                        1.0,
                        vp,
                        disp_w,
                        disp_h,
                    );
                    if !dirty.is_empty() {
                        ink_dirty = ink_dirty.union(&dirty);
                    }
                    if let Some(screen_patch) = erased {
                        repaint_app_erase(&mut self.canvas, backend, a, screen_patch, vp);
                    }
                }
            }
            InputEvent::PenMove { x, y, pressure } => {
                if let Screen::Reader(r) = &mut self.screen {
                    r.last_pen_activity = Some(Instant::now());
                    let vp = r.viewport(lay);
                    if let Some(sel) = &mut r.selection {
                        if sel.dragging {
                            let dx = x - sel.drag_last.0;
                            let dy = y - sel.drag_last.1;
                            if dx * dx + dy * dy >= 16.0 {
                                sel.drag_last = (x, y);
                                for s in &mut r.strokes {
                                    if sel.stroke_ids.contains(&s.id) {
                                        for pt in &mut s.points {
                                            pt.x = (pt.x + dx)
                                                .clamp((vp.x + 4) as f32, (disp_w - 4) as f32);
                                            pt.y = (pt.y + dy)
                                                .clamp((vp.y + 4) as f32, (disp_h - 4) as f32);
                                        }
                                    }
                                }
                                if let Some(nb) = compute_strokes_bounds(
                                    &r.strokes,
                                    &sel.stroke_ids,
                                    disp_w,
                                    disp_h,
                                ) {
                                    sel.bounds = nb;
                                }
                                self.pending_refresh =
                                    Some(RefreshScope::Full(RefreshMode::FastInk));
                            }
                            return Ok(ink_dirty);
                        }
                    }

                    if !r.lasso_points.is_empty() && vp.contains(x as u32, y as u32) {
                        let prev = *r.lasso_points.last().unwrap();
                        let dx = x - prev.0;
                        let dy = y - prev.1;
                        if dx * dx + dy * dy >= 16.0 {
                            let d = self.canvas.draw_pen_segment(
                                prev.0,
                                prev.1,
                                x,
                                y,
                                2.2,
                                80,
                                Some(vp),
                            );
                            r.lasso_points.push((x, y));
                            if !d.is_empty() {
                                ink_dirty = ink_dirty.union(&d);
                            }
                        }
                        return Ok(ink_dirty);
                    }

                    if r.eraser_active {
                        let (doc_x, doc_y) = r.screen_to_doc(x, y);
                        if let Some(doc_patch) = erase_near(r, doc_x, doc_y, disp_w, disp_h) {
                            mark_reader_dirty(r, &self.journal);
                            let screen_patch = r.doc_rect_to_screen(doc_patch);
                            let clamped = clamp_rect_to(screen_patch, vp);
                            if !clamped.is_empty() {
                                paint_reader_region(&mut self.canvas, r, clamped);
                                self.canvas.take_dirty();
                                // Best-effort fast partial repaint of erased Reader region.
                                let _ = backend.present(&self.canvas, clamped, RefreshMode::FastUi);
                            }
                        }
                    } else if let (zoom, pan_x, pan_y, Some(stroke)) =
                        (r.zoom, r.pan_x, r.pan_y, &mut r.active_stroke)
                    {
                        if vp.contains(x as u32, y as u32) {
                            let prev_doc = *stroke.points.last().unwrap();
                            let prev_sx = (prev_doc.x - pan_x) * zoom;
                            let prev_sy = (prev_doc.y - pan_y) * zoom;
                            let dx = x - prev_sx;
                            let dy = y - prev_sy;
                            if dx * dx + dy * dy >= 2.25 {
                                let prev_screen = StrokePoint {
                                    x: prev_sx,
                                    y: prev_sy,
                                    pressure: prev_doc.pressure,
                                };
                                let next_screen = StrokePoint { x, y, pressure };
                                let next_doc = StrokePoint {
                                    x: pan_x + x / zoom,
                                    y: pan_y + y / zoom,
                                    pressure,
                                };
                                let dirty = draw_live_segment(
                                    &mut self.canvas,
                                    stroke.tool,
                                    stroke.width * zoom,
                                    prev_screen,
                                    next_screen,
                                    Some(vp),
                                );
                                stroke.points.push(next_doc);
                                if !dirty.is_empty() {
                                    ink_dirty = ink_dirty.union(&dirty);
                                }
                            }
                        }
                    }
                } else if let Screen::Sketchpad(s) = &mut self.screen {
                    if s.comment_view != CommentView::Closed {
                        return Ok(ink_dirty);
                    }
                    let vp = s.viewport(lay);
                    let (cam_x, cam_y, zoom) = (s.cam_x, s.cam_y, s.zoom);
                    let (dirty, erased) = s.surface.pen_move(
                        &mut self.canvas,
                        x,
                        y,
                        pressure,
                        cam_x,
                        cam_y,
                        zoom,
                        vp,
                        disp_w,
                        disp_h,
                    );
                    if !dirty.is_empty() {
                        ink_dirty = ink_dirty.union(&dirty);
                    }
                    if let Some(screen_patch) = erased {
                        repaint_sketch_erase(
                            &mut self.canvas,
                            backend,
                            s,
                            &self.journal,
                            screen_patch,
                            vp,
                        );
                    }
                } else if let Screen::App(a) = &mut self.screen {
                    let vp = a.viewport(lay);
                    let (dirty, erased) = a.surface.pen_move(
                        &mut self.canvas,
                        x,
                        y,
                        pressure,
                        0.0,
                        0.0,
                        1.0,
                        vp,
                        disp_w,
                        disp_h,
                    );
                    if !dirty.is_empty() {
                        ink_dirty = ink_dirty.union(&dirty);
                    }
                    if let Some(screen_patch) = erased {
                        repaint_app_erase(&mut self.canvas, backend, a, screen_patch, vp);
                    }
                }
            }
            InputEvent::PenCancel => {
                // Abort an accidental touch dot (e.g. when 2nd finger lands for pinch/pan) without committing.
                let mut cancel_region: Option<Rect> = None;
                match &mut self.screen {
                    Screen::Reader(r) => {
                        r.lasso_points.clear();
                        r.eraser_active = false;
                        if let Some(stroke) = r.active_stroke.take() {
                            if let Some(b) = stroke.bounds_for(disp_w, disp_h) {
                                let sb = r.doc_rect_to_screen(b);
                                let pad = ((stroke.width * r.zoom).ceil() as u32).max(6) + 4;
                                cancel_region = Some(sb.expand(pad, disp_w, disp_h));
                            }
                        }
                    }
                    Screen::Sketchpad(s) => {
                        s.surface.eraser_active = false;
                        if let Some(stroke) = s.surface.active_stroke.take() {
                            if let Some((wx0, wy0, wx1, wy1)) = stroke.world_bounds() {
                                let pad = ((stroke.width * s.zoom).ceil() as u32).max(6) + 4;
                                let x0 =
                                    ((wx0 - s.cam_x) * s.zoom).floor().clamp(0.0, disp_w as f32)
                                        as u32;
                                let y0 =
                                    ((wy0 - s.cam_y) * s.zoom).floor().clamp(0.0, disp_h as f32)
                                        as u32;
                                let x1 = ((wx1 - s.cam_x) * s.zoom).ceil().clamp(0.0, disp_w as f32)
                                    as u32;
                                let y1 = ((wy1 - s.cam_y) * s.zoom).ceil().clamp(0.0, disp_h as f32)
                                    as u32;
                                cancel_region = Some(
                                    Rect::new(
                                        x0,
                                        y0,
                                        x1.saturating_sub(x0).max(1),
                                        y1.saturating_sub(y0).max(1),
                                    )
                                    .expand(pad, disp_w, disp_h),
                                );
                            }
                        }
                    }
                    Screen::App(a) => {
                        a.surface.eraser_active = false;
                        if let Some(stroke) = a.surface.active_stroke.take() {
                            if let Some(b) = stroke.bounds_for(disp_w, disp_h) {
                                let pad = (stroke.width.ceil() as u32).max(6) + 4;
                                cancel_region = Some(b.expand(pad, disp_w, disp_h));
                            }
                        }
                    }
                    Screen::Inbox => {}
                }
                if let Some(region) = cancel_region {
                    let repainted = self.repaint_ink_region(region);
                    if !repainted.is_empty() {
                        let _ = backend.present(&self.canvas, repainted, RefreshMode::FastUi);
                    }
                }
            }
            InputEvent::PenUp => {
                if let Screen::Reader(r) = &mut self.screen {
                    r.last_pen_activity = Some(Instant::now());
                    let drag_commit = if let Some(sel) = &mut r.selection {
                        if sel.dragging {
                            sel.dragging = false;
                            let total_dx = sel.drag_last.0 - sel.drag_start.0;
                            let total_dy = sel.drag_last.1 - sel.drag_start.1;
                            if total_dx.abs() > 1.0 || total_dy.abs() > 1.0 {
                                Some(UndoOp::MoveStrokes {
                                    ids: sel.stroke_ids.clone(),
                                    dx: total_dx,
                                    dy: total_dy,
                                })
                            } else {
                                Some(UndoOp::RemoveStrokes(Vec::new()))
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(op) = drag_commit {
                        if matches!(op, UndoOp::MoveStrokes { .. }) {
                            r.push_undo(op);
                            mark_reader_dirty(r, &self.journal);
                        }
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        return Ok(ink_dirty);
                    }

                    if !r.lasso_points.is_empty() {
                        let poly = std::mem::take(&mut r.lasso_points);
                        let pidx = r.page_idx;
                        let selected: Vec<String> = r
                            .strokes
                            .iter()
                            .filter(|s| {
                                s.page == pidx
                                    && s.points.iter().any(|p| point_in_polygon(p.x, p.y, &poly))
                            })
                            .map(|s| s.id.clone())
                            .collect();
                        if !selected.is_empty() {
                            if let Some(bounds) =
                                compute_strokes_bounds(&r.strokes, &selected, disp_w, disp_h)
                            {
                                r.selection = Some(SelectionState {
                                    page: pidx,
                                    stroke_ids: selected,
                                    bounds,
                                    dragging: false,
                                    drag_start: (0.0, 0.0),
                                    drag_last: (0.0, 0.0),
                                });
                            }
                        }
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        return Ok(ink_dirty);
                    }

                    if r.eraser_active {
                        r.eraser_active = false;
                        if !r.erased_batch.is_empty() {
                            let removed = std::mem::take(&mut r.erased_batch);
                            r.push_undo(UndoOp::RemoveStrokes(removed));
                        }
                    }
                    if let Some(stroke) = r.active_stroke.take() {
                        if !stroke.points.is_empty() {
                            r.strokes.push(stroke.clone());
                            r.push_undo(UndoOp::AddStroke(stroke));
                            mark_reader_dirty(r, &self.journal);
                        }
                    }
                } else if let Screen::Sketchpad(s) = &mut self.screen {
                    if s.comment_view != CommentView::Closed {
                        return Ok(ink_dirty);
                    }
                    s.surface.last_pen_activity = Some(Instant::now());
                    s.commit_active_stroke(&self.journal);
                } else if let Screen::App(a) = &mut self.screen {
                    a.surface.last_pen_activity = Some(Instant::now());
                    if let Some(stroke) = a.surface.finish_stroke() {
                        a.unsent_strokes.push(stroke);
                    }
                }
            }
            InputEvent::AltEraserDown { x, y } | InputEvent::AltEraserMove { x, y } => {
                let is_down = matches!(ev, InputEvent::AltEraserDown { .. });
                if let Screen::Sketchpad(s) = &mut self.screen {
                    if is_down {
                        s.surface.eraser_pushed_undo = false;
                    }
                    let vp = s.viewport(lay);
                    let (cam_x, cam_y, zoom) = (s.cam_x, s.cam_y, s.zoom);
                    let (wx, wy) = s.screen_to_world(x, y);
                    if let Some(screen_patch) = s
                        .surface
                        .erase_at(wx, wy, cam_x, cam_y, zoom, disp_w, disp_h)
                    {
                        repaint_sketch_erase(
                            &mut self.canvas,
                            backend,
                            s,
                            &self.journal,
                            screen_patch,
                            vp,
                        );
                    }
                } else if let Screen::App(a) = &mut self.screen {
                    if is_down {
                        a.surface.eraser_pushed_undo = false;
                    }
                    let vp = a.viewport(lay);
                    if let Some(screen_patch) =
                        a.surface.erase_at(x, y, 0.0, 0.0, 1.0, disp_w, disp_h)
                    {
                        repaint_app_erase(&mut self.canvas, backend, a, screen_patch, vp);
                    }
                } else if let Screen::Reader(r) = &mut self.screen {
                    let vp = r.viewport(lay);
                    let (doc_x, doc_y) = r.screen_to_doc(x, y);
                    if let Some(doc_patch) = erase_near(r, doc_x, doc_y, disp_w, disp_h) {
                        mark_reader_dirty(r, &self.journal);
                        let screen_patch = r.doc_rect_to_screen(doc_patch);
                        let clamped = clamp_rect_to(screen_patch, vp);
                        if !clamped.is_empty() {
                            paint_reader_region(&mut self.canvas, r, clamped);
                            self.canvas.take_dirty();
                            // Best-effort fast partial repaint of erased Reader region.
                            let _ = backend.present(&self.canvas, clamped, RefreshMode::FastUi);
                        }
                    }
                }
            }
            InputEvent::AltEraserUp => match &mut self.screen {
                Screen::Reader(r) => {
                    if !r.erased_batch.is_empty() {
                        let removed = std::mem::take(&mut r.erased_batch);
                        r.push_undo(UndoOp::RemoveStrokes(removed));
                    }
                }
                Screen::Sketchpad(s) => {
                    s.surface.eraser_pushed_undo = false;
                }
                Screen::App(a) => {
                    a.surface.eraser_pushed_undo = false;
                }
                Screen::Inbox => {}
            },
            InputEvent::Quit => {}
        }
        self.sync_touch_mode(backend);
        Ok(ink_dirty)
    }

    fn handle_physical_button(
        &mut self,
        btn: PhysicalButton,
        backend: &mut dyn PlatformBackend,
    ) -> Result<()> {
        match (&self.screen, btn) {
            (Screen::Inbox, PhysicalButton::Left) => {
                self.trigger_action(UiAction::InboxPrev, backend)
            }
            (Screen::Inbox, PhysicalButton::Right) => {
                self.trigger_action(UiAction::InboxNext, backend)
            }
            (Screen::Inbox, PhysicalButton::Home) => {
                self.trigger_action(UiAction::SyncInbox, backend)
            }
            (Screen::Reader(_), PhysicalButton::Left) => {
                self.trigger_action(UiAction::PagePrev, backend)
            }
            (Screen::Reader(_), PhysicalButton::Right) => {
                self.trigger_action(UiAction::PageNext, backend)
            }
            (Screen::Reader(_), PhysicalButton::Home) => {
                self.trigger_action(UiAction::BackToInbox, backend)
            }
            (Screen::Sketchpad(_), PhysicalButton::Left) => {
                self.trigger_action(UiAction::SketchPan(-1, 0), backend)
            }
            (Screen::Sketchpad(_), PhysicalButton::Right) => {
                self.trigger_action(UiAction::SketchPan(1, 0), backend)
            }
            (Screen::Sketchpad(_), PhysicalButton::Home) => {
                self.trigger_action(UiAction::CloseSketchpad, backend)
            }
            (Screen::App(_), PhysicalButton::Home) => {
                self.trigger_action(UiAction::CloseApp, backend)
            }
            (Screen::App(_), PhysicalButton::Left | PhysicalButton::Right) => Ok(()),
            (_, PhysicalButton::Power) => {
                if self
                    .last_wake
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(1200))
                {
                    return Ok(());
                }
                self.enter_sleep(backend)
            }
        }
    }

    fn hit_button(&self, x: u32, y: u32) -> Option<UiAction> {
        let lay = self.layout;
        if let Some(b) = self.buttons.iter().find(|b| b.rect.contains(x, y)) {
            return Some(b.action.clone());
        }
        // Forgiving touch hit zones tuned so adjacent top-bar & row buttons never bleed into neighbors.
        self.buttons
            .iter()
            .find(|b| {
                let (pad_x, pad_y) = if b.rect.y < lay.reader_top_h {
                    (3u32, 10u32)
                } else if b.rect.x < lay.rail_w && b.rect.w <= lay.rail_w {
                    (10u32, 6u32)
                } else {
                    (5u32, 5u32)
                };
                let x1 = b.rect.x.saturating_sub(pad_x);
                let y1 = b.rect.y.saturating_sub(pad_y);
                let x2 = b.rect.right().saturating_add(pad_x).min(lay.w);
                let y2 = b.rect.bottom().saturating_add(pad_y).min(lay.h);
                Rect::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1)).contains(x, y)
            })
            .map(|b| b.action.clone())
    }

    fn trigger_action(
        &mut self,
        action: UiAction,
        backend: &mut dyn PlatformBackend,
    ) -> Result<()> {
        match action {
            UiAction::SyncInbox => {
                self.trigger_async_inbox_sync();
                self.status_msg = Some("SYNCING INBOX...".into());
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
            UiAction::RefreshFeeds => {
                if self.pending_feed_refresh.is_none() {
                    let client = self.client.clone();
                    let (tx, rx) = mpsc::channel();
                    thread::spawn(move || {
                        // Receiver only drops if App shuts down while trigger_reader_run is in flight.
                        let _ = tx.send(client.trigger_reader_run());
                    });
                    self.pending_feed_refresh = Some(rx);
                    self.status_msg = Some("READER RUN STARTED...".into());
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::NewSketchpad => {
                self.create_and_open_sketchpad();
            }
            UiAction::OpenExtensionApp { id, name } => {
                self.open_extension_app(id, name);
            }
            UiAction::CloseApp => {
                self.filter = InboxFilter::Apps;
                self.screen = Screen::Inbox;
                self.status_msg = None;
                self.trigger_async_inbox_sync();
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
            UiAction::ResetExtensionApp => {
                if let Screen::App(a) = &mut self.screen {
                    a.ink_rx = None;
                    a.unsent_strokes.clear();
                    a.surface.active_stroke = None;
                    match self.client.reset_app(&a.id) {
                        Ok(resp) => {
                            self.online = true;
                            a.surface = InkSurface::new(resp.strokes);
                            a.status = resp.status;
                            self.status_msg = None;
                        }
                        Err(e) => {
                            self.online = false;
                            a.status = format!("RESET ERR: {e}");
                        }
                    }
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::CloseSketchpad => {
                self.close_sketchpad();
            }
            UiAction::ClearSketchpad => {
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.commit_active_stroke(&self.journal);
                    if !s.surface.strokes.is_empty() {
                        s.surface.push_undo_snapshot();
                        s.surface.strokes.clear();
                        mark_sketch_dirty(s, &self.journal);
                    }
                    s.comment_view = CommentView::Closed;
                    s.comments_overlay_rect = None;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::SaveSketchpad => {
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.commit_active_stroke(&self.journal);
                    let ts = now_ms();
                    s.last_dirty_ms = ts;
                    let entry = JournalEntry {
                        doc_id: s.doc_id.clone(),
                        title: s.title.clone(),
                        is_sketch: true,
                        strokes: s.surface.strokes.clone(),
                        stamps: Vec::new(),
                        updated_at_ms: ts,
                        synced: false,
                    };
                    self.journal.save(&entry);
                    if s.doc_id.starts_with("local_") {
                        if let Ok(resp) = self.client.create_sketchpad(&s.title) {
                            self.journal.remap_doc_id(&s.doc_id, &resp.id);
                            s.doc_id = resp.id;
                        }
                    }
                    if !s.doc_id.starts_with("local_") {
                        let req = AutosaveRequest {
                            doc_id: s.doc_id.clone(),
                            strokes: s.surface.strokes.clone(),
                            stamps: Vec::new(),
                            updated_at_ms: ts,
                        };
                        match self.client.autosave_doc(&s.doc_id, &req) {
                            Ok(()) => {
                                self.online = true;
                                s.synced_rev = s.dirty_rev;
                                s.autosave_inflight_rev = s.dirty_rev;
                                s.last_autosave_err = None;
                                self.journal.mark_synced(&s.doc_id, ts);
                                self.status_msg = Some("SKETCHPAD SAVED".into());
                            }
                            Err(_) => {
                                self.online = false;
                                self.status_msg = Some("SAVED OFFLINE (WILL SYNC)".into());
                            }
                        }
                    } else {
                        self.online = false;
                        self.status_msg = Some("SAVED OFFLINE (WILL SYNC)".into());
                    }
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
            }
            UiAction::SketchPan(dx_dir, dy_dir) => {
                if let Screen::Sketchpad(s) = &mut self.screen {
                    let step_x = (self.layout.w as f32 / s.zoom) * 0.42;
                    let step_y = (self.layout.h as f32 / s.zoom) * 0.42;
                    s.cam_x += dx_dir as f32 * step_x;
                    s.cam_y += dy_dir as f32 * step_y;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                }
            }
            UiAction::SketchResetCamera => {
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.cam_x = 0.0;
                    s.cam_y = 0.0;
                    s.zoom = 1.0;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                }
            }
            UiAction::ToggleTouchDraw => match &self.screen {
                Screen::Reader(_) => {
                    self.reader_draw_mode = !self.reader_draw_mode;
                    self.swipe_pan_accum = (0.0, 0.0);
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
                Screen::Sketchpad(_) => {
                    self.sketch_draw_mode = !self.sketch_draw_mode;
                    self.swipe_pan_accum = (0.0, 0.0);
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
                Screen::Inbox | Screen::App(_) => {}
            },
            UiAction::CycleFrontlight => {
                const LEVELS: [u8; 5] = [0, 15, 35, 60, 85];
                let cur = self.frontlight_pct.unwrap_or(0);
                let next = LEVELS.iter().copied().find(|&lvl| lvl > cur).unwrap_or(0);
                match backend.set_frontlight_percent(next) {
                    Ok(()) => {
                        let actual = backend.frontlight_percent().unwrap_or(next);
                        self.frontlight_pct = Some(actual);
                        self.status_msg = Some(if actual == 0 {
                            "FRONTLIGHT OFF".into()
                        } else {
                            format!("FRONTLIGHT {actual}%")
                        });
                    }
                    Err(e) => {
                        self.status_msg = Some(format!("FRONTLIGHT ERR: {e}"));
                    }
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            UiAction::ExitToSystem => {
                self.flush_dirty_on_shutdown();
                self.exit_requested = true;
            }
            UiAction::SwitchToStockOs => {
                self.flush_dirty_on_shutdown();
                if self.profile.id == DeviceId::KindlePw3 {
                    self.exit_requested = true;
                } else {
                    self.status_msg =
                        Some("SWITCHING TO RM OS... (HOLD LEFT+RIGHT TO RETURN)".into());
                    self.render_screen(backend.battery_percent());
                    // Best-effort status toast flush right before handing display over to xochitl.
                    let _ = backend.present(
                        &self.canvas,
                        Rect::new(0, 0, self.layout.w, self.layout.h),
                        RefreshMode::Crisp,
                    );
                    #[cfg(target_os = "linux")]
                    {
                        // Best-effort systemctl handoff to stock reMarkable OS.
                        let _ = std::process::Command::new("systemctl")
                            .args(["start", "--no-block", "xochitl.service"])
                            .status();
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        self.status_msg = Some("RM OS SWITCH ONLY ON REMARKABLE HARDWARE".into());
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                    }
                }
            }
            UiAction::SelectTab(tab) => {
                self.filter = tab;
                self.inbox_page = 0;
                self.status_msg = None;
                if tab == InboxFilter::Apps {
                    self.trigger_async_apps_sync();
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            UiAction::InboxArchive(doc_id) => {
                match self.client.archive_doc(&doc_id, true) {
                    Ok(updated) => {
                        self.online = true;
                        if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                            *d = updated;
                        }
                        self.clamp_inbox_page();
                        self.status_msg = Some("Archived · saved to Archive tab".into());
                    }
                    Err(e) => {
                        self.online = false;
                        self.status_msg = Some(format!("ARCHIVE ERR: {e}"));
                    }
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            UiAction::InboxRestore(doc_id) => {
                match self.client.archive_doc(&doc_id, false) {
                    Ok(updated) => {
                        self.online = true;
                        if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                            *d = updated;
                        }
                        self.clamp_inbox_page();
                        self.status_msg = Some("Restored from Archive".into());
                    }
                    Err(e) => {
                        self.online = false;
                        self.status_msg = Some(format!("RESTORE ERR: {e}"));
                    }
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            UiAction::InboxDelete(doc_id) => {
                let del_res = if doc_id.starts_with("local_") {
                    Ok(())
                } else {
                    self.client.delete_doc(&doc_id)
                };
                match del_res {
                    Ok(()) => {
                        if !doc_id.starts_with("local_") {
                            self.online = true;
                        }
                        self.journal.remove(&doc_id);
                        self.docs.retain(|d| d.id != doc_id);
                        self.clamp_inbox_page();
                        self.status_msg = Some("Deleted permanently".into());
                    }
                    Err(e) => {
                        self.online = false;
                        self.status_msg = Some(format!("DELETE ERR: {e}"));
                    }
                }
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
            }
            UiAction::ToggleArchiveCurrent => {
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.newly_created = false;
                    if s.doc_id.starts_with("local_") {
                        if let Ok(resp) = self.client.create_sketchpad(&s.title) {
                            self.journal.remap_doc_id(&s.doc_id, &resp.id);
                            s.doc_id = resp.id;
                        }
                    }
                }
                self.flush_dirty_ink_on_navigation();
                let target = match &self.screen {
                    Screen::Reader(r) => Some((
                        r.manifest.summary.id.clone(),
                        is_doc_archived(&r.manifest.summary),
                    )),
                    Screen::Sketchpad(s) => Some((s.doc_id.clone(), s.archived)),
                    Screen::App(_) | Screen::Inbox => None,
                };
                if let Some((doc_id, currently_archived)) = target {
                    match self.client.archive_doc(&doc_id, !currently_archived) {
                        Ok(updated) => {
                            self.online = true;
                            if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                                *d = updated;
                            } else {
                                self.docs.insert(0, updated);
                            }
                            self.clamp_inbox_page();
                            self.screen = Screen::Inbox;
                            self.status_msg = Some(if !currently_archived {
                                "Archived · saved to Archive tab".into()
                            } else {
                                "Restored from Archive".into()
                            });
                            self.trigger_async_inbox_sync();
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                        }
                        Err(e) => {
                            self.online = false;
                            self.status_msg = Some(format!("ARCHIVE ERR: {e}"));
                            self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                        }
                    }
                }
            }
            UiAction::OpenDoc(idx) => {
                if let Some(btn) = self
                    .buttons
                    .iter()
                    .find(|b| b.action == UiAction::OpenDoc(idx))
                {
                    let r = btn.rect;
                    self.canvas.fill_rect(Rect::new(r.x, r.y, 10, r.h), 15);
                    self.canvas.take_dirty();
                    // Best-effort instant tactile selection bar flash before document load.
                    let _ = backend.present(&self.canvas, r, RefreshMode::FastInk);
                }
                self.open_document(idx);
            }
            UiAction::InboxPrev => {
                if self.inbox_page > 0 {
                    self.inbox_page -= 1;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
            }
            UiAction::InboxNext => {
                let count = self.inbox_item_count();
                let max_p = count.saturating_sub(1) / self.layout.inbox_rows_per_page;
                if self.inbox_page < max_p {
                    self.inbox_page += 1;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
            }
            UiAction::ToggleRail => match &mut self.screen {
                Screen::Reader(r) => {
                    r.rail_open = !r.rail_open;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
                Screen::Sketchpad(s) => {
                    s.rail_open = !s.rail_open;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                }
                Screen::App(_) | Screen::Inbox => {}
            },
            UiAction::ResetZoom => {
                if let Screen::Reader(r) = &mut self.screen {
                    r.reset_zoom();
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                }
            }
            UiAction::ToggleCommentsAll => match &mut self.screen {
                Screen::Reader(r) => {
                    if r.comment_view == CommentView::All {
                        r.comment_view = CommentView::Closed;
                        r.comments_overlay_rect = None;
                    } else {
                        r.comment_view = CommentView::All;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::Sketchpad(s) => {
                    if s.comment_view == CommentView::All {
                        s.comment_view = CommentView::Closed;
                        s.comments_overlay_rect = None;
                    } else {
                        s.comment_view = CommentView::All;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::App(_) | Screen::Inbox => {}
            },
            UiAction::OpenComment(idx) => match &mut self.screen {
                Screen::Reader(r) => {
                    let p = r.page_idx;
                    let target_id = r
                        .replies
                        .iter()
                        .filter(|rep| rep.page == p)
                        .nth(idx)
                        .map(|rep| rep.id.clone());
                    if let Some(rid) = target_id {
                        if r.comment_view == CommentView::Single(rid.clone()) {
                            r.comment_view = CommentView::Closed;
                            r.comments_overlay_rect = None;
                        } else {
                            r.comment_view = CommentView::Single(rid);
                        }
                    } else {
                        r.comment_view = CommentView::All;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::Sketchpad(s) => {
                    if let Some(rid) = s.replies.get(idx).map(|rep| rep.id.clone()) {
                        if s.comment_view == CommentView::Single(rid.clone()) {
                            s.comment_view = CommentView::Closed;
                            s.comments_overlay_rect = None;
                        } else {
                            s.comment_view = CommentView::Single(rid);
                        }
                    } else {
                        s.comment_view = CommentView::All;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::App(_) | Screen::Inbox => {}
            },
            UiAction::CloseComments => match &mut self.screen {
                Screen::Reader(r) => {
                    r.comment_view = CommentView::Closed;
                    r.comments_overlay_rect = None;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::Sketchpad(s) => {
                    s.comment_view = CommentView::Closed;
                    s.comments_overlay_rect = None;
                    self.status_msg = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
                Screen::App(_) | Screen::Inbox => {}
            },
            UiAction::BackToInbox => {
                self.flush_active_document_async();
                self.screen = Screen::Inbox;
                self.status_msg = None;
                self.trigger_async_inbox_sync();
                self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
            }
            UiAction::AskNow => {
                if matches!(self.screen, Screen::Sketchpad(_)) {
                    self.trigger_sketchpad_ask();
                } else {
                    self.trigger_inline_ask(None, backend)?;
                }
            }
            UiAction::ExportNotes => {
                if let Screen::Reader(r) = &mut self.screen {
                    let doc_id = r.manifest.summary.id.clone();
                    let sub = ReviewSubmission {
                        doc_id: doc_id.clone(),
                        strokes: r.strokes.clone(),
                        stamps: r.stamps.clone(),
                        replies: r.replies.clone(),
                        submitted_at: Utc::now().to_rfc3339(),
                        device: (self.profile.id != DeviceId::Rm1).then_some(self.profile.id),
                    };
                    match self.client.submit_review(&doc_id, &sub) {
                        Ok(exp) => {
                            self.online = true;
                            let ts = now_ms();
                            r.synced_rev = r.dirty_rev;
                            r.autosave_inflight_rev = r.dirty_rev;
                            r.last_dirty_ms = ts;
                            r.last_autosave_err = None;
                            let entry = JournalEntry {
                                doc_id,
                                title: r.manifest.summary.title.clone(),
                                is_sketch: false,
                                strokes: r.strokes.clone(),
                                stamps: r.stamps.clone(),
                                updated_at_ms: ts,
                                synced: true,
                            };
                            self.journal.save(&entry);
                            let n = exp.items.len();
                            self.status_msg = Some(if n == 0 {
                                "NOTHING TO EXPORT YET".to_string()
                            } else {
                                format!(
                                    "EXPORTED {n} REGION{} · AI SUMMARY ON MAC",
                                    if n == 1 { "" } else { "S" }
                                )
                            });
                        }
                        Err(e) => {
                            self.online = false;
                            self.status_msg = Some(format!("EXPORT ERR: {e}"));
                        }
                    }
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::SelectTool(t) => {
                let has_emr = self.profile.has_emr_stylus;
                match &mut self.screen {
                    Screen::Reader(r) => {
                        let had_sel = r.selection.take().is_some();
                        r.mode = ActiveMode::Tool(t);
                        let flipped_draw = !has_emr && !self.reader_draw_mode;
                        if flipped_draw {
                            self.reader_draw_mode = true;
                        }
                        self.status_msg = None;
                        self.pending_refresh = Some(if had_sel || !r.rail_open || flipped_draw {
                            RefreshScope::Full(RefreshMode::FastUi)
                        } else {
                            RefreshScope::LeftRailFast
                        });
                    }
                    Screen::Sketchpad(s) => {
                        s.surface.mode = ActiveMode::Tool(t);
                        let flipped_draw = !has_emr && !self.sketch_draw_mode;
                        if flipped_draw {
                            self.sketch_draw_mode = true;
                        }
                        self.status_msg = None;
                        self.pending_refresh = Some(if s.rail_open && !flipped_draw {
                            RefreshScope::LeftRailFast
                        } else {
                            RefreshScope::Full(RefreshMode::FastUi)
                        });
                    }
                    Screen::App(a) => {
                        a.surface.mode = ActiveMode::Tool(t);
                        self.status_msg = None;
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::FastUi));
                    }
                    Screen::Inbox => {}
                }
            }
            UiAction::SelectLasso => {
                let has_emr = self.profile.has_emr_stylus;
                if let Screen::Reader(r) = &mut self.screen {
                    r.mode = ActiveMode::Lasso;
                    let flipped_draw = !has_emr && !self.reader_draw_mode;
                    if flipped_draw {
                        self.reader_draw_mode = true;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(if r.rail_open && !flipped_draw {
                        RefreshScope::LeftRailFast
                    } else {
                        RefreshScope::Full(RefreshMode::Crisp)
                    });
                }
            }
            UiAction::CycleSize => {
                if let Screen::Reader(r) = &mut self.screen {
                    r.stroke_size = r.stroke_size.next();
                    self.pending_refresh = Some(RefreshScope::LeftRailFast);
                }
            }
            UiAction::SelectStamp(s) => {
                let has_emr = self.profile.has_emr_stylus;
                if let Screen::Reader(r) = &mut self.screen {
                    let had_sel = r.selection.take().is_some();
                    r.mode = ActiveMode::Stamp(s);
                    let flipped_draw = !has_emr && !self.reader_draw_mode;
                    if flipped_draw {
                        self.reader_draw_mode = true;
                    }
                    self.status_msg = None;
                    self.pending_refresh = Some(if had_sel || !r.rail_open || flipped_draw {
                        RefreshScope::Full(RefreshMode::Crisp)
                    } else {
                        RefreshScope::LeftRailFast
                    });
                }
            }
            UiAction::Undo => match &mut self.screen {
                Screen::Reader(r) => {
                    r.active_stroke = None;
                    r.eraser_active = false;
                    if let Some(op) = r.undo_stack.pop() {
                        apply_undo(r, &op);
                        if r.redo_stack.len() >= MAX_UNDO_STEPS {
                            r.redo_stack.remove(0);
                        }
                        r.redo_stack.push(op);
                        r.selection = None;
                        mark_reader_dirty(r, &self.journal);
                        self.status_msg = Some("Undid last action".into());
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                    }
                }
                Screen::Sketchpad(s) => {
                    if s.surface.undo() {
                        mark_sketch_dirty(s, &self.journal);
                        self.status_msg = Some("Undid last action".into());
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                    }
                }
                Screen::App(a) => {
                    if a.surface.undo() {
                        a.sync_unsent_with_surface();
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                    }
                }
                Screen::Inbox => {}
            },
            UiAction::Redo => {
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(op) = r.redo_stack.pop() {
                        apply_redo(r, &op);
                        if r.undo_stack.len() >= MAX_UNDO_STEPS {
                            r.undo_stack.remove(0);
                        }
                        r.undo_stack.push(op);
                        r.selection = None;
                        mark_reader_dirty(r, &self.journal);
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Regal));
                    }
                }
            }
            UiAction::ClearPage => {
                if let Screen::Reader(r) = &mut self.screen {
                    let pidx = r.page_idx;
                    let removed: Vec<Stroke> = r
                        .strokes
                        .iter()
                        .filter(|s| s.page == pidx)
                        .cloned()
                        .collect();
                    let removed_stamps: Vec<Stamp> = r
                        .stamps
                        .iter()
                        .filter(|s| s.page == pidx)
                        .cloned()
                        .collect();
                    let had_changes = !removed.is_empty() || !removed_stamps.is_empty();
                    if had_changes {
                        r.push_undo(UndoOp::RemovePageAnnotations {
                            strokes: removed,
                            stamps: removed_stamps,
                        });
                    }
                    r.strokes.retain(|s| s.page != pidx);
                    r.stamps.retain(|s| s.page != pidx);
                    r.replies.retain(|rep| rep.page != pidx);
                    r.queued_notes.retain(|q| q.page != pidx);
                    r.selection = None;
                    if had_changes {
                        mark_reader_dirty(r, &self.journal);
                    }
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::PagePrev => {
                if let Screen::Reader(r) = &self.screen {
                    if r.page_idx > 0 {
                        let target = r.page_idx - 1;
                        self.go_to_page(target, false);
                    }
                }
            }
            UiAction::PageNext => {
                if let Screen::Reader(r) = &self.screen {
                    if r.page_idx + 1 < r.manifest.pages.len() {
                        let target = r.page_idx + 1;
                        self.go_to_page(target, false);
                    }
                }
            }
            UiAction::OpenNav(_)
            | UiAction::CloseNav
            | UiAction::NavListPrev
            | UiAction::NavListNext
            | UiAction::NavJump(_)
            | UiAction::NavReturn
            | UiAction::NavSearchRun
            | UiAction::NavSearchClear
            | UiAction::NavDigit(_)
            | UiAction::NavBackspace
            | UiAction::NavGo => self.nav_action(action),
            UiAction::SelectionAskAi => {
                let selected_strokes = if let Screen::Reader(r) = &mut self.screen {
                    if let Some(sel) = r.selection.take() {
                        r.strokes
                            .iter()
                            .filter(|s| sel.stroke_ids.contains(&s.id))
                            .cloned()
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                if !selected_strokes.is_empty() {
                    self.trigger_inline_ask(Some(selected_strokes), backend)?;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
            UiAction::SelectionDelete => {
                if let Screen::Reader(r) = &mut self.screen {
                    if let Some(sel) = r.selection.take() {
                        let removed: Vec<Stroke> = r
                            .strokes
                            .iter()
                            .filter(|s| sel.stroke_ids.contains(&s.id))
                            .cloned()
                            .collect();
                        r.strokes.retain(|s| !sel.stroke_ids.contains(&s.id));
                        if !removed.is_empty() {
                            r.push_undo(UndoOp::RemoveStrokes(removed));
                            mark_reader_dirty(r, &self.journal);
                        }
                        self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                    }
                }
            }
            UiAction::SelectionCancel => {
                if let Screen::Reader(r) = &mut self.screen {
                    r.selection = None;
                    self.pending_refresh = Some(RefreshScope::Full(RefreshMode::Crisp));
                }
            }
        }
        self.sync_touch_mode(backend);
        Ok(())
    }

    fn render_screen(&mut self, battery: Option<u8>) {
        self.buttons.clear();
        match &self.screen {
            Screen::Inbox => self.render_inbox_swiss(battery),
            Screen::Reader(_) => self.render_reader_swiss(battery),
            Screen::Sketchpad(_) => self.render_sketchpad_swiss(battery),
            Screen::App(_) => self.render_app_swiss(),
        }
    }

    /// Inbox:
    /// Dithered instrument header, 4-column segmented control with counts, oversized monospaced
    /// indices (`01`, `02`, `03`), dot-matrix page bars, and physical-button-aligned footer strip.
    fn render_inbox_swiss(&mut self, battery: Option<u8>) {
        let lay = self.layout;
        let pad = if lay.compact { 20u32 } else { 36u32 };
        let hdr_y = if lay.compact { 19u32 } else { 22u32 };
        let hdr_h = if lay.compact { 46u32 } else { 50u32 };
        self.canvas.clear(255);

        // 1. Dithered Top Instrument Header
        fill_dither_light(
            &mut self.canvas,
            Rect::new(0, 0, lay.w, lay.inbox_top_h),
            246,
            195,
        );
        self.canvas.draw_hline(0, lay.inbox_top_h - 3, lay.w, 3, 18);

        // Brand plate: name with the tagline underneath.
        let brand = if lay.compact {
            Rect::new(pad, 18, 184, 48)
        } else {
            Rect::new(pad, 20, 290, 54)
        };
        self.canvas.fill_rect(brand, 255);
        self.canvas.stroke_rect(brand, 3, 18);
        self.text.draw_text(
            &mut self.canvas,
            (brand.x + if lay.compact { 12 } else { 20 }) as i32,
            (brand.y + 5) as i32,
            BRAND_NAME,
            if lay.compact { 19.5 } else { 22.0 },
            15,
            FontStyle::Mono,
            Some(brand),
        );
        self.text.draw_text(
            &mut self.canvas,
            (brand.x + if lay.compact { 12 } else { 20 }) as i32,
            (brand.y + if lay.compact { 26 } else { 29 }) as i32,
            BRAND_TAGLINE,
            if lay.compact { 12.0 } else { 15.0 },
            60,
            FontStyle::Mono,
            Some(brand),
        );

        // One-tap [+ SKETCH] / [+ SKETCHPAD] keycap
        let sketch_btn = if lay.compact {
            Rect::new(brand.right() + 10, hdr_y, 134, hdr_h)
        } else {
            Rect::new(344, hdr_y, 190, hdr_h)
        };
        self.canvas.fill_rect(sketch_btn, 18);
        self.canvas.stroke_rect(sketch_btn, 2, 18);
        let sk_lbl = if lay.compact {
            "+ SKETCH"
        } else {
            "+ SKETCHPAD"
        };
        let sk_sz = if lay.compact { 16.5 } else { 19.0 };
        let sk_tw = self.text.measure_width(sk_lbl, sk_sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            (sketch_btn.x as f32 + (sketch_btn.w as f32 - sk_tw) * 0.5).round() as i32,
            (sketch_btn.y + if lay.compact { 13 } else { 14 }) as i32,
            sk_lbl,
            sk_sz,
            255,
            FontStyle::Mono,
            Some(sketch_btn),
        );
        self.buttons.push(UiButton {
            rect: sketch_btn,
            action: UiAction::NewSketchpad,
        });

        // Quick-switch keycap to jump back to stock OS (or exit cleanly on Kindle)
        let os_btn = if lay.compact {
            Rect::new(sketch_btn.right() + 10, hdr_y, 96, hdr_h)
        } else {
            Rect::new(552, hdr_y, 148, hdr_h)
        };
        self.canvas.fill_rect(os_btn, 255);
        self.canvas.stroke_rect(os_btn, 2, 18);
        let (os_lbl, os_action) = if self.profile.id == DeviceId::KindlePw3 {
            ("EXIT >", UiAction::ExitToSystem)
        } else {
            ("RM OS >", UiAction::SwitchToStockOs)
        };
        let os_sz = if lay.compact { 17.0 } else { 20.0 };
        let rm_tw = self.text.measure_width(os_lbl, os_sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            (os_btn.x as f32 + (os_btn.w as f32 - rm_tw) * 0.5).round() as i32,
            (os_btn.y + if lay.compact { 13 } else { 14 }) as i32,
            os_lbl,
            os_sz,
            18,
            FontStyle::Mono,
            Some(os_btn),
        );
        self.buttons.push(UiButton {
            rect: os_btn,
            action: os_action,
        });

        // Right-aligned hardware action keycaps & telemetry plate
        let sync_w = if lay.compact { 118 } else { 162 };
        let refresh_w = if lay.compact { 132 } else { 174 };
        let status_w = if lay.compact { 196 } else { 276 };
        let gap_tight = if lay.compact { 10 } else { 14 };
        let gap_plate = if lay.compact { 10 } else { 22 };

        let sync_rect = Rect::new(lay.w - pad - sync_w, hdr_y, sync_w, hdr_h);
        let refresh_rect = Rect::new(sync_rect.x - gap_tight - refresh_w, hdr_y, refresh_w, hdr_h);
        let status_plate = Rect::new(
            refresh_rect.x - gap_plate - status_w,
            hdr_y,
            status_w,
            hdr_h,
        );

        if self.profile.has_frontlight {
            let fl_w = if lay.compact { 112 } else { 128 };
            let fl_x = status_plate.x - gap_tight - fl_w;
            if fl_x >= os_btn.right() + 6 {
                let fl_rect = Rect::new(fl_x, hdr_y, fl_w, hdr_h);
                let fl_val = self.frontlight_pct.unwrap_or(0);
                let fl_lbl = if fl_val == 0 {
                    "OFF".to_string()
                } else {
                    format!("{fl_val}%")
                };
                self.draw_swiss_icon_label_btn(
                    fl_rect,
                    Icon::Sun,
                    &fl_lbl,
                    fl_val > 0,
                    UiAction::CycleFrontlight,
                );
            }
        }

        // Hardware telemetry plate: ● LIVE | [battery] 92%
        let bat = battery.unwrap_or(100);
        self.canvas.fill_rect(status_plate, 255);
        self.canvas.stroke_rect(status_plate, 2, 18);
        let cx = status_plate.x + if lay.compact { 18 } else { 24 };
        let cy = status_plate.y + status_plate.h / 2;
        if self.online {
            self.canvas.fill_circle(cx as i32, cy as i32, 6, 18);
        } else {
            self.canvas.stroke_circle(cx as i32, cy as i32, 6, 2, 90);
        }
        let net_txt = if self.online { "LIVE" } else { "OFF" };
        let stat_sz = if lay.compact { 16.5 } else { 20.0 };
        let stat_ty = (status_plate.y + if lay.compact { 13 } else { 14 }) as i32;
        self.text.draw_text(
            &mut self.canvas,
            (cx + 16) as i32,
            stat_ty,
            net_txt,
            stat_sz,
            20,
            FontStyle::Mono,
            Some(status_plate),
        );
        let vline_x = status_plate.x + if lay.compact { 78 } else { 122 };
        self.canvas
            .draw_vline(vline_x, status_plate.y + 8, status_plate.h - 16, 2, 175);
        draw_battery_icon(
            &mut self.canvas,
            vline_x + if lay.compact { 10 } else { 18 },
            status_plate.y + if lay.compact { 15 } else { 17 },
            bat,
        );
        self.text.draw_text(
            &mut self.canvas,
            (vline_x + if lay.compact { 52 } else { 64 }) as i32,
            stat_ty,
            &format!("{bat}%"),
            stat_sz,
            20,
            FontStyle::Mono,
            Some(status_plate),
        );

        // Hardware action keycaps: [REFRESH] & [SYNC]
        self.draw_swiss_icon_label_btn(
            refresh_rect,
            Icon::Feeds,
            if lay.compact { "FEEDS" } else { "REFRESH" },
            self.pending_feed_refresh.is_some(),
            UiAction::RefreshFeeds,
        );
        self.draw_swiss_icon_label_btn(sync_rect, Icon::Sync, "SYNC", true, UiAction::SyncInbox);

        // 2. Precision 6-Column Segmented Tab Grid: ALL · READING · PLANS · NOTES · APPS · ARCHIVE
        let tab_y = lay.inbox_top_h;
        let count = |f: InboxFilter| self.docs.iter().filter(|d| f.matches(d)).count();
        let tabs = [
            (
                InboxFilter::All,
                format!("ALL [{:02}]", count(InboxFilter::All)),
            ),
            (
                InboxFilter::Reading,
                format!("READING [{:02}]", count(InboxFilter::Reading)),
            ),
            (
                InboxFilter::Plans,
                format!("PLANS [{:02}]", count(InboxFilter::Plans)),
            ),
            (
                InboxFilter::Notes,
                format!("NOTES [{:02}]", count(InboxFilter::Notes)),
            ),
            (
                InboxFilter::Apps,
                format!("APPS [{:02}]", 1 + self.apps.len()),
            ),
            (
                InboxFilter::Archive,
                format!("ARCHIVE [{:02}]", count(InboxFilter::Archive)),
            ),
        ];
        let col_w = lay.w / tabs.len() as u32;
        for (i, (tab, label)) in tabs.iter().enumerate() {
            let x = i as u32 * col_w;
            let w = if i + 1 == tabs.len() {
                lay.w - x
            } else {
                col_w
            };
            let r = Rect::new(x, tab_y, w, lay.inbox_tab_h);
            let active = self.filter == *tab;
            self.canvas.fill_rect(r, if active { 18 } else { 255 });
            if i > 0 {
                self.canvas.draw_vline(x, tab_y, lay.inbox_tab_h, 2, 18);
            }
            let sz = if lay.compact { 15.0 } else { 18.0 };
            let tw = self.text.measure_width(label, sz, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (r.x as f32 + (r.w as f32 - tw) * 0.5).round() as i32,
                (r.y + (lay.inbox_tab_h - 18) / 2) as i32,
                label,
                sz,
                if active { 255 } else { 25 },
                FontStyle::Mono,
                Some(r),
            );
            self.buttons.push(UiButton {
                rect: r,
                action: UiAction::SelectTab(*tab),
            });
        }
        self.canvas
            .draw_hline(0, tab_y + lay.inbox_tab_h, lay.w, 3, 18);

        // Optional status strip
        let mut y = tab_y + lay.inbox_tab_h + 14;
        if let Some(msg) = &self.status_msg {
            let strip = Rect::new(pad, y, lay.w - pad * 2, 42);
            self.canvas.fill_rect(strip, 24);
            self.text.draw_text(
                &mut self.canvas,
                (pad + 18) as i32,
                (y + 11) as i32,
                msg,
                if lay.compact { 17.0 } else { 19.0 },
                255,
                FontStyle::Mono,
                Some(strip),
            );
            y += 54;
        }

        // 3. APPS 2-Column Tile Grid OR Architectural Indexed Document List
        if self.filter == InboxFilter::Apps {
            let mut tiles: Vec<(String, &'static str, UiAction)> =
                Vec::with_capacity(1 + self.apps.len());
            tiles.push((
                "SKETCHPAD".to_string(),
                "BUILT-IN · INFINITE CANVAS",
                UiAction::NewSketchpad,
            ));
            for app in &self.apps {
                tiles.push((
                    app.name.clone(),
                    "EXTENSION",
                    UiAction::OpenExtensionApp {
                        id: app.id.clone(),
                        name: app.name.clone(),
                    },
                ));
            }
            let start = self.inbox_page * lay.inbox_rows_per_page;
            let end = (start + lay.inbox_rows_per_page).min(tiles.len());
            let gap_x = if lay.compact { 20u32 } else { 28u32 };
            let gap_y = if lay.compact { 20u32 } else { 24u32 };
            let tile_w = (lay.w - pad * 2 - gap_x) / 2;
            let tile_h = if lay.compact { 172u32 } else { 204u32 };
            let grid_y = y + 8;

            for (pos, (title, subtitle, action)) in tiles[start..end].iter().enumerate() {
                let col = (pos % 2) as u32;
                let row_idx = (pos / 2) as u32;
                let tx = pad + col * (tile_w + gap_x);
                let ty = grid_y + row_idx * (tile_h + gap_y);
                if ty + tile_h > lay.inbox_bottom_y {
                    break;
                }
                let tile = Rect::new(tx, ty, tile_w, tile_h);
                self.canvas
                    .fill_rect(Rect::new(tx + 5, ty + 5, tile_w, tile_h), 210);
                self.canvas.fill_rect(tile, 255);
                self.canvas.stroke_rect(tile, 3, 18);

                let num_str = format!("{:02}", start + pos + 1);
                self.text.draw_text(
                    &mut self.canvas,
                    (tx + 22) as i32,
                    (ty + 20) as i32,
                    &num_str,
                    if lay.compact { 30.0 } else { 34.0 },
                    115,
                    FontStyle::Mono,
                    Some(tile),
                );

                let sub_sz = if lay.compact { 14.0 } else { 16.0 };
                let sub_w = self
                    .text
                    .measure_width(subtitle, sub_sz, FontStyle::Mono)
                    .ceil() as u32;
                let badge = Rect::new(
                    tx + if lay.compact { 78 } else { 92 },
                    ty + 23,
                    (sub_w + 20).min(tile_w.saturating_sub(96)),
                    28,
                );
                self.canvas.fill_rect(badge, 22);
                self.text.draw_text(
                    &mut self.canvas,
                    (badge.x + 10) as i32,
                    (badge.y + 6) as i32,
                    subtitle,
                    sub_sz,
                    255,
                    FontStyle::Mono,
                    Some(badge),
                );

                self.canvas
                    .draw_hline(tx + 22, ty + 68, tile_w - 44, 1, 195);

                let title_sz = if lay.compact { 26.0 } else { 30.0 };
                let title_fit =
                    self.text
                        .fit_text(title, title_sz, FontStyle::SansBold, (tile_w - 44) as f32);
                self.text.draw_text(
                    &mut self.canvas,
                    (tx + 22) as i32,
                    (ty + if lay.compact { 86 } else { 100 }) as i32,
                    &title_fit,
                    title_sz,
                    14,
                    FontStyle::SansBold,
                    Some(tile),
                );

                self.text.draw_text(
                    &mut self.canvas,
                    (tx + tile_w - 104) as i32,
                    (ty + tile_h - 36) as i32,
                    "OPEN >",
                    17.5,
                    70,
                    FontStyle::Mono,
                    Some(tile),
                );

                self.buttons.push(UiButton {
                    rect: tile,
                    action: action.clone(),
                });
            }
        } else {
            let indices = self.filtered_doc_indices();
            if indices.is_empty() {
                let (empty_hdr, empty_sub) = match self.filter {
                    InboxFilter::Archive => (
                        "00 // ARCHIVE EMPTY",
                        "Tap ARCHIVE on any Inbox row or open document to file it here.",
                    ),
                    InboxFilter::Notes => (
                        "00 // NO NOTES YET",
                        "Annotate a document and tap EXPORT to generate an AI summary.",
                    ),
                    _ => (
                        "00 // QUEUE EMPTY",
                        "Tap REFRESH/FEEDS to run the reader, or push docs via daemon.",
                    ),
                };
                self.text.draw_text(
                    &mut self.canvas,
                    (pad + 8) as i32,
                    (y + 64) as i32,
                    empty_hdr,
                    if lay.compact { 26.0 } else { 30.0 },
                    60,
                    FontStyle::Mono,
                    None,
                );
                let sub_fit = self.text.fit_text(
                    empty_sub,
                    if lay.compact { 19.0 } else { 23.0 },
                    FontStyle::Sans,
                    (lay.w - pad * 2 - 16) as f32,
                );
                self.text.draw_text(
                    &mut self.canvas,
                    (pad + 8) as i32,
                    (y + 118) as i32,
                    &sub_fit,
                    if lay.compact { 19.0 } else { 23.0 },
                    95,
                    FontStyle::Sans,
                    None,
                );
            } else {
                let start = self.inbox_page * lay.inbox_rows_per_page;
                let end = (start + lay.inbox_rows_per_page).min(indices.len());
                let row_h = lay.inbox_row_h;
                let in_archive_tab = self.filter == InboxFilter::Archive;
                let text_x = if lay.compact { pad + 84 } else { 140 };
                let right_edge = lay.w - pad;

                for (pos, &doc_idx) in indices[start..end].iter().enumerate() {
                    if y + row_h > lay.inbox_bottom_y {
                        break;
                    }
                    let doc = self.docs[doc_idx].clone();
                    let row = Rect::new(pad, y, lay.w - pad * 2, row_h);

                    // Oversized monospaced index numeral (01, 02, 03...)
                    let num_str = format!("{:02}", start + pos + 1);
                    self.text.draw_text(
                        &mut self.canvas,
                        (pad + 8) as i32,
                        (y + (row_h - 46) / 2 - 4) as i32,
                        &num_str,
                        if lay.compact { 40.0 } else { 46.0 },
                        115,
                        FontStyle::Mono,
                        Some(row),
                    );

                    // Compact solid source/category pill + monospaced telemetry line
                    let badge_label = doc_row_badge(&doc);
                    let badge_sz = if lay.compact { 14.5 } else { 16.5 };
                    let bw_text = self
                        .text
                        .measure_width(badge_label, badge_sz, FontStyle::Mono)
                        .ceil() as u32;
                    let badge = Rect::new(text_x, y + 18, bw_text + 22, 28);
                    self.canvas.fill_rect(badge, 22);
                    self.text.draw_text(
                        &mut self.canvas,
                        (badge.x + 11) as i32,
                        (badge.y + 6) as i32,
                        badge_label,
                        badge_sz,
                        255,
                        FontStyle::Mono,
                        Some(badge),
                    );

                    // Right-side 1-tap non-destructive triage buttons (with non-overlapping OpenDoc rect)
                    let (open_rect, right_content_limit) = if !in_archive_tab {
                        let arch_w = if lay.compact { 116 } else { 136 };
                        let arch_btn =
                            Rect::new(right_edge - arch_w - 8, y + (row_h - 46) / 2, arch_w, 46);
                        let dot_x = arch_btn.x - 134;
                        let filled_dots = if doc.reply_count > 0 {
                            (doc.reply_count + 1).min(doc.page_count).max(1)
                        } else if doc.status == DocStatus::Unread {
                            0
                        } else {
                            1
                        };
                        draw_dot_bar(
                            &mut self.canvas,
                            dot_x,
                            y + row_h / 2,
                            filled_dots,
                            doc.page_count,
                        );
                        self.draw_swiss_pill_opt(
                            arch_btn,
                            "ARCHIVE",
                            false,
                            UiAction::InboxArchive(doc.id.clone()),
                            true,
                        );
                        (Rect::new(pad, y, arch_btn.x - pad - 18, row_h), dot_x - 14)
                    } else {
                        let del_w = if lay.compact { 104 } else { 120 };
                        let res_w = if lay.compact { 114 } else { 132 };
                        let delete_btn =
                            Rect::new(right_edge - del_w - 8, y + (row_h - 46) / 2, del_w, 46);
                        let restore_btn =
                            Rect::new(delete_btn.x - 12 - res_w, y + (row_h - 46) / 2, res_w, 46);
                        self.draw_swiss_pill_opt(
                            restore_btn,
                            "RESTORE",
                            false,
                            UiAction::InboxRestore(doc.id.clone()),
                            true,
                        );
                        self.draw_swiss_pill_opt(
                            delete_btn,
                            "DELETE",
                            true,
                            UiAction::InboxDelete(doc.id.clone()),
                            true,
                        );
                        (
                            Rect::new(pad, y, restore_btn.x - pad - 18, row_h),
                            restore_btn.x - 18,
                        )
                    };

                    let author_part = doc
                        .author
                        .as_deref()
                        .map(|a| format!("{}  ·  ", a.to_ascii_uppercase()))
                        .unwrap_or_default();
                    let reply_part = if doc.reply_count > 0 {
                        format!(
                            "  ·  {} AI REPL{}",
                            doc.reply_count,
                            if doc.reply_count == 1 { "Y" } else { "IES" }
                        )
                    } else {
                        String::new()
                    };
                    let status_lbl = if is_doc_archived(&doc) {
                        "ARCHIVED"
                    } else {
                        doc.status.label()
                    };
                    let meta = format!(
                        "{}{}P  ·  {}{}",
                        author_part, doc.page_count, status_lbl, reply_part
                    );
                    let meta_x = badge.right() + 12;
                    let meta_clip = Rect::new(
                        meta_x,
                        y + 14,
                        right_content_limit.saturating_sub(meta_x),
                        34,
                    );
                    self.text.draw_text(
                        &mut self.canvas,
                        meta_x as i32,
                        (y + 22) as i32,
                        &meta,
                        if lay.compact { 15.5 } else { 18.0 },
                        95,
                        FontStyle::Mono,
                        Some(meta_clip),
                    );

                    // Bold document title (clamped cleanly left of dot bar & row triage buttons)
                    let title_sz = if lay.compact { 24.5 } else { 28.0 };
                    let title_max_w = right_content_limit.saturating_sub(text_x + 12) as f32;
                    let title_fit =
                        self.text
                            .fit_text(&doc.title, title_sz, FontStyle::SansBold, title_max_w);
                    self.text.draw_text(
                        &mut self.canvas,
                        text_x as i32,
                        (y + if lay.compact { 56 } else { 60 }) as i32,
                        &title_fit,
                        title_sz,
                        14,
                        FontStyle::SansBold,
                        Some(row),
                    );

                    // Clean architectural hairline rule
                    self.canvas
                        .draw_hline(pad, y + row_h - 2, lay.w - pad * 2, 2, 185);

                    self.buttons.push(UiButton {
                        rect: open_rect,
                        action: UiAction::OpenDoc(doc_idx),
                    });
                    y += row_h;
                }
            }
        }

        // 4. Bottom Pagination & Sync Strip
        self.canvas.fill_rect(
            Rect::new(0, lay.inbox_bottom_y, lay.w, lay.inbox_bottom_h),
            255,
        );
        self.canvas.draw_hline(0, lay.inbox_bottom_y, lay.w, 3, 18);

        let third = lay.w / 3;
        let max_p = (self.inbox_item_count().saturating_sub(1) / lay.inbox_rows_per_page) + 1;
        let sync_lbl = if self.profile.has_physical_nav_buttons {
            format!(
                "[ ■ ]  PAGE {:02}/{:02}  ·  SYNC",
                self.inbox_page + 1,
                max_p
            )
        } else {
            format!("PAGE {:02}/{:02}  ·  SYNC", self.inbox_page + 1, max_p)
        };
        let labels = [
            if self.profile.has_physical_nav_buttons {
                "[ ◄ ]  PREV"
            } else {
                "◄  PREV"
            },
            &sync_lbl,
            if self.profile.has_physical_nav_buttons {
                "NEXT  [ ► ]"
            } else {
                "NEXT  ►"
            },
        ];
        let bot_sz = if lay.compact { 17.0 } else { 19.0 };
        for (i, txt) in labels.iter().enumerate() {
            let x = i as u32 * third;
            if i > 0 {
                self.canvas
                    .draw_vline(x, lay.inbox_bottom_y + 12, lay.inbox_bottom_h - 24, 2, 185);
            }
            let tw = self.text.measure_width(txt, bot_sz, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (x as f32 + (third as f32 - tw) * 0.5).round() as i32,
                (lay.inbox_bottom_y + (lay.inbox_bottom_h - 20) / 2) as i32,
                txt,
                bot_sz,
                28,
                FontStyle::Mono,
                None,
            );
        }
        // Make the bottom 3 zones tappable too.
        self.buttons.push(UiButton {
            rect: Rect::new(0, lay.inbox_bottom_y, third, lay.inbox_bottom_h),
            action: UiAction::InboxPrev,
        });
        self.buttons.push(UiButton {
            rect: Rect::new(third, lay.inbox_bottom_y, third, lay.inbox_bottom_h),
            action: UiAction::SyncInbox,
        });
        self.buttons.push(UiButton {
            rect: Rect::new(
                third * 2,
                lay.inbox_bottom_y,
                lay.w - third * 2,
                lay.inbox_bottom_h,
            ),
            action: UiAction::InboxNext,
        });
    }

    /// Returns `(exp_r, page_pill, arc_r, c_rect, ask_r, undo_r, touch_toggle_r, zoom_r)`.
    fn reader_top_bar_rects(&self) -> (Rect, Rect, Rect, Rect, Rect, Rect, Option<Rect>, Rect) {
        let lay = self.layout;
        let top_h = lay.reader_top_h;
        let btn_h = if lay.compact { 38 } else { 40 };
        let btn_y = (top_h - btn_h) / 2;
        let gap = if lay.compact { 6 } else { 8 };
        let rm = if lay.compact { 8 } else { 12 };

        let exp_w = if lay.compact { 82 } else { 102 };
        let pg_w = if lay.compact { 84 } else { 98 };
        let pg_h = 36u32;
        let arc_w = if lay.compact { 92 } else { 110 };
        let c_w = if lay.compact { 68 } else { 86 };
        let ask_w = if lay.compact { 114 } else { 146 };
        let undo_w = if lay.compact { 92 } else { 106 };

        let exp_r = Rect::new(lay.w - rm - exp_w, btn_y, exp_w, btn_h);
        let page_pill = Rect::new(exp_r.x - gap - pg_w, (top_h - pg_h) / 2, pg_w, pg_h);
        let arc_r = Rect::new(page_pill.x - gap - arc_w, btn_y, arc_w, btn_h);
        let c_rect = Rect::new(arc_r.x - gap - c_w, btn_y, c_w, btn_h);
        let ask_r = Rect::new(c_rect.x - gap - ask_w, btn_y, ask_w, btn_h);
        let undo_r = Rect::new(ask_r.x - gap - undo_w, btn_y, undo_w, btn_h);

        let (touch_toggle_r, before_zoom_x) = if !self.profile.has_emr_stylus {
            let td_w = 78u32;
            let td_r = Rect::new(undo_r.x - gap - td_w, btn_y, td_w, btn_h);
            (Some(td_r), td_r.x)
        } else {
            (None, undo_r.x)
        };
        let zoom_w = if lay.compact { 88 } else { 102 };
        let zoom_r = Rect::new(before_zoom_x - gap - zoom_w, btn_y, zoom_w, btn_h);
        (
            exp_r,
            page_pill,
            arc_r,
            c_rect,
            ask_r,
            undo_r,
            touch_toggle_r,
            zoom_r,
        )
    }

    /// Returns `(page_text_x, c_pill, undo_pill, touch_toggle_r, zoom_pill)`.
    fn reader_collapsed_rects(&self) -> (u32, Rect, Rect, Option<Rect>, Rect) {
        let lay = self.layout;
        let btn_h = if lay.compact { 38 } else { 40 };
        let y = 10u32;
        let gap = if lay.compact { 8 } else { 10 };
        let p_x = lay.w - if lay.compact { 98 } else { 108 };
        let c_w = if lay.compact { 80 } else { 96 };
        let c_pill = Rect::new(p_x - gap - c_w - 2, y, c_w, btn_h);
        let undo_w = if lay.compact { 84 } else { 96 };
        let undo_pill = Rect::new(c_pill.x - gap - undo_w, y, undo_w, btn_h);
        let (touch_toggle_r, before_zoom_x) = if !self.profile.has_emr_stylus {
            let td_w = 78u32;
            let td_r = Rect::new(undo_pill.x - gap - td_w, y, td_w, btn_h);
            (Some(td_r), td_r.x)
        } else {
            (None, undo_pill.x)
        };
        let zoom_w = if lay.compact { 88 } else { 102 };
        let zoom_pill = Rect::new(before_zoom_x - gap - zoom_w, y, zoom_w, btn_h);
        (p_x, c_pill, undo_pill, touch_toggle_r, zoom_pill)
    }

    /// Reader with collapsible left vector icon rail & zero bottom bar.
    fn render_reader_swiss(&mut self, _battery: Option<u8>) {
        if self.nav_open() {
            self.render_nav();
            return;
        }
        let lay = self.layout;
        // 1. Background page blit: single-memcpy at 1.0x, and ALWAYS razor-sharp precomputed
        //    bilinear 16-level grayscale interpolation (~10ms) when zoomed.
        if let Screen::Reader(r) = &self.screen {
            let p = r.page_idx;
            if let Some(bg) = r.page_cache.get(&p) {
                if r.is_zoomed() {
                    self.canvas.blit_zoomed_region(
                        bg,
                        self.canvas.full_rect(),
                        r.zoom,
                        r.pan_x,
                        r.pan_y,
                        true,
                    );
                } else {
                    self.canvas.blit_gray(0, 0, lay.w, lay.h, bg);
                }
            } else {
                self.canvas.clear(255);
            }
        } else {
            return;
        }

        let (
            title,
            doc_idx_lbl,
            is_archived,
            page_idx,
            page_count,
            mode,
            stroke_size,
            rail_open,
            zoom,
            pan_x,
            pan_y,
            comment_view,
            strokes,
            stamps,
            replies,
            queued,
            pending_y,
            is_loading,
            sel_bounds,
            vp,
        ) = {
            let Screen::Reader(r) = &self.screen else {
                return;
            };
            let p = r.page_idx;
            let page_queued: Vec<QueuedMarginNote> = r
                .queued_notes
                .iter()
                .filter(|q| q.page == p)
                .cloned()
                .collect();
            let pending_y = r
                .pending_ask
                .as_ref()
                .filter(|pa| pa.page == p)
                .map(|pa| pa.anchor_y);
            let loading = pending_y.is_some() || !page_queued.is_empty();
            (
                r.manifest.summary.title.clone(),
                r.doc_index_label.clone(),
                is_doc_archived(&r.manifest.summary),
                p,
                r.manifest.pages.len().max(1),
                r.mode,
                r.stroke_size,
                r.rail_open,
                r.zoom,
                r.pan_x,
                r.pan_y,
                r.comment_view.clone(),
                r.strokes
                    .iter()
                    .filter(|s| s.page == p)
                    .cloned()
                    .collect::<Vec<_>>(),
                r.stamps
                    .iter()
                    .filter(|s| s.page == p)
                    .cloned()
                    .collect::<Vec<_>>(),
                r.replies
                    .iter()
                    .filter(|rep| rep.page == p)
                    .cloned()
                    .collect::<Vec<_>>(),
                page_queued,
                pending_y,
                loading,
                r.selection
                    .as_ref()
                    .filter(|s| s.page == p)
                    .map(|s| r.doc_rect_to_screen(s.bounds)),
                r.viewport(lay),
            )
        };

        // 2. Highlighters, pen/pencil strokes, and stamps anchored cleanly to document coordinates.
        for s in strokes.iter().filter(|s| s.tool == ToolKind::Highlighter) {
            replay_stroke_zoomed(&mut self.canvas, s, zoom, pan_x, pan_y, Some(vp));
        }
        for s in strokes
            .iter()
            .filter(|s| matches!(s.tool, ToolKind::Pen | ToolKind::Pencil))
        {
            replay_stroke_zoomed(&mut self.canvas, s, zoom, pan_x, pan_y, Some(vp));
        }
        for st in &stamps {
            self.draw_stamp(st);
        }

        // 2b. Floating Lasso Selection box + Action Bar
        if let Some(sb) = sel_bounds {
            let box_r = sb.expand(12, lay.w - 4, lay.h - 8);
            draw_dashed_rect(&mut self.canvas, box_r, 25);

            let bar_w = 356u32;
            let bar_h = 48u32;
            let bar_x = box_r
                .x
                .min(lay.w.saturating_sub(bar_w + 16))
                .max(if rail_open { lay.rail_w + 10 } else { 16 });
            let bar_y = if box_r.y > lay.reader_top_h + bar_h + 16 {
                box_r.y - bar_h - 10
            } else {
                (box_r.bottom() + 10).min(lay.h - bar_h - 12)
            };
            let bar_rect = Rect::new(bar_x, bar_y, bar_w, bar_h);
            self.canvas.fill_rect(bar_rect, 255);
            self.canvas.stroke_rect(bar_rect, 2, 18);

            self.draw_swiss_pill_opt(
                Rect::new(bar_x + 6, bar_y + 4, 114, 40),
                "ASK AI",
                true,
                UiAction::SelectionAskAi,
                true,
            );
            self.draw_swiss_pill_opt(
                Rect::new(bar_x + 128, bar_y + 4, 118, 40),
                "DELETE",
                false,
                UiAction::SelectionDelete,
                true,
            );
            self.draw_swiss_pill_opt(
                Rect::new(bar_x + 254, bar_y + 4, 96, 40),
                "DONE",
                false,
                UiAction::SelectionCancel,
                true,
            );
        }

        let comments_open = comment_view != CommentView::Closed;

        // 3. Chrome: either full Header + Left Vector Icon Rail, OR Pure-Paper Collapsed Dot.
        if rail_open {
            self.draw_reader_top_bar(
                &doc_idx_lbl,
                &title,
                is_archived,
                page_idx,
                page_count,
                zoom,
                replies.len(),
                is_loading,
                comments_open,
                true,
            );
            self.draw_reader_left_rail(mode, stroke_size, true);

            if let Some(msg) = &self.status_msg {
                let toast = Rect::new(
                    lay.rail_w + 16,
                    lay.reader_top_h + 8,
                    lay.w - lay.rail_w - 84,
                    38,
                );
                self.canvas.fill_rect(toast, 18);
                self.text.draw_text(
                    &mut self.canvas,
                    (toast.x + 14) as i32,
                    (toast.y + 9) as i32,
                    msg,
                    18.0,
                    255,
                    FontStyle::Mono,
                    Some(toast),
                );
            }
        } else {
            // Pure-Paper Collapsed Mode: circular toggle dot top-left + floating pills + page counter.
            let dot = Rect::new(8, 8, 46, 46);
            self.canvas.fill_circle(31, 31, 21, 255);
            draw_icon(&mut self.canvas, Icon::CollapseClosed, dot, 20);
            self.buttons.push(UiButton {
                rect: Rect::new(0, 0, 62, 62),
                action: UiAction::ToggleRail,
            });

            let (p_x, c_pill, undo_pill, touch_toggle_r, zoom_pill) = self.reader_collapsed_rects();

            if zoom > 1.02 {
                let z_lbl = format!("{zoom:.1}x x");
                self.draw_swiss_pill_opt(zoom_pill, &z_lbl, false, UiAction::ResetZoom, true);
            }

            if let Some(td_r) = touch_toggle_r {
                let draw_on = self.reader_draw_mode;
                self.draw_swiss_pill_opt(
                    td_r,
                    if draw_on { "DRAW" } else { "READ" },
                    draw_on,
                    UiAction::ToggleTouchDraw,
                    true,
                );
            }

            self.draw_swiss_pill_opt(undo_pill, "UNDO", false, UiAction::Undo, true);

            if is_loading || !replies.is_empty() || comments_open {
                let label = if is_loading {
                    "C ...".to_string()
                } else if comments_open {
                    "C x".to_string()
                } else {
                    format!("C {}", replies.len())
                };
                self.draw_swiss_pill_opt(
                    c_pill,
                    &label,
                    true,
                    if comments_open {
                        UiAction::CloseComments
                    } else {
                        UiAction::ToggleCommentsAll
                    },
                    true,
                );
            }

            let p_str = format!("{:02} / {:02}", page_idx + 1, page_count);
            self.text.draw_text(
                &mut self.canvas,
                p_x as i32,
                18,
                &p_str,
                if lay.compact { 16.5 } else { 18.0 },
                110,
                FontStyle::Mono,
                None,
            );
        }

        // 4. Right-gutter inline `C1`/`C2`/`C..` comment pins + optional decoupled Comments Overlay.
        let pin_buttons = draw_gutter_comment_pins(
            &mut self.canvas,
            &self.text,
            &strokes,
            &replies,
            &queued,
            pending_y,
            zoom,
            pan_y,
            if rail_open { lay.reader_top_h + 14 } else { 66 },
        );
        if !comments_open {
            for (pin, action) in pin_buttons {
                self.buttons.push(UiButton { rect: pin, action });
            }
            if let Screen::Reader(r) = &mut self.screen {
                r.comments_overlay_rect = None;
            }
        } else {
            let (overlay_rect, close_btn, all_btn) = draw_comments_overlay(
                &mut self.canvas,
                &self.text,
                lay,
                page_idx,
                &comment_view,
                &strokes,
                &replies,
                &queued,
                is_loading,
            );
            if let Screen::Reader(r) = &mut self.screen {
                r.comments_overlay_rect = Some(overlay_rect);
            }
            self.buttons.push(UiButton {
                rect: close_btn,
                action: UiAction::CloseComments,
            });
            if let Some(ab) = all_btn {
                self.buttons.push(UiButton {
                    rect: ab,
                    action: UiAction::ToggleCommentsAll,
                });
            }
        }
    }

    /// Zero-collision edge-only update for Ask AI & background reply arrival while writing:
    /// ONLY touches the top bar (`ASKING` / `C ...`) and the 66px right gutter (`C..` / `C1` pins),
    /// leaving all of the reading/writing canvas undisturbed so pen ink never stalls on EPDC collisions.
    fn render_ask_chrome_only(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        let lay = self.layout;
        let gutter = Rect::new(lay.w - 66, lay.reader_top_h, 66, lay.h - lay.reader_top_h);
        let (
            doc_idx_lbl,
            title,
            is_archived,
            page_idx,
            page_count,
            rail_open,
            zoom,
            pan_y,
            comments_open,
            strokes,
            replies,
            queued,
            pending_y,
            is_loading,
        ) = {
            let Screen::Reader(r) = &self.screen else {
                return Ok(());
            };
            let p = r.page_idx;
            if let Some(bg) = r.page_cache.get(&p) {
                self.canvas
                    .blit_zoomed_region(bg, gutter, r.zoom, r.pan_x, r.pan_y, true);
            } else {
                self.canvas.fill_rect(gutter, 255);
            }
            let page_queued: Vec<QueuedMarginNote> = r
                .queued_notes
                .iter()
                .filter(|q| q.page == p)
                .cloned()
                .collect();
            let pending_y = r
                .pending_ask
                .as_ref()
                .filter(|pa| pa.page == p)
                .map(|pa| pa.anchor_y);
            let loading = pending_y.is_some() || !page_queued.is_empty();
            (
                r.doc_index_label.clone(),
                r.manifest.summary.title.clone(),
                is_doc_archived(&r.manifest.summary),
                p,
                r.manifest.pages.len().max(1),
                r.rail_open,
                r.zoom,
                r.pan_y,
                r.comment_view != CommentView::Closed,
                r.strokes
                    .iter()
                    .filter(|s| s.page == p)
                    .cloned()
                    .collect::<Vec<_>>(),
                r.replies
                    .iter()
                    .filter(|rep| rep.page == p)
                    .cloned()
                    .collect::<Vec<_>>(),
                page_queued,
                pending_y,
                loading,
            )
        };

        // 1. Update ONLY the top bar (never overlaps writing area).
        if rail_open {
            self.draw_reader_top_bar(
                &doc_idx_lbl,
                &title,
                is_archived,
                page_idx,
                page_count,
                zoom,
                replies.len(),
                is_loading,
                comments_open,
                false,
            );
            self.canvas.take_dirty();
            backend.present(
                &self.canvas,
                Rect::new(0, 0, lay.w, lay.reader_top_h),
                RefreshMode::FastUi,
            )?;
        }

        // 2. Update ONLY the 66px right gutter with `C..` / `C1` pins + refresh their hitboxes.
        self.buttons
            .retain(|b| !matches!(b.action, UiAction::OpenComment(_)));
        let pin_buttons = draw_gutter_comment_pins(
            &mut self.canvas,
            &self.text,
            &strokes,
            &replies,
            &queued,
            pending_y,
            zoom,
            pan_y,
            if rail_open { lay.reader_top_h + 14 } else { 66 },
        );
        for (pin, action) in pin_buttons {
            self.buttons.push(UiButton { rect: pin, action });
        }
        self.canvas.take_dirty();
        backend.present(&self.canvas, gutter, RefreshMode::FastUi)?;
        Ok(())
    }

    /// Updates ONLY the live `[ 1.6x x ]` zoom indicator pill in the top strip during active two-finger
    /// pinching so you get instant tactile scale feedback with zero full-page flicker.
    fn render_zoom_hud_only(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        let (
            doc_idx_lbl,
            title,
            is_archived,
            page_idx,
            page_count,
            rail_open,
            zoom,
            reply_count,
            is_loading,
            comments_open,
        ) = {
            let Screen::Reader(r) = &self.screen else {
                return Ok(());
            };
            let p = r.page_idx;
            let r_cnt = r.replies.iter().filter(|rep| rep.page == p).count();
            let loading = r.pending_ask.as_ref().is_some_and(|pa| pa.page == p)
                || r.queued_notes.iter().any(|q| q.page == p);
            (
                r.doc_index_label.clone(),
                r.manifest.summary.title.clone(),
                is_doc_archived(&r.manifest.summary),
                p,
                r.manifest.pages.len().max(1),
                r.rail_open,
                r.zoom,
                r_cnt,
                loading,
                r.comment_view != CommentView::Closed,
            )
        };

        if rail_open {
            let (_, _, _, _, _, _, _, zoom_r) = self.reader_top_bar_rects();
            self.draw_reader_top_bar(
                &doc_idx_lbl,
                &title,
                is_archived,
                page_idx,
                page_count,
                zoom,
                reply_count,
                is_loading,
                comments_open,
                false,
            );
            self.canvas.take_dirty();
            backend.present(
                &self.canvas,
                zoom_r.expand(2, self.layout.w, self.layout.h),
                RefreshMode::FastInk,
            )?;
        } else if zoom > 1.02 {
            let (_, _, _, _, pill) = self.reader_collapsed_rects();
            let z_lbl = format!("{zoom:.1}x x");
            self.draw_swiss_pill_opt(pill, &z_lbl, false, UiAction::ResetZoom, false);
            self.canvas.take_dirty();
            backend.present(&self.canvas, pill, RefreshMode::FastInk)?;
        }
        Ok(())
    }

    fn render_reader_left_rail_only(&mut self) {
        match &self.screen {
            Screen::Reader(r) => {
                if r.rail_open {
                    self.draw_reader_left_rail(r.mode, r.stroke_size, false);
                }
            }
            Screen::Sketchpad(s) => {
                if s.rail_open {
                    self.draw_sketchpad_left_rail(s.surface.mode, false);
                }
            }
            Screen::App(_) | Screen::Inbox => {}
        }
    }

    /// Fixed extension app screen (`Screen::App`) with no dot grid or pan/zoom,
    /// reusing `InkSurface` stroke rasterization + top bar (`BACK`, `name`, `status`, `PEN`, `ERASER`, `UNDO`, `NEW`).
    fn render_app_swiss(&mut self) {
        let lay = self.layout;
        self.canvas.clear(255);
        let (name, status, mode) = {
            let Screen::App(a) = &self.screen else {
                return;
            };
            let vp = a.viewport(lay);
            a.surface
                .render_strokes(&mut self.canvas, 0.0, 0.0, 1.0, Some(vp));
            (a.name.clone(), a.status.clone(), a.surface.mode)
        };

        // Top header bar
        let btn_h = if lay.compact { 38 } else { 40 };
        let btn_y = (lay.reader_top_h - btn_h) / 2;
        let gap = if lay.compact { 6 } else { 8 };
        self.canvas
            .fill_rect(Rect::new(0, 0, lay.w, lay.reader_top_h), 255);
        self.canvas
            .draw_hline(0, lay.reader_top_h - 2, lay.w, 2, 18);

        let back_w = if lay.compact { 98 } else { 112 };
        self.draw_swiss_icon_label_btn_opt(
            Rect::new(12, btn_y, back_w, btn_h),
            Icon::Back,
            "BACK",
            false,
            UiAction::CloseApp,
            true,
        );
        let div0_x = 12 + back_w + 12;
        self.canvas.draw_vline(div0_x, btn_y, btn_h, 2, 185);
        let name_x = div0_x + 14;

        let new_w = if lay.compact { 80 } else { 92 };
        let undo_w = if lay.compact { 94 } else { 108 };
        let eraser_w = if lay.compact { 116 } else { 134 };
        let pen_w = if lay.compact { 88 } else { 100 };

        let new_r = Rect::new(lay.w - 12 - new_w, btn_y, new_w, btn_h);
        let undo_r = Rect::new(new_r.x - gap - undo_w, btn_y, undo_w, btn_h);
        let eraser_r = Rect::new(undo_r.x - gap - eraser_w, btn_y, eraser_w, btn_h);
        let pen_r = Rect::new(eraser_r.x - gap - pen_w, btn_y, pen_w, btn_h);
        let status_limit = pen_r.x.saturating_sub(12);

        let status_trimmed = status.trim();
        let avail = status_limit.saturating_sub(name_x) as f32;
        let max_name_w = if status_trimmed.is_empty() {
            avail
        } else {
            avail.min(if lay.compact { 180.0 } else { 280.0 })
        };
        let name_sz = if lay.compact { 18.0 } else { 20.0 };
        let name_fit = self.text.fit_text(
            &name.to_ascii_uppercase(),
            name_sz,
            FontStyle::Mono,
            max_name_w,
        );
        self.text.draw_text(
            &mut self.canvas,
            name_x as i32,
            (lay.reader_top_h - 20) as i32 / 2,
            &name_fit,
            name_sz,
            18,
            FontStyle::Mono,
            None,
        );

        if !status_trimmed.is_empty() && status_limit > name_x + 80 {
            let name_w = self
                .text
                .measure_width(&name_fit, name_sz, FontStyle::Mono)
                .ceil() as u32;
            let div_x = (name_x + name_w + 14).min(status_limit.saturating_sub(80));
            self.canvas
                .draw_vline(div_x, 14, lay.reader_top_h - 28, 1, 185);
            let status_x = div_x + 12;
            let status_max_w = status_limit.saturating_sub(status_x) as f32;
            let status_sz = if lay.compact { 16.5 } else { 19.0 };
            let status_fit =
                self.text
                    .fit_text(status_trimmed, status_sz, FontStyle::Sans, status_max_w);
            self.text.draw_text(
                &mut self.canvas,
                status_x as i32,
                (lay.reader_top_h - 20) as i32 / 2,
                &status_fit,
                status_sz,
                35,
                FontStyle::Sans,
                Some(Rect::new(
                    status_x,
                    6,
                    status_limit.saturating_sub(status_x),
                    lay.reader_top_h - 12,
                )),
            );
        }

        self.draw_swiss_icon_label_btn_opt(
            pen_r,
            Icon::Pen,
            "PEN",
            mode == ActiveMode::Tool(ToolKind::Pen),
            UiAction::SelectTool(ToolKind::Pen),
            true,
        );
        self.draw_swiss_icon_label_btn_opt(
            eraser_r,
            Icon::Eraser,
            "ERASER",
            mode == ActiveMode::Tool(ToolKind::Eraser),
            UiAction::SelectTool(ToolKind::Eraser),
            true,
        );
        self.draw_swiss_icon_label_btn_opt(undo_r, Icon::Undo, "UNDO", false, UiAction::Undo, true);
        self.draw_swiss_pill_opt(new_r, "NEW", false, UiAction::ResetExtensionApp, true);
    }

    /// Unlimited 2D Dot-Grid AI Sketchpad renderer (supports both direct AI canvas drawing AND collapsible overlay replies).
    fn render_sketchpad_swiss(&mut self, _battery: Option<u8>) {
        let lay = self.layout;
        let (
            title,
            is_archived,
            mode,
            rail_open,
            cam_x,
            cam_y,
            zoom,
            is_loading,
            comment_view,
            strokes,
            replies,
            vp,
        ) = {
            let Screen::Sketchpad(s) = &self.screen else {
                return;
            };
            (
                s.title.clone(),
                s.archived,
                s.surface.mode,
                s.rail_open,
                s.cam_x,
                s.cam_y,
                s.zoom,
                s.is_ai_working(),
                s.comment_view.clone(),
                s.surface.strokes.clone(),
                s.replies.clone(),
                s.viewport(lay),
            )
        };
        let comments_open = comment_view != CommentView::Closed;

        draw_infinite_dot_grid(
            &mut self.canvas,
            Rect::new(0, 0, lay.w, lay.h),
            cam_x,
            cam_y,
            zoom,
        );

        if let Screen::Sketchpad(s) = &self.screen {
            s.surface
                .render_strokes(&mut self.canvas, cam_x, cam_y, zoom, Some(vp));
        }

        if rail_open {
            self.draw_sketchpad_top_bar(
                &title,
                is_archived,
                cam_x,
                cam_y,
                zoom,
                replies.len(),
                comments_open,
                is_loading,
                true,
            );
            self.draw_sketchpad_left_rail(mode, true);

            if let Some(msg) = &self.status_msg {
                let toast = Rect::new(
                    lay.rail_w + 16,
                    lay.reader_top_h + 8,
                    lay.w - lay.rail_w - 36,
                    38,
                );
                self.canvas.fill_rect(toast, 18);
                self.text.draw_text(
                    &mut self.canvas,
                    (toast.x + 14) as i32,
                    (toast.y + 9) as i32,
                    msg,
                    18.0,
                    255,
                    FontStyle::Mono,
                    Some(toast),
                );
            }
        } else {
            let dot = Rect::new(8, 8, 46, 46);
            self.canvas.fill_circle(31, 31, 21, 255);
            draw_icon(&mut self.canvas, Icon::CollapseClosed, dot, 20);
            self.buttons.push(UiButton {
                rect: Rect::new(0, 0, 62, 62),
                action: UiAction::ToggleRail,
            });
            let gap = if lay.compact { 8 } else { 12 };
            let btn_h = if lay.compact { 40 } else { 42 };
            let close_w = if lay.compact { 114 } else { 136 };
            let ask_w = if lay.compact { 122 } else { 156 };
            let undo_w = if lay.compact { 92 } else { 108 };

            let close_r = Rect::new(lay.w - 14 - close_w, 10, close_w, btn_h);
            let ask_r = Rect::new(close_r.x - gap - ask_w, 10, ask_w, btn_h);
            let undo_r = Rect::new(ask_r.x - gap - undo_w, 10, undo_w, btn_h);

            self.draw_swiss_icon_label_btn_opt(
                close_r,
                Icon::CloseX,
                "CLOSE",
                false,
                UiAction::CloseSketchpad,
                true,
            );
            self.draw_swiss_icon_label_btn_opt(
                ask_r,
                Icon::SparkAi,
                if is_loading { "ASKING" } else { "ASK AI" },
                is_loading,
                UiAction::AskNow,
                true,
            );
            self.draw_swiss_icon_label_btn_opt(
                undo_r,
                Icon::Undo,
                "UNDO",
                false,
                UiAction::Undo,
                true,
            );

            let mut left_x = undo_r.x;
            if !self.profile.has_emr_stylus {
                let td_w = 78u32;
                let td_r = Rect::new(left_x - gap - td_w, 10, td_w, btn_h);
                let draw_on = self.sketch_draw_mode;
                self.draw_swiss_pill_opt(
                    td_r,
                    if draw_on { "DRAW" } else { "READ" },
                    draw_on,
                    UiAction::ToggleTouchDraw,
                    true,
                );
                left_x = td_r.x;
            }
            if !replies.is_empty() || comments_open {
                let c_w = if lay.compact { 78 } else { 96 };
                let c_lbl = if comments_open {
                    "C x".to_string()
                } else {
                    format!("C {}", replies.len())
                };
                self.draw_swiss_pill_opt(
                    Rect::new(left_x - gap - c_w, 10, c_w, btn_h),
                    &c_lbl,
                    comments_open,
                    if comments_open {
                        UiAction::CloseComments
                    } else {
                        UiAction::ToggleCommentsAll
                    },
                    true,
                );
            }
        }

        // Render right-gutter `C1`/`C2` pins + collapsible Comments overlay when AI sent an overlay reply.
        if !replies.is_empty() || comments_open {
            let pin_buttons = draw_gutter_comment_pins(
                &mut self.canvas,
                &self.text,
                &strokes,
                &replies,
                &[],
                None,
                zoom,
                cam_y,
                if rail_open { lay.reader_top_h + 14 } else { 66 },
            );
            if !comments_open {
                for (pin, action) in pin_buttons {
                    self.buttons.push(UiButton { rect: pin, action });
                }
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.comments_overlay_rect = None;
                }
            } else {
                let (overlay_rect, close_btn, all_btn) = draw_comments_overlay(
                    &mut self.canvas,
                    &self.text,
                    lay,
                    0,
                    &comment_view,
                    &strokes,
                    &replies,
                    &[],
                    is_loading,
                );
                if let Screen::Sketchpad(s) = &mut self.screen {
                    s.comments_overlay_rect = Some(overlay_rect);
                }
                self.buttons.push(UiButton {
                    rect: close_btn,
                    action: UiAction::CloseComments,
                });
                if let Some(ab) = all_btn {
                    self.buttons.push(UiButton {
                        rect: ab,
                        action: UiAction::ToggleCommentsAll,
                    });
                }
            }
        }
    }

    fn render_sketch_top_bar_only(&mut self, backend: &mut dyn PlatformBackend) -> Result<()> {
        let lay = self.layout;
        let (
            title,
            is_archived,
            rail_open,
            cam_x,
            cam_y,
            zoom,
            reply_count,
            comments_open,
            is_loading,
        ) = {
            let Screen::Sketchpad(s) = &self.screen else {
                return Ok(());
            };
            (
                s.title.clone(),
                s.archived,
                s.rail_open,
                s.cam_x,
                s.cam_y,
                s.zoom,
                s.replies.len(),
                s.comment_view != CommentView::Closed,
                s.is_ai_working(),
            )
        };
        if rail_open {
            self.draw_sketchpad_top_bar(
                &title,
                is_archived,
                cam_x,
                cam_y,
                zoom,
                reply_count,
                comments_open,
                is_loading,
                false,
            );
            self.canvas.take_dirty();
            backend.present(
                &self.canvas,
                Rect::new(0, 0, lay.w, lay.reader_top_h),
                RefreshMode::FastUi,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_sketchpad_top_bar(
        &mut self,
        title: &str,
        is_archived: bool,
        cam_x: f32,
        cam_y: f32,
        zoom: f32,
        reply_count: usize,
        comments_open: bool,
        is_loading: bool,
        register: bool,
    ) {
        let lay = self.layout;
        let top_h = lay.reader_top_h;
        let btn_h = if lay.compact { 38 } else { 40 };
        let btn_y = (top_h - btn_h) / 2;
        let gap = if lay.compact { 6 } else { 8 };
        let rm = if lay.compact { 8 } else { 12 };

        self.canvas.fill_rect(Rect::new(0, 0, lay.w, top_h), 255);
        self.canvas.draw_hline(0, top_h - 2, lay.w, 2, 18);

        let toggle_r = Rect::new((lay.rail_w - 48) / 2, (top_h - 48) / 2, 48, 48);
        draw_icon(&mut self.canvas, Icon::CollapseOpen, toggle_r, 18);
        self.canvas.draw_vline(lay.rail_w, 0, top_h, 2, 18);
        if register {
            self.buttons.push(UiButton {
                rect: Rect::new(0, 0, lay.rail_w, top_h),
                action: UiAction::ToggleRail,
            });
        }

        let close_w = if lay.compact { 104 } else { 130 };
        let arc_w = if lay.compact { 90 } else { 110 };
        let save_w = if lay.compact { 72 } else { 88 };
        let clr_w = if lay.compact { 76 } else { 96 };
        let ask_w = if lay.compact { 114 } else { 146 };
        let undo_w = if lay.compact { 92 } else { 106 };
        let cam_w = if lay.compact { 112 } else { 138 };
        let c_w = if lay.compact { 68 } else { 86 };

        let close_r = Rect::new(lay.w - rm - close_w, btn_y, close_w, btn_h);
        let arc_r = Rect::new(close_r.x - gap - arc_w, btn_y, arc_w, btn_h);
        let save_r = Rect::new(arc_r.x - gap - save_w, btn_y, save_w, btn_h);
        let clr_r = Rect::new(save_r.x - gap - clr_w, btn_y, clr_w, btn_h);
        let ask_r = Rect::new(clr_r.x - gap - ask_w, btn_y, ask_w, btn_h);
        let undo_r = Rect::new(ask_r.x - gap - undo_w, btn_y, undo_w, btn_h);

        let before_cam_x = if !self.profile.has_emr_stylus {
            let td_w = 76u32;
            let td_r = Rect::new(undo_r.x - gap - td_w, btn_y, td_w, btn_h);
            let draw_on = self.sketch_draw_mode;
            self.draw_swiss_pill_opt(
                td_r,
                if draw_on { "DRAW" } else { "READ" },
                draw_on,
                UiAction::ToggleTouchDraw,
                register,
            );
            td_r.x
        } else {
            undo_r.x
        };
        let cam_r = Rect::new(before_cam_x - gap - cam_w, btn_y, cam_w, btn_h);
        let c_r = Rect::new(cam_r.x - gap - c_w, btn_y, c_w, btn_h);

        let show_c = reply_count > 0 || comments_open;
        let title_x = lay.rail_w + if lay.compact { 12 } else { 16 };
        let title_limit = if show_c { c_r.x } else { cam_r.x };
        let max_title_w = title_limit.saturating_sub(title_x + 12) as f32;
        let title_sz = if lay.compact { 17.5 } else { 20.0 };
        let fit = self.text.fit_text(
            &title.to_ascii_uppercase(),
            title_sz,
            FontStyle::Mono,
            max_title_w,
        );
        self.text.draw_text(
            &mut self.canvas,
            title_x as i32,
            (top_h - 20) as i32 / 2,
            &fit,
            title_sz,
            20,
            FontStyle::Mono,
            None,
        );

        // Optional [C N] overlay replies toggle (shown whenever AI sent an overlay reply)
        if show_c {
            let c_lbl = if comments_open {
                "C x".to_string()
            } else {
                format!("C {reply_count}")
            };
            self.draw_swiss_pill_opt(
                c_r,
                &c_lbl,
                comments_open,
                if comments_open {
                    UiAction::CloseComments
                } else {
                    UiAction::ToggleCommentsAll
                },
                register,
            );
        }

        // Camera coordinate & zoom pill (tap to reset back to `(0, 0) · 1.0x`)
        let cam_lbl = format!(
            "{},{}:{:.1}x",
            (cam_x / 100.0).round() as i32,
            (cam_y / 100.0).round() as i32,
            zoom
        );
        self.draw_swiss_pill_opt(
            cam_r,
            &cam_lbl,
            false,
            UiAction::SketchResetCamera,
            register,
        );

        self.draw_swiss_icon_label_btn_opt(
            undo_r,
            Icon::Undo,
            "UNDO",
            false,
            UiAction::Undo,
            register,
        );
        self.draw_swiss_icon_label_btn_opt(
            ask_r,
            Icon::SparkAi,
            if is_loading { "ASKING" } else { "ASK AI" },
            is_loading,
            UiAction::AskNow,
            register,
        );
        self.draw_swiss_pill_opt(clr_r, "CLEAR", false, UiAction::ClearSketchpad, register);
        self.draw_swiss_pill_opt(save_r, "SAVE", false, UiAction::SaveSketchpad, register);
        self.draw_swiss_pill_opt(
            arc_r,
            if is_archived { "RESTORE" } else { "ARCHIVE" },
            false,
            UiAction::ToggleArchiveCurrent,
            register,
        );
        self.draw_swiss_icon_label_btn_opt(
            close_r,
            Icon::CloseX,
            "CLOSE",
            false,
            UiAction::CloseSketchpad,
            register,
        );
    }

    fn draw_sketchpad_left_rail(&mut self, mode: ActiveMode, register: bool) {
        let lay = self.layout;
        let top_h = lay.reader_top_h;
        let rail_w = lay.rail_w;
        let rail = Rect::new(0, top_h, rail_w, lay.h - top_h);
        self.canvas.fill_rect(rail, 244);
        self.canvas.draw_vline(rail_w, top_h, lay.h - top_h, 2, 18);

        let tile_w = if lay.compact { 44u32 } else { 48u32 };
        let tile_h = if lay.compact { 48u32 } else { 56u32 };
        let step = if lay.compact { 58u32 } else { 70u32 };
        let tile_x = (rail_w - tile_w) / 2;
        let mut y = top_h + if lay.compact { 14 } else { 18 };

        // 1. Back / Close Sketchpad
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Back,
            false,
            UiAction::CloseSketchpad,
            register,
        );
        y += step + 4;
        self.canvas.draw_hline(10, y - 8, rail_w - 20, 2, 175);
        y += 8;

        // 2. Touch Read/Hand toggle when no EMR stylus is present
        let draw_active = self.profile.has_emr_stylus || self.sketch_draw_mode;
        if !self.profile.has_emr_stylus {
            self.draw_rail_icon(
                Rect::new(tile_x, y, tile_w, tile_h),
                Icon::Hand,
                !self.sketch_draw_mode,
                UiAction::ToggleTouchDraw,
                register,
            );
            y += step;
        }

        // 3. The 4 essential pen controls: Pencil, Pen, Highlighter, Eraser
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Pencil,
            draw_active && mode == ActiveMode::Tool(ToolKind::Pencil),
            UiAction::SelectTool(ToolKind::Pencil),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Pen,
            draw_active && mode == ActiveMode::Tool(ToolKind::Pen),
            UiAction::SelectTool(ToolKind::Pen),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Highlighter,
            draw_active && mode == ActiveMode::Tool(ToolKind::Highlighter),
            UiAction::SelectTool(ToolKind::Highlighter),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Eraser,
            draw_active && mode == ActiveMode::Tool(ToolKind::Eraser),
            UiAction::SelectTool(ToolKind::Eraser),
            register,
        );

        // 4. Optional frontlight toggle & bottom-anchored Compass Pan buttons (^, v, <, >)
        let pan_step = if lay.compact { 60u32 } else { 68u32 };
        let bottom_base = lay.h - if lay.compact { 72 } else { 80 };
        if self.profile.has_frontlight {
            self.draw_rail_icon(
                Rect::new(tile_x, bottom_base - pan_step * 4, tile_w, tile_h),
                Icon::Sun,
                self.frontlight_pct.unwrap_or(0) > 0,
                UiAction::CycleFrontlight,
                register,
            );
        }
        self.draw_rail_icon(
            Rect::new(tile_x, bottom_base - pan_step * 3, tile_w, tile_h),
            Icon::ChevronUp,
            false,
            UiAction::SketchPan(0, -1),
            register,
        );
        self.draw_rail_icon(
            Rect::new(tile_x, bottom_base - pan_step * 2, tile_w, tile_h),
            Icon::ChevronDown,
            false,
            UiAction::SketchPan(0, 1),
            register,
        );
        self.draw_rail_icon(
            Rect::new(tile_x, bottom_base - pan_step, tile_w, tile_h),
            Icon::ChevronLeft,
            false,
            UiAction::SketchPan(-1, 0),
            register,
        );
        self.draw_rail_icon(
            Rect::new(tile_x, bottom_base, tile_w, tile_h),
            Icon::ChevronRight,
            false,
            UiAction::SketchPan(1, 0),
            register,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_reader_top_bar(
        &mut self,
        doc_idx_lbl: &str,
        title: &str,
        is_archived: bool,
        page_idx: usize,
        page_count: usize,
        zoom: f32,
        reply_count: usize,
        is_loading: bool,
        comments_open: bool,
        register: bool,
    ) {
        let lay = self.layout;
        let top_h = lay.reader_top_h;
        self.canvas.fill_rect(Rect::new(0, 0, lay.w, top_h), 255);
        self.canvas.draw_hline(0, top_h - 2, lay.w, 2, 18);

        // Top-left collapse toggle circle (aligned directly over the left rail)
        let toggle_r = Rect::new((lay.rail_w - 48) / 2, (top_h - 48) / 2, 48, 48);
        draw_icon(&mut self.canvas, Icon::CollapseOpen, toggle_r, 18);
        self.canvas.draw_vline(lay.rail_w, 0, top_h, 2, 18);
        if register {
            self.buttons.push(UiButton {
                rect: Rect::new(0, 0, lay.rail_w, top_h),
                action: UiAction::ToggleRail,
            });
        }

        let (exp_r, page_pill, arc_r, c_rect, ask_r, undo_r, touch_toggle_r, zoom_r) =
            self.reader_top_bar_rects();

        // Document index & title in mono
        let zoomed = zoom > 1.02;
        let title_x = lay.rail_w + if lay.compact { 12 } else { 16 };
        let title_limit = if zoomed {
            zoom_r.x
        } else {
            touch_toggle_r.map_or(undo_r.x, |r| r.x)
        };
        let max_title_w = title_limit.saturating_sub(title_x + 12) as f32;
        let title_sz = if lay.compact { 17.5 } else { 20.0 };
        let header_title = format!("{doc_idx_lbl} / {}", title.to_ascii_uppercase());
        let fit = self
            .text
            .fit_text(&header_title, title_sz, FontStyle::Mono, max_title_w);
        self.text.draw_text(
            &mut self.canvas,
            title_x as i32,
            (top_h - 20) as i32 / 2,
            &fit,
            title_sz,
            20,
            FontStyle::Mono,
            None,
        );

        // One-tap zoom indicator & reset pill (`[ 1.5x x ]`) when pinched in
        if zoomed {
            let z_lbl = format!("{zoom:.1}x x");
            self.draw_swiss_pill_opt(zoom_r, &z_lbl, false, UiAction::ResetZoom, register);
        }

        // Non-EMR touch interaction mode toggle (`[READ]` / `[DRAW]`)
        if let Some(td_r) = touch_toggle_r {
            let draw_on = self.reader_draw_mode;
            self.draw_swiss_pill_opt(
                td_r,
                if draw_on { "DRAW" } else { "READ" },
                draw_on,
                UiAction::ToggleTouchDraw,
                register,
            );
        }

        // Compact [↶ UNDO] button
        self.draw_swiss_icon_label_btn_opt(
            undo_r,
            Icon::Undo,
            "UNDO",
            false,
            UiAction::Undo,
            register,
        );

        // Pull-based [ASK AI] button
        self.draw_swiss_icon_label_btn_opt(
            ask_r,
            Icon::SparkAi,
            if is_loading { "ASKING" } else { "ASK AI" },
            is_loading,
            UiAction::AskNow,
            register,
        );

        // Collapsible `C` Comment Badge
        let c_label = if is_loading {
            "C ...".to_string()
        } else if comments_open {
            "C x".to_string()
        } else if reply_count > 0 {
            format!("C {reply_count}")
        } else {
            "C".to_string()
        };
        let c_active = is_loading || comments_open || reply_count > 0;
        self.draw_swiss_pill_opt(
            c_rect,
            &c_label,
            c_active,
            if comments_open {
                UiAction::CloseComments
            } else {
                UiAction::ToggleCommentsAll
            },
            register,
        );

        // [ARCHIVE] / [RESTORE] non-destructive triage button
        self.draw_swiss_pill_opt(
            arc_r,
            if is_archived { "RESTORE" } else { "ARCHIVE" },
            false,
            UiAction::ToggleArchiveCurrent,
            register,
        );

        // Right cluster: Page pill [01 / 23] + EXPORT icon
        self.canvas.fill_rect(page_pill, 18);
        let p_txt = format!("{:02} / {:02}", page_idx + 1, page_count);
        let p_sz = if lay.compact { 15.5 } else { 17.5 };
        let pw = self.text.measure_width(&p_txt, p_sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            (page_pill.x as f32 + (page_pill.w as f32 - pw) * 0.5).round() as i32,
            (page_pill.y + (page_pill.h - 18) / 2) as i32,
            &p_txt,
            p_sz,
            255,
            FontStyle::Mono,
            Some(page_pill),
        );
        if register {
            // Tapping the page counter opens GO TO PAGE.
            self.buttons.push(UiButton {
                rect: page_pill,
                action: UiAction::OpenNav(NavTab::GoTo),
            });
        }

        self.draw_swiss_icon_label_btn_opt(
            exp_r,
            Icon::Export,
            "EXP",
            false,
            UiAction::ExportNotes,
            register,
        );
    }

    /// Slim Left Vector Icon Rail:
    /// Focused on Back, (Read toggle on touch devices), the 4 core pen tools, Contents, Search,
    /// optional frontlight button, and Prev/Next page.
    fn draw_reader_left_rail(&mut self, mode: ActiveMode, _size: StrokeSize, register: bool) {
        let lay = self.layout;
        let top_h = lay.reader_top_h;
        let rail_w = lay.rail_w;
        let rail = Rect::new(0, top_h, rail_w, lay.h - top_h);
        self.canvas.fill_rect(rail, 244);
        self.canvas.draw_vline(rail_w, top_h, lay.h - top_h, 2, 18);

        let tile_w = if lay.compact { 44u32 } else { 48u32 };
        let tile_h = if lay.compact { 48u32 } else { 56u32 };
        let step = if lay.compact { 58u32 } else { 70u32 };
        let tile_x = (rail_w - tile_w) / 2;
        let mut y = top_h + if lay.compact { 14 } else { 18 };

        // 1. Back to Inbox
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Back,
            false,
            UiAction::BackToInbox,
            register,
        );
        y += step + 4;
        self.canvas.draw_hline(10, y - 8, rail_w - 20, 2, 175);
        y += 8;

        // 2. Touch Read/Hand toggle when no EMR stylus is present
        let draw_active = self.profile.has_emr_stylus || self.reader_draw_mode;
        if !self.profile.has_emr_stylus {
            self.draw_rail_icon(
                Rect::new(tile_x, y, tile_w, tile_h),
                Icon::Hand,
                !self.reader_draw_mode,
                UiAction::ToggleTouchDraw,
                register,
            );
            y += step;
        }

        // 3. The 4 essential pen controls: Pencil, Pen, Highlighter, Eraser
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Pencil,
            draw_active && mode == ActiveMode::Tool(ToolKind::Pencil),
            UiAction::SelectTool(ToolKind::Pencil),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Pen,
            draw_active && mode == ActiveMode::Tool(ToolKind::Pen),
            UiAction::SelectTool(ToolKind::Pen),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Highlighter,
            draw_active && mode == ActiveMode::Tool(ToolKind::Highlighter),
            UiAction::SelectTool(ToolKind::Highlighter),
            register,
        );
        y += step;

        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Eraser,
            draw_active && mode == ActiveMode::Tool(ToolKind::Eraser),
            UiAction::SelectTool(ToolKind::Eraser),
            register,
        );
        y += step + 4;
        self.canvas.draw_hline(10, y - 8, rail_w - 20, 2, 175);
        y += 8;

        // 4. Contents & search (go to page sits on the page counter)
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Contents,
            false,
            UiAction::OpenNav(NavTab::Contents),
            register,
        );
        y += step;
        self.draw_rail_icon(
            Rect::new(tile_x, y, tile_w, tile_h),
            Icon::Search,
            false,
            UiAction::OpenNav(NavTab::Search),
            register,
        );

        // 5. Optional frontlight toggle & bottom-anchored page navigation chevrons
        let bot_step = if lay.compact { 60u32 } else { 68u32 };
        let bot_y = lay.h - if lay.compact { 72 } else { 80 };
        if self.profile.has_frontlight {
            self.draw_rail_icon(
                Rect::new(tile_x, bot_y - bot_step * 2, tile_w, tile_h),
                Icon::Sun,
                self.frontlight_pct.unwrap_or(0) > 0,
                UiAction::CycleFrontlight,
                register,
            );
        }
        self.draw_rail_icon(
            Rect::new(tile_x, bot_y - bot_step, tile_w, tile_h),
            Icon::ChevronLeft,
            false,
            UiAction::PagePrev,
            register,
        );
        self.draw_rail_icon(
            Rect::new(tile_x, bot_y, tile_w, tile_h),
            Icon::ChevronRight,
            false,
            UiAction::PageNext,
            register,
        );
    }

    fn draw_rail_icon(
        &mut self,
        rect: Rect,
        icon: Icon,
        active: bool,
        action: UiAction,
        register: bool,
    ) {
        let (bg, fg) = if active { (18, 255) } else { (255, 20) };
        self.canvas.fill_rect(rect, bg);
        self.canvas
            .stroke_rect(rect, 2, if active { 18 } else { 155 });
        draw_icon(&mut self.canvas, icon, rect, fg);
        if register {
            self.buttons.push(UiButton { rect, action });
        }
    }

    fn draw_swiss_pill_opt(
        &mut self,
        rect: Rect,
        label: &str,
        active: bool,
        action: UiAction,
        register: bool,
    ) {
        let (bg, fg) = if active { (18, 255) } else { (255, 18) };
        self.canvas.fill_rect(rect, bg);
        self.canvas.stroke_rect(rect, 2, 18);
        let mut sz = 18.0;
        let max_tw = rect.w.saturating_sub(10) as f32;
        if self.text.measure_width(label, sz, FontStyle::Mono) > max_tw {
            sz = 15.5;
            if self.text.measure_width(label, sz, FontStyle::Mono) > max_tw {
                sz = 14.0;
            }
        }
        let tw = self.text.measure_width(label, sz, FontStyle::Mono);
        self.text.draw_text(
            &mut self.canvas,
            (rect.x as f32 + (rect.w as f32 - tw) * 0.5).round() as i32,
            (rect.y as f32 + (rect.h as f32 - sz) * 0.5 - 1.0).round() as i32,
            label,
            sz,
            fg,
            FontStyle::Mono,
            Some(rect),
        );
        if register {
            self.buttons.push(UiButton { rect, action });
        }
    }

    fn draw_swiss_icon_label_btn(
        &mut self,
        rect: Rect,
        icon: Icon,
        label: &str,
        active: bool,
        action: UiAction,
    ) {
        self.draw_swiss_icon_label_btn_opt(rect, icon, label, active, action, true);
    }

    fn draw_swiss_icon_label_btn_opt(
        &mut self,
        rect: Rect,
        icon: Icon,
        label: &str,
        active: bool,
        action: UiAction,
        register: bool,
    ) {
        let (bg, fg) = if active { (18, 255) } else { (255, 18) };
        self.canvas.fill_rect(rect, bg);
        self.canvas.stroke_rect(rect, 2, 18);
        let icon_pad = if rect.w < 120 { 5 } else { 8 };
        let icon_dim = rect.h.saturating_sub(if rect.w < 120 { 10 } else { 8 });
        draw_icon(
            &mut self.canvas,
            icon,
            Rect::new(
                rect.x + icon_pad,
                rect.y + (rect.h - icon_dim) / 2,
                icon_dim,
                icon_dim,
            ),
            fg,
        );
        let text_x = rect.x + icon_pad + icon_dim + 4;
        let max_tw = rect.right().saturating_sub(text_x + 4) as f32;
        let mut sz = 18.0;
        if self.text.measure_width(label, sz, FontStyle::Mono) > max_tw {
            sz = 15.5;
            if self.text.measure_width(label, sz, FontStyle::Mono) > max_tw {
                sz = 14.0;
            }
        }
        self.text.draw_text(
            &mut self.canvas,
            text_x as i32,
            (rect.y as f32 + (rect.h as f32 - sz) * 0.5 - 1.0).round() as i32,
            label,
            sz,
            fg,
            FontStyle::Mono,
            Some(rect),
        );
        if register {
            self.buttons.push(UiButton { rect, action });
        }
    }

    fn draw_stamp(&mut self, st: &Stamp) {
        let cx = st.x as i32;
        let cy = st.y as i32;
        self.canvas.fill_circle(cx, cy, 24, 255);
        self.canvas.stroke_circle(cx, cy, 24, 4, 15);
        let lbl = st.kind.short_label();
        let size = 21.0;
        let tw = self.text.measure_width(lbl, size, FontStyle::SansBold);
        self.text.draw_text(
            &mut self.canvas,
            (cx as f32 - tw * 0.5).round() as i32,
            (cy as f32 - size * 0.55).round() as i32,
            lbl,
            size,
            15,
            FontStyle::SansBold,
            None,
        );
    }
}

/// Draws a compact, auto-sized floating AI Comments Overlay.
/// - When `view == CommentView::Single(id)`: shows ONLY that single comment (`Q:` + `A:`), anchored
///   vertically near its right-gutter `C` pin, with an `[ALL]` button if >1 comments exist.
/// - When `view == CommentView::All`: shows all comments on this page cleanly stacked.
///
/// Returns `(actual_overlay_rect, close_btn_rect, optional_all_btn_rect)`.
#[allow(clippy::too_many_arguments)]
fn draw_comments_overlay(
    canvas: &mut Canvas,
    text: &TextRenderer,
    lay: UiLayout,
    page_idx: usize,
    view: &CommentView,
    page_strokes: &[Stroke],
    replies: &[InlineReply],
    queued: &[QueuedMarginNote],
    is_loading: bool,
) -> (Rect, Rect, Option<Rect>) {
    let max_r = lay.comments_overlay_rect;
    let header_h = 64u32;
    let card_x = max_r.x + 18;
    let card_w = max_r.w.saturating_sub(36);
    let inner_w = card_w.saturating_sub(32) as f32;

    // Filter to either the single selected comment or all comments on this page.
    let visible_replies: Vec<(usize, &InlineReply)> = match view {
        CommentView::Single(target_id) => {
            let found: Vec<(usize, &InlineReply)> = replies
                .iter()
                .enumerate()
                .filter(|(_, rep)| rep.id == *target_id)
                .collect();
            if found.is_empty() {
                replies.iter().enumerate().collect()
            } else {
                found
            }
        }
        _ => replies.iter().enumerate().collect(),
    };
    let is_single_mode = matches!(view, CommentView::Single(_)) && visible_replies.len() == 1;

    let (font_px, line_h, gap) = if visible_replies.len() <= 3 {
        (21.0f32, 28u32, 16u32)
    } else {
        (18.0f32, 24u32, 12u32)
    };

    struct CardLayout<'a> {
        num: usize,
        rep: &'a InlineReply,
        q_lines: Vec<String>,
        a_lines: Vec<String>,
        card_h: u32,
    }
    let mut layouts = Vec::with_capacity(visible_replies.len());
    for (idx, rep) in &visible_replies {
        let q_lines: Vec<String> = rep
            .handwriting_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|q| text.wrap_text(&format!("Q: {q}"), 17.5, FontStyle::Mono, inner_w))
            .unwrap_or_default();
        let a_lines = text.wrap_text(&rep.reply_text, font_px, FontStyle::Sans, inner_w);
        let q_block_h = if q_lines.is_empty() {
            0
        } else {
            (q_lines.len() as u32) * 24 + 14
        };
        let a_block_h = (a_lines.len().max(1) as u32) * line_h;
        let card_h = 46 + q_block_h + a_block_h + 18;
        layouts.push(CardLayout {
            num: idx + 1,
            rep,
            q_lines,
            a_lines,
            card_h,
        });
    }

    let show_loading_card = is_loading && !is_single_mode;
    let hint_lines = if layouts.is_empty() && !show_loading_card {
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
    if show_loading_card {
        content_h += 66 + 16;
    }
    if !hint_lines.is_empty() {
        content_h += (hint_lines.len() as u32) * 30 + 18;
    } else {
        for (i, lay) in layouts.iter().enumerate() {
            content_h += lay.card_h;
            if i + 1 < layouts.len() {
                content_h += gap;
            }
        }
        content_h += 22;
    }
    let actual_h = content_h.clamp(190, max_r.h);

    // Anchor Single comment card vertically right next to its `C` pin (clamped cleanly on screen).
    let overlay_y = if is_single_mode {
        let rep = layouts[0].rep;
        let anchor_y =
            compute_strokes_bounds(page_strokes, &rep.stroke_ids, canvas.width, canvas.height)
                .map(|b| b.y)
                .unwrap_or(rep.placement.y);
        let max_y = lay.h.saturating_sub(actual_h + 24);
        anchor_y
            .saturating_sub(32)
            .clamp(max_r.y, max_y.max(max_r.y))
    } else {
        max_r.y
    };
    let r = Rect::new(max_r.x, overlay_y, max_r.w, actual_h);

    // Industrial hard shadow + white card frame
    canvas.fill_rect(Rect::new(r.x + 8, r.y + 8, r.w, r.h), 40);
    canvas.fill_rect(r, 255);
    canvas.stroke_rect(r, 3, 18);

    // Dithered top header bar inside the overlay
    fill_dither_light(
        canvas,
        Rect::new(r.x + 3, r.y + 3, r.w - 6, header_h - 3),
        246,
        200,
    );
    canvas.draw_hline(r.x, r.y + header_h, r.w, 2, 18);

    let title = if is_single_mode {
        format!("COMMENT C{} // P{:02}", layouts[0].num, page_idx + 1)
    } else {
        format!("COMMENTS // P{:02} [{:02}]", page_idx + 1, replies.len())
    };
    text.draw_text(
        canvas,
        (r.x + 20) as i32,
        (r.y + 21) as i32,
        &title,
        21.0,
        15,
        FontStyle::Mono,
        Some(r),
    );

    // Optional [ALL N] button when viewing a single comment on a page with multiple comments
    let all_btn = if is_single_mode && replies.len() > 1 {
        let ab = Rect::new(r.right() - 224, r.y + 12, 92, 40);
        canvas.fill_rect(ab, 255);
        canvas.stroke_rect(ab, 2, 18);
        let lbl = format!("ALL {}", replies.len());
        let tw = text.measure_width(&lbl, 17.5, FontStyle::Mono);
        text.draw_text(
            canvas,
            (ab.x as f32 + (ab.w as f32 - tw) * 0.5).round() as i32,
            (ab.y + 11) as i32,
            &lbl,
            17.5,
            18,
            FontStyle::Mono,
            Some(ab),
        );
        Some(ab)
    } else {
        None
    };

    // Close button in top-right of the overlay
    let close_btn = Rect::new(r.right() - 122, r.y + 12, 108, 40);
    canvas.fill_rect(close_btn, 18);
    let close_lbl = "CLOSE x";
    let cw = text.measure_width(close_lbl, 18.0, FontStyle::Mono);
    text.draw_text(
        canvas,
        (close_btn.x as f32 + (close_btn.w as f32 - cw) * 0.5).round() as i32,
        (close_btn.y + 11) as i32,
        close_lbl,
        18.0,
        255,
        FontStyle::Mono,
        Some(close_btn),
    );

    let mut y = r.y + header_h + 18;
    let bot_limit = r.bottom().saturating_sub(14);

    if show_loading_card {
        let load_r = Rect::new(card_x, y, card_w, 66);
        canvas.fill_rect(load_r, 242);
        canvas.stroke_rect(load_r, 2, 18);
        canvas.fill_rect(Rect::new(load_r.x, load_r.y, 8, load_r.h), 18);
        let msg = if let Some(q) = queued.last() {
            format!("C  ANALYZING HANDWRITING... [{}]", q.question_id)
        } else {
            "C  ANALYZING HANDWRITING...".to_string()
        };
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
        return (r, close_btn, all_btn);
    }

    for lay in layouts {
        if y + 72 >= bot_limit {
            break;
        }
        let card_h = lay.card_h.min(bot_limit.saturating_sub(y));
        let card = Rect::new(card_x, y, card_w, card_h);

        canvas.fill_rect(card, 248);
        canvas.stroke_rect(card, 2, 24);
        canvas.fill_rect(Rect::new(card.x, card.y, 6, card.h), 18);

        let badge_w = (text.measure_width(&lay.rep.provider, 15.0, FontStyle::Mono) as u32 + 20)
            .max(76)
            .min(card.w.saturating_sub(80));
        let badge_r = Rect::new(card.x + 16, card.y + 10, badge_w, 24);
        canvas.fill_rect(badge_r, 18);
        text.draw_text(
            canvas,
            (badge_r.x + 10) as i32,
            (badge_r.y + 5) as i32,
            &lay.rep.provider,
            15.0,
            255,
            FontStyle::Mono,
            Some(badge_r),
        );
        let idx_tag = format!("C{}", lay.num);
        text.draw_text(
            canvas,
            (card.right() - 44) as i32,
            (card.y + 13) as i32,
            &idx_tag,
            15.0,
            100,
            FontStyle::Mono,
            Some(card),
        );

        let mut ty = card.y + 44;
        if !lay.q_lines.is_empty() {
            for line in lay.q_lines {
                if ty + 22 > card.bottom() {
                    break;
                }
                text.draw_text(
                    canvas,
                    (card.x + 16) as i32,
                    ty as i32,
                    &line,
                    17.5,
                    60,
                    FontStyle::Mono,
                    Some(card),
                );
                ty += 24;
            }
            canvas.draw_hline(card.x + 16, ty + 3, card.w - 32, 1, 185);
            ty += 12;
        }

        for line in lay.a_lines {
            if ty + line_h > card.bottom() + 4 {
                break;
            }
            text.draw_text(
                canvas,
                (card.x + 16) as i32,
                ty as i32,
                &line,
                font_px,
                15,
                FontStyle::Sans,
                Some(card),
            );
            ty += line_h;
        }

        y = card.bottom() + gap;
    }

    (r, close_btn, all_btn)
}

/// Draws crisp, non-overlapping `C1` / `C2` / `C..` comment pins in the pristine right gutter
/// (`x = 1346..1398`, completely outside the 1108px book column!) aligned vertically with each asked note.
/// Each `C1`/`C2` pin is decoupled and opens ONLY its own comment card.
#[allow(clippy::too_many_arguments)]
fn draw_gutter_comment_pins(
    canvas: &mut Canvas,
    text: &TextRenderer,
    page_strokes: &[Stroke],
    replies: &[InlineReply],
    queued: &[QueuedMarginNote],
    pending_y: Option<u32>,
    zoom: f32,
    pan_y: f32,
    top_limit: u32,
) -> Vec<(Rect, UiAction)> {
    let map_y = |doc_y: u32| -> u32 {
        if zoom > 1.01 {
            ((doc_y as f32 - pan_y) * zoom).round().max(0.0) as u32
        } else {
            doc_y
        }
    };
    let mut pins: Vec<(u32, String, bool, UiAction)> = Vec::new();
    for (idx, rep) in replies.iter().enumerate() {
        let doc_y =
            compute_strokes_bounds(page_strokes, &rep.stroke_ids, canvas.width, canvas.height)
                .map(|b| b.y)
                .unwrap_or(rep.placement.y);
        let y = map_y(doc_y).max(top_limit);
        pins.push((
            y,
            format!("C{}", idx + 1),
            false,
            UiAction::OpenComment(idx),
        ));
    }
    for q in queued {
        pins.push((
            map_y(q.anchor_y).max(top_limit),
            "C..".to_string(),
            true,
            UiAction::ToggleCommentsAll,
        ));
    }
    if let Some(py) = pending_y {
        pins.push((
            map_y(py).max(top_limit),
            "C..".to_string(),
            true,
            UiAction::ToggleCommentsAll,
        ));
    }
    if pins.is_empty() {
        return Vec::new();
    }
    pins.sort_by_key(|(y, _, _, _)| *y);

    let pin_x = canvas.width.saturating_sub(58);
    let pin_w = 52u32;
    let pin_h = 44u32;
    let bot_limit = canvas.height.saturating_sub(pin_h + 16);

    let mut placed = Vec::with_capacity(pins.len());
    let mut min_next_y = top_limit;
    for (desired_y, label, loading, action) in pins {
        let y = desired_y.max(min_next_y).min(bot_limit);
        let r = Rect::new(pin_x, y, pin_w, pin_h);

        // Little pointer tab on the left edge of the comment pin pointing at the note
        canvas.fill_rect(Rect::new(r.x - 5, r.y + 16, 5, 12), 18);
        if loading {
            canvas.fill_rect(r, 255);
            canvas.stroke_rect(r, 3, 18);
        } else {
            canvas.fill_rect(r, 18);
        }

        let sz = 18.0;
        let tw = text.measure_width(&label, sz, FontStyle::Mono);
        text.draw_text(
            canvas,
            (r.x as f32 + (r.w as f32 - tw) * 0.5).round() as i32,
            (r.y + 13) as i32,
            &label,
            sz,
            if loading { 18 } else { 255 },
            FontStyle::Mono,
            Some(r),
        );

        placed.push((r, action));
        min_next_y = y + pin_h + 10;
    }
    placed
}

fn draw_dashed_rect(canvas: &mut Canvas, r: Rect, color: u8) {
    let dash = 12u32;
    let gap = 8u32;
    let mut x = r.x;
    while x < r.right() {
        let w = dash.min(r.right() - x);
        canvas.fill_rect(Rect::new(x, r.y, w, 3), color);
        canvas.fill_rect(Rect::new(x, r.bottom().saturating_sub(3), w, 3), color);
        x += dash + gap;
    }
    let mut y = r.y;
    while y < r.bottom() {
        let h = dash.min(r.bottom() - y);
        canvas.fill_rect(Rect::new(r.x, y, 3, h), color);
        canvas.fill_rect(Rect::new(r.right().saturating_sub(3), y, 3, h), color);
        y += dash + gap;
    }
}

fn apply_undo(r: &mut ReaderState, op: &UndoOp) {
    match op {
        UndoOp::AddStroke(s) => r.strokes.retain(|x| x.id != s.id),
        UndoOp::RemoveStrokes(list) => r.strokes.extend(list.iter().cloned()),
        UndoOp::RemovePageAnnotations { strokes, stamps } => {
            r.strokes.extend(strokes.iter().cloned());
            r.stamps.extend(stamps.iter().cloned());
        }
        UndoOp::MoveStrokes { ids, dx, dy } => {
            for s in &mut r.strokes {
                if ids.contains(&s.id) {
                    for pt in &mut s.points {
                        pt.x -= dx;
                        pt.y -= dy;
                    }
                }
            }
        }
        UndoOp::AddStamp(st) => r.stamps.retain(|x| x.id != st.id),
    }
}

fn apply_redo(r: &mut ReaderState, op: &UndoOp) {
    match op {
        UndoOp::AddStroke(s) => r.strokes.push(s.clone()),
        UndoOp::RemoveStrokes(list) => {
            let ids: HashSet<&str> = list.iter().map(|s| s.id.as_str()).collect();
            r.strokes.retain(|s| !ids.contains(s.id.as_str()));
        }
        UndoOp::RemovePageAnnotations { strokes, stamps } => {
            let stroke_ids: HashSet<&str> = strokes.iter().map(|s| s.id.as_str()).collect();
            let stamp_ids: HashSet<&str> = stamps.iter().map(|s| s.id.as_str()).collect();
            r.strokes.retain(|s| !stroke_ids.contains(s.id.as_str()));
            r.stamps.retain(|st| !stamp_ids.contains(st.id.as_str()));
        }
        UndoOp::MoveStrokes { ids, dx, dy } => {
            for s in &mut r.strokes {
                if ids.contains(&s.id) {
                    for pt in &mut s.points {
                        pt.x += dx;
                        pt.y += dy;
                    }
                }
            }
        }
        UndoOp::AddStamp(st) => r.stamps.push(st.clone()),
    }
}

fn compute_strokes_bounds(
    strokes: &[Stroke],
    ids: &[String],
    max_w: u32,
    max_h: u32,
) -> Option<Rect> {
    let mut acc = Rect::new(0, 0, 0, 0);
    for s in strokes {
        if ids.contains(&s.id) {
            if let Some(b) = s.bounds_for(max_w, max_h) {
                acc = acc.union(&b);
            }
        }
    }
    if acc.is_empty() {
        None
    } else {
        Some(acc)
    }
}

fn point_in_polygon(px: f32, py: f32, poly: &[(f32, f32)]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersect =
            ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / ((yj - yi) + 1e-6) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Pull-based smart stroke picker:
/// Selects ONLY the most recent writing cluster on the current page (unasked strokes written within
/// 25 seconds of your latest stroke AND within 220px vertically of the cluster), cleanly skipping
/// unrelated personal notes written earlier elsewhere on the page.
/// For surgical selection of any older note, users can Lasso-circle it and tap `ASK AI`.
fn collect_recent_unasked_cluster(r: &ReaderState) -> Vec<Stroke> {
    let candidates: Vec<&Stroke> = r
        .strokes
        .iter()
        .filter(|s| {
            s.page == r.page_idx
                && matches!(
                    s.tool,
                    ToolKind::Pen | ToolKind::Pencil | ToolKind::Highlighter
                )
                && !s.points.is_empty()
                && !r.answered_stroke_ids.contains(&s.id)
        })
        .collect();

    if candidates.is_empty() {
        return Vec::new();
    }

    // Seed cluster with the most recently written unasked stroke.
    let Some((seed_idx, seed)) = candidates
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.timestamp_ms)
    else {
        return Vec::new();
    };

    let mut included = vec![false; candidates.len()];
    included[seed_idx] = true;
    let mut min_ts = seed.timestamp_ms;
    let mut max_ts = seed.timestamp_ms;
    let mut cluster_bounds = seed.bounds().unwrap_or(Rect::new(0, 0, 0, 0));

    const TIME_GAP_MS: u64 = 25_000;
    const VERTICAL_PAD: u32 = 220;

    // Expand to fixed point so multi-word questions & nearby circles around a paragraph stay together.
    loop {
        let mut added = false;
        let expanded_y_top = cluster_bounds.y.saturating_sub(VERTICAL_PAD);
        let expanded_y_bot = cluster_bounds.bottom().saturating_add(VERTICAL_PAD);

        for (i, s) in candidates.iter().enumerate() {
            if included[i] {
                continue;
            }
            let near_in_time = s.timestamp_ms + TIME_GAP_MS >= min_ts
                && s.timestamp_ms <= max_ts.saturating_add(TIME_GAP_MS);
            if !near_in_time {
                continue;
            }
            if let Some(b) = s.bounds() {
                let near_in_space = b.bottom() >= expanded_y_top && b.y <= expanded_y_bot;
                if near_in_space {
                    included[i] = true;
                    min_ts = min_ts.min(s.timestamp_ms);
                    max_ts = max_ts.max(s.timestamp_ms);
                    cluster_bounds = cluster_bounds.union(&b);
                    added = true;
                }
            }
        }
        if !added {
            break;
        }
    }

    candidates
        .into_iter()
        .enumerate()
        .filter_map(|(i, s)| if included[i] { Some(s.clone()) } else { None })
        .collect()
}

/// Draws a segment of the stroke being drawn right now. The fast black-and-white pen update
/// shows only near-black pixels, so the pencil draws in black and the highlighter as black dots.
/// On pen-up the stroke area is repainted with the real grays (see `App::repaint_ink_region`).
pub(crate) fn draw_live_segment(
    canvas: &mut Canvas,
    tool: ToolKind,
    base_width: f32,
    p0: StrokePoint,
    p1: StrokePoint,
    clip: Option<Rect>,
) -> Rect {
    match tool {
        ToolKind::Pencil => canvas.draw_pencil_preview_segment(
            p0.x,
            p0.y,
            p1.x,
            p1.y,
            pencil_diameter(base_width, p1.pressure),
            p1.pressure,
            clip,
        ),
        ToolKind::Highlighter => {
            canvas.draw_highlighter_preview_segment(p0.x, p0.y, p1.x, p1.y, base_width, clip)
        }
        _ => draw_stroke_segment(canvas, tool, base_width, p0, p1, clip),
    }
}

fn pencil_diameter(base_width: f32, pressure: f32) -> f32 {
    (base_width * (0.6 + 0.75 * pressure)).clamp(2.0, 12.0)
}

pub(crate) fn draw_stroke_segment(
    canvas: &mut Canvas,
    tool: ToolKind,
    base_width: f32,
    p0: StrokePoint,
    p1: StrokePoint,
    clip: Option<Rect>,
) -> Rect {
    match tool {
        ToolKind::Pen => {
            let diam = (base_width * (0.7 + 0.5 * p1.pressure)).clamp(1.6, 9.0);
            canvas.draw_pen_segment(p0.x, p0.y, p1.x, p1.y, diam, 10, clip)
        }
        ToolKind::Pencil => {
            let diam = pencil_diameter(base_width, p1.pressure);
            canvas.draw_pencil_segment(p0.x, p0.y, p1.x, p1.y, diam, p1.pressure, clip)
        }
        ToolKind::Highlighter => {
            canvas.draw_highlighter_segment(p0.x, p0.y, p1.x, p1.y, base_width, 198, clip)
        }
        ToolKind::Eraser => Rect::new(0, 0, 0, 0),
    }
}

pub(crate) fn replay_stroke(canvas: &mut Canvas, stroke: &Stroke, clip: Option<Rect>) {
    if stroke.points.is_empty() {
        return;
    }
    if stroke.points.len() == 1 {
        let p = stroke.points[0];
        draw_stroke_segment(canvas, stroke.tool, stroke.width, p, p, clip);
        return;
    }
    for win in stroke.points.windows(2) {
        draw_stroke_segment(canvas, stroke.tool, stroke.width, win[0], win[1], clip);
    }
}

fn replay_stroke_zoomed(
    canvas: &mut Canvas,
    stroke: &Stroke,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    clip: Option<Rect>,
) {
    if zoom <= 1.005 && pan_x.abs() < 0.5 && pan_y.abs() < 0.5 {
        replay_stroke(canvas, stroke, clip);
        return;
    }
    if stroke.points.is_empty() {
        return;
    }
    let map_pt = |p: StrokePoint| StrokePoint {
        x: (p.x - pan_x) * zoom,
        y: (p.y - pan_y) * zoom,
        pressure: p.pressure,
    };
    let w = stroke.width * zoom;
    if stroke.points.len() == 1 {
        let sp = map_pt(stroke.points[0]);
        draw_stroke_segment(canvas, stroke.tool, w, sp, sp, clip);
        return;
    }
    for win in stroke.points.windows(2) {
        draw_stroke_segment(canvas, stroke.tool, w, map_pt(win[0]), map_pt(win[1]), clip);
    }
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.x < b.right()
        && a.right() > b.x
        && a.y < b.bottom()
        && a.bottom() > b.y
}

fn repaint_sketch_erase(
    canvas: &mut Canvas,
    backend: &mut dyn PlatformBackend,
    s: &mut SketchpadState,
    journal: &LocalJournal,
    screen_patch: Rect,
    vp: Rect,
) {
    mark_sketch_dirty(s, journal);
    let clamped = clamp_rect_to(screen_patch, vp);
    if !clamped.is_empty() {
        paint_sketch_region(canvas, s, clamped);
        canvas.take_dirty();
        // Best-effort fast partial repaint of erased Sketchpad region.
        let _ = backend.present(canvas, clamped, RefreshMode::FastUi);
    }
}

fn repaint_app_erase(
    canvas: &mut Canvas,
    backend: &mut dyn PlatformBackend,
    a: &mut AppState,
    screen_patch: Rect,
    vp: Rect,
) {
    a.sync_unsent_with_surface();
    let clamped = clamp_rect_to(screen_patch, vp);
    if !clamped.is_empty() {
        paint_app_region(canvas, a, clamped);
        canvas.take_dirty();
        // Best-effort fast partial repaint of erased App region.
        let _ = backend.present(canvas, clamped, RefreshMode::FastUi);
    }
}

/// Redraws the page image and the current page's strokes inside `clip` (screen pixels).
fn paint_reader_region(canvas: &mut Canvas, r: &ReaderState, clip: Rect) {
    let pidx = r.page_idx;
    if let Some(bg) = r.page_cache.get(&pidx) {
        canvas.blit_zoomed_region(bg, clip, r.zoom, r.pan_x, r.pan_y, true);
    } else {
        canvas.fill_rect(clip, 255);
    }
    for s in r.strokes.iter().filter(|s| s.page == pidx) {
        if s.bounds()
            .is_some_and(|b| rects_intersect(r.doc_rect_to_screen(b), clip))
        {
            replay_stroke_zoomed(canvas, s, r.zoom, r.pan_x, r.pan_y, Some(clip));
        }
    }
}

/// Redraws the dot grid and the strokes of a sketchpad inside `clip`.
fn paint_sketch_region(canvas: &mut Canvas, s: &SketchpadState, clip: Rect) {
    draw_infinite_dot_grid(canvas, clip, s.cam_x, s.cam_y, s.zoom);
    s.surface
        .render_strokes(canvas, s.cam_x, s.cam_y, s.zoom, Some(clip));
}

/// Redraws the blank page and the strokes of an extension app inside `clip`.
fn paint_app_region(canvas: &mut Canvas, a: &AppState, clip: Rect) {
    canvas.fill_rect(clip, 255);
    a.surface.render_strokes(canvas, 0.0, 0.0, 1.0, Some(clip));
}

fn clamp_rect_to(a: Rect, bounds: Rect) -> Rect {
    let x1 = a.x.max(bounds.x);
    let y1 = a.y.max(bounds.y);
    let x2 = a.right().min(bounds.right());
    let y2 = a.bottom().min(bounds.bottom());
    Rect::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
}

fn erase_near(r: &mut ReaderState, x: f32, y: f32, max_w: u32, max_h: u32) -> Option<Rect> {
    let radius_sq = 28.0f32 * 28.0f32;
    let pidx = r.page_idx;
    let mut dirty = Rect::new(0, 0, 0, 0);
    let mut kept = Vec::with_capacity(r.strokes.len());
    for s in r.strokes.drain(..) {
        let hit = s.page == pidx
            && s.points.iter().any(|p| {
                let dx = p.x - x;
                let dy = p.y - y;
                dx * dx + dy * dy <= radius_sq
            });
        if hit {
            if let Some(b) = s.bounds_for(max_w, max_h) {
                let pad = (s.width.ceil() as u32).max(10) + 6;
                dirty = dirty.union(&b.expand(pad, max_w, max_h));
            }
            r.erased_batch.push(s);
        } else {
            kept.push(s);
        }
    }
    r.strokes = kept;

    let mut kept_stamps = Vec::with_capacity(r.stamps.len());
    for st in r.stamps.drain(..) {
        let hit = st.page == pidx && {
            let dx = st.x as f32 - x;
            let dy = st.y as f32 - y;
            dx * dx + dy * dy <= radius_sq
        };
        if hit {
            let sb = Rect::new(st.x.saturating_sub(32), st.y.saturating_sub(32), 64, 64);
            dirty = dirty.union(&sb);
        } else {
            kept_stamps.push(st);
        }
    }
    r.stamps = kept_stamps;

    if dirty.is_empty() {
        None
    } else {
        Some(dirty)
    }
}

/// Renders an unbounded 2D architectural dot-grid (`48px` world spacing, adaptive when zoomed out)
/// inside `rect` for the Unlimited Sketchpad.
fn draw_infinite_dot_grid(canvas: &mut Canvas, rect: Rect, cam_x: f32, cam_y: f32, zoom: f32) {
    let r = canvas.clamp_rect(rect);
    if r.is_empty() {
        return;
    }
    canvas.fill_rect(r, 255);

    let world_step = if zoom < 0.55 { 96.0 } else { 48.0 };
    let wx0 = cam_x + r.x as f32 / zoom;
    let wy0 = cam_y + r.y as f32 / zoom;
    let wx1 = cam_x + r.right() as f32 / zoom;
    let wy1 = cam_y + r.bottom() as f32 / zoom;

    let gx_start = (wx0 / world_step).floor() as i64;
    let gx_end = (wx1 / world_step).ceil() as i64;
    let gy_start = (wy0 / world_step).floor() as i64;
    let gy_end = (wy1 / world_step).ceil() as i64;

    for gy in gy_start..=gy_end {
        let sy = ((gy as f32 * world_step - cam_y) * zoom).round() as i32;
        if sy < r.y as i32 || sy >= r.bottom() as i32 {
            continue;
        }
        let uy = sy as u32;
        for gx in gx_start..=gx_end {
            let sx = ((gx as f32 * world_step - cam_x) * zoom).round() as i32;
            if sx < r.x as i32 || sx >= r.right() as i32 {
                continue;
            }
            let ux = sx as u32;
            let dot_col = if gx == 0 && gy == 0 { 85 } else { 178 };
            canvas.set_pixel_raw(ux, uy, dot_col);
            if ux + 1 < r.right() {
                canvas.set_pixel_raw(ux + 1, uy, dot_col);
            }
            if uy + 1 < r.bottom() {
                canvas.set_pixel_raw(ux, uy + 1, dot_col);
            }
            if ux + 1 < r.right() && uy + 1 < r.bottom() {
                canvas.set_pixel_raw(ux + 1, uy + 1, dot_col);
            }
        }
    }
    canvas.mark_dirty(r);
}

/// Renders an unbounded world-space `Stroke` onto the Sketchpad or App screen viewport and returns its dirty screen `Rect`.
fn replay_sketch_stroke(
    canvas: &mut Canvas,
    stroke: &Stroke,
    cam_x: f32,
    cam_y: f32,
    zoom: f32,
    clip: Option<Rect>,
) -> Rect {
    if stroke.points.is_empty() {
        return Rect::new(0, 0, 0, 0);
    }
    if let Some((min_x, min_y, max_x, max_y)) = stroke.world_bounds() {
        let sx0 = (min_x - cam_x) * zoom;
        let sy0 = (min_y - cam_y) * zoom;
        let sx1 = (max_x - cam_x) * zoom;
        let sy1 = (max_y - cam_y) * zoom;
        if sx1 < 0.0 || sy1 < 0.0 || sx0 >= canvas.width as f32 || sy0 >= canvas.height as f32 {
            return Rect::new(0, 0, 0, 0);
        }
        if let Some(c) = clip {
            if sx1 < c.x as f32
                || sy1 < c.y as f32
                || sx0 > c.right() as f32
                || sy0 > c.bottom() as f32
            {
                return Rect::new(0, 0, 0, 0);
            }
        }
    }

    let map_pt = |p: StrokePoint| StrokePoint {
        x: (p.x - cam_x) * zoom,
        y: (p.y - cam_y) * zoom,
        pressure: p.pressure,
    };
    let w = stroke.width * zoom;
    let pen_col = if stroke.author_is_ai { 28 } else { 10 };
    let mut dirty = Rect::new(0, 0, 0, 0);

    let draw_seg = |canvas: &mut Canvas, p0: StrokePoint, p1: StrokePoint| -> Rect {
        if stroke.tool == ToolKind::Pen {
            let diam = (w * (0.7 + 0.5 * p1.pressure)).clamp(1.6, 11.0);
            canvas.draw_pen_segment(p0.x, p0.y, p1.x, p1.y, diam, pen_col, clip)
        } else {
            draw_stroke_segment(canvas, stroke.tool, w, p0, p1, clip)
        }
    };

    if stroke.points.len() == 1 {
        let sp = map_pt(stroke.points[0]);
        return draw_seg(canvas, sp, sp);
    }
    for win in stroke.points.windows(2) {
        let d = draw_seg(canvas, map_pt(win[0]), map_pt(win[1]));
        if !d.is_empty() {
            dirty = dirty.union(&d);
        }
    }
    dirty
}

fn mark_reader_dirty(r: &mut ReaderState, journal: &LocalJournal) {
    let ts = now_ms();
    r.dirty_rev = r.dirty_rev.wrapping_add(1);
    r.last_dirty_ms = ts;
    r.last_mutation = Some(Instant::now());
    let entry = JournalEntry {
        doc_id: r.manifest.summary.id.clone(),
        title: r.manifest.summary.title.clone(),
        is_sketch: false,
        strokes: r.strokes.clone(),
        stamps: r.stamps.clone(),
        updated_at_ms: ts,
        synced: false,
    };
    journal.save_async(entry);
}

fn mark_sketch_dirty(s: &mut SketchpadState, journal: &LocalJournal) {
    let ts = now_ms();
    s.dirty_rev = s.dirty_rev.wrapping_add(1);
    s.last_dirty_ms = ts;
    s.last_mutation = Some(Instant::now());
    let entry = JournalEntry {
        doc_id: s.doc_id.clone(),
        title: s.title.clone(),
        is_sketch: true,
        strokes: s.surface.strokes.clone(),
        stamps: Vec::new(),
        updated_at_ms: ts,
        synced: false,
    };
    journal.save_async(entry);
}

fn spawn_journal_replay(
    unsynced: Vec<JournalEntry>,
    client: &DaemonClient,
    journal: &LocalJournal,
) -> Receiver<Vec<(String, String, u64)>> {
    let client = client.clone();
    let journal = journal.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut synced_out: Vec<(String, String, u64)> = Vec::new();
        for entry in unsynced {
            let old_id = entry.doc_id.clone();
            let mut target_id = old_id.clone();
            if entry.is_sketch && target_id.starts_with("local_") {
                match client.create_sketchpad(&entry.title) {
                    Ok(resp) => {
                        journal.remap_doc_id(&old_id, &resp.id);
                        target_id = resp.id;
                    }
                    Err(err) => {
                        if !err.to_string().contains("returned HTTP") {
                            break;
                        }
                        continue;
                    }
                }
            }
            let req = AutosaveRequest {
                doc_id: target_id.clone(),
                strokes: entry.strokes,
                stamps: entry.stamps,
                updated_at_ms: entry.updated_at_ms,
            };
            match client.autosave_doc(&target_id, &req) {
                Ok(()) => {
                    journal.mark_synced(&target_id, entry.updated_at_ms);
                    synced_out.push((old_id, target_id, entry.updated_at_ms));
                }
                Err(err) => {
                    if !err.to_string().contains("returned HTTP") {
                        break;
                    }
                }
            }
        }
        // Receiver only drops if App shuts down while offline journal replay is in flight.
        let _ = tx.send(synced_out);
    });
    rx
}

fn spawn_reader_autosave(r: &mut ReaderState, client: &DaemonClient, journal: &LocalJournal) {
    let rev = r.dirty_rev;
    let updated_at_ms = if r.last_dirty_ms > 0 {
        r.last_dirty_ms
    } else {
        now_ms()
    };
    r.last_dirty_ms = updated_at_ms;
    r.autosave_inflight_rev = rev;
    let doc_id = r.manifest.summary.id.clone();
    let req = AutosaveRequest {
        doc_id: doc_id.clone(),
        strokes: r.strokes.clone(),
        stamps: r.stamps.clone(),
        updated_at_ms,
    };
    let client = client.clone();
    let journal = journal.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = client.autosave_doc(&doc_id, &req);
        if res.is_ok() {
            journal.mark_synced(&doc_id, updated_at_ms);
        }
        // Receiver only drops if Reader closes while autosave is in flight.
        let _ = tx.send((rev, updated_at_ms, res));
    });
    r.autosave_rx = Some(rx);
}

fn spawn_sketch_autosave(s: &mut SketchpadState, client: &DaemonClient, journal: &LocalJournal) {
    let rev = s.dirty_rev;
    let updated_at_ms = if s.last_dirty_ms > 0 {
        s.last_dirty_ms
    } else {
        now_ms()
    };
    s.last_dirty_ms = updated_at_ms;
    s.autosave_inflight_rev = rev;
    let doc_id = s.doc_id.clone();
    let title = s.title.clone();
    let strokes = s.surface.strokes.clone();
    let client = client.clone();
    let journal = journal.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut target_id = doc_id.clone();
        let mut created_new_id: Option<String> = None;
        if target_id.starts_with("local_") {
            match client.create_sketchpad(&title) {
                Ok(resp) => {
                    journal.remap_doc_id(&doc_id, &resp.id);
                    target_id = resp.id.clone();
                    created_new_id = Some(resp.id);
                }
                Err(e) => {
                    // Receiver only drops if Sketchpad closes while autosave is in flight.
                    let _ = tx.send((rev, updated_at_ms, None, Err(e)));
                    return;
                }
            }
        }
        let req = AutosaveRequest {
            doc_id: target_id.clone(),
            strokes,
            stamps: Vec::new(),
            updated_at_ms,
        };
        let res = client.autosave_doc(&target_id, &req);
        if res.is_ok() {
            journal.mark_synced(&target_id, updated_at_ms);
        }
        // Receiver only drops if Sketchpad closes while autosave is in flight.
        let _ = tx.send((rev, updated_at_ms, created_new_id, res));
    });
    s.autosave_rx = Some(rx);
}

fn now_ms() -> u64 {
    crate::journal::monotonic_now_ms()
}

fn filtered_doc_indices_for(docs: &[DocSummary], filter: InboxFilter) -> Vec<usize> {
    docs.iter()
        .enumerate()
        .filter(|(_, d)| filter.matches(d))
        .map(|(i, _)| i)
        .collect()
}

/// Renders a minimalist privacy sleep screen onto `canvas` with zero document content visible.
fn draw_sleep_screen(canvas: &mut Canvas, text: &TextRenderer, profile: DeviceProfile) {
    let w = profile.width;
    let h = profile.height;
    canvas.clear(248);

    // Subtle geometric double hairline frame
    let (ox, oy) = if profile.is_compact() {
        (60u32, 76u32)
    } else {
        (96u32, 120u32)
    };
    let outer = Rect::new(ox, oy, w.saturating_sub(ox * 2), h.saturating_sub(oy * 2));
    let inner = Rect::new(
        ox + 12,
        oy + 12,
        w.saturating_sub((ox + 12) * 2),
        h.saturating_sub((oy + 12) * 2),
    );
    canvas.stroke_rect(outer, 2, 135);
    canvas.stroke_rect(inner, 1, 185);

    // Small top-center mono label with the tagline.
    let brand = format!("{BRAND_NAME} · {BRAND_TAGLINE}");
    let brand = brand.as_str();
    let b_sz = if profile.is_compact() { 19.0 } else { 22.0 };
    let bw = text.measure_width(brand, b_sz, FontStyle::Mono);
    text.draw_text(
        canvas,
        ((w as f32 - bw) * 0.5).round() as i32,
        (inner.y + if profile.is_compact() { 64 } else { 82 }) as i32,
        brand,
        b_sz,
        68,
        FontStyle::Mono,
        Some(inner),
    );

    // Bold centered title: SLEEPING
    let title = "SLEEPING";
    let t_sz = if profile.is_compact() { 46.0 } else { 56.0 };
    let tw = text.measure_width(title, t_sz, FontStyle::SansBold);
    let title_y = if profile.is_compact() { 650 } else { 856 };
    text.draw_text(
        canvas,
        ((w as f32 - tw) * 0.5).round() as i32,
        title_y,
        title,
        t_sz,
        18,
        FontStyle::SansBold,
        Some(inner),
    );

    // Horizontal hairline divider
    let div_w = if profile.is_compact() { 260u32 } else { 340u32 };
    canvas.draw_hline((w - div_w) / 2, (title_y + 88) as u32, div_w, 2, 120);

    // Mono subtitle: PRESS POWER TO WAKE
    let sub = "PRESS POWER TO WAKE";
    let s_sz = if profile.is_compact() { 18.0 } else { 21.0 };
    let sw = text.measure_width(sub, s_sz, FontStyle::Mono);
    text.draw_text(
        canvas,
        ((w as f32 - sw) * 0.5).round() as i32,
        title_y + 118,
        sub,
        s_sz,
        72,
        FontStyle::Mono,
        Some(inner),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::DocKind;

    struct MockSuspendBackend {
        suspend_result: std::result::Result<bool, &'static str>,
        suspend_calls: usize,
        presented: Vec<(Rect, RefreshMode)>,
    }

    impl MockSuspendBackend {
        fn new(suspend_result: bool) -> Self {
            Self {
                suspend_result: Ok(suspend_result),
                suspend_calls: 0,
                presented: Vec::new(),
            }
        }

        fn failing(err_msg: &'static str) -> Self {
            Self {
                suspend_result: Err(err_msg),
                suspend_calls: 0,
                presented: Vec::new(),
            }
        }
    }

    impl PlatformBackend for MockSuspendBackend {
        fn present(&mut self, _canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
            self.presented.push((region, mode));
            Ok(())
        }

        fn poll_events(&mut self, _out: &mut Vec<InputEvent>) -> Result<()> {
            Ok(())
        }

        fn suspend(&mut self) -> Result<bool> {
            self.suspend_calls += 1;
            match self.suspend_result {
                Ok(v) => Ok(v),
                Err(msg) => Err(anyhow::anyhow!("{msg}")),
            }
        }
    }

    fn make_doc(id: &str, category: DocCategory, status: DocStatus, archived: bool) -> DocSummary {
        DocSummary {
            id: id.to_string(),
            title: format!("Doc {id}"),
            category,
            source: None,
            kind: DocKind::Markdown,
            status,
            page_count: 3,
            created_at: "2026-12-01T00:00:00Z".into(),
            updated_at: "2026-12-01T00:00:00Z".into(),
            source_path: None,
            source_url: None,
            author: None,
            annotation_count: 0,
            reply_count: 0,
            archived,
            last_page: None,
        }
    }

    fn make_stroke(id: &str, x: f32, y: f32) -> Stroke {
        Stroke {
            id: id.to_string(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.8,
            points: vec![
                StrokePoint {
                    x,
                    y,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: x + 20.0,
                    y: y + 10.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 100,
            author_is_ai: false,
        }
    }

    fn make_sketchpad() -> SketchpadState {
        SketchpadState {
            doc_id: "local_test".into(),
            title: "Test Sketch".into(),
            archived: false,
            newly_created: true,
            dirty_rev: 0,
            synced_rev: 0,
            autosave_inflight_rev: 0,
            last_dirty_ms: 0,
            last_mutation: None,
            autosave_rx: None,
            last_autosave_err: None,
            surface: InkSurface::new(Vec::new()),
            replies: Vec::new(),
            comment_view: CommentView::Closed,
            comments_overlay_rect: None,
            rail_open: true,
            cam_x: 0.0,
            cam_y: 0.0,
            zoom: 1.0,
            gesture_active: false,
            zoom_dirty: false,
            last_gesture_event: Instant::now(),
            last_hud_flush: Instant::now(),
            pending_ask_rx: None,
            active_task_id: None,
            task_poll_rx: None,
            last_task_poll: Instant::now(),
        }
    }

    #[test]
    fn inbox_filter_separates_active_and_archived_docs_and_selects_source_badge() {
        let mut x_bookmark = make_doc("d_x", DocCategory::Reading, DocStatus::Reading, false);
        x_bookmark.source = Some("  X BOOKMARK  ".into());

        let mut blank_source =
            make_doc("d_paper", DocCategory::Reading, DocStatus::Annotated, false);
        blank_source.source = Some("   ".into());

        let docs = vec![
            make_doc("d_plan", DocCategory::Plan, DocStatus::Unread, false),
            x_bookmark,
            blank_source,
            make_doc("d_sketch", DocCategory::Sketch, DocStatus::Unread, false),
            make_doc("d_arch_flag", DocCategory::Plan, DocStatus::Reading, true),
            make_doc(
                "d_arch_status",
                DocCategory::Reading,
                DocStatus::Archived,
                false,
            ),
            make_doc("d_notes", DocCategory::Notes, DocStatus::Unread, false),
        ];

        assert_eq!(
            filtered_doc_indices_for(&docs, InboxFilter::All),
            vec![0, 1, 2, 3, 6]
        );
        assert_eq!(
            filtered_doc_indices_for(&docs, InboxFilter::Reading),
            vec![1, 2]
        );
        assert_eq!(filtered_doc_indices_for(&docs, InboxFilter::Plans), vec![0]);
        assert_eq!(filtered_doc_indices_for(&docs, InboxFilter::Notes), vec![6]);
        assert_eq!(doc_row_badge(&docs[6]), "NOTES");
        assert!(filtered_doc_indices_for(&docs, InboxFilter::Apps).is_empty());
        assert_eq!(
            filtered_doc_indices_for(&docs, InboxFilter::Archive),
            vec![4, 5]
        );

        assert_eq!(doc_row_badge(&docs[0]), "PLAN");
        assert_eq!(doc_row_badge(&docs[1]), "X BOOKMARK");
        assert_eq!(doc_row_badge(&docs[2]), "READING");
        assert_eq!(doc_row_badge(&docs[3]), "SKETCH");
    }

    #[test]
    fn sketchpad_undo_covers_strokes_single_gesture_multi_erase_and_clear() {
        let tmp_dir = std::env::temp_dir().join(format!("kainote_app_test_{}", Uuid::new_v4()));
        let journal = LocalJournal::open_at(tmp_dir.clone());
        let mut s = make_sketchpad();

        // 1. Commit 3 pen strokes via commit_active_stroke
        for (id, x) in [("s1", 100.0), ("s2", 200.0), ("s3", 300.0)] {
            s.surface.active_stroke = Some(make_stroke(id, x, 200.0));
            s.commit_active_stroke(&journal);
        }
        assert_eq!(s.surface.strokes.len(), 3);
        assert_eq!(s.surface.undo_stack.len(), 3);

        // 2. Swiping eraser over empty space pushes ZERO undo snapshots
        let w = DeviceProfile::RM1.width;
        let h = DeviceProfile::RM1.height;
        s.surface.eraser_pushed_undo = false;
        assert!(s
            .surface
            .erase_at(900.0, 900.0, s.cam_x, s.cam_y, s.zoom, w, h)
            .is_none());
        assert_eq!(s.surface.undo_stack.len(), 3);
        assert!(!s.surface.eraser_pushed_undo);

        // 3. Dragging eraser across 2 strokes in a single gesture pushes ONLY 1 snapshot
        assert!(s
            .surface
            .erase_at(105.0, 202.0, s.cam_x, s.cam_y, s.zoom, w, h)
            .is_some());
        assert!(s.surface.eraser_pushed_undo);
        assert!(s
            .surface
            .erase_at(205.0, 202.0, s.cam_x, s.cam_y, s.zoom, w, h)
            .is_some());
        assert_eq!(s.surface.strokes.len(), 1);
        assert_eq!(s.surface.undo_stack.len(), 4);

        // Single undo restores BOTH erased strokes.
        assert!(s.surface.undo());
        assert_eq!(s.surface.strokes.len(), 3);

        // 4. [CLEAR] pushes snapshot before clearing so 1-tap undo restores all strokes
        s.surface.push_undo_snapshot();
        s.surface.strokes.clear();
        assert!(s.surface.strokes.is_empty());
        assert!(s.surface.undo());
        assert_eq!(s.surface.strokes.len(), 3);

        // 5. Undo stack caps cleanly at 32 snapshots
        for i in 0..40 {
            s.surface.active_stroke = Some(make_stroke(&format!("extra_{i}"), 120.0, 120.0));
            s.commit_active_stroke(&journal);
        }
        assert_eq!(s.surface.undo_stack.len(), MAX_UNDO_STEPS);

        drop(journal);
        // Best-effort cleanup of test temp directory.
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn sleep_screen_and_sim_wake_flow_preserve_privacy_and_layout() {
        let tmp_dir = std::env::temp_dir().join(format!("kainote_sleep_test_{}", Uuid::new_v4()));
        let client = DaemonClient::new("http://127.0.0.1:9", None);
        let mut app = App::new(client);
        app.journal = LocalJournal::open_at(tmp_dir.clone());
        let mut reading_doc = make_doc("d3", DocCategory::Reading, DocStatus::Unread, false);
        reading_doc.source = Some("ARXIV".into());
        app.docs = vec![
            make_doc("d1", DocCategory::Plan, DocStatus::Unread, false),
            reading_doc,
            make_doc("d2", DocCategory::Reading, DocStatus::Archived, true),
        ];

        // Verify Inbox tab order (ALL · READING · PLANS · NOTES · APPS · ARCHIVE) & zero button overlap
        app.render_screen(Some(90));
        let tab_actions: Vec<InboxFilter> = app
            .buttons
            .iter()
            .filter_map(|b| match b.action {
                UiAction::SelectTab(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(
            tab_actions,
            vec![
                InboxFilter::All,
                InboxFilter::Reading,
                InboxFilter::Plans,
                InboxFilter::Notes,
                InboxFilter::Apps,
                InboxFilter::Archive,
            ]
        );
        for i in 0..app.buttons.len() {
            for j in (i + 1)..app.buttons.len() {
                assert!(
                    !app.buttons[i].rect.intersects(&app.buttons[j].rect),
                    "Inbox buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    app.buttons[i].rect,
                    app.buttons[j].rect
                );
            }
        }
        app.filter = InboxFilter::Archive;
        app.render_screen(Some(90));
        for i in 0..app.buttons.len() {
            for j in (i + 1)..app.buttons.len() {
                assert!(
                    !app.buttons[i].rect.intersects(&app.buttons[j].rect),
                    "Archive Inbox buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    app.buttons[i].rect,
                    app.buttons[j].rect
                );
            }
        }

        // Verify Sketchpad top-bar & rail buttons have zero overlap (with comments badge visible.)
        let mut sk = make_sketchpad();
        sk.replies.push(InlineReply {
            id: "r1".into(),
            page: 0,
            anchor_id: None,
            stroke_ids: Vec::new(),
            placement: Rect::new(800, 200, 200, 100),
            handwriting_summary: None,
            reply_text: "Hello".into(),
            provider: "LOCAL".into(),
            created_at: "now".into(),
        });
        app.screen = Screen::Sketchpad(Box::new(sk));
        app.render_screen(Some(90));
        let top_btns: Vec<Rect> = app
            .buttons
            .iter()
            .filter(|b| b.rect.y < app.layout.reader_top_h)
            .map(|b| b.rect)
            .collect();
        for i in 0..top_btns.len() {
            for j in (i + 1)..top_btns.len() {
                assert!(
                    !top_btns[i].intersects(&top_btns[j]),
                    "Sketchpad top-bar buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    top_btns[i],
                    top_btns[j]
                );
            }
        }

        // Verify Reader top-bar buttons have zero overlap even when zoomed in.
        app.buttons.clear();
        app.draw_reader_top_bar(
            "01",
            "Architecture Plan",
            false,
            0,
            5,
            1.6,
            2,
            false,
            false,
            true,
        );
        for i in 0..app.buttons.len() {
            for j in (i + 1)..app.buttons.len() {
                assert!(
                    !app.buttons[i].rect.intersects(&app.buttons[j].rect),
                    "Reader top-bar buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    app.buttons[i].rect,
                    app.buttons[j].rect
                );
            }
        }

        // Enter simulator sleep via Power button and verify clean wake via TouchTap
        let mut backend = MockSuspendBackend::new(false);
        app.handle_event(InputEvent::ButtonPress(PhysicalButton::Power), &mut backend)
            .unwrap();
        assert!(app.sim_sleeping);
        assert_eq!(app.canvas.pixels[0], 248);
        assert_eq!(
            backend.presented.last(),
            Some(&(
                Rect::new(0, 0, app.layout.w, app.layout.h),
                RefreshMode::FullClear
            ))
        );

        // TouchTap wakes simulator sleep and consumes the wake event
        app.handle_event(InputEvent::TouchTap { x: 700, y: 900 }, &mut backend)
            .unwrap();
        assert!(!app.sim_sleeping);
        drop(app);
        // Best-effort cleanup of test temp directory.
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn apps_tab_renders_sketchpad_first_plus_extension_tiles_with_clean_hit_testing() {
        use kainote_hal::headless::HeadlessBackend;

        let tmp_dir = std::env::temp_dir().join(format!("kainote_apps_ui_test_{}", Uuid::new_v4()));
        let client = DaemonClient::new("http://127.0.0.1:9", None);
        let mut app = App::new(client);
        app.journal = LocalJournal::open_at(tmp_dir.clone());
        app.apps = vec![
            AppSummary {
                id: "tictactoe".into(),
                name: "Tic-Tac-Toe".into(),
            },
            AppSummary {
                id: "dots".into(),
                name: "Dots & Boxes".into(),
            },
        ];

        let mut backend = HeadlessBackend::default();
        app.render_screen(Some(95));

        // Tap the APPS tab in the 5-column Inbox tab bar
        let apps_tab_btn = app
            .buttons
            .iter()
            .find(|b| b.action == UiAction::SelectTab(InboxFilter::Apps))
            .expect("APPS tab button must exist")
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: apps_tab_btn.x + apps_tab_btn.w / 2,
                y: apps_tab_btn.y + apps_tab_btn.h / 2,
            },
            &mut backend,
        )
        .unwrap();
        assert_eq!(app.filter, InboxFilter::Apps);
        app.render_screen(Some(95));

        // Every button on the APPS tab must be strictly non-overlapping
        for i in 0..app.buttons.len() {
            for j in (i + 1)..app.buttons.len() {
                assert!(
                    !app.buttons[i].rect.intersects(&app.buttons[j].rect),
                    "APPS tab buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    app.buttons[i].rect,
                    app.buttons[j].rect
                );
            }
        }

        // Tile 0 (first in grid) MUST be built-in Sketchpad; tiles 1..2 MUST be the extensions in order.
        let grid_tiles: Vec<&UiButton> = app
            .buttons
            .iter()
            .filter(|b| {
                b.rect.y > app.layout.inbox_top_h + app.layout.inbox_tab_h
                    && b.rect.bottom() <= app.layout.inbox_bottom_y
            })
            .collect();
        assert_eq!(grid_tiles.len(), 3);
        assert!(grid_tiles[0].action == UiAction::NewSketchpad);
        assert!(
            grid_tiles[1].action
                == UiAction::OpenExtensionApp {
                    id: "tictactoe".into(),
                    name: "Tic-Tac-Toe".into(),
                }
        );
        assert!(
            grid_tiles[2].action
                == UiAction::OpenExtensionApp {
                    id: "dots".into(),
                    name: "Dots & Boxes".into(),
                }
        );
        assert!(
            grid_tiles[0].rect.x < grid_tiles[1].rect.x
                && grid_tiles[0].rect.y == grid_tiles[1].rect.y,
            "2-column grid must place Sketchpad in col 0 and first extension in col 1"
        );

        // Hit-testing each tile center resolves to its exact UiAction
        assert!(
            app.hit_button(
                grid_tiles[0].rect.x + grid_tiles[0].rect.w / 2,
                grid_tiles[0].rect.y + grid_tiles[0].rect.h / 2,
            ) == Some(UiAction::NewSketchpad)
        );
        assert!(
            app.hit_button(
                grid_tiles[1].rect.x + grid_tiles[1].rect.w / 2,
                grid_tiles[1].rect.y + grid_tiles[1].rect.h / 2,
            ) == Some(UiAction::OpenExtensionApp {
                id: "tictactoe".into(),
                name: "Tic-Tac-Toe".into(),
            })
        );

        // Tapping Tile 0 opens built-in Sketchpad
        let t0 = grid_tiles[0].rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: t0.x + t0.w / 2,
                y: t0.y + t0.h / 2,
            },
            &mut backend,
        )
        .unwrap();
        assert!(matches!(app.screen, Screen::Sketchpad(_)));

        // Verify Screen::App top-bar buttons have zero overlap and clean pen/undo/inflight-clear behavior
        let (tx, rx) = mpsc::channel();
        app.screen = Screen::App(Box::new(AppState {
            id: "tictactoe".into(),
            name: "Tic-Tac-Toe".into(),
            status: "Your move".into(),
            surface: InkSurface::new(vec![make_stroke("board_line", 300.0, 400.0)]),
            unsent_strokes: Vec::new(),
            ink_rx: Some(rx),
        }));
        app.render_screen(Some(95));
        for i in 0..app.buttons.len() {
            for j in (i + 1)..app.buttons.len() {
                assert!(
                    !app.buttons[i].rect.intersects(&app.buttons[j].rect),
                    "Screen::App buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    app.buttons[i].rect,
                    app.buttons[j].rect
                );
            }
        }
        // Verify fixed white background (no Sketchpad dot grid at world origin (0, 96).)
        assert_eq!(
            app.canvas.pixels[(96 * app.layout.w) as usize],
            255,
            "Screen::App must be a plain white fixed page with no Sketchpad dot grid"
        );

        // Draw a new stroke while /ink is in flight, then receive clear=true response:
        // brand-new stroke drawn during flight MUST be preserved alongside strokes_to_add.
        app.handle_event(
            InputEvent::PenDown {
                x: 500.0,
                y: 500.0,
                pressure: 0.8,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(
            InputEvent::PenMove {
                x: 530.0,
                y: 520.0,
                pressure: 0.8,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(InputEvent::PenUp, &mut backend).unwrap();

        let mut ai_stroke = make_stroke("ai_o", 700.0, 700.0);
        ai_stroke.author_is_ai = true;
        tx.send(Ok(AppInkResponse {
            strokes_to_add: vec![ai_stroke],
            clear: true,
            status: "AI played center".into(),
        }))
        .unwrap();
        app.tick_background(&mut backend).unwrap();

        let Screen::App(a) = &app.screen else {
            panic!("expected Screen::App");
        };
        assert_eq!(a.status, "AI played center");
        assert_eq!(
            a.surface.strokes.len(),
            2,
            "clear=true must drop old board_line, keep brand-new inflight user stroke, and append strokes_to_add"
        );
        assert_eq!(a.unsent_strokes.len(), 1);
        assert!(a.surface.strokes.iter().any(|s| s.id == "ai_o"));
        assert!(!a.surface.strokes.iter().any(|s| s.id == "board_line"));

        drop(app);
        // Best-effort cleanup of test temp directory.
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn extension_app_open_pen_quiet_ink_and_reset_roundtrip_over_http() {
        use kainote_hal::headless::HeadlessBackend;
        use kainote_protocol::{AppInkRequest, AppSessionResponse};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let open_hits = Arc::new(AtomicUsize::new(0));
        let ink_hits = Arc::new(AtomicUsize::new(0));
        let reset_hits = Arc::new(AtomicUsize::new(0));
        let recorded_ink_batches: Arc<Mutex<Vec<Vec<Stroke>>>> = Arc::new(Mutex::new(Vec::new()));

        let open_srv = Arc::clone(&open_hits);
        let ink_srv = Arc::clone(&ink_hits);
        let reset_srv = Arc::clone(&reset_hits);
        let batches_srv = Arc::clone(&recorded_ink_batches);

        let srv = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                let open_c = Arc::clone(&open_srv);
                let ink_c = Arc::clone(&ink_srv);
                let reset_c = Arc::clone(&reset_srv);
                let batches_c = Arc::clone(&batches_srv);
                thread::spawn(move || {
                    // Best-effort read timeout on test mock HTTP socket.
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            break;
                        }
                        let req_line = req_line.trim_end();
                        if req_line.is_empty() {
                            continue;
                        }
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_string();
                        let path = parts.next().unwrap_or("").to_string();
                        let mut content_len = 0usize;
                        loop {
                            let mut hdr = String::new();
                            if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = hdr.trim_end();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        if content_len > 0 {
                            reader.read_exact(&mut body).unwrap();
                        }

                        let resp_json = match (method.as_str(), path.as_str()) {
                            ("GET", "/docs") => "[]".to_string(),
                            ("GET", "/apps") => serde_json::to_string(&vec![AppSummary {
                                id: "tictactoe".into(),
                                name: "Tic-Tac-Toe".into(),
                            }])
                            .unwrap(),
                            ("POST", "/apps/tictactoe/open") => {
                                open_c.fetch_add(1, Ordering::Relaxed);
                                let mut grid = make_stroke("grid_h1", 200.0, 300.0);
                                grid.author_is_ai = true;
                                serde_json::to_string(&AppSessionResponse {
                                    strokes: vec![grid],
                                    status: "Your move".into(),
                                })
                                .unwrap()
                            }
                            ("POST", "/apps/tictactoe/ink") => {
                                ink_c.fetch_add(1, Ordering::Relaxed);
                                let parsed: AppInkRequest = serde_json::from_slice(&body).unwrap();
                                batches_c.lock().unwrap().push(parsed.strokes);
                                let mut ai_mark = make_stroke("ai_reply_o", 600.0, 600.0);
                                ai_mark.author_is_ai = true;
                                serde_json::to_string(&AppInkResponse {
                                    strokes_to_add: vec![ai_mark],
                                    clear: false,
                                    status: "Your turn again".into(),
                                })
                                .unwrap()
                            }
                            ("POST", "/apps/tictactoe/reset") => {
                                reset_c.fetch_add(1, Ordering::Relaxed);
                                let mut fresh = make_stroke("fresh_grid", 250.0, 350.0);
                                fresh.author_is_ai = true;
                                serde_json::to_string(&AppSessionResponse {
                                    strokes: vec![fresh],
                                    status: "New game · Your move".into(),
                                })
                                .unwrap()
                            }
                            _ => "{}".to_string(),
                        };

                        let http = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            resp_json.len(),
                            resp_json
                        );
                        if stream.write_all(http.as_bytes()).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let tmp_dir =
            std::env::temp_dir().join(format!("kainote_apps_http_test_{}", Uuid::new_v4()));
        let client = DaemonClient::new(&format!("http://{addr}"), None);
        let mut app = App::new(client);
        app.journal = LocalJournal::open_at(tmp_dir.clone());
        let mut backend = HeadlessBackend::default();

        // 1. Initialize Inbox & select APPS tab -> wait for async GET /apps to populate extension tile
        app.init(&mut backend).unwrap();
        let apps_tab = app
            .buttons
            .iter()
            .find(|b| b.action == UiAction::SelectTab(InboxFilter::Apps))
            .unwrap()
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: apps_tab.x + 20,
                y: apps_tab.y + 20,
            },
            &mut backend,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.apps.is_empty() && Instant::now() < deadline {
            app.tick_background(&mut backend).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.apps.len(), 1);
        app.render_screen(Some(100));

        // 2. Tap the "Tic-Tac-Toe" extension tile -> opens Screen::App via POST /apps/tictactoe/open
        let ext_tile = app
            .buttons
            .iter()
            .find(|b| {
                b.action
                    == UiAction::OpenExtensionApp {
                        id: "tictactoe".into(),
                        name: "Tic-Tac-Toe".into(),
                    }
            })
            .expect("Tic-Tac-Toe tile must be rendered")
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: ext_tile.x + ext_tile.w / 2,
                y: ext_tile.y + ext_tile.h / 2,
            },
            &mut backend,
        )
        .unwrap();
        assert_eq!(open_hits.load(Ordering::Relaxed), 1);
        app.render_screen(Some(100));
        app.flush_canvas(&mut backend, RefreshMode::Crisp).unwrap();

        {
            let Screen::App(a) = &app.screen else {
                panic!("expected Screen::App after tapping extension tile");
            };
            assert_eq!(a.status, "Your move");
            assert_eq!(a.surface.strokes.len(), 1);
        }
        // Verify initial board stroke (200, 300) was rasterized onto the canvas.
        assert!(
            app.canvas.pixels[(300 * app.layout.w + 200) as usize] < 60,
            "initial board stroke from POST /apps/<id>/open must be drawn onto canvas"
        );

        // 3. Draw a pen stroke on Screen::App (`PenDown` -> `PenMove` -> `PenUp`)
        let d0 = app
            .handle_event(
                InputEvent::PenDown {
                    x: 400.0,
                    y: 450.0,
                    pressure: 0.85,
                },
                &mut backend,
            )
            .unwrap();
        let d1 = app
            .handle_event(
                InputEvent::PenMove {
                    x: 440.0,
                    y: 470.0,
                    pressure: 0.85,
                },
                &mut backend,
            )
            .unwrap();
        app.handle_event(InputEvent::PenUp, &mut backend).unwrap();
        assert!(!d0.is_empty() && !d1.is_empty());

        // Before 750ms pen-quiet elapses, tick_background must NOT send /ink yet.
        app.tick_background(&mut backend).unwrap();
        assert_eq!(ink_hits.load(Ordering::Relaxed), 0);

        // Advance past the 750ms pen-quiet window -> sends POST /apps/tictactoe/ink and draws strokes_to_add.
        if let Screen::App(a) = &mut app.screen {
            a.surface.last_pen_activity = Some(Instant::now() - Duration::from_millis(800));
        }
        app.tick_background(&mut backend).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            app.tick_background(&mut backend).unwrap();
            if let Screen::App(a) = &app.screen {
                if a.ink_rx.is_none() && a.status == "Your turn again" {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ink_hits.load(Ordering::Relaxed), 1);
        assert_eq!(recorded_ink_batches.lock().unwrap()[0].len(), 1);

        assert_eq!(
            app.pending_refresh.take(),
            Some(RefreshScope::Full(RefreshMode::Crisp))
        );
        app.render_screen(Some(100));
        app.flush_canvas(&mut backend, RefreshMode::Crisp).unwrap();

        {
            let Screen::App(a) = &app.screen else {
                panic!("expected Screen::App");
            };
            assert_eq!(a.surface.strokes.len(), 3);
            assert_eq!(a.status, "Your turn again");
        }
        // Verify returned AI stroke `ai_reply_o` at (600, 600) was drawn onto the canvas.
        assert!(
            app.canvas.pixels[(600 * app.layout.w + 600) as usize] < 60,
            "AI strokes_to_add from POST /apps/<id>/ink must be drawn onto canvas"
        );

        // 4. Tap NEW -> calls POST /apps/tictactoe/reset, replaces strokes & status.
        let new_btn = app
            .buttons
            .iter()
            .find(|b| b.action == UiAction::ResetExtensionApp)
            .expect("NEW button must exist in Screen::App top bar")
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: new_btn.x + new_btn.w / 2,
                y: new_btn.y + new_btn.h / 2,
            },
            &mut backend,
        )
        .unwrap();
        assert_eq!(reset_hits.load(Ordering::Relaxed), 1);
        {
            let Screen::App(a) = &app.screen else {
                panic!("expected Screen::App");
            };
            assert_eq!(a.surface.strokes.len(), 1);
            assert_eq!(a.surface.strokes[0].id, "fresh_grid");
            assert_eq!(a.status, "New game · Your move");
        }

        // 5. Tap BACK -> returns to Inbox on APPS tab.
        app.render_screen(Some(100));
        let back_btn = app
            .buttons
            .iter()
            .find(|b| b.action == UiAction::CloseApp)
            .expect("BACK button must exist in Screen::App top bar")
            .rect;
        app.handle_event(
            InputEvent::TouchTap {
                x: back_btn.x + back_btn.w / 2,
                y: back_btn.y + back_btn.h / 2,
            },
            &mut backend,
        )
        .unwrap();
        assert!(matches!(app.screen, Screen::Inbox));
        assert_eq!(app.filter, InboxFilter::Apps);

        stop.store(true, Ordering::Relaxed);
        // Wake accept() cleanly so mock server thread exits promptly.
        let _ = std::net::TcpStream::connect(addr);
        // Best-effort join of stopped mock HTTP server thread.
        let _ = srv.join();
        drop(app);
        // Best-effort cleanup of test temp directory.
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn suspend_error_resets_idle_timer_and_wake_ignores_power_bounce() {
        let tmp_dir =
            std::env::temp_dir().join(format!("kainote_suspend_loop_test_{}", Uuid::new_v4()));
        let client = DaemonClient::new("http://127.0.0.1:9", None);
        let mut app = App::new(client);
        app.journal = LocalJournal::open_at(tmp_dir.clone());

        // (a) Idle for 25 minutes (> IDLE_SLEEP_TIMEOUT), then kernel suspend fails with EBUSY:
        //     enter_sleep must reset last_user_input so subsequent idle checks do NOT loop.
        app.last_user_input = Instant::now() - Duration::from_secs(25 * 60);
        assert!(app.last_user_input.elapsed() >= IDLE_SLEEP_TIMEOUT);

        let mut failing_backend = MockSuspendBackend::failing("EBUSY");
        app.enter_sleep(&mut failing_backend).unwrap();
        assert_eq!(failing_backend.suspend_calls, 1);
        assert!(!app.sim_sleeping);
        assert!(app
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("EBUSY")));
        assert!(
            app.last_user_input.elapsed() < IDLE_SLEEP_TIMEOUT,
            "enter_sleep(Err) must reset last_user_input to prevent an infinite FullClear loop"
        );

        // (b) Hardware suspend succeeds (Ok(true)), then an immediate bouncy Power press within
        //     1.2s of wake must be ignored rather than putting the tablet right back to sleep.
        let mut hw_backend = MockSuspendBackend::new(true);
        app.handle_event(
            InputEvent::ButtonPress(PhysicalButton::Power),
            &mut hw_backend,
        )
        .unwrap();
        assert_eq!(hw_backend.suspend_calls, 1);
        assert!(!app.sim_sleeping);
        assert!(app.last_wake.is_some());

        app.handle_event(
            InputEvent::ButtonPress(PhysicalButton::Power),
            &mut hw_backend,
        )
        .unwrap();
        assert_eq!(
            hw_backend.suspend_calls, 1,
            "bouncy Power button press within 1.2s of wake must not re-enter sleep"
        );

        // Once the 1.2s guard window has elapsed, pressing Power sleeps normally again.
        app.last_wake = Some(Instant::now() - Duration::from_millis(1300));
        app.handle_event(
            InputEvent::ButtonPress(PhysicalButton::Power),
            &mut hw_backend,
        )
        .unwrap();
        assert_eq!(hw_backend.suspend_calls, 2);

        drop(app);
        // Best-effort cleanup of test temp directory.
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    /// Feeds one batch of input per loop turn, then closes.
    struct ScriptedBackend {
        batches: std::collections::VecDeque<Vec<InputEvent>>,
        presented: Vec<(Rect, RefreshMode)>,
        open: bool,
    }

    impl PlatformBackend for ScriptedBackend {
        fn present(&mut self, _canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
            self.presented.push((region, mode));
            Ok(())
        }

        fn poll_events(&mut self, out: &mut Vec<InputEvent>) -> Result<()> {
            match self.batches.pop_front() {
                Some(batch) => out.extend(batch),
                None => self.open = false,
            }
            Ok(())
        }

        fn wait_for_events(&mut self, _timeout_ms: i32) {}

        fn is_open(&self) -> bool {
            self.open
        }
    }

    /// Draws one horizontal stroke with `tool` on a sketchpad through `App::run` and returns
    /// the screen updates sent after start-up, plus the app for pixel checks. The scripted
    /// backend never sleeps, so the moves arrive faster than the flush interval and coalesce.
    fn run_stroke(tool: ToolKind) -> (Vec<(Rect, RefreshMode)>, App) {
        let mut app = App::new(DaemonClient::new("http://127.0.0.1:9", None));
        app.journal =
            LocalJournal::open_at(std::env::temp_dir().join(format!("kn_ink_{}", Uuid::new_v4())));
        let mut sketch = make_sketchpad();
        sketch.surface.mode = ActiveMode::Tool(tool);
        app.screen = Screen::Sketchpad(Box::new(sketch));

        let mut batches = std::collections::VecDeque::new();
        batches.push_back(vec![InputEvent::PenDown {
            x: 400.0,
            y: 900.0,
            pressure: 0.5,
        }]);
        for step in 1..=20 {
            batches.push_back(vec![InputEvent::PenMove {
                x: 400.0 + step as f32 * 10.0,
                y: 900.0,
                pressure: 0.5,
            }]);
        }
        batches.push_back(vec![InputEvent::PenUp]);
        let mut backend = ScriptedBackend {
            batches,
            presented: Vec::new(),
            open: true,
        };
        app.run(&mut backend).unwrap();
        // Skip start-up, which ends with one full-screen redraw.
        let after_init = backend
            .presented
            .iter()
            .rposition(|(_, m)| *m == RefreshMode::FullClear)
            .map_or(0, |i| i + 1);
        (backend.presented[after_init..].to_vec(), app)
    }

    #[test]
    fn pencil_shows_black_while_drawing_then_one_gray_repaint_on_pen_up() {
        let (presented, app) = run_stroke(ToolKind::Pencil);
        let (last_rect, last_mode) = *presented.last().unwrap();
        assert_eq!(last_mode, RefreshMode::FastUi, "{presented:?}");
        assert!(presented[..presented.len() - 1]
            .iter()
            .all(|(_, m)| *m == RefreshMode::FastInk));
        // The gray repaint covers the whole stroke, from x=400 to x=600.
        assert!(
            last_rect.x <= 400 && last_rect.right() >= 600,
            "{last_rect:?}"
        );
        assert!(last_rect.y <= 900 && last_rect.bottom() >= 900);
        // After it, the line is the pencil's gray, with no black preview ink left.
        let mut gray = 0;
        for y in 895..906 {
            for x in 420..580 {
                let v = app.canvas.get_pixel(x, y);
                assert_ne!(
                    v,
                    kainote_hal::canvas::PREVIEW_INK,
                    "preview ink left at ({x},{y})"
                );
                if v < 255 {
                    gray += 1;
                }
            }
        }
        assert!(gray > 200, "only {gray} pencil pixels");
    }

    #[test]
    fn highlighter_shows_a_fast_dotted_preview_then_one_gray_repaint_on_pen_up() {
        let (presented, app) = run_stroke(ToolKind::Highlighter);
        let (last_rect, last_mode) = *presented.last().unwrap();
        assert_eq!(last_mode, RefreshMode::FastUi, "{presented:?}");
        assert!(presented[..presented.len() - 1]
            .iter()
            .all(|(_, m)| *m == RefreshMode::FastInk));
        assert!(
            last_rect.x <= 400 && last_rect.right() >= 600,
            "{last_rect:?}"
        );
        // After the repaint the stroke is the light tint, with no black preview dots left.
        for y in 896..905 {
            for x in 420..580 {
                let v = app.canvas.get_pixel(x, y);
                assert!(v > 100, "pixel ({x},{y}) is {v}");
            }
        }
        assert_eq!(app.canvas.get_pixel(501, 901), 198);
    }

    #[test]
    fn pen_ink_stays_black_and_white_with_no_extra_refresh() {
        let (presented, _app) = run_stroke(ToolKind::Pen);
        assert!(!presented.is_empty());
        assert!(
            presented.iter().all(|(_, m)| *m == RefreshMode::FastInk),
            "{presented:?}"
        );
    }

    fn assert_no_button_overlaps(label: &str, buttons: &[UiButton], w: u32, h: u32) {
        for (i, b) in buttons.iter().enumerate() {
            assert!(
                b.rect.right() <= w && b.rect.bottom() <= h,
                "{label} button {i} ({:?}) exceeds {w}x{h} viewport",
                b.rect
            );
            for (j, other) in buttons.iter().enumerate().skip(i + 1) {
                assert!(
                    !b.rect.intersects(&other.rect),
                    "{label} buttons {i} ({:?}) and {j} ({:?}) overlap!",
                    b.rect,
                    other.rect
                );
            }
        }
    }

    fn make_pw3_manifest(page_count: usize) -> DocManifest {
        use kainote_protocol::PageMeta;
        let p = DeviceProfile::KINDLE_PW3;
        let mut summary = make_doc("doc-pw3", DocCategory::Reading, DocStatus::Unread, false);
        summary.title = "Kindle Paperwhite 3 Viewport Layout & Capacitive Ink Test Document".into();
        summary.source = Some("essays".into());
        summary.author = Some("Kainote".into());
        summary.page_count = page_count;
        summary.reply_count = 1;
        DocManifest {
            summary,
            pages: (0..page_count)
                .map(|idx| PageMeta {
                    index: idx,
                    width: p.width,
                    height: p.height,
                    margin_divider_x: p.margin_divider_x,
                    blocks: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn pw3_compact_ui_layouts_have_zero_button_overlap_and_touch_controls() {
        let tmp_dir = std::env::temp_dir().join(format!("kainote_pw3_layout_{}", Uuid::new_v4()));
        let client =
            DaemonClient::new_with_profile("http://127.0.0.1:9", None, DeviceProfile::KINDLE_PW3);
        let mut app = App::new_with_profile(client, DeviceProfile::KINDLE_PW3);
        app.journal = LocalJournal::open_at(tmp_dir.clone());
        assert_eq!(app.canvas.width, 1072);
        assert_eq!(app.canvas.height, 1448);

        let manifest = make_pw3_manifest(5);
        app.docs = vec![
            manifest.summary.clone(),
            make_doc(
                "doc-pw3-arch",
                DocCategory::Reading,
                DocStatus::Archived,
                true,
            ),
        ];
        app.apps = vec![AppSummary {
            id: "tictactoe".into(),
            name: "Tic-Tac-Toe".into(),
        }];

        // Inbox (All, Archive, Apps)
        for tab in [InboxFilter::All, InboxFilter::Archive, InboxFilter::Apps] {
            app.filter = tab;
            app.screen = Screen::Inbox;
            app.render_screen(Some(88));
            assert_no_button_overlaps(&format!("PW3 Inbox {tab:?}"), &app.buttons, 1072, 1448);
            assert!(app
                .buttons
                .iter()
                .any(|b| b.action == UiAction::CycleFrontlight));
            assert!(app
                .buttons
                .iter()
                .any(|b| b.action == UiAction::ExitToSystem));
        }

        // Reader (rail open, zoomed + replies, and collapsed)
        let mut reader = ReaderState::new_for_test(manifest, DeviceProfile::KINDLE_PW3);
        reader.zoom = 1.6;
        reader.replies.push(InlineReply {
            id: "rep1".into(),
            page: 0,
            anchor_id: None,
            stroke_ids: Vec::new(),
            placement: Rect::new(600, 200, 200, 100),
            handwriting_summary: None,
            reply_text: "Reply".into(),
            provider: "LOCAL".into(),
            created_at: "now".into(),
        });
        app.screen = Screen::Reader(Box::new(reader));
        app.render_screen(Some(88));
        assert_no_button_overlaps("PW3 Reader expanded", &app.buttons, 1072, 1448);
        assert!(app
            .buttons
            .iter()
            .any(|b| b.action == UiAction::ToggleTouchDraw));
        assert!(app
            .buttons
            .iter()
            .any(|b| b.action == UiAction::CycleFrontlight));

        if let Screen::Reader(r) = &mut app.screen {
            r.rail_open = false;
        }
        app.render_screen(Some(88));
        assert_no_button_overlaps("PW3 Reader collapsed", &app.buttons, 1072, 1448);
        assert!(app
            .buttons
            .iter()
            .any(|b| b.action == UiAction::ToggleTouchDraw));

        // Sketchpad (rail open with replies, and collapsed)
        let mut sk = make_sketchpad();
        sk.replies.push(InlineReply {
            id: "r1".into(),
            page: 0,
            anchor_id: None,
            stroke_ids: Vec::new(),
            placement: Rect::new(500, 200, 180, 90),
            handwriting_summary: None,
            reply_text: "Hi".into(),
            provider: "LOCAL".into(),
            created_at: "now".into(),
        });
        app.screen = Screen::Sketchpad(Box::new(sk));
        app.render_screen(Some(88));
        assert_no_button_overlaps("PW3 Sketchpad expanded", &app.buttons, 1072, 1448);
        assert!(app
            .buttons
            .iter()
            .any(|b| b.action == UiAction::ToggleTouchDraw));

        if let Screen::Sketchpad(s) = &mut app.screen {
            s.rail_open = false;
        }
        app.render_screen(Some(88));
        assert_no_button_overlaps("PW3 Sketchpad collapsed", &app.buttons, 1072, 1448);

        // Extension App
        app.screen = Screen::App(Box::new(AppState {
            id: "tictactoe".into(),
            name: "Tic-Tac-Toe".into(),
            status: "Your move".into(),
            surface: InkSurface::new(Vec::new()),
            unsent_strokes: Vec::new(),
            ink_rx: None,
        }));
        app.render_screen(Some(88));
        assert_no_button_overlaps("PW3 App", &app.buttons, 1072, 1448);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn pw3_touch_read_vs_draw_mode_frontlight_and_pen_cancel_behavior() {
        use kainote_hal::headless::HeadlessBackend;

        let tmp_dir = std::env::temp_dir().join(format!("kainote_pw3_draw_{}", Uuid::new_v4()));
        let client =
            DaemonClient::new_with_profile("http://127.0.0.1:9", None, DeviceProfile::KINDLE_PW3);
        let mut app = App::new_with_profile(client, DeviceProfile::KINDLE_PW3);
        app.journal = LocalJournal::open_at(tmp_dir.clone());
        let mut backend = HeadlessBackend::with_profile(DeviceProfile::KINDLE_PW3);

        // Frontlight starts at 40% and cycles [0, 15, 35, 60, 85].
        assert_eq!(backend.frontlight_percent(), Some(40));
        app.trigger_action(UiAction::CycleFrontlight, &mut backend)
            .unwrap();
        assert_eq!(backend.frontlight_percent(), Some(60));
        app.trigger_action(UiAction::CycleFrontlight, &mut backend)
            .unwrap();
        assert_eq!(backend.frontlight_percent(), Some(85));
        app.trigger_action(UiAction::CycleFrontlight, &mut backend)
            .unwrap();
        assert_eq!(backend.frontlight_percent(), Some(0));
        app.trigger_action(UiAction::CycleFrontlight, &mut backend)
            .unwrap();
        assert_eq!(backend.frontlight_percent(), Some(15));

        // Open Reader in default Read mode.
        let mut reader = ReaderState::new_for_test(make_pw3_manifest(4), DeviceProfile::KINDLE_PW3);
        reader.rail_open = false;
        app.screen = Screen::Reader(Box::new(reader));
        app.sync_touch_mode(&mut backend);
        assert!(!app.reader_draw_mode);
        assert!(!backend.touch_draw_mode);

        // Left swipe in Read mode turns to next page; right-edge tap advances again.
        app.handle_event(
            InputEvent::TouchPan {
                dx: -110.0,
                dy: 4.0,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(InputEvent::TouchGestureEnd, &mut backend)
            .unwrap();
        if let Screen::Reader(r) = &app.screen {
            assert_eq!(r.page_idx, 1);
        } else {
            panic!("expected Reader");
        }
        app.handle_event(InputEvent::TouchTap { x: 960, y: 700 }, &mut backend)
            .unwrap();
        if let Screen::Reader(r) = &app.screen {
            assert_eq!(r.page_idx, 2);
        }

        // Toggle Draw mode -> backend enters touch_draw_mode = true, PenDown/Move/Up creates stroke.
        app.handle_event(InputEvent::ToggleTouchDraw, &mut backend)
            .unwrap();
        assert!(app.reader_draw_mode);
        assert!(backend.touch_draw_mode);

        app.handle_event(
            InputEvent::PenDown {
                x: 240.0,
                y: 420.0,
                pressure: 0.7,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(
            InputEvent::PenMove {
                x: 340.0,
                y: 460.0,
                pressure: 0.75,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(InputEvent::PenUp, &mut backend).unwrap();
        if let Screen::Reader(r) = &app.screen {
            assert_eq!(r.strokes.len(), 1);
        }

        // PenCancel mid-stroke (e.g. second finger arrived for pinch-zoom) drops active stroke cleanly.
        app.handle_event(
            InputEvent::PenDown {
                x: 300.0,
                y: 520.0,
                pressure: 0.7,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(
            InputEvent::PenMove {
                x: 320.0,
                y: 540.0,
                pressure: 0.7,
            },
            &mut backend,
        )
        .unwrap();
        app.handle_event(InputEvent::PenCancel, &mut backend)
            .unwrap();
        if let Screen::Reader(r) = &app.screen {
            assert!(r.active_stroke.is_none());
            assert_eq!(
                r.strokes.len(),
                1,
                "PenCancel must discard aborted stroke without committing it"
            );
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

pub mod auth;
pub mod rle;

use serde::{Deserialize, Serialize};

/// Default reMarkable 1 portrait display dimensions (10.3" 226 DPI Carta).
pub const DISPLAY_WIDTH: u32 = 1404;
pub const DISPLAY_HEIGHT: u32 = 1872;

/// Default companion daemon port.
pub const DEFAULT_PORT: u16 = 8787;

/// Wire protocol version between `kainote-daemon` and `kainote-device`.
pub const PROTOCOL_VERSION: u32 = 2;

/// X coordinate separating main document text from the right-hand handwritten note & reply margin.
pub const MARGIN_DIVIDER_X: u32 = 956;

/// Supported e-ink device families.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceId {
    #[default]
    Rm1,
    Rm2,
    #[serde(alias = "pw3", alias = "kindle-pw3")]
    KindlePw3,
}

impl DeviceId {
    pub const fn as_str(self) -> &'static str {
        match self {
            DeviceId::Rm1 => "rm1",
            DeviceId::Rm2 => "rm2",
            DeviceId::KindlePw3 => "pw3",
        }
    }

    pub fn from_str_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rm1" | "remarkable1" | "remarkable-1" => Some(DeviceId::Rm1),
            "rm2" | "remarkable2" | "remarkable-2" => Some(DeviceId::Rm2),
            "pw3" | "kindle_pw3" | "kindle-pw3" | "kindle" => Some(DeviceId::KindlePw3),
            _ => None,
        }
    }

    pub const fn profile(self) -> DeviceProfile {
        DeviceProfile::for_id(self)
    }
}

/// How documents use horizontal page width on a given screen size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginLayout {
    /// 10.3" page with generous editorial margins and room for margin annotations.
    WideWithMargin,
    /// 6" compact screen using full width with narrow gutters to maximize reading measure.
    CompactFullWidth,
}

/// Hardware dimensions and capabilities for a target e-ink device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub id: DeviceId,
    pub width: u32,
    pub height: u32,
    pub dpi: u16,
    pub has_emr_stylus: bool,
    pub has_frontlight: bool,
    pub has_physical_nav_buttons: bool,
    pub has_power_button: bool,
    pub margin_layout: MarginLayout,
    pub margin_divider_x: u32,
}

impl Default for DeviceProfile {
    fn default() -> Self {
        Self::RM1
    }
}

impl DeviceProfile {
    pub const RM1: Self = Self {
        id: DeviceId::Rm1,
        width: DISPLAY_WIDTH,
        height: DISPLAY_HEIGHT,
        dpi: 226,
        has_emr_stylus: true,
        has_frontlight: false,
        has_physical_nav_buttons: true,
        has_power_button: true,
        margin_layout: MarginLayout::WideWithMargin,
        margin_divider_x: MARGIN_DIVIDER_X,
    };

    pub const RM2: Self = Self {
        id: DeviceId::Rm2,
        width: DISPLAY_WIDTH,
        height: DISPLAY_HEIGHT,
        dpi: 226,
        has_emr_stylus: true,
        has_frontlight: false,
        has_physical_nav_buttons: false,
        has_power_button: true,
        margin_layout: MarginLayout::WideWithMargin,
        margin_divider_x: MARGIN_DIVIDER_X,
    };

    pub const KINDLE_PW3: Self = Self {
        id: DeviceId::KindlePw3,
        width: 1072,
        height: 1448,
        dpi: 300,
        has_emr_stylus: false,
        has_frontlight: true,
        has_physical_nav_buttons: false,
        has_power_button: true,
        margin_layout: MarginLayout::CompactFullWidth,
        margin_divider_x: 730,
    };

    pub const fn for_id(id: DeviceId) -> Self {
        match id {
            DeviceId::Rm1 => Self::RM1,
            DeviceId::Rm2 => Self::RM2,
            DeviceId::KindlePw3 => Self::KINDLE_PW3,
        }
    }

    pub const fn name(self) -> &'static str {
        match self.id {
            DeviceId::Rm1 => "reMarkable 1",
            DeviceId::Rm2 => "reMarkable 2",
            DeviceId::KindlePw3 => "Kindle Paperwhite 3",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self.id {
            DeviceId::Rm1 => "RM1",
            DeviceId::Rm2 => "RM2",
            DeviceId::KindlePw3 => "PW3",
        }
    }

    pub const fn expected_pixels(self) -> usize {
        (self.width as usize) * (self.height as usize)
    }

    pub const fn is_compact(self) -> bool {
        self.width < 1200 || self.height < 1600
    }
}

/// High-level Inbox tabs for organizing reading & agentic review content.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocCategory {
    /// Plans, design docs, and notes pushed by coding/research agents.
    #[default]
    Plan,
    /// Curated reading items (bookmarks, X brief, engineering blogs, arXiv papers).
    #[serde(alias = "x_feed", alias = "article")]
    Reading,
    /// Freeform dot-grid sketchpads.
    Sketch,
    /// "What I learnt" summaries written when a document is exported.
    Notes,
}

impl DocCategory {
    pub fn badge(&self) -> &'static str {
        match self {
            DocCategory::Plan => "PLAN",
            DocCategory::Reading => "READING",
            DocCategory::Sketch => "SKETCH",
            DocCategory::Notes => "NOTES",
        }
    }

    pub fn tab_label(&self) -> &'static str {
        match self {
            DocCategory::Plan => "PLANS",
            DocCategory::Reading => "READING",
            DocCategory::Sketch => "SKETCH",
            DocCategory::Notes => "NOTES",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocKind {
    Markdown,
    PlainText,
    Sketch,
}

impl DocKind {
    pub fn label(&self) -> &'static str {
        match self {
            DocKind::Markdown => "MD",
            DocKind::PlainText => "TXT",
            DocKind::Sketch => "SKETCH",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocStatus {
    Unread,
    Reading,
    Annotated,
    Archived,
}

impl DocStatus {
    pub fn label(&self) -> &'static str {
        match self {
            DocStatus::Unread => "NEW",
            DocStatus::Reading => "READING",
            DocStatus::Annotated => "NOTES",
            DocStatus::Archived => "ARCHIVED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StampKind {
    Question,
    Important,
    Bookmark,
    FollowUp,
}

impl StampKind {
    pub fn short_label(&self) -> &'static str {
        match self {
            StampKind::Question => "?",
            StampKind::Important => "!",
            StampKind::Bookmark => "*",
            StampKind::FollowUp => "->",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            StampKind::Question => "Question",
            StampKind::Important => "Key Point",
            StampKind::Bookmark => "Bookmark",
            StampKind::FollowUp => "Follow-up",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn contains(&self, px: u32, py: u32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Rect::new(x1, y1, x2 - x1, y2 - y1)
    }

    pub fn expand(&self, pad: u32, max_w: u32, max_h: u32) -> Rect {
        let x1 = self.x.saturating_sub(pad);
        let y1 = self.y.saturating_sub(pad);
        let x2 = self.right().saturating_add(pad).min(max_w);
        let y2 = self.bottom().saturating_add(pad).min(max_h);
        Rect::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
    }

    pub fn vertical_overlap(&self, other: &Rect) -> u32 {
        let top = self.y.max(other.y);
        let bot = self.bottom().min(other.bottom());
        bot.saturating_sub(top)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Heading(u8),
    Paragraph,
    CodeBlock,
    ListItem,
    BlockQuote,
    Rule,
    Figure,
    Table,
    Math,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockAnchor {
    pub id: String,
    pub page: usize,
    pub kind: BlockKind,
    /// Bounding box of the rendered content block on the page.
    pub bbox: Rect,
    /// Dedicated right-margin region vertically aligned with this block.
    pub margin_bbox: Rect,
    /// Original file path or URL, if known.
    pub source_file: Option<String>,
    /// 1-indexed inclusive line range in the source file, if known.
    pub source_lines: Option<(usize, usize)>,
    /// Plain-text excerpt of this block for AI context and review export.
    pub text_excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMeta {
    pub index: usize,
    pub width: u32,
    pub height: u32,
    pub margin_divider_x: u32,
    pub blocks: Vec<BlockAnchor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSummary {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub category: DocCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub kind: DocKind,
    pub status: DocStatus,
    pub page_count: usize,
    pub created_at: String,
    pub updated_at: String,
    pub source_path: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    pub annotation_count: usize,
    #[serde(default)]
    pub reply_count: usize,
    #[serde(default)]
    pub archived: bool,
    /// Page the reader was last on (0-based), so a document reopens where it was left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_page: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocManifest {
    pub summary: DocSummary,
    pub pages: Vec<PageMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Pen,
    Pencil,
    Highlighter,
    Eraser,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StrokePoint {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stroke {
    pub id: String,
    pub page: usize,
    pub tool: ToolKind,
    pub width: f32,
    pub points: Vec<StrokePoint>,
    pub timestamp_ms: u64,
    /// True when this stroke was drawn directly onto the Sketchpad canvas by AI.
    #[serde(default)]
    pub author_is_ai: bool,
}

impl Stroke {
    /// Unclamped `(min_x, min_y, max_x, max_y)` in infinite world coordinates (for Sketchpad).
    pub fn world_bounds(&self) -> Option<(f32, f32, f32, f32)> {
        if self.points.is_empty() {
            return None;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let pad = (self.width * 0.6).max(2.0);
        for p in &self.points {
            min_x = min_x.min(p.x - pad);
            min_y = min_y.min(p.y - pad);
            max_x = max_x.max(p.x + pad);
            max_y = max_y.max(p.y + pad);
        }
        Some((min_x, min_y, max_x, max_y))
    }

    pub fn bounds(&self) -> Option<Rect> {
        self.bounds_for(DISPLAY_WIDTH, DISPLAY_HEIGHT)
    }

    pub fn bounds_for(&self, max_w: u32, max_h: u32) -> Option<Rect> {
        if self.points.is_empty() {
            return None;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let pad = (self.width * 0.6).max(2.0);
        for p in &self.points {
            min_x = min_x.min(p.x - pad);
            min_y = min_y.min(p.y - pad);
            max_x = max_x.max(p.x + pad);
            max_y = max_y.max(p.y + pad);
        }
        let x1 = min_x.max(0.0).floor() as u32;
        let y1 = min_y.max(0.0).floor() as u32;
        let x2 = max_x.min(max_w as f32).ceil() as u32;
        let y2 = max_y.min(max_h as f32).ceil() as u32;
        Some(Rect::new(
            x1,
            y1,
            x2.saturating_sub(x1).max(1),
            y2.saturating_sub(y1).max(1),
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stamp {
    pub id: String,
    pub page: usize,
    pub kind: StampKind,
    pub x: u32,
    pub y: u32,
    pub timestamp_ms: u64,
}

impl Stamp {
    pub fn bounds(&self) -> Rect {
        let half = 26u32;
        let x = self.x.saturating_sub(half);
        let y = self.y.saturating_sub(half);
        Rect::new(x, y, half * 2, half * 2)
    }
}

/// A real-time AI reply rendered directly in the margin right below the user's handwriting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineReply {
    pub id: String,
    pub page: usize,
    pub anchor_id: Option<String>,
    pub stroke_ids: Vec<String>,
    /// Box on the 1404x1872 canvas where the device renders this reply card.
    pub placement: Rect,
    /// Optional short transcription of the user's handwritten note.
    pub handwriting_summary: Option<String>,
    /// Concise typeset reply shown right on the e-ink page.
    pub reply_text: String,
    /// Provider badge (e.g. "CLAUDE", "GEMINI", "GROK", "LOCAL").
    pub provider: String,
    pub created_at: String,
    /// Follow-up exchanges: the user's handwritten replies and the AI's answers, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thread: Vec<ThreadTurn>,
    /// Words of the AI's answers the user highlighted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<ReplyHighlight>,
}

impl InlineReply {
    /// The AI text of one answer in this reply: `None` is the first answer, `Some(i)` is
    /// `thread[i]`.
    pub fn answer_text(&self, turn: Option<usize>) -> Option<&str> {
        match turn {
            None => Some(&self.reply_text),
            Some(i) => self.thread.get(i).map(|t| t.reply_text.as_str()),
        }
    }

    /// True when the reply sits on a side-notes sheet rather than a page of the document.
    pub fn is_notes(&self) -> bool {
        is_notes_page(self.page)
    }

    /// The highlighted passages of each answer, in order, as text (adjacent words joined).
    /// Each item is `(turn, passage)`.
    pub fn highlighted_passages(&self) -> Vec<(Option<usize>, String)> {
        let mut out = Vec::new();
        let turns = std::iter::once(None).chain((0..self.thread.len()).map(Some));
        for turn in turns {
            let Some(text) = self.answer_text(turn) else {
                continue;
            };
            let words: Vec<&str> = text.split_whitespace().collect();
            let mut marked = vec![false; words.len()];
            for h in self.highlights.iter().filter(|h| h.turn == turn) {
                for m in marked
                    .iter_mut()
                    .take(h.end_word.min(words.len()))
                    .skip(h.start_word)
                {
                    *m = true;
                }
            }
            let mut i = 0;
            while i < words.len() {
                if !marked[i] {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < words.len() && marked[i] {
                    i += 1;
                }
                out.push((turn, words[start..i].join(" ")));
            }
        }
        out
    }
}

/// One follow-up under an AI reply: what the user wrote back, and the AI's answer to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadTurn {
    pub id: String,
    /// The user's handwriting, in the coordinates of the reply box it was written in.
    #[serde(default)]
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub box_w: u32,
    #[serde(default)]
    pub box_h: u32,
    /// The AI's reading of the user's handwriting.
    #[serde(default)]
    pub user_text: Option<String>,
    pub reply_text: String,
    pub provider: String,
    pub created_at: String,
}

/// A run of highlighted words `[start_word, end_word)` in one answer of a reply. Words are the
/// answer text split on whitespace. `turn` is `None` for the first answer, `Some(i)` for
/// `thread[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyHighlight {
    #[serde(default)]
    pub turn: Option<usize>,
    pub start_word: usize,
    pub end_word: usize,
}

/// Normalises highlight runs: drops empty ones, merges overlapping or touching runs of the
/// same answer, and sorts them.
pub fn normalize_highlights(hs: &[ReplyHighlight]) -> Vec<ReplyHighlight> {
    let mut v: Vec<ReplyHighlight> = hs
        .iter()
        .copied()
        .filter(|h| h.end_word > h.start_word)
        .collect();
    v.sort_by_key(|h| (h.turn.map_or(0, |t| t + 1), h.start_word, h.end_word));
    let mut out: Vec<ReplyHighlight> = Vec::with_capacity(v.len());
    for h in v {
        match out.last_mut() {
            Some(last) if last.turn == h.turn && h.start_word <= last.end_word => {
                last.end_word = last.end_word.max(h.end_word);
            }
            _ => out.push(h),
        }
    }
    out
}

/// Side notes live on sheets numbered from this page index up, so they travel with the
/// document's ink (autosave, journal, undo) without ever matching a real page.
pub const NOTES_PAGE_BASE: usize = 1 << 20;

pub const fn is_notes_page(page: usize) -> bool {
    page >= NOTES_PAGE_BASE
}

/// Page index of notes sheet `sheet` (0-based).
pub const fn notes_page(sheet: usize) -> usize {
    NOTES_PAGE_BASE + sheet
}

/// Notes sheet number (0-based) of a notes page index.
pub const fn notes_sheet(page: usize) -> usize {
    page.saturating_sub(NOTES_PAGE_BASE)
}

/// Extra context when the question was written on a notes sheet instead of on a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesAskContext {
    /// The page the user was reading when they asked (0-based).
    pub reading_page: usize,
    /// Size of the notes sheet the strokes are drawn on.
    pub sheet_w: u32,
    pub sheet_h: u32,
}

/// `POST /docs/{id}/replies/{reply_id}/thread`: the user wrote a reply to an AI answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadReplyRequest {
    /// Handwriting in reply-box coordinates.
    pub strokes: Vec<Stroke>,
    pub box_w: u32,
    pub box_h: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

/// `POST /docs/{id}/replies/{reply_id}/highlights`: replaces the reply's highlights.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplyHighlightsRequest {
    pub highlights: Vec<ReplyHighlight>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskInlineRequest {
    pub doc_id: String,
    pub page: usize,
    /// Fresh handwritten strokes that triggered this inline question/comment.
    pub new_strokes: Vec<Stroke>,
    /// All strokes currently on this page (for accurate visual context crop).
    pub all_page_strokes: Vec<Stroke>,
    /// Existing inline replies on this page (for multi-turn conversation & non-overlapping placement).
    pub existing_replies: Vec<InlineReply>,
    /// Target device profile that captured these coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
    /// Set when `page` is a notes sheet (see `NOTES_PAGE_BASE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<NotesAskContext>,
}

/// Ask AI about a page of a book in the stock Kindle reader (Kindle overlay). The Kindle sends
/// the clean page image, since the daemon has no copy of the book.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayAskRequest {
    pub width: u32,
    pub height: u32,
    /// Grayscale PNG of the page as the reader drew it (without overlay ink), base64.
    pub page_png_base64: String,
    /// The handwriting being asked about (written since the last answer on this page).
    pub question_strokes: Vec<Stroke>,
    /// All overlay ink on the page, for context.
    pub all_strokes: Vec<Stroke>,
    /// Earlier answers on this page (for follow-up questions).
    #[serde(default)]
    pub prior_replies: Vec<InlineReply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayAskResponse {
    /// Short transcription of the handwritten question, if the AI gave one.
    pub handwriting_summary: Option<String>,
    pub reply_text: String,
    /// Provider badge (e.g. "CLAUDE").
    pub provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskInlineResponse {
    /// Immediately returned reply (when answered synchronously via CLI hook or API), if any.
    pub reply: Option<InlineReply>,
    /// Queued question ID when waiting for an independent external agent to push the reply.
    pub pending_question_id: Option<String>,
    /// Suggested placeholder rectangle in the margin while waiting for the agent.
    pub pending_rect: Option<Rect>,
}

/// A handwritten margin question/comment waiting for an independent AI agent to answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingQuestion {
    pub id: String,
    pub doc_id: String,
    pub doc_title: String,
    pub page: usize,
    pub anchor_id: Option<String>,
    pub anchor_text: Option<String>,
    pub source_file: Option<String>,
    pub source_url: Option<String>,
    pub stroke_ids: Vec<String>,
    pub stroke_bounds: Rect,
    /// Absolute path on disk to the high-contrast crimson-ink crop PNG for the agent to inspect.
    pub crop_image_path: String,
    /// Prior inline replies on this page for multi-turn margin context.
    pub prior_replies: Vec<InlineReply>,
    pub created_at: String,
    /// Target device profile for margin placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

/// Request sent by an independent agent to post an inline reply to a pending question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentReplyRequest {
    pub reply_text: String,
    /// Badge shown in the margin card header (e.g. "AGENT", "CLAUDE", "GEMINI", "GROK").
    #[serde(default)]
    pub agent: Option<String>,
    /// Optional short transcription of the user's handwriting.
    #[serde(default)]
    pub handwriting_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewSubmission {
    pub doc_id: String,
    pub strokes: Vec<Stroke>,
    pub stamps: Vec<Stamp>,
    #[serde(default)]
    pub replies: Vec<InlineReply>,
    pub submitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotatedItem {
    pub index: usize,
    pub page: usize,
    pub anchor: Option<BlockAnchor>,
    pub stamps: Vec<StampKind>,
    pub stroke_count: usize,
    pub in_margin: bool,
    pub over_text: bool,
    pub crop_rect: Rect,
    pub crop_image_file: String,
    pub replies: Vec<InlineReply>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewExport {
    pub doc_id: String,
    pub title: String,
    pub submitted_at: String,
    pub review_markdown_path: String,
    pub items: Vec<AnnotatedItem>,
    /// Side-notes sheets with ink or AI answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<NotesSheetExport>,
}

/// One side-notes sheet in an export: an image of the handwriting and the AI answers to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotesSheetExport {
    /// 0-based sheet number.
    pub sheet: usize,
    pub stroke_count: usize,
    /// Image of the sheet, relative to the review directory (`None` when it has no ink).
    pub image_file: Option<String>,
    pub replies: Vec<InlineReply>,
}

impl ReviewExport {
    /// Every AI reply in the export, page replies first, then notes replies.
    pub fn all_replies(&self) -> impl Iterator<Item = &InlineReply> {
        self.items
            .iter()
            .flat_map(|i| i.replies.iter())
            .chain(self.notes.iter().flat_map(|n| n.replies.iter()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushDocRequest {
    pub title: String,
    #[serde(default)]
    pub category: DocCategory,
    #[serde(default)]
    pub source: Option<String>,
    pub kind: DocKind,
    pub content: String,
    pub source_path: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushDocResponse {
    pub id: String,
    pub page_count: usize,
    pub summary: DocSummary,
}

/// Request from an unlimited Sketchpad asking AI to respond by drawing strokes directly on the canvas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SketchAskRequest {
    pub doc_id: String,
    /// Current camera top-left and dimensions in unbounded world coordinates.
    pub view_x: f32,
    pub view_y: f32,
    pub view_w: f32,
    pub view_h: f32,
    /// All strokes currently on the Sketchpad (both user strokes and prior AI strokes).
    pub strokes: Vec<Stroke>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SketchAskResponse {
    /// Immediately returned AI strokes (when AI chose to sketch on canvas), if any.
    pub ai_strokes: Vec<Stroke>,
    /// Immediately returned AI overlay reply card (when AI judged a text overlay is better than sketching), if any.
    #[serde(default)]
    pub reply: Option<InlineReply>,
    /// Background task ID to poll when answered asynchronously via local CLI (`claude`, `gemini`, `codex`).
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SketchTaskStatus {
    pub task_id: String,
    pub done: bool,
    pub ai_strokes: Vec<Stroke>,
    #[serde(default)]
    pub reply: Option<InlineReply>,
    pub error: Option<String>,
}

/// Lightweight non-exporting ink & stamp autosave payload (preserves existing daemon AI replies!).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutosaveRequest {
    pub doc_id: String,
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub stamps: Vec<Stamp>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveDocRequest {
    pub archived: bool,
}

/// `POST /docs/{id}/position`: remember the page the reader is on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingPositionRequest {
    pub page: usize,
}

/// `POST /docs/{id}/search`: full-text search inside one document. Either `query` is typed
/// text, or `strokes` is handwriting the daemon reads into a query first.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocSearchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strokes: Vec<Stroke>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocSearchHit {
    /// 0-based page index.
    pub page: usize,
    /// Nearest heading above the match ("" when there is none).
    pub section: String,
    /// A short excerpt around the match.
    pub snippet: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocSearchResponse {
    /// The query that was searched (the handwriting as read, when strokes were sent).
    pub query: String,
    /// Matches in reading order, capped at `MAX_SEARCH_HITS`.
    pub hits: Vec<DocSearchHit>,
    /// Number of matching blocks before the cap.
    pub total: usize,
}

pub const MAX_SEARCH_HITS: usize = 200;

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    #[serde(default)]
    pub server_time: i64,
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSummary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSessionResponse {
    pub strokes: Vec<Stroke>,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInkRequest {
    pub strokes: Vec<Stroke>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInkResponse {
    #[serde(default)]
    pub strokes_to_add: Vec<Stroke>,
    #[serde(default)]
    pub clear: bool,
    #[serde(default)]
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_operations_work() {
        let a = Rect::new(10, 20, 100, 50);
        let b = Rect::new(50, 40, 100, 50);
        assert!(a.intersects(&b));
        assert_eq!(a.union(&b), Rect::new(10, 20, 140, 70));
        assert_eq!(a.vertical_overlap(&b), 30);
    }

    #[test]
    fn stroke_bounds_computes_padded_rect() {
        let s = Stroke {
            id: "s1".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 4.0,
            points: vec![
                StrokePoint {
                    x: 100.0,
                    y: 200.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 150.0,
                    y: 240.0,
                    pressure: 0.9,
                },
            ],
            timestamp_ms: 1,
            author_is_ai: false,
        };
        let b = s.bounds().unwrap();
        assert!(b.x <= 98 && b.y <= 198);
        assert!(b.right() >= 152 && b.bottom() >= 242);
    }

    #[test]
    fn doc_category_reading_aliases_and_serialization() {
        let from_x: DocCategory = serde_json::from_str(r#""x_feed""#).unwrap();
        let from_article: DocCategory = serde_json::from_str(r#""article""#).unwrap();
        let from_reading: DocCategory = serde_json::from_str(r#""reading""#).unwrap();
        assert_eq!(from_x, DocCategory::Reading);
        assert_eq!(from_article, DocCategory::Reading);
        assert_eq!(from_reading, DocCategory::Reading);
        assert_eq!(
            serde_json::to_string(&DocCategory::Reading).unwrap(),
            r#""reading""#
        );
        assert_eq!(DocCategory::Reading.badge(), "READING");
        assert_eq!(DocCategory::Reading.tab_label(), "READING");
    }

    #[test]
    fn doc_summary_source_defaults_to_none_and_roundtrips() {
        let legacy_json = r#"{
            "id": "doc_1",
            "title": "Legacy Article",
            "category": "article",
            "kind": "markdown",
            "status": "unread",
            "page_count": 3,
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z",
            "source_path": null,
            "annotation_count": 0
        }"#;
        let parsed: DocSummary = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.category, DocCategory::Reading);
        assert_eq!(parsed.source, None);

        let serialized_none = serde_json::to_string(&parsed).unwrap();
        assert!(!serialized_none.contains(r#""source":"#));

        let mut with_source = parsed;
        with_source.source = Some("X BOOKMARK".into());
        let encoded = serde_json::to_string(&with_source).unwrap();
        assert!(encoded.contains(r#""source":"X BOOKMARK""#));
        let roundtripped: DocSummary = serde_json::from_str(&encoded).unwrap();
        assert_eq!(roundtripped.category, DocCategory::Reading);
        assert_eq!(roundtripped.source.as_deref(), Some("X BOOKMARK"));
    }

    #[test]
    fn app_extension_wire_types_roundtrip_and_default_fields() {
        let summary = AppSummary {
            id: "tictactoe".into(),
            name: "Tic-Tac-Toe".into(),
        };
        let encoded = serde_json::to_string(&summary).unwrap();
        assert_eq!(
            serde_json::from_str::<AppSummary>(&encoded).unwrap(),
            summary
        );

        let minimal_session: AppSessionResponse =
            serde_json::from_str(r#"{"strokes":[]}"#).unwrap();
        assert!(minimal_session.strokes.is_empty());
        assert_eq!(minimal_session.status, "");

        let minimal_ink: AppInkResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert!(minimal_ink.strokes_to_add.is_empty());
        assert!(!minimal_ink.clear);
        assert_eq!(minimal_ink.status, "");
    }

    #[test]
    fn protocol_v2_and_phase4_block_kinds_roundtrip() {
        assert_eq!(PROTOCOL_VERSION, 2);
        let legacy_health: HealthResponse =
            serde_json::from_str(r#"{"status":"ok","server_time":1700000000}"#).unwrap();
        assert_eq!(legacy_health.protocol_version, PROTOCOL_VERSION);

        for kind in [BlockKind::Figure, BlockKind::Table, BlockKind::Math] {
            let json = serde_json::to_string(&kind).unwrap();
            let back: BlockKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn device_profiles_parse_and_roundtrip() {
        assert_eq!(DeviceId::from_str_id("rm1"), Some(DeviceId::Rm1));
        assert_eq!(DeviceId::from_str_id("rm2"), Some(DeviceId::Rm2));
        assert_eq!(DeviceId::from_str_id("pw3"), Some(DeviceId::KindlePw3));
        assert_eq!(
            DeviceId::from_str_id("kindle-pw3"),
            Some(DeviceId::KindlePw3)
        );
        assert_eq!(DeviceId::from_str_id("unknown"), None);

        let pw3 = DeviceProfile::KINDLE_PW3;
        assert_eq!(pw3.width, 1072);
        assert_eq!(pw3.height, 1448);
        assert_eq!(pw3.dpi, 300);
        assert!(!pw3.has_emr_stylus);
        assert!(pw3.has_frontlight);
        assert!(!pw3.has_physical_nav_buttons);
        assert_eq!(pw3.margin_layout, MarginLayout::CompactFullWidth);
        assert!(pw3.is_compact());

        let rm1 = DeviceProfile::RM1;
        assert_eq!(rm1.width, DISPLAY_WIDTH);
        assert_eq!(rm1.height, DISPLAY_HEIGHT);
        assert!(rm1.has_emr_stylus);
        assert!(!rm1.has_frontlight);
        assert!(rm1.has_physical_nav_buttons);
        assert!(!rm1.is_compact());

        let encoded = serde_json::to_string(&pw3).unwrap();
        let decoded: DeviceProfile = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, pw3);

        // Legacy JSON requests without `device` must deserialize cleanly.
        let legacy_ask: AskInlineRequest = serde_json::from_str(
            r#"{"doc_id":"d1","page":0,"new_strokes":[],"all_page_strokes":[],"existing_replies":[]}"#,
        )
        .unwrap();
        assert_eq!(legacy_ask.device, None);
    }
}

use std::io::Cursor;

use anyhow::{Context, Result};
use kainote_hal::{Canvas, FontStyle, TextRenderer};
use kainote_protocol::{
    BlockAnchor, BlockKind, DocCategory, DocKind, PageMeta, Rect, DISPLAY_WIDTH, MARGIN_DIVIDER_X,
};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

// Editorial book proportions on 1404x1872 Carta e-ink (~66-72 chars/line optimal measure,
// generous balanced book margins, and 148px right breathing room for notes & inline `C` pins).
const CONTENT_LEFT: u32 = 148;
const CONTENT_RIGHT: u32 = 1256;
const CONTENT_WIDTH: u32 = CONTENT_RIGHT - CONTENT_LEFT; // 1108px
const CONTENT_TOP: u32 = 108;
const CONTENT_BOTTOM: u32 = 1784;

pub struct RenderedPage {
    pub meta: PageMeta,
    pub png_bytes: Vec<u8>,
    pub rle_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanStyle {
    Normal,
    Bold,
    Italic,
    Code,
}

#[derive(Debug, Clone)]
struct InlineSpan {
    text: String,
    style: SpanStyle,
}

#[derive(Debug, Clone)]
struct StyledWord {
    text: String,
    style: SpanStyle,
    space_before: bool,
}

/// Renders Markdown, PlainText, or Sketch documents into editorial book-quality 1404x1872
/// grayscale pages with semantic `BlockAnchor`s, rich inline styling, running headers, and folios.
pub fn render_document(
    title: &str,
    category: DocCategory,
    kind: DocKind,
    content: &str,
    source_path: Option<&str>,
) -> Result<Vec<RenderedPage>> {
    let text = TextRenderer::load_system();
    let mut builder = PageBuilder::new(title, category, kind, source_path, &text);

    match kind {
        DocKind::Markdown => render_markdown(&mut builder, content, source_path),
        DocKind::PlainText => render_plaintext(&mut builder, content, source_path),
        DocKind::Sketch => builder.draw_dot_grid(),
    }

    builder.finish()
}

fn clean_source_label(source: Option<&str>) -> Option<String> {
    let raw = source?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    {
        let host = rest.split('/').next().unwrap_or(rest);
        let host = host.strip_prefix("www.").unwrap_or(host);
        return Some(host.to_ascii_uppercase());
    }
    let name = raw.rsplit('/').next().unwrap_or(raw);
    Some(name.to_ascii_uppercase())
}

fn normalize_title_cmp(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

struct PageBuilder<'a> {
    title: String,
    title_norm: String,
    source_label: Option<String>,
    category: DocCategory,
    kind: DocKind,
    text: &'a TextRenderer,
    canvas: Canvas,
    pages: Vec<RenderedPage>,
    current_blocks: Vec<BlockAnchor>,
    cursor_y: u32,
    block_seq: usize,
    section_seq: usize,
    seen_body_block: bool,
}

impl<'a> PageBuilder<'a> {
    fn new(
        title: &str,
        category: DocCategory,
        kind: DocKind,
        source_path: Option<&str>,
        text: &'a TextRenderer,
    ) -> Self {
        let mut pb = Self {
            title: title.to_string(),
            title_norm: normalize_title_cmp(title),
            source_label: clean_source_label(source_path),
            category,
            kind,
            text,
            canvas: Canvas::default(),
            pages: Vec::new(),
            current_blocks: Vec::new(),
            cursor_y: CONTENT_TOP,
            block_seq: 0,
            section_seq: 0,
            seen_body_block: false,
        };
        pb.init_page_chrome();
        pb
    }

    fn init_page_chrome(&mut self) {
        self.canvas.clear(255);
        self.cursor_y = CONTENT_TOP;

        if self.kind == DocKind::Sketch {
            return;
        }

        if self.pages.is_empty() {
            // Editorial Cover Masthead on Page 1
            let badge = self.category.badge();
            let badge_w =
                (self.text.measure_width(badge, 16.5, FontStyle::Mono) as u32 + 24).max(80);
            self.canvas
                .fill_rect(Rect::new(CONTENT_LEFT, self.cursor_y, badge_w, 28), 18);
            self.text.draw_text(
                &mut self.canvas,
                (CONTENT_LEFT + 12) as i32,
                (self.cursor_y + 6) as i32,
                badge,
                16.5,
                255,
                FontStyle::Mono,
                None,
            );

            if let Some(src) = &self.source_label {
                let meta_x = CONTENT_LEFT + badge_w + 18;
                let max_w = CONTENT_RIGHT.saturating_sub(meta_x) as f32;
                let fit = self.text.fit_text(src, 17.0, FontStyle::Mono, max_w);
                self.text.draw_text(
                    &mut self.canvas,
                    meta_x as i32,
                    (self.cursor_y + 6) as i32,
                    &fit,
                    17.0,
                    110,
                    FontStyle::Mono,
                    None,
                );
            }

            self.cursor_y += 46;

            // Oversized editorial headline
            let title_size = 48.0;
            let title_lh = 58u32;
            let title_lines = self.text.wrap_text(
                &self.title,
                title_size,
                FontStyle::SansBold,
                CONTENT_WIDTH as f32,
            );
            for line in title_lines.iter().take(3) {
                self.text.draw_text(
                    &mut self.canvas,
                    CONTENT_LEFT as i32,
                    self.cursor_y as i32,
                    line,
                    title_size,
                    12,
                    FontStyle::SansBold,
                    None,
                );
                self.cursor_y += title_lh;
            }

            // Classic Swiss-Editorial double architectural rule
            self.cursor_y += 10;
            self.canvas
                .draw_hline(CONTENT_LEFT, self.cursor_y, CONTENT_WIDTH, 3, 20);
            self.canvas
                .draw_hline(CONTENT_LEFT, self.cursor_y + 6, CONTENT_WIDTH, 1, 150);
            self.cursor_y += 34;
        } else {
            // Whisper-quiet book running header on pages 2+
            let run = self.text.fit_text(
                &self.title.to_ascii_uppercase(),
                15.0,
                FontStyle::Mono,
                (CONTENT_WIDTH - 140) as f32,
            );
            self.text.draw_text(
                &mut self.canvas,
                CONTENT_LEFT as i32,
                74,
                &run,
                15.0,
                135,
                FontStyle::Mono,
                None,
            );
            let cat = self.category.badge();
            let cw = self.text.measure_width(cat, 15.0, FontStyle::Mono);
            self.text.draw_text(
                &mut self.canvas,
                (CONTENT_RIGHT as f32 - cw).round() as i32,
                74,
                cat,
                15.0,
                145,
                FontStyle::Mono,
                None,
            );
            self.canvas
                .draw_hline(CONTENT_LEFT, 96, CONTENT_WIDTH, 1, 205);
            self.cursor_y = CONTENT_TOP + 12;
        }
    }

    fn draw_page_folio(&mut self, page_idx: usize) {
        if self.kind == DocKind::Sketch {
            return;
        }
        let folio = format!("— {:02} —", page_idx + 1);
        let fw = self.text.measure_width(&folio, 16.5, FontStyle::Mono);
        let fx = (CONTENT_LEFT as f32 + (CONTENT_WIDTH as f32 - fw) * 0.5).round() as i32;
        self.text.draw_text(
            &mut self.canvas,
            fx,
            1814,
            &folio,
            16.5,
            125,
            FontStyle::Mono,
            None,
        );
    }

    fn draw_dot_grid(&mut self) {
        for y in (CONTENT_TOP + 24..CONTENT_BOTTOM).step_by(36) {
            for x in (92..DISPLAY_WIDTH - 76).step_by(36) {
                self.canvas.fill_rect(Rect::new(x, y, 2, 2), 185);
            }
        }
        self.text.draw_text(
            &mut self.canvas,
            92,
            (CONTENT_TOP - 20) as i32,
            &format!("SKETCHPAD  //  {}", self.title.to_ascii_uppercase()),
            18.0,
            115,
            FontStyle::Mono,
            None,
        );
    }

    fn next_block_id(&mut self) -> String {
        self.block_seq += 1;
        format!("b{:03}", self.block_seq)
    }

    fn flush_page(&mut self) -> Result<()> {
        let index = self.pages.len();
        self.draw_page_folio(index);
        let png_bytes = encode_grayscale_png(&self.canvas)?;
        let rle_bytes = kainote_protocol::rle::encode_rle(&self.canvas.pixels);
        let meta = PageMeta {
            index,
            width: self.canvas.width,
            height: self.canvas.height,
            margin_divider_x: MARGIN_DIVIDER_X,
            blocks: std::mem::take(&mut self.current_blocks),
        };
        self.pages.push(RenderedPage {
            meta,
            png_bytes,
            rle_bytes,
        });
        Ok(())
    }

    fn ensure_space(&mut self, needed_h: u32) -> Result<()> {
        if self.cursor_y + needed_h > CONTENT_BOTTOM && self.cursor_y > CONTENT_TOP + 40 {
            self.flush_page()?;
            self.init_page_chrome();
        }
        Ok(())
    }

    fn push_anchor(
        &mut self,
        kind: BlockKind,
        y_start: u32,
        y_end: u32,
        source_file: Option<String>,
        source_lines: Option<(usize, usize)>,
        excerpt: String,
    ) {
        let h = y_end.saturating_sub(y_start).max(20);
        let id = self.next_block_id();
        let page = self.pages.len();
        let clean_excerpt: String = excerpt.trim().chars().take(320).collect();
        self.current_blocks.push(BlockAnchor {
            id,
            page,
            kind,
            bbox: Rect::new(CONTENT_LEFT, y_start, CONTENT_WIDTH, h),
            margin_bbox: Rect::new(
                CONTENT_RIGHT,
                y_start,
                DISPLAY_WIDTH.saturating_sub(CONTENT_RIGHT),
                h,
            ),
            source_file,
            source_lines,
            text_excerpt: clean_excerpt,
        });
    }

    fn is_duplicate_masthead_title(&self, candidate: &str) -> bool {
        if self.seen_body_block || self.title_norm.len() < 4 {
            return false;
        }
        let cand_norm = normalize_title_cmp(candidate);
        if cand_norm.is_empty() {
            return false;
        }
        cand_norm == self.title_norm
            || self.title_norm.ends_with(&cand_norm)
            || cand_norm.ends_with(&self.title_norm)
    }

    fn add_heading(
        &mut self,
        level: u8,
        text_str: &str,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        let clean = text_str.trim();
        if clean.is_empty() {
            return Ok(());
        }
        // Skip duplicate H1/H2 that repeats the Page 1 cover masthead title!
        if level <= 2 && self.is_duplicate_masthead_title(clean) {
            return Ok(());
        }
        self.seen_body_block = true;

        let (size, line_h, pad_top, pad_bot) = match level {
            1 => (38.0, 48u32, 34u32, 18u32),
            2 => (33.0, 43u32, 34u32, 16u32),
            _ => (27.5, 37u32, 24u32, 12u32),
        };
        let show_section_num = level == 2;
        let kicker_h = if show_section_num { 24u32 } else { 0 };
        let lines = self
            .text
            .wrap_text(clean, size, FontStyle::SansBold, CONTENT_WIDTH as f32);
        let total_h = pad_top + kicker_h + lines.len() as u32 * line_h + pad_bot + 16;
        self.ensure_space(total_h)?;

        // Avoid huge top padding right at the top of a fresh page
        if self.cursor_y > CONTENT_TOP + 24 {
            self.cursor_y += pad_top;
        }
        let y_start = self.cursor_y;

        if show_section_num {
            self.section_seq += 1;
            let kicker = format!("§ {:02}", self.section_seq);
            self.text.draw_text(
                &mut self.canvas,
                CONTENT_LEFT as i32,
                self.cursor_y as i32,
                &kicker,
                16.5,
                115,
                FontStyle::Mono,
                None,
            );
            self.cursor_y += kicker_h;
        }

        for line in &lines {
            self.text.draw_text(
                &mut self.canvas,
                CONTENT_LEFT as i32,
                self.cursor_y as i32,
                line,
                size,
                14,
                FontStyle::SansBold,
                None,
            );
            self.cursor_y += line_h;
        }

        if level <= 2 {
            // Crisp short Swiss architectural accent rule (88px) instead of a heavy wall-to-wall bar
            self.cursor_y += 6;
            self.canvas.draw_hline(
                CONTENT_LEFT,
                self.cursor_y,
                if level == 1 { 128 } else { 84 },
                3,
                25,
            );
            self.cursor_y += 8;
        }

        let y_end = self.cursor_y;
        self.push_anchor(
            BlockKind::Heading(level),
            y_start,
            y_end,
            source_file.map(str::to_string),
            source_lines,
            clean.to_string(),
        );
        self.cursor_y += pad_bot;
        Ok(())
    }

    fn measure_word(&self, word: &StyledWord, base_size: f32) -> f32 {
        match word.style {
            SpanStyle::Normal => self
                .text
                .measure_width(&word.text, base_size, FontStyle::Serif),
            SpanStyle::Bold => self
                .text
                .measure_width(&word.text, base_size, FontStyle::SerifBold),
            SpanStyle::Italic => {
                self.text
                    .measure_width(&word.text, base_size, FontStyle::SerifItalic)
            }
            SpanStyle::Code => {
                self.text
                    .measure_width(&word.text, base_size - 5.5, FontStyle::Mono)
                    + 14.0
            }
        }
    }

    fn wrap_spans(&self, spans: &[InlineSpan], base_size: f32, max_w: f32) -> Vec<Vec<StyledWord>> {
        let mut tokens: Vec<StyledWord> = Vec::new();
        let mut pending_space = false;

        for span in spans {
            if span.style == SpanStyle::Code {
                let t = span.text.trim();
                if !t.is_empty() {
                    tokens.push(StyledWord {
                        text: t.to_string(),
                        style: SpanStyle::Code,
                        space_before: !tokens.is_empty()
                            && (pending_space || span.text.starts_with(char::is_whitespace)),
                    });
                    pending_space = span.text.ends_with(char::is_whitespace);
                }
                continue;
            }

            let leading_ws = span.text.starts_with(char::is_whitespace);
            let trailing_ws = span.text.ends_with(char::is_whitespace);
            let mut first_in_span = true;
            for part in span.text.split_whitespace() {
                let space_before = !tokens.is_empty()
                    && (if first_in_span {
                        pending_space || leading_ws
                    } else {
                        true
                    });
                tokens.push(StyledWord {
                    text: part.to_string(),
                    style: span.style,
                    space_before,
                });
                first_in_span = false;
            }
            if first_in_span && !span.text.is_empty() {
                // Span was whitespace-only
                pending_space = true;
            } else {
                pending_space = trailing_ws;
            }
        }

        if tokens.is_empty() {
            return Vec::new();
        }

        let space_w = self
            .text
            .measure_width(" ", base_size, FontStyle::Serif)
            .max(6.5);
        let mut lines: Vec<Vec<StyledWord>> = Vec::new();
        let mut current: Vec<StyledWord> = Vec::new();
        let mut cur_w = 0.0f32;

        for mut tok in tokens {
            let ww = self.measure_word(&tok, base_size);
            let add_space = if !current.is_empty() && tok.space_before {
                space_w
            } else {
                0.0
            };
            if !current.is_empty() && cur_w + add_space + ww > max_w {
                lines.push(std::mem::take(&mut current));
                tok.space_before = false;
                cur_w = ww;
                current.push(tok);
            } else {
                if current.is_empty() {
                    tok.space_before = false;
                }
                cur_w += add_space + ww;
                current.push(tok);
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        lines
    }

    fn add_rich_paragraph(
        &mut self,
        spans: &[InlineSpan],
        quote: bool,
        bullet: Option<&str>,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        let plain: String = spans.iter().map(|s| s.text.as_str()).collect();
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        // Skip leading duplicate title line or stray RSS byline duplicate if right under masthead
        if !quote && bullet.is_none() && self.is_duplicate_masthead_title(trimmed) {
            return Ok(());
        }
        self.seen_body_block = true;

        let size = if quote { 27.5 } else { 29.0 };
        let line_h = if quote { 42u32 } else { 45u32 };
        let space_w = self
            .text
            .measure_width(" ", size, FontStyle::Serif)
            .max(6.5);

        let indent = if quote {
            34u32
        } else if let Some(b) = bullet {
            if b == "•" {
                34u32
            } else {
                (self.text.measure_width(b, 23.0, FontStyle::Mono).ceil() as u32 + 18).max(40)
            }
        } else {
            0u32
        };
        let right_pad = if quote { 22u32 } else { 0u32 };
        let avail_w = (CONTENT_WIDTH.saturating_sub(indent + right_pad)) as f32;
        let lines = self.wrap_spans(spans, size, avail_w);
        if lines.is_empty() {
            return Ok(());
        }

        let mut idx = 0usize;
        while idx < lines.len() {
            let vpad = if quote { 28 } else { 0 };
            let max_lines_here = ((CONTENT_BOTTOM.saturating_sub(self.cursor_y + vpad + 8))
                / line_h)
                .max(1) as usize;
            if self.cursor_y + line_h + vpad + 8 > CONTENT_BOTTOM {
                self.flush_page()?;
                self.init_page_chrome();
                continue;
            }
            let take = (lines.len() - idx).min(max_lines_here);
            let chunk = &lines[idx..idx + take];
            let y_start = self.cursor_y;
            let block_h = chunk.len() as u32 * line_h + vpad;

            if quote {
                self.canvas.fill_rect(
                    Rect::new(CONTENT_LEFT, y_start, CONTENT_WIDTH, block_h),
                    246,
                );
                self.canvas
                    .fill_rect(Rect::new(CONTENT_LEFT, y_start, 5, block_h), 24);
                self.cursor_y += 14;
            }

            if idx == 0 {
                if let Some(b) = bullet {
                    if b == "•" {
                        // Crisp Swiss geometric square bullet
                        self.canvas
                            .fill_rect(Rect::new(CONTENT_LEFT + 10, self.cursor_y + 13, 8, 8), 24);
                    } else {
                        self.text.draw_text(
                            &mut self.canvas,
                            (CONTENT_LEFT + 4) as i32,
                            (self.cursor_y + 4) as i32,
                            b,
                            22.5,
                            35,
                            FontStyle::Mono,
                            None,
                        );
                    }
                }
            }

            for line in chunk {
                let mut pen_x = (CONTENT_LEFT + indent) as f32;
                for word in line {
                    if word.space_before {
                        pen_x += space_w;
                    }
                    match word.style {
                        SpanStyle::Normal => {
                            let font = if quote {
                                FontStyle::SerifItalic
                            } else {
                                FontStyle::Serif
                            };
                            let w = self.text.draw_text(
                                &mut self.canvas,
                                pen_x.round() as i32,
                                self.cursor_y as i32,
                                &word.text,
                                size,
                                18,
                                font,
                                None,
                            );
                            pen_x += w;
                        }
                        SpanStyle::Bold => {
                            let w = self.text.draw_text(
                                &mut self.canvas,
                                pen_x.round() as i32,
                                self.cursor_y as i32,
                                &word.text,
                                size,
                                10,
                                FontStyle::SerifBold,
                                None,
                            );
                            pen_x += w;
                        }
                        SpanStyle::Italic => {
                            let w = self.text.draw_text(
                                &mut self.canvas,
                                pen_x.round() as i32,
                                self.cursor_y as i32,
                                &word.text,
                                size,
                                22,
                                FontStyle::SerifItalic,
                                None,
                            );
                            pen_x += w;
                        }
                        SpanStyle::Code => {
                            let c_size = size - 5.5;
                            let tw = self.text.measure_width(&word.text, c_size, FontStyle::Mono);
                            let pill_w = tw.ceil() as u32 + 12;
                            let pill =
                                Rect::new(pen_x.round() as u32, self.cursor_y + 4, pill_w, 29);
                            self.canvas.fill_rect(pill, 240);
                            self.canvas.stroke_rect(pill, 1, 200);
                            self.text.draw_text(
                                &mut self.canvas,
                                (pill.x + 6) as i32,
                                (pill.y + 4) as i32,
                                &word.text,
                                c_size,
                                18,
                                FontStyle::Mono,
                                Some(pill),
                            );
                            pen_x += pill_w as f32 + 2.0;
                        }
                    }
                }
                self.cursor_y += line_h;
            }

            if quote {
                self.cursor_y += 14;
            }
            let y_end = self.cursor_y;
            let kind = if quote {
                BlockKind::BlockQuote
            } else if bullet.is_some() {
                BlockKind::ListItem
            } else {
                BlockKind::Paragraph
            };
            let chunk_text = chunk
                .iter()
                .map(|l| {
                    l.iter()
                        .map(|w| w.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join(" ");
            self.push_anchor(
                kind,
                y_start,
                y_end,
                source_file.map(str::to_string),
                source_lines,
                chunk_text,
            );

            idx += take;
            if idx < lines.len() {
                self.flush_page()?;
                self.init_page_chrome();
            }
        }
        self.cursor_y += if bullet.is_some() { 13 } else { 24 };
        Ok(())
    }

    fn add_paragraph(
        &mut self,
        text_str: &str,
        quote: bool,
        bullet: Option<&str>,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        let spans = vec![InlineSpan {
            text: text_str.to_string(),
            style: SpanStyle::Normal,
        }];
        self.add_rich_paragraph(&spans, quote, bullet, source_file, source_lines)
    }

    fn add_code_block(
        &mut self,
        code: &str,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        self.seen_body_block = true;
        let size = 21.5;
        let line_h = 32u32;
        let pad_x = 22u32;
        let pad_y = 16u32;
        let max_chars = 72usize;

        let mut wrapped: Vec<String> = Vec::new();
        for raw in code.lines() {
            let expanded = raw.replace('\t', "    ");
            if expanded.chars().count() <= max_chars {
                wrapped.push(expanded);
            } else {
                let chars: Vec<char> = expanded.chars().collect();
                for chunk in chars.chunks(max_chars) {
                    wrapped.push(chunk.iter().collect());
                }
            }
        }
        if wrapped.is_empty() {
            return Ok(());
        }

        let mut idx = 0usize;
        while idx < wrapped.len() {
            let avail_h = CONTENT_BOTTOM.saturating_sub(self.cursor_y + pad_y * 2 + 8);
            if avail_h < line_h {
                self.flush_page()?;
                self.init_page_chrome();
                continue;
            }
            let take = ((avail_h / line_h) as usize)
                .max(1)
                .min(wrapped.len() - idx);
            let chunk = &wrapped[idx..idx + take];
            let y_start = self.cursor_y;
            let box_h = chunk.len() as u32 * line_h + pad_y * 2;
            let box_rect = Rect::new(CONTENT_LEFT, y_start, CONTENT_WIDTH, box_h);

            self.canvas.fill_rect(box_rect, 244);
            self.canvas.stroke_rect(box_rect, 2, 175);
            self.canvas
                .fill_rect(Rect::new(box_rect.x, box_rect.y, 6, box_rect.h), 40);
            self.cursor_y += pad_y;

            for line in chunk {
                self.text.draw_text(
                    &mut self.canvas,
                    (CONTENT_LEFT + pad_x) as i32,
                    self.cursor_y as i32,
                    line,
                    size,
                    22,
                    FontStyle::Mono,
                    Some(box_rect),
                );
                self.cursor_y += line_h;
            }
            self.cursor_y += pad_y;
            let y_end = self.cursor_y;
            self.push_anchor(
                BlockKind::CodeBlock,
                y_start,
                y_end,
                source_file.map(str::to_string),
                source_lines,
                chunk.join("\n"),
            );

            idx += take;
            if idx < wrapped.len() {
                self.flush_page()?;
                self.init_page_chrome();
            }
        }
        self.cursor_y += 24;
        Ok(())
    }

    fn add_rule(&mut self) -> Result<()> {
        self.ensure_space(36)?;
        self.cursor_y += 14;
        // Centered editorial section break (•  •  • flanked by subtle hairlines)
        let mid = CONTENT_LEFT + CONTENT_WIDTH / 2;
        self.canvas.draw_hline(
            CONTENT_LEFT + 180,
            self.cursor_y + 4,
            mid - CONTENT_LEFT - 230,
            1,
            190,
        );
        self.canvas
            .fill_circle(mid as i32 - 22, self.cursor_y as i32 + 4, 3, 95);
        self.canvas
            .fill_circle(mid as i32, self.cursor_y as i32 + 4, 3, 95);
        self.canvas
            .fill_circle(mid as i32 + 22, self.cursor_y as i32 + 4, 3, 95);
        self.canvas.draw_hline(
            mid + 50,
            self.cursor_y + 4,
            CONTENT_RIGHT - 180 - (mid + 50),
            1,
            190,
        );
        self.cursor_y += 24;
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<RenderedPage>> {
        self.flush_page()?;
        Ok(self.pages)
    }
}

fn push_span(spans: &mut Vec<InlineSpan>, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.style == style && style != SpanStyle::Code {
            last.text.push_str(text);
            return;
        }
    }
    spans.push(InlineSpan {
        text: text.to_string(),
        style,
    });
}

fn render_markdown(builder: &mut PageBuilder, content: &str, source_path: Option<&str>) {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(content, opts).into_offset_iter();

    let mut heading_level: Option<u8> = None;
    let mut in_quote = false;
    let mut in_item = false;
    let mut in_code_block = false;
    let mut bold_depth: usize = 0;
    let mut italic_depth: usize = 0;
    let mut list_index: Vec<Option<u64>> = Vec::new();
    let mut task_marker: Option<bool> = None;
    let mut plain_buf = String::new();
    let mut spans_buf: Vec<InlineSpan> = Vec::new();
    let mut start_offset: Option<usize> = None;

    let line_of = |offset: usize| -> usize {
        content[..offset.min(content.len())]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1
    };

    for (event, range) in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    heading_level = Some(match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    });
                    plain_buf.clear();
                    spans_buf.clear();
                    start_offset = Some(range.start);
                }
                Tag::Paragraph => {
                    if !in_item {
                        plain_buf.clear();
                        spans_buf.clear();
                        start_offset = Some(range.start);
                    }
                }
                Tag::CodeBlock(_) => {
                    in_code_block = true;
                    plain_buf.clear();
                    spans_buf.clear();
                    start_offset = Some(range.start);
                }
                Tag::BlockQuote(_) => {
                    in_quote = true;
                }
                Tag::Strong => {
                    bold_depth += 1;
                }
                Tag::Emphasis => {
                    italic_depth += 1;
                }
                Tag::List(first) => {
                    list_index.push(first);
                }
                Tag::Item => {
                    in_item = true;
                    task_marker = None;
                    plain_buf.clear();
                    spans_buf.clear();
                    start_offset = Some(range.start);
                }
                _ => {}
            },
            Event::End(tag_end) => {
                let lines = start_offset.map(|s| (line_of(s), line_of(range.end)));
                match tag_end {
                    TagEnd::Heading(_) => {
                        if let Some(lvl) = heading_level.take() {
                            let _ = builder.add_heading(lvl, &plain_buf, source_path, lines);
                        }
                        plain_buf.clear();
                        spans_buf.clear();
                    }
                    TagEnd::Paragraph => {
                        if !in_item && !spans_buf.is_empty() {
                            let _ = builder.add_rich_paragraph(
                                &spans_buf,
                                in_quote,
                                None,
                                source_path,
                                lines,
                            );
                            plain_buf.clear();
                            spans_buf.clear();
                        } else if in_item {
                            push_span(&mut spans_buf, " ", SpanStyle::Normal);
                        }
                    }
                    TagEnd::CodeBlock => {
                        in_code_block = false;
                        let _ = builder.add_code_block(&plain_buf, source_path, lines);
                        plain_buf.clear();
                        spans_buf.clear();
                    }
                    TagEnd::BlockQuote(_) => {
                        in_quote = false;
                    }
                    TagEnd::Strong => {
                        bold_depth = bold_depth.saturating_sub(1);
                    }
                    TagEnd::Emphasis => {
                        italic_depth = italic_depth.saturating_sub(1);
                    }
                    TagEnd::List(_) => {
                        list_index.pop();
                        builder.cursor_y = builder.cursor_y.saturating_add(10);
                    }
                    TagEnd::Item => {
                        in_item = false;
                        let bullet = if let Some(checked) = task_marker.take() {
                            if checked {
                                "[x]".to_string()
                            } else {
                                "[ ]".to_string()
                            }
                        } else if let Some(Some(n)) = list_index.last_mut() {
                            let s = format!("{:02}.", *n);
                            *n += 1;
                            s
                        } else {
                            "•".to_string()
                        };
                        if !spans_buf.is_empty() {
                            let _ = builder.add_rich_paragraph(
                                &spans_buf,
                                in_quote,
                                Some(&bullet),
                                source_path,
                                lines,
                            );
                        }
                        plain_buf.clear();
                        spans_buf.clear();
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                if heading_level.is_some() || in_code_block {
                    plain_buf.push_str(&t);
                } else {
                    let style = if bold_depth > 0 {
                        SpanStyle::Bold
                    } else if italic_depth > 0 {
                        SpanStyle::Italic
                    } else {
                        SpanStyle::Normal
                    };
                    push_span(&mut spans_buf, &t, style);
                }
            }
            Event::Code(t) => {
                if heading_level.is_some() || in_code_block {
                    plain_buf.push_str(&t);
                } else {
                    push_span(&mut spans_buf, &t, SpanStyle::Code);
                }
            }
            Event::SoftBreak => {
                if heading_level.is_some() || in_code_block {
                    plain_buf.push(' ');
                } else {
                    push_span(&mut spans_buf, " ", SpanStyle::Normal);
                }
            }
            Event::HardBreak => {
                if heading_level.is_some() || in_code_block {
                    plain_buf.push('\n');
                } else {
                    push_span(&mut spans_buf, " ", SpanStyle::Normal);
                }
            }
            Event::Rule => {
                let _ = builder.add_rule();
            }
            Event::TaskListMarker(checked) => {
                task_marker = Some(checked);
            }
            _ => {}
        }
    }
}

fn render_plaintext(builder: &mut PageBuilder, content: &str, source_path: Option<&str>) {
    let mut line_no = 1usize;
    for para in content.split("\n\n") {
        let count = para.lines().count().max(1);
        let start = line_no;
        let end = line_no + count - 1;
        let _ = builder.add_paragraph(para, false, None, source_path, Some((start, end)));
        line_no = end + 2;
    }
}

pub fn encode_grayscale_png(canvas: &Canvas) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(Cursor::new(&mut buf), canvas.width, canvas.height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().context("png header write failed")?;
        writer
            .write_image_data(&canvas.pixels)
            .context("png image write failed")?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_into_pages_with_anchors() {
        let md = "# Architecture Plan\n\nWe will replace **xochitl** with a fast `Rust` binary.\n\n- Sub-20ms pen ink\n- Inline margin replies\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n";
        let pages = render_document(
            "Plan",
            DocCategory::Plan,
            DocKind::Markdown,
            md,
            Some("plan.md"),
        )
        .unwrap();
        assert_eq!(pages.len(), 1);
        assert!(pages[0].meta.blocks.len() >= 4);
        assert!(!pages[0].png_bytes.is_empty());
        assert_eq!(
            pages[0].meta.blocks[0].source_file.as_deref(),
            Some("plan.md")
        );
    }
}

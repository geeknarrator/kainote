use std::io::Cursor;

use anyhow::{Context, Result};
use inkloop_hal::{Canvas, FontStyle, TextRenderer};
use inkloop_protocol::{
    BlockAnchor, BlockKind, DocCategory, DocKind, PageMeta, Rect, DISPLAY_WIDTH, MARGIN_DIVIDER_X,
};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

// Safe viewport for the Swiss Hardware Reader (60px collapsible left rail + slim 64px top header, no bottom bar!).
const CONTENT_LEFT: u32 = 76;
const CONTENT_TOP: u32 = 86;
const CONTENT_BOTTOM: u32 = 1834;
const CONTENT_WIDTH: u32 = MARGIN_DIVIDER_X - CONTENT_LEFT - 26; // 854px
const MARGIN_LEFT: u32 = MARGIN_DIVIDER_X + 14;
const MARGIN_WIDTH: u32 = DISPLAY_WIDTH - MARGIN_LEFT - 20; // 414px

pub struct RenderedPage {
    pub meta: PageMeta,
    pub png_bytes: Vec<u8>,
    pub rle_bytes: Vec<u8>,
}

/// Renders Markdown, PlainText, or Sketch documents into crisp 1404x1872 grayscale PNG pages
/// with semantic `BlockAnchor`s and a generous right-hand margin for notes & inline AI replies.
pub fn render_document(
    title: &str,
    category: DocCategory,
    kind: DocKind,
    content: &str,
    source_path: Option<&str>,
) -> Result<Vec<RenderedPage>> {
    let text = TextRenderer::load_system();
    let mut builder = PageBuilder::new(title, category, kind, &text);

    match kind {
        DocKind::Markdown => render_markdown(&mut builder, content, source_path),
        DocKind::PlainText => render_plaintext(&mut builder, content, source_path),
        DocKind::Sketch => builder.draw_dot_grid(),
    }

    builder.finish()
}

struct PageBuilder<'a> {
    title: String,
    category: DocCategory,
    kind: DocKind,
    text: &'a TextRenderer,
    canvas: Canvas,
    pages: Vec<RenderedPage>,
    current_blocks: Vec<BlockAnchor>,
    cursor_y: u32,
    block_seq: usize,
}

impl<'a> PageBuilder<'a> {
    fn new(title: &str, category: DocCategory, kind: DocKind, text: &'a TextRenderer) -> Self {
        let mut pb = Self {
            title: title.to_string(),
            category,
            kind,
            text,
            canvas: Canvas::default(),
            pages: Vec::new(),
            current_blocks: Vec::new(),
            cursor_y: CONTENT_TOP,
            block_seq: 0,
        };
        pb.init_page_chrome();
        pb
    }

    fn init_page_chrome(&mut self) {
        self.canvas.clear(255);
        self.cursor_y = CONTENT_TOP;

        if self.kind != DocKind::Sketch {
            self.canvas.draw_dashed_vline(
                MARGIN_DIVIDER_X,
                CONTENT_TOP,
                CONTENT_BOTTOM - CONTENT_TOP,
                8,
                10,
                195,
            );
            self.text.draw_text(
                &mut self.canvas,
                MARGIN_LEFT as i32,
                (CONTENT_TOP - 22) as i32,
                "NOTES & INLINE REPLIES",
                15.5,
                145,
                FontStyle::SansBold,
                None,
            );
        }

        if self.pages.is_empty() && self.kind != DocKind::Sketch {
            let badge = self.category.badge();
            let badge_w = (self.text.measure_width(badge, 17.0, FontStyle::SansBold) as u32 + 24)
                .max(76);
            self.canvas
                .fill_rect(Rect::new(CONTENT_LEFT, self.cursor_y, badge_w, 28), 35);
            self.text.draw_text(
                &mut self.canvas,
                (CONTENT_LEFT + 12) as i32,
                (self.cursor_y + 5) as i32,
                badge,
                17.0,
                255,
                FontStyle::SansBold,
                None,
            );
            let title_fit = self.text.fit_text(
                &self.title,
                22.0,
                FontStyle::SansBold,
                (CONTENT_WIDTH.saturating_sub(badge_w + 16)) as f32,
            );
            self.text.draw_text(
                &mut self.canvas,
                (CONTENT_LEFT + badge_w + 14) as i32,
                (self.cursor_y + 2) as i32,
                &title_fit,
                22.0,
                50,
                FontStyle::SansBold,
                None,
            );
            self.cursor_y += 40;
            self.canvas
                .draw_hline(CONTENT_LEFT, self.cursor_y, CONTENT_WIDTH, 2, 160);
            self.cursor_y += 24;
        }
    }

    fn draw_dot_grid(&mut self) {
        for y in (CONTENT_TOP + 24..CONTENT_BOTTOM).step_by(36) {
            for x in (CONTENT_LEFT..DISPLAY_WIDTH - 64).step_by(36) {
                self.canvas.fill_rect(Rect::new(x, y, 2, 2), 185);
            }
        }
        self.text.draw_text(
            &mut self.canvas,
            CONTENT_LEFT as i32,
            (CONTENT_TOP - 22) as i32,
            &format!("SKETCHPAD  |  {}", self.title),
            18.0,
            120,
            FontStyle::SansBold,
            None,
        );
    }

    fn next_block_id(&mut self) -> String {
        self.block_seq += 1;
        format!("b{:03}", self.block_seq)
    }

    fn flush_page(&mut self) -> Result<()> {
        let index = self.pages.len();
        let png_bytes = encode_grayscale_png(&self.canvas)?;
        let rle_bytes = inkloop_protocol::rle::encode_rle(&self.canvas.pixels);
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
            margin_bbox: Rect::new(MARGIN_LEFT, y_start, MARGIN_WIDTH, h),
            source_file,
            source_lines,
            text_excerpt: clean_excerpt,
        });
    }

    fn add_heading(
        &mut self,
        level: u8,
        text_str: &str,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        let (size, line_h, pad_top, pad_bot) = match level {
            1 => (42.0, 52u32, 22u32, 16u32),
            2 => (34.0, 44u32, 20u32, 12u32),
            _ => (28.0, 38u32, 16u32, 10u32),
        };
        let lines = self
            .text
            .wrap_text(text_str, size, FontStyle::SansBold, CONTENT_WIDTH as f32);
        let total_h = pad_top + lines.len() as u32 * line_h + pad_bot + 6;
        self.ensure_space(total_h)?;

        self.cursor_y += pad_top;
        let y_start = self.cursor_y;
        for line in &lines {
            self.text.draw_text(
                &mut self.canvas,
                CONTENT_LEFT as i32,
                self.cursor_y as i32,
                line,
                size,
                15,
                FontStyle::SansBold,
                None,
            );
            self.cursor_y += line_h;
        }
        if level <= 2 {
            self.canvas.draw_hline(
                CONTENT_LEFT,
                self.cursor_y + 2,
                CONTENT_WIDTH,
                if level == 1 { 3 } else { 1 },
                if level == 1 { 40 } else { 150 },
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
            text_str.to_string(),
        );
        self.cursor_y += pad_bot;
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
        let size = 27.0;
        let line_h = 39u32;
        let indent = if quote {
            28u32
        } else if let Some(b) = bullet {
            (self.text.measure_width(b, size, FontStyle::SansBold).ceil() as u32 + 18).max(34)
        } else {
            0u32
        };
        let avail_w = (CONTENT_WIDTH - indent - if quote { 14 } else { 0 }) as f32;
        let lines = self.text.wrap_text(text_str, size, FontStyle::Serif, avail_w);
        if lines.is_empty() {
            return Ok(());
        }

        let mut idx = 0usize;
        while idx < lines.len() {
            let max_lines_here =
                ((CONTENT_BOTTOM.saturating_sub(self.cursor_y + 12)) / line_h).max(1) as usize;
            if self.cursor_y + line_h + 12 > CONTENT_BOTTOM {
                self.flush_page()?;
                self.init_page_chrome();
                continue;
            }
            let take = (lines.len() - idx).min(max_lines_here);
            let chunk = &lines[idx..idx + take];
            let y_start = self.cursor_y;
            let block_h = chunk.len() as u32 * line_h + if quote { 14 } else { 0 };

            if quote {
                self.canvas.fill_rect(
                    Rect::new(CONTENT_LEFT, y_start, CONTENT_WIDTH, block_h),
                    244,
                );
                self.canvas
                    .fill_rect(Rect::new(CONTENT_LEFT, y_start, 5, block_h), 90);
                self.cursor_y += 7;
            }

            if idx == 0 {
                if let Some(b) = bullet {
                    self.text.draw_text(
                        &mut self.canvas,
                        (CONTENT_LEFT + 6) as i32,
                        self.cursor_y as i32,
                        b,
                        size,
                        40,
                        FontStyle::SansBold,
                        None,
                    );
                }
            }

            for line in chunk {
                self.text.draw_text(
                    &mut self.canvas,
                    (CONTENT_LEFT + indent) as i32,
                    self.cursor_y as i32,
                    line,
                    size,
                    20,
                    FontStyle::Serif,
                    None,
                );
                self.cursor_y += line_h;
            }

            if quote {
                self.cursor_y += 7;
            }
            let y_end = self.cursor_y;
            let kind = if quote {
                BlockKind::BlockQuote
            } else if bullet.is_some() {
                BlockKind::ListItem
            } else {
                BlockKind::Paragraph
            };
            self.push_anchor(
                kind,
                y_start,
                y_end,
                source_file.map(str::to_string),
                source_lines,
                chunk.join(" "),
            );

            idx += take;
            if idx < lines.len() {
                self.flush_page()?;
                self.init_page_chrome();
            }
        }
        self.cursor_y += if bullet.is_some() { 10 } else { 18 };
        Ok(())
    }

    fn add_code_block(
        &mut self,
        code: &str,
        source_file: Option<&str>,
        source_lines: Option<(usize, usize)>,
    ) -> Result<()> {
        let size = 21.0;
        let line_h = 29u32;
        let pad_x = 16u32;
        let pad_y = 14u32;
        let max_chars = 64usize;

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
            let take = ((avail_h / line_h) as usize).max(1).min(wrapped.len() - idx);
            let chunk = &wrapped[idx..idx + take];
            let y_start = self.cursor_y;
            let box_h = chunk.len() as u32 * line_h + pad_y * 2;
            let box_rect = Rect::new(CONTENT_LEFT, y_start, CONTENT_WIDTH, box_h);

            self.canvas.fill_rect(box_rect, 243);
            self.canvas.stroke_rect(box_rect, 1, 185);
            self.cursor_y += pad_y;

            for line in chunk {
                self.text.draw_text(
                    &mut self.canvas,
                    (CONTENT_LEFT + pad_x) as i32,
                    self.cursor_y as i32,
                    line,
                    size,
                    25,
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
        self.cursor_y += 18;
        Ok(())
    }

    fn add_rule(&mut self) -> Result<()> {
        self.ensure_space(24)?;
        self.cursor_y += 8;
        self.canvas
            .draw_hline(CONTENT_LEFT, self.cursor_y, CONTENT_WIDTH, 2, 165);
        self.cursor_y += 16;
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<RenderedPage>> {
        self.flush_page()?;
        Ok(self.pages)
    }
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
    let mut list_index: Vec<Option<u64>> = Vec::new();
    let mut task_marker: Option<bool> = None;
    let mut buf = String::new();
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
                    buf.clear();
                    start_offset = Some(range.start);
                }
                Tag::Paragraph => {
                    buf.clear();
                    start_offset = Some(range.start);
                }
                Tag::CodeBlock(_) => {
                    buf.clear();
                    start_offset = Some(range.start);
                }
                Tag::BlockQuote(_) => {
                    in_quote = true;
                }
                Tag::List(first) => {
                    list_index.push(first);
                }
                Tag::Item => {
                    in_item = true;
                    task_marker = None;
                    buf.clear();
                    start_offset = Some(range.start);
                }
                _ => {}
            },
            Event::End(tag_end) => {
                let lines = start_offset.map(|s| (line_of(s), line_of(range.end)));
                match tag_end {
                    TagEnd::Heading(_) => {
                        if let Some(lvl) = heading_level.take() {
                            let _ = builder.add_heading(lvl, &buf, source_path, lines);
                        }
                        buf.clear();
                    }
                    TagEnd::Paragraph => {
                        if !in_item && !buf.trim().is_empty() {
                            let _ = builder.add_paragraph(&buf, in_quote, None, source_path, lines);
                            buf.clear();
                        }
                    }
                    TagEnd::CodeBlock => {
                        let _ = builder.add_code_block(&buf, source_path, lines);
                        buf.clear();
                    }
                    TagEnd::BlockQuote(_) => {
                        in_quote = false;
                    }
                    TagEnd::List(_) => {
                        list_index.pop();
                        builder.cursor_y = builder.cursor_y.saturating_add(8);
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
                            let s = format!("{}.", *n);
                            *n += 1;
                            s
                        } else {
                            "•".to_string()
                        };
                        if !buf.trim().is_empty() {
                            let _ = builder.add_paragraph(
                                &buf,
                                in_quote,
                                Some(&bullet),
                                source_path,
                                lines,
                            );
                        }
                        buf.clear();
                    }
                    _ => {}
                }
            }
            Event::Text(t) | Event::Code(t) => {
                buf.push_str(&t);
            }
            Event::SoftBreak => {
                buf.push(' ');
            }
            Event::HardBreak => {
                buf.push('\n');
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
        let md = "# Architecture Plan\n\nWe will replace xochitl with a fast Rust binary.\n\n- Sub-20ms pen ink\n- Inline margin replies\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n";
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
        assert_eq!(pages[0].meta.blocks[0].source_file.as_deref(), Some("plan.md"));
    }
}

use std::borrow::Cow;
use std::collections::HashMap;

use anyhow::{Context, Result};
use image::imageops::FilterType as ImgFilter;
use image::GrayImage;
use kainote_hal::{Canvas, FontStyle, TextRenderer};
use kainote_protocol::{
    BlockAnchor, BlockKind, DeviceProfile, DocCategory, DocKind, MarginLayout, PageMeta, Rect,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::reader::figures::{render_svg_for_eink, render_tex_via_command, GrayBitmap};

// Default (reMarkable 1 / WideWithMargin) editorial layout width exported for reader pre-rasterization.
pub const CONTENT_WIDTH: u32 = 1108;

/// Responsive page geometry and typography scaling derived from a `DeviceProfile`.
#[derive(Debug, Clone, Copy)]
pub struct PageGeometry {
    pub profile: DeviceProfile,
    pub page_w: u32,
    pub page_h: u32,
    pub content_left: u32,
    pub content_right: u32,
    pub content_width: u32,
    pub content_top: u32,
    pub content_bottom: u32,
    pub font_scale: f32,
}

impl PageGeometry {
    pub const fn for_profile(profile: DeviceProfile) -> Self {
        match profile.margin_layout {
            MarginLayout::WideWithMargin => Self {
                profile,
                page_w: profile.width,
                page_h: profile.height,
                content_left: 148,
                content_right: 1256,
                content_width: 1108,
                content_top: 108,
                content_bottom: 1784,
                font_scale: 1.0,
            },
            MarginLayout::CompactFullWidth => {
                // Balanced 6" 300-DPI Kindle PW3 (`1072x1448`) book layout:
                // crisp margins (`72px`) framing a `928px` measure with right-edge room for `C` pins.
                let left = 72;
                let right = profile.width - 72;
                Self {
                    profile,
                    page_w: profile.width,
                    page_h: profile.height,
                    content_left: left,
                    content_right: right,
                    content_width: right - left,
                    content_top: 86,
                    content_bottom: profile.height - 76,
                    font_scale: 0.88,
                }
            }
        }
    }
}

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

pub fn render_document(
    t: &str,
    c: DocCategory,
    k: DocKind,
    md: &str,
    s: Option<&str>,
) -> Result<Vec<RenderedPage>> {
    render_document_with_figures(t, c, k, md, s, &HashMap::new())
}

pub fn render_document_with_figures(
    t: &str,
    c: DocCategory,
    k: DocKind,
    md: &str,
    s: Option<&str>,
    figs: &HashMap<String, GrayBitmap>,
) -> Result<Vec<RenderedPage>> {
    render_document_with_options(t, c, k, md, s, figs, &[])
}

type Src<'a> = (Option<&'a str>, Option<(usize, usize)>);
type Pen = (f32, u8, FontStyle);

pub fn render_document_with_options(
    t: &str,
    c: DocCategory,
    k: DocKind,
    md: &str,
    s: Option<&str>,
    figs: &HashMap<String, GrayBitmap>,
    mcmd: &[String],
) -> Result<Vec<RenderedPage>> {
    render_document_for_profile(t, c, k, md, s, figs, mcmd, DeviceProfile::RM1)
}

#[allow(clippy::too_many_arguments)]
pub fn render_document_for_profile(
    t: &str,
    c: DocCategory,
    k: DocKind,
    md: &str,
    s: Option<&str>,
    figs: &HashMap<String, GrayBitmap>,
    mcmd: &[String],
    profile: DeviceProfile,
) -> Result<Vec<RenderedPage>> {
    let text = TextRenderer::load_system();
    let geom = PageGeometry::for_profile(profile);
    let mut b = PageBuilder::new((t, c, k, s), geom, &text, figs, mcmd);
    match k {
        DocKind::Markdown => render_markdown(&mut b, md, s),
        DocKind::PlainText => render_plaintext(&mut b, md, s),
        DocKind::Sketch => b.draw_dot_grid(),
    }
    b.finish()
}

pub fn tex_to_unicode(tex: &str) -> String {
    const MAP: &str = "varepsilon=ε|rightarrow=→|leftarrow=←|Rightarrow=⇒|subseteq=⊆|epsilon=ε|\
        varphi=φ|lambda=λ|approx=≈|partial=∂|forall=∀|exists=∃|subset=⊂|notin=∉|mapsto=↦|alpha=α|\
        gamma=γ|delta=δ|theta=θ|sigma=σ|omega=ω|Delta=Δ|Gamma=Γ|Omega=Ω|Sigma=Σ|Theta=Θ|times=×|\
        infty=∞|equiv=≡|nabla=∇|ldots=…|cdots=…|Lambda=Λ|beta=β|zeta=ζ|cdot=·|prod=∏|sqrt=√|\
        dots=…|text=|mathrm=|mathbf=|eta=η|rho=ρ|tau=τ|phi=φ|chi=χ|psi=ψ|Phi=Φ|leq=≤|geq=≥|neq=≠|\
        sim=∼|sum=∑|int=∫|cup=∪|cap=∩|log=log|exp=exp|min=min|max=max|sin=sin|cos=cos|tan=tan|\
        mu=μ|nu=ν|pi=π|Pi=Π|le=≤|ge=≥|ne=≠|pm=±|to=→|in=∈|ln=ln";
    let cs: Vec<char> = tex.trim().chars().collect();
    let (mut out, mut i) = (String::with_capacity(cs.len()), 0);
    while i < cs.len() {
        match cs[i] {
            '\\' => {
                let s = i + 1;
                i = s + cs[s..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .count();
                let cmd: String = cs[s..i].iter().collect();
                if cmd == "frac" {
                    let (n, i1) = take_tex_group(&cs, i);
                    let (d, i2) = take_tex_group(&cs, i1);
                    out.push_str(&format!(
                        "({})/({})",
                        tex_to_unicode(&n),
                        tex_to_unicode(&d)
                    ));
                    i = i2;
                } else if let Some(r) = MAP.split('|').find_map(|kv| {
                    kv.split_once('=')
                        .filter(|&(k, _)| k == cmd)
                        .map(|(_, v)| v)
                }) {
                    out.push_str(r);
                    i += usize::from(i < cs.len() && cs[i] == ' ' && !r.is_empty());
                } else if cmd.is_empty() && i < cs.len() {
                    out.push(cs[i]);
                    i += 1;
                } else {
                    out.push_str(&cmd);
                }
            }
            '^' | '_' => {
                let (s, d) = if cs[i] == '^' {
                    ("0123456789+-ni", "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻ⁿⁱ")
                } else {
                    ("0123456789+-ijkn", "₀₁₂₃₄₅₆₇₈₉₊₋ᵢⱼₖₙ")
                };
                let (grp, ni) = take_tex_group(&cs, i + 1);
                let map_c = |c: char| {
                    s.chars()
                        .zip(d.chars())
                        .find(|&(a, _)| a == c)
                        .map(|(_, b)| b)
                };
                if let Some(m) = grp
                    .chars()
                    .map(map_c)
                    .collect::<Option<String>>()
                    .filter(|m| !m.is_empty())
                {
                    out.push_str(&m);
                } else {
                    out.push(cs[i]);
                    out.push_str(&tex_to_unicode(&grp));
                }
                i = ni;
            }
            '{' | '}' => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn take_tex_group(cs: &[char], i: usize) -> (String, usize) {
    let i = i + cs[i..].iter().take_while(|&&c| c == ' ').count();
    if i >= cs.len() || cs[i] != '{' {
        return cs
            .get(i)
            .map_or((String::new(), i), |c| (c.to_string(), i + 1));
    }
    let mut depth = 1usize;
    for (idx, &ch) in cs.iter().enumerate().skip(i + 1) {
        depth = if ch == '{' {
            depth + 1
        } else if ch == '}' {
            depth - 1
        } else {
            depth
        };
        if depth == 0 {
            return (cs[i + 1..idx].iter().collect(), idx + 1);
        }
    }
    (cs[i + 1..].iter().collect(), cs.len())
}

fn clean_source_label(source: Option<&str>) -> Option<String> {
    let raw = source?.trim().strip_prefix("").filter(|s| !s.is_empty())?;
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"));
    let seg = rest.map_or_else(
        || raw.rsplit('/').next().unwrap_or(raw),
        |r| r.split('/').next().unwrap_or(r),
    );
    Some(seg.strip_prefix("www.").unwrap_or(seg).to_ascii_uppercase())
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
    geom: PageGeometry,
    text: &'a TextRenderer,
    figures: &'a HashMap<String, GrayBitmap>,
    math_command: &'a [String],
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
        doc: (&str, DocCategory, DocKind, Option<&str>),
        geom: PageGeometry,
        text: &'a TextRenderer,
        figures: &'a HashMap<String, GrayBitmap>,
        math_command: &'a [String],
    ) -> Self {
        let (title, category, kind, source_path) = doc;
        let mut pb = Self {
            title: title.to_string(),
            title_norm: normalize_title_cmp(title),
            source_label: clean_source_label(source_path),
            category,
            kind,
            geom,
            text,
            figures,
            math_command,
            canvas: Canvas::new(geom.page_w, geom.page_h),
            pages: Vec::new(),
            current_blocks: Vec::new(),
            cursor_y: geom.content_top,
            block_seq: 0,
            section_seq: 0,
            seen_body_block: false,
        };
        pb.init_page_chrome();
        pb
    }

    #[inline]
    fn fs(&self, base: f32) -> f32 {
        base * self.geom.font_scale
    }

    #[inline]
    fn lh(&self, base: u32) -> u32 {
        (base as f32 * self.geom.font_scale).round().max(1.0) as u32
    }

    fn put(&mut self, x: i32, y: i32, s: &str, p: Pen) -> f32 {
        self.text
            .draw_text(&mut self.canvas, x, y, s, p.0, p.1, p.2, None)
    }

    fn put_clip(&mut self, x: i32, y: i32, s: &str, p: Pen, clip: Rect) {
        self.text
            .draw_text(&mut self.canvas, x, y, s, p.0, p.1, p.2, Some(clip));
    }

    fn init_page_chrome(&mut self) {
        let left = self.geom.content_left;
        let right = self.geom.content_right;
        let width = self.geom.content_width;
        let top = self.geom.content_top;

        self.canvas.clear(255);
        self.cursor_y = top;
        if self.kind == DocKind::Sketch {
            return;
        }
        let mono = FontStyle::Mono;
        if self.pages.is_empty() {
            let badge = self.category.badge();
            let b_sz = self.fs(16.5);
            let badge_w = (self.text.measure_width(badge, b_sz, mono) as u32 + 24).max(76);
            self.canvas
                .fill_rect(Rect::new(left, self.cursor_y, badge_w, 28), 18);
            self.put(
                (left + 12) as i32,
                (self.cursor_y + 6) as i32,
                badge,
                (b_sz, 255, mono),
            );

            if let Some(src) = self.source_label.clone() {
                let mx = left + badge_w + 18;
                let s_sz = self.fs(17.0);
                let fit = self
                    .text
                    .fit_text(&src, s_sz, mono, right.saturating_sub(mx) as f32);
                self.put(
                    mx as i32,
                    (self.cursor_y + 6) as i32,
                    &fit,
                    (s_sz, 110, mono),
                );
            }

            self.cursor_y += self.lh(46);
            let h1_sz = self.fs(48.0);
            let h1_adv = self.lh(58);
            let h1 = (h1_sz, 12, FontStyle::SansBold);
            for line in self
                .text
                .wrap_text(&self.title, h1_sz, h1.2, width as f32)
                .iter()
                .take(3)
            {
                self.put(left as i32, self.cursor_y as i32, line, h1);
                self.cursor_y += h1_adv;
            }
            self.cursor_y += 10;
            self.canvas.draw_hline(left, self.cursor_y, width, 3, 20);
            self.canvas
                .draw_hline(left, self.cursor_y + 6, width, 1, 150);
            self.cursor_y += self.lh(34);
        } else {
            let run_sz = self.fs(15.0);
            let run_y = top.saturating_sub(34) as i32;
            let rule_y = top.saturating_sub(12);
            let run = self.text.fit_text(
                &self.title.to_ascii_uppercase(),
                run_sz,
                mono,
                width.saturating_sub(140) as f32,
            );
            self.put(left as i32, run_y, &run, (run_sz, 135, mono));
            let cat = self.category.badge();
            let cw = self.text.measure_width(cat, run_sz, mono);
            self.put(
                (right as f32 - cw).round() as i32,
                run_y,
                cat,
                (run_sz, 145, mono),
            );
            self.canvas.draw_hline(left, rule_y, width, 1, 205);
            self.cursor_y = top + 12;
        }
    }

    fn draw_page_folio(&mut self, page_idx: usize) {
        if self.kind != DocKind::Sketch {
            let f_sz = self.fs(16.5);
            let folio = format!("— {:02} —", page_idx + 1);
            let fw = self.text.measure_width(&folio, f_sz, FontStyle::Mono);
            let fx = (self.geom.content_left as f32 + (self.geom.content_width as f32 - fw) * 0.5)
                .round() as i32;
            let fy = (self.geom.content_bottom + 30) as i32;
            self.put(fx, fy, &folio, (f_sz, 125, FontStyle::Mono));
        }
    }

    fn draw_dot_grid(&mut self) {
        let step = if self.geom.profile.is_compact() {
            32
        } else {
            36
        };
        let x0 = self.geom.content_left.saturating_sub(56).max(32);
        let x1 = self.geom.page_w.saturating_sub(56);
        for y in (self.geom.content_top + 24..self.geom.content_bottom).step_by(step) {
            for x in (x0..x1).step_by(step) {
                self.canvas.fill_rect(Rect::new(x, y, 2, 2), 185);
            }
        }
        let label = format!("SKETCHPAD  //  {}", self.title.to_ascii_uppercase());
        self.put(
            x0 as i32,
            self.geom.content_top.saturating_sub(20) as i32,
            &label,
            (self.fs(18.0), 115, FontStyle::Mono),
        );
    }

    fn flush_page(&mut self) -> Result<()> {
        let index = self.pages.len();
        self.draw_page_folio(index);
        let (png_bytes, rle_bytes) = (
            encode_grayscale_png(&self.canvas)?,
            kainote_protocol::rle::encode_rle(&self.canvas.pixels),
        );
        let (width, height, blocks) = (
            self.canvas.width,
            self.canvas.height,
            std::mem::take(&mut self.current_blocks),
        );
        let meta = PageMeta {
            index,
            width,
            height,
            margin_divider_x: self.geom.profile.margin_divider_x,
            blocks,
        };
        self.pages.push(RenderedPage {
            meta,
            png_bytes,
            rle_bytes,
        });
        Ok(())
    }

    /// `<!-- pagebreak -->`: continue on a fresh page, unless nothing is on this one yet
    /// (the masthead alone does not count).
    fn page_break(&mut self) -> Result<()> {
        if !self.current_blocks.is_empty() {
            self.flush_page()?;
            self.init_page_chrome();
        }
        Ok(())
    }

    fn ensure_space(&mut self, needed_h: u32) -> Result<()> {
        if self.cursor_y + needed_h > self.geom.content_bottom
            && self.cursor_y > self.geom.content_top + 40
        {
            self.flush_page()?;
            self.init_page_chrome();
        }
        Ok(())
    }

    fn anchor(&mut self, kind: BlockKind, y: (u32, u32), src: Src<'_>, excerpt: String) {
        self.block_seq += 1;
        let h = y.1.saturating_sub(y.0).max(20);
        let left = self.geom.content_left;
        let right = self.geom.content_right;
        let bbox = Rect::new(left, y.0, self.geom.content_width, h);
        let margin_bbox = Rect::new(right, y.0, self.geom.page_w.saturating_sub(right), h);
        let id = format!("b{:03}", self.block_seq);
        let (page, source_file, source_lines) =
            (self.pages.len(), src.0.map(str::to_string), src.1);
        let text_excerpt = excerpt.trim().chars().take(320).collect();
        self.current_blocks.push(BlockAnchor {
            id,
            page,
            kind,
            bbox,
            margin_bbox,
            source_file,
            source_lines,
            text_excerpt,
        });
    }

    fn is_duplicate_masthead_title(&self, candidate: &str) -> bool {
        if self.seen_body_block || self.title_norm.len() < 4 {
            return false;
        }
        let c = normalize_title_cmp(candidate);
        !c.is_empty()
            && (c == self.title_norm
                || self.title_norm.ends_with(&c)
                || c.ends_with(&self.title_norm))
    }

    fn add_heading(&mut self, level: u8, text_str: &str, src: Src<'_>) -> Result<()> {
        let clean = text_str.trim();
        if clean.is_empty() || (level <= 2 && self.is_duplicate_masthead_title(clean)) {
            return Ok(());
        }
        let left = self.geom.content_left;
        let width = self.geom.content_width;
        self.seen_body_block = true;
        let (size, line_h, pad_top, pad_bot) = match level {
            1 => (self.fs(38.0), self.lh(48), self.lh(34), self.lh(18)),
            2 => (self.fs(33.0), self.lh(43), self.lh(34), self.lh(16)),
            _ => (self.fs(27.5), self.lh(37), self.lh(24), self.lh(12)),
        };
        let kicker_h = u32::from(level == 2) * self.lh(24);
        let lines = self
            .text
            .wrap_text(clean, size, FontStyle::SansBold, width as f32);
        self.ensure_space(pad_top + kicker_h + lines.len() as u32 * line_h + pad_bot + 16)?;
        self.cursor_y += u32::from(self.cursor_y > self.geom.content_top + 24) * pad_top;
        let y0 = self.cursor_y;
        if level == 2 {
            self.section_seq += 1;
            let k = format!("§ {:02}", self.section_seq);
            self.put(
                left as i32,
                y0 as i32,
                &k,
                (self.fs(16.5), 115, FontStyle::Mono),
            );
            self.cursor_y += kicker_h;
        }
        for line in &lines {
            self.put(
                left as i32,
                self.cursor_y as i32,
                line,
                (size, 14, FontStyle::SansBold),
            );
            self.cursor_y += line_h;
        }
        if level <= 2 {
            self.canvas.draw_hline(
                left,
                self.cursor_y + 6,
                if level == 1 { 128 } else { 84 },
                3,
                25,
            );
            self.cursor_y += 14;
        }
        self.anchor(
            BlockKind::Heading(level),
            (y0, self.cursor_y),
            src,
            clean.to_string(),
        );
        self.cursor_y += pad_bot;
        Ok(())
    }

    fn measure_word(&self, w: &StyledWord, sz: f32) -> f32 {
        let code_pad = self.fs(5.5);
        match w.style {
            SpanStyle::Normal => self.text.measure_width(&w.text, sz, FontStyle::Serif),
            SpanStyle::Bold => self.text.measure_width(&w.text, sz, FontStyle::SerifBold),
            SpanStyle::Italic => self.text.measure_width(&w.text, sz, FontStyle::SerifItalic),
            SpanStyle::Code => {
                self.text
                    .measure_width(&w.text, sz - code_pad, FontStyle::Mono)
                    + 14.0
            }
        }
    }

    fn wrap_spans(&self, spans: &[InlineSpan], base_size: f32, max_w: f32) -> Vec<Vec<StyledWord>> {
        let (mut tokens, mut psp) = (Vec::<StyledWord>::new(), false);
        let mk = |t: &str, style, space_before| StyledWord {
            text: t.to_string(),
            style,
            space_before,
        };
        for span in spans {
            let (lead, trail) = (
                span.text.starts_with(char::is_whitespace),
                span.text.ends_with(char::is_whitespace),
            );
            if span.style == SpanStyle::Code {
                if let Some(t) = Some(span.text.trim()).filter(|t| !t.is_empty()) {
                    tokens.push(mk(t, SpanStyle::Code, !tokens.is_empty() && (psp || lead)));
                    psp = trail;
                }
                continue;
            }
            let mut first = true;
            for part in span.text.split_whitespace() {
                tokens.push(mk(
                    part,
                    span.style,
                    !tokens.is_empty() && (!first || psp || lead),
                ));
                first = false;
            }
            psp = (first && !span.text.is_empty()) || (!first && trail);
        }
        let sp_w = self
            .text
            .measure_width(" ", base_size, FontStyle::Serif)
            .max(6.5);
        let (mut lines, mut cur, mut cw) = (Vec::new(), Vec::<StyledWord>::new(), 0.0f32);
        for mut tok in tokens {
            let ww = self.measure_word(&tok, base_size);
            if !cur.is_empty() && cw + if tok.space_before { sp_w } else { 0.0 } + ww > max_w {
                lines.push(std::mem::take(&mut cur));
                cw = 0.0;
            }
            tok.space_before &= !cur.is_empty();
            cw += if tok.space_before { sp_w } else { 0.0 } + ww;
            cur.push(tok);
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
    }

    fn add_rich_paragraph(
        &mut self,
        spans: &[InlineSpan],
        quote: bool,
        li: Option<(&str, usize)>,
        src: Src<'_>,
    ) -> Result<()> {
        let plain: String = spans.iter().map(|s| s.text.as_str()).collect();
        let trimmed = plain.trim();
        if trimmed.is_empty()
            || (!quote && li.is_none() && self.is_duplicate_masthead_title(trimmed))
        {
            return Ok(());
        }
        self.seen_body_block = true;

        let left = self.geom.content_left;
        let width = self.geom.content_width;
        let (size, line_h, vpad) = if quote {
            (self.fs(27.5), self.lh(42), self.lh(28))
        } else {
            (self.fs(29.0), self.lh(45), 0u32)
        };
        let sp_w = self
            .text
            .measure_width(" ", size, FontStyle::Serif)
            .max(6.5);
        let d_ind = li
            .map(|(_, d)| (d.min(4) as u32) * self.lh(36))
            .unwrap_or(0);
        let b_ind = match (quote, li) {
            (true, _) => 34,
            (_, Some((b, _))) if b == "•" || b.is_empty() => 34,
            (_, Some((b, _))) => (self
                .text
                .measure_width(b, self.fs(23.0), FontStyle::Mono)
                .ceil() as u32
                + 18)
                .max(40),
            _ => 0,
        };
        let indent = d_ind + b_ind;
        let lines = self.wrap_spans(
            spans,
            size,
            width.saturating_sub(indent + u32::from(quote) * 22) as f32,
        );
        let mut idx = 0usize;
        while idx < lines.len() {
            if self.cursor_y + line_h + vpad + 8 > self.geom.content_bottom {
                self.flush_page()?;
                self.init_page_chrome();
                continue;
            }
            let take = (lines.len() - idx).min(
                ((self
                    .geom
                    .content_bottom
                    .saturating_sub(self.cursor_y + vpad + 8))
                    / line_h)
                    .max(1) as usize,
            );
            let chunk = &lines[idx..idx + take];
            let (y0, block_h) = (self.cursor_y, chunk.len() as u32 * line_h + vpad);

            if quote {
                self.canvas
                    .fill_rect(Rect::new(left, y0, width, block_h), 246);
                self.canvas.fill_rect(Rect::new(left, y0, 5, block_h), 24);
                self.cursor_y += vpad / 2;
            }
            if let Some((b, d)) = (idx == 0)
                .then_some(li)
                .flatten()
                .filter(|(b, _)| !b.is_empty())
            {
                let bx = left + d_ind;
                let sq = Rect::new(bx + 10, self.cursor_y + self.lh(13), 8, 8);
                if b != "•" {
                    self.put(
                        (bx + 4) as i32,
                        (self.cursor_y + 4) as i32,
                        b,
                        (self.fs(22.5), 35, FontStyle::Mono),
                    );
                } else if d == 0 {
                    self.canvas.fill_rect(sq, 24);
                } else {
                    self.canvas.stroke_rect(sq, 2, 35);
                }
            }
            for line in chunk {
                let mut pen_x = (left + indent) as f32;
                for word in line {
                    pen_x += if word.space_before { sp_w } else { 0.0 };
                    let (px, py) = (pen_x.round() as i32, self.cursor_y as i32);
                    if word.style == SpanStyle::Code {
                        let c_sz = size - self.fs(5.5);
                        let pw = self
                            .text
                            .measure_width(&word.text, c_sz, FontStyle::Mono)
                            .ceil() as u32
                            + 12;
                        let (asc, desc) = self.text.line_metrics(c_sz, FontStyle::Mono);
                        let pill_y = self.cursor_y + 4;
                        let text_y = pill_y + 4;
                        let bottom = (text_y as f32 + asc + desc).ceil() as u32 + 3;
                        let pill_h = bottom
                            .saturating_sub(pill_y)
                            .clamp(self.lh(29), line_h.saturating_sub(self.lh(8)));
                        let pill = Rect::new(px as u32, pill_y, pw, pill_h);
                        self.canvas.fill_rect(pill, 240);
                        self.canvas.stroke_rect(pill, 1, 200);
                        self.put_clip(
                            (pill.x + 6) as i32,
                            text_y as i32,
                            &word.text,
                            (c_sz, 18, FontStyle::Mono),
                            pill,
                        );
                        pen_x += pw as f32 + 2.0;
                    } else {
                        let p = match word.style {
                            SpanStyle::Bold => (size, 10, FontStyle::SerifBold),
                            SpanStyle::Italic => (size, 22, FontStyle::SerifItalic),
                            _ => (
                                size,
                                18,
                                if quote {
                                    FontStyle::SerifItalic
                                } else {
                                    FontStyle::Serif
                                },
                            ),
                        };
                        pen_x += self.put(px, py, &word.text, p);
                    }
                }
                self.cursor_y += line_h;
            }
            self.cursor_y += u32::from(quote) * (vpad / 2);
            let kind = if quote {
                BlockKind::BlockQuote
            } else if li.is_some() {
                BlockKind::ListItem
            } else {
                BlockKind::Paragraph
            };
            let ex = chunk
                .iter()
                .flat_map(|l| l.iter().map(|w| w.text.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            self.anchor(kind, (y0, self.cursor_y), src, ex);
            idx += take;
            if idx < lines.len() {
                self.flush_page()?;
                self.init_page_chrome();
            }
        }
        self.cursor_y += u32::from(!lines.is_empty())
            * if li.is_some() {
                self.lh(13)
            } else {
                self.lh(24)
            };
        Ok(())
    }

    fn add_paragraph(&mut self, s: &str, src: Src<'_>) -> Result<()> {
        self.add_rich_paragraph(
            &[InlineSpan {
                text: s.to_string(),
                style: SpanStyle::Normal,
            }],
            false,
            None,
            src,
        )
    }

    fn add_figure(&mut self, bmp: &GrayBitmap, cap: &str, src: Src<'_>) -> Result<()> {
        self.add_bitmap(bmp, (BlockKind::Figure, cap, None, true), src)
    }

    fn add_bitmap(
        &mut self,
        bmp: &GrayBitmap,
        m: (BlockKind, &str, Option<&str>, bool),
        src: Src<'_>,
    ) -> Result<()> {
        if bmp.width == 0 || bmp.height == 0 || bmp.pixels.is_empty() {
            return Ok(());
        }
        self.seen_body_block = true;
        let left = self.geom.content_left;
        let width = self.geom.content_width;
        let cap_sz = self.fs(21.5);
        let cap_lh = self.lh(30);
        let (cap, it) = (m.1.trim(), FontStyle::SerifItalic);
        let cap_lines = if cap.is_empty() {
            Vec::new()
        } else {
            self.text.wrap_text(cap, cap_sz, it, width as f32)
        };
        let cap_h = u32::from(!cap_lines.is_empty()) * (10 + cap_lines.len() as u32 * cap_lh);
        let max_h = self
            .geom
            .content_bottom
            .saturating_sub(self.geom.content_top + 40 + cap_h)
            .max(80);
        let (dw, dh, px): (u32, u32, Cow<'_, [u8]>) = if bmp.height > max_h || bmp.width > width {
            let s = (width as f32 / bmp.width as f32).min(max_h as f32 / bmp.height as f32);
            let (nw, nh) = (
                ((bmp.width as f32 * s).round() as u32).clamp(1, width),
                ((bmp.height as f32 * s).round() as u32).clamp(1, max_h),
            );
            let Some(img) = GrayImage::from_raw(bmp.width, bmp.height, bmp.pixels.clone()) else {
                return Ok(());
            };
            (
                nw,
                nh,
                Cow::Owned(image::imageops::resize(&img, nw, nh, ImgFilter::Triangle).into_raw()),
            )
        } else {
            (bmp.width, bmp.height, Cow::Borrowed(&bmp.pixels))
        };

        if self.cursor_y + dh + cap_h + 8 > self.geom.content_bottom
            && !self.current_blocks.is_empty()
        {
            self.flush_page()?;
            self.init_page_chrome();
        }
        let (y0, dx) = (self.cursor_y, left + width.saturating_sub(dw) / 2);
        self.canvas.blit_gray(dx, y0, dw, dh, &px);
        if m.3 {
            self.canvas.stroke_rect(Rect::new(dx, y0, dw, dh), 1, 205);
        }
        self.cursor_y += dh + u32::from(!cap_lines.is_empty()) * 10;
        for l in &cap_lines {
            let lx = left as f32
                + (width as f32 - self.text.measure_width(l, cap_sz, it)).max(0.0) * 0.5;
            self.put(lx.round() as i32, self.cursor_y as i32, l, (cap_sz, 60, it));
            self.cursor_y += cap_lh;
        }
        let ex =
            m.2.or((!cap.is_empty()).then_some(cap))
                .unwrap_or("Figure")
                .to_string();
        self.anchor(m.0, (y0, self.cursor_y), src, ex);
        self.cursor_y += self.lh(24);
        Ok(())
    }

    fn add_display_math(&mut self, tex: &str, src: Src<'_>) -> Result<()> {
        let (raw, it) = (tex.trim(), FontStyle::SerifItalic);
        if raw.is_empty() {
            return Ok(());
        }
        let left = self.geom.content_left;
        let width = self.geom.content_width;
        if let Some(bmp) = render_tex_via_command(raw, true, self.math_command, width) {
            return self.add_bitmap(&bmp, (BlockKind::Math, "", Some(raw), false), src);
        }
        self.seen_body_block = true;
        let m_sz = self.fs(30.0);
        let m_lh = self.lh(44);
        let uni = tex_to_unicode(raw);
        let lines = self
            .text
            .wrap_text(&uni, m_sz, it, width.saturating_sub(96) as f32);
        let box_h = lines.len() as u32 * m_lh + 24;
        self.ensure_space(box_h + 12)?;
        let (y0, br) = (
            self.cursor_y,
            Rect::new(left + 20, self.cursor_y, width - 40, box_h),
        );
        self.canvas.fill_rect(br, 248);
        self.canvas.draw_vline(br.x, br.y, br.h, 3, 95);
        self.cursor_y += 12;
        for line in &lines {
            let lx = left as f32
                + (width as f32 - self.text.measure_width(line, m_sz, it)).max(48.0) * 0.5;
            self.put_clip(
                lx.round() as i32,
                self.cursor_y as i32,
                line,
                (m_sz, 16, it),
                br,
            );
            self.cursor_y += m_lh;
        }
        self.cursor_y += 12;
        let ex = if uni == raw {
            uni
        } else {
            format!("{uni} ({raw})")
        };
        self.anchor(BlockKind::Math, (y0, self.cursor_y), src, ex);
        self.cursor_y += 22;
        Ok(())
    }

    fn add_table(&mut self, head: &[String], rows: &[Vec<String>], src: Src<'_>) -> Result<()> {
        let cols = rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(head.len())
            .min(5);
        let mut all: Vec<(bool, &[String])> = if head.is_empty() {
            Vec::new()
        } else {
            vec![(true, head)]
        };
        all.extend(rows.iter().map(|r| (false, r.as_slice())));
        if cols == 0 || all.is_empty() {
            return Ok(());
        }
        self.seen_body_block = true;

        let left = self.geom.content_left;
        let width = self.geom.content_width;
        let hdr_sz = self.fs(22.0);
        let cell_sz = self.fs(23.0);
        let row_step = self.lh(31);
        let row_pad = self.lh(20);

        let mut weights = vec![96.0f32; cols];
        for &(is_h, row) in &all {
            let (sz, st) = if is_h {
                (hdr_sz, FontStyle::SansBold)
            } else {
                (cell_sz, FontStyle::Serif)
            };
            for (c, cell) in row.iter().take(cols).enumerate() {
                weights[c] =
                    weights[c].max((self.text.measure_width(cell, sz, st) + 28.0).min(480.0));
            }
        }
        let (sum_w, mut col_w, mut used) = (weights.iter().sum::<f32>(), vec![0u32; cols], 0u32);
        for c in 0..cols {
            let prop = ((weights[c] / sum_w) * width as f32).round() as u32;
            col_w[c] = if c + 1 == cols {
                width.saturating_sub(used).max(60)
            } else {
                prop.clamp(80, width.saturating_sub(used + 80))
            };
            used += col_w[c];
        }

        let (mut y0, mut open, mut excerpt) = (self.cursor_y, false, Vec::new());
        for (is_hdr, row) in all {
            excerpt.push(row[..row.len().min(cols)].join(" | "));
            let p = if is_hdr {
                (hdr_sz, 12, FontStyle::SansBold)
            } else {
                (cell_sz, 20, FontStyle::Serif)
            };
            let wrap_c = |c: usize| {
                self.text.wrap_text(
                    row.get(c).map_or("", String::as_str),
                    p.0,
                    p.2,
                    col_w[c].saturating_sub(20).max(40) as f32,
                )
            };
            let cells: Vec<Vec<String>> = (0..cols).map(wrap_c).collect();
            let row_h =
                cells.iter().map(Vec::len).max().unwrap_or(1).max(1) as u32 * row_step + row_pad;

            if self.cursor_y + row_h + 8 > self.geom.content_bottom
                && !self.current_blocks.is_empty()
            {
                if open {
                    self.canvas.draw_hline(left, self.cursor_y, width, 2, 35);
                    let ex = std::mem::take(&mut excerpt).join(" / ");
                    self.anchor(BlockKind::Table, (y0, self.cursor_y + 2), src, ex);
                }
                self.flush_page()?;
                self.init_page_chrome();
                open = false;
            }
            if !open {
                y0 = self.cursor_y;
                self.canvas.draw_hline(left, y0, width, 2, 24);
                self.cursor_y += 2;
                open = true;
            }
            let ry = self.cursor_y;
            if is_hdr {
                self.canvas
                    .fill_rect(Rect::new(left, ry, width, row_h), 240);
            }
            let mut cx = left;
            for (c, clines) in cells.iter().enumerate() {
                let clip = Rect::new(cx, ry, col_w[c], row_h);
                for (li, ltxt) in clines.iter().enumerate() {
                    self.put_clip(
                        (cx + 10) as i32,
                        (ry + 10 + li as u32 * row_step) as i32,
                        ltxt,
                        p,
                        clip,
                    );
                }
                cx += col_w[c];
            }
            self.cursor_y += row_h;
            let (th, col) = if is_hdr { (2, 28) } else { (1, 195) };
            self.canvas.draw_hline(left, self.cursor_y, width, th, col);
            self.cursor_y += th;
        }
        if open {
            self.canvas.draw_hline(left, self.cursor_y, width, 2, 35);
            self.cursor_y += 2;
            self.anchor(
                BlockKind::Table,
                (y0, self.cursor_y),
                src,
                excerpt.join(" / "),
            );
        }
        self.cursor_y += self.lh(24);
        Ok(())
    }

    fn add_code_block(&mut self, code: &str, src: Src<'_>) -> Result<()> {
        self.seen_body_block = true;
        let left = self.geom.content_left;
        let width = self.geom.content_width;
        let code_sz = self.fs(21.5);
        let char_w = self
            .text
            .measure_width("M", code_sz, FontStyle::Mono)
            .max(8.0);
        let pad_x = 22u32;
        let max_c = if self.geom.profile.is_compact() {
            ((width.saturating_sub(pad_x * 2) as f32 / char_w).floor() as usize).clamp(32, 72)
        } else {
            72usize
        };
        let (line_h, pad_y, pen) = (self.lh(32), self.lh(16), (code_sz, 22, FontStyle::Mono));
        let mut wrapped: Vec<String> = Vec::new();
        for raw in code.lines() {
            let exp = raw.replace('\t', "    ");
            let cs: Vec<char> = exp.chars().collect();
            if cs.len() <= max_c {
                wrapped.push(exp);
            } else {
                wrapped.extend(cs.chunks(max_c).map(|c| c.iter().collect()));
            }
        }
        let mut idx = 0usize;
        while idx < wrapped.len() {
            let avail_h = self
                .geom
                .content_bottom
                .saturating_sub(self.cursor_y + pad_y * 2 + 8);
            if avail_h < line_h {
                self.flush_page()?;
                self.init_page_chrome();
                continue;
            }
            let take = ((avail_h / line_h) as usize)
                .max(1)
                .min(wrapped.len() - idx);
            let chunk = &wrapped[idx..idx + take];
            let (y0, box_h) = (self.cursor_y, chunk.len() as u32 * line_h + pad_y * 2);
            let box_rect = Rect::new(left, y0, width, box_h);

            self.canvas.fill_rect(box_rect, 244);
            self.canvas.stroke_rect(box_rect, 2, 175);
            self.canvas
                .fill_rect(Rect::new(box_rect.x, box_rect.y, 6, box_rect.h), 40);
            self.cursor_y += pad_y;
            for line in chunk {
                self.put_clip(
                    (left + pad_x) as i32,
                    self.cursor_y as i32,
                    line,
                    pen,
                    box_rect,
                );
                self.cursor_y += line_h;
            }
            self.cursor_y += pad_y;
            self.anchor(
                BlockKind::CodeBlock,
                (y0, self.cursor_y),
                src,
                chunk.join("\n"),
            );
            idx += take;
            if idx < wrapped.len() {
                self.flush_page()?;
                self.init_page_chrome();
            }
        }
        self.cursor_y += if wrapped.is_empty() { 0 } else { self.lh(24) };
        Ok(())
    }

    fn add_rule(&mut self) -> Result<()> {
        self.ensure_space(36)?;
        self.cursor_y += 14;
        let left = self.geom.content_left;
        let right = self.geom.content_right;
        let inset = if self.geom.profile.is_compact() {
            110
        } else {
            180
        };
        let mid = left + self.geom.content_width / 2;
        self.canvas.draw_hline(
            left + inset,
            self.cursor_y + 4,
            mid.saturating_sub(left + inset + 50),
            1,
            190,
        );
        for dx in [-22, 0, 22] {
            self.canvas
                .fill_circle(mid as i32 + dx, self.cursor_y as i32 + 4, 3, 95);
        }
        self.canvas.draw_hline(
            mid + 50,
            self.cursor_y + 4,
            right.saturating_sub(inset + mid + 50),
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
    if !text.is_empty() {
        if let Some(last) = spans
            .last_mut()
            .filter(|l| l.style == style && style != SpanStyle::Code)
        {
            last.text.push_str(text);
        } else {
            spans.push(InlineSpan {
                text: text.to_string(),
                style,
            });
        }
    }
}

fn extract_svg_caption(svg: &str) -> String {
    let Ok(doc) = roxmltree::Document::parse(svg.trim()) else {
        return "Diagram".into();
    };
    let find_t = |t: &str| {
        doc.descendants()
            .find(|n| n.has_tag_name(t))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    ["title", "desc"]
        .into_iter()
        .find_map(find_t)
        .unwrap_or("Diagram")
        .to_string()
}

#[derive(Default)]
struct MdState {
    heading_level: Option<u8>,
    start_offset: Option<usize>,
    table_start: Option<usize>,
    flags: u8, // 1=quote, 2=code, 4=svg_fence, 8=table, 16=table_head, 32=table_cell
    depths: [usize; 3], // [item, bold, italic]
    item_flushed: Vec<bool>,
    list_index: Vec<Option<u64>>,
    task_marker: Option<bool>,
    bufs: [String; 3], // [plain, image_alt, cell]
    spans_buf: Vec<InlineSpan>,
    image_target: Option<(String, String)>,
    table_head: Vec<String>,
    cur_row: Vec<String>,
    table_rows: Vec<Vec<String>>,
}

impl MdState {
    fn has(&self, bit: u8) -> bool {
        self.flags & bit != 0
    }
    fn set(&mut self, bit: u8, on: bool) {
        self.flags = if on {
            self.flags | bit
        } else {
            self.flags & !bit
        };
    }
    fn reset(&mut self, off: usize) {
        self.bufs[0].clear();
        self.spans_buf.clear();
        self.start_offset = Some(off);
    }

    fn flush(&mut self, b: &mut PageBuilder, src: Src<'_>, item: usize) {
        if self.spans_buf.is_empty() {
            return;
        }
        let list_opt = (item > 0).then(|| {
            let bul = if self.item_flushed.last().copied().unwrap_or(false) {
                String::new()
            } else {
                if let Some(f) = self.item_flushed.last_mut() {
                    *f = true;
                }
                match (self.task_marker.take(), self.list_index.last_mut()) {
                    (Some(c), _) => if c { "[x]" } else { "[ ]" }.into(),
                    (_, Some(Some(n))) => {
                        let s = format!("{:02}.", *n);
                        *n += 1;
                        s
                    }
                    _ => "•".into(),
                }
            };
            (bul, self.list_index.len().saturating_sub(1))
        });
        let lref = list_opt.as_ref().map(|(s, d)| (s.as_str(), *d));
        // Ignore PNG encoding failure on individual block flush during pagination.
        let _ = b.add_rich_paragraph(&self.spans_buf, self.has(1), lref, src);
        self.spans_buf.clear();
    }

    fn push_inline(&mut self, text: &str, style: SpanStyle, raw_brk: &str) {
        if self.image_target.is_some() {
            self.bufs[1].push_str(text);
        } else if self.has(32) {
            self.bufs[2].push_str(text);
        } else if self.heading_level.is_some() || self.has(2) {
            self.bufs[0].push_str(if raw_brk.is_empty() { text } else { raw_brk });
        } else if !self.has(8) {
            push_span(&mut self.spans_buf, text, style);
        }
    }
}

fn render_markdown(builder: &mut PageBuilder, content: &str, source_path: Option<&str>) {
    let opts = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_TABLES
        | Options::ENABLE_MATH;
    let mut st = MdState::default();
    let line_of = |off: usize| {
        content[..off.min(content.len())]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1
    };
    let at = |s: Option<usize>, e: usize| (source_path, s.map(|s| (line_of(s), line_of(e))));

    for (event, range) in Parser::new_ext(content, opts).into_offset_iter() {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    st.heading_level = Some(level as u8);
                    st.reset(range.start);
                }
                Tag::Paragraph if st.depths[0] == 0 => st.reset(range.start),
                Tag::CodeBlock(kind) => {
                    let svg = matches!(kind, CodeBlockKind::Fenced(l) if l.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case("svg")));
                    st.set(2, true);
                    st.set(4, svg);
                    st.reset(range.start);
                }
                Tag::BlockQuote(_) => st.set(1, true),
                Tag::Strong => st.depths[1] += 1,
                Tag::Emphasis => st.depths[2] += 1,
                Tag::List(first) => {
                    if st.depths[0] > 0 && !st.spans_buf.is_empty() {
                        st.flush(builder, at(st.start_offset, range.start), st.depths[0]);
                    }
                    st.list_index.push(first);
                }
                Tag::Item => {
                    st.depths[0] += 1;
                    st.item_flushed.push(false);
                    st.task_marker = None;
                    st.reset(range.start);
                }
                Tag::Image {
                    dest_url, title, ..
                } => {
                    st.flush(builder, at(st.start_offset, range.start), st.depths[0]);
                    st.image_target = Some((dest_url.to_string(), title.to_string()));
                    st.bufs[1].clear();
                }
                Tag::Table(_) => {
                    st.set(8, true);
                    st.table_head.clear();
                    st.table_rows.clear();
                    st.cur_row.clear();
                    st.table_start = Some(range.start);
                }
                Tag::TableHead => {
                    st.set(16, true);
                    st.cur_row.clear();
                }
                Tag::TableRow => st.cur_row.clear(),
                Tag::TableCell => {
                    st.set(32, true);
                    st.bufs[2].clear();
                }
                _ => {}
            },
            Event::End(tag_end) => {
                let src = at(st.start_offset, range.end);
                match tag_end {
                    TagEnd::Heading(_) => {
                        if let Some(lvl) = st.heading_level.take() {
                            // Ignore PNG encoding failure on heading block during pagination.
                            let _ = builder.add_heading(lvl, &st.bufs[0], src);
                        }
                        st.bufs[0].clear();
                        st.spans_buf.clear();
                    }
                    TagEnd::Paragraph if st.depths[0] == 0 => {
                        st.flush(builder, src, 0);
                        st.bufs[0].clear();
                    }
                    TagEnd::Paragraph if !st.spans_buf.is_empty() => {
                        push_span(&mut st.spans_buf, " ", SpanStyle::Normal)
                    }
                    TagEnd::CodeBlock => {
                        st.set(2, false);
                        if st.has(4) {
                            st.set(4, false);
                            let cap = extract_svg_caption(&st.bufs[0]);
                            let shown = if cap == "Diagram" { "" } else { cap.as_str() };
                            match render_svg_for_eink(&st.bufs[0], builder.geom.content_width) {
                                Ok(bmp) => {
                                    // Ignore PNG encoding failure on SVG figure block during pagination.
                                    let _ = builder.add_figure(&bmp, shown, src);
                                }
                                Err(e) => {
                                    eprintln!("[paginator] SVG render failed: {e:#}");
                                    // Ignore PNG encoding failure on SVG fallback caption paragraph.
                                    let _ = builder.add_paragraph(&format!("[{cap}]"), src);
                                }
                            }
                        } else {
                            // Ignore PNG encoding failure on code block during pagination.
                            let _ = builder.add_code_block(&st.bufs[0], src);
                        }
                        st.bufs[0].clear();
                        st.spans_buf.clear();
                    }
                    TagEnd::BlockQuote(_) => st.set(1, false),
                    TagEnd::Strong => st.depths[1] = st.depths[1].saturating_sub(1),
                    TagEnd::Emphasis => st.depths[2] = st.depths[2].saturating_sub(1),
                    TagEnd::List(_) => {
                        st.list_index.pop();
                        builder.cursor_y += if st.list_index.is_empty() { 10 } else { 0 };
                    }
                    TagEnd::Item => {
                        st.flush(builder, src, st.depths[0]);
                        st.item_flushed.pop();
                        st.depths[0] = st.depths[0].saturating_sub(1);
                        st.bufs[0].clear();
                    }
                    TagEnd::Image => {
                        if let Some((dest, title_attr)) = st.image_target.take() {
                            let cap = if st.bufs[1].trim().is_empty() {
                                title_attr.trim()
                            } else {
                                st.bufs[1].trim()
                            };
                            let fsrc = at(Some(range.start), range.end);
                            if let Some(bmp) = builder.figures.get(dest.trim()) {
                                // Ignore PNG encoding failure on raster figure block during pagination.
                                let _ = builder.add_figure(bmp, cap, fsrc);
                            } else if !cap.is_empty() {
                                // Ignore PNG encoding failure on missing-figure caption paragraph.
                                let _ = builder.add_paragraph(cap, fsrc);
                            }
                            st.bufs[1].clear();
                        }
                    }
                    TagEnd::TableCell => {
                        st.set(32, false);
                        st.cur_row.push(st.bufs[2].trim().to_string());
                        st.bufs[2].clear();
                    }
                    TagEnd::TableHead => {
                        st.set(16, false);
                        st.table_head = std::mem::take(&mut st.cur_row);
                    }
                    TagEnd::TableRow if !st.has(16) => {
                        st.table_rows.push(std::mem::take(&mut st.cur_row))
                    }
                    TagEnd::Table => {
                        st.set(8, false);
                        // Ignore PNG encoding failure on table block during pagination.
                        let _ = builder.add_table(
                            &st.table_head,
                            &st.table_rows,
                            at(st.table_start, range.end),
                        );
                        st.table_head.clear();
                        st.table_rows.clear();
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                let s = if st.depths[1] > 0 {
                    SpanStyle::Bold
                } else if st.depths[2] > 0 {
                    SpanStyle::Italic
                } else {
                    SpanStyle::Normal
                };
                st.push_inline(&t, s, "");
            }
            Event::Code(t) => st.push_inline(&t, SpanStyle::Code, ""),
            Event::InlineMath(tex) => st.push_inline(&tex_to_unicode(&tex), SpanStyle::Italic, ""),
            Event::DisplayMath(tex) => {
                st.flush(builder, at(st.start_offset, range.start), st.depths[0]);
                // Ignore PNG encoding failure on display math block during pagination.
                let _ = builder.add_display_math(&tex, at(Some(range.start), range.end));
            }
            Event::SoftBreak => st.push_inline(" ", SpanStyle::Normal, " "),
            Event::HardBreak => st.push_inline(" ", SpanStyle::Normal, "\n"),
            Event::Rule => {
                // Ignore PNG encoding failure on horizontal rule during pagination.
                let _ = builder.add_rule();
            }
            Event::Html(html) if html.trim().eq_ignore_ascii_case("<!-- pagebreak -->") => {
                st.flush(builder, at(st.start_offset, range.start), st.depths[0]);
                // Ignore PNG encoding failure when closing the page early.
                let _ = builder.page_break();
            }
            Event::TaskListMarker(checked) => st.task_marker = Some(checked),
            _ => {}
        }
    }
}

fn render_plaintext(builder: &mut PageBuilder, content: &str, source_path: Option<&str>) {
    let mut line_no = 1usize;
    for para in content.split("\n\n") {
        let end = line_no + para.lines().count().max(1) - 1;
        // Ignore PNG encoding failure on plain-text paragraph during pagination.
        let _ = builder.add_paragraph(para, (source_path, Some((line_no, end))));
        line_no = end + 2;
    }
}

pub fn encode_grayscale_png(canvas: &Canvas) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};
    let mut buf = Vec::new();
    PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            &canvas.pixels,
            canvas.width,
            canvas.height,
            ExtendedColorType::L8,
        )
        .context("png image write failed")?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagebreak_comment_starts_a_new_page_but_never_an_empty_one() {
        let md = "<!-- pagebreak -->\n\n# One\n\nFirst chapter.\n\n<!-- pagebreak -->\n\n# Two\n\nSecond chapter.\n";
        let pages =
            render_document("Book", DocCategory::Reading, DocKind::Markdown, md, None).unwrap();
        assert_eq!(pages.len(), 2);
        let first_heading = |i: usize| {
            pages[i]
                .meta
                .blocks
                .iter()
                .find(|b| matches!(b.kind, BlockKind::Heading(1)))
                .map(|b| b.text_excerpt.clone())
        };
        assert_eq!(first_heading(0).as_deref(), Some("One"));
        assert_eq!(first_heading(1).as_deref(), Some("Two"));
    }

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

    #[test]
    fn figure_block_places_on_page_and_tall_figure_moves_to_next_page() {
        let mut figs = HashMap::new();
        figs.insert(
            "fig:0".to_string(),
            GrayBitmap {
                width: CONTENT_WIDTH,
                height: 300,
                pixels: vec![136; (CONTENT_WIDTH * 300) as usize],
            },
        );
        figs.insert(
            "fig:1".to_string(),
            GrayBitmap {
                width: CONTENT_WIDTH,
                height: 980,
                pixels: vec![68; (CONTENT_WIDTH * 980) as usize],
            },
        );

        // 1. Single figure + caption fits right on Page 1.
        let p1 = render_document_with_figures(
            "Storage Layout",
            DocCategory::Reading,
            DocKind::Markdown,
            "Intro paragraph.\n\n![LSM compaction tiers](fig:0)\n",
            None,
            &figs,
        )
        .unwrap();
        assert_eq!(p1.len(), 1);
        let fig_anchor = p1[0]
            .meta
            .blocks
            .iter()
            .find(|b| b.kind == BlockKind::Figure)
            .expect("expected BlockKind::Figure on page 1");
        assert_eq!(fig_anchor.bbox.w, CONTENT_WIDTH);
        assert!(fig_anchor.bbox.h >= 300);
        assert_eq!(fig_anchor.text_excerpt, "LSM compaction tiers");

        // 2. When existing content leaves < 980px on Page 1, the 980px figure advances unbreakably to Page 2.
        let mut filler = String::new();
        for i in 1..=9 {
            filler.push_str(&format!(
                "Paragraph {i} fills vertical space on page one with storage engine analysis so remaining height is smaller than the tall figure.\n\n"
            ));
        }
        filler.push_str("![Tall architecture diagram](fig:1)\n");
        let p2 = render_document_with_figures(
            "Tall Figure Test",
            DocCategory::Reading,
            DocKind::Markdown,
            &filler,
            None,
            &figs,
        )
        .unwrap();
        assert_eq!(
            p2.len(),
            2,
            "tall figure must advance to page 2 without splitting"
        );
        assert!(p2[0]
            .meta
            .blocks
            .iter()
            .all(|b| b.kind != BlockKind::Figure));
        assert_eq!(p2[1].meta.blocks[0].kind, BlockKind::Figure);
        assert!(p2[1].meta.blocks[0].bbox.h >= 980);
    }

    #[test]
    fn renders_svg_fences_with_fallback_tables_math_and_nested_lists() {
        let md = r#"## Results

| Engine | p99 Latency | Space Amp |
| --- | --- | --- |
| RocksDB | 9 ms | 1.12x |
| Tiered | 41 ms | 2.40x |

Inline complexity is $O(N \log N + \alpha_i^2)$ per merge pass.

$$\sum_{i=1}^n \alpha_i \times x_i^2 \le \infty$$

- Parent item
  - Child item
    - Grandchild item
- Second top item

```svg
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 900 220">
  <title>Compaction Pipeline</title>
  <rect x="20" y="20" width="860" height="180" fill="white" stroke="black" stroke-width="3"/>
</svg>
```

```svg
<svg><unclosed_invalid_xml
```
"#;
        let pages = render_document(
            "Phase 4 Blocks",
            DocCategory::Reading,
            DocKind::Markdown,
            md,
            Some("bench.md"),
        )
        .unwrap();
        let blocks: Vec<&BlockAnchor> = pages.iter().flat_map(|p| &p.meta.blocks).collect();

        // Table assertion
        let tbl = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Table)
            .expect("expected BlockKind::Table");
        assert!(!tbl.bbox.is_empty());
        assert!(tbl.text_excerpt.contains("RocksDB") && tbl.text_excerpt.contains("p99 Latency"));

        // Display & inline math assertions
        let inline_p = blocks
            .iter()
            .find(|b| {
                b.kind == BlockKind::Paragraph && b.text_excerpt.contains("Inline complexity")
            })
            .expect("expected paragraph with inline math");
        assert!(inline_p.text_excerpt.contains("αᵢ²"));

        let disp_m = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Math)
            .expect("expected BlockKind::Math");
        assert!(!disp_m.bbox.is_empty());
        assert!(disp_m.text_excerpt.contains('∑') && disp_m.text_excerpt.contains('≤'));

        // Nested list parent preservation assertion
        let list_excerpts: Vec<&str> = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::ListItem)
            .map(|b| b.text_excerpt.as_str())
            .collect();
        assert_eq!(
            list_excerpts,
            vec![
                "Parent item",
                "Child item",
                "Grandchild item",
                "Second top item"
            ],
            "nested lists must never drop parent item text"
        );

        // Valid ```svg -> BlockKind::Figure; invalid ```svg -> graceful `[Diagram]` fallback paragraph.
        assert!(blocks.iter().any(|b| b.kind == BlockKind::Figure));
        assert!(blocks
            .iter()
            .any(|b| b.kind == BlockKind::Paragraph && b.text_excerpt.contains("[Diagram]")));
    }

    #[test]
    fn renders_compact_pw3_viewport_with_valid_rle_and_bounds() {
        let md = "# Compact Viewport\n\n## Section One\n\n\
                  Body paragraph with **bold** and `inline_code` that wraps cleanly across the 1072x1448 Paperwhite 3 page.\n\n\
                  | Key | Val |\n| --- | --- |\n| dpi | 300 |\n";
        let pages = render_document_for_profile(
            "Compact Viewport",
            DocCategory::Reading,
            DocKind::Markdown,
            md,
            Some("notes.md"),
            &HashMap::new(),
            &[],
            DeviceProfile::KINDLE_PW3,
        )
        .unwrap();
        assert!(!pages.is_empty());
        let p0 = &pages[0];
        assert_eq!(p0.meta.width, 1072);
        assert_eq!(p0.meta.height, 1448);
        assert_eq!(
            p0.meta.margin_divider_x,
            DeviceProfile::KINDLE_PW3.margin_divider_x
        );
        let decoded = kainote_protocol::rle::decode_rle(&p0.rle_bytes, 1072 * 1448);
        assert_eq!(decoded.len(), 1072 * 1448);
        for blk in &p0.meta.blocks {
            assert!(blk.bbox.right() <= 1072 && blk.bbox.bottom() <= 1448);
        }
    }
}

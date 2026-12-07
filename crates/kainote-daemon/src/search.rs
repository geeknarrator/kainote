//! Full-text search inside one document, and reading a handwritten query.
//!
//! Every block in a manifest knows the source lines it was rendered from, so the
//! search runs over the original text and maps each match back to its page.
//! Figures are searched by the words drawn in them (`<text>` in SVG), which covers
//! code panes and diagram labels.

use anyhow::{bail, Context, Result};
use kainote_protocol::{
    BlockKind, DocManifest, DocSearchHit, DocSearchResponse, Stroke, ToolKind, MAX_SEARCH_HITS,
};

const SNIPPET_CHARS: usize = 150;

/// One searchable piece of the document: a block's plain text and where it lives.
#[derive(Debug, Clone)]
struct Segment {
    page: usize,
    section: String,
    text: String,
}

pub fn search_doc(manifest: &DocManifest, source: &str, query: &str) -> DocSearchResponse {
    let query = normalize_space(query);
    let mut resp = DocSearchResponse {
        query: query.clone(),
        ..Default::default()
    };
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return resp;
    }
    let words: Vec<&str> = needle.split_whitespace().collect();
    let segments = build_segments(manifest, source);

    // Exact phrase first; if the phrase never occurs, fall back to blocks holding every word.
    // Matches start at a word (so "TTL" does not hit "bottleneck") but may end inside one, so
    // "checkpoint" finds "checkpoints".
    let mut matched: Vec<(&Segment, usize)> = segments
        .iter()
        .filter_map(|s| find_at_word_start(&s.text, &needle).map(|i| (s, i)))
        .collect();
    if matched.is_empty() && words.len() > 1 {
        matched = segments
            .iter()
            .filter_map(|s| {
                if words
                    .iter()
                    .all(|w| find_at_word_start(&s.text, w).is_some())
                {
                    find_at_word_start(&s.text, words[0]).map(|i| (s, i))
                } else {
                    None
                }
            })
            .collect();
    }

    resp.total = matched.len();
    resp.hits = matched
        .into_iter()
        .take(MAX_SEARCH_HITS)
        .map(|(s, at)| DocSearchHit {
            page: s.page,
            section: s.section.clone(),
            snippet: snippet_around(&s.text, at, needle.len().min(SNIPPET_CHARS / 2)),
        })
        .collect();
    resp
}

/// Byte offset of the first case-insensitive occurrence of `needle` in `text` that starts a
/// word: after a non-alphanumeric character, at a camelCase hump, or where the needle itself
/// starts with punctuation.
fn find_at_word_start(text: &str, needle: &str) -> Option<usize> {
    let hay: Vec<(usize, char)> = text.char_indices().collect();
    let nee: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if nee.is_empty() || nee.len() > hay.len() {
        return None;
    }
    'outer: for i in 0..=hay.len() - nee.len() {
        let c = hay[i].1;
        let boundary = i == 0 || !c.is_alphanumeric() || {
            let p = hay[i - 1].1;
            !p.is_alphanumeric() || (p.is_lowercase() && c.is_uppercase())
        };
        if !boundary {
            continue;
        }
        for (k, n) in nee.iter().enumerate() {
            let mut low = hay[i + k].1.to_lowercase();
            if low.next() != Some(*n) || low.next().is_some() {
                continue 'outer;
            }
        }
        return Some(hay[i].0);
    }
    None
}

fn build_segments(manifest: &DocManifest, source: &str) -> Vec<Segment> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    let mut section = String::new();
    for page in &manifest.pages {
        for b in &page.blocks {
            let raw = match b.source_lines {
                Some((start, end)) if start >= 1 && start <= lines.len() => {
                    let stop = end.max(start + 1).min(lines.len() + 1);
                    lines[start - 1..stop - 1].join("\n")
                }
                _ => b.text_excerpt.clone(),
            };
            let text = plain_text(&raw);
            if let BlockKind::Heading(level) = b.kind {
                if level <= 3 && !text.is_empty() {
                    section = text.clone();
                }
            }
            if !text.is_empty() {
                out.push(Segment {
                    page: b.page,
                    section: section.clone(),
                    text,
                });
            }
        }
    }
    out
}

/// Markdown or SVG source of one block, reduced to the words a reader sees.
fn plain_text(raw: &str) -> String {
    if raw.contains("<svg") {
        let body: Vec<&str> = raw
            .lines()
            .filter(|l| !l.trim_start().starts_with("```"))
            .collect();
        return normalize_space(&svg_words(&body.join("\n")));
    }
    let mut out = String::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            continue;
        }
        let t = t
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start();
        let t = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
            .unwrap_or(t);
        out.push_str(&strip_links(t));
        out.push('\n');
    }
    let out = out.replace(['*', '`', '|'], " ");
    normalize_space(&out)
}

/// Text drawn by an SVG: the contents of its `<text>`, `<title>` and `<desc>` elements.
///
/// Code panes draw each token as a `<tspan>` at its own `x`, with no space characters, so a
/// gap wider than half a character between tokens becomes a space. A `<text>` holding only
/// digits (line numbers, callout markers) is dropped.
fn svg_words(svg: &str) -> String {
    let mut out = String::new();
    let mut rest = svg;
    let mut skip = false;
    let mut font = 18.0f32;
    let mut span_x: Option<f32> = None;
    let mut line_end: Option<f32> = None;
    let mut text_start: Option<usize> = None;
    loop {
        let lt = rest.find('<').unwrap_or(rest.len());
        let chunk = &rest[..lt];
        if !skip && !chunk.is_empty() {
            let text = html_unescape(chunk).replace('↪', " ");
            if let Some(x) = span_x.take() {
                line_end = Some(x + text.chars().count() as f32 * font * 0.6);
            }
            out.push_str(&text);
        }
        if lt >= rest.len() {
            break;
        }
        let Some(gt) = rest[lt..].find('>') else {
            break;
        };
        let tag = &rest[lt + 1..lt + gt];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        match name.as_str() {
            "text" if !closing => {
                out.push('\n');
                font = attr_f32(tag, "font-size").unwrap_or(18.0);
                line_end = None;
                text_start = Some(out.len());
            }
            "text" => {
                if let Some(start) = text_start.take() {
                    let body = out[start..].trim();
                    if !body.is_empty()
                        && body
                            .chars()
                            .all(|c| c.is_ascii_digit() || c.is_whitespace())
                    {
                        out.truncate(start);
                    }
                }
                out.push('\n');
            }
            "title" | "desc" => out.push('\n'),
            "tspan" if !closing => {
                if let Some(x) = attr_f32(tag, "x") {
                    if let Some(end) = line_end {
                        if x - end > font * 0.3 {
                            out.push(' ');
                        }
                    }
                    span_x = Some(x);
                }
            }
            "style" | "script" => skip = !closing,
            _ => {}
        }
        rest = &rest[lt + gt + 1..];
    }
    out
}

fn attr_f32(tag: &str, name: &str) -> Option<f32> {
    let key = format!(" {name}=\"");
    let at = tag.find(&key)? + key.len();
    let end = tag[at..].find('"')?;
    tag[at..at + end].trim().parse().ok()
}

fn html_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&amp;", "&")
}

/// `[label](target)` becomes `label`.
fn strip_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        if let Some(close) = after.find("](") {
            if let Some(end) = after[close + 2..].find(')') {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[close + 2 + end + 1..];
                continue;
            }
        }
        out.push_str(&rest[..=open]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn normalize_space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// About `SNIPPET_CHARS` characters of `text` around byte offset `at`, cut at word edges.
fn snippet_around(text: &str, at: usize, match_len: usize) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let pos = chars.iter().position(|&(i, _)| i >= at).unwrap_or(0);
    let lead = (SNIPPET_CHARS.saturating_sub(match_len)) / 3;
    let mut start = pos.saturating_sub(lead);
    let mut end = (start + SNIPPET_CHARS).min(chars.len());
    if end == chars.len() {
        start = end.saturating_sub(SNIPPET_CHARS);
    }
    while start > 0 && start < pos && !chars[start - 1].1.is_whitespace() {
        start += 1;
    }
    while end < chars.len() && end > pos && !chars[end - 1].1.is_whitespace() {
        end -= 1;
    }
    let body: String = chars[start..end].iter().map(|&(_, c)| c).collect();
    let mut s = body.trim().to_string();
    if start > 0 {
        s.insert_str(0, "… ");
    }
    if end < chars.len() {
        s.push_str(" …");
    }
    s
}

/// Renders handwriting as black ink on white, cropped to the writing, for a vision model.
pub fn render_query_png(strokes: &[Stroke]) -> Result<Vec<u8>> {
    let ink: Vec<&Stroke> = strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if ink.is_empty() {
        bail!("no handwriting to read");
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in ink.iter().flat_map(|s| s.points.iter()) {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    let pad = 28.0;
    let (w0, h0) = ((x1 - x0) + 2.0 * pad, (y1 - y0) + 2.0 * pad);
    let scale = (1400.0 / w0).min(1.0);
    let (w, h) = ((w0 * scale).ceil() as u32, (h0 * scale).ceil() as u32);
    let (w, h) = (w.max(16), h.max(16));
    let mut buf = vec![255u8; (w * h) as usize];
    let radius = (2.4 * scale).max(1.6);
    let map = |x: f32, y: f32| ((x - x0 + pad) * scale, (y - y0 + pad) * scale);
    for s in ink {
        let pts: Vec<(f32, f32)> = s.points.iter().map(|p| map(p.x, p.y)).collect();
        if pts.len() == 1 {
            stamp_disc(&mut buf, w, h, pts[0].0, pts[0].1, radius);
        }
        for seg in pts.windows(2) {
            let (ax, ay, bx, by) = (seg[0].0, seg[0].1, seg[1].0, seg[1].1);
            let steps = ((bx - ax).hypot(by - ay) / (radius * 0.5)).ceil().max(1.0) as usize;
            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                stamp_disc(
                    &mut buf,
                    w,
                    h,
                    ax + (bx - ax) * t,
                    ay + (by - ay) * t,
                    radius,
                );
            }
        }
    }
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder};
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(&buf, w, h, ExtendedColorType::L8)
        .context("encode handwriting png")?;
    Ok(out)
}

fn stamp_disc(buf: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, r: f32) {
    let (xa, xb) = ((cx - r).floor().max(0.0) as u32, (cx + r).ceil() as u32);
    let (ya, yb) = ((cy - r).floor().max(0.0) as u32, (cy + r).ceil() as u32);
    for y in ya..yb.min(h) {
        for x in xa..xb.min(w) {
            let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            if dx * dx + dy * dy <= r * r {
                buf[(y * w + x) as usize] = 0;
            }
        }
    }
}

pub const READ_QUERY_PROMPT: &str = "The image shows a short search query handwritten on an \
e-ink tablet. It may be a word, a phrase, or a code identifier such as a Java method or class \
name. Reply with exactly the text that is written, on one line, and nothing else: no quotes, \
no explanation. Keep the capitalisation and punctuation as written. If nothing legible is \
written, reply with an empty line.";

/// The model's reply, reduced to the query itself.
pub fn clean_read_query(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line = line
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”'))
        .trim();
    normalize_space(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::{
        BlockAnchor, DocKind, DocStatus, DocSummary, PageMeta, Rect, StrokePoint,
    };

    fn block(page: usize, kind: BlockKind, lines: (usize, usize)) -> BlockAnchor {
        BlockAnchor {
            id: format!("b{page}{}", lines.0),
            page,
            kind,
            bbox: Rect::new(0, 0, 10, 10),
            margin_bbox: Rect::new(0, 0, 10, 10),
            source_file: None,
            source_lines: Some(lines),
            text_excerpt: String::new(),
        }
    }

    fn manifest(pages: Vec<Vec<BlockAnchor>>) -> DocManifest {
        DocManifest {
            summary: DocSummary {
                id: "d".into(),
                title: "T".into(),
                category: Default::default(),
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
                    width: 1404,
                    height: 1872,
                    margin_divider_x: 956,
                    blocks,
                })
                .collect(),
        }
    }

    const SRC: &str = "# Book\n\
## Checkpoints\n\
Flink takes **checkpoint barriers** through the [stream](https://x).\n\
## Recovery\n\
```svg\n\
<svg><style>.a{fill:red}</style><text x=\"1\">Checkpoint<tspan>Coordinator</tspan></text><text>trigger()</text></svg>\n\
```\n\
Restores state after a failure.\n";

    fn doc() -> DocManifest {
        manifest(vec![
            vec![
                block(0, BlockKind::Heading(1), (1, 2)),
                block(0, BlockKind::Heading(2), (2, 3)),
                block(0, BlockKind::Paragraph, (3, 4)),
            ],
            vec![
                block(1, BlockKind::Heading(2), (4, 5)),
                block(1, BlockKind::Figure, (5, 8)),
                block(1, BlockKind::Paragraph, (8, 9)),
            ],
        ])
    }

    #[test]
    fn finds_phrases_with_page_section_and_clean_snippet() {
        let r = search_doc(&doc(), SRC, "  checkpoint   BARRIERS ");
        assert_eq!(r.query, "checkpoint BARRIERS");
        assert_eq!(r.total, 1);
        assert_eq!(r.hits[0].page, 0);
        assert_eq!(r.hits[0].section, "Checkpoints");
        assert_eq!(
            r.hits[0].snippet,
            "Flink takes checkpoint barriers through the stream."
        );
    }

    #[test]
    fn searches_words_drawn_in_figures_but_not_their_markup() {
        let r = search_doc(&doc(), SRC, "CheckpointCoordinator");
        assert_eq!(r.total, 1);
        assert_eq!(r.hits[0].page, 1);
        assert_eq!(r.hits[0].section, "Recovery");
        assert_eq!(search_doc(&doc(), SRC, "fill:red").total, 0);
        assert_eq!(search_doc(&doc(), SRC, "trigger()").hits[0].page, 1);
    }

    #[test]
    fn code_pane_tokens_regain_their_spaces_and_lose_line_numbers() {
        let svg = r##"<svg><text x="52" font-size="15">831</text>
<text y="1" font-size="18.0" xml:space="preserve"><tspan x="123.4">//</tspan><tspan x="155.8">Run</tspan><tspan x="199.0">mailbox</tspan></text>
<text y="2" font-size="18.0"><tspan x="123.4">mailboxProcessor</tspan><tspan x="296.2">.</tspan><tspan x="307.0">runMailboxLoop</tspan><tspan x="458.2">();</tspan></text>
<text font-size="16">2</text></svg>"##;
        let words = normalize_space(&svg_words(svg));
        assert_eq!(words, "// Run mailbox mailboxProcessor.runMailboxLoop();");
    }

    #[test]
    fn falls_back_to_all_words_when_the_phrase_is_absent() {
        let r = search_doc(&doc(), SRC, "failure restores");
        assert_eq!(r.total, 1);
        assert_eq!(r.hits[0].page, 1);
        assert_eq!(search_doc(&doc(), SRC, "nothing here").total, 0);
        assert_eq!(search_doc(&doc(), SRC, "   ").hits.len(), 0);
    }

    #[test]
    fn matches_start_at_words_or_camel_case_humps() {
        assert_eq!(find_at_word_start("a bottleneck and little", "ttl"), None);
        assert_eq!(find_at_word_start("state TTL config", "ttl"), Some(6));
        assert_eq!(
            find_at_word_start("many checkpoints", "checkpoint"),
            Some(5)
        );
        assert_eq!(
            find_at_word_start("call runMailboxLoop();", "mailboxloop"),
            Some(8)
        );
        assert_eq!(
            find_at_word_start("env.fromSource(src)", ".fromsource"),
            Some(3)
        );
        assert_eq!(find_at_word_start("Straße", "straße"), Some(0));
    }

    #[test]
    fn long_text_snippets_are_cut_at_word_edges() {
        let words: Vec<String> = (0..120).map(|i| format!("w{i}")).collect();
        let text = words.join(" ");
        let at = text.find("w60").unwrap();
        let s = snippet_around(&text, at, 3);
        assert!(s.starts_with("… w") && s.ends_with(" …"), "{s}");
        assert!(s.contains("w60"));
        assert!(s.chars().count() <= SNIPPET_CHARS + 4);
    }

    #[test]
    fn renders_handwriting_and_cleans_model_replies() {
        let stroke = Stroke {
            id: "s".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.0,
            points: vec![
                StrokePoint {
                    x: 100.0,
                    y: 100.0,
                    pressure: 0.5,
                },
                StrokePoint {
                    x: 300.0,
                    y: 160.0,
                    pressure: 0.5,
                },
            ],
            timestamp_ms: 0,
            author_is_ai: false,
        };
        let png = render_query_png(&[stroke]).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert!(render_query_png(&[]).is_err());
        assert_eq!(
            clean_read_query("\n  \"state backend\"  \nnote"),
            "state backend"
        );
        assert_eq!(
            clean_read_query("`notifyCheckpointComplete`"),
            "notifyCheckpointComplete"
        );
    }
}

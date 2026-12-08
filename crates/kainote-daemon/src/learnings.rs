//! Builds `learnings.md` after a review export: an AI-written "what I learnt" summary of
//! the reader's own highlights, margin notes and AI questions, plus verbatim highlights
//! and Q&A that the daemon writes mechanically (so quotes are never paraphrased).

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use kainote_protocol::{DocCategory, DocKind, PushDocRequest, ReviewExport, StampKind};

use crate::bots::BotRequest;
use crate::config::AppConfig;
use crate::store::{atomic_write, Store};

const MAX_CROP_IMAGES: usize = 8;
const MAX_EXCERPT_CHARS: usize = 1_200;

const SYSTEM: &str = "You help a reader keep what they learnt from a document they annotated on an e-ink tablet. \
You see only the passages they marked, cropped page images showing their handwriting, and the questions they asked an AI in the margin. \
Write about what the reader engaged with, not a generic summary of the document. Never invent facts that are not in the passages, notes or answers.";

const INSTRUCTIONS: &str = "Write Markdown with exactly these three sections and nothing else (no title, no other headings):\n\
## What I learnt\n\
3 to 7 bullets. Each bullet is one concrete takeaway in plain first-person language, grounded in a marked passage, a handwritten note or an AI answer.\n\
## Open questions\n\
Questions the reader wrote or asked that the answers did not fully settle, plus at most 2 natural next questions. Write \"None.\" if there are none.\n\
## Follow-ups\n\
Things the reader marked as follow-up or to-do, or clearly intends to try. Write \"None.\" if there are none.\n\
Transcribe handwriting from the images when it helps. If handwriting is unreadable, say so instead of guessing.";

/// Returns the bot role used for learnings: `reply`, falling back to `reader.writer`.
fn learnings_bot_name(cfg: &AppConfig) -> Option<&str> {
    [cfg.reply.as_str(), cfg.reader.writer.as_str()]
        .into_iter()
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn stamp_list(stamps: &[StampKind]) -> String {
    stamps
        .iter()
        .map(|s| s.display_name())
        .collect::<Vec<_>>()
        .join(", ")
}

fn excerpt(text: &str) -> String {
    let t = text.trim();
    if t.chars().count() <= MAX_EXCERPT_CHARS {
        return t.to_string();
    }
    let mut cut: String = t.chars().take(MAX_EXCERPT_CHARS).collect();
    cut.push('…');
    cut
}

/// Prompt body listing each annotated region (page, marked passage, stamps, margin Q&A).
pub fn build_prompt(export: &ReviewExport, source_url: Option<&str>) -> String {
    let mut p = String::new();
    let _ = writeln!(p, "Document: {}", export.title);
    if let Some(url) = source_url {
        let _ = writeln!(p, "Source: {url}");
    }
    let _ = writeln!(p, "\nAnnotated regions (image N shows region N):\n");
    for item in &export.items {
        let _ = writeln!(p, "Region {} (page {}):", item.index, item.page + 1);
        if let Some(a) = item
            .anchor
            .as_ref()
            .filter(|a| !a.text_excerpt.trim().is_empty())
        {
            let _ = writeln!(p, "  Marked passage: \"{}\"", excerpt(&a.text_excerpt));
        }
        if !item.stamps.is_empty() {
            let _ = writeln!(p, "  Stamps: {}", stamp_list(&item.stamps));
        }
        if item.in_margin {
            let _ = writeln!(p, "  Has a handwritten margin note (see image).");
        }
        for r in &item.replies {
            if let Some(q) = r
                .handwriting_summary
                .as_deref()
                .filter(|q| !q.trim().is_empty())
            {
                let _ = writeln!(p, "  Reader asked: {}", q.trim());
            }
            let _ = writeln!(p, "  AI answered: {}", r.reply_text.trim());
            write_thread_lines(&mut p, r);
        }
        p.push('\n');
    }
    if !export.notes.is_empty() {
        let _ = writeln!(
            p,
            "Side notes the reader handwrote on separate sheets while reading (images after the region images, in sheet order):\n"
        );
        for sheet in &export.notes {
            let _ = writeln!(p, "Notes sheet {}:", sheet.sheet + 1);
            for r in &sheet.replies {
                if let Some(q) = r
                    .handwriting_summary
                    .as_deref()
                    .filter(|q| !q.trim().is_empty())
                {
                    let _ = writeln!(p, "  Reader asked: {}", q.trim());
                }
                let _ = writeln!(p, "  AI answered: {}", r.reply_text.trim());
                write_thread_lines(&mut p, r);
            }
            p.push('\n');
        }
    }
    p.push_str(INSTRUCTIONS);
    p
}

/// Follow-up replies and highlighted answer passages of one AI reply, for the prompt.
fn write_thread_lines(p: &mut String, r: &kainote_protocol::InlineReply) {
    for t in &r.thread {
        let _ = writeln!(
            p,
            "  Reader replied: {}",
            t.user_text
                .as_deref()
                .unwrap_or("(handwritten reply)")
                .trim()
        );
        let _ = writeln!(p, "  AI answered: {}", t.reply_text.trim());
    }
    for (_, h) in r.highlighted_passages() {
        let _ = writeln!(p, "  Reader highlighted in the answer: \"{h}\"");
    }
}

/// Highlights and Q&A sections written by the daemon from the export itself.
pub fn mechanical_sections(export: &ReviewExport) -> String {
    let mut md = String::from("## Highlights\n\n");
    let mut any = false;
    for item in &export.items {
        let Some(a) = item
            .anchor
            .as_ref()
            .filter(|a| !a.text_excerpt.trim().is_empty())
        else {
            continue;
        };
        any = true;
        let tags = if item.stamps.is_empty() {
            String::new()
        } else {
            format!(" · {}", stamp_list(&item.stamps))
        };
        let _ = writeln!(md, "> {}", excerpt(&a.text_excerpt).replace('\n', "\n> "));
        let _ = writeln!(md, "— page {}{tags}\n", item.page + 1);
    }
    if !any {
        md.push_str("None.\n\n");
    }

    let answer_marks: Vec<String> = export
        .all_replies()
        .flat_map(|r| r.highlighted_passages())
        .map(|(_, h)| h)
        .collect();
    if !answer_marks.is_empty() {
        md.push_str("## Highlighted in AI answers\n\n");
        for h in answer_marks {
            let _ = writeln!(md, "> {h}\n");
        }
    }

    let replies: Vec<_> = export.all_replies().collect();
    if !replies.is_empty() {
        md.push_str("## Questions I asked the AI\n\n");
        for r in replies {
            let q = r
                .handwriting_summary
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .unwrap_or("(handwritten question)");
            let place = if r.is_notes() {
                format!(
                    " _(notes sheet {})_",
                    kainote_protocol::notes_sheet(r.page) + 1
                )
            } else {
                String::new()
            };
            let _ = writeln!(
                md,
                "- **Q:** {q}{place}\n  **A ({}):** {}",
                r.provider,
                r.reply_text.trim()
            );
            for t in &r.thread {
                let _ = writeln!(
                    md,
                    "  - **Me:** {}\n    **{}:** {}",
                    t.user_text
                        .as_deref()
                        .unwrap_or("(handwritten reply)")
                        .trim(),
                    t.provider,
                    t.reply_text.trim()
                );
            }
        }
        md.push('\n');
    }
    md
}

/// Calls the learnings bot and returns the full `learnings.md` text.
pub fn generate(store: &Store, cfg: &AppConfig, export: &ReviewExport) -> Result<String> {
    if export.items.is_empty() && export.notes.is_empty() {
        bail!("no annotations to summarize");
    }
    let bot_name =
        learnings_bot_name(cfg).context("no `reply` or `reader.writer` bot configured")?;
    let bot = cfg.bot(bot_name)?;
    let manifest = store.load_manifest(&export.doc_id)?;
    let source_url = manifest.summary.source_url.as_deref();
    let review_dir = store.review_dir(&export.doc_id);

    let mut images = Vec::new();
    for item in export.items.iter().take(MAX_CROP_IMAGES) {
        let path = review_dir.join(&item.crop_image_file);
        images.push(fs::read(&path).with_context(|| format!("failed reading {}", path.display()))?);
    }
    for sheet in &export.notes {
        if images.len() >= MAX_CROP_IMAGES {
            break;
        }
        if let Some(rel) = &sheet.image_file {
            let path = review_dir.join(rel);
            images.push(
                fs::read(&path).with_context(|| format!("failed reading {}", path.display()))?,
            );
        }
    }

    let prompt = build_prompt(export, source_url);
    let ai = crate::bots::complete(
        bot,
        &BotRequest {
            system: SYSTEM,
            prompt: &prompt,
            images: &images,
            search: None,
            max_output_tokens: 1_500,
        },
    )
    .with_context(|| format!("learnings bot `{bot_name}` failed"))?;
    let ai = ai.trim();
    if !ai.contains("## What I learnt") {
        bail!("learnings bot reply is missing the `## What I learnt` section");
    }

    let mut md = String::new();
    let _ = writeln!(md, "# What I learnt: {}", export.title);
    let _ = writeln!(
        md,
        "*Exported {} · {} annotated region{}*\n",
        export.submitted_at,
        export.items.len(),
        if export.items.len() == 1 { "" } else { "s" }
    );
    md.push_str(ai);
    md.push_str("\n\n");
    md.push_str(&mechanical_sections(export));
    if let Some(url) = source_url {
        let _ = writeln!(md, "Source: {url}");
    }
    Ok(md)
}

/// Writes `learnings.md` into the review dir, publishes it to the tablet's NOTES tab
/// (replacing the previous summary of the same document) and returns the file path.
pub fn write(store: &Store, cfg: &AppConfig, export: &ReviewExport) -> Result<PathBuf> {
    let md = generate(store, cfg, export)?;
    let review_dir = store.review_dir(&export.doc_id);
    let path = review_dir.join("learnings.md");
    atomic_write(&path, md.as_bytes())?;
    publish(store, export, md)?;
    Ok(path)
}

/// Pushes the summary as a NOTES document and records its id next to the review, so a
/// later export of the same document replaces it instead of adding a duplicate.
pub fn publish(store: &Store, export: &ReviewExport, md: String) -> Result<String> {
    let id_file = store.review_dir(&export.doc_id).join("learnings_doc_id");
    if let Ok(old) = fs::read_to_string(&id_file) {
        store.delete_doc(old.trim())?;
    }
    let source_url = store.load_manifest(&export.doc_id)?.summary.source_url;
    let pushed = store.push_doc(PushDocRequest {
        title: format!("Notes: {}", export.title),
        category: DocCategory::Notes,
        kind: DocKind::Markdown,
        content: md,
        source_path: None,
        source_url,
        author: None,
        source: None,
    })?;
    atomic_write(&id_file, pushed.id.as_bytes())?;
    Ok(pushed.id)
}

#[cfg(test)]
mod tests {
    use kainote_protocol::{
        AnnotatedItem, BlockAnchor, BlockKind, DocCategory, DocKind, InlineReply, PushDocRequest,
        Rect,
    };
    use uuid::Uuid;

    use super::*;

    fn sample_export() -> ReviewExport {
        let anchor = BlockAnchor {
            id: "b1".into(),
            page: 0,
            kind: BlockKind::Paragraph,
            bbox: Rect::new(0, 0, 10, 10),
            margin_bbox: Rect::new(0, 0, 10, 10),
            source_file: None,
            source_lines: None,
            text_excerpt: "An agent is a loop: gather context, decide, act, observe.".into(),
        };
        ReviewExport {
            doc_id: "doc1".into(),
            title: "Analytics Agents".into(),
            submitted_at: "2026-12-05T10:00:00Z".into(),
            review_markdown_path: String::new(),
            items: vec![AnnotatedItem {
                index: 1,
                page: 0,
                anchor: Some(anchor),
                stamps: vec![StampKind::Important],
                stroke_count: 3,
                in_margin: true,
                over_text: true,
                crop_rect: Rect::new(0, 0, 10, 10),
                crop_image_file: "crops/item_01_p1.png".into(),
                replies: vec![InlineReply {
                    id: "r1".into(),
                    page: 0,
                    anchor_id: Some("b1".into()),
                    stroke_ids: Vec::new(),
                    placement: Rect::new(0, 0, 10, 10),
                    handwriting_summary: Some("When does the loop stop?".into()),
                    reply_text: "When the model replies without a tool call.".into(),
                    provider: "CLAUDE".into(),
                    created_at: String::new(),
                    thread: Vec::new(),
                    highlights: Vec::new(),
                }],
            }],
            notes: Vec::new(),
        }
    }

    #[test]
    fn prompt_and_mechanical_sections_keep_passages_and_qa_verbatim() {
        let exp = sample_export();
        let prompt = build_prompt(&exp, Some("https://example.com/a"));
        assert!(prompt.contains(
            "Marked passage: \"An agent is a loop: gather context, decide, act, observe.\""
        ));
        assert!(prompt.contains("Stamps: Key Point"));
        assert!(prompt.contains("Reader asked: When does the loop stop?"));
        assert!(prompt.contains("## What I learnt"));

        let mech = mechanical_sections(&exp);
        assert!(mech.contains(
            "> An agent is a loop: gather context, decide, act, observe.\n— page 1 · Key Point"
        ));
        assert!(mech.contains("**Q:** When does the loop stop?"));
        assert!(mech.contains("**A (CLAUDE):** When the model replies without a tool call."));
    }

    #[test]
    fn generate_uses_mock_bot_with_crops_and_rejects_errors_and_bad_replies() {
        let dir = std::env::temp_dir().join(format!("kainote_learn_{}", Uuid::new_v4()));
        let store = Store::open(dir.clone()).unwrap();
        let pushed = store
            .push_doc(PushDocRequest {
                title: "Analytics Agents".into(),
                category: DocCategory::Reading,
                kind: DocKind::Markdown,
                content: "# Analytics Agents\n\nAn agent is a loop.".into(),
                source_path: None,
                source_url: Some("https://example.com/a".into()),
                author: None,
                source: None,
            })
            .unwrap();
        let mut exp = sample_export();
        exp.doc_id = pushed.id.clone();
        let crop = store.review_dir(&pushed.id).join("crops/item_01_p1.png");
        fs::create_dir_all(crop.parent().unwrap()).unwrap();
        fs::write(&crop, b"png-bytes").unwrap();
        let cfg = AppConfig::default();

        let md = crate::bots::with_mock(
            |_, req| {
                assert_eq!(req.images.len(), 1);
                assert!(req.search.is_none());
                Ok("## What I learnt\n- The loop stops on a reply with no tool call.\n## Open questions\nNone.\n## Follow-ups\nNone.".into())
            },
            || generate(&store, &cfg, &exp),
        )
        .unwrap();
        assert!(md.starts_with("# What I learnt: Analytics Agents\n"));
        assert!(md.contains("- The loop stops on a reply with no tool call."));
        assert!(md.contains("## Highlights"));
        assert!(md.trim_end().ends_with("Source: https://example.com/a"));

        // Publishing twice keeps exactly one NOTES document for this source document.
        let first = publish(&store, &exp, md.clone()).unwrap();
        let second = publish(&store, &exp, md.clone()).unwrap();
        assert_ne!(first, second);
        let notes: Vec<_> = store
            .list_docs()
            .unwrap()
            .into_iter()
            .filter(|d| d.category == DocCategory::Notes)
            .collect();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].id, second);
        assert_eq!(notes[0].title, "Notes: Analytics Agents");

        let err = crate::bots::with_mock(
            |_, _| anyhow::bail!("claude timed out"),
            || generate(&store, &cfg, &exp),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("claude timed out"));

        let bad = crate::bots::with_mock(
            |_, _| Ok("Sure! Here is a summary.".into()),
            || generate(&store, &cfg, &exp),
        );
        assert!(bad.is_err());

        let mut empty = exp.clone();
        empty.items.clear();
        assert!(generate(&store, &cfg, &empty).is_err());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bot_name_falls_back_to_reader_writer_and_rejects_empty() {
        let mut cfg = AppConfig {
            reply: String::new(),
            ..Default::default()
        };
        assert_eq!(learnings_bot_name(&cfg), Some("claude"));
        cfg.reader.writer = "  ".into();
        assert_eq!(learnings_bot_name(&cfg), None);
    }
}

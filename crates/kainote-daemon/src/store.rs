use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_protocol::{
    AgentReplyRequest, AskInlineRequest, AskInlineResponse, DocCategory, DocKind, DocManifest,
    DocStatus, DocSummary, InlineReply, PendingQuestion, PushDocRequest, PushDocResponse,
    ReviewExport, ReviewSubmission, SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke,
};
use uuid::Uuid;

use crate::ai::{
    compute_reply_placement, handle_inline_ask, parse_qa_reply, run_cli_job,
    sanitize_margin_reply, InlineOutcome,
};
use crate::config::AppConfig;
use crate::exporter::export_review;
use crate::paginator::render_document;
use crate::sketch_ai::{
    execute_async_sketch_job, make_immediate_response, prepare_sketch_ask, SketchOutcome,
};

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("docs"))?;
        fs::create_dir_all(root.join("reviews"))?;
        fs::create_dir_all(root.join("inbox/plans"))?;
        fs::create_dir_all(root.join("inbox/x_feed"))?;
        fs::create_dir_all(root.join("inbox/articles"))?;
        fs::create_dir_all(root.join("questions/pending"))?;
        fs::create_dir_all(root.join("questions/answered"))?;
        Ok(Self { root })
    }

    pub fn default_data_dir() -> PathBuf {
        if let Ok(p) = std::env::var("KAINOTE_DATA_DIR") {
            return PathBuf::from(p);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".kainote")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn doc_dir(&self, id: &str) -> PathBuf {
        self.root.join("docs").join(id)
    }

    pub fn review_dir(&self, id: &str) -> PathBuf {
        self.root.join("reviews").join(id)
    }

    fn pending_questions_dir(&self) -> PathBuf {
        self.root.join("questions/pending")
    }

    fn answered_questions_dir(&self) -> PathBuf {
        self.root.join("questions/answered")
    }

    pub fn push_doc(&self, req: PushDocRequest) -> Result<PushDocResponse> {
        let id = Uuid::new_v4().to_string()[..8].to_string();
        let rendered = render_document(
            &req.title,
            req.category,
            req.kind,
            &req.content,
            req.source_path.as_deref().or(req.source_url.as_deref()),
        )?;
        let dir = self.doc_dir(&id);
        fs::create_dir_all(&dir)?;

        let mut page_metas = Vec::with_capacity(rendered.len());
        for page in rendered {
            let png_path = dir.join(format!("page_{:03}.png", page.meta.index));
            let rle_path = dir.join(format!("page_{:03}.rle", page.meta.index));
            fs::write(&png_path, &page.png_bytes)?;
            fs::write(&rle_path, &page.rle_bytes)?;
            page_metas.push(page.meta);
        }

        let now = Utc::now().to_rfc3339();
        let summary = DocSummary {
            id: id.clone(),
            title: req.title,
            category: req.category,
            kind: req.kind,
            status: DocStatus::Unread,
            page_count: page_metas.len(),
            created_at: now.clone(),
            updated_at: now,
            source_path: req.source_path,
            source_url: req.source_url,
            author: req.author,
            annotation_count: 0,
            reply_count: 0,
        };
        let manifest = DocManifest {
            summary: summary.clone(),
            pages: page_metas,
        };
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        fs::write(dir.join("source.txt"), &req.content)?;

        Ok(PushDocResponse {
            id,
            page_count: summary.page_count,
            summary,
        })
    }

    /// Re-paginates all existing documents on disk from their saved `source.txt` using the current
    /// paginator layout (e.g. full-width book layout without static margin notes).
    pub fn rerender_all_docs(&self) -> Result<(usize, usize)> {
        let docs_dir = self.root.join("docs");
        let mut docs_done = 0usize;
        let mut total_pages = 0usize;
        let Ok(entries) = fs::read_dir(&docs_dir) else {
            return Ok((0, 0));
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let manifest_path = dir.join("manifest.json");
            let source_path = dir.join("source.txt");
            let Ok(manifest_raw) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(mut manifest) = serde_json::from_str::<DocManifest>(&manifest_raw) else {
                continue;
            };
            let content = fs::read_to_string(&source_path).unwrap_or_default();
            let rendered = render_document(
                &manifest.summary.title,
                manifest.summary.category,
                manifest.summary.kind,
                &content,
                manifest
                    .summary
                    .source_path
                    .as_deref()
                    .or(manifest.summary.source_url.as_deref()),
            )?;

            // Remove old page files so shrunk page counts leave no stale pages behind.
            if let Ok(files) = fs::read_dir(&dir) {
                for f in files.flatten() {
                    let name = f.file_name();
                    let s = name.to_string_lossy();
                    if s.starts_with("page_") && (s.ends_with(".png") || s.ends_with(".rle")) {
                        let _ = fs::remove_file(f.path());
                    }
                }
            }

            let mut page_metas = Vec::with_capacity(rendered.len());
            for page in rendered {
                fs::write(
                    dir.join(format!("page_{:03}.png", page.meta.index)),
                    &page.png_bytes,
                )?;
                fs::write(
                    dir.join(format!("page_{:03}.rle", page.meta.index)),
                    &page.rle_bytes,
                )?;
                page_metas.push(page.meta);
            }

            manifest.summary.page_count = page_metas.len();
            manifest.summary.updated_at = Utc::now().to_rfc3339();
            manifest.pages = page_metas;
            fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;

            docs_done += 1;
            total_pages += manifest.summary.page_count;
        }
        Ok((docs_done, total_pages))
    }

    pub fn list_docs(&self) -> Result<Vec<DocSummary>> {
        let mut docs = Vec::new();
        let docs_dir = self.root.join("docs");
        if !docs_dir.exists() {
            return Ok(docs);
        }
        for entry in fs::read_dir(&docs_dir)? {
            let entry = entry?;
            let manifest_path = entry.path().join("manifest.json");
            if manifest_path.exists() {
                if let Ok(raw) = fs::read_to_string(&manifest_path) {
                    if let Ok(m) = serde_json::from_str::<DocManifest>(&raw) {
                        docs.push(m.summary);
                    }
                }
            }
        }
        docs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(docs)
    }

    pub fn load_manifest(&self, id: &str) -> Result<DocManifest> {
        let path = self.doc_dir(id).join("manifest.json");
        let raw =
            fs::read_to_string(&path).with_context(|| format!("document `{id}` not found"))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn load_page_png(&self, id: &str, page: usize) -> Result<Vec<u8>> {
        let path = self.doc_dir(id).join(format!("page_{page:03}.png"));
        fs::read(&path).with_context(|| format!("page {page} for document `{id}` not found"))
    }

    /// Loads pre-encoded PackBits RLE bytes for ultra-fast decoding (~2ms on ARMv7 rM1).
    /// Lazily generates and caches `.rle` from existing `.png` pages if not yet cached.
    pub fn load_page_rle(&self, id: &str, page: usize) -> Result<Vec<u8>> {
        let rle_path = self.doc_dir(id).join(format!("page_{page:03}.rle"));
        if rle_path.exists() {
            return Ok(fs::read(&rle_path)?);
        }
        let png_path = self.doc_dir(id).join(format!("page_{page:03}.png"));
        let (_w, _h, gray) = crate::exporter::decode_grayscale_png(&png_path)?;
        let rle = kainote_protocol::rle::encode_rle(&gray);
        let _ = fs::write(&rle_path, &rle);
        Ok(rle)
    }

    pub fn load_submission(&self, id: &str) -> Result<Option<ReviewSubmission>> {
        let path = self.doc_dir(id).join("review_submission.json");
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    pub fn list_doc_replies(&self, id: &str) -> Result<Vec<InlineReply>> {
        Ok(self
            .load_submission(id)?
            .map(|s| s.replies)
            .unwrap_or_default())
    }

    /// Handles fresh handwritten margin strokes:
    /// - Persists strokes immediately
    /// - Either queues a `PendingQuestion` for independent agents (default, zero API keys!)
    ///   or answers synchronously if a local CLI command / API key / mock mode is configured.
    #[cfg(test)]
    pub fn ask_inline(
        &self,
        id: &str,
        cfg: &AppConfig,
        req: AskInlineRequest,
    ) -> Result<AskInlineResponse> {
        self.ask_inline_opt(id, cfg, req, false)
    }

    pub fn ask_inline_opt(
        &self,
        id: &str,
        cfg: &AppConfig,
        req: AskInlineRequest,
        wait_cli: bool,
    ) -> Result<AskInlineResponse> {
        let mut manifest = self.load_manifest(id)?;
        let doc_dir = self.doc_dir(id);

        let mut sub = self.load_submission(id)?.unwrap_or(ReviewSubmission {
            doc_id: id.to_string(),
            strokes: Vec::new(),
            stamps: Vec::new(),
            replies: Vec::new(),
            submitted_at: Utc::now().to_rfc3339(),
        });
        for s in &req.new_strokes {
            if !sub.strokes.iter().any(|existing| existing.id == s.id) {
                sub.strokes.push(s.clone());
            }
        }

        let outcome = handle_inline_ask(cfg, &self.root, &manifest, &doc_dir, &req)?;

        match outcome {
            InlineOutcome::Immediate(reply) => {
                sub.replies.push(reply.clone());
                sub.submitted_at = Utc::now().to_rfc3339();
                fs::write(
                    doc_dir.join("review_submission.json"),
                    serde_json::to_string_pretty(&sub)?,
                )?;
                manifest.summary.reply_count = sub.replies.len();
                manifest.summary.status = DocStatus::Reading;
                manifest.summary.updated_at = Utc::now().to_rfc3339();
                fs::write(
                    doc_dir.join("manifest.json"),
                    serde_json::to_string_pretty(&manifest)?,
                )?;
                Ok(AskInlineResponse {
                    reply: Some(reply),
                    pending_question_id: None,
                    pending_rect: None,
                })
            }
            InlineOutcome::Queued {
                question,
                pending_rect,
                async_cli,
            } => {
                sub.submitted_at = Utc::now().to_rfc3339();
                fs::write(
                    doc_dir.join("review_submission.json"),
                    serde_json::to_string_pretty(&sub)?,
                )?;
                let q_path = self
                    .pending_questions_dir()
                    .join(format!("{}.json", question.id));
                fs::write(&q_path, serde_json::to_string_pretty(&question)?)?;

                // If a local CLI agent (`claude`, etc.) is active:
                // - When `wait_cli` (`?wait=1`) is set by `kainote-device`'s background socket thread,
                //   run immediately and return the finished reply in this single HTTP response (0ms polling lag!).
                // - Otherwise spawn in background and return `pending_question_id`.
                if let Some(job) = async_cli {
                    if wait_cli {
                        let qid = question.id.clone();
                        println!("[cli-agent] answering qid={qid} via {} (direct)...", job.badge);
                        match run_cli_job(&job) {
                            Ok(raw_reply) => {
                                let (q_summary, answer) =
                                    parse_qa_reply(&raw_reply, Some(&job.context));
                                let rep = self.answer_question(
                                    &qid,
                                    AgentReplyRequest {
                                        reply_text: answer,
                                        agent: Some(job.badge.clone()),
                                        handwriting_summary: q_summary,
                                    },
                                )?;
                                return Ok(AskInlineResponse {
                                    reply: Some(rep),
                                    pending_question_id: None,
                                    pending_rect: None,
                                });
                            }
                            Err(e) => {
                                eprintln!("[cli-agent] command failed qid={qid}: {e:#}");
                                let rep = self.answer_question(
                                    &qid,
                                    AgentReplyRequest {
                                        reply_text: format!("Agent CLI error: {e}"),
                                        agent: Some("ERR".into()),
                                        handwriting_summary: None,
                                    },
                                )?;
                                return Ok(AskInlineResponse {
                                    reply: Some(rep),
                                    pending_question_id: None,
                                    pending_rect: None,
                                });
                            }
                        }
                    }

                    let store_bg = self.clone();
                    let qid_bg = question.id.clone();
                    std::thread::spawn(move || {
                        println!("[cli-agent] answering qid={qid_bg} via {}...", job.badge);
                        match run_cli_job(&job) {
                            Ok(raw_reply) => {
                                let (q_summary, answer) =
                                    parse_qa_reply(&raw_reply, Some(&job.context));
                                match store_bg.answer_question(
                                    &qid_bg,
                                    AgentReplyRequest {
                                        reply_text: answer,
                                        agent: Some(job.badge.clone()),
                                        handwriting_summary: q_summary,
                                    },
                                ) {
                                    Ok(rep) => println!(
                                        "[cli-agent] replied qid={qid_bg} [{}] -> {}",
                                        rep.provider, rep.reply_text
                                    ),
                                    Err(e) => eprintln!("[cli-agent] save failed qid={qid_bg}: {e:#}"),
                                }
                            }
                            Err(e) => {
                                eprintln!("[cli-agent] command failed qid={qid_bg}: {e:#}");
                                let _ = store_bg.answer_question(
                                    &qid_bg,
                                    AgentReplyRequest {
                                        reply_text: format!("Agent CLI error: {e}"),
                                        agent: Some("ERR".into()),
                                        handwriting_summary: None,
                                    },
                                );
                            }
                        }
                    });
                }

                Ok(AskInlineResponse {
                    reply: None,
                    pending_question_id: Some(question.id),
                    pending_rect: Some(pending_rect),
                })
            }
        }
    }

    /// Lists pending handwritten questions waiting for an independent agent to reply (FIFO order).
    pub fn list_pending_questions(&self) -> Result<Vec<PendingQuestion>> {
        let mut out = Vec::new();
        let dir = self.pending_questions_dir();
        if !dir.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(q) = serde_json::from_str::<PendingQuestion>(&raw) {
                        out.push(q);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(out)
    }

    pub fn load_question_crop(&self, qid: &str) -> Result<Vec<u8>> {
        let p1 = self.pending_questions_dir().join(format!("{qid}.png"));
        if p1.exists() {
            return Ok(fs::read(p1)?);
        }
        let p2 = self.answered_questions_dir().join(format!("{qid}.png"));
        if p2.exists() {
            return Ok(fs::read(p2)?);
        }
        bail!("crop PNG for question `{qid}` not found")
    }

    /// Called by an independent agent (`kainote-daemon reply` or `POST /questions/:qid/reply`)
    /// to push an inline reply directly onto the reMarkable page below the user's handwriting!
    pub fn answer_question(&self, qid: &str, req: AgentReplyRequest) -> Result<InlineReply> {
        let q_json = self.pending_questions_dir().join(format!("{qid}.json"));
        let raw = fs::read_to_string(&q_json)
            .with_context(|| format!("pending question `{qid}` not found"))?;
        let q: PendingQuestion = serde_json::from_str(&raw)?;

        let mut manifest = self.load_manifest(&q.doc_id)?;
        let doc_dir = self.doc_dir(&q.doc_id);
        let mut sub = self.load_submission(&q.doc_id)?.unwrap_or(ReviewSubmission {
            doc_id: q.doc_id.clone(),
            strokes: Vec::new(),
            stamps: Vec::new(),
            replies: Vec::new(),
            submitted_at: Utc::now().to_rfc3339(),
        });

        let clean_text = sanitize_margin_reply(&req.reply_text);
        if clean_text.is_empty() {
            bail!("reply_text must not be empty");
        }

        let existing_on_page: Vec<InlineReply> = sub
            .replies
            .iter()
            .filter(|r| r.page == q.page)
            .cloned()
            .collect();
        let placement = compute_reply_placement(q.stroke_bounds, &clean_text, &existing_on_page);

        let badge = req
            .agent
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "AGENT".into())
            .to_ascii_uppercase();

        let reply = InlineReply {
            id: q.id.clone(),
            page: q.page,
            anchor_id: q.anchor_id.clone(),
            stroke_ids: q.stroke_ids.clone(),
            placement,
            handwriting_summary: req.handwriting_summary,
            reply_text: clean_text,
            provider: badge,
            created_at: Utc::now().to_rfc3339(),
        };

        sub.replies.push(reply.clone());
        sub.submitted_at = Utc::now().to_rfc3339();
        fs::write(
            doc_dir.join("review_submission.json"),
            serde_json::to_string_pretty(&sub)?,
        )?;

        manifest.summary.reply_count = sub.replies.len();
        manifest.summary.status = DocStatus::Reading;
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        fs::write(
            doc_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;

        // Move question artifacts from pending -> answered.
        let _ = fs::rename(&q_json, self.answered_questions_dir().join(format!("{qid}.json")));
        let q_png = self.pending_questions_dir().join(format!("{qid}.png"));
        if q_png.exists() {
            let _ = fs::rename(&q_png, self.answered_questions_dir().join(format!("{qid}.png")));
        }

        Ok(reply)
    }

    pub fn submit_review(&self, id: &str, mut submission: ReviewSubmission) -> Result<ReviewExport> {
        let mut manifest = self.load_manifest(id)?;
        submission.doc_id = id.to_string();
        if submission.submitted_at.is_empty() {
            submission.submitted_at = Utc::now().to_rfc3339();
        }

        let doc_dir = self.doc_dir(id);
        let review_dir = self.review_dir(id);
        fs::write(
            doc_dir.join("review_submission.json"),
            serde_json::to_string_pretty(&submission)?,
        )?;

        let export = export_review(&manifest, &doc_dir, &review_dir, &submission)?;

        manifest.summary.status = DocStatus::Annotated;
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        manifest.summary.annotation_count = export.items.len();
        manifest.summary.reply_count = submission.replies.len();
        fs::write(
            doc_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;

        Ok(export)
    }

    pub fn load_review_export(&self, id: &str) -> Result<Option<ReviewExport>> {
        let path = self.review_dir(id).join("review.json");
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    pub fn load_review_markdown(&self, id: &str) -> Result<String> {
        let path = self.review_dir(id).join("review.md");
        if !path.exists() {
            bail!("no exported notes yet for document `{id}`");
        }
        Ok(fs::read_to_string(&path)?)
    }

    /// Lightweight stroke persistence for Unlimited Sketchpad (supports unbounded world coords!).
    pub fn save_sketch_strokes(&self, id: &str, strokes: Vec<Stroke>) -> Result<()> {
        let doc_dir = self.doc_dir(id);
        let mut manifest = self.load_manifest(id)?;
        let existing_replies = self
            .load_submission(id)?
            .map(|s| s.replies)
            .unwrap_or_default();
        let sub = ReviewSubmission {
            doc_id: id.to_string(),
            strokes: strokes.clone(),
            stamps: Vec::new(),
            replies: existing_replies,
            submitted_at: Utc::now().to_rfc3339(),
        };
        fs::write(
            doc_dir.join("review_submission.json"),
            serde_json::to_string_pretty(&sub)?,
        )?;
        manifest.summary.status = if strokes.is_empty() {
            DocStatus::Unread
        } else {
            DocStatus::Annotated
        };
        manifest.summary.annotation_count = strokes.len();
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        fs::write(
            doc_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        Ok(())
    }

    pub fn delete_doc(&self, id: &str) -> Result<()> {
        let d = self.doc_dir(id);
        if d.exists() {
            fs::remove_dir_all(&d)?;
        }
        let r = self.review_dir(id);
        if r.exists() {
            let _ = fs::remove_dir_all(&r);
        }
        Ok(())
    }

    pub fn ask_sketchpad(
        &self,
        id: &str,
        cfg: &AppConfig,
        req: SketchAskRequest,
        wait_cli: bool,
    ) -> Result<SketchAskResponse> {
        self.save_sketch_strokes(id, req.strokes.clone())?;
        match prepare_sketch_ask(cfg, &self.root, &req)? {
            SketchOutcome::Immediate(ai_strokes) => {
                if !ai_strokes.is_empty() {
                    let mut all = req.strokes.clone();
                    all.extend(ai_strokes.clone());
                    let _ = self.save_sketch_strokes(id, all);
                }
                Ok(make_immediate_response(ai_strokes))
            }
            SketchOutcome::Async { task_id, job } => {
                if wait_cli {
                    let tasks_dir = self.root.join("sketch_tasks");
                    let status = execute_async_sketch_job(&tasks_dir, &task_id, &job, &req);
                    if let Some(err) = status.error {
                        bail!("{err}");
                    }
                    if !status.ai_strokes.is_empty() {
                        let mut merged = self
                            .load_submission(id)
                            .ok()
                            .flatten()
                            .map(|s| s.strokes)
                            .unwrap_or_else(|| req.strokes.clone());
                        for s in &status.ai_strokes {
                            if !merged.iter().any(|ex| ex.id == s.id) {
                                merged.push(s.clone());
                            }
                        }
                        let _ = self.save_sketch_strokes(id, merged);
                    }
                    return Ok(make_immediate_response(status.ai_strokes));
                }

                let store_bg = self.clone();
                let doc_id_bg = id.to_string();
                let tid_bg = task_id.clone();
                let req_bg = req;
                std::thread::spawn(move || {
                    let tasks_dir = store_bg.root().join("sketch_tasks");
                    let status = execute_async_sketch_job(&tasks_dir, &tid_bg, &job, &req_bg);
                    if !status.ai_strokes.is_empty() {
                        if let Ok(Some(mut sub)) = store_bg.load_submission(&doc_id_bg) {
                            for s in &status.ai_strokes {
                                if !sub.strokes.iter().any(|ex| ex.id == s.id) {
                                    sub.strokes.push(s.clone());
                                }
                            }
                            let _ = store_bg.save_sketch_strokes(&doc_id_bg, sub.strokes);
                        }
                    }
                });
                Ok(SketchAskResponse {
                    ai_strokes: Vec::new(),
                    task_id: Some(task_id),
                })
            }
        }
    }

    pub fn load_sketch_task(&self, task_id: &str) -> Result<SketchTaskStatus> {
        let path = self
            .root
            .join("sketch_tasks")
            .join(format!("{task_id}.json"));
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("sketch task `{task_id}` not found"))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn seed_demo_docs(&self) -> Result<Vec<PushDocResponse>> {
        let mut created = Vec::new();
        created.push(self.push_doc(PushDocRequest {
            title: "Agent Plan: Distributed Query Cache Redesign".into(),
            category: DocCategory::Plan,
            kind: DocKind::Markdown,
            source_path: Some("docs/query_cache_plan.md".into()),
            source_url: None,
            author: Some("Coding Agent".into()),
            content: DEMO_PLAN.into(),
        })?);
        created.push(self.push_doc(PushDocRequest {
            title: "X Briefing (Sample) — DBs, AI Agents & Systems".into(),
            category: DocCategory::XFeed,
            kind: DocKind::Markdown,
            source_path: None,
            source_url: Some("https://x.com".into()),
            author: Some("Grok Agent".into()),
            content: DEMO_X_FEED.into(),
        })?);
        created.push(self.push_doc(PushDocRequest {
            title: "Paper Notes: LSM-Trees vs. Learned Storage Engines".into(),
            category: DocCategory::Article,
            kind: DocKind::Markdown,
            source_path: None,
            source_url: Some("https://arxiv.org/list/cs.DB/recent".into()),
            author: Some("arXiv cs.DB".into()),
            content: DEMO_PAPER.into(),
        })?);
        created.push(self.push_doc(PushDocRequest {
            title: "System Architecture Sketchpad".into(),
            category: DocCategory::Sketch,
            kind: DocKind::Sketch,
            source_path: None,
            source_url: None,
            author: None,
            content: String::new(),
        })?);
        Ok(created)
    }
}

const DEMO_PLAN: &str = r#"# Agent Plan: Distributed Query Cache Redesign

Write a question or comment anywhere in the right margin and pause ~2 seconds — your agent receives the crop and replies inline right below your handwriting!

## 1. Problem Statement

Our analytical query router currently caches whole SQL results per-node in local memory. Under bursty read traffic, cache hit ratios drop below 40% and hot partitions cause tail latency spikes.

## 2. Proposed Architecture

- Partition cache keys by normalized AST fingerprint + snapshot LSN so stale reads are impossible.
- Use consistent hashing with bounded loads across stateless cache nodes.
- Fall back to direct storage-engine scan whenever a cache peer times out after 15ms.

```rust
pub struct CacheKey {
    pub ast_hash: u64,
    pub snapshot_lsn: u64,
    pub tenant_id: u32,
}
```

> Open Question: Should we compress cached Arrow record batches with LZ4 or Zstd level 1 before writing to the NVMe tier?

## 3. Next Steps

- [x] Benchmark AST canonicalizer latency on 10k production queries
- [ ] Validate invalidation behavior during leader failover
- [ ] Roll out shadow reads on staging cluster
"#;

const DEMO_X_FEED: &str = r#"# X Briefing — Databases, AI Agents & Systems

> Drop any Grok briefing Markdown into `~/.kainote/inbox/x_feed/` (or POST `/docs` with `category: "x_feed"`) — zero API keys needed!

## Databases & Storage Engines

- **@andy_pavlo** shared benchmark results comparing vectorized execution vs. JIT compilation on DuckDB and Umbra — showing SIMD-friendly pipelines beat naive LLVM codegen on short OLAP queries due to compile overhead.
- **@phileaton** posted a deep dive on deterministic simulation testing for Raft storage engines: injecting deterministic disk fsync reordering caught 3 subtle recovery bugs in under 20 minutes.

## AI Agents & Inference

- **@karpathy** discussed treating context windows like RAM and external markdown/artifact stores like disk, emphasizing tight human-in-the-loop review surfaces over fully autonomous loops.
- New thread on speculative decoding + KV-cache quantization showing 2.4x latency reductions on consumer Apple Silicon hardware with negligible reasoning degradation.

## Systems & Rust

- Discussion on `io_uring` vs. classic `epoll` for small-packet RPC servers: batching submission queues shines once concurrency crosses ~256 sockets.
"#;

const DEMO_PAPER: &str = r#"# Paper Notes: LSM-Trees vs. Learned Storage Engines

> Curated from `cs.DB` & engineering blogs. Circle any concept or jot a margin question — your agent replies right underneath your handwriting.

## 1. The RUM Conjecture in Practice

Every storage engine trades off Read overhead, Update (write) overhead, and Memory/space amplification. Classical B-Trees optimize point reads and range scans at the expense of random write amplification, whereas Log-Structured Merge-Trees (LSM-Trees) convert random writes into sequential SSTable flushes.

## 2. Compaction Trade-Offs

- **Leveled Compaction (RocksDB default):** Bounds space amplification to ~1.1x and limits read amplification, at the cost of higher write amplification (~10x-30x).
- **Tiered / Size-Tiered Compaction:** Minimizes write amplification for ingest-heavy workloads, but can temporarily double disk usage and hurt point-lookup latency.

## 3. Where Learned Indexes Fit

Learned index models replace internal B-Tree fence pointers with piecewise-linear CDF approximations. On immutable SSTables inside an LSM-Tree, learned models cut index memory footprint by 4x-10x without paying any online retraining penalty on writes.

> Margin exercise: Write a question to the right of this section (e.g. "How do learned indexes handle skewed string keys?") and pause 2 seconds.
"#;

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_protocol::auth::is_safe_id;
use kainote_protocol::normalize_highlights;
use kainote_protocol::{
    AgentReplyRequest, AskInlineRequest, AskInlineResponse, AutosaveRequest, DeviceId, DocCategory,
    DocKind, DocManifest, DocSearchResponse, DocStatus, DocSummary, InlineReply, PendingQuestion,
    PushDocRequest, PushDocResponse, ReplyHighlight, ReviewExport, ReviewSubmission,
    SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke, ThreadReplyRequest, ThreadTurn,
};
use uuid::Uuid;

use crate::ai::{
    compute_reply_placement_in, parse_qa_reply, prepare_inline_ask, sanitize_margin_reply,
};
use crate::bots::BotRequest;
use crate::config::AppConfig;
use crate::exporter::{decode_grayscale_png, export_review};
use crate::paginator::{
    render_document, render_document_for_profile, render_document_with_figures,
    render_document_with_options,
};

fn needs_layout_variant(device: Option<DeviceId>) -> Option<DeviceId> {
    match device {
        Some(DeviceId::KindlePw3) => Some(DeviceId::KindlePw3),
        _ => None,
    }
}
use crate::reader::figures::GrayBitmap;
use crate::sketch_ai::{execute_sketch_job, make_immediate_response, prepare_sketch_ask};

/// Atomically writes `bytes` to `path` via a unique sibling temporary file + `fsync` + `rename`,
/// ensuring readers never observe truncated or partially written JSON/Markdown state.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| "file".into());
    let nonce = &Uuid::new_v4().to_string()[..8];
    let tmp_path = parent.join(format!(".tmp.{fname}.{nonce}"));

    let write_res = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        // Best-effort cleanup of sibling temp file when atomic write fails.
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    doc_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("docs"))?;
        fs::create_dir_all(root.join("reviews"))?;
        fs::create_dir_all(root.join("questions/pending"))?;
        fs::create_dir_all(root.join("questions/answered"))?;
        Ok(Self {
            root,
            doc_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn doc_mutex(&self, id: &str) -> Arc<Mutex<()>> {
        let mut map = self.doc_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn doc_lock(&self, id: &str) -> Arc<Mutex<()>> {
        self.doc_mutex(id)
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
        self.push_doc_with_options(req, &HashMap::new(), &[])
    }

    pub fn push_doc_with_options(
        &self,
        req: PushDocRequest,
        figures: &HashMap<String, GrayBitmap>,
        math_command: &[String],
    ) -> Result<PushDocResponse> {
        let id = Uuid::new_v4().to_string()[..8].to_string();
        let src_ref = req.source_path.as_deref().or(req.source_url.as_deref());
        let rendered = if figures.is_empty() && math_command.is_empty() {
            render_document(&req.title, req.category, req.kind, &req.content, src_ref)?
        } else if math_command.is_empty() {
            render_document_with_figures(
                &req.title,
                req.category,
                req.kind,
                &req.content,
                src_ref,
                figures,
            )?
        } else {
            render_document_with_options(
                &req.title,
                req.category,
                req.kind,
                &req.content,
                src_ref,
                figures,
                math_command,
            )?
        };

        let doc_lock = self.doc_mutex(&id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

        let dir = self.doc_dir(&id);
        fs::create_dir_all(&dir)?;

        if !figures.is_empty() {
            let figs_dir = dir.join("figures");
            fs::create_dir_all(&figs_dir)?;
            for (key, bmp) in figures {
                if let Some(idx_str) = key.strip_prefix("fig:") {
                    if idx_str.bytes().all(|b| b.is_ascii_digit()) {
                        let mut c = kainote_hal::Canvas::new(bmp.width, bmp.height);
                        c.pixels.copy_from_slice(&bmp.pixels);
                        if let Ok(png) = crate::paginator::encode_grayscale_png(&c) {
                            // Best-effort figure PNG persistence for future `rerender_all_docs`.
                            let _ = fs::write(figs_dir.join(format!("fig_{idx_str}.png")), png);
                        }
                    }
                }
            }
        }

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
            source: req.source,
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
            archived: false,
            last_page: None,
        };
        let manifest = DocManifest {
            summary: summary.clone(),
            pages: page_metas,
        };
        atomic_write(&dir.join("source.txt"), req.content.as_bytes())?;
        atomic_write(
            &dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?.as_bytes(),
        )?;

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
            let Some(id_os) = dir.file_name() else {
                continue;
            };
            let id = id_os.to_string_lossy().to_string();
            if id.starts_with('.') {
                continue;
            }

            let doc_lock = self.doc_mutex(&id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

            let manifest_path = dir.join("manifest.json");
            let source_path = dir.join("source.txt");
            let Ok(manifest_raw) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(mut manifest) = serde_json::from_str::<DocManifest>(&manifest_raw) else {
                continue;
            };
            let content = fs::read_to_string(&source_path).unwrap_or_default();
            let math_cmd = AppConfig::reload(&self.root)
                .map(|c| c.reader.math_command)
                .unwrap_or_default();
            let saved_figs = load_saved_figures(&dir.join("figures"));
            let rendered = render_document_with_options(
                &manifest.summary.title,
                manifest.summary.category,
                manifest.summary.kind,
                &content,
                manifest
                    .summary
                    .source_path
                    .as_deref()
                    .or(manifest.summary.source_url.as_deref()),
                &saved_figs,
                &math_cmd,
            )?;

            // Remove old page files & stale per-device cached renders so updated pagination regenerates cleanly.
            if let Ok(files) = fs::read_dir(&dir) {
                for f in files.flatten() {
                    let name = f.file_name();
                    let s = name.to_string_lossy();
                    if s.starts_with("page_") && (s.ends_with(".png") || s.ends_with(".rle")) {
                        // Best-effort removal of stale page image before re-writing fresh pages.
                        let _ = fs::remove_file(f.path());
                    }
                }
            }
            let _ = fs::remove_dir_all(dir.join("devices"));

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
            atomic_write(
                &manifest_path,
                serde_json::to_string_pretty(&manifest)?.as_bytes(),
            )?;

            docs_done += 1;
            total_pages += manifest.summary.page_count;
        }
        Ok((docs_done, total_pages))
    }

    pub fn list_docs(&self) -> Result<Vec<DocSummary>> {
        self.list_docs_for(None)
    }

    pub fn list_docs_for(&self, device: Option<DeviceId>) -> Result<Vec<DocSummary>> {
        let variant_dev = needs_layout_variant(device);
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
                        let mut summary = m.summary;
                        summary.last_page = self.read_last_page(&summary.id);
                        if let Some(dev) = variant_dev {
                            let v_manifest =
                                self.variant_dir(&summary.id, dev).join("manifest.json");
                            if let Ok(v_raw) = fs::read_to_string(&v_manifest) {
                                if let Ok(vm) = serde_json::from_str::<DocManifest>(&v_raw) {
                                    summary.page_count = vm.pages.len();
                                }
                            }
                        }
                        docs.push(summary);
                    }
                }
            }
        }
        docs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(docs)
    }

    fn variant_dir(&self, id: &str, dev: DeviceId) -> PathBuf {
        self.doc_dir(id).join("devices").join(dev.as_str())
    }

    fn ensure_device_variant_unlocked(
        &self,
        id: &str,
        base: &DocManifest,
        dev: DeviceId,
    ) -> Result<(DocManifest, PathBuf)> {
        let vdir = self.variant_dir(id, dev);
        let vmanifest_path = vdir.join("manifest.json");
        if let Ok(raw) = fs::read_to_string(&vmanifest_path) {
            if let Ok(mut vm) = serde_json::from_str::<DocManifest>(&raw) {
                vm.summary = base.summary.clone();
                vm.summary.page_count = vm.pages.len();
                return Ok((vm, vdir));
            }
        }

        let base_dir = self.doc_dir(id);
        let content = fs::read_to_string(base_dir.join("source.txt")).unwrap_or_default();
        let math_cmd = AppConfig::reload(&self.root)
            .map(|c| c.reader.math_command)
            .unwrap_or_default();
        let saved_figs = load_saved_figures(&base_dir.join("figures"));
        let rendered = render_document_for_profile(
            &base.summary.title,
            base.summary.category,
            base.summary.kind,
            &content,
            base.summary
                .source_path
                .as_deref()
                .or(base.summary.source_url.as_deref()),
            &saved_figs,
            &math_cmd,
            dev.profile(),
        )?;

        fs::create_dir_all(&vdir)?;
        let mut page_metas = Vec::with_capacity(rendered.len());
        for page in rendered {
            fs::write(
                vdir.join(format!("page_{:03}.png", page.meta.index)),
                &page.png_bytes,
            )?;
            fs::write(
                vdir.join(format!("page_{:03}.rle", page.meta.index)),
                &page.rle_bytes,
            )?;
            page_metas.push(page.meta);
        }

        let mut summary = base.summary.clone();
        summary.page_count = page_metas.len();
        let variant_manifest = DocManifest {
            summary,
            pages: page_metas,
        };
        atomic_write(
            &vmanifest_path,
            serde_json::to_string_pretty(&variant_manifest)?.as_bytes(),
        )?;
        Ok((variant_manifest, vdir))
    }

    fn load_manifest_unlocked(&self, id: &str) -> Result<DocManifest> {
        let path = self.doc_dir(id).join("manifest.json");
        let raw =
            fs::read_to_string(&path).with_context(|| format!("document `{id}` not found"))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn load_manifest(&self, id: &str) -> Result<DocManifest> {
        self.load_manifest_for(id, None)
    }

    pub fn load_manifest_for(&self, id: &str, device: Option<DeviceId>) -> Result<DocManifest> {
        let mut m = if let Some(dev) = needs_layout_variant(device) {
            let doc_lock = self.doc_mutex(id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
            let base = self.load_manifest_unlocked(id)?;
            self.ensure_device_variant_unlocked(id, &base, dev)?.0
        } else {
            self.load_manifest_unlocked(id)?
        };
        m.summary.last_page = self.read_last_page(id);
        Ok(m)
    }

    fn position_path(&self, id: &str) -> PathBuf {
        self.doc_dir(id).join("position.json")
    }

    /// The page the reader was last on, kept apart from the manifest so that turning a page
    /// never rewrites the manifest or moves the document in the inbox.
    pub fn read_last_page(&self, id: &str) -> Option<usize> {
        if !is_safe_id(id) {
            return None;
        }
        let raw = fs::read_to_string(self.position_path(id)).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        v.get("page")?.as_u64().map(|p| p as usize)
    }

    pub fn set_last_page(&self, id: &str, page: usize) -> Result<()> {
        if !is_safe_id(id) {
            bail!("invalid document id `{id}`");
        }
        if !self.doc_dir(id).join("manifest.json").exists() {
            bail!("document `{id}` not found");
        }
        let body = serde_json::json!({ "page": page, "updated_at": Utc::now().to_rfc3339() });
        atomic_write(&self.position_path(id), body.to_string().as_bytes())
    }

    /// Full-text search over one document's source, mapped to pages.
    pub fn search_doc(&self, id: &str, query: &str) -> Result<DocSearchResponse> {
        self.search_doc_for(id, query, None)
    }

    pub fn search_doc_for(
        &self,
        id: &str,
        query: &str,
        device: Option<DeviceId>,
    ) -> Result<DocSearchResponse> {
        let manifest = self.load_manifest_for(id, device)?;
        let source = fs::read_to_string(self.doc_dir(id).join("source.txt")).unwrap_or_default();
        Ok(crate::search::search_doc(&manifest, &source, query))
    }

    /// Reads a handwritten search query with the configured reply bot (or the sketch bot).
    pub fn read_handwritten_query(&self, cfg: &AppConfig, strokes: &[Stroke]) -> Result<String> {
        let name = [cfg.reply.trim(), cfg.sketch.trim()]
            .into_iter()
            .find(|n| !n.is_empty())
            .context("no AI bot is configured to read handwriting (set `reply` in config.toml)")?;
        let bot = cfg.bot(name)?.clone();
        let png = crate::search::render_query_png(strokes)?;
        let raw = crate::bots::complete(
            &bot,
            &BotRequest {
                system: "",
                prompt: crate::search::READ_QUERY_PROMPT,
                images: std::slice::from_ref(&png),
                search: None,
                max_output_tokens: 60,
            },
        )
        .context("reading the handwritten query failed")?;
        Ok(crate::search::clean_read_query(&raw))
    }

    fn resolve_page_dir(&self, id: &str, device: Option<DeviceId>) -> Result<PathBuf> {
        if let Some(dev) = needs_layout_variant(device) {
            let doc_lock = self.doc_mutex(id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
            let base = self.load_manifest_unlocked(id)?;
            Ok(self.ensure_device_variant_unlocked(id, &base, dev)?.1)
        } else {
            Ok(self.doc_dir(id))
        }
    }

    pub fn load_page_png_for(
        &self,
        id: &str,
        page: usize,
        device: Option<DeviceId>,
    ) -> Result<Vec<u8>> {
        let dir = self.resolve_page_dir(id, device)?;
        let path = dir.join(format!("page_{page:03}.png"));
        fs::read(&path).with_context(|| format!("page {page} for document `{id}` not found"))
    }

    /// Loads pre-encoded PackBits RLE bytes for ultra-fast decoding (~2ms on ARMv7).
    /// Lazily generates and caches `.rle` from existing `.png` pages if not yet cached.
    pub fn load_page_rle_for(
        &self,
        id: &str,
        page: usize,
        device: Option<DeviceId>,
    ) -> Result<Vec<u8>> {
        let dir = self.resolve_page_dir(id, device)?;
        let rle_path = dir.join(format!("page_{page:03}.rle"));
        if rle_path.exists() {
            return Ok(fs::read(&rle_path)?);
        }
        let png_path = dir.join(format!("page_{page:03}.png"));
        let (_w, _h, gray) = decode_grayscale_png(&png_path)?;
        let rle = kainote_protocol::rle::encode_rle(&gray);
        // Best-effort cache write; caller still receives the encoded `rle` bytes even if disk cache fails.
        let _ = atomic_write(&rle_path, &rle);
        Ok(rle)
    }

    fn load_submission_unlocked(&self, id: &str) -> Result<Option<ReviewSubmission>> {
        let path = self.doc_dir(id).join("review_submission.json");
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    pub fn load_submission(&self, id: &str) -> Result<Option<ReviewSubmission>> {
        self.load_submission_unlocked(id)
    }

    fn save_submission_and_manifest_unlocked(
        &self,
        id: &str,
        sub: &ReviewSubmission,
        manifest: &DocManifest,
    ) -> Result<()> {
        let doc_dir = self.doc_dir(id);
        if !doc_dir.exists() {
            bail!("document `{id}` not found");
        }
        atomic_write(
            &doc_dir.join("review_submission.json"),
            serde_json::to_string_pretty(sub)?.as_bytes(),
        )?;
        atomic_write(
            &doc_dir.join("manifest.json"),
            serde_json::to_string_pretty(manifest)?.as_bytes(),
        )?;
        Ok(())
    }

    pub fn list_doc_replies(&self, id: &str) -> Result<Vec<InlineReply>> {
        Ok(self
            .load_submission(id)?
            .map(|s| s.replies)
            .unwrap_or_default())
    }

    /// Fast, non-exporting ink & stamp autosave endpoint (`POST /docs/:id/autosave`).
    /// Serializes writes via per-document mutex and preserves all existing inline AI replies.
    pub fn autosave_doc(&self, id: &str, req: AutosaveRequest) -> Result<()> {
        // Client timestamp is informational; daemon stamps authoritative UTC `submitted_at`.
        let _ = req.updated_at_ms;
        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut manifest = self.load_manifest_unlocked(id)?;
        let existing_replies = self
            .load_submission_unlocked(id)?
            .map(|s| s.replies)
            .unwrap_or_default();

        let sub = ReviewSubmission {
            doc_id: id.to_string(),
            strokes: req.strokes,
            stamps: req.stamps,
            replies: existing_replies,
            submitted_at: Utc::now().to_rfc3339(),
            device: None,
        };

        manifest.summary.annotation_count = sub.strokes.len() + sub.stamps.len();
        manifest.summary.reply_count = sub.replies.len();
        if manifest.summary.status == DocStatus::Unread && manifest.summary.annotation_count > 0 {
            manifest.summary.status = DocStatus::Reading;
        }
        manifest.summary.updated_at = Utc::now().to_rfc3339();

        self.save_submission_and_manifest_unlocked(id, &sub, &manifest)
    }

    /// Handles fresh handwritten margin strokes:
    /// - Persists strokes immediately
    /// - Either queues a `PendingQuestion` for independent agents (default, zero API keys.)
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
        let bot_opt = if cfg.reply.trim().is_empty() {
            None
        } else {
            let bot = cfg.bot(&cfg.reply)?.clone();
            let badge = cfg.reply.trim().to_ascii_uppercase();
            Some((bot, badge))
        };

        // Phase 1: Under per-doc lock, merge `new_strokes`, generate crop PNG, and persist queued state.
        // Drop `_guard` BEFORE executing any bot call so background autosaves never block.
        let prepared = {
            let doc_lock = self.doc_mutex(id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

            let mut manifest = self.load_manifest_unlocked(id)?;
            let (target_manifest, target_dir) = if let Some(dev) = needs_layout_variant(req.device)
            {
                self.ensure_device_variant_unlocked(id, &manifest, dev)?
            } else {
                (manifest.clone(), self.doc_dir(id))
            };

            let mut sub = self
                .load_submission_unlocked(id)?
                .unwrap_or(ReviewSubmission {
                    doc_id: id.to_string(),
                    strokes: Vec::new(),
                    stamps: Vec::new(),
                    replies: Vec::new(),
                    submitted_at: Utc::now().to_rfc3339(),
                    device: req.device,
                });
            for s in &req.new_strokes {
                if !sub.strokes.iter().any(|existing| existing.id == s.id) {
                    sub.strokes.push(s.clone());
                }
            }

            let prepared =
                prepare_inline_ask(cfg, &self.root, &target_manifest, &target_dir, &req)?;
            sub.submitted_at = Utc::now().to_rfc3339();
            manifest.summary.annotation_count = sub.strokes.len() + sub.stamps.len();
            manifest.summary.reply_count = sub.replies.len();
            if manifest.summary.status == DocStatus::Unread && manifest.summary.annotation_count > 0
            {
                manifest.summary.status = DocStatus::Reading;
            }
            manifest.summary.updated_at = Utc::now().to_rfc3339();
            self.save_submission_and_manifest_unlocked(id, &sub, &manifest)?;

            let pending_dir = self.pending_questions_dir();
            fs::create_dir_all(&pending_dir)?;
            let qid = &prepared.question.id;
            atomic_write(
                &pending_dir.join(format!("{qid}.png")),
                &prepared.crop_png_bytes,
            )?;
            atomic_write(
                &pending_dir.join(format!("{qid}.json")),
                serde_json::to_string_pretty(&prepared.question)?.as_bytes(),
            )?;
            prepared
        };

        let qid = prepared.question.id.clone();
        let pending_rect = prepared.pending_rect;

        let Some((bot, badge)) = bot_opt else {
            return Ok(AskInlineResponse {
                reply: None,
                pending_question_id: Some(qid),
                pending_rect: Some(pending_rect),
            });
        };

        if wait_cli {
            println!("[reply-bot] answering qid={qid} via {badge} (direct)...");
            match crate::bots::complete(
                &bot,
                &BotRequest {
                    system: "",
                    prompt: &prepared.prompt,
                    images: std::slice::from_ref(&prepared.crop_png_bytes),
                    search: None,
                    max_output_tokens: 300,
                },
            ) {
                Ok(raw_reply) => {
                    let fallback_ctx =
                        (!prepared.context.is_empty()).then_some(prepared.context.as_str());
                    let (q_summary, answer) = parse_qa_reply(&raw_reply, fallback_ctx);
                    let rep = self.answer_question(
                        &qid,
                        AgentReplyRequest {
                            reply_text: answer,
                            agent: Some(badge),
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
                    let pending_dir = self.pending_questions_dir();
                    // Best-effort cleanup of orphaned pending question JSON when bot call fails.
                    let _ = fs::remove_file(pending_dir.join(format!("{qid}.json")));
                    // Best-effort cleanup of orphaned pending question crop PNG when bot call fails.
                    let _ = fs::remove_file(pending_dir.join(format!("{qid}.png")));
                    return Err(e.context("inline reply bot call failed"));
                }
            }
        }

        let store_bg = self.clone();
        let qid_bg = qid.clone();
        std::thread::spawn(move || {
            println!("[reply-bot] answering qid={qid_bg} via {badge}...");
            match crate::bots::complete(
                &bot,
                &BotRequest {
                    system: "",
                    prompt: &prepared.prompt,
                    images: std::slice::from_ref(&prepared.crop_png_bytes),
                    search: None,
                    max_output_tokens: 300,
                },
            ) {
                Ok(raw_reply) => {
                    let fallback_ctx =
                        (!prepared.context.is_empty()).then_some(prepared.context.as_str());
                    let (q_summary, answer) = parse_qa_reply(&raw_reply, fallback_ctx);
                    match store_bg.answer_question(
                        &qid_bg,
                        AgentReplyRequest {
                            reply_text: answer,
                            agent: Some(badge),
                            handwriting_summary: q_summary,
                        },
                    ) {
                        Ok(rep) => println!(
                            "[reply-bot] replied qid={qid_bg} [{}] -> {}",
                            rep.provider, rep.reply_text
                        ),
                        Err(e) => eprintln!("[reply-bot] save failed qid={qid_bg}: {e:#}"),
                    }
                }
                Err(e) => {
                    eprintln!("[reply-bot] bot `{badge}` failed qid={qid_bg}: {e:#}");
                    let pending_dir = store_bg.pending_questions_dir();
                    // Best-effort cleanup of failed background pending question JSON; never save a fake reply.
                    let _ = fs::remove_file(pending_dir.join(format!("{qid_bg}.json")));
                    // Best-effort cleanup of failed background pending question crop PNG.
                    let _ = fs::remove_file(pending_dir.join(format!("{qid_bg}.png")));
                }
            }
        });

        Ok(AskInlineResponse {
            reply: None,
            pending_question_id: Some(qid),
            pending_rect: Some(pending_rect),
        })
    }

    /// Answers a handwritten reply to an AI reply and appends both to the reply's thread.
    /// The bot is called without holding the document lock, so autosaves are never blocked.
    pub fn reply_in_thread(
        &self,
        id: &str,
        reply_id: &str,
        cfg: &AppConfig,
        req: ThreadReplyRequest,
    ) -> Result<InlineReply> {
        if cfg.reply.trim().is_empty() {
            bail!("no reply bot configured: set `reply` in ~/.kainote/config.toml");
        }
        let bot = cfg.bot(&cfg.reply)?.clone();
        let badge = cfg.reply.trim().to_ascii_uppercase();

        let (prompt, images) = {
            let doc_lock = self.doc_mutex(id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
            let manifest = self.load_manifest_unlocked(id)?;
            let sub = self
                .load_submission_unlocked(id)?
                .with_context(|| format!("document `{id}` has no replies"))?;
            let reply = sub
                .replies
                .iter()
                .find(|r| r.id == reply_id)
                .with_context(|| format!("reply `{reply_id}` not found"))?;
            let context = reply
                .anchor_id
                .as_deref()
                .and_then(|aid| {
                    manifest
                        .pages
                        .get(reply.page)
                        .and_then(|p| p.blocks.iter().find(|b| b.id == aid))
                })
                .map(|b| b.text_excerpt.clone())
                .unwrap_or_default();
            let prompt =
                crate::ai::build_thread_prompt(&manifest, reply, &context, cfg.reply_max_words);
            let mut images = vec![crate::ai::render_reply_box_png(
                &req.strokes,
                req.box_w,
                req.box_h,
            )?];
            // The crop the first question was asked with, when it is still on disk.
            for dir in [self.answered_questions_dir(), self.pending_questions_dir()] {
                if let Ok(bytes) = fs::read(dir.join(format!("{reply_id}.png"))) {
                    images.push(bytes);
                    break;
                }
            }
            (prompt, images)
        };

        println!("[thread] id={id} reply={reply_id} asking {badge}...");
        let raw = crate::bots::complete(
            &bot,
            &BotRequest {
                system: "",
                prompt: &prompt,
                images: &images,
                search: None,
                max_output_tokens: 400,
            },
        )
        .context("thread reply bot call failed")?;
        let (user_text, answer) = parse_qa_reply(&raw, None);
        if answer.trim().is_empty() {
            bail!("the reply bot returned an empty answer");
        }

        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = self.load_manifest_unlocked(id)?;
        let mut sub = self
            .load_submission_unlocked(id)?
            .with_context(|| format!("document `{id}` has no replies"))?;
        let reply = sub
            .replies
            .iter_mut()
            .find(|r| r.id == reply_id)
            .with_context(|| format!("reply `{reply_id}` was removed"))?;
        reply.thread.push(ThreadTurn {
            id: Uuid::new_v4().to_string()[..8].to_string(),
            strokes: req.strokes,
            box_w: req.box_w,
            box_h: req.box_h,
            user_text,
            reply_text: answer,
            provider: badge,
            created_at: Utc::now().to_rfc3339(),
        });
        let updated = reply.clone();
        sub.submitted_at = Utc::now().to_rfc3339();
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        self.save_submission_and_manifest_unlocked(id, &sub, &manifest)?;
        Ok(updated)
    }

    /// Replaces the highlighted words of one AI reply.
    pub fn set_reply_highlights(
        &self,
        id: &str,
        reply_id: &str,
        highlights: &[ReplyHighlight],
    ) -> Result<InlineReply> {
        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
        let manifest = self.load_manifest_unlocked(id)?;
        let mut sub = self
            .load_submission_unlocked(id)?
            .with_context(|| format!("document `{id}` has no replies"))?;
        let reply = sub
            .replies
            .iter_mut()
            .find(|r| r.id == reply_id)
            .with_context(|| format!("reply `{reply_id}` not found"))?;
        reply.highlights = clamp_highlights(reply, highlights);
        let updated = reply.clone();
        self.save_submission_and_manifest_unlocked(id, &sub, &manifest)?;
        Ok(updated)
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

    fn answer_question_unlocked(
        &self,
        qid: &str,
        q: PendingQuestion,
        q_json: &Path,
        req: AgentReplyRequest,
    ) -> Result<InlineReply> {
        if !q_json.exists() {
            bail!("pending question `{qid}` not found");
        }

        let mut manifest = self.load_manifest_unlocked(&q.doc_id)?;
        let mut sub = self
            .load_submission_unlocked(&q.doc_id)?
            .unwrap_or(ReviewSubmission {
                doc_id: q.doc_id.clone(),
                strokes: Vec::new(),
                stamps: Vec::new(),
                replies: Vec::new(),
                submitted_at: Utc::now().to_rfc3339(),
                device: q.device,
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
        let profile = q.device.unwrap_or(DeviceId::Rm1).profile();
        let placement = compute_reply_placement_in(
            q.stroke_bounds,
            &clean_text,
            &existing_on_page,
            profile.width,
            profile.height,
        );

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
            thread: Vec::new(),
            highlights: Vec::new(),
        };

        sub.replies.push(reply.clone());
        sub.submitted_at = Utc::now().to_rfc3339();

        manifest.summary.annotation_count = sub.strokes.len() + sub.stamps.len();
        manifest.summary.reply_count = sub.replies.len();
        if manifest.summary.status == DocStatus::Unread {
            manifest.summary.status = DocStatus::Reading;
        }
        manifest.summary.updated_at = Utc::now().to_rfc3339();

        self.save_submission_and_manifest_unlocked(&q.doc_id, &sub, &manifest)?;

        // Move question artifacts from pending -> answered; reply is already durably saved above.
        let _ = fs::rename(
            q_json,
            self.answered_questions_dir().join(format!("{qid}.json")),
        );
        let q_png = self.pending_questions_dir().join(format!("{qid}.png"));
        if q_png.exists() {
            // Best-effort archive move of crop PNG alongside answered question metadata.
            let _ = fs::rename(
                &q_png,
                self.answered_questions_dir().join(format!("{qid}.png")),
            );
        }

        Ok(reply)
    }

    /// Called by an independent agent (`kainote-daemon reply` or `POST /questions/:qid/reply`)
    /// to push an inline reply directly onto the reMarkable page below the user's handwriting.
    pub fn answer_question(&self, qid: &str, req: AgentReplyRequest) -> Result<InlineReply> {
        let q_json = self.pending_questions_dir().join(format!("{qid}.json"));
        let raw = fs::read_to_string(&q_json)
            .with_context(|| format!("pending question `{qid}` not found"))?;
        let q: PendingQuestion = serde_json::from_str(&raw)?;

        let doc_lock = self.doc_mutex(&q.doc_id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

        self.answer_question_unlocked(qid, q, &q_json, req)
    }

    pub fn submit_review(
        &self,
        id: &str,
        mut submission: ReviewSubmission,
    ) -> Result<ReviewExport> {
        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut manifest = self.load_manifest_unlocked(id)?;
        submission.doc_id = id.to_string();
        if submission.submitted_at.is_empty() {
            submission.submitted_at = Utc::now().to_rfc3339();
        }
        if let Ok(Some(existing)) = self.load_submission_unlocked(id) {
            for r in existing.replies {
                match submission.replies.iter_mut().find(|cur| cur.id == r.id) {
                    // Threads only grow on the daemon, so its copy is never behind the
                    // tablet's; highlights are made on the tablet, so its copy wins.
                    Some(cur) => {
                        if r.thread.len() > cur.thread.len() {
                            cur.thread = r.thread;
                        }
                        cur.highlights = clamp_highlights(cur, &cur.highlights.clone());
                    }
                    None => submission.replies.push(r),
                }
            }
        }

        let doc_dir = self.doc_dir(id);
        let review_dir = self.review_dir(id);
        let (export_manifest, export_page_dir) =
            if let Some(dev) = needs_layout_variant(submission.device) {
                self.ensure_device_variant_unlocked(id, &manifest, dev)?
            } else {
                (manifest.clone(), doc_dir.clone())
            };
        atomic_write(
            &doc_dir.join("review_submission.json"),
            serde_json::to_string_pretty(&submission)?.as_bytes(),
        )?;

        let export = export_review(&export_manifest, &export_page_dir, &review_dir, &submission)?;

        manifest.summary.status = DocStatus::Annotated;
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        manifest.summary.annotation_count = export.items.len();
        manifest.summary.reply_count = submission.replies.len();
        atomic_write(
            &doc_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest)?.as_bytes(),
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

    fn save_sketch_strokes_unlocked(&self, id: &str, strokes: Vec<Stroke>) -> Result<()> {
        let mut manifest = self.load_manifest_unlocked(id)?;
        let existing_replies = self
            .load_submission_unlocked(id)?
            .map(|s| s.replies)
            .unwrap_or_default();
        let sub = ReviewSubmission {
            doc_id: id.to_string(),
            strokes: strokes.clone(),
            stamps: Vec::new(),
            replies: existing_replies,
            submitted_at: Utc::now().to_rfc3339(),
            device: None,
        };
        manifest.summary.status = if strokes.is_empty() {
            DocStatus::Unread
        } else {
            DocStatus::Annotated
        };
        manifest.summary.annotation_count = strokes.len();
        manifest.summary.reply_count = sub.replies.len();
        manifest.summary.updated_at = Utc::now().to_rfc3339();
        self.save_submission_and_manifest_unlocked(id, &sub, &manifest)
    }

    /// Lightweight stroke persistence for Unlimited Sketchpad (supports unbounded world coords!).
    pub fn save_sketch_strokes(&self, id: &str, strokes: Vec<Stroke>) -> Result<()> {
        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_sketch_strokes_unlocked(id, strokes)
    }

    pub fn delete_doc(&self, id: &str) -> Result<()> {
        if !is_safe_id(id) {
            bail!("invalid document id `{id}`");
        }
        let doc_lock = self.doc_mutex(id);
        let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
        let d = self.doc_dir(id);
        if d.exists() {
            fs::remove_dir_all(&d)?;
        }
        let r = self.review_dir(id);
        if r.exists() {
            // Best-effort removal of exported review artifacts after primary doc directory is deleted.
            let _ = fs::remove_dir_all(&r);
        }
        Ok(())
    }

    pub fn set_archived(&self, doc_id: &str, archived: bool) -> Result<DocSummary> {
        if !is_safe_id(doc_id) {
            bail!("invalid document id `{doc_id}`");
        }
        let lock = self.doc_lock(doc_id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut manifest = self.load_manifest_unlocked(doc_id)?;
        manifest.summary.archived = archived;
        if archived {
            manifest.summary.status = DocStatus::Archived;
        } else if manifest.summary.status == DocStatus::Archived {
            manifest.summary.status =
                if manifest.summary.annotation_count > 0 || manifest.summary.reply_count > 0 {
                    DocStatus::Annotated
                } else {
                    DocStatus::Reading
                };
        }
        manifest.summary.updated_at = Utc::now().to_rfc3339();

        let manifest_path = self.doc_dir(doc_id).join("manifest.json");
        atomic_write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest)?.as_bytes(),
        )?;
        Ok(manifest.summary)
    }

    pub fn prune_transient_artifacts(&self, max_age_days: u64) -> Result<usize> {
        let now = SystemTime::now();
        let max_age = Duration::from_secs(max_age_days.saturating_mul(86_400));
        let tmp_max_age = Duration::from_secs(3600);
        let mut pruned = 0usize;

        // 1. Remove leftover `.tmp.` files older than 1 hour anywhere under `<root>`
        pruned += prune_stale_tmp_files(&self.root, now, tmp_max_age);

        // 2. Remove transient files older than `max_age_days` in `sketch_tasks/` and `questions/answered/`
        for dir in [
            self.root.join("sketch_tasks"),
            self.answered_questions_dir(),
        ] {
            if !dir.exists() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let path = entry.path();
                let is_expired = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|mtime| now.duration_since(mtime).unwrap_or(Duration::ZERO) > max_age)
                    .unwrap_or(false);
                if is_expired && fs::remove_file(&path).is_ok() {
                    pruned += 1;
                }
            }
        }

        Ok(pruned)
    }

    pub fn ask_sketchpad(
        &self,
        id: &str,
        cfg: &AppConfig,
        req: SketchAskRequest,
        wait_cli: bool,
    ) -> Result<SketchAskResponse> {
        {
            let doc_lock = self.doc_mutex(id);
            let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.save_sketch_strokes_unlocked(id, req.strokes.clone())?;
        }

        let job = prepare_sketch_ask(cfg, &self.root, &req)?;
        let task_id = job.task_id.clone();

        if wait_cli {
            let tasks_dir = self.root.join("sketch_tasks");
            let status = execute_sketch_job(&tasks_dir, &job, &req);
            if let Some(err) = status.error {
                bail!("{err}");
            }
            if !status.ai_strokes.is_empty() || status.reply.is_some() {
                let doc_lock = self.doc_mutex(id);
                let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut manifest = self.load_manifest_unlocked(id)?;
                let mut sub = self
                    .load_submission_unlocked(id)?
                    .unwrap_or(ReviewSubmission {
                        doc_id: id.to_string(),
                        strokes: req.strokes.clone(),
                        stamps: Vec::new(),
                        replies: Vec::new(),
                        submitted_at: Utc::now().to_rfc3339(),
                        device: None,
                    });
                for s in &status.ai_strokes {
                    if !sub.strokes.iter().any(|ex| ex.id == s.id) {
                        sub.strokes.push(s.clone());
                    }
                }
                if let Some(ref rep) = status.reply {
                    if !sub.replies.iter().any(|ex| ex.id == rep.id) {
                        sub.replies.push(rep.clone());
                    }
                }
                sub.submitted_at = Utc::now().to_rfc3339();
                manifest.summary.annotation_count = sub.strokes.len();
                manifest.summary.reply_count = sub.replies.len();
                if !sub.strokes.is_empty() || !sub.replies.is_empty() {
                    manifest.summary.status = DocStatus::Annotated;
                }
                manifest.summary.updated_at = Utc::now().to_rfc3339();
                self.save_submission_and_manifest_unlocked(id, &sub, &manifest)?;
            }
            return Ok(make_immediate_response(status.ai_strokes, status.reply));
        }

        let store_bg = self.clone();
        let doc_id_bg = id.to_string();
        let req_bg = req;
        std::thread::spawn(move || {
            let tasks_dir = store_bg.root().join("sketch_tasks");
            let status = execute_sketch_job(&tasks_dir, &job, &req_bg);
            if !status.ai_strokes.is_empty() || status.reply.is_some() {
                let doc_lock = store_bg.doc_mutex(&doc_id_bg);
                let _guard = doc_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Ok(mut manifest) = store_bg.load_manifest_unlocked(&doc_id_bg) {
                    let mut sub = store_bg
                        .load_submission_unlocked(&doc_id_bg)
                        .ok()
                        .flatten()
                        .unwrap_or(ReviewSubmission {
                            doc_id: doc_id_bg.clone(),
                            strokes: req_bg.strokes.clone(),
                            stamps: Vec::new(),
                            replies: Vec::new(),
                            submitted_at: Utc::now().to_rfc3339(),
                            device: None,
                        });
                    for s in &status.ai_strokes {
                        if !sub.strokes.iter().any(|ex| ex.id == s.id) {
                            sub.strokes.push(s.clone());
                        }
                    }
                    if let Some(ref rep) = status.reply {
                        if !sub.replies.iter().any(|ex| ex.id == rep.id) {
                            sub.replies.push(rep.clone());
                        }
                    }
                    sub.submitted_at = Utc::now().to_rfc3339();
                    manifest.summary.annotation_count = sub.strokes.len();
                    manifest.summary.reply_count = sub.replies.len();
                    if !sub.strokes.is_empty() || !sub.replies.is_empty() {
                        manifest.summary.status = DocStatus::Annotated;
                    }
                    manifest.summary.updated_at = Utc::now().to_rfc3339();
                    if let Err(e) =
                        store_bg.save_submission_and_manifest_unlocked(&doc_id_bg, &sub, &manifest)
                    {
                        eprintln!("[sketch-ai] failed saving strokes for `{doc_id_bg}`: {e:#}");
                    }
                }
            }
        });
        Ok(SketchAskResponse {
            ai_strokes: Vec::new(),
            reply: None,
            task_id: Some(task_id),
        })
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
        let created = vec![
            self.push_doc(PushDocRequest {
                title: "Agent Plan: Distributed Query Cache Redesign".into(),
                category: DocCategory::Plan,
                source: None,
                kind: DocKind::Markdown,
                source_path: Some("docs/query_cache_plan.md".into()),
                source_url: None,
                author: Some("Coding Agent".into()),
                content: DEMO_PLAN.into(),
            })?,
            self.push_doc(PushDocRequest {
                title: "X Briefing (Sample) — DBs, AI Agents & Systems".into(),
                category: DocCategory::Reading,
                source: Some("X BRIEF".into()),
                kind: DocKind::Markdown,
                source_path: None,
                source_url: Some("https://x.com".into()),
                author: Some("Reader Bot".into()),
                content: DEMO_X_FEED.into(),
            })?,
            self.push_doc(PushDocRequest {
                title: "Paper Notes: LSM-Trees vs. Learned Storage Engines".into(),
                category: DocCategory::Reading,
                source: Some("ARXIV".into()),
                kind: DocKind::Markdown,
                source_path: None,
                source_url: Some("https://arxiv.org/list/cs.DB/recent".into()),
                author: Some("arXiv cs.DB".into()),
                content: DEMO_PAPER.into(),
            })?,
            self.push_doc(PushDocRequest {
                title: "System Architecture Sketchpad".into(),
                category: DocCategory::Sketch,
                source: None,
                kind: DocKind::Sketch,
                source_path: None,
                source_url: None,
                author: None,
                content: String::new(),
            })?,
        ];
        Ok(created)
    }
}

/// Drops highlight runs that point past the end of their answer and merges the rest.
fn clamp_highlights(reply: &InlineReply, hs: &[ReplyHighlight]) -> Vec<ReplyHighlight> {
    let clamped: Vec<ReplyHighlight> = hs
        .iter()
        .filter_map(|h| {
            let words = reply.answer_text(h.turn)?.split_whitespace().count();
            Some(ReplyHighlight {
                turn: h.turn,
                start_word: h.start_word.min(words),
                end_word: h.end_word.min(words),
            })
        })
        .collect();
    normalize_highlights(&clamped)
}

fn load_saved_figures(figs_dir: &Path) -> HashMap<String, GrayBitmap> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(figs_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if let Some(idx_str) = s.strip_prefix("fig_").and_then(|r| r.strip_suffix(".png")) {
            if idx_str.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok((width, height, pixels)) = decode_grayscale_png(&entry.path()) {
                    map.insert(
                        format!("fig:{idx_str}"),
                        GrayBitmap {
                            width,
                            height,
                            pixels,
                        },
                    );
                }
            }
        }
    }
    map
}

fn prune_stale_tmp_files(dir: &Path, now: SystemTime, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            removed += prune_stale_tmp_files(&path, now, max_age);
        } else if ft.is_file() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".tmp.") {
                let is_expired = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|mtime| now.duration_since(mtime).unwrap_or(Duration::ZERO) > max_age)
                    .unwrap_or(false);
                if is_expired && fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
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

> Curated by the Kainote reader (`kainote-daemon reader run`, or `POST /docs` with `category: "reading"` and `source: "X BRIEF"`).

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

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::{Stamp, StampKind, StrokePoint, ToolKind};
    use std::sync::Barrier;
    use std::thread;

    fn make_margin_stroke(id: &str, y: f32, ts: u64) -> Stroke {
        Stroke {
            id: id.to_string(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.6,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1180.0,
                    y: y + 18.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: ts,
            author_is_ai: false,
        }
    }

    fn notes_stroke(id: &str, sheet: usize, y: f32) -> Stroke {
        Stroke {
            id: id.to_string(),
            page: kainote_protocol::notes_page(sheet),
            tool: ToolKind::Pen,
            width: 3.0,
            points: vec![
                StrokePoint {
                    x: 40.0,
                    y,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 400.0,
                    y: y + 20.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 1,
            author_is_ai: false,
        }
    }

    #[test]
    fn threads_highlights_and_notes_questions_survive_export() {
        let tmp = std::env::temp_dir().join(format!("kainote_store_thread_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let mut cfg = AppConfig::default();
        cfg.reply = cfg.bots.keys().next().cloned().unwrap();
        let badge = cfg.reply.to_ascii_uppercase();
        let pushed = store
            .push_doc(PushDocRequest {
                title: "Thread Doc".into(),
                category: DocCategory::Plan,
                source: None,
                kind: DocKind::Markdown,
                content: "# Joins\n\nGrace hash joins partition both inputs before joining.\n"
                    .into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();
        let id = pushed.id.clone();

        // 1. A margin question on page 1, answered at once.
        let q = make_margin_stroke("q1", 300.0, 1);
        let first = crate::bots::with_mock(
            |_, _| Ok("Q: why partition?\nA: So each part fits in memory.".into()),
            || {
                store.ask_inline_opt(
                    &id,
                    &cfg,
                    AskInlineRequest {
                        doc_id: id.clone(),
                        page: 0,
                        new_strokes: vec![q.clone()],
                        all_page_strokes: vec![q.clone()],
                        existing_replies: Vec::new(),
                        device: None,
                        notes: None,
                    },
                    true,
                )
            },
        )
        .unwrap()
        .reply
        .unwrap();

        // 2. The user writes back under the answer; the reply joins the same thread.
        let seen = std::rc::Rc::new(std::cell::RefCell::new((0usize, String::new())));
        let seen2 = seen.clone();
        let mut box_stroke = make_margin_stroke("b1", 40.0, 2);
        for p in &mut box_stroke.points {
            p.x -= 900.0;
        }
        let threaded = crate::bots::with_mock(
            move |_, req| {
                *seen2.borrow_mut() = (req.images.len(), req.prompt.to_string());
                Ok("Q: what if it does not fit?\nA: Partition again, recursively.".into())
            },
            || {
                store.reply_in_thread(
                    &id,
                    &first.id,
                    &cfg,
                    ThreadReplyRequest {
                        strokes: vec![box_stroke.clone()],
                        box_w: 1200,
                        box_h: 400,
                        device: None,
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(threaded.thread.len(), 1);
        let turn = &threaded.thread[0];
        assert_eq!(turn.user_text.as_deref(), Some("what if it does not fit?"));
        assert_eq!(turn.reply_text, "Partition again, recursively.");
        assert_eq!(turn.provider, badge);
        let (images, prompt) = seen.borrow().clone();
        assert_eq!(images, 2, "reply box + the original question's crop");
        assert!(prompt.contains("So each part fits in memory."));
        assert!(prompt.contains("USER: why partition?"));

        // 3. Highlights are clamped to the answer and merged.
        let hl = store
            .set_reply_highlights(
                &id,
                &first.id,
                &[
                    ReplyHighlight {
                        turn: None,
                        start_word: 1,
                        end_word: 3,
                    },
                    ReplyHighlight {
                        turn: None,
                        start_word: 2,
                        end_word: 4,
                    },
                    ReplyHighlight {
                        turn: Some(0),
                        start_word: 2,
                        end_word: 99,
                    },
                    ReplyHighlight {
                        turn: Some(7),
                        start_word: 0,
                        end_word: 1,
                    },
                ],
            )
            .unwrap();
        assert_eq!(
            hl.highlights,
            vec![
                ReplyHighlight {
                    turn: None,
                    start_word: 1,
                    end_word: 4
                },
                ReplyHighlight {
                    turn: Some(0),
                    start_word: 2,
                    end_word: 3
                },
            ]
        );
        assert_eq!(
            hl.highlighted_passages(),
            vec![
                (None, "each part fits".to_string()),
                (Some(0), "recursively.".to_string())
            ]
        );

        // 4. A question asked on the notes sheet gets the reading page as context.
        let n1 = notes_stroke("n1", 0, 60.0);
        let seen_notes = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let seen_notes2 = seen_notes.clone();
        let notes_reply = crate::bots::with_mock(
            move |_, req| {
                *seen_notes2.borrow_mut() = req.prompt.to_string();
                Ok("Q: cost of a hash join?\nA: Linear in both inputs.".into())
            },
            || {
                store.ask_inline_opt(
                    &id,
                    &cfg,
                    AskInlineRequest {
                        doc_id: id.clone(),
                        page: kainote_protocol::notes_page(0),
                        new_strokes: vec![n1.clone()],
                        all_page_strokes: vec![n1.clone()],
                        existing_replies: Vec::new(),
                        device: None,
                        notes: Some(kainote_protocol::NotesAskContext {
                            reading_page: 0,
                            sheet_w: 1250,
                            sheet_h: 1200,
                        }),
                    },
                    true,
                )
            },
        )
        .unwrap()
        .reply
        .unwrap();
        assert!(notes_reply.is_notes());
        assert_eq!(notes_reply.page, kainote_protocol::notes_page(0));
        let np = seen_notes.borrow().clone();
        assert!(np.contains("side notes"), "{np}");
        assert!(np.contains("Grace hash joins partition"), "{np}");

        // 5. The tablet exports with a stale copy of the reply (no thread yet) but its own
        //    highlights: the thread is kept, and the tablet's highlights win.
        let mut stale = first.clone();
        stale.highlights = vec![ReplyHighlight {
            turn: None,
            start_word: 0,
            end_word: 1,
        }];
        let sub = ReviewSubmission {
            doc_id: id.clone(),
            strokes: vec![q.clone(), n1.clone()],
            stamps: Vec::new(),
            replies: vec![stale],
            submitted_at: String::new(),
            device: None,
        };
        let export = store.submit_review(&id, sub).unwrap();
        let saved = store.load_submission(&id).unwrap().unwrap();
        let merged = saved.replies.iter().find(|r| r.id == first.id).unwrap();
        assert_eq!(merged.thread.len(), 1);
        assert_eq!(merged.highlights[0].end_word, 1);
        assert!(saved.replies.iter().any(|r| r.id == notes_reply.id));

        assert_eq!(export.notes.len(), 1);
        assert_eq!(export.notes[0].replies.len(), 1);
        assert_eq!(export.notes[0].stroke_count, 1);
        let img = export.notes[0].image_file.clone().unwrap();
        assert!(store.review_dir(&id).join(&img).exists());
        // Notes ink never shows up as a page annotation.
        assert!(export.items.iter().all(|i| i.page == 0));

        let md = fs::read_to_string(store.review_dir(&id).join("review.md")).unwrap();
        assert!(md.contains("## Side Notes"), "{md}");
        assert!(md.contains("==So=="), "{md}");
        assert!(
            md.contains("**You replied:** what if it does not fit?"),
            "{md}"
        );
        assert!(md.contains("Partition again, recursively."), "{md}");
        assert!(md.contains("cost of a hash join?"), "{md}");
        assert!(md.contains("Thread Replies:** 1"), "{md}");

        let learn = crate::learnings::mechanical_sections(&export);
        assert!(learn.contains("Highlighted in AI answers"), "{learn}");
        assert!(learn.contains("notes sheet 1"), "{learn}");
        let lp = crate::learnings::build_prompt(&export, None);
        assert!(
            lp.contains("Reader replied: what if it does not fit?"),
            "{lp}"
        );
        assert!(lp.contains("Notes sheet 1"), "{lp}");

        let _ = fs::remove_dir_all(tmp);
    }

    #[test]
    fn concurrent_autosave_and_reply_never_lose_writes() {
        let tmp = std::env::temp_dir().join(format!("kainote_store_conc_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let cfg = AppConfig {
            reply: String::new(),
            ..AppConfig::default()
        };

        let pushed = store
            .push_doc(PushDocRequest {
                title: "Concurrency Stress Doc".into(),
                category: DocCategory::Plan,
                source: None,
                kind: DocKind::Markdown,
                content: "# Concurrency Test\n\nVerify per-doc mutex and atomic writes.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();
        let doc_id = pushed.id.clone();

        let reply_threads = 10usize;
        let mut qids = Vec::with_capacity(reply_threads);
        let mut initial_strokes = Vec::with_capacity(reply_threads);

        for i in 0..reply_threads {
            let s = make_margin_stroke(
                &format!("q_stroke_{i}"),
                200.0 + (i as f32) * 45.0,
                i as u64,
            );
            initial_strokes.push(s.clone());
            let resp = store
                .ask_inline(
                    &doc_id,
                    &cfg,
                    AskInlineRequest {
                        doc_id: doc_id.clone(),
                        page: 0,
                        new_strokes: vec![s],
                        all_page_strokes: initial_strokes.clone(),
                        existing_replies: Vec::new(),
                        device: None,
                        notes: None,
                    },
                )
                .unwrap();
            qids.push(
                resp.pending_question_id
                    .expect("should queue pending question"),
            );
        }

        // Synchronize 1 autosave thread + `reply_threads` concurrent reply writers + 1 reader thread.
        let barrier = Arc::new(Barrier::new(reply_threads + 2));
        let mut handles = Vec::new();

        // Thread 0: rapid cumulative autosaves (simulating live ink & stamps from tablet while AI replies arrive)
        {
            let store_auto = store.clone();
            let id_auto = doc_id.clone();
            let bar = Arc::clone(&barrier);
            let base_strokes = initial_strokes.clone();
            handles.push(thread::spawn(move || {
                bar.wait();
                let mut cumulative = base_strokes;
                let stamps = vec![
                    Stamp {
                        id: "stamp_1".into(),
                        page: 0,
                        kind: StampKind::Important,
                        x: 980,
                        y: 220,
                        timestamp_ms: 500,
                    },
                    Stamp {
                        id: "stamp_2".into(),
                        page: 0,
                        kind: StampKind::Question,
                        x: 980,
                        y: 340,
                        timestamp_ms: 501,
                    },
                ];
                for step in 0..25usize {
                    cumulative.push(make_margin_stroke(
                        &format!("auto_stroke_{step}"),
                        700.0 + (step as f32) * 12.0,
                        1000 + step as u64,
                    ));
                    store_auto
                        .autosave_doc(
                            &id_auto,
                            AutosaveRequest {
                                doc_id: id_auto.clone(),
                                strokes: cumulative.clone(),
                                stamps: stamps.clone(),
                                updated_at_ms: 2000 + step as u64,
                            },
                        )
                        .unwrap();
                }
            }));
        }

        // Threads 1..=reply_threads: concurrent `answer_question` calls on the same document
        for (i, qid) in qids.iter().cloned().enumerate() {
            let store_rep = store.clone();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                store_rep
                    .answer_question(
                        &qid,
                        AgentReplyRequest {
                            reply_text: format!("Concurrent agent reply #{i} verified."),
                            agent: Some("CLAUDE".into()),
                            handwriting_summary: Some(format!("Question {i}")),
                        },
                    )
                    .unwrap();
            }));
        }

        // Reader thread: continuously reads & parses JSON files during heavy concurrent writes
        {
            let store_read = store.clone();
            let id_read = doc_id.clone();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                for _ in 0..40 {
                    let m = store_read.load_manifest(&id_read).unwrap();
                    assert_eq!(m.summary.id, id_read);
                    let sub = store_read.load_submission(&id_read).unwrap();
                    assert!(sub.is_some());
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let final_sub = store
            .load_submission(&doc_id)
            .unwrap()
            .expect("submission must exist");
        let final_manifest = store.load_manifest(&doc_id).unwrap();

        // 10 initial question strokes + 25 autosaved strokes = 35 strokes; 2 stamps; 10 replies.
        assert_eq!(final_sub.strokes.len(), reply_threads + 25);
        assert_eq!(final_sub.stamps.len(), 2);
        assert_eq!(final_sub.replies.len(), reply_threads);
        for qid in &qids {
            assert!(
                final_sub.replies.iter().any(|r| &r.id == qid),
                "missing reply for qid {qid}"
            );
        }
        assert_eq!(final_manifest.summary.reply_count, reply_threads);
        assert_eq!(
            final_manifest.summary.annotation_count,
            reply_threads + 25 + 2
        );
        assert_eq!(final_manifest.summary.status, DocStatus::Reading);

        // Verify raw JSON files on disk are valid and no temporary `.tmp.*` files remain.
        let doc_dir = store.doc_dir(&doc_id);
        let raw_manifest = fs::read_to_string(doc_dir.join("manifest.json")).unwrap();
        let _: DocManifest = serde_json::from_str(&raw_manifest).unwrap();
        let raw_sub = fs::read_to_string(doc_dir.join("review_submission.json")).unwrap();
        let _: ReviewSubmission = serde_json::from_str(&raw_sub).unwrap();
        for entry in fs::read_dir(&doc_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.starts_with(".tmp."),
                "leftover temp file found: {name}"
            );
        }

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn set_archived_toggles_and_restores_status() {
        let tmp = std::env::temp_dir().join(format!("kainote_store_arch_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();

        let clean_doc = store
            .push_doc(PushDocRequest {
                title: "Clean Reading Doc".into(),
                category: DocCategory::Reading,
                source: Some("DOE".into()),
                kind: DocKind::Markdown,
                content: "# Clean Doc\n\nBody.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();
        assert_eq!(clean_doc.summary.category, DocCategory::Reading);
        assert_eq!(clean_doc.summary.source.as_deref(), Some("DOE"));

        // Reject unsafe IDs
        assert!(store.set_archived("../etc", true).is_err());

        // Archive unannotated doc -> Archived; unarchive -> Reading
        let arch1 = store.set_archived(&clean_doc.id, true).unwrap();
        assert!(arch1.archived);
        assert_eq!(arch1.status, DocStatus::Archived);

        let unarch1 = store.set_archived(&clean_doc.id, false).unwrap();
        assert!(!unarch1.archived);
        assert_eq!(unarch1.status, DocStatus::Reading);

        // Annotate doc -> Archive -> Unarchive -> restores Annotated
        store
            .autosave_doc(
                &clean_doc.id,
                AutosaveRequest {
                    doc_id: clean_doc.id.clone(),
                    strokes: vec![make_margin_stroke("s1", 240.0, 10)],
                    stamps: Vec::new(),
                    updated_at_ms: 20,
                },
            )
            .unwrap();
        let arch2 = store.set_archived(&clean_doc.id, true).unwrap();
        assert!(arch2.archived);
        assert_eq!(arch2.status, DocStatus::Archived);

        let unarch2 = store.set_archived(&clean_doc.id, false).unwrap();
        assert!(!unarch2.archived);
        assert_eq!(unarch2.status, DocStatus::Annotated);

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prune_transient_artifacts_removes_expired_and_keeps_fresh() {
        let tmp = std::env::temp_dir().join(format!("kainote_store_prune_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();

        let sketch_tasks = tmp.join("sketch_tasks");
        fs::create_dir_all(&sketch_tasks).unwrap();
        let answered = tmp.join("questions/answered");

        let old_task = sketch_tasks.join("old_task.json");
        let fresh_task = sketch_tasks.join("fresh_task.json");
        let old_q = answered.join("old_q.png");
        let fresh_q = answered.join("fresh_q.png");
        let old_tmp = tmp.join("docs/.tmp.manifest.json.1234");
        let fresh_tmp = tmp.join("docs/.tmp.manifest.json.5678");

        for p in [
            &old_task,
            &fresh_task,
            &old_q,
            &fresh_q,
            &old_tmp,
            &fresh_tmp,
        ] {
            fs::write(p, b"transient").unwrap();
        }

        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
        for p in [&old_task, &old_q] {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(ten_days_ago))
                .unwrap();
        }
        fs::File::options()
            .write(true)
            .open(&old_tmp)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_hours_ago))
            .unwrap();

        let pruned = store.prune_transient_artifacts(7).unwrap();
        assert_eq!(pruned, 3);
        assert!(!old_task.exists());
        assert!(!old_q.exists());
        assert!(!old_tmp.exists());
        assert!(fresh_task.exists());
        assert!(fresh_q.exists());
        assert!(fresh_tmp.exists());

        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lazy_pw3_device_variant_caches_and_preserves_shared_metadata() {
        let tmp = std::env::temp_dir().join(format!("kainote_store_pw3_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();

        let pushed = store
            .push_doc(PushDocRequest {
                title: "Responsive Paper".into(),
                category: DocCategory::Reading,
                source: Some("blogs".into()),
                kind: DocKind::Markdown,
                content: "# Responsive Paper\n\n## Alpha\n\n".to_string()
                    + &"Long sentence wrapped differently across 1072px vs 1404px viewports. "
                        .repeat(40),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        // Canonical manifest uses 1404x1872.
        let rm_m = store.load_manifest_for(&pushed.id, None).unwrap();
        assert_eq!(rm_m.pages[0].width, 1404);
        assert_eq!(rm_m.pages[0].height, 1872);

        // Requesting pw3 triggers lazy compilation under devices/pw3/ at 1072x1448.
        let pw3_m = store
            .load_manifest_for(&pushed.id, Some(DeviceId::KindlePw3))
            .unwrap();
        assert_eq!(pw3_m.pages[0].width, 1072);
        assert_eq!(pw3_m.pages[0].height, 1448);
        assert!(pw3_m.pages.len() >= rm_m.pages.len());

        // RLE page bytes match exact 1072 * 1448 pixel count.
        let pw3_rle = store
            .load_page_rle_for(&pushed.id, 0, Some(DeviceId::KindlePw3))
            .unwrap();
        let gray = kainote_protocol::rle::decode_rle(&pw3_rle, 1072 * 1448);
        assert_eq!(gray.len(), 1072 * 1448);

        // Listing docs for pw3 reflects the cached PW3 page count.
        let listed_pw3 = store.list_docs_for(Some(DeviceId::KindlePw3)).unwrap();
        assert_eq!(listed_pw3[0].page_count, pw3_m.pages.len());

        // Rerendering clears cached device variants cleanly.
        let _ = store.rerender_all_docs().unwrap();
        assert!(!store.variant_dir(&pushed.id, DeviceId::KindlePw3).exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}

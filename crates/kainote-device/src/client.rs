use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kainote_protocol::auth::{sign_request, HEADER_SIGNATURE, HEADER_TIMESTAMP};
use kainote_protocol::{
    AppInkRequest, AppInkResponse, AppSessionResponse, AppSummary, ArchiveDocRequest,
    AskInlineRequest, AskInlineResponse, AutosaveRequest, DeviceId, DeviceProfile, DocCategory,
    DocKind, DocManifest, DocSearchRequest, DocSearchResponse, DocSummary, HealthResponse,
    InlineReply, OverlayAskRequest, OverlayAskResponse, PushDocRequest, PushDocResponse,
    ReadingPositionRequest, ReplyHighlight, ReplyHighlightsRequest, ReviewExport, ReviewSubmission,
    SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke, ThreadReplyRequest,
};

const DEFAULT_CACHE_DIR_PATH: &str = "/tmp/kainote_pages";
const CACHE_MAX_BYTES: u64 = 24 * 1024 * 1024;
const CACHE_TARGET_BYTES: u64 = 18 * 1024 * 1024;
const MAX_RESPONSE_BODY_BYTES: u64 = 32 * 1024 * 1024;

struct ClientInner {
    endpoints: Vec<String>,
    token: Option<String>,
    profile: DeviceProfile,
    cache_dir: PathBuf,
    agent: ureq::Agent,
    probe_agent: ureq::Agent,
    active_idx: AtomicUsize,
    clock_offset_secs: AtomicI64,
    clock_synced: AtomicBool,
}

/// Pure-Rust HTTP/1.1 + rustls HTTPS Keep-Alive client for `kainote-daemon` with:
/// - Multi-endpoint USB -> Wi-Fi -> Cloud automatic failover
/// - HMAC-SHA256 request signing + automatic `/health` server clock-skew resync
/// - Bounded 24 MB LRU page & manifest cache
#[derive(Clone)]
pub struct DaemonClient {
    inner: Arc<ClientInner>,
}

impl DaemonClient {
    #[cfg(test)]
    pub fn new(servers_csv: &str, token: Option<String>) -> Self {
        Self::new_with_profile(servers_csv, token, DeviceProfile::RM1)
    }

    pub fn new_with_profile(
        servers_csv: &str,
        token: Option<String>,
        profile: DeviceProfile,
    ) -> Self {
        let endpoints = normalize_endpoints(servers_csv);
        let connect_ms = if endpoints.len() > 1 { 1500 } else { 2500 };

        let agent_cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_millis(connect_ms)))
            .max_idle_connections(8)
            .max_idle_connections_per_host(4)
            .max_idle_age(Duration::from_secs(60))
            .user_agent("kainote-device/0.2")
            .build();
        let agent = ureq::Agent::new_with_config(agent_cfg);

        let probe_cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_millis(1200)))
            .timeout_global(Some(Duration::from_millis(2000)))
            .user_agent("kainote-device/0.2")
            .build();
        let probe_agent = ureq::Agent::new_with_config(probe_cfg);

        let token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        let cache_dir = std::env::var("KAINOTE_CACHE_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CACHE_DIR_PATH));

        Self {
            inner: Arc::new(ClientInner {
                endpoints,
                token,
                profile,
                cache_dir,
                agent,
                probe_agent,
                active_idx: AtomicUsize::new(0),
                clock_offset_secs: AtomicI64::new(0),
                clock_synced: AtomicBool::new(false),
            }),
        }
    }

    pub fn profile(&self) -> DeviceProfile {
        self.inner.profile
    }

    fn device_query(&self) -> String {
        if self.inner.profile.id == DeviceId::Rm1 {
            String::new()
        } else {
            format!("?device={}", self.inner.profile.id.as_str())
        }
    }

    fn cache_prefix(&self, doc_id: &str) -> String {
        if self.inner.profile.id == DeviceId::Rm1 {
            format!("{doc_id}_")
        } else {
            format!("{doc_id}_{}_", self.inner.profile.id.as_str())
        }
    }

    #[allow(dead_code)]
    pub fn display_url(&self) -> String {
        let idx = self.inner.active_idx.load(Ordering::Relaxed);
        self.inner
            .endpoints
            .get(idx)
            .or_else(|| self.inner.endpoints.first())
            .cloned()
            .unwrap_or_else(|| "http://127.0.0.1:8787".to_string())
    }

    fn sync_clock_from_health(&self, endpoint: &str) -> Result<()> {
        let url = format!("{endpoint}/health");
        let resp = self
            .inner
            .probe_agent
            .get(&url)
            .call()
            .with_context(|| format!("GET {url} failed"))?;
        let status = resp.status().as_u16();
        if status != 200 {
            bail!("GET {url} returned HTTP {status}");
        }
        let body = resp
            .into_body()
            .into_with_config()
            .limit(64 * 1024)
            .read_to_vec()
            .with_context(|| format!("failed reading /health body from {endpoint}"))?;
        let health: HealthResponse = serde_json::from_slice(&body)
            .with_context(|| format!("invalid /health JSON from {endpoint}"))?;
        let offset = if health.server_time != 0 {
            health.server_time - local_unix_secs()
        } else {
            0
        };
        self.inner
            .clock_offset_secs
            .store(offset, Ordering::Relaxed);
        self.inner.clock_synced.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn send_once(
        &self,
        endpoint: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> std::result::Result<(u16, Vec<u8>), ureq::Error> {
        let url = format!("{endpoint}{path}");
        let body_bytes = body.unwrap_or(&[]);
        let auth_headers = self.inner.token.as_ref().map(|secret| {
            let ts = local_unix_secs() + self.inner.clock_offset_secs.load(Ordering::Relaxed);
            let sig = sign_request(secret, ts, method, path, body_bytes);
            (ts.to_string(), sig)
        });

        let resp = if method == "POST" {
            let mut req = self
                .inner
                .agent
                .post(&url)
                .config()
                .timeout_global(Some(Duration::from_secs(timeout_secs)))
                .build();
            if let Some((ts_str, sig)) = &auth_headers {
                req = req
                    .header(HEADER_TIMESTAMP, ts_str)
                    .header(HEADER_SIGNATURE, sig);
            }
            if body.is_some() {
                req = req.header("Content-Type", "application/json");
            }
            req.send(body_bytes)?
        } else {
            let base = if method == "DELETE" {
                self.inner.agent.delete(&url)
            } else {
                self.inner.agent.get(&url)
            };
            let mut req = base
                .config()
                .timeout_global(Some(Duration::from_secs(timeout_secs)))
                .build();
            if let Some((ts_str, sig)) = &auth_headers {
                req = req
                    .header(HEADER_TIMESTAMP, ts_str)
                    .header(HEADER_SIGNATURE, sig);
            }
            req.call()?
        };

        let status = resp.status().as_u16();
        let resp_body = resp
            .into_body()
            .into_with_config()
            .limit(MAX_RESPONSE_BODY_BYTES)
            .read_to_vec()?;
        Ok((status, resp_body))
    }

    fn send_with_401_retry(
        &self,
        endpoint: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> std::result::Result<(u16, Vec<u8>), ureq::Error> {
        match self.send_once(endpoint, method, path, body, timeout_secs) {
            Ok((401, resp_body)) if self.inner.token.is_some() => {
                if self.sync_clock_from_health(endpoint).is_ok() {
                    self.send_once(endpoint, method, path, body, timeout_secs)
                } else {
                    Ok((401, resp_body))
                }
            }
            other => other,
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<(u16, Vec<u8>)> {
        let cur_idx = self
            .inner
            .active_idx
            .load(Ordering::Relaxed)
            .min(self.inner.endpoints.len().saturating_sub(1));
        let endpoint = &self.inner.endpoints[cur_idx];

        let primary_err: anyhow::Error = if self.inner.token.is_some()
            && !self.inner.clock_synced.load(Ordering::Relaxed)
            && self.inner.endpoints.len() > 1
        {
            match self.sync_clock_from_health(endpoint) {
                Ok(()) => {
                    match self.send_with_401_retry(endpoint, method, path, body, timeout_secs) {
                        Ok(ok) => return Ok(ok),
                        Err(first_err) => {
                            if is_retryable_keepalive_err(&first_err) {
                                if let Ok(ok) = self.send_with_401_retry(
                                    endpoint,
                                    method,
                                    path,
                                    body,
                                    timeout_secs,
                                ) {
                                    return Ok(ok);
                                }
                            }
                            anyhow::Error::new(first_err)
                        }
                    }
                }
                Err(health_err) => health_err,
            }
        } else {
            if self.inner.token.is_some() && !self.inner.clock_synced.load(Ordering::Relaxed) {
                // Best-effort initial clock sync on single endpoint; send_with_401_retry still proceeds if /health is absent.
                let _ = self.sync_clock_from_health(endpoint);
            }
            match self.send_with_401_retry(endpoint, method, path, body, timeout_secs) {
                Ok(ok) => return Ok(ok),
                Err(first_err) => {
                    if is_retryable_keepalive_err(&first_err) {
                        if let Ok(ok) =
                            self.send_with_401_retry(endpoint, method, path, body, timeout_secs)
                        {
                            return Ok(ok);
                        }
                    }
                    anyhow::Error::new(first_err)
                }
            }
        };

        let mut last_err = primary_err;
        for idx in (0..self.inner.endpoints.len()).filter(|&i| i != cur_idx) {
            let candidate = &self.inner.endpoints[idx];
            if self.sync_clock_from_health(candidate).is_ok() {
                match self.send_with_401_retry(candidate, method, path, body, timeout_secs) {
                    Ok(ok) => {
                        self.inner.active_idx.store(idx, Ordering::Relaxed);
                        return Ok(ok);
                    }
                    Err(cand_err) => {
                        if is_retryable_keepalive_err(&cand_err) {
                            if let Ok(ok) = self.send_with_401_retry(
                                candidate,
                                method,
                                path,
                                body,
                                timeout_secs,
                            ) {
                                self.inner.active_idx.store(idx, Ordering::Relaxed);
                                return Ok(ok);
                            }
                        }
                        last_err = anyhow::Error::new(cand_err);
                    }
                }
            }
        }

        Err(last_err).with_context(|| format!("{method} {endpoint}{path} failed"))
    }

    pub fn list_docs(&self) -> Result<Vec<DocSummary>> {
        let q = self.device_query();
        let (status, body) = self.request("GET", &format!("/docs{q}"), None, 15)?;
        if status != 200 {
            bail!("GET /docs returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn trigger_reader_run(&self) -> Result<()> {
        let (status, body) = self.request("POST", "/reader/run", Some(b"{}"), 15)?;
        if status != 200 && status != 202 {
            bail!(
                "POST /reader/run returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    pub fn get_manifest(&self, doc_id: &str) -> Result<DocManifest> {
        let cache_dir = &self.inner.cache_dir;
        let cache_file = cache_dir.join(format!("{}manifest.json", self.cache_prefix(doc_id)));
        if let Ok(raw) = std::fs::read(&cache_file) {
            if let Ok(manifest) = serde_json::from_slice::<DocManifest>(&raw) {
                return Ok(manifest);
            }
        }
        let q = self.device_query();
        let (status, body) =
            self.request("GET", &format!("/docs/{doc_id}/manifest{q}"), None, 15)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/manifest returned HTTP {status}");
        }
        let manifest: DocManifest = serde_json::from_slice(&body)?;
        let _ = std::fs::create_dir_all(cache_dir);
        let _ = std::fs::write(&cache_file, &body);
        enforce_cache_budget(cache_dir, CACHE_MAX_BYTES, CACHE_TARGET_BYTES);
        Ok(manifest)
    }

    /// Ultra-fast page loader:
    /// 1. Checks local disk RLE cache -> ~2ms decode, zero network.
    /// 2. Fetches `/docs/:id/pages/:n/rle` (PackBits RLE -> ~2ms ARMv7 decode, 100x faster than PNG!).
    /// 3. Falls back to `/docs/:id/pages/:n` PNG if talking to an older daemon.
    pub fn get_page_gray(&self, doc_id: &str, page: usize) -> Result<Vec<u8>> {
        let expected = self.inner.profile.expected_pixels();
        let cache_dir = &self.inner.cache_dir;
        let cache_file = cache_dir.join(format!("{}{page:03}.rle", self.cache_prefix(doc_id)));

        if let Ok(cached_rle) = std::fs::read(&cache_file) {
            if !cached_rle.is_empty() {
                return Ok(kainote_protocol::rle::decode_rle(&cached_rle, expected));
            }
        }

        let q = self.device_query();
        if let Ok((200, rle_bytes)) = self.request(
            "GET",
            &format!("/docs/{doc_id}/pages/{page}/rle{q}"),
            None,
            12,
        ) {
            if !rle_bytes.is_empty() {
                let _ = std::fs::create_dir_all(cache_dir);
                let _ = std::fs::write(&cache_file, &rle_bytes);
                enforce_cache_budget(cache_dir, CACHE_MAX_BYTES, CACHE_TARGET_BYTES);
                return Ok(kainote_protocol::rle::decode_rle(&rle_bytes, expected));
            }
        }

        let (status, body) =
            self.request("GET", &format!("/docs/{doc_id}/pages/{page}{q}"), None, 15)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/pages/{page} returned HTTP {status}");
        }
        decode_page_png_to_gray(&body, self.inner.profile)
    }

    pub fn get_review(&self, doc_id: &str) -> Result<Option<ReviewSubmission>> {
        let (status, body) = self.request("GET", &format!("/docs/{doc_id}/review"), None, 15)?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            bail!("GET /docs/{doc_id}/review returned HTTP {status}");
        }
        Ok(Some(serde_json::from_slice(&body)?))
    }

    pub fn get_replies(&self, doc_id: &str) -> Result<Vec<InlineReply>> {
        let (status, body) = self.request("GET", &format!("/docs/{doc_id}/replies"), None, 6)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/replies returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn ask_inline(&self, doc_id: &str, req: &AskInlineRequest) -> Result<AskInlineResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/ask?wait=1"),
            Some(&payload),
            55,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/ask returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Asks the reply bot about a page from the Kindle overlay (a book page the daemon has no
    /// copy of; the request carries the page image).
    pub fn ask_overlay(&self, req: &OverlayAskRequest) -> Result<OverlayAskResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request("POST", "/overlay/ask", Some(&payload), 120)?;
        if status != 200 {
            let msg = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
            bail!("HTTP {status}: {msg}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Sends a handwritten reply to an AI reply; returns the reply with the new thread turn.
    pub fn reply_in_thread(
        &self,
        doc_id: &str,
        reply_id: &str,
        req: &ThreadReplyRequest,
    ) -> Result<InlineReply> {
        let payload = serde_json::to_vec(req)?;
        let path = format!("/docs/{doc_id}/replies/{reply_id}/thread");
        let (status, body) = self.request("POST", &path, Some(&payload), 120)?;
        if status != 200 {
            bail!("HTTP {status}: {}", error_message(&body));
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Saves the highlighted words of an AI reply.
    pub fn set_reply_highlights(
        &self,
        doc_id: &str,
        reply_id: &str,
        highlights: &[ReplyHighlight],
    ) -> Result<InlineReply> {
        let payload = serde_json::to_vec(&ReplyHighlightsRequest {
            highlights: highlights.to_vec(),
        })?;
        let path = format!("/docs/{doc_id}/replies/{reply_id}/highlights");
        let (status, body) = self.request("POST", &path, Some(&payload), 15)?;
        if status != 200 {
            bail!("HTTP {status}: {}", error_message(&body));
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Remembers the page the reader is on, so the document reopens there.
    pub fn set_position(&self, doc_id: &str, page: usize) -> Result<()> {
        let payload = serde_json::to_vec(&ReadingPositionRequest { page })?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/position"),
            Some(&payload),
            8,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/position returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    /// Full-text search in one document. Handwriting is read by the daemon's AI first, which
    /// can take a while, hence the long timeout.
    pub fn search_doc(&self, doc_id: &str, req: &DocSearchRequest) -> Result<DocSearchResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/search"),
            Some(&payload),
            150,
        )?;
        if status != 200 {
            let msg = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            bail!("{msg}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn autosave_doc(&self, doc_id: &str, req: &AutosaveRequest) -> Result<()> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/autosave"),
            Some(&payload),
            5,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/autosave returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    pub fn submit_review(&self, doc_id: &str, sub: &ReviewSubmission) -> Result<ReviewExport> {
        let payload = serde_json::to_vec(sub)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/review"),
            Some(&payload),
            25,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/review returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn create_sketchpad(&self, title: &str) -> Result<PushDocResponse> {
        let req = PushDocRequest {
            title: title.to_string(),
            category: DocCategory::Sketch,
            source: None,
            kind: DocKind::Sketch,
            content: String::new(),
            source_path: None,
            source_url: None,
            author: None,
        };
        let payload = serde_json::to_vec(&req)?;
        let (status, body) = self.request("POST", "/docs", Some(&payload), 10)?;
        if status != 201 && status != 200 {
            bail!(
                "POST /docs returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    #[allow(dead_code)]
    pub fn save_sketch_strokes(&self, doc_id: &str, strokes: &[Stroke]) -> Result<()> {
        let payload = serde_json::to_vec(strokes)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/sketch-strokes"),
            Some(&payload),
            12,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/sketch-strokes returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn archive_doc(&self, doc_id: &str, archived: bool) -> Result<DocSummary> {
        let payload = serde_json::to_vec(&ArchiveDocRequest { archived })?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/archive"),
            Some(&payload),
            10,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/archive returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let manifest_cache = self
            .inner
            .cache_dir
            .join(format!("{}manifest.json", self.cache_prefix(doc_id)));
        let _ = std::fs::remove_file(manifest_cache);
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn delete_doc(&self, doc_id: &str) -> Result<()> {
        let (status, _) = self.request("DELETE", &format!("/docs/{doc_id}"), None, 8)?;
        if status != 200 && status != 404 {
            bail!("DELETE /docs/{doc_id} returned HTTP {status}");
        }
        remove_cached_doc_files(&self.inner.cache_dir, doc_id);
        Ok(())
    }

    pub fn ask_sketchpad(&self, doc_id: &str, req: &SketchAskRequest) -> Result<SketchAskResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/sketch-ask?wait=1"),
            Some(&payload),
            45,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/sketch-ask returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn get_sketch_task(&self, task_id: &str) -> Result<SketchTaskStatus> {
        let (status, body) = self.request("GET", &format!("/sketch-tasks/{task_id}"), None, 8)?;
        if status != 200 {
            bail!("GET /sketch-tasks/{task_id} returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn list_apps(&self) -> Result<Vec<AppSummary>> {
        let (status, body) = self.request("GET", "/apps", None, 10)?;
        if status != 200 {
            bail!("GET /apps returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn open_app(&self, id: &str) -> Result<AppSessionResponse> {
        let q = self.device_query();
        let (status, body) =
            self.request("POST", &format!("/apps/{id}/open{q}"), Some(b"{}"), 15)?;
        if status != 200 {
            bail!(
                "POST /apps/{id}/open returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn send_app_ink(&self, id: &str, strokes: &[Stroke]) -> Result<AppInkResponse> {
        let device = (self.inner.profile.id != DeviceId::Rm1).then_some(self.inner.profile.id);
        let payload = serde_json::to_vec(&AppInkRequest {
            strokes: strokes.to_vec(),
            device,
        })?;
        let (status, body) =
            self.request("POST", &format!("/apps/{id}/ink"), Some(&payload), 15)?;
        if status != 200 {
            bail!(
                "POST /apps/{id}/ink returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn reset_app(&self, id: &str) -> Result<AppSessionResponse> {
        let q = self.device_query();
        let (status, body) =
            self.request("POST", &format!("/apps/{id}/reset{q}"), Some(b"{}"), 15)?;
        if status != 200 {
            bail!(
                "POST /apps/{id}/reset returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

fn local_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_retryable_keepalive_err(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Protocol(_) => true,
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
        ),
        _ => false,
    }
}

fn authority_has_port(authority: &str) -> bool {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.contains("]:")
    } else {
        authority.contains(':')
    }
}

fn normalize_single_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        if rest.is_empty() {
            return None;
        }
        return Some(format!("https://{rest}"));
    }
    let without_http = trimmed.strip_prefix("http://").unwrap_or(trimmed);
    if without_http.is_empty() {
        return None;
    }
    let (authority, path_rest) = match without_http.find('/') {
        Some(idx) => (&without_http[..idx], &without_http[idx..]),
        None => (without_http, ""),
    };
    if authority.is_empty() {
        return None;
    }
    if authority_has_port(authority) {
        Some(format!("http://{authority}{path_rest}"))
    } else {
        Some(format!("http://{authority}:8787{path_rest}"))
    }
}

fn normalize_endpoints(servers_csv: &str) -> Vec<String> {
    let mut endpoints = Vec::new();
    for part in servers_csv.split(',') {
        if let Some(norm) = normalize_single_endpoint(part) {
            if !endpoints.contains(&norm) {
                endpoints.push(norm);
            }
        }
    }
    if endpoints.is_empty() {
        endpoints.push("http://127.0.0.1:8787".to_string());
    }
    endpoints
}

fn remove_cached_doc_files(cache_dir: &Path, doc_id: &str) {
    let prefix = format!("{doc_id}_");
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with(&prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn enforce_cache_budget(cache_dir: &Path, max_bytes: u64, target_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total_bytes: u64 = 0;

    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        files.push((entry.path(), len, modified));
    }

    if total_bytes <= max_bytes {
        return;
    }

    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    for (path, len, _) in files {
        if total_bytes <= target_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

fn decode_page_png_to_gray(bytes: &[u8], profile: DeviceProfile) -> Result<Vec<u8>> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().context("page png decode failed")?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let raw = &buf[..info.buffer_size()];
    let mut gray = match info.color_type {
        png::ColorType::Grayscale => raw.to_vec(),
        png::ColorType::Rgb => raw
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| ((c[0] as u16 + c[1] as u16 + c[2] as u16) / 3) as u8)
            .collect(),
        png::ColorType::Rgba => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| ((c[0] as u16 + c[1] as u16 + c[2] as u16) / 3) as u8)
            .collect(),
        _ => vec![255u8; profile.expected_pixels()],
    };
    let expected = profile.expected_pixels();
    if gray.len() != expected {
        gray.resize(expected, 255);
    }
    Ok(gray)
}

/// The `error` field of a daemon JSON error body, or the body itself.
fn error_message(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::auth::verify_hmac_request;
    use kainote_protocol::DocStatus;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn normalizes_multi_endpoint_urls_and_deduplicates() {
        let parsed =
            normalize_endpoints("10.11.99.2, http://laptop.lan:8787, https://cloud.example.com");
        assert_eq!(
            parsed,
            vec![
                "http://10.11.99.2:8787",
                "http://laptop.lan:8787",
                "https://cloud.example.com",
            ]
        );

        let extras = normalize_endpoints(
            "http://laptop.lan/, https://host:8443/, 10.11.99.2, http://10.11.99.2:8787/",
        );
        assert_eq!(
            extras,
            vec![
                "http://laptop.lan:8787",
                "https://host:8443",
                "http://10.11.99.2:8787",
            ]
        );

        assert_eq!(normalize_endpoints(" , "), vec!["http://127.0.0.1:8787"]);
    }

    #[test]
    fn enforce_cache_budget_evicts_oldest_files_until_under_target() {
        let temp_dir =
            std::env::temp_dir().join(format!("kainote_lru_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let files = ["oldest.rle", "second.rle", "third.rle", "newest.rle"];
        for name in files {
            let p = temp_dir.join(name);
            std::fs::write(&p, vec![42u8; 1000]).unwrap();
            std::thread::sleep(Duration::from_millis(25));
        }

        // Total is 4000 bytes > max_bytes (3500); target is 2000 -> oldest 2 files evicted.
        enforce_cache_budget(&temp_dir, 3500, 2000);

        assert!(!temp_dir.join("oldest.rle").exists());
        assert!(!temp_dir.join("second.rle").exists());
        assert!(temp_dir.join("third.rle").exists());
        assert!(temp_dir.join("newest.rle").exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn failover_hmac_signing_and_401_clock_skew_resync_work() {
        // Reserve and immediately release an ephemeral port to act as an unreachable primary endpoint.
        let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live_listener.local_addr().unwrap();

        let secret = "super_secret_rm1_hmac_key_0123456789";
        let simulated_skew = Arc::new(AtomicI64::new(1800)); // +30 minutes ahead of local clock
        let unauthorized_count = Arc::new(AtomicUsize::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let skew_srv = Arc::clone(&simulated_skew);
        let unauth_srv = Arc::clone(&unauthorized_count);
        let stop_srv = Arc::clone(&stop_flag);

        let server_handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = live_listener.accept() else {
                    break;
                };
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                let skew_conn = Arc::clone(&skew_srv);
                let unauth_conn = Arc::clone(&unauth_srv);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());

                    loop {
                        let mut req_line = String::new();
                        match reader.read_line(&mut req_line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let req_line = req_line.trim_end();
                        if req_line.is_empty() {
                            continue;
                        }
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_string();
                        let path = parts.next().unwrap_or("").to_string();

                        let mut content_len: usize = 0;
                        let mut ts_hdr = String::new();
                        let mut sig_hdr = String::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = line.trim_end();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                let key = k.trim();
                                let val = v.trim();
                                if key.eq_ignore_ascii_case("content-length") {
                                    content_len = val.parse().unwrap_or(0);
                                } else if key.eq_ignore_ascii_case(HEADER_TIMESTAMP) {
                                    ts_hdr = val.to_string();
                                } else if key.eq_ignore_ascii_case(HEADER_SIGNATURE) {
                                    sig_hdr = val.to_string();
                                }
                            }
                        }

                        let mut body = vec![0u8; content_len];
                        if content_len > 0 && reader.read_exact(&mut body).is_err() {
                            break;
                        }

                        let server_now = local_unix_secs() + skew_conn.load(Ordering::Relaxed);

                        let (status_line, resp_json) = if method == "GET" && path == "/health" {
                            (
                                "200 OK",
                                serde_json::to_vec(&HealthResponse {
                                    status: "ok".into(),
                                    server_time: server_now,
                                    protocol_version: kainote_protocol::PROTOCOL_VERSION,
                                })
                                .unwrap(),
                            )
                        } else if verify_hmac_request(
                            secret, server_now, &ts_hdr, &sig_hdr, &method, &path, &body,
                        )
                        .is_err()
                        {
                            unauth_conn.fetch_add(1, Ordering::Relaxed);
                            ("401 Unauthorized", br#"{"error":"unauthorized"}"#.to_vec())
                        } else if method == "POST" && path == "/docs/doc_42/archive" {
                            let req_obj: ArchiveDocRequest = serde_json::from_slice(&body).unwrap();
                            let summary = DocSummary {
                                id: "doc_42".into(),
                                title: "Design Doc".into(),
                                category: DocCategory::Plan,
                                source: None,
                                kind: DocKind::Markdown,
                                status: if req_obj.archived {
                                    DocStatus::Archived
                                } else {
                                    DocStatus::Unread
                                },
                                page_count: 2,
                                created_at: "2026-12-01T00:00:00Z".into(),
                                updated_at: "2026-12-01T00:00:00Z".into(),
                                source_path: None,
                                source_url: None,
                                author: None,
                                annotation_count: 0,
                                reply_count: 0,
                                archived: req_obj.archived,
                                last_page: None,
                            };
                            ("200 OK", serde_json::to_vec(&summary).unwrap())
                        } else if method == "GET" && path == "/docs" {
                            ("200 OK", b"[]".to_vec())
                        } else if method == "POST" && path == "/reader/run" {
                            ("202 Accepted", br#"{"started":true}"#.to_vec())
                        } else {
                            ("404 Not Found", b"{}".to_vec())
                        };

                        let header = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            resp_json.len()
                        );
                        if stream.write_all(header.as_bytes()).is_err()
                            || stream.write_all(&resp_json).is_err()
                            || stream.flush().is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let csv = format!("{dead_addr}, http://{live_addr}");
        let client = DaemonClient::new(&csv, Some(secret.to_string()));

        // 1. Fails over from dead primary -> live secondary, syncs +1800s clock via /health, and signs POST.
        let archived_summary = client.archive_doc("doc_42", true).unwrap();
        assert!(archived_summary.archived);
        assert_eq!(archived_summary.status, DocStatus::Archived);
        assert_eq!(client.display_url(), format!("http://{live_addr}"));
        assert_eq!(unauthorized_count.load(Ordering::Relaxed), 0);

        // 2. Simulate rM1 RTC drift during suspend-to-RAM (+5400s total skew -> outside ±300s window):
        //    First attempt returns 401 -> client automatically resyncs /health -> retries GET /docs -> 200 OK.
        simulated_skew.store(5400, Ordering::Relaxed);
        let docs = client.list_docs().unwrap();
        assert!(docs.is_empty());
        assert_eq!(unauthorized_count.load(Ordering::Relaxed), 1);

        // 3. POST /reader/run accepts 202 Accepted when reader starts in background.
        client.trigger_reader_run().unwrap();

        stop_flag.store(true, Ordering::Relaxed);
        // Dummy connect unblocks accept() so the test server thread exits promptly.
        let _ = std::net::TcpStream::connect(live_addr);
        // Joining test helper thread at teardown; test assertions already ran.
        let _ = server_handle.join();
    }

    #[test]
    fn failover_resends_post_body_across_multiple_candidates_and_stale_keepalive() {
        use kainote_protocol::{StrokePoint, ToolKind};

        // ep0: completely unreachable port.
        let ep0_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ep0_addr = ep0_listener.local_addr().unwrap();
        drop(ep0_listener);

        // ep1: answers GET /health 200 OK, but closes socket immediately on POST.
        let ep1_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ep1_addr = ep1_listener.local_addr().unwrap();
        let ep1_health_hits = Arc::new(AtomicUsize::new(0));
        let ep1_post_hits = Arc::new(AtomicUsize::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let ep1_h = Arc::clone(&ep1_health_hits);
        let ep1_p = Arc::clone(&ep1_post_hits);
        let stop_ep1 = Arc::clone(&stop_flag);
        let ep1_handle = std::thread::spawn(move || {
            while !stop_ep1.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = ep1_listener.accept() else {
                    break;
                };
                if stop_ep1.load(Ordering::Relaxed) {
                    break;
                }
                let ep1_h_conn = Arc::clone(&ep1_h);
                let ep1_p_conn = Arc::clone(&ep1_p);
                std::thread::spawn(move || {
                    // Best-effort read timeout so test worker never hangs on half-open sockets.
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed_req = req_line.trim_end();
                        if trimmed_req.is_empty() {
                            continue;
                        }
                        let mut parts = trimmed_req.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line.trim_end().is_empty()
                            {
                                break;
                            }
                        }
                        if method == "GET" && path == "/health" {
                            ep1_h_conn.fetch_add(1, Ordering::Relaxed);
                            let body = serde_json::to_vec(&HealthResponse {
                                status: "ok".into(),
                                server_time: local_unix_secs() + 600,
                                protocol_version: kainote_protocol::PROTOCOL_VERSION,
                            })
                            .unwrap();
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            if stream.write_all(hdr.as_bytes()).is_err()
                                || stream.write_all(&body).is_err()
                            {
                                break;
                            }
                        } else {
                            ep1_p_conn.fetch_add(1, Ordering::Relaxed);
                            // Simulate broken proxy/tunnel dropping POST connection immediately.
                            break;
                        }
                    }
                });
            }
        });

        // ep2: answers GET /health 200 OK and validates resent POST JSON body + HMAC signature.
        let ep2_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ep2_addr = ep2_listener.local_addr().unwrap();
        let secret = "failover_resend_hmac_secret_key_987654";
        let drop_next_ep2_post = Arc::new(AtomicBool::new(false));
        let ep2_accepted_posts = Arc::new(std::sync::Mutex::new(Vec::<AutosaveRequest>::new()));

        let stop_ep2 = Arc::clone(&stop_flag);
        let drop_ep2 = Arc::clone(&drop_next_ep2_post);
        let posts_ep2 = Arc::clone(&ep2_accepted_posts);
        let ep2_handle = std::thread::spawn(move || {
            while !stop_ep2.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = ep2_listener.accept() else {
                    break;
                };
                if stop_ep2.load(Ordering::Relaxed) {
                    break;
                }
                let drop_conn = Arc::clone(&drop_ep2);
                let posts_conn = Arc::clone(&posts_ep2);
                std::thread::spawn(move || {
                    // Best-effort read timeout so test worker never hangs on idle Keep-Alive sockets.
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed_req = req_line.trim_end();
                        if trimmed_req.is_empty() {
                            continue;
                        }
                        let mut parts = trimmed_req.split_whitespace();
                        let method = parts.next().unwrap_or("").to_string();
                        let path = parts.next().unwrap_or("").to_string();

                        let mut content_len: usize = 0;
                        let mut ts_hdr = String::new();
                        let mut sig_hdr = String::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = line.trim_end();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                let key = k.trim();
                                let val = v.trim();
                                if key.eq_ignore_ascii_case("content-length") {
                                    content_len = val.parse().unwrap_or(0);
                                } else if key.eq_ignore_ascii_case(HEADER_TIMESTAMP) {
                                    ts_hdr = val.to_string();
                                } else if key.eq_ignore_ascii_case(HEADER_SIGNATURE) {
                                    sig_hdr = val.to_string();
                                }
                            }
                        }

                        let mut body = vec![0u8; content_len];
                        if content_len > 0 && reader.read_exact(&mut body).is_err() {
                            break;
                        }

                        let server_now = local_unix_secs() + 900;
                        if method == "GET" && path == "/health" {
                            let resp = serde_json::to_vec(&HealthResponse {
                                status: "ok".into(),
                                server_time: server_now,
                                protocol_version: kainote_protocol::PROTOCOL_VERSION,
                            })
                            .unwrap();
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                                resp.len()
                            );
                            if stream.write_all(hdr.as_bytes()).is_err()
                                || stream.write_all(&resp).is_err()
                            {
                                break;
                            }
                            continue;
                        }

                        if method == "POST" && drop_conn.swap(false, Ordering::SeqCst) {
                            // Simulate peer closing an idle Keep-Alive socket right as POST arrives.
                            break;
                        }

                        let (status_line, resp_json) = if verify_hmac_request(
                            secret, server_now, &ts_hdr, &sig_hdr, &method, &path, &body,
                        )
                        .is_err()
                        {
                            ("401 Unauthorized", br#"{"error":"unauthorized"}"#.to_vec())
                        } else if method == "POST" && path == "/docs/doc_99/autosave" {
                            let parsed: AutosaveRequest = serde_json::from_slice(&body).unwrap();
                            posts_conn.lock().unwrap().push(parsed);
                            ("200 OK", br#"{"ok":true}"#.to_vec())
                        } else {
                            ("404 Not Found", b"{}".to_vec())
                        };

                        let hdr = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            resp_json.len()
                        );
                        if stream.write_all(hdr.as_bytes()).is_err()
                            || stream.write_all(&resp_json).is_err()
                            || stream.flush().is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let csv = format!("http://{ep0_addr}, http://{ep1_addr}, http://{ep2_addr}");
        let client = DaemonClient::new(&csv, Some(secret.to_string()));

        let req1 = AutosaveRequest {
            doc_id: "doc_99".into(),
            strokes: vec![Stroke {
                id: "s1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 3.8,
                points: vec![StrokePoint {
                    x: 120.0,
                    y: 240.0,
                    pressure: 0.75,
                }],
                timestamp_ms: 1001,
                author_is_ai: false,
            }],
            stamps: Vec::new(),
            updated_at_ms: 1001,
        };

        // 1. ep0 is dead, ep1 answers /health 200 but drops POST -> client continues to ep2,
        //    resyncs clock (+900s vs ep1's +600s), and resends the full signed POST body.
        client.autosave_doc("doc_99", &req1).unwrap();
        assert!(ep1_health_hits.load(Ordering::Relaxed) >= 1);
        assert!(ep1_post_hits.load(Ordering::Relaxed) >= 1);
        assert_eq!(client.display_url(), format!("http://{ep2_addr}"));

        // 2. Active endpoint is now ep2 (idx 2, while ep0 is dead and ep1 still drops POST).
        //    Simulate stale Keep-Alive EOF/Protocol error on ep2 -> client retries immediately on ep2.
        drop_next_ep2_post.store(true, Ordering::SeqCst);
        let mut req2 = req1.clone();
        req2.updated_at_ms = 2002;
        client.autosave_doc("doc_99", &req2).unwrap();

        let received = ep2_accepted_posts.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].doc_id, "doc_99");
        assert_eq!(received[0].strokes.len(), 1);
        assert_eq!(received[0].updated_at_ms, 1001);
        assert_eq!(received[1].updated_at_ms, 2002);
        drop(received);

        stop_flag.store(true, Ordering::Relaxed);
        // Dummy connects unblock accept() on both test listeners for clean thread shutdown.
        let _ = std::net::TcpStream::connect(ep1_addr);
        let _ = std::net::TcpStream::connect(ep2_addr);
        let _ = ep1_handle.join();
        let _ = ep2_handle.join();
    }
}

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_protocol::auth::{
    is_safe_id, verify_bearer_token, verify_hmac_request, HEADER_AUTHORIZATION, HEADER_SIGNATURE,
    HEADER_TIMESTAMP,
};
use kainote_protocol::{
    AgentReplyRequest, ArchiveDocRequest, AskInlineRequest, AutosaveRequest, HealthResponse,
    PushDocRequest, ReviewSubmission, SketchAskRequest, Stroke,
};

use crate::config::AppConfig;
use crate::feeds::{refresh_all_feeds, spawn_feed_scheduler, spawn_inbox_watcher};
use crate::store::Store;

pub const MAX_ACTIVE_CONNECTIONS: usize = 64;
pub const MAX_HEAVY_OPS: usize = 4;
pub const HEAVY_OP_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) struct ConnectionGuard {
    counter: Arc<AtomicUsize>,
}

impl ConnectionGuard {
    pub fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match counter.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct HeavySemaphore {
    max: usize,
    active: Mutex<usize>,
    cvar: Condvar,
}

pub(crate) struct HeavyPermit<'a> {
    sem: &'a HeavySemaphore,
}

impl HeavySemaphore {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            active: Mutex::new(0),
            cvar: Condvar::new(),
        }
    }

    pub fn try_acquire(&self, timeout: Duration) -> Option<HeavyPermit<'_>> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *guard >= self.max {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next_guard, wait_res) = self
                .cvar
                .wait_timeout(guard, wait_for)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if wait_res.timed_out() && *guard >= self.max {
                return None;
            }
        }
        *guard += 1;
        Some(HeavyPermit { sem: self })
    }
}

impl Drop for HeavyPermit<'_> {
    fn drop(&mut self) {
        let mut guard = self.sem.active.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        self.sem.cvar.notify_one();
    }
}

pub(crate) struct ServerState {
    pub store: Arc<Store>,
    pub config: AppConfig,
    pub active_connections: Arc<AtomicUsize>,
    pub heavy_sem: Arc<HeavySemaphore>,
    pub heavy_wait_timeout: Duration,
}

impl ServerState {
    pub fn new(store: Arc<Store>, config: AppConfig) -> Self {
        Self {
            store,
            config,
            active_connections: Arc::new(AtomicUsize::new(0)),
            heavy_sem: Arc::new(HeavySemaphore::new(MAX_HEAVY_OPS)),
            heavy_wait_timeout: HEAVY_OP_WAIT_TIMEOUT,
        }
    }
}

/// Lightweight, dependency-free multi-threaded HTTP/1.1 server for the companion daemon.
pub fn run_server(
    bind: &str,
    store: Store,
    mut cfg: AppConfig,
    token_override: Option<String>,
) -> Result<()> {
    if let Some(tok) = token_override.filter(|s| !s.trim().is_empty()) {
        cfg.auth_token = Some(tok);
    }
    let has_secret = cfg
        .auth_token
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_secret {
        bail!("daemon refuses to start without a non-empty auth_token");
    }

    let listener = TcpListener::bind(bind)
        .with_context(|| format!("failed to bind kainote-daemon on {bind}"))?;
    let store = Arc::new(store);
    let state = Arc::new(ServerState::new(Arc::clone(&store), cfg.clone()));

    println!("kainote-daemon listening on http://{bind}");
    println!("data directory: {}", store.root().display());
    println!(
        "config file:    {}",
        store.root().join("config.toml").display()
    );
    println!("auth:           ENABLED (HMAC-SHA256 + Bearer)");

    // Pre-warm an authenticated single-turn `stream-json` Claude worker + start background watchers.
    crate::ai::prewarm_cli_pool(&cfg);
    spawn_inbox_watcher(Arc::clone(&store), cfg.clone());
    spawn_feed_scheduler(Arc::clone(&store), cfg);

    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                let Some(conn_guard) =
                    ConnectionGuard::try_acquire(&state.active_connections, MAX_ACTIVE_CONNECTIONS)
                else {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let _ = write_json(
                        &mut stream,
                        503,
                        &serde_json::json!({ "error": "service unavailable" }),
                    );
                    continue;
                };
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    let _guard = conn_guard;
                    if let Err(err) = handle_connection(stream, &state) {
                        eprintln!("[http] error: {err:#}");
                    }
                });
            }
            Err(err) => eprintln!("[http] accept error: {err}"),
        }
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    raw_target_path_and_query: String,
    path: String,
    wait_cli: bool,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn normalize_raw_target(raw_request_target: &str) -> String {
    if let Some(rest) = raw_request_target
        .strip_prefix("http://")
        .or_else(|| raw_request_target.strip_prefix("https://"))
    {
        if let Some(slash_idx) = rest.find('/') {
            return rest[slash_idx..].to_string();
        }
        return "/".to_string();
    }
    if raw_request_target.is_empty() {
        "/".to_string()
    } else {
        raw_request_target.to_string()
    }
}

fn read_request<R: BufRead>(reader: &mut R) -> Result<Option<HttpRequest>> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_string();
    let raw_target_path_and_query = normalize_raw_target(parts[1]);
    let (raw_path, query) = raw_target_path_and_query
        .split_once('?')
        .unwrap_or((raw_target_path_and_query.as_str(), ""));
    let path = if raw_path.is_empty() { "/" } else { raw_path }.to_string();
    let wait_cli = query.split('&').any(|kv| kv == "wait=1");

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_len.min(32 * 1024 * 1024)];
    if !body.is_empty() {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        raw_target_path_and_query,
        path,
        wait_cli,
        headers,
        body,
    }))
}

fn write_response<W: Write>(
    stream: &mut W,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

pub(crate) fn write_json<W: Write, T: serde::Serialize>(
    stream: &mut W,
    status: u16,
    val: &T,
) -> Result<()> {
    let body = serde_json::to_vec(val)?;
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write_response(stream, status, reason, "application/json", &body)
}

fn is_request_authorized(req: &HttpRequest, secret_opt: Option<&str>) -> bool {
    let Some(secret) = secret_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };

    let ts_key = HEADER_TIMESTAMP.to_ascii_lowercase();
    let sig_key = HEADER_SIGNATURE.to_ascii_lowercase();
    let auth_key = HEADER_AUTHORIZATION.to_ascii_lowercase();

    let ts_hdr = req.headers.get(&ts_key);
    let sig_hdr = req.headers.get(&sig_key);

    if ts_hdr.is_some() || sig_hdr.is_some() {
        let (Some(ts), Some(sig)) = (ts_hdr, sig_hdr) else {
            return false;
        };
        return verify_hmac_request(
            secret,
            Utc::now().timestamp(),
            ts,
            sig,
            &req.method,
            &req.raw_target_path_and_query,
            &req.body,
        )
        .is_ok();
    }

    if let Some(auth_hdr) = req.headers.get(&auth_key) {
        return verify_bearer_token(secret, auth_hdr);
    }

    false
}

fn validate_route_ids(segments: &[&str]) -> bool {
    if segments.contains(&"..") {
        return false;
    }
    match segments {
        ["docs", id, ..] => is_safe_id(id),
        ["questions", "pending"] => true,
        ["questions", qid, ..] => is_safe_id(qid),
        ["sketch-tasks", tid, ..] => is_safe_id(tid),
        _ => true,
    }
}

pub(crate) fn handle_connection(mut stream: TcpStream, state: &ServerState) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    handle_stream(&mut reader, &mut stream, state)
}

pub(crate) fn handle_stream<R: BufRead, W: Write>(
    reader: &mut R,
    mut stream: &mut W,
    state: &ServerState,
) -> Result<()> {
    let Some(req) = read_request(reader)? else {
        return Ok(());
    };

    // Unauthenticated liveness & server clock sync endpoint
    if req.method == "GET" && req.path == "/health" {
        return write_json(
            &mut stream,
            200,
            &HealthResponse {
                status: "ok".into(),
                server_time: Utc::now().timestamp(),
            },
        );
    }

    // 100% authentication enforcement on ALL other routes (including 127.0.0.1)
    if !is_request_authorized(&req, state.config.auth_token.as_deref()) {
        return write_json(
            &mut stream,
            401,
            &serde_json::json!({ "error": "unauthorized" }),
        );
    }

    let segments: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    if !validate_route_ids(&segments) {
        return write_json(
            &mut stream,
            400,
            &serde_json::json!({ "error": "invalid id" }),
        );
    }

    let store = &state.store;
    let cfg = &state.config;

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["docs"]) => {
            let docs = store.list_docs()?;
            write_json(&mut stream, 200, &docs)
        }
        ("POST", ["docs"]) => {
            let payload: PushDocRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid json: {e}") }),
                    );
                }
            };
            let resp = store.push_doc(payload)?;
            println!(
                "[push] {} [{}] ({} pages) -> id={}",
                resp.summary.title,
                resp.summary.category.badge(),
                resp.page_count,
                resp.id
            );
            write_json(&mut stream, 201, &resp)
        }
        ("POST", ["feeds", "refresh"]) => {
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg =
                AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match refresh_all_feeds(store, &fresh_cfg, false, false) {
                Ok(res) => {
                    for m in &res.messages {
                        println!("[feeds] {m}");
                    }
                    write_json(&mut stream, 200, &res)
                }
                Err(e) => write_json(
                    &mut stream,
                    500,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["docs", id, "manifest"]) => match store.load_manifest(id) {
            Ok(m) => write_json(&mut stream, 200, &m),
            Err(e) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("GET", ["docs", id, "pages", page_str, "rle"]) => {
            let Ok(page) = page_str.parse::<usize>() else {
                return write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": "invalid page number" }),
                );
            };
            match store.load_page_rle(id, page) {
                Ok(bytes) => {
                    write_response(&mut stream, 200, "OK", "application/octet-stream", &bytes)
                }
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["docs", id, "pages", page_str]) => {
            let Ok(page) = page_str.parse::<usize>() else {
                return write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": "invalid page number" }),
                );
            };
            match store.load_page_png(id, page) {
                Ok(bytes) => write_response(&mut stream, 200, "OK", "image/png", &bytes),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["docs", id, "replies"]) => match store.list_doc_replies(id) {
            Ok(replies) => write_json(&mut stream, 200, &replies),
            Err(e) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("GET", ["questions", "pending"]) => match store.list_pending_questions() {
            Ok(qs) => write_json(&mut stream, 200, &qs),
            Err(e) => write_json(
                &mut stream,
                500,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("GET", ["questions", qid, "crop.png"]) => match store.load_question_crop(qid) {
            Ok(bytes) => write_response(&mut stream, 200, "OK", "image/png", &bytes),
            Err(e) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", ["questions", qid, "reply"]) => {
            let reply_req: AgentReplyRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid reply json: {e}") }),
                    );
                }
            };
            match store.answer_question(qid, reply_req) {
                Ok(reply) => {
                    println!(
                        "[reply] qid={} [{}] -> {}",
                        qid, reply.provider, reply.reply_text
                    );
                    write_json(&mut stream, 200, &reply)
                }
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["docs", id, "ask"]) => {
            let ask_req: AskInlineRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid ask json: {e}") }),
                    );
                }
            };
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg =
                AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match store.ask_inline_opt(id, &fresh_cfg, ask_req, req.wait_cli) {
                Ok(resp) => {
                    if let Some(ref r) = resp.reply {
                        println!(
                            "[ask] id={} p{} [{}] -> {}",
                            id,
                            r.page + 1,
                            r.provider,
                            r.reply_text
                        );
                    } else if let Some(ref qid) = resp.pending_question_id {
                        println!("[ask] id={} queued pending question qid={}", id, qid);
                    }
                    write_json(&mut stream, 200, &resp)
                }
                Err(e) => write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["docs", id, "review"]) => match store.load_submission(id) {
            Ok(Some(sub)) => write_json(&mut stream, 200, &sub),
            Ok(None) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": "no saved annotations yet" }),
            ),
            Err(e) => write_json(
                &mut stream,
                500,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", ["docs", id, "autosave"]) => {
            let payload: AutosaveRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid autosave json: {e}") }),
                    );
                }
            };
            match store.autosave_doc(id, payload) {
                Ok(()) => write_json(&mut stream, 200, &serde_json::json!({ "saved": true })),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["docs", id, "archive"]) => {
            let body: ArchiveDocRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid archive json: {e}") }),
                    );
                }
            };
            match store.set_archived(id, body.archived) {
                Ok(summary) => {
                    if cfg.backups_enabled {
                        let _ = crate::backup::export_doc_to_vault(
                            store,
                            &cfg.resolved_vault_dir(),
                            id,
                        );
                    }
                    write_json(&mut stream, 200, &summary)
                }
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["docs", id, "review"]) => {
            let sub: ReviewSubmission = match serde_json::from_slice(&req.body) {
                Ok(s) => s,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid review json: {e}") }),
                    );
                }
            };
            match store.submit_review(id, sub) {
                Ok(export) => {
                    println!(
                        "[export] id={} items={} -> {}",
                        id,
                        export.items.len(),
                        export.review_markdown_path
                    );
                    if cfg.backups_enabled {
                        let _ = crate::backup::export_doc_to_vault(
                            store,
                            &cfg.resolved_vault_dir(),
                            id,
                        );
                    }
                    write_json(&mut stream, 200, &export)
                }
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["docs", id, "export"]) => match store.load_review_export(id) {
            Ok(Some(exp)) => write_json(&mut stream, 200, &exp),
            Ok(None) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": "no review exported yet" }),
            ),
            Err(e) => write_json(
                &mut stream,
                500,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("DELETE", ["docs", id]) => match store.delete_doc(id) {
            Ok(()) => write_json(&mut stream, 200, &serde_json::json!({ "deleted": id })),
            Err(e) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", ["docs", id, "sketch-strokes"]) => {
            let strokes: Vec<Stroke> = match serde_json::from_slice(&req.body) {
                Ok(s) => s,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid strokes json: {e}") }),
                    );
                }
            };
            match store.save_sketch_strokes(id, strokes) {
                Ok(()) => write_json(&mut stream, 200, &serde_json::json!({ "saved": true })),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["docs", id, "sketch-ask"]) => {
            let ask_req: SketchAskRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid sketch-ask json: {e}") }),
                    );
                }
            };
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg =
                AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match store.ask_sketchpad(id, &fresh_cfg, ask_req, req.wait_cli) {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(e) => write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", ["sketch-tasks", tid]) => match store.load_sketch_task(tid) {
            Ok(status) => write_json(&mut stream, 200, &status),
            Err(e) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        _ => write_json(
            &mut stream,
            404,
            &serde_json::json!({ "error": format!("not found: {} {}", req.method, req.path) }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use kainote_protocol::auth::sign_request;
    use kainote_protocol::{DocCategory, DocKind, DocSummary, StrokePoint, ToolKind};
    use uuid::Uuid;

    fn send_raw_http(
        state: &ServerState,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, String) {
        let mut req_bytes = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n").into_bytes();
        for (k, v) in headers {
            req_bytes.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !body.is_empty() {
            req_bytes.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        }
        req_bytes.extend_from_slice(b"\r\n");
        req_bytes.extend_from_slice(body);

        let mut resp_bytes = Vec::new();
        if let Some(_guard) =
            ConnectionGuard::try_acquire(&state.active_connections, MAX_ACTIVE_CONNECTIONS)
        {
            let mut reader = BufReader::new(Cursor::new(req_bytes));
            handle_stream(&mut reader, &mut resp_bytes, state).unwrap();
        } else {
            write_json(
                &mut resp_bytes,
                503,
                &serde_json::json!({ "error": "service unavailable" }),
            )
            .unwrap();
        }

        let resp = String::from_utf8_lossy(&resp_bytes);
        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status_line = head.lines().next().unwrap_or("");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp_body.to_string())
    }

    #[test]
    fn enforces_auth_hmac_query_signing_safe_ids_archive_and_limits() {
        let tmp = std::env::temp_dir().join(format!("kainote_srv_test_{}", Uuid::new_v4()));
        let data_dir = tmp.join("data");
        let vault_dir = tmp.join("vault");
        let store = Arc::new(Store::open(data_dir.clone()).unwrap());

        let mut cfg = AppConfig::load_or_create(&data_dir).unwrap();
        cfg.reply.provider = "mock".into();
        cfg.backups_enabled = true;
        cfg.backup_vault_dir = vault_dir.display().to_string();
        cfg.save(&data_dir).unwrap();
        let secret = cfg.auth_token.clone().unwrap();

        let doc = store
            .push_doc(PushDocRequest {
                title: "Server Auth & Archive Test".into(),
                category: DocCategory::Plan,
                kind: DocKind::Markdown,
                content: "# Security Plan\n\nVerify HMAC, Bearer, Safe IDs, and Vault export.\n"
                    .into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let mut state = ServerState::new(Arc::clone(&store), cfg);
        state.heavy_wait_timeout = Duration::from_millis(60);

        // 1. Unauthenticated GET /health -> 200 with server_time
        let (code, body) = send_raw_http(&state, "GET", "/health", &[], b"");
        assert_eq!(code, 200);
        let health: HealthResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(health.status, "ok");
        assert!(health.server_time > 1_700_000_000);

        // 2. Unauthenticated GET /docs -> 401
        let (code, _) = send_raw_http(&state, "GET", "/docs", &[], b"");
        assert_eq!(code, 401);

        // 3. Invalid Bearer token -> 401; valid Bearer token -> 200
        let (code, _) = send_raw_http(
            &state,
            "GET",
            "/docs",
            &[("Authorization", "Bearer wrong_secret")],
            b"",
        );
        assert_eq!(code, 401);

        let bearer = format!("Bearer {secret}");
        let (code, body) =
            send_raw_http(&state, "GET", "/docs", &[("Authorization", &bearer)], b"");
        assert_eq!(code, 200);
        let docs: Vec<DocSummary> = serde_json::from_str(&body).unwrap();
        assert_eq!(docs.len(), 1);

        // 4. HMAC-signed GET /docs (case-insensitive headers) -> 200
        let now = Utc::now().timestamp();
        let ts_str = now.to_string();
        let sig_docs = sign_request(&secret, now, "GET", "/docs", b"");
        let (code, _) = send_raw_http(
            &state,
            "GET",
            "/docs",
            &[
                ("x-kainote-timestamp", &ts_str),
                ("x-kainote-signature", &sig_docs),
            ],
            b"",
        );
        assert_eq!(code, 200);

        // 5. HMAC-signed POST with query string `/docs/:id/ask?wait=1`
        let ask_target = format!("/docs/{}/ask?wait=1", doc.id);
        let ask_body = serde_json::to_vec(&AskInlineRequest {
            doc_id: doc.id.clone(),
            page: 0,
            new_strokes: vec![Stroke {
                id: "s_q1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 3.0,
                points: vec![
                    StrokePoint {
                        x: 1000.0,
                        y: 220.0,
                        pressure: 0.8,
                    },
                    StrokePoint {
                        x: 1120.0,
                        y: 240.0,
                        pressure: 0.8,
                    },
                ],
                timestamp_ms: 1,
                author_is_ai: false,
            }],
            all_page_strokes: Vec::new(),
            existing_replies: Vec::new(),
        })
        .unwrap();

        // Signing WITHOUT `?wait=1` when request line has `?wait=1` MUST fail with 401!
        let bad_sig = sign_request(
            &secret,
            now,
            "POST",
            &format!("/docs/{}/ask", doc.id),
            &ask_body,
        );
        let (code, _) = send_raw_http(
            &state,
            "POST",
            &ask_target,
            &[
                (HEADER_TIMESTAMP, &ts_str),
                (HEADER_SIGNATURE, &bad_sig),
            ],
            &ask_body,
        );
        assert_eq!(code, 401);

        // Signing exact `/docs/:id/ask?wait=1` succeeds -> 200!
        let good_sig = sign_request(&secret, now, "POST", &ask_target, &ask_body);
        let (code, _) = send_raw_http(
            &state,
            "POST",
            &ask_target,
            &[
                (HEADER_TIMESTAMP, &ts_str),
                (HEADER_SIGNATURE, &good_sig),
            ],
            &ask_body,
        );
        assert_eq!(code, 200);

        // 6. Unsafe route IDs -> 400 Bad Request
        for unsafe_path in [
            "/docs/bad$id/manifest",
            "/docs/../manifest",
            "/questions/bad$qid/crop.png",
            "/sketch-tasks/bad$tid",
        ] {
            let (code, body) = send_raw_http(
                &state,
                "GET",
                unsafe_path,
                &[("Authorization", &bearer)],
                b"",
            );
            assert_eq!(code, 400, "expected 400 for {unsafe_path}, got {code}: {body}");
        }

        // 7. POST /docs/:id/archive -> 200 + exports doc to Vault
        let arch_target = format!("/docs/{}/archive", doc.id);
        let arch_body = br#"{"archived":true}"#;
        let arch_sig = sign_request(&secret, now, "POST", &arch_target, arch_body);
        let (code, body) = send_raw_http(
            &state,
            "POST",
            &arch_target,
            &[
                (HEADER_TIMESTAMP, &ts_str),
                (HEADER_SIGNATURE, &arch_sig),
            ],
            arch_body,
        );
        assert_eq!(code, 200);
        let archived_summary: DocSummary = serde_json::from_str(&body).unwrap();
        assert!(archived_summary.archived);
        assert!(vault_dir.join("Documents").exists());
        let vault_entries: Vec<_> = std::fs::read_dir(vault_dir.join("Documents"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(vault_entries.len(), 1);
        assert!(vault_entries[0].path().join("README.md").exists());

        // 8. Bounded heavy-op semaphore -> 429 when all 4 permits are held
        let p1 = state.heavy_sem.try_acquire(Duration::from_millis(10)).unwrap();
        let p2 = state.heavy_sem.try_acquire(Duration::from_millis(10)).unwrap();
        let p3 = state.heavy_sem.try_acquire(Duration::from_millis(10)).unwrap();
        let p4 = state.heavy_sem.try_acquire(Duration::from_millis(10)).unwrap();
        let (code, _) = send_raw_http(
            &state,
            "POST",
            &ask_target,
            &[("Authorization", &bearer)],
            &ask_body,
        );
        assert_eq!(code, 429);
        drop((p1, p2, p3, p4));

        // 9. Bounded active connections -> 503 when >= 64
        state
            .active_connections
            .store(MAX_ACTIVE_CONNECTIONS, Ordering::Release);
        let (code, _) = send_raw_http(&state, "GET", "/health", &[], b"");
        assert_eq!(code, 503);
        state.active_connections.store(0, Ordering::Release);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

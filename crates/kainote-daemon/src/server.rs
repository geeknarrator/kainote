use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_protocol::auth::{
    is_safe_id, verify_bearer_token, verify_hmac_request, HEADER_AUTHORIZATION, HEADER_SIGNATURE,
    HEADER_TIMESTAMP, MAX_TIMESTAMP_SKEW_SECS,
};
use kainote_protocol::{
    AgentReplyRequest, AppInkRequest, ArchiveDocRequest, AskInlineRequest, AutosaveRequest,
    DocSearchRequest, HealthResponse, OverlayAskRequest, PushDocRequest, ReadingPositionRequest,
    ReplyHighlightsRequest, ReviewSubmission, SketchAskRequest, Stroke, ThreadReplyRequest,
};

use crate::config::AppConfig;
use crate::extensions::ExtensionRunner;
use crate::reader::ReaderRunner;
use crate::store::Store;

pub const MAX_ACTIVE_CONNECTIONS: usize = 64;
pub const MAX_HEAVY_OPS: usize = 4;
pub const HEAVY_OP_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_HEADER_LINES: usize = 64;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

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
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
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
    pub reader: Arc<ReaderRunner>,
    pub extensions: ExtensionRunner,
}

impl ServerState {
    pub fn new(store: Arc<Store>, config: AppConfig) -> Self {
        let heavy_sem = Arc::new(HeavySemaphore::new(MAX_HEAVY_OPS));
        let reader = ReaderRunner::with_heavy_semaphore(
            Arc::clone(&store),
            store.root().to_path_buf(),
            Arc::clone(&heavy_sem),
        );
        let extensions = ExtensionRunner::new(store.root());
        Self {
            store,
            config,
            active_connections: Arc::new(AtomicUsize::new(0)),
            heavy_sem,
            heavy_wait_timeout: HEAVY_OP_WAIT_TIMEOUT,
            reader,
            extensions,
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
    let state = Arc::new(ServerState::new(Arc::clone(&store), cfg));

    println!("kainote-daemon listening on http://{bind}");
    println!("data directory: {}", store.root().display());
    println!(
        "config file:    {}",
        store.root().join("config.toml").display()
    );
    println!("auth:           ENABLED (HMAC-SHA256 + Bearer)");

    state.reader.spawn_background_loop();

    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                let Some(conn_guard) =
                    ConnectionGuard::try_acquire(&state.active_connections, MAX_ACTIVE_CONNECTIONS)
                else {
                    // Best-effort write timeout before rejecting saturated socket with 503.
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    // Best-effort 503 JSON response when connection pool is full.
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

struct HttpRequestHead {
    method: String,
    raw_target_path_and_query: String,
    path: String,
    wait_cli: bool,
    device: Option<kainote_protocol::DeviceId>,
    headers: HashMap<String, String>,
}

struct HttpRequest {
    method: String,
    path: String,
    wait_cli: bool,
    device: Option<kainote_protocol::DeviceId>,
    body: Vec<u8>,
}

enum ReadHeadOutcome {
    Eof,
    BadRequest(&'static str),
    Head(HttpRequestHead),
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

fn read_request_head<R: BufRead>(reader: &mut R) -> Result<ReadHeadOutcome> {
    let mut total_bytes = 0usize;
    let mut request_line = String::new();
    let n = reader
        .by_ref()
        .take((MAX_HEADER_BYTES + 1) as u64)
        .read_line(&mut request_line)
        .context("failed reading HTTP request line")?;
    if n == 0 {
        return Ok(ReadHeadOutcome::Eof);
    }
    total_bytes += n;
    if total_bytes > MAX_HEADER_BYTES {
        return Ok(ReadHeadOutcome::BadRequest("request headers too large"));
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(ReadHeadOutcome::Eof);
    }
    let method = parts[0].to_string();
    let raw_target_path_and_query = normalize_raw_target(parts[1]);
    let (raw_path, query) = raw_target_path_and_query
        .split_once('?')
        .unwrap_or((raw_target_path_and_query.as_str(), ""));
    let path = if raw_path.is_empty() { "/" } else { raw_path }.to_string();
    let wait_cli = query.split('&').any(|kv| kv == "wait=1");
    let device = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("device="))
        .and_then(kainote_protocol::DeviceId::from_str_id);

    let mut headers = HashMap::new();
    let mut line_count = 0usize;
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        let mut line = String::new();
        let read_n = reader
            .by_ref()
            .take((remaining + 1) as u64)
            .read_line(&mut line)
            .context("failed reading HTTP header line")?;
        if read_n == 0 {
            break;
        }
        total_bytes += read_n;
        if total_bytes > MAX_HEADER_BYTES {
            return Ok(ReadHeadOutcome::BadRequest("request headers too large"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        line_count += 1;
        if line_count > MAX_HEADER_LINES {
            return Ok(ReadHeadOutcome::BadRequest("too many request headers"));
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Ok(ReadHeadOutcome::Head(HttpRequestHead {
        method,
        raw_target_path_and_query,
        path,
        wait_cli,
        device,
        headers,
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
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    write_response(stream, status, reason, "application/json", &body)
}

enum PrecheckedAuth<'a> {
    BearerVerified,
    HmacPending {
        secret: &'a str,
        now: i64,
        ts: &'a str,
        sig: &'a str,
    },
}

fn precheck_auth_headers<'a>(
    headers: &'a HashMap<String, String>,
    secret_opt: Option<&'a str>,
    now: i64,
) -> Option<PrecheckedAuth<'a>> {
    let secret = secret_opt.map(str::trim).filter(|s| !s.is_empty())?;

    let ts_key = HEADER_TIMESTAMP.to_ascii_lowercase();
    let sig_key = HEADER_SIGNATURE.to_ascii_lowercase();
    let auth_key = HEADER_AUTHORIZATION.to_ascii_lowercase();

    let ts_hdr = headers.get(&ts_key);
    let sig_hdr = headers.get(&sig_key);

    if ts_hdr.is_some() || sig_hdr.is_some() {
        let (Some(ts_raw), Some(sig_raw)) = (ts_hdr, sig_hdr) else {
            return None;
        };
        let ts = ts_raw.trim();
        let sig = sig_raw.trim();
        let parsed_ts: i64 = ts.parse().ok()?;
        let skew = (i128::from(now) - i128::from(parsed_ts)).abs();
        if skew > i128::from(MAX_TIMESTAMP_SKEW_SECS) {
            return None;
        }
        if sig.len() != 64 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return Some(PrecheckedAuth::HmacPending {
            secret,
            now,
            ts,
            sig,
        });
    }

    if let Some(auth_hdr) = headers.get(&auth_key) {
        if verify_bearer_token(secret, auth_hdr) {
            return Some(PrecheckedAuth::BearerVerified);
        }
        return None;
    }

    None
}

/// Writes `learnings.md` in the background so the tablet's EXPORT tap returns at once.
fn spawn_learnings(state: &ServerState, export: kainote_protocol::ReviewExport) {
    let store = Arc::clone(&state.store);
    let sem = Arc::clone(&state.heavy_sem);
    let cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| state.config.clone());
    thread::spawn(move || {
        let id = export.doc_id.clone();
        let Some(_permit) = sem.try_acquire(Duration::from_secs(300)) else {
            eprintln!("[learnings] id={id} skipped: no free AI slot within 300s");
            return;
        };
        match crate::learnings::write(&store, &cfg, &export) {
            Ok(path) => {
                println!("[learnings] id={id} -> {}", path.display());
                if cfg.backups_enabled {
                    if let Err(e) =
                        crate::backup::export_doc_to_vault(&store, &cfg.resolved_vault_dir(), &id)
                    {
                        eprintln!("[learnings] id={id} vault mirror failed: {e:#}");
                    }
                }
            }
            Err(e) => eprintln!("[learnings] id={id} failed: {e:#}"),
        }
    });
}

fn validate_route_ids(segments: &[&str]) -> bool {
    if segments.contains(&"..") {
        return false;
    }
    match segments {
        ["docs", id, "replies", rid, ..] => is_safe_id(id) && is_safe_id(rid),
        ["docs", id, ..] => is_safe_id(id),
        ["apps"] => true,
        ["apps", id, ..] => is_safe_id(id),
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
    let head = match read_request_head(reader)? {
        ReadHeadOutcome::Eof => return Ok(()),
        ReadHeadOutcome::BadRequest(msg) => {
            return write_json(&mut stream, 400, &serde_json::json!({ "error": msg }));
        }
        ReadHeadOutcome::Head(h) => h,
    };

    // Unauthenticated liveness & server clock sync endpoint (returns immediately without reading body).
    if head.method == "GET" && head.path == "/health" {
        return write_json(
            &mut stream,
            200,
            &HealthResponse {
                status: "ok".into(),
                server_time: Utc::now().timestamp(),
                protocol_version: kainote_protocol::PROTOCOL_VERSION,
            },
        );
    }

    // authentication precheck BEFORE allocating or reading any Content-Length body bytes.
    let now = Utc::now().timestamp();
    let Some(pre_auth) =
        precheck_auth_headers(&head.headers, state.config.auth_token.as_deref(), now)
    else {
        return write_json(
            &mut stream,
            401,
            &serde_json::json!({ "error": "unauthorized" }),
        );
    };

    let content_len = match head.headers.get("content-length") {
        None => 0usize,
        Some(raw_len) => {
            let trimmed = raw_len.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": "invalid content-length" }),
                );
            }
            match trimmed.parse::<usize>() {
                Ok(len) if len <= MAX_BODY_BYTES => len,
                _ => {
                    return write_json(
                        &mut stream,
                        413,
                        &serde_json::json!({ "error": "payload too large" }),
                    );
                }
            }
        }
    };

    let mut body = Vec::with_capacity(content_len.min(64 * 1024));
    if content_len > 0 {
        reader
            .by_ref()
            .take(content_len as u64)
            .read_to_end(&mut body)
            .context("failed reading HTTP request body")?;
        if body.len() != content_len {
            bail!(
                "truncated HTTP request body: expected {content_len} bytes, got {}",
                body.len()
            );
        }
    }

    if let PrecheckedAuth::HmacPending {
        secret,
        now,
        ts,
        sig,
    } = pre_auth
    {
        if verify_hmac_request(
            secret,
            now,
            ts,
            sig,
            &head.method,
            &head.raw_target_path_and_query,
            &body,
        )
        .is_err()
        {
            return write_json(
                &mut stream,
                401,
                &serde_json::json!({ "error": "unauthorized" }),
            );
        }
    }

    let req = HttpRequest {
        method: head.method,
        path: head.path,
        wait_cli: head.wait_cli,
        device: head.device,
        body,
    };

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
            let docs = store.list_docs_for(req.device)?;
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
        ("POST", ["reader", "run"]) => {
            let started = state.reader.trigger_async();
            write_json(
                &mut stream,
                202,
                &serde_json::json!({
                    "status": if started { "started" } else { "already_running" }
                }),
            )
        }
        ("GET", ["docs", id, "manifest"]) => match store.load_manifest_for(id, req.device) {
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
            match store.load_page_rle_for(id, page, req.device) {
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
            match store.load_page_png_for(id, page, req.device) {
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
        ("POST", ["docs", id, "replies", rid, "thread"]) => {
            let body: ThreadReplyRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid thread json: {e}") }),
                    );
                }
            };
            let _interactive_wait = state.reader.begin_interactive_wait();
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match store.reply_in_thread(id, rid, &fresh_cfg, body) {
                Ok(reply) => {
                    if let Some(t) = reply.thread.last() {
                        println!(
                            "[thread] id={id} reply={rid} [{}] -> {}",
                            t.provider, t.reply_text
                        );
                    }
                    write_json(&mut stream, 200, &reply)
                }
                Err(e) => write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": format!("{e:#}") }),
                ),
            }
        }
        ("POST", ["docs", id, "replies", rid, "highlights"]) => {
            let body: ReplyHighlightsRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid highlights json: {e}") }),
                    );
                }
            };
            match store.set_reply_highlights(id, rid, &body.highlights) {
                Ok(reply) => write_json(&mut stream, 200, &reply),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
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
        ("POST", ["overlay", "ask"]) => {
            let ask_req: OverlayAskRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid overlay ask json: {e}") }),
                    );
                }
            };
            let _interactive_wait = state.reader.begin_interactive_wait();
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match crate::overlay_ask::answer(&fresh_cfg, &ask_req) {
                Ok(resp) => {
                    println!("[overlay-ask] [{}] -> {}", resp.provider, resp.reply_text);
                    write_json(&mut stream, 200, &resp)
                }
                Err(e) => write_json(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": format!("{e:#}") }),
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
            let _interactive_wait = state.reader.begin_interactive_wait();
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match store.ask_inline_opt(id, &fresh_cfg, ask_req, req.wait_cli) {
                Ok(resp) => {
                    if let Some(ref r) = resp.reply {
                        let place = if r.is_notes() {
                            format!("notes{}", kainote_protocol::notes_sheet(r.page) + 1)
                        } else {
                            format!("p{}", r.page + 1)
                        };
                        println!(
                            "[ask] id={} {place} [{}] -> {}",
                            id, r.provider, r.reply_text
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
        ("POST", ["docs", id, "position"]) => {
            let body: ReadingPositionRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid position json: {e}") }),
                    );
                }
            };
            match store.set_last_page(id, body.page) {
                Ok(()) => write_json(&mut stream, 200, &serde_json::json!({ "page": body.page })),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["docs", id, "search"]) => {
            let body: DocSearchRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid search json: {e}") }),
                    );
                }
            };
            let query = match body
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                Some(q) => q.to_string(),
                None => {
                    let _interactive_wait = state.reader.begin_interactive_wait();
                    let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout)
                    else {
                        return write_json(
                            &mut stream,
                            429,
                            &serde_json::json!({ "error": "too many concurrent requests" }),
                        );
                    };
                    let fresh_cfg =
                        AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
                    match store.read_handwritten_query(&fresh_cfg, &body.strokes) {
                        Ok(q) => q,
                        Err(e) => {
                            return write_json(
                                &mut stream,
                                422,
                                &serde_json::json!({ "error": format!("{e:#}") }),
                            );
                        }
                    }
                }
            };
            let search_device = body.device.or(req.device);
            match store.search_doc_for(id, &query, search_device) {
                Ok(resp) => {
                    println!(
                        "[search] id={id} \"{}\" -> {} match(es)",
                        resp.query, resp.total
                    );
                    write_json(&mut stream, 200, &resp)
                }
                Err(e) => write_json(
                    &mut stream,
                    404,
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
                        // Vault mirror is best-effort and must not fail primary archive HTTP response.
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
                    // A summary from an earlier export must not outlive the notes it described.
                    let stale = store.review_dir(id).join("learnings.md");
                    if stale.exists() {
                        if let Err(e) = std::fs::remove_file(&stale) {
                            eprintln!("[learnings] id={id} could not remove stale summary: {e}");
                        }
                    }
                    if cfg.backups_enabled {
                        // Vault mirror is best-effort and must not fail primary review export response.
                        let _ = crate::backup::export_doc_to_vault(
                            store,
                            &cfg.resolved_vault_dir(),
                            id,
                        );
                    }
                    let is_notes = store
                        .load_manifest(id)
                        .is_ok_and(|m| m.summary.category == kainote_protocol::DocCategory::Notes);
                    if (!export.items.is_empty() || !export.notes.is_empty()) && !is_notes {
                        spawn_learnings(state, export.clone());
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
            let _interactive_wait = state.reader.begin_interactive_wait();
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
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
        ("GET", ["apps"]) => {
            let disabled = AppConfig::load_or_create(store.root())
                .map(|c| c.extensions.disabled)
                .unwrap_or_else(|_| cfg.extensions.disabled.clone());
            match state.extensions.list_apps(&disabled) {
                Ok(apps) => write_json(&mut stream, 200, &apps),
                Err(e) => write_json(
                    &mut stream,
                    500,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["apps", id, "open"]) => {
            let disabled = AppConfig::load_or_create(store.root())
                .map(|c| c.extensions.disabled)
                .unwrap_or_else(|_| cfg.extensions.disabled.clone());
            let profile = req
                .device
                .unwrap_or(kainote_protocol::DeviceId::Rm1)
                .profile();
            match state.extensions.open_for(id, &disabled, profile) {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["apps", id, "ink"]) => {
            let payload: AppInkRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": format!("invalid app-ink json: {e}") }),
                    );
                }
            };
            let _interactive_wait = state.reader.begin_interactive_wait();
            let Some(_permit) = state.heavy_sem.try_acquire(state.heavy_wait_timeout) else {
                return write_json(
                    &mut stream,
                    429,
                    &serde_json::json!({ "error": "too many concurrent requests" }),
                );
            };
            let disabled = AppConfig::load_or_create(store.root())
                .map(|c| c.extensions.disabled)
                .unwrap_or_else(|_| cfg.extensions.disabled.clone());
            let profile = payload
                .device
                .or(req.device)
                .unwrap_or(kainote_protocol::DeviceId::Rm1)
                .profile();
            match state
                .extensions
                .ink_for(id, payload.strokes, &disabled, profile)
            {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", ["apps", id, "reset"]) => {
            let disabled = AppConfig::load_or_create(store.root())
                .map(|c| c.extensions.disabled)
                .unwrap_or_else(|_| cfg.extensions.disabled.clone());
            let profile = req
                .device
                .unwrap_or(kainote_protocol::DeviceId::Rm1)
                .profile();
            match state.extensions.reset_for(id, &disabled, profile) {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(e) => write_json(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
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
    use kainote_protocol::auth::sign_request;
    use kainote_protocol::{DocCategory, DocKind, DocSummary, StrokePoint, ToolKind};
    use std::io::Cursor;
    use uuid::Uuid;

    fn send_raw_http(
        state: &ServerState,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, String) {
        let mut req_bytes =
            format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n").into_bytes();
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
        cfg.backups_enabled = true;
        cfg.backup_vault_dir = vault_dir.display().to_string();
        cfg.reader.sources.clear();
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
                source: None,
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
            device: None,
            notes: None,
        })
        .unwrap();

        // Signing WITHOUT `?wait=1` when request line has `?wait=1` MUST fail with 401.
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
            &[(HEADER_TIMESTAMP, &ts_str), (HEADER_SIGNATURE, &bad_sig)],
            &ask_body,
        );
        assert_eq!(code, 401);

        // Signing exact `/docs/:id/ask?wait=1` succeeds -> 200.
        let good_sig = sign_request(&secret, now, "POST", &ask_target, &ask_body);
        let (code, _) = crate::bots::with_mock(
            |_bot, _req| Ok("Q: HMAC ask?\nA: Verified.".into()),
            || {
                send_raw_http(
                    &state,
                    "POST",
                    &ask_target,
                    &[(HEADER_TIMESTAMP, &ts_str), (HEADER_SIGNATURE, &good_sig)],
                    &ask_body,
                )
            },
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
            assert_eq!(
                code, 400,
                "expected 400 for {unsafe_path}, got {code}: {body}"
            );
        }

        // 7. POST /docs/:id/archive -> 200 + exports doc to Vault
        let arch_target = format!("/docs/{}/archive", doc.id);
        let arch_body = br#"{"archived":true}"#;
        let arch_sig = sign_request(&secret, now, "POST", &arch_target, arch_body);
        let (code, body) = send_raw_http(
            &state,
            "POST",
            &arch_target,
            &[(HEADER_TIMESTAMP, &ts_str), (HEADER_SIGNATURE, &arch_sig)],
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
        let p1 = state
            .heavy_sem
            .try_acquire(Duration::from_millis(10))
            .unwrap();
        let p2 = state
            .heavy_sem
            .try_acquire(Duration::from_millis(10))
            .unwrap();
        let p3 = state
            .heavy_sem
            .try_acquire(Duration::from_millis(10))
            .unwrap();
        let p4 = state
            .heavy_sem
            .try_acquire(Duration::from_millis(10))
            .unwrap();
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

        // 10. POST /reader/run -> returns 202 Accepted immediately in the background
        let (code, body) = send_raw_http(
            &state,
            "POST",
            "/reader/run",
            &[("Authorization", &bearer)],
            b"{}",
        );
        assert_eq!(code, 202);
        assert!(body.contains("started") || body.contains("already_running"));
        while state.reader.is_running() {
            thread::sleep(Duration::from_millis(5));
        }

        // Best-effort cleanup of temporary test directory.
        let _ = std::fs::remove_dir_all(&tmp);
    }

    struct PanicOnBodyRead;

    impl Read for PanicOnBodyRead {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("server attempted to read body bytes before rejecting request");
        }
    }

    fn send_headers_only_no_body_read(state: &ServerState, raw_head: &str) -> (u16, String) {
        let chained = Cursor::new(raw_head.as_bytes().to_vec()).chain(PanicOnBodyRead);
        let mut reader = BufReader::new(chained);
        let mut resp_bytes = Vec::new();
        handle_stream(&mut reader, &mut resp_bytes, state).unwrap();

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
    fn rejects_unauthenticated_and_oversized_requests_before_reading_body() {
        let tmp = std::env::temp_dir().join(format!("kainote_prebody_test_{}", Uuid::new_v4()));
        let data_dir = tmp.join("data");
        let store = Arc::new(Store::open(data_dir.clone()).unwrap());
        let cfg = AppConfig::load_or_create(&data_dir).unwrap();
        let secret = cfg.auth_token.clone().unwrap();
        let state = ServerState::new(store, cfg);

        // 1. Unauthenticated POST /docs claiming Content-Length: 50000000 with zero body bytes -> immediate 401.
        let (code, body) = send_headers_only_no_body_read(
            &state,
            "POST /docs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 50000000\r\n\r\n",
        );
        assert_eq!(code, 401);
        assert!(body.contains("unauthorized"));

        // 2. Wrong Bearer token with Content-Length: 50000000 -> immediate 401 without reading body.
        let (code, _) = send_headers_only_no_body_read(
            &state,
            "POST /docs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer invalid\r\nContent-Length: 50000000\r\n\r\n",
        );
        assert_eq!(code, 401);

        // 3. Stale HMAC timestamp or malformed hex signature with Content-Length: 50000000 -> immediate 401.
        let stale_ts = Utc::now().timestamp() - (MAX_TIMESTAMP_SKEW_SECS + 120);
        let dummy_hex = "a".repeat(64);
        let (code, _) = send_headers_only_no_body_read(
            &state,
            &format!(
                "POST /docs HTTP/1.1\r\nHost: 127.0.0.1\r\n{HEADER_TIMESTAMP}: {stale_ts}\r\n{HEADER_SIGNATURE}: {dummy_hex}\r\nContent-Length: 50000000\r\n\r\n"
            ),
        );
        assert_eq!(code, 401);

        let fresh_ts = Utc::now().timestamp();
        let (code, _) = send_headers_only_no_body_read(
            &state,
            &format!(
                "POST /docs HTTP/1.1\r\nHost: 127.0.0.1\r\n{HEADER_TIMESTAMP}: {fresh_ts}\r\n{HEADER_SIGNATURE}: not-hex\r\nContent-Length: 50000000\r\n\r\n"
            ),
        );
        assert_eq!(code, 401);

        // 4. Authenticated POST /docs with Content-Length: 20000000 (> 16 MB) -> immediate 413 without reading body.
        let (code, body) = send_headers_only_no_body_read(
            &state,
            &format!(
                "POST /docs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {secret}\r\nContent-Length: 20000000\r\n\r\n"
            ),
        );
        assert_eq!(code, 413);
        assert!(
            body.contains("payload too large"),
            "unexpected 413 body: {body}"
        );

        // 5. Excessively large header block (> 16 KB) -> 400 Bad Request
        let huge_val = "X".repeat(MAX_HEADER_BYTES + 256);
        let (code, _) = send_headers_only_no_body_read(
            &state,
            &format!("GET /docs HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Big: {huge_val}\r\n\r\n"),
        );
        assert_eq!(code, 400);

        // Best-effort cleanup of temporary test directory.
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn apps_endpoints_list_open_ink_and_reset_extension_session() {
        let tmp = std::env::temp_dir().join(format!("kainote_apps_srv_{}", Uuid::new_v4()));
        let data_dir = tmp.join("data");
        let ext_dir = data_dir.join("extensions").join("echo-extension");
        std::fs::create_dir_all(&ext_dir).unwrap();
        let fixture_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/echo-extension");
        std::fs::copy(
            fixture_dir.join("extension.toml"),
            ext_dir.join("extension.toml"),
        )
        .unwrap();
        std::fs::copy(fixture_dir.join("echo-ext"), ext_dir.join("echo-ext")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                ext_dir.join("echo-ext"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }

        let store = Arc::new(Store::open(data_dir.clone()).unwrap());
        let mut cfg = AppConfig::load_or_create(&data_dir).unwrap();
        cfg.reader.sources.clear();
        cfg.save(&data_dir).unwrap();
        let secret = cfg.auth_token.clone().unwrap();
        let auth_hdr = format!("Bearer {secret}");
        let state = ServerState::new(store, cfg);

        let (code, body) =
            send_raw_http(&state, "GET", "/apps", &[("Authorization", &auth_hdr)], b"");
        assert_eq!(code, 200);
        let apps: Vec<kainote_protocol::AppSummary> = serde_json::from_str(&body).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "echo-extension");

        let (code, body) = send_raw_http(
            &state,
            "POST",
            "/apps/echo-extension/open",
            &[("Authorization", &auth_hdr)],
            b"",
        );
        assert_eq!(code, 200);
        let opened: kainote_protocol::AppSessionResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(opened.status, "ready:0");
        assert!(!opened.strokes.is_empty());

        let ink_body = serde_json::to_vec(&AppInkRequest {
            strokes: vec![Stroke {
                id: "s1".into(),
                page: 0,
                tool: ToolKind::Pen,
                width: 3.0,
                points: vec![
                    StrokePoint {
                        x: 200.0,
                        y: 300.0,
                        pressure: 0.7,
                    },
                    StrokePoint {
                        x: 240.0,
                        y: 340.0,
                        pressure: 0.7,
                    },
                ],
                timestamp_ms: 1,
                author_is_ai: false,
            }],
            device: None,
        })
        .unwrap();
        let (code, body) = send_raw_http(
            &state,
            "POST",
            "/apps/echo-extension/ink",
            &[("Authorization", &auth_hdr)],
            &ink_body,
        );
        assert_eq!(code, 200);
        let inked: kainote_protocol::AppInkResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(inked.status, "turn:1");

        let (code, body) = send_raw_http(
            &state,
            "POST",
            "/apps/echo-extension/reset",
            &[("Authorization", &auth_hdr)],
            b"",
        );
        assert_eq!(code, 200);
        let reset: kainote_protocol::AppSessionResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(reset.status, "reset:0");

        let (code, _) = send_raw_http(
            &state,
            "POST",
            "/apps/unknown-ext/open",
            &[("Authorization", &auth_hdr)],
            b"",
        );
        assert_eq!(code, 404);

        // `?device=pw3` passes 1072x1448 dimensions cleanly in isolated extension session
        let (code, body) = send_raw_http(
            &state,
            "POST",
            "/apps/echo-extension/open?device=pw3",
            &[("Authorization", &auth_hdr)],
            b"",
        );
        assert_eq!(code, 200);
        let pw3_open: kainote_protocol::AppSessionResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(pw3_open.status, "ready:0");

        // Best-effort cleanup of temporary test directory.
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn http_device_query_param_serves_pw3_manifest_and_hmac_verifies() {
        let tmp = std::env::temp_dir().join(format!("kainote_http_pw3_{}", Uuid::new_v4()));
        let store = Arc::new(Store::open(tmp.clone()).unwrap());
        let mut cfg = AppConfig::default();
        let secret = "kainote_pw3_hmac_secret".to_string();
        cfg.auth_token = Some(secret.clone());
        let doc = store
            .push_doc(PushDocRequest {
                title: "PW3 HTTP Doc".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                content: "Paragraph for PW3 layout testing.".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();
        let state = ServerState::new(store, cfg);
        let now = Utc::now().timestamp();

        let target = format!("/docs/{}/manifest?device=pw3", doc.id);
        let sig = sign_request(&secret, now, "GET", &target, b"");
        let (code, body) = send_raw_http(
            &state,
            "GET",
            &target,
            &[
                (HEADER_TIMESTAMP, &now.to_string()),
                (HEADER_SIGNATURE, &sig),
            ],
            b"",
        );
        assert_eq!(code, 200);
        let manifest: kainote_protocol::DocManifest = serde_json::from_str(&body).unwrap();
        assert_eq!(manifest.pages[0].width, 1072);
        assert_eq!(manifest.pages[0].height, 1448);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

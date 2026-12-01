use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use kainote_protocol::{
    AgentReplyRequest, AskInlineRequest, AutosaveRequest, PushDocRequest, ReviewSubmission,
    SketchAskRequest, Stroke,
};

use crate::config::AppConfig;
use crate::feeds::{refresh_all_feeds, spawn_feed_scheduler, spawn_inbox_watcher};
use crate::store::Store;

/// Lightweight, dependency-free multi-threaded HTTP/1.1 server for the companion daemon.
pub fn run_server(bind: &str, store: Store, cfg: AppConfig, token: Option<String>) -> Result<()> {
    let listener = TcpListener::bind(bind)
        .with_context(|| format!("failed to bind kainote-daemon on {bind}"))?;
    let store = Arc::new(store);
    let cfg = Arc::new(cfg);
    let token = Arc::new(token);

    println!("kainote-daemon listening on http://{bind}");
    println!("data directory: {}", store.root().display());
    println!(
        "config file:    {}",
        store.root().join("config.toml").display()
    );
    if token.is_some() {
        println!("bearer token auth: ENABLED");
    }

    // Pre-warm an authenticated single-turn `stream-json` Claude worker + start background watchers.
    crate::ai::prewarm_cli_pool(&cfg);
    spawn_inbox_watcher(Arc::clone(&store), (*cfg).clone());
    spawn_feed_scheduler(Arc::clone(&store), (*cfg).clone());

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let store = Arc::clone(&store);
                let cfg = Arc::clone(&cfg);
                let token = Arc::clone(&token);
                thread::spawn(move || {
                    if let Err(err) = handle_connection(stream, &store, &cfg, token.as_deref()) {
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
    path: String,
    wait_cli: bool,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_string();
    let (raw_path, query) = parts[1].split_once('?').unwrap_or((parts[1], ""));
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
        path,
        wait_cli,
        headers,
        body,
    }))
}

fn write_response(
    stream: &mut TcpStream,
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

fn write_json<T: serde::Serialize>(stream: &mut TcpStream, status: u16, val: &T) -> Result<()> {
    let body = serde_json::to_vec(val)?;
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    write_response(stream, status, reason, "application/json", &body)
}

fn handle_connection(
    mut stream: TcpStream,
    store: &Store,
    cfg: &AppConfig,
    required_token: Option<&str>,
) -> Result<()> {
    let Some(req) = read_request(&mut stream)? else {
        return Ok(());
    };

    if let Some(expected) = required_token {
        let auth = req
            .headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "));
        if auth != Some(expected) && req.path != "/health" {
            return write_json(
                &mut stream,
                401,
                &serde_json::json!({ "error": "unauthorized" }),
            );
        }
    }

    let segments: Vec<&str> = req.path.trim_matches('/').split('/').collect();

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["health"]) => write_json(
            &mut stream,
            200,
            &serde_json::json!({ "status": "ok", "service": "kainote-daemon" }),
        ),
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
            // Re-read config.toml so edits take effect immediately without restarting daemon.
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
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
            Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
                Err(e) => {
                    write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() }))
                }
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
                Err(e) => {
                    write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() }))
                }
            }
        }
        ("GET", ["docs", id, "replies"]) => match store.list_doc_replies(id) {
            Ok(replies) => write_json(&mut stream, 200, &replies),
            Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
        },
        ("GET", ["questions", "pending"]) => match store.list_pending_questions() {
            Ok(qs) => write_json(&mut stream, 200, &qs),
            Err(e) => write_json(&mut stream, 500, &serde_json::json!({ "error": e.to_string() })),
        },
        ("GET", ["questions", qid, "crop.png"]) => match store.load_question_crop(qid) {
            Ok(bytes) => write_response(&mut stream, 200, "OK", "image/png", &bytes),
            Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
                Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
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
            Err(e) => write_json(&mut stream, 500, &serde_json::json!({ "error": e.to_string() })),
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
                Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
                    write_json(&mut stream, 200, &export)
                }
                Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
            }
        }
        ("GET", ["docs", id, "export"]) => match store.load_review_export(id) {
            Ok(Some(exp)) => write_json(&mut stream, 200, &exp),
            Ok(None) => write_json(
                &mut stream,
                404,
                &serde_json::json!({ "error": "no review exported yet" }),
            ),
            Err(e) => write_json(&mut stream, 500, &serde_json::json!({ "error": e.to_string() })),
        },
        ("DELETE", ["docs", id]) => match store.delete_doc(id) {
            Ok(()) => write_json(&mut stream, 200, &serde_json::json!({ "deleted": id })),
            Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
                Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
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
            let fresh_cfg = AppConfig::load_or_create(store.root()).unwrap_or_else(|_| cfg.clone());
            match store.ask_sketchpad(id, &fresh_cfg, ask_req, req.wait_cli) {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(e) => write_json(&mut stream, 400, &serde_json::json!({ "error": e.to_string() })),
            }
        }
        ("GET", ["sketch-tasks", tid]) => match store.load_sketch_task(tid) {
            Ok(status) => write_json(&mut stream, 200, &status),
            Err(e) => write_json(&mut stream, 404, &serde_json::json!({ "error": e.to_string() })),
        },
        _ => write_json(
            &mut stream,
            404,
            &serde_json::json!({ "error": format!("not found: {} {}", req.method, req.path) }),
        ),
    }
}

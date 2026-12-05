use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use kainote_protocol::auth::{ct_eq, sha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bots::resolve_api_key;
use crate::config::{
    generate_secret_hex, tighten_permissions_0600, write_config_0600, AppConfig,
    ReaderSourceConfig, ReaderSourceKind,
};
use crate::proc::{run as run_proc, ProcSpec};
use crate::reader::extract::{decode_entities, Candidate, MediaRef};
use crate::reader::state::ReaderStateFile;

pub const DEFAULT_X_API_BASE: &str = "https://api.x.com";
const X_AUTHORIZE_URL: &str = "https://x.com/i/oauth2/authorize";
const X_SCOPES: &str = "bookmark.read tweet.read users.read offline.access";
const X_QUERY_FIELDS: &str = "tweet.fields=created_at,author_id,conversation_id,entities,note_tweet,referenced_tweets,attachments&expansions=author_id,attachments.media_keys,referenced_tweets.id,referenced_tweets.id.author_id&user.fields=name,username&media.fields=url,preview_image_url,alt_text,width,height,type";
const USER_AGENT: &str = concat!("kainote/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XTokenFile {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    pub expires_at_epoch: i64,
    pub user_id: String,
    pub username: String,
    #[serde(default)]
    pub scope: String,
}

struct PageIncludes<'a> {
    users: HashMap<&'a str, &'a str>,
    tweets: HashMap<&'a str, &'a Value>,
    media: HashMap<&'a str, &'a Value>,
}

fn j_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn j_arr(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn push_uniq<T: PartialEq>(vec: &mut Vec<T>, item: T) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

pub fn x_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("x_token.json")
}

pub fn redact_secrets(msg: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|s| !s.is_empty())
        .fold(msg.to_string(), |acc, s| acc.replace(s, "[REDACTED]"))
}

pub fn save_x_token(data_dir: &Path, tok: &XTokenFile) -> Result<()> {
    write_config_0600(&x_token_path(data_dir), &serde_json::to_string_pretty(tok)?)
}

pub fn load_x_token(data_dir: &Path) -> Result<Option<XTokenFile>> {
    let path = x_token_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    tighten_permissions_0600(&path)?;
    let bytes = fs::read(&path).with_context(|| format!("failed reading {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("corrupt X token JSON in {}", path.display()))
}

pub fn x_logout(data_dir: &Path) -> Result<bool> {
    let path = x_token_path(data_dir);
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path).with_context(|| format!("failed removing {}", path.display()))?;
    Ok(true)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256(&[verifier.as_bytes()]))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn url_decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_x_client_id(cid_opt: Option<&str>) -> Result<String> {
    if let Some(spec) = cid_opt.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_api_key(spec);
    }
    resolve_api_key("env:X_CLIENT_ID").context("missing `reader.x_client_id` or X_CLIENT_ID")
}

// Official X API v2 OAuth 2.0 PKCE docs: https://docs.x.com/fundamentals/authentication/oauth-2-0/authorization-code
pub fn build_authorize_url(cid: &str, redirect: &str, state: &str, challenge: &str) -> String {
    let q = form_encode(&[
        ("response_type", "code"),
        ("client_id", cid),
        ("redirect_uri", redirect),
        ("scope", X_SCOPES),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]);
    format!("{X_AUTHORIZE_URL}?{q}")
}

// Official X API v2 Bookmarks docs: https://docs.x.com/x-api/users/get-bookmarks
pub fn build_bookmarks_url(base: &str, uid: &str, max: usize, page_tok: Option<&str>) -> String {
    build_posts_url(
        base,
        &format!("users/{}/bookmarks", url_encode(uid)),
        max,
        None,
        page_tok,
    )
}

// Official X API v2 Reverse-Chronological Home Timeline docs: https://docs.x.com/x-api/posts/get-reverse-chronological-timeline
pub fn build_timeline_url(
    base: &str,
    uid: &str,
    max: usize,
    since: Option<&str>,
    page_tok: Option<&str>,
) -> String {
    build_posts_url(
        base,
        &format!("users/{}/timelines/reverse_chronological", url_encode(uid)),
        max,
        since,
        page_tok,
    )
}

fn build_posts_url(
    base: &str,
    sub: &str,
    max: usize,
    since: Option<&str>,
    page_tok: Option<&str>,
) -> String {
    let mut u = format!(
        "{}/2/{sub}?max_results={}&{X_QUERY_FIELDS}",
        base.trim_end_matches('/'),
        max.clamp(1, 100)
    );
    if let Some(sid) = since.filter(|s| !s.is_empty()) {
        u.push_str(&format!("&since_id={}", url_encode(sid)));
    }
    if let Some(tok) = page_tok.filter(|s| !s.is_empty()) {
        u.push_str(&format!("&pagination_token={}", url_encode(tok)));
    }
    u
}

fn x_http_raw(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    form: Option<&str>,
    secrets: &[&str],
) -> Result<String> {
    #[cfg(test)]
    if let Some(res) = try_mock_x_http(method, url, bearer, form) {
        return res.map_err(|e| anyhow::anyhow!("{}", redact_secrets(&format!("{e:#}"), secrets)));
    }
    let err_red = |tag: &str, e: &dyn std::fmt::Display| {
        anyhow::anyhow!("{tag}: {}", redact_secrets(&e.to_string(), secrets))
    };
    let cfg = ureq::config::Config::builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(cfg);
    let resp = if method == "POST" {
        agent
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .send(form.unwrap_or("").as_bytes())
    } else if let Some(t) = bearer {
        agent
            .get(url)
            .header("authorization", &format!("Bearer {t}"))
            .call()
    } else {
        agent.get(url).call()
    }
    .map_err(|e| err_red("X HTTP failed", &e))?;
    let status = resp.status().as_u16();
    let raw = resp
        .into_body()
        .into_with_config()
        .limit(4 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| err_red("X read failed", &e))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    if !(200..300).contains(&status) {
        let snip: String = text.chars().take(240).collect();
        bail!(
            "X API HTTP {status}: {}",
            redact_secrets(snip.trim(), secrets)
        );
    }
    Ok(text)
}

fn x_http_json(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    form: Option<&str>,
    secrets: &[&str],
) -> Result<Value> {
    let raw = x_http_raw(method, url, bearer, form, secrets)?;
    serde_json::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "invalid X JSON: {}",
            redact_secrets(&e.to_string(), secrets)
        )
    })
}

pub fn ensure_valid_token(dir: &Path, cid_opt: Option<&str>, api_base: &str) -> Result<XTokenFile> {
    ensure_valid_token_at(dir, cid_opt, api_base, Utc::now().timestamp())
}

// Official X API v2 OAuth 2.0 token refresh docs: https://docs.x.com/fundamentals/authentication/oauth-2-0/authorization-code
pub fn ensure_valid_token_at(
    dir: &Path,
    cid_opt: Option<&str>,
    api_base: &str,
    now: i64,
) -> Result<XTokenFile> {
    let mut tok = load_x_token(dir)?.context("X token not found (run `kainote-daemon x login`)")?;
    if now.saturating_add(60) < tok.expires_at_epoch {
        return Ok(tok);
    }
    if tok.refresh_token.trim().is_empty() {
        bail!("X token expired without refresh_token; run `kainote-daemon x login`");
    }
    let cid = resolve_x_client_id(cid_opt)?;
    let form = form_encode(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &tok.refresh_token),
        ("client_id", &cid),
    ]);
    let url = format!("{}/2/oauth2/token", api_base.trim_end_matches('/'));
    let val = x_http_json(
        "POST",
        &url,
        None,
        Some(&form),
        &[&tok.access_token, &tok.refresh_token],
    )?;
    tok.access_token = j_str(&val, "access_token")
        .context("missing access_token")?
        .to_string();
    if let Some(r) = j_str(&val, "refresh_token") {
        tok.refresh_token = r.to_string();
    }
    if let Some(sc) = j_str(&val, "scope") {
        tok.scope = sc.to_string();
    }
    tok.expires_at_epoch = now.saturating_add(val["expires_in"].as_i64().unwrap_or(7200).max(60));
    save_x_token(dir, &tok)?;
    Ok(tok)
}

pub fn parse_oauth_callback_target(target: &str, expected_state: &str) -> Result<Option<String>> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/callback" {
        return Ok(None);
    }
    let params: HashMap<&str, String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.split_once('=')
                .map_or((p, String::new()), |(k, v)| (k, url_decode(v)))
        })
        .collect();
    if let Some(err) = params.get("error").filter(|s| !s.is_empty()) {
        bail!("X authorization declined: {err}");
    }
    if !ct_eq(
        params.get("state").map_or(b"", String::as_bytes),
        expected_state.as_bytes(),
    ) {
        bail!("X OAuth callback state mismatch");
    }
    params
        .get("code")
        .filter(|s| !s.is_empty())
        .cloned()
        .map(Some)
        .context("missing OAuth `code`")
}

pub fn ensure_default_x_sources(cfg: &mut AppConfig) -> bool {
    let mut added = false;
    for (kind, every, mode) in [
        (ReaderSourceKind::XBookmarks, Some("1h"), None),
        (ReaderSourceKind::XTimeline, None, Some("brief")),
    ] {
        if !cfg.reader.sources.iter().any(|s| s.kind == kind) {
            cfg.reader.sources.push(ReaderSourceConfig {
                kind,
                name: None,
                every: every.map(Into::into),
                limit: Some(50),
                enabled: true,
                url: None,
                categories: Vec::new(),
                query: None,
                mode: mode.map(Into::into),
            });
            added = true;
        }
    }
    added
}

pub const DEFAULT_X_CALLBACK_PORT: u16 = 8788;

// Official X API v2 OAuth 2.0 PKCE, token endpoint, and /2/users/me docs:
// https://docs.x.com/fundamentals/authentication/oauth-2-0/authorization-code
pub fn x_login(data_dir: &Path, cfg: &mut AppConfig) -> Result<XTokenFile> {
    let cid = resolve_x_client_id(cfg.reader.x_client_id.as_deref())?;
    let port = std::env::var("KAINOTE_X_CALLBACK_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_X_CALLBACK_PORT);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("failed binding loopback OAuth listener on 127.0.0.1:{port}"))?;
    let redirect = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr()?.port()
    );
    let (verifier, state) = (
        generate_secret_hex(),
        generate_secret_hex()[..32].to_string(),
    );
    let auth_url = build_authorize_url(&cid, &redirect, &state, &pkce_s256_challenge(&verifier));

    println!("Opening X login in browser...\nIf needed, visit:\n  {auth_url}");
    // Best-effort macOS browser launch; user can still open the printed URL manually.
    let _ = run_proc(
        &ProcSpec {
            program: "open",
            args: &[&auth_url],
            cwd: None,
            clear_env: false,
            env: &[],
        },
        b"",
        Duration::from_secs(10),
        4096,
    );

    let code = accept_oauth_callback(&listener, &state)?;
    let form = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", &cid),
        ("code_verifier", &verifier),
    ]);
    let val = x_http_json(
        "POST",
        &format!("{DEFAULT_X_API_BASE}/2/oauth2/token"),
        None,
        Some(&form),
        &[&code, &verifier],
    )?;
    let access = j_str(&val, "access_token")
        .context("missing access_token")?
        .to_string();
    let me = x_http_json(
        "GET",
        &format!("{DEFAULT_X_API_BASE}/2/users/me"),
        Some(&access),
        None,
        &[&access],
    )?;
    let exp = Utc::now().timestamp() + val["expires_in"].as_i64().unwrap_or(7200).max(60);
    let tok = XTokenFile {
        access_token: access,
        refresh_token: j_str(&val, "refresh_token").unwrap_or("").to_string(),
        expires_at_epoch: exp,
        user_id: j_str(&me["data"], "id")
            .context("missing /2/users/me id")?
            .to_string(),
        username: j_str(&me["data"], "username")
            .context("missing /2/users/me username")?
            .to_string(),
        scope: j_str(&val, "scope").unwrap_or(X_SCOPES).to_string(),
    };
    save_x_token(data_dir, &tok)?;
    if ensure_default_x_sources(cfg) {
        cfg.save(data_dir)?;
    }
    Ok(tok)
}

fn accept_oauth_callback(listener: &TcpListener, expected_state: &str) -> Result<String> {
    for _ in 0..6 {
        let (mut stream, _) = listener
            .accept()
            .context("failed accepting X OAuth callback")?;
        // Best-effort socket timeout so stalled local connections do not hang login.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let (mut reader, mut req_line) = (BufReader::new(stream.try_clone()?), String::new());
        reader.read_line(&mut req_line)?;
        while {
            let mut h = String::new();
            reader.read_line(&mut h).unwrap_or(0) > 0 && !h.trim().is_empty()
        } {}
        match parse_oauth_callback_target(
            req_line.split_whitespace().nth(1).unwrap_or("/"),
            expected_state,
        ) {
            Ok(Some(code)) => {
                let html = "<html><body><h2>Kainote X login complete.</h2><p>You may close this tab.</p></body></html>";
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
                // Best-effort response write before closing local browser callback socket.
                let _ = stream.write_all(resp.as_bytes());
                return Ok(code);
            }
            Ok(None) => {
                // Ignore browser /favicon.ico probes while waiting for /callback.
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            Err(e) => {
                // Best-effort HTTP 400 before propagating OAuth state/code error.
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return Err(e);
            }
        }
    }
    bail!("did not receive valid /callback request on local OAuth listener")
}

fn extract_tweet_text_and_links(tweet: &Value, qid: Option<&str>) -> (String, Vec<String>) {
    let mut text = j_str(&tweet["note_tweet"], "text")
        .or_else(|| tweet["text"].as_str())
        .unwrap_or("")
        .to_string();
    let mut links = Vec::new();
    for ent in j_arr(&tweet["note_tweet"]["entities"]["urls"])
        .iter()
        .chain(j_arr(&tweet["entities"]["urls"]))
    {
        let short = ent["url"].as_str().unwrap_or("");
        let target = j_str(ent, "unwound_url")
            .or_else(|| j_str(ent, "expanded_url"))
            .unwrap_or(short);
        let low = target.to_ascii_lowercase();
        let wrap = ["/photo/", "/video/", "pic.x.com/", "pic.twitter.com/"]
            .iter()
            .any(|p| low.contains(p))
            || qid.is_some_and(|q| low.contains(&format!("/status/{q}")));
        if wrap {
            if !short.is_empty() {
                text = text.replace(short, "");
            }
            continue;
        }
        if !short.is_empty() {
            let disp = j_str(ent, "display_url").unwrap_or_else(|| {
                target
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
            });
            text = text.replace(short, disp);
        }
        if target.starts_with("http://") || target.starts_with("https://") {
            push_uniq(&mut links, target.to_string());
        }
    }
    let decoded = decode_entities(&text);
    let clean: Vec<&str> = decoded.lines().map(str::trim_end).collect();
    (clean.join("\n").trim().to_string(), links)
}

fn map_tweet_media(tweet: &Value, inc: &PageIncludes<'_>) -> Vec<MediaRef> {
    let mut out = Vec::new();
    for m in j_arr(&tweet["attachments"]["media_keys"])
        .iter()
        .filter_map(|k| inc.media.get(k.as_str()?))
    {
        let u_opt = if m["type"].as_str() == Some("photo") {
            j_str(m, "url").or_else(|| j_str(m, "preview_image_url"))
        } else {
            j_str(m, "preview_image_url").or_else(|| j_str(m, "url"))
        };
        if let Some(u) = u_opt.filter(|u| !out.iter().any(|em: &MediaRef| em.url == *u)) {
            out.push(MediaRef {
                url: u.to_string(),
                alt: j_str(m, "alt_text").map(Into::into),
                width: m["width"].as_u64().map(|v| v as u32),
                height: m["height"].as_u64().map(|v| v as u32),
            });
        }
    }
    out
}

fn normalize_tweet(
    tweet: &Value,
    inc: &PageIncludes<'_>,
    is_bookmark: bool,
) -> Option<(String, Candidate)> {
    let id = j_str(tweet, "id")?;
    let qid = j_arr(&tweet["referenced_tweets"])
        .iter()
        .find(|r| r["type"].as_str() == Some("quoted"))
        .and_then(|r| j_str(r, "id"));
    let (mut text, mut links) = extract_tweet_text_and_links(tweet, qid);
    let mut media = map_tweet_media(tweet, inc);

    if let Some(qt) = qid.and_then(|q| inc.tweets.get(q)) {
        let (q_text, q_links) = extract_tweet_text_and_links(qt, None);
        let qh = j_str(qt, "author_id")
            .and_then(|a| inc.users.get(a).copied().or(Some(a)))
            .unwrap_or("x_user");
        if !q_text.is_empty() {
            let qb = format!("> @{qh}: {}", q_text.replace('\n', "\n> "));
            text = if text.is_empty() {
                qb
            } else {
                format!("{text}\n\n{qb}")
            };
        }
        q_links.into_iter().for_each(|l| push_uniq(&mut links, l));
        for qm in map_tweet_media(qt, inc) {
            if !media.iter().any(|m| m.url == qm.url) {
                media.push(qm);
            }
        }
    }

    let (aid, cid) = (j_str(tweet, "author_id"), j_str(tweet, "conversation_id"));
    let handle = aid.and_then(|a| inc.users.get(a).copied());
    let gk = aid
        .zip(cid)
        .map_or_else(|| format!("id:{id}"), |(a, c)| format!("{a}:{c}"));
    let badge = if is_bookmark {
        "X BOOKMARK"
    } else {
        "X TIMELINE"
    };
    let url = handle.map_or_else(
        || format!("https://x.com/i/web/status/{id}"),
        |h| format!("https://x.com/{h}/status/{id}"),
    );
    let cand = Candidate {
        key: format!("x:{id}"),
        source: badge.into(),
        url: Some(url),
        title: None,
        author: handle.map(|h| format!("@{h}")),
        published: j_str(tweet, "created_at").map(Into::into),
        text,
        links,
        media,
        skip_triage: is_bookmark,
    };
    Some((gk, cand))
}

fn assemble_threads(items: Vec<(String, Candidate)>, limit: usize) -> Vec<Candidate> {
    let (mut order, mut groups) = (Vec::new(), HashMap::<String, Vec<Candidate>>::new());
    for (gk, cand) in items {
        let entry = groups.entry(gk.clone()).or_insert_with(|| {
            order.push(gk);
            Vec::new()
        });
        if !entry.iter().any(|e| e.key == cand.key) {
            entry.push(cand);
        }
    }
    let id_num = |c: &Candidate| c.key[2..].parse::<u128>().ok();
    order
        .into_iter()
        .take(limit)
        .filter_map(|gk| {
            let mut thread = groups.remove(&gk)?;
            thread.sort_by(|a, b| match (id_num(a), id_num(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => a
                    .published
                    .cmp(&b.published)
                    .then_with(|| a.key.cmp(&b.key)),
            });
            let mut root = thread.remove(0);
            for next in thread {
                if !next.text.is_empty() {
                    root.text = if root.text.is_empty() {
                        next.text
                    } else {
                        format!("{}\n\n{}", root.text, next.text)
                    };
                }
                next.links
                    .into_iter()
                    .for_each(|l| push_uniq(&mut root.links, l));
                for m in next.media {
                    if !root.media.iter().any(|em| em.url == m.url) {
                        root.media.push(m);
                    }
                }
            }
            Some(root)
        })
        .collect()
}

fn collect_paged<F>(
    is_bookmark: bool,
    limit: usize,
    seen: Option<&ReaderStateFile>,
    max_pages: usize,
    mut fetch_page: F,
) -> Result<(Vec<Candidate>, Option<String>, Option<String>)>
where
    F: FnMut(usize, Option<&str>) -> Result<String>,
{
    if limit == 0 {
        return Ok((Vec::new(), None, None));
    }
    let (mut items, mut groups, mut next_tok, mut newest, mut last_next) =
        (Vec::new(), Vec::new(), None::<String>, None, None);
    for page_idx in 0..max_pages {
        let raw = fetch_page(
            limit.saturating_sub(groups.len()).clamp(1, 100),
            next_tok.as_deref(),
        )?;
        let page: Value = serde_json::from_str(&raw).context("invalid X API v2 page JSON")?;
        let data = j_arr(&page["data"]);
        last_next = j_str(&page["meta"], "next_token").map(Into::into);
        if page_idx == 0 {
            newest = j_str(&page["meta"], "newest_id")
                .map(Into::into)
                .or_else(|| {
                    data.iter()
                        .filter_map(|t| j_str(t, "id"))
                        .max_by_key(|id| id.parse::<u128>().unwrap_or(0))
                        .map(Into::into)
                });
        }
        if data.is_empty() {
            break;
        }
        let inc = PageIncludes {
            users: j_arr(&page["includes"]["users"])
                .iter()
                .filter_map(|u| Some((j_str(u, "id")?, j_str(u, "username")?)))
                .collect(),
            tweets: j_arr(&page["includes"]["tweets"])
                .iter()
                .filter_map(|t| Some((j_str(t, "id")?, t)))
                .collect(),
            media: j_arr(&page["includes"]["media"])
                .iter()
                .filter_map(|m| Some((j_str(m, "media_key")?, m)))
                .collect(),
        };
        let mut hit_seen = false;
        for t in data {
            let Some(tid) = j_str(t, "id") else { continue };
            if seen.is_some_and(|st| {
                st.is_seen(&format!("x:{tid}"))
                    || j_str(t, "conversation_id").is_some_and(|c| st.is_seen(&format!("x:{c}")))
            }) {
                hit_seen = true;
                break;
            }
            let Some((gk, cand)) = normalize_tweet(t, &inc, is_bookmark) else {
                continue;
            };
            if !groups.contains(&gk) {
                if groups.len() >= limit {
                    break;
                }
                groups.push(gk.clone());
            }
            for r in j_arr(&t["referenced_tweets"])
                .iter()
                .filter(|r| r["type"].as_str() == Some("replied_to"))
            {
                if let Some(p) = j_str(r, "id").and_then(|pid| inc.tweets.get(pid)) {
                    if p["author_id"] == t["author_id"]
                        && p["conversation_id"] == t["conversation_id"]
                    {
                        if let Some(parent_pair) = normalize_tweet(p, &inc, is_bookmark) {
                            items.push(parent_pair);
                        }
                    }
                }
            }
            items.push((gk, cand));
        }
        if hit_seen || groups.len() >= limit || last_next.is_none() {
            break;
        }
        next_tok = last_next.clone();
    }
    Ok((assemble_threads(items, limit), newest, last_next))
}

#[allow(dead_code)]
pub fn parse_x_posts_page(
    raw_json: &str,
    is_bookmark: bool,
    limit: usize,
) -> Result<(Vec<Candidate>, Option<String>, Option<String>)> {
    collect_paged(is_bookmark, limit, None, 1, |_, _| Ok(raw_json.to_string()))
}

pub fn collect_x_bookmarks(
    dir: &Path,
    cid_opt: Option<&str>,
    limit: usize,
    state: &ReaderStateFile,
    base: &str,
) -> Result<(Vec<Candidate>, Option<String>)> {
    if limit == 0 {
        return Ok((Vec::new(), None));
    }
    let tok = ensure_valid_token(dir, cid_opt, base)?;
    let (c, n, _) = collect_paged(true, limit, Some(state), 10, |m, p| {
        x_http_raw(
            "GET",
            &build_bookmarks_url(base, &tok.user_id, m, p),
            Some(&tok.access_token),
            None,
            &[&tok.access_token],
        )
    })?;
    Ok((c, n))
}

pub fn collect_x_timeline(
    dir: &Path,
    cid_opt: Option<&str>,
    since: Option<&str>,
    limit: usize,
    base: &str,
) -> Result<(Vec<Candidate>, Option<String>)> {
    if limit == 0 {
        return Ok((Vec::new(), None));
    }
    let tok = ensure_valid_token(dir, cid_opt, base)?;
    let (c, n, _) = collect_paged(false, limit, None, 10, |m, p| {
        x_http_raw(
            "GET",
            &build_timeline_url(base, &tok.user_id, m, since, p),
            Some(&tok.access_token),
            None,
            &[&tok.access_token],
        )
    })?;
    Ok((c, n))
}

#[cfg(test)]
type XMockFn = std::rc::Rc<dyn Fn(&str, &str, Option<&str>, Option<&str>) -> Result<String>>;

#[cfg(test)]
thread_local! {
    static MOCK_X_HTTP: std::cell::RefCell<Option<XMockFn>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn try_mock_x_http(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    form: Option<&str>,
) -> Option<Result<String>> {
    MOCK_X_HTTP.with(|s| s.borrow().as_ref().map(|f| f(method, url, bearer, form)))
}

#[cfg(test)]
pub fn with_x_http_mock<F, R>(mock_fn: F, f: impl FnOnce() -> R) -> R
where
    F: Fn(&str, &str, Option<&str>, Option<&str>) -> Result<String> + 'static,
{
    struct Reset(Option<XMockFn>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            MOCK_X_HTTP.with(|s| *s.borrow_mut() = prev);
        }
    }
    let prev = MOCK_X_HTTP.with(|s| s.borrow_mut().replace(std::rc::Rc::new(mock_fn)));
    let _g = Reset(prev);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use uuid::Uuid;

    const BOOKMARKS_P1: &str = include_str!("../../tests/fixtures/reader/x_bookmarks_page1.json");
    const BOOKMARKS_P2: &str = include_str!("../../tests/fixtures/reader/x_bookmarks_page2.json");
    const TIMELINE_P1: &str = include_str!("../../tests/fixtures/reader/x_timeline_page1.json");

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("kainote_x_{tag}_{}", Uuid::new_v4()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            // Best-effort cleanup of temporary test directory.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pkce_s256_oauth_urls_callback_parser_and_default_sources_work() {
        // RFC 7636 Appendix B S256 test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_s256_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");

        let auth_url = build_authorize_url(
            "cid_test_123",
            "http://127.0.0.1:54321/callback",
            "state_xyz",
            &challenge,
        );
        assert!(auth_url.starts_with("https://x.com/i/oauth2/authorize?"));
        assert!(auth_url.contains("response_type=code"));
        assert!(auth_url.contains("client_id=cid_test_123"));
        assert!(auth_url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Fcallback"));
        assert!(auth_url.contains("scope=bookmark.read%20tweet.read%20users.read%20offline.access"));
        assert!(auth_url.contains("state=state_xyz"));
        assert!(auth_url.contains(&format!("code_challenge={challenge}")));
        assert!(auth_url.contains("code_challenge_method=S256"));
        assert!(!auth_url.contains(verifier));

        assert_eq!(
            parse_oauth_callback_target("/favicon.ico", "state_xyz").unwrap(),
            None
        );
        assert!(
            parse_oauth_callback_target("/callback?state=wrong&code=abc", "state_xyz").is_err()
        );
        assert!(parse_oauth_callback_target("/callback?error=access_denied", "state_xyz").is_err());
        assert_eq!(
            parse_oauth_callback_target("/callback?state=state_xyz&code=auth_code_99", "state_xyz")
                .unwrap(),
            Some("auth_code_99".into())
        );

        let mut cfg = AppConfig::default();
        let orig_len = cfg.reader.sources.len();
        assert!(ensure_default_x_sources(&mut cfg));
        assert_eq!(cfg.reader.sources.len(), orig_len + 2);
        assert!(!ensure_default_x_sources(&mut cfg));
        let bm = cfg
            .reader
            .sources
            .iter()
            .find(|s| s.kind == ReaderSourceKind::XBookmarks)
            .unwrap();
        assert_eq!(bm.every.as_deref(), Some("1h"));
        assert_eq!(bm.limit, Some(50));
        let tl = cfg
            .reader
            .sources
            .iter()
            .find(|s| s.kind == ReaderSourceKind::XTimeline)
            .unwrap();
        assert_eq!(tl.mode.as_deref(), Some("brief"));
        assert_eq!(tl.limit, Some(50));
    }

    #[test]
    fn token_0600_persistence_logout_secret_redaction_and_auto_refresh() {
        let tmp = TempDir::new("tok");
        assert!(load_x_token(tmp.path()).unwrap().is_none());
        assert!(!x_logout(tmp.path()).unwrap());

        let initial = XTokenFile {
            access_token: "sec_access_old_111".into(),
            refresh_token: "sec_refresh_old_222".into(),
            expires_at_epoch: 1_800_000_120,
            user_id: "4242".into(),
            username: "reader".into(),
            scope: X_SCOPES.into(),
        };
        save_x_token(tmp.path(), &initial).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(x_token_path(tmp.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(load_x_token(tmp.path()).unwrap(), Some(initial));

        let valid = with_x_http_mock(
            |_, _, _, _| panic!("must not refresh when >60s remaining"),
            || ensure_valid_token_at(tmp.path(), Some("cid_1"), DEFAULT_X_API_BASE, 1_800_000_000),
        )
        .unwrap();
        assert_eq!(valid.access_token, "sec_access_old_111");

        let refreshed = with_x_http_mock(
            |method, url, bearer, form| {
                assert_eq!(method, "POST");
                assert_eq!(url, "https://api.x.com/2/oauth2/token");
                assert!(bearer.is_none());
                let body = form.unwrap();
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=sec_refresh_old_222"));
                assert!(body.contains("client_id=cid_1"));
                Ok(r#"{"access_token":"sec_access_new_333","refresh_token":"sec_refresh_new_444","expires_in":7200,"scope":"bookmark.read tweet.read users.read offline.access"}"#.into())
            },
            || ensure_valid_token_at(tmp.path(), Some("cid_1"), DEFAULT_X_API_BASE, 1_800_000_070),
        )
        .unwrap();
        assert_eq!(refreshed.access_token, "sec_access_new_333");
        assert_eq!(refreshed.refresh_token, "sec_refresh_new_444");
        assert_eq!(refreshed.expires_at_epoch, 1_800_007_270);
        assert_eq!(load_x_token(tmp.path()).unwrap(), Some(refreshed));

        let err = with_x_http_mock(
            |_, _, _, _| {
                bail!("upstream echoed sec_access_new_333 and sec_refresh_new_444 in error")
            },
            || ensure_valid_token_at(tmp.path(), Some("cid_1"), DEFAULT_X_API_BASE, 1_800_007_250),
        )
        .unwrap_err();
        let err_msg = format!("{err:#}");
        assert!(!err_msg.contains("sec_access_new_333"));
        assert!(!err_msg.contains("sec_refresh_new_444"));
        assert!(err_msg.contains("[REDACTED]"));

        assert!(x_logout(tmp.path()).unwrap());
        assert!(!x_token_path(tmp.path()).exists());
    }

    #[test]
    fn bookmarks_parser_joins_threads_expands_note_and_quote_paginates_and_stops_on_seen() {
        let (p1_cands, newest, next_tok) = parse_x_posts_page(BOOKMARKS_P1, true, 50).unwrap();
        assert_eq!(next_tok.as_deref(), Some("b26v89c19zqg8o3fpytm9p2"));
        assert_eq!(newest.as_deref(), Some("18203"));
        assert_eq!(p1_cands.len(), 2);

        let thread = &p1_cands[0];
        assert_eq!(thread.key, "x:18201");
        assert_eq!(thread.source, "X BOOKMARK");
        assert!(thread.skip_triage);
        assert_eq!(thread.author.as_deref(), Some("@janedoe_writes"));
        assert_eq!(
            thread.url.as_deref(),
            Some("https://x.com/janedoe_writes/status/18201")
        );
        let idx1 = thread.text.find("1/2 Notes on scheduling").unwrap();
        let idx2 = thread.text.find("2/2 Tiered compaction").unwrap();
        assert!(idx1 < idx2);
        assert!(thread.text.contains("7 ms & kept write amp"));
        assert!(!thread.text.contains("t.co/"));
        assert_eq!(
            thread.links,
            vec!["https://blog.example.com/blog/2026/12/tiered-lsm.html"]
        );
        assert_eq!(thread.media.len(), 1);
        assert_eq!(
            thread.media[0].url,
            "https://pbs.twimg.com/media/lsm_latency_chart.png"
        );

        let note = &p1_cands[1];
        assert_eq!(note.key, "x:18203");
        assert!(note.text.contains("50,000 disk reorderings per minute"));
        assert_eq!(
            note.links,
            vec!["https://notes.example.org/2026-dst-storage.html"]
        );

        let tmp = TempDir::new("bm_collect");
        save_x_token(
            tmp.path(),
            &XTokenFile {
                access_token: "bm_tok_secret".into(),
                refresh_token: "bm_ref".into(),
                expires_at_epoch: Utc::now().timestamp() + 3600,
                user_id: "99".into(),
                username: "reader".into(),
                scope: X_SCOPES.into(),
            },
        )
        .unwrap();

        let state = ReaderStateFile::default();
        let calls = std::rc::Rc::new(Cell::new(0usize));
        let calls_m = std::rc::Rc::clone(&calls);
        let (all_cands, _) = with_x_http_mock(
            move |method, url, bearer, _| {
                assert_eq!(method, "GET");
                assert_eq!(bearer, Some("bm_tok_secret"));
                let n = calls_m.get();
                calls_m.set(n + 1);
                if n == 0 {
                    assert!(url.contains("/2/users/99/bookmarks?max_results=50"));
                    assert!(!url.contains("pagination_token="));
                    Ok(BOOKMARKS_P1.to_string())
                } else {
                    assert!(url.contains("pagination_token=b26v89c19zqg8o3fpytm9p2"));
                    Ok(BOOKMARKS_P2.to_string())
                }
            },
            || collect_x_bookmarks(tmp.path(), None, 50, &state, DEFAULT_X_API_BASE),
        )
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(all_cands.len(), 4);
        let quoted = &all_cands[2];
        assert_eq!(quoted.key, "x:18190");
        assert!(quoted
            .text
            .contains("> @sam_placeholder: Benchmarked local-first B-tree sync"));
        assert_eq!(
            quoted.links,
            vec!["https://sam.example.net/2026/12/crdt-b-trees.html"]
        );
        assert_eq!(quoted.media.len(), 2);
        assert_eq!(
            quoted.media[0].url,
            "https://pbs.twimg.com/ext_tw_video_thumb/split_trace.jpg"
        );
        assert_eq!(
            quoted.media[1].url,
            "https://pbs.twimg.com/media/crdt_btree_nodes.png"
        );

        let limit_calls = std::rc::Rc::new(Cell::new(0usize));
        let lc_m = std::rc::Rc::clone(&limit_calls);
        let (capped, _) = with_x_http_mock(
            move |_, url, _, _| {
                lc_m.set(lc_m.get() + 1);
                assert!(url.contains("max_results=2"));
                Ok(BOOKMARKS_P1.to_string())
            },
            || collect_x_bookmarks(tmp.path(), None, 2, &state, DEFAULT_X_API_BASE),
        )
        .unwrap();
        assert_eq!(limit_calls.get(), 1);
        assert_eq!(capped.len(), 2);

        let mut state_seen = ReaderStateFile::default();
        state_seen.mark_seen("x:18203".into(), 1_800_000_000);
        let (stopped, _) = with_x_http_mock(
            |_, url, _, _| {
                assert!(!url.contains("pagination_token="));
                Ok(BOOKMARKS_P1.to_string())
            },
            || collect_x_bookmarks(tmp.path(), None, 50, &state_seen, DEFAULT_X_API_BASE),
        )
        .unwrap();
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].key, "x:18201");
    }

    #[test]
    fn timeline_collector_sends_since_id_updates_newest_id_and_caps_limit() {
        let tmp = TempDir::new("tl_collect");
        save_x_token(
            tmp.path(),
            &XTokenFile {
                access_token: "tl_tok".into(),
                refresh_token: "tl_ref".into(),
                expires_at_epoch: Utc::now().timestamp() + 3600,
                user_id: "77".into(),
                username: "reader".into(),
                scope: X_SCOPES.into(),
            },
        )
        .unwrap();

        let (cands, newest) = with_x_http_mock(
            |method, url, bearer, _| {
                assert_eq!(method, "GET");
                assert_eq!(bearer, Some("tl_tok"));
                assert!(url.contains("/2/users/77/timelines/reverse_chronological?max_results=3"));
                assert!(url.contains("since_id=19000"));
                Ok(TIMELINE_P1.to_string())
            },
            || collect_x_timeline(tmp.path(), None, Some("19000"), 3, DEFAULT_X_API_BASE),
        )
        .unwrap();

        assert_eq!(newest.as_deref(), Some("19104"));
        assert_eq!(cands.len(), 3);
        assert!(cands
            .iter()
            .all(|c| c.source == "X TIMELINE" && !c.skip_triage));
    }
}

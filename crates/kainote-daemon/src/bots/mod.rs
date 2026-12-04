#[cfg(test)]
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::rc::Rc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::proc::ProcSpec;

const USER_AGENT: &str = concat!("kainote/", env!("CARGO_PKG_VERSION"));
const CLI_MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;
const HTTP_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

pub type PngBytes = Vec<u8>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotKind {
    Cli,
    Anthropic,
    Xai,
    Openai,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchTool {
    X,
    Web,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchScope {
    pub x: bool,
    pub web: bool,
}

pub fn default_bot_timeout() -> String {
    "180s".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotConfig {
    pub kind: BotKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub search: Vec<SearchTool>,
    #[serde(default = "default_bot_timeout")]
    pub timeout: String,
}

pub struct BotRequest<'a> {
    pub system: &'a str,
    pub prompt: &'a str,
    pub images: &'a [PngBytes],
    pub search: Option<SearchScope>,
    pub max_output_tokens: u32,
}

#[cfg(test)]
type MockFn = Rc<dyn Fn(&BotConfig, &BotRequest<'_>) -> Result<String>>;

#[cfg(test)]
thread_local! {
    static MOCK_COMPLETE: RefCell<Option<MockFn>> = RefCell::new(None);
}

#[cfg(test)]
struct MockResetGuard(Option<MockFn>);

#[cfg(test)]
impl Drop for MockResetGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        MOCK_COMPLETE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

#[cfg(test)]
pub fn with_mock<F, R>(mock_fn: F, f: impl FnOnce() -> R) -> R
where
    F: Fn(&BotConfig, &BotRequest<'_>) -> Result<String> + 'static,
{
    let prev = MOCK_COMPLETE.with(|slot| slot.borrow_mut().replace(Rc::new(mock_fn)));
    let _guard = MockResetGuard(prev);
    f()
}

pub fn parse_duration(s: &str) -> Result<Duration> {
    let raw = s.trim();
    if raw.is_empty() {
        bail!("duration string is empty");
    }
    let (num_str, scale_ms) = if let Some(n) = raw.strip_suffix("ms") {
        (n, 1u64)
    } else if let Some(n) = raw.strip_suffix('s') {
        (n, 1_000u64)
    } else if let Some(n) = raw.strip_suffix('m') {
        (n, 60_000u64)
    } else if let Some(n) = raw.strip_suffix('h') {
        (n, 3_600_000u64)
    } else {
        bail!("invalid duration `{raw}` (expected suffix ms, s, m, or h)");
    };
    let value: u64 = num_str
        .trim()
        .parse()
        .with_context(|| format!("invalid numeric duration in `{raw}`"))?;
    let total_ms = value
        .checked_mul(scale_ms)
        .filter(|&ms| ms > 0)
        .with_context(|| format!("duration `{raw}` must be greater than zero"))?;
    Ok(Duration::from_millis(total_ms))
}

pub fn resolve_api_key(spec: &str) -> Result<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("api_key is empty");
    }
    if let Some(var_raw) = trimmed.strip_prefix("env:") {
        let var_name = var_raw.trim();
        if var_name.is_empty() {
            bail!("api_key `env:` specifier is missing an environment variable name");
        }
        let val = std::env::var(var_name)
            .with_context(|| format!("environment variable `{var_name}` is not set"))?;
        let clean = val.trim();
        if clean.is_empty() {
            bail!("environment variable `{var_name}` is empty");
        }
        return Ok(clean.to_string());
    }
    Ok(trimmed.to_string())
}

pub fn complete(bot: &BotConfig, req: &BotRequest<'_>) -> Result<String> {
    #[cfg(test)]
    if let Some(mock) = MOCK_COMPLETE.with(|slot| slot.borrow().clone()) {
        return mock(bot, req);
    }

    let timeout = parse_duration(&bot.timeout).context("invalid bot timeout")?;
    match bot.kind {
        BotKind::Cli => complete_cli(bot, req, timeout),
        BotKind::Anthropic => complete_anthropic(bot, req, timeout),
        BotKind::Xai => complete_xai(bot, req, timeout),
        BotKind::Openai => complete_openai(bot, req, timeout),
    }
}

fn required_model(bot: &BotConfig, provider: &str) -> Result<String> {
    bot.model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .with_context(|| format!("{provider} bot requires a non-empty `model`"))
}

fn required_key(bot: &BotConfig, provider: &str) -> Result<String> {
    let spec = bot
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .with_context(|| format!("{provider} bot requires `api_key`"))?;
    resolve_api_key(spec)
}

fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(sec) => text.replace(sec, "[REDACTED]"),
        None => text.to_string(),
    }
}

fn normalize_v1_endpoint(
    base_opt: Option<&str>,
    default_base: &str,
    suffix_after_v1: &str,
) -> String {
    let base = base_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_base)
        .trim_end_matches('/');
    let has_path = base
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'));
    if let Some(stripped) = base.strip_suffix("/v1") {
        format!("{stripped}/v1{suffix_after_v1}")
    } else if !has_path {
        format!("{base}/v1{suffix_after_v1}")
    } else {
        format!("{base}{suffix_after_v1}")
    }
}

fn post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout: Duration,
    secret: Option<&str>,
) -> Result<Value> {
    if (!url.starts_with("https://") && !url.starts_with("http://"))
        || url.contains('?')
        || url.contains('@')
    {
        bail!("invalid bot endpoint URL");
    }
    let payload = serde_json::to_vec(body).context("failed serializing bot request JSON")?;
    let cfg = ureq::config::Config::builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(cfg);

    let mut req_builder = agent.post(url).header("content-type", "application/json");
    for &(k, v) in headers {
        req_builder = req_builder.header(k, v);
    }

    let resp = req_builder.send(&payload[..]).map_err(|e| {
        anyhow::anyhow!(
            "HTTP POST {url} failed: {}",
            redact_secret(&e.to_string(), secret)
        )
    })?;

    let status = resp.status().as_u16();
    let raw_bytes = resp
        .into_body()
        .into_with_config()
        .limit(HTTP_MAX_BODY_BYTES)
        .read_to_vec()
        .map_err(|e| {
            anyhow::anyhow!(
                "failed reading response body from {url}: {}",
                redact_secret(&e.to_string(), secret)
            )
        })?;

    if !(200..300).contains(&status) {
        let raw_text = String::from_utf8_lossy(&raw_bytes);
        let parsed_msg = serde_json::from_slice::<Value>(&raw_bytes)
            .ok()
            .and_then(|v| {
                v["error"]["message"]
                    .as_str()
                    .or_else(|| v["error"].as_str())
                    .or_else(|| v["message"].as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| raw_text.chars().take(300).collect());
        bail!(
            "HTTP {status} from {url}: {}",
            redact_secret(parsed_msg.trim(), secret)
        );
    }

    serde_json::from_slice::<Value>(&raw_bytes).map_err(|e| {
        anyhow::anyhow!(
            "invalid JSON response from {url}: {}",
            redact_secret(&e.to_string(), secret)
        )
    })
}

// Official docs: https://docs.anthropic.com/en/api/messages
// Web search tool: https://docs.anthropic.com/en/docs/agents-and-tools/tool-use/web-search-tool
fn complete_anthropic(bot: &BotConfig, req: &BotRequest<'_>, timeout: Duration) -> Result<String> {
    let model = required_model(bot, "anthropic")?;
    let key = required_key(bot, "anthropic")?;
    let base = bot
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://api.anthropic.com")
        .trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let url = format!("{root}/v1/messages");

    let mut content_blocks = Vec::with_capacity(req.images.len() + 1);
    for img in req.images {
        let b64 = base64::engine::general_purpose::STANDARD.encode(img);
        content_blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": b64,
            }
        }));
    }
    content_blocks.push(json!({
        "type": "text",
        "text": req.prompt,
    }));

    let mut body = json!({
        "model": model,
        "max_tokens": req.max_output_tokens,
        "messages": [{"role": "user", "content": content_blocks}],
    });
    if !req.system.trim().is_empty() {
        body["system"] = json!(req.system);
    }
    if let Some(scope) = req.search {
        if scope.web && bot.search.contains(&SearchTool::Web) {
            body["tools"] = json!([{
                "type": "web_search_20250305",
                "name": "web_search",
                "max_uses": 5,
            }]);
        }
    }

    let headers = [
        ("x-api-key", key.as_str()),
        ("anthropic-version", "2023-06-01"),
    ];
    let val = post_json(&url, &headers, &body, timeout, Some(&key))?;
    let joined: String = val["content"]
        .as_array()
        .context("Anthropic response missing `content` array")?
        .iter()
        .filter(|item| item["type"].as_str() == Some("text"))
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        bail!("Anthropic response contained no text content");
    }
    Ok(trimmed.to_string())
}

// Official docs: https://docs.x.ai/docs/api-reference#create-new-response
// Live/agentic search tools: https://docs.x.ai/docs/guides/live-search
fn complete_xai(bot: &BotConfig, req: &BotRequest<'_>, timeout: Duration) -> Result<String> {
    let model = required_model(bot, "xai")?;
    let key = required_key(bot, "xai")?;
    let url = normalize_v1_endpoint(bot.base_url.as_deref(), "https://api.x.ai/v1", "/responses");

    let mut input_msgs = Vec::with_capacity(2);
    if !req.system.trim().is_empty() {
        input_msgs.push(json!({"role": "system", "content": req.system}));
    }
    if req.images.is_empty() {
        input_msgs.push(json!({"role": "user", "content": req.prompt}));
    } else {
        let mut parts = Vec::with_capacity(req.images.len() + 1);
        for img in req.images {
            let b64 = base64::engine::general_purpose::STANDARD.encode(img);
            parts.push(json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{b64}"),
            }));
        }
        parts.push(json!({"type": "input_text", "text": req.prompt}));
        input_msgs.push(json!({"role": "user", "content": parts}));
    }

    let mut body = json!({
        "model": model,
        "store": false,
        "max_output_tokens": req.max_output_tokens,
        "input": input_msgs,
    });
    if let Some(scope) = req.search {
        let mut tools = Vec::new();
        if scope.x && bot.search.contains(&SearchTool::X) {
            tools.push(json!({"type": "x_search"}));
        }
        if scope.web && bot.search.contains(&SearchTool::Web) {
            tools.push(json!({"type": "web_search"}));
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
    }

    let auth = format!("Bearer {key}");
    let val = post_json(
        &url,
        &[("authorization", &auth)],
        &body,
        timeout,
        Some(&key),
    )?;

    let mut pieces = Vec::new();
    if let Some(arr) = val["output"].as_array() {
        for item in arr {
            if item["type"].as_str() == Some("message") {
                if let Some(content) = item["content"].as_array() {
                    for block in content {
                        if matches!(block["type"].as_str(), Some("output_text" | "text")) {
                            if let Some(t) = block["text"].as_str() {
                                pieces.push(t);
                            }
                        }
                    }
                }
            }
        }
    }
    let joined = if !pieces.is_empty() {
        pieces.join("")
    } else {
        val["output_text"].as_str().unwrap_or("").to_string()
    };
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        bail!("xAI response contained no output text");
    }
    Ok(trimmed.to_string())
}

// Official docs: https://platform.openai.com/docs/api-reference/chat/create
fn complete_openai(bot: &BotConfig, req: &BotRequest<'_>, timeout: Duration) -> Result<String> {
    let model = required_model(bot, "openai")?;
    let key_opt = match bot
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(spec) => Some(resolve_api_key(spec)?),
        None => None,
    };
    let url = normalize_v1_endpoint(
        bot.base_url.as_deref(),
        "https://api.openai.com/v1",
        "/chat/completions",
    );

    let mut messages = Vec::with_capacity(2);
    if !req.system.trim().is_empty() {
        messages.push(json!({"role": "system", "content": req.system}));
    }
    if req.images.is_empty() {
        messages.push(json!({"role": "user", "content": req.prompt}));
    } else {
        let mut parts = Vec::with_capacity(req.images.len() + 1);
        for img in req.images {
            let b64 = base64::engine::general_purpose::STANDARD.encode(img);
            parts.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:image/png;base64,{b64}")},
            }));
        }
        parts.push(json!({"type": "text", "text": req.prompt}));
        messages.push(json!({"role": "user", "content": parts}));
    }

    let body = json!({
        "model": model,
        "max_tokens": req.max_output_tokens,
        "messages": messages,
    });

    let auth_hdr = key_opt.as_ref().map(|k| format!("Bearer {k}"));
    let mut headers = Vec::new();
    if let Some(ref auth) = auth_hdr {
        headers.push(("authorization", auth.as_str()));
    }

    let val = post_json(&url, &headers, &body, timeout, key_opt.as_deref())?;
    let content = &val["choices"][0]["message"]["content"];
    let text = if let Some(s) = content.as_str() {
        s.to_string()
    } else if let Some(arr) = content.as_array() {
        arr.iter()
            .filter(|item| item["type"].as_str() == Some("text"))
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    } else {
        String::new()
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("OpenAI-compatible response missing message content");
    }
    Ok(trimmed.to_string())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        // Best-effort cleanup of ephemeral CLI sandbox directory when request finishes.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn complete_cli(bot: &BotConfig, req: &BotRequest<'_>, timeout: Duration) -> Result<String> {
    let Some(program) = bot
        .command
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        bail!("cli bot requires a non-empty `command` array");
    };

    let raw_dir = std::env::temp_dir().join(format!("kainote_bot_cli_{}", Uuid::new_v4()));
    fs::create_dir_all(&raw_dir)
        .with_context(|| format!("failed creating temp dir {}", raw_dir.display()))?;
    let temp_dir = fs::canonicalize(&raw_dir).unwrap_or(raw_dir);
    let _dir_guard = TempDirGuard(temp_dir.clone());

    let combined_prompt = if req.system.trim().is_empty() {
        req.prompt.to_string()
    } else {
        format!("{}\n\n{}", req.system.trim(), req.prompt)
    };

    let is_claude_stream = !req.images.is_empty()
        && Path::new(program).file_name() == Some("claude".as_ref())
        && !bot.command.iter().any(|a| a == "--input-format");

    if is_claude_stream {
        let mut owned_args: Vec<String> = bot.command[1..].to_vec();
        if !owned_args.iter().any(|a| a == "--verbose") {
            owned_args.push("--verbose".into());
        }
        owned_args.push("--input-format".into());
        owned_args.push("stream-json".into());
        if !owned_args.iter().any(|a| a == "--output-format") {
            owned_args.push("--output-format".into());
            owned_args.push("stream-json".into());
        }
        let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();

        let mut content = Vec::with_capacity(req.images.len() + 1);
        for img in req.images {
            let b64 = base64::engine::general_purpose::STANDARD.encode(img);
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": b64,
                }
            }));
        }
        content.push(json!({"type": "text", "text": combined_prompt}));
        let line = format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "user",
                "message": {"role": "user", "content": content}
            }))?
        );

        let spec = ProcSpec {
            program,
            args: &arg_refs,
            cwd: Some(&temp_dir),
            clear_env: false,
            env: &[],
        };
        let out = crate::proc::run(&spec, line.as_bytes(), timeout, CLI_MAX_STDOUT_BYTES)?;
        ensure_cli_success(program, &out)?;
        let stdout = String::from_utf8(out.stdout).context("claude CLI stdout is not UTF-8")?;
        return parse_claude_stream_json(&stdout);
    }

    let mut env_owned: Vec<(String, String)> = Vec::new();
    for (idx, img) in req.images.iter().enumerate() {
        let img_path = temp_dir.join(format!("image_{idx}.png"));
        fs::write(&img_path, img)
            .with_context(|| format!("failed writing {}", img_path.display()))?;
        let path_str = img_path
            .to_str()
            .context("temp image path is not valid UTF-8")?
            .to_string();
        if idx == 0 {
            env_owned.push(("KAINOTE_CROP_PATH".into(), path_str.clone()));
        }
        env_owned.push((format!("KAINOTE_IMAGE_{idx}"), path_str));
    }

    let arg_refs: Vec<&str> = bot.command[1..].iter().map(String::as_str).collect();
    let env_refs: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let spec = ProcSpec {
        program,
        args: &arg_refs,
        cwd: Some(&temp_dir),
        clear_env: false,
        env: &env_refs,
    };
    let out = crate::proc::run(
        &spec,
        combined_prompt.as_bytes(),
        timeout,
        CLI_MAX_STDOUT_BYTES,
    )?;
    ensure_cli_success(program, &out)?;
    let stdout = String::from_utf8(out.stdout).context("CLI bot stdout is not valid UTF-8")?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        bail!("CLI bot `{program}` produced empty stdout");
    }
    Ok(trimmed.to_string())
}

fn ensure_cli_success(program: &str, out: &crate::proc::ProcOutput) -> Result<()> {
    if !out.success {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let status_desc = out
            .code
            .map(|c| format!("exit code {c}"))
            .unwrap_or_else(|| "signal".into());
        bail!(
            "CLI bot `{program}` failed ({status_desc}): {}",
            stderr.trim()
        );
    }
    Ok(())
}

fn parse_claude_stream_json(stdout: &str) -> Result<String> {
    let mut assistant_chunks: Vec<String> = Vec::new();
    let mut final_result: Option<String> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value =
            serde_json::from_str(trimmed).context("invalid JSON line in claude stream-json")?;
        match val["type"].as_str() {
            Some("assistant") => {
                if let Some(arr) = val["message"]["content"].as_array() {
                    for block in arr {
                        if block["type"].as_str() == Some("text") {
                            if let Some(t) = block["text"].as_str() {
                                assistant_chunks.push(t.to_string());
                            }
                        }
                    }
                }
            }
            Some("result") => {
                if val["is_error"].as_bool() == Some(true) {
                    let msg = val["result"].as_str().unwrap_or("claude reported an error");
                    bail!("claude stream-json error: {msg}");
                }
                if let Some(r) = val["result"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    final_result = Some(r.to_string());
                }
            }
            _ => {}
        }
    }

    if let Some(res) = final_result {
        return Ok(res);
    }
    let joined = assistant_chunks.join("");
    let clean = joined.trim();
    if clean.is_empty() {
        bail!("claude stream-json output contained no assistant text");
    }
    Ok(clean.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    const ANTHROPIC_FIXTURE: &str =
        include_str!("../../tests/fixtures/bots/anthropic_message.json");
    const XAI_FIXTURE: &str = include_str!("../../tests/fixtures/bots/xai_response.json");
    const OPENAI_FIXTURE: &str = include_str!("../../tests/fixtures/bots/openai_chat.json");

    struct CapturedHttp {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    fn spawn_fixture_server(
        status: u16,
        resp_body: &str,
    ) -> (String, thread::JoinHandle<CapturedHttp>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let body_bytes = resp_body.as_bytes().to_vec();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let parts: Vec<&str> = req_line.split_whitespace().collect();
            let method = parts.first().copied().unwrap_or("").to_string();
            let target = parts.get(1).copied().unwrap_or("").to_string();

            let mut headers = HashMap::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                if n == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if key == "content-length" {
                        content_len = val.parse().unwrap_or(0);
                    }
                    headers.insert(key, val);
                }
            }

            let mut raw_body = vec![0u8; content_len];
            reader.read_exact(&mut raw_body).unwrap();
            let parsed_body: Value = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);

            let reason = if status == 200 { "OK" } else { "Error" };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body_bytes).unwrap();
            stream.flush().unwrap();

            CapturedHttp {
                method,
                target,
                headers,
                body: parsed_body,
            }
        });
        (base_url, handle)
    }

    #[test]
    fn duration_and_api_key_helpers_validate_inputs() {
        assert_eq!(parse_duration("150ms").unwrap(), Duration::from_millis(150));
        assert_eq!(parse_duration("180s").unwrap(), Duration::from_secs(180));
        assert_eq!(parse_duration("3m").unwrap(), Duration::from_secs(180));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("45").is_err());

        assert_eq!(resolve_api_key(" literal-token ").unwrap(), "literal-token");
        assert!(resolve_api_key("   ").is_err());
        assert!(resolve_api_key("env:").is_err());
        assert!(resolve_api_key("env:KAINOTE_DEFINITELY_UNSET_VAR_99182").is_err());
    }

    #[test]
    fn anthropic_builds_vision_and_search_requests_and_joins_text_blocks() {
        // 1. Without search (`req.search == None`), `tools` MUST be omitted even when bot allows Web search
        let (base1, h1) = spawn_fixture_server(200, ANTHROPIC_FIXTURE);
        let bot1 = BotConfig {
            kind: BotKind::Anthropic,
            command: Vec::new(),
            base_url: Some(format!("{base1}/v1/")),
            model: Some("claude-sonnet-4-5".into()),
            api_key: Some("anth-secret-123".into()),
            search: vec![SearchTool::Web],
            timeout: "5s".into(),
        };
        let png = b"\x89PNG-fake".to_vec();
        let out1 = complete(
            &bot1,
            &BotRequest {
                system: "",
                prompt: "Explain leveled compaction.",
                images: std::slice::from_ref(&png),
                search: None,
                max_output_tokens: 300,
            },
        )
        .unwrap();
        let cap1 = h1.join().unwrap();
        assert_eq!(cap1.method, "POST");
        assert_eq!(cap1.target, "/v1/messages");
        assert!(!cap1.target.contains("anth-secret-123"));
        assert_eq!(
            cap1.headers.get("x-api-key").map(String::as_str),
            Some("anth-secret-123")
        );
        assert_eq!(
            cap1.headers.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
        assert!(cap1.body.get("system").is_none());
        assert!(cap1.body.get("tools").is_none());
        assert_eq!(cap1.body["max_tokens"], 300);
        assert_eq!(cap1.body["messages"][0]["content"][0]["type"], "image");
        assert_eq!(
            cap1.body["messages"][0]["content"][1]["text"],
            "Explain leveled compaction."
        );
        assert!(out1.starts_with("Q: Space amplification in leveled compaction?"));
        assert!(out1.contains("A: Leveled compaction bounds space amplification near 1.11x"));

        // 2. With `search == Some(web: true)`, `web_search_20250305` tool and `system` are sent
        let (base2, h2) = spawn_fixture_server(200, ANTHROPIC_FIXTURE);
        let bot2 = BotConfig {
            base_url: Some(base2),
            ..bot1
        };
        let out2 = complete(
            &bot2,
            &BotRequest {
                system: "Be concise.",
                prompt: "Search latest RocksDB notes.",
                images: &[],
                search: Some(SearchScope { x: true, web: true }),
                max_output_tokens: 500,
            },
        )
        .unwrap();
        assert!(!out2.is_empty());
        let cap2 = h2.join().unwrap();
        assert_eq!(cap2.target, "/v1/messages");
        assert_eq!(cap2.body["system"], "Be concise.");
        assert_eq!(cap2.body["tools"][0]["type"], "web_search_20250305");
        assert_eq!(cap2.body["tools"][0]["name"], "web_search");
    }

    #[test]
    fn xai_normalizes_responses_url_scopes_tools_and_parses_output() {
        // 1. Bare host base_url + vision image + no search -> `/v1/responses`, no `tools`
        let (base1, h1) = spawn_fixture_server(200, XAI_FIXTURE);
        let bot1 = BotConfig {
            kind: BotKind::Xai,
            command: Vec::new(),
            base_url: Some(base1),
            model: Some("grok-4".into()),
            api_key: Some("xai-secret-456".into()),
            search: vec![SearchTool::X, SearchTool::Web],
            timeout: "5s".into(),
        };
        let png = b"png-bytes".to_vec();
        let out1 = complete(
            &bot1,
            &BotRequest {
                system: "Editor role.",
                prompt: "Inspect diagram.",
                images: std::slice::from_ref(&png),
                search: None,
                max_output_tokens: 400,
            },
        )
        .unwrap();
        let cap1 = h1.join().unwrap();
        assert_eq!(cap1.target, "/v1/responses");
        assert!(!cap1.target.contains("xai-secret-456"));
        assert_eq!(
            cap1.headers.get("authorization").map(String::as_str),
            Some("Bearer xai-secret-456")
        );
        assert_eq!(cap1.body["store"], false);
        assert_eq!(cap1.body["max_output_tokens"], 400);
        assert!(cap1.body.get("tools").is_none());
        assert_eq!(cap1.body["input"][0]["role"], "system");
        assert_eq!(cap1.body["input"][1]["content"][0]["type"], "input_image");
        assert!(cap1.body["input"][1]["content"][0]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert_eq!(cap1.body["input"][1]["content"][1]["type"], "input_text");
        assert!(out1.contains("Seeding network and disk scheduling"));

        // 2. `/v1` base_url + `search: Some(x: true, web: true)` -> includes both tools
        let (base2, h2) = spawn_fixture_server(200, XAI_FIXTURE);
        let bot2 = BotConfig {
            base_url: Some(format!("{base2}/v1")),
            ..bot1
        };
        let out2 = complete(
            &bot2,
            &BotRequest {
                system: "",
                prompt: "Find LSM compaction threads.",
                images: &[],
                search: Some(SearchScope { x: true, web: true }),
                max_output_tokens: 600,
            },
        )
        .unwrap();
        assert!(!out2.is_empty());
        let cap2 = h2.join().unwrap();
        assert_eq!(cap2.target, "/v1/responses");
        assert_eq!(
            cap2.body["input"][0]["content"],
            "Find LSM compaction threads."
        );
        assert_eq!(
            cap2.body["tools"],
            json!([{"type": "x_search"}, {"type": "web_search"}])
        );
    }

    #[test]
    fn openai_supports_bearer_vision_and_keyless_local_endpoints() {
        // 1. Keyed vision request (e.g. Gemini compat / OpenRouter)
        let (base1, h1) = spawn_fixture_server(200, OPENAI_FIXTURE);
        let bot1 = BotConfig {
            kind: BotKind::Openai,
            command: Vec::new(),
            base_url: Some(format!("{base1}/v1beta/openai/")),
            model: Some("gemini-2.5-flash".into()),
            api_key: Some("oai-secret-789".into()),
            search: vec![SearchTool::Web],
            timeout: "5s".into(),
        };
        let png = b"crop".to_vec();
        let out1 = complete(
            &bot1,
            &BotRequest {
                system: "System hint.",
                prompt: "Compare fence pointers and Bloom filters.",
                images: std::slice::from_ref(&png),
                search: Some(SearchScope { x: true, web: true }),
                max_output_tokens: 250,
            },
        )
        .unwrap();
        let cap1 = h1.join().unwrap();
        assert_eq!(cap1.target, "/v1beta/openai/chat/completions");
        assert!(!cap1.target.contains("key="));
        assert!(!cap1.target.contains("oai-secret-789"));
        assert_eq!(
            cap1.headers.get("authorization").map(String::as_str),
            Some("Bearer oai-secret-789")
        );
        assert!(cap1.body.get("tools").is_none());
        assert_eq!(cap1.body["messages"][1]["content"][0]["type"], "image_url");
        assert!(out1.contains("Fence pointers narrow the SSTable block range"));

        // 2. Keyless local endpoint (e.g. Ollama) omits Authorization header cleanly
        let (base2, h2) = spawn_fixture_server(200, OPENAI_FIXTURE);
        let bot2 = BotConfig {
            base_url: Some(format!("{base2}/v1")),
            api_key: None,
            ..bot1
        };
        let out2 = complete(
            &bot2,
            &BotRequest {
                system: "",
                prompt: "Local ask.",
                images: &[],
                search: None,
                max_output_tokens: 128,
            },
        )
        .unwrap();
        assert!(!out2.is_empty());
        let cap2 = h2.join().unwrap();
        assert_eq!(cap2.target, "/v1/chat/completions");
        assert!(!cap2.headers.contains_key("authorization"));
    }

    #[test]
    fn cli_bot_handles_text_images_claude_stream_json_and_timeout() {
        // 1. Generic CLI with images runs in empty temp dir and cleans up
        let bot_generic = BotConfig {
            kind: BotKind::Cli,
            command: vec![
                "sh".into(),
                "-c".into(),
                "pwd; ls -1; cat \"$KAINOTE_IMAGE_0\"; printf '\\n'; cat".into(),
            ],
            base_url: None,
            model: None,
            api_key: None,
            search: Vec::new(),
            timeout: "5s".into(),
        };
        let img = b"PNGDATA".to_vec();
        let out = complete(
            &bot_generic,
            &BotRequest {
                system: "SYS",
                prompt: "USR",
                images: std::slice::from_ref(&img),
                search: None,
                max_output_tokens: 100,
            },
        )
        .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        let ran_dir = lines[0];
        assert!(ran_dir.contains("kainote_bot_cli_"));
        assert_eq!(lines[1], "image_0.png");
        assert_eq!(lines[2], "PNGDATA");
        assert_eq!(lines[3], "SYS");
        assert_eq!(lines[5], "USR");
        assert!(
            !Path::new(ran_dir).exists(),
            "CLI temp dir must be cleaned up"
        );

        // 2. Binary named `claude` with images uses `stream-json` with ZERO files in temp dir
        let bin_dir = std::env::temp_dir().join(format!("kainote_fake_claude_{}", Uuid::new_v4()));
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        let script = "#!/bin/sh\n\
            if [ -n \"$(ls -A)\" ]; then echo 'temp dir not empty' >&2; exit 2; fi\n\
            case \"$*\" in *\"--input-format stream-json\"*\"--output-format stream-json\"*) ;; *) echo \"missing flags: $*\" >&2; exit 3;; esac\n\
            read -r line\n\
            case \"$line\" in *'\"media_type\":\"image/png\"'*) ;; *) echo \"missing image block\" >&2; exit 4;; esac\n\
            printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Q: Margin?\\nA: Stream vision works.\"}]}}'\n\
            printf '%s\\n' '{\"type\":\"result\",\"is_error\":false,\"result\":\"Q: Margin?\\nA: Stream vision works.\"}'\n";
        fs::write(&fake_claude, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bot_claude = BotConfig {
            kind: BotKind::Cli,
            command: vec![
                fake_claude.display().to_string(),
                "-p".into(),
                "--tools".into(),
                "".into(),
                "--no-session-persistence".into(),
            ],
            base_url: None,
            model: None,
            api_key: None,
            search: Vec::new(),
            timeout: "5s".into(),
        };
        let stream_out = complete(
            &bot_claude,
            &BotRequest {
                system: "",
                prompt: "Read red ink.",
                images: std::slice::from_ref(&img),
                search: None,
                max_output_tokens: 200,
            },
        )
        .unwrap();
        assert_eq!(stream_out, "Q: Margin?\nA: Stream vision works.");
        // Best-effort cleanup of fake claude script directory.
        let _ = fs::remove_dir_all(&bin_dir);

        // 3. CLI timeout kills sleeping child promptly and returns Err
        let bot_slow = BotConfig {
            kind: BotKind::Cli,
            command: vec!["sh".into(), "-c".into(), "sleep 10".into()],
            base_url: None,
            model: None,
            api_key: None,
            search: Vec::new(),
            timeout: "150ms".into(),
        };
        let t0 = Instant::now();
        let err = complete(
            &bot_slow,
            &BotRequest {
                system: "",
                prompt: "hi",
                images: &[],
                search: None,
                max_output_tokens: 64,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err:#}"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn http_and_cli_failures_return_redacted_err_never_reply_text() {
        // 1. Non-2xx echoing invalid API key -> returns Err with secret redacted
        let (base_401, h_401) = spawn_fixture_server(
            401,
            r#"{"error":{"message":"Incorrect API key provided: super-secret-key-999"}}"#,
        );
        let bot_err = BotConfig {
            kind: BotKind::Openai,
            command: Vec::new(),
            base_url: Some(format!("{base_401}/v1")),
            model: Some("gpt-test".into()),
            api_key: Some("super-secret-key-999".into()),
            search: Vec::new(),
            timeout: "5s".into(),
        };
        let err_401 = complete(
            &bot_err,
            &BotRequest {
                system: "",
                prompt: "test",
                images: &[],
                search: None,
                max_output_tokens: 64,
            },
        )
        .unwrap_err();
        let msg = format!("{err_401:#}");
        assert!(msg.contains("HTTP 401"), "unexpected error: {msg}");
        h_401.join().unwrap();
        assert!(
            !msg.contains("super-secret-key-999"),
            "leaked api_key in error: {msg}"
        );
        assert!(msg.contains("[REDACTED]"));

        // 2. Malformed JSON -> Err
        let (base_bad, h_bad) = spawn_fixture_server(200, "not-json{{{");
        let bot_bad = BotConfig {
            base_url: Some(format!("{base_bad}/v1")),
            ..bot_err
        };
        let err_bad = complete(
            &bot_bad,
            &BotRequest {
                system: "",
                prompt: "test",
                images: &[],
                search: None,
                max_output_tokens: 64,
            },
        )
        .unwrap_err();
        let bad_msg = format!("{err_bad:#}");
        assert!(
            bad_msg.contains("invalid JSON"),
            "unexpected error: {bad_msg}"
        );
        h_bad.join().unwrap();

        // 3. Failed CLI -> Err
        let bot_fail_cli = BotConfig {
            kind: BotKind::Cli,
            command: vec!["sh".into(), "-c".into(), "echo 'boom' >&2; exit 7".into()],
            base_url: None,
            model: None,
            api_key: None,
            search: Vec::new(),
            timeout: "5s".into(),
        };
        let err_cli = complete(
            &bot_fail_cli,
            &BotRequest {
                system: "",
                prompt: "test",
                images: &[],
                search: None,
                max_output_tokens: 64,
            },
        )
        .unwrap_err();
        assert!(err_cli.to_string().contains("exit code 7"));
    }
}

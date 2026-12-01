use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::Engine;
use chrono::Utc;
use kainote_hal::{FontStyle, TextRenderer};
use kainote_protocol::{
    AskInlineRequest, BlockAnchor, DocManifest, InlineReply, PendingQuestion, Rect, Stroke,
    ToolKind, DISPLAY_HEIGHT, DISPLAY_WIDTH, MARGIN_DIVIDER_X,
};
use serde_json::json;
use uuid::Uuid;

use crate::config::AppConfig;
use crate::exporter::{
    decode_grayscale_png, match_rect_to_anchor, render_annotated_crop_png_for_ai,
};

pub const REPLY_MARGIN_X: u32 = MARGIN_DIVIDER_X + 14;
pub const REPLY_MARGIN_W: u32 = DISPLAY_WIDTH - REPLY_MARGIN_X - 24; // 410px
const VIEWPORT_TOP: u32 = 96;
const VIEWPORT_BOTTOM: u32 = 1780;

pub struct AsyncCliJob {
    pub command: String,
    pub badge: String,
    pub crop_path: std::path::PathBuf,
    pub png_bytes: Vec<u8>,
    pub fast_claude: Option<(String, String)>,
    pub prompt: String,
    pub context: String,
}

struct WarmClaudeWorker {
    bin: String,
    model: String,
    spawned_at: Instant,
    child: Child,
}

static WARM_CLAUDE: OnceLock<Mutex<Option<WarmClaudeWorker>>> = OnceLock::new();

fn warm_pool() -> &'static Mutex<Option<WarmClaudeWorker>> {
    WARM_CLAUDE.get_or_init(|| Mutex::new(None))
}

fn spawn_warm_claude(bin: &str, model: &str) -> Result<WarmClaudeWorker> {
    let empty_dir = std::env::temp_dir().join("kainote_cli_empty");
    let _ = fs::create_dir_all(&empty_dir);
    let child = Command::new(bin)
        .current_dir(&empty_dir)
        .args([
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--safe-mode",
            "--no-session-persistence",
            "--tools",
            "",
            "--disallowedTools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch,WebSearch",
            "--effort",
            "low",
            "--model",
            model,
            "--system-prompt",
            "You are Kainote, an ultra-fast e-ink reading and sketching assistant. Follow the requested output format strictly and concisely.",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to spawn warm claude worker `{bin}`"))?;
    Ok(WarmClaudeWorker {
        bin: bin.to_string(),
        model: model.to_string(),
        spawned_at: Instant::now(),
        child,
    })
}

fn replenish_warm_claude_async(bin: String, model: String) {
    std::thread::spawn(move || {
        let needs_spawn = {
            let mut guard = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = guard.as_mut() {
                let dead = w.child.try_wait().ok().flatten().is_some();
                let stale = w.spawned_at.elapsed() >= Duration::from_secs(210);
                if dead || stale || w.bin != bin || w.model != model {
                    if let Some(mut old) = guard.take() {
                        let _ = old.child.kill();
                        let _ = old.child.wait();
                    }
                    true
                } else {
                    false
                }
            } else {
                true
            }
        };
        if needs_spawn {
            if let Ok(worker) = spawn_warm_claude(&bin, &model) {
                let mut guard = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(worker);
                } else {
                    let mut extra = worker;
                    let _ = extra.child.kill();
                    let _ = extra.child.wait();
                }
            }
        }
    });
}

/// Pre-spawns an authenticated single-turn `stream-json` Claude worker at daemon startup
/// so the very first `[ASK AI]` tap skips ~0.8s of CLI startup & keychain initialization.
pub fn prewarm_cli_pool(cfg: &AppConfig) {
    let pref = cfg.reply.provider.to_ascii_lowercase();
    let uses_claude_cli = pref == "claude-cli"
        || (pref == "auto"
            && cfg.reply.command.is_none()
            && cfg.claude_key().is_none()
            && cfg.gemini_key().is_none());
    if !uses_claude_cli {
        return;
    }
    if let Some(bin) = find_binary(&["/opt/homebrew/bin/claude", "/usr/local/bin/claude"]) {
        let model = cfg
            .reply
            .cli_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("sonnet")
            .to_string();
        replenish_warm_claude_async(bin, model);
    }
}

pub enum InlineOutcome {
    /// Answered immediately (e.g. direct API key or mock).
    Immediate(InlineReply),
    /// Queued cleanly for an independent external agent or background local CLI (`claude` / `codex`).
    Queued {
        question: PendingQuestion,
        pending_rect: Rect,
        async_cli: Option<AsyncCliJob>,
    },
}

/// Processes fresh handwritten strokes on a page:
/// - Always generates a crisp high-contrast crimson-ink crop PNG + anchor context.
/// - In `"agent"` mode (zero API keys, default): queues a `PendingQuestion` so any independent
///   agent can inspect the crop and push the reply back in real time.
/// - In `"command"` mode (zero API keys): runs your configured logged-in local CLI agent (`claude`, `gemini`, etc.).
/// - Optionally supports direct `"claude"` / `"gemini"` API keys or `"mock"` mode.
pub fn handle_inline_ask(
    cfg: &AppConfig,
    data_dir: &Path,
    manifest: &DocManifest,
    doc_dir: &Path,
    req: &AskInlineRequest,
) -> Result<InlineOutcome> {
    let page_meta = manifest
        .pages
        .get(req.page)
        .with_context(|| format!("page {} out of range", req.page))?;

    let active_strokes: Vec<&Stroke> = req
        .new_strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .collect();
    if active_strokes.is_empty() {
        bail!("no ink strokes supplied for inline reply");
    }

    let mut new_bounds = Rect::new(0, 0, 0, 0);
    for s in &active_strokes {
        if let Some(b) = s.bounds() {
            new_bounds = new_bounds.union(&b);
        }
    }

    let anchor: Option<&BlockAnchor> = match_rect_to_anchor(new_bounds, page_meta);

    // Render high-contrast RGB crop (fast RLE page load ~1.5ms + compact 880px vision PNG).
    let page_rle = doc_dir.join(format!("page_{:03}.rle", req.page));
    let (pw, ph, gray) = if let Ok(rle_bytes) = fs::read(&page_rle) {
        let expected = (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize;
        (
            DISPLAY_WIDTH,
            DISPLAY_HEIGHT,
            kainote_protocol::rle::decode_rle(&rle_bytes, expected),
        )
    } else {
        let page_png = doc_dir.join(format!("page_{:03}.png", req.page));
        decode_grayscale_png(&page_png)?
    };
    let combined = match anchor {
        Some(a) => new_bounds.union(&a.bbox),
        None => new_bounds,
    };
    let crop_rect = combined.expand(44, pw, ph);

    let all_refs: Vec<&Stroke> = if req.all_page_strokes.is_empty() {
        active_strokes.clone()
    } else {
        req.all_page_strokes
            .iter()
            .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
            .collect()
    };
    let crop_png_bytes =
        render_annotated_crop_png_for_ai(pw, ph, &gray, crop_rect, &all_refs, &[])?;

    let qid = Uuid::new_v4().to_string()[..8].to_string();
    let pending_dir = data_dir.join("questions/pending");
    fs::create_dir_all(&pending_dir)?;
    let crop_path = pending_dir.join(format!("{qid}.png"));
    fs::write(&crop_path, &crop_png_bytes)?;

    let prompt = build_inline_prompt(manifest, anchor, &req.existing_replies, cfg.reply.max_words);
    let pref = cfg.reply.provider.to_ascii_lowercase();

    // 1. Optional direct Claude / Gemini API mode (only if explicitly selected or key set in "auto")
    if matches!(pref.as_str(), "claude" | "gemini")
        || (pref == "auto" && (cfg.claude_key().is_some() || cfg.gemini_key().is_some()))
    {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&crop_png_bytes);
        if let Some((badge, txt)) = try_direct_api_reply(cfg, &pref, &prompt, &png_b64) {
            let (q_summary, clean) =
                parse_qa_reply(&txt, anchor.map(|a| a.text_excerpt.as_str()));
            let placement = compute_reply_placement(new_bounds, &clean, &req.existing_replies);
            return Ok(InlineOutcome::Immediate(InlineReply {
                id: qid,
                page: req.page,
                anchor_id: anchor.map(|a| a.id.clone()),
                stroke_ids: active_strokes.iter().map(|s| s.id.clone()).collect(),
                placement,
                handwriting_summary: q_summary,
                reply_text: clean,
                provider: badge,
                created_at: Utc::now().to_rfc3339(),
            }));
        }
    }

    // 2. Offline mock mode (for instant local simulator testing)
    if pref == "mock" {
        let anchor_hint = anchor
            .map(|a| {
                let excerpt: String = a.text_excerpt.chars().take(54).collect();
                format!("Anchored to \"{}...\". ", excerpt.trim())
            })
            .unwrap_or_default();
        let clean = sanitize_margin_reply(&format!(
            "{anchor_hint}Inline reply verified in local mock mode."
        ));
        let placement = compute_reply_placement(new_bounds, &clean, &req.existing_replies);
        return Ok(InlineOutcome::Immediate(InlineReply {
            id: qid,
            page: req.page,
            anchor_id: anchor.map(|a| a.id.clone()),
            stroke_ids: active_strokes.iter().map(|s| s.id.clone()).collect(),
            placement,
            handwriting_summary: None,
            reply_text: clean,
            provider: "LOCAL".into(),
            created_at: Utc::now().to_rfc3339(),
        }));
    }

    // 3. Queue PendingQuestion cleanly (and optionally run a background local authenticated CLI!).
    let question = PendingQuestion {
        id: qid.clone(),
        doc_id: manifest.summary.id.clone(),
        doc_title: manifest.summary.title.clone(),
        page: req.page,
        anchor_id: anchor.map(|a| a.id.clone()),
        anchor_text: anchor.map(|a| a.text_excerpt.clone()),
        source_file: anchor
            .and_then(|a| a.source_file.clone())
            .or_else(|| manifest.summary.source_path.clone()),
        source_url: manifest.summary.source_url.clone(),
        stroke_ids: active_strokes.iter().map(|s| s.id.clone()).collect(),
        stroke_bounds: new_bounds,
        crop_image_path: crop_path.display().to_string(),
        prior_replies: req.existing_replies.clone(),
        created_at: Utc::now().to_rfc3339(),
    };
    let pending_rect = compute_pending_pill_rect(new_bounds, &req.existing_replies);

    // Resolve background CLI command based on configurable `reply.provider`!
    let context_str = anchor.map(|a| a.text_excerpt.clone()).unwrap_or_default();
    let async_cli = resolve_cli_job(
        cfg,
        &pref,
        &crop_path,
        crop_png_bytes,
        &prompt,
        &context_str,
    );

    Ok(InlineOutcome::Queued {
        question,
        pending_rect,
        async_cli,
    })
}

fn find_binary(names: &[&str]) -> Option<String> {
    for candidate in names {
        if Path::new(candidate).exists() {
            return Some((*candidate).to_string());
        }
    }
    None
}

fn build_claude_cli_cmd(bin: &str, model: Option<&str>) -> String {
    let model_flag = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!(" --model {m}"))
        .unwrap_or_default();
    format!(
        "{bin}{model_flag} -p \"Use the Read tool on $KAINOTE_CROP_PATH to inspect the user's red-ink handwriting and markup. $KAINOTE_PROMPT\" --safe-mode --no-session-persistence --tools Read --disallowedTools \"Bash,Edit,Write,Glob,Grep,WebFetch,WebSearch\" --max-turns 2"
    )
}

fn build_gemini_cli_cmd(bin: &str, model: Option<&str>) -> String {
    let model_flag = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!(" -m {m}"))
        .unwrap_or_default();
    format!("{bin}{model_flag} -p \"$KAINOTE_PROMPT @$KAINOTE_CROP_PATH\"")
}

fn build_codex_cli_cmd(bin: &str, model: Option<&str>) -> String {
    let model_flag = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!(" -m {m}"))
        .unwrap_or_default();
    format!(
        "{bin} exec{model_flag} --sandbox read-only --skip-git-repo-check -i \"$KAINOTE_CROP_PATH\" \"$KAINOTE_PROMPT\""
    )
}

pub(crate) fn resolve_cli_job(
    cfg: &AppConfig,
    pref: &str,
    crop_path: &Path,
    png_bytes: Vec<u8>,
    prompt: &str,
    context: &str,
) -> Option<AsyncCliJob> {
    let model = cfg.reply.cli_model.as_deref();
    let mut fast_claude: Option<(String, String)> = None;
    let (badge, command): (String, String) = match pref {
        "command" => (cfg.reply.command_badge.clone(), cfg.reply.command.clone()?),
        "claude-cli" => {
            let bin = find_binary(&["/opt/homebrew/bin/claude", "/usr/local/bin/claude"])?;
            let eff_model = model
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("sonnet")
                .to_string();
            let badge = model
                .map(|m| format!("CLAUDE {}", m.to_ascii_uppercase()))
                .unwrap_or_else(|| "CLAUDE".into());
            let cmd = build_claude_cli_cmd(&bin, Some(&eff_model));
            fast_claude = Some((bin, eff_model));
            (badge, cmd)
        }
        "gemini-cli" => {
            let bin = find_binary(&["/opt/homebrew/bin/gemini", "/usr/local/bin/gemini"])?;
            let badge = model
                .map(|m| format!("GEMINI {}", m.to_ascii_uppercase()))
                .unwrap_or_else(|| "GEMINI".into());
            (badge, build_gemini_cli_cmd(&bin, model))
        }
        "codex-cli" => {
            let bin = find_binary(&["/opt/homebrew/bin/codex", "/usr/local/bin/codex"])?;
            let badge = model
                .map(|m| format!("CODEX {}", m.to_ascii_uppercase()))
                .unwrap_or_else(|| "CODEX".into());
            (badge, build_codex_cli_cmd(&bin, model))
        }
        "auto" => {
            if let Some(cmd) = &cfg.reply.command {
                (cfg.reply.command_badge.clone(), cmd.clone())
            } else if let Some(bin) =
                find_binary(&["/opt/homebrew/bin/claude", "/usr/local/bin/claude"])
            {
                let eff_model = model
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .unwrap_or("sonnet")
                    .to_string();
                let badge = model
                    .map(|m| format!("CLAUDE {}", m.to_ascii_uppercase()))
                    .unwrap_or_else(|| "CLAUDE".into());
                let cmd = build_claude_cli_cmd(&bin, Some(&eff_model));
                fast_claude = Some((bin, eff_model));
                (badge, cmd)
            } else if let Some(bin) =
                find_binary(&["/opt/homebrew/bin/gemini", "/usr/local/bin/gemini"])
            {
                ("GEMINI".into(), build_gemini_cli_cmd(&bin, model))
            } else if let Some(bin) =
                find_binary(&["/opt/homebrew/bin/codex", "/usr/local/bin/codex"])
            {
                ("CODEX".into(), build_codex_cli_cmd(&bin, model))
            } else {
                return None;
            }
        }
        _ => return None,
    };

    Some(AsyncCliJob {
        command,
        badge,
        crop_path: crop_path.to_path_buf(),
        png_bytes,
        fast_claude,
        prompt: prompt.to_string(),
        context: context.to_string(),
    })
}

/// Parses structured `Q: ...` / `A: ...` output from an AI reply into `(handwriting_summary, answer)`.
pub fn parse_qa_reply(raw: &str, fallback_anchor: Option<&str>) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let mut q_part: Option<String> = None;
    let mut a_lines: Vec<&str> = Vec::new();
    let mut in_answer = false;

    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if !in_answer && (l.starts_with("Q:") || l.starts_with("q:")) {
            let q = sanitize_margin_reply(l[2..].trim());
            if !q.is_empty() {
                q_part = Some(q);
            }
        } else if l.starts_with("A:") || l.starts_with("a:") {
            in_answer = true;
            let rest = l[2..].trim();
            if !rest.is_empty() {
                a_lines.push(rest);
            }
        } else if in_answer {
            a_lines.push(l);
        } else if q_part.is_none() {
            // Unstructured single-paragraph response
            a_lines.push(l);
        } else {
            a_lines.push(l);
        }
    }

    let answer = if a_lines.is_empty() {
        sanitize_margin_reply(trimmed)
    } else {
        sanitize_margin_reply(&a_lines.join(" "))
    };

    let final_q = q_part.or_else(|| {
        fallback_anchor
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let short: String = s.chars().take(72).collect();
                if s.chars().count() > 72 {
                    format!("Circled: \"{short}...\"")
                } else {
                    format!("Circled: \"{short}\"")
                }
            })
    });

    (final_q, answer)
}

pub fn run_cli_job(job: &AsyncCliJob) -> Result<String> {
    if let Some((bin, model)) = &job.fast_claude {
        let bytes_buf;
        let png_bytes: &[u8] = if !job.png_bytes.is_empty() {
            &job.png_bytes
        } else {
            bytes_buf = fs::read(&job.crop_path)
                .with_context(|| format!("failed reading crop image {}", job.crop_path.display()))?;
            &bytes_buf
        };
        return match run_fast_claude_stream_vision(bin, model, png_bytes, &job.prompt) {
            Ok(txt) => Ok(txt),
            Err(first_err) => {
                eprintln!(
                    "[cli-agent] fast stream-json attempt failed ({first_err:#}), retrying with fresh isolated worker"
                );
                if let Some(mut stale) =
                    warm_pool().lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = stale.child.kill();
                    let _ = stale.child.wait();
                }
                run_fast_claude_stream_vision(bin, model, png_bytes, &job.prompt)
            }
        };
    }
    run_cli_reply_command_isolated(
        &job.command,
        &job.png_bytes,
        &job.crop_path,
        &job.prompt,
        &job.context,
    )
}

fn run_fast_claude_stream_vision(
    bin: &str,
    model: &str,
    png_bytes: &[u8],
    prompt: &str,
) -> Result<String> {
    let t0 = Instant::now();
    let mut worker = {
        let mut guard = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut w) = guard.take() {
            let alive = w.bin == bin
                && w.model == model
                && w.spawned_at.elapsed() < Duration::from_secs(210)
                && w.child.try_wait().ok().flatten().is_none();
            if alive {
                w
            } else {
                let _ = w.child.kill();
                let _ = w.child.wait();
                drop(guard);
                spawn_warm_claude(bin, model)?
            }
        } else {
            drop(guard);
            spawn_warm_claude(bin, model)?
        }
    };

    // Immediately pre-spawn the next hot worker in the background!
    replenish_warm_claude_async(bin.to_string(), model.to_string());

    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let payload = serde_json::to_string(&json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": b64,
                    }
                },
                {
                    "type": "text",
                    "text": prompt,
                }
            ]
        }
    }))?;

    {
        let mut stdin = worker
            .child
            .stdin
            .take()
            .context("warm claude worker missing stdin")?;
        stdin.write_all(payload.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
    }

    let stdout = worker
        .child
        .stdout
        .take()
        .context("warm claude worker missing stdout")?;
    let reader = BufReader::new(stdout);

    let mut answer_text: Option<String> = None;
    let mut is_err = false;
    let mut api_ms: Option<u64> = None;

    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) == Some("assistant") {
            if let Some(arr) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                let mut chunks = Vec::new();
                for blk in arr {
                    if blk.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(txt) = blk.get("text").and_then(|t| t.as_str()) {
                            chunks.push(txt);
                        }
                    }
                }
                if !chunks.is_empty() {
                    answer_text = Some(chunks.join("\n"));
                }
            }
        } else if val.get("type").and_then(|v| v.as_str()) == Some("result")
            || val.get("duration_api_ms").is_some()
        {
            is_err = val
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            api_ms = val.get("duration_api_ms").and_then(|v| v.as_u64());
            if answer_text.is_none() {
                if let Some(r) = val.get("result").and_then(|v| v.as_str()) {
                    answer_text = Some(r.to_string());
                }
            }
            break;
        }
    }

    // Reap CLI process teardown asynchronously so we save ~500-800ms of exit telemetry flush!
    let mut child = worker.child;
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    if is_err {
        bail!(
            "claude stream-json returned error: {}",
            answer_text.unwrap_or_else(|| "unknown error".into())
        );
    }
    let out = answer_text
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context("claude stream-json produced empty text")?;
    println!(
        "[perf] claude stream-json completed in {}ms (api={}ms)",
        t0.elapsed().as_millis(),
        api_ms.unwrap_or(0)
    );
    Ok(out)
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli_reply_command_isolated(
    cmd: &str,
    png_bytes: &[u8],
    crop_path: &Path,
    prompt: &str,
    context: &str,
) -> Result<String> {
    let raw_jail_dir = std::env::temp_dir().join(format!("kainote_crop_jail_{}", Uuid::new_v4()));
    fs::create_dir_all(&raw_jail_dir).with_context(|| {
        format!(
            "failed to create isolated temp dir {}",
            raw_jail_dir.display()
        )
    })?;
    let jail_dir = fs::canonicalize(&raw_jail_dir).unwrap_or(raw_jail_dir);
    let _jail_guard = TempDirGuard(jail_dir.clone());

    let isolated_crop = jail_dir.join("crop.png");
    if !png_bytes.is_empty() {
        fs::write(&isolated_crop, png_bytes)
            .with_context(|| format!("failed writing isolated crop {}", isolated_crop.display()))?;
    } else {
        fs::copy(crop_path, &isolated_crop).with_context(|| {
            format!(
                "failed copying crop {} to isolated dir {}",
                crop_path.display(),
                isolated_crop.display()
            )
        })?;
    }

    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(&jail_dir)
        .env("KAINOTE_CROP_PATH", &isolated_crop)
        .env("KAINOTE_PROMPT", prompt)
        .env("KAINOTE_CONTEXT", context)
        .output()
        .with_context(|| format!("failed to execute reply command `{cmd}`"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("command exited with {}: {}", out.status, stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        bail!("command produced empty stdout");
    }
    Ok(stdout)
}

#[cfg(test)]
pub fn run_cli_reply_command(
    cmd: &str,
    crop_path: &Path,
    prompt: &str,
    context: &str,
) -> Result<String> {
    let png_bytes = fs::read(crop_path).unwrap_or_default();
    run_cli_reply_command_isolated(cmd, &png_bytes, crop_path, prompt, context)
}

fn build_inline_prompt(
    manifest: &DocManifest,
    anchor: Option<&BlockAnchor>,
    existing_replies: &[InlineReply],
    max_words: usize,
) -> String {
    let mut p = format!(
        "You are an intelligent research & engineering assistant embedded directly inside the margin of a reMarkable e-ink tablet.\n\
Document title: \"{}\"\n",
        manifest.summary.title
    );
    if let Some(a) = anchor {
        p.push_str(&format!(
            "Anchored paragraph/section:\n\"\"\"\n{}\n\"\"\"\n\n",
            a.text_excerpt
        ));
    }
    if !existing_replies.is_empty() {
        p.push_str("Previous margin replies on this page:\n");
        for r in existing_replies.iter().rev().take(3).rev() {
            p.push_str(&format!("- [{}]: {}\n", r.provider, r.reply_text));
        }
        p.push('\n');
    }
    p.push_str(&format!(
        "The attached image shows the page context with the user's handwritten note/markup in RED INK (and any highlighter in yellow).\n\
Read their handwritten question, comment, or circled concept carefully and respond in EXACTLY this 2-line format:\n\
Q: <concise transcription of the user's handwritten question or the exact phrase they circled, max 16 words>\n\
A: <direct, technically crisp, insightful answer, max {} words>\n\
Rules:\n\
- Plain text only (no markdown headings, bold asterisks, or code fences).\n\
- Always include both the Q: line and the A: line.",
        max_words
    ));
    p
}

fn try_direct_api_reply(
    cfg: &AppConfig,
    pref: &str,
    prompt: &str,
    png_b64: &str,
) -> Option<(String, String)> {
    match pref {
        "claude" => {
            let key = cfg.claude_key()?;
            match call_claude_vision(&key, &cfg.reply.claude_model, prompt, png_b64) {
                Ok(txt) => Some(("CLAUDE".into(), txt)),
                Err(e) => Some(("CLAUDE ERR".into(), format!("Claude API error: {e}"))),
            }
        }
        "gemini" => {
            let key = cfg.gemini_key()?;
            match call_gemini_vision(&key, &cfg.reply.gemini_model, prompt, png_b64) {
                Ok(txt) => Some(("GEMINI".into(), txt)),
                Err(e) => Some(("GEMINI ERR".into(), format!("Gemini API error: {e}"))),
            }
        }
        _ => {
            if let Some(key) = cfg.claude_key() {
                if let Ok(txt) = call_claude_vision(&key, &cfg.reply.claude_model, prompt, png_b64) {
                    return Some(("CLAUDE".into(), txt));
                }
            }
            if let Some(key) = cfg.gemini_key() {
                if let Ok(txt) = call_gemini_vision(&key, &cfg.reply.gemini_model, prompt, png_b64) {
                    return Some(("GEMINI".into(), txt));
                }
            }
            None
        }
    }
}

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(45)))
        .build();
    ureq::Agent::new_with_config(config)
}

fn call_claude_vision(api_key: &str, model: &str, prompt: &str, png_b64: &str) -> Result<String> {
    let body = json!({
        "model": model,
        "max_tokens": 220,
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": png_b64
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }]
    });

    let mut resp = http_agent()
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .send_json(&body)
        .context("Anthropic Messages API request failed")?;

    let val: serde_json::Value = resp.body_mut().read_json()?;
    let text = val["content"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .filter_map(|item| item["text"].as_str())
                .next()
                .map(str::to_string)
        })
        .context("Anthropic response missing text content")?;
    Ok(text)
}

fn call_gemini_vision(api_key: &str, model: &str, prompt: &str, png_b64: &str) -> Result<String> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
    );
    let body = json!({
        "contents": [{
            "parts": [
                {
                    "inline_data": {
                        "mime_type": "image/png",
                        "data": png_b64
                    }
                },
                { "text": prompt }
            ]
        }],
        "generationConfig": {
            "maxOutputTokens": 240,
            "temperature": 0.3
        }
    });

    let mut resp = http_agent()
        .post(&url)
        .send_json(&body)
        .context("Gemini generateContent request failed")?;

    let val: serde_json::Value = resp.body_mut().read_json()?;
    let text = val["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .map(str::to_string)
        .context("Gemini response missing text candidate")?;
    Ok(text)
}

/// Optional built-in Grok X briefing fetcher (only used if XAI_API_KEY is set; otherwise agents push X briefings directly).
pub fn fetch_grok_x_digest(cfg: &AppConfig) -> Result<(String, String)> {
    let api_key = cfg
        .xai_key()
        .context("XAI_API_KEY not set (or let your Grok agent push directly to ~/.kainote/inbox/x_feed/)")?;

    let today = Utc::now().format("%b %d, %Y").to_string();
    let topics = if cfg.x_feed.topics.is_empty() {
        "Databases, distributed systems, AI research, and software engineering".to_string()
    } else {
        cfg.x_feed.topics.join("; ")
    };
    let accounts_clause = if cfg.x_feed.accounts.is_empty() {
        String::new()
    } else {
        format!(
            "\nPrioritize notable posts or threads from these accounts if active: {}.\n",
            cfg.x_feed
                .accounts
                .iter()
                .map(|a| format!("@{}", a.trim_start_matches('@')))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    let prompt = format!(
        "Curate a crisp, high-signal reading digest from X (Twitter) from the past 24-48 hours for a systems/AI software engineer.\n\
Focus topics: {topics}.{accounts_clause}\n\
Format in clean Markdown for an e-ink tablet:\n\
- Start with `# X Briefing — {today}`\n\
- Group into 3-4 clear `##` sections by theme\n\
- For each item (6-10 items total), include the author handle (`@handle`), a concise summary of the technical insight or thread, and why it matters."
    );

    let mut source_obj = json!({ "type": "x" });
    if !cfg.x_feed.accounts.is_empty() {
        let handles: Vec<String> = cfg
            .x_feed
            .accounts
            .iter()
            .map(|a| a.trim_start_matches('@').to_string())
            .collect();
        source_obj["x_handles"] = json!(handles);
    }

    let body = json!({
        "model": cfg.x_feed.model,
        "messages": [
            {
                "role": "system",
                "content": "You are a sharp technical editor curating an e-ink daily X briefing for a senior systems & AI engineer."
            },
            {
                "role": "user",
                "content": prompt
            }
        ],
        "search_parameters": {
            "mode": "on",
            "return_citations": true,
            "sources": [source_obj]
        }
    });

    let mut resp = http_agent()
        .post("https://api.x.ai/v1/chat/completions")
        .header("Authorization", &format!("Bearer {api_key}"))
        .send_json(&body)
        .context("xAI Grok API request failed")?;

    let val: serde_json::Value = resp.body_mut().read_json()?;
    let markdown = val["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_string)
        .context("xAI Grok response missing message content")?;

    let title = format!("X Briefing — {today}");
    Ok((title, markdown))
}

pub fn sanitize_margin_reply(raw: &str) -> String {
    raw.replace("**", "")
        .replace("```", "")
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn compute_pending_pill_rect(stroke_bounds: Rect, existing_replies: &[InlineReply]) -> Rect {
    let mut y = if stroke_bounds.x >= MARGIN_DIVIDER_X.saturating_sub(32) {
        stroke_bounds.bottom().saturating_add(12)
    } else {
        stroke_bounds.y.max(VIEWPORT_TOP + 12)
    };
    let mut candidate = Rect::new(REPLY_MARGIN_X, y, 276, 44);
    for _ in 0..8 {
        if let Some(hit) = existing_replies
            .iter()
            .find(|r| candidate.intersects(&r.placement.expand(6, DISPLAY_WIDTH, VIEWPORT_BOTTOM)))
        {
            y = hit.placement.bottom().saturating_add(10);
            candidate = Rect::new(REPLY_MARGIN_X, y, 276, 44);
        } else {
            break;
        }
    }
    if candidate.bottom() > VIEWPORT_BOTTOM {
        candidate.y = VIEWPORT_BOTTOM.saturating_sub(candidate.h);
    }
    candidate
}

thread_local! {
    static THREAD_TEXT: TextRenderer = TextRenderer::load_system();
}

/// Computes a non-overlapping rectangle in the right margin directly beneath the user's strokes.
pub fn compute_reply_placement(
    stroke_bounds: Rect,
    reply_text: &str,
    existing_replies: &[InlineReply],
) -> Rect {
    let inner_w = (REPLY_MARGIN_W.saturating_sub(26)) as f32;
    let line_count = THREAD_TEXT
        .with(|text| text.wrap_text(reply_text, 20.0, FontStyle::Sans, inner_w).len())
        .clamp(1, 14) as u32;
    let card_h = 34 + line_count * 26 + 14;

    let mut y = if stroke_bounds.x >= MARGIN_DIVIDER_X.saturating_sub(32) {
        stroke_bounds.bottom().saturating_add(14)
    } else {
        stroke_bounds.y.max(VIEWPORT_TOP + 12)
    };

    let mut candidate = Rect::new(REPLY_MARGIN_X, y, REPLY_MARGIN_W, card_h);
    for _ in 0..8 {
        if let Some(hit) = existing_replies
            .iter()
            .find(|r| candidate.intersects(&r.placement.expand(6, DISPLAY_WIDTH, VIEWPORT_BOTTOM)))
        {
            y = hit.placement.bottom().saturating_add(12);
            candidate = Rect::new(REPLY_MARGIN_X, y, REPLY_MARGIN_W, card_h);
        } else {
            break;
        }
    }

    if candidate.bottom() > VIEWPORT_BOTTOM {
        let clamped_y = VIEWPORT_BOTTOM.saturating_sub(card_h).max(VIEWPORT_TOP + 8);
        candidate = Rect::new(
            REPLY_MARGIN_X,
            clamped_y,
            REPLY_MARGIN_W,
            card_h.min(VIEWPORT_BOTTOM - clamped_y),
        );
    }

    candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use kainote_protocol::{AgentReplyRequest, DocCategory, DocKind, PushDocRequest, StrokePoint};

    #[test]
    fn agent_queue_roundtrip_without_api_keys() {
        let tmp = std::env::temp_dir().join(format!("kainote_agent_q_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();
        let cfg = AppConfig::default(); // provider = "agent" (zero API keys!)

        let pushed = store
            .push_doc(PushDocRequest {
                title: "LSM-Tree Notes".into(),
                category: DocCategory::Article,
                kind: DocKind::Markdown,
                content: "# LSM-Trees\n\nLeveled compaction bounds space amplification.\n".into(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let stroke1 = Stroke {
            id: "s1".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.6,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: 260.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1180.0,
                    y: 295.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 1000,
            author_is_ai: false,
        };

        // 1. Device sends margin strokes -> daemon queues a PendingQuestion immediately.
        let ask_resp = store
            .ask_inline(
                &pushed.id,
                &cfg,
                AskInlineRequest {
                    doc_id: pushed.id.clone(),
                    page: 0,
                    new_strokes: vec![stroke1.clone()],
                    all_page_strokes: vec![stroke1.clone()],
                    existing_replies: vec![],
                },
            )
            .unwrap();
        assert!(ask_resp.reply.is_none());
        let qid = ask_resp.pending_question_id.expect("should queue question");

        // 2. Independent agent fetches pending question & inspects crimson-ink crop PNG.
        let pending = store.list_pending_questions().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, qid);
        assert!(Path::new(&pending[0].crop_image_path).exists());

        // 3. Independent agent posts reply -> persisted & placed right below stroke1!
        let reply1 = store
            .answer_question(
                &qid,
                AgentReplyRequest {
                    reply_text: "RocksDB uses leveled compaction by default to keep space amp ~1.1x.".into(),
                    agent: Some("Claude".into()),
                    handwriting_summary: Some("Compare with RocksDB?".into()),
                },
            )
            .unwrap();
        assert_eq!(reply1.provider, "CLAUDE");
        assert!(reply1.placement.y >= 295);
        assert!(store.list_pending_questions().unwrap().is_empty());

        // 4. Device polls GET /docs/:id/replies and receives reply1!
        let replies = store.list_doc_replies(&pushed.id).unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id, reply1.id);

        // 5. Follow-up question & reply stacks cleanly below reply1 without overlapping!
        let stroke2 = Stroke {
            id: "s2".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.6,
            points: vec![
                StrokePoint {
                    x: 1000.0,
                    y: reply1.placement.y as f32 + 10.0,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: 1140.0,
                    y: reply1.placement.y as f32 + 30.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 2000,
            author_is_ai: false,
        };
        let ask2 = store
            .ask_inline(
                &pushed.id,
                &cfg,
                AskInlineRequest {
                    doc_id: pushed.id.clone(),
                    page: 0,
                    new_strokes: vec![stroke2.clone()],
                    all_page_strokes: vec![stroke1, stroke2],
                    existing_replies: vec![reply1.clone()],
                },
            )
            .unwrap();
        let qid2 = ask2.pending_question_id.unwrap();
        let reply2 = store
            .answer_question(
                &qid2,
                AgentReplyRequest {
                    reply_text: "Universal compaction trades more space for lower write amp.".into(),
                    agent: Some("Gemini".into()),
                    handwriting_summary: None,
                },
            )
            .unwrap();
        assert!(!reply2.placement.intersects(&reply1.placement));
        assert!(reply2.placement.y >= reply1.placement.bottom());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cli_reply_command_runs_in_isolated_temp_jail_and_cleans_up() {
        let src_dir = std::env::temp_dir().join(format!("kainote_src_{}", Uuid::new_v4()));
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("secret.txt"), "TOP_SECRET").unwrap();
        let orig_crop = src_dir.join("orig_crop.png");
        fs::write(&orig_crop, b"PNG_CROP_BYTES").unwrap();

        let out = run_cli_reply_command(
            "pwd; ls -1; cat \"$KAINOTE_CROP_PATH\"",
            &orig_crop,
            "test prompt",
            "test context",
        )
        .unwrap();

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "unexpected output: {out}");
        let jail_pwd = lines[0];
        assert!(jail_pwd.contains("kainote_crop_jail_"));
        assert_eq!(lines[1], "crop.png");
        assert_eq!(lines[2], "PNG_CROP_BYTES");
        assert!(!out.contains("secret.txt"));
        assert!(!Path::new(jail_pwd).exists(), "jail dir must be removed on return");

        let err = run_cli_reply_command("pwd >&2; exit 1", &orig_crop, "p", "c").unwrap_err();
        let msg = err.to_string();
        let err_jail = msg
            .rsplit(": ")
            .next()
            .expect("stderr should contain jail path");
        assert!(err_jail.contains("kainote_crop_jail_"));
        assert!(
            !Path::new(err_jail).exists(),
            "jail dir must be removed even on error"
        );

        let _ = fs::remove_dir_all(&src_dir);
    }
}

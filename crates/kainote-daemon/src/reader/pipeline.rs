use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use kainote_protocol::{DocCategory, DocKind, DocSummary, PushDocRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::bots::{complete, parse_duration, BotConfig, BotRequest};
use crate::config::{AppConfig, ReaderConfig, ReaderSourceConfig, ReaderSourceKind};
use crate::net::{fetch, fetch_text, FetchLimits};
use crate::paginator::{render_document, render_document_with_options, CONTENT_WIDTH};
use crate::server::{HeavyPermit, HeavySemaphore};
use crate::store::Store;

use super::extract::{
    canonicalize_url, dedupe_candidates, extract_readable_html, Candidate, MediaRef,
};
use super::figures::{process_raster_for_eink, should_keep_media, GrayBitmap};
use super::prompts::{load_prompt, render_prompt, PromptKind};
use super::sources::{collect_arxiv, collect_rss, collect_search, expand_arxiv_html};
use super::state::{source_config_id, ReaderStateFile};
use super::verify::{
    parse_json_loose, sanitize_extraction, verify_brief, verify_condensed, ExtractionResult,
};
use super::x::{collect_x_bookmarks, collect_x_timeline, x_token_path, DEFAULT_X_API_BASE};

#[derive(Debug, Clone, Default)]
pub struct ReaderRunOptions {
    pub source_filter: Option<String>,
    pub limit_override: Option<usize>,
    pub force_all_due: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageVerdict {
    pub key: String,
    pub verdict: String,
    #[serde(default)]
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleRunOutcome {
    pub key: String,
    pub title: String,
    pub source: String,
    pub path: String,
    pub pages: usize,
    pub source_pages: usize,
    pub partial: bool,
    pub doc_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReaderRunReport {
    pub sources_checked: usize,
    pub candidates_collected: usize,
    pub candidates_unseen: usize,
    pub triage_verdicts: Vec<TriageVerdict>,
    pub pushed_docs: Vec<DocSummary>,
    pub outcomes: Vec<ArticleRunOutcome>,
    pub notes: Vec<String>,
    pub dry_run_output: Option<String>,
}

/// Coordinates background reader bot calls so interactive `/ask` and `/sketch-ask` requests
/// always take priority and the reader never holds more than one heavy slot at a time.
pub(crate) struct ReaderBotGate {
    pub interactive_waiters: Arc<AtomicUsize>,
    pub heavy_sem: Option<Arc<HeavySemaphore>>,
}

impl ReaderBotGate {
    fn complete_guarded(&self, bot: &BotConfig, req: &BotRequest<'_>) -> Result<String> {
        let permit = self.acquire_slot();
        let res = complete(bot, req);
        drop(permit);
        res
    }

    pub(crate) fn acquire_slot(&self) -> Option<HeavyPermit<'_>> {
        loop {
            while self.interactive_waiters.load(Ordering::Acquire) > 0 {
                thread::sleep(Duration::from_millis(25));
            }
            let sem = self.heavy_sem.as_ref()?;
            if let Some(permit) = sem.try_acquire(Duration::from_millis(200)) {
                if self.interactive_waiters.load(Ordering::Acquire) > 0 {
                    drop(permit);
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                return Some(permit);
            }
        }
    }
}

fn call_bot(gate: Option<&ReaderBotGate>, bot: &BotConfig, req: &BotRequest<'_>) -> Result<String> {
    match gate {
        Some(g) => g.complete_guarded(bot, req),
        None => complete(bot, req),
    }
}

pub fn run_reader_pipeline(
    store: &Store,
    data_dir: &Path,
    opts: &ReaderRunOptions,
) -> Result<ReaderRunReport> {
    run_reader_pipeline_at(store, data_dir, opts, None, Utc::now().timestamp())
}

pub(crate) fn run_reader_pipeline_with_gate(
    store: &Store,
    data_dir: &Path,
    opts: &ReaderRunOptions,
    gate: Option<&ReaderBotGate>,
) -> Result<ReaderRunReport> {
    run_reader_pipeline_at(store, data_dir, opts, gate, Utc::now().timestamp())
}

pub(crate) fn run_reader_pipeline_at(
    store: &Store,
    data_dir: &Path,
    opts: &ReaderRunOptions,
    gate: Option<&ReaderBotGate>,
    now_epoch: i64,
) -> Result<ReaderRunReport> {
    // 1. Reload configuration from disk at the start of every run so edits apply without restart.
    let cfg = AppConfig::reload(data_dir)?;
    let prompts_dir = resolve_prompts_dir(data_dir, &cfg.reader.prompts_dir);

    // 2. Load state and prune seen entries older than 120 days.
    let mut state = ReaderStateFile::load(data_dir)?;
    state.prune_seen(now_epoch);

    let mut report = ReaderRunReport::default();
    let mut raw_candidates: Vec<Candidate> = Vec::new();
    let mut ran_any_source = false;
    let mut pending_since_ids: Vec<(String, String)> = Vec::new();
    let mut timeline_brief_enabled = false;

    // 3 & 4. Determine due enabled sources and collect candidates.
    for (idx, source) in cfg.reader.sources.iter().enumerate() {
        if !source.enabled {
            continue;
        }
        if let Some(ref filter) = opts.source_filter {
            if !matches_source_filter(idx, source, filter) {
                continue;
            }
        }

        let sid = source_config_id(idx, source);
        if !is_source_due(&sid, source, &cfg.reader, &state, opts, now_epoch) {
            continue;
        }

        report.sources_checked += 1;
        let limit = opts.limit_override.or(source.limit);

        match source.kind {
            ReaderSourceKind::XBookmarks | ReaderSourceKind::XTimeline => {
                if !x_token_path(data_dir).exists() {
                    report
                        .notes
                        .push("X source skipped (not logged in)".to_string());
                } else {
                    ran_any_source = true;
                    let cid = cfg.reader.x_client_id.as_deref();
                    let lim = limit.unwrap_or(50);
                    let res = if source.kind == ReaderSourceKind::XBookmarks {
                        collect_x_bookmarks(data_dir, cid, lim, &state, DEFAULT_X_API_BASE)
                    } else {
                        if source
                            .mode
                            .as_deref()
                            .is_none_or(|m| m.trim().eq_ignore_ascii_case("brief"))
                        {
                            timeline_brief_enabled = true;
                        }
                        let since = state.since_id.get(&sid).map(String::as_str);
                        collect_x_timeline(data_dir, cid, since, lim, DEFAULT_X_API_BASE)
                    };
                    state.last_run.insert(sid.clone(), now_epoch);
                    match res {
                        Ok((items, newest)) => {
                            state.last_error.remove(&sid);
                            if source.kind == ReaderSourceKind::XTimeline {
                                if let Some(nid) = newest {
                                    pending_since_ids.push((sid.clone(), nid));
                                }
                            }
                            raw_candidates.extend(items);
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            state.last_error.insert(sid.clone(), msg.clone());
                            report.notes.push(format!("source `{sid}` failed: {msg}"));
                        }
                    }
                }
            }
            ReaderSourceKind::Rss => {
                ran_any_source = true;
                let name = source.name.as_deref().unwrap_or("RSS");
                let url = source.url.as_deref().unwrap_or("");
                match collect_rss(name, url, limit.unwrap_or(10)) {
                    Ok(items) => {
                        state.last_run.insert(sid.clone(), now_epoch);
                        state.last_error.remove(&sid);
                        raw_candidates.extend(items);
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        state.last_run.insert(sid.clone(), now_epoch);
                        state.last_error.insert(sid.clone(), msg.clone());
                        report.notes.push(format!("source `{sid}` failed: {msg}"));
                    }
                }
            }
            ReaderSourceKind::Arxiv => {
                ran_any_source = true;
                match collect_arxiv(&source.categories, limit.unwrap_or(10)) {
                    Ok(items) => {
                        state.last_run.insert(sid.clone(), now_epoch);
                        state.last_error.remove(&sid);
                        raw_candidates.extend(items);
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        state.last_run.insert(sid.clone(), now_epoch);
                        state.last_error.insert(sid.clone(), msg.clone());
                        report.notes.push(format!("source `{sid}` failed: {msg}"));
                    }
                }
            }
            ReaderSourceKind::Search => {
                ran_any_source = true;
                let search_bot_res = cfg
                    .reader
                    .search_bot_name()
                    .context("search source requires `reader.search` bot name in config.toml")
                    .and_then(|name| cfg.bot(name));
                match search_bot_res {
                    Ok(sbot) => {
                        let permit = gate.and_then(ReaderBotGate::acquire_slot);
                        let collected = collect_search(
                            sbot,
                            source.query.as_deref().unwrap_or(""),
                            &cfg.reader.interests,
                            &prompts_dir,
                            data_dir,
                            limit.unwrap_or(6),
                        );
                        drop(permit);
                        match collected {
                            Ok(items) => {
                                state.last_run.insert(sid.clone(), now_epoch);
                                state.last_error.remove(&sid);
                                raw_candidates.extend(items);
                            }
                            Err(e) => {
                                let msg = format!("{e:#}");
                                state.last_run.insert(sid.clone(), now_epoch);
                                state.last_error.insert(sid.clone(), msg.clone());
                                report.notes.push(format!("source `{sid}` failed: {msg}"));
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        state.last_error.insert(sid.clone(), msg.clone());
                        report.notes.push(format!("source `{sid}` failed: {msg}"));
                    }
                }
            }
        }
    }

    report.candidates_collected = raw_candidates.len();

    // 5. Resolve `t.co` outbound links, canonicalize URLs, dedupe, and skip seen items.
    let unseen = dedupe_candidates(raw_candidates, &state);
    report.candidates_unseen = unseen.len();

    if unseen.is_empty() {
        if !opts.dry_run && ran_any_source {
            for (sid, nid) in pending_since_ids {
                state.since_id.insert(sid, nid);
            }
            state.save(data_dir)?;
        }
        if opts.dry_run {
            report.dry_run_output =
                Some(format_dry_run_report(&[], &[], None, None, &report.notes));
        }
        return Ok(report);
    }

    // 6. Triage: split `skip_triage == true` (bookmarks) and `needs_triage`.
    let writer_bot = cfg.bot(&cfg.reader.writer)?.clone();
    let mut skip_triage_items = Vec::new();
    let mut needs_triage = Vec::new();
    for cand in &unseen {
        if cand.skip_triage {
            skip_triage_items.push(cand.clone());
        } else {
            needs_triage.push(cand.clone());
        }
    }

    let mut picked_articles: Vec<Candidate> = Vec::new();
    for cand in skip_triage_items {
        report.triage_verdicts.push(TriageVerdict {
            key: cand.key.clone(),
            verdict: "article".into(),
            why: "bookmarked (triage skipped)".into(),
        });
        picked_articles.push(cand);
    }

    if !needs_triage.is_empty() {
        let triage_decisions = run_triage_call(
            &needs_triage,
            &cfg.reader,
            &prompts_dir,
            &writer_bot,
            gate,
            &mut report.notes,
        )?;

        let mut decision_by_key: HashMap<&str, &TriageVerdict> = HashMap::new();
        for d in &triage_decisions {
            decision_by_key.insert(d.key.as_str(), d);
        }

        let mut triaged_article_count = 0usize;
        let mut timeline_article_count = 0usize;
        let max_articles = cfg.reader.max_articles_per_run.max(1);
        for cand in &needs_triage {
            let is_tl_brief = timeline_brief_enabled && cand.source == "X TIMELINE";
            if let Some(d) = decision_by_key.get(cand.key.as_str()) {
                let verdict_norm = d.verdict.trim().to_ascii_lowercase();
                let under_tl_cap = !is_tl_brief || timeline_article_count < 3;
                if verdict_norm == "article" && triaged_article_count < max_articles && under_tl_cap
                {
                    triaged_article_count += 1;
                    if is_tl_brief {
                        timeline_article_count += 1;
                    }
                    picked_articles.push(cand.clone());
                    report.triage_verdicts.push((*d).clone());
                } else if verdict_norm == "article" && is_tl_brief {
                    report.triage_verdicts.push(TriageVerdict {
                        key: cand.key.clone(),
                        verdict: "brief".into(),
                        why: "included in brief (article cap reached)".into(),
                    });
                } else if verdict_norm == "article" {
                    report.triage_verdicts.push(TriageVerdict {
                        key: cand.key.clone(),
                        verdict: "skip".into(),
                        why: format!("capped at max_articles_per_run ({max_articles})"),
                    });
                } else {
                    report.triage_verdicts.push((*d).clone());
                }
            } else {
                report.triage_verdicts.push(TriageVerdict {
                    key: cand.key.clone(),
                    verdict: "skip".into(),
                    why: "omitted by triage".into(),
                });
            }
        }
    }

    // In `--dry-run`, render only the first picked article for prompt tuning and push nothing.
    let mut dry_run_first_article: Option<DryRunArticlePreview> = None;
    let mut expanded_titles: HashMap<String, String> = HashMap::new();
    let to_process = if opts.dry_run {
        picked_articles.into_iter().take(1).collect::<Vec<_>>()
    } else {
        picked_articles
    };

    // 7, 8 & 9. Expand, Measure, Keep-or-Condense, Verify, and Push.
    for cand in &to_process {
        let expanded = expand_candidate(cand, &mut report.notes);
        if expanded.cleaned_md.trim().is_empty() {
            report.notes.push(format!(
                "skipping `{}` because expanded article body is empty",
                cand.key
            ));
            continue;
        }

        let rendered = keep_or_condense_article(
            &expanded,
            &cfg.reader,
            &prompts_dir,
            &writer_bot,
            gate,
            &mut report.notes,
        )?;
        expanded_titles.insert(cand.key.clone(), rendered.final_title.clone());

        if opts.dry_run {
            let outcome = ArticleRunOutcome {
                key: cand.key.clone(),
                title: rendered.final_title.clone(),
                source: cand.source.clone(),
                path: rendered.path_used.clone(),
                pages: rendered.final_pages,
                source_pages: rendered.source_pages,
                partial: expanded.is_partial,
                doc_id: None,
                reason: rendered.reason.clone(),
            };
            dry_run_first_article = Some(DryRunArticlePreview {
                outcome: outcome.clone(),
                extraction: rendered.extraction,
                markdown: rendered.final_markdown,
            });
            report.outcomes.push(outcome);
            break;
        }

        let push_resp = store.push_doc_with_options(
            PushDocRequest {
                title: rendered.final_title.clone(),
                category: DocCategory::Reading,
                kind: DocKind::Markdown,
                content: rendered.final_markdown,
                source_path: None,
                source_url: expanded.canonical_url.clone(),
                author: expanded.author.clone(),
                source: Some(cand.source.clone()),
            },
            &rendered.figures,
            &cfg.reader.math_command,
        )?;

        // Mark seen ONLY AFTER `store.push_doc` succeeds!
        state.mark_seen(cand.key.clone(), now_epoch);
        if let Some(ref canon_url) = expanded.canonical_url {
            let url_key = format!("url:{canon_url}");
            if url_key != cand.key {
                state.mark_seen(url_key, now_epoch);
            }
        }
        state.record_outcome(format!(
            "{} ({}) -> {} ({} pages) — {}",
            rendered.final_title,
            cand.source,
            rendered.path_used,
            push_resp.page_count,
            rendered.reason
        ));
        state.save(data_dir)?;

        report.outcomes.push(ArticleRunOutcome {
            key: cand.key.clone(),
            title: rendered.final_title,
            source: cand.source.clone(),
            path: rendered.path_used,
            pages: push_resp.page_count,
            source_pages: rendered.source_pages,
            partial: expanded.is_partial,
            doc_id: Some(push_resp.id),
            reason: rendered.reason,
        });
        report.pushed_docs.push(push_resp.summary);
    }

    let dry_run_brief = if timeline_brief_enabled {
        let keep_keys: std::collections::HashSet<&str> = report
            .triage_verdicts
            .iter()
            .filter(|v| {
                matches!(
                    v.verdict.trim().to_ascii_lowercase().as_str(),
                    "article" | "brief"
                )
            })
            .map(|v| v.key.as_str())
            .collect();
        let brief_cands: Vec<&Candidate> = unseen
            .iter()
            .filter(|c| c.source == "X TIMELINE" && keep_keys.contains(c.key.as_str()))
            .collect();
        if brief_cands.is_empty() {
            None
        } else {
            let mut bctx = BriefRunCtx {
                store,
                data_dir,
                reader_cfg: &cfg.reader,
                prompts_dir: &prompts_dir,
                writer_bot: &writer_bot,
                gate,
                dry_run: opts.dry_run,
                now_epoch,
                state: &mut state,
                report: &mut report,
            };
            process_x_brief(&brief_cands, &expanded_titles, &mut bctx)?
        }
    } else {
        None
    };

    if opts.dry_run {
        report.dry_run_output = Some(format_dry_run_report(
            &unseen,
            &report.triage_verdicts,
            dry_run_first_article.as_ref(),
            dry_run_brief.as_deref(),
            &report.notes,
        ));
    } else if ran_any_source {
        for (sid, nid) in pending_since_ids {
            state.since_id.insert(sid, nid);
        }
        state.save(data_dir)?;
    }

    Ok(report)
}

#[derive(Debug, Clone)]
pub struct ExpandedArticleInput {
    pub key: String,
    pub source_badge: String,
    pub title: String,
    pub author: Option<String>,
    pub published: Option<String>,
    pub canonical_url: Option<String>,
    pub bookmarked_note: Option<String>,
    pub cleaned_md: String,
    pub media: Vec<MediaRef>,
    pub is_partial: bool,
}

#[derive(Debug, Clone)]
pub struct RenderedArticleResult {
    pub final_title: String,
    pub final_markdown: String,
    pub final_pages: usize,
    pub source_pages: usize,
    pub path_used: String,
    pub reason: String,
    pub extraction: Option<ExtractionResult>,
    pub figures: HashMap<String, GrayBitmap>,
}

struct DryRunArticlePreview {
    outcome: ArticleRunOutcome,
    extraction: Option<ExtractionResult>,
    markdown: String,
}

/// Builds Path A Kainote Markdown without modifying a single word of `cleaned_body_md`.
pub fn build_path_a_markdown(
    title: &str,
    source_badge: &str,
    author: Option<&str>,
    published: Option<&str>,
    pages: usize,
    is_partial: bool,
    bookmarked_note: Option<&str>,
    cleaned_body_md: &str,
    canonical_url: Option<&str>,
) -> String {
    let mut meta_parts: Vec<String> = Vec::new();
    if !source_badge.trim().is_empty() {
        meta_parts.push(source_badge.trim().to_string());
    }
    if let Some(a) = author.map(str::trim).filter(|s| !s.is_empty()) {
        meta_parts.push(a.to_string());
    }
    if let Some(p) = published.map(str::trim).filter(|s| !s.is_empty()) {
        meta_parts.push(short_date_label(p));
    }
    let page_word = if pages == 1 { "page" } else { "pages" };
    meta_parts.push(format!("{pages} {page_word}"));
    if is_partial {
        meta_parts.push("partial".to_string());
    }

    let mut out = format!("# {}\n\n*{}*", title.trim(), meta_parts.join(" · "));
    if let Some(note) = bookmarked_note.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\n");
        out.push_str(note);
    }
    out.push_str("\n\n");
    out.push_str(cleaned_body_md);
    if let Some(url) = canonical_url.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\nSource: ");
        out.push_str(url);
    }
    out
}

fn short_date_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        return trimmed[..10].to_string();
    }
    trimmed.to_string()
}

/// Measures an expanded article at the real tablet layout (`paginator::render_document`),
/// keeping the original word-for-word when `<= rewrite_over_pages` (Path A) and otherwise
/// running `extract` + `condense` + `verify_condensed` with one retry before falling back to Path A.
pub fn keep_or_condense_article(
    input: &ExpandedArticleInput,
    reader_cfg: &ReaderConfig,
    prompts_dir: &str,
    writer_bot: &BotConfig,
    gate: Option<&ReaderBotGate>,
    notes: &mut Vec<String>,
) -> Result<RenderedArticleResult> {
    keep_or_condense_article_with_fetcher(
        input,
        reader_cfg,
        prompts_dir,
        writer_bot,
        gate,
        notes,
        &mut |url| fetch(url, FetchLimits::default()).map(|r| r.bytes),
    )
}

fn collect_article_figures<F>(
    md: &str,
    media: &[MediaRef],
    allowed: Option<&[usize]>,
    target_width: u32,
    notes: &mut Vec<String>,
    fetcher: &mut F,
) -> (String, HashMap<String, GrayBitmap>)
where
    F: FnMut(&str) -> Result<Vec<u8>>,
{
    if media.is_empty() || !md.contains("](fig:") {
        return (md.to_string(), HashMap::new());
    }
    let mut figs = HashMap::new();
    for (idx, item) in media.iter().enumerate() {
        let key = format!("fig:{idx}");
        if !md.contains(&format!("]({key})")) || allowed.is_some_and(|a| !a.contains(&idx)) {
            continue;
        }
        if !should_keep_media(item) {
            notes.push(format!("filtered out media {key} (`{}`)", item.url));
            continue;
        }
        match fetcher(&item.url).and_then(|b| process_raster_for_eink(&b, target_width)) {
            Ok(Some(bmp)) => {
                figs.insert(key, bmp);
            }
            Ok(None) => notes.push(format!("filtered out {key} after decode (`{}`)", item.url)),
            Err(e) => notes.push(format!("figure {key} failed (`{}`): {e:#}", item.url)),
        }
    }
    let (mut out, mut rest) = (String::with_capacity(md.len()), md);
    while let Some(b) = rest.find("![") {
        out.push_str(&rest[..b]);
        let after = &rest[b + 2..];
        let Some((cap, tail)) = after.split_once("](fig:") else {
            out.push_str("![");
            rest = after;
            continue;
        };
        let Some((id, rem)) = tail.split_once(')') else {
            out.push_str("![");
            rest = after;
            continue;
        };
        let key = format!("fig:{}", id.trim());
        if figs.contains_key(&key) {
            out.push_str(&format!("![{cap}]({key})"));
        } else if !cap.trim().is_empty() && !cap.trim().eq_ignore_ascii_case("figure") {
            out.push_str(&format!("*{}*", cap.trim()));
        }
        rest = rem;
    }
    out.push_str(rest);
    (out, figs)
}

fn keep_or_condense_article_with_fetcher<F>(
    input: &ExpandedArticleInput,
    reader_cfg: &ReaderConfig,
    prompts_dir: &str,
    writer_bot: &BotConfig,
    gate: Option<&ReaderBotGate>,
    notes: &mut Vec<String>,
    img_fetcher: &mut F,
) -> Result<RenderedArticleResult>
where
    F: FnMut(&str) -> Result<Vec<u8>>,
{
    let draft_for_measure = build_path_a_markdown(
        &input.title,
        &input.source_badge,
        input.author.as_deref(),
        input.published.as_deref(),
        1,
        input.is_partial,
        input.bookmarked_note.as_deref(),
        &input.cleaned_md,
        input.canonical_url.as_deref(),
    );

    let source_pages = render_document_with_options(
        &input.title,
        DocCategory::Reading,
        DocKind::Markdown,
        &draft_for_measure,
        input.canonical_url.as_deref(),
        &HashMap::new(),
        &reader_cfg.math_command,
    )?
    .len()
    .max(1);

    let path_a_md = build_path_a_markdown(
        &input.title,
        &input.source_badge,
        input.author.as_deref(),
        input.published.as_deref(),
        source_pages,
        input.is_partial,
        input.bookmarked_note.as_deref(),
        &input.cleaned_md,
        input.canonical_url.as_deref(),
    );

    let finish_path_a = |path_used: &str,
                         reason: String,
                         extraction: Option<ExtractionResult>,
                         notes: &mut Vec<String>,
                         fetcher: &mut F|
     -> Result<RenderedArticleResult> {
        let (final_md, figures) = collect_article_figures(
            &path_a_md,
            &input.media,
            None,
            CONTENT_WIDTH,
            notes,
            fetcher,
        );
        let final_pages = if figures.is_empty() && final_md == path_a_md {
            source_pages
        } else {
            render_document_with_options(
                &input.title,
                DocCategory::Reading,
                DocKind::Markdown,
                &final_md,
                input.canonical_url.as_deref(),
                &figures,
                &reader_cfg.math_command,
            )?
            .len()
            .max(1)
        };
        Ok(RenderedArticleResult {
            final_title: input.title.clone(),
            final_markdown: final_md,
            final_pages,
            source_pages,
            path_used: path_used.into(),
            reason,
            extraction,
            figures,
        })
    };

    // Path A: keep original word for word (zero bot calls!).
    if source_pages <= reader_cfg.rewrite_over_pages {
        return finish_path_a(
            "kept_original",
            format!(
                "{source_pages} pages <= rewrite_over_pages ({})",
                reader_cfg.rewrite_over_pages
            ),
            None,
            notes,
            img_fetcher,
        );
    }

    // Path B: Extract key details & quotes (`search: None`, `images: &[]`).
    let extract_tmpl = load_prompt(prompts_dir, Path::new("."), PromptKind::Extract)?;
    let images_desc = format_media_for_prompt(&input.media);
    let extract_prompt = render_prompt(
        &extract_tmpl,
        &[("images", &images_desc), ("source", &input.cleaned_md)],
    );

    let raw_extract = match call_bot(
        gate,
        writer_bot,
        &BotRequest {
            system: "",
            prompt: &extract_prompt,
            images: &[],
            search: None,
            max_output_tokens: 4096,
        },
    ) {
        Ok(resp) => resp,
        Err(e) => {
            let reason = format!("extract bot call failed ({e:#}); kept full original");
            notes.push(format!("{}: {reason}", input.key));
            return finish_path_a("fallback_original", reason, None, notes, img_fetcher);
        }
    };

    let parsed_extract = match parse_json_loose::<ExtractionResult>(&raw_extract) {
        Ok(ext) => sanitize_extraction(ext, &input.cleaned_md, input.media.len()),
        Err(e) => {
            let reason = format!("extract JSON invalid ({e:#}); kept full original");
            notes.push(format!("{}: {reason}", input.key));
            return finish_path_a("fallback_original", reason, None, notes, img_fetcher);
        }
    };

    let source_words = input.cleaned_md.split_whitespace().count();
    let words_per_page = (source_words / source_pages.max(1)).max(180);
    let target_words = reader_cfg.condense_to_pages.max(1) * words_per_page;

    let condense_tmpl = load_prompt(prompts_dir, Path::new("."), PromptKind::Condense)?;
    let key_details_str = if parsed_extract.key_details.is_empty() {
        "(none)".to_string()
    } else {
        parsed_extract
            .key_details
            .iter()
            .map(|d| format!("- {d}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let quotes_str = if parsed_extract.quotes.is_empty() {
        "(none)".to_string()
    } else {
        parsed_extract
            .quotes
            .iter()
            .map(|q| {
                if q.by.is_empty() {
                    format!("- \"{}\"", q.text)
                } else {
                    format!("- \"{}\" — {}", q.text, q.by)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let figures_str = if parsed_extract.figures.is_empty() {
        "(none)".to_string()
    } else {
        parsed_extract
            .figures
            .iter()
            .filter_map(|&idx| {
                input
                    .media
                    .get(idx)
                    .map(|m| format!("fig:{idx} — {}", m.alt.as_deref().unwrap_or("figure")))
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let source_with_meta = format!(
        "Title: {}\nSource badge: {}\nAuthor: {}\nDate: {}\n\n{}",
        input.title,
        input.source_badge,
        input.author.as_deref().unwrap_or("Unknown"),
        input
            .published
            .as_deref()
            .map(short_date_label)
            .unwrap_or_else(|| "undated".into()),
        input.cleaned_md
    );

    let target_words_s = target_words.to_string();
    let target_pages_s = reader_cfg.condense_to_pages.to_string();
    let source_pages_s = source_pages.to_string();
    let url_s = input.canonical_url.as_deref().unwrap_or("(none)");

    let base_condense_prompt = render_prompt(
        &condense_tmpl,
        &[
            ("target_words", &target_words_s),
            ("target_pages", &target_pages_s),
            ("source_pages", &source_pages_s),
            ("url", url_s),
            ("key_details", &key_details_str),
            ("quotes", &quotes_str),
            ("figures", &figures_str),
            ("source", &source_with_meta),
        ],
    );

    // Condense Attempt 1 (`search: None`, `images: &[]`).
    let draft_1 = match call_bot(
        gate,
        writer_bot,
        &BotRequest {
            system: "",
            prompt: &base_condense_prompt,
            images: &[],
            search: None,
            max_output_tokens: 8192,
        },
    ) {
        Ok(d) => d,
        Err(e) => {
            let reason = format!("condense bot call failed ({e:#}); kept full original");
            notes.push(format!("{}: {reason}", input.key));
            return finish_path_a(
                "fallback_original",
                reason,
                Some(parsed_extract),
                notes,
                img_fetcher,
            );
        }
    };

    let title_1 = extract_markdown_h1(&draft_1).unwrap_or_else(|| input.title.clone());
    let pages_1 = render_document_with_options(
        &title_1,
        DocCategory::Reading,
        DocKind::Markdown,
        &draft_1,
        input.canonical_url.as_deref(),
        &HashMap::new(),
        &reader_cfg.math_command,
    )?
    .len()
    .max(1);

    let failures_1 = verify_condensed(
        &draft_1,
        &input.cleaned_md,
        &parsed_extract,
        input.media.len(),
        reader_cfg.condense_to_pages,
        pages_1,
    );

    if failures_1.is_empty() {
        let with_note = attach_bookmark_note_if_needed(&draft_1, input.bookmarked_note.as_deref());
        let (final_md, figures) = collect_article_figures(
            &with_note,
            &input.media,
            Some(&parsed_extract.figures),
            CONTENT_WIDTH,
            notes,
            img_fetcher,
        );
        let final_pages = if figures.is_empty() && final_md == draft_1 {
            pages_1
        } else {
            render_document_with_options(
                &title_1,
                DocCategory::Reading,
                DocKind::Markdown,
                &final_md,
                input.canonical_url.as_deref(),
                &figures,
                &reader_cfg.math_command,
            )?
            .len()
            .max(1)
        };
        return Ok(RenderedArticleResult {
            final_title: title_1,
            final_markdown: final_md,
            final_pages,
            source_pages,
            path_used: "condensed".into(),
            reason: format!("condensed from {source_pages} pages to {final_pages} pages"),
            extraction: Some(parsed_extract),
            figures,
        });
    }

    // Condense Attempt 2: Retry ONCE with explicit verifier failures appended (`search: None`).
    let failure_bullets = failures_1
        .iter()
        .map(|f| format!("- {f}"))
        .collect::<Vec<_>>()
        .join("\n");
    let retry_prompt = format!(
        "{base_condense_prompt}\n\nPREVIOUS DRAFT FAILED VERIFICATION — FIX EVERY ITEM BELOW:\n{failure_bullets}"
    );

    let draft_2 = match call_bot(
        gate,
        writer_bot,
        &BotRequest {
            system: "",
            prompt: &retry_prompt,
            images: &[],
            search: None,
            max_output_tokens: 8192,
        },
    ) {
        Ok(d) => d,
        Err(e) => {
            let reason = format!("condense retry failed ({e:#}); kept full original");
            notes.push(format!("{}: {reason}", input.key));
            return finish_path_a(
                "fallback_original",
                reason,
                Some(parsed_extract),
                notes,
                img_fetcher,
            );
        }
    };

    let title_2 = extract_markdown_h1(&draft_2).unwrap_or_else(|| input.title.clone());
    let pages_2 = render_document_with_options(
        &title_2,
        DocCategory::Reading,
        DocKind::Markdown,
        &draft_2,
        input.canonical_url.as_deref(),
        &HashMap::new(),
        &reader_cfg.math_command,
    )?
    .len()
    .max(1);

    let failures_2 = verify_condensed(
        &draft_2,
        &input.cleaned_md,
        &parsed_extract,
        input.media.len(),
        reader_cfg.condense_to_pages,
        pages_2,
    );

    if failures_2.is_empty() {
        let with_note = attach_bookmark_note_if_needed(&draft_2, input.bookmarked_note.as_deref());
        let (final_md, figures) = collect_article_figures(
            &with_note,
            &input.media,
            Some(&parsed_extract.figures),
            CONTENT_WIDTH,
            notes,
            img_fetcher,
        );
        let final_pages = if figures.is_empty() && final_md == draft_2 {
            pages_2
        } else {
            render_document_with_options(
                &title_2,
                DocCategory::Reading,
                DocKind::Markdown,
                &final_md,
                input.canonical_url.as_deref(),
                &figures,
                &reader_cfg.math_command,
            )?
            .len()
            .max(1)
        };
        return Ok(RenderedArticleResult {
            final_title: title_2,
            final_markdown: final_md,
            final_pages,
            source_pages,
            path_used: "condensed".into(),
            reason: format!(
                "condensed from {source_pages} pages to {final_pages} pages (after 1 verifier retry)"
            ),
            extraction: Some(parsed_extract),
            figures,
        });
    }

    // Attempt 2 also failed verification -> fall back to Path A (never a stub, never silent drop!).
    let reason = format!(
        "verifier failed twice ({}); fell back to {source_pages}-page original",
        failures_2.join("; ")
    );
    notes.push(format!("{}: {reason}", input.key));
    finish_path_a(
        "fallback_original",
        reason,
        Some(parsed_extract),
        notes,
        img_fetcher,
    )
}

fn attach_bookmark_note_if_needed(condensed_md: &str, bookmark_note: Option<&str>) -> String {
    let Some(note) = bookmark_note.map(str::trim).filter(|s| !s.is_empty()) else {
        return condensed_md.to_string();
    };
    if condensed_md.contains("Bookmarked:") {
        return condensed_md.to_string();
    }
    let mut out = String::with_capacity(condensed_md.len() + note.len() + 8);
    let mut inserted = false;
    for line in condensed_md.lines() {
        out.push_str(line);
        out.push('\n');
        let t = line.trim();
        if !inserted && t.starts_with('*') && t.ends_with('*') && !t.starts_with("**") {
            out.push('\n');
            out.push_str(note);
            out.push('\n');
            inserted = true;
        }
    }
    if !inserted {
        return format!("{note}\n\n{condensed_md}");
    }
    out.trim_end().to_string()
}

fn extract_markdown_h1(md: &str) -> Option<String> {
    for line in md.lines().take(8) {
        if let Some(rest) = line.trim().strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn format_media_for_prompt(media: &[MediaRef]) -> String {
    if media.is_empty() {
        return "(none)".into();
    }
    media
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let alt = m.alt.as_deref().unwrap_or("(no caption)");
            match (m.width, m.height) {
                (Some(w), Some(h)) => format!("{idx}: alt=\"{alt}\" ({w}x{h})"),
                _ => format!("{idx}: alt=\"{alt}\""),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_triage_call(
    candidates: &[Candidate],
    reader_cfg: &ReaderConfig,
    prompts_dir: &str,
    writer_bot: &BotConfig,
    gate: Option<&ReaderBotGate>,
    notes: &mut Vec<String>,
) -> Result<Vec<TriageVerdict>> {
    let tmpl = load_prompt(prompts_dir, Path::new("."), PromptKind::Triage)?;
    let interests = if reader_cfg.interests.is_empty() {
        "(general systems and AI engineering)".to_string()
    } else {
        reader_cfg
            .interests
            .iter()
            .map(|s| format!("- {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let avoid = if reader_cfg.avoid.is_empty() {
        "(none)".to_string()
    } else {
        reader_cfg
            .avoid
            .iter()
            .map(|s| format!("- {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let candidate_lines: Vec<String> = candidates
        .iter()
        .map(|c| {
            let snippet: String = c.text.chars().take(600).collect();
            serde_json::to_string(&json!({
                "key": c.key,
                "source": c.source,
                "title": c.title,
                "author": c.author,
                "snippet": snippet,
            }))
            .unwrap_or_default()
        })
        .collect();
    let max_s = reader_cfg.max_articles_per_run.max(1).to_string();
    let prompt = render_prompt(
        &tmpl,
        &[
            ("interests", &interests),
            ("avoid", &avoid),
            ("candidates", &candidate_lines.join("\n")),
            ("max_articles", &max_s),
        ],
    );

    // Untrusted candidate text: `search: None`, `images: &[]`.
    let raw = match call_bot(
        gate,
        writer_bot,
        &BotRequest {
            system: "",
            prompt: &prompt,
            images: &[],
            search: None,
            max_output_tokens: 2048,
        },
    ) {
        Ok(r) => r,
        Err(e) => {
            notes.push(format!(
                "triage bot call failed ({e:#}); falling back to source order"
            ));
            return Ok(fallback_triage_decisions(
                candidates,
                reader_cfg.max_articles_per_run.max(1),
            ));
        }
    };

    match parse_json_loose::<Vec<TriageVerdict>>(&raw) {
        Ok(verdicts) => Ok(verdicts),
        Err(e) => {
            notes.push(format!(
                "triage JSON invalid ({e:#}); falling back to source order"
            ));
            Ok(fallback_triage_decisions(
                candidates,
                reader_cfg.max_articles_per_run.max(1),
            ))
        }
    }
}

fn fallback_triage_decisions(candidates: &[Candidate], max_articles: usize) -> Vec<TriageVerdict> {
    candidates
        .iter()
        .enumerate()
        .map(|(idx, c)| TriageVerdict {
            key: c.key.clone(),
            verdict: if idx < max_articles {
                "article".into()
            } else {
                "skip".into()
            },
            why: "fallback selection after triage error".into(),
        })
        .collect()
}

fn expand_candidate(cand: &Candidate, notes: &mut Vec<String>) -> ExpandedArticleInput {
    let mut title = cand
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_title_from_candidate(cand));
    let mut author = cand.author.clone();
    let mut published = cand.published.clone();
    let mut canonical_url = cand.url.as_deref().map(|u| canonicalize_url(u, None));
    let mut cleaned_md = cand.text.clone();
    let mut media = cand.media.clone();
    let mut is_partial = false;
    let mut bookmarked_note = None;

    if cand.key.starts_with("arxiv:") {
        let arxiv_id = cand.key.strip_prefix("arxiv:").unwrap_or(&cand.key);
        let (md, m, partial) = expand_arxiv_html(arxiv_id, &cand.text);
        if !md.trim().is_empty() {
            cleaned_md = md;
        }
        if !m.is_empty() {
            media = m;
        }
        if partial {
            is_partial = true;
            notes.push(format!(
                "arXiv HTML unavailable for `{}`; keeping abstract as partial",
                cand.key
            ));
        }
    } else if let Some(outbound) = first_non_x_outbound_link(cand) {
        if cand.key.starts_with("x:") && cand.skip_triage && !cand.text.trim().is_empty() {
            let handle = cand
                .author
                .as_deref()
                .unwrap_or("author")
                .trim_start_matches('@');
            let quoted_post = cand.text.trim().replace('\n', "\n> ");
            bookmarked_note = Some(format!("> Bookmarked: @{handle} — {quoted_post}"));
        }

        match fetch_text(&outbound, FetchLimits::default()) {
            Ok(html) => {
                let ext = extract_readable_html(&html, Some(&outbound));
                if !ext.markdown.trim().is_empty() {
                    cleaned_md = ext.markdown;
                    if let Some(t) = ext.title.filter(|s| !s.trim().is_empty()) {
                        title = t;
                    }
                    if ext.author.is_some() {
                        author = ext.author;
                    }
                    if ext.published.is_some() {
                        published = ext.published;
                    }
                    canonical_url = ext
                        .canonical_url
                        .or_else(|| Some(canonicalize_url(&outbound, None)));
                    if !ext.media.is_empty() {
                        media = ext.media;
                    }
                } else {
                    is_partial = true;
                }
            }
            Err(e) => {
                is_partial = true;
                notes.push(format!(
                    "outbound expansion failed for `{}` -> `{outbound}` ({e:#}); marked partial",
                    cand.key
                ));
            }
        }
    } else if let Some(ref url) = canonical_url.clone() {
        let needs_full_fetch = !is_x_url(url)
            && (cleaned_md.trim().is_empty()
                || cleaned_md.len() < 4000
                || cleaned_md.trim_end().ends_with("...")
                || cleaned_md.trim_end().ends_with('…'));

        if needs_full_fetch {
            match fetch_text(url, FetchLimits::default()) {
                Ok(html) => {
                    let ext = extract_readable_html(&html, Some(url));
                    if !ext.markdown.trim().is_empty()
                        && (cleaned_md.trim().is_empty() || ext.markdown.len() >= cleaned_md.len())
                    {
                        cleaned_md = ext.markdown;
                        if cand.title.is_none() {
                            if let Some(t) = ext.title.filter(|s| !s.trim().is_empty()) {
                                title = t;
                            }
                        }
                        if author.is_none() {
                            author = ext.author;
                        }
                        if published.is_none() {
                            published = ext.published;
                        }
                        if let Some(cu) = ext.canonical_url {
                            canonical_url = Some(cu);
                        }
                        if !ext.media.is_empty() {
                            media = ext.media;
                        }
                    }
                }
                Err(e) => {
                    is_partial = true;
                    notes.push(format!(
                        "article fetch failed for `{url}` ({e:#}); keeping summary as partial"
                    ));
                }
            }
        }
    }

    ExpandedArticleInput {
        key: cand.key.clone(),
        source_badge: cand.source.clone(),
        title,
        author,
        published,
        canonical_url,
        bookmarked_note,
        cleaned_md,
        media,
        is_partial,
    }
}

fn first_non_x_outbound_link(cand: &Candidate) -> Option<String> {
    cand.links
        .iter()
        .map(|u| u.trim())
        .find(|u| (u.starts_with("http://") || u.starts_with("https://")) && !is_x_url(u))
        .map(str::to_string)
}

fn is_x_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower)
        .split('/')
        .next()
        .unwrap_or("");
    let bare = host.strip_prefix("www.").unwrap_or(host);
    matches!(bare, "x.com" | "twitter.com" | "mobile.twitter.com")
}

fn fallback_title_from_candidate(cand: &Candidate) -> String {
    let first_line = cand
        .text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(&cand.source);
    let clean = first_line.trim_start_matches('#').trim();
    let snippet: String = clean.chars().take(72).collect();
    if snippet.is_empty() {
        format!("{} Reading", cand.source)
    } else {
        snippet
    }
}

fn matches_source_filter(idx: usize, source: &ReaderSourceConfig, filter: &str) -> bool {
    let needle = filter.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return true;
    }
    let kind_name = source_kind_name(source.kind);
    if kind_name == needle || kind_name.replace('_', "") == needle.replace(['_', '-'], "") {
        return true;
    }
    if let Some(ref name) = source.name {
        if name.trim().eq_ignore_ascii_case(&needle) || name.to_ascii_lowercase().contains(&needle)
        {
            return true;
        }
    }
    source_config_id(idx, source).eq_ignore_ascii_case(&needle)
}

pub(crate) fn source_kind_name(kind: ReaderSourceKind) -> &'static str {
    match kind {
        ReaderSourceKind::XBookmarks => "x_bookmarks",
        ReaderSourceKind::XTimeline => "x_timeline",
        ReaderSourceKind::Rss => "rss",
        ReaderSourceKind::Arxiv => "arxiv",
        ReaderSourceKind::Search => "search",
    }
}

fn is_source_due(
    sid: &str,
    source: &ReaderSourceConfig,
    reader_cfg: &ReaderConfig,
    state: &ReaderStateFile,
    opts: &ReaderRunOptions,
    now_epoch: i64,
) -> bool {
    if opts.force_all_due || opts.source_filter.is_some() || opts.dry_run {
        return true;
    }
    let Some(&last_ts) = state.last_run.get(sid) else {
        return true;
    };
    let cadence_raw = source
        .every
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(reader_cfg.every.trim());
    let interval = parse_duration(cadence_raw).unwrap_or(Duration::from_secs(6 * 3600));
    now_epoch.saturating_sub(last_ts) >= interval.as_secs() as i64
}

fn resolve_prompts_dir(data_dir: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(rest)
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            p
        } else {
            data_dir.join(p)
        }
    };
    expanded.display().to_string()
}

fn format_dry_run_report(
    candidates: &[Candidate],
    verdicts: &[TriageVerdict],
    first_article: Option<&DryRunArticlePreview>,
    brief_md: Option<&str>,
    notes: &[String],
) -> String {
    let mut out = String::new();
    out.push_str("=== KAINOTE READER DRY RUN ===\n\n");
    out.push_str(&format!("Candidates ({}):\n", candidates.len()));
    if candidates.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for c in candidates {
            out.push_str(&format!(
                "  - [{}] {} ({})\n",
                c.source,
                c.title.as_deref().unwrap_or("(untitled)"),
                c.key
            ));
        }
    }

    out.push_str(&format!("\nTriage Verdicts ({}):\n", verdicts.len()));
    if verdicts.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for v in verdicts {
            out.push_str(&format!("  - {} => {} ({})\n", v.key, v.verdict, v.why));
        }
    }

    if !notes.is_empty() {
        out.push_str("\nNotes:\n");
        for n in notes {
            out.push_str(&format!("  - {n}\n"));
        }
    }

    if let Some(preview) = first_article {
        out.push_str(&format!(
            "\n=== FIRST ARTICLE PREVIEW ({}, {} pages from {} source pages) ===\n",
            preview.outcome.path, preview.outcome.pages, preview.outcome.source_pages
        ));
        out.push_str(&format!("Reason: {}\n", preview.outcome.reason));
        if let Some(ref ext) = preview.extraction {
            if let Ok(ext_json) = serde_json::to_string_pretty(ext) {
                out.push_str("\n--- Extraction JSON ---\n");
                out.push_str(&ext_json);
                out.push('\n');
            }
        }
        out.push_str("\n--- Rendered Markdown ---\n");
        out.push_str(&preview.markdown);
        out.push('\n');
    }

    if let Some(b_md) = brief_md {
        out.push_str("\n=== X BRIEF PREVIEW ===\n");
        out.push_str(b_md);
        out.push('\n');
    }

    out
}

struct BriefRunCtx<'a> {
    store: &'a Store,
    data_dir: &'a Path,
    reader_cfg: &'a ReaderConfig,
    prompts_dir: &'a str,
    writer_bot: &'a BotConfig,
    gate: Option<&'a ReaderBotGate>,
    dry_run: bool,
    now_epoch: i64,
    state: &'a mut ReaderStateFile,
    report: &'a mut ReaderRunReport,
}

fn process_x_brief(
    brief_cands: &[&Candidate],
    expanded_titles: &HashMap<String, String>,
    ctx: &mut BriefRunCtx<'_>,
) -> Result<Option<String>> {
    let date_str = chrono::DateTime::<Utc>::from_timestamp(ctx.now_epoch, 0)
        .unwrap_or_else(Utc::now)
        .format("%Y-%m-%d")
        .to_string();
    let title = format!("X brief — {date_str}");
    let interests = if ctx.reader_cfg.interests.is_empty() {
        "Systems engineering, databases, and AI research".to_string()
    } else {
        ctx.reader_cfg.interests.join("; ")
    };
    let posts_jsonl = brief_cands
        .iter()
        .map(|c| {
            let mut obj = json!({"handle": c.author.as_deref().unwrap_or("@x_user"), "text": c.text, "published": c.published});
            if let Some(exp) = expanded_titles.get(&c.key) {
                obj["expanded_article_title"] = json!(exp);
            }
            serde_json::to_string(&obj).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let posts_src = brief_cands
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let tmpl = load_prompt(ctx.prompts_dir, ctx.data_dir, PromptKind::Brief)?;
    let base_prompt = render_prompt(
        &tmpl,
        &[
            ("interests", &interests),
            ("date", &date_str),
            ("posts", &posts_jsonl),
        ],
    );

    let (mut cur_prompt, mut chosen, mut last_err) = (base_prompt.clone(), None, String::new());
    for attempt in 0..2 {
        let req = BotRequest {
            system: "",
            prompt: &cur_prompt,
            images: &[],
            search: None,
            max_output_tokens: 4096,
        };
        match call_bot(ctx.gate, ctx.writer_bot, &req) {
            Ok(draft) => {
                let fails = verify_brief(&draft, &posts_src);
                if fails.is_empty() {
                    let msg = if attempt == 0 {
                        "verified X brief"
                    } else {
                        "verified X brief (after 1 retry)"
                    };
                    chosen = Some((draft, "brief".to_string(), msg.to_string()));
                    break;
                }
                last_err = format!("brief verifier failed twice ({})", fails.join("; "));
                let bullets = fails
                    .iter()
                    .map(|f| format!("- {f}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                cur_prompt = format!("{base_prompt}\n\nPREVIOUS BRIEF FAILED VERIFICATION — FIX EVERY ITEM BELOW:\n{bullets}");
            }
            Err(e) => {
                last_err = format!("brief bot call failed ({e:#})");
                break;
            }
        }
    }
    let (final_md, path_used, reason) = chosen.unwrap_or_else(|| {
        let r = format!("{last_err}; used verbatim digest");
        ctx.report.notes.push(r.clone());
        (
            build_verbatim_brief(&title, brief_cands, expanded_titles),
            "fallback_brief".into(),
            r,
        )
    });

    let pages = render_document(
        &title,
        DocCategory::Reading,
        DocKind::Markdown,
        &final_md,
        None,
    )?
    .len()
    .max(1);
    let mut outcome = ArticleRunOutcome {
        key: format!("x_brief:{date_str}"),
        title: title.clone(),
        source: "X BRIEF".into(),
        path: path_used.clone(),
        pages,
        source_pages: pages,
        partial: false,
        doc_id: None,
        reason: reason.clone(),
    };
    if ctx.dry_run {
        ctx.report.outcomes.push(outcome);
        return Ok(Some(final_md));
    }

    let push_resp = ctx.store.push_doc(PushDocRequest {
        title: title.clone(),
        category: DocCategory::Reading,
        kind: DocKind::Markdown,
        content: final_md,
        source_path: None,
        source_url: None,
        author: None,
        source: Some("X BRIEF".into()),
    })?;
    for c in brief_cands {
        ctx.state.mark_seen(c.key.clone(), ctx.now_epoch);
    }
    ctx.state.record_outcome(format!(
        "{title} (X BRIEF) -> {path_used} ({} pages) — {reason}",
        push_resp.page_count
    ));
    ctx.state.save(ctx.data_dir)?;
    outcome.pages = push_resp.page_count;
    outcome.doc_id = Some(push_resp.id);
    ctx.report.outcomes.push(outcome);
    ctx.report.pushed_docs.push(push_resp.summary);
    Ok(None)
}

fn build_verbatim_brief(
    title: &str,
    brief_cands: &[&Candidate],
    expanded_titles: &HashMap<String, String>,
) -> String {
    let mut out = format!("# {title}\n\n## Timeline digest");
    for c in brief_cands {
        let raw_h = c.author.as_deref().unwrap_or("@x_user");
        let handle = if raw_h.starts_with('@') {
            raw_h.to_string()
        } else {
            format!("@{raw_h}")
        };
        let clean = c.text.replace("https://", "").replace("http://", "");
        out.push_str(&format!("\n\n**{handle}** — {}", clean.trim()));
        if let Some(exp) = expanded_titles.get(&c.key) {
            out.push_str(&format!(" → Full article: \"{exp}\""));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::rc::Rc;
    use uuid::Uuid;

    use crate::bots::{with_mock, BotKind};

    fn dummy_writer_bot() -> BotConfig {
        BotConfig {
            kind: BotKind::Cli,
            command: vec!["mock-writer".into()],
            base_url: None,
            model: None,
            api_key: None,
            search: Vec::new(),
            timeout: "10s".into(),
        }
    }

    fn build_six_page_article_markdown() -> String {
        let mut sections = Vec::new();
        sections.push(
            "RocksDB compaction is a scheduling problem under heavy write bursts. \
             Marc Brooker wrote: \"Compaction isn't free — every background merge competes with \
             foreground reads.\" Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s \
             while RocksDB space amplification stayed below 1.15x."
                .to_string(),
        );
        for sec in 1..=14 {
            sections.push(format!("## Section {sec}: Compaction Scheduling Analysis"));
            for p in 1..=3 {
                sections.push(format!(
                    "Paragraph {p} in section {sec} examines how LSM storage engines balance \
                     memtable flushes, level zero file counts, read cache invalidation, and \
                     background NVMe bandwidth budgets across sustained write workloads without \
                     stalling client transactions or exhausting local block cache capacity."
                ));
            }
        }
        sections.join("\n\n")
    }

    fn extract_body_from_path_a<'a>(path_a_md: &'a str, url: &str) -> &'a str {
        let first_star = path_a_md.find("\n\n*").expect("missing italic subtitle");
        let after_star = &path_a_md[first_star + 3..];
        let close_star = after_star.find("*\n\n").expect("missing subtitle close");
        let body_and_footer = &after_star[close_star + 3..];
        let footer = format!("\n\nSource: {url}");
        body_and_footer
            .strip_suffix(&footer)
            .expect("missing trailing Source line")
    }

    #[test]
    fn short_original_uses_path_a_byte_for_byte_with_zero_bot_calls() {
        let fixture_html = r#"<!doctype html>
<html>
<head><title>Bounded Loads in LSM Compaction</title></head>
<body>
  <nav>Home | Archive | Subscribe</nav>
  <div class="cookie-banner">Accept all tracking cookies</div>
  <article>
    <h2>Why Bounded Compaction Matters</h2>
    <p> Tail latency spikes happen when L0 compaction starves foreground point lookups. </p>
    <p> Pacing background merges keeps p99 read latency predictable at 9 ms. </p>
  </article>
  <div class="share-widget">Share on X | LinkedIn</div>
  <footer>Copyright 2026</footer>
</body>
</html>"#;

        let url = "https://brooker.co.za/blog/bounded-compaction";
        let extracted = extract_readable_html(fixture_html, Some(url));
        assert!(!extracted.markdown.contains("Accept all tracking cookies"));
        assert!(!extracted.markdown.contains("Share on X"));
        assert!(!extracted.markdown.contains("Home | Archive"));

        let input = ExpandedArticleInput {
            key: format!("url:{url}"),
            source_badge: "BROOKER".into(),
            title: extracted.title.unwrap(),
            author: Some("Marc Brooker".into()),
            published: Some("2026-12-04".into()),
            canonical_url: Some(url.into()),
            bookmarked_note: None,
            cleaned_md: extracted.markdown.clone(),
            media: Vec::new(),
            is_partial: false,
        };

        let mut notes = Vec::new();
        let res = with_mock(
            |_bot, _req| panic!("Path A (<= rewrite_over_pages) must make ZERO bot calls!"),
            || {
                keep_or_condense_article(
                    &input,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes,
                )
                .unwrap()
            },
        );

        assert_eq!(res.path_used, "kept_original");
        assert!(res.source_pages <= 5);
        assert_eq!(res.final_pages, res.source_pages);
        let body_slice = extract_body_from_path_a(&res.final_markdown, url);
        assert_eq!(
            body_slice.as_bytes(),
            extracted.markdown.as_bytes(),
            "Path A body must be byte-for-byte identical to boilerplate-cleaned original"
        );
    }

    #[test]
    fn six_page_original_uses_path_b_and_respects_configurable_threshold() {
        let long_md = build_six_page_article_markdown();
        let url = "https://brooker.co.za/blog/six-pages";
        let input = ExpandedArticleInput {
            key: format!("url:{url}"),
            source_badge: "BROOKER".into(),
            title: "Six Page Compaction Study".into(),
            author: Some("Marc Brooker".into()),
            published: Some("2026-12-04".into()),
            canonical_url: Some(url.into()),
            bookmarked_note: None,
            cleaned_md: long_md,
            media: Vec::new(),
            is_partial: false,
        };

        // 1. Default `rewrite_over_pages = 5` -> 6+ pages triggers Path B (`extract` + `condense`).
        let calls = Rc::new(Cell::new(0usize));
        let calls_mock = Rc::clone(&calls);
        let mut notes = Vec::new();
        let res_b = with_mock(
            move |_bot, req| {
                // Security invariant: untrusted article text MUST have `search: None` and `images: &[]`!
                assert!(
                    req.search.is_none(),
                    "article bot call must disable search tools"
                );
                assert!(
                    req.images.is_empty(),
                    "article bot call must pass empty images"
                );
                let idx = calls_mock.get();
                calls_mock.set(idx + 1);
                if idx == 0 {
                    Ok(r#"{
                        "key_details": [
                            "p99 latency fell from 41 ms to 9 ms at 50,000 writes/s",
                            "RocksDB space amplification stayed below 1.15x"
                        ],
                        "quotes": [
                            {"text": "Compaction isn't free — every background merge competes with foreground reads.", "by": "Marc Brooker", "why": "important"}
                        ],
                        "figures": []
                    }"#.into())
                } else {
                    Ok("# Six Page Compaction Study\n\n\
                        *BROOKER · Marc Brooker · 2026-12-04 · condensed from 6 pages*\n\n\
                        ## Key points\n\n\
                        - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s.\n\
                        - RocksDB space amplification stayed below 1.15x under write bursts.\n\n\
                        ## Scheduling\n\n\
                        RocksDB paces background compaction carefully.\n\n\
                        > \"Compaction isn't free — every background merge competes with foreground reads.\"\n\
                        > — Marc Brooker\n\n\
                        Source: https://brooker.co.za/blog/six-pages"
                        .into())
                }
            },
            || {
                keep_or_condense_article(
                    &input,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes,
                )
                .unwrap()
            },
        );

        assert!(
            res_b.source_pages >= 6,
            "expected >= 6 pages, got {}",
            res_b.source_pages
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(res_b.path_used, "condensed");
        assert!(res_b.final_pages <= 2);

        // 2. Raising `rewrite_over_pages` above `source_pages` keeps the exact same original on Path A!
        let high_threshold_cfg = ReaderConfig {
            rewrite_over_pages: res_b.source_pages + 1,
            ..ReaderConfig::default()
        };
        let res_a = with_mock(
            |_bot, _req| panic!("must not call bot when source_pages <= rewrite_over_pages"),
            || {
                keep_or_condense_article(
                    &input,
                    &high_threshold_cfg,
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes,
                )
                .unwrap()
            },
        );
        assert_eq!(res_a.path_used, "kept_original");
        assert_eq!(res_a.final_pages, res_b.source_pages);
    }

    #[test]
    fn verifier_retries_once_with_failures_then_succeeds_or_falls_back_to_original() {
        let long_md = build_six_page_article_markdown();
        let url = "https://brooker.co.za/blog/retry-test";
        let input = ExpandedArticleInput {
            key: format!("url:{url}"),
            source_badge: "BROOKER".into(),
            title: "Verifier Retry Study".into(),
            author: Some("Marc Brooker".into()),
            published: Some("2026-12-04".into()),
            canonical_url: Some(url.into()),
            bookmarked_note: None,
            cleaned_md: long_md.clone(),
            media: Vec::new(),
            is_partial: false,
        };

        let extract_json = r#"{
            "key_details": [
                "p99 latency fell from 41 ms to 9 ms at 50,000 writes/s",
                "RocksDB space amplification stayed below 1.15x"
            ],
            "quotes": [
                {"text": "Compaction isn't free — every background merge competes with foreground reads.", "by": "Marc Brooker", "why": "important"}
            ],
            "figures": []
        }"#;

        // Case 1: Attempt 1 fails verification (invented 888 + missing 1.15x detail) -> Attempt 2 fixes -> condensed!
        let step = Rc::new(Cell::new(0usize));
        let step_mock = Rc::clone(&step);
        let mut notes1 = Vec::new();
        let ok_after_retry = with_mock(
            move |_bot, req| {
                assert!(req.search.is_none());
                let cur = step_mock.get();
                step_mock.set(cur + 1);
                match cur {
                    0 => Ok(extract_json.into()),
                    1 => Ok("# Verifier Retry Study\n\n\
                        *BROOKER · condensed from 6 pages*\n\n\
                        ## Key points\n\n\
                        - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s with 888 threads.\n\n\
                        > \"Compaction isn't free — every background merge competes with foreground reads.\"\n\
                        > — Marc Brooker\n\n\
                        Source: https://brooker.co.za/blog/retry-test"
                        .into()),
                    2 => {
                        assert!(req.prompt.contains("PREVIOUS DRAFT FAILED VERIFICATION"));
                        assert!(req.prompt.contains("888"));
                        assert!(req.prompt.contains(
                            "missing key detail: RocksDB space amplification stayed below 1.15x"
                        ));
                        Ok("# Verifier Retry Study\n\n\
                            *BROOKER · Marc Brooker · condensed from 6 pages*\n\n\
                            ## Key points\n\n\
                            - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s.\n\
                            - RocksDB space amplification stayed below 1.15x.\n\n\
                            > \"Compaction isn't free — every background merge competes with foreground reads.\"\n\
                            > — Marc Brooker\n\n\
                            Source: https://brooker.co.za/blog/retry-test"
                            .into())
                    }
                    _ => panic!("unexpected extra bot call"),
                }
            },
            || {
                keep_or_condense_article(
                    &input,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes1,
                )
                .unwrap()
            },
        );
        assert_eq!(step.get(), 3);
        assert_eq!(ok_after_retry.path_used, "condensed");

        // Case 2: Both condense attempts fail verification -> falls back to full Path A original (never a stub!)
        let step2 = Rc::new(Cell::new(0usize));
        let step2_mock = Rc::clone(&step2);
        let mut notes2 = Vec::new();
        let fallback_res = with_mock(
            move |_bot, _req| {
                let cur = step2_mock.get();
                step2_mock.set(cur + 1);
                if cur == 0 {
                    Ok(extract_json.into())
                } else {
                    Ok("# Bad Draft\n\nInvented 7777 ms and omitted every quote.\n\nSource: https://brooker.co.za/blog/retry-test".into())
                }
            },
            || {
                keep_or_condense_article(
                    &input,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes2,
                )
                .unwrap()
            },
        );
        assert_eq!(step2.get(), 3);
        assert_eq!(fallback_res.path_used, "fallback_original");
        assert_eq!(fallback_res.final_pages, fallback_res.source_pages);
        assert!(!fallback_res.final_markdown.contains("7777"));
        assert_eq!(
            extract_body_from_path_a(&fallback_res.final_markdown, url),
            long_md
        );

        // Case 3: Bot error during extract/condense never leaks error text into article content
        let mut notes3 = Vec::new();
        let err_fallback = with_mock(
            |_bot, _req| anyhow::bail!("simulated CLI timeout error 504"),
            || {
                keep_or_condense_article(
                    &input,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes3,
                )
                .unwrap()
            },
        );
        assert_eq!(err_fallback.path_used, "fallback_original");
        assert!(!err_fallback.final_markdown.contains("504"));
        assert_eq!(
            extract_body_from_path_a(&err_fallback.final_markdown, url),
            long_md
        );
    }

    fn spawn_fixture_rss_and_article_server(
        max_requests: usize,
    ) -> (String, thread::JoinHandle<()>) {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("failed binding local fixture server");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_rss = base.clone();

        let handle = thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                // Drain HTTP request line and headers cleanly before replying.
                let _ = reader.read_line(&mut req_line);
                loop {
                    let mut hdr = String::new();
                    let n = reader.read_line(&mut hdr).unwrap_or(0);
                    if n == 0 || hdr.trim().is_empty() {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let (ctype, body) = if path.starts_with("/rss.xml") {
                    let xml = format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Marc Brooker</title>
    <item>
      <title>Deterministic Simulation for Storage Engines</title>
      <link>{base_for_rss}/posts/sim.html?utm_source=rss</link>
      <pubDate>2026-12-04</pubDate>
      <description>Short feed teaser...</description>
    </item>
  </channel>
</rss>"#
                    );
                    ("application/rss+xml; charset=utf-8", xml)
                } else {
                    let html = r#"<!doctype html>
<html>
<head><title>Deterministic Simulation for Storage Engines</title></head>
<body>
  <nav>Top Menu</nav>
  <div class="cookie-banner">Cookie Policy</div>
  <article>
    <h2>Why Deterministic Testing Finds Recovery Bugs</h2>
    <p>Fault-injected disk reordering catches subtle WAL truncation bugs in minutes instead of months.</p>
    <p>Every seed replays the exact same schedule on a single thread.</p>
  </article>
</body>
</html>"#
                        .to_string();
                    ("text/html; charset=utf-8", html)
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                // Ignore broken pipe if client closes connection early.
                let _ = stream.write_all(resp.as_bytes());
                // Ignore flush error on closed socket.
                let _ = stream.flush();
            }
        });

        (base, handle)
    }

    #[test]
    fn end_to_end_pipeline_dry_run_push_badges_and_seen_dedupe() {
        let tmp = std::env::temp_dir().join(format!("kainote_reader_e2e_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();

        // 5 HTTP requests total: 2 for dry-run (RSS + HTML), 2 for real run (RSS + HTML), 1 for repeat run (RSS only, seen!)
        let (base_url, server_handle) = spawn_fixture_rss_and_article_server(5);

        let mut cfg = AppConfig::load_or_create(&tmp).unwrap();
        cfg.reader.sources = vec![
            ReaderSourceConfig {
                kind: ReaderSourceKind::XBookmarks,
                name: None,
                every: Some("1h".into()),
                limit: None,
                enabled: true,
                url: None,
                categories: Vec::new(),
                query: None,
                mode: None,
            },
            ReaderSourceConfig {
                kind: ReaderSourceKind::Rss,
                name: Some("Marc Brooker".into()),
                every: Some("6h".into()),
                limit: Some(5),
                enabled: true,
                url: Some(format!("{base_url}/rss.xml")),
                categories: Vec::new(),
                query: None,
                mode: None,
            },
        ];
        cfg.save(&tmp).unwrap();

        let canonical_article_url = format!("{base_url}/posts/sim.html");
        let expected_key = format!("url:{canonical_article_url}");

        crate::net::with_test_loopback_allowed(|| {
            // 1. `--dry-run` renders preview, skips XBookmarks cleanly, pushes NOTHING, and writes NO state.json!
            let key_for_mock = expected_key.clone();
            let dry_rep = with_mock(
                move |_bot, req| {
                    assert!(req.search.is_none());
                    assert!(req.images.is_empty());
                    Ok(format!(
                        r#"[{{"key": "{key_for_mock}", "verdict": "article", "why": "storage simulation"}}]"#
                    ))
                },
                || {
                    run_reader_pipeline(
                        &store,
                        &tmp,
                        &ReaderRunOptions {
                            dry_run: true,
                            ..ReaderRunOptions::default()
                        },
                    )
                    .unwrap()
                },
            );

            assert!(dry_rep.pushed_docs.is_empty());
            assert!(store.list_docs().unwrap().is_empty());
            assert!(!tmp.join("reader/state.json").exists());
            assert!(dry_rep
                .notes
                .iter()
                .any(|n| n.contains("X source skipped (not logged in)")));
            let dry_text = dry_rep.dry_run_output.expect("expected dry_run_output");
            assert!(dry_text.contains("Deterministic Simulation for Storage Engines"));
            assert!(dry_text.contains("kept_original"));

            // 2. Real run pushes `DocCategory::Reading` with `source = Some("MARC BROOKER")` and persists `seen`.
            let key_for_real = expected_key.clone();
            let real_rep = with_mock(
                move |_bot, req| {
                    assert!(req.search.is_none());
                    Ok(format!(
                        r#"[{{"key": "{key_for_real}", "verdict": "article", "why": "storage simulation"}}]"#
                    ))
                },
                || {
                    run_reader_pipeline(
                        &store,
                        &tmp,
                        &ReaderRunOptions {
                            force_all_due: true,
                            ..ReaderRunOptions::default()
                        },
                    )
                    .unwrap()
                },
            );

            assert_eq!(real_rep.pushed_docs.len(), 1);
            let summary = &real_rep.pushed_docs[0];
            assert_eq!(summary.category, DocCategory::Reading);
            assert_eq!(summary.source.as_deref(), Some("MARC BROOKER"));
            assert_eq!(
                summary.source_url.as_deref(),
                Some(canonical_article_url.as_str())
            );

            let saved_md =
                fs::read_to_string(store.doc_dir(&summary.id).join("source.txt")).unwrap();
            assert!(saved_md.contains("WAL truncation bugs"));
            assert!(!saved_md.contains("Cookie Policy"));
            assert!(!saved_md.contains("Top Menu"));

            let state = ReaderStateFile::load(&tmp).unwrap();
            assert!(state.is_seen(&expected_key));
            assert_eq!(state.last_outcomes.len(), 1);
            assert!(state.last_outcomes[0].contains("kept_original"));

            // 3. Re-running with `force_all_due = true` skips already-seen URL with ZERO triage bot calls!
            let repeat_rep = with_mock(
                |_bot, _req| panic!("seen item must be filtered before triage!"),
                || {
                    run_reader_pipeline(
                        &store,
                        &tmp,
                        &ReaderRunOptions {
                            force_all_due: true,
                            ..ReaderRunOptions::default()
                        },
                    )
                    .unwrap()
                },
            );
            assert_eq!(repeat_rep.candidates_collected, 1);
            assert_eq!(repeat_rep.candidates_unseen, 0);
            assert!(repeat_rep.pushed_docs.is_empty());
            assert_eq!(store.list_docs().unwrap().len(), 1);
        });

        server_handle.join().unwrap();
        // Best-effort cleanup of temporary test directory.
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pipeline_fetches_all_surviving_path_a_figures_and_only_referenced_extracted_path_b_figures()
    {
        use image::codecs::png::PngEncoder;
        use image::{ExtendedColorType, ImageEncoder};
        use std::cell::RefCell;

        let make_png = |w: u32, h: u32| -> Vec<u8> {
            let mut rgb = vec![200u8; (w * h * 3) as usize];
            for (i, px) in rgb.iter_mut().enumerate() {
                *px = ((i * 37) % 255) as u8;
            }
            let mut out = Vec::new();
            PngEncoder::new(&mut out)
                .write_image(&rgb, w, h, ExtendedColorType::Rgb8)
                .unwrap();
            out
        };
        let valid_png = make_png(320, 240);
        let tiny_png = make_png(64, 64);
        let hits: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let mut fetcher = |url: &str| -> Result<Vec<u8>> {
            hits.borrow_mut().push(url.to_string());
            if url.contains("tiny") {
                Ok(tiny_png.clone())
            } else {
                Ok(valid_png.clone())
            }
        };

        // 1. Path A: keeps good0, filters tiny1 after decode (replacing with caption), skips /ads/ URL without fetch.
        let mut notes_a = Vec::new();
        let input_a = ExpandedArticleInput {
            key: "url:https://example.com/a".into(),
            source_badge: "BLOG".into(),
            title: "Path A Figures".into(),
            author: None,
            published: None,
            canonical_url: Some("https://example.com/a".into()),
            bookmarked_note: None,
            cleaned_md:
                "Intro.\n\n![Throughput chart](fig:0)\n\n![Tiny icon](fig:1)\n\n![Ad](fig:2)".into(),
            media: vec![
                MediaRef {
                    url: "https://example.com/img/good0.png".into(),
                    alt: Some("Throughput chart".into()),
                    width: None,
                    height: None,
                },
                MediaRef {
                    url: "https://example.com/img/tiny1.png".into(),
                    alt: Some("Tiny icon".into()),
                    width: None,
                    height: None,
                },
                MediaRef {
                    url: "https://example.com/ads/banner.png".into(),
                    alt: Some("Ad".into()),
                    width: None,
                    height: None,
                },
            ],
            is_partial: false,
        };
        let res_a = keep_or_condense_article_with_fetcher(
            &input_a,
            &ReaderConfig::default(),
            "",
            &dummy_writer_bot(),
            None,
            &mut notes_a,
            &mut fetcher,
        )
        .unwrap();
        assert_eq!(res_a.path_used, "kept_original");
        assert!(res_a.figures.contains_key("fig:0"));
        assert_eq!(res_a.figures.len(), 1);
        assert!(res_a.final_markdown.contains("![Throughput chart](fig:0)"));
        assert!(res_a.final_markdown.contains("*Tiny icon*"));

        // 2. Path B: extraction lists [0, 1], condensed_md references fig:1 (and unextracted fig:2 stays out) -> ONLY fig:1 is fetched!
        let mut long_md = build_six_page_article_markdown();
        long_md
            .push_str("\n\n![Latency cdf](fig:0)\n\n![Compaction tiers](fig:1)\n\n![Photo](fig:2)");
        let input_b = ExpandedArticleInput {
            key: "url:https://brooker.co.za/blog/figs".into(),
            source_badge: "BROOKER".into(),
            title: "Six Page With Figures".into(),
            author: Some("Marc Brooker".into()),
            published: Some("2026-12-04".into()),
            canonical_url: Some("https://brooker.co.za/blog/figs".into()),
            bookmarked_note: None,
            cleaned_md: long_md,
            media: vec![
                MediaRef {
                    url: "https://brooker.co.za/img/fig0.png".into(),
                    alt: Some("Latency cdf".into()),
                    width: Some(640),
                    height: Some(400),
                },
                MediaRef {
                    url: "https://brooker.co.za/img/fig1.png".into(),
                    alt: Some("Compaction tiers".into()),
                    width: Some(640),
                    height: Some(400),
                },
                MediaRef {
                    url: "https://brooker.co.za/img/fig2.png".into(),
                    alt: Some("Photo".into()),
                    width: Some(640),
                    height: Some(400),
                },
            ],
            is_partial: false,
        };
        let step = Rc::new(Cell::new(0usize));
        let step_m = Rc::clone(&step);
        let mut notes_b = Vec::new();
        let res_b = with_mock(
            move |_bot, _req| {
                let idx = step_m.get();
                step_m.set(idx + 1);
                if idx == 0 {
                    Ok(r#"{
                        "key_details": ["p99 latency fell from 41 ms to 9 ms at 50,000 writes/s"],
                        "quotes": [{"text": "Compaction isn't free — every background merge competes with foreground reads.", "by": "Marc Brooker", "why": "key"}],
                        "figures": [0, 1]
                    }"#.into())
                } else {
                    Ok("# Six Page With Figures\n\n\
                        *BROOKER · Marc Brooker · condensed from 6 pages*\n\n\
                        ## Key points\n\n\
                        - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s.\n\n\
                        ![Compaction tiers](fig:1)\n\n\
                        > \"Compaction isn't free — every background merge competes with foreground reads.\"\n\
                        > — Marc Brooker\n\n\
                        Source: https://brooker.co.za/blog/figs"
                        .into())
                }
            },
            || {
                keep_or_condense_article_with_fetcher(
                    &input_b,
                    &ReaderConfig::default(),
                    "",
                    &dummy_writer_bot(),
                    None,
                    &mut notes_b,
                    &mut fetcher,
                )
                .unwrap()
            },
        );
        assert_eq!(res_b.path_used, "condensed");
        assert_eq!(res_b.figures.keys().collect::<Vec<_>>(), vec!["fig:1"]);
        assert_eq!(
            *hits.borrow(),
            vec![
                "https://example.com/img/good0.png",
                "https://example.com/img/tiny1.png",
                "https://brooker.co.za/img/fig1.png",
            ]
        );
    }

    #[test]
    fn x_timeline_brief_mode_expands_article_verifies_quotes_retries_and_updates_since_id() {
        use crate::reader::x::{save_x_token, with_x_http_mock, XTokenFile};

        const TIMELINE_P1: &str = include_str!("../../tests/fixtures/reader/x_timeline_page1.json");
        let tmp = std::env::temp_dir().join(format!("kainote_xbrief_e2e_{}", Uuid::new_v4()));
        let store = Store::open(tmp.clone()).unwrap();

        let mut cfg = AppConfig::load_or_create(&tmp).unwrap();
        cfg.reader.sources = vec![ReaderSourceConfig {
            kind: ReaderSourceKind::XTimeline,
            name: None,
            every: Some("6h".into()),
            limit: Some(50),
            enabled: true,
            url: None,
            categories: Vec::new(),
            query: None,
            mode: Some("brief".into()),
        }];
        cfg.save(&tmp).unwrap();

        let now_epoch = 1_796_385_600i64; // 2026-12-04T12:00:00Z
        save_x_token(
            &tmp,
            &XTokenFile {
                access_token: "tok_brief_test".into(),
                refresh_token: "ref_brief_test".into(),
                expires_at_epoch: Utc::now().timestamp() + 7200,
                user_id: "888".into(),
                username: "kaivalya".into(),
                scope: "tweet.read users.read offline.access".into(),
            },
        )
        .unwrap();

        // 1. `--dry-run` previews both expanded article and X brief without pushing or updating since_id!
        let dry_rep = with_x_http_mock(
            |_method, url, _bearer, _form| {
                assert!(url.contains("/2/users/888/timelines/reverse_chronological"));
                assert!(!url.contains("since_id="));
                Ok(TIMELINE_P1.to_string())
            },
            || {
                with_mock(
                    |_bot, req| {
                        assert!(req.search.is_none());
                        if req.prompt.contains("Reply with JSON only") {
                            Ok(r#"[
                                {"key":"x:19101","verdict":"article","why":"WAL group commit benchmarks"},
                                {"key":"x:19102","verdict":"brief","why":"hash join spill latency"},
                                {"key":"x:19103","verdict":"brief","why":"io_uring buffer rings"},
                                {"key":"x:19104","verdict":"skip","why":"crypto spam"}
                            ]"#
                            .into())
                        } else {
                            Ok("# X brief — 2026-12-04\n\n## Storage & Kernel\n\n**@SystemsAda** — Group commit cut p99 latency to 6.4 ms at 80k commits/s. → Full article: \"Deterministic WAL Group Commit in Rust Storage Engines\"\n\n**@QueryPlannerDan** — Adaptive hash joins cut p99 query time to 1.1 s. \"Spilling early beats an OOM kill on skewed keys every single time.\"\n\n## Worth a look later\n\n- **@RustKernelMia** — Registered buffer rings in io_uring cut packet syscall overhead by 34%.".into())
                        }
                    },
                    || {
                        run_reader_pipeline_at(
                            &store,
                            &tmp,
                            &ReaderRunOptions {
                                dry_run: true,
                                ..ReaderRunOptions::default()
                            },
                            None,
                            now_epoch,
                        )
                        .unwrap()
                    },
                )
            },
        );
        assert!(dry_rep.pushed_docs.is_empty());
        assert!(!tmp.join("reader/state.json").exists());
        let dry_out = dry_rep.dry_run_output.unwrap();
        assert!(dry_out.contains("=== X BRIEF PREVIEW ==="));
        assert!(dry_out.contains(
            "→ Full article: \"Deterministic WAL Group Commit in Rust Storage Engines\""
        ));

        // 2. Real run: enforces `verify_brief` (attempt 1 fails on fabricated quote -> retries once -> attempt 2 passes),
        // pushes 1 full `X TIMELINE` article + 1 `X BRIEF` doc, and records `since_id = "19104"`!
        let brief_attempts = Rc::new(Cell::new(0usize));
        let attempts_mock = Rc::clone(&brief_attempts);
        let real_rep = with_x_http_mock(
            |_method, _url, _bearer, _form| Ok(TIMELINE_P1.to_string()),
            || {
                with_mock(
                    move |_bot, req| {
                        assert!(req.search.is_none());
                        assert!(req.images.is_empty());
                        if req.prompt.contains("Reply with JSON only") {
                            return Ok(r#"[
                                {"key":"x:19101","verdict":"article","why":"WAL group commit benchmarks"},
                                {"key":"x:19102","verdict":"brief","why":"hash join spill latency"},
                                {"key":"x:19103","verdict":"brief","why":"io_uring buffer rings"},
                                {"key":"x:19104","verdict":"skip","why":"crypto spam"}
                            ]"#
                            .into());
                        }
                        // Verify brief prompt has expanded_article_title and excludes skipped x:19104!
                        assert!(req.prompt.contains("\"expanded_article_title\":\"Deterministic WAL Group Commit in Rust Storage Engines\""));
                        assert!(!req.prompt.contains("CryptoMoonPump"));

                        let n = attempts_mock.get();
                        attempts_mock.set(n + 1);
                        if n == 0 {
                            // Attempt 1: fabricated quote not in posts -> must fail verify_brief!
                            Ok("# X brief — 2026-12-04\n\n## Systems\n\n**@QueryPlannerDan** — \"This fabricated quote never appeared in any timeline post.\"".into())
                        } else {
                            assert!(req.prompt.contains("PREVIOUS BRIEF FAILED VERIFICATION"));
                            assert!(req.prompt.contains("fabricated or paraphrased quote"));
                            Ok("# X brief — 2026-12-04\n\n## Storage & Query Execution\n\n**@SystemsAda** — Bounded 2 ms group commit epochs cut p99 NVMe latency from 42 ms to 6.4 ms at 80k commits/s. → Full article: \"Deterministic WAL Group Commit in Rust Storage Engines\"\n\n**@QueryPlannerDan** — Adaptive spill thresholds at 128 MB work_mem cut p99 query time from 8.2 s to 1.1 s. \"Spilling early beats an OOM kill on skewed keys every single time.\"\n\n## Kernel I/O\n\n**@RustKernelMia** — Registered buffer rings in io_uring reduced packet syscall overhead by 34% at 400k pps. \"Zero-copy ring buffers turn network bursts into predictable batches.\"\n\n## Worth a look later\n\n- Check adaptive spill configuration in query execution.".into())
                        }
                    },
                    || {
                        run_reader_pipeline_at(
                            &store,
                            &tmp,
                            &ReaderRunOptions {
                                force_all_due: true,
                                ..ReaderRunOptions::default()
                            },
                            None,
                            now_epoch,
                        )
                        .unwrap()
                    },
                )
            },
        );

        assert_eq!(brief_attempts.get(), 2);
        assert_eq!(real_rep.pushed_docs.len(), 2);
        assert_eq!(
            real_rep.pushed_docs[0].source.as_deref(),
            Some("X TIMELINE")
        );
        assert_eq!(
            real_rep.pushed_docs[0].title,
            "Deterministic WAL Group Commit in Rust Storage Engines"
        );
        assert_eq!(real_rep.pushed_docs[1].source.as_deref(), Some("X BRIEF"));
        assert!(real_rep.pushed_docs[1].title.starts_with("X brief — "));

        let brief_saved = fs::read_to_string(
            store
                .doc_dir(&real_rep.pushed_docs[1].id)
                .join("source.txt"),
        )
        .unwrap();
        assert!(brief_saved.contains(
            "→ Full article: \"Deterministic WAL Group Commit in Rust Storage Engines\""
        ));
        assert!(brief_saved.contains("Spilling early beats an OOM kill"));

        let st = ReaderStateFile::load(&tmp).unwrap();
        assert_eq!(
            st.since_id.get("x_timeline:0").map(String::as_str),
            Some("19104")
        );
        assert!(st.is_seen("x:19101"));
        assert!(st.is_seen("x:19102"));
        assert!(st.is_seen("x:19103"));
        assert!(!st.is_seen("x:19104"));

        // 3. Fallback digest when both brief attempts fail verification: nothing dropped or fabricated!
        let tmp_fb = std::env::temp_dir().join(format!("kainote_xbrief_fb_{}", Uuid::new_v4()));
        let store_fb = Store::open(tmp_fb.clone()).unwrap();
        cfg.save(&tmp_fb).unwrap();
        save_x_token(
            &tmp_fb,
            &XTokenFile {
                access_token: "tok_fb".into(),
                refresh_token: "ref_fb".into(),
                expires_at_epoch: Utc::now().timestamp() + 7200,
                user_id: "888".into(),
                username: "kaivalya".into(),
                scope: "tweet.read users.read offline.access".into(),
            },
        )
        .unwrap();
        let fb_rep = with_x_http_mock(
            |_, _, _, _| Ok(TIMELINE_P1.to_string()),
            || {
                with_mock(
                    |_, req| {
                        if req.prompt.contains("Reply with JSON only") {
                            Ok(r#"[{"key":"x:19102","verdict":"brief","why":"hash join"}]"#.into())
                        } else {
                            Ok(
                                "# X brief\n\n\"Invented quote every single time on purpose.\""
                                    .into(),
                            )
                        }
                    },
                    || {
                        run_reader_pipeline_at(
                            &store_fb,
                            &tmp_fb,
                            &ReaderRunOptions {
                                force_all_due: true,
                                ..ReaderRunOptions::default()
                            },
                            None,
                            now_epoch,
                        )
                        .unwrap()
                    },
                )
            },
        );
        assert_eq!(fb_rep.pushed_docs.len(), 1);
        assert_eq!(fb_rep.outcomes[0].path, "fallback_brief");
        let fb_md = fs::read_to_string(
            store_fb
                .doc_dir(&fb_rep.pushed_docs[0].id)
                .join("source.txt"),
        )
        .unwrap();
        assert!(fb_md.contains("**@QueryPlannerDan** — Adaptive hash join spill thresholds"));

        // Best-effort cleanup of temporary test directories.
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&tmp_fb);
    }
}

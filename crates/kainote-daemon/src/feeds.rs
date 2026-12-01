use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use kainote_protocol::{DocCategory, DocKind, FeedRefreshResult, PushDocRequest};

use crate::ai::fetch_grok_x_digest;
use crate::config::AppConfig;
use crate::store::Store;

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(25)))
        .build();
    ureq::Agent::new_with_config(config)
}

fn fetch_text_url(url: &str) -> Result<String> {
    let mut resp = http_agent()
        .get(url)
        .header("User-Agent", "kainote-daemon/0.2 (reMarkable e-ink reader)")
        .call()
        .with_context(|| format!("GET {url} failed"))?;
    let body = resp
        .body_mut()
        .read_to_string()
        .with_context(|| format!("failed reading body from {url}"))?;
    Ok(body)
}

/// Fetches a web article, blog post, or arXiv page and converts it into clean Markdown.
pub fn fetch_url_as_markdown(url: &str) -> Result<(String, String)> {
    // Special case: arXiv abstract URL -> pull crisp Atom metadata + abstract cleanly.
    if url.contains("arxiv.org/abs/") || url.contains("arxiv.org/pdf/") {
        if let Some(id) = extract_arxiv_id(url) {
            if let Ok(res) = fetch_single_arxiv_paper(&id) {
                return Ok(res);
            }
        }
    }

    let html = fetch_text_url(url)?;
    let title = extract_html_title(&html).unwrap_or_else(|| url.to_string());
    let md = html_to_markdown(&html);
    let full = format!(
        "# {title}\n\n> Source: {url}\n\n{md}"
    );
    Ok((title, full))
}

fn extract_arxiv_id(url: &str) -> Option<String> {
    let after = url
        .split("/abs/")
        .nth(1)
        .or_else(|| url.split("/pdf/").nth(1))?;
    let clean = after
        .split('?')
        .next()?
        .trim_end_matches(".pdf")
        .trim_matches('/');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

fn fetch_single_arxiv_paper(id: &str) -> Result<(String, String)> {
    let xml = fetch_text_url(&format!("https://export.arxiv.org/api/query?id_list={id}"))?;
    let doc = roxmltree::Document::parse(&xml)?;
    let entry = doc
        .descendants()
        .find(|n| n.has_tag_name("entry"))
        .context("arXiv entry not found")?;
    let title = child_text(&entry, "title")
        .map(|s| normalize_ws(&s))
        .unwrap_or_else(|| format!("arXiv:{id}"));
    let summary = child_text(&entry, "summary")
        .map(|s| normalize_ws(&s))
        .unwrap_or_default();
    let authors: Vec<String> = entry
        .children()
        .filter(|n| n.has_tag_name("author"))
        .filter_map(|a| child_text(&a, "name"))
        .collect();
    let published = child_text(&entry, "published").unwrap_or_default();
    let date = published.get(..10).unwrap_or(&published);

    // Try full arXiv HTML rendering first (https://arxiv.org/html/<id>) for the complete paper text.
    let full_body = fetch_text_url(&format!("https://arxiv.org/html/{id}"))
        .ok()
        .map(|html| html_to_markdown(&html))
        .filter(|md| md.len() > summary.len() + 600);

    let md = if let Some(body) = full_body {
        format!(
            "# {title}\n\n**Authors:** {}\n\n**Published:** {date}  |  **arXiv:** https://arxiv.org/abs/{id}\n\n{body}\n",
            authors.join(", ")
        )
    } else {
        format!(
            "# {title}\n\n**Authors:** {}\n\n**Published:** {date}  |  **arXiv:** https://arxiv.org/abs/{id}\n\n## Abstract\n\n{summary}\n",
            authors.join(", ")
        )
    };
    Ok((title, md))
}

/// Refreshes all configured feeds (Grok X Feed + arXiv DB/AI/SE/DC + RSS engineering blogs).
pub fn refresh_all_feeds(
    store: &Store,
    cfg: &AppConfig,
    only_x: bool,
    only_papers: bool,
) -> Result<FeedRefreshResult> {
    let mut res = FeedRefreshResult {
        x_feed_added: 0,
        papers_added: 0,
        blogs_added: 0,
        messages: Vec::new(),
    };

    let mut seen = load_seen_urls(store.root());

    // 1. Grok X Feed briefing
    if !only_papers && cfg.x_feed.enabled {
        match fetch_grok_x_digest(cfg) {
            Ok((title, md)) => {
                store.push_doc(PushDocRequest {
                    title: title.clone(),
                    category: DocCategory::XFeed,
                    kind: DocKind::Markdown,
                    content: md,
                    source_path: None,
                    source_url: Some("https://x.com".into()),
                    author: Some("Grok".into()),
                })?;
                res.x_feed_added += 1;
                res.messages.push(format!("X Feed: pushed `{title}`"));
            }
            Err(e) => {
                res.messages.push(format!("X Feed skipped: {e}"));
            }
        }
    }

    // 2. arXiv CS/DB/AI/SE/DC papers digest
    if !only_x && cfg.papers_and_blogs.enabled && !cfg.papers_and_blogs.arxiv_categories.is_empty()
    {
        match fetch_arxiv_digest(cfg, &mut seen) {
            Ok(Some((title, md, count))) => {
                store.push_doc(PushDocRequest {
                    title: title.clone(),
                    category: DocCategory::Article,
                    kind: DocKind::Markdown,
                    content: md,
                    source_path: None,
                    source_url: Some("https://arxiv.org".into()),
                    author: Some("arXiv".into()),
                })?;
                res.papers_added += count;
                res.messages
                    .push(format!("arXiv: pushed `{title}` ({count} new papers)"));
            }
            Ok(None) => res.messages.push("arXiv: no new papers since last sync".into()),
            Err(e) => res.messages.push(format!("arXiv error: {e}")),
        }
    }

    // 3. Curated RSS / Atom engineering blogs
    if !only_x && cfg.papers_and_blogs.enabled {
        for source in &cfg.papers_and_blogs.rss_feeds {
            match fetch_rss_source(&source.name, &source.url, cfg.papers_and_blogs.max_items_per_feed, &mut seen) {
                Ok(posts) => {
                    for (title, url, md) in posts {
                        store.push_doc(PushDocRequest {
                            title: title.clone(),
                            category: DocCategory::Article,
                            kind: DocKind::Markdown,
                            content: md,
                            source_path: None,
                            source_url: Some(url),
                            author: Some(source.name.clone()),
                        })?;
                        res.blogs_added += 1;
                    }
                }
                Err(e) => {
                    res.messages
                        .push(format!("RSS `{}` error: {e}", source.name));
                }
            }
        }
    }

    save_seen_urls(store.root(), &seen);
    Ok(res)
}

fn fetch_arxiv_digest(
    cfg: &AppConfig,
    seen: &mut HashSet<String>,
) -> Result<Option<(String, String, usize)>> {
    let query = cfg
        .papers_and_blogs
        .arxiv_categories
        .iter()
        .map(|c| format!("cat:{}", c.trim()))
        .collect::<Vec<_>>()
        .join("+OR+");
    let max = cfg.papers_and_blogs.arxiv_max_results.clamp(1, 25);
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={query}&sortBy=submittedDate&sortOrder=descending&max_results={max}"
    );

    let xml = fetch_text_url(&url)?;
    let doc = roxmltree::Document::parse(&xml).context("invalid arXiv Atom XML")?;

    let mut sections = Vec::new();
    for entry in doc.descendants().filter(|n| n.has_tag_name("entry")) {
        let id_url = child_text(&entry, "id").unwrap_or_default();
        if id_url.is_empty() || seen.contains(&id_url) {
            continue;
        }
        let title = child_text(&entry, "title")
            .map(|s| normalize_ws(&s))
            .unwrap_or_else(|| "Untitled Paper".into());
        let summary = child_text(&entry, "summary")
            .map(|s| normalize_ws(&s))
            .unwrap_or_default();
        let authors: Vec<String> = entry
            .children()
            .filter(|n| n.has_tag_name("author"))
            .filter_map(|a| child_text(&a, "name"))
            .take(5)
            .collect();
        let cat = entry
            .children()
            .find(|n| n.has_tag_name("category"))
            .and_then(|n| n.attribute("term"))
            .unwrap_or("cs");

        seen.insert(id_url.clone());
        sections.push(format!(
            "## [{cat}] {title}\n\n**Authors:** {}  |  {id_url}\n\n{summary}\n",
            authors.join(", ")
        ));
    }

    if sections.is_empty() {
        return Ok(None);
    }

    let today = Utc::now().format("%b %d, %Y").to_string();
    let title = format!("CS / DB / AI Papers — {today}");
    let md = format!(
        "# {title}\n\nFresh preprints from arXiv ({}). Write questions in the right margin for instant inline replies.\n\n{}",
        cfg.papers_and_blogs.arxiv_categories.join(", "),
        sections.join("\n---\n\n")
    );
    Ok(Some((title, md, sections.len())))
}

fn fetch_rss_source(
    source_name: &str,
    feed_url: &str,
    max_items: usize,
    seen: &mut HashSet<String>,
) -> Result<Vec<(String, String, String)>> {
    let xml = fetch_text_url(feed_url)?;
    let doc = roxmltree::Document::parse(&xml).context("invalid RSS/Atom XML")?;
    let mut results = Vec::new();

    // Support both RSS <item> and Atom <entry>.
    let nodes: Vec<roxmltree::Node> = doc
        .descendants()
        .filter(|n| n.has_tag_name("item") || n.has_tag_name("entry"))
        .take(max_items * 2)
        .collect();

    for node in nodes {
        if results.len() >= max_items {
            break;
        }
        let title = child_text(&node, "title")
            .map(|s| decode_entities(&normalize_ws(&s)))
            .unwrap_or_else(|| format!("{source_name} Post"));

        let link = node
            .children()
            .find(|n| n.has_tag_name("link"))
            .and_then(|n| {
                n.attribute("href")
                    .map(str::to_string)
                    .or_else(|| n.text().map(str::to_string))
            })
            .unwrap_or_default()
            .trim()
            .to_string();

        let dedup_key = if !link.is_empty() {
            link.clone()
        } else {
            format!("{source_name}:{title}")
        };
        if seen.contains(&dedup_key) {
            continue;
        }

        // Prefer full <content:encoded> / <content>, and ALWAYS fetch the full article page when
        // the feed only ships a summary/teaser (<description>/<summary>) or short excerpt (< 4000 chars).
        let full_feed_html = child_text(&node, "encoded").or_else(|| child_text(&node, "content"));
        let summary_html = child_text(&node, "description").or_else(|| child_text(&node, "summary"));
        let has_full_tag = full_feed_html.is_some();
        let raw_html = full_feed_html.or(summary_html).unwrap_or_default();

        let mut body_md = html_to_markdown(&raw_html);
        let looks_truncated = !has_full_tag
            || body_md.len() < 4000
            || body_md.trim_end().ends_with("...")
            || body_md.trim_end().ends_with("…");
        if looks_truncated && link.starts_with("http") {
            if let Ok(full_html) = fetch_text_url(&link) {
                let extracted = html_to_markdown(&full_html);
                if extracted.len() > body_md.len().saturating_add(120) {
                    body_md = extracted;
                }
            }
        }
        if body_md.trim().is_empty() {
            continue;
        }

        seen.insert(dedup_key);
        let md = format!(
            "# {title}\n\n> **{source_name}**  |  {link}\n\n{body_md}"
        );
        results.push((format!("{source_name}: {title}"), link, md));
    }

    Ok(results)
}

/// Spawns a lightweight background thread watching `<data_dir>/inbox/` and category subfolders
/// (`inbox/plans/`, `inbox/x_feed/`, `inbox/articles/`) for agent-dropped `.md`/`.txt` files.
pub fn spawn_inbox_watcher(store: Arc<Store>, cfg: AppConfig) {
    if !cfg.inbox_watch.enabled {
        return;
    }
    let inbox_dir = cfg.inbox_dir(store.root());
    let processed_dir = inbox_dir.join("processed");
    let _ = fs::create_dir_all(&processed_dir);
    let _ = fs::create_dir_all(inbox_dir.join("plans"));
    let _ = fs::create_dir_all(inbox_dir.join("x_feed"));
    let _ = fs::create_dir_all(inbox_dir.join("articles"));
    println!(
        "inbox folder watcher: {} (subfolders: plans/, x_feed/, articles/)",
        inbox_dir.display()
    );

    thread::spawn(move || loop {
        let watch_dirs = [
            (inbox_dir.clone(), None),
            (inbox_dir.join("plans"), Some(DocCategory::Plan)),
            (inbox_dir.join("x_feed"), Some(DocCategory::XFeed)),
            (inbox_dir.join("articles"), Some(DocCategory::Article)),
        ];

        for (dir, forced_cat) in &watch_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if ext != "md" && ext != "markdown" && ext != "txt" {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(&path) {
                    if content.trim().is_empty() {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "Agent Note".into());
                    let lower_stem = stem.to_ascii_lowercase();
                    let category = forced_cat.unwrap_or_else(|| {
                        if lower_stem.starts_with("x_feed") || lower_stem.starts_with("x-") {
                            DocCategory::XFeed
                        } else if lower_stem.starts_with("paper")
                            || lower_stem.starts_with("article")
                            || lower_stem.starts_with("blog")
                        {
                            DocCategory::Article
                        } else {
                            DocCategory::Plan
                        }
                    });
                    let author = match category {
                        DocCategory::XFeed => "Grok Agent",
                        DocCategory::Article => "Curator Agent",
                        _ => "Agent",
                    };
                    let title = extract_markdown_title(&content).unwrap_or(stem);
                    let kind = if ext == "txt" {
                        DocKind::PlainText
                    } else {
                        DocKind::Markdown
                    };
                    match store.push_doc(PushDocRequest {
                        title: title.clone(),
                        category,
                        kind,
                        content,
                        source_path: Some(path.display().to_string()),
                        source_url: None,
                        author: Some(author.into()),
                    }) {
                        Ok(resp) => {
                            println!(
                                "[inbox-watch] ingested `{title}` [{}] ({} pages) -> id={}",
                                category.badge(),
                                resp.page_count,
                                resp.id
                            );
                            if let Some(fname) = path.file_name() {
                                let dest = processed_dir.join(fname);
                                let _ = fs::rename(&path, dest);
                            }
                        }
                        Err(e) => eprintln!("[inbox-watch] failed {}: {e:#}", path.display()),
                    }
                }
            }
        }
        thread::sleep(Duration::from_secs(3));
    });
}

/// Spawns a gentle background scheduler for Grok X Feed + arXiv/blog refreshes.
pub fn spawn_feed_scheduler(store: Arc<Store>, cfg: AppConfig) {
    let x_mins = cfg.x_feed.refresh_minutes;
    let p_mins = cfg.papers_and_blogs.refresh_minutes;
    if (!cfg.x_feed.enabled || x_mins == 0) && (!cfg.papers_and_blogs.enabled || p_mins == 0) {
        return;
    }

    thread::spawn(move || {
        let mut last_x = Instant::now();
        let mut last_papers = Instant::now();
        loop {
            thread::sleep(Duration::from_secs(60));
            if cfg.x_feed.enabled
                && x_mins > 0
                && last_x.elapsed() >= Duration::from_secs(x_mins * 60)
            {
                last_x = Instant::now();
                if let Ok(r) = refresh_all_feeds(&store, &cfg, true, false) {
                    for m in r.messages {
                        println!("[scheduler] {m}");
                    }
                }
            }
            if cfg.papers_and_blogs.enabled
                && p_mins > 0
                && last_papers.elapsed() >= Duration::from_secs(p_mins * 60)
            {
                last_papers = Instant::now();
                if let Ok(r) = refresh_all_feeds(&store, &cfg, false, true) {
                    for m in r.messages {
                        println!("[scheduler] {m}");
                    }
                }
            }
        }
    });
}

fn child_text(node: &roxmltree::Node, tag_name: &str) -> Option<String> {
    node.children()
        .find(|n| n.tag_name().name() == tag_name)
        .and_then(|n| n.text())
        .map(str::to_string)
}

fn extract_markdown_title(content: &str) -> Option<String> {
    for line in content.lines().take(12) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            if !rest.trim().is_empty() {
                return Some(rest.trim().to_string());
            }
        }
    }
    None
}

fn load_seen_urls(data_dir: &Path) -> HashSet<String> {
    let path = data_dir.join("seen_urls.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_seen_urls(data_dir: &Path, seen: &HashSet<String>) {
    let path = data_dir.join("seen_urls.json");
    let tmp_path = data_dir.join(format!(".seen_urls.json.tmp.{}", uuid::Uuid::new_v4()));
    if let Ok(json) = serde_json::to_string_pretty(seen) {
        let _ = fs::create_dir_all(data_dir);
        if fs::write(&tmp_path, json).is_ok() && fs::rename(&tmp_path, &path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</title>")? + open_end;
    let raw = html.get(open_end..close)?;
    let clean = decode_entities(&normalize_ws(raw));
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn parse_html_tag(s: &str) -> Option<(usize, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' {
        return None;
    }
    if let Some(after_open) = s.strip_prefix("<!--") {
        let close_off = after_open.find("-->")?;
        let rel_end = 4 + close_off + 2;
        return Some((rel_end, &s[1..rel_end]));
    }
    let b1 = bytes[1];
    let valid_start = if b1.is_ascii_alphabetic() {
        true
    } else if b1 == b'/' {
        bytes.get(2).is_some_and(|b2| b2.is_ascii_alphabetic())
    } else if b1 == b'!' || b1 == b'?' {
        bytes
            .get(2)
            .is_some_and(|b2| b2.is_ascii_alphabetic() || *b2 == b'[')
    } else {
        false
    };
    if !valid_start {
        return None;
    }
    let rel_end = s[1..].find('>')? + 1;
    let inner = &s[1..rel_end];
    if inner.contains('<') {
        return None;
    }
    Some((rel_end, inner))
}

/// Clean pure-Rust HTML-to-Markdown converter tailored for technical blogs & articles.
pub fn html_to_markdown(html: &str) -> String {
    // Prefer <article> or <main> content if substantial, falling back to <body> when
    // a site wraps only metadata in <article> or places the body outside <main>.
    let scope = match (
        extract_tag_inner(html, "article"),
        extract_tag_inner(html, "main"),
        extract_tag_inner(html, "body"),
    ) {
        (Some(a), Some(m), _) => {
            if a.len() >= m.len() / 2 {
                a
            } else {
                m
            }
        }
        (Some(a), None, Some(b)) => {
            if a.len() >= 600 || a.len() >= b.len() / 3 {
                a
            } else {
                b
            }
        }
        (Some(a), None, None) => a,
        (None, Some(m), Some(b)) => {
            if m.len() >= 600 || m.len() >= b.len() / 3 {
                m
            } else {
                b
            }
        }
        (None, Some(m), None) => m,
        (None, None, Some(b)) => b,
        (None, None, None) => html,
    };

    let mut out = String::new();
    let bytes = scope.as_bytes();
    let mut i = 0usize;
    let mut skip_depth: usize = 0;
    let mut skip_tag = String::new();
    let mut in_pre = false;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((rel_end, raw_tag)) = parse_html_tag(&scope[i..]) {
                let tag_trim = raw_tag.trim();
                let is_close = tag_trim.starts_with('/');
                let name = tag_trim
                    .trim_start_matches('/')
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();

                if skip_depth > 0 {
                    if is_close && name == skip_tag {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else if !is_close && name == skip_tag && !tag_trim.ends_with('/') {
                        skip_depth += 1;
                    }
                } else if !is_close
                    && matches!(
                        name.as_str(),
                        "script" | "style" | "nav" | "footer" | "aside" | "svg" | "noscript" | "form"
                    )
                {
                    if !tag_trim.ends_with('/') {
                        skip_depth = 1;
                        skip_tag = name;
                    }
                } else {
                    match (is_close, name.as_str()) {
                        (false, "h1") => out.push_str("\n\n# "),
                        (false, "h2") => out.push_str("\n\n## "),
                        (false, "h3" | "h4") => out.push_str("\n\n### "),
                        (true, "h1" | "h2" | "h3" | "h4") => out.push_str("\n\n"),
                        (false, "p" | "div" | "section") => {
                            if !out.ends_with("\n\n") {
                                out.push_str("\n\n");
                            }
                        }
                        (false, "br") => out.push('\n'),
                        (false, "li") => out.push_str("\n- "),
                        (false, "blockquote") => out.push_str("\n\n> "),
                        (true, "blockquote") => out.push_str("\n\n"),
                        (false, "pre") => {
                            in_pre = true;
                            out.push_str("\n\n```\n");
                        }
                        (true, "pre") => {
                            in_pre = false;
                            out.push_str("\n```\n\n");
                        }
                        (false, "code") if !in_pre => out.push('`'),
                        (true, "code") if !in_pre => out.push('`'),
                        (false, "hr") => out.push_str("\n\n---\n\n"),
                        _ => {}
                    }
                }

                i += rel_end + 1;
                continue;
            }
        }

        let search_from = if bytes[i] == b'<' { i + 1 } else { i };
        let next_lt = scope[search_from..]
            .find('<')
            .map(|p| search_from + p)
            .unwrap_or(bytes.len());

        if skip_depth == 0 {
            let chunk = &scope[i..next_lt];
            let decoded = decode_entities(chunk);
            if in_pre {
                out.push_str(&decoded);
            } else {
                let collapsed = normalize_ws(&decoded);
                if !collapsed.is_empty() {
                    if !out.is_empty()
                        && !out.ends_with('\n')
                        && !out.ends_with(' ')
                        && !out.ends_with('`')
                    {
                        out.push(' ');
                    }
                    out.push_str(&collapsed);
                }
            }
        }
        i = next_lt;
    }

    // Collapse excessive blank lines.
    let mut cleaned = String::new();
    let mut blank_run = 0;
    for line in out.lines() {
        let t = line.trim_end();
        if t.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !cleaned.is_empty() {
                cleaned.push('\n');
            }
        } else {
            blank_run = 0;
            cleaned.push_str(t);
            cleaned.push('\n');
        }
    }
    cleaned.trim().to_string()
}

fn extract_tag_inner<'a>(html: &'a str, tag: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let start = lower.find(&open_pat)?;
    let inner_start = lower[start..].find('>')? + start + 1;
    let end = lower[inner_start..].rfind(&close_pat)? + inner_start;
    html.get(inner_start..end)
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&rsquo;", "'")
        .replace("&lsquo;", "'")
        .replace("&rdquo;", "\"")
        .replace("&ldquo;", "\"")
        .replace("&hellip;", "...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_blog_html_into_clean_markdown() {
        let html = "<html><head><title>LSM Trees</title><style>body{}</style></head>\
            <body><nav>Home | About</nav><article><h1>LSM Trees Explained</h1>\
            <p>Compaction trades &amp; balances write amplification.</p>\
            <pre><code>let x = 1;</code></pre></article></body></html>";
        let md = html_to_markdown(html);
        assert!(md.contains("# LSM Trees Explained"));
        assert!(md.contains("trades & balances"));
        assert!(!md.contains("Home | About"));
        assert!(md.contains("let x = 1;"));
    }

    #[test]
    fn handles_bare_less_than_and_malformed_tags_without_hanging() {
        // 1. Unmatched `<` inside HTML
        assert_eq!(
            html_to_markdown("<p>Latency p99 < 5ms</p>"),
            "Latency p99 < 5ms"
        );

        // 2. Plain text summary with bare `<` and zero `>`
        assert_eq!(html_to_markdown("p99 < 5ms"), "p99 < 5ms");

        // 3. `<` followed by space/number and a later `>` (must not swallow intermediate words)
        assert_eq!(
            html_to_markdown("<p>p99 < 5ms and qps > 10000</p>"),
            "p99 < 5ms and qps > 10000"
        );
        assert_eq!(
            html_to_markdown("<p>p99 <5ms and qps >10000</p>"),
            "p99 <5ms and qps >10000"
        );

        // 4. Truncated/unclosed tag at EOF
        assert_eq!(
            html_to_markdown("<div>Unclosed <span attr=1"),
            "Unclosed <span attr=1"
        );

        // 5. HTML comment containing `<` and `>`
        assert_eq!(
            html_to_markdown("<p>Hello <!-- secret < > comment --> world</p>"),
            "Hello world"
        );

        // 6. Unclosed comment or bare `<` at EOF
        assert_eq!(html_to_markdown("before <!-- unclosed"), "before <!-- unclosed");
        assert_eq!(html_to_markdown("<"), "<");
    }

    #[test]
    fn save_seen_urls_writes_atomically_via_rename() {
        let dir = std::env::temp_dir().join(format!("kainote_seen_test_{}", uuid::Uuid::new_v4()));
        let mut set = HashSet::new();
        set.insert("https://arxiv.org/abs/2501.00001".to_string());
        set.insert("https://example.com/post".to_string());

        save_seen_urls(&dir, &set);
        let loaded = load_seen_urls(&dir);
        assert_eq!(loaded, set);

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["seen_urls.json".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}

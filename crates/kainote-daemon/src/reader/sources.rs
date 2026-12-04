use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::bots::{complete, BotConfig, BotRequest, SearchScope};
use crate::net::{fetch_text, FetchLimits};
use crate::reader::extract::{
    canonicalize_url, decode_entities, extract_readable_html, normalize_ws, resolve_url, Candidate,
    ExtractedArticle, MediaRef,
};
use crate::reader::prompts::{load_prompt, render_prompt, PromptKind};

const MAX_BADGE_CHARS: usize = 14;

pub fn source_badge_from_name(name: &str) -> String {
    let head = name
        .split(['(', '—', '|'])
        .next()
        .unwrap_or(name)
        .split(" - ")
        .next()
        .unwrap_or(name);
    let upper = normalize_ws(head).to_ascii_uppercase();
    if upper.is_empty() {
        return "RSS".to_string();
    }
    if upper.chars().count() <= MAX_BADGE_CHARS {
        return upper;
    }

    let words: Vec<&str> = upper.split_whitespace().collect();
    if words.len() == 2 {
        let second = words[1];
        let is_generic_suffix = matches!(
            second,
            "BLOG" | "NOTES" | "NEWS" | "TECH" | "ENGINEERING" | "RESEARCH" | "JOURNAL" | "POSTS"
        );
        if !is_generic_suffix
            && second.chars().count() >= 3
            && second.chars().count() <= MAX_BADGE_CHARS
        {
            return second.to_string();
        }
    }

    let mut fitted = String::new();
    for w in &words {
        let next_len = if fitted.is_empty() {
            w.chars().count()
        } else {
            fitted.chars().count() + 1 + w.chars().count()
        };
        if next_len <= MAX_BADGE_CHARS {
            if !fitted.is_empty() {
                fitted.push(' ');
            }
            fitted.push_str(w);
        } else {
            break;
        }
    }
    if !fitted.is_empty() {
        return fitted;
    }

    upper.chars().take(MAX_BADGE_CHARS).collect()
}

fn child_text_by_local_name(node: &roxmltree::Node<'_, '_>, local_name: &str) -> Option<String> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == local_name)
        .and_then(|n| collect_xml_node_text(&n))
}

fn collect_xml_node_text(node: &roxmltree::Node<'_, '_>) -> Option<String> {
    if let Some(t) = node.text() {
        if !t.is_empty() || node.children().count() <= 1 {
            return Some(t.to_string());
        }
    }
    let mut buf = String::new();
    for child in node.descendants() {
        if child.is_text() {
            if let Some(t) = child.text() {
                buf.push_str(t);
            }
        }
    }
    if buf.is_empty() {
        None
    } else {
        Some(buf)
    }
}

fn extract_feed_entry_link(node: &roxmltree::Node<'_, '_>, feed_url: &str) -> Option<String> {
    let link_nodes: Vec<roxmltree::Node<'_, '_>> = node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "link")
        .collect();

    // Prefer Atom `<link rel="alternate" href="..."/>` or `<link href="..."/>` with no `rel`.
    let preferred = link_nodes
        .iter()
        .find(|n| {
            n.attribute("href").is_some()
                && n.attribute("rel")
                    .is_none_or(|r| r.eq_ignore_ascii_case("alternate"))
        })
        .or_else(|| link_nodes.first());

    if let Some(ln) = preferred {
        let raw = ln
            .attribute("href")
            .map(str::to_string)
            .or_else(|| collect_xml_node_text(ln))
            .unwrap_or_default();
        if let Some(resolved) = resolve_url(Some(feed_url), &raw) {
            return Some(canonicalize_url(&resolved, None));
        }
    }

    // Fallback to RSS `<guid>` when it is an http(s) permalink.
    if let Some(guid_node) = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "guid")
    {
        let not_false = guid_node
            .attribute("isPermaLink")
            .is_none_or(|v| !v.eq_ignore_ascii_case("false"));
        if not_false {
            if let Some(guid_txt) = collect_xml_node_text(&guid_node) {
                if guid_txt.trim().starts_with("http://") || guid_txt.trim().starts_with("https://")
                {
                    if let Some(resolved) = resolve_url(Some(feed_url), &guid_txt) {
                        return Some(canonicalize_url(&resolved, None));
                    }
                }
            }
        }
    }

    None
}

fn extract_feed_entry_author(node: &roxmltree::Node<'_, '_>) -> Option<String> {
    if let Some(dc) = child_text_by_local_name(node, "creator") {
        let clean = normalize_ws(&decode_entities(&dc));
        if !clean.is_empty() {
            return Some(clean);
        }
    }

    if let Some(author_node) = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "author")
    {
        let raw = child_text_by_local_name(&author_node, "name")
            .or_else(|| collect_xml_node_text(&author_node))
            .unwrap_or_default();
        let clean = normalize_ws(&decode_entities(&raw));
        if !clean.is_empty() {
            return Some(clean);
        }
    }

    None
}

pub fn parse_rss_or_atom_xml(
    xml: &str,
    source_name: &str,
    feed_url: &str,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let trimmed_xml = xml.trim_start_matches('\u{feff}').trim();
    let doc = roxmltree::Document::parse(trimmed_xml).context("invalid RSS/Atom XML")?;
    if limit == 0 {
        return Ok(Vec::new());
    }

    let badge = source_badge_from_name(source_name);
    let fallback_author = {
        let clean = source_name.trim();
        if clean.is_empty() {
            None
        } else {
            Some(clean.to_string())
        }
    };

    let mut out = Vec::new();
    for node in doc.descendants().filter(|n| {
        n.is_element() && (n.tag_name().name() == "item" || n.tag_name().name() == "entry")
    }) {
        if out.len() >= limit {
            break;
        }

        let title = child_text_by_local_name(&node, "title")
            .map(|t| normalize_ws(&decode_entities(&t)))
            .filter(|t| !t.is_empty());

        let canon_link = extract_feed_entry_link(&node, feed_url);
        let author = extract_feed_entry_author(&node).or_else(|| fallback_author.clone());
        let published = child_text_by_local_name(&node, "pubDate")
            .or_else(|| child_text_by_local_name(&node, "published"))
            .or_else(|| child_text_by_local_name(&node, "updated"))
            .or_else(|| child_text_by_local_name(&node, "date"))
            .map(|s| normalize_ws(&s))
            .filter(|s| !s.is_empty());

        let raw_body = child_text_by_local_name(&node, "encoded")
            .or_else(|| child_text_by_local_name(&node, "content"))
            .or_else(|| child_text_by_local_name(&node, "description"))
            .or_else(|| child_text_by_local_name(&node, "summary"))
            .unwrap_or_default();

        let base_for_item = canon_link.as_deref().or({
            if feed_url.trim().is_empty() {
                None
            } else {
                Some(feed_url)
            }
        });
        let extracted = extract_readable_html(&raw_body, base_for_item);

        if title.is_none() && extracted.markdown.is_empty() && canon_link.is_none() {
            continue;
        }

        let key = match &canon_link {
            Some(u) => format!("url:{u}"),
            None => format!("rss:{}:{}", badge, title.as_deref().unwrap_or("untitled")),
        };
        let links = canon_link.iter().cloned().collect();

        out.push(Candidate {
            key,
            source: badge.clone(),
            url: canon_link,
            title,
            author,
            published,
            text: extracted.markdown,
            links,
            media: extracted.media,
            skip_triage: false,
        });
    }

    Ok(out)
}

pub fn collect_rss(source_name: &str, feed_url: &str, limit: usize) -> Result<Vec<Candidate>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let xml = fetch_text(feed_url, FetchLimits::default())?;
    parse_rss_or_atom_xml(&xml, source_name, feed_url, limit)
}

fn is_valid_arxiv_id_shape(s: &str) -> bool {
    if s.is_empty() || s.len() > 40 {
        return false;
    }
    let base = match s.rfind('v') {
        Some(pos)
            if pos > 0
                && !s[pos + 1..].is_empty()
                && s[pos + 1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            &s[..pos]
        }
        _ => s,
    };

    // Modern format: YYMM.NNNN or YYMM.NNNNN (4 digits, `.`, 4–5 digits).
    if let Some((yymm, num)) = base.split_once('.') {
        return yymm.len() == 4
            && yymm.bytes().all(|b| b.is_ascii_digit())
            && (4..=5).contains(&num.len())
            && num.bytes().all(|b| b.is_ascii_digit());
    }

    // Legacy archive format: e.g. `cs/0601001` or `math.GT/0309136`.
    if let Some((archive, num)) = base.split_once('/') {
        return !archive.is_empty()
            && archive
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && num.len() == 7
            && num.bytes().all(|b| b.is_ascii_digit());
    }

    false
}

pub fn extract_arxiv_id(url_or_id: &str) -> Option<String> {
    let trimmed = url_or_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    let candidate = if let Some(after) = trimmed
        .split("/abs/")
        .nth(1)
        .or_else(|| trimmed.split("/pdf/").nth(1))
        .or_else(|| trimmed.split("/html/").nth(1))
    {
        after
            .split(['?', '#'])
            .next()?
            .trim_end_matches(".pdf")
            .trim_matches('/')
    } else if trimmed.len() > 6 && trimmed[..6].eq_ignore_ascii_case("arxiv:") {
        trimmed[6..].trim()
    } else {
        trimmed
    };

    if is_valid_arxiv_id_shape(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

pub fn parse_arxiv_atom_xml(xml: &str, limit: usize) -> Result<Vec<Candidate>> {
    let trimmed_xml = xml.trim_start_matches('\u{feff}').trim();
    let doc = roxmltree::Document::parse(trimmed_xml).context("invalid arXiv Atom XML")?;
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for entry in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "entry")
    {
        if out.len() >= limit {
            break;
        }

        let Some(raw_id) = child_text_by_local_name(&entry, "id") else {
            continue;
        };
        let Some(arxiv_id) = extract_arxiv_id(&raw_id) else {
            continue;
        };

        let title = child_text_by_local_name(&entry, "title")
            .map(|t| normalize_ws(&decode_entities(&t)))
            .filter(|t| !t.is_empty());

        let summary = child_text_by_local_name(&entry, "summary")
            .map(|s| normalize_ws(&decode_entities(&s)))
            .unwrap_or_default();

        let authors: Vec<String> = entry
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "author")
            .filter_map(|a| child_text_by_local_name(&a, "name"))
            .map(|n| normalize_ws(&decode_entities(&n)))
            .filter(|n| !n.is_empty())
            .take(5)
            .collect();
        let author = if authors.is_empty() {
            None
        } else {
            Some(authors.join(", "))
        };

        let published = child_text_by_local_name(&entry, "published")
            .or_else(|| child_text_by_local_name(&entry, "updated"))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());

        let abs_url = format!("https://arxiv.org/abs/{arxiv_id}");
        out.push(Candidate {
            key: format!("arxiv:{arxiv_id}"),
            source: "ARXIV".into(),
            url: Some(abs_url.clone()),
            title,
            author,
            published,
            text: summary,
            links: vec![abs_url],
            media: Vec::new(),
            skip_triage: false,
        });
    }

    Ok(out)
}

pub fn collect_arxiv(categories: &[String], limit: usize) -> Result<Vec<Candidate>> {
    let cats: Vec<String> = categories
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| format!("cat:{c}"))
        .collect();
    if cats.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let query = cats.join("+OR+");
    let max = limit.clamp(1, 50);
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={query}&sortBy=submittedDate&sortOrder=descending&max_results={max}"
    );
    let xml = fetch_text(&url, FetchLimits::default())?;
    parse_arxiv_atom_xml(&xml, limit)
}

pub fn expand_arxiv_html_from_str(
    html: &str,
    fallback_abstract: &str,
    base_url: &str,
) -> Option<ExtractedArticle> {
    let extracted = extract_readable_html(html, Some(base_url));
    if extracted.markdown.len() > fallback_abstract.len() + 600 {
        Some(extracted)
    } else {
        None
    }
}

pub fn expand_arxiv_html(arxiv_id: &str, fallback_abstract: &str) -> (String, Vec<MediaRef>, bool) {
    let fetch_url = format!("https://arxiv.org/html/{arxiv_id}");
    let base_url = format!("https://arxiv.org/html/{arxiv_id}/");
    if let Ok(html) = fetch_text(&fetch_url, FetchLimits::default()) {
        if let Some(extracted) = expand_arxiv_html_from_str(&html, fallback_abstract, &base_url) {
            return (extracted.markdown, extracted.media, false);
        }
    }
    (
        format!("## Abstract\n\n{fallback_abstract}"),
        Vec::new(),
        true,
    )
}

#[derive(Debug, Deserialize)]
struct SearchJsonItem {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    why: String,
}

fn strip_json_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body_start = after_open.find('\n').map(|idx| idx + 1).unwrap_or(0);
        let body = &after_open[body_start..];
        if let Some(before_close) = body.trim_end().strip_suffix("```") {
            return before_close.trim();
        }
    }
    trimmed
}

fn parse_search_json_items(raw: &str) -> Result<Vec<SearchJsonItem>> {
    let unfenced = strip_json_code_fence(raw);
    if let Ok(items) = serde_json::from_str::<Vec<SearchJsonItem>>(unfenced) {
        return Ok(items);
    }
    if let (Some(start), Some(end)) = (unfenced.find('['), unfenced.rfind(']')) {
        if start <= end {
            return serde_json::from_str::<Vec<SearchJsonItem>>(&unfenced[start..=end])
                .context("failed parsing JSON array from search bot response");
        }
    }
    bail!("search bot did not return a valid JSON array")
}

pub fn collect_search(
    bot: &BotConfig,
    query: &str,
    interests: &[String],
    prompts_dir: &str,
    data_dir: &Path,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let clean_query = query.trim();
    if limit == 0 || clean_query.is_empty() {
        return Ok(Vec::new());
    }

    let template = load_prompt(prompts_dir, data_dir, PromptKind::Search)?;
    let limit_str = limit.to_string();
    let interests_str = if interests.is_empty() {
        "Systems engineering, databases, and AI research".to_string()
    } else {
        interests.join("; ")
    };
    let rendered = render_prompt(
        &template,
        &[
            ("limit", &limit_str),
            ("days", "7"),
            ("query", clean_query),
            ("interests", &interests_str),
        ],
    );

    let reply = complete(
        bot,
        &BotRequest {
            system: "",
            prompt: &rendered,
            images: &[],
            search: Some(SearchScope { x: true, web: true }),
            max_output_tokens: 2048,
        },
    )?;

    let items = parse_search_json_items(&reply)?;
    let mut seen_urls = HashSet::new();
    let mut out = Vec::new();

    for item in items {
        if out.len() >= limit {
            break;
        }
        let Some(valid_url) = resolve_url(None, &item.url) else {
            continue;
        };
        let canon = canonicalize_url(&valid_url, None);
        if !seen_urls.insert(canon.clone()) {
            continue;
        }
        let title_clean = normalize_ws(&item.title);
        let title = if title_clean.is_empty() {
            None
        } else {
            Some(title_clean)
        };
        let why = normalize_ws(&item.why);

        out.push(Candidate {
            key: format!("url:{canon}"),
            source: "SEARCH".into(),
            url: Some(canon.clone()),
            title,
            author: None,
            published: None,
            text: why,
            links: vec![canon],
            media: Vec::new(),
            skip_triage: false,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{with_mock, BotKind, SearchTool};
    use std::cell::RefCell;

    const RSS_FIXTURE: &str = include_str!("../../tests/fixtures/reader/rss_sample.xml");
    const ATOM_FIXTURE: &str = include_str!("../../tests/fixtures/reader/atom_sample.xml");
    const ARXIV_FIXTURE: &str = include_str!("../../tests/fixtures/reader/arxiv_sample.xml");

    #[test]
    fn formats_clean_uppercase_source_badges_within_14_chars() {
        assert_eq!(source_badge_from_name("Marc Brooker"), "MARC BROOKER");
        assert_eq!(
            source_badge_from_name("Phil Eaton (Notes on DBs & Systems)"),
            "PHIL EATON"
        );
        assert_eq!(source_badge_from_name("Martin Kleppmann"), "KLEPPMANN");
        assert_eq!(source_badge_from_name("Lil'Log (AI Research)"), "LIL'LOG");
        assert_eq!(source_badge_from_name("   "), "RSS");

        for sample in [
            "Marc Brooker",
            "Phil Eaton (Notes on DBs & Systems)",
            "Martin Kleppmann",
            "Distributed Systems Engineering Journal",
        ] {
            let badge = source_badge_from_name(sample);
            assert!(badge.chars().count() <= 14);
            assert_eq!(badge, badge.to_ascii_uppercase());
        }
    }

    #[test]
    fn parses_rss_and_atom_fixtures_resolves_links_and_enforces_limit() {
        let rss_all = parse_rss_or_atom_xml(
            RSS_FIXTURE,
            "Marc Brooker",
            "https://brooker.co.za/blog/rss.xml",
            10,
        )
        .unwrap();
        assert_eq!(rss_all.len(), 3);
        assert_eq!(rss_all[0].source, "MARC BROOKER");
        assert_eq!(
            rss_all[0].key,
            "url:https://brooker.co.za/blog/2026/11/lsm-compaction.html"
        );
        assert_eq!(
            rss_all[0].url.as_deref(),
            Some("https://brooker.co.za/blog/2026/11/lsm-compaction.html")
        );
        assert_eq!(rss_all[0].author.as_deref(), Some("Marc Brooker"));
        assert!(rss_all[0].published.is_some());
        assert!(rss_all[0].text.contains("write amplification"));
        assert_eq!(rss_all[0].media.len(), 1);
        assert_eq!(
            rss_all[0].media[0].url,
            "https://brooker.co.za/blog/img/compaction_tiers.png"
        );

        let rss_limited = parse_rss_or_atom_xml(
            RSS_FIXTURE,
            "Marc Brooker",
            "https://brooker.co.za/blog/rss.xml",
            2,
        )
        .unwrap();
        assert_eq!(rss_limited.len(), 2);

        let atom_all = parse_rss_or_atom_xml(
            ATOM_FIXTURE,
            "Phil Eaton (Notes on DBs & Systems)",
            "https://notes.eatonphil.com/atom.xml",
            10,
        )
        .unwrap();
        assert_eq!(atom_all.len(), 2);
        assert_eq!(atom_all[0].source, "PHIL EATON");
        assert_eq!(
            atom_all[0].url.as_deref(),
            Some("https://notes.eatonphil.com/2026-wal-group-commit.html")
        );
        assert_eq!(atom_all[0].author.as_deref(), Some("Phil Eaton"));
        assert!(atom_all[0].text.contains("group commit"));

        let atom_limited = parse_rss_or_atom_xml(
            ATOM_FIXTURE,
            "Phil Eaton (Notes on DBs & Systems)",
            "https://notes.eatonphil.com/atom.xml",
            1,
        )
        .unwrap();
        assert_eq!(atom_limited.len(), 1);

        assert!(
            collect_rss("Marc Brooker", "https://brooker.co.za/blog/rss.xml", 0)
                .unwrap()
                .is_empty()
        );
        assert!(collect_rss("Bad", "file:///etc/passwd", 5).is_err());
    }

    #[test]
    fn parses_arxiv_ids_feed_entries_and_html_expansion_fallback() {
        assert_eq!(
            extract_arxiv_id("https://arxiv.org/abs/2511.04821v1"),
            Some("2511.04821v1".into())
        );
        assert_eq!(
            extract_arxiv_id("https://arxiv.org/pdf/2511.04821v2.pdf?download=1"),
            Some("2511.04821v2".into())
        );
        assert_eq!(
            extract_arxiv_id("arXiv:2502.12345"),
            Some("2502.12345".into())
        );
        assert_eq!(
            extract_arxiv_id("cs/0601001v1"),
            Some("cs/0601001v1".into())
        );
        assert_eq!(extract_arxiv_id("https://brooker.co.za/blog/rss.xml"), None);

        let cands = parse_arxiv_atom_xml(ARXIV_FIXTURE, 2).unwrap();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].key, "arxiv:2611.09101v1");
        assert_eq!(cands[0].source, "ARXIV");
        assert_eq!(
            cands[0].url.as_deref(),
            Some("https://arxiv.org/abs/2611.09101v1")
        );
        assert!(cands[0]
            .title
            .as_deref()
            .unwrap()
            .contains("Learned Compaction Scheduling"));
        assert!(cands[0].author.as_deref().unwrap().contains("Ada Lovelace"));
        assert!(cands[0].text.contains("tail read latency"));

        let all_three = parse_arxiv_atom_xml(ARXIV_FIXTURE, 10).unwrap();
        assert_eq!(all_three.len(), 3);
        assert!(collect_arxiv(&[], 5).unwrap().is_empty());
        assert!(collect_arxiv(&["cs.DB".into()], 0).unwrap().is_empty());

        // Short/stub HTML falls back to None (`expand_arxiv_html_from_str`), while full paper HTML succeeds.
        let abs = "Short abstract summary of the paper.";
        assert!(expand_arxiv_html_from_str(
            "<html><body><p>404 not available</p></body></html>",
            abs,
            "https://arxiv.org/html/2611.09101v1/"
        )
        .is_none());

        let full_body = format!(
            "<html><body><article><h1>Full Paper</h1><p>{}</p><figure><img src=\"fig1.png\" width=\"640\" height=\"400\" alt=\"Diagram\"/><figcaption>System overview</figcaption></figure></article></body></html>",
            "Detailed section prose explaining the storage engine invariants and proofs. ".repeat(14)
        );
        let expanded =
            expand_arxiv_html_from_str(&full_body, abs, "https://arxiv.org/html/2611.09101v1/")
                .expect("expected full arXiv HTML to expand");
        assert!(expanded.markdown.contains("![System overview](fig:0)"));
        assert_eq!(
            expanded.media[0].url,
            "https://arxiv.org/html/2611.09101v1/fig1.png"
        );
    }

    #[test]
    fn collect_search_renders_prompt_uses_search_scope_parses_fenced_json_and_caps_limit() {
        let captured_scope = RefCell::new(None);

        let bot = BotConfig {
            kind: BotKind::Xai,
            command: Vec::new(),
            base_url: None,
            model: Some("grok-4".into()),
            api_key: Some("test-key".into()),
            search: vec![SearchTool::X, SearchTool::Web],
            timeout: "30s".into(),
        };
        let interests = vec![
            "Database internals, storage engines".to_string(),
            "Rust systems engineering".to_string(),
        ];

        let candidates = with_mock(
            |_, req| {
                assert_eq!(req.system, "");
                assert_eq!(req.search, Some(SearchScope { x: true, web: true }));
                assert!(req.prompt.contains("\"LSM-tree compaction\""));
                assert!(req.prompt.contains("Database internals, storage engines"));
                Ok(r#"```json
[
  {
    "url": "https://brooker.co.za/blog/2026/lsm.html?utm_source=x#top",
    "title": "Compaction Scheduling Under Load",
    "why": "Primary benchmark data on tiered vs leveled LSM compaction"
  },
  {
    "url": "javascript:alert(1)",
    "title": "Bad scheme",
    "why": "Should be ignored"
  },
  {
    "url": "https://notes.eatonphil.com/wal.html",
    "title": "Write-Ahead Log Internals",
    "why": "Concrete Rust implementation of group commit"
  },
  {
    "url": "https://arxiv.org/abs/2611.09101",
    "title": "Extra Over Limit",
    "why": "Third valid item capped by limit=2"
  }
]
```"#
                    .to_string())
            },
            || {
                let res = collect_search(
                    &bot,
                    "LSM-tree compaction",
                    &interests,
                    "",
                    Path::new("/tmp"),
                    2,
                )
                .unwrap();
                *captured_scope.borrow_mut() = Some(res.len());
                res
            },
        );

        assert_eq!(captured_scope.borrow().unwrap(), 2);
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            candidates[0].key,
            "url:https://brooker.co.za/blog/2026/lsm.html"
        );
        assert_eq!(candidates[0].source, "SEARCH");
        assert_eq!(
            candidates[0].url.as_deref(),
            Some("https://brooker.co.za/blog/2026/lsm.html")
        );
        assert_eq!(
            candidates[0].title.as_deref(),
            Some("Compaction Scheduling Under Load")
        );
        assert_eq!(
            candidates[0].text,
            "Primary benchmark data on tiered vs leveled LSM compaction"
        );
        assert!(!candidates[0].skip_triage);
        assert_eq!(
            candidates[1].key,
            "url:https://notes.eatonphil.com/wal.html"
        );
    }
}

use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::net::{fetch, fetch_text, FetchLimits};
use crate::reader::sources::{expand_arxiv_html, extract_arxiv_id, parse_arxiv_atom_xml};
use crate::reader::state::ReaderStateFile;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    pub url: String,
    pub alt: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub key: String,    // "x:<tweet id>", "url:<canonical url>", "arxiv:<id>"
    pub source: String, // badge: "X BOOKMARK", "BROOKER", "ARXIV", "SEARCH", etc.
    pub url: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub published: Option<String>,
    pub text: String,
    pub links: Vec<String>,
    pub media: Vec<MediaRef>,
    pub skip_triage: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedArticle {
    pub title: Option<String>,
    pub canonical_url: Option<String>,
    pub author: Option<String>,
    pub published: Option<String>,
    pub markdown: String,
    pub media: Vec<MediaRef>,
}

#[derive(Debug, Clone)]
struct ParsedHttpUrl {
    scheme: String,
    host: String,
    port: Option<u16>,
    path: String,
    query: Option<String>,
}

fn parse_http_url(raw: &str) -> Option<ParsedHttpUrl> {
    let trimmed = raw.trim();
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (scheme_raw, rest) = without_frag.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let (host_raw, port) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host_part = &authority[..=close];
        let after = &authority[close + 1..];
        let parsed_port = if let Some(p_str) = after.strip_prefix(':') {
            if p_str.is_empty() {
                None
            } else {
                Some(p_str.parse::<u16>().ok()?)
            }
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (host_part, parsed_port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if p_str.is_empty() {
            (h, None)
        } else {
            (h, Some(p_str.parse::<u16>().ok()?))
        }
    } else {
        (authority, None)
    };

    let host = host_raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    let (raw_path, query) = if let Some((p, q)) = path_and_query.split_once('?') {
        (p, Some(q.to_string()))
    } else {
        (path_and_query, None)
    };

    let path = normalize_url_path(if raw_path.is_empty() { "/" } else { raw_path });
    Some(ParsedHttpUrl {
        scheme,
        host,
        port,
        path,
        query,
    })
}

fn normalize_url_path(path: &str) -> String {
    let trailing_slash = path.len() > 1 && path.ends_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                // Pop parent segment if any; root `..` clamps to `/`.
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return "/".to_string();
    }
    let mut joined = format!("/{}", stack.join("/"));
    if trailing_slash {
        joined.push('/');
    }
    joined
}

pub fn resolve_url(base_url: Option<&str>, href: &str) -> Option<String> {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower_head = trimmed.get(..12).unwrap_or(trimmed).to_ascii_lowercase();
    if lower_head.starts_with("data:")
        || lower_head.starts_with("javascript:")
        || lower_head.starts_with("mailto:")
        || lower_head.starts_with("tel:")
        || lower_head.starts_with("blob:")
        || lower_head.starts_with("file:")
    {
        return None;
    }

    if lower_head.starts_with("http://") || lower_head.starts_with("https://") {
        let parsed = parse_http_url(trimmed)?;
        return Some(format_http_url(&parsed, false));
    }

    let base = parse_http_url(base_url?)?;
    if let Some(after_slashes) = trimmed.strip_prefix("//") {
        let candidate = format!("{}://{after_slashes}", base.scheme);
        let parsed = parse_http_url(&candidate)?;
        return Some(format_http_url(&parsed, false));
    }

    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    if without_frag.is_empty() {
        return Some(format_http_url(&base, false));
    }

    let (rel_path, query) = match without_frag.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (without_frag, None),
    };

    let combined_path = if rel_path.starts_with('/') {
        normalize_url_path(rel_path)
    } else if rel_path.is_empty() {
        base.path.clone()
    } else {
        let dir = match base.path.rfind('/') {
            Some(idx) => &base.path[..=idx],
            None => "/",
        };
        normalize_url_path(&format!("{dir}{rel_path}"))
    };

    let resolved_query = if query.is_some() {
        query
    } else if rel_path.is_empty() {
        base.query
    } else {
        None
    };
    let resolved = ParsedHttpUrl {
        scheme: base.scheme,
        host: base.host,
        port: base.port,
        path: combined_path,
        query: resolved_query,
    };
    Some(format_http_url(&resolved, false))
}

fn is_x_host(host: &str) -> bool {
    matches!(
        host,
        "x.com"
            | "www.x.com"
            | "mobile.x.com"
            | "twitter.com"
            | "www.twitter.com"
            | "mobile.twitter.com"
    )
}

fn is_tracking_param(key_lower: &str, host: &str) -> bool {
    if key_lower.starts_with("utm_") {
        return true;
    }
    if matches!(
        key_lower,
        "ref" | "ref_src" | "ref_url" | "fbclid" | "gclid" | "mc_cid" | "mc_eid" | "igshid" | "spm"
    ) {
        return true;
    }
    if is_x_host(host) && matches!(key_lower, "s" | "t") {
        return true;
    }
    false
}

fn format_http_url(parsed: &ParsedHttpUrl, canonicalize: bool) -> String {
    let omit_port = matches!(
        (parsed.scheme.as_str(), parsed.port),
        ("http", Some(80)) | ("https", Some(443)) | (_, None)
    );
    let port_part = match (omit_port, parsed.port) {
        (true, _) | (_, None) => String::new(),
        (false, Some(p)) => format!(":{p}"),
    };

    let path = if canonicalize && parsed.path.len() > 1 {
        let trimmed = parsed.path.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        parsed.path.clone()
    };

    let query_part = match &parsed.query {
        Some(q) if !q.is_empty() => {
            if canonicalize {
                let mut kept: Vec<(&str, Option<&str>)> = Vec::new();
                for pair in q.split('&') {
                    if pair.is_empty() {
                        continue;
                    }
                    let (k, v) = match pair.split_once('=') {
                        Some((k, v)) => (k, Some(v)),
                        None => (pair, None),
                    };
                    let k_lower = k.to_ascii_lowercase();
                    if is_tracking_param(&k_lower, &parsed.host) {
                        continue;
                    }
                    kept.push((k, v));
                }
                kept.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
                if kept.is_empty() {
                    String::new()
                } else {
                    let encoded = kept
                        .into_iter()
                        .map(|(k, v)| match v {
                            Some(val) => format!("{k}={val}"),
                            None => k.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join("&");
                    format!("?{encoded}")
                }
            } else {
                format!("?{q}")
            }
        }
        _ => String::new(),
    };

    format!(
        "{}://{}{}{}{}",
        parsed.scheme, parsed.host, port_part, path, query_part
    )
}

pub fn canonicalize_url(raw: &str, canonical_hint: Option<&str>) -> String {
    let effective = canonical_hint
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .and_then(|hint| resolve_url(Some(raw), hint).or_else(|| resolve_url(None, hint)))
        .unwrap_or_else(|| raw.trim().to_string());

    if let Some(parsed) = parse_http_url(&effective) {
        format_http_url(&parsed, true)
    } else {
        effective
    }
}

pub fn is_shortener_url(url: &str) -> bool {
    let Some(parsed) = parse_http_url(url) else {
        return false;
    };
    let host = parsed.host.strip_prefix("www.").unwrap_or(&parsed.host);
    matches!(host, "t.co" | "bit.ly" | "tinyurl.com")
}

pub fn resolve_short_url_with<F>(url: &str, resolver: F) -> String
where
    F: FnOnce(&str) -> Option<String>,
{
    let trimmed = url.trim();
    if !is_shortener_url(trimmed) {
        return trimmed.to_string();
    }
    match resolver(trimmed) {
        Some(resolved) if !resolved.trim().is_empty() => resolved.trim().to_string(),
        _ => trimmed.to_string(),
    }
}

#[cfg(test)]
pub fn resolve_short_url(url: &str) -> String {
    resolve_short_url_with(url, |short_url| {
        let limits = FetchLimits {
            max_bytes: 64 * 1024,
            ..FetchLimits::default()
        };
        fetch(short_url, limits).ok().map(|resp| resp.final_url)
    })
}

fn strip_arxiv_version(id: &str) -> &str {
    if let Some(v_pos) = id.rfind('v') {
        let suffix = &id[v_pos + 1..];
        if !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && v_pos > 0
            && id.as_bytes()[v_pos - 1].is_ascii_digit()
        {
            return &id[..v_pos];
        }
    }
    id
}

fn is_x_url(url: &str) -> bool {
    parse_http_url(url).is_some_and(|p| is_x_host(&p.host))
}

fn primary_outbound_url(cand: &Candidate) -> Option<String> {
    for link in &cand.links {
        if !is_x_url(link) {
            return Some(link.clone());
        }
    }
    cand.url.as_ref().filter(|u| !is_x_url(u)).cloned()
}

fn candidate_identity_keys(cand: &Candidate) -> Vec<String> {
    let mut keys = Vec::new();
    let mut push_unique = |k: String| {
        if !k.is_empty() && !keys.contains(&k) {
            keys.push(k);
        }
    };

    push_unique(cand.key.clone());
    if let Some(arxiv_id) = cand.key.strip_prefix("arxiv:") {
        push_unique(format!("arxiv:{}", strip_arxiv_version(arxiv_id)));
    }

    if let Some(ref u) = cand.url {
        if !is_x_url(u) {
            push_unique(format!("url:{u}"));
            if u.contains("arxiv.org") {
                if let Some(id) = extract_arxiv_id(u) {
                    push_unique(format!("arxiv:{id}"));
                    push_unique(format!("arxiv:{}", strip_arxiv_version(&id)));
                }
            }
        }
    }

    if let Some(primary) = primary_outbound_url(cand) {
        push_unique(format!("url:{primary}"));
        if primary.contains("arxiv.org") {
            if let Some(id) = extract_arxiv_id(&primary) {
                push_unique(format!("arxiv:{id}"));
                push_unique(format!("arxiv:{}", strip_arxiv_version(&id)));
            }
        }
    }

    keys
}

fn format_bookmark_prefix(author: Option<&str>, tweet_text: &str) -> String {
    let clean = tweet_text.trim();
    if let Some(a) = author.map(str::trim).filter(|s| !s.is_empty()) {
        let handle = if a.starts_with('@') || a.contains(' ') {
            a.to_string()
        } else {
            format!("@{a}")
        };
        format!("> Bookmarked: {handle} — {clean}")
    } else {
        format!("> Bookmarked: {clean}")
    }
}

fn merge_candidates(existing: &mut Candidate, incoming: Candidate) {
    let existing_is_x = existing.key.starts_with("x:") || existing.source == "X BOOKMARK";
    let incoming_is_x = incoming.key.starts_with("x:") || incoming.source == "X BOOKMARK";

    // Preserve `"X BOOKMARK"` badge when either side is a bookmark; otherwise prefer specific
    // feed/arXiv badges over generic `"SEARCH"`.
    if (incoming.skip_triage && !existing.skip_triage)
        || (existing.source == "SEARCH" && incoming.source != "SEARCH")
    {
        existing.source = incoming.source.clone();
    }
    existing.skip_triage = existing.skip_triage || incoming.skip_triage;

    // Prefer canonical article/arXiv key & URL over an X status wrapper so seen-tracking
    // covers the underlying primary source on future runs.
    if existing.key.starts_with("x:") && !incoming.key.starts_with("x:") {
        existing.key = incoming.key.clone();
    }
    match (&existing.url, &incoming.url) {
        (None, Some(u)) => existing.url = Some(u.clone()),
        (Some(eu), Some(iu)) if is_x_url(eu) && !is_x_url(iu) => {
            existing.url = Some(iu.clone());
        }
        _ => {}
    }

    // Prefer real article title/author/published metadata when merging an X post with an article.
    if incoming.title.is_some() && (existing.title.is_none() || (existing_is_x && !incoming_is_x)) {
        existing.title = incoming.title;
    }
    let existing_author_snapshot = existing.author.clone();
    if incoming.author.is_some() && (existing.author.is_none() || (existing_is_x && !incoming_is_x))
    {
        existing.author = incoming.author.clone();
    }
    if incoming.published.is_some()
        && (existing.published.is_none() || (existing_is_x && !incoming_is_x))
    {
        existing.published = incoming.published;
    }

    // Merge text: if one side is a bookmark post and the other is the article summary/body,
    // keep the bookmark note above the article text per §5.4.
    if existing_is_x && !incoming_is_x && !incoming.text.trim().is_empty() {
        if existing.text.trim().is_empty() {
            existing.text = incoming.text;
        } else if !existing.text.starts_with("> Bookmarked:") {
            let note = format_bookmark_prefix(existing_author_snapshot.as_deref(), &existing.text);
            existing.text = format!("{note}\n\n{}", incoming.text.trim());
        }
    } else if !existing_is_x
        && incoming_is_x
        && incoming.skip_triage
        && !incoming.text.trim().is_empty()
    {
        if existing.text.trim().is_empty() {
            existing.text = incoming.text;
        } else if !existing.text.starts_with("> Bookmarked:") {
            let note = format_bookmark_prefix(incoming.author.as_deref(), &incoming.text);
            existing.text = format!("{note}\n\n{}", existing.text.trim());
        }
    } else if incoming.text.len() > existing.text.len() {
        existing.text = incoming.text;
    }

    for link in incoming.links {
        if !existing.links.contains(&link) {
            existing.links.push(link);
        }
    }
    for m in incoming.media {
        if !existing.media.iter().any(|em| em.url == m.url) {
            existing.media.push(m);
        }
    }
}

pub fn dedupe_candidates_with<F>(
    candidates: Vec<Candidate>,
    state: &ReaderStateFile,
    mut short_resolver: F,
) -> Vec<Candidate>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut out: Vec<Candidate> = Vec::new();
    let mut key_to_idx: HashMap<String, usize> = HashMap::new();

    for mut cand in candidates {
        if let Some(raw_url) = cand.url.take() {
            let expanded = resolve_short_url_with(&raw_url, &mut short_resolver);
            cand.url = Some(canonicalize_url(&expanded, None));
        }

        let mut clean_links = Vec::with_capacity(cand.links.len());
        for raw_link in cand.links {
            let expanded = resolve_short_url_with(&raw_link, &mut short_resolver);
            let canon = canonicalize_url(&expanded, None);
            if !canon.is_empty() && !clean_links.contains(&canon) {
                clean_links.push(canon);
            }
        }
        cand.links = clean_links;

        if cand.key.starts_with("url:") {
            if let Some(ref u) = cand.url {
                cand.key = format!("url:{u}");
            } else {
                let raw_k = &cand.key[4..];
                let expanded = resolve_short_url_with(raw_k, &mut short_resolver);
                cand.key = format!("url:{}", canonicalize_url(&expanded, None));
            }
        } else if cand.key.is_empty() {
            if let Some(ref u) = cand.url {
                cand.key = format!("url:{u}");
            }
        }

        let aliases = candidate_identity_keys(&cand);
        if aliases.iter().any(|k| state.is_seen(k)) {
            continue;
        }

        if let Some(existing_idx) = aliases.iter().find_map(|k| key_to_idx.get(k).copied()) {
            merge_candidates(&mut out[existing_idx], cand);
            let updated_aliases = candidate_identity_keys(&out[existing_idx]);
            for k in updated_aliases {
                key_to_idx.insert(k, existing_idx);
            }
        } else {
            let idx = out.len();
            for k in aliases {
                key_to_idx.insert(k, idx);
            }
            out.push(cand);
        }
    }

    out
}

pub fn dedupe_candidates(candidates: Vec<Candidate>, state: &ReaderStateFile) -> Vec<Candidate> {
    dedupe_candidates_with(candidates, state, |short_url| {
        let limits = FetchLimits {
            max_bytes: 64 * 1024,
            ..FetchLimits::default()
        };
        fetch(short_url, limits).ok().map(|resp| resp.final_url)
    })
}

pub fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let max_scan = after_amp.len().min(14);
        if let Some(semi) = after_amp[..max_scan].find(';') {
            let entity = &after_amp[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(decoded.as_str());
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        let ch = char::from_u32(code)?;
        return Some(ch.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code = dec.parse::<u32>().ok()?;
        let ch = char::from_u32(code)?;
        return Some(ch.to_string());
    }
    const ENTITIES: &[(&str, &str)] = &[
        ("amp", "&"),
        ("lt", "<"),
        ("gt", ">"),
        ("quot", "\""),
        ("apos", "'"),
        ("#39", "'"),
        ("nbsp", " "),
        ("mdash", "—"),
        ("ndash", "–"),
        ("rsquo", "'"),
        ("lsquo", "'"),
        ("rdquo", "\""),
        ("ldquo", "\""),
        ("hellip", "..."),
        ("le", "≤"),
        ("ge", "≥"),
        ("ne", "≠"),
        ("times", "×"),
        ("minus", "−"),
        ("plusmn", "±"),
        ("rarr", "→"),
        ("larr", "←"),
        ("harr", "↔"),
        ("rArr", "⇒"),
        ("infin", "∞"),
        ("approx", "≈"),
        ("sim", "∼"),
        ("bull", "•"),
        ("middot", "·"),
        ("copy", "©"),
    ];
    ENTITIES
        .iter()
        .find(|&&(k, _)| k == entity)
        .map(|&(_, v)| v.to_string())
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
    if let Some(after_cdata) = s.strip_prefix("<![CDATA[") {
        let close_off = after_cdata.find("]]>")?;
        let rel_end = 9 + close_off + 2;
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

    let scan_limit = bytes.len().min(8192);
    let mut in_quote: Option<u8> = None;
    for (offset, &b) in bytes[1..scan_limit].iter().enumerate() {
        let idx = offset + 1;
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
        } else if b == b'<' {
            return None;
        } else if b == b'>' {
            return Some((idx, &s[1..idx]));
        }
    }
    None
}

fn is_void_tag(name: &str) -> bool {
    const VOIDS: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    VOIDS.contains(&name)
}

fn split_tag_name_and_rest(raw_tag: &str) -> (bool, String, &str, bool) {
    let trimmed = raw_tag.trim();
    let is_close = trimmed.starts_with('/');
    let after_slash = trimmed.trim_start_matches('/');
    let name_end = after_slash
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(after_slash.len());
    let name = after_slash[..name_end].to_ascii_lowercase();
    let rest = &after_slash[name_end..];
    let self_close = is_void_tag(&name) || rest.trim_end().ends_with('/');
    (
        is_close,
        name,
        rest.trim_end_matches('/').trim(),
        self_close,
    )
}

fn parse_attrs(attr_str: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = attr_str.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = attr_str[key_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let val = decode_entities(&attr_str[val_start..i]);
                if i < bytes.len() && bytes[i] == q {
                    i += 1;
                }
                if !key.is_empty() {
                    attrs.push((key, val));
                }
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let raw_val = attr_str[val_start..i].trim_end_matches('/');
                let val = decode_entities(raw_val);
                if !key.is_empty() {
                    attrs.push((key, val));
                }
            }
        } else if !key.is_empty() {
            attrs.push((key, String::new()));
        }
    }
    attrs
}

fn get_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn find_closing_raw_tag(s: &str, tag_name_lower: &str) -> Option<(usize, usize)> {
    let close_pat = format!("</{tag_name_lower}");
    let lower = s.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&close_pat) {
        let start = search_from + rel;
        let after_name = start + close_pat.len();
        if let Some(rem) = lower.get(after_name..) {
            let trimmed = rem.trim_start();
            if trimmed.starts_with('>') {
                let consumed_ws = rem.len() - trimmed.len();
                let end = after_name + consumed_ws + 1;
                return Some((start, end));
            }
        }
        search_from = after_name;
    }
    None
}

fn find_balanced_element_end(s: &str, tag_name_lower: &str, after_open: usize) -> (usize, usize) {
    let bytes = s.as_bytes();
    let mut pos = after_open;
    let mut depth = 1usize;

    while pos < bytes.len() {
        let Some(rel_lt) = s[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        if let Some((rel_end, raw_tag)) = parse_html_tag(&s[lt_idx..]) {
            if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?')
            {
                let (is_close, name, _, self_close) = split_tag_name_and_rest(raw_tag);
                if name == tag_name_lower {
                    if is_close {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return (lt_idx, lt_idx + rel_end + 1);
                        }
                    } else if !self_close {
                        depth += 1;
                    }
                }
            }
            pos = lt_idx + rel_end + 1;
        } else {
            pos = lt_idx + 1;
        }
    }

    (s.len(), s.len())
}

fn is_boilerplate_token(tok: &str) -> bool {
    let t = tok.trim().to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    // Layout modifier classes on wrapper containers (e.g. `has-sidebar`, `no-sidebar`, `comments-open`)
    // describe page state rather than marking the container itself as boilerplate.
    if t.starts_with("has-")
        || t.starts_with("no-")
        || t.starts_with("with-")
        || t.starts_with("without-")
        || t.ends_with("-open")
        || t.ends_with("-closed")
    {
        return false;
    }

    const EXACT: &[&str] = &[
        "social-share",
        "social_share",
        "post-share",
        "share_buttons",
        "share-buttons",
        "related-posts",
        "related_posts",
        "related-articles",
        "related_articles",
        "comment-section",
        "comment_section",
        "comment-list",
        "comment-area",
        "ad",
        "ads",
        "ad-slot",
        "ad_slot",
        "ad-container",
        "ad_container",
        "ad-banner",
        "ad-unit",
        "site-header",
        "site_header",
        "site-nav",
        "site_nav",
        "top-nav",
        "main-nav",
        "sign-up",
    ];
    if EXACT.contains(&t.as_str()) || t.starts_with("share-") || t.starts_with("share_") {
        return true;
    }

    const SEGS: &[&str] = &[
        "cookie",
        "cookies",
        "consent",
        "gdpr",
        "banner",
        "newsletter",
        "subscribe",
        "signup",
        "share",
        "recommended",
        "comments",
        "disqus",
        "advert",
        "advertisement",
        "sponsored",
        "promo",
        "sidebar",
        "breadcrumb",
        "breadcrumbs",
        "navbar",
        "menu",
        "popup",
        "modal",
        "paywall",
    ];
    t.split(['-', '_']).any(|seg| SEGS.contains(&seg))
}

fn is_boilerplate_element(tag_name: &str, attrs: &[(String, String)]) -> bool {
    if matches!(tag_name, "html" | "body" | "main" | "article") {
        return false;
    }

    if let Some(role) = get_attr(attrs, "role") {
        for r in role.split_whitespace() {
            if matches!(
                r.to_ascii_lowercase().as_str(),
                "navigation"
                    | "banner"
                    | "contentinfo"
                    | "complementary"
                    | "dialog"
                    | "alertdialog"
                    | "menu"
                    | "menubar"
                    | "search"
            ) {
                return true;
            }
        }
    }

    for attr_name in ["id", "class", "aria-label"] {
        if let Some(val) = get_attr(attrs, attr_name) {
            for tok in val.split_whitespace() {
                if is_boilerplate_token(tok) {
                    return true;
                }
            }
        }
    }

    false
}

fn has_class(attrs: &[(String, String)], target_case_insensitive: &str) -> bool {
    let Some(cls) = get_attr(attrs, "class") else {
        return false;
    };
    cls.split_whitespace()
        .any(|c| c.eq_ignore_ascii_case(target_case_insensitive))
}

struct HtmlMeta {
    title: Option<String>,
    canonical_hint: Option<String>,
    author: Option<String>,
    published: Option<String>,
}

fn extract_html_metadata(html: &str) -> HtmlMeta {
    let mut meta = HtmlMeta {
        title: None,
        canonical_hint: None,
        author: None,
        published: None,
    };
    let mut og_title: Option<String> = None;

    let bytes = html.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_lt) = html[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&html[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_tag = lt_idx + rel_end + 1;
        if raw_tag.starts_with("!--") || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
            pos = after_tag;
            continue;
        }
        let (is_close, name, attr_str, _) = split_tag_name_and_rest(raw_tag);
        if !is_close {
            match name.as_str() {
                "title" if meta.title.is_none() => {
                    if let Some((close_start, close_end)) =
                        find_closing_raw_tag(&html[after_tag..], "title")
                    {
                        let inner = &html[after_tag..after_tag + close_start];
                        let clean = normalize_ws(&decode_entities(inner));
                        if !clean.is_empty() {
                            meta.title = Some(clean);
                        }
                        pos = after_tag + close_end;
                        continue;
                    }
                }
                "link" if meta.canonical_hint.is_none() => {
                    let attrs = parse_attrs(attr_str);
                    let is_canon = get_attr(&attrs, "rel").is_some_and(|rel| {
                        rel.split_whitespace()
                            .any(|t| t.eq_ignore_ascii_case("canonical"))
                    });
                    if is_canon {
                        if let Some(href) = get_attr(&attrs, "href")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            meta.canonical_hint = Some(href.to_string());
                        }
                    }
                }
                "meta" => {
                    let attrs = parse_attrs(attr_str);
                    let key = get_attr(&attrs, "name")
                        .or_else(|| get_attr(&attrs, "property"))
                        .map(|s| s.trim().to_ascii_lowercase());
                    let content = get_attr(&attrs, "content")
                        .map(normalize_ws)
                        .filter(|c| !c.is_empty());
                    if let (Some(k), Some(val)) = (key, content) {
                        match k.as_str() {
                            "author" | "dc.creator" | "dcterms.creator" | "byl"
                                if meta.author.is_none() =>
                            {
                                meta.author = Some(val);
                            }
                            "article:author"
                                if meta.author.is_none() && !val.starts_with("http") =>
                            {
                                meta.author = Some(val);
                            }
                            "article:published_time"
                            | "og:published_time"
                            | "pubdate"
                            | "publish_date"
                            | "date"
                            | "dc.date"
                            | "dcterms.issued"
                                if meta.published.is_none() =>
                            {
                                meta.published = Some(val);
                            }
                            "og:title" | "twitter:title" if og_title.is_none() => {
                                og_title = Some(val);
                            }
                            _ => {}
                        }
                    }
                }
                "time" if meta.published.is_none() => {
                    let attrs = parse_attrs(attr_str);
                    if let Some(dt) = get_attr(&attrs, "datetime")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        meta.published = Some(dt.to_string());
                    }
                }
                _ => {}
            }
        }
        pos = after_tag;
    }

    if meta.title.is_none() {
        meta.title = og_title;
    }
    meta
}

fn find_largest_element_inner<'a>(html: &'a str, tag_lower: &str) -> Option<&'a str> {
    let mut best: Option<&'a str> = None;
    let bytes = html.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_lt) = html[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&html[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_open = lt_idx + rel_end + 1;
        if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?') {
            let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
            if !is_close && !self_close && name == tag_lower {
                let attrs = parse_attrs(attr_str);
                let (inner_end, after_close) =
                    find_balanced_element_end(html, tag_lower, after_open);
                if !is_boilerplate_element(&name, &attrs) {
                    let slice = &html[after_open..inner_end];
                    if best.is_none_or(|prev| slice.len() > prev.len()) {
                        best = Some(slice);
                    }
                }
                pos = after_close;
                continue;
            }
        }
        pos = after_open;
    }

    best
}

fn select_readable_scope(html: &str) -> &str {
    let article = find_largest_element_inner(html, "article");
    let main = find_largest_element_inner(html, "main");
    let body = find_largest_element_inner(html, "body");

    match (article, main, body) {
        (Some(a), Some(m), _) => {
            if a.len() >= m.len() / 2 {
                a
            } else {
                m
            }
        }
        (Some(a), None, Some(b)) => {
            if a.len() >= 400 || a.len() >= b.len() / 4 {
                a
            } else {
                b
            }
        }
        (Some(a), None, None) => a,
        (None, Some(m), Some(b)) => {
            if m.len() >= 400 || m.len() >= b.len() / 4 {
                m
            } else {
                b
            }
        }
        (None, Some(m), None) => m,
        (None, None, Some(b)) => b,
        (None, None, None) => html,
    }
}

fn extract_tex_from_math_subtree(
    sub_html: &str,
    outer_attrs: &[(String, String)],
) -> (Option<String>, bool) {
    let mut is_display = has_class(outer_attrs, "katex-display")
        || has_class(outer_attrs, "MathJax_Display")
        || get_attr(outer_attrs, "display")
            .is_some_and(|d| d.eq_ignore_ascii_case("block") || d.eq_ignore_ascii_case("true"));

    let mut alttext_fallback = get_attr(outer_attrs, "alttext")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let bytes = sub_html.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_lt) = sub_html[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&sub_html[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_open = lt_idx + rel_end + 1;
        if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?') {
            let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
            if !is_close {
                let attrs = parse_attrs(attr_str);
                if name == "math" {
                    if get_attr(&attrs, "display").is_some_and(|d| {
                        d.eq_ignore_ascii_case("block") || d.eq_ignore_ascii_case("true")
                    }) {
                        is_display = true;
                    }
                    if alttext_fallback.is_none() {
                        alttext_fallback = get_attr(&attrs, "alttext")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                } else if name == "annotation" && !self_close {
                    let is_tex = get_attr(&attrs, "encoding").is_none_or(|enc| {
                        let e = enc.to_ascii_lowercase();
                        e.contains("tex")
                    });
                    let (inner_end, after_close) =
                        find_balanced_element_end(sub_html, "annotation", after_open);
                    if is_tex {
                        let raw_tex = decode_entities(&sub_html[after_open..inner_end]);
                        let clean_tex = raw_tex.trim();
                        if !clean_tex.is_empty() {
                            return (Some(clean_tex.to_string()), is_display);
                        }
                    }
                    pos = after_close;
                    continue;
                }
            }
        }
        pos = after_open;
    }

    (alttext_fallback, is_display)
}

fn parse_px_dimension(val: Option<&str>) -> Option<u32> {
    let raw = val?.trim();
    if raw.ends_with('%') {
        return None;
    }
    let digits = raw.trim_end_matches("px").trim();
    digits.parse::<u32>().ok()
}

fn is_blocked_image_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    [
        "/ads/",
        "/ad/",
        "/avatar",
        "/emoji/",
        "twemoji",
        "1x1",
        "pixel",
        "gravatar",
        "doubleclick",
        "googlesyndication",
        "beacon",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

fn resolve_and_filter_image(
    attrs: &[(String, String)],
    base_url: Option<&str>,
    override_caption: Option<&str>,
) -> Option<MediaRef> {
    if is_boilerplate_element("img", attrs) {
        return None;
    }
    if let Some(cls) = get_attr(attrs, "class") {
        let cls_lower = cls.to_ascii_lowercase();
        if cls_lower.contains("avatar")
            || cls_lower.contains("emoji")
            || cls_lower.contains("wp-smiley")
            || cls_lower.contains("tracking")
        {
            return None;
        }
    }

    let raw_src = get_attr(attrs, "src")
        .filter(|s| !s.trim().is_empty() && !s.trim().to_ascii_lowercase().starts_with("data:"))
        .or_else(|| get_attr(attrs, "data-src"))?
        .trim();
    if raw_src.is_empty() {
        return None;
    }

    let resolved_url = if let Some(u) = resolve_url(base_url, raw_src) {
        u
    } else if base_url.is_none()
        && !raw_src.contains(':')
        && (raw_src.starts_with('/') || !raw_src.starts_with('#'))
    {
        raw_src.to_string()
    } else {
        return None;
    };

    if is_blocked_image_url(&resolved_url) {
        return None;
    }

    let width = parse_px_dimension(get_attr(attrs, "width"));
    let height = parse_px_dimension(get_attr(attrs, "height"));
    if width.is_some_and(|w| w < 200) || height.is_some_and(|h| h < 200) {
        return None;
    }

    let alt = override_caption
        .map(normalize_ws)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            get_attr(attrs, "alt")
                .map(normalize_ws)
                .filter(|s| !s.is_empty())
        });

    Some(MediaRef {
        url: resolved_url,
        alt,
        width,
        height,
    })
}

fn plain_inline_text(html_fragment: &str) -> String {
    let mut out = String::new();
    let bytes = html_fragment.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((rel_end, raw_tag)) = parse_html_tag(&html_fragment[i..]) {
                if !raw_tag.starts_with("!--") {
                    let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
                    if !is_close {
                        let attrs = parse_attrs(attr_str);
                        if name == "math"
                            || has_class(&attrs, "katex")
                            || has_class(&attrs, "katex-display")
                        {
                            let (inner_end, after_close) =
                                find_balanced_element_end(html_fragment, &name, i + rel_end + 1);
                            let sub = &html_fragment[i + rel_end + 1..inner_end];
                            if let (Some(tex), _) = extract_tex_from_math_subtree(sub, &attrs) {
                                append_inline_piece(&mut out, &format!("${tex}$"), false, false);
                            }
                            i = after_close;
                            continue;
                        }
                        if name == "code" && !self_close {
                            out.push('`');
                        }
                    } else if name == "code" {
                        out.push('`');
                    }
                }
                i += rel_end + 1;
                continue;
            }
        }
        let search_from = if bytes[i] == b'<' { i + 1 } else { i };
        let next_lt = html_fragment[search_from..]
            .find('<')
            .map(|p| search_from + p)
            .unwrap_or(bytes.len());
        let decoded = decode_entities(&html_fragment[i..next_lt]);
        let lead = decoded.chars().next().is_some_and(char::is_whitespace);
        let trail = decoded.chars().last().is_some_and(char::is_whitespace);
        let collapsed = normalize_ws(&decoded);
        append_inline_piece(&mut out, &collapsed, lead, trail);
        i = next_lt;
    }
    normalize_ws(&out)
}

fn inspect_figure_inner(fig_html: &str, base_url: Option<&str>) -> (Option<String>, bool) {
    let mut caption: Option<String> = None;
    let mut has_surviving_img = false;

    let bytes = fig_html.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel_lt) = fig_html[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&fig_html[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_open = lt_idx + rel_end + 1;
        if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?') {
            let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
            if !is_close {
                let attrs = parse_attrs(attr_str);
                if name == "figcaption" && !self_close && caption.is_none() {
                    let (inner_end, after_close) =
                        find_balanced_element_end(fig_html, "figcaption", after_open);
                    let text = plain_inline_text(&fig_html[after_open..inner_end]);
                    if !text.is_empty() {
                        caption = Some(text);
                    }
                    pos = after_close;
                    continue;
                } else if name == "img"
                    && resolve_and_filter_image(&attrs, base_url, None).is_some()
                {
                    has_surviving_img = true;
                }
            }
        }
        pos = after_open;
    }

    (caption, has_surviving_img)
}

fn render_html_table(table_html: &str) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let bytes = table_html.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_lt) = table_html[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&table_html[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_open = lt_idx + rel_end + 1;
        if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?') {
            let (is_close, name, _, self_close) = split_tag_name_and_rest(raw_tag);
            if !is_close && !self_close && name == "tr" {
                let (tr_end, tr_after_close) =
                    find_balanced_element_end(table_html, "tr", after_open);
                let tr_inner = &table_html[after_open..tr_end];
                let cells = extract_table_row_cells(tr_inner);
                if cells.iter().any(|c| !c.is_empty()) {
                    rows.push(cells);
                }
                pos = tr_after_close;
                continue;
            }
        }
        pos = after_open;
    }

    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 || rows.is_empty() {
        return String::new();
    }

    let mut md = String::new();
    for (row_idx, row) in rows.iter().enumerate() {
        md.push('|');
        for col_idx in 0..col_count {
            let cell = row.get(col_idx).map(String::as_str).unwrap_or("");
            let escaped = cell.replace('|', "\\|");
            md.push(' ');
            md.push_str(&escaped);
            md.push_str(" |");
        }
        md.push('\n');
        if row_idx == 0 {
            md.push('|');
            for _ in 0..col_count {
                md.push_str(" --- |");
            }
            md.push('\n');
        }
    }
    md
}

fn extract_table_row_cells(tr_inner: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let bytes = tr_inner.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_lt) = tr_inner[pos..].find('<') else {
            break;
        };
        let lt_idx = pos + rel_lt;
        let Some((rel_end, raw_tag)) = parse_html_tag(&tr_inner[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_open = lt_idx + rel_end + 1;
        if !raw_tag.starts_with("!--") && !raw_tag.starts_with('!') && !raw_tag.starts_with('?') {
            let (is_close, name, _, self_close) = split_tag_name_and_rest(raw_tag);
            if !is_close && matches!(name.as_str(), "th" | "td") {
                if self_close {
                    cells.push(String::new());
                    pos = after_open;
                    continue;
                }
                let (cell_end, cell_after_close) =
                    find_balanced_element_end(tr_inner, &name, after_open);
                let cell_text = plain_inline_text(&tr_inner[after_open..cell_end]);
                cells.push(cell_text);
                pos = cell_after_close;
                continue;
            }
        }
        pos = after_open;
    }
    cells
}

fn ends_with_line_start_or_space(out: &str) -> bool {
    out.is_empty() || out.ends_with(' ') || out.ends_with('\n') || out.ends_with('\t')
}

fn append_inline_piece(
    out: &mut String,
    collapsed: &str,
    had_leading_ws: bool,
    had_trailing_ws: bool,
) {
    if collapsed.is_empty() {
        if had_leading_ws && !ends_with_line_start_or_space(out) {
            out.push(' ');
        }
        return;
    }
    if had_leading_ws && !ends_with_line_start_or_space(out) {
        out.push(' ');
    }
    out.push_str(collapsed);
    if had_trailing_ws && !out.ends_with(' ') && !out.ends_with('\n') {
        out.push(' ');
    }
}

fn ensure_paragraph_break(out: &mut String, blockquote_depth: usize) {
    while out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() {
        if blockquote_depth > 0 {
            out.push_str(&"> ".repeat(blockquote_depth));
        }
        return;
    }
    if blockquote_depth > 0 {
        let prefix = "> ".repeat(blockquote_depth);
        if out.ends_with(&prefix) {
            return;
        }
        let empty_quote_line = ">".repeat(blockquote_depth);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&empty_quote_line);
        out.push('\n');
        out.push_str(&prefix);
    } else if out.ends_with("\n\n") {
        // Already at paragraph break.
    } else if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

enum ListKind {
    Unordered,
    Ordered(usize),
}

struct FigureState {
    end_idx: usize,
    caption: Option<String>,
    skip_figcaption: bool,
}

pub fn extract_readable_html(html: &str, base_url: Option<&str>) -> ExtractedArticle {
    let meta = extract_html_metadata(html);
    let canonical_url = match (base_url, meta.canonical_hint.as_deref()) {
        (Some(base), hint) => Some(canonicalize_url(base, hint)),
        (None, Some(hint)) => resolve_url(None, hint).map(|u| canonicalize_url(&u, None)),
        (None, None) => None,
    };
    let effective_base = base_url.or(canonical_url.as_deref());

    let scope = select_readable_scope(html);
    let bytes = scope.as_bytes();
    let mut i = 0usize;

    let mut out = String::new();
    let mut media: Vec<MediaRef> = Vec::new();
    let mut skip_state: Option<(String, usize)> = None;
    let mut in_pre = false;
    let mut in_inline_code = false;
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut blockquote_depth = 0usize;
    let mut figure_stack: Vec<FigureState> = Vec::new();

    while i < bytes.len() {
        while figure_stack.last().is_some_and(|f| i >= f.end_idx) {
            figure_stack.pop();
        }

        if bytes[i] == b'<' {
            if let Some((rel_end, raw_tag)) = parse_html_tag(&scope[i..]) {
                let after_tag = i + rel_end + 1;

                if raw_tag.starts_with("!--") {
                    i = after_tag;
                    continue;
                }
                if let Some(cdata_body) = raw_tag
                    .strip_prefix("![CDATA[")
                    .and_then(|s| s.strip_suffix("]]"))
                {
                    if skip_state.is_none() {
                        if in_pre {
                            out.push_str(cdata_body);
                        } else {
                            let lead = cdata_body.chars().next().is_some_and(char::is_whitespace);
                            let trail = cdata_body.chars().last().is_some_and(char::is_whitespace);
                            append_inline_piece(&mut out, &normalize_ws(cdata_body), lead, trail);
                        }
                    }
                    i = after_tag;
                    continue;
                }
                if raw_tag.starts_with('!') || raw_tag.starts_with('?') {
                    i = after_tag;
                    continue;
                }

                let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);

                // Raw-text elements `<script>` and `<style>` can contain `<` in JS/CSS literals,
                // so scan straight to their matching closing tag.
                if !is_close && !self_close && (name == "script" || name == "style") {
                    if let Some((close_rel_start, close_rel_end)) =
                        find_closing_raw_tag(&scope[after_tag..], &name)
                    {
                        if skip_state.is_none() && name == "script" {
                            let attrs = parse_attrs(attr_str);
                            if let Some(t) = get_attr(&attrs, "type") {
                                let t_lower = t.to_ascii_lowercase();
                                if t_lower.starts_with("math/tex") {
                                    let raw_tex = decode_entities(
                                        &scope[after_tag..after_tag + close_rel_start],
                                    );
                                    let tex = raw_tex.trim();
                                    if !tex.is_empty() {
                                        if t_lower.contains("mode=display") {
                                            ensure_paragraph_break(&mut out, 0);
                                            out.push_str("$$");
                                            out.push_str(tex);
                                            out.push_str("$$\n\n");
                                        } else {
                                            out.push('$');
                                            out.push_str(tex);
                                            out.push('$');
                                        }
                                    }
                                }
                            }
                        }
                        i = after_tag + close_rel_end;
                        continue;
                    }
                }

                if let Some((ref skip_tag, ref mut depth)) = skip_state {
                    if name == *skip_tag {
                        if is_close {
                            *depth = depth.saturating_sub(1);
                            if *depth == 0 {
                                skip_state = None;
                            }
                        } else if !self_close {
                            *depth += 1;
                        }
                    }
                    i = after_tag;
                    continue;
                }

                if !in_pre && !is_close {
                    let attrs = parse_attrs(attr_str);

                    // Skip duplicate visual MathJax/KaTeX preview nodes.
                    if has_class(&attrs, "MathJax_Preview") || has_class(&attrs, "katex-html") {
                        if !self_close {
                            skip_state = Some((name, 1));
                        }
                        i = after_tag;
                        continue;
                    }

                    // Extract MathJax / KaTeX / MathML equations once without duplicate HTML spans.
                    if name == "math"
                        || name == "mjx-container"
                        || has_class(&attrs, "katex-display")
                        || has_class(&attrs, "katex")
                        || has_class(&attrs, "MathJax")
                        || has_class(&attrs, "MathJax_Display")
                    {
                        let (inner_end, after_close) = if self_close {
                            (after_tag, after_tag)
                        } else {
                            find_balanced_element_end(scope, &name, after_tag)
                        };
                        let sub_html = &scope[after_tag..inner_end];
                        let (tex_opt, is_display) = extract_tex_from_math_subtree(sub_html, &attrs);
                        if let Some(tex) = tex_opt {
                            if is_display {
                                ensure_paragraph_break(&mut out, 0);
                                out.push_str("$$");
                                out.push_str(&tex);
                                out.push_str("$$\n\n");
                            } else {
                                out.push('$');
                                out.push_str(&tex);
                                out.push('$');
                            }
                        } else {
                            let fallback = plain_inline_text(sub_html);
                            if !fallback.is_empty() {
                                append_inline_piece(&mut out, &fallback, false, false);
                            }
                        }
                        i = after_close;
                        continue;
                    }

                    // Skip structural boilerplate tags and boilerplate-classed subtrees.
                    if matches!(
                        name.as_str(),
                        "nav"
                            | "footer"
                            | "aside"
                            | "svg"
                            | "noscript"
                            | "form"
                            | "iframe"
                            | "button"
                            | "dialog"
                    ) || is_boilerplate_element(&name, &attrs)
                    {
                        if !self_close {
                            skip_state = Some((name, 1));
                        }
                        i = after_tag;
                        continue;
                    }

                    // GFM Table extraction.
                    if name == "table" && !self_close {
                        let (table_end, after_close) =
                            find_balanced_element_end(scope, "table", after_tag);
                        let table_md = render_html_table(&scope[after_tag..table_end]);
                        if !table_md.is_empty() {
                            ensure_paragraph_break(&mut out, 0);
                            out.push_str(&table_md);
                            out.push('\n');
                        }
                        i = after_close;
                        continue;
                    }

                    // Track `<figure>` captions so `<img>` receives `<figcaption>` without duplicating it.
                    if name == "figure" && !self_close {
                        let (fig_end, _) = find_balanced_element_end(scope, "figure", after_tag);
                        let (caption, has_img) =
                            inspect_figure_inner(&scope[after_tag..fig_end], effective_base);
                        figure_stack.push(FigureState {
                            end_idx: fig_end,
                            caption: if has_img { caption } else { None },
                            skip_figcaption: has_img,
                        });
                        ensure_paragraph_break(&mut out, blockquote_depth);
                        i = after_tag;
                        continue;
                    }

                    if name == "figcaption"
                        && !self_close
                        && figure_stack.last().is_some_and(|f| f.skip_figcaption)
                    {
                        let (_, after_close) =
                            find_balanced_element_end(scope, "figcaption", after_tag);
                        i = after_close;
                        continue;
                    }

                    // Content image extraction.
                    if name == "img" {
                        let fig_caption = figure_stack.last().and_then(|f| f.caption.as_deref());
                        if let Some(media_ref) =
                            resolve_and_filter_image(&attrs, effective_base, fig_caption)
                        {
                            let idx = media.len();
                            let label = media_ref
                                .alt
                                .clone()
                                .unwrap_or_else(|| "Figure".to_string());
                            media.push(media_ref);
                            ensure_paragraph_break(&mut out, 0);
                            out.push_str(&format!("![{label}](fig:{idx})\n\n"));
                        }
                        i = after_tag;
                        continue;
                    }
                }

                // Standard block and inline formatting tags.
                match (is_close, name.as_str()) {
                    (false, "h1") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        out.push_str("# ");
                    }
                    (false, "h2") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        out.push_str("## ");
                    }
                    (false, "h3" | "h4" | "h5" | "h6") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        out.push_str("### ");
                    }
                    (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") if !in_pre => {
                        ensure_paragraph_break(&mut out, blockquote_depth);
                    }
                    (false, "p" | "div" | "section" | "header") if !in_pre => {
                        if list_stack.is_empty() {
                            ensure_paragraph_break(&mut out, blockquote_depth);
                        }
                    }
                    (true, "p" | "figure") if !in_pre => {
                        if name == "figure" {
                            figure_stack.pop();
                        }
                        if list_stack.is_empty() {
                            ensure_paragraph_break(&mut out, blockquote_depth);
                        }
                    }
                    (false, "br") => {
                        while out.ends_with(' ') && !in_pre {
                            out.pop();
                        }
                        out.push('\n');
                        if !in_pre && blockquote_depth > 0 {
                            out.push_str(&"> ".repeat(blockquote_depth));
                        }
                    }
                    (false, "ul") if !in_pre => {
                        if list_stack.is_empty() {
                            ensure_paragraph_break(&mut out, blockquote_depth);
                        } else if !out.ends_with('\n') {
                            while out.ends_with(' ') {
                                out.pop();
                            }
                            out.push('\n');
                        }
                        list_stack.push(ListKind::Unordered);
                    }
                    (false, "ol") if !in_pre => {
                        let attrs = parse_attrs(attr_str);
                        let start = get_attr(&attrs, "start")
                            .and_then(|s| s.trim().parse::<usize>().ok())
                            .unwrap_or(1);
                        if list_stack.is_empty() {
                            ensure_paragraph_break(&mut out, blockquote_depth);
                        } else if !out.ends_with('\n') {
                            while out.ends_with(' ') {
                                out.pop();
                            }
                            out.push('\n');
                        }
                        list_stack.push(ListKind::Ordered(start.saturating_sub(1)));
                    }
                    (true, "ul" | "ol") if !in_pre => {
                        list_stack.pop();
                        if list_stack.is_empty() {
                            ensure_paragraph_break(&mut out, blockquote_depth);
                        } else if !out.ends_with('\n') {
                            while out.ends_with(' ') {
                                out.pop();
                            }
                            out.push('\n');
                        }
                    }
                    (false, "li") if !in_pre => {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        let depth = list_stack.len().saturating_sub(1);
                        let indent = "  ".repeat(depth);
                        match list_stack.last_mut() {
                            Some(ListKind::Ordered(n)) => {
                                *n += 1;
                                out.push_str(&format!("{indent}{}. ", *n));
                            }
                            _ => {
                                out.push_str(&format!("{indent}- "));
                            }
                        }
                    }
                    (false, "blockquote") if !in_pre => {
                        ensure_paragraph_break(&mut out, blockquote_depth);
                        blockquote_depth += 1;
                        if !out.ends_with("> ") {
                            out.push_str("> ");
                        }
                    }
                    (true, "blockquote") if !in_pre => {
                        blockquote_depth = blockquote_depth.saturating_sub(1);
                        ensure_paragraph_break(&mut out, blockquote_depth);
                    }
                    (false, "pre") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        in_pre = true;
                        let attrs = parse_attrs(attr_str);
                        let lang = extract_code_lang(&attrs).unwrap_or_default();
                        out.push_str("```");
                        out.push_str(&lang);
                        out.push('\n');
                    }
                    (true, "pre") if in_pre => {
                        in_pre = false;
                        if out.ends_with('\n') {
                            out.push_str("```\n\n");
                        } else {
                            out.push_str("\n```\n\n");
                        }
                    }
                    (false, "code") if !in_pre && !in_inline_code => {
                        in_inline_code = true;
                        out.push('`');
                    }
                    (true, "code") if !in_pre && in_inline_code => {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        in_inline_code = false;
                        out.push('`');
                    }
                    (false, "hr") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        out.push_str("---\n\n");
                    }
                    _ => {}
                }

                i = after_tag;
                continue;
            }
        }

        let search_from = if bytes[i] == b'<' { i + 1 } else { i };
        let next_lt = scope[search_from..]
            .find('<')
            .map(|p| search_from + p)
            .unwrap_or(bytes.len());

        if skip_state.is_none() {
            let chunk = &scope[i..next_lt];
            let decoded = decode_entities(chunk);
            if in_pre {
                let to_push = if out.ends_with("```\n") {
                    decoded.strip_prefix('\n').unwrap_or(&decoded)
                } else {
                    &decoded
                };
                out.push_str(to_push);
            } else if in_inline_code {
                let collapsed = normalize_ws(&decoded);
                if !collapsed.is_empty() {
                    if !out.ends_with('`') && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    out.push_str(&collapsed);
                }
            } else {
                let had_leading_ws = decoded.chars().next().is_some_and(char::is_whitespace);
                let had_trailing_ws = decoded.chars().last().is_some_and(char::is_whitespace);
                let collapsed = normalize_ws(&decoded);
                append_inline_piece(&mut out, &collapsed, had_leading_ws, had_trailing_ws);
            }
        }

        i = next_lt;
    }

    let markdown = finalize_markdown(&out);
    ExtractedArticle {
        title: meta.title,
        canonical_url,
        author: meta.author,
        published: meta.published,
        markdown,
        media,
    }
}

fn extract_code_lang(attrs: &[(String, String)]) -> Option<String> {
    let cls = get_attr(attrs, "class")?;
    for tok in cls.split_whitespace() {
        if let Some(lang) = tok
            .strip_prefix("language-")
            .or_else(|| tok.strip_prefix("lang-"))
        {
            let clean: String = lang
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '+')
                .collect();
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn finalize_markdown(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    let mut in_fence = false;

    for line in raw.lines() {
        let fence_check = line.trim_start();
        if fence_check.starts_with("```") {
            in_fence = !in_fence;
            blank_run = 0;
            cleaned.push_str(line.trim_end());
            cleaned.push('\n');
            continue;
        }
        if in_fence {
            cleaned.push_str(line);
            cleaned.push('\n');
            continue;
        }

        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() || trimmed_end.trim() == ">" {
            if trimmed_end.trim() == ">" {
                blank_run = 0;
                cleaned.push_str(">\n");
            } else {
                blank_run += 1;
                if blank_run <= 1 && !cleaned.is_empty() {
                    cleaned.push('\n');
                }
            }
        } else {
            blank_run = 0;
            cleaned.push_str(trimmed_end);
            cleaned.push('\n');
        }
    }

    cleaned.trim().to_string()
}

#[cfg(test)]
pub fn html_to_markdown(html: &str) -> String {
    extract_readable_html(html, None).markdown
}

pub fn fetch_url_as_markdown(url: &str) -> Result<(String, String)> {
    if url.contains("arxiv.org/abs/")
        || url.contains("arxiv.org/pdf/")
        || url.contains("arxiv.org/html/")
    {
        if let Some(id) = extract_arxiv_id(url) {
            if let Ok(res) = fetch_single_arxiv_markdown(&id) {
                return Ok(res);
            }
        }
    }

    let resp = fetch(url, FetchLimits::default())?;
    let html = match String::from_utf8(resp.bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    let extracted = extract_readable_html(&html, Some(&resp.final_url));
    let canon = extracted
        .canonical_url
        .unwrap_or_else(|| canonicalize_url(&resp.final_url, None));
    let title = extracted.title.unwrap_or_else(|| canon.clone());
    let full = format!("# {title}\n\n{}\n\nSource: {canon}", extracted.markdown);
    Ok((title, full))
}

fn fetch_single_arxiv_markdown(id: &str) -> Result<(String, String)> {
    let xml = fetch_text(
        &format!("https://export.arxiv.org/api/query?id_list={id}"),
        FetchLimits::default(),
    )?;
    let mut cands = parse_arxiv_atom_xml(&xml, 1)?;
    let cand = cands
        .pop()
        .ok_or_else(|| anyhow::anyhow!("arXiv entry `{id}` not found"))?;
    let title = cand.title.unwrap_or_else(|| format!("arXiv:{id}"));
    let author = cand.author.unwrap_or_else(|| "arXiv".to_string());
    let date = cand
        .published
        .as_deref()
        .and_then(|d| d.get(..10))
        .unwrap_or("");
    let (body, _media, _partial) = expand_arxiv_html(id, &cand.text);
    let meta_line = if date.is_empty() {
        format!("*ARXIV · {author}*")
    } else {
        format!("*ARXIV · {author} · {date}*")
    };
    let full = format!("# {title}\n{meta_line}\n\n{body}\n\nSource: https://arxiv.org/abs/{id}");
    Ok((title, full))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE_FIXTURE: &str =
        include_str!("../../tests/fixtures/reader/article_with_boilerplate.html");

    #[test]
    fn canonicalizes_urls_strips_tracking_and_prefers_canonical_hint() {
        assert_eq!(
            canonicalize_url(
                "HTTPS://Brooker.co.za:443/blog/2026/lsm/?utm_source=x&b=2&ref=rss&a=1#compaction",
                None
            ),
            "https://brooker.co.za/blog/2026/lsm?a=1&b=2"
        );
        assert_eq!(
            canonicalize_url(
                "http://Example.com:80/?fbclid=123&gclid=456&mc_cid=789#top",
                None
            ),
            "http://example.com/"
        );
        assert_eq!(
            canonicalize_url(
                "https://x.com/MarcJBrooker/status/19001/?s=20&t=xyz123",
                None
            ),
            "https://x.com/MarcJBrooker/status/19001"
        );
        // Root-relative and absolute `<link rel="canonical">` hints override raw URL.
        assert_eq!(
            canonicalize_url(
                "https://notes.eatonphil.com/2026-lsm-draft.html?utm_medium=social",
                Some("/2026-lsm.html")
            ),
            "https://notes.eatonphil.com/2026-lsm.html"
        );
        assert_eq!(
            canonicalize_url(
                "https://mirror.example.org/repost/lsm",
                Some("https://brooker.co.za/blog/2026/lsm.html/")
            ),
            "https://brooker.co.za/blog/2026/lsm.html"
        );
    }

    #[test]
    fn resolves_shortener_urls_offline_via_injected_resolver() {
        assert!(is_shortener_url("https://t.co/AbCdEf123"));
        assert!(is_shortener_url("https://bit.ly/3xyz"));
        assert!(is_shortener_url("https://tinyurl.com/abc"));
        assert!(!is_shortener_url("https://brooker.co.za/blog/lsm.html"));

        let resolved = resolve_short_url_with("https://t.co/AbCdEf123", |u| {
            assert_eq!(u, "https://t.co/AbCdEf123");
            Some("https://brooker.co.za/blog/2026/lsm.html?utm_source=twitter".into())
        });
        assert_eq!(
            canonicalize_url(&resolved, None),
            "https://brooker.co.za/blog/2026/lsm.html"
        );

        // Non-shortener URL never invokes resolver or network.
        let untouched = resolve_short_url_with("https://brooker.co.za/blog/lsm.html", |_| {
            panic!("resolver should not be called for non-shortener URLs");
        });
        assert_eq!(untouched, "https://brooker.co.za/blog/lsm.html");
        assert_eq!(
            resolve_short_url("https://brooker.co.za/blog/lsm.html"),
            "https://brooker.co.za/blog/lsm.html"
        );
        assert!(fetch_url_as_markdown("file:///etc/passwd").is_err());
    }

    #[test]
    fn dedupe_merges_bookmark_and_rss_and_skips_seen_candidates() {
        let mut state = ReaderStateFile::default();
        state.mark_seen(
            "url:https://brooker.co.za/blog/already-read.html".into(),
            1_750_000_000,
        );

        let seen_rss = Candidate {
            key: "url:https://brooker.co.za/blog/already-read.html?utm_source=rss".into(),
            source: "MARC BROOKER".into(),
            url: Some("https://brooker.co.za/blog/already-read.html?utm_source=rss".into()),
            title: Some("Already Read".into()),
            author: Some("Marc Brooker".into()),
            published: None,
            text: "Old post".into(),
            links: vec![],
            media: vec![],
            skip_triage: false,
        };

        let bookmark = Candidate {
            key: "x:99887766".into(),
            source: "X BOOKMARK".into(),
            url: Some("https://x.com/MarcJBrooker/status/99887766?s=20".into()),
            title: None,
            author: Some("@MarcJBrooker".into()),
            published: Some("2026-11-30".into()),
            text: "Deep dive on tiered compaction latency.".into(),
            links: vec!["https://t.co/lsm2026".into()],
            media: vec![],
            skip_triage: true,
        };

        let rss_same = Candidate {
            key: "url:https://brooker.co.za/blog/2026/lsm.html?ref=rss#top".into(),
            source: "MARC BROOKER".into(),
            url: Some("https://brooker.co.za/blog/2026/lsm.html?ref=rss#top".into()),
            title: Some("Tiered Compaction Under Tail LatencySLO".into()),
            author: Some("Marc Brooker".into()),
            published: Some("2026-11-30".into()),
            text: "Full RSS summary body with concrete numbers.".into(),
            links: vec!["https://brooker.co.za/blog/2026/lsm.html".into()],
            media: vec![MediaRef {
                url: "https://brooker.co.za/img/lsm.png".into(),
                alt: Some("Compaction diagram".into()),
                width: Some(800),
                height: Some(450),
            }],
            skip_triage: false,
        };

        let deduped = dedupe_candidates_with(vec![seen_rss, bookmark, rss_same], &state, |short| {
            if short == "https://t.co/lsm2026" {
                Some("https://brooker.co.za/blog/2026/lsm.html?utm_source=x".into())
            } else {
                None
            }
        });

        assert_eq!(deduped.len(), 1);
        let merged = &deduped[0];
        assert!(merged.skip_triage);
        assert_eq!(merged.source, "X BOOKMARK");
        assert_eq!(
            merged.url.as_deref(),
            Some("https://brooker.co.za/blog/2026/lsm.html")
        );
        assert_eq!(
            merged.title.as_deref(),
            Some("Tiered Compaction Under Tail LatencySLO")
        );
        assert!(merged
            .text
            .contains("> Bookmarked: @MarcJBrooker — Deep dive on tiered compaction latency."));
        assert!(merged
            .text
            .contains("Full RSS summary body with concrete numbers."));
        assert_eq!(merged.media.len(), 1);

        // Direct `dedupe_candidates` on non-shortener URLs runs completely offline.
        let direct = dedupe_candidates(vec![merged.clone(), merged.clone()], &state);
        assert_eq!(direct.len(), 1);
    }

    #[test]
    fn extracts_fixture_removing_all_boilerplate_while_preserving_author_words_math_and_figures() {
        let article = extract_readable_html(
            ARTICLE_FIXTURE,
            Some("https://brooker.co.za/blog/2026/lsm-draft?utm_source=rss"),
        );

        assert_eq!(
            article.title.as_deref(),
            Some("Tail-Aware Compaction in LSM Storage Engines")
        );
        assert_eq!(
            article.canonical_url.as_deref(),
            Some("https://brooker.co.za/blog/2026/lsm-compaction")
        );
        assert_eq!(article.author.as_deref(), Some("Marc Brooker"));
        assert_eq!(article.published.as_deref(), Some("2026-11-28T09:00:00Z"));

        // Content figure survives at fig:0 with <figcaption> text (not duplicated), 1x1 ad pixel dropped!
        assert_eq!(article.media.len(), 1);
        assert_eq!(
            article.media[0],
            MediaRef {
                url: "https://brooker.co.za/img/lsm_compaction.png".into(),
                alt: Some("LSM tree levels".into()),
                width: Some(800),
                height: Some(450),
            }
        );
        assert!(article.markdown.contains("![LSM tree levels](fig:0)"));
        assert_eq!(
            article.markdown.matches("LSM tree levels").count(),
            1,
            "figcaption must be used as figure caption without duplicating text"
        );

        // KaTeX TeX extracted once without duplicate `.katex-html` span!
        assert!(article.markdown.contains("$O(N \\log N)$"));
        assert!(!article.markdown.contains("O(N log N)"));

        // Bare `<` (`p99 < 5ms`) and legitimate classes (`thread-content`, `code-header`, `shared-memory`) preserved!
        assert!(article.markdown.contains("p99 < 5ms"));
        assert!(article
            .markdown
            .contains("Each compaction worker pins a shared-memory arena"));
        assert!(article
            .markdown
            .contains("Foreground thread-content readers never block on L0 flushes."));
        assert!(article
            .markdown
            .contains("fn schedule_compaction(pending_bytes: u64) -> bool"));

        // Nested lists and GFM table preserved!
        assert!(article.markdown.contains(
            "- Tiered L0 ingestion\n  - Sub-compaction shard A\n  - Sub-compaction shard B"
        ));
        assert!(article.markdown.contains("| Level | Size | p99 |"));
        assert!(article.markdown.contains("| --- | --- | --- |"));

        // Every boilerplate block is completely absent!
        for banned in [
            "Accept all cookies",
            "Subscribe to our weekly newsletter",
            "Share on X",
            "Related Posts",
            "Leave a comment",
            "Home | Archive | About",
            "pixel.gif",
        ] {
            assert!(
                !article.markdown.contains(banned),
                "boilerplate `{banned}` leaked into markdown:\n{}",
                article.markdown
            );
        }
    }

    #[test]
    fn malformed_less_than_and_math_script_tags_never_hang_or_swallow_words() {
        assert_eq!(
            html_to_markdown("<p>Latency p99 < 5ms and throughput > 50k ops/s</p>"),
            "Latency p99 < 5ms and throughput > 50k ops/s"
        );
        assert_eq!(
            html_to_markdown("<div>Unclosed <span attr=1"),
            "Unclosed <span attr=1"
        );
        let math_html = "<article><p>Inline <script type=\"math/tex\">\\alpha + \\beta</script> and display:</p>\
            <script type=\"math/tex; mode=display\">\\sum_{i=1}^{n} x_i</script></article>";
        let md = html_to_markdown(math_html);
        assert!(md.contains("Inline $\\alpha + \\beta$ and display:"));
        assert!(md.contains("$$\\sum_{i=1}^{n} x_i$$"));
    }
}

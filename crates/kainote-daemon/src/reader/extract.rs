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
    pub source: String, // badge: "X BOOKMARK", "DOE", "ARXIV", "SEARCH", etc.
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
    let parse_opt_port = |p: &str| -> Option<Option<u16>> {
        if p.is_empty() {
            Some(None)
        } else {
            p.parse::<u16>().ok().map(Some)
        }
    };
    let (host_raw, port) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let after = &authority[close + 1..];
        let p = if let Some(p_str) = after.strip_prefix(':') {
            parse_opt_port(p_str)?
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        (&authority[..=close], p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        (h, parse_opt_port(p_str)?)
    } else {
        (authority, None)
    };
    let host = host_raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let (raw_path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (path_and_query, None),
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
    let head = trimmed.get(..12).unwrap_or(trimmed).to_ascii_lowercase();
    if ["data:", "javascript:", "mailto:", "tel:", "blob:", "file:"]
        .iter()
        .any(|p| head.starts_with(p))
    {
        return None;
    }
    if head.starts_with("http://") || head.starts_with("https://") {
        return parse_http_url(trimmed).map(|p| format_http_url(&p, false));
    }
    let base = parse_http_url(base_url?)?;
    if let Some(after) = trimmed.strip_prefix("//") {
        return parse_http_url(&format!("{}://{after}", base.scheme))
            .map(|p| format_http_url(&p, false));
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    if without_frag.is_empty() {
        return Some(format_http_url(&base, false));
    }
    let (rel_path, query) = match without_frag.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (without_frag, None),
    };
    let path = if rel_path.starts_with('/') {
        normalize_url_path(rel_path)
    } else if rel_path.is_empty() {
        base.path.clone()
    } else {
        let dir = base.path.rfind('/').map_or("/", |idx| &base.path[..=idx]);
        normalize_url_path(&format!("{dir}{rel_path}"))
    };
    let resolved = ParsedHttpUrl {
        scheme: base.scheme,
        host: base.host,
        port: base.port,
        path,
        query: if query.is_some() {
            query
        } else if rel_path.is_empty() {
            base.query
        } else {
            None
        },
    };
    Some(format_http_url(&resolved, false))
}

fn is_x_host(host: &str) -> bool {
    let bare = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("mobile."))
        .unwrap_or(host);
    bare == "x.com" || bare == "twitter.com"
}

fn is_tracking_param(k: &str, host: &str) -> bool {
    k.starts_with("utm_")
        || matches!(
            k,
            "ref"
                | "ref_src"
                | "ref_url"
                | "fbclid"
                | "gclid"
                | "mc_cid"
                | "mc_eid"
                | "igshid"
                | "spm"
        )
        || (is_x_host(host) && matches!(k, "s" | "t"))
}

fn format_http_url(parsed: &ParsedHttpUrl, canonicalize: bool) -> String {
    let omit_port = matches!(
        (parsed.scheme.as_str(), parsed.port),
        ("http", Some(80)) | ("https", Some(443)) | (_, None)
    );
    let port_part = match (omit_port, parsed.port) {
        (false, Some(p)) => format!(":{p}"),
        _ => String::new(),
    };
    let path = if canonicalize && parsed.path.len() > 1 {
        let t = parsed.path.trim_end_matches('/');
        if t.is_empty() {
            "/"
        } else {
            t
        }
    } else {
        parsed.path.as_str()
    };
    let query_part = match parsed.query.as_deref().filter(|q| !q.is_empty()) {
        Some(q) if canonicalize => {
            let mut kept: Vec<(&str, Option<&str>)> = q
                .split('&')
                .filter(|p| !p.is_empty())
                .map(|p| match p.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (p, None),
                })
                .filter(|(k, _)| !is_tracking_param(&k.to_ascii_lowercase(), &parsed.host))
                .collect();
            kept.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
            if kept.is_empty() {
                String::new()
            } else {
                let enc: Vec<String> = kept
                    .into_iter()
                    .map(|(k, v)| v.map_or_else(|| k.to_string(), |val| format!("{k}={val}")))
                    .collect();
                format!("?{}", enc.join("&"))
            }
        }
        Some(q) => format!("?{q}"),
        None => String::new(),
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
    parse_http_url(&effective).map_or(effective, |p| format_http_url(&p, true))
}

pub fn is_shortener_url(url: &str) -> bool {
    parse_http_url(url).is_some_and(|p| {
        matches!(
            p.host.strip_prefix("www.").unwrap_or(&p.host),
            "t.co" | "bit.ly" | "tinyurl.com"
        )
    })
}

pub fn resolve_short_url_with<F: FnOnce(&str) -> Option<String>>(url: &str, resolver: F) -> String {
    let t = url.trim();
    if !is_shortener_url(t) {
        return t.to_string();
    }
    resolver(t)
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| t.to_string())
}

#[cfg(test)]
pub fn resolve_short_url(url: &str) -> String {
    resolve_short_url_with(url, |u| {
        let limits = FetchLimits {
            max_bytes: 64 * 1024,
            ..FetchLimits::default()
        };
        fetch(u, limits).ok().map(|r| r.final_url)
    })
}

fn strip_arxiv_version(id: &str) -> &str {
    if let Some(v) = id.rfind('v') {
        let suf = &id[v + 1..];
        if v > 0
            && !suf.is_empty()
            && suf.bytes().all(|b| b.is_ascii_digit())
            && id.as_bytes()[v - 1].is_ascii_digit()
        {
            return &id[..v];
        }
    }
    id
}

fn is_x_url(url: &str) -> bool {
    parse_http_url(url).is_some_and(|p| is_x_host(&p.host))
}

fn candidate_identity_keys(cand: &Candidate) -> Vec<String> {
    let mut keys = Vec::new();
    let mut push = |k: String| {
        if !k.is_empty() && !keys.contains(&k) {
            keys.push(k);
        }
    };
    push(cand.key.clone());
    if let Some(id) = cand.key.strip_prefix("arxiv:") {
        push(format!("arxiv:{}", strip_arxiv_version(id)));
    }
    let mut add_url = |u: &str| {
        if !is_x_url(u) {
            push(format!("url:{u}"));
            if u.contains("arxiv.org") {
                if let Some(id) = extract_arxiv_id(u) {
                    push(format!("arxiv:{id}"));
                    push(format!("arxiv:{}", strip_arxiv_version(&id)));
                }
            }
        }
    };
    if let Some(ref u) = cand.url {
        add_url(u);
    }
    if let Some(primary) = cand
        .links
        .iter()
        .find(|l| !is_x_url(l))
        .or(cand.url.as_ref().filter(|u| !is_x_url(u)))
    {
        add_url(primary);
    }
    keys
}

fn format_bookmark_prefix(author: Option<&str>, tweet_text: &str) -> String {
    let clean = tweet_text.trim();
    if let Some(a) = author.map(str::trim).filter(|s| !s.is_empty()) {
        let h = if a.starts_with('@') || a.contains(' ') {
            a.to_string()
        } else {
            format!("@{a}")
        };
        format!("> Bookmarked: {h} — {clean}")
    } else {
        format!("> Bookmarked: {clean}")
    }
}

fn merge_candidates(existing: &mut Candidate, incoming: Candidate) {
    let ex_x = existing.key.starts_with("x:") || existing.source == "X BOOKMARK";
    let in_x = incoming.key.starts_with("x:") || incoming.source == "X BOOKMARK";
    if (incoming.skip_triage && !existing.skip_triage)
        || (existing.source == "SEARCH" && incoming.source != "SEARCH")
    {
        existing.source = incoming.source.clone();
    }
    existing.skip_triage |= incoming.skip_triage;
    if existing.key.starts_with("x:") && !incoming.key.starts_with("x:") {
        existing.key = incoming.key.clone();
    }
    if let Some(ref iu) = incoming.url {
        if existing
            .url
            .as_deref()
            .is_none_or(|eu| is_x_url(eu) && !is_x_url(iu))
        {
            existing.url = Some(iu.clone());
        }
    }
    let prefer_inc = ex_x && !in_x;
    if incoming.title.is_some() && (existing.title.is_none() || prefer_inc) {
        existing.title = incoming.title;
    }
    let prev_author = existing.author.clone();
    if incoming.author.is_some() && (existing.author.is_none() || prefer_inc) {
        existing.author = incoming.author.clone();
    }
    if incoming.published.is_some() && (existing.published.is_none() || prefer_inc) {
        existing.published = incoming.published;
    }
    if ex_x && !in_x && !incoming.text.trim().is_empty() {
        if existing.text.trim().is_empty() {
            existing.text = incoming.text;
        } else if !existing.text.starts_with("> Bookmarked:") {
            let note = format_bookmark_prefix(prev_author.as_deref(), &existing.text);
            existing.text = format!("{note}\n\n{}", incoming.text.trim());
        }
    } else if !ex_x && in_x && incoming.skip_triage && !incoming.text.trim().is_empty() {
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
    let mut expand_canon =
        |raw: &str| canonicalize_url(&resolve_short_url_with(raw, &mut short_resolver), None);

    for mut cand in candidates {
        cand.url = cand.url.take().map(|u| expand_canon(&u));
        let mut clean_links = Vec::with_capacity(cand.links.len());
        for raw_link in cand.links {
            let canon = expand_canon(&raw_link);
            if !canon.is_empty() && !clean_links.contains(&canon) {
                clean_links.push(canon);
            }
        }
        cand.links = clean_links;

        if cand.key.starts_with("url:") {
            let u = cand
                .url
                .clone()
                .unwrap_or_else(|| expand_canon(&cand.key[4..]));
            cand.key = format!("url:{u}");
        } else if cand.key.is_empty() {
            if let Some(ref u) = cand.url {
                cand.key = format!("url:{u}");
            }
        }

        let aliases = candidate_identity_keys(&cand);
        if aliases.iter().any(|k| state.is_seen(k)) {
            continue;
        }
        if let Some(idx) = aliases.iter().find_map(|k| key_to_idx.get(k).copied()) {
            merge_candidates(&mut out[idx], cand);
            for k in candidate_identity_keys(&out[idx]) {
                key_to_idx.insert(k, idx);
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
    dedupe_candidates_with(candidates, state, |u| {
        let limits = FetchLimits {
            max_bytes: 64 * 1024,
            ..FetchLimits::default()
        };
        fetch(u, limits).ok().map(|r| r.final_url)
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
        let after = &rest[amp + 1..];
        // Entities are short, so only look a few bytes ahead for the `;`, stopping on a
        // character boundary: the text after a bare `&` can be any UTF-8 (curly quotes...).
        let mut window = after.len().min(14);
        while !after.is_char_boundary(window) {
            window -= 1;
        }
        if let Some(semi) = after[..window].find(';') {
            if let Some(dec) = decode_single_entity(&after[..semi]) {
                out.push_str(&dec);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    let s = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" | "rdquo" | "ldquo" => "\"",
        "apos" | "rsquo" | "lsquo" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "...",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "times" => "×",
        "minus" => "−",
        "plusmn" => "±",
        "rarr" => "→",
        "larr" => "←",
        "harr" => "↔",
        "rArr" => "⇒",
        "infin" => "∞",
        "approx" => "≈",
        "sim" => "∼",
        "bull" => "•",
        "middot" => "·",
        "copy" => "©",
        _ => return None,
    };
    Some(s.to_string())
}

fn parse_html_tag(s: &str) -> Option<(usize, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' {
        return None;
    }
    if let Some(after) = s.strip_prefix("<!--") {
        let end = 4 + after.find("-->")? + 2;
        return Some((end, &s[1..end]));
    }
    if let Some(after) = s.strip_prefix("<![CDATA[") {
        let end = 9 + after.find("]]>")? + 2;
        return Some((end, &s[1..end]));
    }
    let b1 = bytes[1];
    let valid = b1.is_ascii_alphabetic()
        || (b1 == b'/' && bytes.get(2).is_some_and(u8::is_ascii_alphabetic))
        || ((b1 == b'!' || b1 == b'?')
            && bytes
                .get(2)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'['));
    if !valid {
        return None;
    }
    let mut in_quote: Option<u8> = None;
    for (off, &b) in bytes[1..bytes.len().min(8192)].iter().enumerate() {
        let idx = off + 1;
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

fn split_tag_name_and_rest(raw_tag: &str) -> (bool, String, &str, bool) {
    let trimmed = raw_tag.trim();
    let is_close = trimmed.starts_with('/');
    let after = trimmed.trim_start_matches('/');
    let name_end = after
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(after.len());
    let name = after[..name_end].to_ascii_lowercase();
    let rest = &after[name_end..];
    let is_void = matches!(
        name.as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    );
    (
        is_close,
        name,
        rest.trim_end_matches('/').trim(),
        is_void || rest.trim_end().ends_with('/'),
    )
}

struct HtmlTag<'a> {
    lt_idx: usize,
    after_tag: usize,
    is_close: bool,
    name: String,
    attr_str: &'a str,
    self_close: bool,
}

fn next_html_tag(s: &str, mut pos: usize) -> Option<HtmlTag<'_>> {
    while pos < s.len() {
        let lt_idx = pos + s[pos..].find('<')?;
        let Some((rel_end, raw_tag)) = parse_html_tag(&s[lt_idx..]) else {
            pos = lt_idx + 1;
            continue;
        };
        let after_tag = lt_idx + rel_end + 1;
        if raw_tag.starts_with("!--") || raw_tag.starts_with('!') || raw_tag.starts_with('?') {
            pos = after_tag;
            continue;
        }
        let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
        return Some(HtmlTag {
            lt_idx,
            after_tag,
            is_close,
            name,
            attr_str,
            self_close,
        });
    }
    None
}

fn parse_attrs(attr_str: &str) -> Vec<(String, String)> {
    let (mut attrs, bytes, mut i) = (Vec::new(), attr_str.as_bytes(), 0usize);
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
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
        let val = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let v = decode_entities(&attr_str[start..i]);
                i += usize::from(i < bytes.len() && bytes[i] == q);
                v
            } else {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                decode_entities(attr_str[start..i].trim_end_matches('/'))
            }
        } else {
            String::new()
        };
        if !key.is_empty() {
            attrs.push((key, val));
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

fn find_closing_raw_tag(s: &str, tag_lower: &str) -> Option<(usize, usize)> {
    let pat = format!("</{tag_lower}");
    let lower = s.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&pat) {
        let start = from + rel;
        let after = start + pat.len();
        if let Some(rem) = lower.get(after..) {
            let trimmed = rem.trim_start();
            if trimmed.starts_with('>') {
                return Some((start, after + (rem.len() - trimmed.len()) + 1));
            }
        }
        from = after;
    }
    None
}

fn find_balanced_element_end(s: &str, tag_lower: &str, mut pos: usize) -> (usize, usize) {
    let mut depth = 1usize;
    while let Some(tag) = next_html_tag(s, pos) {
        if tag.name == tag_lower {
            if tag.is_close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return (tag.lt_idx, tag.after_tag);
                }
            } else if !tag.self_close {
                depth += 1;
            }
        }
        pos = tag.after_tag;
    }
    (s.len(), s.len())
}

fn is_boilerplate_token(tok: &str) -> bool {
    let t = tok.trim().to_ascii_lowercase();
    if t.is_empty()
        || ["has-", "no-", "with-", "without-"]
            .iter()
            .any(|p| t.starts_with(p))
        || t.ends_with("-open")
        || t.ends_with("-closed")
    {
        return false;
    }
    if matches!(
        t.as_str(),
        "social-share"
            | "social_share"
            | "post-share"
            | "share_buttons"
            | "share-buttons"
            | "related-posts"
            | "related_posts"
            | "related-articles"
            | "related_articles"
            | "comment-section"
            | "comment_section"
            | "comment-list"
            | "comment-area"
            | "ad"
            | "ads"
            | "ad-slot"
            | "ad_slot"
            | "ad-container"
            | "ad_container"
            | "ad-banner"
            | "ad-unit"
            | "site-header"
            | "site_header"
            | "site-nav"
            | "site_nav"
            | "top-nav"
            | "main-nav"
            | "sign-up"
    ) || t.starts_with("share-")
        || t.starts_with("share_")
    {
        return true;
    }
    t.split(['-', '_']).any(|seg| {
        matches!(
            seg,
            "cookie"
                | "cookies"
                | "consent"
                | "gdpr"
                | "banner"
                | "newsletter"
                | "subscribe"
                | "signup"
                | "share"
                | "recommended"
                | "comments"
                | "disqus"
                | "advert"
                | "advertisement"
                | "sponsored"
                | "promo"
                | "sidebar"
                | "breadcrumb"
                | "breadcrumbs"
                | "navbar"
                | "menu"
                | "popup"
                | "modal"
                | "paywall"
        )
    })
}

fn is_boilerplate_element(tag_name: &str, attrs: &[(String, String)]) -> bool {
    if matches!(tag_name, "html" | "body" | "main" | "article") {
        return false;
    }
    if get_attr(attrs, "role").is_some_and(|role| {
        role.split_whitespace().any(|r| {
            matches!(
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
            )
        })
    }) {
        return true;
    }
    ["id", "class", "aria-label"]
        .iter()
        .filter_map(|a| get_attr(attrs, a))
        .flat_map(str::split_whitespace)
        .any(is_boilerplate_token)
}

fn has_class(attrs: &[(String, String)], target: &str) -> bool {
    get_attr(attrs, "class").is_some_and(|cls| {
        cls.split_whitespace()
            .any(|c| c.eq_ignore_ascii_case(target))
    })
}

#[derive(Default)]
struct HtmlMeta {
    title: Option<String>,
    canonical_hint: Option<String>,
    author: Option<String>,
    published: Option<String>,
}

fn extract_html_metadata(html: &str) -> HtmlMeta {
    let (mut meta, mut og_title, mut pos) = (HtmlMeta::default(), None, 0usize);
    while let Some(tag) = next_html_tag(html, pos) {
        pos = tag.after_tag;
        if tag.is_close {
            continue;
        }
        match tag.name.as_str() {
            "title" if meta.title.is_none() => {
                if let Some((cs, ce)) = find_closing_raw_tag(&html[tag.after_tag..], "title") {
                    let clean =
                        normalize_ws(&decode_entities(&html[tag.after_tag..tag.after_tag + cs]));
                    if !clean.is_empty() {
                        meta.title = Some(clean);
                    }
                    pos = tag.after_tag + ce;
                }
            }
            "link" if meta.canonical_hint.is_none() => {
                let attrs = parse_attrs(tag.attr_str);
                let is_canon = get_attr(&attrs, "rel").is_some_and(|r| {
                    r.split_whitespace()
                        .any(|t| t.eq_ignore_ascii_case("canonical"))
                });
                if is_canon {
                    meta.canonical_hint = get_attr(&attrs, "href")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "meta" => {
                let attrs = parse_attrs(tag.attr_str);
                let key = get_attr(&attrs, "name")
                    .or_else(|| get_attr(&attrs, "property"))
                    .map(|s| s.trim().to_ascii_lowercase());
                let val = get_attr(&attrs, "content")
                    .map(normalize_ws)
                    .filter(|c| !c.is_empty());
                if let (Some(k), Some(v)) = (key, val) {
                    match k.as_str() {
                        "author" | "dc.creator" | "dcterms.creator" | "byl"
                            if meta.author.is_none() =>
                        {
                            meta.author = Some(v)
                        }
                        "article:author" if meta.author.is_none() && !v.starts_with("http") => {
                            meta.author = Some(v)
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
                            meta.published = Some(v)
                        }
                        "og:title" | "twitter:title" if og_title.is_none() => og_title = Some(v),
                        _ => {}
                    }
                }
            }
            "time" if meta.published.is_none() => {
                let attrs = parse_attrs(tag.attr_str);
                meta.published = get_attr(&attrs, "datetime")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            _ => {}
        }
    }
    if meta.title.is_none() {
        meta.title = og_title;
    }
    meta
}

fn find_largest_element_inner<'a>(html: &'a str, tag_lower: &str) -> Option<&'a str> {
    let (mut best, mut pos): (Option<&'a str>, usize) = (None, 0);
    while let Some(tag) = next_html_tag(html, pos) {
        pos = tag.after_tag;
        if !tag.is_close && !tag.self_close && tag.name == tag_lower {
            let (end, after_close) = find_balanced_element_end(html, tag_lower, tag.after_tag);
            if !is_boilerplate_element(&tag.name, &parse_attrs(tag.attr_str)) {
                let slice = &html[tag.after_tag..end];
                if best.is_none_or(|prev| slice.len() > prev.len()) {
                    best = Some(slice);
                }
            }
            pos = after_close;
        }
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
    let is_block = |a: &[(String, String)]| {
        get_attr(a, "display")
            .is_some_and(|d| d.eq_ignore_ascii_case("block") || d.eq_ignore_ascii_case("true"))
    };
    let mut is_display = has_class(outer_attrs, "katex-display")
        || has_class(outer_attrs, "MathJax_Display")
        || is_block(outer_attrs);
    let mut alttext = get_attr(outer_attrs, "alttext")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut pos = 0usize;
    while let Some(tag) = next_html_tag(sub_html, pos) {
        pos = tag.after_tag;
        if tag.is_close {
            continue;
        }
        let attrs = parse_attrs(tag.attr_str);
        if tag.name == "math" {
            is_display |= is_block(&attrs);
            if alttext.is_none() {
                alttext = get_attr(&attrs, "alttext")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
        } else if tag.name == "annotation" && !tag.self_close {
            let is_tex =
                get_attr(&attrs, "encoding").is_none_or(|e| e.to_ascii_lowercase().contains("tex"));
            let (end, after_close) =
                find_balanced_element_end(sub_html, "annotation", tag.after_tag);
            if is_tex {
                let raw = decode_entities(&sub_html[tag.after_tag..end]);
                if !raw.trim().is_empty() {
                    return (Some(raw.trim().to_string()), is_display);
                }
            }
            pos = after_close;
        }
    }
    (alttext, is_display)
}

fn parse_px_dimension(val: Option<&str>) -> Option<u32> {
    let raw = val?.trim();
    (!raw.ends_with('%')).then(|| raw.trim_end_matches("px").trim().parse::<u32>().ok())?
}

fn resolve_and_filter_image(
    attrs: &[(String, String)],
    base_url: Option<&str>,
    override_caption: Option<&str>,
) -> Option<MediaRef> {
    if is_boilerplate_element("img", attrs) {
        return None;
    }
    if get_attr(attrs, "class").is_some_and(|c| {
        let cl = c.to_ascii_lowercase();
        ["avatar", "emoji", "wp-smiley", "tracking"]
            .iter()
            .any(|p| cl.contains(p))
    }) {
        return None;
    }
    let raw_src = get_attr(attrs, "src")
        .filter(|s| !s.trim().is_empty() && !s.trim().to_ascii_lowercase().starts_with("data:"))
        .or_else(|| get_attr(attrs, "data-src"))?
        .trim();
    if raw_src.is_empty() {
        return None;
    }
    let url = if let Some(u) = resolve_url(base_url, raw_src) {
        u
    } else if base_url.is_none()
        && !raw_src.contains(':')
        && (raw_src.starts_with('/') || !raw_src.starts_with('#'))
    {
        raw_src.to_string()
    } else {
        return None;
    };
    let lower = url.to_ascii_lowercase();
    if [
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
    .any(|p| lower.contains(p))
    {
        return None;
    }
    let width = parse_px_dimension(get_attr(attrs, "width"));
    let height = parse_px_dimension(get_attr(attrs, "height"));
    if width.is_some_and(|w| w < 200) || height.is_some_and(|h| h < 200) {
        return None;
    }
    let alt = override_caption
        .or_else(|| get_attr(attrs, "alt"))
        .map(normalize_ws)
        .filter(|s| !s.is_empty());
    Some(MediaRef {
        url,
        alt,
        width,
        height,
    })
}

fn plain_inline_text(frag: &str) -> String {
    let (mut out, bytes, mut i) = (String::new(), frag.as_bytes(), 0usize);
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((rel_end, raw_tag)) = parse_html_tag(&frag[i..]) {
                if !raw_tag.starts_with("!--") {
                    let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);
                    if !is_close {
                        let attrs = parse_attrs(attr_str);
                        if name == "math"
                            || has_class(&attrs, "katex")
                            || has_class(&attrs, "katex-display")
                        {
                            let (end, after_close) =
                                find_balanced_element_end(frag, &name, i + rel_end + 1);
                            if let (Some(tex), _) =
                                extract_tex_from_math_subtree(&frag[i + rel_end + 1..end], &attrs)
                            {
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
        let from = i + usize::from(bytes[i] == b'<');
        let next_lt = frag[from..].find('<').map_or(bytes.len(), |p| from + p);
        let dec = decode_entities(&frag[i..next_lt]);
        append_inline_piece(
            &mut out,
            &normalize_ws(&dec),
            dec.chars().next().is_some_and(char::is_whitespace),
            dec.chars().last().is_some_and(char::is_whitespace),
        );
        i = next_lt;
    }
    normalize_ws(&out)
}

fn inspect_figure_inner(fig_html: &str, base_url: Option<&str>) -> (Option<String>, bool) {
    let (mut caption, mut has_img, mut pos) = (None, false, 0usize);
    while let Some(tag) = next_html_tag(fig_html, pos) {
        pos = tag.after_tag;
        if tag.is_close {
            continue;
        }
        if tag.name == "figcaption" && !tag.self_close && caption.is_none() {
            let (end, after_close) =
                find_balanced_element_end(fig_html, "figcaption", tag.after_tag);
            let text = plain_inline_text(&fig_html[tag.after_tag..end]);
            if !text.is_empty() {
                caption = Some(text);
            }
            pos = after_close;
        } else if tag.name == "img"
            && resolve_and_filter_image(&parse_attrs(tag.attr_str), base_url, None).is_some()
        {
            has_img = true;
        }
    }
    (caption, has_img)
}

fn render_html_table(table_html: &str) -> String {
    let (mut rows, mut pos): (Vec<Vec<String>>, usize) = (Vec::new(), 0);
    while let Some(tag) = next_html_tag(table_html, pos) {
        pos = tag.after_tag;
        if !tag.is_close && !tag.self_close && tag.name == "tr" {
            let (tr_end, tr_after) = find_balanced_element_end(table_html, "tr", tag.after_tag);
            let tr_inner = &table_html[tag.after_tag..tr_end];
            let (mut cells, mut cpos) = (Vec::new(), 0usize);
            while let Some(ctag) = next_html_tag(tr_inner, cpos) {
                cpos = ctag.after_tag;
                if !ctag.is_close && matches!(ctag.name.as_str(), "th" | "td") {
                    if ctag.self_close {
                        cells.push(String::new());
                    } else {
                        let (ce, ca) =
                            find_balanced_element_end(tr_inner, &ctag.name, ctag.after_tag);
                        cells.push(plain_inline_text(&tr_inner[ctag.after_tag..ce]));
                        cpos = ca;
                    }
                }
            }
            if cells.iter().any(|c| !c.is_empty()) {
                rows.push(cells);
            }
            pos = tr_after;
        }
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let mut md = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        md.push('|');
        for c_idx in 0..cols {
            let cell = row
                .get(c_idx)
                .map_or("", String::as_str)
                .replace('|', "\\|");
            md.push_str(&format!(" {cell} |"));
        }
        md.push('\n');
        if r_idx == 0 {
            md.push_str(&format!("|{}\n", " --- |".repeat(cols)));
        }
    }
    md
}

fn append_inline_piece(out: &mut String, collapsed: &str, lead_ws: bool, trail_ws: bool) {
    let at_sep = out.is_empty() || out.ends_with([' ', '\n', '\t']);
    if lead_ws && !at_sep {
        out.push(' ');
    }
    if !collapsed.is_empty() {
        out.push_str(collapsed);
        if trail_ws && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
    }
}

fn trim_trailing_spaces(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
}

fn ensure_paragraph_break(out: &mut String, blockquote_depth: usize) {
    trim_trailing_spaces(out);
    if out.is_empty() {
        if blockquote_depth > 0 {
            out.push_str(&"> ".repeat(blockquote_depth));
        }
        return;
    }
    if blockquote_depth > 0 {
        let prefix = "> ".repeat(blockquote_depth);
        if !out.ends_with(&prefix) {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("{}\n{prefix}", ">".repeat(blockquote_depth)));
        }
    } else if !out.ends_with("\n\n") {
        out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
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
    let (mut i, mut out, mut media) = (0usize, String::new(), Vec::new());
    let mut skip_state: Option<(String, usize)> = None;
    let (mut in_pre, mut in_inline_code, mut blockquote_depth) = (false, false, 0usize);
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut figure_stack: Vec<FigureState> = Vec::new();

    let emit_math = |out: &mut String, tex: &str, display: bool| {
        if display {
            ensure_paragraph_break(out, 0);
            out.push_str(&format!("$${tex}$$\n\n"));
        } else {
            out.push_str(&format!("${tex}$"));
        }
    };

    while i < bytes.len() {
        while figure_stack.last().is_some_and(|f| i >= f.end_idx) {
            figure_stack.pop();
        }
        if bytes[i] == b'<' {
            if let Some((rel_end, raw_tag)) = parse_html_tag(&scope[i..]) {
                let after_tag = i + rel_end + 1;
                if let Some(cdata) = raw_tag
                    .strip_prefix("![CDATA[")
                    .and_then(|s| s.strip_suffix("]]"))
                {
                    if skip_state.is_none() {
                        if in_pre {
                            out.push_str(cdata);
                        } else {
                            append_inline_piece(
                                &mut out,
                                &normalize_ws(cdata),
                                cdata.chars().next().is_some_and(char::is_whitespace),
                                cdata.chars().last().is_some_and(char::is_whitespace),
                            );
                        }
                    }
                    i = after_tag;
                    continue;
                }
                if raw_tag.starts_with("!--")
                    || raw_tag.starts_with('!')
                    || raw_tag.starts_with('?')
                {
                    i = after_tag;
                    continue;
                }

                let (is_close, name, attr_str, self_close) = split_tag_name_and_rest(raw_tag);

                if !is_close && !self_close && (name == "script" || name == "style") {
                    if let Some((cs, ce)) = find_closing_raw_tag(&scope[after_tag..], &name) {
                        if skip_state.is_none() && name == "script" {
                            if let Some(t) = get_attr(&parse_attrs(attr_str), "type")
                                .map(str::to_ascii_lowercase)
                            {
                                if t.starts_with("math/tex") {
                                    let raw_tex =
                                        decode_entities(&scope[after_tag..after_tag + cs]);
                                    if !raw_tex.trim().is_empty() {
                                        emit_math(
                                            &mut out,
                                            raw_tex.trim(),
                                            t.contains("mode=display"),
                                        );
                                    }
                                }
                            }
                        }
                        i = after_tag + ce;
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
                    if has_class(&attrs, "MathJax_Preview") || has_class(&attrs, "katex-html") {
                        if !self_close {
                            skip_state = Some((name, 1));
                        }
                        i = after_tag;
                        continue;
                    }
                    if name == "math"
                        || name == "mjx-container"
                        || ["katex-display", "katex", "MathJax", "MathJax_Display"]
                            .iter()
                            .any(|c| has_class(&attrs, c))
                    {
                        let (end, after_close) = if self_close {
                            (after_tag, after_tag)
                        } else {
                            find_balanced_element_end(scope, &name, after_tag)
                        };
                        let sub = &scope[after_tag..end];
                        if let (Some(tex), disp) = extract_tex_from_math_subtree(sub, &attrs) {
                            emit_math(&mut out, &tex, disp);
                        } else {
                            let fb = plain_inline_text(sub);
                            if !fb.is_empty() {
                                append_inline_piece(&mut out, &fb, false, false);
                            }
                        }
                        i = after_close;
                        continue;
                    }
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
                    if name == "table" && !self_close {
                        let (end, after_close) =
                            find_balanced_element_end(scope, "table", after_tag);
                        let table_md = render_html_table(&scope[after_tag..end]);
                        if !table_md.is_empty() {
                            ensure_paragraph_break(&mut out, 0);
                            out.push_str(&table_md);
                            out.push('\n');
                        }
                        i = after_close;
                        continue;
                    }
                    if name == "figure" && !self_close {
                        let (fig_end, _) = find_balanced_element_end(scope, "figure", after_tag);
                        let (cap, has_img) =
                            inspect_figure_inner(&scope[after_tag..fig_end], effective_base);
                        figure_stack.push(FigureState {
                            end_idx: fig_end,
                            caption: if has_img { cap } else { None },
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
                        i = find_balanced_element_end(scope, "figcaption", after_tag).1;
                        continue;
                    }
                    if name == "img" {
                        let cap = figure_stack.last().and_then(|f| f.caption.as_deref());
                        if let Some(m) = resolve_and_filter_image(&attrs, effective_base, cap) {
                            let idx = media.len();
                            let label = m.alt.clone().unwrap_or_else(|| "Figure".to_string());
                            media.push(m);
                            ensure_paragraph_break(&mut out, 0);
                            out.push_str(&format!("![{label}](fig:{idx})\n\n"));
                        }
                        i = after_tag;
                        continue;
                    }
                }

                let ensure_list_line = |out: &mut String, empty: bool, bq: usize| {
                    if empty {
                        ensure_paragraph_break(out, bq);
                    } else if !out.ends_with('\n') {
                        trim_trailing_spaces(out);
                        out.push('\n');
                    }
                };

                match (is_close, name.as_str()) {
                    (false, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") if !in_pre => {
                        ensure_paragraph_break(&mut out, 0);
                        out.push_str(match name.as_str() {
                            "h1" => "# ",
                            "h2" => "## ",
                            _ => "### ",
                        });
                    }
                    (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") if !in_pre => {
                        ensure_paragraph_break(&mut out, blockquote_depth);
                    }
                    (false, "p" | "div" | "section" | "header")
                        if !in_pre && list_stack.is_empty() =>
                    {
                        ensure_paragraph_break(&mut out, blockquote_depth);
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
                        if !in_pre {
                            trim_trailing_spaces(&mut out);
                        }
                        out.push('\n');
                        if !in_pre && blockquote_depth > 0 {
                            out.push_str(&"> ".repeat(blockquote_depth));
                        }
                    }
                    (false, "ul" | "ol") if !in_pre => {
                        ensure_list_line(&mut out, list_stack.is_empty(), blockquote_depth);
                        let kind = if name == "ol" {
                            let start = get_attr(&parse_attrs(attr_str), "start")
                                .and_then(|s| s.trim().parse::<usize>().ok())
                                .unwrap_or(1);
                            ListKind::Ordered(start.saturating_sub(1))
                        } else {
                            ListKind::Unordered
                        };
                        list_stack.push(kind);
                    }
                    (true, "ul" | "ol") if !in_pre => {
                        list_stack.pop();
                        ensure_list_line(&mut out, list_stack.is_empty(), blockquote_depth);
                    }
                    (false, "li") if !in_pre => {
                        trim_trailing_spaces(&mut out);
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                        match list_stack.last_mut() {
                            Some(ListKind::Ordered(n)) => {
                                *n += 1;
                                out.push_str(&format!("{indent}{}. ", *n));
                            }
                            _ => out.push_str(&format!("{indent}- ")),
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
                        let lang = extract_code_lang(&parse_attrs(attr_str)).unwrap_or_default();
                        out.push_str(&format!("```{lang}\n"));
                    }
                    (true, "pre") if in_pre => {
                        in_pre = false;
                        out.push_str(if out.ends_with('\n') {
                            "```\n\n"
                        } else {
                            "\n```\n\n"
                        });
                    }
                    (false, "code") if !in_pre && !in_inline_code => {
                        in_inline_code = true;
                        out.push('`');
                    }
                    (true, "code") if !in_pre && in_inline_code => {
                        trim_trailing_spaces(&mut out);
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

        let from = i + usize::from(bytes[i] == b'<');
        let next_lt = scope[from..].find('<').map_or(bytes.len(), |p| from + p);
        if skip_state.is_none() {
            let dec = decode_entities(&scope[i..next_lt]);
            if in_pre {
                out.push_str(if out.ends_with("```\n") {
                    dec.strip_prefix('\n').unwrap_or(&dec)
                } else {
                    &dec
                });
            } else if in_inline_code {
                let col = normalize_ws(&dec);
                if !col.is_empty() {
                    if !out.ends_with(['`', ' ']) {
                        out.push(' ');
                    }
                    out.push_str(&col);
                }
            } else {
                append_inline_piece(
                    &mut out,
                    &normalize_ws(&dec),
                    dec.chars().next().is_some_and(char::is_whitespace),
                    dec.chars().last().is_some_and(char::is_whitespace),
                );
            }
        }
        i = next_lt;
    }

    ExtractedArticle {
        title: meta.title,
        canonical_url,
        author: meta.author,
        published: meta.published,
        markdown: finalize_markdown(&out),
        media,
    }
}

fn extract_code_lang(attrs: &[(String, String)]) -> Option<String> {
    for tok in get_attr(attrs, "class")?.split_whitespace() {
        if let Some(lang) = tok
            .strip_prefix("language-")
            .or_else(|| tok.strip_prefix("lang-"))
        {
            let clean: String = lang
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
                .collect();
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn finalize_markdown(raw: &str) -> String {
    let (mut cleaned, mut blank_run, mut in_fence) =
        (String::with_capacity(raw.len()), 0usize, false);
    for line in raw.lines() {
        if line.trim_start().starts_with("```") {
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
        let t = line.trim_end();
        if t.trim() == ">" {
            blank_run = 0;
            cleaned.push_str(">\n");
        } else if t.trim().is_empty() {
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

#[cfg(test)]
pub fn html_to_markdown(html: &str) -> String {
    extract_readable_html(html, None).markdown
}

pub fn fetch_url_as_markdown(url: &str) -> Result<(String, String)> {
    if ["arxiv.org/abs/", "arxiv.org/pdf/", "arxiv.org/html/"]
        .iter()
        .any(|p| url.contains(p))
    {
        if let Some(id) = extract_arxiv_id(url) {
            if let Ok(res) = fetch_single_arxiv_markdown(&id) {
                return Ok(res);
            }
        }
    }
    let resp = fetch(url, FetchLimits::default())?;
    let html = String::from_utf8(resp.bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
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
    let cand = parse_arxiv_atom_xml(&xml, 1)?
        .pop()
        .ok_or_else(|| anyhow::anyhow!("arXiv entry `{id}` not found"))?;
    let title = cand.title.unwrap_or_else(|| format!("arXiv:{id}"));
    let author = cand.author.unwrap_or_else(|| "arXiv".to_string());
    let date = cand
        .published
        .as_deref()
        .and_then(|d| d.get(..10))
        .unwrap_or("");
    let (body, _, _) = expand_arxiv_html(id, &cand.text);
    let meta = if date.is_empty() {
        format!("*ARXIV · {author}*")
    } else {
        format!("*ARXIV · {author} · {date}*")
    };
    Ok((
        title.clone(),
        format!("# {title}\n{meta}\n\n{body}\n\nSource: https://arxiv.org/abs/{id}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE_FIXTURE: &str =
        include_str!("../../tests/fixtures/reader/article_with_boilerplate.html");

    #[test]
    fn decode_entities_survives_multibyte_text_after_an_ampersand() {
        // The text that crashed the reader: the 14-byte look-ahead after `&` ended inside a
        // curly quote.
        let s = "lt;TYPED&gt;” markers in user_speech (”change it to &lt;TYPED&gt;”, ”switch";
        assert_eq!(
            decode_entities(s),
            "lt;TYPED>” markers in user_speech (”change it to <TYPED>”, ”switch"
        );
        // A bare `&` followed by multi-byte characters at every offset up to the window.
        for pad in 0..16 {
            let s = format!("A &{}”“é ok &amp; done", "x".repeat(pad));
            let out = decode_entities(&s);
            assert!(out.ends_with("ok & done"), "{pad}: {out}");
            assert!(out.contains("”“é"));
        }
        assert_eq!(
            decode_entities("café &ldquo;hi&#8221; &#x201D;"),
            "café \"hi” ”"
        );
    }

    #[test]
    fn canonicalizes_urls_strips_tracking_and_prefers_canonical_hint() {
        assert_eq!(
            canonicalize_url(
                "HTTPS://Blog.Example.com:443/blog/2026/lsm/?utm_source=x&b=2&ref=rss&a=1#compaction",
                None
            ),
            "https://blog.example.com/blog/2026/lsm?a=1&b=2"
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
                "https://x.com/janedoe_writes/status/19001/?s=20&t=xyz123",
                None
            ),
            "https://x.com/janedoe_writes/status/19001"
        );
        // Root-relative and absolute `<link rel="canonical">` hints override raw URL.
        assert_eq!(
            canonicalize_url(
                "https://notes.example.org/2026-lsm-draft.html?utm_medium=social",
                Some("/2026-lsm.html")
            ),
            "https://notes.example.org/2026-lsm.html"
        );
        assert_eq!(
            canonicalize_url(
                "https://mirror.example.org/repost/lsm",
                Some("https://blog.example.com/blog/2026/lsm.html/")
            ),
            "https://blog.example.com/blog/2026/lsm.html"
        );
    }

    #[test]
    fn resolves_shortener_urls_offline_via_injected_resolver() {
        assert!(is_shortener_url("https://t.co/AbCdEf123"));
        assert!(is_shortener_url("https://bit.ly/3xyz"));
        assert!(is_shortener_url("https://tinyurl.com/abc"));
        assert!(!is_shortener_url("https://blog.example.com/blog/lsm.html"));

        let resolved = resolve_short_url_with("https://t.co/AbCdEf123", |u| {
            assert_eq!(u, "https://t.co/AbCdEf123");
            Some("https://blog.example.com/blog/2026/lsm.html?utm_source=twitter".into())
        });
        assert_eq!(
            canonicalize_url(&resolved, None),
            "https://blog.example.com/blog/2026/lsm.html"
        );

        // Non-shortener URL never invokes resolver or network.
        let untouched = resolve_short_url_with("https://blog.example.com/blog/lsm.html", |_| {
            panic!("resolver should not be called for non-shortener URLs");
        });
        assert_eq!(untouched, "https://blog.example.com/blog/lsm.html");
        assert_eq!(
            resolve_short_url("https://blog.example.com/blog/lsm.html"),
            "https://blog.example.com/blog/lsm.html"
        );
        assert!(fetch_url_as_markdown("file:///etc/passwd").is_err());
    }

    #[test]
    fn dedupe_merges_bookmark_and_rss_and_skips_seen_candidates() {
        let mut state = ReaderStateFile::default();
        state.mark_seen(
            "url:https://blog.example.com/blog/already-read.html".into(),
            1_750_000_000,
        );

        let seen_rss = Candidate {
            key: "url:https://blog.example.com/blog/already-read.html?utm_source=rss".into(),
            source: "JANE DOE".into(),
            url: Some("https://blog.example.com/blog/already-read.html?utm_source=rss".into()),
            title: Some("Already Read".into()),
            author: Some("Jane Doe".into()),
            published: None,
            text: "Old post".into(),
            links: vec![],
            media: vec![],
            skip_triage: false,
        };

        let bookmark = Candidate {
            key: "x:99887766".into(),
            source: "X BOOKMARK".into(),
            url: Some("https://x.com/janedoe_writes/status/99887766?s=20".into()),
            title: None,
            author: Some("@janedoe_writes".into()),
            published: Some("2026-11-30".into()),
            text: "Deep dive on tiered compaction latency.".into(),
            links: vec!["https://t.co/lsm2026".into()],
            media: vec![],
            skip_triage: true,
        };

        let rss_same = Candidate {
            key: "url:https://blog.example.com/blog/2026/lsm.html?ref=rss#top".into(),
            source: "JANE DOE".into(),
            url: Some("https://blog.example.com/blog/2026/lsm.html?ref=rss#top".into()),
            title: Some("Tiered Compaction Under Tail LatencySLO".into()),
            author: Some("Jane Doe".into()),
            published: Some("2026-11-30".into()),
            text: "Full RSS summary body with concrete numbers.".into(),
            links: vec!["https://blog.example.com/blog/2026/lsm.html".into()],
            media: vec![MediaRef {
                url: "https://blog.example.com/img/lsm.png".into(),
                alt: Some("Compaction diagram".into()),
                width: Some(800),
                height: Some(450),
            }],
            skip_triage: false,
        };

        let deduped = dedupe_candidates_with(vec![seen_rss, bookmark, rss_same], &state, |short| {
            if short == "https://t.co/lsm2026" {
                Some("https://blog.example.com/blog/2026/lsm.html?utm_source=x".into())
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
            Some("https://blog.example.com/blog/2026/lsm.html")
        );
        assert_eq!(
            merged.title.as_deref(),
            Some("Tiered Compaction Under Tail LatencySLO")
        );
        assert!(merged
            .text
            .contains("> Bookmarked: @janedoe_writes — Deep dive on tiered compaction latency."));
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
            Some("https://blog.example.com/blog/2026/lsm-draft?utm_source=rss"),
        );

        assert_eq!(
            article.title.as_deref(),
            Some("Tail-Aware Compaction in LSM Storage Engines")
        );
        assert_eq!(
            article.canonical_url.as_deref(),
            Some("https://blog.example.com/blog/2026/lsm-compaction")
        );
        assert_eq!(article.author.as_deref(), Some("Jane Doe"));
        assert_eq!(article.published.as_deref(), Some("2026-11-28T09:00:00Z"));

        // Content figure survives at fig:0 with <figcaption> text (not duplicated), 1x1 ad pixel dropped.
        assert_eq!(article.media.len(), 1);
        assert_eq!(
            article.media[0],
            MediaRef {
                url: "https://blog.example.com/img/lsm_compaction.png".into(),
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

        // KaTeX TeX extracted once without duplicate `.katex-html` span.
        assert!(article.markdown.contains("$O(N \\log N)$"));
        assert!(!article.markdown.contains("O(N log N)"));

        // Bare `<` (`p99 < 5ms`) and legitimate classes (`thread-content`, `code-header`, `shared-memory`) preserved.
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

        // Nested lists and GFM table preserved.
        assert!(article.markdown.contains(
            "- Tiered L0 ingestion\n  - Sub-compaction shard A\n  - Sub-compaction shard B"
        ));
        assert!(article.markdown.contains("| Level | Size | p99 |"));
        assert!(article.markdown.contains("| --- | --- | --- |"));

        // Every boilerplate block is completely absent.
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

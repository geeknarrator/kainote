use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedQuote {
    pub text: String,
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionResult {
    #[serde(default)]
    pub key_details: Vec<String>,
    #[serde(default)]
    pub quotes: Vec<ExtractedQuote>,
    #[serde(default)]
    pub figures: Vec<usize>,
}

/// Parses JSON from a bot response, tolerating leading/trailing whitespace and optional
/// Markdown code fences (` ```json ... ``` ` or ` ``` ... ``` `).
pub fn parse_json_loose<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Ok(parsed);
    }

    let unfenced = strip_markdown_fence(trimmed);
    serde_json::from_str::<T>(unfenced).context("failed to parse bot JSON output")
}

fn strip_markdown_fence(s: &str) -> &str {
    if let Some(after_open) = s.strip_prefix("```") {
        let body_start = after_open.find('\n').map(|idx| idx + 1).unwrap_or(0);
        let rest = &after_open[body_start..];
        if let Some(close_idx) = rest.rfind("```") {
            return rest[..close_idx].trim();
        }
        return rest.trim();
    }
    if let Some(fence_pos) = s.find("```") {
        let after_open = &s[fence_pos + 3..];
        if let Some(nl) = after_open.find('\n') {
            let rest = &after_open[nl + 1..];
            if let Some(close_idx) = rest.find("```") {
                return rest[..close_idx].trim();
            }
        }
    }
    s
}

/// Normalizes typographic quote marks, dashes, non-breaking spaces, and runs of whitespace
/// so verbatim quote comparisons do not fail on curly vs. straight punctuation or line wraps.
pub fn normalize_for_quote_match(s: &str) -> String {
    let mut mapped = String::with_capacity(s.len());
    let mut prev_space = true;

    for ch in s.chars() {
        let normalized = match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{00AB}' | '\u{00BB}' => '"',
            '\u{2014}' | '\u{2013}' | '\u{2212}' | '\u{2010}' | '\u{2011}' => '-',
            c if c.is_whitespace() || c == '\u{00A0}' || c == '\u{202F}' || c == '\u{2009}' => ' ',
            c => c,
        };

        if normalized == ' ' {
            if !prev_space {
                mapped.push(' ');
                prev_space = true;
            }
        } else {
            mapped.push(normalized);
            prev_space = false;
        }
    }

    if mapped.ends_with(' ') {
        mapped.pop();
    }
    mapped
}

fn strip_outer_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return t[1..t.len() - 1].trim();
    }
    if let Some(inner) = t
        .strip_prefix('\u{201C}')
        .and_then(|r| r.strip_suffix('\u{201D}'))
    {
        return inner.trim();
    }
    t
}

/// Extracts numeric literals from text, normalizing thousands-grouping commas (`50,000` -> `"50000"`)
/// and preserving decimal points (`99.9` -> `"99.9"`).
pub fn extract_numbers(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < len {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }

        let mut token = String::new();
        while i < len {
            let ch = chars[i];
            if ch.is_ascii_digit() {
                token.push(ch);
                i += 1;
            } else if ch == ',' && is_thousands_comma(&chars, i) {
                i += 1;
            } else if ch == '.' && i + 1 < len && chars[i + 1].is_ascii_digit() {
                token.push('.');
                i += 1;
            } else {
                break;
            }
        }

        if !token.is_empty() {
            out.push(token);
        }
    }

    out
}

fn is_thousands_comma(chars: &[char], comma_idx: usize) -> bool {
    if comma_idx + 3 >= chars.len() {
        return false;
    }
    let three_digits = chars[comma_idx + 1].is_ascii_digit()
        && chars[comma_idx + 2].is_ascii_digit()
        && chars[comma_idx + 3].is_ascii_digit();
    let fourth_is_digit = comma_idx + 4 < chars.len() && chars[comma_idx + 4].is_ascii_digit();
    three_digits && !fourth_is_digit
}

fn build_allowed_source_numbers(source_text: &str) -> HashSet<String> {
    let mut allowed: HashSet<String> = extract_numbers(source_text).into_iter().collect();

    // Also map `<N>k` / `<N>K` shorthand in source (e.g. `50k` -> `50000`, `1.5k` -> `1500`).
    let chars: Vec<char> = source_text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.' || chars[i] == ',') {
            i += 1;
        }
        if i < chars.len()
            && (chars[i] == 'k' || chars[i] == 'K')
            && (i + 1 == chars.len() || !chars[i + 1].is_ascii_alphabetic())
        {
            let raw_num: String = chars[start..i].iter().filter(|&&c| c != ',').collect();
            if let Ok(val) = raw_num.parse::<f64>() {
                let expanded = (val * 1000.0).round() as u64;
                allowed.insert(expanded.to_string());
            }
        }
    }

    allowed
}

/// Validates raw extraction JSON against the untrusted source text:
/// - Drops quotes whose normalized text does not appear verbatim in `source_text`.
/// - Drops key details that invent numbers absent from `source_text`.
/// - Filters `figures` to valid `0..media_count` indices without duplicates.
pub fn sanitize_extraction(
    raw: ExtractionResult,
    source_text: &str,
    media_count: usize,
) -> ExtractionResult {
    let norm_source = normalize_for_quote_match(source_text);
    let allowed_nums = build_allowed_source_numbers(source_text);

    let mut clean_quotes = Vec::new();
    for mut q in raw.quotes {
        let stripped = strip_outer_quotes(&q.text).to_string();
        let norm_q = normalize_for_quote_match(&stripped);
        if norm_q.is_empty() || !norm_source.contains(&norm_q) {
            continue;
        }
        q.text = stripped;
        q.by = q.by.trim().to_string();
        q.why = q.why.trim().to_string();
        clean_quotes.push(q);
    }

    let mut clean_details = Vec::new();
    for detail in raw.key_details {
        let trimmed = detail.trim();
        if trimmed.is_empty() {
            continue;
        }
        let nums = extract_numbers(trimmed);
        if nums.iter().all(|n| allowed_nums.contains(n)) {
            clean_details.push(trimmed.to_string());
        }
    }

    let mut clean_figures = Vec::new();
    for idx in raw.figures {
        if idx < media_count && !clean_figures.contains(&idx) {
            clean_figures.push(idx);
        }
    }

    ExtractionResult {
        key_details: clean_details,
        quotes: clean_quotes,
        figures: clean_figures,
    }
}

/// Mechanically verifies a condensed Kainote Markdown article against §5.4 and §9 rules.
/// Returns an empty `Vec` when valid, or specific human-readable failure descriptions for retry.
pub fn verify_condensed(
    condensed_md: &str,
    source_text: &str,
    extraction: &ExtractionResult,
    media_count: usize,
    condense_to_pages: usize,
    paginated_pages: usize,
) -> Vec<String> {
    let mut failures = Vec::new();
    let norm_source = normalize_for_quote_match(source_text);
    let quoted_passages = collect_quoted_passages(condensed_md, false);

    // 1. Every extracted quote must appear verbatim inside quotation marks or a blockquote, with attribution.
    for eq in &extraction.quotes {
        let clean_eq = strip_outer_quotes(&eq.text);
        let norm_eq = normalize_for_quote_match(clean_eq);
        if norm_eq.is_empty() {
            continue;
        }

        let matching: Vec<&QuotedPassage> = quoted_passages
            .iter()
            .filter(|p| p.norm_text.contains(&norm_eq))
            .collect();

        if matching.is_empty() {
            failures.push(format!(
                "missing or paraphrased extracted quote: \"{}\"",
                clean_eq
            ));
            continue;
        }

        let by_trimmed = eq.by.trim();
        if !by_trimmed.is_empty() {
            let norm_by = normalize_for_quote_match(by_trimmed).to_ascii_lowercase();
            let norm_by_bare = norm_by.trim_start_matches('@');
            let attributed = matching.iter().any(|p| {
                let ctx_lower = p.norm_context.to_ascii_lowercase();
                ctx_lower.contains(&norm_by)
                    || (!norm_by_bare.is_empty() && ctx_lower.contains(norm_by_bare))
            });
            if !attributed {
                failures.push(format!(
                    "extracted quote missing speaker attribution (`{by_trimmed}`): \"{}\"",
                    clean_eq
                ));
            }
        }
    }

    // 2. Every quoted passage in condensed_md (blockquotes + 3+ word inline quotes) must exist in source_text.
    for passage in &quoted_passages {
        let word_count = passage.norm_text.split_whitespace().count();
        if !passage.is_blockquote && word_count < 3 {
            continue;
        }
        if !norm_source.contains(&passage.norm_text) {
            failures.push(format!(
                "fabricated or paraphrased quote not in source: \"{}\"",
                passage.raw_text
            ));
        }
    }

    // 3. No invented numbers outside metadata subtitle, `fig:N`, ` ```svg ` blocks, and `Source: <url>`.
    let allowed_nums = build_allowed_source_numbers(source_text);
    let stripped_for_nums = strip_exempt_number_regions(condensed_md);
    let condensed_nums = extract_numbers(&stripped_for_nums);
    let mut reported_nums = HashSet::new();
    for num in &condensed_nums {
        if !allowed_nums.contains(num) && reported_nums.insert(num.clone()) {
            failures.push(format!("invented number not in source: {num}"));
        }
    }

    // 4. Every key detail's numbers and distinctive terms must appear in condensed_md.
    check_key_details(
        &extraction.key_details,
        condensed_md,
        &condensed_nums,
        &mut failures,
    );

    // 5. Length check: `paginated_pages <= condense_to_pages + 1`.
    let max_pages = condense_to_pages.saturating_add(1);
    if paginated_pages > max_pages {
        failures.push(format!(
            "condensed output is {paginated_pages} pages, exceeding limit of {max_pages} pages"
        ));
    }

    // 6. ASD-STE100 sentence & paragraph limits (exempting quotes, code/svg, tables, math, metadata).
    check_ste_limits(condensed_md, &mut failures);

    // 7. Figures (`fig:N` & ` ```svg ` blocks) and banned body patterns.
    check_figures_and_banned_patterns(condensed_md, &norm_source, Some(media_count), &mut failures);

    failures
}

/// Mechanically verifies an X brief document against ASD-STE100 limits, verbatim quote matching,
/// SVG safety, and banned link/boilerplate rules (consumed by Phase 3 `x_timeline` brief mode).
#[allow(dead_code)]
pub fn verify_brief(brief_md: &str, posts_source_text: &str) -> Vec<String> {
    let mut failures = Vec::new();
    let norm_source = normalize_for_quote_match(posts_source_text);
    let quoted_passages = collect_quoted_passages(brief_md, true);

    for passage in &quoted_passages {
        let word_count = passage.norm_text.split_whitespace().count();
        if !passage.is_blockquote && word_count < 3 {
            continue;
        }
        if !norm_source.contains(&passage.norm_text) {
            failures.push(format!(
                "fabricated or paraphrased quote not in posts: \"{}\"",
                passage.raw_text
            ));
        }
    }

    check_ste_limits(brief_md, &mut failures);
    check_figures_and_banned_patterns(brief_md, &norm_source, None, &mut failures);
    failures
}

#[derive(Debug)]
struct QuotedPassage {
    raw_text: String,
    norm_text: String,
    norm_context: String,
    is_blockquote: bool,
}

fn is_attribution_line(trimmed: &str) -> bool {
    trimmed.starts_with("— ")
        || trimmed.starts_with("—")
        || trimmed.starts_with("-- ")
        || trimmed.starts_with("– ")
        || (trimmed.starts_with("*—") && trimmed.ends_with('*'))
}

fn collect_quoted_passages(md: &str, exempt_full_article_ref: bool) -> Vec<QuotedPassage> {
    let lines: Vec<&str> = md.lines().collect();
    let mut passages = Vec::new();
    let mut in_fence = false;
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence || trimmed.starts_with("Source:") {
            i += 1;
            continue;
        }

        // Collect contiguous `> ...` blockquote lines, splitting on blank `>` or attribution lines.
        if trimmed.starts_with('>') {
            let start_idx = i;
            let mut segments: Vec<Vec<&str>> = Vec::new();
            let mut cur_seg: Vec<&str> = Vec::new();
            let mut all_block_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                let inner = lines[i].trim().trim_start_matches('>').trim();
                all_block_lines.push(inner);
                if inner.is_empty() || is_attribution_line(inner) {
                    if !cur_seg.is_empty() {
                        segments.push(std::mem::take(&mut cur_seg));
                    }
                } else {
                    cur_seg.push(inner);
                }
                i += 1;
            }
            if !cur_seg.is_empty() {
                segments.push(cur_seg);
            }
            let prev_ctx = prev_non_empty_line(&lines, start_idx).unwrap_or("");
            let next_ctx = next_non_empty_line(&lines, i).unwrap_or("");
            let full_ctx = format!("{prev_ctx} {} {next_ctx}", all_block_lines.join(" "));
            let norm_context = normalize_for_quote_match(&full_ctx);
            for seg in segments {
                let joined_raw = seg.join(" ");
                let clean_raw = strip_outer_quotes(&joined_raw);
                let norm_text = normalize_for_quote_match(clean_raw);
                if !norm_text.is_empty() {
                    passages.push(QuotedPassage {
                        raw_text: clean_raw.to_string(),
                        norm_text,
                        norm_context: norm_context.clone(),
                        is_blockquote: true,
                    });
                }
            }
            continue;
        }

        // Scan non-fenced, non-blockquote prose/list lines for inline `"..."` and `“...”` quotes.
        // Group contiguous non-empty prose lines into a paragraph so attribution anywhere in the
        // paragraph (or next attribution line) is visible in `norm_context`.
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with('|')
            || trimmed.starts_with("![")
            || is_standalone_italic_meta(trimmed)
        {
            i += 1;
            continue;
        }

        let para_start = i;
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let lt = lines[i].trim();
            if lt.is_empty()
                || lt.starts_with("```")
                || lt.starts_with('>')
                || lt.starts_with('#')
                || lt.starts_with('|')
                || lt.starts_with("Source:")
            {
                break;
            }
            para_lines.push(lt);
            i += 1;
        }

        let para_joined = para_lines.join(" ");
        let next_ctx = next_non_empty_line(&lines, i).unwrap_or("");
        let prev_ctx = prev_non_empty_line(&lines, para_start).unwrap_or("");
        let norm_context =
            normalize_for_quote_match(&format!("{prev_ctx} {para_joined} {next_ctx}"));

        for raw_span in extract_inline_quotes(&para_joined, exempt_full_article_ref) {
            let norm_text = normalize_for_quote_match(&raw_span);
            if !norm_text.is_empty() {
                passages.push(QuotedPassage {
                    raw_text: raw_span,
                    norm_text,
                    norm_context: norm_context.clone(),
                    is_blockquote: false,
                });
            }
        }
    }

    passages
}

fn prev_non_empty_line<'a>(lines: &[&'a str], before_idx: usize) -> Option<&'a str> {
    lines[..before_idx]
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
}

fn next_non_empty_line<'a>(lines: &[&'a str], from_idx: usize) -> Option<&'a str> {
    lines[from_idx..]
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
}

fn extract_inline_quotes(text: &str, exempt_full_article_ref: bool) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_code = false;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if in_code {
            i += 1;
            continue;
        }

        let close_quote = match ch {
            '"' => Some('"'),
            '\u{201C}' => Some('\u{201D}'),
            _ => None,
        };

        if let Some(expected_close) = close_quote {
            let prefix: String = chars[..i].iter().collect();
            let is_full_article_marker = exempt_full_article_ref
                && prefix
                    .trim_end()
                    .to_ascii_lowercase()
                    .ends_with("full article:");

            let start = i + 1;
            let mut close_pos = None;
            let mut j = start;
            while j < chars.len() {
                if chars[j] == expected_close
                    || (ch == '\u{201C}' && chars[j] == '"')
                    || (ch == '"' && chars[j] == '\u{201D}')
                {
                    close_pos = Some(j);
                    break;
                }
                j += 1;
            }

            if let Some(end) = close_pos {
                if !is_full_article_marker {
                    let inner: String = chars[start..end].iter().collect();
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                }
                i = end + 1;
                continue;
            }
        }

        i += 1;
    }

    out
}

fn is_standalone_italic_meta(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && trimmed.starts_with('*')
        && trimmed.ends_with('*')
        && !trimmed.starts_with("**")
}

fn strip_exempt_number_regions(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut in_svg_fence = false;
    let mut in_other_fence = false;
    let mut seen_section_heading = false;

    for line in md.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim().to_ascii_lowercase();
            if !in_svg_fence && !in_other_fence {
                if lang.starts_with("svg") {
                    in_svg_fence = true;
                    continue;
                } else {
                    in_other_fence = true;
                }
            } else if in_svg_fence {
                in_svg_fence = false;
                continue;
            } else {
                in_other_fence = false;
            }
        }

        if in_svg_fence {
            continue;
        }
        if !in_other_fence {
            if trimmed.starts_with("## ") {
                seen_section_heading = true;
            }
            if trimmed.starts_with("Source:") {
                continue;
            }
            if is_standalone_italic_meta(trimmed)
                && (!seen_section_heading
                    || trimmed.to_ascii_lowercase().contains("pages*")
                    || trimmed.to_ascii_lowercase().contains("condensed from"))
            {
                continue;
            }
        }

        let line_without_ordinal = if !in_other_fence {
            strip_ordered_list_marker(trimmed).unwrap_or(line)
        } else {
            line
        };
        let without_fig = strip_fig_targets_in_line(line_without_ordinal);
        out.push_str(&without_fig);
        out.push('\n');
    }

    out
}

fn strip_fig_targets_in_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find("(fig:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 5..];
        if let Some(close) = after.find(')') {
            out.push_str("()");
            rest = &after[close + 1..];
        } else {
            out.push_str("(fig:");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn check_key_details(
    key_details: &[String],
    condensed_md: &str,
    condensed_nums: &[String],
    failures: &mut Vec<String>,
) {
    let condensed_num_set: HashSet<&str> = condensed_nums.iter().map(String::as_str).collect();
    let lower_condensed = normalize_for_quote_match(condensed_md).to_ascii_lowercase();
    let space_hyphen_condensed = lower_condensed.replace('-', " ");

    for detail in key_details {
        let trimmed = detail.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req_nums = extract_numbers(trimmed);
        let all_nums_present = req_nums
            .iter()
            .all(|n| condensed_num_set.contains(n.as_str()));
        if !all_nums_present {
            failures.push(format!("missing key detail: {trimmed}"));
            continue;
        }

        let (specific_terms, general_terms) = extract_distinctive_terms(trimmed);
        let term_matched = if !specific_terms.is_empty() {
            specific_terms
                .iter()
                .any(|t| contains_term(&lower_condensed, &space_hyphen_condensed, t))
        } else if !general_terms.is_empty() {
            general_terms
                .iter()
                .any(|t| contains_term(&lower_condensed, &space_hyphen_condensed, t))
        } else {
            true
        };

        if !term_matched {
            failures.push(format!("missing key detail: {trimmed}"));
        }
    }
}

fn contains_term(lower_haystack: &str, space_haystack: &str, term: &str) -> bool {
    if lower_haystack.contains(term) {
        return true;
    }
    if term.contains('-') {
        let spaced = term.replace('-', " ");
        if space_haystack.contains(&spaced) {
            return true;
        }
    }
    false
}

fn extract_distinctive_terms(detail: &str) -> (Vec<String>, Vec<String>) {
    let mut specific = Vec::new();
    let mut general = Vec::new();

    for (idx, raw_tok) in detail.split_whitespace().enumerate() {
        let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '@');
        if tok.is_empty()
            || tok
                .chars()
                .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
        {
            continue;
        }

        let lower = tok.to_ascii_lowercase();
        if is_detail_stopword(&lower) {
            continue;
        }

        let has_internal_upper = tok.chars().skip(1).any(|c| c.is_ascii_uppercase());
        let is_mid_sentence_cap = idx > 0
            && tok.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && tok.chars().filter(|c| c.is_alphabetic()).count() >= 3;
        let is_acronym = tok.len() >= 3
            && tok
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let is_hyphenated_tech =
            tok.contains('-') && tok.len() >= 5 && tok.chars().any(|c| c.is_alphabetic());

        if has_internal_upper || is_mid_sentence_cap || is_acronym || is_hyphenated_tech {
            specific.push(lower.clone());
        }
        if tok.chars().filter(|c| c.is_alphabetic()).count() >= 4 || is_acronym {
            general.push(lower);
        }
    }

    (specific, general)
}

fn is_detail_stopword(word: &str) -> bool {
    const STOPWORDS: &[&str] = &[
        "that",
        "this",
        "with",
        "from",
        "into",
        "over",
        "under",
        "between",
        "after",
        "before",
        "while",
        "where",
        "when",
        "which",
        "their",
        "there",
        "these",
        "those",
        "about",
        "above",
        "below",
        "other",
        "some",
        "such",
        "only",
        "also",
        "more",
        "most",
        "less",
        "fewer",
        "many",
        "much",
        "very",
        "even",
        "still",
        "each",
        "every",
        "both",
        "same",
        "than",
        "then",
        "them",
        "they",
        "have",
        "has",
        "had",
        "were",
        "been",
        "being",
        "will",
        "would",
        "could",
        "should",
        "must",
        "does",
        "done",
        "because",
        "however",
        "therefore",
        "instead",
        "without",
        "within",
        "through",
        "during",
        "across",
        "against",
        "versus",
        "prior",
        "work",
        "paper",
        "article",
        "author",
        "authors",
        "system",
        "systems",
        "using",
        "used",
        "uses",
        "make",
        "makes",
        "made",
        "take",
        "takes",
        "took",
        "give",
        "gives",
        "gave",
        "keep",
        "keeps",
        "kept",
        "show",
        "shows",
        "shown",
        "reduce",
        "reduces",
        "reduced",
        "improve",
        "improves",
        "improved",
        "increase",
        "increases",
        "increased",
        "allow",
        "allows",
        "allowed",
        "provide",
        "provides",
        "provided",
        "fell",
        "falls",
        "drop",
        "drops",
        "dropped",
        "item",
        "step",
        "steps",
        "result",
        "results",
    ];
    STOPWORDS.contains(&word)
}

#[derive(Debug)]
struct ProseBlock {
    text: String,
    is_procedural: bool,
    is_prose_paragraph: bool,
}

fn check_ste_limits(md: &str, failures: &mut Vec<String>) {
    let blocks = collect_prose_blocks(md);
    let mut total_sentences = 0usize;
    let mut offending: Vec<String> = Vec::new();

    for block in &blocks {
        let prepared = mask_inline_exemptions(&block.text);
        let sentences = split_sentences(&prepared);
        let mut measured_in_block = 0usize;

        for sent in sentences {
            let word_count = count_prose_words(&sent);
            if word_count == 0 {
                continue;
            }
            measured_in_block += 1;
            total_sentences += 1;

            let procedural = block.is_procedural || starts_with_imperative_instruction(&sent);
            let limit = if procedural { 20 } else { 25 };
            if word_count > limit {
                let kind_label = if procedural {
                    "procedural"
                } else {
                    "descriptive"
                };
                let preview: String = sent
                    .split_whitespace()
                    .take(12)
                    .collect::<Vec<_>>()
                    .join(" ");
                offending.push(format!(
                    "{kind_label} sentence has {word_count} words (limit {limit}): \"{preview}...\""
                ));
            }
        }

        if block.is_prose_paragraph && measured_in_block > 6 {
            failures.push(format!(
                "paragraph exceeds 6 sentences ({measured_in_block} sentences)"
            ));
        }
    }

    if total_sentences > 0 {
        let ratio = (offending.len() as f64) / (total_sentences as f64);
        if ratio > 0.05 {
            let examples = offending
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ");
            failures.push(format!(
                "ASD-STE100 sentence length exceeded in {}/{total_sentences} sentences ({:.1}% > 5% tolerance): {examples}",
                offending.len(),
                ratio * 100.0
            ));
        }
    }
}

fn collect_prose_blocks(md: &str) -> Vec<ProseBlock> {
    let mut blocks = Vec::new();
    let mut cur_lines: Vec<String> = Vec::new();
    let mut cur_procedural = false;
    let mut cur_is_para = true;
    let mut in_fence = false;
    let mut in_display_math = false;
    let mut in_procedural_section = false;

    let flush = |blocks: &mut Vec<ProseBlock>,
                 cur_lines: &mut Vec<String>,
                 cur_procedural: bool,
                 cur_is_para: bool| {
        if !cur_lines.is_empty() {
            blocks.push(ProseBlock {
                text: cur_lines.join(" "),
                is_procedural: cur_procedural,
                is_prose_paragraph: cur_is_para,
            });
            cur_lines.clear();
        }
    };

    for raw_line in md.lines() {
        let trimmed = raw_line.trim();

        if trimmed.starts_with("```") {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        if let Some(after_dollars) = trimmed.strip_prefix("$$") {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            if after_dollars.is_empty() || !after_dollars.trim_end().ends_with("$$") {
                in_display_math = !in_display_math;
            }
            continue;
        }
        if in_display_math {
            continue;
        }

        if trimmed.is_empty() {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            cur_procedural = in_procedural_section;
            cur_is_para = true;
            continue;
        }

        if let Some(heading_rest) = trimmed.strip_prefix('#') {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            let h_lower = heading_rest
                .trim_start_matches('#')
                .trim()
                .to_ascii_lowercase();
            in_procedural_section = h_lower.contains("step")
                || h_lower.contains("procedure")
                || h_lower.contains("instruction")
                || h_lower.contains("how to");
            cur_procedural = in_procedural_section;
            cur_is_para = true;
            continue;
        }

        // Exempt blockquotes, attributions, tables, standalone images, metadata lines, rules, Source line.
        if trimmed.starts_with('>')
            || is_attribution_line(trimmed)
            || trimmed.starts_with('|')
            || (trimmed.starts_with("![") && trimmed.ends_with(')'))
            || is_standalone_italic_meta(trimmed)
            || trimmed.starts_with("Source:")
            || trimmed == "---"
            || trimmed == "***"
            || trimmed == "___"
        {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            cur_procedural = in_procedural_section;
            cur_is_para = true;
            continue;
        }

        if let Some(item_body) = strip_ordered_list_marker(trimmed) {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            cur_procedural = true;
            cur_is_para = false;
            cur_lines.push(item_body.to_string());
            continue;
        }

        if let Some(item_body) = strip_unordered_list_marker(trimmed) {
            flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
            cur_procedural = in_procedural_section;
            cur_is_para = false;
            cur_lines.push(item_body.to_string());
            continue;
        }

        if cur_lines.is_empty() {
            cur_procedural = in_procedural_section;
            cur_is_para = true;
        }
        cur_lines.push(trimmed.to_string());
    }

    flush(&mut blocks, &mut cur_lines, cur_procedural, cur_is_para);
    blocks
}

fn strip_ordered_list_marker(trimmed: &str) -> Option<&str> {
    let digit_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 || digit_len > 3 {
        return None;
    }
    let rest = &trimmed[digit_len..];
    let after_punct = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some(after_punct.trim())
}

fn strip_unordered_list_marker(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .map(str::trim)
}

/// Masks inline quotes (`"..."`), inline math (`$...$` / `$$...$$`), inline code (`` `...` ``),
/// and inline images (`![...](...)`) so they do not inflate ASD-STE100 prose word counts or
/// cause false sentence splits on internal periods.
fn mask_inline_exemptions(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < chars.len() {
        // Inline image `![alt](target)` -> drop completely
        if chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[' {
            if let Some(close_bracket) = chars[i + 2..].iter().position(|&c| c == ']') {
                let paren_idx = i + 2 + close_bracket + 1;
                if paren_idx < chars.len() && chars[paren_idx] == '(' {
                    if let Some(close_paren) = chars[paren_idx + 1..].iter().position(|&c| c == ')')
                    {
                        i = paren_idx + 1 + close_paren + 1;
                        continue;
                    }
                }
            }
        }

        // Inline code `` `...` `` -> 1 placeholder token `CODE`
        if chars[i] == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                out.push_str("CODE");
                i = i + 1 + rel_end + 1;
                continue;
            }
        }

        // Display/inline math `$$...$$` or `$...$` -> 1 placeholder token `MATH`
        if chars[i] == '$' {
            if i + 1 < chars.len() && chars[i + 1] == '$' {
                if let Some(rel_end) = find_double_dollar(&chars[i + 2..]) {
                    out.push_str("MATH");
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            } else if i + 1 < chars.len() && !chars[i + 1].is_whitespace() {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '$') {
                    out.push_str("MATH");
                    i = i + 1 + rel_end + 1;
                    continue;
                }
            }
        }

        // Inline verbatim quote `"..."` or `“...”` -> exempt placeholder `QUOTESPAN`
        if chars[i] == '"' || chars[i] == '\u{201C}' {
            let mut close_pos = None;
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '"' || chars[j] == '\u{201D}' {
                    close_pos = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close_pos {
                let ended_sentence = end > i + 1
                    && matches!(chars[end - 1], '.' | '!' | '?')
                    && next_non_ws_starts_new_sentence(&chars[end + 1..]);
                out.push_str("QUOTESPAN");
                if ended_sentence {
                    out.push('.');
                }
                i = end + 1;
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

fn find_double_dollar(slice: &[char]) -> Option<usize> {
    if slice.len() < 2 {
        return None;
    }
    for (idx, pair) in slice.windows(2).enumerate() {
        if pair[0] == '$' && pair[1] == '$' {
            return Some(idx);
        }
    }
    None
}

fn next_non_ws_starts_new_sentence(after: &[char]) -> bool {
    let Some(&ch) = after.iter().find(|c| !c.is_whitespace()) else {
        return true;
    };
    ch.is_uppercase() || ch == '—' || ch == '–'
}

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        cur.push(ch);

        let is_boundary = match ch {
            '!' | '?' => true,
            '.' => is_sentence_period(&chars, i, &cur),
            _ => false,
        };

        if is_boundary {
            while i + 1 < chars.len() && matches!(chars[i + 1], '.' | '!' | '?' | ')' | ']') {
                i += 1;
                cur.push(chars[i]);
            }
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                sentences.push(trimmed.to_string());
            }
            cur.clear();
        }

        i += 1;
    }

    let tail = cur.trim();
    if !tail.is_empty() {
        sentences.push(tail.to_string());
    }
    sentences
}

fn is_sentence_period(chars: &[char], idx: usize, cur_sentence: &str) -> bool {
    // Decimal or version number (`3.14`, `v1.2`)
    if idx + 1 < chars.len() && chars[idx + 1].is_ascii_digit() {
        return false;
    }
    // Domain / identifier dot (`foo.bar`)
    if idx + 1 < chars.len() && chars[idx + 1].is_ascii_alphabetic() {
        return false;
    }
    // Ellipsis `...`
    if (idx > 0 && chars[idx - 1] == '.') || (idx + 1 < chars.len() && chars[idx + 1] == '.') {
        return false;
    }

    let before = cur_sentence.trim_end_matches('.');
    let last_tok = before
        .rsplit(|c: char| c.is_whitespace() || c == '(' || c == '[')
        .next()
        .unwrap_or("");
    let lower_tok = last_tok.to_ascii_lowercase();

    // Common abbreviations (`e.g.`, `i.e.`, `vs.`, `et al.`, `Fig.`, etc.)
    const ABBREVS: &[&str] = &[
        "e.g", "i.e", "vs", "v", "etc", "al", "fig", "figs", "eq", "eqs", "sec", "no", "dr", "mr",
        "mrs", "ms", "prof", "inc", "ltd", "approx", "est", "cf", "ch", "vol", "pp",
    ];
    if ABBREVS.contains(&lower_tok.as_str()) {
        return false;
    }

    // Single uppercase initial (`M. Brooker`)
    if last_tok.len() == 1 && last_tok.chars().all(|c| c.is_ascii_uppercase()) {
        return false;
    }

    true
}

fn count_prose_words(sentence: &str) -> usize {
    // Strip trailing `— Speaker` attribution attached to an inline quote sentence.
    let main_part = match sentence.find(" — ") {
        Some(pos) if sentence[..pos].contains("QUOTESPAN") => &sentence[..pos],
        _ => sentence,
    };

    let mut prose_words = 0usize;
    for tok in main_part.split_whitespace() {
        let bare = tok.trim_matches(|c: char| !c.is_alphanumeric());
        if bare.is_empty() || bare == "QUOTESPAN" {
            continue;
        }
        prose_words += 1;
    }
    prose_words
}

fn starts_with_imperative_instruction(sentence: &str) -> bool {
    let first = sentence
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphabetic());
    const IMPERATIVES: &[&str] = &[
        "Configure",
        "Install",
        "Execute",
        "Invoke",
        "Verify",
        "Ensure",
        "Enable",
        "Disable",
        "Restart",
        "Deploy",
        "Initialize",
        "Flush",
        "Compact",
        "Append",
        "Validate",
    ];
    IMPERATIVES.contains(&first)
}

fn check_figures_and_banned_patterns(
    md: &str,
    norm_source: &str,
    media_count: Option<usize>,
    failures: &mut Vec<String>,
) {
    let mut in_fence = false;
    let mut in_svg = false;
    let mut svg_buf = String::new();

    for raw_line in md.lines() {
        let trimmed = raw_line.trim();
        if let Some(after) = trimmed.strip_prefix("```") {
            let lang = after.trim().to_ascii_lowercase();
            if !in_fence {
                in_fence = true;
                if lang.starts_with("svg") {
                    in_svg = true;
                    svg_buf.clear();
                }
            } else {
                if in_svg {
                    validate_svg_block(&svg_buf, failures);
                    in_svg = false;
                }
                in_fence = false;
            }
            continue;
        }

        if in_fence {
            if in_svg {
                svg_buf.push_str(raw_line);
                svg_buf.push('\n');
            }
            continue;
        }

        if trimmed.starts_with("Source:") {
            continue;
        }

        // Validate `fig:N` references when `media_count` is provided (condensed articles).
        if let Some(max_media) = media_count {
            check_fig_refs_in_line(trimmed, max_media, failures);
        }

        // Reject raw `http://` or `https://` URLs in body lines.
        let lower_line = trimmed.to_ascii_lowercase();
        if lower_line.contains("http://") || lower_line.contains("https://") {
            failures.push(format!(
                "raw URL in article body is not allowed: `{trimmed}`"
            ));
        }

        // Reject link-only lines (`[label](target)`).
        if is_link_only_line(trimmed) {
            failures.push(format!("link-only line is not allowed: `{trimmed}`"));
        }

        // Reject banned boilerplate phrases ("read more", "click here") unless part of a verbatim source quote.
        for banned in ["read more", "click here"] {
            if lower_line.contains(banned) && !norm_source.to_ascii_lowercase().contains(banned) {
                failures.push(format!("banned phrase `{banned}` found in `{trimmed}`"));
            }
        }
    }

    if in_svg {
        failures.push("unclosed ```svg code fence".into());
    }
}

fn check_fig_refs_in_line(line: &str, media_count: usize, failures: &mut Vec<String>) {
    let mut rest = line;
    while let Some(pos) = rest.find("fig:") {
        let after = &rest[pos + 4..];
        let end = after
            .find(|c: char| c == ')' || c.is_whitespace() || c == ']' || c == '"')
            .unwrap_or(after.len());
        let token = &after[..end];
        match token.parse::<usize>() {
            Ok(idx) if idx < media_count => {}
            _ => failures.push(format!(
                "unknown figure reference `fig:{token}` (media_count={media_count})"
            )),
        }
        rest = &after[end..];
    }
}

fn is_link_only_line(trimmed: &str) -> bool {
    if !trimmed.starts_with('[') || !trimmed.ends_with(')') {
        return false;
    }
    let Some(mid) = trimmed.find("](") else {
        return false;
    };
    !trimmed[mid + 2..trimmed.len() - 1].contains(')')
}

fn validate_svg_block(svg_raw: &str, failures: &mut Vec<String>) {
    let trimmed = svg_raw.trim();
    if trimmed.is_empty() {
        failures.push("invalid SVG block: empty content".into());
        return;
    }
    let doc = match roxmltree::Document::parse(trimmed) {
        Ok(d) => d,
        Err(e) => {
            failures.push(format!("invalid SVG block: XML parse failed ({e})"));
            return;
        }
    };
    if doc.root_element().tag_name().name() != "svg" {
        failures.push(format!(
            "invalid SVG block: root element is `<{}>`, expected `<svg>`",
            doc.root_element().tag_name().name()
        ));
        return;
    }

    for node in doc.descendants().filter(|n| n.is_element()) {
        for attr in node.attributes() {
            let name = attr.name();
            let val = attr.value().trim();
            if (name == "href" || name.ends_with(":href"))
                && !val.is_empty()
                && !val.starts_with('#')
            {
                failures.push(format!(
                    "SVG block contains disallowed external href `{val}`"
                ));
            }
            if name == "style" {
                let lower = val.to_ascii_lowercase();
                if lower.contains("http://")
                    || lower.contains("https://")
                    || lower.contains("file://")
                {
                    failures.push(format!(
                        "SVG block style contains disallowed external URL `{val}`"
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_source() -> &'static str {
        "RocksDB compaction is a scheduling problem under heavy write bursts. \
         Marc Brooker observed: \u{201C}Compaction isn\u{2019}t free \u{2014} every background merge \
         competes with foreground reads.\u{201D} In production benchmarks, p99 latency fell from \
         41 ms to 9 ms at 50,000 writes/s while space amplification stayed below 1.15x."
    }

    fn sample_extraction() -> ExtractionResult {
        ExtractionResult {
            key_details: vec![
                "p99 latency fell from 41 ms to 9 ms at 50,000 writes/s".into(),
                "RocksDB space amplification stayed below 1.15x".into(),
            ],
            quotes: vec![ExtractedQuote {
                text:
                    "Compaction isn't free - every background merge competes with foreground reads."
                        .into(),
                by: "Marc Brooker".into(),
                why: "important".into(),
            }],
            figures: vec![0],
        }
    }

    fn valid_condensed_doc() -> &'static str {
        "# RocksDB Compaction Under Load\n\n\
         *BROOKER · Marc Brooker · 2026-12-04 · condensed from 7 pages*\n\n\
         ## Key points\n\n\
         - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s.\n\
         - RocksDB space amplification stayed below 1.15x during heavy bursts.\n\
         - Foreground tail latency depends on scheduling background merges carefully.\n\n\
         ## Scheduling merges\n\n\
         RocksDB treats compaction as a scheduling problem during write bursts. \
         ![Compaction throughput chart](fig:0)\n\n\
         > \"Compaction isn't free — every background merge competes with foreground reads.\"\n\
         > — Marc Brooker\n\n\
         ```svg\n\
         <svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 900 240\">\n\
           <rect x=\"20\" y=\"20\" width=\"860\" height=\"200\" fill=\"white\" stroke=\"black\" stroke-width=\"3\"/>\n\
           <text x=\"60\" y=\"120\" font-size=\"24\">Memtable -&gt; SSTable</text>\n\
         </svg>\n\
         ```\n\n\
         Source: https://brooker.co.za/blog/2026/12/04/compaction.html"
    }

    #[test]
    fn parse_json_loose_strips_code_fences_and_whitespace() {
        let fenced = "  ```json\n{\"key_details\":[\"a\"],\"quotes\":[],\"figures\":[1]}\n``` \n";
        let parsed: ExtractionResult = parse_json_loose(fenced).unwrap();
        assert_eq!(parsed.key_details, vec!["a"]);
        assert_eq!(parsed.figures, vec![1]);

        let plain_fence = "```\n[1, 2, 3]\n```";
        let nums: Vec<usize> = parse_json_loose(plain_fence).unwrap();
        assert_eq!(nums, vec![1, 2, 3]);
        assert!(parse_json_loose::<ExtractionResult>("not json").is_err());
    }

    #[test]
    fn sanitize_extraction_drops_unverified_quotes_invented_numbers_and_bad_figures() {
        let raw = ExtractionResult {
            key_details: vec![
                "p99 latency fell from 41 ms to 9 ms".into(),
                "Invented throughput hit 999,000 ops/s".into(),
            ],
            quotes: vec![
                ExtractedQuote {
                    text: "\"Compaction isn't free - every background merge   competes\nwith foreground reads.\"".into(),
                    by: "Marc Brooker".into(),
                    why: "important".into(),
                },
                ExtractedQuote {
                    text: "Compaction is completely free on NVMe drives.".into(),
                    by: "Marc Brooker".into(),
                    why: "fabricated".into(),
                },
            ],
            figures: vec![0, 4, 1, 0],
        };
        let clean = sanitize_extraction(raw, sample_source(), 2);
        assert_eq!(clean.key_details.len(), 1);
        assert!(clean.key_details[0].contains("41 ms"));
        assert_eq!(clean.quotes.len(), 1);
        assert_eq!(clean.figures, vec![0, 1]);
    }

    #[test]
    fn valid_condensed_article_passes_all_checks_including_quote_normalization() {
        let failures = verify_condensed(
            valid_condensed_doc(),
            sample_source(),
            &sample_extraction(),
            1,
            4,
            3,
        );
        assert!(
            failures.is_empty(),
            "expected valid condensed article to pass, got: {failures:?}"
        );
    }

    #[test]
    fn rejects_fabricated_paraphrased_and_missing_extracted_quotes() {
        // 1. Fabricated inline quote (3+ words not in source)
        let with_fabricated = format!(
            "{}\n\nHe also wrote \"storage engines never need background threads at all\" in the conclusion.",
            valid_condensed_doc()
        );
        let f_fab = verify_condensed(
            &with_fabricated,
            sample_source(),
            &sample_extraction(),
            1,
            4,
            3,
        );
        assert!(
            f_fab
                .iter()
                .any(|m| m.contains("fabricated or paraphrased quote")),
            "expected fabricated quote rejection, got: {f_fab:?}"
        );

        // 2. Paraphrased extracted quote ("competes" -> "fights")
        let paraphrased = valid_condensed_doc().replace("competes with", "fights with");
        let f_para = verify_condensed(&paraphrased, sample_source(), &sample_extraction(), 1, 4, 3);
        assert!(
            f_para
                .iter()
                .any(|m| m.contains("missing or paraphrased extracted quote")),
            "expected paraphrased quote rejection, got: {f_para:?}"
        );

        // 3. Missing extracted quote completely
        let missing_quote = "# Title\n\n*BROOKER · condensed from 7 pages*\n\n## Key points\n\n\
            - Production p99 latency fell from 41 ms to 9 ms at 50,000 writes/s.\n\
            - RocksDB space amplification stayed below 1.15x.\n\n\
            Source: https://brooker.co.za/blog";
        let f_miss = verify_condensed(
            missing_quote,
            sample_source(),
            &sample_extraction(),
            1,
            4,
            2,
        );
        assert!(
            f_miss
                .iter()
                .any(|m| m.contains("missing or paraphrased extracted quote")),
            "expected missing extracted quote failure, got: {f_miss:?}"
        );

        // 4. Extracted quote present verbatim, but speaker attribution omitted
        let no_attr = valid_condensed_doc().replace("Marc Brooker", "Anonymous");
        let f_attr = verify_condensed(&no_attr, sample_source(), &sample_extraction(), 1, 4, 3);
        assert!(
            f_attr
                .iter()
                .any(|m| m.contains("missing speaker attribution")),
            "expected missing speaker attribution failure, got: {f_attr:?}"
        );
    }

    #[test]
    fn rejects_invented_numbers_and_lists_missing_key_details_in_failures() {
        // Invented number `73` in prose -> rejected
        let invented = format!(
            "{}\n\nMemory overhead dropped by 73 percent during peak traffic.",
            valid_condensed_doc()
        );
        let f_inv = verify_condensed(&invented, sample_source(), &sample_extraction(), 1, 4, 3);
        assert!(
            f_inv
                .iter()
                .any(|m| m.contains("invented number") && m.contains("73")),
            "expected invented number 73 failure, got: {f_inv:?}"
        );

        // Missing second key detail (`RocksDB space amplification stayed below 1.15x`) -> explicitly named!
        let missing_detail = valid_condensed_doc().replace(
            "- RocksDB space amplification stayed below 1.15x during heavy bursts.\n",
            "",
        );
        let f_det = verify_condensed(
            &missing_detail,
            sample_source(),
            &sample_extraction(),
            1,
            4,
            3,
        );
        assert!(
            f_det
                .iter()
                .any(|m| m == "missing key detail: RocksDB space amplification stayed below 1.15x"),
            "expected exact missing key detail in retry failures, got: {f_det:?}"
        );
    }

    #[test]
    fn enforces_page_budget_and_asd_ste100_limits_with_exemptions_and_five_percent_tolerance() {
        // 1. Over-length (`paginated_pages = 6 > condense_to_pages (4) + 1`)
        let f_len = verify_condensed(
            valid_condensed_doc(),
            sample_source(),
            &sample_extraction(),
            1,
            4,
            6,
        );
        assert!(
            f_len
                .iter()
                .any(|m| m.contains("exceeding limit of 5 pages")),
            "expected over-length failure, got: {f_len:?}"
        );

        // 2. Paragraph > 6 sentences fails
        let seven_sentence_para = format!(
            "{}\n\nOne short sentence. Two short sentence. Three short sentence. \
             Four short sentence. Five short sentence. Six short sentence. Seven short sentence.",
            valid_condensed_doc()
        );
        let f_para = verify_condensed(
            &seven_sentence_para,
            sample_source(),
            &sample_extraction(),
            1,
            4,
            4,
        );
        assert!(
            f_para
                .iter()
                .any(|m| m.contains("paragraph exceeds 6 sentences")),
            "expected >6 sentence paragraph failure, got: {f_para:?}"
        );

        // 3. Procedural numbered instruction > 20 words fails when over 5% tolerance
        let long_proc = "# Procedure\n\n*SRC · condensed from 6 pages*\n\n\
            1. Configure the background compaction scheduler thread pool carefully across every \
            local storage shard before accepting external client write traffic during bursts today.\n\n\
            Source: https://example.com/post";
        let f_proc = verify_condensed(
            long_proc,
            sample_source(),
            &ExtractionResult::default(),
            0,
            4,
            1,
        );
        assert!(
            f_proc
                .iter()
                .any(|m| m.contains("procedural sentence") && m.contains("limit 20")),
            "expected procedural >20 word failure, got: {f_proc:?}"
        );

        // 4. Quotes, fenced code, tables, and math are exempt from STE sentence/paragraph limits
        let long_quote_src = format!(
            "{} \"This verbatim quotation deliberately contains far more than twenty five words \
             in a single clause so we can verify that quoted author words never trigger an \
             artificial Simplified Technical English failure during condensation checks.\" \
             Equation: $$\\sum_{{i=1}}^{{n}} x_i$$",
            sample_source()
        );
        let with_exemptions = "# RocksDB Notes\n\n*SRC · condensed from 6 pages*\n\n\
            He wrote \"This verbatim quotation deliberately contains far more than twenty five words \
            in a single clause so we can verify that quoted author words never trigger an \
            artificial Simplified Technical English failure during condensation checks.\" — Author\n\n\
            | Col A | Col B | Col C |\n\
            |---|---|---|\n\
            | one two three four five six seven eight nine | ten eleven twelve | thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone twentytwo twentythree twentyfour twentyfive twentysix |\n\n\
            $$\\sum_{i=1}^{n} x_i + y_i + z_i + w_i + a_i + b_i + c_i + d_i + e_i$$\n\n\
            ```rust\n\
            // one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone twentytwo twentythree twentyfour twentyfive twentysix\n\
            ```\n\n\
            Short clean sentence.\n\n\
            Source: https://example.com/post";
        let f_exempt = verify_condensed(
            with_exemptions,
            &long_quote_src,
            &ExtractionResult::default(),
            0,
            4,
            2,
        );
        assert!(
            f_exempt.is_empty(),
            "quotes, tables, math, and code must be exempt from STE limits, got: {f_exempt:?}"
        );

        // 5. 5% sentence tolerance: 1 long descriptive sentence (28 words) + 19 short sentences = 1/20 (5.0%) -> PASSES!
        let mut twenty_sents =
            String::from("# Tolerance Test\n\n*SRC · condensed from 6 pages*\n\n");
        twenty_sents.push_str(
            "This single awkward descriptive sentence intentionally contains twenty eight distinct \
             ordinary prose words so that we verify the five percent tolerance boundary works \
             properly without forcing unnecessary fallbacks.\n\n",
        );
        for chunk in 0..4 {
            for s in 0..5 {
                if chunk * 5 + s < 19 {
                    twenty_sents.push_str("Short prose sentence passes easily. ");
                }
            }
            twenty_sents.push_str("\n\n");
        }
        twenty_sents.push_str("Source: https://example.com/post");

        let f_tol_ok = verify_condensed(
            &twenty_sents,
            sample_source(),
            &ExtractionResult::default(),
            0,
            4,
            2,
        );
        assert!(
            f_tol_ok.is_empty(),
            "1/20 (5.0%) over-limit sentence must pass 5% STE tolerance, got: {f_tol_ok:?}"
        );

        // Adding a 2nd over-limit sentence (2/21 > 5%) -> FAILS!
        let over_tol = format!(
            "{}\n\nAnother overly verbose descriptive sentence intentionally contains twenty eight \
             distinct ordinary prose words right here so the document crosses clearly above the \
             five percent sentence limit threshold immediately.",
            twenty_sents.trim_end_matches("Source: https://example.com/post")
        ) + "\n\nSource: https://example.com/post";
        let f_tol_bad = verify_condensed(
            &over_tol,
            sample_source(),
            &ExtractionResult::default(),
            0,
            4,
            2,
        );
        assert!(
            f_tol_bad
                .iter()
                .any(|m| m.contains("ASD-STE100 sentence length exceeded")),
            "2/21 (>5%) over-limit sentences must fail STE check, got: {f_tol_bad:?}"
        );
    }

    #[test]
    fn rejects_unknown_fig_external_svg_href_raw_urls_and_banned_phrases() {
        let bad_md = "# Bad Patterns\n\n*SRC · condensed from 6 pages*\n\n\
            ![Missing](fig:3)\n\n\
            Click here to read more at https://example.com/promo right now.\n\n\
            [Standalone link](relative/path)\n\n\
            ```svg\n\
            <svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 900 100\">\n\
              <image href=\"file:///etc/passwd\" width=\"100\" height=\"100\"/>\n\
            </svg>\n\
            ```\n\n\
            Source: https://example.com/post";

        let failures = verify_condensed(
            bad_md,
            sample_source(),
            &ExtractionResult::default(),
            1,
            4,
            1,
        );
        assert!(failures
            .iter()
            .any(|m| m.contains("unknown figure reference `fig:3`")));
        assert!(failures
            .iter()
            .any(|m| m.contains("raw URL in article body")));
        assert!(failures
            .iter()
            .any(|m| m.contains("banned phrase `read more`")));
        assert!(failures
            .iter()
            .any(|m| m.contains("banned phrase `click here`")));
        assert!(failures.iter().any(|m| m.contains("link-only line")));
        assert!(failures
            .iter()
            .any(|m| m.contains("disallowed external href `file:///etc/passwd`")));
    }

    #[test]
    fn verify_brief_checks_quotes_and_exempts_full_article_pointer() {
        let posts = "@alice: Speculative decoding cut p99 latency by 2.4x on M3 Max.";
        let good_brief = "# X brief — 2026-12-04\n\n## Inference\n\n\
            **@alice** — Alice benchmarked local decoding on Apple Silicon. \
            She reported that \"Speculative decoding cut p99 latency by 2.4x\" in her test suite. \
            → Full article: \"Speculative Decoding Deep Dive\"";
        assert!(verify_brief(good_brief, posts).is_empty());

        let bad_brief = good_brief.replace("2.4x", "5.0x");
        let errs = verify_brief(&bad_brief, posts);
        assert!(errs
            .iter()
            .any(|m| m.contains("fabricated or paraphrased quote")));
    }
}

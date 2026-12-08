use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use kainote_protocol::auth::is_safe_id;
use kainote_protocol::{
    DocCategory, DocKind, DocStatus, InlineReply, Stroke, ToolKind, DISPLAY_HEIGHT, DISPLAY_WIDTH,
};
use uuid::Uuid;

use crate::store::{atomic_write, Store};

pub const DEFAULT_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

fn sanitize_slug(title: &str) -> String {
    let mut slug = String::with_capacity(title.len().min(48));
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "untitled".into()
    } else {
        trimmed.to_string()
    }
}

fn deterministic_stem(created_at: &str, title: &str, doc_id: &str) -> String {
    let date_prefix = if created_at.len() >= 10
        && created_at[..10]
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-')
    {
        &created_at[..10]
    } else {
        "0000-00-00"
    };
    let slug = sanitize_slug(title);
    let short_id = &doc_id[..doc_id.len().min(8)];
    format!("{date_prefix}-{slug}-{short_id}")
}

fn yaml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn yaml_opt_str(v: Option<&str>) -> String {
    match v {
        Some(s) if !s.is_empty() => yaml_quote(s),
        _ => "null".into(),
    }
}

fn category_snake(c: DocCategory) -> &'static str {
    match c {
        DocCategory::Plan => "plan",
        DocCategory::Reading => "reading",
        DocCategory::Sketch => "sketch",
        DocCategory::Notes => "notes",
    }
}

fn status_snake(s: DocStatus) -> &'static str {
    match s {
        DocStatus::Unread => "unread",
        DocStatus::Reading => "reading",
        DocStatus::Annotated => "annotated",
        DocStatus::Archived => "archived",
    }
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn load_sketch_strokes_and_replies(
    store: &Store,
    doc_id: &str,
) -> Result<(Vec<Stroke>, Vec<InlineReply>)> {
    let doc_dir = store.doc_dir(doc_id);
    if let Some(sub) = store.load_submission(doc_id)? {
        if !sub.strokes.is_empty() || !sub.replies.is_empty() {
            return Ok((sub.strokes, sub.replies));
        }
        let fallback = doc_dir.join("sketch_strokes.json");
        if fallback.exists() {
            if let Ok(raw) = fs::read_to_string(&fallback) {
                if let Ok(strokes) = serde_json::from_str::<Vec<Stroke>>(&raw) {
                    return Ok((strokes, sub.replies));
                }
            }
        }
        return Ok((sub.strokes, sub.replies));
    }

    let fallback = doc_dir.join("sketch_strokes.json");
    if fallback.exists() {
        let raw = fs::read_to_string(&fallback)?;
        let strokes: Vec<Stroke> = serde_json::from_str(&raw)?;
        return Ok((strokes, Vec::new()));
    }

    Ok((Vec::new(), Vec::new()))
}

fn render_sketch_svg(title: &str, strokes: &[Stroke]) -> String {
    let min_w = DISPLAY_WIDTH as f32;
    let min_h = DISPLAY_HEIGHT as f32;
    let margin = 48.0f32;

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any_bounds = false;

    for s in strokes {
        if let Some((x1, y1, x2, y2)) = s.world_bounds() {
            min_x = min_x.min(x1);
            min_y = min_y.min(y1);
            max_x = max_x.max(x2);
            max_y = max_y.max(y2);
            any_bounds = true;
        }
    }

    let (vx, vy, vw, vh) = if !any_bounds
        || (min_x >= margin
            && min_y >= margin
            && max_x <= (min_w - margin)
            && max_y <= (min_h - margin))
    {
        (0.0, 0.0, min_w, min_h)
    } else {
        let x0 = (min_x - margin).floor();
        let y0 = (min_y - margin).floor();
        let w = ((max_x + margin).ceil() - x0).max(min_w);
        let h = ((max_y + margin).ceil() - y0).max(min_h);
        (x0, y0, w, h)
    };

    let mut svg = String::with_capacity(512 + strokes.len() * 128);
    let _ = writeln!(
        svg,
        r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vx} {vy} {vw} {vh}" width="{vw}" height="{vh}">
  <title>{}</title>
  <rect x="{vx}" y="{vy}" width="{vw}" height="{vh}" fill="#fafaf8"/>"##,
        escape_xml(title)
    );

    for stroke in strokes {
        if stroke.points.is_empty() {
            continue;
        }
        let width = stroke.width.max(1.0);
        let (color, opacity_attr) = match stroke.tool {
            ToolKind::Highlighter => ("#9ca3af", r#" opacity="0.45""#),
            ToolKind::Eraser => ("#fafaf8", ""),
            ToolKind::Pen | ToolKind::Pencil => {
                if stroke.author_is_ai {
                    ("#1d4ed8", "")
                } else {
                    ("#161616", "")
                }
            }
        };

        let mut pts = String::with_capacity(stroke.points.len() * 16);
        if stroke.points.len() == 1 {
            let p = stroke.points[0];
            let _ = write!(pts, "{:.1},{:.1} {:.1},{:.1}", p.x, p.y, p.x, p.y);
        } else {
            for (idx, p) in stroke.points.iter().enumerate() {
                if idx > 0 {
                    pts.push(' ');
                }
                let _ = write!(pts, "{:.1},{:.1}", p.x, p.y);
            }
        }

        let _ = writeln!(
            svg,
            r#"  <polyline fill="none" stroke="{color}"{opacity_attr} stroke-width="{width:.1}" stroke-linecap="round" stroke-linejoin="round" points="{pts}"/>"#
        );
    }

    svg.push_str("</svg>\n");
    svg
}

fn format_inline_replies_markdown(replies: &[InlineReply], out: &mut String) {
    for (idx, r) in replies.iter().enumerate() {
        let _ = writeln!(
            out,
            "### Reply {} — `{}` (Page {}, {})",
            idx + 1,
            r.provider,
            r.page + 1,
            r.created_at
        );
        if let Some(ref q) = r.handwriting_summary {
            if !q.trim().is_empty() {
                let _ = writeln!(out, "\n> **Note:** {}", q.trim());
            }
        }
        let _ = writeln!(
            out,
            "\n{}\n",
            crate::exporter::marked_answer(r, None).trim()
        );
        for (i, t) in r.thread.iter().enumerate() {
            let _ = writeln!(
                out,
                "> **Reply:** {}\n\n{}\n",
                t.user_text
                    .as_deref()
                    .unwrap_or("(handwritten reply)")
                    .trim(),
                crate::exporter::marked_answer(r, Some(i)).trim()
            );
        }
    }
}

fn copy_png_files_into(src_dir: &Path, dst_dir: &Path) -> Result<usize> {
    if !src_dir.exists() {
        return Ok(0);
    }
    let Ok(entries) = fs::read_dir(src_dir) else {
        return Ok(0);
    };
    let mut copied = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_png = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("png"))
            .unwrap_or(false);
        if !is_png {
            continue;
        }
        let Some(fname) = path.file_name() else {
            continue;
        };
        fs::create_dir_all(dst_dir)?;
        fs::copy(&path, dst_dir.join(fname))?;
        copied += 1;
    }
    Ok(copied)
}

/// Exports a single document or sketchpad into the human-readable Vault (`Documents/` or `Sketchpads/`).
pub fn export_doc_to_vault(store: &Store, vault_dir: &Path, doc_id: &str) -> Result<PathBuf> {
    if !is_safe_id(doc_id) {
        bail!("invalid document id `{doc_id}`");
    }
    let docs_vault = vault_dir.join("Documents");
    let sketches_vault = vault_dir.join("Sketchpads");
    fs::create_dir_all(&docs_vault)?;
    fs::create_dir_all(&sketches_vault)?;

    let manifest = store.load_manifest(doc_id)?;
    let s = &manifest.summary;
    let stem = deterministic_stem(&s.created_at, &s.title, &s.id);

    match s.kind {
        DocKind::Sketch => {
            let (strokes, replies) = load_sketch_strokes_and_replies(store, doc_id)?;
            let svg = render_sketch_svg(&s.title, &strokes);
            let svg_path = sketches_vault.join(format!("{stem}.svg"));
            atomic_write(&svg_path, svg.as_bytes())?;

            if !replies.is_empty() {
                let mut md = String::new();
                let _ = writeln!(md, "---");
                let _ = writeln!(md, "title: {}", yaml_quote(&s.title));
                let _ = writeln!(md, "id: {}", yaml_quote(&s.id));
                let _ = writeln!(md, "status: {}", status_snake(s.status));
                let _ = writeln!(md, "archived: {}", s.archived);
                let _ = writeln!(md, "created_at: {}", yaml_quote(&s.created_at));
                let _ = writeln!(md, "updated_at: {}", yaml_quote(&s.updated_at));
                let _ = writeln!(md, "---\n");
                let _ = writeln!(md, "# {} — Sketchpad AI Replies\n", s.title);
                format_inline_replies_markdown(&replies, &mut md);
                let md_path = sketches_vault.join(format!("{stem}.md"));
                atomic_write(&md_path, md.as_bytes())?;
            }

            Ok(svg_path)
        }
        DocKind::Markdown | DocKind::PlainText => {
            let doc_vault_folder = docs_vault.join(&stem);
            fs::create_dir_all(&doc_vault_folder)?;

            let doc_dir = store.doc_dir(doc_id);
            let review_dir = store.review_dir(doc_id);
            let source_txt = fs::read_to_string(doc_dir.join("source.txt")).unwrap_or_default();

            let mut out = String::with_capacity(source_txt.len() + 512);
            let _ = writeln!(out, "---");
            let _ = writeln!(out, "title: {}", yaml_quote(&s.title));
            let _ = writeln!(out, "id: {}", yaml_quote(&s.id));
            let _ = writeln!(out, "category: {}", category_snake(s.category));
            let _ = writeln!(out, "status: {}", status_snake(s.status));
            let _ = writeln!(out, "archived: {}", s.archived);
            let _ = writeln!(out, "source_url: {}", yaml_opt_str(s.source_url.as_deref()));
            let _ = writeln!(out, "author: {}", yaml_opt_str(s.author.as_deref()));
            let _ = writeln!(out, "created_at: {}", yaml_quote(&s.created_at));
            let _ = writeln!(out, "updated_at: {}", yaml_quote(&s.updated_at));
            let _ = writeln!(out, "---\n");
            out.push_str(source_txt.trim_end());
            out.push('\n');

            let review_md_path = if review_dir.join("review.md").exists() {
                Some(review_dir.join("review.md"))
            } else if doc_dir.join("review.md").exists() {
                Some(doc_dir.join("review.md"))
            } else {
                None
            };
            let submission = store.load_submission(doc_id)?;

            if review_md_path.is_some() || submission.is_some() {
                out.push_str("\n## Annotations & AI Margin Replies\n\n");
                if let Some(ref rpath) = review_md_path {
                    if let Ok(rmd) = fs::read_to_string(rpath) {
                        out.push_str(rmd.trim());
                        out.push('\n');
                    }
                } else if let Some(ref sub) = submission {
                    let _ = writeln!(
                        out,
                        "- **Saved strokes:** {}\n- **Saved stamps:** {}\n- **Last updated:** {}\n",
                        sub.strokes.len(),
                        sub.stamps.len(),
                        sub.submitted_at
                    );
                    if !sub.replies.is_empty() {
                        format_inline_replies_markdown(&sub.replies, &mut out);
                    }
                }
            }

            let dst_crops = doc_vault_folder.join("review_crops");
            for candidate in [
                doc_dir.join("review_crops"),
                review_dir.join("review_crops"),
                review_dir.join("crops"),
                review_dir.join("notes"),
                review_dir.clone(),
            ] {
                let _ = copy_png_files_into(&candidate, &dst_crops)?;
            }

            let vault_learnings = doc_vault_folder.join("LEARNINGS.md");
            let learnings = review_dir.join("learnings.md");
            if learnings.exists() {
                fs::copy(&learnings, &vault_learnings)?;
            } else if vault_learnings.exists() {
                fs::remove_file(&vault_learnings)?;
            }

            let readme_path = doc_vault_folder.join("README.md");
            atomic_write(&readme_path, out.as_bytes())?;
            Ok(readme_path)
        }
    }
}

/// Synchronizes all eligible Sketchpads and Documents into the human-readable Vault.
pub fn sync_vault(store: &Store, vault_dir: &Path) -> Result<usize> {
    fs::create_dir_all(vault_dir.join("Documents"))?;
    fs::create_dir_all(vault_dir.join("Sketchpads"))?;

    let docs = store.list_docs()?;
    let mut exported = 0usize;

    for d in docs {
        if !is_safe_id(&d.id) {
            continue;
        }
        let should_export = match d.kind {
            DocKind::Sketch => {
                if d.annotation_count > 0 || d.reply_count > 0 {
                    true
                } else {
                    load_sketch_strokes_and_replies(store, &d.id)
                        .map(|(st, rp)| !st.is_empty() || !rp.is_empty())
                        .unwrap_or(false)
                }
            }
            DocKind::Markdown | DocKind::PlainText => {
                d.archived || d.annotation_count > 0 || d.reply_count > 0
            }
        };

        if should_export {
            export_doc_to_vault(store, vault_dir, &d.id)?;
            exported += 1;
        }
    }

    Ok(exported)
}

/// Returns the age of the newest `.tar.gz` snapshot in `<data_dir>/backups/`, if any exists.
pub fn newest_snapshot_age(data_dir: &Path) -> Option<Duration> {
    let backups_dir = data_dir.join("backups");
    let entries = fs::read_dir(&backups_dir).ok()?;
    let now = SystemTime::now();
    let mut newest_mtime: Option<SystemTime> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(".tmp.") || !s.ends_with(".tar.gz") {
            continue;
        }
        if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
            newest_mtime = Some(match newest_mtime {
                Some(cur) if cur >= mtime => cur,
                _ => mtime,
            });
        }
    }

    newest_mtime.map(|m| now.duration_since(m).unwrap_or(Duration::ZERO))
}

/// Creates an atomic `0600` rolling `.tar.gz` snapshot in `<data_dir>/backups/` and prunes expired snapshots.
pub fn create_rolling_snapshot(data_dir: &Path, retention_days: u64) -> Result<PathBuf> {
    let backups_dir = data_dir.join("backups");
    fs::create_dir_all(&backups_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", backups_dir.display()))?;
    }

    let mut targets: Vec<&str> = ["docs", "config.toml", "reader"]
        .into_iter()
        .filter(|rel| data_dir.join(rel).exists())
        .collect();
    if targets.is_empty() {
        fs::create_dir_all(data_dir.join("docs"))?;
        targets.push("docs");
    }

    let ts = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut final_name = format!("kainote-snapshot-{ts}.tar.gz");
    if backups_dir.join(&final_name).exists() {
        let millis = Utc::now().timestamp_subsec_millis();
        final_name = format!("kainote-snapshot-{ts}-{millis:03}.tar.gz");
    }
    let final_path = backups_dir.join(&final_name);
    let nonce = &Uuid::new_v4().to_string()[..8];
    let tmp_path = backups_dir.join(format!(".tmp.{final_name}.{nonce}"));

    let tar_bin = if Path::new("/usr/bin/tar").exists() {
        "/usr/bin/tar"
    } else {
        "tar"
    };

    let tmp_path_str = tmp_path
        .to_str()
        .context("snapshot temporary path is not valid UTF-8")?;
    let data_dir_str = data_dir
        .to_str()
        .context("backup data_dir path is not valid UTF-8")?;
    let mut args = vec!["-czf", tmp_path_str, "-C", data_dir_str];
    args.extend_from_slice(&targets);
    let spec = crate::proc::ProcSpec {
        program: tar_bin,
        args: &args,
        cwd: None,
        clear_env: false,
        env: &[("COPYFILE_DISABLE", "1")],
    };
    let output = crate::proc::run(&spec, &[], Duration::from_secs(120), 1024 * 1024)
        .with_context(|| format!("failed to invoke `{tar_bin}` for backup snapshot"))?;

    if !output.success {
        // Best-effort cleanup of incomplete temporary snapshot archive.
        let _ = fs::remove_file(&tmp_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("tar snapshot failed: {}", stderr.trim());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", tmp_path.display()))?;
    }

    fs::rename(&tmp_path, &final_path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            final_path.display()
        )
    })?;

    prune_old_snapshots(&backups_dir, retention_days);
    Ok(final_path)
}

fn prune_old_snapshots(backups_dir: &Path, retention_days: u64) {
    let Ok(entries) = fs::read_dir(backups_dir) else {
        return;
    };
    let mut snapshots: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.starts_with(".tmp.") || !fname.ends_with(".tar.gz") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        snapshots.push((mtime, fname, path));
    }

    // Sort newest first; ALWAYS preserve index 0 (newest snapshot).
    snapshots.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let now = SystemTime::now();
    let max_age = Duration::from_secs(retention_days.saturating_mul(86_400));
    for (mtime, _, path) in snapshots.into_iter().skip(1) {
        if now.duration_since(mtime).unwrap_or(Duration::ZERO) > max_age {
            let _ = fs::remove_file(path);
        }
    }
}

/// Rotates `.log` files in `<data_dir>/logs/` and `<data_dir>/*.log` exceeding `max_bytes`
/// by copying to `<file>.1` and truncating in-place so open `launchd` stdout/stderr descriptors continue writing.
pub fn rotate_logs(data_dir: &Path, max_bytes: u64) -> Result<usize> {
    let mut rotated = 0usize;
    for dir in [data_dir.to_path_buf(), data_dir.join("logs")] {
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.ends_with(".log") {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.len() <= max_bytes {
                continue;
            }

            let rotated_path = dir.join(format!("{fname}.1"));
            fs::copy(&path, &rotated_path)
                .with_context(|| format!("failed to copy log to {}", rotated_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&rotated_path, fs::Permissions::from_mode(0o600));
            }
            let truncated = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .with_context(|| format!("failed to truncate log {}", path.display()))?;
            let _ = truncated.sync_all();
            rotated += 1;
        }
    }
    Ok(rotated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kainote_protocol::{AutosaveRequest, PushDocRequest, Rect, ReviewSubmission, StrokePoint};

    #[test]
    fn exports_sketchpad_svg_and_document_readme_idempotently() {
        let tmp = std::env::temp_dir().join(format!("kainote_vault_test_{}", Uuid::new_v4()));
        let data_dir = tmp.join("data");
        let vault_dir = tmp.join("vault");
        let store = Store::open(data_dir.clone()).unwrap();

        // 1. Create a Sketchpad with user stroke, AI stroke, highlighter stroke, and an InlineReply
        let sketch = store
            .push_doc(PushDocRequest {
                title: "Query Engine Diagram!".into(),
                category: DocCategory::Sketch,
                source: None,
                kind: DocKind::Sketch,
                content: String::new(),
                source_path: None,
                source_url: None,
                author: None,
            })
            .unwrap();

        let sketch_sub = ReviewSubmission {
            doc_id: sketch.id.clone(),
            strokes: vec![
                Stroke {
                    id: "u1".into(),
                    page: 0,
                    tool: ToolKind::Pen,
                    width: 4.0,
                    points: vec![
                        StrokePoint {
                            x: 120.0,
                            y: 180.0,
                            pressure: 0.8,
                        },
                        StrokePoint {
                            x: 420.0,
                            y: 300.0,
                            pressure: 0.9,
                        },
                    ],
                    timestamp_ms: 1,
                    author_is_ai: false,
                },
                Stroke {
                    id: "ai1".into(),
                    page: 0,
                    tool: ToolKind::Pen,
                    width: 3.5,
                    points: vec![
                        StrokePoint {
                            x: 500.0,
                            y: 220.0,
                            pressure: 0.8,
                        },
                        StrokePoint {
                            x: 780.0,
                            y: 340.0,
                            pressure: 0.8,
                        },
                    ],
                    timestamp_ms: 2,
                    author_is_ai: true,
                },
                Stroke {
                    id: "hl1".into(),
                    page: 0,
                    tool: ToolKind::Highlighter,
                    width: 18.0,
                    points: vec![
                        StrokePoint {
                            x: 100.0,
                            y: 400.0,
                            pressure: 0.5,
                        },
                        StrokePoint {
                            x: 600.0,
                            y: 400.0,
                            pressure: 0.5,
                        },
                    ],
                    timestamp_ms: 3,
                    author_is_ai: false,
                },
            ],
            stamps: Vec::new(),
            replies: vec![InlineReply {
                id: "r1".into(),
                page: 0,
                anchor_id: None,
                stroke_ids: vec!["u1".into()],
                placement: Rect::new(500, 360, 400, 120),
                handwriting_summary: Some("Should hash join spill?".into()),
                reply_text: "Yes, partition by Grace hash join.".into(),
                provider: "CLAUDE".into(),
                created_at: "2026-12-01T19:00:00Z".into(),
                thread: Vec::new(),
                highlights: Vec::new(),
            }],
            submitted_at: "2026-12-01T19:00:00Z".into(),
            device: None,
        };
        atomic_write(
            &store.doc_dir(&sketch.id).join("review_submission.json"),
            serde_json::to_string_pretty(&sketch_sub)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();

        let svg_path = export_doc_to_vault(&store, &vault_dir, &sketch.id).unwrap();
        assert!(svg_path.exists());
        let svg_raw = fs::read_to_string(&svg_path).unwrap();
        assert!(svg_raw.contains(r##"fill="#fafaf8""##));
        assert!(svg_raw.contains(r##"stroke="#161616""##));
        assert!(svg_raw.contains(r##"stroke="#1d4ed8""##));
        assert!(svg_raw.contains(r##"stroke="#9ca3af" opacity="0.45""##));

        let companion_md = svg_path.with_extension("md");
        assert!(companion_md.exists());
        let companion_raw = fs::read_to_string(&companion_md).unwrap();
        assert!(companion_raw.contains("Grace hash join"));

        // Re-exporting updates in-place without creating duplicate files
        let svg_path_2 = export_doc_to_vault(&store, &vault_dir, &sketch.id).unwrap();
        assert_eq!(svg_path, svg_path_2);

        // 2. Create a Markdown document with annotations, crops, and archive status
        let doc = store
            .push_doc(PushDocRequest {
                title: "MVCC Snapshot Isolation: Notes".into(),
                category: DocCategory::Reading,
                source: None,
                kind: DocKind::Markdown,
                content: "# MVCC Notes\n\nSnapshot isolation prevents lost updates when paired with first-committer-wins.\n".into(),
                source_path: None,
                source_url: Some("https://arxiv.org/abs/2401.00001".into()),
                author: Some("DB Group".into()),
            })
            .unwrap();
        store
            .autosave_doc(
                &doc.id,
                AutosaveRequest {
                    doc_id: doc.id.clone(),
                    strokes: vec![Stroke {
                        id: "ms1".into(),
                        page: 0,
                        tool: ToolKind::Pen,
                        width: 3.0,
                        points: vec![
                            StrokePoint {
                                x: 1000.0,
                                y: 200.0,
                                pressure: 0.8,
                            },
                            StrokePoint {
                                x: 1120.0,
                                y: 220.0,
                                pressure: 0.8,
                            },
                        ],
                        timestamp_ms: 10,
                        author_is_ai: false,
                    }],
                    stamps: Vec::new(),
                    updated_at_ms: 10,
                },
            )
            .unwrap();
        store.set_archived(&doc.id, true).unwrap();

        let src_crops = store.doc_dir(&doc.id).join("review_crops");
        fs::create_dir_all(&src_crops).unwrap();
        fs::write(src_crops.join("crop_01.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();

        let readme_path = export_doc_to_vault(&store, &vault_dir, &doc.id).unwrap();
        assert!(readme_path.exists());
        let readme = fs::read_to_string(&readme_path).unwrap();
        assert!(readme.starts_with("---\n"));
        assert!(readme.contains("archived: true"));
        assert!(readme.contains("status: archived"));
        assert!(readme.contains("https://arxiv.org/abs/2401.00001"));
        assert!(readme.contains("Snapshot isolation prevents lost updates"));
        assert!(readme.contains("## Annotations & AI Margin Replies"));
        assert!(readme_path
            .parent()
            .unwrap()
            .join("review_crops/crop_01.png")
            .exists());

        let synced = sync_vault(&store, &vault_dir).unwrap();
        assert_eq!(synced, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rolling_snapshot_excludes_transient_dirs_and_prunes_keeping_newest() {
        let tmp = std::env::temp_dir().join(format!("kainote_snap_test_{}", Uuid::new_v4()));
        fs::create_dir_all(tmp.join("docs/doc1")).unwrap();
        fs::write(tmp.join("docs/doc1/manifest.json"), b"{}").unwrap();
        fs::write(tmp.join("config.toml"), b"auth_token = \"secret\"\n").unwrap();
        fs::create_dir_all(tmp.join("reader")).unwrap();
        fs::write(tmp.join("reader/state.json"), b"{}").unwrap();
        fs::create_dir_all(tmp.join("sketch_tasks")).unwrap();
        fs::write(tmp.join("sketch_tasks/huge_tmp.png"), b"exclude-me").unwrap();

        // Seed two expired snapshots in backups/
        let backups_dir = tmp.join("backups");
        fs::create_dir_all(&backups_dir).unwrap();
        let old_snap = backups_dir.join("kainote-snapshot-20200101-000000.tar.gz");
        fs::write(&old_snap, b"old").unwrap();
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 86_400);
        fs::File::options()
            .write(true)
            .open(&old_snap)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(ten_days_ago))
            .unwrap();

        let snap_path = create_rolling_snapshot(&tmp, 7).unwrap();
        assert!(snap_path.exists());
        assert!(
            !old_snap.exists(),
            "expired older snapshot should be pruned"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&backups_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Verify tar contents include docs & config.toml, and exclude sketch_tasks & backups
        let tar_bin = if Path::new("/usr/bin/tar").exists() {
            "/usr/bin/tar"
        } else {
            "tar"
        };
        let snap_path_str = snap_path.to_str().unwrap();
        let list_spec = crate::proc::ProcSpec {
            program: tar_bin,
            args: &["-tzf", snap_path_str],
            cwd: None,
            clear_env: false,
            env: &[],
        };
        let list_out =
            crate::proc::run(&list_spec, &[], Duration::from_secs(15), 1024 * 1024).unwrap();
        assert!(list_out.success);
        let listing = String::from_utf8_lossy(&list_out.stdout);
        assert!(listing.contains("config.toml"));
        assert!(listing.contains("docs/"));
        assert!(listing.contains("reader/"));
        assert!(!listing.contains("sketch_tasks"));
        assert!(!listing.contains("backups"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rotate_logs_copies_and_truncates_in_place() {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!("kainote_log_test_{}", Uuid::new_v4()));
        let logs_dir = tmp.join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        let log_path = logs_dir.join("daemon.log");
        // Keep an open append descriptor (simulating launchd stdout/stderr)
        let mut open_fd = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        open_fd.write_all(&vec![b'A'; 2048]).unwrap();
        open_fd.flush().unwrap();

        let small_log = logs_dir.join("small.log");
        fs::write(&small_log, b"tiny").unwrap();

        let count = rotate_logs(&tmp, 1024).unwrap();
        assert_eq!(count, 1);

        let rotated = logs_dir.join("daemon.log.1");
        assert!(rotated.exists());
        assert_eq!(fs::metadata(&rotated).unwrap().len(), 2048);
        assert_eq!(fs::metadata(&log_path).unwrap().len(), 0);

        // Open fd continues appending to the same truncated file.
        open_fd.write_all(b"post-rotate line\n").unwrap();
        open_fd.flush().unwrap();
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "post-rotate line\n");

        let _ = fs::remove_dir_all(&tmp);
    }
}

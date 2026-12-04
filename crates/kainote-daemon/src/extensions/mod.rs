use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kainote_protocol::auth::is_safe_id;
use kainote_protocol::{
    AppInkResponse, AppSessionResponse, AppSummary, Stroke, ToolKind, DISPLAY_HEIGHT, DISPLAY_WIDTH,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ink::{
    arrow_mapped, circle_mapped, line_mapped, polyline_mapped, rect_mapped, text_mapped,
};
use crate::proc::{self, ProcSpec};
use crate::store::atomic_write;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_EXTENSION_TIMEOUT: Duration = Duration::from_secs(3);
pub const MAX_EXTENSION_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_STDOUT_BYTES: usize = 1024 * 1024;
pub const MAX_DRAW_PRIMITIVES: usize = 2_000;

const PAGE_W: f32 = DISPLAY_WIDTH as f32;
const PAGE_H: f32 = DISPLAY_HEIGHT as f32;
const DEFAULT_STROKE_WIDTH: f32 = 4.0;
const MAX_TEXT_CHARS: usize = 512;
const MAX_POLYLINE_POINTS: usize = 512;
const MAX_STATUS_CHARS: usize = 160;

fn default_text_size() -> f64 {
    36.0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionsConfig {
    pub disabled: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub id: String,
    pub name: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub timeout: Option<String>,
}

impl ExtensionManifest {
    pub fn load_from_dir(dir: &Path, expected_id: Option<&str>) -> Result<(Self, Duration)> {
        let manifest_path = dir.join("extension.toml");
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let manifest: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        let timeout = manifest.validate(expected_id)?;
        Ok((manifest, timeout))
    }

    pub fn validate(&self, expected_id: Option<&str>) -> Result<Duration> {
        if !is_safe_id(&self.id) {
            bail!("invalid extension id `{}`", self.id);
        }
        if let Some(dir_id) = expected_id {
            if self.id != dir_id {
                bail!(
                    "extension.toml id `{}` does not match directory `{dir_id}`",
                    self.id
                );
            }
        }
        if self.name.trim().is_empty() {
            bail!("extension `{}` has an empty name", self.id);
        }
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            bail!("extension `{}` has an empty command", self.id);
        }
        parse_timeout(self.timeout.as_deref())
    }
}

/// Parses an `extension.toml` duration string (e.g. `"3s"`, `"500ms"`, `"1.5s"`),
/// defaulting to `3s` and clamping values above `10s` down to `MAX_EXTENSION_TIMEOUT` (`10s`).
pub fn parse_timeout(raw: Option<&str>) -> Result<Duration> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_EXTENSION_TIMEOUT);
    };
    let parsed = if let Some(ms_str) = s.strip_suffix("ms") {
        let ms: u64 = ms_str
            .trim()
            .parse()
            .with_context(|| format!("invalid timeout `{s}`"))?;
        if ms == 0 {
            bail!("extension timeout must be > 0 (`{s}`)");
        }
        Duration::from_millis(ms)
    } else if let Some(sec_str) = s.strip_suffix('s') {
        let secs: f64 = sec_str
            .trim()
            .parse()
            .with_context(|| format!("invalid timeout `{s}`"))?;
        if !secs.is_finite() || secs <= 0.0 {
            bail!("extension timeout must be > 0 (`{s}`)");
        }
        Duration::from_secs_f64(secs.min(MAX_EXTENSION_TIMEOUT.as_secs_f64()))
    } else {
        let secs: u64 = s
            .parse()
            .with_context(|| format!("invalid timeout `{s}`"))?;
        if secs == 0 {
            bail!("extension timeout must be > 0 (`{s}`)");
        }
        Duration::from_secs(secs)
    };
    Ok(parsed.min(MAX_EXTENSION_TIMEOUT))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionEvent {
    Open,
    Ink,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InkStroke {
    pub points: Vec<[f32; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionRequest {
    pub v: u32,
    pub event: ExtensionEvent,
    pub state: Value,
    pub page: PageDimensions,
    pub ink: Vec<InkStroke>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawText {
    pub x: f64,
    pub y: f64,
    #[serde(default = "default_text_size")]
    pub size: f64,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrawPrimitive {
    Line([f64; 4]),
    Circle([f64; 3]),
    Rect([f64; 4]),
    Text(DrawText),
    Polyline(Vec<[f64; 2]>),
    Arrow([f64; 4]),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionResponse {
    #[serde(default)]
    pub state: Value,
    #[serde(default)]
    pub clear: bool,
    pub draw: Vec<DrawPrimitive>,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAppSession {
    state: Value,
    strokes: Vec<Stroke>,
    status: String,
}

enum InvokeOutcome {
    Success {
        state: Value,
        clear: bool,
        ai_strokes: Vec<Stroke>,
        status: String,
    },
    ExtensionError {
        status: String,
    },
}

#[derive(Clone)]
pub struct ExtensionRunner {
    extensions_dir: PathBuf,
    apps_dir: PathBuf,
    locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl ExtensionRunner {
    pub fn new(data_dir: &Path) -> Self {
        Self::with_dirs(data_dir.join("extensions"), data_dir.join("apps"))
    }

    pub fn with_dirs(extensions_dir: PathBuf, apps_dir: PathBuf) -> Self {
        Self {
            extensions_dir,
            apps_dir,
            locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn app_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn session_path(&self, id: &str) -> PathBuf {
        self.apps_dir.join(format!("{id}.json"))
    }

    fn load_session(&self, id: &str) -> Option<PersistedAppSession> {
        let path = self.session_path(id);
        let bytes = fs::read(&path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save_session(&self, id: &str, session: &PersistedAppSession) -> Result<()> {
        let path = self.session_path(id);
        let json = serde_json::to_vec_pretty(session)?;
        atomic_write(&path, &json)
    }

    fn resolve_enabled_extension(
        &self,
        id: &str,
        disabled: &[String],
    ) -> Result<(PathBuf, ExtensionManifest, Duration)> {
        if !is_safe_id(id) {
            bail!("invalid extension id `{id}`");
        }
        if is_disabled(id, disabled) {
            bail!("extension `{id}` is disabled");
        }
        let ext_dir = self.extensions_dir.join(id);
        if !ext_dir.is_dir() {
            bail!("unknown extension `{id}`");
        }
        let (manifest, timeout) = ExtensionManifest::load_from_dir(&ext_dir, Some(id))?;
        Ok((ext_dir, manifest, timeout))
    }

    /// Lists all valid, enabled extensions installed under `<data_dir>/extensions/*/extension.toml`.
    pub fn list_apps(&self, disabled: &[String]) -> Result<Vec<AppSummary>> {
        if !self.extensions_dir.exists() {
            return Ok(Vec::new());
        }
        let mut apps = Vec::new();
        let entries = fs::read_dir(&self.extensions_dir)
            .with_context(|| format!("failed reading {}", self.extensions_dir.display()))?;

        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if dir_name.starts_with('.') || !is_safe_id(dir_name) || is_disabled(dir_name, disabled)
            {
                continue;
            }
            match ExtensionManifest::load_from_dir(&path, Some(dir_name)) {
                Ok((manifest, _)) => apps.push(AppSummary {
                    id: manifest.id,
                    name: manifest.name,
                }),
                Err(err) => {
                    eprintln!(
                        "[extensions] skipping `{}`: {err:#}",
                        path.join("extension.toml").display()
                    );
                }
            }
        }

        apps.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(apps)
    }

    /// Opens an extension session: returns persisted `{ strokes, status }` if `<data_dir>/apps/<id>.json`
    /// already exists, otherwise runs `event = "open"` and persists the initial session.
    pub fn open(&self, id: &str, disabled: &[String]) -> Result<AppSessionResponse> {
        let (ext_dir, manifest, timeout) = self.resolve_enabled_extension(id, disabled)?;
        let lock = self.app_lock(id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = self.load_session(id) {
            return Ok(AppSessionResponse {
                strokes: existing.strokes,
                status: existing.status,
            });
        }

        match invoke_extension(
            &ext_dir,
            &manifest,
            timeout,
            ExtensionEvent::Open,
            Value::Null,
            Vec::new(),
        ) {
            InvokeOutcome::Success {
                state,
                ai_strokes,
                status,
                ..
            } => {
                let session = PersistedAppSession {
                    state,
                    strokes: ai_strokes.clone(),
                    status: status.clone(),
                };
                self.save_session(id, &session)?;
                Ok(AppSessionResponse {
                    strokes: ai_strokes,
                    status,
                })
            }
            InvokeOutcome::ExtensionError { status } => Ok(AppSessionResponse {
                strokes: Vec::new(),
                status,
            }),
        }
    }

    /// Sends new user strokes (`event = "ink"`) with the stored `state` to the extension and
    /// atomically persists the updated session on success.
    pub fn ink(
        &self,
        id: &str,
        user_strokes: Vec<Stroke>,
        disabled: &[String],
    ) -> Result<AppInkResponse> {
        let (ext_dir, manifest, timeout) = self.resolve_enabled_extension(id, disabled)?;
        let lock = self.app_lock(id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        let (prev_state, prev_strokes) = match self.load_session(id) {
            Some(s) => (s.state, s.strokes),
            None => (Value::Null, Vec::new()),
        };

        let req_ink = strokes_to_protocol_ink(&user_strokes);
        match invoke_extension(
            &ext_dir,
            &manifest,
            timeout,
            ExtensionEvent::Ink,
            prev_state,
            req_ink,
        ) {
            InvokeOutcome::Success {
                state,
                clear,
                ai_strokes,
                status,
            } => {
                let next_strokes = if clear {
                    ai_strokes.clone()
                } else {
                    let mut combined = prev_strokes;
                    combined.extend(user_strokes);
                    combined.extend(ai_strokes.clone());
                    combined
                };
                let session = PersistedAppSession {
                    state,
                    strokes: next_strokes,
                    status: status.clone(),
                };
                self.save_session(id, &session)?;
                Ok(AppInkResponse {
                    strokes_to_add: ai_strokes,
                    clear,
                    status,
                })
            }
            InvokeOutcome::ExtensionError { status } => Ok(AppInkResponse {
                strokes_to_add: Vec::new(),
                clear: false,
                status,
            }),
        }
    }

    /// Resets an extension session (`event = "reset"`, `state = null`, `ink = []`) and replaces
    /// `<data_dir>/apps/<id>.json` when the extension succeeds.
    pub fn reset(&self, id: &str, disabled: &[String]) -> Result<AppSessionResponse> {
        let (ext_dir, manifest, timeout) = self.resolve_enabled_extension(id, disabled)?;
        let lock = self.app_lock(id);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        match invoke_extension(
            &ext_dir,
            &manifest,
            timeout,
            ExtensionEvent::Reset,
            Value::Null,
            Vec::new(),
        ) {
            InvokeOutcome::Success {
                state,
                ai_strokes,
                status,
                ..
            } => {
                let session = PersistedAppSession {
                    state,
                    strokes: ai_strokes.clone(),
                    status: status.clone(),
                };
                self.save_session(id, &session)?;
                Ok(AppSessionResponse {
                    strokes: ai_strokes,
                    status,
                })
            }
            InvokeOutcome::ExtensionError { status } => {
                let preserved = self.load_session(id).map(|s| s.strokes).unwrap_or_default();
                Ok(AppSessionResponse {
                    strokes: preserved,
                    status,
                })
            }
        }
    }
}

fn is_disabled(id: &str, disabled: &[String]) -> bool {
    disabled.iter().any(|d| d.trim() == id)
}

fn strokes_to_protocol_ink(strokes: &[Stroke]) -> Vec<InkStroke> {
    strokes
        .iter()
        .filter(|s| s.tool != ToolKind::Eraser && !s.points.is_empty())
        .map(|s| InkStroke {
            points: s.points.iter().map(|p| [p.x, p.y]).collect(),
        })
        .collect()
}

fn invoke_extension(
    ext_dir: &Path,
    manifest: &ExtensionManifest,
    timeout: Duration,
    event: ExtensionEvent,
    state: Value,
    ink: Vec<InkStroke>,
) -> InvokeOutcome {
    let req = ExtensionRequest {
        v: PROTOCOL_VERSION,
        event,
        state,
        page: PageDimensions {
            width: DISPLAY_WIDTH,
            height: DISPLAY_HEIGHT,
        },
        ink,
    };
    let stdin_bytes = match serde_json::to_vec(&req) {
        Ok(b) => b,
        Err(err) => {
            return InvokeOutcome::ExtensionError {
                status: sanitize_status(&format!("Failed encoding request: {err}")),
            };
        }
    };

    let program = manifest.command[0].as_str();
    let args: Vec<&str> = manifest.command[1..].iter().map(String::as_str).collect();
    let home_val = std::env::var("HOME").ok();
    let path_val = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let mut env_pairs: Vec<(&str, &str)> = Vec::with_capacity(2);
    if let Some(ref home) = home_val {
        env_pairs.push(("HOME", home.as_str()));
    }
    env_pairs.push(("PATH", path_val.as_str()));

    let spec = ProcSpec {
        program,
        args: &args,
        cwd: Some(ext_dir),
        clear_env: true,
        env: &env_pairs,
    };

    let proc_out = match proc::run(&spec, &stdin_bytes, timeout, MAX_STDOUT_BYTES) {
        Ok(out) => out,
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.contains("timed out") {
                format!("Extension timed out ({})", format_duration_short(timeout))
            } else if msg.contains("stdout exceeded") {
                "Extension output exceeded 1 MiB".to_string()
            } else {
                sanitize_status(&format!("Extension failed: {err}"))
            };
            return InvokeOutcome::ExtensionError { status };
        }
    };

    if !proc_out.success {
        let tail = stderr_tail(&proc_out.stderr);
        let status = if !tail.is_empty() {
            tail
        } else {
            let code_desc = proc_out
                .code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string());
            format!("Extension exited with status {code_desc}")
        };
        return InvokeOutcome::ExtensionError { status };
    }

    let resp: ExtensionResponse = match serde_json::from_slice(&proc_out.stdout) {
        Ok(r) => r,
        Err(parse_err) => {
            let tail = stderr_tail(&proc_out.stderr);
            let status = if !tail.is_empty() {
                tail
            } else {
                sanitize_status(&format!("Invalid JSON response: {parse_err}"))
            };
            return InvokeOutcome::ExtensionError { status };
        }
    };

    if resp.draw.len() > MAX_DRAW_PRIMITIVES {
        let tail = stderr_tail(&proc_out.stderr);
        let status = if !tail.is_empty() {
            tail
        } else {
            format!(
                "Extension draw limit exceeded ({} > {MAX_DRAW_PRIMITIVES})",
                resp.draw.len()
            )
        };
        return InvokeOutcome::ExtensionError { status };
    }

    let ai_strokes = draw_primitives_to_strokes(&resp.draw);
    InvokeOutcome::Success {
        state: resp.state,
        clear: resp.clear,
        ai_strokes,
        status: sanitize_status(&resp.status),
    }
}

/// Converts Protocol v1 `draw` primitives into AI-authored `Stroke`s while clamping all
/// input parameters and output stroke coordinates strictly within `(0.0..=1404.0, 0.0..=1872.0)`.
pub fn draw_primitives_to_strokes(ops: &[DrawPrimitive]) -> Vec<Stroke> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            DrawPrimitive::Line([x1, y1, x2, y2]) => {
                out.push(line_mapped(
                    clamp_x(*x1),
                    clamp_y(*y1),
                    clamp_x(*x2),
                    clamp_y(*y2),
                    DEFAULT_STROKE_WIDTH,
                    clamp_page_pt,
                ));
            }
            DrawPrimitive::Circle([cx, cy, r]) => {
                let rad = if !r.is_finite() || *r < 0.0 {
                    0.0
                } else {
                    (*r).min(PAGE_H as f64) as f32
                };
                out.push(circle_mapped(
                    clamp_x(*cx),
                    clamp_y(*cy),
                    rad,
                    DEFAULT_STROKE_WIDTH,
                    clamp_page_pt,
                ));
            }
            DrawPrimitive::Rect([x, y, w, h]) => {
                let x0 = clamp_x(*x);
                let y0 = clamp_y(*y);
                let x1 = clamp_x(*x + *w);
                let y1 = clamp_y(*y + *h);
                let rx = x0.min(x1);
                let ry = y0.min(y1);
                let rw = (x1 - x0).abs();
                let rh = (y1 - y0).abs();
                out.push(rect_mapped(
                    rx,
                    ry,
                    rw,
                    rh,
                    DEFAULT_STROKE_WIDTH,
                    clamp_page_pt,
                ));
            }
            DrawPrimitive::Text(DrawText { x, y, size, value }) => {
                let tx = clamp_x(*x);
                let ty = clamp_y(*y);
                let sz = if !size.is_finite() {
                    36.0
                } else {
                    (*size).clamp(10.0, 200.0) as f32
                };
                let width = (sz * 0.11).clamp(2.2, 6.5);
                let truncated: String = value.chars().take(MAX_TEXT_CHARS).collect();
                out.extend(text_mapped(tx, ty, &truncated, sz, width, clamp_page_pt));
            }
            DrawPrimitive::Polyline(pts) => {
                if pts.len() >= 2 {
                    let clamped: Vec<(f32, f32)> = pts
                        .iter()
                        .take(MAX_POLYLINE_POINTS)
                        .map(|p| (clamp_x(p[0]), clamp_y(p[1])))
                        .collect();
                    out.push(polyline_mapped(
                        &clamped,
                        false,
                        false,
                        DEFAULT_STROKE_WIDTH,
                        clamp_page_pt,
                    ));
                }
            }
            DrawPrimitive::Arrow([x1, y1, x2, y2]) => {
                out.extend(arrow_mapped(
                    clamp_x(*x1),
                    clamp_y(*y1),
                    clamp_x(*x2),
                    clamp_y(*y2),
                    DEFAULT_STROKE_WIDTH,
                    clamp_page_pt,
                ));
            }
        }
    }
    out
}

fn clamp_x(v: f64) -> f32 {
    if v.is_nan() {
        0.0
    } else if !v.is_finite() {
        if v.is_sign_positive() {
            PAGE_W
        } else {
            0.0
        }
    } else {
        v.clamp(0.0, PAGE_W as f64) as f32
    }
}

fn clamp_y(v: f64) -> f32 {
    if v.is_nan() {
        0.0
    } else if !v.is_finite() {
        if v.is_sign_positive() {
            PAGE_H
        } else {
            0.0
        }
    } else {
        v.clamp(0.0, PAGE_H as f64) as f32
    }
}

fn clamp_page_pt(x: f32, y: f32) -> (f32, f32) {
    let cx = if x.is_nan() {
        0.0
    } else {
        x.clamp(0.0, PAGE_W)
    };
    let cy = if y.is_nan() {
        0.0
    } else {
        y.clamp(0.0, PAGE_H)
    };
    (cx, cy)
}

fn stderr_tail(stderr: &[u8]) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let last_line = raw
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    sanitize_status(last_line)
}

fn sanitize_status(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_STATUS_CHARS {
        collapsed
    } else {
        let mut truncated: String = collapsed.chars().take(MAX_STATUS_CHARS - 1).collect();
        truncated.push('…');
        truncated
    }
}

fn format_duration_short(d: Duration) -> String {
    let ms = d.as_millis();
    if ms >= 1000 && ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use kainote_protocol::StrokePoint;
    use uuid::Uuid;

    use super::*;

    fn fixture_extensions_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kainote_ext_{prefix}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_user_stroke(id: &str, x: f32, y: f32) -> Stroke {
        Stroke {
            id: id.to_string(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.5,
            points: vec![
                StrokePoint {
                    x,
                    y,
                    pressure: 0.8,
                },
                StrokePoint {
                    x: x + 10.0,
                    y: y + 10.0,
                    pressure: 0.8,
                },
            ],
            timestamp_ms: 42,
            author_is_ai: false,
        }
    }

    fn make_sentinel_stroke(code: f32) -> Stroke {
        Stroke {
            id: format!("sentinel_{code}"),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.5,
            points: vec![StrokePoint {
                x: -999.0,
                y: code,
                pressure: 0.8,
            }],
            timestamp_ms: 99,
            author_is_ai: false,
        }
    }

    #[test]
    fn timeout_parsing_defaults_clamps_above_10s_and_rejects_invalid() {
        assert_eq!(parse_timeout(None).unwrap(), Duration::from_secs(3));
        assert_eq!(parse_timeout(Some("  ")).unwrap(), Duration::from_secs(3));
        assert_eq!(
            parse_timeout(Some("250ms")).unwrap(),
            Duration::from_millis(250)
        );
        assert_eq!(
            parse_timeout(Some("2.5s")).unwrap(),
            Duration::from_millis(2500)
        );
        assert_eq!(parse_timeout(Some("10s")).unwrap(), Duration::from_secs(10));
        // > 10s clamped to 10s
        assert_eq!(parse_timeout(Some("25s")).unwrap(), Duration::from_secs(10));
        assert_eq!(
            parse_timeout(Some("60000ms")).unwrap(),
            Duration::from_secs(10)
        );

        assert!(parse_timeout(Some("0s")).is_err());
        assert!(parse_timeout(Some("0ms")).is_err());
        assert!(parse_timeout(Some("-3s")).is_err());
        assert!(parse_timeout(Some("bogus")).is_err());
    }

    #[test]
    fn lists_apps_and_enforces_disabled_list() {
        let apps_dir = temp_test_dir("list");
        let runner = ExtensionRunner::with_dirs(fixture_extensions_dir(), apps_dir.clone());

        let listed = runner.list_apps(&[]).unwrap();
        assert_eq!(
            listed,
            vec![AppSummary {
                id: "echo-extension".to_string(),
                name: "Echo Fixture".to_string(),
            }]
        );

        let disabled = vec!["echo-extension".to_string()];
        assert!(runner.list_apps(&disabled).unwrap().is_empty());

        assert!(runner.open("echo-extension", &disabled).is_err());
        assert!(runner.ink("echo-extension", vec![], &disabled).is_err());
        assert!(runner.reset("echo-extension", &disabled).is_err());
        assert!(runner.open("../bad", &[]).is_err());

        let _ = fs::remove_dir_all(&apps_dir);
    }

    #[test]
    fn session_open_resume_ink_clear_and_reset_roundtrip() {
        let apps_dir = temp_test_dir("roundtrip");
        let runner = ExtensionRunner::with_dirs(fixture_extensions_dir(), apps_dir.clone());

        // 1. First open runs `event: "open"` and saves `<apps_dir>/echo-extension.json`.
        let opened = runner.open("echo-extension", &[]).unwrap();
        assert_eq!(opened.status, "ready:0");
        assert!(!opened.strokes.is_empty());
        assert!(opened.strokes.iter().all(|s| s.author_is_ai));
        let initial_stroke_count = opened.strokes.len();

        // 2. First ink (`clear: false`) advances state turn 0 -> 1 and appends user + AI strokes.
        let user_s1 = make_user_stroke("u1", 400.0, 500.0);
        let ink1 = runner.ink("echo-extension", vec![user_s1], &[]).unwrap();
        assert!(!ink1.clear);
        assert_eq!(ink1.status, "turn:1");
        assert_eq!(ink1.strokes_to_add.len(), 2);

        // 3. Re-opening resumes right where we left off without resetting turn!
        let resumed = runner.open("echo-extension", &[]).unwrap();
        assert_eq!(resumed.status, "turn:1");
        assert_eq!(
            resumed.strokes.len(),
            initial_stroke_count + 1 + ink1.strokes_to_add.len()
        );

        // 4. Second ink proves opaque JSON `state` (`{"turn":1}`) was handed back -> `turn:2`.
        let ink2 = runner
            .ink(
                "echo-extension",
                vec![make_user_stroke("u2", 600.0, 700.0)],
                &[],
            )
            .unwrap();
        assert_eq!(ink2.status, "turn:2");

        // 5. Ink with `clear: true` (sentinel 7) replaces persisted strokes with only new AI strokes.
        let ink_clear = runner
            .ink("echo-extension", vec![make_sentinel_stroke(7.0)], &[])
            .unwrap();
        assert!(ink_clear.clear);
        assert_eq!(ink_clear.status, "cleared:3");
        assert_eq!(ink_clear.strokes_to_add.len(), 1);
        let after_clear = runner.open("echo-extension", &[]).unwrap();
        assert_eq!(after_clear.strokes.len(), 1);
        assert_eq!(after_clear.status, "cleared:3");

        // 6. Reset clears state back to `reset:0`.
        let reset = runner.reset("echo-extension", &[]).unwrap();
        assert_eq!(reset.status, "reset:0");
        assert!(!reset.strokes.is_empty());
        let after_reset = runner.open("echo-extension", &[]).unwrap();
        assert_eq!(after_reset.status, "reset:0");

        let _ = fs::remove_dir_all(&apps_dir);
    }

    #[test]
    fn bad_json_nonzero_exit_stdout_overflow_and_draw_cap_preserve_session() {
        let apps_dir = temp_test_dir("faults");
        let runner = ExtensionRunner::with_dirs(fixture_extensions_dir(), apps_dir.clone());

        runner.open("echo-extension", &[]).unwrap();
        runner
            .ink(
                "echo-extension",
                vec![make_user_stroke("u1", 300.0, 400.0)],
                &[],
            )
            .unwrap();
        let snapshot_before = fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap();

        // 1. Bad JSON -> surfaces concise parse error, session untouched.
        let bad_json = runner
            .ink("echo-extension", vec![make_sentinel_stroke(3.0)], &[])
            .unwrap();
        assert!(bad_json.strokes_to_add.is_empty());
        assert!(!bad_json.clear);
        assert!(
            bad_json.status.contains("Invalid JSON"),
            "unexpected status: {}",
            bad_json.status
        );
        assert_eq!(
            fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap(),
            snapshot_before
        );

        // 2. Non-zero exit -> surfaces stderr tail (`fatal: boom in echo-ext`), session untouched.
        let nonzero = runner
            .ink("echo-extension", vec![make_sentinel_stroke(4.0)], &[])
            .unwrap();
        assert!(nonzero.strokes_to_add.is_empty());
        assert_eq!(nonzero.status, "fatal: boom in echo-ext");
        assert_eq!(
            fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap(),
            snapshot_before
        );

        // 3. > 1 MiB stdout -> killed & surfaces 1 MiB limit status, session untouched.
        let overflow = runner
            .ink("echo-extension", vec![make_sentinel_stroke(2.0)], &[])
            .unwrap();
        assert!(overflow.strokes_to_add.is_empty());
        assert_eq!(overflow.status, "Extension output exceeded 1 MiB");
        assert_eq!(
            fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap(),
            snapshot_before
        );

        // 4. > 2,000 draw primitives -> rejected with limit status, session untouched.
        let draw_cap = runner
            .ink("echo-extension", vec![make_sentinel_stroke(6.0)], &[])
            .unwrap();
        assert!(draw_cap.strokes_to_add.is_empty());
        assert!(
            draw_cap.status.contains("2005 > 2000"),
            "unexpected status: {}",
            draw_cap.status
        );
        assert_eq!(
            fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap(),
            snapshot_before
        );

        // 5. Subsequent valid move still continues from preserved `turn:1` -> `turn:2`!
        let next_valid = runner
            .ink(
                "echo-extension",
                vec![make_user_stroke("u2", 500.0, 600.0)],
                &[],
            )
            .unwrap();
        assert_eq!(next_valid.status, "turn:2");

        let _ = fs::remove_dir_all(&apps_dir);
    }

    #[test]
    fn kills_timed_out_extension_process_group_without_corrupting_session() {
        let work_dir = temp_test_dir("timeout");
        let ext_root = work_dir.join("extensions");
        let ext_dir = ext_root.join("echo-extension");
        let apps_dir = work_dir.join("apps");
        fs::create_dir_all(&ext_dir).unwrap();

        let src_script = fixture_extensions_dir().join("echo-extension/echo-ext");
        let dst_script = ext_dir.join("echo-ext");
        fs::copy(&src_script, &dst_script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dst_script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(
            ext_dir.join("extension.toml"),
            "id = \"echo-extension\"\nname = \"Fast Timeout Echo\"\ncommand = [\"sh\", \"./echo-ext\"]\ntimeout = \"3s\"\n",
        )
        .unwrap();

        let runner = ExtensionRunner::with_dirs(ext_root, apps_dir.clone());
        let opened = runner.open("echo-extension", &[]).unwrap();
        assert_eq!(opened.status, "ready:0");
        let saved_before = fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap();

        // Tighten timeout to 100ms before triggering the 30s hang sentinel.
        fs::write(
            ext_dir.join("extension.toml"),
            "id = \"echo-extension\"\nname = \"Fast Timeout Echo\"\ncommand = [\"sh\", \"./echo-ext\"]\ntimeout = \"100ms\"\n",
        )
        .unwrap();

        let start = Instant::now();
        let timed_out = runner
            .ink("echo-extension", vec![make_sentinel_stroke(1.0)], &[])
            .unwrap();
        let elapsed = start.elapsed();

        assert!(timed_out.strokes_to_add.is_empty());
        assert_eq!(timed_out.status, "Extension timed out (100ms)");
        assert!(
            elapsed < Duration::from_millis(1000),
            "timeout kill took too long: {elapsed:?}"
        );
        assert_eq!(
            fs::read_to_string(apps_dir.join("echo-extension.json")).unwrap(),
            saved_before
        );

        let _ = fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn clamps_all_out_of_bounds_coordinates_to_page_and_strips_env_secrets() {
        let apps_dir = temp_test_dir("clamp_env");
        let runner = ExtensionRunner::with_dirs(fixture_extensions_dir(), apps_dir.clone());
        runner.open("echo-extension", &[]).unwrap();

        let clamped = runner
            .ink("echo-extension", vec![make_sentinel_stroke(5.0)], &[])
            .unwrap();
        assert_eq!(clamped.status, "clamped:1");
        assert!(!clamped.strokes_to_add.is_empty());
        for stroke in &clamped.strokes_to_add {
            assert!(stroke.author_is_ai);
            assert!(!stroke.points.is_empty());
            for pt in &stroke.points {
                assert!(
                    (0.0..=PAGE_W).contains(&pt.x),
                    "x={} out of 0..={PAGE_W}",
                    pt.x
                );
                assert!(
                    (0.0..=PAGE_H).contains(&pt.y),
                    "y={} out of 0..={PAGE_H}",
                    pt.y
                );
            }
        }

        // Verify env clearing: parent process has CARGO_MANIFEST_DIR set by cargo, while child only sees HOME and PATH.
        assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
        let env_check = runner
            .ink("echo-extension", vec![make_sentinel_stroke(8.0)], &[])
            .unwrap();
        assert_eq!(env_check.status, "env:home=yes,path=yes,leak=none");

        let _ = fs::remove_dir_all(&apps_dir);
    }
}

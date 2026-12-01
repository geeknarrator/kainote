use std::io::{Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kainote_protocol::{
    AskInlineRequest, AskInlineResponse, AutosaveRequest, DocCategory, DocKind, DocManifest,
    DocSummary, FeedRefreshResult, InlineReply, PushDocRequest, PushDocResponse, ReviewExport,
    ReviewSubmission, SketchAskRequest, SketchAskResponse, SketchTaskStatus, Stroke,
    DISPLAY_HEIGHT, DISPLAY_WIDTH,
};

/// Zero-dependency pure-Rust HTTP/1.1 client for communicating with `kainote-daemon`.
/// Keeps the ARMv7 musl reMarkable 1 binary tiny and completely free of TLS/C cross-compile deps.
#[derive(Clone)]
pub struct DaemonClient {
    host_port: String,
    token: Option<String>,
}

impl DaemonClient {
    pub fn new(base_url: &str, token: Option<String>) -> Self {
        let stripped = base_url
            .trim()
            .trim_start_matches("http://")
            .trim_start_matches("https://")
            .trim_end_matches('/');
        let host_port = if stripped.contains(':') {
            stripped.to_string()
        } else {
            format!("{stripped}:8787")
        };
        Self { host_port, token }
    }

    #[allow(dead_code)]
    pub fn display_url(&self) -> String {
        format!("http://{}", self.host_port)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<(u16, Vec<u8>)> {
        let addr = self
            .host_port
            .to_socket_addrs()
            .with_context(|| format!("invalid daemon address {}", self.host_port))?
            .next()
            .with_context(|| format!("could not resolve daemon address {}", self.host_port))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(2000))
            .with_context(|| format!("failed to connect to daemon at {}", self.host_port))?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;

        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.host_port
        );
        if let Some(tok) = &self.token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if let Some(b) = body {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes())?;
        if let Some(b) = body {
            stream.write_all(b)?;
        }
        stream.flush()?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;

        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .context("malformed HTTP response from daemon")?;
        let header_str = String::from_utf8_lossy(&raw[..header_end]);
        let status_code = header_str
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .context("missing HTTP status code")?;
        let resp_body = raw[header_end + 4..].to_vec();
        Ok((status_code, resp_body))
    }

    pub fn list_docs(&self) -> Result<Vec<DocSummary>> {
        let (status, body) = self.request("GET", "/docs", None, 15)?;
        if status != 200 {
            bail!("GET /docs returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn refresh_feeds(&self) -> Result<FeedRefreshResult> {
        let (status, body) = self.request("POST", "/feeds/refresh", Some(b"{}"), 60)?;
        if status != 200 {
            bail!(
                "POST /feeds/refresh returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn get_manifest(&self, doc_id: &str) -> Result<DocManifest> {
        let cache_dir = std::path::Path::new("/tmp/kainote_pages");
        let cache_file = cache_dir.join(format!("{doc_id}_manifest.json"));
        if let Ok(raw) = std::fs::read(&cache_file) {
            if let Ok(manifest) = serde_json::from_slice::<DocManifest>(&raw) {
                return Ok(manifest);
            }
        }
        let (status, body) = self.request("GET", &format!("/docs/{doc_id}/manifest"), None, 15)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/manifest returned HTTP {status}");
        }
        let manifest: DocManifest = serde_json::from_slice(&body)?;
        let _ = std::fs::create_dir_all(cache_dir);
        let _ = std::fs::write(&cache_file, &body);
        Ok(manifest)
    }

    /// Ultra-fast page loader:
    /// 1. Checks local disk RLE cache (`/tmp/kainote_pages/`) -> ~2ms decode, zero network.
    /// 2. Fetches `/docs/:id/pages/:n/rle` (PackBits RLE -> ~2ms ARMv7 decode, 100x faster than PNG!).
    /// 3. Falls back to `/docs/:id/pages/:n` PNG if talking to an older daemon.
    pub fn get_page_gray(&self, doc_id: &str, page: usize) -> Result<Vec<u8>> {
        let expected = (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize;
        let cache_dir = std::path::Path::new("/tmp/kainote_pages");
        let cache_file = cache_dir.join(format!("{doc_id}_{page:03}.rle"));

        if let Ok(cached_rle) = std::fs::read(&cache_file) {
            if !cached_rle.is_empty() {
                return Ok(kainote_protocol::rle::decode_rle(&cached_rle, expected));
            }
        }

        if let Ok((200, rle_bytes)) =
            self.request("GET", &format!("/docs/{doc_id}/pages/{page}/rle"), None, 12)
        {
            if !rle_bytes.is_empty() {
                let _ = std::fs::create_dir_all(cache_dir);
                let _ = std::fs::write(&cache_file, &rle_bytes);
                return Ok(kainote_protocol::rle::decode_rle(&rle_bytes, expected));
            }
        }

        let (status, body) =
            self.request("GET", &format!("/docs/{doc_id}/pages/{page}"), None, 15)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/pages/{page} returned HTTP {status}");
        }
        decode_page_png_to_gray(&body)
    }

    pub fn get_review(&self, doc_id: &str) -> Result<Option<ReviewSubmission>> {
        let (status, body) = self.request("GET", &format!("/docs/{doc_id}/review"), None, 15)?;
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            bail!("GET /docs/{doc_id}/review returned HTTP {status}");
        }
        Ok(Some(serde_json::from_slice(&body)?))
    }

    pub fn get_replies(&self, doc_id: &str) -> Result<Vec<InlineReply>> {
        let (status, body) = self.request("GET", &format!("/docs/{doc_id}/replies"), None, 6)?;
        if status != 200 {
            bail!("GET /docs/{doc_id}/replies returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn ask_inline(&self, doc_id: &str, req: &AskInlineRequest) -> Result<AskInlineResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/ask?wait=1"),
            Some(&payload),
            55,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/ask returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn autosave_doc(&self, doc_id: &str, req: &AutosaveRequest) -> Result<()> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/autosave"),
            Some(&payload),
            5,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/autosave returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    pub fn submit_review(&self, doc_id: &str, sub: &ReviewSubmission) -> Result<ReviewExport> {
        let payload = serde_json::to_vec(sub)?;
        let (status, body) =
            self.request("POST", &format!("/docs/{doc_id}/review"), Some(&payload), 25)?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/review returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn create_sketchpad(&self, title: &str) -> Result<PushDocResponse> {
        let req = PushDocRequest {
            title: title.to_string(),
            category: DocCategory::Sketch,
            kind: DocKind::Sketch,
            content: String::new(),
            source_path: None,
            source_url: None,
            author: None,
        };
        let payload = serde_json::to_vec(&req)?;
        let (status, body) = self.request("POST", "/docs", Some(&payload), 10)?;
        if status != 201 && status != 200 {
            bail!(
                "POST /docs returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    #[allow(dead_code)]
    pub fn save_sketch_strokes(&self, doc_id: &str, strokes: &[Stroke]) -> Result<()> {
        let payload = serde_json::to_vec(strokes)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/sketch-strokes"),
            Some(&payload),
            12,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/sketch-strokes returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(())
    }

    pub fn delete_doc(&self, doc_id: &str) -> Result<()> {
        let (status, _) = self.request("DELETE", &format!("/docs/{doc_id}"), None, 8)?;
        if status != 200 && status != 404 {
            bail!("DELETE /docs/{doc_id} returned HTTP {status}");
        }
        Ok(())
    }

    pub fn ask_sketchpad(
        &self,
        doc_id: &str,
        req: &SketchAskRequest,
    ) -> Result<SketchAskResponse> {
        let payload = serde_json::to_vec(req)?;
        let (status, body) = self.request(
            "POST",
            &format!("/docs/{doc_id}/sketch-ask?wait=1"),
            Some(&payload),
            45,
        )?;
        if status != 200 {
            bail!(
                "POST /docs/{doc_id}/sketch-ask returned HTTP {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn get_sketch_task(&self, task_id: &str) -> Result<SketchTaskStatus> {
        let (status, body) =
            self.request("GET", &format!("/sketch-tasks/{task_id}"), None, 8)?;
        if status != 200 {
            bail!("GET /sketch-tasks/{task_id} returned HTTP {status}");
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

fn decode_page_png_to_gray(bytes: &[u8]) -> Result<Vec<u8>> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().context("page png decode failed")?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let raw = &buf[..info.buffer_size()];
    let mut gray = match info.color_type {
        png::ColorType::Grayscale => raw.to_vec(),
        png::ColorType::Rgb => raw
            .chunks_exact(3)
            .map(|c| ((c[0] as u16 + c[1] as u16 + c[2] as u16) / 3) as u8)
            .collect(),
        png::ColorType::Rgba => raw
            .chunks_exact(4)
            .map(|c| ((c[0] as u16 + c[1] as u16 + c[2] as u16) / 3) as u8)
            .collect(),
        _ => vec![255u8; (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize],
    };
    let expected = (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize;
    if gray.len() != expected {
        gray.resize(expected, 255);
    }
    Ok(gray)
}

//! Where overlay ink lives on the Kindle: one folder per annotated page under
//! `<root>/pages/<id>/`, holding
//! - `page.sig`: the page fingerprint (see `pagesig`),
//! - `ink.json`: the strokes, in the same `Stroke` format Kainote uses everywhere,
//! - `page.png`: the clean page as the reader drew it (grayscale), used as the background
//!   when you write on the page again, and kept so the page can be sent to Kainote later.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use kainote_protocol::{InlineReply, Stroke};
use serde::{Deserialize, Serialize};

use super::pagesig::PageSig;

const INK_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageInk {
    pub version: u32,
    pub id: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub width: u32,
    pub height: u32,
    pub strokes: Vec<Stroke>,
    /// Ask AI answers shown as cards on the page.
    #[serde(default)]
    pub replies: Vec<InlineReply>,
}

impl PageInk {
    fn mask_for(&self, sig: &PageSig) -> Vec<bool> {
        let cards: Vec<_> = self.replies.iter().map(|r| r.placement).collect();
        sig.ink_mask(&self.strokes, &cards)
    }
}

#[derive(Debug, Clone)]
pub struct OverlayPage {
    pub id: String,
    pub sig: PageSig,
    /// Blocks of `sig` covered by this page's ink (skipped when matching).
    pub mask: Vec<bool>,
    pub ink: PageInk,
}

pub struct PageStore {
    root: PathBuf,
    pages: Vec<OverlayPage>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

impl PageStore {
    /// Loads every page under `root/pages`. Unreadable pages are skipped with a log line.
    pub fn open(root: &Path) -> Result<Self> {
        let pages_dir = root.join("pages");
        fs::create_dir_all(&pages_dir)
            .with_context(|| format!("create {}", pages_dir.display()))?;
        let mut pages = Vec::new();
        for entry in fs::read_dir(&pages_dir)?.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            match load_page(&dir) {
                Ok(p) => pages.push(p),
                Err(e) => eprintln!("[overlay] skipping {}: {e:#}", dir.display()),
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            pages,
        })
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn page(&self, idx: usize) -> &OverlayPage {
        &self.pages[idx]
    }

    /// The stored page shown on `screen`, if any (the closest one when several match).
    pub fn find_match(&self, screen: &PageSig) -> Option<usize> {
        if screen.is_blank() {
            return None;
        }
        self.pages
            .iter()
            .enumerate()
            .filter(|(_, p)| screen.matches(&p.sig, &p.mask))
            .filter_map(|(i, p)| screen.diff_fraction(&p.sig, &p.mask).map(|d| (i, d)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    /// The clean page image stored for `idx`, as gray pixels of the stored size.
    pub fn clean_page(&self, idx: usize) -> Option<Vec<u8>> {
        let p = &self.pages[idx];
        let bytes = fs::read(self.page_dir(&p.id).join("page.png")).ok()?;
        let (_, _, gray) = decode_gray_png(&bytes).ok()?;
        (gray.len() == (p.ink.width * p.ink.height) as usize).then_some(gray)
    }

    fn page_dir(&self, id: &str) -> PathBuf {
        self.root.join("pages").join(id)
    }

    /// Saves `strokes` and `replies` for the page at `existing`, or for a new page
    /// fingerprinted as `sig` with the clean image `clean` (gray, `sig.width x sig.height`).
    /// Nothing left on the page deletes it. Returns the page's index afterwards, if it exists.
    pub fn save(
        &mut self,
        existing: Option<usize>,
        sig: &PageSig,
        clean: &[u8],
        strokes: Vec<Stroke>,
        replies: Vec<InlineReply>,
    ) -> Result<Option<usize>> {
        if strokes.is_empty() && replies.is_empty() {
            if let Some(idx) = existing {
                let p = self.pages.remove(idx);
                let dir = self.page_dir(&p.id);
                fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
            }
            return Ok(None);
        }

        let now = now_ms();
        let (idx, is_new) = match existing {
            Some(idx) => (idx, false),
            None => {
                let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                self.pages.push(OverlayPage {
                    id: id.clone(),
                    sig: sig.clone(),
                    mask: Vec::new(),
                    ink: PageInk {
                        version: INK_VERSION,
                        id,
                        created_ms: now,
                        updated_ms: now,
                        width: sig.width,
                        height: sig.height,
                        strokes: Vec::new(),
                        replies: Vec::new(),
                    },
                });
                (self.pages.len() - 1, true)
            }
        };

        let dir = self.page_dir(&self.pages[idx].id);
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        if is_new {
            write_atomic(&dir.join("page.sig"), &sig.to_bytes())?;
            write_atomic(
                &dir.join("page.png"),
                &encode_gray_png(clean, sig.width, sig.height)?,
            )?;
        }
        let page = &mut self.pages[idx];
        page.ink.strokes = strokes;
        page.ink.replies = replies;
        page.ink.updated_ms = now;
        page.mask = page.ink.mask_for(&page.sig);
        write_atomic(&dir.join("ink.json"), &serde_json::to_vec(&page.ink)?)?;
        Ok(Some(idx))
    }
}

fn load_page(dir: &Path) -> Result<OverlayPage> {
    let sig_bytes = fs::read(dir.join("page.sig")).context("read page.sig")?;
    let sig = PageSig::from_bytes(&sig_bytes).context("bad page.sig")?;
    let ink: PageInk =
        serde_json::from_slice(&fs::read(dir.join("ink.json")).context("read ink.json")?)
            .context("bad ink.json")?;
    let mask = ink.mask_for(&sig);
    Ok(OverlayPage {
        id: ink.id.clone(),
        sig,
        mask,
        ink,
    })
}

pub fn encode_gray_png(pixels: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header()?;
        writer.write_image_data(&pixels[..(width * height) as usize])?;
    }
    Ok(out)
}

/// Decodes a PNG to `(width, height, gray pixels)`.
pub fn decode_gray_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().context("png header")?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let raw = &buf[..info.buffer_size()];
    if info.bit_depth != png::BitDepth::Eight {
        anyhow::bail!("only 8-bit PNGs are supported");
    }
    let gray = match info.color_type {
        png::ColorType::Grayscale => raw.to_vec(),
        png::ColorType::GrayscaleAlpha => raw.iter().step_by(2).copied().collect(),
        png::ColorType::Rgb => raw
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&[r, g, b]| ((r as u16 + g as u16 + b as u16) / 3) as u8)
            .collect(),
        png::ColorType::Rgba => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, _]| ((r as u16 + g as u16 + b as u16) / 3) as u8)
            .collect(),
        other => anyhow::bail!("unsupported png color type {other:?}"),
    };
    Ok((info.width, info.height, gray))
}

#[cfg(test)]
mod tests {
    use super::super::pagesig::tests::{fake_page, H, W};
    use super::*;
    use kainote_protocol::{StrokePoint, ToolKind};

    fn stroke(y: f32) -> Stroke {
        Stroke {
            id: format!("s{y}"),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.0,
            points: vec![
                StrokePoint {
                    x: 100.0,
                    y,
                    pressure: 0.7,
                },
                StrokePoint {
                    x: 600.0,
                    y,
                    pressure: 0.7,
                },
            ],
            timestamp_ms: 0,
            author_is_ai: false,
        }
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kainote-overlay-test-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_reload_match_and_delete() {
        let root = temp_root("store");
        let page = fake_page(11);
        let sig = PageSig::from_gray(&page, W, H).unwrap();
        let mut store = PageStore::open(&root).unwrap();
        assert_eq!(store.find_match(&sig), None);

        let idx = store
            .save(None, &sig, &page, vec![stroke(400.0)], Vec::new())
            .unwrap()
            .unwrap();
        assert_eq!(store.find_match(&sig), Some(idx));

        let store2 = PageStore::open(&root).unwrap();
        assert_eq!(store2.len(), 1);
        let i = store2.find_match(&sig).unwrap();
        assert_eq!(store2.page(i).ink.strokes.len(), 1);
        assert_eq!(store2.clean_page(i).unwrap(), page);
        let other = PageSig::from_gray(&fake_page(12), W, H).unwrap();
        assert_eq!(store2.find_match(&other), None);

        let mut store3 = store2;
        let idx = store3.find_match(&sig);
        store3
            .save(
                idx,
                &sig,
                &page,
                vec![stroke(400.0), stroke(800.0)],
                Vec::new(),
            )
            .unwrap();
        assert_eq!(PageStore::open(&root).unwrap().page(0).ink.strokes.len(), 2);

        let idx = store3.find_match(&sig);
        assert_eq!(
            store3
                .save(idx, &sig, &page, Vec::new(), Vec::new())
                .unwrap(),
            None
        );
        assert_eq!(PageStore::open(&root).unwrap().len(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}

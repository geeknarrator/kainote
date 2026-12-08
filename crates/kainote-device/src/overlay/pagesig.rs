//! Page fingerprints for the Kindle overlay.
//!
//! The stock Kindle reader does not tell other programs which book page is on screen, so the
//! overlay recognises a page by its pixels. The body of the screen (without the header and
//! footer, which carry a clock and reading progress) is cut into 8x8 blocks and each block's
//! average gray is kept. The same page drawn again by the reader gives the same blocks; a
//! different page differs in a large share of them.
//!
//! When comparing, blocks under the page's own ink are skipped: the screen may still show that
//! ink, and the stored fingerprint was taken from the clean page.

use kainote_protocol::{Rect, Stroke};

/// Block edge in pixels.
pub const BLOCK: u32 = 8;
/// Rows skipped at the top of the screen (Kindle header and optional clock).
pub const TOP_SKIP: u32 = 72;
/// Rows skipped at the bottom of the screen (reading progress footer).
pub const BOTTOM_SKIP: u32 = 72;
/// Two blocks differ when their average gray differs by more than this.
const BLOCK_DIFF: u8 = 24;
/// A screen matches a stored page when at most this share of compared blocks differ.
const MAX_DIFF_FRACTION: f32 = 0.004;
/// A comparison counts only when at least this share of the blocks is not under ink.
const MIN_COMPARED_FRACTION: f32 = 0.3;
/// A block darker than this holds text or a picture.
const CONTENT_GRAY: u8 = 235;
/// A screen with less content than this (a blank page, a white flash) is never matched.
const MIN_CONTENT_FRACTION: f32 = 0.01;

const MAGIC: &[u8; 6] = b"KNSIG1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSig {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub blocks: Vec<u8>,
}

impl PageSig {
    /// Fingerprints a row-major 8-bit grayscale screen (`255` = white).
    pub fn from_gray(pixels: &[u8], width: u32, height: u32) -> Option<Self> {
        if width < BLOCK || height <= TOP_SKIP + BOTTOM_SKIP + BLOCK {
            return None;
        }
        if pixels.len() < (width * height) as usize {
            return None;
        }
        let cols = width / BLOCK;
        let rows = (height - TOP_SKIP - BOTTOM_SKIP) / BLOCK;
        let w = width as usize;
        let mut blocks = Vec::with_capacity((cols * rows) as usize);
        for by in 0..rows {
            let y0 = (TOP_SKIP + by * BLOCK) as usize;
            for bx in 0..cols {
                let x0 = (bx * BLOCK) as usize;
                // Every second pixel in each direction: 16 samples per block.
                let mut sum = 0u32;
                for dy in (0..BLOCK as usize).step_by(2) {
                    let row = (y0 + dy) * w + x0;
                    for dx in (0..BLOCK as usize).step_by(2) {
                        sum += pixels[row + dx] as u32;
                    }
                }
                blocks.push((sum / 16) as u8);
            }
        }
        Some(Self {
            width,
            height,
            cols,
            rows,
            blocks,
        })
    }

    /// Share of blocks that hold text or pictures.
    pub fn content_fraction(&self) -> f32 {
        if self.blocks.is_empty() {
            return 0.0;
        }
        let n = self.blocks.iter().filter(|&&b| b < CONTENT_GRAY).count();
        n as f32 / self.blocks.len() as f32
    }

    /// True for a screen with almost nothing on it.
    pub fn is_blank(&self) -> bool {
        self.content_fraction() < MIN_CONTENT_FRACTION
    }

    /// A 64-bit hash of the blocks, for telling "exactly this screen again" apart cheaply.
    pub fn hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in &self.blocks {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^ ((self.cols as u64) << 32 | self.rows as u64)
    }

    /// Share of compared blocks that differ, skipping blocks set in `skip`.
    /// `None` when the two cannot be compared (another screen size, too much skipped).
    pub fn diff_fraction(&self, other: &PageSig, skip: &[bool]) -> Option<f32> {
        if self.cols != other.cols || self.rows != other.rows {
            return None;
        }
        let total = self.blocks.len();
        let mut compared = 0usize;
        let mut differing = 0usize;
        for i in 0..total {
            if skip.get(i).copied().unwrap_or(false) {
                continue;
            }
            compared += 1;
            if self.blocks[i].abs_diff(other.blocks[i]) > BLOCK_DIFF {
                differing += 1;
            }
        }
        if total == 0 || (compared as f32) < total as f32 * MIN_COMPARED_FRACTION {
            return None;
        }
        Some(differing as f32 / compared as f32)
    }

    /// True when `self` (the screen now) shows the page `stored` was taken from.
    pub fn matches(&self, stored: &PageSig, skip: &[bool]) -> bool {
        if self.is_blank() {
            return false;
        }
        self.diff_fraction(stored, skip)
            .is_some_and(|f| f <= MAX_DIFF_FRACTION)
    }

    /// Marks every block that `strokes` or the boxes `rects` (answer cards) may cover, plus
    /// one block around them.
    pub fn ink_mask(&self, strokes: &[Stroke], rects: &[Rect]) -> Vec<bool> {
        let mut mask = vec![false; self.blocks.len()];
        let cols = self.cols as i64;
        let rows = self.rows as i64;
        let mut mark = |x: f32, y: f32, pad: f32| {
            let x0 = ((x - pad) / BLOCK as f32).floor() as i64 - 1;
            let x1 = ((x + pad) / BLOCK as f32).floor() as i64 + 1;
            let y0 = ((y - pad - TOP_SKIP as f32) / BLOCK as f32).floor() as i64 - 1;
            let y1 = ((y + pad - TOP_SKIP as f32) / BLOCK as f32).floor() as i64 + 1;
            for by in y0.max(0)..=y1.min(rows - 1) {
                for bx in x0.max(0)..=x1.min(cols - 1) {
                    mask[(by * cols + bx) as usize] = true;
                }
            }
        };
        for s in strokes {
            let pad = s.width * 0.75 + 2.0;
            for win in s.points.windows(2) {
                let (a, b) = (win[0], win[1]);
                let len = (b.x - a.x).hypot(b.y - a.y);
                let steps = (len / (BLOCK as f32 * 0.5)).ceil().max(1.0) as usize;
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    mark(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t, pad);
                }
            }
            if let [p] = s.points.as_slice() {
                mark(p.x, p.y, pad);
            }
        }
        for r in rects {
            let step = BLOCK as f32;
            let mut y = r.y as f32;
            while y <= r.bottom() as f32 {
                let mut x = r.x as f32;
                while x <= r.right() as f32 {
                    mark(x, y, 0.0);
                    x += step;
                }
                y += step;
            }
        }
        mask
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MAGIC.len() + 16 + self.blocks.len());
        out.extend_from_slice(MAGIC);
        for v in [self.width, self.height, self.cols, self.rows] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.blocks);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(MAGIC.as_slice())?;
        if rest.len() < 16 {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes(rest[i * 4..i * 4 + 4].try_into().unwrap());
        let (width, height, cols, rows) = (word(0), word(1), word(2), word(3));
        let blocks = rest[16..].to_vec();
        if blocks.len() != (cols as usize) * (rows as usize) {
            return None;
        }
        Some(Self {
            width,
            height,
            cols,
            rows,
            blocks,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use kainote_protocol::{StrokePoint, ToolKind};

    pub const W: u32 = 1072;
    pub const H: u32 = 1448;

    /// A fake book page: rows of "words" whose lengths depend on `seed`.
    pub fn fake_page(seed: u32) -> Vec<u8> {
        let mut px = vec![255u8; (W * H) as usize];
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut y = 110;
        while y + 30 < H - 110 {
            let mut x = 60;
            while x < W - 60 {
                let word = 20 + next() % 120;
                let end = (x + word).min(W - 60);
                for yy in y..y + 26 {
                    for xx in x..end {
                        if (xx + yy) % 3 != 0 {
                            px[(yy * W + xx) as usize] = 40;
                        }
                    }
                }
                x = end + 18;
            }
            y += 48;
        }
        px
    }

    fn stroke(points: &[(f32, f32)]) -> Stroke {
        Stroke {
            id: "s".into(),
            page: 0,
            tool: ToolKind::Pen,
            width: 3.0,
            points: points
                .iter()
                .map(|&(x, y)| StrokePoint {
                    x,
                    y,
                    pressure: 0.7,
                })
                .collect(),
            timestamp_ms: 0,
            author_is_ai: false,
        }
    }

    #[test]
    fn same_page_matches_and_other_pages_do_not() {
        let a = PageSig::from_gray(&fake_page(1), W, H).unwrap();
        let a_again = PageSig::from_gray(&fake_page(1), W, H).unwrap();
        let none = vec![false; a.blocks.len()];
        assert!(a_again.matches(&a, &none));
        for seed in 2..30 {
            let other = PageSig::from_gray(&fake_page(seed), W, H).unwrap();
            assert!(!other.matches(&a, &none), "page {seed} matched page 1");
        }
    }

    #[test]
    fn header_and_footer_changes_are_ignored() {
        let page = fake_page(7);
        let stored = PageSig::from_gray(&page, W, H).unwrap();
        let mut now = page.clone();
        for y in 0..60 {
            for x in 800..1000 {
                now[(y * W + x) as usize] = 0; // clock changed
            }
        }
        for y in H - 60..H {
            for x in 0..400 {
                now[(y * W + x) as usize] = 0; // progress changed
            }
        }
        let shown = PageSig::from_gray(&now, W, H).unwrap();
        assert!(shown.matches(&stored, &vec![false; stored.blocks.len()]));
    }

    #[test]
    fn page_still_matches_with_its_own_ink_on_screen() {
        let page = fake_page(3);
        let stored = PageSig::from_gray(&page, W, H).unwrap();
        let ink = vec![stroke(&[(100.0, 300.0), (900.0, 320.0), (900.0, 900.0)])];
        let mut shown = page.clone();
        for p in [(100u32, 300u32), (900, 320)] {
            for x in p.0.min(900)..900 {
                for y in p.1..p.1 + 4 {
                    shown[(y * W + x) as usize] = 10;
                }
            }
        }
        for y in 320..900 {
            for x in 898..902 {
                shown[(y * W + x) as usize] = 10;
            }
        }
        let now = PageSig::from_gray(&shown, W, H).unwrap();
        let mask = stored.ink_mask(&ink, &[]);
        assert!(now.matches(&stored, &mask));
    }

    #[test]
    fn blank_screens_never_match() {
        let white = vec![255u8; (W * H) as usize];
        let sig = PageSig::from_gray(&white, W, H).unwrap();
        assert!(sig.is_blank());
        assert!(!sig.matches(&sig.clone(), &vec![false; sig.blocks.len()]));
    }

    #[test]
    fn bytes_round_trip() {
        let sig = PageSig::from_gray(&fake_page(5), W, H).unwrap();
        let back = PageSig::from_bytes(&sig.to_bytes()).unwrap();
        assert_eq!(sig, back);
        assert!(PageSig::from_bytes(b"nope").is_none());
    }
}

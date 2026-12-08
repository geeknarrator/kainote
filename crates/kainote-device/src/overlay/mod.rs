//! Kainote ink on top of the stock Kindle reader (Kindle Paperwhite 3).
//!
//! Tap the page with two fingers to pause the reader and write over the page; tap the
//! close button to save and hand the page back. When that page shows again (same book, same
//! font settings) the ink is drawn over it again. See `deploy/kindle/README.md`.

// The background loop that uses most of this is built for the Kindle (Linux) only.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub mod cards;
pub mod gesture;
pub mod pagesig;
pub mod session;
pub mod store;

#[cfg(target_os = "linux")]
mod kindle;

use std::path::{Path, PathBuf};

use anyhow::Result;

/// Fingers for the tap that opens the overlay (`KAINOTE_OVERLAY_FINGERS`, 2-5, default 2:
/// the Paperwhite 3 touchscreen reports at most two fingers).
pub fn tap_fingers() -> usize {
    std::env::var("KAINOTE_OVERLAY_FINGERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(2, 5)
}

/// Where annotated pages are kept (`KAINOTE_OVERLAY_DIR`, or `/mnt/us/kainote/overlay` on the
/// Kindle, `~/.kainote/overlay-preview` elsewhere).
pub fn default_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("KAINOTE_OVERLAY_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(target_os = "linux") {
        return PathBuf::from("/mnt/us/kainote/overlay");
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".kainote").join("overlay-preview")
}

/// Ask AI through `client` (the Kainote daemon), if there is one.
pub fn asker_for(client: Option<crate::client::DaemonClient>) -> Option<session::Asker> {
    let client = client?;
    Some(std::sync::Arc::new(move |req| client.ask_overlay(&req)))
}

/// Runs the overlay in the background next to the stock Kindle UI.
pub fn run_daemon(root: &Path, client: Option<crate::client::DaemonClient>) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        kindle::run_overlay_daemon(root, tap_fingers(), asker_for(client))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, client);
        anyhow::bail!("--overlay runs on a Kindle; on a Mac use --overlay-preview <page.png>")
    }
}

/// Opens the writing session over a page image in the desktop simulator, with the same
/// matching and saving as on the Kindle (pages are kept in `root`).
#[cfg(feature = "sim")]
pub fn run_preview(
    png_path: &Path,
    root: &Path,
    scale: usize,
    client: Option<crate::client::DaemonClient>,
) -> Result<()> {
    use anyhow::Context;
    use kainote_hal::PlatformBackend;
    use kainote_protocol::DeviceProfile;

    let profile = DeviceProfile::KINDLE_PW3;
    let (w, h) = (profile.width, profile.height);
    let bytes = std::fs::read(png_path).with_context(|| format!("read {}", png_path.display()))?;
    let (pw, ph, src) = store::decode_gray_png(&bytes)?;
    // Center the image on a white Kindle-sized page (cropping what does not fit).
    let mut page = vec![255u8; (w * h) as usize];
    let ox = (w as i64 - pw as i64) / 2;
    let oy = (h as i64 - ph as i64) / 2;
    for y in 0..h as i64 {
        let sy = y - oy;
        if sy < 0 || sy >= ph as i64 {
            continue;
        }
        for x in 0..w as i64 {
            let sx = x - ox;
            if sx >= 0 && sx < pw as i64 {
                page[(y * w as i64 + x) as usize] = src[(sy * pw as i64 + sx) as usize];
            }
        }
    }

    let mut store = store::PageStore::open(root)?;
    let sig = pagesig::PageSig::from_gray(&page, w, h).context("page too small")?;
    let matched = store.find_match(&sig);
    let (page_sig, strokes, replies) = match matched {
        Some(i) => {
            let ink = &store.page(i).ink;
            (
                store.page(i).sig.clone(),
                ink.strokes.clone(),
                ink.replies.clone(),
            )
        }
        None => (sig, Vec::new(), Vec::new()),
    };
    eprintln!(
        "[overlay-preview] {} ({} saved strokes); pages kept in {}",
        if matched.is_some() {
            "known page"
        } else {
            "new page"
        },
        strokes.len(),
        root.display()
    );

    let mut backend = kainote_hal::sim::SimBackend::new_with_profile(
        "Kainote — Kindle overlay preview",
        scale,
        profile,
    )?;
    backend.set_touch_draw_mode(true);
    let text = std::rc::Rc::new(kainote_hal::TextRenderer::load_system());
    let mut ann = session::Annotator::new(page, w, h, strokes, replies, text, asker_for(client));
    ann.show(&mut backend)?;
    let reason = ann.run(&mut backend, std::time::Duration::from_secs(3600), &|| {
        false
    })?;
    ann.finish(&mut backend)?;
    if ann.changed() {
        let (strokes, replies) = (ann.strokes().to_vec(), ann.replies().to_vec());
        store.save(matched, &page_sig, ann.clean_page(), strokes, replies)?;
    }
    eprintln!("[overlay-preview] closed ({reason:?})");
    Ok(())
}

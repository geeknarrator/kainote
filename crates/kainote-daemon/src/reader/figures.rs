use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GenericImageView, GrayImage};
use resvg::{tiny_skia, usvg};

use crate::proc::{run, ProcSpec};
use crate::reader::extract::MediaRef;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

pub fn should_keep_image_url(url: &str) -> bool {
    const BAD: &str = "/ads/|/ad/|/avatar|avatar.|avatar_|avatar-|/emoji/|twemoji|gravatar|doubleclick|googlesyndication|1x1|pixel|beacon";
    let low = url.trim().to_ascii_lowercase();
    !low.is_empty() && !BAD.split('|').any(|p| low.contains(p))
}

pub fn should_keep_dimensions(w: u32, h: u32) -> bool {
    w >= 200 && h >= 200 && w <= h.saturating_mul(5) && h <= w.saturating_mul(5)
}

pub fn should_keep_media(m: &MediaRef) -> bool {
    let wh_ok = m
        .width
        .zip(m.height)
        .is_none_or(|(w, h)| should_keep_dimensions(w, h));
    should_keep_image_url(&m.url)
        && m.width.is_none_or(|w| w >= 200)
        && m.height.is_none_or(|h| h >= 200)
        && wh_ok
}

fn rgba_luma(rgba: &[u8]) -> Vec<u8> {
    let b = |c: u8, a: u32| (c as u32 * a + 255 * (255 - a) + 127) / 255;
    let y = |p: &[u8; 4]| {
        ((77 * b(p[0], p[3] as u32) + 150 * b(p[1], p[3] as u32) + 29 * b(p[2], p[3] as u32) + 128)
            >> 8) as u8
    };
    rgba.as_chunks::<4>().0.iter().map(y).collect()
}

pub fn process_raster_for_eink(bytes: &[u8], target_width: u32) -> Result<Option<GrayBitmap>> {
    let img = if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        DynamicImage::ImageRgba8(
            GifDecoder::new(Cursor::new(bytes))?
                .into_frames()
                .next()
                .context("empty GIF")??
                .into_buffer(),
        )
    } else {
        image::load_from_memory(bytes).context("failed to decode raster image")?
    };
    let (ow, oh) = img.dimensions();
    if !should_keep_dimensions(ow, oh) {
        return Ok(None);
    }
    let gray =
        GrayImage::from_raw(ow, oh, rgba_luma(img.to_rgba8().as_raw())).context("bad gray")?;
    let (out_w, out_h) = (
        target_width.max(1),
        ((oh as u64 * target_width.max(1) as u64 + ow as u64 / 2) / ow as u64).max(1) as u32,
    );
    let resized = image::imageops::resize(&gray, out_w, out_h, FilterType::Lanczos3);
    let raw = resized.as_raw();

    let mut hist = [0usize; 256];
    raw.iter().for_each(|&px| hist[px as usize] += 1);
    let (p1, p99, mut acc, mut lo, mut hi) = (
        raw.len() / 100,
        (raw.len() * 99 / 100).max(1),
        0,
        None,
        None,
    );
    for (v, &c) in hist.iter().enumerate() {
        acc += c;
        lo = lo.or_else(|| (acc > p1).then_some(v as u8));
        hi = hi.or_else(|| (acc >= p99).then_some(v as u8));
    }
    let (lo, hi) = (lo.unwrap_or(0), hi.unwrap_or(255));
    let k = if hi > lo {
        255.0 / (hi - lo) as f32
    } else {
        0.0
    };
    let stretch = |&v: &u8| {
        if hi > lo {
            ((v as f32 - lo as f32) * k).clamp(0.0, 255.0)
        } else {
            v as f32
        }
    };
    let lev: Vec<f32> = raw.iter().map(stretch).collect();

    let (w, h) = (out_w as usize, out_h as usize);
    let mut work = vec![0.0f32; w * h];
    for y in 0..h {
        let (r0, r1, r2) = (y.saturating_sub(1) * w, y * w, (y + 1).min(h - 1) * w);
        for x in 0..w {
            let (x0, x2) = (x.saturating_sub(1), (x + 1).min(w - 1));
            let s = lev[r0 + x0]
                + 2.0 * lev[r0 + x]
                + lev[r0 + x2]
                + 2.0 * lev[r1 + x0]
                + 4.0 * lev[r1 + x]
                + 2.0 * lev[r1 + x2]
                + lev[r2 + x0]
                + 2.0 * lev[r2 + x]
                + lev[r2 + x2];
            work[r1 + x] =
                (lev[r1 + x] + 0.45 * (lev[r1 + x] - s * (1.0 / 16.0))).clamp(0.0, 255.0);
        }
    }

    let mut pixels = vec![255u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let (i, val) = (y * w + x, work[y * w + x].clamp(0.0, 255.0));
            let q = (((val.round() as u16 + 8) / 17) * 17).min(255) as u8;
            pixels[i] = q;
            let e = (val - q as f32) * (1.0 / 16.0);
            if x + 1 < w {
                work[i + 1] += e * 7.0;
            }
            if y + 1 < h {
                work[i + w] += e * 5.0;
                if x > 0 {
                    work[i + w - 1] += e * 3.0;
                }
                if x + 1 < w {
                    work[i + w + 1] += e;
                }
            }
        }
    }
    Ok(Some(GrayBitmap {
        width: out_w,
        height: out_h,
        pixels,
    }))
}

fn svg_fontdb() -> &'static Arc<usvg::fontdb::Database> {
    const PATHS: &str = "/System/Library/Fonts/Avenir Next.ttc|/System/Library/Fonts/SFNS.ttf|\
        /System/Library/Fonts/Supplemental/Arial.ttf|/System/Library/Fonts/Supplemental/Charter.ttc|\
        /System/Library/Fonts/Supplemental/Georgia.ttf|/System/Library/Fonts/SFNSMono.ttf|\
        /System/Library/Fonts/Menlo.ttc|/System/Library/Fonts/Supplemental/STIXTwoMath.otf|\
        /usr/share/fonts/ttf/noto/NotoSans-Regular.ttf|/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        let ev = ["KAINOTE_FONT", "KAINOTE_MONO_FONT"]
            .into_iter()
            .filter_map(|v| std::env::var(v).ok());
        ev.chain(PATHS.split('|').map(str::to_string))
            .filter_map(|p| std::fs::read(p).ok())
            .for_each(|b| db.load_font_data(b));
        if db.faces().next().is_none() {
            scan_font_dir(Path::new("/usr/share/fonts"), &mut db, 0);
        }
        let def = db
            .faces()
            .find_map(|f| f.families.first().map(|(n, _)| n.clone()));
        if let Some(def) = def {
            db.set_sans_serif_family(&def);
            db.set_serif_family(&def);
            db.set_monospace_family(&def);
        }
        Arc::new(db)
    })
}

fn scan_font_dir(dir: &Path, db: &mut usvg::fontdb::Database, depth: usize) {
    let Some(rd) = (depth <= 4 && db.faces().count() < 4)
        .then(|| std::fs::read_dir(dir).ok())
        .flatten()
    else {
        return;
    };
    for p in rd.flatten().map(|e| e.path()) {
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
        if db.faces().count() >= 4 {
            break;
        } else if p.is_dir() {
            scan_font_dir(&p, db, depth + 1);
        } else if ["ttf", "otf", "ttc"]
            .iter()
            .any(|k| ext.eq_ignore_ascii_case(k))
        {
            if let Ok(b) = std::fs::read(&p) {
                db.load_font_data(b);
            }
        }
    }
}

pub fn render_svg_for_eink(svg_xml: &str, target_width: u32) -> Result<GrayBitmap> {
    let fontdb = Arc::clone(svg_fontdb());
    let font_family = fontdb
        .faces()
        .find_map(|f| f.families.first().map(|(n, _)| n.clone()))
        .unwrap_or_else(|| "sans-serif".into());
    let mut opt = usvg::Options {
        font_family,
        fontdb,
        ..usvg::Options::default()
    };
    opt.image_href_resolver.resolve_data = Box::new(|_, _, _| None);
    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let tree = usvg::Tree::from_str(svg_xml, &opt).context("failed to parse SVG")?;
    let (sw, sh) = (tree.size().width(), tree.size().height());
    if sw <= 0.0 || sh <= 0.0 {
        bail!("SVG has non-positive dimensions");
    }
    let (out_w, scale) = (target_width.max(1), target_width.max(1) as f32 / sw);
    let out_h = ((sh * scale).round() as u32).clamp(1, 4096);
    let mut pix = tiny_skia::Pixmap::new(out_w, out_h).context("SVG pixmap alloc failed")?;
    pix.fill(tiny_skia::Color::WHITE);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pix.as_mut(),
    );
    Ok(GrayBitmap {
        width: out_w,
        height: out_h,
        pixels: rgba_luma(pix.data()),
    })
}

pub fn render_tex_via_command(
    tex: &str,
    display: bool,
    cmd: &[String],
    w: u32,
) -> Option<GrayBitmap> {
    let program = cmd.first()?.trim();
    (!program.is_empty()).then_some(())?;
    let args: Vec<&str> = cmd[1..].iter().map(String::as_str).collect();
    let env = [("KAINOTE_MATH_DISPLAY", if display { "1" } else { "0" })];
    let spec = ProcSpec {
        program,
        args: &args,
        cwd: None,
        clear_env: false,
        env: &env,
    };
    let out = run(&spec, tex.as_bytes(), Duration::from_secs(5), 512 * 1024).ok()?;
    let svg = out
        .success
        .then(|| std::str::from_utf8(&out.stdout).ok())??;
    render_svg_for_eink(svg, w).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, Frame, ImageEncoder, Rgba, RgbaImage};
    use std::collections::HashSet;

    fn make_gradient_png(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                rgb[i] = ((x * 255) / w.max(1)) as u8;
                rgb[i + 1] = ((y * 255) / h.max(1)) as u8;
                rgb[i + 2] = (((x + y) * 127) / (w + h).max(1)) as u8;
            }
        }
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&rgb, w, h, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn raster_dithering_is_deterministic_16_levels_and_holds_target_width() {
        let png = make_gradient_png(480, 320);
        let run1 = process_raster_for_eink(&png, 1108)
            .unwrap()
            .expect("480x320 content image must be kept");
        let run2 = process_raster_for_eink(&png, 1108)
            .unwrap()
            .expect("second run must also succeed");

        assert_eq!(run1.width, 1108);
        assert_eq!(run1.pixels.len(), (run1.width * run1.height) as usize);
        assert_eq!(
            run1.pixels, run2.pixels,
            "dithering must be 100% deterministic"
        );

        let distinct: HashSet<u8> = run1.pixels.iter().copied().collect();
        assert!(
            distinct.len() <= 16,
            "expected <= 16 levels, got {}",
            distinct.len()
        );
        assert!(
            distinct.len() >= 8,
            "gradient should use multiple gray levels"
        );
        for &lv in &distinct {
            assert_eq!(
                lv % 17,
                0,
                "pixel level {lv} must be one of the 16 rM1 steps (0..=255 by 17)"
            );
        }

        // Animated GIF decodes first frame cleanly.
        let mut gif_bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_bytes);
            let f1 = RgbaImage::from_fn(240, 220, |x, y| {
                let v = if (x + y) % 23 < 11 { 30 } else { 230 };
                Rgba([v, v, v, 255])
            });
            let f2 = RgbaImage::from_pixel(240, 220, Rgba([0, 0, 0, 255]));
            enc.encode_frame(Frame::new(f1)).unwrap();
            enc.encode_frame(Frame::new(f2)).unwrap();
        }
        let gif_bmp = process_raster_for_eink(&gif_bytes, 600).unwrap().unwrap();
        assert_eq!(gif_bmp.width, 600);
        assert!(gif_bmp.pixels.contains(&255) && gif_bmp.pixels.contains(&0));
    }

    #[test]
    fn filters_ads_avatars_emojis_small_images_and_banners() {
        for blocked_url in [
            "https://example.com/ads/promo.png",
            "https://cdn.example.com/users/avatar_42.jpg",
            "https://abs.twimg.com/emoji/v2/72x72/1f680.png",
            "https://twemoji.maxcdn.com/v/latest/72x72/1f44d.png",
            "https://www.gravatar.com/avatar/abc",
            "https://ad.doubleclick.net/ddm/ad/x",
            "https://example.com/track/1x1.gif",
            "https://example.com/analytics/pixel.png",
            "https://example.com/beacon?id=1",
        ] {
            let m = MediaRef {
                url: blocked_url.into(),
                alt: Some("bad".into()),
                width: Some(400),
                height: Some(300),
            };
            assert!(
                !should_keep_media(&m),
                "expected `{blocked_url}` to be rejected"
            );
        }

        assert!(should_keep_media(&MediaRef {
            url: "https://blog.example.com/blog/img/lsm_tree.png".into(),
            alt: Some("LSM tree".into()),
            width: Some(800),
            height: Some(450),
        }));

        // Post-decode dimension filter: < 200px or > 5:1 aspect ratio -> Ok(None)
        for (w, h) in [(199, 300), (300, 150), (1205, 240), (220, 1105)] {
            let png = make_gradient_png(w, h);
            assert!(
                process_raster_for_eink(&png, 1108).unwrap().is_none(),
                "expected {w}x{h} raster to be filtered out"
            );
        }
    }

    #[test]
    fn svg_blocks_external_file_and_url_hrefs_and_rejects_malformed_xml() {
        // Create a real solid-black PNG on local disk and verify `<image href="file://...">` CANNOT load it.
        let canary_path =
            std::env::temp_dir().join(format!("kainote_svg_canary_{}.png", uuid::Uuid::new_v4()));
        let black_png = {
            let mut b = Vec::new();
            PngEncoder::new(&mut b)
                .write_image(&vec![0u8; 200 * 200 * 3], 200, 200, ExtendedColorType::Rgb8)
                .unwrap();
            b
        };
        std::fs::write(&canary_path, &black_png).unwrap();

        let svg_only_ext_img = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 200">
                 <image href="file://{}" x="0" y="0" width="200" height="200"/>
                 <image href="file:///etc/passwd" x="0" y="0" width="100" height="100"/>
               </svg>"#,
            canary_path.display()
        );
        let canary_bmp = render_svg_for_eink(&svg_only_ext_img, 400).unwrap();
        // Cleanup canary file before assertions.
        let _ = std::fs::remove_file(&canary_path);
        assert_eq!(canary_bmp.width, 400);
        assert!(
            canary_bmp.pixels.iter().all(|&p| p == 255),
            "external file:// <image href> must never be loaded"
        );

        // SVG with `<image href="file:///etc/passwd">` + valid monochrome shapes & text renders shapes cleanly.
        let diagram_svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 900 300">
            <image href="file:///etc/passwd" width="100" height="100"/>
            <rect x="40" y="40" width="820" height="220" fill="white" stroke="black" stroke-width="4"/>
            <text x="80" y="160" font-size="32" fill="black">WAL -> MemTable -> SSTable</text>
        </svg>"#;
        let bmp = render_svg_for_eink(diagram_svg, 1108).unwrap();
        assert_eq!(bmp.width, 1108);
        assert!(
            bmp.pixels.iter().any(|&p| p < 64),
            "diagram strokes must render dark ink"
        );

        // Invalid SVG returns Err cleanly without panicking.
        assert!(render_svg_for_eink("<svg><broken", 1108).is_err());

        // Optional `math_command` renders SVG on success and returns None on failure.
        let ok_cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            r#"cat >/dev/null; printf '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 80"><rect x="10" y="20" width="380" height="40" fill="black"/></svg>'"#.to_string(),
        ];
        let math_bmp = render_tex_via_command("E = mc^2", true, &ok_cmd, 800).unwrap();
        assert_eq!(math_bmp.width, 800);
        assert!(math_bmp.pixels.iter().any(|&p| p < 32));

        let bad_cmd = vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()];
        assert!(render_tex_via_command("E = mc^2", true, &bad_cmd, 800).is_none());
    }
}

//! Shared NXP/Freescale i.MX EPDC `/dev/fb0` framebuffer driver for Linux e-ink devices.
//! Supports 16bpp RGB565 (reMarkable 1, `MXCFB_SEND_UPDATE_V2`) and
//! 8bpp grayscale (Kindle Paperwhite 3, Lab126 72-byte `MXCFB_SEND_UPDATE` / legacy V1),
//! with shadow row-diffing and uncached-VRAM staging buffers.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kainote_protocol::Rect;

use crate::{Canvas, RefreshMode};

const FBIOGET_VSCREENINFO: libc::Ioctl = 0x4600 as libc::Ioctl;
const FBIOGET_FSCREENINFO: libc::Ioctl = 0x4602 as libc::Ioctl;

const MXCFB_SEND_UPDATE_V2: libc::Ioctl = 0x4048_462e_u32 as libc::Ioctl;
const MXCFB_SEND_UPDATE_V1: libc::Ioctl = 0x4040_462e_u32 as libc::Ioctl;
const MXCFB_WAIT_COMPLETE_V2: libc::Ioctl = 0xc008_462f_u32 as libc::Ioctl;
const MXCFB_WAIT_COMPLETE_V1: libc::Ioctl = 0x4004_462f_u32 as libc::Ioctl;

pub const WAVEFORM_MODE_DU: u32 = 0x1;
pub const WAVEFORM_MODE_GC16: u32 = 0x2;
pub const WAVEFORM_MODE_GC16_FAST: u32 = 0x3;
/// Ultra-fast 1-bit animation/ink waveform (~100-120ms on i.MX6SL Kindle PW3).
pub const WAVEFORM_MODE_A2: u32 = 0x4;
/// Legacy V1 EPDC `GL16` (16-level non-flashing grayscale update used on i.MX6 Kindle kernels).
pub const WAVEFORM_MODE_GL16_V1: u32 = 0x5;

const UPDATE_MODE_PARTIAL: u32 = 0x0;
const UPDATE_MODE_FULL: u32 = 0x1;

/// `TEMP_USE_AMBIENT` (`0x1000` in upstream `mxcfb.h`).
pub const TEMP_USE_AMBIENT: i32 = 0x1000;
/// Fixed 24 C for DU pen ink on reMarkable (`TEMP_USE_REMARKABLE_DRAW = 0x18`).
pub const TEMP_USE_REMARKABLE_DRAW: i32 = 24;
const EPDC_FLAG_FORCE_MONOCHROME: u32 = 0x01;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbRect {
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbAltBufferData {
    phys_addr: u32,
    width: u32,
    height: u32,
    alt_update_region: MxcfbRect,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbUpdateDataV2 {
    update_region: MxcfbRect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    temp: i32,
    flags: u32,
    dither_mode: i32,
    quant_bit: i32,
    alt_buffer_data: MxcfbAltBufferData,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbUpdateMarkerData {
    update_marker: u32,
    collision_test: u32,
}

/// Lab126 i.MX6SL (Kindle PW3 `3.0.35-lab126`) 72-byte `mxcfb_update_data` layout.
/// Uses the same ioctl number (`0x4048_462e`) as `MXCFB_SEND_UPDATE_V2` because both
/// structs are 72 bytes, but places `hist_bw_waveform_mode` / `hist_gray_waveform_mode`
/// between `update_marker` and `temp`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbUpdateDataKindle {
    update_region: MxcfbRect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    hist_bw_waveform_mode: u32,
    hist_gray_waveform_mode: u32,
    temp: i32,
    flags: u32,
    alt_buffer_data: MxcfbAltBufferData,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbUpdateDataV1 {
    update_region: MxcfbRect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    temp: i32,
    flags: u32,
    alt_buffer_data: MxcfbAltBufferData,
}

const _: () = assert!(std::mem::size_of::<MxcfbUpdateDataV2>() == 72);
const _: () = assert!(std::mem::size_of::<MxcfbUpdateDataKindle>() == 72);
const _: () = assert!(std::mem::size_of::<MxcfbUpdateDataV1>() == 64);

#[repr(C)]
#[derive(Default)]
struct FbFixScreenInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    type_: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

#[repr(C)]
#[derive(Default)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
#[derive(Default)]
struct FbVarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

/// Precomputed grayscale -> RGB565 LUT for ultra-fast 16bpp framebuffer blits on ARMv7.
const fn build_rgb565_lut() -> [u16; 256] {
    let mut lut = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let g = i as u16;
        lut[i] = ((g >> 3) << 11) | ((g >> 2) << 5) | (g >> 3);
        i += 1;
    }
    lut
}
const RGB565_LUT: [u16; 256] = build_rgb565_lut();

/// Kernel ioctl struct ABI for `MXCFB_SEND_UPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpdcIoctlFlavor {
    /// Upstream/reMarkable 72-byte `MxcfbUpdateDataV2` (`0x4048_462e`), with V1 fallback.
    V2,
    /// Amazon Lab126 (Kindle PW3 `3.0.35-lab126`) 72-byte `MxcfbUpdateDataKindle` (`0x4048_462e`),
    /// with V1 fallback.
    KindleLab126,
    /// Legacy 64-byte `MxcfbUpdateDataV1` (`0x4040_462e`).
    V1,
}

/// Device-specific EPDC timing and ioctl configuration.
#[derive(Debug, Clone, Copy)]
pub struct EpdcConfig {
    pub label: &'static str,
    pub display_w: u32,
    pub display_h: u32,
    pub ioctl_flavor: EpdcIoctlFlavor,
    pub fast_ink_temp: i32,
    pub v1_fast_ui_waveform: u32,
    pub v1_full_clear_waveform: u32,
}

impl EpdcConfig {
    pub const RM1: Self = Self {
        label: "rm1",
        display_w: 1404,
        display_h: 1872,
        ioctl_flavor: EpdcIoctlFlavor::V2,
        fast_ink_temp: TEMP_USE_REMARKABLE_DRAW,
        v1_fast_ui_waveform: WAVEFORM_MODE_GC16,
        v1_full_clear_waveform: WAVEFORM_MODE_GC16,
    };

    pub const KINDLE_PW3: Self = Self {
        label: "pw3",
        display_w: 1072,
        display_h: 1448,
        ioctl_flavor: EpdcIoctlFlavor::KindleLab126,
        fast_ink_temp: TEMP_USE_AMBIENT,
        v1_fast_ui_waveform: WAVEFORM_MODE_GC16_FAST,
        v1_full_clear_waveform: WAVEFORM_MODE_GC16,
    };
}

/// Probes `/dev/fb0` dimensions (`(xres, yres)`) if readable.
pub fn probe_fb0_dimensions() -> Option<(u32, u32)> {
    let file = File::open("/dev/fb0").ok()?;
    let mut var = FbVarScreenInfo::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FBIOGET_VSCREENINFO, &mut var) };
    if rc >= 0 && var.xres > 0 && var.yres > 0 {
        Some((var.xres, var.yres))
    } else {
        None
    }
}

/// Shared memory-mapped `/dev/fb0` + EPDC update submitter.
pub struct LinuxFb {
    cfg: EpdcConfig,
    fb_file: File,
    fb_ptr: *mut u8,
    fb_len: usize,
    fb_w: u32,
    fb_h: u32,
    line_length: usize,
    base_byte_offset: usize,
    bpp: u32,
    invert_8bpp: bool,
    marker: u32,
    last_sent_marker: Option<u32>,
    last_large_marker: Option<u32>,
    last_large_sent_at: Option<Instant>,
    monochrome_tainted: bool,
    ioctl_flavor: EpdcIoctlFlavor,
    v1_fast_ui_fallback: bool,
    kindle_a2_fallback: bool,
    shadow_gray: Vec<u8>,
    shadow_valid: bool,
    row_buf_u16: Vec<u16>,
    row_buf_u8: Vec<u8>,
    gl16_since_gc16: u8,
}

impl Drop for LinuxFb {
    fn drop(&mut self) {
        if !self.fb_ptr.is_null() {
            unsafe {
                libc::munmap(self.fb_ptr as *mut libc::c_void, self.fb_len);
            }
        }
    }
}

impl LinuxFb {
    pub fn open(cfg: EpdcConfig) -> Result<Self> {
        let fb_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fb0")
            .with_context(|| format!("failed to open /dev/fb0 for {} as root", cfg.label))?;

        let mut fix = FbFixScreenInfo::default();
        let mut var = FbVarScreenInfo::default();
        unsafe {
            if libc::ioctl(fb_file.as_raw_fd(), FBIOGET_FSCREENINFO, &mut fix) < 0 {
                bail!("FBIOGET_FSCREENINFO failed");
            }
            if libc::ioctl(fb_file.as_raw_fd(), FBIOGET_VSCREENINFO, &mut var) < 0 {
                bail!("FBIOGET_VSCREENINFO failed");
            }
        }

        let fb_len = fix.smem_len as usize;
        if fb_len == 0 || fix.line_length == 0 {
            bail!(
                "invalid /dev/fb0 geometry: smem_len={} line_length={}",
                fix.smem_len,
                fix.line_length
            );
        }

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                fb_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fb_file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap(/dev/fb0) failed");
        }

        let fb_w = var.xres.max(1);
        let fb_h = var.yres.max(1);
        if fb_w != cfg.display_w || fb_h != cfg.display_h {
            eprintln!(
                "[{}] warning: /dev/fb0 is {}x{} (expected {}x{})",
                cfg.label, fb_w, fb_h, cfg.display_w, cfg.display_h
            );
        }

        let bytes_per_px = (var.bits_per_pixel as usize / 8).max(1);
        let base_byte_offset =
            var.yoffset as usize * fix.line_length as usize + var.xoffset as usize * bytes_per_px;
        let invert_8bpp = match std::env::var("KAINOTE_FB_INVERT").ok().as_deref() {
            Some("1") | Some("true") => true,
            Some("0") | Some("false") => false,
            _ => var.bits_per_pixel == 8 && var.grayscale == 2,
        };

        eprintln!(
            "[{}] fb0: {}x{} virt={}x{} off=({},{}) bpp={} gray={} inv={} stride={}",
            cfg.label,
            var.xres,
            var.yres,
            var.xres_virtual,
            var.yres_virtual,
            var.xoffset,
            var.yoffset,
            var.bits_per_pixel,
            var.grayscale,
            invert_8bpp,
            fix.line_length
        );

        Ok(Self {
            cfg,
            fb_file,
            fb_ptr: ptr as *mut u8,
            fb_len,
            fb_w,
            fb_h,
            line_length: fix.line_length as usize,
            base_byte_offset,
            bpp: var.bits_per_pixel,
            invert_8bpp,
            marker: 1,
            last_sent_marker: None,
            last_large_marker: None,
            last_large_sent_at: None,
            monochrome_tainted: false,
            ioctl_flavor: cfg.ioctl_flavor,
            v1_fast_ui_fallback: false,
            kindle_a2_fallback: false,
            shadow_gray: vec![255u8; (cfg.display_w * cfg.display_h) as usize],
            shadow_valid: false,
            row_buf_u16: vec![0u16; cfg.display_w as usize],
            row_buf_u8: vec![0u8; cfg.display_w as usize],
            gl16_since_gc16: 0,
        })
    }

    /// Waits for all in-flight EPDC updates before suspending or exiting.
    pub fn wait_all_pending(&mut self) {
        if let Some(m) = self.last_large_marker.take() {
            self.wait_for_marker(m);
        }
        if let Some(m) = self.last_sent_marker.take() {
            self.wait_for_marker(m);
        }
    }

    pub fn wait_for_marker(&self, marker: u32) {
        if marker == 0 {
            return;
        }
        let fd = self.fb_file.as_raw_fd();
        match self.ioctl_flavor {
            EpdcIoctlFlavor::V2 => {
                let mut mdata = MxcfbUpdateMarkerData {
                    update_marker: marker,
                    collision_test: 0,
                };
                unsafe {
                    let _ = libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V2, &mut mdata);
                }
            }
            EpdcIoctlFlavor::KindleLab126 => {
                let mut m = marker;
                let rc = unsafe { libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V1, &mut m) };
                if rc < 0 {
                    let mut mdata = MxcfbUpdateMarkerData {
                        update_marker: marker,
                        collision_test: 0,
                    };
                    unsafe {
                        let _ = libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V2, &mut mdata);
                    }
                }
            }
            EpdcIoctlFlavor::V1 => {
                let mut m = marker;
                unsafe {
                    let _ = libc::ioctl(fd, MXCFB_WAIT_COMPLETE_V1, &mut m);
                }
            }
        }
    }

    fn send_epdc_update(&mut self, region: Rect, mode: RefreshMode) -> Result<()> {
        let max_w = self.fb_w.min(self.cfg.display_w);
        let max_h = self.fb_h.min(self.cfg.display_h);
        // Align update rect to 4px boundaries for i.MX EPDC DMA alignment.
        let x1 = region.x & !3;
        let y1 = region.y & !3;
        let x2 = (region.right().saturating_add(3) & !3).min(max_w);
        let y2 = (region.bottom().saturating_add(3) & !3).min(max_h);
        let rect = MxcfbRect {
            top: y1,
            left: x1,
            width: x2.saturating_sub(x1).max(4).min(max_w.saturating_sub(x1)),
            height: y2.saturating_sub(y1).max(4).min(max_h.saturating_sub(y1)),
        };
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        let is_large = rect.width * rect.height > (max_w * max_h) / 4;

        let (waveform, update_mode, temp, flags) = match mode {
            RefreshMode::FastInk => {
                self.monochrome_tainted = true;
                (
                    WAVEFORM_MODE_DU,
                    UPDATE_MODE_PARTIAL,
                    self.cfg.fast_ink_temp,
                    EPDC_FLAG_FORCE_MONOCHROME,
                )
            }
            RefreshMode::FastUi | RefreshMode::Regal => {
                if is_large && mode == RefreshMode::FastUi && self.gl16_since_gc16 >= 16 {
                    self.gl16_since_gc16 = 0;
                    (WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL, TEMP_USE_AMBIENT, 0)
                } else {
                    if is_large {
                        self.gl16_since_gc16 = self.gl16_since_gc16.saturating_add(1);
                    }
                    (
                        WAVEFORM_MODE_GC16_FAST,
                        UPDATE_MODE_PARTIAL,
                        TEMP_USE_AMBIENT,
                        0,
                    )
                }
            }
            RefreshMode::Crisp => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL, TEMP_USE_AMBIENT, 0)
            }
            RefreshMode::FullClear => {
                self.gl16_since_gc16 = 0;
                (WAVEFORM_MODE_GC16, UPDATE_MODE_FULL, TEMP_USE_AMBIENT, 0)
            }
        };

        self.marker = self.marker.wrapping_add(1).max(1);
        self.last_sent_marker = Some(self.marker);
        if is_large {
            self.last_large_marker = Some(self.marker);
            self.last_large_sent_at = Some(Instant::now());
        }

        let fd = self.fb_file.as_raw_fd();
        if self.ioctl_flavor == EpdcIoctlFlavor::V2 {
            let data = MxcfbUpdateDataV2 {
                update_region: rect,
                waveform_mode: waveform,
                update_mode,
                update_marker: self.marker,
                temp,
                flags,
                dither_mode: 0,
                quant_bit: 0,
                alt_buffer_data: MxcfbAltBufferData::default(),
            };
            let rc = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V2, &data) };
            if rc == 0 {
                return Ok(());
            }
            eprintln!(
                "[{}] MXCFB_SEND_UPDATE_V2 failed (rc={rc}), switching to V1",
                self.cfg.label
            );
            self.ioctl_flavor = EpdcIoctlFlavor::V1;
        }

        let v1_waveform = match mode {
            RefreshMode::FullClear => self.cfg.v1_full_clear_waveform,
            RefreshMode::FastInk => {
                if self.ioctl_flavor == EpdcIoctlFlavor::KindleLab126 && !self.kindle_a2_fallback {
                    WAVEFORM_MODE_A2
                } else {
                    WAVEFORM_MODE_DU
                }
            }
            RefreshMode::Crisp => {
                if self.ioctl_flavor == EpdcIoctlFlavor::KindleLab126
                    && !is_large
                    && !self.v1_fast_ui_fallback
                {
                    self.cfg.v1_fast_ui_waveform
                } else {
                    WAVEFORM_MODE_GC16
                }
            }
            RefreshMode::FastUi | RefreshMode::Regal => {
                if self.v1_fast_ui_fallback || waveform == WAVEFORM_MODE_GC16 {
                    WAVEFORM_MODE_GC16
                } else {
                    self.cfg.v1_fast_ui_waveform
                }
            }
        };

        if self.ioctl_flavor == EpdcIoctlFlavor::KindleLab126 {
            let data_k = MxcfbUpdateDataKindle {
                update_region: rect,
                waveform_mode: v1_waveform,
                update_mode,
                update_marker: self.marker,
                hist_bw_waveform_mode: 0,
                hist_gray_waveform_mode: 0,
                temp,
                // On Lab126 i.MX6SL, bit 0x01 is EPDC_FLAG_ENABLE_INVERSION, not monochrome.
                flags: 0,
                alt_buffer_data: MxcfbAltBufferData::default(),
            };
            let rc = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V2, &data_k) };
            if rc == 0 {
                return Ok(());
            }
            if v1_waveform == WAVEFORM_MODE_A2 {
                let fallback_du = MxcfbUpdateDataKindle {
                    waveform_mode: WAVEFORM_MODE_DU,
                    ..data_k
                };
                let rc2 = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V2, &fallback_du) };
                if rc2 == 0 {
                    self.kindle_a2_fallback = true;
                    return Ok(());
                }
            } else if v1_waveform != WAVEFORM_MODE_GC16 {
                let fallback_k = MxcfbUpdateDataKindle {
                    waveform_mode: WAVEFORM_MODE_GC16,
                    ..data_k
                };
                let rc2 = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V2, &fallback_k) };
                if rc2 == 0 {
                    self.v1_fast_ui_fallback = true;
                    return Ok(());
                }
            }
            let err = std::io::Error::last_os_error();
            eprintln!(
                "[{}] KindleLab126 MXCFB_SEND_UPDATE failed (rc={rc}, err={err}), switching to V1",
                self.cfg.label
            );
            self.ioctl_flavor = EpdcIoctlFlavor::V1;
        }

        let data_v1 = MxcfbUpdateDataV1 {
            update_region: rect,
            waveform_mode: v1_waveform,
            update_mode,
            update_marker: self.marker,
            temp,
            flags,
            alt_buffer_data: MxcfbAltBufferData::default(),
        };
        let rc = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V1, &data_v1) };
        if rc < 0 && v1_waveform != WAVEFORM_MODE_GC16 {
            // Fall back to universal GC16 if GL16 is unsupported by this panel's WBF firmware.
            self.v1_fast_ui_fallback = true;
            let fallback_v1 = MxcfbUpdateDataV1 {
                waveform_mode: WAVEFORM_MODE_GC16,
                ..data_v1
            };
            let rc2 = unsafe { libc::ioctl(fd, MXCFB_SEND_UPDATE_V1, &fallback_v1) };
            if rc2 == 0 {
                return Ok(());
            }
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            bail!("MXCFB_SEND_UPDATE_V1 ioctl failed (rc={rc}, err={err})");
        }
        Ok(())
    }

    /// Copies what is on the framebuffer right now into `canvas` (same size as the display) and
    /// into the diff shadow, so later `present` calls only send the pixels Kainote changes.
    /// Needed when another program (the stock Kindle UI) has drawn the screen.
    pub fn capture(&mut self, canvas: &mut Canvas) -> Result<()> {
        if self.bpp != 8 {
            bail!(
                "screen capture supports 8bpp framebuffers only (bpp={})",
                self.bpp
            );
        }
        if canvas.width != self.fb_w || canvas.height != self.fb_h {
            bail!(
                "screen is {}x{} but the canvas is {}x{} (rotated?)",
                self.fb_w,
                self.fb_h,
                canvas.width,
                canvas.height
            );
        }
        let w = canvas.width as usize;
        let fb_slice = unsafe { std::slice::from_raw_parts(self.fb_ptr, self.fb_len) };
        for y in 0..canvas.height as usize {
            let src = self.base_byte_offset + y * self.line_length;
            if src + w > fb_slice.len() {
                bail!("framebuffer shorter than expected at row {y}");
            }
            let dst = &mut canvas.pixels[y * w..(y + 1) * w];
            dst.copy_from_slice(&fb_slice[src..src + w]);
            if self.invert_8bpp {
                for px in dst.iter_mut() {
                    *px = 255 - *px;
                }
            }
        }
        if self.shadow_gray.len() != canvas.pixels.len() {
            self.shadow_gray.resize(canvas.pixels.len(), 255);
        }
        self.shadow_gray.copy_from_slice(&canvas.pixels);
        self.shadow_valid = true;
        self.monochrome_tainted = false;
        Ok(())
    }

    pub fn present(&mut self, canvas: &Canvas, region: Rect, mode: RefreshMode) -> Result<()> {
        let mut r = canvas.clamp_rect(region);
        let max_w = self.fb_w.min(canvas.width);
        let max_h = self.fb_h.min(canvas.height);
        if r.x >= max_w || r.y >= max_h {
            return Ok(());
        }
        let x_end = r.right().min(max_w);
        let y_end = r.bottom().min(max_h);
        r = Rect::new(r.x, r.y, x_end - r.x, y_end - r.y);
        if r.is_empty() {
            return Ok(());
        }

        let is_large = r.w * r.h > (max_w * max_h) / 4;
        if is_large && self.last_large_marker.is_some() {
            let still_in_flight = self
                .last_large_sent_at
                .map(|t| t.elapsed() < Duration::from_millis(550))
                .unwrap_or(false);
            if let Some(prev_marker) = self.last_large_marker.take() {
                if still_in_flight {
                    self.wait_for_marker(prev_marker);
                }
            }
        }

        let cw = canvas.width as usize;
        let taint_flush = mode != RefreshMode::FastInk && self.monochrome_tainted;
        if taint_flush {
            self.monochrome_tainted = false;
        }
        // Only FullClear, post-FastInk monochrome cleanup, or an uninitialized shadow buffer
        // need to skip pixel diffing. Crisp/Regal/FastUi all benefit from tight dirty bounds.
        let force_all = matches!(mode, RefreshMode::FullClear) || taint_flush || !self.shadow_valid;
        let can_diff = !force_all && self.shadow_gray.len() == canvas.pixels.len();
        if self.shadow_gray.len() != canvas.pixels.len() {
            self.shadow_gray.resize(canvas.pixels.len(), 255);
            self.shadow_valid = false;
        }

        let mut changed_min_x = u32::MAX;
        let mut changed_max_x = 0u32;
        let mut changed_min_y = u32::MAX;
        let mut changed_max_y = 0u32;

        if self.bpp == 16 {
            let fb_u16_len = self.fb_len / 2;
            let base_u16 = self.base_byte_offset / 2;
            let stride_u16 = self.line_length / 2;
            let x0 = r.x as usize;
            let x1 = r.right() as usize;
            let span = x1 - x0;
            if self.row_buf_u16.len() < span {
                self.row_buf_u16.resize(span, 0);
            }

            for y in r.y as usize..r.bottom() as usize {
                let row_off = y * cw;
                let src_row = &canvas.pixels[row_off + x0..row_off + x1];
                let shadow_row = &mut self.shadow_gray[row_off + x0..row_off + x1];

                let (dx0, dx1) = if can_diff {
                    if src_row == shadow_row {
                        continue;
                    }
                    let first = src_row
                        .iter()
                        .zip(shadow_row.iter())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    let last = src_row
                        .iter()
                        .zip(shadow_row.iter())
                        .rposition(|(a, b)| a != b)
                        .unwrap_or(span - 1);
                    (first, last + 1)
                } else {
                    (0, span)
                };

                let dspan = dx1 - dx0;
                shadow_row[dx0..dx1].copy_from_slice(&src_row[dx0..dx1]);
                changed_min_x = changed_min_x.min((x0 + dx0) as u32);
                changed_max_x = changed_max_x.max((x0 + dx1 - 1) as u32);
                changed_min_y = changed_min_y.min(y as u32);
                changed_max_y = changed_max_y.max(y as u32);

                let dst_start = base_u16 + y * stride_u16 + x0 + dx0;
                if dst_start + dspan <= fb_u16_len {
                    let sub_src = &src_row[dx0..dx1];
                    let staged = &mut self.row_buf_u16[..dspan];
                    let mut i = 0;
                    let end4 = dspan & !3;
                    while i < end4 {
                        staged[i] = RGB565_LUT[sub_src[i] as usize];
                        staged[i + 1] = RGB565_LUT[sub_src[i + 1] as usize];
                        staged[i + 2] = RGB565_LUT[sub_src[i + 2] as usize];
                        staged[i + 3] = RGB565_LUT[sub_src[i + 3] as usize];
                        i += 4;
                    }
                    while i < dspan {
                        staged[i] = RGB565_LUT[sub_src[i] as usize];
                        i += 1;
                    }
                    unsafe {
                        let dst_ptr = (self.fb_ptr as *mut u16).add(dst_start);
                        std::ptr::copy_nonoverlapping(staged.as_ptr(), dst_ptr, dspan);
                    }
                }
            }
        } else if self.bpp == 8 {
            let fb_slice = unsafe { std::slice::from_raw_parts_mut(self.fb_ptr, self.fb_len) };
            let span = r.w as usize;
            if self.invert_8bpp && self.row_buf_u8.len() < span {
                self.row_buf_u8.resize(span, 0);
            }
            for y in r.y..r.bottom() {
                let src_start = y as usize * cw + r.x as usize;
                let src_row = &canvas.pixels[src_start..src_start + span];
                let shadow_row = &mut self.shadow_gray[src_start..src_start + span];

                let (dx0, dx1) = if can_diff {
                    if src_row == shadow_row {
                        continue;
                    }
                    let first = src_row
                        .iter()
                        .zip(shadow_row.iter())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    let last = src_row
                        .iter()
                        .zip(shadow_row.iter())
                        .rposition(|(a, b)| a != b)
                        .unwrap_or(span - 1);
                    (first, last + 1)
                } else {
                    (0, span)
                };

                let dspan = dx1 - dx0;
                shadow_row[dx0..dx1].copy_from_slice(&src_row[dx0..dx1]);
                changed_min_x = changed_min_x.min(r.x + dx0 as u32);
                changed_max_x = changed_max_x.max(r.x + dx1 as u32 - 1);
                changed_min_y = changed_min_y.min(y);
                changed_max_y = changed_max_y.max(y);

                let dst_start =
                    self.base_byte_offset + y as usize * self.line_length + r.x as usize + dx0;
                if dst_start + dspan <= fb_slice.len() {
                    let sub_src = &src_row[dx0..dx1];
                    if self.invert_8bpp {
                        let staged = &mut self.row_buf_u8[..dspan];
                        for (dst, &px) in staged.iter_mut().zip(sub_src.iter()) {
                            *dst = 255 - px;
                        }
                        fb_slice[dst_start..dst_start + dspan].copy_from_slice(staged);
                    } else {
                        fb_slice[dst_start..dst_start + dspan].copy_from_slice(sub_src);
                    }
                }
            }
        } else {
            bail!("unsupported /dev/fb0 bits_per_pixel={}", self.bpp);
        }

        if force_all && r == canvas.full_rect() {
            self.shadow_valid = true;
        }

        if !force_all && changed_min_y > changed_max_y {
            return Ok(());
        }

        let epdc_rect = if force_all {
            r
        } else {
            Rect::new(
                changed_min_x,
                changed_min_y,
                changed_max_x - changed_min_x + 1,
                changed_max_y - changed_min_y + 1,
            )
        };
        self.send_epdc_update(epdc_rect, mode)
    }
}
